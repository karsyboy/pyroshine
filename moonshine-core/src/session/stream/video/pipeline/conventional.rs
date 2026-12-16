//! The H.264, HEVC and AV1 encoding loop.

use super::backend::{ConventionalEncoder, EncodeError, EncoderInput};
use super::convert::{ColorSpace, InputConverter, Target};
use super::dmabuf::{DmaBufImport, DmaBufImporter, DmaBufPlane, MAX_PLANES};
use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
use crate::session::capture::admission::OverlayCaps;
use crate::session::capture::frame::{
	CaptureOrigin, FrameColorSpace, FrameOverlay, HdrModeState, MAX_OVERLAYS, OverlayContent,
};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{EncoderBudget, FecController};
use crate::session::stream::video::transport::packetizer::Packetizer;
use crate::session::stream::video::transport::shard_batch::NetworkCredit;
use crate::session::stream::video::{ColorRange, FrameStats};
use async_shutdown::ShutdownManager;
use pixelforge::{ColorDescription, VideoContext};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::{broadcast, mpsc, watch};

use super::color::{
	BT2408_SDR_REFERENCE_NITS, SCRGB_REFERENCE_WHITE_NITS, color_description_for, drm_fourcc_to_vk, signaled,
};
use super::credits::{MAX_FRAMES_IN_FLIGHT, conventional_can_admit, conventional_credit_limit};
use super::epoch::{EpochActivation, LoopExit};
use super::error::{apply_failure, conversion_error, encoder_failure};
use super::overlay::{OverlaySupport, import_overlay};
use super::worker::{ConsumerThread, send_blocking};
use super::{RENDER_READY_BOUND, VideoPipelineInner, convert, hdr_sei};

mod consumer;
mod latency;

pub(super) use self::consumer::{ConsumerMessage, FrameContext, run_packet_consumer};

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

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every
/// frame it drops until that answer reaches it; a request that reaches the
/// answering frame means the answer was lost too.
pub(super) fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	pub(super) fn run_encoding_loop(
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
		let credit_wake = Arc::new(crate::session::stream::video::transport::shard_batch::CreditWake::default());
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

		// The converter encodes layers into PQ over an HDR game
		// (`layer_signal` in its shaders); PyroWave's scaler does not.
		let _overlay_support = OverlaySupport::declare(
			frame_rx,
			OverlayCaps::PIXELS
				.union(OverlayCaps::DMABUF)
				.union(OverlayCaps::PQ_SOURCE),
		);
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
		let mut pending_rate: Option<crate::session::stream::video::rate::PendingRate> = None;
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
							old.finish(crate::session::stream::video::rate::RateState::Superseded, None, None);
						}
						rate.stage(accepted);
						pending_rate = Some(rate);
						parity_budget.set_cap(u64::from(accepted));
						if send_blocking(&frame_ctx_tx, ConsumerMessage::PacingBitrate(u64::from(accepted))).is_err() {
							return Err("video packet channel closed".to_string());
						}
					},
					Err(error) => rate.finish(
						crate::session::stream::video::rate::RateState::Failed,
						None,
						Some(error.to_string()),
					),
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
									rate.finish(
										crate::session::stream::video::rate::RateState::Applied,
										Some(encoded_order),
										None,
									);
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
										NetworkCredit::with_wake(in_flight.clone(), credit_wake.clone()),
									),
								);
							},
							Err(e) => {
								if let Some(rate) = pending_rate.take() {
									rate.finish(
										crate::session::stream::video::rate::RateState::Failed,
										None,
										Some(e.to_string()),
									);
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
					let chained_encode = matches!(encode_result, Some(Ok(_)));
					drop(encode_result);
					// The chained encode still runs and becomes the encoder's
					// reference picture, but its packet is discarded: the next
					// frames would predict from a picture the client never got.
					if chained_encode {
						encoder.request_idr();
						pending_idr = true;
					}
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
							rate.finish(
								crate::session::stream::video::rate::RateState::Applied,
								Some(encoded_order),
								None,
							);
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
								NetworkCredit::with_wake(in_flight.clone(), credit_wake.clone()),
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
							rate.finish(
								crate::session::stream::video::rate::RateState::Failed,
								None,
								Some(e.to_string()),
							);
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
		// Wait for the consumer to drain and send the remaining packets. A
		// consumer that stopped on a terminal failure ends the stream.
		consumer.join()?;

		Ok(LoopExit::Stop)
	}
}
