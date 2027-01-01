//! Packet consumer of the conventional encoders: readback, HDR metadata,
//! packetization and hand-over to the sender.

use crate::session::AuthorizationReceiver;
use crate::session::browser::{EncodedFrame, FrameReport};
use crate::session::capture::frame::{CaptureOrigin, Hdr10Metadata, HdrMetadata};
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::video::diagnostics::PipelineWindow;
use crate::session::stream::video::pipeline::backend::{Packet, PacketFuture};
use crate::session::stream::video::pipeline::convert::LuminanceSample;
use crate::session::stream::video::pipeline::epoch::EpochActivation;
use crate::session::stream::video::pipeline::error::{apply_failure, encoder_failure};
use crate::session::stream::video::pipeline::failure::{
	EncodeFailure, EncodeStage, FailurePolicy, Recovery, SourceAccess,
};
use crate::session::stream::video::pipeline::io::{ConsumerOutputs, Continuation};
use crate::session::stream::video::pipeline::{hdr_sei, padding};
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::transport::fec::{FecChoice, FecController, FrameFecStatus, LossReport};
use crate::session::stream::video::transport::packetizer::{FrameInfo, FrameType, Packetizer};
use crate::session::stream::video::transport::rtp_clock::RtpClock;
use crate::session::stream::video::transport::shard_batch::{BatchObserver, FrameCredits, NetworkCredit, QueueDepth};
use crate::session::stream::video::{FrameStats, VideoCodec};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};

#[cfg(test)]
mod tests;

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
	pub(super) auto_hdr: Option<moonshine_management::dto::AutoHdrStatus>,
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
	/// Optional measurement of these converted pixels, under the frame credit.
	pub(super) luminance: Option<LuminanceSample>,
	pub(super) inject_hdr10_plus: bool,
	pub(super) inject_dolby_vision: bool,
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
		outputs,
		packetizer,
		generation: encoder.generation,
		encoder,
		fec_feedback,
		loss_reports,
		authorization,
		fec,
		failures: FailurePolicy::replacing_encoder(),
		network_queue: Arc::new(QueueDepth::default()),
		frame_number,
		sequence_number,
		rtp_clock,
		logged_padding: false,
		dolby_vision: Default::default(),
		reported_rpu_error: false,
	}
	.run(messages)
	.await
}

/// What the consumer shares with the encoding thread.
pub(in crate::session::stream::video::pipeline) struct EncoderLink {
	/// The encoding thread's admission bound; diagnostics only.
	pub credits: Arc<FrameCredits>,
	pub generation: AuthorizationGeneration,
	/// Asks the encoder for a key frame when one it predicts from is not sent.
	pub key_frame: broadcast::Sender<()>,
	/// The parity the encoder budgets its next frames for (`EncoderBudget`).
	pub parity_level: Arc<AtomicU8>,
	/// Returns bitstream buffers to the encoder.
	pub packet_buffers: Option<pixelforge::PacketBufferPool>,
	/// Set here once the encoder must be replaced, with the reason. The consumer
	/// goes on, so commands that arrive meanwhile keep their order.
	pub done: Arc<OnceLock<String>>,
}

struct PacketConsumer {
	outputs: ConsumerOutputs,
	packetizer: Packetizer,
	encoder: EncoderLink,
	fec_feedback: watch::Receiver<FrameFecStatus>,
	loss_reports: watch::Receiver<LossReport>,
	authorization: AuthorizationReceiver,
	generation: AuthorizationGeneration,
	fec: FecController,
	failures: FailurePolicy,
	network_queue: Arc<QueueDepth>,
	/// Frames sent in this client epoch; the client's numbering starts at 1.
	frame_number: u32,
	sequence_number: u32,
	rtp_clock: RtpClock,
	logged_padding: bool,
	dolby_vision: super::super::dolby_vision::RpuWriter,
	reported_rpu_error: bool,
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
					let burst_bps = Some(self.outputs.context.conventional_burst_bps(bitrate_bps));
					let pacing = VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps };
					self.forward(pacing).await
				},
				ConsumerMessage::ResetCounters(activation) => {
					self.restart();
					let generation = activation.generation;
					match self.outputs.begin_epoch(activation).await {
						Ok(()) => {
							self.generation = generation;
							ControlFlow::Continue(())
						},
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
		self.dolby_vision = Default::default();
		self.reported_rpu_error = false;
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
		let hdr10_plus_inserted = self.complete_bitstream(&mut packet, &context);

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
		if hdr10_plus_inserted {
			tracing::trace!(
				target: "moonshine_core::hdr10_plus",
				generation = %self.generation,
				frame = self.frame_number,
				replay = !context.new_content,
				"{}",
				if self.outputs.context.format.codec == VideoCodec::Av1 {
					"Prepared HDR10+ metadata OBU"
				} else {
					"Prepared HDR10+ prefix SEI"
				}
			);
		}
		let stats = FrameStats {
			frame_number: self.frame_number,
			content_time: context.new_content.then_some(context.source_time),
			auto_hdr: context.auto_hdr,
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
				report: Some(FrameReport::new(stats, self.outputs.stats.clone(), context.created_at)),
			};
			return Ok(self.send_to_browser(frame).await);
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
	/// current, like a batch. The frame's report publishes what became of it.
	async fn send_to_browser(&mut self, frame: EncodedFrame) -> ControlFlow<()> {
		let flow = self.forward(VideoPacketMessage::Encoded(frame)).await;
		if flow.is_continue() {
			self.failures.record_success();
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
		if context.new_content
			&& let Some(sample) = &context.luminance
			&& tracing::enabled!(target: "moonshine_core::hdr_luminance", tracing::Level::TRACE)
			&& self.authorization.borrow().generation() == self.generation
		{
			tracing::trace!(
				target: "moonshine_core::hdr_luminance",
				generation = %self.generation,
				frame = frame.frame_number,
				peak_nits = sample.peak_nits,
				max_rgb_nits = sample.max_rgb_nits,
				p50_nits = sample.percentile_nits(50),
				p95_nits = sample.percentile_nits(95),
				p99_nits = sample.percentile_nits(99),
				"HDR luminance at packet enqueue"
			);
		}
		let enqueue = queued_at - packetized_at;
		self.report(&FrameStats {
			enqueue,
			send: enqueue,
			total: queued_at.duration_since(context.created_at),
			..stats
		});
		Ok(NEXT)
	}

	fn frame_failed(&mut self, failure: &EncodeFailure) -> Result<Recovery, String> {
		match apply_failure(&mut self.failures, failure, None) {
			Err(error) if error.replace_encoder => {
				let _ = self.encoder.done.set(error.message);
				Ok(failure.recovery)
			},
			result => result.map_err(|error| error.to_string()),
		}
	}

	/// Drop rate-control padding and add the frame’s static and dynamic HDR metadata.
	fn complete_bitstream(&mut self, packet: &mut Packet, context: &FrameContext) -> bool {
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
		if self.authorization.borrow().generation() != self.generation {
			return false;
		}
		if let Some(profile) = self.outputs.context.dolby_vision {
			self.write_dolby_vision(packet, context, profile);
		}
		context.inject_hdr10_plus
			&& context.luminance.as_ref().is_some_and(|sample| match codec {
				VideoCodec::Hevc => hdr_sei::inject_hdr10_plus(&mut packet.data, sample),
				VideoCodec::Av1 => hdr_sei::inject_av1_hdr10_plus(&mut packet.data, sample),
				_ => false,
			})
	}

	fn write_dolby_vision(
		&mut self,
		packet: &mut Packet,
		context: &FrameContext,
		profile: crate::session::stream::video::DolbyVisionProfile,
	) {
		let Some(sample) = context.luminance.as_ref().filter(|_| context.inject_dolby_vision) else {
			self.dolby_vision.clear_scene();
			return;
		};
		// PQ keeps the source mastering metadata. HLG has a fixed
		// 1,000-nit reference and no declared content light levels.
		let metadata = Hdr10Metadata::for_stream(match profile {
			crate::session::stream::video::DolbyVisionProfile::Pq => context.hdr_metadata.as_ref(),
			crate::session::stream::video::DolbyVisionProfile::Hlg => None,
		});
		match self
			.dolby_vision
			.write(&mut packet.data, sample, profile, metadata, packet.is_key_frame)
		{
			Ok(true) => tracing::trace!(target: "moonshine_core::dolby_vision",
				generation = %self.generation, frame = self.frame_number + 1,
				key_frame = packet.is_key_frame, replay = !context.new_content, ?profile, "Prepared Dolby Vision RPU"),
			Ok(false) => {},
			Err(error) if !self.reported_rpu_error => {
				self.reported_rpu_error = true;
				tracing::warn!(%error, "Dolby Vision metadata unavailable; sending the base layer");
			},
			Err(_) => {},
		}
	}

	fn report(&mut self, stats: &FrameStats) {
		self.diagnostics
			.record(stats, self.encoder.credits.outstanding(), self.outputs.queued(), None);
	}
}
