//! Aggregated stream statistics for the management interface.
//!
//! Both encoder backends already publish one [`FrameStats`] per completed
//! frame on a `broadcast` channel (the benchmark's source). The aggregator
//! subscribes to it while a client is streaming, so a server without a
//! streaming client has no receiver and `send` stays the no-op it always was.
//!
//! While subscribed, the aggregator never waits on the pipeline and the
//! pipeline never waits on it: a timer drains the channel four times a second
//! (no per-frame wakeups), and a receiver that falls behind loses the oldest
//! samples, which are counted. Once per second the window is summarized into a
//! [`StreamStats`] for the web interface and the support bundle's history,
//! together with one reading of the capture GPU ([`GpuProbe`]) taken on a
//! blocking thread.

use std::time::{Duration, Instant, SystemTime};

use moonshine_management::dto::{
	AutoHdrStatus, CapturePathStats, CaptureStats, CompositionReason, FecStats, GpuStats, NetworkStats, StageStats,
	StreamStats,
};
use tokio::sync::broadcast::{self, error::TryRecvError};
use tokio::sync::watch;

use super::findings::{self, StreamTarget};
use crate::gpu_sensors::{self, GpuSampler, ProcessGroup};
use crate::session::capture::frame::CapturePath;
use crate::session::compositor::DirectReject;
use crate::session::stream::counters::{StreamCounters, StreamTotals};
use crate::session::stream::video::FrameStats;

/// How often buffered samples are read. The channel holds 256 frames, enough
/// for 1000 FPS at this period.
pub(crate) const DRAIN_PERIOD: Duration = Duration::from_millis(250);
/// Length of one published summary.
pub(crate) const WINDOW: Duration = Duration::from_secs(1);
/// Sample the capture GPU every N windows when no UI or D-Bus subscriber is
/// watching live telemetry; the windows in between repeat the last reading.
/// Observed streams sample every window (1 s).
pub(crate) const IDLE_GPU_SAMPLE_STRIDE: u32 = 5;
/// A frame time differing from the previous one by more than this is uneven.
const UNEVEN_STEP_US: f64 = 2_000.0;

struct Stage {
	id: &'static str,
	label: &'static str,
	read: fn(&FrameStats) -> Duration,
}

/// Pipeline stages in processing order. A stage that is zero for every frame
/// of a window is not performed by the active encoder and is not reported.
const STAGES: &[Stage] = &[
	Stage {
		id: "capture_queue",
		label: "Capture queue",
		read: |stats| stats.channel_wait,
	},
	Stage {
		id: "import",
		label: "DMA-BUF import",
		read: |stats| stats.import,
	},
	Stage {
		id: "convert",
		label: "Color conversion",
		read: |stats| stats.convert,
	},
	Stage {
		id: "submit",
		label: "Encoder submit",
		read: |stats| stats.submit,
	},
	Stage {
		id: "encode",
		label: "Encode",
		read: |stats| stats.encode_wait,
	},
	Stage {
		id: "output_queue",
		label: "Encoder output queue",
		read: |stats| stats.consumer_queue,
	},
	Stage {
		id: "packetize",
		label: "Packetization",
		read: |stats| stats.packetize,
	},
	Stage {
		id: "send_queue",
		label: "Send queue",
		read: |stats| stats.enqueue,
	},
	Stage {
		id: "send",
		label: "Socket send",
		read: |stats| stats.send,
	},
	Stage {
		id: "total",
		label: "Total pipeline",
		read: |stats| stats.total,
	},
];

/// Accumulates one window of frame samples. Buffers are reused across
/// windows, so steady-state aggregation does not allocate.
pub(crate) struct StatsWindow {
	auto_hdr: Option<AutoHdrStatus>,
	started: Instant,
	frames: u64,
	key_frames: u64,
	encoded_bytes: u64,
	wire_bytes: u64,
	packets: u64,
	failed_packets: u64,
	discarded_packets: u64,
	stale_frames_dropped: u64,
	samples_dropped: u64,
	stage_micros: Vec<Vec<f64>>,
	vrr_frames: u64,
	captured_frames: u64,
	intervals: Vec<f64>,
	content_ages: Vec<f64>,
	uneven_steps: u64,
	interval_steps: u64,
	/// Frame time of the previous new frame; carried across windows.
	last_interval: Option<f64>,
	/// Frames per [`CapturePath`]: direct, direct with late layers, composited.
	path_frames: [u64; 3],
	/// Composited frames per [`DirectReject`].
	composition_reasons: [u64; DirectReject::COUNT],
	/// Sum, lowest and highest of the frames' parity percentages, and the
	/// highest one requested.
	fec_percent_sum: u64,
	fec_percent_min: u8,
	fec_percent_max: u8,
	fec_requested_max: u8,
	data_shards: u64,
	parity_shards: u64,
}

impl StatsWindow {
	pub(crate) fn new(now: Instant) -> Self {
		Self {
			auto_hdr: None,
			started: now,
			frames: 0,
			key_frames: 0,
			encoded_bytes: 0,
			wire_bytes: 0,
			packets: 0,
			failed_packets: 0,
			discarded_packets: 0,
			stale_frames_dropped: 0,
			samples_dropped: 0,
			stage_micros: STAGES.iter().map(|_| Vec::with_capacity(256)).collect(),
			vrr_frames: 0,
			captured_frames: 0,
			intervals: Vec::with_capacity(256),
			content_ages: Vec::with_capacity(256),
			uneven_steps: 0,
			interval_steps: 0,
			last_interval: None,
			path_frames: [0; 3],
			composition_reasons: [0; DirectReject::COUNT],
			fec_percent_sum: 0,
			fec_percent_min: u8::MAX,
			fec_percent_max: 0,
			fec_requested_max: 0,
			data_shards: 0,
			parity_shards: 0,
		}
	}

	pub(crate) fn record(&mut self, stats: &FrameStats) {
		// Replays and discarded frames do not change the last transmitted content.
		if stats.content_time.is_some()
			&& stats.wire_bytes > 0
			&& stats.failed_packet_count == 0
			&& stats.discarded_packet_count == 0
		{
			self.auto_hdr = stats.auto_hdr;
		}
		self.frames += 1;
		self.key_frames += u64::from(stats.is_key_frame);
		self.encoded_bytes += stats.encoded_bytes as u64;
		self.wire_bytes += stats.wire_bytes as u64;
		self.packets += stats.packet_count as u64;
		self.failed_packets += stats.failed_packet_count as u64;
		self.discarded_packets += stats.discarded_packet_count as u64;
		self.stale_frames_dropped += u64::from(stats.stale_frames_dropped);
		self.fec_percent_sum += u64::from(stats.fec_percentage);
		self.fec_percent_min = self.fec_percent_min.min(stats.fec_percentage);
		self.fec_percent_max = self.fec_percent_max.max(stats.fec_percentage);
		self.fec_requested_max = self.fec_requested_max.max(stats.requested_fec_percentage);
		self.data_shards += stats.data_shards as u64;
		self.parity_shards += stats.parity_shards as u64;
		for (stage, samples) in STAGES.iter().zip(&mut self.stage_micros) {
			samples.push((stage.read)(stats).as_secs_f64() * 1e6);
		}
		self.captured_frames += 1;
		self.vrr_frames += u64::from(stats.vrr_capture);
		let origin = stats.capture_origin;
		self.path_frames[match origin.path {
			CapturePath::Direct => 0,
			CapturePath::DirectLate => 1,
			CapturePath::Composited => 2,
		}] += 1;
		if let Some(reason) = origin.composition_reason {
			self.composition_reasons[reason as usize] += 1;
		}
		self.content_ages.push(stats.content_age.as_secs_f64() * 1e6);
		// Replays and the first frame of an epoch have no frame time.
		if !stats.source_interval.is_zero() {
			let interval = stats.source_interval.as_secs_f64() * 1e6;
			if let Some(previous) = self.last_interval {
				self.interval_steps += 1;
				self.uneven_steps += u64::from((interval - previous).abs() > UNEVEN_STEP_US);
			}
			self.last_interval = Some(interval);
			self.intervals.push(interval);
		}
	}

	/// Summarize the window's frame pacing and clear its samples.
	fn finish_capture(&mut self) -> Option<CaptureStats> {
		if self.captured_frames == 0 {
			return None;
		}
		let pacing = match self.vrr_frames {
			0 => "fixed",
			vrr if vrr == self.captured_frames => "vrr",
			_ => "mixed",
		};
		let percentile = |samples: &[f64], p: f64| {
			if samples.is_empty() {
				0.0
			} else {
				samples[((samples.len() - 1) as f64 * p).round() as usize]
			}
		};
		let total: f64 = self.intervals.iter().sum();
		let mean = if self.intervals.is_empty() {
			0.0
		} else {
			total / self.intervals.len() as f64
		};
		let variance = if self.intervals.is_empty() {
			0.0
		} else {
			self.intervals
				.iter()
				.map(|interval| (interval - mean).powi(2))
				.sum::<f64>()
				/ self.intervals.len() as f64
		};
		self.intervals.sort_unstable_by(f64::total_cmp);
		self.content_ages.sort_unstable_by(f64::total_cmp);
		let stats = CaptureStats {
			pacing: pacing.into(),
			source_fps: if total > 0.0 {
				self.intervals.len() as f64 * 1e6 / total
			} else {
				0.0
			},
			interval_p50_us: percentile(&self.intervals, 0.5),
			interval_p95_us: percentile(&self.intervals, 0.95),
			interval_p99_us: percentile(&self.intervals, 0.99),
			interval_max_us: self.intervals.last().copied().unwrap_or(0.0),
			interval_stddev_us: variance.sqrt(),
			uneven_percent: if self.interval_steps == 0 {
				0.0
			} else {
				self.uneven_steps as f64 * 100.0 / self.interval_steps as f64
			},
			content_age_p50_us: percentile(&self.content_ages, 0.5),
			content_age_p95_us: percentile(&self.content_ages, 0.95),
			path: Some(self.path_stats()),
		};
		self.intervals.clear();
		self.content_ages.clear();
		Some(stats)
	}

	fn path_stats(&self) -> CapturePathStats {
		let [direct, late, composited] = self.path_frames;
		let current = match (direct, late, composited) {
			(_, 0, 0) => "direct",
			(0, _, 0) => "direct_late",
			(0, 0, _) => "composited",
			_ => "mixed",
		};
		let mut composition_reasons: Vec<CompositionReason> = DirectReject::ALL
			.iter()
			.filter(|reason| self.composition_reasons[**reason as usize] != 0)
			.map(|reason| CompositionReason {
				id: reason.id().into(),
				label: reason.label().into(),
				hint: reason.hint().map(Into::into),
				frames: self.composition_reasons[*reason as usize],
			})
			.collect();
		composition_reasons.sort_by_key(|reason| std::cmp::Reverse(reason.frames));
		CapturePathStats {
			current: current.into(),
			direct_frames: direct,
			direct_late_frames: late,
			composited_frames: composited,
			composition_reasons,
		}
	}

	/// Samples overwritten before they were read. They are still frames the
	/// pipeline produced, so they count towards the frame rate.
	pub(crate) fn lagged(&mut self, samples: u64) {
		self.samples_dropped += samples;
		self.frames += samples;
	}

	pub(crate) fn elapsed(&self, now: Instant) -> Duration {
		now.saturating_duration_since(self.started)
	}

	/// The window's parity and the client's loss reports (`client`, the
	/// counts of the window); `None` without sampled frames.
	fn finish_fec(&self, client: &StreamTotals) -> Option<FecStats> {
		let sampled = self.frames - self.samples_dropped;
		(sampled > 0).then_some(FecStats {
			percent_avg: self.fec_percent_sum as f64 / sampled as f64,
			percent_min: self.fec_percent_min,
			percent_max: self.fec_percent_max,
			requested_percent_max: self.fec_requested_max,
			data_shards: self.data_shards,
			parity_shards: self.parity_shards,
			client_reports: client.fec_reports,
			client_missing_packets: client.fec_missing_data_packets,
			client_recovered_blocks: client.fec_recovered_blocks,
			client_unrecoverable_blocks: client.fec_unrecoverable_blocks,
			client_worst_block_loss_percent: client.fec_worst_block_loss_permille as f64 / 10.0,
			client_block_data_packets: client.fec_block_data_packets,
		})
	}

	/// Summarize the window and start the next one. `counters` holds the
	/// window's counts of stream events (see [`StreamCounters`]).
	pub(crate) fn finish(
		&mut self,
		now: Instant,
		epoch: u64,
		target: &StreamTarget,
		gpu: Option<GpuStats>,
		counters: StreamTotals,
	) -> StreamStats {
		let window = self.elapsed(now).max(Duration::from_millis(1));
		let seconds = window.as_secs_f64();
		let sampled = self.frames - self.samples_dropped;
		// Byte counts come from read samples only; scale them to the window's
		// frame count so dropped samples do not understate the bitrate.
		let scale = if sampled == 0 {
			0.0
		} else {
			self.frames as f64 / sampled as f64
		};
		let stages = STAGES
			.iter()
			.zip(&mut self.stage_micros)
			.filter_map(|(stage, samples)| {
				if samples.iter().all(|sample| *sample == 0.0) {
					samples.clear();
					return None;
				}
				samples.sort_unstable_by(f64::total_cmp);
				let percentile = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
				let stats = StageStats {
					id: stage.id.into(),
					label: stage.label.into(),
					avg_us: samples.iter().sum::<f64>() / samples.len() as f64,
					p50_us: percentile(0.5),
					p95_us: percentile(0.95),
					max_us: samples[samples.len() - 1],
				};
				samples.clear();
				Some(stats)
			})
			.collect();
		let capture = self.finish_capture();
		let fec = self.finish_fec(&counters);
		let network = network(&counters);
		let mut stats = StreamStats {
			epoch,
			auto_hdr: self.auto_hdr,
			at_ms: unix_millis(SystemTime::now()),
			window_ms: window.as_millis() as u64,
			frames: self.frames,
			fps: self.frames as f64 / seconds,
			key_frames: self.key_frames,
			encoded_bitrate_bps: self.encoded_bytes as f64 * 8.0 * scale / seconds,
			wire_bitrate_bps: self.wire_bytes as f64 * 8.0 * scale / seconds,
			transport_overhead_percent: (self.encoded_bytes > 0)
				.then_some((self.wire_bytes as f64 / self.encoded_bytes as f64 - 1.0) * 100.0),
			packets: self.packets,
			failed_packets: self.failed_packets,
			discarded_packets: self.discarded_packets,
			stale_frames_dropped: self.stale_frames_dropped,
			samples_dropped: self.samples_dropped,
			stages,
			capture,
			findings: Vec::new(),
			gpu,
			fec,
			network: Some(network),
		};
		stats.findings = findings::analyze(&stats, target);
		let buffers = std::mem::take(&mut self.stage_micros);
		let intervals = std::mem::take(&mut self.intervals);
		let content_ages = std::mem::take(&mut self.content_ages);
		let last_interval = self.last_interval;
		*self = Self {
			stage_micros: buffers,
			intervals,
			content_ages,
			last_interval,
			auto_hdr: self.auto_hdr,
			..Self::new(now)
		};
		stats
	}
}

/// The window's network counts.
fn network(counts: &StreamTotals) -> NetworkStats {
	NetworkStats {
		rtt_avg_ms: (counts.rtt_samples > 0).then_some(counts.rtt_sum_ms as f64 / counts.rtt_samples as f64),
		rtt_max_ms: (counts.rtt_samples > 0).then_some(counts.rtt_max_ms as f64),
		socket_waits: counts.socket_waits,
		socket_wait_ms: counts.socket_wait_us as f64 / 1000.0,
		host_queue_drops: counts.host_queue_drops,
		idr_requests: counts.idr_requests,
		reference_invalidations: counts.reference_invalidations,
		audio_underruns: counts.audio_underruns,
	}
}

pub(crate) fn unix_millis(time: SystemTime) -> u64 {
	time.duration_since(SystemTime::UNIX_EPOCH)
		.map(|elapsed| elapsed.as_millis() as u64)
		.unwrap_or(0)
}

/// Reads the capture GPU once per window, attributing its time to the
/// application's sandbox and to Pyroshine.
pub(crate) struct GpuProbe {
	sampler: GpuSampler,
	application_label: String,
}

impl GpuProbe {
	pub(crate) fn new(sampler: GpuSampler, application_label: String) -> Self {
		Self {
			sampler,
			application_label,
		}
	}

	/// Blocking: reads sysfs, procfs or NVML.
	fn sample(&mut self) -> GpuStats {
		let mut groups = Vec::with_capacity(2);
		// The sandbox's processes run below Pyroshine's own (in its cgroup, or a delegated one
		// below it), so they are taken out of Pyroshine's group.
		let application = crate::session::application::application_pids();
		if !application.is_empty() {
			groups.push(ProcessGroup {
				role: "application",
				label: self.application_label.clone(),
				pids: application.clone(),
			});
		}
		let mut own = gpu_sensors::own_processes();
		own.retain(|pid| application.binary_search(pid).is_err());
		groups.push(ProcessGroup {
			role: "pyroshine",
			label: "Pyroshine".into(),
			pids: own,
		});
		self.sampler.sample(&groups)
	}
}

/// Longest wait for opening the GPU or one GPU reading. Statistics never wait
/// longer: a step that misses it is abandoned for the rest of the stream, with a
/// warning naming it.
pub(crate) const GPU_DEADLINE: Duration = Duration::from_secs(3);

/// One GPU reading on a blocking thread. The probe is dropped (GPU readings
/// stop for this stream) if the reading panics or misses [`GPU_DEADLINE`];
/// a reading still running then finishes in the background.
async fn sample_gpu(probe: &mut Option<GpuProbe>) -> Option<GpuStats> {
	let mut taken = probe.take()?;
	let reading = tokio::task::spawn_blocking(move || {
		let stats = taken.sample();
		(taken, stats)
	});
	match tokio::time::timeout(GPU_DEADLINE, reading).await {
		Ok(Ok((returned, stats))) => {
			*probe = Some(returned);
			Some(stats)
		},
		Ok(Err(error)) => {
			tracing::warn!("Reading the GPU failed ({error}); GPU readings stop for this stream");
			None
		},
		Err(_) => {
			tracing::warn!(
				"Reading the GPU did not finish within {} s; GPU readings stop for this stream",
				GPU_DEADLINE.as_secs()
			);
			None
		},
	}
}

/// One epoch of a stream whose statistics are collected.
pub(crate) struct ObservedStream {
	pub receiver: broadcast::Receiver<FrameStats>,
	pub counters: std::sync::Arc<StreamCounters>,
	pub epoch: u64,
	pub target: StreamTarget,
}

/// Aggregate `stream` until `active` turns false, publishing summaries to
/// `latest` and `publish`. Returns when aggregation is no longer wanted or
/// the channel closed.
pub(crate) async fn aggregate(
	stream: ObservedStream,
	mut gpu: Option<GpuProbe>,
	mut active: watch::Receiver<bool>,
	latest: &watch::Sender<Option<StreamStats>>,
	observed: impl Fn() -> bool,
	mut publish: impl FnMut(&StreamStats),
) {
	let ObservedStream {
		mut receiver,
		counters,
		epoch,
		target,
	} = stream;
	let mut window = StatsWindow::new(Instant::now());
	let mut previous = counters.take();
	let mut drain = tokio::time::interval(DRAIN_PERIOD);
	drain.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	let mut idle_windows = 0u32;
	let mut last_gpu = None;
	loop {
		tokio::select! {
			_ = drain.tick() => {},
			changed = active.wait_for(|active| !*active) => {
				let _ = changed;
				break;
			},
		}
		loop {
			match receiver.try_recv() {
				Ok(stats) => window.record(&stats),
				Err(TryRecvError::Lagged(samples)) => window.lagged(samples),
				Err(TryRecvError::Empty) => break,
				Err(TryRecvError::Closed) => {
					latest.send_replace(None);
					return;
				},
			}
		}
		// The window ends at this tick; frames drained while the GPU is read
		// belong to the next one. Ticks land a little early or late, so a
		// window ends at the tick nearest one second, not the first after it
		// (which would make most windows 1.25 s).
		let now = Instant::now();
		if window.elapsed(now) + DRAIN_PERIOD / 2 >= WINDOW {
			let sample_now = if observed() {
				idle_windows = 0;
				true
			} else {
				let due = idle_windows == 0;
				idle_windows = (idle_windows + 1) % IDLE_GPU_SAMPLE_STRIDE;
				due
			};
			// Between idle samples the last reading stands in, so published
			// stats (web interface, diagnostics, history) keep their GPU fields.
			let gpu = if sample_now {
				last_gpu = sample_gpu(&mut gpu).await;
				last_gpu.clone()
			} else {
				last_gpu.clone()
			};
			let reading = counters.take();
			let stats = window.finish(now, epoch, &target, gpu, reading.since(&previous));
			previous = reading;
			publish(&stats);
			latest.send_replace(Some(stats));
		}
	}
	latest.send_replace(None);
}

#[cfg(test)]
mod tests {
	use super::*;

	const TARGET: StreamTarget = StreamTarget {
		fps: 60,
		bitrate_bps: 20_000_000,
	};

	fn frame(encoded: usize, wire: usize, encode_us: u64, key: bool) -> FrameStats {
		FrameStats {
			auto_hdr: None,
			frame_number: 1,
			content_time: None,
			channel_wait: Duration::from_micros(10),
			import: Duration::from_micros(100),
			convert: Duration::ZERO,
			slot_wait: Duration::ZERO,
			outstanding: 1,
			submit: Duration::from_micros(20),
			consumer_queue: Duration::ZERO,
			encode_wait: Duration::from_micros(encode_us),
			packetize: Duration::from_micros(50),
			enqueue: Duration::from_micros(5),
			send: Duration::from_micros(200),
			total: Duration::from_micros(encode_us + 400),
			encoded_bytes: encoded,
			wire_bytes: wire,
			packet_count: 10,
			attempted_packet_count: 10,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_percentage: 0,
			requested_fec_percentage: 0,
			stale_frames_dropped: 1,
			is_key_frame: key,
			source_interval: Duration::from_micros(8_333),
			content_age: Duration::from_micros(40),
			vrr_capture: false,
			capture_origin: Default::default(),
		}
	}

	#[test]
	fn auto_hdr_follows_transmitted_content_across_windows() {
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		let mut stats = frame(1_000, 1_100, 500, false);
		stats.content_time = Some(start);
		stats.auto_hdr = Some(AutoHdrStatus::VulkanItm);
		window.record(&stats);
		let mut finish = |second| {
			window.finish(
				start + Duration::from_secs(second),
				1,
				&TARGET,
				None,
				StreamTotals::default(),
			)
		};
		assert_eq!(finish(1).auto_hdr, Some(AutoHdrStatus::VulkanItm));
		assert_eq!(finish(2).auto_hdr, Some(AutoHdrStatus::VulkanItm));

		stats.content_time = None;
		stats.auto_hdr = None;
		window.record(&stats);
		stats.content_time = Some(start + Duration::from_secs(2));
		stats.wire_bytes = 0;
		window.record(&stats);
		assert_eq!(
			window
				.finish(
					start + Duration::from_secs(3),
					1,
					&TARGET,
					None,
					StreamTotals::default()
				)
				.auto_hdr,
			Some(AutoHdrStatus::VulkanItm)
		);
		stats.wire_bytes = 1_100;
		for (second, status) in [
			(4, Some(AutoHdrStatus::Inactive)),
			(5, Some(AutoHdrStatus::TrueHdr)),
			(6, None),
		] {
			stats.auto_hdr = status;
			window.record(&stats);
			assert_eq!(
				window
					.finish(
						start + Duration::from_secs(second),
						1,
						&TARGET,
						None,
						StreamTotals::default()
					)
					.auto_hdr,
				status
			);
		}
	}

	#[test]
	fn summarizes_frame_pacing() {
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		// A VRR capture of a game alternating 7 and 13 ms frames.
		for index in 0..100u64 {
			let mut stats = frame(10_000, 12_000, 1_000, false);
			stats.vrr_capture = true;
			stats.source_interval = Duration::from_millis(if index % 2 == 0 { 7 } else { 13 });
			stats.content_age = Duration::from_micros(10 + index);
			window.record(&stats);
		}
		// A replay repeats old content: no frame time.
		let mut replay = frame(10_000, 12_000, 1_000, false);
		replay.vrr_capture = true;
		replay.source_interval = Duration::ZERO;
		replay.content_age = Duration::ZERO;
		window.record(&replay);
		let capture = window
			.finish(
				start + Duration::from_secs(1),
				1,
				&TARGET,
				None,
				StreamTotals::default(),
			)
			.capture
			.unwrap();
		assert_eq!(capture.pacing, "vrr");
		assert!((capture.source_fps - 100.0).abs() < 1e-6, "{}", capture.source_fps);
		assert!((capture.interval_stddev_us - 3_000.0).abs() < 1e-6);
		assert_eq!(capture.interval_max_us, 13_000.0);
		assert!((capture.uneven_percent - 100.0).abs() < 1e-9, "every step is 6 ms");
		assert!(capture.content_age_p95_us < 120.0);

		// Steady frames in the next window, half captured on the fixed clock.
		for index in 0..10u64 {
			let mut stats = frame(10_000, 12_000, 1_000, false);
			stats.vrr_capture = index < 5;
			stats.source_interval = Duration::from_millis(13);
			window.record(&stats);
		}
		let capture = window
			.finish(
				start + Duration::from_secs(2),
				1,
				&TARGET,
				None,
				StreamTotals::default(),
			)
			.capture
			.unwrap();
		assert_eq!(capture.pacing, "mixed");
		// Only the step from the previous window's last 13 ms frame is compared.
		assert_eq!(capture.uneven_percent, 0.0);
		assert_eq!(capture.interval_p50_us, 13_000.0);

		assert!(
			window
				.finish(
					start + Duration::from_secs(3),
					1,
					&TARGET,
					None,
					StreamTotals::default()
				)
				.capture
				.is_none()
		);
	}

	#[test]
	fn summarizes_rates_percentiles_and_skips_unused_stages() {
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		for index in 0..100u64 {
			window.record(&frame(10_000, 12_000, 1_000 + index * 10, index == 0));
		}
		let stats = window.finish(
			start + Duration::from_secs(1),
			7,
			&TARGET,
			None,
			StreamTotals::default(),
		);
		assert_eq!(stats.epoch, 7);
		assert_eq!(stats.frames, 100);
		assert!((stats.fps - 100.0).abs() < 1e-9);
		assert_eq!(stats.key_frames, 1);
		assert!((stats.encoded_bitrate_bps - 8_000_000.0).abs() < 1e-3);
		assert!((stats.wire_bitrate_bps - 9_600_000.0).abs() < 1e-3);
		assert!((stats.transport_overhead_percent.unwrap() - 20.0).abs() < 1e-9);
		assert_eq!(stats.packets, 1000);
		assert_eq!(stats.stale_frames_dropped, 100);

		let ids: Vec<_> = stats.stages.iter().map(|stage| stage.id.as_str()).collect();
		assert!(!ids.contains(&"convert"), "zero stages are not performed: {ids:?}");
		assert!(!ids.contains(&"output_queue"));
		let encode = stats.stages.iter().find(|stage| stage.id == "encode").unwrap();
		assert!((encode.avg_us - 1_495.0).abs() < 1e-6);
		assert!((encode.p50_us - 1_500.0).abs() < 11.0);
		assert!((encode.p95_us - 1_940.0).abs() < 11.0);
		assert!((encode.max_us - 1_990.0).abs() < 1e-6);

		// The next window starts empty and reuses its buffers.
		let next = window.finish(
			start + Duration::from_secs(2),
			7,
			&TARGET,
			None,
			StreamTotals::default(),
		);
		assert_eq!(next.frames, 0);
		assert!(next.stages.is_empty());
		assert!(next.transport_overhead_percent.is_none());
	}

	#[test]
	fn dropped_samples_count_as_frames_and_scale_bitrates() {
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		for _ in 0..50 {
			window.record(&frame(10_000, 10_000, 1_000, false));
		}
		window.lagged(50);
		let stats = window.finish(
			start + Duration::from_secs(1),
			1,
			&TARGET,
			None,
			StreamTotals::default(),
		);
		assert_eq!(stats.frames, 100);
		assert_eq!(stats.samples_dropped, 50);
		assert!((stats.encoded_bitrate_bps - 8_000_000.0).abs() < 1e-3);
	}

	/// A window reports the parity its frames carried and the client's loss
	/// reports received during it.
	#[test]
	fn fec_parity_and_client_loss_are_reported_per_window() {
		use crate::session::stream::video::transport::fec::FrameFecStatus;
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		for percent in [0u8, 10, 20] {
			let mut stats = frame(10_000, 12_000, 1_000, false);
			stats.fec_percentage = percent;
			stats.requested_fec_percentage = 25;
			stats.data_shards = 100;
			stats.parity_shards = usize::from(percent);
			window.record(&stats);
		}
		let counters = StreamCounters::default();
		let before = counters.take();
		let block = |received_data: u16, received_parity: u16| FrameFecStatus {
			total_data_packets: 100,
			received_data_packets: received_data,
			received_parity_packets: received_parity,
			..Default::default()
		};
		counters.record_fec_status(&block(97, 5)); // recovered
		counters.record_fec_status(&block(90, 2)); // lost for good
		counters.record_fec_status(&block(100, 0)); // nothing missing
		counters.record_rtt(4);
		counters.record_socket_waits(2, Duration::from_micros(700));
		let client = counters.take().since(&before);
		let stats = window.finish(start + Duration::from_secs(1), 1, &TARGET, None, client);
		let fec = stats.fec.unwrap();
		let network = stats.network.unwrap();
		assert_eq!((network.rtt_avg_ms, network.rtt_max_ms), (Some(4.0), Some(4.0)));
		assert_eq!((network.socket_waits, network.socket_wait_ms), (2, 0.7));
		assert_eq!(
			(fec.percent_min, fec.percent_max, fec.requested_percent_max),
			(0, 20, 25)
		);
		assert!((fec.percent_avg - 10.0).abs() < 1e-9);
		assert_eq!((fec.data_shards, fec.parity_shards), (300, 30));
		assert_eq!(
			(
				fec.client_missing_packets,
				fec.client_recovered_blocks,
				fec.client_unrecoverable_blocks
			),
			(13, 1, 1)
		);
		assert_eq!(fec.client_worst_block_loss_percent, 10.0);
		assert_eq!(fec.client_block_data_packets, 300);
		// The next window starts over, and one without frames reports no FEC.
		let empty = window.finish(
			start + Duration::from_secs(2),
			1,
			&TARGET,
			None,
			StreamTotals::default(),
		);
		assert!(empty.fec.is_none());
	}

	/// Windows last one second, not one drain period more. Real time: the
	/// windows measure `std::time::Instant`, which paused Tokio time does not move.
	#[tokio::test]
	async fn windows_end_at_the_tick_nearest_one_second() {
		let (sender, receiver) = broadcast::channel(256);
		let (_active_tx, active) = watch::channel(true);
		let (latest, mut latest_rx) = watch::channel(None);
		tokio::spawn(async move {
			aggregate(
				ObservedStream {
					receiver,
					counters: Default::default(),
					epoch: 1,
					target: TARGET,
				},
				None,
				active,
				&latest,
				|| true,
				|_| {},
			)
			.await;
		});
		for _ in 0..3 {
			let _ = sender.send(frame(1_000, 1_100, 500, false));
			latest_rx.changed().await.unwrap();
			let window = latest_rx.borrow().as_ref().unwrap().window_ms;
			assert!((950..=1100).contains(&window), "{window} ms");
		}
	}

	/// A consumer that never reads cannot slow the producer: `send` never
	/// blocks, the oldest samples are overwritten, and the aggregator counts
	/// them when it catches up.
	#[tokio::test]
	async fn a_stalled_consumer_never_blocks_the_pipeline() {
		let (sender, receiver) = broadcast::channel(256);
		let started = std::time::Instant::now();
		for _ in 0..10_000 {
			let _ = sender.send(frame(1_000, 1_100, 500, false));
		}
		assert!(
			started.elapsed() < Duration::from_secs(1),
			"sending never waits for the consumer"
		);

		let (active_tx, active) = watch::channel(true);
		let (latest, mut latest_rx) = watch::channel(None);
		let task = tokio::spawn(async move {
			aggregate(
				ObservedStream {
					receiver,
					counters: Default::default(),
					epoch: 3,
					target: TARGET,
				},
				None,
				active,
				&latest,
				|| true,
				|_| {},
			)
			.await;
		});
		tokio::time::timeout(Duration::from_secs(5), latest_rx.wait_for(Option::is_some))
			.await
			.unwrap()
			.unwrap();
		let stats = latest_rx.borrow().clone().unwrap();
		assert_eq!(stats.frames, 10_000);
		assert_eq!(stats.samples_dropped, 10_000 - 256);
		active_tx.send_replace(false);
		tokio::time::timeout(Duration::from_secs(5), task)
			.await
			.unwrap()
			.unwrap();
		assert!(latest_rx.borrow().is_none(), "stopping clears the last summary");
	}

	/// Each frame's capture path is counted, and composition reasons are
	/// listed most frequent first with their operator text.
	#[test]
	fn capture_paths_and_composition_reasons_are_counted() {
		use crate::session::capture::frame::CaptureOrigin;
		let start = Instant::now();
		let mut window = StatsWindow::new(start);
		let origin = |path, reason| CaptureOrigin {
			path,
			composition_reason: reason,
			latch_to_capture: None,
		};
		let frames = [
			origin(CapturePath::Direct, None),
			origin(CapturePath::DirectLate, None),
			origin(CapturePath::Composited, Some(DirectReject::Overlay)),
			origin(CapturePath::Composited, Some(DirectReject::Scaling)),
			origin(CapturePath::Composited, Some(DirectReject::Scaling)),
		];
		for capture_origin in frames {
			let mut stats = frame(100, 120, 1000, false);
			stats.capture_origin = capture_origin;
			window.record(&stats);
		}
		let path = window
			.finish(
				start + Duration::from_secs(1),
				1,
				&TARGET,
				None,
				StreamTotals::default(),
			)
			.capture
			.unwrap()
			.path
			.unwrap();
		assert_eq!(path.current, "mixed");
		assert_eq!(
			(path.direct_frames, path.direct_late_frames, path.composited_frames),
			(1, 1, 3)
		);
		let reasons: Vec<_> = path
			.composition_reasons
			.iter()
			.map(|reason| (reason.id.as_str(), reason.frames))
			.collect();
		assert_eq!(reasons, [("scaling", 2), ("steam_overlay", 1)]);
		assert!(path.composition_reasons[0].hint.is_some());

		// The next window starts empty and reports a single path by name.
		let mut stats = frame(100, 120, 1000, false);
		stats.capture_origin = origin(CapturePath::Direct, None);
		window.record(&stats);
		let path = window
			.finish(
				start + Duration::from_secs(2),
				1,
				&TARGET,
				None,
				StreamTotals::default(),
			)
			.capture
			.unwrap()
			.path
			.unwrap();
		assert_eq!((path.current.as_str(), path.direct_frames), ("direct", 1));
		assert!(path.composition_reasons.is_empty());
	}
}
