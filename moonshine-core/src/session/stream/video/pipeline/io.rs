//! What the encoding thread exchanges with the rest of the stream.
//!
//! One [`PipelineIo`] lives as long as the encoding thread; every encoder
//! epoch borrows it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc, watch};

use super::EpochActivation;
use crate::session::capture::admission::CaptureReceiver;
use crate::session::capture::frame::HdrModeState;
use crate::session::ids::AuthorizationGeneration;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::handle::{ReferenceReport, VideoReconfigureCommand};
use crate::session::stream::video::rate::RateReceiver;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{FrameFecStatus, LossReport};
use crate::session::stream::video::transport::packet_size::JumboPath;
use crate::session::stream::video::transport::rtp_clock::RtpClock;
use crate::session::stream::video::{ClientTelemetry, FrameStats, VideoStreamConfig, VideoStreamContext};

/// What the client and the session manager ask of the encoder.
pub(crate) struct EncoderCommands {
	/// Key frame requests. The packet consumer adds its own when a frame the
	/// encoder predicts from cannot be sent.
	pub idr: broadcast::Receiver<()>,
	pub idr_tx: broadcast::Sender<()>,
	/// Inclusive client frame ranges that could not be decoded.
	pub references: broadcast::Receiver<ReferenceReport>,
	/// Epochs that keep the encoder.
	pub reset: std::sync::mpsc::Receiver<EpochActivation>,
	/// Epochs that need a new encoder.
	pub reconfigure: std::sync::mpsc::Receiver<VideoReconfigureCommand>,
	pub rate: RateReceiver,
	pub fec_feedback: watch::Receiver<FrameFecStatus>,
	pub loss_reports: watch::Receiver<LossReport>,
}

pub(super) struct PipelineIo {
	pub(super) generation: AuthorizationGeneration,
	pub(super) runtime: tokio::runtime::Handle,
	pub(super) frames: CaptureReceiver,
	pub(super) commands: EncoderCommands,
	pub(super) packets: mpsc::Sender<VideoPacketMessage>,
	pub(super) hdr_metadata: watch::Sender<HdrModeState>,
	pub(super) stats: broadcast::Sender<FrameStats>,
	pub(super) telemetry: Arc<ClientTelemetry>,
	pub(super) audio_repeats: Arc<crate::session::stream::audio::Repeats>,
	pub(super) stop: ShutdownManager<SessionShutdownReason>,
}

/// Where a packet consumer stopped, for the next encoder of the same client epoch:
/// the client's frame numbers and clock go on.
pub(super) struct Continuation {
	pub(super) frame_number: u32,
	pub(super) sequence_number: u32,
	pub(super) rtp_clock: RtpClock,
}

/// Left by a consumer that ends, taken by the next one.
#[derive(Clone, Default)]
pub(super) struct Handover(Arc<Mutex<Option<Continuation>>>);

impl Handover {
	pub(super) fn leave(&self, continuation: Continuation) {
		*self.lock() = Some(continuation);
	}

	pub(super) fn take(&self) -> Option<Continuation> {
		self.lock().take()
	}

	/// The frames that the client already received.
	pub(super) fn frames(&self) -> Option<u32> {
		self.lock().as_ref().map(|continuation| continuation.frame_number)
	}

	fn lock(&self) -> MutexGuard<'_, Option<Continuation>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// What a packet consumer needs besides its message channel and packetizer.
pub(super) struct ConsumerOutputs {
	pub(super) packets: mpsc::Sender<VideoPacketMessage>,
	pub(super) stats: broadcast::Sender<FrameStats>,
	pub(super) telemetry: Arc<ClientTelemetry>,
	pub(super) context: VideoStreamContext,
	pub(super) config: VideoStreamConfig,
	pub(super) handover: Handover,
	pub(super) jumbo: Arc<JumboPath>,
}

impl ConsumerOutputs {
	/// Hand a message to the packet sender; false once it is gone, which means
	/// the session is ending.
	pub(super) async fn send(&self, message: VideoPacketMessage) -> bool {
		self.packets.send(message).await.is_ok()
	}

	/// Messages waiting for the packet sender.
	pub(super) fn queued(&self) -> usize {
		self.packets.max_capacity() - self.packets.capacity()
	}

	/// Activate the next client epoch behind every batch of the previous one,
	/// and acknowledge it to the session manager.
	pub(super) async fn begin_epoch(&self, activation: EpochActivation) -> Result<(), &'static str> {
		let EpochActivation {
			generation, applied, ..
		} = activation;
		let (ready, waiting) = tokio::sync::oneshot::channel();
		let begin = VideoPacketMessage::BeginEpoch {
			context: self.context.clone(),
			preserve_pause: false,
			generation,
			ready,
		};
		if !self.send(begin).await {
			let _ = applied.send(Err(()));
			return Err("video packet channel closed");
		}
		let result = waiting.await.map_err(|_| ());
		let _ = applied.send(result);
		result.map_err(|()| "video epoch activation cancelled")
	}
}
