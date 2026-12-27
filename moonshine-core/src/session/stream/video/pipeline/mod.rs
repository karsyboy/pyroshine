//! Video encoding pipeline.
//!
//! One OS thread per stream turns captured frames into encoded packets. This
//! module owns that thread and the order of encoder *epochs* on it: an epoch
//! lasts from an encoder's first frame until a client needs a different one, the
//! encoder stops working, nobody has watched for a while, or the session ends. What is common to every
//! codec lives in its own module (`credits`, `demand`, `epoch`, `overlay`,
//! `failure`, `error`); what an epoch does with a capture is the codec's:
//! `conventional` for H.264, HEVC and AV1, `pyrowave` for PyroWave. Each has a
//! `consumer` that packetizes on a second thread, so the next capture and the
//! previous frame's packets overlap.

pub(crate) mod backend;
mod color;
mod conventional;
pub(crate) mod convert;
mod credits;
mod demand;
pub(crate) mod dmabuf;
mod dolby_vision;
pub(crate) mod encode_caps;
mod epoch;
mod error;
pub(super) mod failure;
mod hdr_sei;
mod io;
pub(crate) mod nvenc;
mod overlay;
mod padding;
mod pyrowave;
mod recovery;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod replacement_tests;
mod setup;
#[cfg(test)]
mod stall_tests;
mod still;
#[cfg(test)]
mod tests;
pub(crate) mod vaapi;
mod worker;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pixelforge::VideoContext;
use tokio::sync::{broadcast, mpsc, watch};

use self::demand::{DETACHED_ENCODER_RELEASE, DemandTracker, PAUSED_WAKE_BOUND};
use self::epoch::{LoopExit, wait_for_epoch_activation};
use self::error::{EncoderError, LoopError, encoder_stop_cause};
use self::failure::Replacements;
use self::io::{Handover, PipelineIo};
use crate::session::capture::admission::CaptureReceiver;
use crate::session::capture::frame::HdrModeState;
use crate::session::error::StreamSetupError;
use crate::session::failure::StopCauseSlot;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec_pool::fec_thread_pool;
use crate::session::stream::video::transport::packet_size::JumboPath;
use crate::session::stream::video::{ClientTelemetry, FrameStats, VideoCodec, VideoStreamConfig, VideoStreamContext};
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

pub use self::backend::{EncoderBackend, EncoderPreference, EncoderTable};
pub(crate) use self::color::color_description_for;
pub use self::convert::ConversionQueueMode;
pub(crate) use self::dmabuf::KcmpProbe;
pub(crate) use self::epoch::{EncoderGate, EpochActivation};
pub(crate) use self::io::EncoderCommands;

/// Longest wait for the compositor's render of a composited capture
/// (`ExportedFrame::wait_ready`): it bounds a GPU that stopped, like the
/// converter's own waits.
const RENDER_READY_BOUND: Duration = Duration::from_secs(5);

/// Everything a stream's encoding thread is started with.
pub(crate) struct VideoPipeline {
	pub config: VideoStreamConfig,
	/// The startup probe's backend for each profile; may be empty.
	pub encoder_table: EncoderTable,
	pub capture_sdr_only: bool,
	pub generation: AuthorizationGeneration,
	pub context: VideoStreamContext,
	pub keys: SessionKeysReceiver,
	/// Frames for a browser's generation are handed over encoded instead of
	/// packetized (see `session::browser`).
	pub authorization: AuthorizationReceiver,
	pub frames: CaptureReceiver,
	pub commands: EncoderCommands,
	/// Nothing is encoded before the client's `StartB` opens it.
	pub start: StartWaiter,
	pub demand: MediaDemand,
	pub packets: mpsc::Sender<VideoPacketMessage>,
	pub jumbo: Arc<JumboPath>,
	pub hdr_metadata: watch::Sender<HdrModeState>,
	pub stats: broadcast::Sender<FrameStats>,
	pub telemetry: Arc<ClientTelemetry>,
	pub audio_repeats: Arc<crate::session::stream::audio::Repeats>,
	pub stop: ShutdownManager<SessionShutdownReason>,
	/// Receives the failure that ends the stream.
	pub stop_cause: StopCauseSlot,
}

impl VideoPipeline {
	/// Start the encoding thread. It ends with the session; a thread that ends
	/// on its own stops the session.
	pub fn spawn(self) -> Result<(), StreamSetupError> {
		tracing::debug!("Initializing video pipeline.");
		let capture_context = self.frames.context().map_err(StreamSetupError::Capture)?;
		let fec_pool = fec_thread_pool(self.config.fec_threads);
		// Called from within the session runtime, which the encoding thread
		// spawns its packet consumers on.
		let runtime = tokio::runtime::Handle::current();

		// Registered before the thread exists: a stop before `StartB`, or a
		// failed spawn, is still accounted for by the session's completion.
		let worker = WorkerGuard::register(&self.stop, SessionShutdownReason::VideoEncoderStopped)?;
		// The encoder sleeps while no client receives frames; a stop must end
		// that sleep at once.
		runtime.spawn({
			let demand = self.demand.clone();
			let stop = self.stop.clone();
			async move {
				stop.wait_shutdown_triggered().await;
				demand.wake();
			}
		});
		let inner = VideoPipelineInner {
			capture_context,
			config: self.config,
			encoder_table: self.encoder_table,
			capture_sdr_only: self.capture_sdr_only,
			context: self.context,
			keys_rx: self.keys,
			demand: DemandTracker::new(self.demand),
			fec_pool,
			stop_cause: self.stop_cause,
			authorization_rx: self.authorization,
			handover: Handover::default(),
			replacements: Replacements::default(),
			replacing_encoder: false,
			jumbo: self.jumbo,
		};
		let io = PipelineIo {
			generation: self.generation,
			runtime,
			frames: self.frames,
			commands: self.commands,
			packets: self.packets,
			hdr_metadata: self.hdr_metadata,
			stats: self.stats,
			telemetry: self.telemetry,
			audio_repeats: self.audio_repeats,
			stop: self.stop,
		};
		let start = self.start;
		std::thread::Builder::new()
			.name("video-pipeline".to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early_to_work();
				// Dropped after `run` has released the encoder, imports and every
				// received frame's source lease.
				let _worker = worker;
				inner.run(io, start);
			})
			.map_err(|source| StreamSetupError::Thread {
				name: "video pipeline",
				source,
			})?;
		Ok(())
	}
}

/// Tell the session manager that this epoch will not start.
fn refuse(pending: &mut Option<EpochActivation>) {
	if let Some(activation) = pending.take() {
		let _ = activation.applied.send(Err(()));
	}
}

struct VideoPipelineInner {
	capture_context: VideoContext,
	config: VideoStreamConfig,
	encoder_table: EncoderTable,
	capture_sdr_only: bool,
	/// The stream as the current epoch negotiated it.
	context: VideoStreamContext,
	keys_rx: SessionKeysReceiver,
	demand: DemandTracker,
	/// FEC thread pool shared by this stream's encoder epochs; its threads end
	/// with the stream.
	fec_pool: Option<Arc<rayon::ThreadPool>>,
	stop_cause: StopCauseSlot,
	authorization_rx: AuthorizationReceiver,
	/// From one encoder to the next while the client keeps playing.
	handover: Handover,
	replacements: Replacements,
	/// The next encoder replaces one that stopped working in the middle of an
	/// epoch, for the same client.
	replacing_encoder: bool,
	/// Whether jumbo packets reach the client.
	jumbo: Arc<JumboPath>,
}

impl VideoPipelineInner {
	fn run(mut self, mut io: PipelineIo, start: StartWaiter) {
		tracing::debug!("Starting video pipeline.");
		if self.wait_for_start(&mut io, &start) {
			self.run_epochs(&mut io);
		}
		tracing::debug!("Video pipeline stopped.");
	}

	/// Wait for `StartB`; false when the stream ends first.
	///
	/// Encoding waits for it, but reconnect commands must not: a client can
	/// complete PLAY and disappear before sending it. Nothing has been produced
	/// yet, so a reset or reconfiguration only records the context and activates
	/// the transport epoch for its generation.
	fn wait_for_start(&mut self, io: &mut PipelineIo, start: &StartWaiter) -> bool {
		loop {
			let wakes = self.demand.wakes();
			if io.stop.is_shutdown_triggered() {
				tracing::debug!("Video pipeline stopped before start signal.");
				return false;
			}
			if start.is_open() {
				return true;
			}
			let mut activations = Vec::new();
			while let Ok(command) = io.commands.reconfigure.try_recv() {
				self.context = command.context;
				activations.push(EpochActivation {
					generation: command.generation,
					applied: command.applied,
					gate: command.gate,
				});
			}
			activations.extend(std::iter::from_fn(|| io.commands.reset.try_recv().ok()));
			for activation in activations {
				if let Err(error) = self.activate_reconfigured_epoch(io, Some(activation)) {
					tracing::error!(%error, "Video epoch activation before start failed");
					return false;
				}
			}
			// StartB, reconfiguration, reset and stop all wake this.
			self.demand.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
		}
	}

	/// Run encoder epochs until the session stops or encoding fails.
	fn run_epochs(&mut self, io: &mut PipelineIo) {
		let mut pending: Option<EpochActivation> = None;
		// What to go back to when there is no encoder for a change of mode.
		let mut previous: Option<VideoStreamContext> = None;
		loop {
			if io.stop.is_shutdown_triggered() {
				refuse(&mut pending);
				return;
			}
			io.frames.reset();
			// Until this epoch's RTP clock starts, no time means anything.
			if self.handover.frames().is_none() {
				io.telemetry.clock.stop();
			}
			self.demand.reset_attach_grace();
			let ended = self.run_epoch(io, &mut pending);
			self.replacing_encoder = false;
			match ended {
				Ok(LoopExit::Reconfigure(command)) => pending = Some(self.reconfigured(command, &mut previous)),
				Ok(LoopExit::ReplaceEncoder(cause)) => {
					if !self.replace_encoder(io, cause, &mut pending, &mut previous) {
						return;
					}
				},
				Ok(LoopExit::Release) => {
					self.handover.take();
					tracing::info!(
						detached_secs = DETACHED_ENCODER_RELEASE.as_secs(),
						"Released the video encoder while no client is attached"
					);
					// The next epoch (reset or reconfiguration) builds a new one.
					pending = wait_for_epoch_activation(
						&self.demand,
						&mut self.context,
						&io.commands.reset,
						&io.commands.reconfigure,
						&io.stop,
					);
					if pending.is_none() {
						return;
					}
				},
				Ok(LoopExit::Stop) => return,
				// `pending` is still here, so the new encoder never ran.
				Err(error) if pending.is_some() && previous.is_some() => {
					tracing::warn!(%error, "No encoder for the client's new mode; keeping the old one");
					self.context = previous.take().expect("checked above");
					refuse(&mut pending);
				},
				// The driver may still be resetting the video engine.
				Err(EncoderError::Setup(error)) if self.replacements.recent(Instant::now()) => {
					if !self.replace_encoder(io, error.into(), &mut pending, &mut previous) {
						return;
					}
				},
				Err(error) => {
					refuse(&mut pending);
					self.fail(io, &error);
					return;
				},
			}
		}
	}

	/// Take over a reconfigured context; returns the epoch to activate for it.
	fn reconfigured(
		&mut self,
		command: VideoReconfigureCommand,
		previous: &mut Option<VideoStreamContext>,
	) -> EpochActivation {
		let old = std::mem::replace(&mut self.context, command.context);
		*previous = command.continues.then_some(old);
		if !command.continues {
			self.handover.take();
		}
		EpochActivation {
			generation: command.generation,
			applied: command.applied,
			gate: command.gate,
		}
	}

	/// Let the next epoch replace the encoder, which stopped working for
	/// `cause`, after a pause if new ones failed before. A client's new epoch
	/// ends the pause. False when the stream ends instead.
	fn replace_encoder(
		&mut self,
		io: &PipelineIo,
		cause: LoopError,
		pending: &mut Option<EpochActivation>,
		previous: &mut Option<VideoStreamContext>,
	) -> bool {
		let failed = Instant::now();
		let Some(pause) = self
			.replacements
			.next(self.handover.frames().unwrap_or_default(), failed)
		else {
			refuse(pending);
			self.fail(io, &EncoderError::Replaced(cause));
			return false;
		};
		tracing::warn!(
			error = %cause,
			attempt = self.replacements.in_a_row(),
			pause_ms = pause.as_millis() as u64,
			"The video encoder stopped working; creating a new one"
		);
		// No capture waits meanwhile.
		io.frames.reset();
		loop {
			let wakes = self.demand.wakes();
			if io.stop.is_shutdown_triggered() {
				refuse(pending);
				return false;
			}
			if let Ok(command) = io.commands.reconfigure.try_recv() {
				refuse(pending);
				*pending = Some(self.reconfigured(command, previous));
				return true;
			}
			if let Ok(activation) = io.commands.reset.try_recv() {
				// This client starts at frame 1.
				refuse(pending);
				self.handover.take();
				*pending = Some(activation);
				return true;
			}
			let left = pause.saturating_sub(failed.elapsed());
			if left.is_zero() {
				self.replacing_encoder = pending.is_none();
				return true;
			}
			self.demand.demand.wait_for_wake(wakes, left);
		}
	}

	/// Report the failure that ends the stream, before this thread's worker
	/// guard stops the session.
	fn fail(&self, io: &PipelineIo, error: &EncoderError) {
		tracing::error!(%error, "Video encoding loop failed");
		if !io.stop.is_shutdown_triggered() {
			self.stop_cause
				.record(encoder_stop_cause(self.context.format.codec, error));
		}
	}

	/// Build the encoder for the current context and run it. `pending` is taken
	/// once there is an encoder to activate it for, so a failed setup leaves it
	/// to the caller to refuse.
	fn run_epoch(&self, io: &mut PipelineIo, pending: &mut Option<EpochActivation>) -> Result<LoopExit, EncoderError> {
		if self.context.format.codec == VideoCodec::PyroWave {
			return self
				.run_pyrowave_encoding_loop(io, pending.take())
				.map_err(EncoderError::Runtime);
		}
		let setup = self.create_encoder().map_err(EncoderError::Setup)?;
		io.telemetry.set_encoder(setup.backend);
		let converter = self.create_converter(&setup)?;
		self.run_encoding_loop(io, setup.encoder, converter, pending.take())
			.map_err(EncoderError::Runtime)
	}
}
