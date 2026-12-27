//! Creates the video socket and spawns the encoder and the packet sender.

use crate::session::capture::frame::HdrModeState;
use crate::session::error::StreamSetupError;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartLatch, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::video::pipeline::EncoderCommands;
use crate::session::stream::video::pipeline::EncoderTable;
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};
use async_shutdown::ShutdownManager;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, watch};
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::pipeline::VideoPipeline;
use super::transport::fec::{FrameFecStatus, LossReport};
use super::transport::gso_socket::UdpGsoSocket;
use crate::session::stream::audio::Repeats;

use super::adaptation::AdaptationSource;
use super::config::VideoStreamConfig;
use super::context::VideoStreamContext;
use super::handle::VideoStreamHandle;
use super::stats::{ClientTelemetry, FrameStats};
use super::transport::{PacketSender, VideoPacketMessage};
use super::{diagnostics, rate};

/// What a video stream reads from and reports to outside its own workers.
pub(crate) struct VideoStreamIo {
	pub frames: crate::session::capture::admission::CaptureReceiver,
	pub hdr_metadata: watch::Sender<HdrModeState>,
	pub stats: tokio::sync::broadcast::Sender<FrameStats>,
	/// Totals of the client's FEC reports, for management telemetry.
	pub counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
	/// Receives the encoder's failure if it ends the session.
	pub stop_cause: crate::session::failure::StopCauseSlot,
}

/// A bound video socket, waiting for the negotiated stream.
pub(crate) struct VideoStream {
	socket: UdpGsoSocket,
	config: VideoStreamConfig,
	encoder_table: EncoderTable,
	capture_sdr_only: bool,
	io: VideoStreamIo,
}

impl VideoStream {
	pub async fn new(
		config: VideoStreamConfig,
		encoder_table: EncoderTable,
		address: &str,
		io: VideoStreamIo,
	) -> Result<Self, StreamSetupError> {
		tracing::debug!("Initializing video stream.");

		let socket = UdpGsoSocket::new(address, config.port)
			.await
			.map_err(StreamSetupError::Socket)?;

		tracing::debug!(
			"Listening for video messages on {}",
			socket.local_addr().map_err(StreamSetupError::Socket)?
		);

		Ok(Self {
			socket,
			config,
			encoder_table,
			capture_sdr_only: false,
			io,
		})
	}

	pub(crate) fn with_desktop_video(
		mut self,
		video: Option<&crate::session::capture::portal::DesktopVideoCapabilities>,
	) -> Self {
		if let Some(video) = video {
			self.config.encoder = video.encoder;
			self.encoder_table = video.encoder_table.clone();
			self.capture_sdr_only = true;
		}
		self
	}

	pub fn start(
		self,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		generation: AuthorizationGeneration,
		authorization_rx: AuthorizationReceiver,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<VideoStreamHandle, StreamSetupError> {
		let Self {
			mut socket,
			config,
			encoder_table,
			capture_sdr_only,
			io:
				VideoStreamIo {
					frames: frame_rx,
					hdr_metadata: hdr_metadata_tx,
					stats: stats_tx,
					counters,
					stop_cause,
				},
		} = self;

		if context.format.transfer == super::TransferFunction::Hlg {
			hdr_metadata_tx.send_replace(HdrModeState::hlg());
		}

		// Apply QoS to UDP socket.
		crate::session::stream::qos::apply(&socket, crate::session::stream::qos::MediaClass::Video, context.qos);

		// Kept for clients that do not need it too: a later one may.
		let adaptation = Arc::new(AdaptationSource::new(&config, &context));
		socket.log_sends(adaptation.clone(), context.encrypt_video);

		// Persistent gate for pipeline + packet handler.
		let start = StartLatch::new();

		// IDR broadcast channel.
		let (idr_tx, _idr_rx) = broadcast::channel(1);

		// Reference frame invalidation broadcast channel. Sized for a small burst
		// of loss reports; the encode loop drains all pending each iteration.
		let (reference_tx, _reference_rx) = broadcast::channel(64);

		// Stream-reset broadcast channel (client reconnect/resume).
		let (reset_tx, reset_rx) = std::sync::mpsc::channel();
		let (fec_feedback_tx, fec_feedback_rx) = watch::channel(FrameFecStatus::default());
		let (loss_report_tx, loss_report_rx) = watch::channel(LossReport::default());

		let audio_repeats = Arc::new(Repeats::default());

		// Packet channel.
		let (packet_tx, packet_rx) = mpsc::channel::<VideoPacketMessage>(128);
		let (pause_tx, pause_rx) = watch::channel(0u64);
		if config.log_stats {
			diagnostics::spawn_watchdog(stop.clone(), packet_tx.downgrade());
		}
		let (reconfigure_tx, reconfigure_rx) = std::sync::mpsc::channel();
		let pacing = context.frame_pacing();
		let (rate_control, rate_rx) = rate::channel(generation);
		let loss_pace = adaptation.loss_pace.clone();

		let jumbo = socket.jumbo_path();
		let telemetry = std::sync::Arc::new(ClientTelemetry::new(frame_rx.source_frames()));

		// Spawn packet handler — registered now, gated behind the start latch.
		let demand = MediaDemand::new();
		let worker = WorkerGuard::register(&stop, SessionShutdownReason::VideoPacketHandlerStopped)?;
		PacketSender {
			packets: packet_rx,
			pauses: pause_rx,
			socket,
			authorization: authorization_rx.clone(),
			generation,
			demand: demand.clone(),
			stop: stop.clone(),
			pacing,
			measured_pace_bps: context.measured_pace_bps(),
			loss_pace: loss_pace.clone(),
			fps: context.fps,
			log_stats: config.log_stats,
			counters: counters.clone(),
		}
		.spawn(start.waiter(), worker);

		// Spawn pipeline thread — registered now, gated behind the start latch.
		VideoPipeline {
			config,
			encoder_table,
			capture_sdr_only,
			generation,
			context,
			keys: keys_rx,
			authorization: authorization_rx,
			frames: frame_rx,
			commands: EncoderCommands {
				idr: idr_tx.subscribe(),
				idr_tx: idr_tx.clone(),
				references: reference_tx.subscribe(),
				reset: reset_rx,
				reconfigure: reconfigure_rx,
				rate: rate_rx,
				fec_feedback: fec_feedback_rx,
				loss_reports: loss_report_rx,
			},
			start: start.waiter(),
			demand: demand.clone(),
			packets: packet_tx.clone(),
			jumbo,
			hdr_metadata: hdr_metadata_tx,
			stats: stats_tx.clone(),
			telemetry: telemetry.clone(),
			audio_repeats: audio_repeats.clone(),
			stop,
			stop_cause,
		}
		.spawn()?;

		Ok(VideoStreamHandle {
			rate_control,
			adaptation,
			start,
			idr_tx,
			reference_tx,
			reset_tx,
			fec_feedback_tx,
			audio_repeats,
			loss_report_tx,
			loss_pace,
			counters,
			telemetry,
			stats: stats_tx,
			packet_tx,
			pause_tx,
			reconfigure_tx,
			demand,
		})
	}
}
