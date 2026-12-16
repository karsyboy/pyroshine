//! Periodic latency summary of the conventional pipeline.

use std::time::{Duration, Instant};

use crate::session::stream::video::FrameStats;

const SUMMARY_INTERVAL: Duration = Duration::from_secs(5);

/// Collects frames for a summary every [`SUMMARY_INTERVAL`] (`log_stats` only).
pub(super) struct LatencySummary {
	enabled: bool,
	frames: Vec<FrameStats>,
	since: Instant,
}

impl LatencySummary {
	pub(super) fn new(enabled: bool) -> Self {
		Self {
			enabled,
			frames: Vec::with_capacity(if enabled { 512 } else { 0 }),
			since: Instant::now(),
		}
	}

	pub(super) fn record(&mut self, stats: &FrameStats) {
		if !self.enabled {
			return;
		}
		self.frames.push(stats.clone());
		let elapsed = self.since.elapsed();
		if elapsed >= SUMMARY_INTERVAL {
			log_latency_summary(&self.frames, elapsed);
			self.frames.clear();
			self.since = Instant::now();
		}
	}
}

/// Log a summary of latency statistics over a batch of samples.
///
/// `elapsed` is the wall-clock time the batch was collected over, used to
/// derive throughput (fps, bitrate).
fn log_latency_summary(samples: &[FrameStats], elapsed: Duration) {
	let n = samples.len();
	if n == 0 {
		return;
	}

	let elapsed_s = elapsed.as_secs_f64().max(f64::EPSILON);
	let bytes_total = samples.iter().fold(0u128, |total, sample| {
		total.saturating_add(sample.encoded_bytes as u128)
	});
	let wire_bytes_total = samples
		.iter()
		.fold(0u128, |total, sample| total.saturating_add(sample.wire_bytes as u128));
	let packet_count: usize = samples.iter().map(|s| s.packet_count).sum();
	let keyframes = samples.iter().filter(|s| s.is_key_frame).count();

	let mut totals: Vec<u64> = samples.iter().map(|s| s.total.as_micros() as u64).collect();
	totals.sort_unstable();

	let mut channel: Vec<u64> = samples.iter().map(|s| s.channel_wait.as_micros() as u64).collect();
	channel.sort_unstable();

	let mut imports: Vec<u64> = samples.iter().map(|s| s.import.as_micros() as u64).collect();
	imports.sort_unstable();

	let mut converts: Vec<u64> = samples.iter().map(|s| s.convert.as_micros() as u64).collect();
	converts.sort_unstable();

	let mut submits: Vec<u64> = samples.iter().map(|s| s.submit.as_micros() as u64).collect();
	submits.sort_unstable();

	let mut consumer_queues: Vec<u64> = samples.iter().map(|s| s.consumer_queue.as_micros() as u64).collect();
	consumer_queues.sort_unstable();

	let mut encode_waits: Vec<u64> = samples.iter().map(|s| s.encode_wait.as_micros() as u64).collect();
	encode_waits.sort_unstable();

	let mut packetizes: Vec<u64> = samples.iter().map(|s| s.packetize.as_micros() as u64).collect();
	packetizes.sort_unstable();

	let mut sends: Vec<u64> = samples.iter().map(|s| s.send.as_micros() as u64).collect();
	sends.sort_unstable();

	let p50 = |v: &[u64]| v[v.len() / 2];
	let p95 = |v: &[u64]| v[(v.len() as f64 * 0.95) as usize];
	let p99 = |v: &[u64]| v[(v.len() as f64 * 0.99) as usize];

	tracing::debug!(
		frames = n,
		fps = (n as f64 / elapsed_s).round() as u32,
		bitrate_kbps = (bytes_total.saturating_mul(8) as f64 / elapsed_s / 1000.0).round() as u64,
		packetized_bitrate_kbps = (wire_bytes_total.saturating_mul(8) as f64 / elapsed_s / 1000.0).round() as u64,
		packets = packet_count,
		keyframes,
		total_p50_us = p50(&totals),
		total_p95_us = p95(&totals),
		total_p99_us = p99(&totals),
		channel_p50_us = p50(&channel),
		channel_p95_us = p95(&channel),
		channel_p99_us = p99(&channel),
		import_p50_us = p50(&imports),
		convert_p50_us = p50(&converts),
		convert_p95_us = p95(&converts),
		convert_p99_us = p99(&converts),
		submit_p50_us = p50(&submits),
		submit_p95_us = p95(&submits),
		submit_p99_us = p99(&submits),
		consumer_queue_p50_us = p50(&consumer_queues),
		consumer_queue_p95_us = p95(&consumer_queues),
		consumer_queue_p99_us = p99(&consumer_queues),
		encode_wait_p50_us = p50(&encode_waits),
		encode_wait_p95_us = p95(&encode_waits),
		encode_wait_p99_us = p99(&encode_waits),
		packetize_p50_us = p50(&packetizes),
		enqueue_p50_us = p50(&sends),
		enqueue_p95_us = p95(&sends),
		enqueue_p99_us = p99(&sends),
		"Frame enqueue latency summary (μs)"
	);
}
