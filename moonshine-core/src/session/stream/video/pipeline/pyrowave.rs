//! The PyroWave encoding loop.

use super::failure::{EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess};
use crate::session::capture::admission::OverlayCaps;
use crate::session::capture::frame::{CaptureOrigin, FrameColorSpace, HdrModeState};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::FrameStats;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::pyrowave::{
	PyroWaveEncoder, SOURCE_PATCHES, SOURCE_REVISION, SOURCE_URL, quality_reference_frame_bytes,
};
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{EncoderBudget, FecController};
use crate::session::stream::video::transport::gso_socket::duration_micros_u64;
use crate::session::stream::video::transport::packetizer::{FrameType, Packetizer, prepare_pyrowave_mapped};
use crate::session::stream::video::transport::shard_batch::PyroWaveCompletion;
use async_shutdown::ShutdownManager;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::{broadcast, mpsc, watch};

use super::credits::{MAX_FRAMES_IN_FLIGHT, pyrowave_credit_limit};
use super::epoch::{EpochActivation, LoopExit};
use super::error::apply_failure;
use super::overlay::OverlaySupport;
use super::worker::{ConsumerThread, send_blocking};
use super::{RENDER_READY_BOUND, VideoPipelineInner};

mod consumer;

use self::consumer::{
	PyroWaveBrowserFrame, PyroWaveConsumerMessage, PyroWavePacketTarget, PyroWavePreparedFrame,
	run_pyrowave_packet_consumer,
};

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	pub(super) fn run_pyrowave_encoding_loop(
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
		fec_controller.limit_max(crate::session::stream::video::transport::link_budget::fec_ceiling(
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
			crate::session::stream::video::transport::link_budget::fec_ceiling(
				ctx.path_link_mbps(),
				ctx.packet_size,
				bitrate,
				self.config.fec_max_percentage,
			)
		};
		let mut frame_number = 0u32;
		let mut sequence_number = 0u32;
		let mut rtp_clock = crate::session::stream::video::transport::rtp_clock::RtpClock::new();
		let mut last_fec_warning: Option<std::time::Instant> = None;

		let frame_interval = std::time::Duration::from_secs_f64(1.0 / ctx.fps as f64);
		let mut last_frame_time = std::time::Instant::now();
		let mut consecutive_slow_sends = 0u32;
		let mut last_slow_send_warning: Option<std::time::Instant> = None;
		// Frames admitted and not yet transport-complete (see
		// `DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT`). Capture admission itself ends
		// once a frame is encoded; these credits travel through packetization to
		// the sender and wake this thread when released.
		let credits =
			Arc::new(crate::session::stream::video::transport::shard_batch::FrameCredits::new(pyrowave_credit_limit()));
		let network_queue = Arc::new(crate::session::stream::video::transport::shard_batch::QueueDepth::default());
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
		// Suspend automatic FEC window decay while no client is attached so an
		// attaching client does not inherit 0% parity with zero delivery reports.
		let mut fec_paused = !self.demand.wanted();
		// A live bitrate installed in the encoder, applied once the first frame
		// encoded with it has been sent; tracked by rate_generation so a newer
		// rate never receives an older frame's completion.
		let mut rate_generation = 0u64;
		let mut pending_rate: Option<(u64, crate::session::stream::video::rate::PendingRate)> = None;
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
						crate::session::stream::video::rate::RateState::Applied,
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
							old.finish(crate::session::stream::video::rate::RateState::Superseded, None, None);
						}
						rate_generation = rate_generation.wrapping_add(1);
						rate.stage(u32::try_from(accepted).unwrap_or(u32::MAX));
						pending_rate = Some((rate_generation, rate));
						pending_rate_assigned = false;
					},
					Err(error) => rate.finish(
						crate::session::stream::video::rate::RateState::Failed,
						None,
						Some(error),
					),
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
				// Release only once every encode and send has completed.
				if self.demand.release_due() && credits.outstanding() == 0 {
					drop(frame_ctx_tx);
					consumer.join()?;
					return Ok(LoopExit::Release);
				}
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
}
