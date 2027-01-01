//! The PyroWave encoding loop.
//!
//! PyroWave encodes and reads a frame back synchronously and has no
//! inter-frame references, so a loss needs no encoder recovery: the client
//! simply continues with the next frame, or with a replay of the last one when
//! the screen is static.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{mpsc, watch};

use super::credits::{MAX_FRAMES_IN_FLIGHT, pyrowave_credit_limit};
use super::demand::DemandTracker;
use super::epoch::{EpochActivation, LoopExit};
use super::error::{LoopError, apply_failure};
use super::failure::FailurePolicy;
use super::io::{ConsumerOutputs, EncoderCommands, PipelineIo};
use super::overlay::OverlaySupport;
use super::worker::{ConsumerThread, send_blocking};
use super::{RENDER_READY_BOUND, VideoPipelineInner};
use crate::session::AuthorizationReceiver;
use crate::session::auto_hdr::SdrToHdr;
use crate::session::capture::admission::{CaptureReceiver, OverlayCaps};
use crate::session::capture::frame::{CaptureOrigin, ExportedFrame, FrameColorSpace, HdrMetadata, HdrModeState};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::format::TransferFunction;
use crate::session::stream::video::pyrowave::{
	MappedPyroWaveFrame, PyroWaveEncoder, SOURCE_PATCHES, SOURCE_REVISION, SOURCE_URL, quality_reference_frame_bytes,
};
use crate::session::stream::video::pyrowave_protocol::PyroWaveDialect;
use crate::session::stream::video::rate::{PendingRate, RateState};
use crate::session::stream::video::transport::fec::{EncoderBudget, FecController};
use crate::session::stream::video::transport::gso_socket::duration_micros_u64;
use crate::session::stream::video::transport::link_budget::fec_ceiling;
use crate::session::stream::video::transport::packet_size::JumboPath;
use crate::session::stream::video::transport::packetizer::{
	FecWarnings, FrameInfo, FrameType, Packetizer, prepare_foundation_mapped, prepare_pyrowave_mapped,
};
use crate::session::stream::video::transport::rtp_clock::RtpClock;
use crate::session::stream::video::transport::shard_batch::{
	FrameCredits, PyroWaveCompletion, QueueDepth, ShardBufferPool,
};
use crate::session::stream::video::{ClientTelemetry, VideoStreamConfig, VideoStreamContext};

mod auto_hdr;
mod consumer;

use self::auto_hdr::AutoHdrInput;

use self::consumer::{
	PyroWaveConsumerMessage, PyroWaveFrame, PyroWavePayload, PyroWaveSource, run_pyrowave_packet_consumer,
};

/// A send longer than the frame budget is reported after this many in a row.
const SLOW_SENDS_REPORTED: u32 = 30;

/// Numbers and packetizes encoded frames on the encoding thread: the mapped
/// bitstream is only valid until the next encode.
struct FramePreparer<'a> {
	ctx: &'a VideoStreamContext,
	authorization: AuthorizationReceiver,
	shard_pool: ShardBufferPool,
	frame_number: u32,
	sequence_number: u32,
	rtp_clock: RtpClock,
	fec_warnings: FecWarnings,
	jumbo: Arc<JumboPath>,
}

/// When a frame was captured and when its content became current. A replay has
/// neither: it shows old content again now.
struct FrameTimes {
	created_at: Instant,
	source_time: Instant,
	new_content: bool,
}

/// Time the encode thread spent waiting for credits since its last frame.
#[derive(Default)]
struct CreditWaits {
	count: u64,
	waited: Duration,
}

impl FramePreparer<'_> {
	fn restart(&mut self, now: Instant) {
		self.frame_number = 0;
		self.sequence_number = 0;
		self.rtp_clock.reset(now);
	}

	/// Copy `mapped` into packets, or into one buffer for a browser.
	fn prepare(
		&mut self,
		mapped: &MappedPyroWaveFrame<'_>,
		fec: &FecController,
		times: &FrameTimes,
		waits: CreditWaits,
	) -> Result<PyroWaveFrame, LoopError> {
		let started = Instant::now();
		let foundation = self.ctx.pyrowave_dialect == Some(PyroWaveDialect::Foundation);
		self.frame_number = self.frame_number.wrapping_add(1);
		if self.frame_number == 0 && foundation {
			self.frame_number = 1;
		}
		let frame_number = self.frame_number;
		let rtp_timestamp = self.rtp_clock.timestamp(times.source_time);
		let source_interval = if times.new_content {
			self.rtp_clock.content_interval(times.source_time)
		} else {
			Duration::ZERO
		};
		let latency = (started.duration_since(times.created_at).as_micros() / 100).min(u16::MAX as u128) as u16;
		let encode_times = mapped.times;
		let encoded_bytes = mapped.total_bytes();
		let browser = self.authorization.borrow().browser().is_some();
		let payload = if browser {
			PyroWavePayload::Browser(mapped.to_vec())
		} else {
			let ctx = self.ctx;
			let frame = FrameInfo {
				// Every PyroWave frame is intra-coded.
				frame_type: FrameType::Key,
				frame_number,
				rtp_timestamp,
				processing_latency: if foundation && !times.new_content { 0 } else { latency },
				capture_time: ctx
					.capture_timing
					.then(|| self.rtp_clock.capture_time(times.source_time)),
				packet_size: self.jumbo.packet_size(ctx.packet_size, encoded_bytes),
				fec_percentage: fec.percentage(),
				minimum_fec_packets: fec.minimum_packets(ctx.minimum_fec_packets),
				asks_acknowledgement: false,
			};
			if foundation {
				prepare_foundation_mapped(
					mapped,
					ctx.encrypt_video,
					frame,
					&self.shard_pool,
					&mut self.sequence_number,
				)
				.map(PyroWavePayload::Foundation)
			} else {
				prepare_pyrowave_mapped(
					mapped,
					ctx.encrypt_video,
					frame,
					&self.shard_pool,
					&mut self.sequence_number,
					&mut self.fec_warnings,
				)
				.map(PyroWavePayload::Packets)
			}
			.map_err(|error| format!("failed to packetize PyroWave frame: {error}"))?
		};
		let encoded_at = Instant::now();
		Ok(PyroWaveFrame {
			payload,
			frame_number,
			source_interval,
			encoded_bytes,
			times: encode_times,
			prepare: encoded_at.duration_since(started),
			encoded_at,
			credit_waits: waits.count,
			credit_wait: waits.waited,
		})
	}
}

/// A live bitrate installed in the encoder, applied once the first frame
/// encoded with it has been sent. The number keeps a newer rate from receiving
/// an older frame's completion.
#[derive(Default)]
struct StagedRate {
	generation: u64,
	pending: Option<PendingRate>,
	/// The pending rate already travels with a frame.
	assigned: bool,
}

impl StagedRate {
	fn stage(&mut self, rate: PendingRate) {
		if let Some(old) = self.pending.replace(rate) {
			old.finish(RateState::Superseded, None, None);
		}
		self.generation = self.generation.wrapping_add(1);
		self.assigned = false;
	}

	fn clear(&mut self) {
		self.pending = None;
		self.assigned = false;
	}

	/// The number the next captured frame carries, if it is the first with the
	/// pending rate.
	fn assign(&mut self) -> Option<u64> {
		(self.pending.is_some() && !self.assigned).then(|| {
			self.assigned = true;
			self.generation
		})
	}

	fn completed(&mut self, generation: Option<u64>, frame_number: u32) {
		if generation == Some(self.generation)
			&& let Some(rate) = self.pending.take()
		{
			self.assigned = false;
			rate.finish(RateState::Applied, Some(u64::from(frame_number)), None);
		}
	}
}

/// Frames for the periodic GPU timing report.
struct GpuWindow {
	started: Instant,
	frames: u64,
	encodes: u64,
}

/// One encoder's lifetime, from its first frame to a reconfiguration, a
/// release or the end of the session.
///
/// Fields drop in order on an early error: the consumer is cancelled and
/// joined before the encoder is destroyed.
struct PyroWaveEpoch<'a> {
	/// PyroWave composites layers in the scaler or the Auto HDR prepass.
	_overlays: OverlaySupport<'a>,
	consumer: ConsumerThread,
	consumer_tx: mpsc::Sender<PyroWaveConsumerMessage>,
	/// Each batch reports its completion here once. The credits bound the
	/// number outstanding, so a send never finds the channel full.
	completions: std::sync::mpsc::Receiver<PyroWaveCompletion>,

	ctx: &'a VideoStreamContext,
	config: &'a VideoStreamConfig,
	demand: &'a DemandTracker,
	frames: &'a CaptureReceiver,
	commands: &'a mut EncoderCommands,
	hdr_metadata: &'a watch::Sender<HdrModeState>,
	stop: &'a ShutdownManager<SessionShutdownReason>,
	telemetry: &'a ClientTelemetry,

	preparer: FramePreparer<'a>,
	/// Frames admitted and not yet transport-complete (see `credits`). Capture
	/// admission itself ends once a frame is encoded; these credits travel
	/// through packetization to the sender and wake this thread when released.
	credits: Arc<FrameCredits>,
	waits: CreditWaits,
	fec: FecController,
	/// Automatic FEC does not decay while no client is attached, so an
	/// attaching client does not inherit 0% parity with zero delivery reports.
	fec_paused: bool,
	/// Automatic parity rides inside the bitrate; the budget makes room for it.
	parity: EncoderBudget,
	/// What the host's link can carry, when it is known.
	link_bitrate: Option<usize>,
	rate: StagedRate,
	/// Counts client epochs, so a completion of an older one cannot apply a
	/// rate staged in a newer one.
	epoch: u64,
	failures: FailurePolicy,

	frame_interval: Duration,
	/// A requested replay of the last frame, kept until a frame is sent.
	resend_last: bool,
	last_frame_time: Instant,
	slow_sends: u32,
	last_slow_send_warning: Option<Instant>,
	gpu_window: GpuWindow,

	capture_context: Option<&'a pixelforge::VideoContext>,
	auto_hdr: Option<AutoHdrInput>,
	auto_hdr_unavailable: bool,
	encoder: PyroWaveEncoder,
}

impl VideoPipelineInner {
	/// Encode captures with a new PyroWave encoder until the epoch ends, after
	/// activating the client epoch in `applied` when there is one.
	pub(super) fn run_pyrowave_encoding_loop(
		&self,
		io: &mut PipelineIo,
		applied: Option<EpochActivation>,
	) -> Result<LoopExit, LoopError> {
		let ctx = &self.context;
		ctx.format.validate()?;
		let mut encoder = PyroWaveEncoder::new(
			&self.capture_context,
			ctx.format,
			ctx.width,
			ctx.height,
			ctx.bitrate,
			ctx.fps,
			self.config.pyrowave_queue,
		)?;
		encoder.set_sdr_content_as_sdr(ctx.pyrowave_sdr_as_sdr);
		// Until a frame says otherwise, assume the SDR desktop or launcher a
		// session starts on: announcing HDR first would switch a client that
		// presents by HDR mode into HDR and straight back at every start.
		let state = if ctx.format.transfer == super::super::TransferFunction::Hlg {
			HdrModeState::hlg()
		} else {
			HdrModeState::new(encoder.encodes_as_hdr(FrameColorSpace::Srgb))
		};
		let _ = io.hdr_metadata.send(state);
		self.activate_reconfigured_epoch(io, applied)?;
		// Start the 60s attach window once the encoder is ready and the epoch
		// is active, so slow encoder setup cannot consume the client's grace.
		self.demand.reset_attach_grace();
		PyroWaveEpoch::start(self, io, encoder)?.run()
	}
}

impl<'a> PyroWaveEpoch<'a> {
	fn start(
		pipeline: &'a VideoPipelineInner,
		io: &'a mut PipelineIo,
		encoder: PyroWaveEncoder,
	) -> Result<Self, LoopError> {
		let ctx = &pipeline.context;
		let config = &pipeline.config;
		let quality_reference_bytes =
			quality_reference_frame_bytes(ctx.width, ctx.height, ctx.format.chroma, ctx.format.bit_depth);
		let policy = config.fec(ctx);
		let mut fec = policy.controller(true);
		fec.limit_max(link_fec_ceiling(config, ctx, ctx.bitrate));
		let link_bitrate = config.pyrowave_link_bitrate(ctx);
		let parity = EncoderBudget::new(
			policy.mode,
			fec.percentage(),
			ctx.bitrate as u64,
			io.audio_repeats.clone(),
		);
		tracing::info!(
			codec = "PyroWave",
			gpu = encoder.device_name(),
			visible_width = ctx.width,
			visible_height = ctx.height,
			fps = ctx.fps,
			chroma = %ctx.format.chroma,
			bit_depth = ctx.format.bit_depth.bits(),
			hdr = ctx.format.hdr,
			requested_bitrate_bps = ctx.bitrate,
			maximum_frame_bytes = encoder.maximum_frame_bytes(),
			quality_reference_frame_bytes = quality_reference_bytes,
			effective_packet_size = ctx.packet_size,
			fec_mode = ?policy.mode,
			fec_min_percentage = config.fec_min_percentage,
			fec_max_percentage = config.fec_max_percentage,
			initial_fec_percentage = fec.percentage(),
			host_link_mbps = ctx.link_mbps,
			client_link_mbps = ctx.client_link_mbps,
			pacing_link_mbps = ctx.pacing_link_mbps,
			link_bitrate_bps = ?link_bitrate,
			pyrowave_source = SOURCE_URL,
			pyrowave_revision = SOURCE_REVISION,
			pyrowave_patches = SOURCE_PATCHES,
			"Initialized zero-copy PyroWave encoder"
		);
		if encoder.maximum_frame_bytes().saturating_mul(4) < quality_reference_bytes.saturating_mul(3) {
			tracing::warn!(
				maximum_frame_bytes = encoder.maximum_frame_bytes(),
				quality_reference_frame_bytes = quality_reference_bytes,
				"Requested PyroWave bitrate provides a suspiciously low per-frame quality budget"
			);
		}
		// Automatic parity fits inside the bitrate (`EncoderBudget`); fixed parity
		// rides on top of it.
		if !parity.enabled() && fec.percentage() >= 10 {
			let estimated_fec_bps = ctx.bitrate.saturating_mul(fec.percentage() as usize) / 100;
			tracing::warn!(
				encoded_bitrate_bps = ctx.bitrate,
				estimated_fec_bitrate_bps = estimated_fec_bps,
				estimated_wire_bitrate_bps = ctx.bitrate.saturating_add(estimated_fec_bps),
				"PyroWave wire bandwidth substantially exceeds its encoded bitrate because of FEC (before remaining packet overhead)"
			);
		}

		let overlays = OverlaySupport::declare(
			&io.frames,
			OverlayCaps::PIXELS
				.union(OverlayCaps::DMABUF)
				.union(OverlayCaps::PQ_SOURCE),
		);
		let packetizer =
			Packetizer::new(ctx.encrypt_video, pipeline.keys_rx.clone()).with_fec_pool(pipeline.fec_pool.clone());
		let shard_pool = packetizer.shard_pool();
		// Ignore any FEC report carried over from a previous pipeline or epoch.
		io.commands.fec_feedback.borrow_and_update();

		let credits = Arc::new(FrameCredits::new(pyrowave_credit_limit()));
		let (completion_tx, completions) = std::sync::mpsc::sync_channel(MAX_FRAMES_IN_FLIGHT);
		let (consumer_tx, consumer_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT + 2);
		let consumer = ConsumerThread::spawn(
			&io.runtime,
			"video-packetize",
			run_pyrowave_packet_consumer(
				consumer_rx,
				ConsumerOutputs {
					packets: io.packets.clone(),
					stats: io.stats.clone(),
					telemetry: io.telemetry.clone(),
					context: ctx.clone(),
					config: config.clone(),
					handover: Default::default(),
					jumbo: pipeline.jumbo.clone(),
				},
				packetizer,
				credits.clone(),
				Arc::new(QueueDepth::default()),
				completion_tx,
			),
		)?;
		let now = Instant::now();
		Ok(Self {
			_overlays: overlays,
			consumer,
			consumer_tx,
			completions,
			ctx,
			config,
			demand: &pipeline.demand,
			frames: &io.frames,
			commands: &mut io.commands,
			hdr_metadata: &io.hdr_metadata,
			stop: &io.stop,
			telemetry: &io.telemetry,
			preparer: FramePreparer {
				ctx,
				authorization: pipeline.authorization_rx.clone(),
				shard_pool,
				frame_number: 0,
				sequence_number: 0,
				rtp_clock: RtpClock::new(io.telemetry.clock.clone()),
				fec_warnings: FecWarnings::default(),
				jumbo: pipeline.jumbo.clone(),
			},
			credits,
			waits: CreditWaits::default(),
			fec,
			fec_paused: !pipeline.demand.wanted(),
			parity,
			link_bitrate,
			rate: StagedRate::default(),
			epoch: 0,
			failures: FailurePolicy::default(),
			frame_interval: Duration::from_secs_f64(1.0 / ctx.fps as f64),
			resend_last: false,
			last_frame_time: now,
			slow_sends: 0,
			last_slow_send_warning: None,
			gpu_window: GpuWindow {
				started: now,
				frames: 0,
				encodes: 0,
			},
			capture_context: Some(&pipeline.capture_context),
			auto_hdr: None,
			auto_hdr_unavailable: false,
			encoder,
		})
	}

	fn run(mut self) -> Result<LoopExit, LoopError> {
		while !self.stop.is_shutdown_triggered() {
			let wakes = self.demand.wakes();
			// Tells the compositor whether anyone watches (detached_frame_rate).
			self.frames.set_delivering(self.demand.wanted());
			self.collect_completions();
			self.install_requested_rate()?;
			if let Ok(command) = self.commands.reconfigure.try_recv() {
				self.frames.reset();
				return self.finish(LoopExit::Reconfigure(command));
			}
			while let Ok(activation) = self.commands.reset.try_recv() {
				self.restart_for_client(activation)?;
			}
			while matches!(self.commands.idr.try_recv(), Ok(()) | Err(TryRecvError::Lagged(_))) {
				self.resend_last = true;
			}
			// Loss reports require no encoder-state invalidation. Drain the channel
			// so it cannot lag.
			while self.commands.references.try_recv().is_ok() {}
			self.follow_loss();

			// No captures while no client can receive them (PERF-001), and no
			// client buffers held for them either. Release only once every encode
			// and send has completed.
			if !self.demand.wanted() && self.demand.release_due() && self.credits.outstanding() == 0 {
				return self.finish(LoopExit::Release);
			}
			let message = match self.next_capture(wakes) {
				Ok(frame) => {
					self.telemetry.rates.captured();
					self.encode_capture(frame)?
				},
				Err(RecvTimeoutError::Timeout) => self.replay_last_frame()?,
				Err(RecvTimeoutError::Disconnected) => break,
			};
			let Some(message) = message else {
				continue;
			};
			if send_blocking(&self.consumer_tx, message).is_err() {
				if self.stop.is_shutdown_triggered() {
					break;
				}
				return Err("video consumer stopped".into());
			}
			self.report_gpu_timings();
		}
		self.finish(LoopExit::Stop)
	}

	/// Wait for the consumer to send what it holds. A consumer that stopped on
	/// a terminal failure ends the stream.
	fn finish(self, exit: LoopExit) -> Result<LoopExit, LoopError> {
		drop(self.consumer_tx);
		self.consumer.join()?;
		Ok(exit)
	}

	/// Apply a staged rate once its first frame was sent, and report a link that
	/// cannot keep up.
	fn collect_completions(&mut self) {
		while let Ok(done) = self.completions.try_recv() {
			if done.epoch == self.epoch {
				self.rate.completed(done.rate_generation, done.frame_number);
			}
			if done.send <= self.frame_interval {
				self.slow_sends = 0;
				continue;
			}
			self.slow_sends = self.slow_sends.saturating_add(1);
			if self.slow_sends >= SLOW_SENDS_REPORTED
				&& self
					.last_slow_send_warning
					.is_none_or(|last| last.elapsed() >= Duration::from_secs(30))
			{
				tracing::warn!(
					send_us = duration_micros_u64(done.send),
					frame_budget_us = duration_micros_u64(self.frame_interval),
					"PyroWave send backpressure is consistently exceeding the frame budget"
				);
				self.last_slow_send_warning = Some(Instant::now());
			}
		}
	}

	fn install_requested_rate(&mut self) -> Result<(), LoopError> {
		let Some(mut rate) = self.commands.rate.take() else {
			return Ok(());
		};
		// A live rate change stays within the host's link, as the negotiated rate
		// does.
		let requested = (rate.requested() as usize).min(self.link_bitrate.unwrap_or(usize::MAX));
		match self.encoder.set_bitrate(requested, self.ctx.fps) {
			Ok(accepted) => {
				self.parity.set_cap(accepted as u64);
				self.fec.limit_max(link_fec_ceiling(self.config, self.ctx, accepted));
				// Ordered ahead of the next batch, which is the first one encoded
				// with this budget.
				send_blocking(
					&self.consumer_tx,
					PyroWaveConsumerMessage::PacingBitrate(accepted as u64),
				)
				.map_err(|_| "video packet channel closed")?;
				rate.stage(u32::try_from(accepted).unwrap_or(u32::MAX));
				self.rate.stage(rate);
			},
			Err(error) => rate.finish(RateState::Failed, None, Some(error)),
		}
		Ok(())
	}

	/// Keep the encoder for a resumed client, but restart the stream.
	fn restart_for_client(&mut self, activation: EpochActivation) -> Result<(), LoopError> {
		self.frames.reset();
		self.demand.reset_attach_grace();
		self.epoch += 1;
		let now = Instant::now();
		self.preparer.restart(now);
		self.commands.fec_feedback.borrow_and_update();
		self.fec
			.limit_max(link_fec_ceiling(self.config, self.ctx, self.ctx.bitrate));
		self.fec.restart(now);
		// The consumer orders BeginEpoch behind every batch of the old epoch so
		// those complete or discard before activating this one.
		let generation = activation.generation;
		send_blocking(&self.consumer_tx, PyroWaveConsumerMessage::ResetCounters(activation))
			.map_err(|_| "video consumer stopped during resume")?;
		// The client that came back has its own generation: without this its bitrate requests are
		// refused as stale, and the rate of the client before it is still reported.
		self.commands.rate.activate(generation);
		self.rate.clear();
		self.encoder.set_bitrate(self.ctx.bitrate, self.ctx.fps)?;
		self.parity.restart(self.ctx.bitrate as u64);
		tracing::info!("Reset PyroWave counters and activated resumed video epoch");
		self.resend_last = true;
		Ok(())
	}

	/// Let automatic FEC follow the client's reports, and fit its parity inside
	/// the bitrate.
	fn follow_loss(&mut self) {
		if self.commands.fec_feedback.has_changed().unwrap_or(false) {
			self.fec.observe(*self.commands.fec_feedback.borrow_and_update());
		}
		let now = Instant::now();
		if self.demand.wanted() {
			if self.fec_paused {
				self.fec.restart_window(now);
				self.fec_paused = false;
			}
			self.fec.tick(now);
		} else {
			self.fec_paused = true;
		}
		self.parity.level().store(self.fec.percentage(), Ordering::Relaxed);
		let Some(video) = self.parity.poll(now) else {
			return;
		};
		match self
			.encoder
			.set_bitrate(usize::try_from(video).unwrap_or(usize::MAX), self.ctx.fps)
		{
			Ok(applied) => tracing::debug!(
				bitrate_bps = self.parity.cap(),
				parity_percentage = self.parity.percent(),
				video_bitrate_bps = applied,
				"Video budget leaves room for automatic FEC and repeated audio"
			),
			Err(error) => tracing::warn!(%error, "Cannot fit automatic FEC inside the video bitrate"),
		}
	}

	/// Wait up to a frame interval for a capture.
	///
	/// While every credit is held, sleep until the sender releases one rather
	/// than for a whole interval, so demand is raised as soon as the oldest frame
	/// is sent and the capture lands on the next tick.
	fn next_capture(&mut self, wakes: u64) -> Result<ExportedFrame, RecvTimeoutError> {
		let mut timeout = self.frame_interval;
		if self.demand.wanted() && !self.credits.available() {
			let waited = Instant::now();
			if !self.credits.wait_available(self.frame_interval) {
				timeout = self.frame_interval.saturating_sub(waited.elapsed());
			}
			self.waits.count += 1;
			self.waits.waited = self.waits.waited.saturating_add(waited.elapsed());
		}
		if self.demand.wanted() {
			self.frames.recv_timeout_if(timeout, self.credits.available())
		} else {
			self.demand.wait_paused(self.frames, wakes)
		}
	}

	/// Lay out the GPU handoff only when the scene first needs expansion.
	fn prepare_auto_hdr(&mut self, frame: &mut ExportedFrame) -> Result<bool, super::failure::EncodeFailure> {
		let transfer = self.ctx.format.transfer;
		if frame.sdr_to_hdr.is_none()
			|| (transfer == TransferFunction::Hlg && matches!(frame.sdr_to_hdr, Some(SdrToHdr::ReferenceWhite(_))))
		{
			return Ok(false);
		}
		if let Some(context) = self.capture_context
			&& self.auto_hdr.is_none()
			&& !self.auto_hdr_unavailable
		{
			match AutoHdrInput::new(context, &self.encoder, (self.ctx.width, self.ctx.height)) {
				Ok(input) => self.auto_hdr = Some(input),
				Err(error) => {
					tracing::warn!(target: "moonshine_core::auto_hdr", %error, "PyroWave Auto HDR unavailable, using the negotiated base");
					self.auto_hdr_unavailable = true;
				},
			}
		}
		let Some(input) = &mut self.auto_hdr else {
			frame.sdr_to_hdr = None;
			return Ok(false);
		};
		input.prepare(frame, transfer, RENDER_READY_BOUND)?;
		// The encode reads the shared image only; the captured buffers and
		// layers can be recycled as soon as the conversion completes.
		frame.consumed.store(true, Ordering::Release);
		Ok(true)
	}

	/// Encode one capture; `None` when it was dropped.
	fn encode_capture(&mut self, mut frame: ExportedFrame) -> Result<Option<PyroWaveConsumerMessage>, LoopError> {
		// Demand is raised only below the bound, but a capture claimed before a
		// replay took the last credit can still arrive. It is released unencoded
		// rather than exceed the bound.
		if !self.credits.available() {
			frame.consumed.store(true, Ordering::Release);
			return Ok(None);
		}
		let (credit, outstanding) = self.credits.take();
		if frame.has_overlays() && (frame.width != self.ctx.width || frame.height != self.ctx.height) {
			// Overlays are composited only into unscaled input. A capture that
			// raced an extent change is dropped rather than encoded without its
			// cursor; the next one is composited by GLES.
			frame.consumed.store(true, Ordering::Release);
			return Ok(None);
		}
		self.gpu_window.encodes += 1;
		self.resend_last = false;
		let received_at = Instant::now();
		let pacing_origin = frame.pacing_origin();
		let prepared = match self.prepare_auto_hdr(&mut frame) {
			Ok(prepared) => prepared,
			Err(failure) => {
				let result = apply_failure(&mut self.failures, &failure, Some(&frame.consumed));
				if !failure.releases_source() {
					crate::kept::keep((frame, self.auto_hdr.take()));
				}
				result?;
				return Ok(None);
			},
		};
		let encoded = if prepared {
			self.encoder
				.encode_prepared(&mut frame, &self.auto_hdr.as_ref().unwrap().input)
		} else {
			self.encoder.encode_mapped(&mut frame, RENDER_READY_BOUND)
		};
		let mapped = match encoded {
			Ok(mapped) => mapped,
			Err(failure) => {
				if prepared && !failure.releases_source() {
					crate::kept::keep(self.auto_hdr.take());
				}
				apply_failure(&mut self.failures, &failure, Some(&frame.consumed))?;
				return Ok(None);
			},
		};
		self.failures.record_success();
		self.telemetry.rates.submitted();
		// get_mapped_raw_bitstream waited for the GPU fence, so the compositor
		// buffer is no longer referenced by PyroWave.
		frame.consumed.store(true, Ordering::Release);
		let rate_generation = self.rate.assign();
		let encoded = self.preparer.prepare(
			&mapped,
			&self.fec,
			&FrameTimes {
				created_at: frame.created_at,
				source_time: frame.source_time,
				new_content: true,
			},
			std::mem::take(&mut self.waits),
		)?;
		let (color, metadata) = if prepared {
			(
				FrameColorSpace::Bt2020Pq,
				match frame.sdr_to_hdr {
					Some(SdrToHdr::VulkanItm(itm)) => Some(itm.mastering()),
					Some(SdrToHdr::TrueHdr { parameters, .. }) => Some(parameters.mastering()),
					_ => None,
				},
			)
		} else {
			(frame.color_space, frame.hdr_metadata)
		};
		let source = PyroWaveSource {
			auto_hdr: crate::session::auto_hdr::frame_status(self.encoder.encodes_as_hdr(color), frame.sdr_to_hdr),
			created_at: frame.created_at,
			source_time: frame.source_time,
			new_content: true,
			pacing_origin,
			buffer_index: frame.buffer_index,
			channel_wait: received_at.saturating_duration_since(frame.created_at),
			vrr_capture: frame.vrr_capture,
			capture_origin: frame.origin,
			credit,
			outstanding,
			epoch: self.epoch,
			rate_generation,
			retained_imports: self.encoder.retained_imports(),
		};
		self.follow_hdr(color, metadata);
		self.last_frame_time = Instant::now();
		Ok(Some(PyroWaveConsumerMessage::Frame(encoded, source)))
	}

	/// Send the last frame again when the client asked for one and the screen is
	/// static; `None` when there is nothing to send. A capture under way answers
	/// the request with newer content, which a replay would hold up behind its
	/// own paced send or, with the last credit, drop.
	fn replay_last_frame(&mut self) -> Result<Option<PyroWaveConsumerMessage>, LoopError> {
		if !(self.resend_last
			&& self.credits.available()
			&& !self.frames.claimed()
			&& self.demand.may_replay(2 * self.frame_interval))
		{
			if !self.demand.wanted() {
				// No client: captures are not requested, so none arrive.
				self.last_frame_time = Instant::now();
			} else if self.last_frame_time.elapsed() > Duration::from_secs(5) {
				tracing::warn!("No frames received for 5 seconds");
				self.last_frame_time = Instant::now();
			}
			return Ok(None);
		}
		self.resend_last = false;
		if !self.encoder.has_last_mapped() {
			return Ok(None);
		}
		let now = Instant::now();
		let (credit, outstanding) = self.credits.take();
		let retained_imports = self.encoder.retained_imports();
		let Some(mapped) = self.encoder.last_mapped() else {
			return Ok(None);
		};
		let encoded = self.preparer.prepare(
			&mapped,
			&self.fec,
			&FrameTimes {
				created_at: now,
				source_time: now,
				new_content: false,
			},
			std::mem::take(&mut self.waits),
		)?;
		self.telemetry.rates.repeated();
		let source = PyroWaveSource {
			auto_hdr: None,
			created_at: now,
			source_time: now,
			new_content: false,
			pacing_origin: now,
			buffer_index: usize::MAX,
			channel_wait: Duration::ZERO,
			vrr_capture: false,
			capture_origin: CaptureOrigin::default(),
			credit,
			outstanding,
			epoch: self.epoch,
			rate_generation: None,
			retained_imports,
		};
		Ok(Some(PyroWaveConsumerMessage::Frame(encoded, source)))
	}

	/// Tell the client whether this frame is HDR10 or the 10-bit sRGB SDR sent
	/// to a client that presents by HDR mode. The mode travels on the control
	/// stream, apart from the frame, so such a client may convert a frame or two
	/// around a switch with the previous mode.
	fn follow_hdr(&self, color_space: FrameColorSpace, metadata: Option<HdrMetadata>) {
		if !self.ctx.format.hdr {
			return;
		}
		let enabled = self.encoder.encodes_as_hdr(color_space);
		let state = if self.ctx.format.transfer == super::super::TransferFunction::Hlg {
			HdrModeState::hlg()
		} else {
			HdrModeState {
				hlg: false,
				enabled,
				metadata: metadata.filter(|_| enabled),
			}
		};
		let _ = self.hdr_metadata.send_if_modified(|current| {
			if *current == state {
				return false;
			}
			if current.enabled != state.enabled {
				tracing::info!(
					"PyroWave content switched to {}",
					if enabled { "HDR (BT.2020/PQ)" } else { "SDR (sRGB)" }
				);
			}
			*current = state;
			true
		});
	}

	/// Count a sent frame, and report GPU timings every five seconds.
	fn report_gpu_timings(&mut self) {
		let window = &mut self.gpu_window;
		window.frames += 1;
		if !self.config.log_stats || window.started.elapsed() < Duration::from_secs(5) {
			return;
		}
		let seconds = window.started.elapsed().as_secs_f64();
		self.encoder
			.report_gpu_timings(window.encodes as f64 / seconds, window.frames as f64 / seconds);
		*window = GpuWindow {
			started: Instant::now(),
			frames: 0,
			encodes: 0,
		};
	}
}

/// The most parity that still fits the host's link beside `bitrate`.
fn link_fec_ceiling(config: &VideoStreamConfig, ctx: &VideoStreamContext, bitrate: usize) -> u8 {
	fec_ceiling(
		ctx.path_link_mbps(),
		ctx.packet_size,
		bitrate as u64,
		config.fec_max_percentage,
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::capture::admission::capture_channel;
	use crate::session::ids::AuthorizationGeneration;
	use crate::session::stream::MediaDemand;
	use crate::session::stream::video::pipeline::epoch::EpochActivation;
	use crate::session::stream::video::pyrowave::{finished_frame, stand_in_encoder};
	use crate::session::stream::video::rate;
	use tokio::sync::broadcast;

	/// An epoch around the stand-in encoder, with the ends of its channels that a test asks for.
	macro_rules! epoch {
		($generation:ident, $epoch:ident, $frames:ident, $sender:ident, $control:ident, $consumer:ident) => {
			let ctx = VideoStreamContext {
				packet_size: 1024,
				fps: 60,
				bitrate: 10_000_000,
				..Default::default()
			};
			let config = VideoStreamConfig::default();
			let (_keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
			let peer = std::net::Ipv4Addr::LOCALHOST.into();
			let (_authorization, authorization) =
				watch::channel(crate::session::authorization::StreamAuthorization::new($generation, peer).unwrap());
			let (idr_tx, idr) = broadcast::channel(1);
			let ($control, rate) = rate::channel($generation);
			let (consumer_tx, $consumer) = mpsc::channel(1);
			let mut commands = EncoderCommands {
				idr,
				idr_tx,
				references: broadcast::channel(1).1,
				reset: std::sync::mpsc::channel::<EpochActivation>().1,
				reconfigure: std::sync::mpsc::channel().1,
				rate,
				fec_feedback: watch::channel(Default::default()).1,
				loss_reports: watch::channel(Default::default()).1,
			};
			let demand = MediaDemand::new();
			demand.set(true);
			let demand = DemandTracker::new(demand);
			let ($sender, $frames) = capture_channel();
			let hdr_metadata = watch::channel(HdrModeState::new(false)).0;
			let stop = ShutdownManager::new();
			let telemetry = ClientTelemetry::default();
			let policy = config.fec(&ctx);
			let now = Instant::now();
			let mut $epoch = PyroWaveEpoch {
				_overlays: OverlaySupport::declare(&$frames, OverlayCaps::NONE),
				consumer: ConsumerThread::spawn(&tokio::runtime::Handle::current(), "test", async { Ok(()) }).unwrap(),
				consumer_tx,
				completions: std::sync::mpsc::sync_channel(1).1,
				ctx: &ctx,
				config: &config,
				demand: &demand,
				frames: &$frames,
				commands: &mut commands,
				hdr_metadata: &hdr_metadata,
				stop: &stop,
				telemetry: &telemetry,
				preparer: FramePreparer {
					ctx: &ctx,
					authorization,
					shard_pool: Packetizer::new(false, keys_rx).shard_pool(),
					frame_number: 0,
					sequence_number: 0,
					rtp_clock: RtpClock::new(Default::default()),
					fec_warnings: FecWarnings::default(),
					jumbo: Default::default(),
				},
				credits: Arc::new(FrameCredits::new(2)),
				waits: CreditWaits::default(),
				fec: policy.controller(true),
				fec_paused: false,
				parity: EncoderBudget::new(policy.mode, 0, 10_000_000, Default::default()),
				link_bitrate: None,
				rate: StagedRate::default(),
				epoch: 0,
				failures: FailurePolicy::default(),
				frame_interval: Duration::ZERO,
				resend_last: true,
				last_frame_time: now,
				slow_sends: 0,
				last_slow_send_warning: None,
				gpu_window: GpuWindow {
					started: now,
					frames: 0,
					encodes: 0,
				},
				capture_context: None,
				auto_hdr: None,
				auto_hdr_unavailable: false,
				encoder: stand_in_encoder(),
			};
		};
	}

	/// A replay stands in for a capture only while none is under way: the
	/// capture's own frame would wait behind the replay's paced send, or be
	/// released unencoded when the replay took the last credit.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_replay_waits_for_a_capture_under_way() {
		let generation = AuthorizationGeneration::new(1);
		epoch!(generation, epoch, frames, sender, _control, _consumer);
		epoch
			.encoder
			.encode_mapped(&mut finished_frame(), Duration::ZERO)
			.map(drop)
			.unwrap();

		frames.request_for_test();
		let capture = sender.try_acquire().expect("the compositor takes the request");
		assert!(epoch.replay_last_frame().unwrap().is_none());
		assert!(epoch.resend_last, "the request stays");

		// The capture came to nothing, so the last frame answers the request.
		drop(capture);
		assert!(matches!(
			epoch.replay_last_frame().unwrap(),
			Some(PyroWaveConsumerMessage::Frame(_, source)) if !source.new_content
		));
		assert!(!epoch.resend_last);
	}

	/// A client that comes back to the same encoder is a new generation for the rate mailbox too:
	/// its bitrate requests are taken, and those of the client before it are not.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_client_that_comes_back_can_change_the_bitrate() {
		let generation = AuthorizationGeneration::new(1);
		epoch!(generation, epoch, _frames, _sender, control, consumer);
		let mut consumer = consumer;
		let next = AuthorizationGeneration::new(2);
		assert!(
			control.request(next, 20_000_000).is_err(),
			"nobody has the next generation yet"
		);

		let (applied, _applied) = tokio::sync::oneshot::channel();
		let activation = EpochActivation {
			gate: None,
			generation: next,
			applied,
		};
		assert!(tokio::task::block_in_place(|| epoch.restart_for_client(activation)).is_ok());

		assert!(matches!(
			consumer.try_recv(),
			Ok(PyroWaveConsumerMessage::ResetCounters(activation)) if activation.generation == next
		));
		assert!(
			control.request(next, 20_000_000).is_ok(),
			"the client that came back is heard"
		);
		assert!(
			control.request(generation, 20_000_000).is_err(),
			"the one before it is not"
		);
		assert_eq!(control.applied(), None);
	}

	/// A rate is applied by the completion of the first frame encoded with it,
	/// never by one of an older rate.
	#[test]
	fn a_staged_rate_is_applied_by_its_own_first_frame() {
		let generation = crate::session::ids::AuthorizationGeneration::new(1);
		let (control, receiver) = rate::channel(generation);
		let mut staged = StagedRate::default();
		assert_eq!(staged.assign(), None, "nothing is pending");

		let _first = control.request(generation, 10_000_000).unwrap();
		let mut request = receiver.take().unwrap();
		request.stage(10_000_000);
		staged.stage(request);
		let first = staged.assign();
		assert!(first.is_some());
		assert_eq!(staged.assign(), None, "only one frame reports it");

		let _second = control.request(generation, 20_000_000).unwrap();
		let mut request = receiver.take().unwrap();
		request.stage(20_000_000);
		staged.stage(request);
		staged.completed(first, 7);
		assert!(
			staged.pending.is_some(),
			"the older rate's frame does not apply the newer one"
		);
		let second = staged.assign();
		staged.completed(None, 8);
		assert!(staged.pending.is_some(), "a replay applies nothing");
		staged.completed(second, 9);
		assert!(staged.pending.is_none());
		assert_eq!(control.applied(), Some(20_000_000));
	}
}
