//! Frame statistics of a run: latency and size distributions, and their summary.

use std::time::Instant;

use moonshine_core::session::stream::video::FrameStats;

pub(super) fn percentiles(samples: &[u64]) -> (u64, u64, u64) {
	if samples.is_empty() {
		return (0, 0, 0);
	}

	fn percentile(sorted: &[u64], p: f64) -> u64 {
		let idx = ((sorted.len() as f64 * p).ceil() as usize)
			.saturating_sub(1)
			.min(sorted.len() - 1);
		sorted[idx]
	}

	let mut sorted = samples.to_vec();
	sorted.sort_unstable();
	(
		percentile(&sorted, 0.50),
		percentile(&sorted, 0.95),
		percentile(&sorted, 0.99),
	)
}

#[derive(Clone, Debug)]
pub(super) struct LatencyDistribution {
	pub avg_us: f64,
	pub min_us: u64,
	pub max_us: u64,
	pub p50_us: u64,
	pub p95_us: u64,
	pub p99_us: u64,
}

impl LatencyDistribution {
	pub fn new(total_us: u128, samples: &[u64]) -> Self {
		if samples.is_empty() {
			return Self {
				avg_us: 0.0,
				min_us: 0,
				max_us: 0,
				p50_us: 0,
				p95_us: 0,
				p99_us: 0,
			};
		}

		let (p50_us, p95_us, p99_us) = percentiles(samples);
		let count = samples.len() as f64;
		Self {
			avg_us: total_us as f64 / count,
			min_us: samples.iter().copied().min().unwrap_or(0),
			max_us: samples.iter().copied().max().unwrap_or(0),
			p50_us,
			p95_us,
			p99_us,
		}
	}

	pub fn matrix_value(&self) -> String {
		format!(
			"{:.0}/{}/{}/{}/{}",
			self.avg_us, self.p50_us, self.p95_us, self.p99_us, self.max_us
		)
	}
}

#[derive(Clone, Debug)]
pub(super) struct StatsSummary {
	pub count: u64,
	pub elapsed_s: f64,
	pub fps: f64,
	pub mbps: f64,
	pub wire_mbps: f64,
	pub encoded_size: SizeDistribution,
	pub avg_packets_per_frame: f64,
	pub stale_frames_dropped: u64,
	/// Parity as a percentage of data shards, and frames whose layout
	/// carried less parity than requested.
	pub effective_fec_percentage: f64,
	pub fec_reduced_frames: u64,
	pub total: LatencyDistribution,
	/// Content time (capture deadline or latch) to transport completion.
	pub age: LatencyDistribution,
	pub slot_wait: LatencyDistribution,
	/// Frames by outstanding count at submission (index 0 = 1 outstanding;
	/// the last bucket collects 4 or more).
	pub outstanding: [u64; 4],
	pub submit: LatencyDistribution,
	pub encode_wait: LatencyDistribution,
	pub avg_channel_wait_us: f64,
	pub avg_import_us: f64,
	pub avg_convert_us: f64,
	pub avg_consumer_queue_us: f64,
	pub avg_packetize_us: f64,
	pub avg_send_us: f64,
	pub avg_enqueue_us: f64,
	pub key_frames: u64,
	/// Content-time intervals of frames with new content (replays excluded).
	pub source_interval: LatencyDistribution,
	/// The application's newest frame latched to the capture that carries it.
	pub latch_to_capture: LatencyDistribution,
	/// Frames sent without a new application frame (repeats and replays).
	pub without_new_game_frame: u64,
	/// Frames by capture path: direct, direct with late layers, composited.
	pub capture_paths: [u64; 3],
	/// Composited frames by the first condition that ruled out direct export.
	pub composition_reasons: std::collections::BTreeMap<&'static str, u64>,
	pub vrr_frames: u64,
	pub attempted_packets: u64,
	pub submitted_packets: u64,
	pub failed_packets: u64,
	pub discarded_packets: u64,
}

#[derive(Clone, Debug)]
pub(super) struct SizeDistribution {
	pub avg_bytes: f64,
	pub p50_bytes: u64,
	pub p95_bytes: u64,
	pub p99_bytes: u64,
	pub max_bytes: u64,
}

impl SizeDistribution {
	pub fn new(total: u64, samples: &[u64]) -> Self {
		if samples.is_empty() {
			return Self {
				avg_bytes: 0.0,
				p50_bytes: 0,
				p95_bytes: 0,
				p99_bytes: 0,
				max_bytes: 0,
			};
		}
		let (p50_bytes, p95_bytes, p99_bytes) = percentiles(samples);
		Self {
			avg_bytes: total as f64 / samples.len() as f64,
			p50_bytes,
			p95_bytes,
			p99_bytes,
			max_bytes: samples.iter().copied().max().unwrap_or(0),
		}
	}
}

impl StatsSummary {
	pub fn avg_accounted_us(&self) -> f64 {
		self.avg_channel_wait_us
			+ self.avg_import_us
			+ self.avg_convert_us
			+ self.submit.avg_us
			+ self.encode_wait.avg_us
			+ self.avg_packetize_us
			+ self.avg_send_us
			+ self.avg_enqueue_us
	}

	pub fn avg_delta_us(&self) -> f64 {
		self.total.avg_us - self.avg_accounted_us()
	}
}

pub(super) struct StatsAccumulator {
	pub count: u64,
	pub total_us: u128,
	pub channel_wait_us: u128,
	pub import_us: u128,
	pub convert_us: u128,
	pub submit_us: u128,
	pub consumer_queue_us: u128,
	pub encode_wait_us: u128,
	pub packetize_us: u128,
	pub send_us: u128,
	pub enqueue_us: u128,
	pub total_samples_us: Vec<u64>,
	pub age_us: u128,
	pub age_samples_us: Vec<u64>,
	pub slot_wait_us: u128,
	pub slot_wait_samples_us: Vec<u64>,
	pub outstanding: [u64; 4],
	pub submit_samples_us: Vec<u64>,
	pub encode_wait_samples_us: Vec<u64>,
	pub key_frames: u64,
	pub encoded_bytes: u64,
	pub wire_bytes: u64,
	pub packet_count: u64,
	pub encoded_size_samples: Vec<u64>,
	pub stale_frames_dropped: u64,
	pub data_shards: u64,
	pub parity_shards: u64,
	pub fec_reduced_frames: u64,
	pub source_interval_us: u128,
	pub source_interval_samples_us: Vec<u64>,
	pub latch_to_capture_us: u128,
	pub latch_to_capture_samples_us: Vec<u64>,
	pub capture_paths: [u64; 3],
	pub composition_reasons: std::collections::BTreeMap<&'static str, u64>,
	pub vrr_frames: u64,
	pub attempted_packets: u64,
	pub failed_packets: u64,
	pub discarded_packets: u64,
	pub start: Instant,
	pub last_print: Instant,
}

impl StatsAccumulator {
	pub fn new() -> Self {
		let now = Instant::now();
		Self {
			count: 0,
			total_us: 0,
			channel_wait_us: 0,
			import_us: 0,
			convert_us: 0,
			submit_us: 0,
			consumer_queue_us: 0,
			encode_wait_us: 0,
			packetize_us: 0,
			send_us: 0,
			enqueue_us: 0,
			total_samples_us: Vec::new(),
			age_us: 0,
			age_samples_us: Vec::new(),
			slot_wait_us: 0,
			slot_wait_samples_us: Vec::new(),
			outstanding: [0; 4],
			submit_samples_us: Vec::new(),
			encode_wait_samples_us: Vec::new(),
			key_frames: 0,
			encoded_bytes: 0,
			wire_bytes: 0,
			packet_count: 0,
			encoded_size_samples: Vec::new(),
			stale_frames_dropped: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_reduced_frames: 0,
			source_interval_us: 0,
			source_interval_samples_us: Vec::new(),
			latch_to_capture_us: 0,
			latch_to_capture_samples_us: Vec::new(),
			capture_paths: [0; 3],
			composition_reasons: std::collections::BTreeMap::new(),
			vrr_frames: 0,
			attempted_packets: 0,
			failed_packets: 0,
			discarded_packets: 0,
			start: now,
			last_print: now,
		}
	}

	pub fn add(&mut self, stats: &FrameStats) {
		if self.count == 0 {
			let now = Instant::now();
			self.start = now;
			self.last_print = now;
		}
		self.count += 1;
		let total = stats.total.as_micros() as u64;
		let submit = stats.submit.as_micros() as u64;
		let encode_wait = stats.encode_wait.as_micros() as u64;
		self.total_us += total as u128;
		self.channel_wait_us += stats.channel_wait.as_micros();
		self.import_us += stats.import.as_micros();
		self.convert_us += stats.convert.as_micros();
		self.submit_us += submit as u128;
		self.consumer_queue_us += stats.consumer_queue.as_micros();
		self.encode_wait_us += encode_wait as u128;
		self.packetize_us += stats.packetize.as_micros();
		self.send_us += stats.send.as_micros();
		self.enqueue_us += stats.enqueue.as_micros();
		self.total_samples_us.push(total);
		let age = (stats.total + stats.content_age).as_micros() as u64;
		self.age_us += age as u128;
		self.age_samples_us.push(age);
		let slot_wait = stats.slot_wait.as_micros() as u64;
		self.slot_wait_us += slot_wait as u128;
		self.slot_wait_samples_us.push(slot_wait);
		self.outstanding[(stats.outstanding as usize).clamp(1, 4) - 1] += 1;
		self.submit_samples_us.push(submit);
		self.encode_wait_samples_us.push(encode_wait);
		if stats.is_key_frame {
			self.key_frames += 1;
		}
		self.encoded_bytes += stats.encoded_bytes as u64;
		self.wire_bytes += stats.wire_bytes as u64;
		self.packet_count += stats.packet_count as u64;
		self.encoded_size_samples.push(stats.encoded_bytes as u64);
		self.stale_frames_dropped += u64::from(stats.stale_frames_dropped);
		self.data_shards += stats.data_shards as u64;
		self.parity_shards += stats.parity_shards as u64;
		self.fec_reduced_frames += u64::from(stats.fec_percentage < stats.requested_fec_percentage);
		if !stats.source_interval.is_zero() {
			let interval = stats.source_interval.as_micros() as u64;
			self.source_interval_us += interval as u128;
			self.source_interval_samples_us.push(interval);
		}
		if let Some(age) = stats.latch_to_capture() {
			let age = age.as_micros() as u64;
			self.latch_to_capture_us += age as u128;
			self.latch_to_capture_samples_us.push(age);
		}
		self.capture_paths[match stats.capture_path() {
			"direct" => 0,
			"direct_late" => 1,
			_ => 2,
		}] += 1;
		if let Some(reason) = stats.composition_reason() {
			*self.composition_reasons.entry(reason).or_insert(0) += 1;
		}
		self.vrr_frames += u64::from(stats.vrr_capture);
		self.attempted_packets += stats.attempted_packet_count as u64;
		self.failed_packets += stats.failed_packet_count as u64;
		self.discarded_packets += stats.discarded_packet_count as u64;
	}

	fn summary(&self) -> Option<StatsSummary> {
		if self.count == 0 {
			return None;
		}
		let elapsed = self.start.elapsed().as_secs_f64();
		let fps = if elapsed > 0.0 {
			self.count as f64 / elapsed
		} else {
			0.0
		};
		let mbps = if elapsed > 0.0 {
			self.encoded_bytes as f64 * 8.0 / elapsed / 1_000_000.0
		} else {
			0.0
		};
		let wire_mbps = if elapsed > 0.0 {
			self.wire_bytes as f64 * 8.0 / elapsed / 1_000_000.0
		} else {
			0.0
		};

		Some(StatsSummary {
			count: self.count,
			elapsed_s: elapsed,
			fps,
			mbps,
			wire_mbps,
			encoded_size: SizeDistribution::new(self.encoded_bytes, &self.encoded_size_samples),
			avg_packets_per_frame: self.packet_count as f64 / self.count as f64,
			stale_frames_dropped: self.stale_frames_dropped,
			effective_fec_percentage: if self.data_shards == 0 {
				0.0
			} else {
				self.parity_shards as f64 * 100.0 / self.data_shards as f64
			},
			fec_reduced_frames: self.fec_reduced_frames,
			total: LatencyDistribution::new(self.total_us, &self.total_samples_us),
			age: LatencyDistribution::new(self.age_us, &self.age_samples_us),
			slot_wait: LatencyDistribution::new(self.slot_wait_us, &self.slot_wait_samples_us),
			outstanding: self.outstanding,
			submit: LatencyDistribution::new(self.submit_us, &self.submit_samples_us),
			encode_wait: LatencyDistribution::new(self.encode_wait_us, &self.encode_wait_samples_us),
			avg_channel_wait_us: self.channel_wait_us as f64 / self.count as f64,
			avg_import_us: self.import_us as f64 / self.count as f64,
			avg_convert_us: self.convert_us as f64 / self.count as f64,
			avg_consumer_queue_us: self.consumer_queue_us as f64 / self.count as f64,
			avg_packetize_us: self.packetize_us as f64 / self.count as f64,
			avg_send_us: self.send_us as f64 / self.count as f64,
			avg_enqueue_us: self.enqueue_us as f64 / self.count as f64,
			key_frames: self.key_frames,
			source_interval: LatencyDistribution::new(self.source_interval_us, &self.source_interval_samples_us),
			latch_to_capture: LatencyDistribution::new(self.latch_to_capture_us, &self.latch_to_capture_samples_us),
			without_new_game_frame: self.count - self.latch_to_capture_samples_us.len() as u64,
			capture_paths: self.capture_paths,
			composition_reasons: self.composition_reasons.clone(),
			vrr_frames: self.vrr_frames,
			attempted_packets: self.attempted_packets,
			submitted_packets: self.packet_count,
			failed_packets: self.failed_packets,
			discarded_packets: self.discarded_packets,
		})
	}

	pub fn print_summary(&self, label: &str) -> Option<StatsSummary> {
		let summary = self.summary()?;

		tracing::info!(
			"{} [{} frames, {:.1} fps, {:.2} Mbps encoded, {:.2} Mbps submitted UDP payload]",
			label,
			summary.count,
			summary.fps,
			summary.mbps,
			summary.wire_mbps
		);
		tracing::info!(
			"  frame size: avg={:.0}B p50={}B p95={}B p99={}B max={}B packets/frame={:.1}",
			summary.encoded_size.avg_bytes,
			summary.encoded_size.p50_bytes,
			summary.encoded_size.p95_bytes,
			summary.encoded_size.p99_bytes,
			summary.encoded_size.max_bytes,
			summary.avg_packets_per_frame,
		);
		tracing::info!(
			"  total:    avg={avg_total:.0}us  min={}us  max={}us",
			summary.total.min_us,
			summary.total.max_us,
			avg_total = summary.total.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.total.p50_us,
			summary.total.p95_us,
			summary.total.p99_us
		);
		tracing::info!(
			"  submit:   avg={avg_submit:.0}us  min={}us  max={}us",
			summary.submit.min_us,
			summary.submit.max_us,
			avg_submit = summary.submit.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.submit.p50_us,
			summary.submit.p95_us,
			summary.submit.p99_us
		);
		tracing::info!(
			"  enc_wait: avg={avg_encode_wait:.0}us  min={}us  max={}us",
			summary.encode_wait.min_us,
			summary.encode_wait.max_us,
			avg_encode_wait = summary.encode_wait.avg_us
		);
		tracing::info!(
			"            p50={}us  p95={}us  p99={}us",
			summary.encode_wait.p50_us,
			summary.encode_wait.p95_us,
			summary.encode_wait.p99_us
		);
		tracing::info!(
			"  avg breakdown: ch_wait={avg_channel_wait:.0}us  import={avg_import:.0}us  convert={avg_convert:.0}us  submit={avg_submit:.0}us  enc_wait={avg_encode_wait:.0}us  pkt={avg_packetize:.0}us  enqueue={avg_enqueue:.0}us  send={avg_send:.0}us",
			avg_channel_wait = summary.avg_channel_wait_us,
			avg_import = summary.avg_import_us,
			avg_convert = summary.avg_convert_us,
			avg_submit = summary.submit.avg_us,
			avg_encode_wait = summary.encode_wait.avg_us,
			avg_packetize = summary.avg_packetize_us,
			avg_send = summary.avg_send_us,
			avg_enqueue = summary.avg_enqueue_us,
		);
		tracing::info!(
			"  accounted: avg={avg_accounted:.0}us  delta={avg_delta:.0}us  queue_diag={avg_consumer_queue:.0}us",
			avg_accounted = summary.avg_accounted_us(),
			avg_delta = summary.avg_delta_us(),
			avg_consumer_queue = summary.avg_consumer_queue_us
		);
		tracing::info!(
			"  frame age: avg={:.0}us p50={}us p95={}us p99={}us max={}us  slot_wait: avg={:.0}us p95={}us p99={}us  outstanding@submit 1/2/3/4+: {}/{}/{}/{}",
			summary.age.avg_us,
			summary.age.p50_us,
			summary.age.p95_us,
			summary.age.p99_us,
			summary.age.max_us,
			summary.slot_wait.avg_us,
			summary.slot_wait.p95_us,
			summary.slot_wait.p99_us,
			summary.outstanding[0],
			summary.outstanding[1],
			summary.outstanding[2],
			summary.outstanding[3],
		);
		tracing::info!("  key_frames: {}", summary.key_frames);
		tracing::info!("  stale compositor frames dropped: {}", summary.stale_frames_dropped);
		tracing::info!(
			"  fec: effective={:.1}% reduced frames={}",
			summary.effective_fec_percentage,
			summary.fec_reduced_frames
		);
		tracing::info!(
			"  capture: direct={} direct_late={} composited={} vrr={}  source interval: p50={}us p99={}us max={}us  packets failed/discarded: {}/{}",
			summary.capture_paths[0],
			summary.capture_paths[1],
			summary.capture_paths[2],
			summary.vrr_frames,
			summary.source_interval.p50_us,
			summary.source_interval.p99_us,
			summary.source_interval.max_us,
			summary.failed_packets,
			summary.discarded_packets,
		);
		tracing::info!(
			"  latch to capture: avg={:.0}us p50={}us p95={}us p99={}us max={}us  frames without a new game frame: {}",
			summary.latch_to_capture.avg_us,
			summary.latch_to_capture.p50_us,
			summary.latch_to_capture.p95_us,
			summary.latch_to_capture.p99_us,
			summary.latch_to_capture.max_us,
			summary.without_new_game_frame,
		);

		Some(summary)
	}

	pub fn print_and_reset_interval(&mut self) -> Self {
		self.print_summary("Interval");
		Self::new()
	}
}
