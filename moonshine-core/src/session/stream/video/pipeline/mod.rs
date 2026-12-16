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

use std::sync::Arc;

use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc, watch};

use crate::session::SessionKeysReceiver;
use crate::session::capture::frame::HdrModeState;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;

use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::FrameFecStatus;
use crate::session::stream::video::{FrameStats, VideoCodec, VideoStreamConfig, VideoStreamContext};

pub use backend::{EncoderBackend, EncoderPreference, EncoderTable};
pub use convert::ConversionQueueMode;
pub(crate) use dmabuf::KcmpProbe;

use pixelforge::VideoContext;

mod color;
mod conventional;
mod credits;
mod demand;
mod epoch;
mod error;
mod overlay;
mod pyrowave;
mod setup;
mod worker;

use self::demand::{DETACHED_ENCODER_RELEASE, DemandTracker, PAUSED_WAKE_BOUND};
pub(crate) use self::epoch::EpochActivation;
use self::epoch::LoopExit;
use self::error::{EncoderError, encoder_stop_cause};

pub(crate) struct VideoPipeline {}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frame_rx: crate::session::capture::admission::CaptureReceiver,
		config: VideoStreamConfig,
		encoder_table: EncoderTable,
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
		let fec_pool = super::transport::packetizer::fec_thread_pool(config.fec_threads);
		let inner = VideoPipelineInner {
			rate_rx,
			capture_context,
			config,
			encoder_table,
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
	/// The startup probe's backend for each profile; may be empty.
	encoder_table: EncoderTable,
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

impl VideoPipelineInner {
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
}

#[cfg(test)]
mod tests;
