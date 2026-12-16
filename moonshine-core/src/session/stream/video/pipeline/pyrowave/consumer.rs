//! Packet consumer of the PyroWave encoder: parity, encryption and hand-over to
//! the sender.

use crate::session::capture::frame::CaptureOrigin;
use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::gso_socket::duration_micros_u64;
use crate::session::stream::video::packetizer::{Packetizer, PreparedFrame};
use crate::session::stream::video::pipeline::epoch::EpochActivation;
use crate::session::stream::video::shard_batch::NetworkCredit;
use crate::session::stream::video::{FrameStats, VideoPacketMessage, VideoStreamConfig, VideoStreamContext};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

/// A PyroWave batch's transport completion, reported back to the encode
/// thread (live-rate application, slow-send warnings). Statistics travel
/// separately as [`FrameStats`].
pub(in crate::session::stream::video) struct PyroWaveCompletion {
	pub(in crate::session::stream::video) epoch: u64,
	pub(in crate::session::stream::video) frame_number: u32,
	pub(in crate::session::stream::video) rate_generation: Option<u64>,
	pub(in crate::session::stream::video) send: std::time::Duration,
}

/// Prepared PyroWave data shards handed to the packetization consumer so
/// Reed-Solomon FEC and AES-GCM encryption overlap with the next frame's GPU
/// capture and encode without copying through an intermediate `Vec<u8>`.
pub(super) struct PyroWavePreparedFrame {
	pub(super) prepared: PreparedFrame,
	pub(super) frame_number: u32,
	pub(super) source_interval: std::time::Duration,
	pub(super) encoded_bytes: usize,
	pub(super) import: std::time::Duration,
	pub(super) submit: std::time::Duration,
	pub(super) encode_wait: std::time::Duration,
	pub(super) prepare_dur: std::time::Duration,
	pub(super) encoded_at: std::time::Instant,
	pub(super) credit_waits: u64,
	pub(super) credit_wait: std::time::Duration,
	pub(super) target: PyroWavePacketTarget,
}

/// Contiguous PyroWave wire-v1 frame for browser WebTransport clients, which
/// frame and protect packets themselves over WebTransport.
pub(super) struct PyroWaveBrowserFrame {
	pub(super) data: Vec<u8>,
	pub(super) frame_number: u32,
	pub(super) source_interval: std::time::Duration,
	pub(super) import: std::time::Duration,
	pub(super) submit: std::time::Duration,
	pub(super) encode_wait: std::time::Duration,
	pub(super) encoded_at: std::time::Instant,
	pub(super) credit_waits: u64,
	pub(super) credit_wait: std::time::Duration,
	pub(super) target: PyroWavePacketTarget,
}

/// Message from the PyroWave encoding thread to its packet consumer, in
/// submission order.
#[allow(clippy::large_enum_variant)]
pub(super) enum PyroWaveConsumerMessage {
	Prepared(PyroWavePreparedFrame),
	BrowserFrame(PyroWaveBrowserFrame),
	PacingBitrate(u64),
	ResetCounters(EpochActivation),
}

pub(super) struct PyroWavePacketTarget {
	pub(super) created_at: std::time::Instant,
	pub(super) source_time: std::time::Instant,
	pub(super) pacing_origin: std::time::Instant,
	pub(super) buffer_index: usize,
	pub(super) channel_wait: std::time::Duration,
	pub(super) vrr_capture: bool,
	pub(super) capture_origin: CaptureOrigin,
	pub(super) credit: NetworkCredit,
	pub(super) outstanding: usize,
	pub(super) epoch: u64,
	pub(super) rate_generation: Option<u64>,
	pub(super) import_cache_len: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_pyrowave_packet_consumer(
	mut ctx_rx: mpsc::Receiver<PyroWaveConsumerMessage>,
	packet_tx: mpsc::Sender<VideoPacketMessage>,
	stats_tx: broadcast::Sender<FrameStats>,
	completion_tx: std::sync::mpsc::SyncSender<PyroWaveCompletion>,
	credits_in_flight: Arc<crate::session::stream::video::shard_batch::FrameCredits>,
	network_queue: Arc<crate::session::stream::video::shard_batch::QueueDepth>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
) -> Result<(), String> {
	let mut diagnostics = PipelineWindow::new(config.log_stats);
	let record_credit_waits = |diagnostics: &mut PipelineWindow, waits: u64, waited: std::time::Duration| {
		for _ in 0..waits.saturating_sub(1) {
			diagnostics.record_credit_wait(std::time::Duration::ZERO);
		}
		if waits > 0 {
			diagnostics.record_credit_wait(waited);
		}
	};

	while let Some(msg) = ctx_rx.recv().await {
		let msg = match msg {
			PyroWaveConsumerMessage::PacingBitrate(bitrate) => {
				if packet_tx
					.send(VideoPacketMessage::PacingBitrate {
						bitrate_bps: bitrate,
						burst_bps: None,
					})
					.await
					.is_err()
				{
					return Err("video packet channel closed".to_string());
				}
				continue;
			},
			PyroWaveConsumerMessage::ResetCounters(EpochActivation { generation, applied }) => {
				let (ready, waiting) = tokio::sync::oneshot::channel();
				if packet_tx
					.send(VideoPacketMessage::BeginEpoch {
						context: ctx.clone(),
						generation,
						ready,
					})
					.await
					.is_err()
				{
					let _ = applied.send(Err(()));
					return Err("video packet channel closed".to_string());
				}
				let result = waiting.await.map_err(|_| ());
				let failed = result.is_err();
				let _ = applied.send(result);
				if failed {
					return Err("video epoch activation cancelled".to_string());
				}
				continue;
			},
			PyroWaveConsumerMessage::BrowserFrame(msg) => {
				record_credit_waits(&mut diagnostics, msg.credit_waits, msg.credit_wait);
				let consumer_queue = std::time::Instant::now().saturating_duration_since(msg.encoded_at);
				let encoded_bytes = msg.data.len();
				let target = msg.target;
				let frame = crate::session::browser::EncodedFrame {
					data: msg.data,
					key_frame: true,
					recovery: false,
					frame_number: msg.frame_number,
					captured_at: target.created_at,
					_credit: Some(target.credit),
				};
				let handed_over = std::time::Instant::now();
				let stats = FrameStats {
					channel_wait: target.channel_wait,
					import: msg.import,
					convert: std::time::Duration::ZERO,
					slot_wait: std::time::Duration::ZERO,
					outstanding: target.outstanding.min(u8::MAX as usize) as u8,
					submit: msg.submit,
					consumer_queue,
					encode_wait: msg.encode_wait,
					packetize: std::time::Duration::ZERO,
					enqueue: std::time::Duration::ZERO,
					send: std::time::Duration::ZERO,
					total: handed_over.saturating_duration_since(target.created_at),
					encoded_bytes,
					wire_bytes: encoded_bytes,
					packet_count: 1,
					attempted_packet_count: 1,
					failed_packet_count: 0,
					discarded_packet_count: 0,
					data_shards: 0,
					parity_shards: 0,
					fec_percentage: 0,
					requested_fec_percentage: 0,
					stale_frames_dropped: 0,
					is_key_frame: true,
					source_interval: msg.source_interval,
					content_age: target.created_at.saturating_duration_since(target.source_time),
					vrr_capture: target.vrr_capture,
					capture_origin: target.capture_origin,
				};
				if packet_tx.send(VideoPacketMessage::Encoded(frame)).await.is_err() {
					return Err("video packet channel closed".to_string());
				}
				// The encode thread applies a staged rate on its first frame's completion.
				let _ = completion_tx.try_send(PyroWaveCompletion {
					epoch: target.epoch,
					frame_number: msg.frame_number,
					rate_generation: target.rate_generation,
					send: std::time::Duration::ZERO,
				});
				let _ = stats_tx.send(stats);
				continue;
			},
			PyroWaveConsumerMessage::Prepared(msg) => msg,
		};

		record_credit_waits(&mut diagnostics, msg.credit_waits, msg.credit_wait);
		let before_finish = std::time::Instant::now();
		let consumer_queue = before_finish.saturating_duration_since(msg.encoded_at);
		let frame_number = msg.frame_number;
		let encoded_bytes = msg.encoded_bytes;
		let target = msg.target;

		// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`),
		// so FEC parity and encryption never block a Tokio worker.
		let mut shards = packetizer
			.finish_prepared(msg.prepared)
			.map_err(|()| "failed to packetize PyroWave frame".to_string())?;

		shards.set_pacing_origin(target.pacing_origin);
		let packet_count = shards.shard_count();
		let packetized = std::time::Instant::now();
		shards.hold_until_release(target.credit);
		shards.track_queue(network_queue.clone());
		let stats = FrameStats {
			channel_wait: target.channel_wait,
			import: msg.import,
			convert: std::time::Duration::ZERO,
			slot_wait: std::time::Duration::ZERO,
			outstanding: target.outstanding.min(u8::MAX as usize) as u8,
			submit: msg.submit,
			consumer_queue,
			encode_wait: msg.encode_wait,
			packetize: msg.prepare_dur + packetized.duration_since(before_finish),
			enqueue: std::time::Duration::ZERO,
			send: std::time::Duration::ZERO,
			total: std::time::Duration::ZERO,
			encoded_bytes,
			wire_bytes: 0,
			packet_count: 0,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: shards.data_shards(),
			parity_shards: shards.parity_shards(),
			fec_percentage: shards.fec_percentage(),
			requested_fec_percentage: shards.requested_fec_percentage(),
			stale_frames_dropped: 0,
			is_key_frame: true,
			source_interval: msg.source_interval,
			content_age: target.created_at.saturating_duration_since(target.source_time),
			vrr_capture: target.vrr_capture,
			capture_origin: target.capture_origin,
		};
		let created_at = target.created_at;
		shards.set_observer(crate::session::stream::video::shard_batch::BatchObserver::PyroWave {
			stats: stats.clone(),
			stats_tx: stats_tx.clone(),
			completion_tx: completion_tx.clone(),
			epoch: target.epoch,
			frame_number,
			rate_generation: target.rate_generation,
			packet_count,
			packetized,
			created_at,
		});
		if packet_tx.send(VideoPacketMessage::Batch(shards)).await.is_err() {
			return Err("video packet channel closed".to_string());
		}
		let queued = std::time::Instant::now();
		tracing::trace!(
			frame_number,
			buffer_index = target.buffer_index,
			encoded_bytes,
			outstanding = target.outstanding,
			encode_wait_us = duration_micros_u64(msg.encode_wait),
			packet_channel_wait_us = duration_micros_u64(queued.duration_since(packetized)),
			"PyroWave frame handed to the sender"
		);
		diagnostics.record(
			&FrameStats {
				send: queued.duration_since(packetized),
				total: queued.saturating_duration_since(created_at),
				..stats
			},
			credits_in_flight.outstanding(),
			packet_tx.max_capacity() - packet_tx.capacity(),
			Some(target.import_cache_len),
		);
	}
	Ok(())
}
