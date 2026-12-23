//! A simulated path for the controller's tests.
//!
//! The sender spreads each frame in chunks at the path's `pace_bps`, as Pyroshine does. The
//! chunks leave the network card at 1 Gb/s and queue at a bottleneck, which may drop them (full
//! queue, random loss, blackouts). The client reports arrivals as Nightjar does: a report every
//! 50 ms of arrivals, offsets from the report's first arrival capped at [`MAX_OFFSET`], and a
//! skip flag when more ids were lost than a report holds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::arrivals::{FLAG_SKIPPED, MAX_ENTRIES, MAX_OFFSET, NOT_RECEIVED, TICK_US};
use super::*;

const FPS: f64 = 60.0;
const DATAGRAM: usize = 1440;
const PAYLOAD: usize = 1392;
const NIC_BPS: f64 = 1e9;
const CHUNK: usize = 8;
const FEC_PERCENT: usize = 10;
const REPORT_INTERVAL: f64 = 0.050;
const FEEDBACK_DELAY: f64 = 0.001;

/// What the screen shows.
#[derive(Clone, Copy)]
enum Content {
	/// Frames that fill the encoder's bitrate (±20%), with a key frame of this many average
	/// frames every `key_every` seconds (0: none after the first).
	Motion { key_size: f64, key_every: f64 },
	/// A quiet screen: frames of this many bit/s, whatever the encoder allows.
	Quiet(f64),
}

struct Path {
	/// How fast the sender spreads a frame.
	pace_bps: f64,
	capacity_bps: f64,
	queue_limit: f64,
	propagation: f64,
	random_loss: f64,
	/// The share of arrival reports lost on the way back.
	report_loss: f64,
	/// Start and length of each blackout, in seconds.
	blackouts: Vec<(f64, f64)>,
	/// From this time on, this capacity.
	capacity_changes: Vec<(f64, f64)>,
	/// Times without frames (start, length).
	pauses: Vec<(f64, f64)>,
}

impl Path {
	fn lan() -> Self {
		Self {
			pace_bps: NIC_BPS,
			capacity_bps: 1e9,
			queue_limit: 0.2,
			propagation: 0.0005,
			random_loss: 0.0,
			report_loss: 0.0,
			blackouts: Vec::new(),
			capacity_changes: Vec::new(),
			pauses: Vec::new(),
		}
	}

	fn bottleneck(capacity_bps: f64) -> Self {
		Self {
			capacity_bps,
			propagation: 0.005,
			..Self::lan()
		}
	}

	fn capacity(&self, t: f64) -> f64 {
		self.capacity_changes
			.iter()
			.rfind(|(at, _)| *at <= t)
			.map_or(self.capacity_bps, |(_, capacity)| *capacity)
	}

	fn within(windows: &[(f64, f64)], t: f64) -> bool {
		windows.iter().any(|(start, length)| t >= *start && t < start + length)
	}
}

/// One frame's record.
#[derive(Clone, Copy, Debug)]
struct Sample {
	t: f64,
	bitrate_bps: u32,
	/// The queue delay of the frame's last datagram, in seconds.
	queue: f64,
}

/// The client's report builder.
struct Tally {
	base: Option<u16>,
	slots: Vec<Option<f64>>,
	opened: f64,
	flags: u8,
	sequence: u32,
}

impl Tally {
	fn packet(&mut self, id: u16, at: f64, reports: &mut Vec<(f64, ArrivalReport)>) {
		let Some(base) = self.base else {
			self.open(id, at, 0);
			self.slots[0] = Some(at);
			return;
		};
		let ahead = usize::from(id.wrapping_sub(base));
		if ahead >= 0x8000 {
			return;
		}
		if ahead < MAX_ENTRIES {
			if self.slots.len() <= ahead {
				self.slots.resize(ahead + 1, None);
			}
			self.slots[ahead] = Some(at);
		} else {
			let next = self.flush(at, reports);
			let gap = usize::from(id.wrapping_sub(next));
			if gap < MAX_ENTRIES {
				self.open(next, at, 0);
				self.slots.resize(gap + 1, None);
				self.slots[gap] = Some(at);
			} else {
				self.open(id, at, FLAG_SKIPPED);
				self.slots[0] = Some(at);
			}
			return;
		}
		if at - self.opened >= REPORT_INTERVAL {
			let next = self.flush(at, reports);
			self.open(next, at, 0);
		}
	}

	fn open(&mut self, base: u16, at: f64, flags: u8) {
		self.base = Some(base);
		self.slots = vec![None];
		self.opened = at;
		self.flags |= flags;
	}

	/// Sends the open report; the id where the next one starts.
	fn flush(&mut self, at: f64, reports: &mut Vec<(f64, ArrivalReport)>) -> u16 {
		let base = self.base.unwrap_or(0);
		let first = self.slots.iter().flatten().copied().fold(f64::MAX, f64::min);
		let offsets: Vec<u16> = self
			.slots
			.iter()
			.map(|slot| match slot {
				None => NOT_RECEIVED,
				Some(arrival) => {
					(((arrival - first) * 1e6) as u64 / u64::from(TICK_US)).min(u64::from(MAX_OFFSET)) as u16
				},
			})
			.collect();
		let report = ArrivalReport {
			flags: std::mem::take(&mut self.flags),
			base,
			stride: 1,
			sequence: self.sequence,
			base_arrival: (first * 1e6) as u32,
			late: 0,
			offsets,
		};
		self.sequence += 1;
		let next = report.next_id();
		reports.push((at + FEEDBACK_DELAY, report));
		next
	}
}

/// Runs a stream over `path` for `seconds`.
fn run(negotiated_kbps: u32, path: &Path, content: impl Fn(f64) -> Content, seconds: f64) -> Vec<Sample> {
	let start = Instant::now();
	let at = |t: f64| start + Duration::from_secs_f64(t);
	let log = SendLog::starting_at(start);
	let mut controller = AdaptiveRate::new(stream(negotiated_kbps));
	let mut seed = 0x9e37_79b9_7f4a_7c15u64;
	let mut random = move || {
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		(seed >> 11) as f64 / (1u64 << 53) as f64
	};

	let mut next_id = 0u16;
	let mut bottleneck_free = 0.0f64;
	// Arrivals in time order: the bottleneck is first in, first out.
	let mut arrivals: VecDeque<(f64, u16)> = VecDeque::new();
	let mut tally = Tally {
		base: None,
		slots: Vec::new(),
		opened: 0.0,
		flags: 0,
		sequence: 0,
	};
	let mut reports: Vec<(f64, ArrivalReport)> = Vec::new();
	let mut last_key = f64::MIN;
	let mut samples = Vec::new();

	let frames = (seconds * FPS) as usize;
	for frame in 0..frames {
		let t = frame as f64 / FPS;

		// The feedback that reached the host by now.
		while arrivals.front().is_some_and(|(arrival, _)| *arrival <= t) {
			let (arrival, id) = arrivals.pop_front().expect("an arrival");
			tally.packet(id, arrival, &mut reports);
		}
		reports.sort_by(|a, b| a.0.total_cmp(&b.0));
		while reports.first().is_some_and(|(delivered, _)| *delivered <= t) {
			let (delivered, report) = reports.remove(0);
			if random() < path.report_loss {
				continue;
			}
			let parsed = ArrivalReport::parse(&report.encode()).expect("a valid report");
			controller.follow(&parsed, &log, at(delivered));
		}
		let bitrate_bps = controller.link().current;
		if Path::within(&path.pauses, t) {
			continue;
		}
		let average_bits = f64::from(bitrate_bps) / FPS;
		let bits = match content(t) {
			Content::Motion { key_size, key_every } => {
				let key = frame == 0 || (key_every > 0.0 && t - last_key >= key_every);
				if key {
					last_key = t;
					average_bits * key_size
				} else {
					average_bits * (0.8 + 0.4 * random())
				}
			},
			Content::Quiet(bps) => (bps / FPS).min(average_bits),
		};
		let data = ((bits / 8.0) as usize).div_ceil(PAYLOAD).max(1);
		let parity = (data * FEC_PERCENT).div_ceil(100);
		let capacity = path.capacity(t);
		let mut queue = 0.0;
		for index in 0..data + parity {
			let id = next_id;
			next_id = next_id.wrapping_add(1);
			let chunk = t + (index / CHUNK * CHUNK * DATAGRAM * 8) as f64 / path.pace_bps;
			log.record(id, DATAGRAM, frame as u16, at(chunk));
			let at_bottleneck = chunk + ((index % CHUNK + 1) * DATAGRAM * 8) as f64 / NIC_BPS;
			let departure = at_bottleneck.max(bottleneck_free) + DATAGRAM as f64 * 8.0 / capacity;
			let delay = departure - at_bottleneck;
			let lost =
				delay > path.queue_limit || Path::within(&path.blackouts, at_bottleneck) || random() < path.random_loss;
			if delay <= path.queue_limit {
				bottleneck_free = departure;
				queue = delay;
			}
			if !lost {
				arrivals.push_back((departure + path.propagation, id));
			}
		}
		samples.push(Sample { t, bitrate_bps, queue });
	}
	samples
}

/// Fixed parity of [`FEC_PERCENT`] on top of the bitrate.
fn stream(negotiated_kbps: u32) -> StreamRate {
	let config = VideoStreamConfig {
		fec_percentage: FEC_PERCENT as u8,
		..Default::default()
	};
	let ctx = VideoStreamContext {
		bitrate: negotiated_kbps as usize * 1000,
		..Default::default()
	};
	StreamRate::new(&config, &ctx)
}

fn motion(_: f64) -> Content {
	Content::Motion {
		key_size: 8.0,
		key_every: 0.0,
	}
}

fn between(samples: &[Sample], from: f64, to: f64) -> impl Iterator<Item = &Sample> {
	samples.iter().filter(move |s| s.t >= from && s.t < to)
}

fn min_kbps(samples: &[Sample], from: f64, to: f64) -> u32 {
	between(samples, from, to)
		.map(|s| s.bitrate_bps / 1000)
		.min()
		.unwrap_or(0)
}

fn max_kbps(samples: &[Sample], from: f64, to: f64) -> u32 {
	between(samples, from, to)
		.map(|s| s.bitrate_bps / 1000)
		.max()
		.unwrap_or(0)
}

#[test]
fn a_clean_lan_stays_at_the_ceiling() {
	let samples = run(50_000, &Path::lan(), motion, 20.0);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), 50_000);
}

#[test]
fn a_pause_without_frames_lowers_nothing() {
	let mut path = Path::lan();
	path.pauses = vec![(5.0, 0.6), (9.0, 1.5)];
	let samples = run(50_000, &path, motion, 15.0);
	assert_eq!(min_kbps(&samples, 0.0, 15.0), 50_000);
}

#[test]
fn a_short_blackout_lowers_nothing() {
	let mut path = Path::bottleneck(100e6);
	path.blackouts = vec![(5.0, 0.3)];
	let samples = run(50_000, &path, motion, 12.0);
	assert_eq!(min_kbps(&samples, 0.0, 12.0), 50_000);
}

#[test]
fn a_key_frame_on_a_bottleneck_lowers_nothing() {
	let path = Path::bottleneck(20e6);
	let content = |_: f64| Content::Motion {
		key_size: 8.0,
		key_every: 4.0,
	};
	let samples = run(15_000, &path, content, 20.0);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), 15_000);
}

#[test]
fn a_bottleneck_settles_below_its_capacity_with_a_short_queue() {
	let path = Path::bottleneck(20e6);
	let samples = run(50_000, &path, motion, 40.0);
	let low = min_kbps(&samples, 20.0, 40.0);
	let high = max_kbps(&samples, 20.0, 40.0);
	// The encoder's share of 20 Mb/s with 10% FEC is about 17.6 Mb/s.
	assert!(low >= 12_000, "too low: {low} kb/s");
	assert!(high <= 18_500, "too high: {high} kb/s");
	let queue = between(&samples, 20.0, 40.0).map(|s| s.queue).fold(0.0, f64::max);
	assert!(queue < 0.060, "the queue reached {:.0} ms", queue * 1000.0);
	let mean = between(&samples, 20.0, 40.0).map(|s| s.queue).sum::<f64>() / (20.0 * FPS);
	assert!(mean < 0.030, "the mean queue is {:.0} ms", mean * 1000.0);
}

#[test]
fn a_capacity_drop_lowers_the_bitrate_within_a_second() {
	let mut path = Path::bottleneck(60e6);
	path.capacity_changes = vec![(10.0, 10e6)];
	let samples = run(40_000, &path, motion, 15.0);
	assert!(min_kbps(&samples, 5.0, 10.0) >= 40_000 - 1_000);
	let after = max_kbps(&samples, 11.0, 15.0);
	assert!(after <= 10_000, "still at {after} kb/s");
}

#[test]
fn lost_reports_do_not_hide_what_arrived() {
	// Half the reports are lost: what arrived in their time is unknown, not lost.
	let mut path = Path::bottleneck(60e6);
	path.capacity_changes = vec![(10.0, 10e6)];
	path.report_loss = 0.5;
	let samples = run(40_000, &path, motion, 25.0);
	let low = min_kbps(&samples, 12.0, 25.0);
	assert!(low >= 4_000, "down to {low} kb/s on a 10 Mb/s path");
	let after = max_kbps(&samples, 11.5, 25.0);
	assert!(after <= 10_000, "still at {after} kb/s");
}

#[test]
fn a_quiet_screen_at_the_ceiling_keeps_the_ceiling() {
	let content = |t: f64| {
		if t < 30.0 { Content::Quiet(2e6) } else { motion(t) }
	};
	let samples = run(50_000, &Path::lan(), content, 35.0);
	assert_eq!(min_kbps(&samples, 0.0, 35.0), 50_000);
}

#[test]
fn a_quiet_screen_after_a_decrease_does_not_raise_the_estimate_far() {
	let mut path = Path::bottleneck(10e6);
	path.capacity_changes = vec![(10.0, 1e9)];
	let content = |t: f64| if t < 10.0 { motion(t) } else { Content::Quiet(2e6) };
	let samples = run(50_000, &path, content, 40.0);
	assert!(max_kbps(&samples, 5.0, 10.0) < 50_000);
	let late = max_kbps(&samples, 30.0, 40.0);
	assert!(late <= 10_000, "the estimate rose to {late} kb/s");
}

#[test]
fn a_stream_below_its_ceiling_drains_a_full_queue() {
	// The screen gives 17 Mb/s of a 50 Mb/s ceiling; the path takes 10 Mb/s.
	let mut path = Path::bottleneck(10e6);
	path.queue_limit = 0.17;
	let content = |_: f64| Content::Quiet(17e6);
	let samples = run(50_000, &path, content, 30.0);
	let mean = between(&samples, 10.0, 30.0).map(|s| s.queue).sum::<f64>() / (20.0 * FPS);
	assert!(mean < 0.050, "the mean queue is {:.0} ms", mean * 1000.0);
	assert!(max_kbps(&samples, 10.0, 30.0) <= 10_000);
}

#[test]
fn a_dip_on_a_quiet_screen_does_not_hold_back_a_game_after_it() {
	// A quiet desktop at 2 Mb/s; for a second the path takes less than that; then a game.
	let mut path = Path::lan();
	path.capacity_changes = vec![(10.0, 1.5e6), (11.0, 1e9)];
	let content = |t: f64| if t < 20.0 { Content::Quiet(2e6) } else { motion(t) };
	let samples = run(50_000, &path, content, 45.0);
	let back = samples
		.iter()
		.find(|s| s.t >= 20.0 && s.bitrate_bps / 1000 >= 50_000 * 95 / 100)
		.map(|s| s.t - 20.0);
	assert!(
		back.is_some_and(|seconds| seconds <= 12.0),
		"back at the ceiling after {back:?} s"
	);
}

#[test]
fn a_decrease_always_lowers_the_estimate() {
	let observation = |received_bps: Option<f64>, sent_bps: Option<f64>| Observation {
		usage: Usage::Overuse,
		loss: 0.0,
		spread_loss: 0.0,
		spread_lost: 0,
		counted: 100,
		outage: false,
		received_bps,
		sent_bps,
		sent_long_bps: sent_bps,
	};
	let estimate = 20e6;
	// A backlog drains: more sent than the estimate, and what arrived unknown or high.
	for (received, sent) in [
		(None, Some(30e6)),
		(Some(25e6), Some(30e6)),
		(None, None),
		(Some(5e6), Some(30e6)),
	] {
		let (target, _) = decrease_target(&observation(received, sent), estimate, DECREASE * estimate);
		assert!(target <= DECREASE * estimate + 1.0, "{received:?} {sent:?}: {target}");
	}
	// A quiet stream with little loss keeps most of its estimate, but still lowers it.
	let (target, _) = decrease_target(&observation(None, Some(1e6)), estimate, 0.95 * estimate);
	assert_eq!(target, 0.95 * estimate);
}

#[test]
fn random_loss_lowers_nothing() {
	let mut path = Path::bottleneck(100e6);
	path.random_loss = 0.05;
	let samples = run(30_000, &path, motion, 20.0);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), 30_000);
}

/// A frame that is spread over much of its interval arrives as spread, which is no queue.
#[test]
fn a_spread_frame_is_no_queue() {
	let mut path = Path::bottleneck(200e6);
	path.pace_bps = 100e6;
	let samples = run(50_000, &path, motion, 20.0);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), 50_000);
	path.capacity_bps = 20e6;
	let samples = run(50_000, &path, motion, 40.0);
	assert!(min_kbps(&samples, 20.0, 40.0) >= 12_000);
	assert!(max_kbps(&samples, 20.0, 40.0) <= 18_500);
}

#[test]
fn the_bitrate_comes_back_with_the_capacity() {
	let mut path = Path::bottleneck(60e6);
	path.capacity_changes = vec![(5.0, 10e6), (15.0, 60e6)];
	let samples = run(40_000, &path, motion, 60.0);
	assert!(max_kbps(&samples, 7.0, 15.0) <= 10_000);
	assert_eq!(min_kbps(&samples, 50.0, 60.0), 40_000);
}

#[test]
fn nothing_goes_below_the_floor() {
	let samples = run(20_000, &Path::bottleneck(0.5e6), motion, 20.0);
	assert_eq!(min_kbps(&samples, 0.0, 20.0), 1_000);
}
