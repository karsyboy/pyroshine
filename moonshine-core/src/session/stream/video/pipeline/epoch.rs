//! Activation of client media epochs, and how an encoding loop hands over to the
//! next one.

use crate::session::ids::AuthorizationGeneration;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::transport::VideoPacketMessage;
use async_shutdown::ShutdownManager;

use super::VideoPipelineInner;
use super::demand::{DemandTracker, PAUSED_WAKE_BOUND};
use super::error::LoopError;
use super::io::PipelineIo;

/// A request to activate the next client epoch: the authorization generation
/// it is for and the acknowledgment the session manager awaits. The packet
/// handler delivers that epoch only while its generation is current.
pub(crate) struct EpochActivation {
	pub gate: Option<EncoderGate>,
	pub generation: AuthorizationGeneration,
	pub applied: tokio::sync::oneshot::Sender<Result<(), ()>>,
}

/// A live change prepares the encoder before the host changes the output.
pub(crate) struct EncoderGate {
	pub prepared: tokio::sync::oneshot::Sender<()>,
	pub release: tokio::sync::oneshot::Receiver<()>,
}

/// How an encoding loop ended.
pub(super) enum LoopExit {
	/// The session is stopping.
	Stop,
	/// Rebuild the encoder for a reconfigured epoch.
	Reconfigure(VideoReconfigureCommand),
	/// No client received frames for [`DETACHED_ENCODER_RELEASE`](super::demand::DETACHED_ENCODER_RELEASE): drop the
	/// encoder until the next epoch.
	Release,
	/// The encoder stopped working for this reason, and everything it was
	/// given is done: carry on with a new one.
	ReplaceEncoder(LoopError),
}

/// After a [`LoopExit::Release`], sleep until a client's epoch arrives (a
/// reset keeps `context`, a reconfiguration replaces it), refresh `demand`'s
/// attach grace window, and return the activation for the rebuilt encoder;
/// `None` when the session stops.
pub(super) fn wait_for_epoch_activation(
	demand: &DemandTracker,
	context: &mut VideoStreamContext,
	reset: &std::sync::mpsc::Receiver<EpochActivation>,
	reconfigure: &std::sync::mpsc::Receiver<VideoReconfigureCommand>,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Option<EpochActivation> {
	loop {
		let wakes = demand.wakes();
		if stop.is_shutdown_triggered() {
			return None;
		}
		if let Ok(command) = reconfigure.try_recv() {
			*context = command.context;
			demand.reset_attach_grace();
			return Some(EpochActivation {
				generation: command.generation,
				applied: command.applied,
				gate: command.gate,
			});
		}
		if let Ok(activation) = reset.try_recv() {
			demand.reset_attach_grace();
			return Some(activation);
		}
		demand.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
	}
}

impl VideoPipelineInner {
	/// Activate the transport epoch of `activation` for the current context,
	/// and acknowledge it to the session manager.
	pub(super) fn activate_reconfigured_epoch(
		&self,
		io: &mut PipelineIo,
		activation: Option<EpochActivation>,
	) -> Result<(), String> {
		let Some(EpochActivation {
			generation,
			applied,
			gate,
		}) = activation
		else {
			return Ok(());
		};
		let preserve_pause = gate.is_some();
		if let Some(gate) = gate {
			let _ = gate.prepared.send(());
			io.runtime
				.block_on(io.stop.wrap_cancel(gate.release))
				.ok()
				.and_then(Result::ok)
				.ok_or_else(|| "live output change was cancelled".to_string())?;
			// Captures produced while the compositor still had the old mode
			// must not be used for the first picture announced at the new size.
			io.frames.reset();
		}
		io.commands.rate.activate(generation);
		let (ready, waiting) = tokio::sync::oneshot::channel();
		io.packets
			.blocking_send(VideoPacketMessage::BeginEpoch {
				context: self.context.clone(),
				preserve_pause,
				generation,
				ready,
			})
			.map_err(|_| "video packet channel closed during reconfiguration".to_string())?;
		if io.runtime.block_on(waiting).is_err() {
			let _ = applied.send(Err(()));
			return Err("video packet handler stopped during reconfiguration".to_string());
		}
		io.generation = generation;
		let _ = applied.send(Ok(()));
		Ok(())
	}
}
