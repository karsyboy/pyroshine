//! Video encoding and streaming pipeline.
//!
//! This module handles video encoding with pixelforge
//! and packetization for network transmission.

pub(crate) mod backend;
pub(crate) mod convert;
pub(crate) mod dmabuf;
pub(crate) mod encode_caps;
pub(super) mod failure;
mod hdr_sei;
pub(crate) mod nvenc;
mod padding;
pub(crate) mod vaapi;

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use ash::vk;
use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc, watch};

use crate::session::SessionKeysReceiver;
use crate::session::capture::admission::OverlayCaps;
use crate::session::capture::frame::{
	CaptureOrigin, FrameColorSpace, FrameOverlay, Hdr10Metadata, HdrMetadata, HdrModeState, MAX_OVERLAYS,
	OverlayContent,
};
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;

use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::fec::{EncoderBudget, FecController, FrameFecStatus};
use crate::session::stream::video::gso_socket::duration_micros_u64;
use crate::session::stream::video::packetizer::{FrameType, Packetizer, PreparedFrame, prepare_pyrowave_mapped};
use crate::session::stream::video::pyrowave::{
	PyroWaveEncoder, SOURCE_PATCHES, SOURCE_REVISION, SOURCE_URL, quality_reference_frame_bytes,
};
use crate::session::stream::video::{
	BitDepth, ChromaFormat, ColorPrimaries, ColorRange, FrameStats, NegotiatedVideoFormat, TransferFunction,
	VideoCodec, VideoPacketMessage, VideoReconfigureCommand, VideoStreamConfig, VideoStreamContext,
};

use backend::{ConventionalEncoder, EncodeError, EncoderInput, PacketFuture};
pub use backend::{EncoderBackend, EncoderPreference, EncoderTable};
pub use convert::ConversionQueueMode;
use convert::{ChromaSiting, ColorSpace, ConvertFormat, InputConverter, Target};
pub(crate) use dmabuf::KcmpProbe;
use dmabuf::{DmaBufImport, DmaBufImporter, DmaBufPlane, MAX_PLANES};
use failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};

use pixelforge::{
	Codec, ColorDescription, EncodeConfig, Encoder, EncoderTuningMode, RateControl, Source, StreamColor, VideoContext,
};

/// Useful-work credits of the conventional pipeline: frames submitted to the
/// encoder and not yet transport-complete.
///
/// This is the pipeline's backpressure policy, chosen for low latency: rather
/// than block the encoding thread and let already-captured frames queue up
/// (growing end-to-end latency), capture demand is withheld while every credit
/// is held, so a frame is never captured just to wait. Withholding *before*
/// encoding keeps the encoded P-frame chain valid — a skipped frame never
/// enters the encoder's reference state, unlike discarding an already-encoded
/// packet, which would break decoding until the next IDR.
///
/// Two credits let one frame encode while the previous one is read back,
/// packetized and sent. A third adds no throughput when the encoder or the
/// link is the bottleneck: its capture only waits for a Pixelforge input slot,
/// behind the previous encode, or behind the previous frame's socket send,
/// and ages there (about one service time per frame). Measured on RTX 3080 and
/// RX 9070 hosts, two credits cut p50 frame age by 35–43% under encoder or link
/// saturation, cost at most 3% of the saturated frame rate, and matched three
/// everywhere else. This depends on the prompt wakeup in
/// [`super::shard_batch::CreditWake`]: without it, re-admission lags a release
/// by up to an interval and two credits lose a quarter of saturated throughput.
const DEFAULT_FRAMES_IN_FLIGHT: usize = 2;

/// Upper bound for the diagnostic override: it also bounds network output
/// storage (see `PIPELINE_OPTIMIZATION.md`).
const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Diagnostic override of [`DEFAULT_FRAMES_IN_FLIGHT`] (1..=3) for A/B
/// measurement on other hardware; not a user setting.
const FRAMES_IN_FLIGHT_ENV: &str = "MOONSHINE_CONVENTIONAL_FRAMES_IN_FLIGHT";

/// Input slots of the native (VA-API, NVENC) encoders. A slot is held from
/// conversion until its bitstream is read back, all inside one credit, and
/// slots are used in order, so the slot a newly admitted frame converts into
/// is always free: a slot beyond the credit bound was never used (12 MiB of
/// NV12 to 50 MiB of 10-bit 4:4:4 at 4K).
fn conventional_input_slots() -> usize {
	conventional_credit_limit()
}

/// Useful-work credits of the PyroWave pipeline: frames captured (or replayed)
/// and not yet transport-complete.
///
/// PyroWave encodes and reads a frame back synchronously, so the encode thread
/// holds no GPU work beyond the frame it is encoding; what the second credit
/// buys is overlap with the paced send. A full-budget frame is paced over its
/// whole bitrate window, about one capture interval, so with a single credit
/// its completion raced the next refresh tick: a completion just after the
/// tick lost the slot (see `PIPELINE_OPTIMIZATION.md`), and the stream fell
/// toward half rate. With two credits the next frame is captured on its tick
/// and encoded while the previous one is still being paced out, and is sent
/// right after it. A third would only queue a frame behind a link that is
/// already behind.
const DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT: usize = 2;

/// Diagnostic override of [`DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT`] (1..=3); `1`
/// restores fully serialized capture, encode and send for A/B measurement.
const PYROWAVE_FRAMES_IN_FLIGHT_ENV: &str = "MOONSHINE_PYROWAVE_FRAMES_IN_FLIGHT";

fn conventional_credit_limit() -> usize {
	credit_limit(FRAMES_IN_FLIGHT_ENV, DEFAULT_FRAMES_IN_FLIGHT)
}

fn pyrowave_credit_limit() -> usize {
	credit_limit(PYROWAVE_FRAMES_IN_FLIGHT_ENV, DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT)
}

fn credit_limit(variable: &str, default: usize) -> usize {
	match std::env::var(variable) {
		Err(_) => default,
		Ok(value) => match value.trim().parse::<usize>() {
			Ok(limit @ 1..=MAX_FRAMES_IN_FLIGHT) => {
				tracing::info!(limit, "Frame credit bound overridden by {variable}");
				limit
			},
			_ => {
				tracing::warn!(value, "Ignoring {variable}: expected 1..={MAX_FRAMES_IN_FLIGHT}");
				default
			},
		},
	}
}

/// Declares whether this consumer composites frame overlays (late cursor
/// composition) and withdraws the declaration on every exit; the next
/// consumer of the capture channel declares its own.
struct OverlaySupport<'a>(&'a crate::session::capture::admission::CaptureReceiver);
impl<'a> OverlaySupport<'a> {
	fn declare(rx: &'a crate::session::capture::admission::CaptureReceiver, caps: OverlayCaps) -> Self {
		rx.set_overlay_caps(caps);
		Self(rx)
	}
}
impl Drop for OverlaySupport<'_> {
	fn drop(&mut self) {
		self.0.set_overlay_caps(OverlayCaps::NONE);
	}
}

/// Import a single-BO client DMA-BUF layer through the frame importer.
fn import_overlay(
	importer: &DmaBufImporter,
	dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf,
) -> Result<DmaBufImport, String> {
	use smithay::backend::allocator::Buffer;
	use std::os::fd::AsFd;
	let modifier: u64 = dmabuf.format().modifier.into();
	let mut planes = [DmaBufPlane {
		fd: -1,
		offset: 0,
		stride: 0,
		modifier,
	}; dmabuf::MAX_PLANES];
	let mut count = 0;
	for ((fd, offset), stride) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()) {
		if count == dmabuf::MAX_PLANES {
			return Err(format!("layer DMA-BUF exceeds {} planes", dmabuf::MAX_PLANES));
		}
		planes[count] = DmaBufPlane {
			fd: fd.as_fd().as_raw_fd(),
			offset,
			stride,
			modifier,
		};
		count += 1;
	}
	if count == 0 {
		return Err("layer DMA-BUF has no planes".to_string());
	}
	let format = drm_fourcc_to_vk(dmabuf.format().code as u32)?;
	// The frame owns a strong reference to `dmabuf`, so the descriptors stay
	// open for this call; Vulkan receives a duplicate of plane 0's BO.
	importer.import(dmabuf.width(), dmabuf.height(), format, &planes[..count])
}

fn conventional_can_admit(in_flight: &AtomicUsize, limit: usize) -> bool {
	in_flight.load(Ordering::Relaxed) < limit
}

/// scRGB reference white: linear value 1.0 maps to 80 cd/m² (IEC 61966-2-2).
const SCRGB_REFERENCE_WHITE_NITS: f32 = 80.0;
/// SDR reference white for HDR transport, per ITU-R BT.2408 (203 cd/m²).
const BT2408_SDR_REFERENCE_NITS: f32 = 203.0;

/// Vulkan format of a source DMA-BUF (see [`crate::gpu::sampled_vk_format`]).
///
/// vkd3d-proton's swapchain typically allocates XBGR2101010 (XB30) for HDR
/// and NVIDIA's WSI XBGR16161616F (XB4H) for scRGB; sampling either as 8-bit
/// BGRA would garble every pixel, so an unknown code is an error rather than
/// a guess.
fn drm_fourcc_to_vk(fourcc: u32) -> Result<vk::Format, String> {
	crate::gpu::sampled_vk_format(fourcc)
		.ok_or_else(|| format!("unsupported DRM fourcc 0x{fourcc:08x} for the conventional encoders"))
}

/// A converter error as the encoder loop handles it. A conversion that ran out
/// its bound left the GPU work pending and the converter unusable (see
/// `InputConverter::submit_and_wait`): like device loss, it stops the stream,
/// without waiting for a queue that would never go idle.
fn conversion_error(error: vk::Result) -> EncodeError {
	if error == vk::Result::TIMEOUT {
		EncodeError::Native {
			message: "GPU color conversion did not finish within 5 s; the GPU stopped making progress".into(),
			device_lost: true,
		}
	} else {
		EncodeError::Vulkan(pixelforge::PixelForgeError::Vulkan {
			call: "GPU color conversion",
			result: error,
		})
	}
}

/// Classify an encoder error from a step after the source was converted.
/// Device loss is terminal (every later GPU operation fails the same way, so
/// the loop must stop instead of freezing the stream); any other failure
/// leaves the encoder's reference state unknown, so recovery forces an IDR.
fn encoder_failure(stage: EncodeStage, error: &EncodeError) -> EncodeFailure {
	let recovery = if error.device_lost() {
		Recovery::Terminal
	} else {
		Recovery::RequestIdr
	};
	// The source was released after its (synchronous) conversion completed.
	EncodeFailure::new(stage, recovery, SourceAccess::Completed, error.to_string())
}

/// Encode a recovery keyframe for a static scene: an IDR is pending (already
/// requested from the encoder) and no new frame arrived.
///
/// After an `encode`, `input_target` is the *next* slot, which holds an older
/// frame or none (review 2026-10-05 BUG-002). `restore` therefore first writes
/// the latest converted frame into that slot (from the converter's output
/// buffer, which still holds it) and only then is the slot encoded. A failed
/// restore submits nothing.
fn encode_static_recovery<E: EncoderInput>(
	encoder: &mut E,
	restore: impl FnOnce(&mut E, E::Target) -> Result<(), E::Error>,
) -> Result<E::Future, E::Error> {
	let target = encoder.input_target()?;
	restore(encoder, target)?;
	encoder.encode(target)
}

/// Pixelforge's codec for a conventional stream codec.
fn pixelforge_codec(codec: VideoCodec) -> Result<Codec, String> {
	match codec {
		VideoCodec::H264 => Ok(Codec::H264),
		VideoCodec::Hevc => Ok(Codec::H265),
		VideoCodec::Av1 => Ok(Codec::AV1),
		VideoCodec::PyroWave => Err("PyroWave must use the PyroWave encoder backend".to_string()),
	}
}

/// Apply a frame failure: release the source only if no GPU work can still
/// read it, and return the recovery, or `Err` when the stream must stop.
fn apply_failure(
	policy: &mut FailurePolicy,
	failure: &EncodeFailure,
	consumed: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Recovery, String> {
	if failure.releases_source()
		&& let Some(consumed) = consumed
	{
		consumed.store(true, Ordering::Release);
	}
	match policy.record(failure, std::time::Instant::now()) {
		Recovery::Terminal => Err(failure.to_string()),
		recovery => Ok(recovery),
	}
}

/// An epoch's conventional encoder and what its converter must produce.
struct EncoderSetup {
	encoder: ConventionalEncoder,
	convert: ConvertFormat,
	/// Extent the converter writes: the frame padded to the encoder's alignment.
	extent: (u32, u32),
	/// Row pitch alignment of a buffer target in bytes.
	row_alignment: u32,
}

/// Why an encoding loop ended the stream.
#[derive(Debug)]
enum EncoderError {
	/// The encoder for the negotiated format could not be created.
	Setup(String),
	/// The color converter produced wrong output in its self-check: the
	/// stream would show corrupted colors.
	ColorConversion(convert::SelfCheckFailure),
	/// Encoding failed permanently (device loss or a futile failure streak).
	Runtime(String),
}

impl std::fmt::Display for EncoderError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Setup(error) => write!(f, "encoder setup failed: {error}"),
			Self::ColorConversion(failure) => failure.fmt(f),
			Self::Runtime(error) => f.write_str(error),
		}
	}
}

/// The operator-facing cause of an encoder that ended the stream.
fn encoder_stop_cause(codec: VideoCodec, error: &EncoderError) -> crate::session::failure::StopCause {
	use crate::session::failure::StopCause;
	let (detail, hint) = match error {
		EncoderError::ColorConversion(failure) => (
			format!(
				"Color conversion to {} produced wrong colors on this GPU ({}), so Pyroshine stopped the stream \
				 instead of sending corrupted video.",
				convert::format_label(failure.format),
				failure.detail
			),
			format!(
				"This is a Pyroshine or GPU driver bug, not a setting: retrying will not help. Use Copy diagnostics on \
				 the Diagnostics page and report it at {}. Meanwhile choose another chroma format or bit \
				 depth, or PyroWave, from the profiles the Color conversion check passes.",
				crate::session::failure::ISSUES_URL
			),
		),
		EncoderError::Setup(error) => (
			format!("The {codec} encoder could not be created for this stream: {error}."),
			"Choose another codec, a lower resolution or 4:2:0 in the client. The Diagnostics page lists \
			 the codec profiles this GPU passed at startup."
				.to_string(),
		),
		EncoderError::Runtime(error) if error.contains("ERROR_DEVICE_LOST") || error.contains("device lost") => (
			format!("The GPU lost its device while encoding {codec}: {error}."),
			"The GPU driver reset or hung. Check the kernel log (journalctl -k -e) for GPU errors; \
			 a driver update or lower load (resolution, frame rate) can help."
				.to_string(),
		),
		EncoderError::Runtime(error) => (
			format!("The {codec} encoder failed repeatedly and stopped the stream: {error}."),
			"Reconnect to retry. If it persists, try another codec in the client; the service log has \
			 the per-frame errors."
				.to_string(),
		),
	};
	StopCause {
		detail,
		hint: Some(hint),
		unexpected: false,
		reported: false,
	}
}

fn color_description_for(format: NegotiatedVideoFormat) -> Result<ColorDescription, String> {
	let description = match (format.primaries, format.transfer) {
		(ColorPrimaries::Bt709, TransferFunction::Srgb) => ColorDescription::srgb(),
		(ColorPrimaries::Bt2020, TransferFunction::Pq) => ColorDescription::bt2020_pq(),
		_ => return Err(format!("Unsupported color description: {format:?}")),
	};
	Ok(signaled(description, format))
}

/// `description` with the stream's range and the converter's chroma
/// position, so every description the encoder signals (initial and per
/// frame) describes the samples the converter writes.
fn signaled(description: ColorDescription, format: NegotiatedVideoFormat) -> ColorDescription {
	let location = if format.chroma == ChromaFormat::Yuv420 {
		chroma_siting_for(format).location()
	} else {
		pixelforge::ChromaLocation::Unspecified
	};
	description
		.with_full_range(format.range == ColorRange::Full)
		.with_chroma_location(location)
}

/// Where the converter places 4:2:0 chroma: centered (the 2x2 mean) where the
/// codec can signal it, left-sited for AV1, whose sequence header has no
/// code for centered chroma.
fn chroma_siting_for(format: NegotiatedVideoFormat) -> ChromaSiting {
	match format.codec {
		VideoCodec::Av1 => ChromaSiting::Left,
		_ => ChromaSiting::Center,
	}
}

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every
/// frame it drops until that answer reaches it; a request that reaches the
/// answering frame means the answer was lost too.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

pub(crate) struct VideoPipeline {}

/// A single frame's latency breakdown for periodic summary reporting.
struct LatencySample {
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	submit: std::time::Duration,
	consumer_queue: std::time::Duration,
	encode_wait: std::time::Duration,
	packetize: std::time::Duration,
	send: std::time::Duration,
	total: std::time::Duration,
	encoded_bytes: usize,
	wire_bytes: usize,
	packet_count: usize,
	is_key_frame: bool,
}

/// Log a summary of latency statistics over a batch of samples.
///
/// `elapsed` is the wall-clock time the batch was collected over, used to
/// derive throughput (fps, bitrate).
fn log_latency_summary(samples: &[LatencySample], elapsed: std::time::Duration) {
	let n = samples.len();
	if n == 0 {
		return;
	}

	let elapsed_s = elapsed.as_secs_f64().max(f64::EPSILON);
	let bytes_total = samples.iter().fold(0u128, |total, sample| {
		total.saturating_add(sample.encoded_bytes as u128)
	});
	let wire_bytes_total = samples
		.iter()
		.fold(0u128, |total, sample| total.saturating_add(sample.wire_bytes as u128));
	let packet_count: usize = samples.iter().map(|s| s.packet_count).sum();
	let keyframes = samples.iter().filter(|s| s.is_key_frame).count();

	let mut totals: Vec<u64> = samples.iter().map(|s| s.total.as_micros() as u64).collect();
	totals.sort_unstable();

	let mut channel: Vec<u64> = samples.iter().map(|s| s.channel_wait.as_micros() as u64).collect();
	channel.sort_unstable();

	let mut imports: Vec<u64> = samples.iter().map(|s| s.import.as_micros() as u64).collect();
	imports.sort_unstable();

	let mut converts: Vec<u64> = samples.iter().map(|s| s.convert.as_micros() as u64).collect();
	converts.sort_unstable();

	let mut submits: Vec<u64> = samples.iter().map(|s| s.submit.as_micros() as u64).collect();
	submits.sort_unstable();

	let mut consumer_queues: Vec<u64> = samples.iter().map(|s| s.consumer_queue.as_micros() as u64).collect();
	consumer_queues.sort_unstable();

	let mut encode_waits: Vec<u64> = samples.iter().map(|s| s.encode_wait.as_micros() as u64).collect();
	encode_waits.sort_unstable();

	let mut packetizes: Vec<u64> = samples.iter().map(|s| s.packetize.as_micros() as u64).collect();
	packetizes.sort_unstable();

	let mut sends: Vec<u64> = samples.iter().map(|s| s.send.as_micros() as u64).collect();
	sends.sort_unstable();

	let p50 = |v: &[u64]| v[v.len() / 2];
	let p95 = |v: &[u64]| v[(v.len() as f64 * 0.95) as usize];
	let p99 = |v: &[u64]| v[(v.len() as f64 * 0.99) as usize];

	tracing::debug!(
		frames = n,
		fps = (n as f64 / elapsed_s).round() as u32,
		bitrate_kbps = (bytes_total.saturating_mul(8) as f64 / elapsed_s / 1000.0).round() as u64,
		packetized_bitrate_kbps = (wire_bytes_total.saturating_mul(8) as f64 / elapsed_s / 1000.0).round() as u64,
		packets = packet_count,
		keyframes,
		total_p50_us = p50(&totals),
		total_p95_us = p95(&totals),
		total_p99_us = p99(&totals),
		channel_p50_us = p50(&channel),
		channel_p95_us = p95(&channel),
		channel_p99_us = p99(&channel),
		import_p50_us = p50(&imports),
		convert_p50_us = p50(&converts),
		convert_p95_us = p95(&converts),
		convert_p99_us = p99(&converts),
		submit_p50_us = p50(&submits),
		submit_p95_us = p95(&submits),
		submit_p99_us = p99(&submits),
		consumer_queue_p50_us = p50(&consumer_queues),
		consumer_queue_p95_us = p95(&consumer_queues),
		consumer_queue_p99_us = p99(&consumer_queues),
		encode_wait_p50_us = p50(&encode_waits),
		encode_wait_p95_us = p95(&encode_waits),
		encode_wait_p99_us = p99(&encode_waits),
		packetize_p50_us = p50(&packetizes),
		enqueue_p50_us = p50(&sends),
		enqueue_p95_us = p95(&sends),
		enqueue_p99_us = p99(&sends),
		"Frame enqueue latency summary (μs)"
	);
}

/// Per-submitted-frame context handed to the packet consumer thread, in
/// submission order. It travels alongside that frame's [`PacketFuture`] in a
/// single [`ConsumerMessage::Frame`], so the packet is paired with its context by
/// construction — there is no separate packet channel to keep in lockstep.
struct FrameContext {
	/// When the source frame was captured (for end-to-end latency).
	created_at: std::time::Instant,
	/// When the frame's content became current; the RTP timestamp's source.
	source_time: std::time::Instant,
	/// Whether the frame carries newly captured content (not a replay).
	new_content: bool,
	/// Captured with VRR (presentation-driven) pacing.
	vrr_capture: bool,
	/// How the source frame was produced; diagnostics only.
	capture_origin: CaptureOrigin,
	/// Pre-encode latency breakdown measured on the encoding thread.
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	/// Part of `convert` spent waiting for the encoder's input slot.
	slot_wait: std::time::Duration,
	/// Frames outstanding at submission, including this one.
	outstanding: u8,
	/// Time spent in the `encode` submit call.
	submit: std::time::Duration,
	/// When the submit call returned and the frame was ready for packet consumption.
	submitted_at: std::time::Instant,
	/// Whether HDR SEI metadata should be injected on key frames for this frame
	/// (true when the encoder's VUI is BT.2020+PQ).
	inject_hdr: bool,
	/// The first frame submitted after a reference frame invalidation, sent as
	/// a recovery frame unless it is a key frame.
	recovers_invalidation: bool,
	/// HDR mastering metadata to inject, if any.
	hdr_metadata: Option<HdrMetadata>,
	/// Source GBM buffer index (for spike diagnostics); `usize::MAX` for the
	/// IDR re-encode path, which has no captured frame.
	buffer_index: usize,
}

/// Message from the encoding thread to the packet consumer thread, in
/// submission order. Passed by value: boxing `Frame` would allocate per frame.
#[allow(clippy::large_enum_variant)]
enum ConsumerMessage {
	/// A submitted frame's context together with the [`PacketFuture`] that
	/// resolves with its encoded packet. Awaiting the future yields the packet
	/// for exactly this frame, so context and packet are paired by construction.
	Frame(FrameContext, PacketFuture, InFlightGuard),
	/// Reset the RTP/frame counters (client reconnect/resume), so subsequent
	/// packets restart from frame 1. Ordered with `Frame` messages so it takes
	/// effect before any frame submitted after the reset.
	ResetCounters(EpochActivation),
	/// Update transmit pacing for a live bitrate change, ordered ahead of the
	/// first frame encoded under the new rate.
	PacingBitrate(u64),
}

/// A PyroWave batch's transport completion, reported back to the encode
/// thread (live-rate application, slow-send warnings). Statistics travel
/// separately as [`FrameStats`].
pub(super) struct PyroWaveCompletion {
	pub(super) epoch: u64,
	pub(super) frame_number: u32,
	pub(super) rate_generation: Option<u64>,
	pub(super) send: std::time::Duration,
}

/// Prepared PyroWave data shards handed to the packetization consumer so
/// Reed-Solomon FEC and AES-GCM encryption overlap with the next frame's GPU
/// capture and encode without copying through an intermediate `Vec<u8>`.
struct PyroWavePreparedFrame {
	prepared: PreparedFrame,
	frame_number: u32,
	source_interval: std::time::Duration,
	encoded_bytes: usize,
	import: std::time::Duration,
	submit: std::time::Duration,
	encode_wait: std::time::Duration,
	prepare_dur: std::time::Duration,
	encoded_at: std::time::Instant,
	credit_waits: u64,
	credit_wait: std::time::Duration,
	target: PyroWavePacketTarget,
}

/// Contiguous PyroWave wire-v1 frame for browser WebTransport clients, which
/// frame and protect packets themselves over WebTransport.
struct PyroWaveBrowserFrame {
	data: Vec<u8>,
	frame_number: u32,
	source_interval: std::time::Duration,
	import: std::time::Duration,
	submit: std::time::Duration,
	encode_wait: std::time::Duration,
	encoded_at: std::time::Instant,
	credit_waits: u64,
	credit_wait: std::time::Duration,
	target: PyroWavePacketTarget,
}

/// Message from the PyroWave encoding thread to its packet consumer, in
/// submission order.
#[allow(clippy::large_enum_variant)]
enum PyroWaveConsumerMessage {
	Prepared(PyroWavePreparedFrame),
	BrowserFrame(PyroWaveBrowserFrame),
	PacingBitrate(u64),
	ResetCounters(EpochActivation),
}

struct PyroWavePacketTarget {
	created_at: std::time::Instant,
	source_time: std::time::Instant,
	pacing_origin: std::time::Instant,
	buffer_index: usize,
	channel_wait: std::time::Duration,
	vrr_capture: bool,
	capture_origin: CaptureOrigin,
	credit: InFlightGuard,
	outstanding: usize,
	epoch: u64,
	rate_generation: Option<u64>,
	import_cache_len: usize,
}

#[allow(clippy::too_many_arguments)]
async fn run_pyrowave_packet_consumer(
	mut ctx_rx: mpsc::Receiver<PyroWaveConsumerMessage>,
	packet_tx: mpsc::Sender<VideoPacketMessage>,
	stats_tx: broadcast::Sender<FrameStats>,
	completion_tx: std::sync::mpsc::SyncSender<PyroWaveCompletion>,
	credits_in_flight: Arc<super::shard_batch::FrameCredits>,
	network_queue: Arc<super::shard_batch::QueueDepth>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
) -> Result<(), String> {
	let mut diagnostics = PipelineWindow::new(config.log_stats);
	let record_credit_waits = |diagnostics: &mut PipelineWindow, waits: u64, waited: std::time::Duration| {
		for _ in 0..waits.saturating_sub(1) {
			diagnostics.record_credit_wait(std::time::Duration::ZERO);
		}
		if waits > 0 {
			diagnostics.record_credit_wait(waited);
		}
	};

	while let Some(msg) = ctx_rx.recv().await {
		let msg = match msg {
			PyroWaveConsumerMessage::PacingBitrate(bitrate) => {
				if packet_tx
					.send(VideoPacketMessage::PacingBitrate {
						bitrate_bps: bitrate,
						burst_bps: None,
					})
					.await
					.is_err()
				{
					return Err("video packet channel closed".to_string());
				}
				continue;
			},
			PyroWaveConsumerMessage::ResetCounters(EpochActivation { generation, applied }) => {
				let (ready, waiting) = tokio::sync::oneshot::channel();
				if packet_tx
					.send(VideoPacketMessage::BeginEpoch {
						context: ctx.clone(),
						generation,
						ready,
					})
					.await
					.is_err()
				{
					let _ = applied.send(Err(()));
					return Err("video packet channel closed".to_string());
				}
				let result = waiting.await.map_err(|_| ());
				let failed = result.is_err();
				let _ = applied.send(result);
				if failed {
					return Err("video epoch activation cancelled".to_string());
				}
				continue;
			},
			PyroWaveConsumerMessage::BrowserFrame(msg) => {
				record_credit_waits(&mut diagnostics, msg.credit_waits, msg.credit_wait);
				let consumer_queue = std::time::Instant::now().saturating_duration_since(msg.encoded_at);
				let encoded_bytes = msg.data.len();
				let target = msg.target;
				let frame = crate::session::browser::EncodedFrame {
					data: msg.data,
					key_frame: true,
					recovery: false,
					frame_number: msg.frame_number,
					captured_at: target.created_at,
					_credit: Some(target.credit),
				};
				let handed_over = std::time::Instant::now();
				let stats = FrameStats {
					channel_wait: target.channel_wait,
					import: msg.import,
					convert: std::time::Duration::ZERO,
					slot_wait: std::time::Duration::ZERO,
					outstanding: target.outstanding.min(u8::MAX as usize) as u8,
					submit: msg.submit,
					consumer_queue,
					encode_wait: msg.encode_wait,
					packetize: std::time::Duration::ZERO,
					enqueue: std::time::Duration::ZERO,
					send: std::time::Duration::ZERO,
					total: handed_over.saturating_duration_since(target.created_at),
					encoded_bytes,
					wire_bytes: encoded_bytes,
					packet_count: 1,
					attempted_packet_count: 1,
					failed_packet_count: 0,
					discarded_packet_count: 0,
					data_shards: 0,
					parity_shards: 0,
					fec_percentage: 0,
					requested_fec_percentage: 0,
					stale_frames_dropped: 0,
					is_key_frame: true,
					source_interval: msg.source_interval,
					content_age: target.created_at.saturating_duration_since(target.source_time),
					vrr_capture: target.vrr_capture,
					capture_origin: target.capture_origin,
				};
				if packet_tx.send(VideoPacketMessage::Encoded(frame)).await.is_err() {
					return Err("video packet channel closed".to_string());
				}
				// The encode thread applies a staged rate on its first frame's completion.
				let _ = completion_tx.try_send(PyroWaveCompletion {
					epoch: target.epoch,
					frame_number: msg.frame_number,
					rate_generation: target.rate_generation,
					send: std::time::Duration::ZERO,
				});
				let _ = stats_tx.send(stats);
				continue;
			},
			PyroWaveConsumerMessage::Prepared(msg) => msg,
		};

		record_credit_waits(&mut diagnostics, msg.credit_waits, msg.credit_wait);
		let before_finish = std::time::Instant::now();
		let consumer_queue = before_finish.saturating_duration_since(msg.encoded_at);
		let frame_number = msg.frame_number;
		let encoded_bytes = msg.encoded_bytes;
		let target = msg.target;

		// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`),
		// so FEC parity and encryption never block a Tokio worker.
		let mut shards = packetizer
			.finish_prepared(msg.prepared)
			.map_err(|()| "failed to packetize PyroWave frame".to_string())?;

		shards.set_pacing_origin(target.pacing_origin);
		let packet_count = shards.shard_count();
		let packetized = std::time::Instant::now();
		shards.hold_until_release(target.credit);
		shards.track_queue(network_queue.clone());
		let stats = FrameStats {
			channel_wait: target.channel_wait,
			import: msg.import,
			convert: std::time::Duration::ZERO,
			slot_wait: std::time::Duration::ZERO,
			outstanding: target.outstanding.min(u8::MAX as usize) as u8,
			submit: msg.submit,
			consumer_queue,
			encode_wait: msg.encode_wait,
			packetize: msg.prepare_dur + packetized.duration_since(before_finish),
			enqueue: std::time::Duration::ZERO,
			send: std::time::Duration::ZERO,
			total: std::time::Duration::ZERO,
			encoded_bytes,
			wire_bytes: 0,
			packet_count: 0,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: shards.data_shards(),
			parity_shards: shards.parity_shards(),
			fec_percentage: shards.fec_percentage(),
			requested_fec_percentage: shards.requested_fec_percentage(),
			stale_frames_dropped: 0,
			is_key_frame: true,
			source_interval: msg.source_interval,
			content_age: target.created_at.saturating_duration_since(target.source_time),
			vrr_capture: target.vrr_capture,
			capture_origin: target.capture_origin,
		};
		let created_at = target.created_at;
		shards.set_observer(super::shard_batch::BatchObserver::PyroWave {
			stats: stats.clone(),
			stats_tx: stats_tx.clone(),
			completion_tx: completion_tx.clone(),
			epoch: target.epoch,
			frame_number,
			rate_generation: target.rate_generation,
			packet_count,
			packetized,
			created_at,
		});
		if packet_tx.send(VideoPacketMessage::Batch(shards)).await.is_err() {
			return Err("video packet channel closed".to_string());
		}
		let queued = std::time::Instant::now();
		tracing::trace!(
			frame_number,
			buffer_index = target.buffer_index,
			encoded_bytes,
			outstanding = target.outstanding,
			encode_wait_us = duration_micros_u64(msg.encode_wait),
			packet_channel_wait_us = duration_micros_u64(queued.duration_since(packetized)),
			"PyroWave frame handed to the sender"
		);
		diagnostics.record(
			&FrameStats {
				send: queued.duration_since(packetized),
				total: queued.saturating_duration_since(created_at),
				..stats
			},
			credits_in_flight.outstanding(),
			packet_tx.max_capacity() - packet_tx.capacity(),
			Some(target.import_cache_len),
		);
	}
	Ok(())
}

/// A request to activate the next client epoch: the authorization generation
/// it is for and the acknowledgment the session manager awaits. The packet
/// handler delivers that epoch only while its generation is current.
pub(crate) struct EpochActivation {
	pub generation: u64,
	pub applied: tokio::sync::oneshot::Sender<Result<(), ()>>,
}

/// An owned useful-work credit travels from submission through transport release.
use super::shard_batch::NetworkCredit as InFlightGuard;

/// Packet consumer thread: for each submitted frame, awaits its
/// [`PacketFuture`] to get the encoded packet, injects HDR SEI if needed,
/// packetizes and sends it over the network channel, and emits latency stats.
///
/// Running this off the encoding thread is what realizes the latency win of the
/// asynchronous encoder: a packet is resolved by pixelforge's readback thread at
/// roughly the GPU encode time and sent here immediately, rather than waiting for
/// the encoding thread's next loop iteration. Pairing is implicit — each message
/// carries both the context and the future for the same frame.
///
/// `in_flight` counts frames submitted through transport resource release; each fully
/// processed (or dropped) frame decrements it via [`InFlightGuard`], which is the
/// signal the encoding thread's drop-to-catch-up gate reads.
#[allow(clippy::too_many_arguments)]
async fn run_packet_consumer(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	packet_tx: mpsc::Sender<VideoPacketMessage>,
	stats_tx: broadcast::Sender<FrameStats>,
	in_flight: Arc<AtomicUsize>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
	mut fec_feedback_rx: watch::Receiver<FrameFecStatus>,
	authorization_rx: crate::session::AuthorizationReceiver,
	parity_level: Arc<std::sync::atomic::AtomicU8>,
	packet_buffer_pool: Option<pixelforge::PacketBufferPool>,
) -> Result<(), String> {
	let mut failures = FailurePolicy::default();
	let mut logged_padding = false;
	let network_queue = Arc::new(super::shard_batch::QueueDepth::default());
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut rtp_clock = super::rtp_clock::RtpClock::new();
	let mut latency_samples: Vec<LatencySample> = if config.log_stats {
		Vec::with_capacity(512)
	} else {
		Vec::new()
	};
	let mut last_summary_time = std::time::Instant::now();
	let mut diagnostics = PipelineWindow::new(config.log_stats);
	let frame_interval_us = 1_000_000 / ctx.fps as u128;
	let mut fec_controller = FecController::new(
		config.fec_mode,
		config.fec_percentage,
		config.fec_min_percentage,
		config.fec_max_percentage,
		false,
	);
	// Ignore any FEC report carried over from a previous pipeline or epoch.
	fec_feedback_rx.borrow_and_update();

	// Driven by the message channel: one `Frame` per submitted frame. When the
	// encoding thread drops its sender, this loop ends after the last frame.
	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future, credit) = match msg {
			ConsumerMessage::PacingBitrate(bitrate_bps) => {
				let burst_bps = Some(super::link_budget::conventional_burst_bps(
					bitrate_bps,
					ctx.path_link_mbps(),
				));
				if packet_tx
					.send(VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps })
					.await
					.is_err()
				{
					tracing::debug!("Couldn't send pacing bitrate update, video packet channel closed.");
					break;
				}
				continue;
			},
			ConsumerMessage::ResetCounters(EpochActivation { generation, applied }) => {
				frame_number = 0;
				fec_feedback_rx.borrow_and_update();
				fec_controller.restart(std::time::Instant::now());
				parity_level.store(fec_controller.percentage(), std::sync::atomic::Ordering::Relaxed);
				sequence_number = 0;
				rtp_clock.reset(std::time::Instant::now());
				let (ready, waiting) = tokio::sync::oneshot::channel();
				if packet_tx
					.send(VideoPacketMessage::BeginEpoch {
						context: ctx.clone(),
						generation,
						ready,
					})
					.await
					.is_err()
				{
					let _ = applied.send(Err(()));
					break;
				}
				let result = waiting.await.map_err(|_| ());
				let failed = result.is_err();
				let _ = applied.send(result);
				if failed {
					break;
				}
				continue;
			},
			ConsumerMessage::Frame(frame_context, future, credit) => (frame_context, future, credit),
		};

		if fec_feedback_rx.has_changed().unwrap_or(false) {
			fec_controller.observe(*fec_feedback_rx.borrow_and_update());
		}
		fec_controller.tick(std::time::Instant::now());
		// The encoder budgets the next frames for this parity (EncoderBudget).
		parity_level.store(fec_controller.percentage(), std::sync::atomic::Ordering::Relaxed);

		// Keep the submission credit on early errors; successful packetization
		// transfers it to the network batch.
		let _in_flight = credit;

		let t_wait_started = std::time::Instant::now();
		let consumer_queue_dur = t_wait_started.saturating_duration_since(frame_context.submitted_at);
		let mut packet = match future.await {
			Ok(packet) => packet,
			Err(e) => {
				// The encoder consumed this frame (possibly as a reference) but it
				// is never sent: a truncated/overflowed or unreadable bitstream
				// needs an IDR to keep the client's reference chain decodable.
				let failure = encoder_failure(EncodeStage::Readback, &e);
				if apply_failure(&mut failures, &failure, None)? == Recovery::RequestIdr {
					let _ = idr_tx.send(());
				}
				continue;
			},
		};
		let t_packet_ready = std::time::Instant::now();
		let encode_wait_dur = t_packet_ready.saturating_duration_since(frame_context.submitted_at);

		// Rate-control padding only consumes bandwidth (see `padding`).
		let padding_bytes = padding::strip(&mut packet.data, ctx.format.codec);
		if padding_bytes > 0 && !logged_padding {
			logged_padding = true;
			tracing::info!(
				padding_bytes,
				remaining_bytes = packet.data.len(),
				"The encoder pads frames to its bitrate; padding is removed before transmission"
			);
		}

		// Inject HDR metadata into the bitstream on key frames, but only when
		// encoding as BT.2020+PQ. SDR frames encoded as sRGB carry no HDR SEI.
		// The values match the control-stream HDR metadata, including the
		// documented fallback for an undeclared mastering display.
		if packet.is_key_frame && frame_context.inject_hdr {
			let m = Hdr10Metadata::for_stream(frame_context.hdr_metadata.as_ref());
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &m, ctx.format.codec);
		}

		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.is_key_frame;

		// RTP carries the frame's content time; see `rtp_clock`.
		let rtp_timestamp = rtp_clock.timestamp(frame_context.source_time);
		let source_interval = if frame_context.new_content {
			rtp_clock.content_interval(frame_context.source_time)
		} else {
			std::time::Duration::ZERO
		};
		let content_age = frame_context
			.created_at
			.saturating_duration_since(frame_context.source_time);
		let vrr_capture = frame_context.vrr_capture;
		let capture_origin = frame_context.capture_origin;
		frame_number += 1;

		let t_start = std::time::Instant::now();
		// Capture-to-packetization latency in 100µs units, clamped to u16::MAX
		// (~6.55s). Clamp in the wider u128 *before* the cast, otherwise the
		// `as u16` would wrap for latencies > ~6.55s and report a tiny value.
		let processing_latency = t_start.duration_since(frame_context.created_at);
		let latency_100us = (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16;

		let frame_type = if is_key_frame {
			FrameType::Key
		} else if frame_context.recovers_invalidation {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		// A browser does its own framing over an encrypted connection: hand it the frame. The
		// packet handler delivers it only while its generation is current, like a batch.
		if authorization_rx.borrow().browser().is_some() {
			let stats = FrameStats {
				channel_wait: frame_context.channel_wait,
				import: frame_context.import,
				convert: frame_context.convert,
				slot_wait: frame_context.slot_wait,
				outstanding: frame_context.outstanding,
				submit: frame_context.submit,
				consumer_queue: consumer_queue_dur,
				encode_wait: encode_wait_dur,
				packetize: std::time::Duration::ZERO,
				enqueue: std::time::Duration::ZERO,
				send: std::time::Duration::ZERO,
				total: t_start.saturating_duration_since(frame_context.created_at),
				encoded_bytes,
				wire_bytes: encoded_bytes,
				packet_count: 1,
				attempted_packet_count: 1,
				failed_packet_count: 0,
				discarded_packet_count: 0,
				data_shards: 0,
				parity_shards: 0,
				fec_percentage: 0,
				requested_fec_percentage: 0,
				stale_frames_dropped: 0,
				is_key_frame,
				source_interval,
				content_age,
				vrr_capture,
				capture_origin,
			};
			let frame = crate::session::browser::EncodedFrame {
				data: packet.data,
				key_frame: is_key_frame,
				recovery: frame_type == FrameType::Recovery,
				frame_number,
				captured_at: frame_context.created_at,
				_credit: Some(_in_flight),
			};
			if packet_tx.send(VideoPacketMessage::Encoded(frame)).await.is_err() {
				tracing::debug!("Couldn't hand over an encoded frame, video packet channel closed.");
				break;
			}
			failures.record_success();
			let _ = stats_tx.send(stats);
			continue;
		}

		// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`),
		// so packetizing directly never blocks a Tokio worker or triggers `block_in_place`.
		let packetized = packetizer.packetize(
			&packet.data,
			frame_type,
			ctx.packet_size,
			fec_controller.minimum_packets(ctx.minimum_fec_packets),
			fec_controller.percentage(),
			frame_number,
			&mut sequence_number,
			rtp_timestamp,
			latency_100us,
		);
		if let Some(pool) = &packet_buffer_pool {
			pool.recycle(packet.data);
		}
		let mut shards = match packetized {
			Ok(shards) => shards,
			// Drop just this frame rather than tearing down the session: the
			// client sees a gap (the frame number was already consumed) and
			// requests an IDR, which recovers the stream. A persistent failure
			// (e.g. exhausted key nonces) escalates and stops the stream.
			Err(()) => {
				let failure = EncodeFailure::new(
					EncodeStage::Packetize,
					Recovery::DropFrame,
					SourceAccess::Completed,
					"failed to packetize encoded frame",
				);
				apply_failure(&mut failures, &failure, None)?;
				let _ = idr_tx.send(());
				continue;
			},
		};
		failures.record_success();
		let wire_bytes = shards.as_bytes().len();
		let packet_count = shards.shard_count();
		let fec_layout = (
			shards.data_shards(),
			shards.parity_shards(),
			shards.fec_percentage(),
			shards.requested_fec_percentage(),
		);

		let t_packetized = std::time::Instant::now();

		// A closed packet channel means the network sender is gone, i.e. the
		// session is already tearing down. Stop the consumer; the encoding thread
		// then sees its `frame_ctx_tx` fail and exits too, which drops the
		// video-pipeline shutdown token and tears the session down.
		// Transfer this credit to the sender. Packet queue occupancy cannot hide
		// encoded work from capture admission, and cancellation/discard releases it.
		shards.hold_until_release(_in_flight);
		shards.track_queue(network_queue.clone());
		let completion_stats = FrameStats {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			slot_wait: frame_context.slot_wait,
			outstanding: frame_context.outstanding,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			packetize: t_packetized - t_start,
			enqueue: std::time::Duration::ZERO,
			send: std::time::Duration::ZERO,
			total: std::time::Duration::ZERO,
			encoded_bytes,
			wire_bytes: 0,
			packet_count: 0,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: fec_layout.0,
			parity_shards: fec_layout.1,
			fec_percentage: fec_layout.2,
			requested_fec_percentage: fec_layout.3,
			stale_frames_dropped: 0,
			is_key_frame,
			source_interval,
			content_age,
			vrr_capture,
			capture_origin,
		};
		shards.set_observer(super::shard_batch::BatchObserver::Conventional {
			stats: completion_stats,
			stats_tx: stats_tx.clone(),
			idr_tx: idr_tx.clone(),
			packet_count,
			packetized: t_packetized,
			created_at: frame_context.created_at,
		});
		if packet_tx.send(VideoPacketMessage::Batch(shards)).await.is_err() {
			tracing::debug!("Couldn't send packet batch, video packet channel closed.");
			break;
		}

		let t_sent = std::time::Instant::now();

		let packetize_dur = t_packetized - t_start;
		let send_dur = t_sent - t_packetized;
		let total = t_sent.duration_since(frame_context.created_at);

		// Warn on spike frames (total > frame interval) so they stand out.
		if config.log_frame_spikes && total.as_micros() > frame_interval_us {
			tracing::warn!(
				total_us = total.as_micros() as u64,
				channel_us = frame_context.channel_wait.as_micros() as u64,
				import_us = frame_context.import.as_micros() as u64,
				convert_us = frame_context.convert.as_micros() as u64,
				submit_us = frame_context.submit.as_micros() as u64,
				consumer_queue_us = consumer_queue_dur.as_micros() as u64,
				encode_wait_us = encode_wait_dur.as_micros() as u64,
				packetize_us = packetize_dur.as_micros() as u64,
				enqueue_us = send_dur.as_micros() as u64,
				encoded_bytes,
				is_key_frame,
				buffer_index = frame_context.buffer_index,
				"SPIKE: frame latency exceeds {}us",
				frame_interval_us
			);
		}

		if config.log_stats {
			latency_samples.push(LatencySample {
				channel_wait: frame_context.channel_wait,
				import: frame_context.import,
				convert: frame_context.convert,
				submit: frame_context.submit,
				consumer_queue: consumer_queue_dur,
				encode_wait: encode_wait_dur,
				packetize: packetize_dur,
				send: send_dur,
				total,
				encoded_bytes,
				wire_bytes,
				packet_count,
				is_key_frame,
			});
		}

		let stats = FrameStats {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			slot_wait: frame_context.slot_wait,
			outstanding: frame_context.outstanding,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			packetize: packetize_dur,
			enqueue: send_dur,
			send: send_dur,
			total,
			encoded_bytes,
			wire_bytes,
			packet_count,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: fec_layout.0,
			parity_shards: fec_layout.1,
			fec_percentage: fec_layout.2,
			requested_fec_percentage: fec_layout.3,
			stale_frames_dropped: 0,
			is_key_frame,
			source_interval,
			content_age,
			vrr_capture,
			capture_origin,
		};
		diagnostics.record(
			&stats,
			in_flight.load(Ordering::Relaxed),
			packet_tx.max_capacity() - packet_tx.capacity(),
			None,
		);

		// Periodic summary every 5 seconds.
		if config.log_stats
			&& last_summary_time.elapsed() >= std::time::Duration::from_secs(5)
			&& !latency_samples.is_empty()
		{
			log_latency_summary(&latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
	Ok(())
}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frame_rx: crate::session::capture::admission::CaptureReceiver,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<VideoPacketMessage>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		reset_request_rx: std::sync::mpsc::Receiver<EpochActivation>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		start: StartWaiter,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		fec_feedback_rx: watch::Receiver<FrameFecStatus>,
		reconfigure_rx: std::sync::mpsc::Receiver<VideoReconfigureCommand>,
		demand: crate::session::stream::MediaDemand,
		stop_cause: crate::session::failure::StopCauseSlot,
		rate_rx: super::rate::RateReceiver,
		authorization_rx: crate::session::AuthorizationReceiver,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video pipeline.");

		let capture_context = frame_rx.context().map_err(|error| {
			tracing::error!(%error, "Cannot start video pipeline");
		})?;
		let fec_pool = super::packetizer::fec_thread_pool(config.fec_threads);
		let inner = VideoPipelineInner {
			rate_rx,
			capture_context,
			config,
			context,
			keys_rx,
			fec_feedback_rx,
			demand: DemandTracker::new(demand),
			fec_pool,
			stop_cause,
			authorization_rx,
		};

		// Capture the main (multi-threaded) runtime handle so the OS-threaded
		// encoding loop can spawn the async packet consumer as a task on it. `new`
		// is called from within the session runtime, so `current()` is valid here.
		let runtime = tokio::runtime::Handle::current();

		// Registered before the thread exists: a stop before `StartB`, or a
		// failed spawn, is still accounted for by the session's completion.
		let worker = WorkerGuard::register(&stop_session_manager, SessionShutdownReason::VideoEncoderStopped)?;
		// The encoder sleeps while no client receives frames; a stop must end
		// that sleep at once.
		runtime.spawn({
			let demand = inner.demand.demand.clone();
			let stop = stop_session_manager.clone();
			async move {
				stop.wait_shutdown_triggered().await;
				demand.wake();
			}
		});
		std::thread::Builder::new()
			.name("video-pipeline".to_string())
			.spawn(move || {
				// Dropped after `run` has released the encoder, imports and every
				// received frame's source lease.
				let _worker = worker;
				inner.run(
					runtime,
					frame_rx,
					packet_tx,
					idr_tx,
					idr_frame_request_rx,
					invalidate_request_rx,
					reset_request_rx,
					stop_session_manager,
					hdr_metadata_tx,
					start,
					stats_tx,
					reconfigure_rx,
				);
			})
			.map_err(|e| tracing::error!("Failed to start video pipeline thread: {e}"))?;

		Ok(Self {})
	}
}

struct VideoPipelineInner {
	rate_rx: super::rate::RateReceiver,
	capture_context: VideoContext,
	config: VideoStreamConfig,
	context: VideoStreamContext,
	keys_rx: SessionKeysReceiver,
	fec_feedback_rx: watch::Receiver<FrameFecStatus>,
	demand: DemandTracker,
	/// FEC thread pool shared by this stream's encoder epochs; its threads end
	/// with the stream.
	fec_pool: Option<Arc<rayon::ThreadPool>>,
	/// Receives the failure that ends the stream.
	stop_cause: crate::session::failure::StopCauseSlot,
	/// The current authorization: frames for a browser's generation are handed over encoded
	/// instead of packetized (see `session::browser`).
	authorization_rx: crate::session::AuthorizationReceiver,
}

/// Longest wait for the compositor's render of a composited capture
/// (`ExportedFrame::wait_ready`): it bounds a GPU that stopped, like the
/// converter's own waits.
const RENDER_READY_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// How an encoding loop ended.
enum LoopExit {
	/// The session is stopping.
	Stop,
	/// Rebuild the encoder for a reconfigured epoch.
	Reconfigure(VideoReconfigureCommand),
	/// No client received frames for [`DETACHED_ENCODER_RELEASE`]: drop the
	/// encoder until the next epoch.
	Release,
}

/// How long the encoder of a detached client is kept. Keeping it makes an
/// unchanged resume instant; releasing it returns its GPU memory to the game
/// (77-137 MiB for a conventional 4K encoder, 160-240 MiB for PyroWave) at the
/// cost of rebuilding it when a client returns.
const DETACHED_ENCODER_RELEASE: std::time::Duration = std::time::Duration::from_secs(60);

/// Longest sleep of a paused or not yet started encoding loop. Every command
/// it must act on wakes it; this only bounds a missed wake.
const PAUSED_WAKE_BOUND: std::time::Duration = std::time::Duration::from_secs(1);

/// [`crate::session::stream::MediaDemand`] as the encoding loops see it: whether to produce,
/// and whether a replay of the last frame may stand in for a fresh capture.
struct DemandTracker {
	demand: crate::session::stream::MediaDemand,
	/// When demand last became wanted; `None` while it is clear. Only the
	/// encoding thread touches it.
	wanted_since: std::cell::Cell<Option<std::time::Instant>>,
	/// When demand last became clear; `None` while it is wanted.
	unwanted_since: std::cell::Cell<Option<std::time::Instant>>,
}

impl DemandTracker {
	fn new(demand: crate::session::stream::MediaDemand) -> Self {
		Self {
			wanted_since: std::cell::Cell::new(demand.wanted().then(std::time::Instant::now)),
			unwanted_since: std::cell::Cell::new((!demand.wanted()).then(std::time::Instant::now)),
			demand,
		}
	}

	/// Whether media is wanted now; records the moment it resumed.
	fn wanted(&self) -> bool {
		let wanted = self.demand.wanted();
		match (wanted, self.wanted_since.get()) {
			(true, None) => {
				self.wanted_since.set(Some(std::time::Instant::now()));
				self.unwanted_since.set(None);
			},
			(false, Some(_)) => {
				self.wanted_since.set(None);
				self.unwanted_since.set(Some(std::time::Instant::now()));
			},
			_ => {},
		}
		wanted
	}

	/// Reset the attach/detach baseline when starting or resuming an epoch so
	/// a reconnecting client gets a fresh [`DETACHED_ENCODER_RELEASE`] window
	/// to finish attaching (ENet + UDP video ping) instead of inheriting an
	/// expired `unwanted_since` from an earlier detach.
	fn reset_attach_grace(&self) {
		self.reset_attach_grace_at(std::time::Instant::now());
	}

	fn reset_attach_grace_at(&self, now: std::time::Instant) {
		let wanted = self.demand.wanted();
		self.wanted_since.set(wanted.then_some(now));
		self.unwanted_since.set((!wanted).then_some(now));
	}

	/// Whether no client has received frames for [`DETACHED_ENCODER_RELEASE`].
	fn release_due(&self) -> bool {
		self.release_due_at(std::time::Instant::now(), DETACHED_ENCODER_RELEASE)
	}

	fn release_due_at(&self, now: std::time::Instant, timeout: std::time::Duration) -> bool {
		!self.wanted()
			&& self
				.unwanted_since
				.get()
				.is_some_and(|since| now.saturating_duration_since(since) >= timeout)
	}

	/// See [`crate::session::stream::MediaDemand::wakes`].
	fn wakes(&self) -> u64 {
		self.demand.wakes()
	}

	/// The receive of an encoding loop while no client receives frames: hand
	/// back a frame captured before the pause (so its buffers return at once),
	/// otherwise sleep until a command, demand change or stop wakes the loop
	/// (previously it woke every frame interval to look).
	fn wait_paused(
		&self,
		frame_rx: &crate::session::capture::admission::CaptureReceiver,
		wakes: u64,
	) -> Result<crate::session::capture::frame::ExportedFrame, std::sync::mpsc::RecvTimeoutError> {
		let drained = frame_rx.recv_timeout_if(std::time::Duration::ZERO, false);
		if !matches!(drained, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
			return drained;
		}
		self.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
		Err(std::sync::mpsc::RecvTimeoutError::Timeout)
	}

	/// A replay of the last produced frame (static-scene IDR, PyroWave resend)
	/// is allowed only once a fresh capture had `grace` to arrive after media
	/// resumed: the last frame may predate a detach.
	fn may_replay(&self, grace: std::time::Duration) -> bool {
		self.wanted() && self.wanted_since.get().is_some_and(|since| since.elapsed() >= grace)
	}
}

/// After a [`LoopExit::Release`], sleep until a client's epoch arrives (a
/// reset keeps `context`, a reconfiguration replaces it), refresh `demand`'s
/// attach grace window, and return the activation for the rebuilt encoder;
/// `None` when the session stops.
fn wait_for_epoch_activation(
	demand: &DemandTracker,
	context: &mut VideoStreamContext,
	reset_request_rx: &mut std::sync::mpsc::Receiver<EpochActivation>,
	reconfigure_rx: &std::sync::mpsc::Receiver<VideoReconfigureCommand>,
	stop_session_manager: &ShutdownManager<SessionShutdownReason>,
) -> Option<EpochActivation> {
	loop {
		let wakes = demand.wakes();
		if stop_session_manager.is_shutdown_triggered() {
			return None;
		}
		if let Ok(command) = reconfigure_rx.try_recv() {
			*context = command.context;
			demand.reset_attach_grace();
			return Some(EpochActivation {
				generation: command.generation,
				applied: command.applied,
			});
		}
		if let Ok(activation) = reset_request_rx.try_recv() {
			demand.reset_attach_grace();
			return Some(activation);
		}
		demand.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
	}
}

impl VideoPipelineInner {
	/// After a [`LoopExit::Release`], sleep until a client's epoch arrives (a
	/// reset keeps the context, a reconfiguration replaces it) and return its
	/// activation for the rebuilt encoder; `None` when the session stops.
	fn wait_for_next_epoch(
		&mut self,
		reset_request_rx: &mut std::sync::mpsc::Receiver<EpochActivation>,
		reconfigure_rx: &std::sync::mpsc::Receiver<VideoReconfigureCommand>,
		stop_session_manager: &ShutdownManager<SessionShutdownReason>,
	) -> Option<EpochActivation> {
		wait_for_epoch_activation(
			&self.demand,
			&mut self.context,
			reset_request_rx,
			reconfigure_rx,
			stop_session_manager,
		)
	}

	fn activate_reconfigured_epoch(
		&self,
		runtime: &tokio::runtime::Handle,
		packet_tx: &mpsc::Sender<VideoPacketMessage>,
		activation: Option<EpochActivation>,
	) -> Result<(), String> {
		let Some(EpochActivation { generation, applied }) = activation else {
			return Ok(());
		};
		self.rate_rx.activate(generation);
		let (ready, waiting) = tokio::sync::oneshot::channel();
		packet_tx
			.blocking_send(VideoPacketMessage::BeginEpoch {
				context: self.context.clone(),
				generation,
				ready,
			})
			.map_err(|_| "video packet channel closed during reconfiguration".to_string())?;
		if runtime.block_on(waiting).is_err() {
			let _ = applied.send(Err(()));
			return Err("video packet handler stopped during reconfiguration".to_string());
		}
		let _ = applied.send(Ok(()));
		Ok(())
	}

	#[allow(clippy::too_many_arguments)]
	fn run(
		mut self,
		runtime: tokio::runtime::Handle,
		frame_rx: crate::session::capture::admission::CaptureReceiver,
		packet_tx: mpsc::Sender<VideoPacketMessage>,
		idr_tx: broadcast::Sender<()>,
		mut idr_frame_request_rx: broadcast::Receiver<()>,
		mut invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		mut reset_request_rx: std::sync::mpsc::Receiver<EpochActivation>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		start: StartWaiter,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		reconfigure_rx: std::sync::mpsc::Receiver<VideoReconfigureCommand>,
	) {
		tracing::debug!("Starting video pipeline.");

		// Encoding waits for `StartB`, but reconnect commands must not: a client
		// can complete PLAY and disappear before sending it. Nothing has been
		// produced yet, so a reset or reconfiguration only records the context
		// and activates the transport epoch for its generation.
		loop {
			let wakes = self.demand.wakes();
			if stop_session_manager.is_shutdown_triggered() {
				tracing::debug!("Video pipeline stopped before start signal.");
				return;
			}
			if start.is_open() {
				break;
			}
			let mut activations = Vec::new();
			while let Ok(command) = reconfigure_rx.try_recv() {
				self.context = command.context;
				activations.push(EpochActivation {
					generation: command.generation,
					applied: command.applied,
				});
			}
			activations.extend(std::iter::from_fn(|| reset_request_rx.try_recv().ok()));
			for activation in activations {
				if let Err(error) = self.activate_reconfigured_epoch(&runtime, &packet_tx, Some(activation)) {
					tracing::error!(%error, "Video epoch activation before start failed");
					return;
				}
			}
			// StartB, reconfiguration, reset and stop all wake this.
			self.demand.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
		}

		let mut pending_applied: Option<EpochActivation> = None;
		loop {
			if stop_session_manager.is_shutdown_triggered() {
				if let Some(activation) = pending_applied.take() {
					let _ = activation.applied.send(Err(()));
				}
				break;
			}
			frame_rx.reset();
			self.demand.reset_attach_grace();
			let result = if self.context.format.codec == VideoCodec::PyroWave {
				self.run_pyrowave_encoding_loop(
					&frame_rx,
					packet_tx.clone(),
					&mut idr_frame_request_rx,
					&mut invalidate_request_rx,
					&mut reset_request_rx,
					&reconfigure_rx,
					stop_session_manager.clone(),
					hdr_metadata_tx.clone(),
					stats_tx.clone(),
					pending_applied.take(),
					&runtime,
				)
				.map_err(EncoderError::Runtime)
			} else {
				match self.create_encoder().map_err(EncoderError::Setup).and_then(|setup| {
					let converter = self.create_converter(&setup)?;
					Ok((setup.encoder, converter))
				}) {
					Ok((encoder, converter)) => self
						.run_encoding_loop(
							&runtime,
							&frame_rx,
							self.capture_context.clone(),
							encoder,
							converter,
							packet_tx.clone(),
							idr_tx.clone(),
							&mut idr_frame_request_rx,
							&mut invalidate_request_rx,
							&mut reset_request_rx,
							&reconfigure_rx,
							stop_session_manager.clone(),
							hdr_metadata_tx.clone(),
							stats_tx.clone(),
							pending_applied.take(),
						)
						.map_err(EncoderError::Runtime),
					Err(error) => Err(error),
				}
			};

			match result {
				Ok(LoopExit::Reconfigure(command)) => {
					self.context = command.context;
					pending_applied = Some(EpochActivation {
						generation: command.generation,
						applied: command.applied,
					});
				},
				Ok(LoopExit::Release) => {
					tracing::info!(
						detached_secs = DETACHED_ENCODER_RELEASE.as_secs(),
						"Released the video encoder while no client is attached"
					);
					// The next epoch (reset or reconfiguration) builds a new one.
					let Some(activation) =
						self.wait_for_next_epoch(&mut reset_request_rx, &reconfigure_rx, &stop_session_manager)
					else {
						break;
					};
					pending_applied = Some(activation);
				},
				Ok(LoopExit::Stop) => break,
				Err(error) => {
					if let Some(activation) = pending_applied.take() {
						let _ = activation.applied.send(Err(()));
					}
					tracing::error!(%error, "Video encoding loop failed");
					// Recorded before this thread's worker guard stops the session.
					if !stop_session_manager.is_shutdown_triggered() {
						self.stop_cause
							.record(encoder_stop_cause(self.context.format.codec, &error));
					}
					break;
				},
			}
		}

		tracing::debug!("Video pipeline stopped.");
	}

	/// Create the RGB-to-YCbCr converter for this epoch's encoder.
	///
	/// The only RGB-to-YCbCr path of the conventional codecs: preferably on the
	/// dedicated compute family, compositing late layers (cursor and
	/// notification), padding to the encoder's alignment and writing the
	/// layout its backend reads. A converter this GPU cannot run correctly
	/// fails the stream setup ([`EncoderError::ColorConversion`]).
	fn create_converter(&self, setup: &EncoderSetup) -> Result<InputConverter, EncoderError> {
		let ctx = &self.context;
		let (extent_width, extent_height) = setup.extent;
		let converter = InputConverter::new(
			self.capture_context.clone(),
			self.config.conversion_queue,
			(ctx.width, ctx.height),
			setup.extent,
			setup.convert,
			setup.row_alignment,
			if ctx.format.hdr {
				ColorSpace::Bt2020
			} else {
				ColorSpace::Bt709
			},
			ctx.format.range == ColorRange::Full,
		)
		.map(|mut converter| {
			converter.set_chroma_siting(chroma_siting_for(ctx.format));
			converter
		})
		.map_err(|error| match error {
			convert::ConverterError::Create(error) => {
				EncoderError::Setup(format!("Failed to create the YCbCr converter: {error}"))
			},
			convert::ConverterError::SelfCheck(failure) => EncoderError::ColorConversion(failure),
		})?;
		tracing::info!(
			async_compute = converter.async_compute,
			conversion_width = extent_width,
			conversion_height = extent_height,
			format = ?setup.convert,
			"Using RGB to YCbCr converter with late cursor composition"
		);
		Ok(converter)
	}

	/// The backend for this epoch's profile: the startup probe's choice, or,
	/// without one (benchmarks, tests), the preference's first backend that
	/// can encode it on the capture GPU.
	fn select_backend(&self) -> Result<EncoderBackend, String> {
		let format = self.context.format;
		let bit = crate::healthcheck::profile_bit(format)
			.ok_or_else(|| format!("{format:?} is not a conventional profile"))?;
		if let Some(backend) = self.config.encoder_table.get(bit) {
			return Ok(backend);
		}
		let codec = pixelforge_codec(format.codec)?;
		let mut reasons = Vec::new();
		for &backend in self.config.encoder.candidates() {
			let available = match backend {
				EncoderBackend::Vulkan => crate::healthcheck::probe_vulkan_capabilities(
					&self.capture_context,
					codec,
					format.chroma,
					format.bit_depth,
				),
				EncoderBackend::Vaapi => {
					vaapi::probe(&self.capture_context, format.codec, format.chroma, format.bit_depth)
				},
				EncoderBackend::Nvenc => {
					nvenc::probe(&self.capture_context, format.codec, format.chroma, format.bit_depth)
				},
			};
			match available {
				Ok(()) => return Ok(backend),
				Err(reason) => reasons.push(format!("{}: {reason}", backend.label())),
			}
		}
		Err(format!(
			"no encoder backend encodes this profile ({})",
			reasons.join("; ")
		))
	}

	/// Create the encoder for this epoch and describe the input it reads.
	fn create_encoder(&self) -> Result<EncoderSetup, String> {
		let ctx = &self.context;
		ctx.format.validate().map_err(str::to_string)?;
		let codec = pixelforge_codec(ctx.format.codec)?;
		let backend = self.select_backend()?;
		let color_description = color_description_for(ctx.format)?;
		let convert = backend
			.convert_format(ctx.format.chroma, ctx.format.bit_depth)
			.map_err(str::to_string)?;
		let native = backend::NativeFormat {
			codec: ctx.format.codec,
			chroma: ctx.format.chroma,
			bit_depth: ctx.format.bit_depth,
			width: ctx.width,
			height: ctx.height,
			fps: ctx.fps,
			bitrate: u32::try_from(ctx.bitrate).unwrap_or(u32::MAX),
			color: color_description,
		};
		let setup = match backend {
			EncoderBackend::Vulkan => self.create_vulkan_encoder(codec, convert, color_description)?,
			EncoderBackend::Vaapi => {
				let encoder = vaapi::VaapiEncoder::new(&self.capture_context, native)?;
				let (convert, extent) = encoder.conversion();
				EncoderSetup {
					encoder: ConventionalEncoder::Vaapi(encoder),
					convert,
					extent,
					row_alignment: 4,
				}
			},
			EncoderBackend::Nvenc => {
				let encoder = nvenc::NvencEncoder::new(&self.capture_context, native)?;
				let (convert, extent, row_alignment) = encoder.conversion();
				EncoderSetup {
					encoder: ConventionalEncoder::Nvenc(encoder),
					convert,
					extent,
					row_alignment,
				}
			},
		};
		tracing::info!(
			backend = backend.label(),
			codec = %ctx.format.codec,
			chroma = %ctx.format.chroma,
			bit_depth = ctx.format.bit_depth.bits(),
			"Encoding with {}",
			backend.label()
		);
		Ok(setup)
	}

	/// The Vulkan Video (Pixelforge) encoder for this epoch.
	fn create_vulkan_encoder(
		&self,
		codec: Codec,
		convert: ConvertFormat,
		color_description: ColorDescription,
	) -> Result<EncoderSetup, String> {
		let ctx = &self.context;
		// Reuse the compositor-verified device through every stream epoch.
		let context = self.capture_context.clone();
		// A compute-only capture context (no Vulkan Video encode) never
		// advertises Vulkan Video profiles; refuse before any video call.
		if let Some(reason) = context.encode_unsupported_reason(codec) {
			return Err(format!("{codec:?} cannot be encoded on this GPU: {reason}"));
		}

		let chroma_format = match ctx.format.chroma {
			ChromaFormat::Yuv420 => pixelforge::ChromaFormat::Yuv420,
			ChromaFormat::Yuv444 => pixelforge::ChromaFormat::Yuv444,
		};
		let bit_depth = match ctx.format.bit_depth {
			BitDepth::Eight => pixelforge::BitDepth::Eight,
			BitDepth::Ten => pixelforge::BitDepth::Ten,
		};

		// Create encode configuration. The bitrate is set once the profile's
		// limits are known.
		let config = match codec {
			Codec::H264 => EncodeConfig::h264(ctx.width, ctx.height),
			Codec::H265 => EncodeConfig::h265(ctx.width, ctx.height),
			Codec::AV1 => EncodeConfig::av1(ctx.width, ctx.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(chroma_format)
		.with_bit_depth(bit_depth)
		// The converter writes YUV in the stream's colour, so the encoder
		// converts nothing and signals the description as it is.
		.with_source(Source::Yuv)
		.with_color(StreamColor::Other(color_description))
		.with_frame_rate(ctx.fps, 1)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		// Each reference predicted from costs encode time (RADV H.264 takes
		// ~75% longer with two than with one); invalidation recovers from the
		// whole window either way.
		.with_active_reference_frames(1)
		// One frame of VBV, but never 0 ms for refresh rates above 1 kHz.
		.with_virtual_buffer_size_ms((1000 / ctx.fps).max(1))
		.with_initial_virtual_buffer_size_ms(0);

		// Pixelforge pads the coded extent up to the device minimum but keeps
		// the frame size, which drivers do not support below that minimum.
		let caps = pixelforge::EncoderCapabilities::query(&context, &config)
			.map_err(|e| format!("Failed to query encoder capabilities: {e}"))?;
		encode_caps::check_frame(&caps, codec, ctx.width, ctx.height)?;
		let requested_bitrate = ctx.bitrate as u64;
		let target_bitrate = encode_caps::cbr_target(&caps, codec, requested_bitrate)?;
		if u64::from(target_bitrate) < requested_bitrate {
			tracing::info!(
				requested_bps = ctx.bitrate,
				encoder_bps = target_bitrate,
				"Encoding at this GPU's maximum {codec:?} bitrate, below the requested bitrate"
			);
		}
		let config = config.with_rate_control(RateControl::Cbr {
			bitrate: target_bitrate,
		});
		if let Some(alignment) = caps.av1_coded_picture_alignment
			&& (!ctx.width.is_multiple_of(alignment.width.max(1))
				|| !ctx.height.is_multiple_of(alignment.height.max(1)))
		{
			tracing::info!(
				width = ctx.width,
				height = ctx.height,
				alignment_width = alignment.width,
				alignment_height = alignment.height,
				"AV1 frames are coded on this GPU's picture grid; the stream signals the requested size as the render size"
			);
		}

		let encoder = Encoder::new(context, config).map_err(|e| format!("Failed to create encoder: {e}"))?;
		let input = encoder.input_image_extent();
		let extent = convert::conversion_extent(codec, ctx.width, ctx.height)?;
		if extent.0 > input.width || extent.1 > input.height {
			return Err(format!(
				"conversion extent {}x{} exceeds the encoder input {}x{}",
				extent.0, extent.1, input.width, input.height
			));
		}
		Ok(EncoderSetup {
			encoder: ConventionalEncoder::Vulkan(backend::VulkanEncoder::new(encoder)),
			convert,
			extent,
			row_alignment: 4,
		})
	}

	#[allow(clippy::too_many_arguments)]
	fn run_pyrowave_encoding_loop(
		&self,
		frame_rx: &crate::session::capture::admission::CaptureReceiver,
		packet_tx: mpsc::Sender<VideoPacketMessage>,
		idr_frame_request_rx: &mut broadcast::Receiver<()>,
		invalidate_request_rx: &mut broadcast::Receiver<(u32, u32)>,
		reset_request_rx: &mut std::sync::mpsc::Receiver<EpochActivation>,
		reconfigure_rx: &std::sync::mpsc::Receiver<VideoReconfigureCommand>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		applied: Option<EpochActivation>,
		runtime: &tokio::runtime::Handle,
	) -> Result<LoopExit, String> {
		let ctx = &self.context;
		ctx.format.validate().map_err(str::to_string)?;
		let video_context = self.capture_context.clone();
		let mut encoder = PyroWaveEncoder::new(
			&video_context,
			ctx.format,
			ctx.width,
			ctx.height,
			ctx.bitrate,
			ctx.fps,
			self.config.pyrowave_queue,
		)?;
		encoder.set_sdr_content_as_sdr(ctx.pyrowave_sdr_as_sdr);
		// Until a frame says otherwise, assume the SDR desktop or launcher a
		// session starts on: announcing HDR first would switch a client that
		// presents by HDR mode into HDR and straight back at every start.
		let _ = hdr_metadata_tx.send(HdrModeState::new(encoder.encodes_as_hdr(FrameColorSpace::Srgb)));
		self.activate_reconfigured_epoch(runtime, &packet_tx, applied)?;
		// Start the 60s attach window once the encoder is ready and the epoch
		// is active, so slow encoder setup cannot consume the client's grace.
		self.demand.reset_attach_grace();
		let quality_reference_bytes =
			quality_reference_frame_bytes(ctx.width, ctx.height, ctx.format.chroma, ctx.format.bit_depth);
		let mut fec_controller = FecController::new(
			self.config.fec_mode,
			self.config.fec_percentage,
			self.config.fec_min_percentage,
			self.config.fec_max_percentage,
			true,
		);
		fec_controller.limit_max(super::link_budget::fec_ceiling(
			ctx.path_link_mbps(),
			ctx.packet_size,
			ctx.bitrate as u64,
			self.config.fec_max_percentage,
		));
		let link_bitrate = self.config.pyrowave_link_bitrate(ctx);
		// Automatic parity rides inside the bitrate: the consumer's controller
		// publishes its level, and the encoder's budget makes room for it.
		let mut parity_budget =
			EncoderBudget::new(self.config.fec_mode, fec_controller.percentage(), ctx.bitrate as u64);
		tracing::info!(
			codec = "PyroWave",
			dialect = ?ctx.pyrowave_dialect,
			gpu = encoder.device_name(),
			visible_width = ctx.width,
			visible_height = ctx.height,
			fps = ctx.fps,
			chroma = %ctx.format.chroma,
			bit_depth = ctx.format.bit_depth.bits(),
			hdr = ctx.format.hdr,
			requested_bitrate_bps = ctx.bitrate,
			maximum_frame_bytes = encoder.maximum_frame_bytes(),
			quality_reference_frame_bytes = quality_reference_bytes,
			effective_packet_size = ctx.packet_size,
			fec_mode = ?self.config.fec_mode,
			fec_min_percentage = self.config.fec_min_percentage,
			fec_max_percentage = self.config.fec_max_percentage,
			initial_fec_percentage = fec_controller.percentage(),
			host_link_mbps = ctx.link_mbps,
			client_link_mbps = ctx.client_link_mbps,
			pacing_link_mbps = ctx.pacing_link_mbps,
			link_bitrate_bps = ?link_bitrate,
			pyrowave_source = SOURCE_URL,
			pyrowave_revision = SOURCE_REVISION,
			pyrowave_patches = SOURCE_PATCHES,
			"Initialized zero-copy PyroWave encoder"
		);
		if encoder.maximum_frame_bytes().saturating_mul(4) < quality_reference_bytes.saturating_mul(3) {
			tracing::warn!(
				maximum_frame_bytes = encoder.maximum_frame_bytes(),
				quality_reference_frame_bytes = quality_reference_bytes,
				"Requested PyroWave bitrate provides a suspiciously low per-frame quality budget"
			);
		}
		// Automatic parity fits inside the bitrate (ParityBudget); fixed parity
		// rides on top of it.
		if !parity_budget.enabled() && fec_controller.percentage() >= 10 {
			let estimated_fec_bps = ctx.bitrate.saturating_mul(fec_controller.percentage() as usize) / 100;
			tracing::warn!(
				encoded_bitrate_bps = ctx.bitrate,
				estimated_fec_bitrate_bps = estimated_fec_bps,
				estimated_wire_bitrate_bps = ctx.bitrate.saturating_add(estimated_fec_bps),
				"PyroWave wire bandwidth substantially exceeds its encoded bitrate because of FEC (before remaining packet overhead)"
			);
		}

		// PyroWave composites layers inside its 1:1 scaler input fetch.
		let _overlay_support = OverlaySupport::declare(frame_rx, OverlayCaps::PIXELS.union(OverlayCaps::DMABUF));

		let mut packetizer =
			Packetizer::new(ctx.encrypt_video, self.keys_rx.clone()).with_fec_pool(self.fec_pool.clone());
		packetizer.set_pyrowave_dialect(ctx.pyrowave_dialect);
		packetizer.set_fec_layout(ctx.fec_layout);
		let shard_pool = packetizer.shard_pool();
		let mut fec_feedback_rx = self.fec_feedback_rx.clone();
		// Ignore any FEC report carried over from a previous pipeline or epoch.
		fec_feedback_rx.borrow_and_update();
		let link_fec_ceiling = |bitrate: u64| {
			super::link_budget::fec_ceiling(
				ctx.path_link_mbps(),
				ctx.packet_size,
				bitrate,
				self.config.fec_max_percentage,
			)
		};
		let mut frame_number = 0u32;
		let mut sequence_number = 0u32;
		let mut rtp_clock = super::rtp_clock::RtpClock::new();
		let mut last_fec_warning: Option<std::time::Instant> = None;

		let frame_interval = std::time::Duration::from_secs_f64(1.0 / ctx.fps as f64);
		let mut last_frame_time = std::time::Instant::now();
		let mut consecutive_slow_sends = 0u32;
		let mut last_slow_send_warning: Option<std::time::Instant> = None;
		// Frames admitted and not yet transport-complete (see
		// `DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT`). Capture admission itself ends
		// once a frame is encoded; these credits travel through packetization to
		// the sender and wake this thread when released.
		let credits = Arc::new(super::shard_batch::FrameCredits::new(pyrowave_credit_limit()));
		let network_queue = Arc::new(super::shard_batch::QueueDepth::default());
		// Each batch reports its completion here once. The credits bound the
		// number outstanding, so a send never finds the channel full.
		let (completion_tx, completion_rx) = std::sync::mpsc::sync_channel::<PyroWaveCompletion>(MAX_FRAMES_IN_FLIGHT);
		let (frame_ctx_tx, frame_ctx_rx) = mpsc::channel::<PyroWaveConsumerMessage>(MAX_FRAMES_IN_FLIGHT + 2);
		let consumer = ConsumerThread::spawn(
			runtime,
			"video-packetize",
			run_pyrowave_packet_consumer(
				frame_ctx_rx,
				packet_tx,
				stats_tx,
				completion_tx,
				credits.clone(),
				network_queue,
				packetizer,
				ctx.clone(),
				self.config.clone(),
			),
		)?;
		// Counts epochs, so a completion of an older epoch cannot apply a rate
		// staged in a newer one.
		let mut epoch = 0u64;
		let mut gpu_report_started = std::time::Instant::now();
		let mut gpu_window_frames = 0u64;
		let mut gpu_window_encodes = 0u64;
		let mut failures = FailurePolicy::default();
		// A requested replay of the last frame, kept until a frame is sent.
		let mut resend_last = false;
		// Imports were released for the current pause.
		let mut imports_released = false;
		// Suspend automatic FEC window decay while no client is attached so an
		// attaching client does not inherit 0% parity with zero delivery reports.
		let mut fec_paused = !self.demand.wanted();
		// A live bitrate installed in the encoder, applied once the first frame
		// encoded with it has been sent; tracked by rate_generation so a newer
		// rate never receives an older frame's completion.
		let mut rate_generation = 0u64;
		let mut pending_rate: Option<(u64, super::rate::PendingRate)> = None;
		let mut pending_rate_assigned = false;
		let mut pending_credit_waits = 0u64;
		let mut pending_credit_wait = std::time::Duration::ZERO;

		while !stop_session_manager.is_shutdown_triggered() {
			let wakes = self.demand.wakes();
			// Tells the compositor whether anyone watches (detached_frame_rate).
			frame_rx.set_delivering(self.demand.wanted());
			while let Ok(done) = completion_rx.try_recv() {
				if done.epoch == epoch
					&& let Some((staged_gen, _)) = &pending_rate
					&& done.rate_generation == Some(*staged_gen)
					&& let Some((_, rate)) = pending_rate.take()
				{
					pending_rate_assigned = false;
					rate.finish(
						super::rate::RateState::Applied,
						Some(u64::from(done.frame_number)),
						None,
					);
				}
				if done.send > frame_interval {
					consecutive_slow_sends = consecutive_slow_sends.saturating_add(1);
					if consecutive_slow_sends >= 30
						&& last_slow_send_warning
							.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(30))
					{
						tracing::warn!(
							send_us = duration_micros_u64(done.send),
							frame_budget_us = duration_micros_u64(frame_interval),
							"PyroWave send backpressure is consistently exceeding the frame budget"
						);
						last_slow_send_warning = Some(std::time::Instant::now());
					}
				} else {
					consecutive_slow_sends = 0;
				}
			}
			if let Some(mut rate) = self.rate_rx.take() {
				// A live rate change stays within the host's link, as the
				// negotiated rate does.
				let requested = (rate.requested() as usize).min(link_bitrate.unwrap_or(usize::MAX));
				match encoder.set_bitrate(requested, ctx.fps) {
					Ok(accepted) => {
						parity_budget.set_cap(accepted as u64);
						fec_controller.limit_max(link_fec_ceiling(accepted as u64));
						// Ordered ahead of the next batch, which is the first one
						// encoded with this budget.
						if send_blocking(&frame_ctx_tx, PyroWaveConsumerMessage::PacingBitrate(accepted as u64))
							.is_err()
						{
							return Err("video packet channel closed".to_string());
						}
						if let Some((_, old)) = pending_rate.take() {
							old.finish(super::rate::RateState::Superseded, None, None);
						}
						rate_generation = rate_generation.wrapping_add(1);
						rate.stage(u32::try_from(accepted).unwrap_or(u32::MAX));
						pending_rate = Some((rate_generation, rate));
						pending_rate_assigned = false;
					},
					Err(error) => rate.finish(super::rate::RateState::Failed, None, Some(error)),
				}
			}
			if let Ok(command) = reconfigure_rx.try_recv() {
				frame_rx.reset();
				drop(frame_ctx_tx);
				consumer.join()?;
				return Ok(LoopExit::Reconfigure(command));
			}
			while let Ok(activation) = reset_request_rx.try_recv() {
				frame_rx.reset();
				self.demand.reset_attach_grace();
				epoch += 1;
				frame_number = 0;
				sequence_number = 0;
				let reset_now = std::time::Instant::now();
				rtp_clock.reset(reset_now);
				fec_feedback_rx.borrow_and_update();
				fec_controller.limit_max(link_fec_ceiling(ctx.bitrate as u64));
				fec_controller.restart(reset_now);
				// The consumer orders BeginEpoch behind every batch of the old
				// epoch so those complete or discard before activating this one.
				send_blocking(&frame_ctx_tx, PyroWaveConsumerMessage::ResetCounters(activation))
					.map_err(|_| "video consumer stopped during resume".to_string())?;
				pending_rate = None;
				pending_rate_assigned = false;
				encoder.set_bitrate(ctx.bitrate, ctx.fps)?;
				parity_budget.restart(ctx.bitrate as u64);
				tracing::info!("Reset PyroWave counters and activated resumed video epoch");
				resend_last = true;
			}
			while matches!(
				idr_frame_request_rx.try_recv(),
				Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_))
			) {
				resend_last = true;
			}
			// PyroWave has no inter-frame references; loss reports require no
			// encoder-state invalidation. Drain the channel so it cannot lag.
			while invalidate_request_rx.try_recv().is_ok() {}
			if fec_feedback_rx.has_changed().unwrap_or(false) {
				fec_controller.observe(*fec_feedback_rx.borrow_and_update());
			}
			let fec_now = std::time::Instant::now();
			let demand_wanted = self.demand.wanted();
			if demand_wanted {
				if fec_paused {
					fec_controller.restart_window(fec_now);
					fec_paused = false;
				}
				fec_controller.tick(fec_now);
			} else {
				fec_paused = true;
			}
			parity_budget
				.level()
				.store(fec_controller.percentage(), Ordering::Relaxed);
			if let Some(video) = parity_budget.poll(fec_now) {
				match encoder.set_bitrate(usize::try_from(video).unwrap_or(usize::MAX), ctx.fps) {
					Ok(applied) => tracing::debug!(
						bitrate_bps = parity_budget.cap(),
						parity_percentage = parity_budget.percent(),
						video_bitrate_bps = applied,
						"Video budget leaves room for automatic FEC"
					),
					Err(error) => tracing::warn!(%error, "Cannot fit automatic FEC inside the video bitrate"),
				}
			}

			// No captures while no client can receive them (PERF-001), and no
			// client buffers held for them either.
			if !demand_wanted {
				if !imports_released {
					encoder.release_imports();
					imports_released = true;
				}
				// Release only once every encode and send has completed.
				if self.demand.release_due() && credits.outstanding() == 0 {
					drop(frame_ctx_tx);
					consumer.join()?;
					return Ok(LoopExit::Release);
				}
			} else {
				imports_released = false;
			}
			// While every credit is held, sleep until the sender releases one
			// rather than for a whole interval, so demand is raised as soon as
			// the oldest frame is sent and the capture lands on the next tick.
			let mut recv_timeout = frame_interval;
			if self.demand.wanted() && !credits.available() {
				let waited = std::time::Instant::now();
				if !credits.wait_available(frame_interval) {
					recv_timeout = frame_interval.saturating_sub(waited.elapsed());
				}
				pending_credit_waits += 1;
				pending_credit_wait = pending_credit_wait.saturating_add(waited.elapsed());
			}
			let received = if self.demand.wanted() {
				frame_rx.recv_timeout_if(recv_timeout, credits.available())
			} else {
				self.demand.wait_paused(frame_rx, wakes)
			};
			let received = match received {
				Ok(frame) => Some(frame),
				Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
				Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
			};
			if let Some(mut frame) = received {
				// Demand is raised only below the bound, but a capture claimed
				// before a replay took the last credit can still arrive. It is
				// released unencoded rather than exceed the bound.
				if !credits.available() {
					frame.consumed.store(true, Ordering::Release);
					continue;
				}
				let (credit, outstanding) = credits.take();
				if frame.has_overlays() && (frame.width != ctx.width || frame.height != ctx.height) {
					// Overlays are composited only into unscaled input. A capture
					// that raced an extent change is dropped rather than encoded
					// without its cursor; the next one is composited by GLES.
					frame.consumed.store(true, Ordering::Release);
					continue;
				}
				gpu_window_encodes += 1;
				resend_last = false;
				let received_at = std::time::Instant::now();
				let created_at = frame.created_at;
				let source_time = frame.source_time;
				let pacing_origin = frame.pacing_origin();
				let buffer_index = frame.buffer_index;
				let color_space = frame.color_space;
				let hdr_metadata = frame.hdr_metadata;
				let vrr_capture = frame.vrr_capture;
				let capture_origin = frame.origin;
				// A composited capture is handed over before its render finished.
				if let Err(error) = frame.wait_ready(RENDER_READY_BOUND) {
					let failure =
						EncodeFailure::new(EncodeStage::Import, Recovery::Terminal, SourceAccess::Unknown, error);
					apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
					continue;
				}
				let import_cache_len;
				let msg = {
					let mapped = match encoder.encode_mapped(&frame) {
						Ok(mapped) => mapped,
						Err(failure) => {
							// PyroWave has no inter-frame references: a dropped frame
							// needs no IDR, only the source release the failure allows.
							apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
							continue;
						},
					};
					failures.record_success();
					// get_mapped_raw_bitstream waited for the GPU fence, so the
					// compositor buffer is no longer referenced by PyroWave.
					frame.consumed.store(true, Ordering::Release);
					let assigned_rate = if let Some((staged_gen, _)) = &pending_rate
						&& !pending_rate_assigned
					{
						pending_rate_assigned = true;
						Some(*staged_gen)
					} else {
						None
					};
					let credit_waits = std::mem::take(&mut pending_credit_waits);
					let credit_wait = std::mem::take(&mut pending_credit_wait);
					let before_prepare = std::time::Instant::now();
					frame_number = frame_number.wrapping_add(1);
					let rtp_timestamp = rtp_clock.timestamp(source_time);
					let source_interval = rtp_clock.content_interval(source_time);
					let latency =
						(before_prepare.duration_since(created_at).as_micros() / 100).min(u16::MAX as u128) as u16;
					let is_browser = self.authorization_rx.borrow().browser().is_some();
					let mapped_import = mapped.import;
					let mapped_submit = mapped.submit;
					let mapped_wait = mapped.encode_wait;
					let encoded_bytes = mapped.total_bytes();
					let prepared_or_browser = if is_browser {
						Ok(Err(mapped.to_vec()))
					} else {
						prepare_pyrowave_mapped(
							&mapped,
							&shard_pool,
							ctx.pyrowave_dialect,
							ctx.fec_layout,
							ctx.encrypt_video,
							// Every PyroWave frame is intra-coded.
							FrameType::Key,
							ctx.packet_size,
							fec_controller.minimum_packets(ctx.minimum_fec_packets),
							fec_controller.percentage(),
							frame_number,
							&mut sequence_number,
							rtp_timestamp,
							latency,
							&mut last_fec_warning,
						)
						.map(Ok)
					};
					let encoded_at = std::time::Instant::now();
					let prepare_dur = encoded_at.duration_since(before_prepare);
					import_cache_len = encoder.import_cache_len();
					let target = PyroWavePacketTarget {
						created_at,
						source_time,
						pacing_origin,
						buffer_index,
						channel_wait: received_at.saturating_duration_since(created_at),
						vrr_capture,
						capture_origin,
						credit,
						outstanding,
						epoch,
						rate_generation: assigned_rate,
						import_cache_len,
					};
					match prepared_or_browser {
						Ok(Ok(prepared)) => PyroWaveConsumerMessage::Prepared(PyroWavePreparedFrame {
							prepared,
							frame_number,
							source_interval,
							encoded_bytes,
							import: mapped_import,
							submit: mapped_submit,
							encode_wait: mapped_wait,
							prepare_dur,
							encoded_at,
							credit_waits,
							credit_wait,
							target,
						}),
						Ok(Err(data)) => PyroWaveConsumerMessage::BrowserFrame(PyroWaveBrowserFrame {
							data,
							frame_number,
							source_interval,
							import: mapped_import,
							submit: mapped_submit,
							encode_wait: mapped_wait,
							encoded_at,
							credit_waits,
							credit_wait,
							target,
						}),
						Err(()) => return Err("failed to packetize PyroWave frame".to_string()),
					}
				};
				if ctx.format.hdr {
					// The client is told whether this frame is HDR10 or the
					// 10-bit sRGB SDR sent to a client that presents by HDR
					// mode. The mode travels on the control stream, apart
					// from the frame, so such a client may convert a frame
					// or two around a switch with the previous mode.
					let enabled = encoder.encodes_as_hdr(color_space);
					let state = HdrModeState {
						enabled,
						metadata: hdr_metadata.filter(|_| enabled),
					};
					let _ = hdr_metadata_tx.send_if_modified(|current| {
						if *current != state {
							if current.enabled != state.enabled {
								tracing::info!(
									"PyroWave content switched to {}",
									if enabled { "HDR (BT.2020/PQ)" } else { "SDR (sRGB)" }
								);
							}
							*current = state;
							true
						} else {
							false
						}
					});
				}
				last_frame_time = std::time::Instant::now();
				if send_blocking(&frame_ctx_tx, msg).is_err() {
					if stop_session_manager.is_shutdown_triggered() {
						break;
					}
					return Err("video consumer stopped".to_string());
				}
			} else if resend_last && credits.available() && self.demand.may_replay(2 * frame_interval) {
				resend_last = false;
				if !encoder.has_last_mapped() {
					continue;
				}
				let now = std::time::Instant::now();
				let (credit, outstanding) = credits.take();
				let credit_waits = std::mem::take(&mut pending_credit_waits);
				let credit_wait = std::mem::take(&mut pending_credit_wait);
				let import_cache_len = encoder.import_cache_len();
				let Some(mapped) = encoder.last_mapped() else {
					continue;
				};
				let before_prepare = std::time::Instant::now();
				frame_number = frame_number.wrapping_add(1);
				let rtp_timestamp = rtp_clock.timestamp(now);
				let latency = (before_prepare.duration_since(now).as_micros() / 100).min(u16::MAX as u128) as u16;
				let is_browser = self.authorization_rx.borrow().browser().is_some();
				let mapped_import = mapped.import;
				let mapped_submit = mapped.submit;
				let mapped_wait = mapped.encode_wait;
				let encoded_bytes = mapped.total_bytes();
				let prepared_or_browser = if is_browser {
					Ok(Err(mapped.to_vec()))
				} else {
					prepare_pyrowave_mapped(
						&mapped,
						&shard_pool,
						ctx.pyrowave_dialect,
						ctx.fec_layout,
						ctx.encrypt_video,
						FrameType::Key,
						ctx.packet_size,
						fec_controller.minimum_packets(ctx.minimum_fec_packets),
						fec_controller.percentage(),
						frame_number,
						&mut sequence_number,
						rtp_timestamp,
						latency,
						&mut last_fec_warning,
					)
					.map(Ok)
				};
				let encoded_at = std::time::Instant::now();
				let prepare_dur = encoded_at.duration_since(before_prepare);
				let target = PyroWavePacketTarget {
					created_at: now,
					source_time: now,
					pacing_origin: now,
					buffer_index: usize::MAX,
					channel_wait: std::time::Duration::ZERO,
					vrr_capture: false,
					capture_origin: CaptureOrigin::default(),
					credit,
					outstanding,
					epoch,
					rate_generation: None,
					import_cache_len,
				};
				let msg = match prepared_or_browser {
					Ok(Ok(prepared)) => PyroWaveConsumerMessage::Prepared(PyroWavePreparedFrame {
						prepared,
						frame_number,
						source_interval: std::time::Duration::ZERO,
						encoded_bytes,
						import: mapped_import,
						submit: mapped_submit,
						encode_wait: mapped_wait,
						prepare_dur,
						encoded_at,
						credit_waits,
						credit_wait,
						target,
					}),
					Ok(Err(data)) => PyroWaveConsumerMessage::BrowserFrame(PyroWaveBrowserFrame {
						data,
						frame_number,
						source_interval: std::time::Duration::ZERO,
						import: mapped_import,
						submit: mapped_submit,
						encode_wait: mapped_wait,
						encoded_at,
						credit_waits,
						credit_wait,
						target,
					}),
					Err(()) => return Err("failed to packetize PyroWave frame".to_string()),
				};
				if send_blocking(&frame_ctx_tx, msg).is_err() {
					if stop_session_manager.is_shutdown_triggered() {
						break;
					}
					return Err("video consumer stopped".to_string());
				}
			} else {
				if !self.demand.wanted() {
					// No client: captures are not requested, so none arrive.
					last_frame_time = std::time::Instant::now();
				} else if last_frame_time.elapsed() > std::time::Duration::from_secs(5) {
					tracing::warn!("No frames received for 5 seconds");
					last_frame_time = std::time::Instant::now();
				}
				continue;
			}

			gpu_window_frames += 1;
			if self.config.log_stats && gpu_report_started.elapsed() >= std::time::Duration::from_secs(5) {
				let seconds = gpu_report_started.elapsed().as_secs_f64();
				encoder.report_gpu_timings(gpu_window_encodes as f64 / seconds, gpu_window_frames as f64 / seconds);
				gpu_window_frames = 0;
				gpu_window_encodes = 0;
				gpu_report_started = std::time::Instant::now();
			}
		}
		drop(frame_ctx_tx);
		consumer.join()?;
		Ok(LoopExit::Stop)
	}

	#[allow(clippy::too_many_arguments)]
	fn run_encoding_loop(
		&self,
		runtime: &tokio::runtime::Handle,
		frame_rx: &crate::session::capture::admission::CaptureReceiver,
		context: VideoContext,
		mut encoder: ConventionalEncoder,
		mut input_converter: InputConverter,
		packet_tx: mpsc::Sender<VideoPacketMessage>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: &mut broadcast::Receiver<()>,
		invalidate_request_rx: &mut broadcast::Receiver<(u32, u32)>,
		reset_request_rx: &mut std::sync::mpsc::Receiver<EpochActivation>,
		reconfigure_rx: &std::sync::mpsc::Receiver<VideoReconfigureCommand>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		applied: Option<EpochActivation>,
	) -> Result<LoopExit, String> {
		let ctx = &self.context;
		let _ = hdr_metadata_tx.send(HdrModeState::new(ctx.format.hdr));
		self.activate_reconfigured_epoch(runtime, &packet_tx, applied)?;
		// Start the 60s attach window once the encoder is ready and the epoch
		// is active, so slow encoder setup cannot consume the client's grace.
		self.demand.reset_attach_grace();

		let mut packetizer =
			Packetizer::new(ctx.encrypt_video, self.keys_rx.clone()).with_fec_pool(self.fec_pool.clone());
		packetizer.set_pyrowave_dialect(ctx.pyrowave_dialect);

		// The encoder is asynchronous: each `encode()` returns a future that
		// resolves with that frame's packet once the GPU finishes. We hand each
		// future, together with its per-frame context, to a dedicated consumer
		// thread (in submission order via `frame_ctx_tx`) which awaits it and
		// packetizes/sends — so packets go out as soon as the GPU finishes,
		// independent of this loop's cadence.
		//
		// `in_flight` counts frames through network completion/discard.
		// The encoding thread reads it to decide when to request captures (see
		// `DEFAULT_FRAMES_IN_FLIGHT`); releasing a credit decrements it and wakes
		// this thread through `credit_wake`. The channel is sized above the
		// largest bound so it never actually blocks the producer — admission is
		// governed by the credit gate, not by the channel filling.
		let in_flight = Arc::new(AtomicUsize::new(0));
		let credit_limit = conventional_credit_limit();
		let credit_wake = Arc::new(super::shard_batch::CreditWake::default());
		let (frame_ctx_tx, frame_ctx_rx) = mpsc::channel::<ConsumerMessage>(MAX_FRAMES_IN_FLIGHT + 2);
		// Automatic parity rides inside the bitrate: the consumer's controller
		// publishes its level, and the encoder's budget makes room for it.
		let initial_parity = FecController::new(
			self.config.fec_mode,
			self.config.fec_percentage,
			self.config.fec_min_percentage,
			self.config.fec_max_percentage,
			false,
		)
		.percentage();
		let mut parity_budget = EncoderBudget::new(self.config.fec_mode, initial_parity, ctx.bitrate as u64);
		let consumer = ConsumerThread::spawn(runtime, "video-packetize", {
			let ctx = self.context.clone();
			let config = self.config.clone();
			let parity_level = parity_budget.level();
			let fec_feedback_rx = self.fec_feedback_rx.clone();
			let authorization_rx = self.authorization_rx.clone();
			let in_flight = in_flight.clone();
			let packet_buffer_pool = encoder.packet_buffer_pool();
			// Dedicated OS thread so CPU-bound packetization/FEC never blocks a
			// Tokio worker or invokes `block_in_place` (which spawns extra workers).
			run_packet_consumer(
				frame_ctx_rx,
				packet_tx,
				stats_tx,
				in_flight,
				idr_tx.clone(),
				packetizer,
				ctx,
				config,
				fec_feedback_rx,
				authorization_rx,
				parity_level,
				packet_buffer_pool,
			)
		})?;

		// Recovery policy and bounded diagnostics for frame failures.
		let mut failures = FailurePolicy::default();

		// Rate-limits the drop-to-catch-up warning.
		let mut last_drop_warn: Option<std::time::Instant> = None;

		let _overlay_support = OverlaySupport::declare(frame_rx, OverlayCaps::PIXELS.union(OverlayCaps::DMABUF));
		let mut convert_window = convert::ConvertWindow::default();

		// Encoding loop - receives frames from compositor.
		let frame_interval = std::time::Duration::from_secs_f64(1.0 / ctx.fps as f64);
		let mut last_frame_time = std::time::Instant::now();

		// Zero-copy import of each captured frame into the encoders' device.
		let importer = DmaBufImporter::new(context.clone());

		// Whether at least one frame has been encoded (for IDR re-encode).
		let mut has_encoded = false;
		// Whether the converter output holds the latest frame, for static recovery.
		let mut last_output = false;
		// A requested IDR not yet submitted. Persistent across iterations so a
		// recovery that cannot be admitted yet (network credits) is retried.
		let mut pending_idr = false;
		// An invalidation recovered and its recovery frame isn't submitted yet:
		// the client drops every frame until it arrives, so a static screen
		// re-encodes the last frame.
		let mut pending_replay = false;
		// The last invalidation answered, for `covered_by`.
		let mut last_invalidation: Option<(u64, u64)> = None;

		// Reference frame invalidation maps the client's frame indices (what the
		// packet consumer stamps into outgoing packets) to pixelforge's display
		// order (`pts`). The consumer numbers successfully-sent frames from 1
		// within an epoch, and pixelforge's display order increments once per
		// submitted frame, so within an epoch:
		//     display_order = frame_number_base + (client_frame_index - 1).
		// `submitted_count` is the display order the next submitted frame will
		// carry; `frame_number_base` is the display order of the first frame of
		// the current epoch and advances on reset (which restarts the consumer's
		// numbering). A rare readback drop can skew this by a frame, which at
		// worst over-invalidates into a (safe) IDR.
		let mut installed_rate = encoder
			.set_bitrate(ctx.bitrate.try_into().map_err(|_| "bitrate exceeds u32")?)
			.map_err(|e| e.to_string())?;
		parity_budget.set_cap(u64::from(installed_rate));
		let mut pending_rate: Option<super::rate::PendingRate> = None;
		let mut submitted_count: u64 = 0;
		let mut frame_number_base: u64 = 0;

		// Track the last HDR mode state sent to the control stream.
		// Pacing of the last captured frame, reported for replays of it.
		let mut last_vrr_capture = false;
		let mut last_capture_origin = CaptureOrigin::default();
		let mut last_hdr_state = HdrModeState {
			enabled: ctx.format.hdr,
			metadata: None,
		};
		let mut metadata_refresh = hdr_sei::MetadataRefresh::default();

		// Track the encoder's current VUI color description, initialized
		// to match what the encoder was created with. When the required
		// color_desc differs, we call set_color_description() to update
		// the SPS/sequence header.
		let mut encoder_color_desc: Option<ColorDescription> = Some(color_description_for(ctx.format)?);

		while !stop_session_manager.is_shutdown_triggered() {
			let wakes = self.demand.wakes();
			// Tells the compositor whether anyone watches (detached_frame_rate).
			frame_rx.set_delivering(self.demand.wanted());
			if let Ok(command) = reconfigure_rx.try_recv() {
				self.rate_rx.activate(command.generation);
				frame_rx.reset();
				// Exit through the flush/drain barrier below. It guarantees every
				// packet from the old encoder epoch is consumed before activation.
				if let Err(e) = encoder.flush() {
					tracing::warn!("Failed to flush encoder during reconfiguration: {e}");
				}
				drop(frame_ctx_tx);
				consumer.join()?;
				return Ok(LoopExit::Reconfigure(command));
			}

			// Drain any pending stream-reset requests (client reconnect/resume).
			//
			// Moonlight starts every (re)connected session with its frame counter at 1
			// and waits for an IDR. Because we keep the pipeline running across a resume,
			// `frame_number` keeps climbing, so a reconnecting client would see the first
			// frame's index as a huge jump from its expected 1 — counted as ~100% frame
			// loss within its sampling window, which immediately trips CONN_STATUS_POOR
			// ("Your network connection isn't performing well"). Reset the frame and RTP
			// sequence counters and force an IDR so the resumed client sees a clean stream
			// starting from frame 1.
			while let Ok(activation) = reset_request_rx.try_recv() {
				tracing::info!("Resetting video frame counter for resumed client and forcing IDR.");
				frame_rx.reset();
				self.demand.reset_attach_grace();
				let activation_generation = activation.generation;
				// The consumer orders activation after every old encoder future/batch.
				send_blocking(&frame_ctx_tx, ConsumerMessage::ResetCounters(activation))
					.map_err(|_| "video consumer stopped during resume".to_string())?;
				self.rate_rx.activate(activation_generation);
				pending_rate = None;
				installed_rate = encoder
					.set_bitrate(ctx.bitrate.try_into().map_err(|_| "bitrate exceeds u32")?)
					.map_err(|e| e.to_string())?;
				parity_budget.restart(u64::from(installed_rate));
				submitted_count = encoder.next_display_order();
				frame_number_base = submitted_count;
				last_invalidation = None;
				pending_replay = false;
				encoder.request_idr();
				pending_idr = true;
			}

			if let Some(mut rate) = self.rate_rx.take() {
				match encoder.set_bitrate(rate.requested()) {
					Ok(accepted) => {
						if let Some(old) = pending_rate.take() {
							old.finish(super::rate::RateState::Superseded, None, None);
						}
						rate.stage(accepted);
						pending_rate = Some(rate);
						parity_budget.set_cap(u64::from(accepted));
						if send_blocking(&frame_ctx_tx, ConsumerMessage::PacingBitrate(u64::from(accepted))).is_err() {
							return Err("video packet channel closed".to_string());
						}
					},
					Err(error) => rate.finish(super::rate::RateState::Failed, None, Some(error.to_string())),
				}
			}
			// The rate reported to the client stays the stream's bitrate; only
			// the encoder's share of it makes room for automatic parity.
			if let Some(video) = parity_budget.poll(std::time::Instant::now()) {
				match encoder.set_bitrate(u32::try_from(video).unwrap_or(u32::MAX)) {
					Ok(applied) => tracing::debug!(
						bitrate_bps = parity_budget.cap(),
						parity_percentage = parity_budget.percent(),
						video_bitrate_bps = applied,
						"Video budget leaves room for automatic FEC"
					),
					Err(error) => tracing::warn!(%error, "Cannot fit automatic FEC inside the video bitrate"),
				}
			}

			// Drain any pending IDR requests.
			loop {
				match idr_frame_request_rx.try_recv() {
					Ok(()) => {
						tracing::debug!("IDR frame requested");
						encoder.request_idr();
						pending_idr = true;
					},
					Err(broadcast::error::TryRecvError::Lagged(n)) => {
						tracing::debug!("IDR frame channel lagged by {n} messages.");
						encoder.request_idr();
						pending_idr = true;
					},
					Err(broadcast::error::TryRecvError::Closed | broadcast::error::TryRecvError::Empty) => break,
				}
			}

			// Drain any pending reference-frame-invalidation requests. Each takes
			// effect on the next submitted frame, which then predicts from a
			// surviving reference instead of forcing an IDR (the encoder still
			// falls back to an IDR when no reference survives).
			loop {
				match invalidate_request_rx.try_recv() {
					Ok((first, last)) => {
						// Ambiguous wrapped/future indices cannot establish a safe
						// parent. A fresh IDR is also safe after rare readback drops.
						if first == 0 || first > last || submitted_count - frame_number_base >= u64::from(u32::MAX) {
							encoder.request_idr();
							pending_idr = true;
							continue;
						}
						let first_display_order = frame_number_base + (first.max(1) as u64 - 1);
						let last_display_order = frame_number_base + (last.max(1) as u64 - 1);
						if covered_by(last_invalidation, first_display_order, last_display_order) {
							tracing::trace!(
								"Skipping reference frame invalidation from client frame {first}, already answered"
							);
							continue;
						}
						tracing::debug!(
							"Reference frame invalidation requested from client frame {first} (display order {first_display_order})"
						);
						// The encoder falls back to an IDR when no reference from
						// before the loss is left.
						if encoder.invalidate_reference_frames(first_display_order) {
							pending_replay = true;
						} else {
							pending_idr = true;
						}
						last_invalidation = Some((first_display_order, submitted_count));
					},
					Err(broadcast::error::TryRecvError::Lagged(n)) => {
						// Missed some loss reports; force an IDR to be safe.
						tracing::debug!("Invalidation channel lagged by {n} messages; forcing IDR.");
						encoder.request_idr();
						pending_idr = true;
					},
					Err(broadcast::error::TryRecvError::Closed | broadcast::error::TryRecvError::Empty) => break,
				}
			}

			// Release the encoder of a long-detached client once nothing is in
			// flight, through the same drain as a reconfiguration.
			if self.demand.release_due() && in_flight.load(Ordering::Acquire) == 0 {
				if let Err(e) = encoder.flush() {
					tracing::warn!("Failed to flush encoder before releasing it: {e}");
				}
				drop(frame_ctx_tx);
				consumer.join()?;
				return Ok(LoopExit::Release);
			}

			// Try to receive a frame from compositor (with timeout).
			// No captures while no client can receive them (PERF-001).
			//
			// While every credit is held, sleep until one is released rather than
			// for a whole interval: demand is then raised as soon as the oldest
			// frame completes, and the capture lands on the next refresh tick.
			let mut recv_timeout = frame_interval;
			if self.demand.wanted() && !conventional_can_admit(&in_flight, credit_limit) {
				let waited = std::time::Instant::now();
				if !credit_wake.wait_below(&in_flight, credit_limit, frame_interval) {
					recv_timeout = frame_interval.saturating_sub(waited.elapsed());
				}
			}
			let received = if self.demand.wanted() {
				frame_rx.recv_timeout_if(recv_timeout, conventional_can_admit(&in_flight, credit_limit))
			} else {
				self.demand.wait_paused(frame_rx, wakes)
			};
			let received_frame = match received {
				Ok(frame) => Some(frame),
				Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
					// No frame received within timeout.
					// If we have a pending IDR request and have encoded before,
					// re-encode the static scene from the latest converted frame
					// (see `encode_static_recovery`).
					if (pending_idr || pending_replay || pending_rate.is_some())
						&& has_encoded
						&& last_output
						&& conventional_can_admit(&in_flight, credit_limit)
						&& self.demand.may_replay(2 * frame_interval)
					{
						tracing::debug!("Re-encoding last frame for pending recovery or rate control (no re-import)");
						// A replay has no new source frame; timestamp the submission now.
						let now = std::time::Instant::now();
						let restore = |_: &mut ConventionalEncoder, target: Target| -> Result<(), EncodeError> {
							match input_converter.copy_last_output(target) {
								Ok(true) => Ok(()),
								Ok(false) => Err(EncodeError::native("no converted frame to recover from")),
								Err(e) => Err(conversion_error(e)),
							}
						};
						let encoded_order = encoder.next_display_order();
						match encode_static_recovery(&mut encoder, restore) {
							Ok(future) => {
								pending_idr = false;
								let recovers_invalidation = std::mem::take(&mut pending_replay);
								let submitted_at = std::time::Instant::now();
								let inject_hdr = encoder_color_desc.is_some_and(|desc| desc.is_hdr());
								let frame_context = FrameContext {
									created_at: now,
									// A replay shows the old content again now.
									source_time: now,
									new_content: false,
									vrr_capture: last_vrr_capture,
									capture_origin: last_capture_origin,
									channel_wait: std::time::Duration::ZERO,
									import: std::time::Duration::ZERO,
									convert: std::time::Duration::ZERO,
									slot_wait: std::time::Duration::ZERO,
									outstanding: 0,
									submit: submitted_at.duration_since(now),
									submitted_at,
									inject_hdr,
									recovers_invalidation,
									hdr_metadata: last_hdr_state.metadata,
									buffer_index: usize::MAX,
								};
								// Count this frame in flight; the consumer decrements when done.
								let outstanding = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
								if let Some(rate) = pending_rate.take() {
									installed_rate = rate.accepted();
									rate.finish(super::rate::RateState::Applied, Some(encoded_order), None);
								}
								submitted_count = encoder.next_display_order();
								let _ = send_blocking(
									&frame_ctx_tx,
									ConsumerMessage::Frame(
										FrameContext {
											outstanding: outstanding.min(u8::MAX as usize) as u8,
											..frame_context
										},
										future,
										InFlightGuard::with_wake(in_flight.clone(), credit_wake.clone()),
									),
								);
							},
							Err(e) => {
								if let Some(rate) = pending_rate.take() {
									rate.finish(super::rate::RateState::Failed, None, Some(e.to_string()));
									encoder.set_bitrate(installed_rate).map_err(|error| error.to_string())?;
									parity_budget.set_cap(u64::from(installed_rate));
								}
								// The IDR stays pending and is retried on the next frame.
								apply_failure(&mut failures, &encoder_failure(EncodeStage::Submit, &e), None)?;
							},
						}
					}
					if !self.demand.wanted() {
						// No client: captures are not requested, so none arrive.
						last_frame_time = std::time::Instant::now();
					} else if !pending_idr && last_frame_time.elapsed() > std::time::Duration::from_secs(5) {
						tracing::warn!("No frames received for 5 seconds");
						last_frame_time = std::time::Instant::now();
					}
					None
				},
				Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
					tracing::debug!("Frame channel disconnected - compositor stopped");
					break;
				},
			};

			if let Some(mut frame) = received_frame {
				// Drop-to-catch-up: if the consumer (packetize/network-send) is too
				// far behind, skip this capture *before* encoding it so the stream
				// stays realtime instead of accumulating latency. Dropping pre-encode
				// keeps the encoded P-frame chain valid (a skipped frame never enters
				// the encoder's reference state). IDR replay also waits for a
				// credit so recovery cannot create an unbounded hidden queue.
				if !conventional_can_admit(&in_flight, credit_limit) {
					if last_drop_warn.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
						tracing::warn!(
							encoder_in_flight = in_flight.load(Ordering::Relaxed),
							consumer_queue = frame_ctx_tx.max_capacity() - frame_ctx_tx.capacity(),
							"Video encode backpressure: packet consumer is behind; dropping captured \
							 frames before encode to stay realtime."
						);
						last_drop_warn = Some(std::time::Instant::now());
					}
					frame.consumed.store(true, Ordering::Release);
					continue;
				}

				let t1_received = std::time::Instant::now();
				// A composited capture is handed over before its render finished.
				if let Err(error) = frame.wait_ready(RENDER_READY_BOUND) {
					let failure =
						EncodeFailure::new(EncodeStage::Import, Recovery::Terminal, SourceAccess::Unknown, error);
					apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
					continue;
				}

				tracing::trace!(
					"Received frame: format=0x{:08X}, modifier={:#x}, {}x{}, planes={}",
					frame.format,
					frame.modifier,
					frame.width,
					frame.height,
					frame.planes().len()
				);

				// Build DmaBufPlane array from ExportedFrame planes. The raw fds are
				// borrowed from the frame's source lease, which `frame` holds for
				// the rest of this iteration; the importer duplicates what it keeps.
				let mut planes_buf = [DmaBufPlane {
					fd: 0,
					offset: 0,
					stride: 0,
					modifier: 0,
				}; MAX_PLANES];
				let plane_count = frame.planes().len().min(MAX_PLANES);
				for (i, p) in frame.planes().take(MAX_PLANES).enumerate() {
					planes_buf[i] = DmaBufPlane {
						fd: p.fd.as_raw_fd(),
						offset: p.offset,
						stride: p.stride,
						modifier: frame.modifier,
					};
				}
				let planes = &planes_buf[..plane_count];
				if planes.is_empty() {
					let failure = EncodeFailure::new(
						EncodeStage::Import,
						Recovery::DropFrame,
						SourceAccess::NotSubmitted,
						"compositor exported a DMA-BUF without planes",
					);
					apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
					continue;
				}

				// Vulkan format of the frame's DRM fourcc.
				let import_vk_format = match drm_fourcc_to_vk(frame.format) {
					Ok(format) => format,
					Err(e) => {
						let failure =
							EncodeFailure::new(EncodeStage::Import, Recovery::DropFrame, SourceAccess::NotSubmitted, e);
						apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
						continue;
					},
				};

				// Imported for this conversion only (see `DmaBufImporter`).
				let source_import = match importer.import(frame.width, frame.height, import_vk_format, planes) {
					Ok(import) => import,
					Err(e) => {
						let failure = EncodeFailure::new(
							EncodeStage::Import,
							Recovery::DropFrame,
							SourceAccess::NotSubmitted,
							format!("failed to import DMA-BUF: {e}"),
						);
						apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
						continue;
					},
				};
				// A fresh import is in UNDEFINED layout and owned by the foreign
				// producer; the conversion acquires it.

				let t2_imported = std::time::Instant::now();

				// Select the per-frame conversion. In HDR mode the encoder VUI
				// also follows the frame: SDR frames are encoded as sRGB and HDR
				// frames as BT.2020+PQ, with dynamic VUI switching in the
				// encoder. Gamma 2.2 frames are re-encoded as the sRGB the
				// stream signals, in SDR and HDR sessions alike.
				let full_range = ctx.format.range == ColorRange::Full;
				let (frame_space, frame_white_nits) = if ctx.format.hdr {
					let frame_cs = frame.color_space;
					// `sdr_white_nits` only matters for the scRGB path: per IEC 61966-2-2,
					// scRGB 1.0 == 80 cd/m². The other paths ignore it.
					let (cs, color_desc, sdr_white_nits) = match frame_cs {
						FrameColorSpace::Srgb => {
							(ColorSpace::Bt709, ColorDescription::srgb(), BT2408_SDR_REFERENCE_NITS)
						},
						FrameColorSpace::Gamma22 => (
							ColorSpace::Gamma22ToSrgb,
							ColorDescription::srgb(),
							BT2408_SDR_REFERENCE_NITS,
						),
						FrameColorSpace::Bt1886 => (
							ColorSpace::Bt1886ToSrgb,
							ColorDescription::srgb(),
							BT2408_SDR_REFERENCE_NITS,
						),
						FrameColorSpace::Bt2020Pq => (
							ColorSpace::Bt2020,
							ColorDescription::bt2020_pq(),
							BT2408_SDR_REFERENCE_NITS,
						),
						FrameColorSpace::ScrgbLinear => (
							ColorSpace::Bt709LinearToBt2020Pq,
							ColorDescription::bt2020_pq(),
							SCRGB_REFERENCE_WHITE_NITS,
						),
					};
					let color_desc = signaled(color_desc, ctx.format);

					// Switch encoder VUI first. The converter's color space is
					// updated below only after the encoder accepted the switch,
					// so it stays in sync with the encoder's VUI.
					if encoder_color_desc != Some(color_desc) {
						tracing::debug!(
							"Switching encoder color description to {color_desc:?} (frame_cs: {frame_cs:?})"
						);
						match encoder.set_color_description(color_desc) {
							Ok(()) => encoder_color_desc = Some(color_desc),
							Err(e) => return Err(format!("Failed to update encoder color description: {e}")),
						}
					}
					(cs, sdr_white_nits)
				} else {
					// SDR sessions keep the sRGB VUI; the compositor composes
					// HDR-declared surfaces before they reach an SDR stream.
					let cs = match frame.color_space {
						FrameColorSpace::Gamma22 => ColorSpace::Gamma22ToSrgb,
						FrameColorSpace::Bt1886 => ColorSpace::Bt1886ToSrgb,
						_ => ColorSpace::Bt709,
					};
					(cs, BT2408_SDR_REFERENCE_NITS)
				};
				input_converter.set_color(frame_space, full_range, frame_white_nits);

				// DMA-BUF layers are imported for this conversion like the source.
				let mut layer_imports: [Option<DmaBufImport>; MAX_OVERLAYS] = Default::default();
				let mut import_failed = None;
				for (slot, layer) in frame.overlays.iter().enumerate() {
					if let Some(FrameOverlay {
						content: OverlayContent::Dmabuf { dmabuf, .. },
						..
					}) = layer
					{
						match import_overlay(&importer, dmabuf) {
							Ok(import) => layer_imports[slot] = Some(import),
							Err(e) => import_failed = Some(e),
						}
					}
				}
				if let Some(e) = import_failed {
					let failure = EncodeFailure::new(
						EncodeStage::Import,
						Recovery::DropFrame,
						SourceAccess::NotSubmitted,
						format!("failed to import overlay DMA-BUF: {e}"),
					);
					apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
					continue;
				}
				let layers: convert::Layers<'_> = std::array::from_fn(|slot| {
					let layer = frame.overlays[slot].as_ref()?;
					let input = match &layer.content {
						OverlayContent::Pixels(image) => convert::LayerInput::Pixels(image),
						OverlayContent::Dmabuf { dmabuf, opaque } => {
							let import = layer_imports[slot].as_ref()?;
							convert::LayerInput::Imported {
								import,
								// Known: the import above accepted it.
								format: drm_fourcc_to_vk(
									smithay::backend::allocator::Buffer::format(dmabuf).code as u32,
								)
								.ok()?,
								first_use: true,
								opaque: *opaque,
							}
						},
					};
					Some(convert::Layer {
						input,
						x: layer.x,
						y: layer.y,
						width: layer.width(),
						height: layer.height(),
						opacity: layer.opacity,
					})
				});
				// Blocks until the readback of the frame submitted earlier into
				// this slot has freed it (the encoder's pipeline depth).
				let t_slot = std::time::Instant::now();
				let target = match encoder.input_target() {
					Ok(target) => target,
					Err(e) => {
						let failure = EncodeFailure::new(
							EncodeStage::Submit,
							if e.device_lost() {
								Recovery::Terminal
							} else {
								Recovery::RequestIdr
							},
							SourceAccess::NotSubmitted,
							format!("no encoder input available: {e}"),
						);
						if apply_failure(&mut failures, &failure, Some(&frame.consumed))? == Recovery::RequestIdr {
							encoder.request_idr();
							pending_idr = true;
						}
						continue;
					},
				};
				let slot_wait = t_slot.elapsed();

				// Forward HDR mode state changes to the control stream before
				// submitting the encode, so a metadata-triggered IDR request
				// takes effect on this frame even when encode chains directly
				// onto the converter's GPU timeline semaphore.
				let mut metadata_key_frame = false;
				let hdr_metadata_snapshot = if ctx.format.hdr {
					let hdr_enabled = encoder_color_desc.is_some_and(|desc| desc.is_hdr());
					let new_state = HdrModeState {
						enabled: hdr_enabled,
						metadata: frame.hdr_metadata,
					};
					// Metadata-only changes keep the PQ color description, so
					// nothing else makes the next frame a key frame carrying it.
					if hdr_enabled {
						let changed = last_hdr_state.enabled && new_state.metadata != last_hdr_state.metadata;
						if metadata_refresh.due(changed, t2_imported) {
							tracing::debug!("HDR metadata changed; encoding a key frame to carry it");
							encoder.request_idr();
							pending_idr = true;
							metadata_key_frame = true;
						}
					} else {
						metadata_refresh.cancel();
					}
					if new_state != last_hdr_state {
						if new_state.enabled {
							match new_state.metadata {
								Some(m) => tracing::info!(
									max_cll = ?m.max_cll,
									max_fall = ?m.max_fall,
									mastering_peak_nits = ?m.mastering.map(|d| d.max_luminance / 10_000),
									"Content switched to HDR (BT.2020/PQ)"
								),
								None => tracing::info!("Content switched to HDR (BT.2020/PQ)"),
							}
						} else {
							tracing::info!("Content switched to SDR (sRGB)");
						}
						last_hdr_state = new_state.clone();
						let _ = hdr_metadata_tx.send(new_state);
					}
					last_hdr_state.metadata
				} else {
					last_hdr_state.metadata
				};

				// Chain Vulkan Video encode directly onto the converter's
				// timeline semaphore so VCN starts as soon as compute finishes
				// on the GPU, then wait for conversion's fence immediately to
				// release the source DMA-BUF and drop its import without extra
				// buffer hold time or implicit-sync stalls.
				let encoded_order = encoder.next_display_order();
				let (converted, encode_result, convert_dur, submit_dur, t_submitted) = if encoder.supports_gpu_chain() {
					let t_conv_start = std::time::Instant::now();
					match input_converter.submit_convert(
						&source_import,
						import_vk_format,
						true,
						frame.scale_to_stream,
						&layers,
						target,
					) {
						Ok(convert_done) => {
							let t_sub_start = std::time::Instant::now();
							let encode_result = encoder.encode_after(target, &[convert_done]);
							let t_sub_end = std::time::Instant::now();
							// Always wait on the converter's fence before touching
							// `source_import`, `layer_imports`, or `frame.consumed`.
							let finished = input_converter
								.finish_convert()
								.map(|outcome| {
									convert_window.record(outcome.gpu_ns, frame.has_overlays());
								})
								.map_err(conversion_error);
							let t_conv_end = std::time::Instant::now();
							let submit_dur = t_sub_end.duration_since(t_sub_start);
							let convert_dur = t_conv_end.duration_since(t_conv_start).saturating_sub(submit_dur);
							(finished, Some(encode_result), convert_dur, submit_dur, t_conv_end)
						},
						Err(e) => (
							Err(conversion_error(e)),
							None,
							t_conv_start.elapsed(),
							std::time::Duration::ZERO,
							std::time::Instant::now(),
						),
					}
				} else {
					let t_conv_start = std::time::Instant::now();
					let converted = input_converter
						.convert(
							&source_import,
							import_vk_format,
							true,
							frame.scale_to_stream,
							&layers,
							target,
						)
						.map(|outcome| {
							convert_window.record(outcome.gpu_ns, frame.has_overlays());
						})
						.map_err(conversion_error);
					let t_conv_end = std::time::Instant::now();
					(
						converted,
						None,
						t_conv_end.duration_since(t_conv_start),
						std::time::Duration::ZERO,
						t_conv_end,
					)
				};

				if converted.is_err() {
					last_output = false;
				}
				if let Err(e) = converted {
					// If an encode was chained onto a failed/stalled conversion,
					// drop its future here and establish GPU completion before
					// releasing the source buffer.
					drop(encode_result);
					let failure = if e.device_lost() {
						EncodeFailure::new(
							EncodeStage::Convert,
							Recovery::Terminal,
							SourceAccess::Unknown,
							format!("GPU color conversion failed: {e}"),
						)
					} else {
						// vkDeviceWaitIdle needs host access to every queue of the device to be
						// externally synchronized; the encoder's readback thread may be
						// submitting, so hold all of Pixelforge's queue locks for the wait.
						let _queues = context.lock_all_queues();
						// SAFETY: idle wait on this pipeline's own device, with every queue locked.
						match unsafe { context.device().device_wait_idle() } {
							Ok(()) => EncodeFailure::new(
								EncodeStage::Convert,
								Recovery::DropFrame,
								SourceAccess::Completed,
								format!("GPU color conversion failed: {e}"),
							),
							Err(wait) => EncodeFailure::new(
								EncodeStage::Wait,
								Recovery::Terminal,
								SourceAccess::Unknown,
								format!(
									"GPU color conversion failed ({e}) and its completion could not be established: {wait}"
								),
							),
						}
					};
					apply_failure(&mut failures, &failure, Some(&frame.consumed))?;
					continue;
				}
				if self.config.log_stats {
					convert_window.maybe_log(input_converter.async_compute);
				}

				// The DMA-BUF content has been read into the encoder's input
				// image — signal the compositor that this GBM buffer is free.
				frame.consumed.store(true, Ordering::Release);
				last_output = true;
				// Keep no client buffer imported between frames. Implicit
				// synchronization makes this device's later submissions, the
				// video encode among them, wait for whatever the game is
				// rendering into any buffer that stays imported: under a
				// GPU-bound game at 4K60 that added ~8.5 ms to every frame
				// (frame age 14.3 ms; 5.8 ms imported per frame). Mapping each
				// new import costs ~0.3 ms of submission time when the GPU is
				// otherwise idle; see PIPELINE_OPTIMIZATION.md.
				// The converter destroyed its views of them after its fence.
				drop(layer_imports);
				drop(source_import);

				// On non-chained backends (VA-API, NVENC), submit now after conversion completed.
				let (encode_result, submit_dur, t4_encoded) = match encode_result {
					Some(result) => (result, submit_dur, t_submitted),
					None => {
						let t_sub_start = std::time::Instant::now();
						let result = encoder.encode(target);
						let t_sub_end = std::time::Instant::now();
						(result, t_sub_end.duration_since(t_sub_start), t_sub_end)
					},
				};

				match encode_result {
					Ok(future) => {
						failures.record_success();
						// Any requested IDR applies to this submitted frame.
						pending_idr = false;
						let recovers_invalidation = std::mem::take(&mut pending_replay);
						// Hand this frame's context plus its packet future to the
						// consumer thread, which awaits the future, injects HDR SEI if
						// needed, packetizes and sends it, and records stats.
						let inject_hdr = encoder_color_desc.is_some_and(|desc| desc.is_hdr());
						last_vrr_capture = frame.vrr_capture;
						last_capture_origin = frame.origin;
						let frame_context = FrameContext {
							created_at: frame.created_at,
							source_time: frame.source_time,
							new_content: true,
							vrr_capture: frame.vrr_capture,
							capture_origin: frame.origin,
							channel_wait: t1_received.duration_since(frame.created_at),
							import: t2_imported.duration_since(t1_received),
							convert: convert_dur,
							slot_wait,
							outstanding: 0,
							submit: submit_dur,
							submitted_at: t4_encoded,
							inject_hdr,
							recovers_invalidation,
							hdr_metadata: hdr_metadata_snapshot,
							buffer_index: frame.buffer_index,
						};
						// Count this frame in flight; the consumer decrements when done.
						let outstanding = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
						if let Some(rate) = pending_rate.take() {
							installed_rate = rate.accepted();
							rate.finish(super::rate::RateState::Applied, Some(encoded_order), None);
						}
						submitted_count = encoder.next_display_order();
						if send_blocking(
							&frame_ctx_tx,
							ConsumerMessage::Frame(
								FrameContext {
									outstanding: outstanding.min(u8::MAX as usize) as u8,
									..frame_context
								},
								future,
								InFlightGuard::with_wake(in_flight.clone(), credit_wake.clone()),
							),
						)
						.is_err()
						{
							tracing::debug!("Packet consumer gone; stopping encoding loop.");
							break;
						}
					},
					Err(e) => {
						if metadata_key_frame {
							metadata_refresh.failed();
						}
						if let Some(rate) = pending_rate.take() {
							rate.finish(super::rate::RateState::Failed, None, Some(e.to_string()));
							encoder.set_bitrate(installed_rate).map_err(|error| error.to_string())?;
							parity_budget.set_cap(u64::from(installed_rate));
						}
						// The input was converted but never encoded: re-anchor the
						// reference chain with an IDR on the next frame.
						if apply_failure(&mut failures, &encoder_failure(EncodeStage::Submit, &e), None)?
							== Recovery::RequestIdr
						{
							encoder.request_idr();
							pending_idr = true;
						}
					},
				}

				if !pending_idr {
					last_frame_time = std::time::Instant::now();
				}

				has_encoded = true;
			}
		}

		// Drain in-flight encodes (barrier so every packet reaches the channel),
		// then stop the consumer and wait for it to send the remaining packets.
		if let Err(e) = encoder.flush() {
			tracing::warn!("Failed to flush encoder: {e}");
		}
		drop(frame_ctx_tx);
		// Wait for the consumer task to drain and send the remaining packets. This
		// runs on a plain OS thread outside the runtime, so block on the task handle.
		// A consumer that stopped on a terminal failure ends the stream.
		consumer.join()?;

		Ok(LoopExit::Stop)
	}
}

/// The dedicated packet-consumer OS thread of one encoder epoch.
///
/// Running packetization and FEC on its own OS thread avoids occupying Tokio
/// workers and eliminates per-frame `tokio::task::block_in_place` handoffs.
/// Normal exits join it so the final packets are delivered and a terminal
/// failure it stopped on is surfaced. Any other exit (an early terminal error)
/// signals cancellation and still joins, so the thread never outlives the
/// pipeline thread's completion guard.
/// Fast-path non-blocking send for bounded `tokio::sync::mpsc` channels from
/// synchronous worker threads. Avoids `tokio::future::block_on` setup on every
/// frame when queue capacity is available (the steady-state case, since
/// in-flight credits bound queued frames below channel capacity).
fn send_blocking<T>(tx: &mpsc::Sender<T>, msg: T) -> Result<(), mpsc::error::SendError<T>> {
	match tx.try_send(msg) {
		Ok(()) => Ok(()),
		Err(mpsc::error::TrySendError::Full(msg)) => tx.blocking_send(msg),
		Err(mpsc::error::TrySendError::Closed(msg)) => Err(mpsc::error::SendError(msg)),
	}
}

struct ConsumerThread {
	cancel: Option<tokio::sync::oneshot::Sender<()>>,
	handle: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl ConsumerThread {
	fn spawn<F>(runtime: &tokio::runtime::Handle, name: &str, future: F) -> Result<Self, String>
	where
		F: std::future::Future<Output = Result<(), String>> + Send + 'static,
	{
		let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
		let runtime = runtime.clone();
		let handle = std::thread::Builder::new()
			.name(name.to_string())
			.spawn(move || {
				runtime.block_on(async move {
					tokio::select! {
						biased;
						_ = cancel_rx => Ok(()),
						result = future => result,
					}
				})
			})
			.map_err(|e| format!("failed to start {name} thread: {e}"))?;
		Ok(Self {
			cancel: Some(cancel_tx),
			handle: Some(handle),
		})
	}

	fn join(mut self) -> Result<(), String> {
		let handle = self.handle.take().expect("consumer joined once");
		// Keep `self.cancel` alive until after `join` so the consumer drains
		// all queued messages until its sender closes.
		let result = match handle.join() {
			Ok(result) => result,
			Err(_) => Err("packet consumer thread panicked".to_string()),
		};
		let _ = self.cancel.take();
		result
	}
}

impl Drop for ConsumerThread {
	fn drop(&mut self) {
		if let Some(cancel) = self.cancel.take() {
			let _ = cancel.send(());
		}
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{
		BT2408_SDR_REFERENCE_NITS, ConvertFormat, EncodeError, EncoderError, SCRGB_REFERENCE_WHITE_NITS, VideoCodec,
		convert, drm_fourcc_to_vk, encoder_stop_cause,
	};
	use ash::vk;
	use pixelforge::PixelForgeError;

	#[test]
	fn covered_by_skips_only_repeats_of_the_answered_loss() {
		// The loss from display order 10 was answered by the frame at 20.
		let answered = Some((10, 20));
		assert!(super::covered_by(answered, 10, 10));
		assert!(super::covered_by(answered, 12, 19));
		// The answer itself was lost.
		assert!(!super::covered_by(answered, 12, 20));
		// Loss from before the answered one.
		assert!(!super::covered_by(answered, 8, 9));
		assert!(!super::covered_by(None, 1, 2));
	}

	#[tokio::test]
	async fn resume_ack_waits_for_transport_epoch_and_reports_activation_failure() {
		use super::*;
		for succeeds in [true, false] {
			let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
			let (consumer_tx, consumer_rx) = mpsc::channel(2);
			let (packet_tx, mut packet_rx) = mpsc::channel(2);
			let (stats_tx, _) = broadcast::channel(1);
			let (idr_tx, _) = broadcast::channel(1);
			let (_fec_tx, fec_rx) = watch::channel(FrameFecStatus::default());
			let context = VideoStreamContext {
				fps: 120,
				..Default::default()
			};
			let consumer = tokio::spawn(run_packet_consumer(
				consumer_rx,
				packet_tx,
				stats_tx,
				Arc::new(AtomicUsize::new(0)),
				idr_tx,
				Packetizer::new(false, keys_rx),
				context.clone(),
				VideoStreamConfig::default(),
				fec_rx,
				watch::channel(
					crate::session::authorization::StreamAuthorization::new(1, std::net::Ipv4Addr::LOCALHOST.into())
						.unwrap(),
				)
				.1,
				Default::default(),
				None,
			));
			let (applied, mut waiting) = tokio::sync::oneshot::channel();
			consumer_tx
				.send(ConsumerMessage::ResetCounters(EpochActivation {
					generation: 7,
					applied,
				}))
				.await
				.unwrap();
			let Some(VideoPacketMessage::BeginEpoch {
				context: activated,
				generation: 7,
				ready,
			}) = packet_rx.recv().await
			else {
				panic!("reset must order transport activation before acknowledging PLAY");
			};
			assert_eq!(activated, context);
			assert!(matches!(
				waiting.try_recv(),
				Err(tokio::sync::oneshot::error::TryRecvError::Empty)
			));
			if succeeds {
				ready.send(()).unwrap();
			} else {
				drop(ready);
			}
			assert_eq!(waiting.await.unwrap(), if succeeds { Ok(()) } else { Err(()) });
			drop(consumer_tx);
			consumer.await.unwrap().unwrap();
		}
	}

	#[tokio::test]
	async fn stale_fec_feedback_is_ignored_on_consumer_start_and_reset() {
		use super::*;
		let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
		let (consumer_tx, consumer_rx) = mpsc::channel(4);
		let (packet_tx, mut packet_rx) = mpsc::channel(4);
		let (stats_tx, _) = broadcast::channel(1);
		let (idr_tx, _) = broadcast::channel(1);
		// Pre-seed a severe prior-epoch unrecoverable-block report before the
		// consumer even starts (matching a recreated pipeline on reconnect).
		let (fec_tx, fec_rx) = watch::channel(FrameFecStatus {
			serial: 1,
			received_data_packets: 126,
			received_parity_packets: 0,
			total_data_packets: 156,
			fec_percentage: 3,
			..Default::default()
		});
		let parity_level = Arc::new(std::sync::atomic::AtomicU8::new(5));
		let config = VideoStreamConfig::default();
		let expected_initial = FecController::new(
			config.fec_mode,
			config.fec_percentage,
			config.fec_min_percentage,
			config.fec_max_percentage,
			false,
		)
		.percentage();
		let context = VideoStreamContext {
			fps: 60,
			..Default::default()
		};
		let consumer = tokio::spawn(run_packet_consumer(
			consumer_rx,
			packet_tx,
			stats_tx,
			Arc::new(AtomicUsize::new(0)),
			idr_tx,
			Packetizer::new(false, keys_rx),
			context.clone(),
			config,
			fec_rx,
			watch::channel(
				crate::session::authorization::StreamAuthorization::new(1, std::net::Ipv4Addr::LOCALHOST.into())
					.unwrap(),
			)
			.1,
			parity_level.clone(),
			None,
		));
		// Also publish a second stale loss report right before ResetCounters.
		fec_tx.send_replace(FrameFecStatus {
			serial: 2,
			received_data_packets: 100,
			received_parity_packets: 0,
			total_data_packets: 160,
			fec_percentage: 5,
			..Default::default()
		});
		let (applied, waiting) = tokio::sync::oneshot::channel();
		consumer_tx
			.send(ConsumerMessage::ResetCounters(EpochActivation {
				generation: 2,
				applied,
			}))
			.await
			.unwrap();
		let Some(VideoPacketMessage::BeginEpoch { ready, .. }) = packet_rx.recv().await else {
			panic!("expected BeginEpoch");
		};
		ready.send(()).unwrap();
		assert_eq!(waiting.await.unwrap(), Ok(()));
		// Neither the pre-existing nor the pre-reset stale FEC report may escalate parity.
		assert_eq!(
			parity_level.load(std::sync::atomic::Ordering::Relaxed),
			expected_initial
		);

		// Live bitrate updates forward both bitrate_bps and conventional burst_bps.
		consumer_tx
			.send(ConsumerMessage::PacingBitrate(80_000_000))
			.await
			.unwrap();
		let Some(VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps }) = packet_rx.recv().await else {
			panic!("expected PacingBitrate");
		};
		assert_eq!(bitrate_bps, 80_000_000);
		assert_eq!(burst_bps, Some(320_000_000));

		drop(consumer_tx);
		consumer.await.unwrap().unwrap();
	}

	// DRM fourccs — kept in the test module to document the byte ordering
	// explicitly and guard against accidental typos in the production match.
	// Layout: fourcc_code(a, b, c, d) = a | b<<8 | c<<16 | d<<24.
	const ABGR8888: u32 = 0x34324241; // "AB24"
	const XBGR8888: u32 = 0x34324258; // "XB24"
	const ARGB8888: u32 = 0x34325241; // "AR24"
	const XRGB8888: u32 = 0x34325258; // "XR24"
	const ABGR2101010: u32 = 0x30334241; // "AB30"
	const XBGR2101010: u32 = 0x30334258; // "XB30"
	const ARGB2101010: u32 = 0x30335241; // "AR30"
	const XRGB2101010: u32 = 0x30335258; // "XR30"
	const ABGR16161616F: u32 = 0x48344241; // "AB4H"
	const XBGR16161616F: u32 = 0x48344258; // "XB4H"

	#[tokio::test]
	async fn conventional_credit_bound_includes_a_delayed_network_queue() {
		use super::*;
		let in_flight = Arc::new(AtomicUsize::new(0));
		let (tx, mut rx) = mpsc::channel(128);
		for _ in 0..DEFAULT_FRAMES_IN_FLIGHT {
			assert!(conventional_can_admit(&in_flight, DEFAULT_FRAMES_IN_FLIGHT));
			in_flight.fetch_add(1, Ordering::Relaxed);
			let mut batch = super::super::shard_batch::ShardBuf::new(1, 64, 0).into_batch();
			batch.hold_until_release(InFlightGuard::new(in_flight.clone()));
			tx.send(batch).await.unwrap();
		}
		assert!(!conventional_can_admit(&in_flight, DEFAULT_FRAMES_IN_FLIGHT));
		let mut sending = rx.recv().await.unwrap();
		for _ in 0..10 {
			tokio::task::yield_now().await;
			assert!(!conventional_can_admit(&in_flight, DEFAULT_FRAMES_IN_FLIGHT));
		}
		// Handoff/dequeue did not free a credit. Success and all discard/failure
		// paths do, so another capture can be admitted without dropping references.
		sending.notify_sent();
		assert!(conventional_can_admit(&in_flight, DEFAULT_FRAMES_IN_FLIGHT));
		drop(rx);
		assert_eq!(in_flight.load(Ordering::Relaxed), 0);
	}

	#[test]
	fn drm_fourcc_8bit_formats_map_to_byte_order_views() {
		// 8-bit ABGR/XBGR share the same bit layout (alpha vs. padding).
		for fourcc in [ABGR8888, XBGR8888] {
			assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::R8G8B8A8_UNORM));
		}
		for fourcc in [ARGB8888, XRGB8888] {
			assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::B8G8R8A8_UNORM));
		}
	}

	#[test]
	fn drm_fourcc_10bit_formats_map_to_packed_views() {
		for fourcc in [ABGR2101010, XBGR2101010] {
			assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::A2B10G10R10_UNORM_PACK32));
		}
		// Red in the low bits for AB30, blue for AR30: the same channel order
		// as the Vulkan packed format names.
		for fourcc in [ARGB2101010, XRGB2101010] {
			assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::A2R10G10B10_UNORM_PACK32));
		}
	}

	#[test]
	fn drm_fourcc_abgr_xbgr_fp16_maps_to_rgba16f() {
		// Regression guard for the XBGR16161616F (XB4H) case: NVIDIA's Wayland
		// WSI emits the X-variant for FP16 scRGB swapchains, and handling only
		// the A-variant caused 16F buffers to be sampled as 8-bit BGRA and
		// produce garbled pixels.
		for fourcc in [ABGR16161616F, XBGR16161616F] {
			assert_eq!(drm_fourcc_to_vk(fourcc), Ok(vk::Format::R16G16B16A16_SFLOAT));
		}
	}

	#[test]
	fn drm_fourcc_unknown_is_rejected_instead_of_guessed() {
		// NV12 ("NV12") and RGB565 ("RG16") must not be sampled as 8-bit BGRA.
		for fourcc in [0x3231_564e, 0x3631_4752, 0xDEAD_BEEF] {
			assert!(drm_fourcc_to_vk(fourcc).is_err(), "0x{fourcc:08x}");
		}
	}

	/// ARCH-001: post-conversion failures keep the reference chain valid with
	/// an IDR, except device loss, which ends the stream.
	#[test]
	fn encoder_failures_are_classified_by_recovery() {
		use super::failure::{EncodeStage, Recovery, SourceAccess};
		use super::{apply_failure, encoder_failure};
		let overflow = PixelForgeError::BufferOverflow {
			written: 10,
			capacity: 5,
		};
		let lost = PixelForgeError::DeviceLost;
		let transient = PixelForgeError::Driver("submit failed".to_string());
		let overflow = EncodeError::Vulkan(overflow);
		let lost = EncodeError::Vulkan(lost);
		let transient = EncodeError::Vulkan(transient);
		let native_lost = EncodeError::Native {
			message: "NVENC encode: NV_ENC_ERR_DEVICE_NOT_EXIST".into(),
			device_lost: true,
		};
		let native = EncodeError::native("VA-API coded buffer overflowed");
		for (error, recovery) in [
			(&overflow, Recovery::RequestIdr),
			(&transient, Recovery::RequestIdr),
			(&lost, Recovery::Terminal),
			(&native, Recovery::RequestIdr),
			(&native_lost, Recovery::Terminal),
		] {
			for stage in [EncodeStage::Submit, EncodeStage::Readback] {
				let failure = encoder_failure(stage, error);
				assert_eq!(failure.recovery, recovery, "{error}");
				assert_eq!(failure.source, SourceAccess::Completed);
			}
		}
		let mut policy = super::FailurePolicy::default();
		assert_eq!(
			apply_failure(&mut policy, &encoder_failure(EncodeStage::Readback, &overflow), None),
			Ok(Recovery::RequestIdr)
		);
		assert!(apply_failure(&mut policy, &encoder_failure(EncodeStage::Readback, &lost), None).is_err());
	}

	/// ARCH-001/STAB-004: a failure releases the compositor buffer only when no
	/// GPU work can still read it.
	#[test]
	fn failures_release_the_source_only_after_established_completion() {
		use super::apply_failure;
		use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
		use std::sync::atomic::{AtomicBool, Ordering};
		for (source, recovery, released, stops) in [
			(SourceAccess::NotSubmitted, Recovery::DropFrame, true, false),
			(SourceAccess::Completed, Recovery::DropFrame, true, false),
			(SourceAccess::Completed, Recovery::Terminal, true, true),
			(SourceAccess::Unknown, Recovery::Terminal, false, true),
		] {
			let consumed = AtomicBool::new(false);
			let failure = EncodeFailure::new(EncodeStage::Convert, recovery, source, "test");
			let result = apply_failure(&mut FailurePolicy::default(), &failure, Some(&consumed));
			assert_eq!(consumed.load(Ordering::Acquire), released, "{source:?}");
			assert_eq!(result.is_err(), stops, "{source:?}");
		}
	}

	#[test]
	fn device_lost_is_detected_by_driver_result() {
		assert!(EncodeError::Vulkan(PixelForgeError::DeviceLost).device_lost());
		for call in ["vkQueueSubmit2", "vkWaitSemaphores", "vkGetQueryPoolResults"] {
			assert!(
				EncodeError::Vulkan(PixelForgeError::Vulkan {
					call,
					result: vk::Result::ERROR_DEVICE_LOST
				})
				.device_lost()
			);
		}
	}

	/// Issue #11: a converter self-check failure is reported as a color
	/// conversion defect to report, not as an encoder to retry.
	#[test]
	fn color_conversion_failures_are_reported_as_bugs_not_retries() {
		let cause = encoder_stop_cause(
			VideoCodec::Hevc,
			&EncoderError::ColorConversion(convert::SelfCheckFailure {
				format: ConvertFormat::Nv12,
				detail: "Cb 0/4 by column within a 4x2 block".into(),
			}),
		);
		assert_eq!(
			cause.detail,
			"Color conversion to 4:2:0 8-bit (NV12) produced wrong colors on this GPU (Cb 0/4 by column within a \
			 4x2 block), so Pyroshine stopped the stream instead of sending corrupted video."
		);
		let hint = cause.hint.unwrap();
		assert!(hint.contains("retrying will not help"), "{hint}");
		assert!(hint.contains(crate::session::failure::ISSUES_URL), "{hint}");
		// A setup failure keeps its own advice.
		let setup = encoder_stop_cause(VideoCodec::Av1, &EncoderError::Setup("too small".into()));
		assert!(setup.detail.starts_with("The AV1 encoder could not be created"));
	}

	#[test]
	fn a_stalled_conversion_stops_the_stream_like_device_loss() {
		assert!(super::conversion_error(vk::Result::TIMEOUT).device_lost());
		assert!(!super::conversion_error(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY).device_lost());
		assert!(super::conversion_error(vk::Result::ERROR_DEVICE_LOST).device_lost());
	}

	#[test]
	fn recoverable_errors_and_text_are_not_device_lost() {
		assert!(
			!EncodeError::Vulkan(PixelForgeError::Vulkan {
				call: "vkWaitSemaphores",
				result: vk::Result::TIMEOUT
			})
			.device_lost()
		);
		assert!(!EncodeError::Vulkan(PixelForgeError::Driver(vk::Result::ERROR_DEVICE_LOST.to_string())).device_lost());
	}

	#[test]
	fn sdr_reference_white_constants_match_specs() {
		// scRGB (IEC 61966-2-2): 1.0 == 80 cd/m².
		assert_eq!(SCRGB_REFERENCE_WHITE_NITS, 80.0);
		// ITU-R BT.2408: 203 cd/m² diffuse white for SDR-in-HDR.
		assert_eq!(BT2408_SDR_REFERENCE_NITS, 203.0);
	}

	/// Review 2026-10-05 PERF-001: replays wait for a fresh capture's chance
	/// after media resumes, and never happen while it is not wanted.
	#[test]
	fn replays_need_demand_and_a_grace_after_resuming() {
		let demand = crate::session::stream::MediaDemand::new();
		let tracker = super::DemandTracker::new(demand.clone());
		let grace = std::time::Duration::from_millis(30);
		std::thread::sleep(grace);
		assert!(tracker.wanted() && tracker.may_replay(grace));
		demand.set(false);
		assert!(!tracker.wanted() && !tracker.may_replay(grace));
		demand.set(true);
		assert!(tracker.wanted());
		assert!(!tracker.may_replay(grace), "the last frame may predate the pause");
		std::thread::sleep(grace);
		assert!(tracker.may_replay(grace));
	}

	/// Regression: after `LoopExit::Release`, waking `wait_for_epoch_activation`
	/// (via reconfigure or unchanged reset) while `!demand.wanted()` must reset
	/// `unwanted_since` so the newly built encoder does not immediately re-exit
	/// into `LoopExit::Release` before ENet/UDP ping sets `demand.set(true)`.
	#[test]
	fn epoch_wake_after_detached_release_resets_attach_grace() {
		use super::{ShutdownManager, VideoReconfigureCommand, VideoStreamContext};
		use std::time::Duration;

		let timeout = super::DETACHED_ENCODER_RELEASE;
		for wake_by_reconfigure in [true, false] {
			let demand = crate::session::stream::MediaDemand::new();
			let tracker = super::DemandTracker::new(demand.clone());
			let stop = ShutdownManager::new();
			let (_frame_tx, frame_rx) = crate::session::capture::admission::capture_channel();
			let (reset_tx, mut reset_rx) = std::sync::mpsc::channel();
			let (reconfig_tx, reconfig_rx) = std::sync::mpsc::channel();
			let mut context = VideoStreamContext::default();

			// Simulate a client that detached past the release timeout,
			// triggering LoopExit::Release.
			let detached_at = std::time::Instant::now();
			demand.set(false);
			tracker.reset_attach_grace_at(detached_at);
			assert!(!tracker.wanted());
			assert!(
				!tracker.release_due_at(detached_at + timeout - Duration::from_millis(1), timeout),
				"must not release before timeout elapses"
			);
			assert!(
				tracker.release_due_at(detached_at + timeout, timeout),
				"precondition: expired unwanted_since would immediately trigger LoopExit::Release"
			);

			// Client reconnects (PLAY / Reconfigure or Reset) while !demand.wanted()
			// (before ENet control + UDP video ping arrive).
			let (applied_tx, _applied_rx) = tokio::sync::oneshot::channel();
			if wake_by_reconfigure {
				let next_ctx = VideoStreamContext {
					width: 3840,
					height: 2160,
					..VideoStreamContext::default()
				};
				reconfig_tx
					.send(VideoReconfigureCommand {
						context: next_ctx,
						generation: 2,
						applied: applied_tx,
					})
					.unwrap();
			} else {
				reset_tx
					.send(super::EpochActivation {
						generation: 2,
						applied: applied_tx,
					})
					.unwrap();
			}
			demand.wake();

			let activation =
				super::wait_for_epoch_activation(&tracker, &mut context, &mut reset_rx, &reconfig_rx, &stop)
					.expect("epoch activation should wake wait_for_epoch_activation");
			assert_eq!(activation.generation, 2);
			if wake_by_reconfigure {
				assert_eq!((context.width, context.height), (3840, 2160));
			}

			// Still !demand.wanted(), but the attach grace window was reset so the
			// new epoch must not immediately release its encoder.
			assert!(!tracker.wanted());
			let activated_at = std::time::Instant::now();
			assert!(
				!tracker.release_due_at(activated_at, timeout),
				"new epoch must get a fresh DETACHED_ENCODER_RELEASE grace window"
			);
			tracker.reset_attach_grace_at(activated_at);
			assert!(!tracker.release_due_at(activated_at + timeout - Duration::from_millis(1), timeout));
			assert!(tracker.release_due_at(activated_at + timeout, timeout));

			// Delayed UDP video ping sets demand.set(true) while the loop is
			// waiting paused; wait_paused must wake promptly before its 1s poll
			// fallback and observe demand wanted.
			let wakes = tracker.wakes();
			let delayed_demand = demand.clone();
			let pinger = std::thread::spawn(move || {
				std::thread::sleep(Duration::from_millis(10));
				delayed_demand.set(true);
			});
			let wait_started = std::time::Instant::now();
			let _ = tracker.wait_paused(&frame_rx, wakes);
			assert!(tracker.wanted(), "demand.set(true) must wake wait_paused itself");
			assert!(
				wait_started.elapsed() < Duration::from_millis(500),
				"wait_paused should wake promptly on demand, not at its 1s timeout"
			);
			pinger.join().unwrap();
			assert!(!tracker.release_due_at(std::time::Instant::now() + timeout, timeout));

			// If the client disconnects again and stays gone, a fresh release
			// timeout still fires.
			demand.set(false);
			let redetached_at = std::time::Instant::now();
			tracker.reset_attach_grace_at(redetached_at);
			assert!(!tracker.release_due_at(redetached_at + timeout - Duration::from_millis(1), timeout));
			assert!(tracker.release_due_at(redetached_at + timeout, timeout));
		}
	}

	/// A model of the pinned Pixelforge input-slot contract: two slots,
	/// `input_image` returns the current one and `encode` advances. It records
	/// which converted content each encode read. The real encoder is pinned to
	/// this model by `convert::tests::encoder_input_slots_rotate_on_gpu`.
	#[derive(Default)]
	struct FakeSlots {
		slots: [Option<char>; 2],
		current: usize,
		encoded: Vec<Option<char>>,
		/// The converter's output buffer: the latest converted content.
		converted: Option<char>,
	}

	impl FakeSlots {
		/// The conventional loop's per-frame step: convert into the current
		/// input target, then encode that target.
		fn convert_and_encode(&mut self, content: char) {
			use super::EncoderInput;
			let target = self.input_target().unwrap();
			self.slots[target] = Some(content);
			self.converted = Some(content);
			self.encode(target).unwrap();
		}
	}

	impl super::EncoderInput for FakeSlots {
		type Target = usize;
		type Future = ();
		type Error = ();

		fn input_target(&mut self) -> Result<usize, ()> {
			Ok(self.current)
		}

		fn encode(&mut self, target: usize) -> Result<(), ()> {
			self.encoded.push(self.slots[target]);
			self.current = (self.current + 1) % self.slots.len();
			Ok(())
		}
	}

	/// Current behavior to retain: a captured frame is encoded from the slot
	/// it was just converted into.
	#[test]
	fn per_frame_encodes_read_the_slot_just_converted() {
		let mut encoder = FakeSlots::default();
		for content in ['A', 'B', 'C', 'D', 'E'] {
			encoder.convert_and_encode(content);
		}
		assert_eq!(encoder.encoded, ['A', 'B', 'C', 'D', 'E'].map(Some).to_vec());
	}

	/// The pipeline's restore step: copy the converter output into the slot.
	fn restore(encoder: &mut FakeSlots, target: usize) -> Result<(), ()> {
		encoder.slots[target] = Some(encoder.converted.ok_or(())?);
		Ok(())
	}

	/// Review 2026-10-05 BUG-002: with no new frame, a recovery keyframe must
	/// encode the latest converted scene, after one, two or many frames, and
	/// repeated recoveries keep encoding it.
	#[test]
	fn static_recovery_encodes_the_latest_converted_frame() {
		for preceding in [1usize, 2, 5] {
			let mut encoder = FakeSlots::default();
			let frames: Vec<char> = ('A'..).take(preceding).collect();
			for &content in &frames {
				encoder.convert_and_encode(content);
			}
			super::encode_static_recovery(&mut encoder, restore).unwrap();
			let latest = *frames.last().unwrap();
			assert_eq!(
				encoder.encoded.last().copied().flatten(),
				Some(latest),
				"review 2026-10-05 BUG-002: after {preceding} frame(s), static recovery encoded {:?} instead of the latest frame {latest:?}",
				encoder.encoded.last().copied().flatten()
			);
			super::encode_static_recovery(&mut encoder, restore).unwrap();
			assert_eq!(
				encoder.encoded.last().copied().flatten(),
				Some(latest),
				"repeated recovery"
			);
		}
		// Without a converted frame nothing is submitted.
		let mut encoder = FakeSlots::default();
		assert!(super::encode_static_recovery(&mut encoder, restore).is_err());
		assert!(encoder.encoded.is_empty());
	}
}
