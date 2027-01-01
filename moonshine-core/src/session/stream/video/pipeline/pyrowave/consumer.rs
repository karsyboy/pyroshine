//! Packet consumer of the PyroWave encoder: parity, encryption and hand-over to
//! the sender.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::session::browser::{EncodedFrame, FrameReport};
use crate::session::capture::frame::CaptureOrigin;
use crate::session::stream::video::FrameStats;
use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::pipeline::epoch::EpochActivation;
use crate::session::stream::video::pipeline::io::ConsumerOutputs;
use crate::session::stream::video::pyrowave::EncodeTimes;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::gso_socket::duration_micros_u64;
use crate::session::stream::video::transport::packetizer::{Packetizer, PreparedFrame, foundation::PreparedFoundation};
use crate::session::stream::video::transport::shard_batch::{
	BatchObserver, FrameCredits, NetworkCredit, PyroWaveCompletion, QueueDepth,
};

/// The encoded frame in the form its client receives it.
#[allow(clippy::large_enum_variant)]
pub(super) enum PyroWavePayload {
	/// Data shards, prepared so Reed-Solomon FEC and AES-GCM encryption overlap
	/// with the next frame's GPU capture and encode without copying through an
	/// intermediate `Vec<u8>`.
	Packets(PreparedFrame),
	Foundation(PreparedFoundation),
	/// A contiguous frame for browser WebTransport clients, which frame
	/// and protect packets themselves.
	Browser(Vec<u8>),
}

/// What encoding and preparing one frame produced, on the encoding thread.
pub(super) struct PyroWaveFrame {
	pub(super) payload: PyroWavePayload,
	pub(super) frame_number: u32,
	pub(super) source_interval: Duration,
	pub(super) encoded_bytes: usize,
	pub(super) times: EncodeTimes,
	pub(super) prepare: Duration,
	pub(super) encoded_at: Instant,
	pub(super) credit_waits: u64,
	pub(super) credit_wait: Duration,
}

/// Where a frame came from, and the credit it holds until it is sent.
pub(super) struct PyroWaveSource {
	pub(super) created_at: Instant,
	pub(super) source_time: Instant,
	/// False for a replay.
	pub(super) new_content: bool,
	pub(super) auto_hdr: Option<moonshine_management::dto::AutoHdrStatus>,
	pub(super) pacing_origin: Instant,
	pub(super) buffer_index: usize,
	pub(super) channel_wait: Duration,
	pub(super) vrr_capture: bool,
	pub(super) capture_origin: CaptureOrigin,
	pub(super) credit: NetworkCredit,
	pub(super) outstanding: usize,
	pub(super) epoch: u64,
	pub(super) rate_generation: Option<u64>,
	pub(super) retained_imports: usize,
}

/// Message from the PyroWave encoding thread to its packet consumer, in
/// submission order. Passed by value: boxing `Frame` would allocate per frame.
#[allow(clippy::large_enum_variant)]
pub(super) enum PyroWaveConsumerMessage {
	Frame(PyroWaveFrame, PyroWaveSource),
	PacingBitrate(u64),
	ResetCounters(EpochActivation),
}

const SENDER_GONE: &str = "video packet channel closed";

/// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`), so
/// FEC parity and encryption never block a Tokio worker.
pub(super) async fn run_pyrowave_packet_consumer(
	mut messages: mpsc::Receiver<PyroWaveConsumerMessage>,
	outputs: ConsumerOutputs,
	packetizer: Packetizer,
	credits: Arc<FrameCredits>,
	network_queue: Arc<QueueDepth>,
	completions: SyncSender<PyroWaveCompletion>,
) -> Result<(), String> {
	let mut consumer = PacketConsumer {
		diagnostics: PipelineWindow::new(outputs.config.log_stats),
		outputs,
		packetizer,
		credits,
		network_queue,
		completions,
	};
	while let Some(message) = messages.recv().await {
		match message {
			PyroWaveConsumerMessage::Frame(frame, source) => consumer.send_frame(frame, source).await?,
			PyroWaveConsumerMessage::PacingBitrate(bitrate_bps) => {
				let pacing = VideoPacketMessage::PacingBitrate {
					bitrate_bps,
					burst_bps: None,
				};
				if !consumer.outputs.send(pacing).await {
					return Err(SENDER_GONE.into());
				}
			},
			PyroWaveConsumerMessage::ResetCounters(activation) => consumer.outputs.begin_epoch(activation).await?,
		}
	}
	Ok(())
}

struct PacketConsumer {
	outputs: ConsumerOutputs,
	packetizer: Packetizer,
	/// The encoding thread's admission bound; diagnostics only.
	credits: Arc<FrameCredits>,
	network_queue: Arc<QueueDepth>,
	/// Reports each sent frame back to the encoding thread.
	completions: SyncSender<PyroWaveCompletion>,
	diagnostics: PipelineWindow,
}

impl PacketConsumer {
	async fn send_frame(&mut self, frame: PyroWaveFrame, source: PyroWaveSource) -> Result<(), String> {
		for _ in 1..frame.credit_waits {
			self.diagnostics.record_credit_wait(Duration::ZERO);
		}
		if frame.credit_waits > 0 {
			self.diagnostics.record_credit_wait(frame.credit_wait);
		}
		let started = Instant::now();
		let stats = FrameStats {
			frame_number: frame.frame_number,
			content_time: source.new_content.then_some(source.source_time),
			auto_hdr: source.auto_hdr,
			channel_wait: source.channel_wait,
			import: frame.times.import,
			outstanding: source.outstanding.min(u8::MAX as usize) as u8,
			submit: frame.times.submit,
			consumer_queue: started.saturating_duration_since(frame.encoded_at),
			encode_wait: frame.times.wait,
			encoded_bytes: frame.encoded_bytes,
			// Every PyroWave frame is intra-coded.
			is_key_frame: true,
			source_interval: frame.source_interval,
			content_age: source.created_at.saturating_duration_since(source.source_time),
			vrr_capture: source.vrr_capture,
			capture_origin: source.capture_origin,
			..FrameStats::default()
		};
		let mut shards = match frame.payload {
			PyroWavePayload::Packets(prepared) => self.packetizer.finish_prepared(prepared),
			PyroWavePayload::Foundation(prepared) => self.packetizer.finish_foundation(prepared),
			PyroWavePayload::Browser(data) => {
				return self.send_to_browser(data, frame.frame_number, source, stats).await;
			},
		}
		.map_err(|error| format!("failed to packetize PyroWave frame: {error}"))?;
		shards.set_pacing_origin(source.pacing_origin);
		let packet_count = shards.shard_count();
		let packetized = Instant::now();
		let stats = FrameStats {
			packetize: frame.prepare + packetized.duration_since(started),
			data_shards: shards.data_shards(),
			parity_shards: shards.parity_shards(),
			fec_percentage: shards.fec_percentage(),
			requested_fec_percentage: shards.requested_fec_percentage(),
			..stats
		};
		shards.hold_until_release(source.credit);
		shards.track_queue(self.network_queue.clone());
		shards.set_observer(BatchObserver::PyroWave {
			stats: stats.clone(),
			stats_tx: self.outputs.stats.clone(),
			telemetry: self.outputs.telemetry.clone(),
			completion_tx: self.completions.clone(),
			epoch: source.epoch,
			frame_number: frame.frame_number,
			rate_generation: source.rate_generation,
			packet_count,
			packetized,
			created_at: source.created_at,
		});
		if !self.outputs.send(VideoPacketMessage::Batch(shards)).await {
			return Err(SENDER_GONE.into());
		}
		let queued = Instant::now();
		tracing::trace!(
			frame_number = frame.frame_number,
			buffer_index = source.buffer_index,
			encoded_bytes = frame.encoded_bytes,
			outstanding = source.outstanding,
			encode_wait_us = duration_micros_u64(frame.times.wait),
			packet_channel_wait_us = duration_micros_u64(queued.duration_since(packetized)),
			"PyroWave frame handed to the sender"
		);
		self.diagnostics.record(
			&FrameStats {
				send: queued.duration_since(packetized),
				total: queued.saturating_duration_since(source.created_at),
				..stats
			},
			self.credits.outstanding(),
			self.outputs.queued(),
			Some(source.retained_imports),
		);
		Ok(())
	}

	async fn send_to_browser(
		&self,
		data: Vec<u8>,
		frame_number: u32,
		source: PyroWaveSource,
		stats: FrameStats,
	) -> Result<(), String> {
		let frame = EncodedFrame {
			data,
			key_frame: true,
			recovery: false,
			frame_number,
			captured_at: source.created_at,
			_credit: Some(source.credit),
			report: Some(FrameReport::new(stats, self.outputs.stats.clone(), source.created_at)),
		};
		if !self.outputs.send(VideoPacketMessage::Encoded(frame)).await {
			return Err(SENDER_GONE.into());
		}
		// The encode thread applies a staged rate on its first frame's completion. That does not
		// wait for the network; the frame's report says later what was sent.
		let _ = self.completions.try_send(PyroWaveCompletion {
			epoch: source.epoch,
			frame_number,
			rate_generation: source.rate_generation,
			send: Duration::ZERO,
		});
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::keys::ActiveKeys;
	use crate::session::stream::video::{VideoStreamConfig, VideoStreamContext};

	/// A staged rate applies as soon as its first frame is handed over; the frame's statistics
	/// follow once, when it is sent or dropped.
	#[tokio::test]
	async fn a_browser_frame_completes_its_rate_at_once_and_is_counted_when_it_is_done() {
		let (_keys, keys_rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0; 16], 0));
		let (messages_tx, messages_rx) = mpsc::channel(2);
		let (packet_tx, mut packet_rx) = mpsc::channel(2);
		let (stats_tx, mut stats_rx) = tokio::sync::broadcast::channel(4);
		let (completion_tx, completions) = std::sync::mpsc::sync_channel(4);
		let credits = Arc::new(FrameCredits::new(2));
		let consumer = tokio::spawn(run_pyrowave_packet_consumer(
			messages_rx,
			ConsumerOutputs {
				packets: packet_tx,
				stats: stats_tx,
				telemetry: Default::default(),
				context: VideoStreamContext::default(),
				config: VideoStreamConfig::default(),
				handover: Default::default(),
				jumbo: Default::default(),
			},
			Packetizer::new(false, keys_rx),
			credits.clone(),
			Default::default(),
			completion_tx,
		));
		let now = Instant::now();
		let frame = PyroWaveFrame {
			payload: PyroWavePayload::Browser(vec![7; 5000]),
			frame_number: 3,
			source_interval: Duration::ZERO,
			encoded_bytes: 5000,
			times: EncodeTimes::default(),
			prepare: Duration::ZERO,
			encoded_at: now,
			credit_waits: 0,
			credit_wait: Duration::ZERO,
		};
		let source = PyroWaveSource {
			auto_hdr: None,
			created_at: now,
			source_time: now,
			new_content: true,
			pacing_origin: now,
			buffer_index: 0,
			channel_wait: Duration::ZERO,
			vrr_capture: false,
			capture_origin: CaptureOrigin::default(),
			credit: credits.take().0,
			outstanding: 1,
			epoch: 1,
			rate_generation: Some(9),
			retained_imports: 0,
		};
		messages_tx
			.send(PyroWaveConsumerMessage::Frame(frame, source))
			.await
			.unwrap_or_else(|_| panic!("the consumer stopped"));
		drop(messages_tx);
		let Some(VideoPacketMessage::Encoded(frame)) = packet_rx.recv().await else {
			panic!("expected the encoded frame");
		};
		consumer.await.unwrap().unwrap();
		assert_eq!(completions.try_recv().unwrap().rate_generation, Some(9));
		assert!(stats_rx.try_recv().is_err(), "nothing was sent yet");
		drop(frame);
		assert_eq!(credits.outstanding(), 0);
		let stats = stats_rx.try_recv().unwrap();
		assert_eq!((stats.frame_number, stats.encoded_bytes), (3, 5000));
		assert_eq!((stats.packet_count, stats.wire_bytes), (0, 0));
		assert!(stats_rx.try_recv().is_err(), "each frame counts once");
		assert!(completions.try_recv().is_err());
	}
}
