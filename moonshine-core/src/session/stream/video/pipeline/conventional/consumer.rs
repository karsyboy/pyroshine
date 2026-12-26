//! Packet consumer of the conventional encoders: readback, HDR metadata,
//! packetization and hand-over to the sender.

use crate::session::AuthorizationReceiver;
use crate::session::browser::EncodedFrame;
use crate::session::capture::frame::{CaptureOrigin, Hdr10Metadata, HdrMetadata};
use crate::session::stream::video::FrameStats;
use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::pipeline::backend::{Packet, PacketFuture};
use crate::session::stream::video::pipeline::epoch::EpochActivation;
use crate::session::stream::video::pipeline::error::{apply_failure, encoder_failure};
use crate::session::stream::video::pipeline::failure::{
	EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess,
};
use crate::session::stream::video::pipeline::io::{ConsumerOutputs, Continuation};
use crate::session::stream::video::pipeline::{hdr_sei, padding};
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{FecChoice, FecController, FrameFecStatus, LossReport};
use crate::session::stream::video::transport::link_budget::conventional_burst_bps;
use crate::session::stream::video::transport::packetizer::{FrameInfo, FrameType, Packetizer};
use crate::session::stream::video::transport::rtp_clock::RtpClock;
use crate::session::stream::video::transport::shard_batch::{BatchObserver, FrameCredits, NetworkCredit, QueueDepth};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};

use super::latency::LatencySummary;

/// Per-submitted-frame context handed to the packet consumer thread, in
/// submission order. It travels alongside that frame's [`PacketFuture`] in a
/// single [`ConsumerMessage::Frame`], so the packet is paired with its context by
/// construction — there is no separate packet channel to keep in lockstep.
pub(in crate::session::stream::video::pipeline) struct FrameContext {
	/// When the source frame was captured (for end-to-end latency).
	pub(super) created_at: Instant,
	/// When the frame's content became current; the RTP timestamp's source.
	pub(super) source_time: Instant,
	/// Whether the frame carries newly captured content (not a replay).
	pub(super) new_content: bool,
	/// Captured with VRR (presentation-driven) pacing.
	pub(super) vrr_capture: bool,
	/// How the source frame was produced; diagnostics only.
	pub(super) capture_origin: CaptureOrigin,
	/// Pre-encode latency breakdown measured on the encoding thread.
	pub(super) channel_wait: Duration,
	pub(super) import: Duration,
	/// The conversion alone. [`FrameStats::convert`] also includes `slot_wait`.
	pub(super) convert: Duration,
	/// Time spent waiting for the encoder's input slot before the conversion.
	pub(super) slot_wait: Duration,
	/// Frames outstanding at submission, including this one.
	pub(super) outstanding: u8,
	/// Time spent in the `encode` submit call.
	pub(super) submit: Duration,
	/// When the submit call returned and the frame was ready for packet consumption.
	pub(super) submitted_at: Instant,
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
/// Each frame holds a [`NetworkCredit`] from submission through transport
/// resource release; `credits` is the bound the encoding thread admits by.
pub(in crate::session::stream::video::pipeline) async fn run_packet_consumer(
	messages: mpsc::Receiver<ConsumerMessage>,
	outputs: ConsumerOutputs,
	packetizer: Packetizer,
	encoder: EncoderLink,
	mut fec_feedback: watch::Receiver<FrameFecStatus>,
	mut loss_reports: watch::Receiver<LossReport>,
	authorization: AuthorizationReceiver,
) -> Result<(), String> {
	let config = &outputs.config;
	let fec = config.fec(&outputs.context).controller(false);
	// Ignore any FEC report carried over from a previous pipeline or epoch.
	fec_feedback.borrow_and_update();
	loss_reports.borrow_and_update();
	let Continuation {
		frame_number,
		sequence_number,
		rtp_clock,
	} = outputs.handover.take().unwrap_or_else(|| Continuation {
		frame_number: 0,
		sequence_number: 0,
		rtp_clock: RtpClock::new(outputs.telemetry.clock.clone()),
	});
	PacketConsumer {
		diagnostics: PipelineWindow::new(config.log_stats),
		latency: LatencySummary::new(config.log_stats),
		frame_interval: Duration::from_micros(1_000_000 / u64::from(outputs.context.fps)),
		outputs,
		packetizer,
		encoder,
		fec_feedback,
		loss_reports,
		authorization,
		fec,
		failures: FailurePolicy::default(),
		network_queue: Arc::new(QueueDepth::default()),
		frame_number,
		sequence_number,
		rtp_clock,
		logged_padding: false,
	}
	.run(messages)
	.await
}

/// What the consumer shares with the encoding thread.
pub(in crate::session::stream::video::pipeline) struct EncoderLink {
	/// The encoding thread's admission bound; diagnostics only.
	pub credits: Arc<FrameCredits>,
	/// Asks the encoder for a key frame when one it predicts from is not sent.
	pub key_frame: broadcast::Sender<()>,
	/// The parity the encoder budgets its next frames for (`EncoderBudget`).
	pub parity_level: Arc<AtomicU8>,
	/// Returns bitstream buffers to the encoder.
	pub packet_buffers: Option<pixelforge::PacketBufferPool>,
}

struct PacketConsumer {
	outputs: ConsumerOutputs,
	packetizer: Packetizer,
	encoder: EncoderLink,
	fec_feedback: watch::Receiver<FrameFecStatus>,
	loss_reports: watch::Receiver<LossReport>,
	authorization: AuthorizationReceiver,
	fec: FecController,
	failures: FailurePolicy,
	network_queue: Arc<QueueDepth>,
	/// Frames sent in this client epoch; the client's numbering starts at 1.
	frame_number: u32,
	sequence_number: u32,
	rtp_clock: RtpClock,
	frame_interval: Duration,
	logged_padding: bool,
	latency: LatencySummary,
	diagnostics: PipelineWindow,
}

impl PacketConsumer {
	/// Driven by the message channel: one `Frame` per submitted frame. When the
	/// encoding thread drops its sender, this loop ends after the last frame.
	async fn run(mut self, mut messages: mpsc::Receiver<ConsumerMessage>) -> Result<(), String> {
		while let Some(message) = messages.recv().await {
			let flow = match message {
				ConsumerMessage::Frame(context, future, credit) => self.send_frame(context, future, credit).await?,
				ConsumerMessage::PacingBitrate(bitrate_bps) => {
					let link_mbps = self.outputs.context.path_link_mbps();
					let burst_bps = Some(conventional_burst_bps(bitrate_bps, link_mbps));
					let pacing = VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps };
					self.forward(pacing).await
				},
				ConsumerMessage::ResetCounters(activation) => {
					self.restart();
					match self.outputs.begin_epoch(activation).await {
						Ok(()) => ControlFlow::Continue(()),
						Err(_) => ControlFlow::Break(()),
					}
				},
			};
			if flow.is_break() {
				break;
			}
		}
		self.outputs.handover.leave(Continuation {
			frame_number: self.frame_number,
			sequence_number: self.sequence_number,
			rtp_clock: self.rtp_clock,
		});
		Ok(())
	}

	/// A closed packet channel means the network sender is gone, i.e. the
	/// session is already tearing down. Stop the consumer; the encoding thread
	/// then sees its channel fail and exits too, which drops the video
	/// pipeline's shutdown token and tears the session down.
	async fn forward(&self, message: VideoPacketMessage) -> ControlFlow<()> {
		if self.outputs.send(message).await {
			ControlFlow::Continue(())
		} else {
			tracing::debug!("Video packet channel closed; stopping the packet consumer.");
			ControlFlow::Break(())
		}
	}

	fn restart(&mut self) {
		let now = Instant::now();
		self.frame_number = 0;
		self.sequence_number = 0;
		self.fec_feedback.borrow_and_update();
		self.loss_reports.borrow_and_update();
		self.fec.restart(now);
		self.encoder
			.parity_level
			.store(self.fec.percentage(), Ordering::Relaxed);
		self.rtp_clock.reset(now);
	}

	fn follow_fec_feedback(&mut self) {
		if self.fec_feedback.has_changed().unwrap_or(false) {
			self.fec.observe(*self.fec_feedback.borrow_and_update());
		}
		let now = Instant::now();
		if self.loss_reports.has_changed().unwrap_or(false) {
			let report = *self.loss_reports.borrow_and_update();
			// Nightjar sends them to every host that takes them, whatever it chose.
			if self.outputs.context.fec_choice == FecChoice::Auto {
				self.fec.observe_interval(report, now);
			}
		}
		self.fec.tick(now);
		self.encoder
			.parity_level
			.store(self.fec.percentage(), Ordering::Relaxed);
	}

	/// Await one frame's packet and hand it to the sender. `credit` is released
	/// on every early return; a packetized frame passes it on to its batch.
	async fn send_frame(
		&mut self,
		context: FrameContext,
		future: PacketFuture,
		credit: NetworkCredit,
	) -> Result<ControlFlow<()>, String> {
		const NEXT: ControlFlow<()> = ControlFlow::Continue(());
		self.follow_fec_feedback();
		let consumer_queue = Instant::now().saturating_duration_since(context.submitted_at);
		let mut packet = match future.await {
			Ok(packet) => packet,
			Err(error) => {
				// The encoder consumed this frame (possibly as a reference) but it
				// is never sent: a truncated/overflowed or unreadable bitstream
				// needs an IDR to keep the client's reference chain decodable.
				let failure = encoder_failure(EncodeStage::Readback, &error);
				if self.frame_failed(&failure)? == Recovery::RequestIdr {
					let _ = self.encoder.key_frame.send(());
				}
				return Ok(NEXT);
			},
		};
		let encode_wait = Instant::now().saturating_duration_since(context.submitted_at);
		self.complete_bitstream(&mut packet, &context);

		// RTP carries the frame's content time; see `rtp_clock`.
		let rtp_timestamp = self.rtp_clock.timestamp(context.source_time);
		let source_interval = if context.new_content {
			self.rtp_clock.content_interval(context.source_time)
		} else {
			Duration::ZERO
		};
		let capture_time = self
			.outputs
			.context
			.capture_timing
			.then(|| self.rtp_clock.capture_time(context.source_time));
		self.frame_number += 1;
		let stats = FrameStats {
			frame_number: self.frame_number,
			content_time: context.new_content.then_some(context.source_time),
			channel_wait: context.channel_wait,
			import: context.import,
			convert: context.convert + context.slot_wait,
			slot_wait: context.slot_wait,
			outstanding: context.outstanding,
			submit: context.submit,
			consumer_queue,
			encode_wait,
			encoded_bytes: packet.data.len(),
			is_key_frame: packet.is_key_frame,
			source_interval,
			content_age: context.created_at.saturating_duration_since(context.source_time),
			vrr_capture: context.vrr_capture,
			capture_origin: context.capture_origin,
			..FrameStats::default()
		};
		let frame_type = if packet.is_key_frame {
			FrameType::Key
		} else if context.recovers_invalidation {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};

		if self.authorization.borrow().browser().is_some() {
			let frame = EncodedFrame {
				data: packet.data,
				key_frame: packet.is_key_frame,
				recovery: frame_type == FrameType::Recovery,
				frame_number: self.frame_number,
				captured_at: context.created_at,
				_credit: Some(credit),
			};
			return Ok(self.send_to_browser(frame, stats).await);
		}
		let frame = FrameInfo {
			frame_type,
			frame_number: self.frame_number,
			rtp_timestamp,
			processing_latency: 0,
			capture_time,
			packet_size: self
				.outputs
				.jumbo
				.packet_size(self.outputs.context.packet_size, packet.data.len()),
			fec_percentage: self.fec.percentage(),
			minimum_fec_packets: self.fec.minimum_packets(self.outputs.context.minimum_fec_packets),
			asks_acknowledgement: packet.asks_acknowledgement,
		};
		self.send_packets(packet, frame, &context, credit, stats).await
	}

	/// A browser does its own framing over an encrypted connection: hand it the
	/// frame. The packet handler delivers it only while its generation is
	/// current, like a batch.
	async fn send_to_browser(&mut self, frame: EncodedFrame, stats: FrameStats) -> ControlFlow<()> {
		let total = frame.captured_at.elapsed();
		let flow = self.forward(VideoPacketMessage::Encoded(frame)).await;
		if flow.is_continue() {
			self.failures.record_success();
			let _ = self.outputs.stats.send(FrameStats {
				total,
				wire_bytes: stats.encoded_bytes,
				packet_count: 1,
				attempted_packet_count: 1,
				..stats
			});
		}
		flow
	}

	/// Packetize a frame and hand its datagrams to the sender.
	async fn send_packets(
		&mut self,
		packet: Packet,
		frame: FrameInfo,
		context: &FrameContext,
		credit: NetworkCredit,
		stats: FrameStats,
	) -> Result<ControlFlow<()>, String> {
		const NEXT: ControlFlow<()> = ControlFlow::Continue(());
		let started = Instant::now();
		// Capture-to-packetization latency in 100µs units, clamped to u16::MAX
		// (~6.55s). Clamp in the wider u128 *before* the cast, otherwise the
		// `as u16` would wrap for latencies > ~6.55s and report a tiny value.
		let latency = started.duration_since(context.created_at);
		let frame = FrameInfo {
			processing_latency: (latency.as_micros() / 100).min(u16::MAX as u128) as u16,
			..frame
		};
		// Runs on the dedicated `video-packetize` OS thread (see `ConsumerThread`),
		// so packetizing directly never blocks a Tokio worker or triggers `block_in_place`.
		let packetized = self
			.packetizer
			.packetize(&packet.data, frame, &mut self.sequence_number);
		if let Some(pool) = &self.encoder.packet_buffers {
			pool.recycle(packet.data);
		}
		// Drop just this frame rather than tearing down the session: the client
		// sees a gap (the frame number was already consumed) and requests an IDR,
		// which recovers the stream. A persistent failure (e.g. exhausted key
		// nonces) escalates and stops the stream.
		let mut shards = match packetized {
			Ok(shards) => shards,
			Err(error) => {
				self.frame_failed(&EncodeFailure::new(
					EncodeStage::Packetize,
					Recovery::DropFrame,
					SourceAccess::Completed,
					format!("failed to packetize encoded frame: {error}"),
				))?;
				let _ = self.encoder.key_frame.send(());
				return Ok(NEXT);
			},
		};
		self.failures.record_success();
		let packetized_at = Instant::now();
		let wire_bytes = shards.as_bytes().len();
		let packet_count = shards.shard_count();
		let stats = FrameStats {
			packetize: packetized_at - started,
			data_shards: shards.data_shards(),
			parity_shards: shards.parity_shards(),
			fec_percentage: shards.fec_percentage(),
			requested_fec_percentage: shards.requested_fec_percentage(),
			..stats
		};
		// Transfer this credit to the sender. Packet queue occupancy cannot hide
		// encoded work from capture admission, and cancellation/discard releases it.
		shards.hold_until_release(credit);
		shards.track_queue(self.network_queue.clone());
		shards.set_observer(BatchObserver::Conventional {
			stats: stats.clone(),
			stats_tx: self.outputs.stats.clone(),
			telemetry: self.outputs.telemetry.clone(),
			idr_tx: self.encoder.key_frame.clone(),
			packet_count,
			packetized: packetized_at,
			created_at: context.created_at,
		});
		if self.forward(VideoPacketMessage::Batch(shards)).await.is_break() {
			return Ok(ControlFlow::Break(()));
		}

		// Up to here this thread's own work; the observer reports the send.
		let queued_at = Instant::now();
		let enqueue = queued_at - packetized_at;
		self.report(
			&FrameStats {
				enqueue,
				send: enqueue,
				total: queued_at.duration_since(context.created_at),
				wire_bytes,
				packet_count,
				..stats
			},
			context.buffer_index,
		);
		Ok(NEXT)
	}

	fn frame_failed(&mut self, failure: &EncodeFailure) -> Result<Recovery, String> {
		apply_failure(&mut self.failures, failure, None).map_err(|error| error.to_string())
	}

	/// Drop rate-control padding and add the HDR metadata of a key frame.
	fn complete_bitstream(&mut self, packet: &mut Packet, context: &FrameContext) {
		let codec = self.outputs.context.format.codec;
		// Rate-control padding only consumes bandwidth (see `padding`).
		let padding_bytes = padding::strip(&mut packet.data, codec);
		if padding_bytes > 0 && !self.logged_padding {
			self.logged_padding = true;
			tracing::info!(
				padding_bytes,
				remaining_bytes = packet.data.len(),
				"The encoder pads frames to its bitrate; padding is removed before transmission"
			);
		}
		// Only when encoding as BT.2020+PQ: SDR frames encoded as sRGB carry no
		// HDR SEI. The values match the control-stream HDR metadata, including the
		// documented fallback for an undeclared mastering display.
		if packet.is_key_frame && context.inject_hdr {
			let metadata = Hdr10Metadata::for_stream(context.hdr_metadata.as_ref());
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &metadata, codec);
		}
	}

	fn report(&mut self, stats: &FrameStats, buffer_index: usize) {
		// Warn on spike frames (total > frame interval) so they stand out.
		if self.outputs.config.log_frame_spikes && stats.total > self.frame_interval {
			tracing::warn!(
				total_us = stats.total.as_micros() as u64,
				channel_us = stats.channel_wait.as_micros() as u64,
				import_us = stats.import.as_micros() as u64,
				convert_us = stats.convert.as_micros() as u64,
				submit_us = stats.submit.as_micros() as u64,
				consumer_queue_us = stats.consumer_queue.as_micros() as u64,
				encode_wait_us = stats.encode_wait.as_micros() as u64,
				packetize_us = stats.packetize.as_micros() as u64,
				enqueue_us = stats.enqueue.as_micros() as u64,
				encoded_bytes = stats.encoded_bytes,
				is_key_frame = stats.is_key_frame,
				buffer_index,
				"SPIKE: frame latency exceeds {}us",
				self.frame_interval.as_micros()
			);
		}
		self.latency.record(stats);
		self.diagnostics
			.record(stats, self.encoder.credits.outstanding(), self.outputs.queued(), None);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::authorization::StreamAuthorization;
	use crate::session::browser::BrowserEndpoint;
	use crate::session::ids::AuthorizationGeneration;

	/// A frame waits for the encoder's input before it is converted, and readers of the
	/// statistics expect that wait as a part of the conversion.
	#[tokio::test]
	async fn the_conversion_includes_the_wait_for_the_encoder() {
		let ms = Duration::from_millis;
		let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
		let (packets, mut sent) = mpsc::channel(4);
		let (stats_tx, mut stats) = broadcast::channel(4);
		let authorization =
			StreamAuthorization::new(AuthorizationGeneration::new(1), std::net::Ipv4Addr::LOCALHOST.into())
				.unwrap()
				.with_browser(Some(BrowserEndpoint::new().0));
		let credits = Arc::new(FrameCredits::new(3));
		let (frames, messages) = mpsc::channel(4);
		for (convert, slot_wait) in [(5, 0), (10, 4), (0, 0)] {
			let now = Instant::now();
			let context = FrameContext {
				created_at: now,
				source_time: now,
				new_content: true,
				vrr_capture: false,
				capture_origin: CaptureOrigin::default(),
				channel_wait: Duration::ZERO,
				import: Duration::ZERO,
				convert: ms(convert),
				slot_wait: ms(slot_wait),
				outstanding: 1,
				submit: Duration::ZERO,
				submitted_at: now,
				inject_hdr: false,
				recovers_invalidation: false,
				hdr_metadata: None,
				buffer_index: 0,
			};
			let (encoded, future) = tokio::sync::oneshot::channel();
			let packet = Packet {
				is_key_frame: true,
				asks_acknowledgement: false,
				data: vec![0; 64],
			};
			assert!(encoded.send(Ok(packet)).is_ok());
			let message = ConsumerMessage::Frame(context, PacketFuture::Native(future), credits.take().0);
			assert!(frames.send(message).await.is_ok());
		}
		drop(frames);
		run_packet_consumer(
			messages,
			ConsumerOutputs {
				packets,
				stats: stats_tx,
				telemetry: Default::default(),
				context: crate::session::stream::video::VideoStreamContext {
					fps: 60,
					..Default::default()
				},
				config: Default::default(),
				handover: Default::default(),
				jumbo: Default::default(),
			},
			Packetizer::new(false, keys_rx),
			EncoderLink {
				credits,
				key_frame: broadcast::channel(1).0,
				parity_level: Default::default(),
				packet_buffers: None,
			},
			watch::channel(Default::default()).1,
			watch::channel(Default::default()).1,
			watch::channel(authorization).1,
		)
		.await
		.unwrap();
		while sent.recv().await.is_some() {}
		let mut seen = Vec::new();
		while let Ok(frame) = stats.try_recv() {
			seen.push((frame.convert, frame.slot_wait));
		}
		assert_eq!(seen, [(ms(5), ms(0)), (ms(14), ms(4)), (ms(0), ms(0))]);
	}
}
