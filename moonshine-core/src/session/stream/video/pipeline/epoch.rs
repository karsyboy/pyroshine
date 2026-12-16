//! Activation of client media epochs, and how an encoding loop hands over to the
//! next one.

use crate::session::ids::AuthorizationGeneration;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::transport::VideoPacketMessage;
use async_shutdown::ShutdownManager;
use tokio::sync::mpsc;

use super::VideoPipelineInner;
use super::demand::{DemandTracker, PAUSED_WAKE_BOUND};

/// A request to activate the next client epoch: the authorization generation
/// it is for and the acknowledgment the session manager awaits. The packet
/// handler delivers that epoch only while its generation is current.
pub(crate) struct EpochActivation {
	pub generation: AuthorizationGeneration,
	pub applied: tokio::sync::oneshot::Sender<Result<(), ()>>,
}

/// How an encoding loop ended.
pub(super) enum LoopExit {
	/// The session is stopping.
	Stop,
	/// Rebuild the encoder for a reconfigured epoch.
	Reconfigure(VideoReconfigureCommand),
	/// No client received frames for [`DETACHED_ENCODER_RELEASE`]: drop the
	/// encoder until the next epoch.
	Release,
}

/// After a [`LoopExit::Release`], sleep until a client's epoch arrives (a
/// reset keeps `context`, a reconfiguration replaces it), refresh `demand`'s
/// attach grace window, and return the activation for the rebuilt encoder;
/// `None` when the session stops.
pub(super) fn wait_for_epoch_activation(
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
	pub(super) fn wait_for_next_epoch(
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

	pub(super) fn activate_reconfigured_epoch(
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
}
