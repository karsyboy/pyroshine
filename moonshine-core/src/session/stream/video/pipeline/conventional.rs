//! The H.264, HEVC and AV1 encoding loop.
//!
//! One [`ConventionalEpoch`] runs per encoder. Each pass of its loop serves the
//! client's commands, receives at most one capture and submits it; the packet
//! consumer (see `consumer`) takes it from there. All of it runs on the
//! encoding thread.

use std::ops::ControlFlow;
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ash::vk;
use async_shutdown::ShutdownManager;
use pixelforge::ColorDescription;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{mpsc, watch};

use super::backend::{ConventionalEncoder, EncodeError, EncoderInput, PacketFuture};
use super::color::{color_description_for, drm_fourcc_to_vk, frame_color, signaled};
use super::convert::{ColorSpace, InputConverter, LuminanceSample, Target};
use super::credits::{MAX_FRAMES_IN_FLIGHT, conventional_credit_limit};
use super::demand::DemandTracker;
use super::dmabuf::{DmaBufImport, DmaBufImporter, DmaBufPlane, MAX_PLANES};
use super::epoch::{EpochActivation, LoopExit};
use super::error::{LoopError, apply_failure, conversion_error, encoder_failure};
use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
use super::io::{ConsumerOutputs, EncoderCommands, PipelineIo};
use super::overlay::{OverlaySupport, import_overlay};
use super::recovery::{LossAnswer, LossRecovery};
use super::still::StillPicture;
use super::worker::{ConsumerThread, send_blocking};
use super::{RENDER_READY_BOUND, VideoPipelineInner, convert, hdr_sei};
use crate::session::auto_hdr::{HLG_REFERENCE_PEAK_NITS, SdrToHdr};
use crate::session::capture::admission::{CaptureReceiver, OverlayCaps};
use crate::session::capture::frame::{
	CaptureOrigin, ExportedFrame, FrameColorSpace, FrameOverlay, HdrMetadata, HdrModeState, MAX_OVERLAYS,
	OverlayContent,
};
use crate::session::ids::AuthorizationGeneration;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::handle::ReferenceReport;
use crate::session::stream::video::rate::{PendingRate, RateState};
use crate::session::stream::video::transport::fec::EncoderBudget;
use crate::session::stream::video::transport::packetizer::Packetizer;
use crate::session::stream::video::transport::shard_batch::FrameCredits;
use crate::session::stream::video::{ClientTelemetry, ColorRange, VideoStreamConfig, VideoStreamContext};
use crate::session::stream::video::{NegotiatedVideoFormat, TransferFunction};

mod consumer;

pub(super) use self::consumer::{ConsumerMessage, EncoderLink, FrameContext, run_packet_consumer};

/// Encode a recovery keyframe for a static scene: an IDR is pending (already
/// requested from the encoder) and no new frame arrived.
///
/// After an `encode`, `input_target` is the *next* slot, which holds an older
/// frame or none (review 2026-10-05 BUG-002). `restore` therefore first writes
/// the latest converted frame into that slot (from the converter's output
/// buffer, which still holds it) and only then is the slot encoded. A failed
/// restore submits nothing.
pub(super) fn encode_static_recovery<E: EncoderInput>(
	encoder: &mut E,
	restore: impl FnOnce(&mut E, E::Target) -> Result<(), E::Error>,
) -> Result<E::Future, E::Error> {
	let target = encoder.input_target()?;
	restore(encoder, target)?;
	encoder.encode(target)
}

/// The encoder's share of the stream bitrate, and changes to it in progress.
struct EncoderRate {
	/// Automatic parity rides inside the bitrate: the consumer's controller
	/// publishes its level, and the budget makes room for it.
	budget: EncoderBudget,
	/// The rate to return to when a change could not be submitted.
	installed: u32,
	/// Accepted by the encoder; applied with the next submitted frame.
	pending: Option<PendingRate>,
}

/// What a conversion reads and writes.
struct EncodeInput {
	source: DmaBufImport,
	format: vk::Format,
	layers: LayerImports,
	/// The encoder's image the conversion writes.
	target: Target,
	/// Time the encoder's pipeline depth held the frame back.
	slot_wait: Duration,
}

/// A capture's conversion and, for encoders that chain on the GPU, its encode.
struct Conversion {
	converted: Result<Option<convert::LuminanceSample>, EncodeError>,
	/// The encode submitted behind the conversion; `None` when the encoder
	/// reads the converted input only once it is complete.
	encode: Option<Result<PacketFuture, EncodeError>>,
	convert: Duration,
	submit: Duration,
	finished_at: Instant,
}

/// One encoder's lifetime, from its first frame to a reconfiguration, a
/// release or the end of the session.
///
/// Fields drop in order on an early error: the consumer is cancelled and
/// joined before the converter and the encoder whose packets it awaits.
struct ConventionalEpoch<'a> {
	/// The converter encodes layers into PQ over an HDR game (`layer_signal` in
	/// its shaders); PyroWave's scaler does not.
	_overlays: OverlaySupport<'a>,
	/// Zero-copy import of each captured frame into the encoders' device.
	importer: DmaBufImporter,
	consumer: ConsumerThread,
	/// Sized above the largest credit bound, so it never blocks: admission is
	/// governed by `credits`.
	consumer_tx: mpsc::Sender<ConsumerMessage>,

	ctx: &'a VideoStreamContext,
	config: &'a VideoStreamConfig,
	demand: &'a DemandTracker,
	frames: &'a CaptureReceiver,
	commands: &'a mut EncoderCommands,
	generation: &'a mut AuthorizationGeneration,
	hdr_metadata: &'a watch::Sender<HdrModeState>,
	stop: &'a ShutdownManager<SessionShutdownReason>,
	telemetry: &'a ClientTelemetry,

	/// Frames from submission through network completion or discard (see
	/// `credits`). Releasing one wakes this thread.
	credits: Arc<FrameCredits>,
	rate: EncoderRate,
	recovery: LossRecovery,
	/// Recovery policy and bounded diagnostics for frame failures.
	failures: FailurePolicy,
	/// Set by the consumer when no frame of this encoder can be read back.
	encoder_done: Arc<OnceLock<String>>,

	frame_interval: Duration,
	/// Whether at least one frame has been encoded (for a static replay).
	has_encoded: bool,
	/// Whether the converter output holds the latest frame, for static recovery.
	last_output: bool,
	/// Measurement of the exact converted pixels retained for recovery, in
	/// the current authorization. Never use it to describe a new capture.
	last_dynamic_hdr_luminance: Option<LuminanceSample>,
	last_dolby_vision: bool,
	/// Pacing and origin of the last captured frame, reported for its replays.
	last_vrr_capture: bool,
	last_capture_origin: CaptureOrigin,

	/// The color description the encoder signals. Frames that need another one
	/// update it (the SPS or sequence header) first.
	signaled: Option<ColorDescription>,
	/// The last HDR state sent to the control stream.
	hdr_state: HdrModeState,
	metadata_refresh: hdr_sei::MetadataRefresh,

	last_frame_time: Instant,
	still: StillPicture,
	last_drop_warning: Option<Instant>,
	convert_window: convert::ConvertWindow,
	true_hdr_failed: bool,
	true_hdr_active: bool,

	converter: InputConverter,
	encoder: ConventionalEncoder,
}

impl VideoPipelineInner {
	/// Encode captures with `encoder` until the epoch ends, then activate the
	/// client epoch in `applied` first when there is one.
	pub(super) fn run_encoding_loop(
		&self,
		io: &mut PipelineIo,
		encoder: ConventionalEncoder,
		converter: InputConverter,
		applied: Option<EpochActivation>,
	) -> Result<LoopExit, LoopError> {
		let hdr_state = if self.replacing_encoder {
			// The client's display stays in the mode it is in.
			io.hdr_metadata.borrow().clone()
		} else {
			let initial = initial_conventional_hdr_state(self.context.format, self.capture_sdr_only);
			let _ = io.hdr_metadata.send(initial.clone());
			initial
		};
		let live_resize = applied.as_ref().is_some_and(|activation| activation.gate.is_some());
		self.activate_reconfigured_epoch(io, applied)?;
		// Start the 60s attach window once the encoder is ready and the epoch
		// is active, so slow encoder setup cannot consume the client's grace.
		self.demand.reset_attach_grace();
		let mut epoch = ConventionalEpoch::start(self, io, encoder, converter, hdr_state)?;
		if live_resize {
			epoch.request_key_frame();
		}
		epoch.run()
	}
}

/// A desktop output remains SDR when the client selects an HDR-capable profile.
fn initial_conventional_hdr_state(format: NegotiatedVideoFormat, capture_sdr_only: bool) -> HdrModeState {
	if format.transfer == TransferFunction::Hlg && !capture_sdr_only {
		return HdrModeState::hlg();
	}
	HdrModeState::new(format.hdr && !capture_sdr_only)
}

#[cfg(test)]
#[test]
fn desktop_main10_does_not_announce_hdr_before_sdr_pixels() {
	use crate::session::stream::video::{ChromaFormat, VideoCodec};
	let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	assert_eq!(initial_conventional_hdr_state(format, true), HdrModeState::new(false));
	assert_eq!(initial_conventional_hdr_state(format, false), HdrModeState::new(true));
	assert_eq!(
		initial_conventional_hdr_state(NegotiatedVideoFormat::default(), true),
		HdrModeState::new(false)
	);
}

impl<'a> ConventionalEpoch<'a> {
	fn start(
		pipeline: &'a VideoPipelineInner,
		io: &'a mut PipelineIo,
		mut encoder: ConventionalEncoder,
		mut converter: InputConverter,
		hdr_state: HdrModeState,
	) -> Result<Self, LoopError> {
		let ctx = &pipeline.context;
		let config = &pipeline.config;
		if !ctx.hdr10_plus
			&& ctx.dolby_vision.is_none()
			&& !pipeline.capture_sdr_only
			&& ctx.format.transfer == TransferFunction::Pq
			&& std::env::var("MOONSHINE_HDR_LUMINANCE").as_deref() == Ok("1")
			&& let Err(error) = converter.enable_luminance()
		{
			tracing::warn!(%error, "HDR luminance diagnostics unavailable");
		}
		let packetizer =
			Packetizer::new(ctx.encrypt_video, pipeline.keys_rx.clone()).with_fec_pool(pipeline.fec_pool.clone());

		// The encoder is asynchronous: each `encode()` returns a future that
		// resolves with that frame's packet once the GPU finishes. We hand each
		// future, together with its per-frame context, to a dedicated consumer
		// thread (in submission order) which awaits it and packetizes/sends — so
		// packets go out as soon as the GPU finishes, independent of this loop's
		// cadence. It is an OS thread so CPU-bound packetization and FEC never
		// occupy a Tokio worker.
		let credits = Arc::new(FrameCredits::new(conventional_credit_limit()));
		let fec = config.fec(ctx);
		let initial_parity = fec.controller(false).percentage();
		let mut budget = EncoderBudget::new(fec.mode, initial_parity, ctx.bitrate as u64, io.audio_repeats.clone());
		// Before the consumer takes them over.
		let skipped = pipeline.handover.frames();
		let encoder_done = Arc::new(OnceLock::new());
		let (consumer_tx, consumer_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT + 2);
		let consumer = ConsumerThread::spawn(
			&io.runtime,
			"video-packetize",
			run_packet_consumer(
				consumer_rx,
				ConsumerOutputs {
					packets: io.packets.clone(),
					stats: io.stats.clone(),
					telemetry: io.telemetry.clone(),
					context: ctx.clone(),
					config: config.clone(),
					handover: pipeline.handover.clone(),
					jumbo: pipeline.jumbo.clone(),
				},
				packetizer,
				EncoderLink {
					credits: credits.clone(),
					generation: io.generation,
					key_frame: io.commands.idr_tx.clone(),
					parity_level: budget.level(),
					packet_buffers: encoder.packet_buffer_pool(),
					done: encoder_done.clone(),
				},
				io.commands.fec_feedback.clone(),
				io.commands.loss_reports.clone(),
				pipeline.authorization_rx.clone(),
			),
		)?;

		let overlays = OverlaySupport::declare(
			&io.frames,
			OverlayCaps::PIXELS
				.union(OverlayCaps::DMABUF)
				.union(OverlayCaps::PQ_SOURCE),
		);
		// A client that keeps playing keeps the bitrate it runs at.
		let installed = match skipped.and_then(|_| io.commands.rate.applied()) {
			Some(bitrate) => {
				let installed = encoder.set_bitrate(bitrate)?;
				send_blocking(&consumer_tx, ConsumerMessage::PacingBitrate(u64::from(installed)))
					.map_err(|_| "video consumer stopped before its first frame")?;
				installed
			},
			None => install_negotiated_rate(&mut encoder, ctx)?,
		};
		budget.set_cap(u64::from(installed));
		Ok(Self {
			_overlays: overlays,
			importer: DmaBufImporter::new(pipeline.capture_context.clone()),
			consumer,
			consumer_tx,
			ctx,
			config,
			demand: &pipeline.demand,
			frames: &io.frames,
			commands: &mut io.commands,
			generation: &mut io.generation,
			hdr_metadata: &io.hdr_metadata,
			stop: &io.stop,
			telemetry: &io.telemetry,
			credits,
			rate: EncoderRate {
				budget,
				installed,
				pending: None,
			},
			recovery: LossRecovery::continuing(skipped.unwrap_or(0)),
			failures: FailurePolicy::replacing_encoder(),
			encoder_done,
			frame_interval: Duration::from_secs_f64(1.0 / ctx.fps as f64),
			still: StillPicture::new(Duration::from_secs_f64(1.0 / ctx.fps as f64)),
			has_encoded: false,
			last_output: false,
			last_dynamic_hdr_luminance: None,
			last_dolby_vision: false,
			last_vrr_capture: false,
			last_capture_origin: CaptureOrigin::default(),
			signaled: Some(color_description_for(ctx.format)?),
			hdr_state,
			metadata_refresh: hdr_sei::MetadataRefresh::default(),
			last_frame_time: Instant::now(),
			last_drop_warning: None,
			convert_window: convert::ConvertWindow::default(),
			true_hdr_failed: false,
			true_hdr_active: false,
			converter,
			encoder,
		})
	}

	fn run(mut self) -> Result<LoopExit, LoopError> {
		match self.encode_until_exit() {
			Ok(exit) => self.finish(exit),
			Err(error) if error.replace_encoder => self.retire(error),
			Err(error) => {
				if self.converter.stalled {
					// The pending conversion writes this encoder's input, and a
					// chained encode waits for it: the encoder cannot be freed,
					// and its own teardown would wait for the stopped GPU.
					crate::kept::keep(self.encoder);
				}
				Err(error)
			},
		}
	}

	/// Give up an encoder that stopped working, for a new one. That needs every
	/// frame it was given to be done: otherwise the driver may still use the
	/// encoder and freeing it could wait without end, so it is kept and the
	/// stream ends.
	fn retire(mut self, cause: LoopError) -> Result<LoopExit, LoopError> {
		if let Err(error) = self.encoder.flush() {
			let device_lost = error.device_lost();
			if !device_lost {
				crate::kept::keep(self.encoder);
			}
			return Err(LoopError {
				message: format!("{cause}; {error}"),
				device_lost,
				replace_encoder: false,
			});
		}
		// The consumer leaves the client's frame numbers for the next encoder.
		drop(self.consumer_tx);
		self.consumer.join()?;
		Ok(LoopExit::ReplaceEncoder(cause))
	}

	/// Serve commands and captures until the epoch ends.
	fn encode_until_exit(&mut self) -> Result<LoopExit, LoopError> {
		while !self.stop.is_shutdown_triggered() {
			let wakes = self.demand.wakes();
			// Tells the compositor whether anyone watches (detached_frame_rate).
			self.frames.set_delivering(self.demand.wanted());
			if let Ok(command) = self.commands.reconfigure.try_recv() {
				self.commands.rate.activate(command.generation);
				self.frames.reset();
				// The drain guarantees every packet from the old encoder epoch is
				// consumed before the new one is activated.
				return Ok(LoopExit::Reconfigure(command));
			}
			while let Ok(activation) = self.commands.reset.try_recv() {
				self.restart_for_client(activation)?;
			}
			// A new bitrate waits for the next encoder.
			if let Some(message) = self.encoder_done.get() {
				return Err(LoopError {
					message: message.clone(),
					device_lost: false,
					replace_encoder: true,
				});
			}
			self.install_requested_rate()?;
			self.fit_parity_into_rate();
			self.collect_requests();
			// Release the encoder of a long-detached client once nothing is in
			// flight, through the same drain as a reconfiguration.
			if self.demand.release_due() && self.credits.outstanding() == 0 {
				return Ok(LoopExit::Release);
			}

			match self.next_capture(wakes) {
				Ok(frame) => {
					self.telemetry.rates.captured();
					if self.encode_capture(frame)?.is_break() {
						break;
					}
				},
				Err(RecvTimeoutError::Timeout) => self.without_capture()?,
				Err(RecvTimeoutError::Disconnected) => {
					tracing::debug!("Frame channel disconnected - compositor stopped");
					break;
				},
			}
		}
		Ok(LoopExit::Stop)
	}

	/// Drain in-flight encodes (a barrier, so every packet reaches the
	/// consumer), then wait for the consumer to send the remaining packets. A
	/// consumer that stopped on a terminal failure ends the stream.
	fn finish(mut self, exit: LoopExit) -> Result<LoopExit, LoopError> {
		if let Err(error) = self.encoder.flush() {
			tracing::warn!(%error, "Failed to flush the encoder at the end of its epoch");
		}
		drop(self.consumer_tx);
		self.consumer.join()?;
		Ok(exit)
	}

	/// Keep the encoder for a resumed client, but restart the stream.
	///
	/// Moonlight starts every (re)connected session with its frame counter at 1
	/// and waits for an IDR. Because we keep the pipeline running across a resume,
	/// the frame number would keep climbing, so a reconnecting client would see
	/// the first frame's index as a huge jump from its expected 1 — counted as
	/// ~100% frame loss within its sampling window, which immediately trips
	/// CONN_STATUS_POOR ("Your network connection isn't performing well"). Reset
	/// the frame and RTP sequence counters and force an IDR so the resumed client
	/// sees a clean stream starting from frame 1.
	fn restart_for_client(&mut self, activation: EpochActivation) -> Result<(), LoopError> {
		tracing::info!("Resetting video frame counter for resumed client and forcing IDR.");
		self.frames.reset();
		self.last_dynamic_hdr_luminance = None;
		self.last_dolby_vision = false;
		self.demand.reset_attach_grace();
		let generation = activation.generation;
		// The consumer orders activation after every old encoder future/batch.
		send_blocking(&self.consumer_tx, ConsumerMessage::ResetCounters(activation))
			.map_err(|_| "video consumer stopped during resume")?;
		// Keep the active generation if a later live resize fails and the
		// encoding loop has to recreate this mode without another activation.
		*self.generation = generation;
		self.commands.rate.activate(generation);
		self.rate.pending = None;
		self.rate.installed = install_negotiated_rate(&mut self.encoder, self.ctx)?;
		self.rate.budget.restart(u64::from(self.rate.installed));
		self.recovery.restart(self.encoder.next_display_order());
		self.encoder.request_idr();
		Ok(())
	}

	/// Give a live bitrate request to the encoder. It is reported as applied
	/// once a frame encoded with it was submitted.
	fn install_requested_rate(&mut self) -> Result<(), LoopError> {
		let Some(mut rate) = self.commands.rate.take() else {
			return Ok(());
		};
		match self.encoder.set_bitrate(rate.requested()) {
			Ok(accepted) => {
				if let Some(old) = self.rate.pending.take() {
					old.finish(RateState::Superseded, None, None);
				}
				rate.stage(accepted);
				self.rate.pending = Some(rate);
				self.rate.budget.set_cap(u64::from(accepted));
				send_blocking(&self.consumer_tx, ConsumerMessage::PacingBitrate(u64::from(accepted)))
					.map_err(|_| "video packet channel closed")?;
			},
			Err(error) => rate.finish(RateState::Failed, None, Some(error.to_string())),
		}
		Ok(())
	}

	/// The rate reported to the client stays the stream's bitrate; only the
	/// encoder's share of it makes room for automatic parity.
	fn fit_parity_into_rate(&mut self) {
		let budget = &mut self.rate.budget;
		let Some(video) = budget.poll(Instant::now()) else {
			return;
		};
		match self.encoder.set_bitrate(u32::try_from(video).unwrap_or(u32::MAX)) {
			Ok(applied) => tracing::debug!(
				bitrate_bps = budget.cap(),
				parity_percentage = budget.percent(),
				video_bitrate_bps = applied,
				"Video budget leaves room for automatic FEC and repeated audio"
			),
			Err(error) => tracing::warn!(%error, "Cannot fit automatic FEC inside the video bitrate"),
		}
	}

	fn request_key_frame(&mut self) {
		self.encoder.request_idr();
		self.recovery.key_frame = true;
	}

	/// Take what the client asked for since the last call into the next submitted
	/// frame. A capture can take a whole interval to arrive, so this runs before
	/// that wait and again after it: a request read only before it would be
	/// answered a frame late.
	fn collect_requests(&mut self) {
		self.collect_key_frame_requests();
		self.collect_losses();
	}

	fn collect_key_frame_requests(&mut self) {
		loop {
			match self.commands.idr.try_recv() {
				Ok(()) => tracing::debug!("IDR frame requested"),
				Err(TryRecvError::Lagged(n)) => tracing::debug!("IDR frame channel lagged by {n} messages."),
				Err(TryRecvError::Closed | TryRecvError::Empty) => break,
			}
			self.request_key_frame();
		}
	}

	/// Answer the client's loss reports. An invalidation takes effect on the
	/// next submitted frame, which then predicts from a surviving reference
	/// instead of forcing an IDR (the encoder still falls back to an IDR when no
	/// reference survives).
	fn collect_losses(&mut self) {
		loop {
			match self.commands.references.try_recv() {
				Ok(ReferenceReport::Decoded(frame)) => {
					if let Some(display_order) = self.recovery.display_order(frame) {
						self.encoder.acknowledge_reference(display_order);
					}
				},
				Ok(ReferenceReport::Lost { first, last }) => match self.recovery.lost(first, last) {
					LossAnswer::KeyFrame => self.request_key_frame(),
					LossAnswer::AlreadyAnswered => tracing::trace!(
						"Skipping reference frame invalidation from client frame {first}, already answered"
					),
					LossAnswer::InvalidateFrom(display_order) => {
						let recovered = self.encoder.invalidate_reference_frames(display_order);
						tracing::debug!(
							first,
							last,
							display_order,
							recovered,
							"The client lost frames; without an intact reference a key frame follows"
						);
						self.recovery.invalidated(display_order, recovered);
					},
				},
				Err(TryRecvError::Lagged(n)) => {
					// Missed some loss reports; force an IDR to be safe.
					tracing::debug!("Invalidation channel lagged by {n} messages; forcing IDR.");
					self.request_key_frame();
				},
				Err(TryRecvError::Closed | TryRecvError::Empty) => break,
			}
		}
	}

	/// Wait up to a frame interval for a capture. None are requested while no
	/// client can receive them (PERF-001).
	///
	/// While every credit is held, sleep until one is released rather than for a
	/// whole interval: demand is then raised as soon as the oldest frame
	/// completes, and the capture lands on the next refresh tick.
	fn next_capture(&self, wakes: u64) -> Result<ExportedFrame, RecvTimeoutError> {
		let mut timeout = self.frame_interval;
		if self.demand.wanted() && !self.credits.available() {
			let waited = Instant::now();
			if !self.credits.wait_available(self.frame_interval) {
				timeout = self.frame_interval.saturating_sub(waited.elapsed());
			}
		}
		if self.demand.wanted() {
			self.frames.recv_timeout_if(timeout, self.credits.available())
		} else {
			self.demand.wait_paused(self.frames, wakes)
		}
	}

	/// No capture arrived: the scene is static, or nobody watches it.
	fn without_capture(&mut self) -> Result<(), LoopError> {
		self.collect_requests();
		// The consumer gives an encoder up before it asks for a key frame, which
		// the next encoder then begins with. This one may take a second to refuse
		// another frame.
		if self.encoder_done.get().is_some() {
			return Ok(());
		}
		let sharpen = self.still.due(Instant::now());
		if (self.recovery.awaits_frame() || self.rate.pending.is_some() || sharpen)
			&& self.has_encoded
			&& self.last_output
			&& self.credits.available()
			&& self.demand.may_replay(2 * self.frame_interval)
		{
			self.replay_last_frame()?;
		}
		if !self.demand.wanted() {
			// No client: captures are not requested, so none arrive.
			self.last_frame_time = Instant::now();
		} else if !self.recovery.key_frame && self.last_frame_time.elapsed() > Duration::from_secs(5) {
			tracing::warn!("No frames received for 5 seconds");
			self.last_frame_time = Instant::now();
		}
		Ok(())
	}

	/// Encode the latest converted frame again (see [`encode_static_recovery`]),
	/// for a client that waits for a frame, a rate that waits for one, or to
	/// sharpen a picture that stopped changing.
	fn replay_last_frame(&mut self) -> Result<(), LoopError> {
		if self.recovery.awaits_frame() || self.rate.pending.is_some() {
			tracing::debug!("Re-encoding last frame for pending recovery or rate control (no re-import)");
		}
		// A replay has no new source frame; timestamp the submission now.
		let now = Instant::now();
		let converter = &mut self.converter;
		let restore = |_: &mut ConventionalEncoder, target: Target| -> Result<(), EncodeError> {
			match converter.copy_last_output(target) {
				Ok(true) => Ok(()),
				Ok(false) => Err(EncodeError::native("no converted frame to recover from")),
				Err(e) => Err(conversion_error(e)),
			}
		};
		let display_order = self.encoder.next_display_order();
		match encode_static_recovery(&mut self.encoder, restore) {
			Ok(future) => {
				let submitted_at = Instant::now();
				let context = FrameContext {
					created_at: now,
					// A replay shows the old content again now.
					source_time: now,
					new_content: false,
					vrr_capture: self.last_vrr_capture,
					capture_origin: self.last_capture_origin,
					channel_wait: Duration::ZERO,
					import: Duration::ZERO,
					convert: Duration::ZERO,
					slot_wait: Duration::ZERO,
					outstanding: 0,
					submit: submitted_at.duration_since(now),
					submitted_at,
					inject_hdr: self.signals_pq(),
					recovers_invalidation: false,
					hdr_metadata: self.hdr_state.metadata,
					luminance: self.last_dynamic_hdr_luminance.clone(),
					inject_hdr10_plus: self.ctx.hdr10_plus && self.signals_pq(),
					inject_dolby_vision: self.last_dolby_vision && self.last_dynamic_hdr_luminance.is_some(),
				};
				self.telemetry.rates.repeated();
				self.still.repeated(now);
				// A consumer that is gone is noticed with the next capture.
				self.hand_to_consumer(context, future, display_order);
			},
			Err(error) => {
				self.restore_installed_rate(&error)?;
				// The key frame stays pending and is retried on the next frame.
				apply_failure(&mut self.failures, &encoder_failure(EncodeStage::Submit, &error), None)?;
			},
		}
		Ok(())
	}

	/// Pass a submitted frame on with the credit it holds until it is sent.
	/// Returns false when the consumer is gone.
	fn hand_to_consumer(&mut self, context: FrameContext, future: PacketFuture, display_order: u64) -> bool {
		let (credit, outstanding) = self.credits.take();
		if let Some(rate) = self.rate.pending.take() {
			self.rate.installed = rate.accepted();
			rate.finish(RateState::Applied, Some(display_order), None);
		}
		// Any requested key frame applies to this submitted frame.
		let recovers_invalidation = self.recovery.submitted(self.encoder.next_display_order());
		let context = FrameContext {
			outstanding: outstanding.min(u8::MAX as usize) as u8,
			recovers_invalidation,
			..context
		};
		send_blocking(&self.consumer_tx, ConsumerMessage::Frame(context, future, credit)).is_ok()
	}

	/// A frame with a staged rate was not submitted: report the rate as failed
	/// and return to the one before it.
	fn restore_installed_rate(&mut self, error: &EncodeError) -> Result<(), LoopError> {
		if let Some(rate) = self.rate.pending.take() {
			rate.finish(RateState::Failed, None, Some(error.to_string()));
			self.encoder.set_bitrate(self.rate.installed)?;
			self.rate.budget.set_cap(u64::from(self.rate.installed));
		}
		Ok(())
	}

	fn signals_pq(&self) -> bool {
		self.ctx.format.transfer == TransferFunction::Pq
			&& self.signaled.is_some_and(|description| description.is_hdr())
	}

	/// Drop `frame` for `failure`, releasing its source if no GPU work can
	/// still read it.
	fn drop_capture(&mut self, frame: &ExportedFrame, failure: &EncodeFailure) -> Result<Recovery, LoopError> {
		apply_failure(&mut self.failures, failure, Some(&frame.consumed))
	}

	/// Convert and submit one capture. Breaks when the consumer is gone.
	fn encode_capture(&mut self, mut frame: ExportedFrame) -> Result<ControlFlow<()>, LoopError> {
		const NEXT: ControlFlow<()> = ControlFlow::Continue(());
		// Drop-to-catch-up: if the consumer (packetize/network-send) is too far
		// behind, skip this capture *before* encoding it so the stream stays
		// realtime instead of accumulating latency. Dropping pre-encode keeps the
		// encoded P-frame chain valid (a skipped frame never enters the encoder's
		// reference state). A replay also waits for a credit so recovery cannot
		// create an unbounded hidden queue.
		if !self.credits.available() {
			self.warn_backpressure();
			frame.consumed.store(true, Ordering::Release);
			return Ok(NEXT);
		}

		let received_at = Instant::now();
		// A composited capture is handed over before its render finished. Importing
		// it reads nothing, so that is done while the render still runs. Only this
		// thread submits to the encoders' device, and nothing until the conversion,
		// so no other work is made to wait for the render.
		let Some(input) = self.acquire_input(&mut frame)? else {
			return Ok(NEXT);
		};
		if let Err(error) = frame.wait_ready(RENDER_READY_BOUND) {
			let failure = EncodeFailure::new(EncodeStage::Import, Recovery::Terminal, SourceAccess::Unknown, error);
			self.drop_capture(&frame, &failure)?;
			return Ok(NEXT);
		}
		let ready_at = Instant::now();
		let (hdr_metadata, metadata_key_frame) = self.follow_hdr_metadata(&frame, ready_at);

		self.collect_requests();
		let display_order = self.encoder.next_display_order();
		let conversion = self.convert(
			&input.source,
			input.format,
			&frame,
			&layers(&frame, &input.layers),
			input.target,
		);
		let luminance = match conversion.converted {
			Ok(luminance) => luminance,
			Err(error) => {
				self.last_output = false;
				self.last_dynamic_hdr_luminance = None;
				if metadata_key_frame {
					self.metadata_refresh.failed();
				}
				let recovery = self.conversion_failed(&frame, input, &error, conversion.encode);
				if self.converter.true_hdr_access_unknown() {
					// Pending Vulkan/CUDA work can still refer to the original
					// capture or a late layer. Retain their leases with the imports.
					crate::kept::keep(frame);
				}
				recovery?;
				return Ok(NEXT);
			},
		};
		if self.config.log_stats {
			self.convert_window.maybe_log(self.converter.async_compute);
		}
		let true_hdr_active = matches!(frame.sdr_to_hdr, Some(SdrToHdr::TrueHdr { .. }));
		if true_hdr_active && !self.true_hdr_active {
			tracing::info!(target: "moonshine_core::auto_hdr", backend = "true_hdr", "Auto HDR backend active");
		}
		self.true_hdr_active = true_hdr_active;

		// The DMA-BUF content has been read into the encoder's input image —
		// signal the compositor that this GBM buffer is free.
		frame.consumed.store(true, Ordering::Release);
		self.last_output = true;
		// Store the measurement only alongside the matching output. A
		// conversion to SDR, TrueHDR or a frame with no valid measurement
		// replaces it even when the subsequent encode fails.
		let inject_hdr10_plus = self.ctx.hdr10_plus && self.signals_pq() && !true_hdr_active;
		let inject_dolby_vision = frame.sdr_to_hdr.is_none()
			&& luminance.is_some()
			&& match self.ctx.dolby_vision {
				Some(crate::session::stream::video::DolbyVisionProfile::Pq) => {
					self.signals_pq()
						&& matches!(
							frame.color_space,
							FrameColorSpace::Bt2020Pq | FrameColorSpace::ScrgbLinear
						)
				},
				// HLG stays active across SDR and HDR content. The SDR reference
				// white is part of the HLG base and is measured in the same units.
				Some(crate::session::stream::video::DolbyVisionProfile::Hlg) => {
					self.ctx.format.transfer == TransferFunction::Hlg
				},
				None => false,
			};
		if self.last_dolby_vision != inject_dolby_vision {
			// NVENC submits below, after conversion. A change of RPU
			// availability must be decodable from this picture onward.
			self.request_key_frame();
			tracing::debug!(target: "moonshine_core::dolby_vision", active = inject_dolby_vision,
				"Changed native HDR metadata availability");
		}
		self.last_dolby_vision = inject_dolby_vision;
		self.last_dynamic_hdr_luminance = if inject_hdr10_plus || inject_dolby_vision {
			luminance.clone()
		} else {
			None
		};
		let (target, slot_wait) = (input.target, input.slot_wait);

		// Encoders without GPU chaining (VA-API, NVENC) submit now that the
		// conversion has completed. Their drivers submit without this Vulkan
		// device, so the imports below, still alive, do not delay them.
		let (encoded, submit, submitted_at) = match conversion.encode {
			Some(encoded) => (encoded, conversion.submit, conversion.finished_at),
			None => {
				let started = Instant::now();
				let encoded = self.encoder.encode(target);
				let finished = Instant::now();
				(encoded, finished.duration_since(started), finished)
			},
		};
		// Keep no client buffer imported between frames. Implicit
		// synchronization makes this device's later submissions, the
		// video encode among them, wait for whatever the game is
		// rendering into any buffer that stays imported: under a
		// GPU-bound game at 4K60 that added ~8.5 ms to every frame
		// (frame age 14.3 ms; 5.8 ms imported per frame). Mapping each
		// new import costs ~0.3 ms of submission time when the GPU is
		// otherwise idle; see PIPELINE_OPTIMIZATION.md.
		// The converter destroyed its views of them after its fence.
		drop(input);

		match encoded {
			Ok(future) => {
				self.failures.record_success();
				self.telemetry.rates.submitted();
				if !frame.unchanged {
					self.still.changed(Instant::now());
				}
				self.last_vrr_capture = frame.vrr_capture;
				self.last_capture_origin = frame.origin;
				let context = FrameContext {
					created_at: frame.created_at,
					source_time: frame.source_time,
					new_content: true,
					vrr_capture: frame.vrr_capture,
					capture_origin: frame.origin,
					channel_wait: received_at.duration_since(frame.created_at),
					import: ready_at.duration_since(received_at).saturating_sub(slot_wait),
					convert: conversion.convert,
					slot_wait,
					outstanding: 0,
					submit,
					submitted_at,
					inject_hdr: self.signals_pq(),
					recovers_invalidation: false,
					hdr_metadata,
					luminance,
					inject_hdr10_plus,
					inject_dolby_vision,
				};
				if !self.hand_to_consumer(context, future, display_order) {
					tracing::debug!("Packet consumer gone; stopping encoding loop.");
					return Ok(ControlFlow::Break(()));
				}
			},
			Err(error) => {
				if metadata_key_frame {
					self.metadata_refresh.failed();
				}
				self.restore_installed_rate(&error)?;
				// The input was converted but never encoded: re-anchor the
				// reference chain with an IDR on the next frame.
				let failure = encoder_failure(EncodeStage::Submit, &error);
				if apply_failure(&mut self.failures, &failure, None)? == Recovery::RequestIdr {
					self.request_key_frame();
				}
			},
		}
		if !self.recovery.key_frame {
			self.last_frame_time = Instant::now();
		}
		self.has_encoded = true;
		Ok(NEXT)
	}

	/// Import a capture and its layers, and wait for an encoder input. `None`
	/// when the frame was dropped.
	fn acquire_input(&mut self, frame: &mut ExportedFrame) -> Result<Option<EncodeInput>, LoopError> {
		tracing::trace!(
			"Received frame: format=0x{:08X}, modifier={:#x}, {}x{}, planes={}",
			frame.format,
			frame.modifier,
			frame.width,
			frame.height,
			frame.planes().len()
		);
		let not_imported = |message| {
			EncodeFailure::new(
				EncodeStage::Import,
				Recovery::DropFrame,
				SourceAccess::NotSubmitted,
				message,
			)
		};
		// Imported for this conversion only (see `DmaBufImporter`). A fresh import
		// is in UNDEFINED layout and owned by the foreign producer; the conversion
		// acquires it.
		let (source, format) = match self.import_source(frame) {
			Ok(source) => source,
			Err(message) => {
				self.drop_capture(frame, &not_imported(message))?;
				return Ok(None);
			},
		};
		let layers = match self.import_layers(frame) {
			Ok(layers) => layers,
			Err(message) => {
				self.drop_capture(frame, &not_imported(message))?;
				return Ok(None);
			},
		};
		if let Err(error) = self.select_auto_hdr(frame) {
			frame.consumed.store(true, Ordering::Release);
			return Err(error);
		}
		// Blocks until the readback of the frame submitted earlier into this slot
		// has freed it (the encoder's pipeline depth).
		let slot_started = Instant::now();
		let target = match self.encoder.input_target() {
			Ok(target) => target,
			Err(error) => {
				let failure = EncodeFailure::new(
					EncodeStage::Submit,
					if error.device_lost() {
						Recovery::Terminal
					} else {
						Recovery::RequestIdr
					},
					SourceAccess::NotSubmitted,
					format!("no encoder input available: {error}"),
				)
				.with_device_lost(error.device_lost());
				if self.drop_capture(frame, &failure)? == Recovery::RequestIdr {
					self.request_key_frame();
				}
				return Ok(None);
			},
		};
		let (color_space, white_nits) = self.follow_color(frame)?;
		self.converter
			.set_color(color_space, self.ctx.format.range == ColorRange::Full, white_nits);
		Ok(Some(EncodeInput {
			source,
			format,
			layers,
			target,
			slot_wait: slot_started.elapsed(),
		}))
	}

	fn select_auto_hdr(&mut self, frame: &mut ExportedFrame) -> Result<(), LoopError> {
		self.converter.clear_true_hdr();
		let Some(SdrToHdr::TrueHdr { parameters, fallback }) = frame.sdr_to_hdr else {
			return Ok(());
		};
		if self.true_hdr_failed && fallback {
			frame.sdr_to_hdr = Some(SdrToHdr::VulkanItm(parameters));
			return Ok(());
		}
		let selected = if frame.scale_to_stream {
			Err("TrueHDR needs an output-sized game layer".into())
		} else {
			let mut effect = parameters;
			if self.ctx.format.transfer == TransferFunction::Hlg && parameters.true_hdr_compatible() {
				effect.peak_nits = effect.peak_nits.min(HLG_REFERENCE_PEAK_NITS);
			}
			self.converter.enable_true_hdr(effect, frame.color_space)
		};
		match selected {
			Ok(()) => Ok(()),
			Err(error) if fallback => {
				tracing::warn!(target: "moonshine_core::auto_hdr", %error, backend = "vulkan_itm", "TrueHDR unavailable, using Vulkan ITM");
				self.true_hdr_failed = true;
				frame.sdr_to_hdr = Some(SdrToHdr::VulkanItm(parameters));
				Ok(())
			},
			Err(error) => Err(format!("Requested TrueHDR is unavailable: {error}").into()),
		}
	}

	fn warn_backpressure(&mut self) {
		if self
			.last_drop_warning
			.is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
		{
			tracing::warn!(
				encoder_in_flight = self.credits.outstanding(),
				consumer_queue = self.consumer_tx.max_capacity() - self.consumer_tx.capacity(),
				"Video encode backpressure: packet consumer is behind; dropping captured \
				 frames before encode to stay realtime."
			);
			self.last_drop_warning = Some(Instant::now());
		}
	}

	/// Import the capture's DMA-BUF. The raw descriptors are borrowed from the
	/// frame's source lease, which `frame` holds for the whole conversion; the
	/// importer duplicates what it keeps.
	fn import_source(&self, frame: &ExportedFrame) -> Result<(DmaBufImport, vk::Format), String> {
		let mut planes = [DmaBufPlane {
			fd: 0,
			offset: 0,
			stride: 0,
			modifier: 0,
		}; MAX_PLANES];
		let count = frame.planes().len().min(MAX_PLANES);
		for (plane, exported) in planes.iter_mut().zip(frame.planes()) {
			*plane = DmaBufPlane {
				fd: exported.fd.as_raw_fd(),
				offset: exported.offset,
				stride: exported.stride,
				modifier: frame.modifier,
			};
		}
		if count == 0 {
			return Err("compositor exported a DMA-BUF without planes".into());
		}
		let format = drm_fourcc_to_vk(frame.format)?;
		let import = self
			.importer
			.import(frame.width, frame.height, format, &planes[..count])
			.map_err(|e| format!("failed to import DMA-BUF: {e}"))?;
		Ok((import, format))
	}

	/// DMA-BUF layers are imported for this conversion like the source.
	fn import_layers(&self, frame: &ExportedFrame) -> Result<LayerImports, String> {
		let mut imports = LayerImports::default();
		for (import, layer) in imports.iter_mut().zip(&frame.overlays) {
			if let Some(FrameOverlay {
				content: OverlayContent::Dmabuf { dmabuf, .. },
				..
			}) = layer
			{
				*import = Some(
					import_overlay(&self.importer, dmabuf)
						.map_err(|e| format!("failed to import overlay DMA-BUF: {e}"))?,
				);
			}
		}
		Ok(imports)
	}

	/// Select the frame's conversion: its color space and the SDR reference
	/// white in nits ([`frame_color`]).
	///
	/// In HDR mode the encoder's signalling also follows the frame.
	fn follow_color(&mut self, frame: &ExportedFrame) -> Result<(ColorSpace, f32), LoopError> {
		if self.ctx.format.transfer == TransferFunction::Hlg {
			// The stream keeps HLG even over SDR launch screens so the decoder
			// sees the same transfer until a new epoch is negotiated.
			return Ok(match frame.sdr_to_hdr {
				Some(SdrToHdr::VulkanItm(itm)) => (
					ColorSpace::AutoHdrHlg(itm, frame.color_space),
					f32::from(itm.sdr_white_nits),
				),
				// Decode the effect's BT.2020 PQ output before blending
				// SDR layers and applying the HLG transfer.
				Some(SdrToHdr::TrueHdr { parameters, .. }) => (
					ColorSpace::Hlg(FrameColorSpace::Bt2020Pq),
					f32::from(parameters.sdr_white_nits),
				),
				_ => (
					ColorSpace::Hlg(frame.color_space),
					super::color::BT2408_SDR_REFERENCE_NITS,
				),
			});
		}
		let (space, description, white_nits) = frame_color(self.ctx.format, frame.color_space);
		if !self.ctx.format.hdr {
			// One description for the whole SDR session, signaled at creation.
			return Ok((space, white_nits));
		}
		// The reference white only matters for the scRGB path: per IEC 61966-2-2,
		// scRGB 1.0 == 80 cd/m². The other paths ignore it.
		let (space, description, white_nits) = match frame.sdr_to_hdr {
			Some(SdrToHdr::VulkanItm(itm)) => (
				ColorSpace::AutoHdr(itm),
				ColorDescription::bt2020_pq(),
				f32::from(itm.sdr_white_nits),
			),
			Some(SdrToHdr::TrueHdr { parameters, .. }) => (
				ColorSpace::Bt2020,
				ColorDescription::bt2020_pq(),
				f32::from(parameters.sdr_white_nits),
			),
			Some(SdrToHdr::ReferenceWhite(white_nits)) => (
				ColorSpace::SrgbToBt2020Pq,
				ColorDescription::bt2020_pq(),
				f32::from(white_nits),
			),
			None => (space, description, white_nits),
		};
		let description = signaled(description, self.ctx.format);
		// Switch the encoder's signalling first: the converter follows only once
		// the encoder accepted it, so the two stay in sync.
		if self.signaled != Some(description) {
			tracing::debug!(
				"Switching encoder color description to {description:?} (frame_cs: {:?})",
				frame.color_space
			);
			self.encoder
				.set_color_description(description)
				.map_err(|error| LoopError {
					message: format!("Failed to update encoder color description: {error}"),
					device_lost: error.device_lost(),
					replace_encoder: false,
				})?;
			self.signaled = Some(description);
		}
		Ok((space, white_nits))
	}

	/// Forward HDR mode state changes to the control stream before submitting
	/// the encode, so a metadata-triggered IDR request takes effect on this frame
	/// even when encode chains directly onto the converter's GPU timeline
	/// semaphore. Returns the metadata to inject and whether it made this frame a
	/// key frame.
	fn follow_hdr_metadata(&mut self, frame: &ExportedFrame, now: Instant) -> (Option<HdrMetadata>, bool) {
		if self.ctx.format.transfer != TransferFunction::Pq {
			return (None, false);
		}
		let mut key_frame = false;
		let state = HdrModeState {
			hlg: false,
			enabled: self.signals_pq(),
			metadata: match frame.sdr_to_hdr {
				Some(SdrToHdr::VulkanItm(itm)) => Some(itm.mastering()),
				Some(SdrToHdr::TrueHdr { parameters, .. }) => Some(parameters.mastering()),
				Some(SdrToHdr::ReferenceWhite(_)) => None,
				None => frame.hdr_metadata,
			},
		};
		// Metadata-only changes keep the PQ color description, so nothing else
		// makes the next frame a key frame carrying it.
		if state.enabled {
			let changed = self.hdr_state.enabled && state.metadata != self.hdr_state.metadata;
			if self.metadata_refresh.due(changed, now) {
				tracing::debug!("HDR metadata changed; encoding a key frame to carry it");
				self.request_key_frame();
				key_frame = true;
			}
		} else {
			self.metadata_refresh.cancel();
		}
		if state != self.hdr_state {
			match (state.enabled, state.metadata) {
				(true, Some(m)) => tracing::info!(
					max_cll = ?m.max_cll,
					max_fall = ?m.max_fall,
					mastering_peak_nits = ?m.mastering.map(|d| d.max_luminance / 10_000),
					"Content switched to HDR (BT.2020/PQ)"
				),
				(true, None) => tracing::info!("Content switched to HDR (BT.2020/PQ)"),
				(false, _) => tracing::info!(
					"Content switched to SDR (sRGB, {} matrix)",
					self.ctx.format.sdr_matrix.label()
				),
			}
			self.hdr_state = state.clone();
			let _ = self.hdr_metadata.send(state);
		}
		(self.hdr_state.metadata, key_frame)
	}

	/// Convert the capture into `target` and, where the encoder can wait for it
	/// on the GPU, submit the encode behind it.
	///
	/// Chaining Vulkan Video encode onto the converter's timeline semaphore
	/// starts VCN as soon as compute finishes on the GPU. The conversion's fence
	/// is then awaited immediately, to release the source DMA-BUF and drop its
	/// import. On RADV the encode's fence stays on the buffer nevertheless (see
	/// PIPELINE_OPTIMIZATION.md).
	fn convert(
		&mut self,
		source: &DmaBufImport,
		format: vk::Format,
		frame: &ExportedFrame,
		layers: &convert::Layers<'_>,
		target: Target,
	) -> Conversion {
		let started = Instant::now();
		let window = &mut self.convert_window;
		if !self.encoder.supports_gpu_chain() {
			let converted = self
				.converter
				.convert(source, format, true, frame.scale_to_stream, layers, target)
				.map(|outcome| {
					window.record(outcome.gpu_ns, frame.has_overlays());
					outcome.luminance
				})
				.map_err(conversion_error);
			let finished_at = Instant::now();
			return Conversion {
				converted,
				encode: None,
				convert: finished_at.duration_since(started),
				submit: Duration::ZERO,
				finished_at,
			};
		}
		let convert_done =
			match self
				.converter
				.submit_convert(source, format, true, frame.scale_to_stream, layers, target)
			{
				Ok(convert_done) => convert_done,
				Err(error) => {
					return Conversion {
						converted: Err(conversion_error(error)),
						encode: None,
						convert: started.elapsed(),
						submit: Duration::ZERO,
						finished_at: Instant::now(),
					};
				},
			};
		let submit_started = Instant::now();
		let encode = self.encoder.encode_after(target, &[convert_done]);
		let submit = submit_started.elapsed();
		// Always wait on the converter's fence before touching the source import,
		// the layer imports or `frame.consumed`.
		let converted = self
			.converter
			.finish_convert()
			.map(|outcome| {
				window.record(outcome.gpu_ns, frame.has_overlays());
				outcome.luminance
			})
			.map_err(conversion_error);
		let finished_at = Instant::now();
		Conversion {
			converted,
			encode: Some(encode),
			convert: finished_at.duration_since(started).saturating_sub(submit),
			submit,
			finished_at,
		}
	}

	/// Drop a capture whose conversion failed, after establishing that no GPU
	/// work reads its source any more. Where that is not possible, its imports
	/// are never freed.
	fn conversion_failed(
		&mut self,
		frame: &ExportedFrame,
		input: EncodeInput,
		error: &EncodeError,
		chained: Option<Result<PacketFuture, EncodeError>>,
	) -> Result<(), LoopError> {
		// A chained encode still runs and becomes the encoder's reference picture,
		// but its packet is discarded: the next frames would predict from a picture
		// the client never got.
		let encoded = matches!(chained, Some(Ok(_)));
		drop(chained);
		if encoded {
			self.request_key_frame();
		}
		let failure = if error.device_lost() {
			EncodeFailure::new(
				EncodeStage::Convert,
				Recovery::Terminal,
				SourceAccess::Unknown,
				format!("GPU color conversion failed: {error}"),
			)
			.with_device_lost(true)
		} else {
			let context = self.importer.context();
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
					format!("GPU color conversion failed: {error}"),
				),
				Err(wait) => {
					// Nothing runs on a lost device any more.
					let device_lost = wait == vk::Result::ERROR_DEVICE_LOST;
					self.converter.stalled |= !device_lost;
					EncodeFailure::new(
						EncodeStage::Wait,
						Recovery::Terminal,
						SourceAccess::Unknown,
						format!(
							"GPU color conversion failed ({error}) and its completion could not be established: {wait}"
						),
					)
					.with_device_lost(device_lost)
				},
			}
		};
		if self.converter.stalled {
			// Each import holds the Vulkan context, so the device stays, too.
			crate::kept::keep(input);
		}
		self.drop_capture(frame, &failure)?;
		Ok(())
	}
}

/// Install the bitrate negotiated for the epoch; returns what the encoder accepted.
fn install_negotiated_rate(encoder: &mut ConventionalEncoder, ctx: &VideoStreamContext) -> Result<u32, LoopError> {
	let bitrate = ctx.bitrate.try_into().map_err(|_| "bitrate exceeds u32")?;
	Ok(encoder.set_bitrate(bitrate)?)
}

type LayerImports = [Option<DmaBufImport>; MAX_OVERLAYS];

/// The frame's layers as the converter reads them, bottom to top.
fn layers<'a>(frame: &'a ExportedFrame, imports: &'a LayerImports) -> convert::Layers<'a> {
	std::array::from_fn(|slot| {
		let layer = frame.overlays[slot].as_ref()?;
		let input = match &layer.content {
			OverlayContent::Pixels(image) => convert::LayerInput::Pixels(image),
			OverlayContent::Dmabuf { dmabuf, opaque } => convert::LayerInput::Imported {
				import: imports[slot].as_ref()?,
				// Known: the import above accepted it.
				format: drm_fourcc_to_vk(smithay::backend::allocator::Buffer::format(dmabuf).code as u32).ok()?,
				first_use: true,
				opaque: *opaque,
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
	})
}
