//! Commands to a running video stream.

use crate::session::error::{StreamError, Worker};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::StartLatch;
use crate::session::stream::MediaDemand;
use tokio::sync::{broadcast, mpsc, watch};
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::adaptation::AdaptationSource;
use super::transport::fec::{FrameFecStatus, LossReport};
use super::transport::loss_pace::LossPace;
use crate::session::stream::audio::Repeats;

use super::context::VideoStreamContext;
use super::transport::VideoPacketMessage;
use super::{ClientTelemetry, FrameStats, pipeline, rate};

const STOPPED: StreamError = StreamError::WorkerStopped(Worker::Video);

/// Handle returned by `VideoStream::start` that gates the pipeline and packet handler.
///
/// The pipeline and packet handler are registered with the session and spawned
/// immediately, then wait on a persistent [`StartLatch`] until `StartB`.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle {
	pub(crate) rate_control: rate::RateControl,
	pub(super) adaptation: std::sync::Arc<AdaptationSource>,
	pub(super) start: StartLatch,
	pub(super) idr_tx: broadcast::Sender<()>,
	pub(super) reference_tx: broadcast::Sender<ReferenceReport>,
	pub(super) reset_tx: std::sync::mpsc::Sender<pipeline::EpochActivation>,
	pub(super) fec_feedback_tx: watch::Sender<FrameFecStatus>,
	pub(super) loss_report_tx: watch::Sender<LossReport>,
	pub(super) audio_repeats: std::sync::Arc<Repeats>,
	/// Slows the packets down when the client loses frames.
	pub(super) loss_pace: std::sync::Arc<LossPace>,
	/// Totals of the client's FEC reports, for management telemetry.
	pub(super) counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
	/// Times and rates for the client's statistics overlay.
	pub(super) telemetry: std::sync::Arc<ClientTelemetry>,
	pub(super) stats: broadcast::Sender<FrameStats>,
	pub(super) packet_tx: mpsc::Sender<VideoPacketMessage>,
	pub(super) pause_tx: watch::Sender<u64>,
	pub(super) reconfigure_tx: std::sync::mpsc::Sender<VideoReconfigureCommand>,
	/// Wakes the encoder, which sleeps while no client receives frames, after
	/// a command is queued for it.
	pub(super) demand: MediaDemand,
}

/// What the client says about frames, by its own numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::session::stream) enum ReferenceReport {
	/// It could not decode the frames `first..=last`.
	Lost { first: u32, last: u32 },
	/// It decoded a frame that was marked for it
	/// ([`VideoStreamContext::acknowledged_references`]).
	Decoded(u32),
}

pub(in crate::session::stream) struct VideoReconfigureCommand {
	pub gate: Option<pipeline::EncoderGate>,
	pub context: VideoStreamContext,
	/// The authorization generation the reconfigured epoch is activated for.
	pub generation: AuthorizationGeneration,
	/// The client keeps playing: its frame numbers go on, and the old encoder
	/// comes back if there is none for `context`.
	pub continues: bool,
	pub applied: tokio::sync::oneshot::Sender<Result<(), ()>>,
}

pub(crate) struct PreparedMode {
	release: tokio::sync::oneshot::Sender<()>,
	applied: tokio::sync::oneshot::Receiver<Result<(), ()>>,
}

impl PreparedMode {
	pub(crate) async fn activate(self) -> Result<(), StreamError> {
		self.release.send(()).map_err(|_| STOPPED)?;
		self.applied.await.map_err(|_| STOPPED)?.map_err(|_| STOPPED)
	}
}

impl VideoStreamHandle {
	/// Signal the video pipeline and packet handler to begin processing.
	/// Idempotent: a duplicate `StartB` has no further effect.
	pub fn trigger(&self) {
		if !self.start.open() {
			tracing::debug!("Ignoring duplicate video start signal");
		}
		self.demand.wake();
	}

	/// Request an IDR (key) frame from the encoder.
	pub fn request_idr_frame(&self) {
		let _ = self.idr_tx.send(());
	}

	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.reference_tx.send(ReferenceReport::Lost { first, last });
	}

	/// The client decoded the marked frame with this number.
	pub fn acknowledge_reference_frame(&self, frame: u32) {
		let _ = self.reference_tx.send(ReferenceReport::Decoded(frame));
	}

	/// Reset the stream's frame/sequence counters for a resuming client.
	///
	/// Called when a client reconnects to an already-running session. The pipeline
	/// keeps incrementing `frame_number` for the lifetime of the session, but a fresh
	/// Moonlight session expects frame numbers to start at 1; without a reset it counts
	/// the jump as massive frame loss and reports a poor connection. This also forces an
	/// IDR so the resumed client has a decodable starting frame.
	pub async fn request_reset(&self, generation: AuthorizationGeneration) -> Result<(), StreamError> {
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reset_tx
			.send(pipeline::EpochActivation {
				generation,
				applied,
				gate: None,
			})
			.map_err(|_| STOPPED)?;
		self.demand.wake();
		match waiting.await {
			Ok(Ok(())) => Ok(()),
			Ok(Err(())) | Err(_) => Err(STOPPED),
		}
	}

	/// Stop delivering packets until the encoder activates the next client epoch.
	pub async fn pause_for_reconfigure(&self) -> Result<(), StreamError> {
		// Interrupt socket waits before ordering the pause barrier behind old work.
		self.pause_tx
			.send_modify(|generation| *generation = generation.wrapping_add(1));
		let (ready, waiting) = tokio::sync::oneshot::channel();
		self.packet_tx
			.send(VideoPacketMessage::Pause(ready))
			.await
			.map_err(|_| STOPPED)?;
		waiting.await.map_err(|_| STOPPED)
	}

	/// Replace the encoder/packetizer epoch and wait until it is ready.
	pub async fn reconfigure(
		&self,
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
	) -> Result<(), StreamError> {
		self.adaptation.renegotiate(&context);
		if self.replace_encoder(context, generation, false).await? {
			Ok(())
		} else {
			Err(STOPPED)
		}
	}

	/// Encode with `context` from now on, for the client that is playing. False
	/// if there is no encoder for it; the stream then goes on as before.
	pub async fn change_mode(
		&self,
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
	) -> Result<bool, StreamError> {
		self.replace_encoder(context, generation, true).await
	}

	async fn replace_encoder(
		&self,
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
		continues: bool,
	) -> Result<bool, StreamError> {
		self.queue_encoder(context, generation, continues, None)?
			.await
			.map(|applied| applied.is_ok())
			.map_err(|_| STOPPED)
	}

	/// Prepare an encoder without activating delivery. Dropping the release
	/// sender cancels activation if the host cannot commit the output.
	pub(crate) async fn prepare_mode(
		&self,
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
	) -> Result<Option<PreparedMode>, StreamError> {
		let (prepared, ready) = tokio::sync::oneshot::channel();
		let (release, gate) = tokio::sync::oneshot::channel();
		let applied = self.queue_encoder(
			context,
			generation,
			true,
			Some(pipeline::EncoderGate {
				prepared,
				release: gate,
			}),
		)?;
		if ready.await.is_ok() {
			return Ok(Some(PreparedMode { release, applied }));
		}
		match applied.await {
			Ok(Err(())) => Ok(None),
			_ => Err(STOPPED),
		}
	}

	fn queue_encoder(
		&self,
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
		continues: bool,
		gate: Option<pipeline::EncoderGate>,
	) -> Result<tokio::sync::oneshot::Receiver<Result<(), ()>>, StreamError> {
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reconfigure_tx
			.send(VideoReconfigureCommand {
				context,
				generation,
				continues,
				applied,
				gate,
			})
			.map_err(|_| STOPPED)?;
		self.demand.wake();
		Ok(waiting)
	}

	/// The stream's event counts, for management telemetry.
	pub(crate) fn counters(&self) -> &crate::session::stream::counters::StreamCounters {
		&self.counters
	}

	/// Times and rates for the client's statistics overlay.
	pub(crate) fn telemetry(&self) -> &ClientTelemetry {
		&self.telemetry
	}

	/// Statistics of every frame from now on, once it is sent.
	pub(crate) fn frame_stats(&self) -> broadcast::Receiver<FrameStats> {
		self.stats.subscribe()
	}

	pub(crate) fn report_fec_status(&self, mut status: FrameFecStatus) {
		tracing::trace!(
			frame_index = status.frame_index,
			highest_sequence = status.highest_received_sequence_number,
			next_contiguous_sequence = status.next_contiguous_sequence_number,
			missing_before_highest = status.missing_packets_before_highest,
			data_packets = status.total_data_packets,
			parity_packets = status.total_parity_packets,
			received_data_packets = status.received_data_packets,
			received_parity_packets = status.received_parity_packets,
			fec_percentage = status.fec_percentage,
			block_index = status.block_index,
			block_count = status.block_count,
			"Received Moonlight frame FEC status"
		);
		self.counters.record_fec_status(&status);
		self.loss_pace.report(&status, std::time::Instant::now());
		let serial = self.fec_feedback_tx.borrow().serial.wrapping_add(1).max(1);
		status.serial = serial;
		self.fec_feedback_tx.send_replace(status);
	}

	pub(crate) fn adaptation(&self) -> &std::sync::Arc<AdaptationSource> {
		&self.adaptation
	}

	/// What the client's link lost lately.
	pub(crate) fn report_loss(&self, report: LossReport) {
		self.counters.record_loss_report(&report);
		self.audio_repeats.report(report.lost(), std::time::Instant::now());
		self.loss_report_tx.send_replace(report);
	}

	/// Whether audio packets are sent twice, by what the client's link loses.
	pub(crate) fn audio_repeats(&self) -> &std::sync::Arc<Repeats> {
		&self.audio_repeats
	}

	/// The stream's start latch, for external triggering (e.g. bench binary).
	pub(crate) fn start_latch(&self) -> StartLatch {
		self.start.clone()
	}
}

#[cfg(test)]
impl VideoStreamHandle {
	/// A handle not connected to a pipeline, for control-stream tests.
	pub(in crate::session::stream) fn for_test() -> (Self, VideoHandleProbe) {
		let (idr_tx, idr_rx) = broadcast::channel(16);
		let (packet_tx, packet_rx) = mpsc::channel(16);
		let handle = Self {
			rate_control: rate::channel(AuthorizationGeneration::new(0)).0,
			pause_tx: watch::channel(0u64).0,
			adaptation: std::sync::Arc::new(AdaptationSource::new(&Default::default(), &Default::default())),
			start: StartLatch::new(),
			idr_tx,
			reference_tx: broadcast::channel(16).0,
			reset_tx: std::sync::mpsc::channel().0,
			fec_feedback_tx: watch::channel(FrameFecStatus::default()).0,
			loss_report_tx: watch::channel(LossReport::default()).0,
			audio_repeats: Default::default(),
			counters: Default::default(),
			loss_pace: Default::default(),
			telemetry: Default::default(),
			stats: broadcast::channel(256).0,
			packet_tx,
			reconfigure_tx: std::sync::mpsc::channel().0,
			demand: MediaDemand::new(),
		};
		(handle, VideoHandleProbe { idr_rx, packet_rx })
	}
}

/// Receivers behind a [`VideoStreamHandle::for_test`] handle.
#[cfg(test)]
pub(in crate::session::stream) struct VideoHandleProbe {
	pub(in crate::session::stream) idr_rx: broadcast::Receiver<()>,
	pub(in crate::session::stream) packet_rx: mpsc::Receiver<VideoPacketMessage>,
}
