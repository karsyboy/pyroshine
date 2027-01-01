//! A session's statistics over time, kept for the session history's graphs.
//!
//! Every one-second statistics window becomes a [`TimelinePoint`]. The
//! timeline holds at most [`MAX_POINTS`]: when it fills, neighbouring points
//! are merged in pairs and later points cover twice as many windows, so a
//! short session keeps one-second detail and a long one stays bounded (under
//! about 300 KB of JSON). Points never merge across a gap in streaming, such as a
//! client that disconnected, so the graphs show the gap. Building a point
//! copies a few numbers out of a window the management task already holds;
//! nothing here touches the media path.

use std::collections::BTreeMap;

use moonshine_management::dto::{FecStats, NetworkStats, StreamStats, TimelinePoint};

/// Points kept per session.
pub(crate) const MAX_POINTS: usize = 360;

/// Consecutive windows further apart than this many window lengths are not
/// merged: streaming stopped in between.
const GAP_WINDOWS: u64 = 3;

#[derive(Default)]
pub(crate) struct Timeline {
	points: Vec<TimelinePoint>,
	/// The point still collecting windows.
	pending: Option<TimelinePoint>,
	/// Windows per finished point; doubles each time the points are merged.
	windows_per_point: u32,
}

impl Timeline {
	pub(crate) fn new() -> Self {
		Self {
			points: Vec::with_capacity(MAX_POINTS),
			pending: None,
			windows_per_point: 1,
		}
	}

	pub(crate) fn add(&mut self, stats: &StreamStats) {
		let point = point(stats);
		match &mut self.pending {
			Some(pending) if contiguous(pending, &point) => merge(pending, &point),
			_ => {
				if let Some(pending) = self.pending.take() {
					self.push(pending);
				}
				self.pending = Some(point);
			},
		}
		if self
			.pending
			.as_ref()
			.is_some_and(|pending| pending.windows >= self.windows_per_point)
		{
			let pending = self.pending.take().expect("pending point");
			self.push(pending);
		}
	}

	fn push(&mut self, point: TimelinePoint) {
		self.points.push(point);
		if self.points.len() >= MAX_POINTS {
			self.compact();
		}
	}

	/// Merge neighbouring points in pairs, except across a gap in streaming.
	fn compact(&mut self) {
		let mut merged: Vec<TimelinePoint> = Vec::with_capacity(MAX_POINTS);
		let mut points = std::mem::take(&mut self.points).into_iter();
		while let Some(mut first) = points.next() {
			match points.next() {
				Some(second) if contiguous(&first, &second) => {
					merge(&mut first, &second);
					merged.push(first);
				},
				Some(second) => {
					merged.push(first);
					merged.push(second);
				},
				None => merged.push(first),
			}
		}
		// Many gaps could leave the timeline almost full; merge regardless
		// then, so it always shrinks.
		if merged.len() > MAX_POINTS * 3 / 4 {
			let mut points = std::mem::take(&mut merged).into_iter();
			while let Some(mut first) = points.next() {
				if let Some(second) = points.next() {
					merge(&mut first, &second);
				}
				merged.push(first);
			}
		}
		self.points = merged;
		self.windows_per_point = self.windows_per_point.saturating_mul(2);
	}

	/// The points so far, including the one still collecting windows.
	pub(crate) fn snapshot(&self) -> Vec<TimelinePoint> {
		let mut points = Vec::with_capacity(self.points.len() + 1);
		points.extend(self.points.iter().cloned());
		points.extend(self.pending.iter().cloned());
		points
	}
}

/// Whether `next` follows `previous` without a gap in streaming.
fn contiguous(previous: &TimelinePoint, next: &TimelinePoint) -> bool {
	let window = next.span_ms / u64::from(next.windows.max(1));
	let start = next.at_ms.saturating_sub(next.span_ms);
	start.saturating_sub(previous.at_ms) <= window.max(1000) * GAP_WINDOWS
}

fn round(value: f64, decimals: i32) -> f64 {
	let scale = 10f64.powi(decimals);
	(value * scale).round() / scale
}

fn point(stats: &StreamStats) -> TimelinePoint {
	let total = stats.stages.iter().find(|stage| stage.id == "total");
	TimelinePoint {
		at_ms: stats.at_ms,
		span_ms: stats.window_ms,
		windows: 1,
		frames: stats.frames,
		fps: round(stats.fps, 2),
		fps_min: round(stats.fps, 2),
		source_fps: stats.capture.as_ref().map(|capture| round(capture.source_fps, 2)),
		key_frames: stats.key_frames,
		encoded_bitrate_bps: stats.encoded_bitrate_bps.round(),
		wire_bitrate_bps: stats.wire_bitrate_bps.round(),
		stage_avg_us: stats
			.stages
			.iter()
			.map(|stage| (stage.id.clone(), round(stage.avg_us, 1)))
			.collect::<BTreeMap<_, _>>(),
		latency_p95_us: total.map_or(0.0, |total| round(total.p95_us, 1)),
		latency_max_us: total.map_or(0.0, |total| round(total.max_us, 1)),
		stale_frames_dropped: stats.stale_frames_dropped,
		failed_packets: stats.failed_packets,
		discarded_packets: stats.discarded_packets,
		composited_frames: stats
			.capture
			.as_ref()
			.and_then(|capture| capture.path.as_ref())
			.map_or(0, |path| path.composited_frames),
		fec: stats.fec.clone().map(|fec| FecStats {
			percent_avg: round(fec.percent_avg, 2),
			..fec
		}),
		network: stats.network.clone().map(|network| NetworkStats {
			rtt_avg_ms: network.rtt_avg_ms.map(|rtt| round(rtt, 1)),
			socket_wait_ms: round(network.socket_wait_ms, 2),
			..network
		}),
		gpu_busy_percent: stats
			.gpu
			.as_ref()
			.and_then(|gpu| gpu.busy_percent)
			.map(|busy| round(busy, 1)),
		encoder_busy_percent: stats
			.gpu
			.as_ref()
			.and_then(|gpu| gpu.encoder_busy_percent)
			.map(|busy| round(busy, 1)),
		gpu_temperature_c: stats.gpu.as_ref().and_then(|gpu| gpu.temperature_c),
	}
}

/// Weighted mean of two optional readings; a missing one does not count.
fn mean(a: Option<f64>, a_weight: f64, b: Option<f64>, b_weight: f64) -> Option<f64> {
	match (a, b) {
		(Some(a), Some(b)) if a_weight + b_weight > 0.0 => Some((a * a_weight + b * b_weight) / (a_weight + b_weight)),
		(Some(value), _) | (_, Some(value)) => Some(value),
		(None, None) => None,
	}
}

/// Fold `next` (later) into `into`.
fn merge(into: &mut TimelinePoint, next: &TimelinePoint) {
	let (span_a, span_b) = (into.span_ms as f64, next.span_ms as f64);
	let (frames_a, frames_b) = (into.frames as f64, next.frames as f64);
	let by_time = |a: f64, b: f64| {
		if span_a + span_b > 0.0 {
			(a * span_a + b * span_b) / (span_a + span_b)
		} else {
			b
		}
	};
	for (id, value) in &next.stage_avg_us {
		let merged = match into.stage_avg_us.get(id) {
			Some(previous) if frames_a + frames_b > 0.0 => {
				(previous * frames_a + value * frames_b) / (frames_a + frames_b)
			},
			_ => *value,
		};
		into.stage_avg_us.insert(id.clone(), round(merged, 1));
	}
	into.fec = match (into.fec.take(), &next.fec) {
		(Some(a), Some(b)) => Some(FecStats {
			percent_avg: round(
				if frames_a + frames_b > 0.0 {
					(a.percent_avg * frames_a + b.percent_avg * frames_b) / (frames_a + frames_b)
				} else {
					b.percent_avg
				},
				2,
			),
			percent_min: a.percent_min.min(b.percent_min),
			percent_max: a.percent_max.max(b.percent_max),
			requested_percent_max: a.requested_percent_max.max(b.requested_percent_max),
			data_shards: a.data_shards + b.data_shards,
			parity_shards: a.parity_shards + b.parity_shards,
			client_reports: a.client_reports + b.client_reports,
			client_missing_packets: a.client_missing_packets + b.client_missing_packets,
			client_recovered_blocks: a.client_recovered_blocks + b.client_recovered_blocks,
			client_unrecoverable_blocks: a.client_unrecoverable_blocks + b.client_unrecoverable_blocks,
			client_worst_block_loss_percent: a.client_worst_block_loss_percent.max(b.client_worst_block_loss_percent),
			client_block_data_packets: a.client_block_data_packets + b.client_block_data_packets,
		}),
		(a, b) => a.or_else(|| b.clone()),
	};
	into.network = match (into.network.take(), &next.network) {
		(Some(a), Some(b)) => Some(NetworkStats {
			rtt_avg_ms: mean(a.rtt_avg_ms, span_a, b.rtt_avg_ms, span_b).map(|rtt| round(rtt, 1)),
			rtt_max_ms: match (a.rtt_max_ms, b.rtt_max_ms) {
				(Some(a), Some(b)) => Some(a.max(b)),
				(a, b) => a.or(b),
			},
			socket_waits: a.socket_waits + b.socket_waits,
			socket_wait_ms: round(a.socket_wait_ms + b.socket_wait_ms, 2),
			host_queue_drops: a.host_queue_drops + b.host_queue_drops,
			idr_requests: a.idr_requests + b.idr_requests,
			reference_invalidations: a.reference_invalidations + b.reference_invalidations,
			audio_underruns: a.audio_underruns + b.audio_underruns,
		}),
		(a, b) => a.or_else(|| b.clone()),
	};
	into.source_fps = mean(into.source_fps, span_a, next.source_fps, span_b).map(|fps| round(fps, 2));
	into.gpu_busy_percent =
		mean(into.gpu_busy_percent, span_a, next.gpu_busy_percent, span_b).map(|busy| round(busy, 1));
	into.encoder_busy_percent =
		mean(into.encoder_busy_percent, span_a, next.encoder_busy_percent, span_b).map(|busy| round(busy, 1));
	into.gpu_temperature_c = match (into.gpu_temperature_c, next.gpu_temperature_c) {
		(Some(a), Some(b)) => Some(a.max(b)),
		(a, b) => a.or(b),
	};
	into.encoded_bitrate_bps = by_time(into.encoded_bitrate_bps, next.encoded_bitrate_bps).round();
	into.wire_bitrate_bps = by_time(into.wire_bitrate_bps, next.wire_bitrate_bps).round();
	into.fps_min = into.fps_min.min(next.fps_min);
	into.latency_p95_us = into.latency_p95_us.max(next.latency_p95_us);
	into.latency_max_us = into.latency_max_us.max(next.latency_max_us);
	into.at_ms = next.at_ms;
	into.span_ms += next.span_ms;
	into.windows += next.windows;
	into.frames += next.frames;
	into.fps = if into.span_ms > 0 {
		round(into.frames as f64 * 1000.0 / into.span_ms as f64, 2)
	} else {
		next.fps
	};
	into.key_frames += next.key_frames;
	into.stale_frames_dropped += next.stale_frames_dropped;
	into.failed_packets += next.failed_packets;
	into.discarded_packets += next.discarded_packets;
	into.composited_frames += next.composited_frames;
}

#[cfg(test)]
mod tests {
	use moonshine_management::dto::StageStats;

	use super::*;

	fn window(at_ms: u64, fps: f64, fec: u8, unrecoverable: u64) -> StreamStats {
		StreamStats {
			auto_hdr: None,
			epoch: 1,
			at_ms,
			window_ms: 1000,
			frames: fps as u64,
			fps,
			key_frames: 0,
			encoded_bitrate_bps: 100e6,
			wire_bitrate_bps: 100e6 * (1.0 + f64::from(fec) / 100.0),
			transport_overhead_percent: None,
			packets: 0,
			failed_packets: 0,
			discarded_packets: 0,
			stale_frames_dropped: 0,
			samples_dropped: 0,
			stages: vec![StageStats {
				id: "total".into(),
				label: "Total pipeline".into(),
				avg_us: 5000.0,
				p50_us: 5000.0,
				p95_us: 6000.0,
				max_us: 7000.0 + at_ms as f64 / 1000.0,
			}],
			capture: None,
			findings: Vec::new(),
			gpu: None,
			fec: Some(FecStats {
				percent_avg: f64::from(fec),
				percent_min: fec,
				percent_max: fec,
				requested_percent_max: fec,
				data_shards: 100,
				parity_shards: u64::from(fec),
				client_reports: unrecoverable,
				client_missing_packets: unrecoverable * 10,
				client_recovered_blocks: 0,
				client_unrecoverable_blocks: unrecoverable,
				client_worst_block_loss_percent: unrecoverable as f64 * 10.0,
				client_block_data_packets: unrecoverable * 100,
			}),
			network: Some(NetworkStats {
				rtt_avg_ms: Some(3.0),
				rtt_max_ms: Some(if at_ms == 4_000_000 { 80.0 } else { 5.0 }),
				socket_waits: 2,
				socket_wait_ms: 0.5,
				host_queue_drops: u64::from(at_ms == 4_000_000) * 16,
				idr_requests: 0,
				reference_invalidations: 0,
				audio_underruns: 0,
			}),
		}
	}

	#[test]
	fn a_short_session_keeps_every_window() {
		let mut timeline = Timeline::new();
		for second in 1..=60 {
			timeline.add(&window(second * 1000, 120.0, 0, 0));
		}
		let points = timeline.snapshot();
		assert_eq!(points.len(), 60);
		assert!(points.iter().all(|point| point.windows == 1 && point.span_ms == 1000));
		assert_eq!(points[59].stage_avg_us["total"], 5000.0);
	}

	/// Two hours of windows stay bounded, every window is counted once, and
	/// merged points keep the extremes: a loss burst and the slowest frame
	/// are not averaged away.
	#[test]
	fn a_long_session_stays_bounded_without_losing_extremes() {
		let mut timeline = Timeline::new();
		let seconds = 2 * 3600;
		for second in 1..=seconds {
			let fec = if second == 5000 { 20 } else { 0 };
			let lost = u64::from(second == 5000);
			timeline.add(&window(
				second * 1000,
				if second == 6000 { 30.0 } else { 120.0 },
				fec,
				lost,
			));
		}
		let points = timeline.snapshot();
		assert!(points.len() < MAX_POINTS, "{} points", points.len());
		assert_eq!(
			points.iter().map(|point| u64::from(point.windows)).sum::<u64>(),
			seconds
		);
		assert_eq!(points.iter().map(|point| point.span_ms).sum::<u64>(), seconds * 1000);
		let fec = |point: &TimelinePoint| point.fec.clone().unwrap();
		assert_eq!(
			points
				.iter()
				.map(|point| fec(point).client_unrecoverable_blocks)
				.sum::<u64>(),
			1
		);
		assert_eq!(points.iter().map(|point| fec(point).percent_max).max(), Some(20));
		let worst = points
			.iter()
			.map(|point| fec(point).client_worst_block_loss_percent)
			.fold(0.0, f64::max);
		assert_eq!(worst, 10.0);
		let network = |point: &TimelinePoint| point.network.clone().unwrap();
		assert_eq!(
			points.iter().map(|point| network(point).host_queue_drops).sum::<u64>(),
			16
		);
		assert_eq!(
			points.iter().map(|point| network(point).socket_waits).sum::<u64>(),
			2 * seconds
		);
		let rtt_peak = points
			.iter()
			.filter_map(|point| network(point).rtt_max_ms)
			.fold(0.0, f64::max);
		assert_eq!(rtt_peak, 80.0, "a latency spike survives merging");
		assert!(points.iter().all(|point| network(point).rtt_avg_ms == Some(3.0)));
		assert_eq!(points.iter().map(|point| point.fps_min).fold(f64::MAX, f64::min), 30.0);
		assert_eq!(points.last().unwrap().at_ms, seconds * 1000);
		let slowest = points.iter().map(|point| point.latency_max_us).fold(0.0, f64::max);
		assert_eq!(slowest, 7000.0 + seconds as f64);
		// Frame rates of merged points stay frame rates.
		assert!(points.iter().all(|point| point.fps <= 120.0 && point.fps > 100.0));
	}

	#[test]
	fn points_never_merge_across_a_disconnect() {
		let mut timeline = Timeline::new();
		for second in 1..=MAX_POINTS as u64 - 10 {
			timeline.add(&window(second * 1000, 120.0, 0, 0));
		}
		// The client was away for five minutes.
		let resume = (MAX_POINTS as u64 + 300) * 1000;
		for second in 0..40 {
			timeline.add(&window(resume + second * 1000, 60.0, 5, 0));
		}
		let points = timeline.snapshot();
		assert!(points.len() < MAX_POINTS);
		assert!(
			points.iter().all(|point| point.fps == 120.0 || point.fps == 60.0),
			"no point mixes the two stretches"
		);
		let gap = points.windows(2).find(|pair| pair[0].fps != pair[1].fps).unwrap();
		assert!(gap[1].at_ms - gap[1].span_ms - gap[0].at_ms >= 290_000);
	}
}
