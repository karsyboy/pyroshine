//! Per-frame statistics of the video pipeline.

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use super::EncoderBackend;
use super::pipeline_rates::PipelineCounters;
use super::transport::rtp_clock::MediaClock;

/// What the control stream needs to answer a client's statistics overlay. One
/// lives as long as the video stream, across its client epochs.
#[derive(Debug, Default)]
pub(crate) struct ClientTelemetry {
	pub clock: Arc<MediaClock>,
	pub rates: PipelineCounters,
	/// The conventional encoder that runs, once one was made.
	encoder: Mutex<Option<EncoderBackend>>,
}

impl ClientTelemetry {
	/// `source_frames` counts what the capture backend's source presents.
	pub(crate) fn new(source_frames: Arc<AtomicU64>) -> Self {
		Self {
			clock: Arc::default(),
			rates: PipelineCounters::new(source_frames),
			encoder: Mutex::default(),
		}
	}

	pub(crate) fn set_encoder(&self, backend: EncoderBackend) {
		*self.encoder.lock().unwrap_or_else(PoisonError::into_inner) = Some(backend);
	}

	pub(crate) fn encoder(&self) -> Option<EncoderBackend> {
		*self.encoder.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Per-frame encoding statistics emitted by the video pipeline.
///
/// Sent via `broadcast` channel, receivable through `SessionManager::bench_stats_receiver()`.
#[derive(Clone, Debug, Default)]
pub struct FrameStats {
	pub(crate) auto_hdr: Option<moonshine_management::dto::AutoHdrStatus>,
	/// The frame's number in the client's epoch, as its packets carry it.
	pub frame_number: u32,
	/// When the content became current (`ExportedFrame::source_time`); `None`
	/// for a replay, which has no new content.
	pub content_time: Option<Instant>,
	/// Time the frame spent waiting in the compositor's output channel.
	pub channel_wait: std::time::Duration,
	/// Time spent importing the DMA-BUF into Vulkan.
	pub import: std::time::Duration,
	/// Time spent on GPU color conversion, `slot_wait` included.
	pub convert: std::time::Duration,
	/// Part of `convert` spent waiting for the encoder's input slot, i.e. for
	/// the readback of the frame submitted two encodes earlier.
	pub slot_wait: std::time::Duration,
	/// Frames admitted but not yet transport-complete when this frame was
	/// submitted, including itself.
	pub outstanding: u8,
	/// Time spent submitting the frame to the asynchronous encoder.
	pub submit: std::time::Duration,
	/// Time between submit completion and the packet consumer awaiting the encode future.
	pub consumer_queue: std::time::Duration,
	/// Time from submit completion until the asynchronous encode/readback future has resolved.
	pub encode_wait: std::time::Duration,
	/// Time spent packetizing the encoded data.
	pub packetize: std::time::Duration,
	/// Queue handoff/residence measured separately from actual socket work.
	pub enqueue: std::time::Duration,
	/// Actual socket work through final submission or failure.
	pub send: std::time::Duration,
	/// Total end-to-end latency for this frame.
	pub total: std::time::Duration,
	/// Number of bytes encoded for this frame.
	pub encoded_bytes: usize,
	/// Successfully submitted UDP payload bytes including FEC and encryption;
	/// kernel acceptance does not confirm receiver delivery.
	pub wire_bytes: usize,
	/// Number of UDP video shards successfully submitted to the kernel.
	pub packet_count: usize,
	/// Logical UDP attempts; readiness retries/fallback duplication are excluded.
	pub attempted_packet_count: usize,
	pub failed_packet_count: usize,
	pub discarded_packet_count: usize,
	/// Data and parity shards of the frame's FEC layout (planned, not sent).
	pub data_shards: usize,
	pub parity_shards: usize,
	/// Parity percentage the frame's layout carries, and the one configured
	/// (or chosen by automatic FEC). Lower when the negotiated block limit
	/// could not fit the configured protection.
	pub fec_percentage: u8,
	pub requested_fec_percentage: u8,
	/// Stale compositor frames discarded before this frame was encoded.
	pub stale_frames_dropped: u32,
	/// Whether this frame is a key (IDR) frame.
	pub is_key_frame: bool,
	/// Content-time interval since the previous frame with new content (the
	/// source's frame time as carried in RTP); zero for replays and the first
	/// frame of an epoch.
	pub source_interval: std::time::Duration,
	/// Time from the content becoming current to its capture.
	pub content_age: std::time::Duration,
	/// Captured with VRR (presentation-driven) pacing.
	pub vrr_capture: bool,
	/// How the source frame was produced (direct export or composition).
	pub(crate) capture_origin: crate::session::capture::frame::CaptureOrigin,
}

impl FrameStats {
	/// How the source frame was captured: `direct`, `direct_late` (direct
	/// export with late-composited layers) or `composited`.
	pub fn capture_path(&self) -> &'static str {
		use crate::session::capture::frame::CapturePath;
		match self.capture_origin.path {
			CapturePath::Direct => "direct",
			CapturePath::DirectLate => "direct_late",
			CapturePath::Composited => "composited",
		}
	}

	/// Stable id of the first condition that ruled out direct export, for a
	/// composited frame whose compositor recorded one.
	pub fn composition_reason(&self) -> Option<&'static str> {
		self.capture_origin.composition_reason.map(|reason| reason.id())
	}

	/// How long the application's frame lay finished before the capture that
	/// carries it. `None` for a replay, a capture without a new application
	/// frame, and Desktop Mode.
	pub fn latch_to_capture(&self) -> Option<std::time::Duration> {
		self.content_time.and(self.capture_origin.latch_to_capture)
	}
}
