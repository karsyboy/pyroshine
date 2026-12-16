//! Packet consumer of the conventional encoders: readback, HDR metadata,
//! packetization and hand-over to the sender.

use crate::session::capture::frame::{CaptureOrigin, Hdr10Metadata, HdrMetadata};
use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::pipeline::backend::PacketFuture;
use crate::session::stream::video::pipeline::epoch::EpochActivation;
use crate::session::stream::video::pipeline::error::{apply_failure, encoder_failure};
use crate::session::stream::video::pipeline::failure::{
	EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess,
};
use crate::session::stream::video::pipeline::{hdr_sei, padding};
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{FecController, FrameFecStatus};
use crate::session::stream::video::transport::packetizer::{FrameType, Packetizer};
use crate::session::stream::video::transport::shard_batch::NetworkCredit;
use crate::session::stream::video::{FrameStats, VideoStreamConfig, VideoStreamContext};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::{broadcast, mpsc, watch};

use super::latency::{LatencySample, log_latency_summary};

/// Per-submitted-frame context handed to the packet consumer thread, in
/// submission order. It travels alongside that frame's [`PacketFuture`] in a
/// single [`ConsumerMessage::Frame`], so the packet is paired with its context by
/// construction — there is no separate packet channel to keep in lockstep.
pub(in crate::session::stream::video::pipeline) struct FrameContext {
	/// When the source frame was captured (for end-to-end latency).
	pub(super) created_at: std::time::Instant,
	/// When the frame's content became current; the RTP timestamp's source.
	pub(super) source_time: std::time::Instant,
	/// Whether the frame carries newly captured content (not a replay).
	pub(super) new_content: bool,
	/// Captured with VRR (presentation-driven) pacing.
	pub(super) vrr_capture: bool,
	/// How the source frame was produced; diagnostics only.
	pub(super) capture_origin: CaptureOrigin,
	/// Pre-encode latency breakdown measured on the encoding thread.
	pub(super) channel_wait: std::time::Duration,
	pub(super) import: std::time::Duration,
	pub(super) convert: std::time::Duration,
	/// Part of `convert` spent waiting for the encoder's input slot.
	pub(super) slot_wait: std::time::Duration,
	/// Frames outstanding at submission, including this one.
	pub(super) outstanding: u8,
	/// Time spent in the `encode` submit call.
	pub(super) submit: std::time::Duration,
	/// When the submit call returned and the frame was ready for packet consumption.
	pub(super) submitted_at: std::time::Instant,
	/// Whether HDR SEI metadata should be injected on key frames for this frame
	/// (true when the encoder's VUI is BT.2020+PQ).
	pub(super) inject_hdr: bool,
	/// The first frame submitted after a reference frame invalidation, sent as
	/// a recovery frame unless it is a key frame.
	pub(super) recovers_invalidation: bool,
	/// HDR mastering metadata to inject, if any.
	pub(super) hdr_metadata: Option<HdrMetadata>,
	/// Source GBM buffer index (for spike diagnostics); `usize::MAX` for the
	/// IDR re-encode path, which has no captured frame.
	pub(super) buffer_index: usize,
}

/// Message from the encoding thread to the packet consumer thread, in
/// submission order. Passed by value: boxing `Frame` would allocate per frame.
#[allow(clippy::large_enum_variant)]
pub(in crate::session::stream::video::pipeline) enum ConsumerMessage {
	/// A submitted frame's context together with the [`PacketFuture`] that
	/// resolves with its encoded packet. Awaiting the future yields the packet
	/// for exactly this frame, so context and packet are paired by construction.
	Frame(FrameContext, PacketFuture, NetworkCredit),
	/// Reset the RTP/frame counters (client reconnect/resume), so subsequent
	/// packets restart from frame 1. Ordered with `Frame` messages so it takes
	/// effect before any frame submitted after the reset.
	ResetCounters(EpochActivation),
	/// Update transmit pacing for a live bitrate change, ordered ahead of the
	/// first frame encoded under the new rate.
	PacingBitrate(u64),
}

/// Packet consumer thread: for each submitted frame, awaits its
/// [`PacketFuture`] to get the encoded packet, injects HDR SEI if needed,
/// packetizes and sends it over the network channel, and emits latency stats.
///
/// Running this off the encoding thread is what realizes the latency win of the
/// asynchronous encoder: a packet is resolved by pixelforge's readback thread at
/// roughly the GPU encode time and sent here immediately, rather than waiting for
/// the encoding thread's next loop iteration. Pairing is implicit — each message
/// carries both the context and the future for the same frame.
///
/// `in_flight` counts frames submitted through transport resource release; each fully
/// processed (or dropped) frame decrements it via [`NetworkCredit`], which is the
/// signal the encoding thread's drop-to-catch-up gate reads.
#[allow(clippy::too_many_arguments)]
pub(in crate::session::stream::video::pipeline) async fn run_packet_consumer(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	packet_tx: mpsc::Sender<VideoPacketMessage>,
	stats_tx: broadcast::Sender<FrameStats>,
	in_flight: Arc<AtomicUsize>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
	mut fec_feedback_rx: watch::Receiver<FrameFecStatus>,
	authorization_rx: crate::session::AuthorizationReceiver,
	parity_level: Arc<std::sync::atomic::AtomicU8>,
	packet_buffer_pool: Option<pixelforge::PacketBufferPool>,
) -> Result<(), String> {
	let mut failures = FailurePolicy::default();
	let mut logged_padding = false;
	let network_queue = Arc::new(crate::session::stream::video::transport::shard_batch::QueueDepth::default());
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut rtp_clock = crate::session::stream::video::transport::rtp_clock::RtpClock::new();
	let mut latency_samples: Vec<LatencySample> = if config.log_stats {
		Vec::with_capacity(512)
	} else {
		Vec::new()
	};
	let mut last_summary_time = std::time::Instant::now();
	let mut diagnostics = PipelineWindow::new(config.log_stats);
	let frame_interval_us = 1_000_000 / ctx.fps as u128;
	let mut fec_controller = FecController::new(
		config.fec_mode,
		config.fec_percentage,
		config.fec_min_percentage,
		config.fec_max_percentage,
		false,
	);
	// Ignore any FEC report carried over from a previous pipeline or epoch.
	fec_feedback_rx.borrow_and_update();

	// Driven by the message channel: one `Frame` per submitted frame. When the
	// encoding thread drops its sender, this loop ends after the last frame.
	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future, credit) = match msg {
			ConsumerMessage::PacingBitrate(bitrate_bps) => {
				let burst_bps = Some(
					crate::session::stream::video::transport::link_budget::conventional_burst_bps(
						bitrate_bps,
						ctx.path_link_mbps(),
					),
				);
				if packet_tx
					.send(VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps })
					.await
					.is_err()
				{
					tracing::debug!("Couldn't send pacing bitrate update, video packet channel closed.");
					break;
				}
				continue;
			},
			ConsumerMessage::ResetCounters(EpochActivation { generation, applied }) => {
				frame_number = 0;
				fec_feedback_rx.borrow_and_update();
				fec_controller.restart(std::time::Instant::now());
				parity_level.store(fec_controller.percentage(), std::sync::atomic::Ordering::Relaxed);
				sequence_number = 0;
				rtp_clock.reset(std::time::Instant::now());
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
					break;
				}
				let result = waiting.await.map_err(|_| ());
				let failed = result.is_err();
				let _ = applied.send(result);
				if failed {
					break;
				}
				continue;
			},
			ConsumerMessage::Frame(frame_context, future, credit) => (frame_context, future, credit),
		};

		if fec_feedback_rx.has_changed().unwrap_or(false) {
			fec_controller.observe(*fec_feedback_rx.borrow_and_update());
		}
		fec_controller.tick(std::time::Instant::now());
		// The encoder budgets the next frames for this parity (EncoderBudget).
		parity_level.store(fec_controller.percentage(), std::sync::atomic::Ordering::Relaxed);

		// Keep the submission credit on early errors; successful packetization
		// transfers it to the network batch.
		let _in_flight = credit;

		let t_wait_started = std::time::Instant::now();
		let consumer_queue_dur = t_wait_started.saturating_duration_since(frame_context.submitted_at);
		let mut packet = match future.await {
			Ok(packet) => packet,
			Err(e) => {
				// The encoder consumed this frame (possibly as a reference) but it
				// is never sent: a truncated/overflowed or unreadable bitstream
				// needs an IDR to keep the client's reference chain decodable.
				let failure = encoder_failure(EncodeStage::Readback, &e);
				if apply_failure(&mut failures, &failure, None)? == Recovery::RequestIdr {
					let _ = idr_tx.send(());
				}
				continue;
			},
		};
		let t_packet_ready = std::time::Instant::now();
		let encode_wait_dur = t_packet_ready.saturating_duration_since(frame_context.submitted_at);

		// Rate-control padding only consumes bandwidth (see `padding`).
		let padding_bytes = padding::strip(&mut packet.data, ctx.format.codec);
		if padding_bytes > 0 && !logged_padding {
			logged_padding = true;
			tracing::info!(
				padding_bytes,
				remaining_bytes = packet.data.len(),
				"The encoder pads frames to its bitrate; padding is removed before transmission"
			);
		}

		// Inject HDR metadata into the bitstream on key frames, but only when
		// encoding as BT.2020+PQ. SDR frames encoded as sRGB carry no HDR SEI.
		// The values match the control-stream HDR metadata, including the
		// documented fallback for an undeclared mastering display.
		if packet.is_key_frame && frame_context.inject_hdr {
			let m = Hdr10Metadata::for_stream(frame_context.hdr_metadata.as_ref());
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &m, ctx.format.codec);
		}

		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.is_key_frame;

		// RTP carries the frame's content time; see `rtp_clock`.
		let rtp_timestamp = rtp_clock.timestamp(frame_context.source_time);
		let source_interval = if frame_context.new_content {
			rtp_clock.content_interval(frame_context.source_time)
		} else {
			std::time::Duration::ZERO
		};
		let content_age = frame_context
			.created_at
			.saturating_duration_since(frame_context.source_time);
		let vrr_capture = frame_context.vrr_capture;
		let capture_origin = frame_context.capture_origin;
		frame_number += 1;

		let t_start = std::time::Instant::now();
		// Capture-to-packetization latency in 100µs units, clamped to u16::MAX
		// (~6.55s). Clamp in the wider u128 *before* the cast, otherwise the
		// `as u16` would wrap for latencies > ~6.55s and report a tiny value.
		let processing_latency = t_start.duration_since(frame_context.created_at);
		let latency_100us = (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16;

		let frame_type = if is_key_frame {
			FrameType::Key
		} else if frame_context.recovers_invalidation {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		// A browser does its own framing over an encrypted connection: hand it the frame. The
		// packet handler delivers it only while its generation is current, like a batch.
		if authorization_rx.borrow().browser().is_some() {
			let stats = FrameStats {
				channel_wait: frame_context.channel_wait,
				import: frame_context.import,
				convert: frame_context.convert,
				slot_wait: frame_context.slot_wait,
				outstanding: frame_context.outstanding,
				submit: frame_context.submit,
				consumer_queue: consumer_queue_dur,
				encode_wait: encode_wait_dur,
				packetize: std::time::Duration::ZERO,
				enqueue: std::time::Duration::ZERO,
				send: std::time::Duration::ZERO,
				total: t_start.saturating_duration_since(frame_context.created_at),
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
				is_key_frame,
				source_interval,
				content_age,
				vrr_capture,
				capture_origin,
			};
			let frame = crate::session::browser::EncodedFrame {
				data: packet.data,
				key_frame: is_key_frame,
				recovery: frame_type == FrameType::Recovery,
				frame_number,
				captured_at: frame_context.created_at,
				_credit: Some(_in_flight),
			};
			if packet_tx.send(VideoPacketMessage::Encoded(frame)).await.is_err() {
				tracing::debug!("Couldn't hand over an encoded frame, video packet channel closed.");
				break;
			}
			failures.record_success();
			let _ = stats_tx.send(stats);
			continue;
		}

		// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`),
		// so packetizing directly never blocks a Tokio worker or triggers `block_in_place`.
		let packetized = packetizer.packetize(
			&packet.data,
			frame_type,
			ctx.packet_size,
			fec_controller.minimum_packets(ctx.minimum_fec_packets),
			fec_controller.percentage(),
			frame_number,
			&mut sequence_number,
			rtp_timestamp,
			latency_100us,
		);
		if let Some(pool) = &packet_buffer_pool {
			pool.recycle(packet.data);
		}
		let mut shards = match packetized {
			Ok(shards) => shards,
			// Drop just this frame rather than tearing down the session: the
			// client sees a gap (the frame number was already consumed) and
			// requests an IDR, which recovers the stream. A persistent failure
			// (e.g. exhausted key nonces) escalates and stops the stream.
			Err(()) => {
				let failure = EncodeFailure::new(
					EncodeStage::Packetize,
					Recovery::DropFrame,
					SourceAccess::Completed,
					"failed to packetize encoded frame",
				);
				apply_failure(&mut failures, &failure, None)?;
				let _ = idr_tx.send(());
				continue;
			},
		};
		failures.record_success();
		let wire_bytes = shards.as_bytes().len();
		let packet_count = shards.shard_count();
		let fec_layout = (
			shards.data_shards(),
			shards.parity_shards(),
			shards.fec_percentage(),
			shards.requested_fec_percentage(),
		);

		let t_packetized = std::time::Instant::now();

		// A closed packet channel means the network sender is gone, i.e. the
		// session is already tearing down. Stop the consumer; the encoding thread
		// then sees its `frame_ctx_tx` fail and exits too, which drops the
		// video-pipeline shutdown token and tears the session down.
		// Transfer this credit to the sender. Packet queue occupancy cannot hide
		// encoded work from capture admission, and cancellation/discard releases it.
		shards.hold_until_release(_in_flight);
		shards.track_queue(network_queue.clone());
		let completion_stats = FrameStats {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			slot_wait: frame_context.slot_wait,
			outstanding: frame_context.outstanding,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			packetize: t_packetized - t_start,
			enqueue: std::time::Duration::ZERO,
			send: std::time::Duration::ZERO,
			total: std::time::Duration::ZERO,
			encoded_bytes,
			wire_bytes: 0,
			packet_count: 0,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: fec_layout.0,
			parity_shards: fec_layout.1,
			fec_percentage: fec_layout.2,
			requested_fec_percentage: fec_layout.3,
			stale_frames_dropped: 0,
			is_key_frame,
			source_interval,
			content_age,
			vrr_capture,
			capture_origin,
		};
		shards.set_observer(
			crate::session::stream::video::transport::shard_batch::BatchObserver::Conventional {
				stats: completion_stats,
				stats_tx: stats_tx.clone(),
				idr_tx: idr_tx.clone(),
				packet_count,
				packetized: t_packetized,
				created_at: frame_context.created_at,
			},
		);
		if packet_tx.send(VideoPacketMessage::Batch(shards)).await.is_err() {
			tracing::debug!("Couldn't send packet batch, video packet channel closed.");
			break;
		}

		let t_sent = std::time::Instant::now();

		let packetize_dur = t_packetized - t_start;
		let send_dur = t_sent - t_packetized;
		let total = t_sent.duration_since(frame_context.created_at);

		// Warn on spike frames (total > frame interval) so they stand out.
		if config.log_frame_spikes && total.as_micros() > frame_interval_us {
			tracing::warn!(
				total_us = total.as_micros() as u64,
				channel_us = frame_context.channel_wait.as_micros() as u64,
				import_us = frame_context.import.as_micros() as u64,
				convert_us = frame_context.convert.as_micros() as u64,
				submit_us = frame_context.submit.as_micros() as u64,
				consumer_queue_us = consumer_queue_dur.as_micros() as u64,
				encode_wait_us = encode_wait_dur.as_micros() as u64,
				packetize_us = packetize_dur.as_micros() as u64,
				enqueue_us = send_dur.as_micros() as u64,
				encoded_bytes,
				is_key_frame,
				buffer_index = frame_context.buffer_index,
				"SPIKE: frame latency exceeds {}us",
				frame_interval_us
			);
		}

		if config.log_stats {
			latency_samples.push(LatencySample {
				channel_wait: frame_context.channel_wait,
				import: frame_context.import,
				convert: frame_context.convert,
				submit: frame_context.submit,
				consumer_queue: consumer_queue_dur,
				encode_wait: encode_wait_dur,
				packetize: packetize_dur,
				send: send_dur,
				total,
				encoded_bytes,
				wire_bytes,
				packet_count,
				is_key_frame,
			});
		}

		let stats = FrameStats {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			slot_wait: frame_context.slot_wait,
			outstanding: frame_context.outstanding,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			packetize: packetize_dur,
			enqueue: send_dur,
			send: send_dur,
			total,
			encoded_bytes,
			wire_bytes,
			packet_count,
			attempted_packet_count: 0,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: fec_layout.0,
			parity_shards: fec_layout.1,
			fec_percentage: fec_layout.2,
			requested_fec_percentage: fec_layout.3,
			stale_frames_dropped: 0,
			is_key_frame,
			source_interval,
			content_age,
			vrr_capture,
			capture_origin,
		};
		diagnostics.record(
			&stats,
			in_flight.load(Ordering::Relaxed),
			packet_tx.max_capacity() - packet_tx.capacity(),
			None,
		);

		// Periodic summary every 5 seconds.
		if config.log_stats
			&& last_summary_time.elapsed() >= std::time::Duration::from_secs(5)
			&& !latency_samples.is_empty()
		{
			log_latency_summary(&latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
	Ok(())
}
