//! Slows H.264, HEVC and AV1 packets down for a client that loses frames to their bursts.
//!
//! A frame leaves at a few times the stream's bitrate
//! ([`conventional_burst_bps`](super::link_budget::conventional_burst_bps)). A slow port or
//! adapter in front of the client can have too small a buffer for that, although it carries the
//! bitrate itself. The client cannot tell that its link is slow, but it reports each FEC block
//! that missed packets ([`FrameFecStatus`]).
//!
//! A lossy link loses frames too, and there a slower pace only adds delay. The reports of both
//! look alike, so the pace is tried: it stays only if the client then loses fewer frames, and
//! only for a while, because the link may change. Each time the loss comes back, the last answer
//! is trusted for longer.
//!
//! After an idea of upstream Moonshine (c6025cc2). PyroWave has a pace of its own.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::fec::FrameFecStatus;
use super::shard_batch::ShardBatch;
use crate::session::ids::AuthorizationGeneration;

/// This many lost frames...
const FRAMES: u32 = 3;
/// ...within this time start a trial of the slower pace. No trial or comparison is shorter.
const WITHIN: Duration = Duration::from_secs(2);
/// The slower pace helps when fewer than [`FRAMES`] are lost in this time. A link that loses
/// frames whatever the pace loses more: it lost as many in a quarter of it.
const TRIAL: Duration = Duration::from_secs(8);
/// The slower pace also helps when full speed loses this many times more frames. A lossy link
/// often loses twice as many in one moment as in the next, and a full buffer hundreds of times.
const FEWER: u32 = 4;
/// How long the first answer holds.
const ANSWER: Duration = Duration::from_secs(30);
const LONGEST_ANSWER: Duration = Duration::from_secs(600);
/// The slowest pace: the key frame that repairs a loss at a low bitrate (300 KB) takes 48 ms at
/// it, and holds up the frames behind it for that long.
const FLOOR_BPS: u64 = 50_000_000;
/// The packets that leave together at the slower pace: a small buffer on the way must hold them.
const GROUP: Duration = Duration::from_micros(250);

/// The client that a verdict is about, and how often it changed its address.
pub(super) type Path = (AuthorizationGeneration, u32);

/// How the packets of a frame leave for a client that loses frames to bursts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlowPace {
	pub burst_bps: u64,
	/// How many packets leave together, at most.
	pub datagrams: usize,
}

impl SlowPace {
	/// The pace of `frame`, in a stream whose encoder has `bitrate_bps`. Its parity counts: with
	/// it, the stream itself takes more than the bitrate.
	pub(super) fn new(bitrate_bps: u64, frame: &ShardBatch) -> Self {
		let share = (frame.shard_count() as u64, frame.data_shards().max(1) as u64);
		Self::for_stream(bitrate_bps.saturating_mul(share.0) / share.1, frame.shard_size())
	}

	fn for_stream(wire_bps: u64, datagram_bytes: usize) -> Self {
		let burst_bps = (wire_bps.saturating_mul(3) / 2).max(FLOOR_BPS);
		let bytes = u128::from(burst_bps / 8) * GROUP.as_micros() / 1_000_000;
		Self {
			burst_bps,
			datagrams: usize::try_from(bytes / datagram_bytes.max(1) as u128)
				.unwrap_or(usize::MAX)
				.max(1),
		}
	}
}

/// Whether a client's packets are slowed down: the control stream reports, the packet sender asks.
#[derive(Default)]
pub(in crate::session::stream::video) struct LossPace(Mutex<State>);

#[derive(Default)]
struct State {
	path: Option<Path>,
	phase: Phase,
	/// The first frame sent in this phase. Reports of earlier ones say nothing about it.
	first_frame: u32,
	/// When the last frames of this phase were lost, at most [`FRAMES`], the newest last.
	lost: VecDeque<Instant>,
	/// The frames lost in this phase.
	lost_frames: u32,
	/// The last lost frame: a frame of several FEC blocks can have several reports.
	last_frame: Option<u32>,
	/// When the slower pace last ended, and how long it was kept.
	kept: Option<(Instant, Duration)>,
	/// How long the last failed trial was trusted.
	rested: Option<Duration>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
	/// Full speed, until frames are lost.
	#[default]
	Full,
	/// The slower pace: does it lose fewer frames?
	Trial { since: Instant },
	/// Full speed for as long, because the slower pace lost this many frames too.
	Compare { until: Instant, slow: u32 },
	/// The slower pace helps. `compared` once full speed was seen to lose more.
	Slower { until: Instant, compared: bool },
	/// The slower pace does not help: full speed, whatever is lost.
	Rest { until: Instant },
}

impl State {
	fn enter(&mut self, phase: Phase, frame: u32) {
		self.phase = phase;
		self.first_frame = frame;
		self.lost.clear();
		self.lost_frames = 0;
	}

	fn losing(&self) -> bool {
		self.lost.len() == FRAMES as usize && self.lost[self.lost.len() - 1] - self.lost[0] <= WITHIN
	}

	/// The slower pace helps: keep it, for longer than the last time if the loss came back soon.
	fn keep(&mut self, compared: bool, frame: u32, now: Instant) {
		let holds = match self.kept {
			Some((ended, held)) if now.saturating_duration_since(ended) <= ANSWER => (held * 2).min(LONGEST_ANSWER),
			_ => ANSWER,
		};
		let until = now + holds;
		self.kept = Some((until, holds));
		if compared {
			self.rested = None;
		}
		tracing::info!(
			seconds = holds.as_secs(),
			"The client loses fewer frames when the video packets are sent more slowly: keeping it for a while"
		);
		self.enter(Phase::Slower { until, compared }, frame);
	}

	/// The frames are lost for another reason.
	fn rest(&mut self, frame: u32, now: Instant) {
		let holds = self.rested.map_or(ANSWER, |rested| (rested * 2).min(LONGEST_ANSWER));
		self.rested = Some(holds);
		self.kept = None;
		tracing::info!(
			seconds = holds.as_secs(),
			"Sending the video packets more slowly does not help a client that loses frames: at full speed for a while"
		);
		self.enter(Phase::Rest { until: now + holds }, frame);
	}

	fn advance(&mut self, frame: u32, now: Instant) {
		match self.phase {
			Phase::Full if self.losing() => self.enter(Phase::Trial { since: now }, frame),
			Phase::Trial { since } => {
				let tried = now.saturating_duration_since(since);
				if self.lost_frames >= FRAMES && tried >= WITHIN {
					let (until, slow) = (now + tried, self.lost_frames);
					self.enter(Phase::Compare { until, slow }, frame);
				} else if tried >= TRIAL {
					self.keep(false, frame, now);
				}
			},
			Phase::Compare { slow, .. } if self.lost_frames >= slow.saturating_mul(FEWER) => {
				self.keep(true, frame, now);
			},
			Phase::Compare { until, .. } if now >= until => self.rest(frame, now),
			// The trial may have met a quiet moment of a lossy link.
			Phase::Slower { compared: false, .. } if self.losing() => {
				let until = now + WITHIN;
				self.enter(Phase::Compare { until, slow: FRAMES }, frame);
			},
			Phase::Slower { until, .. } | Phase::Rest { until } if now >= until => self.enter(Phase::Full, frame),
			_ => {},
		}
	}

	fn slower(&self) -> bool {
		matches!(self.phase, Phase::Trial { .. } | Phase::Slower { .. })
	}
}

impl LossPace {
	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub(in crate::session::stream::video) fn report(&self, status: &FrameFecStatus, now: Instant) {
		let received = u32::from(status.received_data_packets) + u32::from(status.received_parity_packets);
		// The client also reports a block that it could repair.
		if received >= u32::from(status.total_data_packets) {
			return;
		}
		let mut state = self.state();
		if status.frame_index < state.first_frame || state.last_frame == Some(status.frame_index) {
			return;
		}
		state.last_frame = Some(status.frame_index);
		state.lost_frames = state.lost_frames.saturating_add(1);
		if state.lost.len() == FRAMES as usize {
			state.lost.pop_front();
		}
		state.lost.push_back(now);
	}

	/// Whether `frame`, sent to `path` at `now`, goes at the slower pace.
	pub(super) fn slows(&self, path: Path, frame: u32, now: Instant) -> bool {
		let mut state = self.state();
		if state.path != Some(path) || frame < state.first_frame {
			// Another client or network, or a stream that counts its frames from 1 again.
			*state = State {
				path: Some(path),
				first_frame: frame,
				..State::default()
			};
		}
		state.advance(frame, now);
		state.slower()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const FPS: u32 = 60;

	/// A stream of 60 frames a second to one client, which may lose some of them.
	struct Stream {
		pace: LossPace,
		start: Instant,
		path: Path,
		frame: u32,
	}

	impl Stream {
		fn new() -> Self {
			Self {
				pace: LossPace::default(),
				start: Instant::now(),
				path: (AuthorizationGeneration::new(1), 0),
				frame: 0,
			}
		}

		/// Send frames for `seconds`. A slower frame is lost when `slow` divides its number, a fast
		/// one when `fast` does; 0 loses none. Returns how many were slower, and how many lost.
		fn run(&mut self, seconds: u32, slow: u32, fast: u32) -> (u32, u32) {
			(0..seconds * FPS).fold((0, 0), |(slower, lost), _| {
				let (s, l) = self.run_frame(slow, fast);
				(slower + s, lost + l)
			})
		}

		fn run_frame(&mut self, slow: u32, fast: u32) -> (u32, u32) {
			self.frame += 1;
			let now = self.start + Duration::from_secs(1) * self.frame / FPS;
			let slows = self.pace.slows(self.path, self.frame, now);
			let every = if slows { slow } else { fast };
			let lost = every > 0 && self.frame.is_multiple_of(every);
			if lost {
				self.pace.report(&report(self.frame, 60, 10), now);
			}
			(u32::from(slows), u32::from(lost))
		}
	}

	/// A report of a block with 100 data and 20 parity packets.
	fn report(frame_index: u32, received_data_packets: u16, received_parity_packets: u16) -> FrameFecStatus {
		FrameFecStatus {
			frame_index,
			total_data_packets: 100,
			total_parity_packets: 20,
			received_data_packets,
			received_parity_packets,
			..Default::default()
		}
	}

	#[test]
	fn single_lost_frames_and_repaired_ones_change_nothing() {
		let mut stream = Stream::new();
		// One frame every 1.5 seconds.
		assert_eq!(stream.run(60, 0, 90), (0, 40));
		stream.run(3, 0, 0);
		for _ in 0..3 {
			let now = stream.start + Duration::from_secs(63);
			// Repaired, and several blocks of one frame.
			stream.pace.report(&report(stream.frame, 90, 10), now);
			stream.pace.report(&report(stream.frame + 1, 60, 0), now);
		}
		assert_eq!(stream.run(1, 0, 0), (0, 0));
	}

	#[test]
	fn a_pace_that_helps_is_kept_longer_each_time_the_loss_comes_back() {
		let mut stream = Stream::new();
		let (slower, lost) = stream.run(600, 0, 5);
		// Three lost frames start each trial; the pace is kept 30, 60, 120, 240 and 480 seconds.
		assert_eq!(lost, 5 * FRAMES);
		assert!(slower > 598 * FPS, "{slower}");
	}

	#[test]
	fn a_pace_that_loses_fewer_frames_but_some_is_kept_too() {
		let mut stream = Stream::new();
		stream.run(5, 30, 5);
		assert_eq!(stream.run(28, 30, 5).0, 28 * FPS);
	}

	#[test]
	fn a_pace_that_does_not_help_is_dropped_and_rarely_tried_again() {
		let mut stream = Stream::new();
		assert_eq!(stream.run(5, 10, 10).0, 2 * FPS);
		assert_eq!(stream.run(28, 10, 10).0, 0);
		// Again after 30, 60, 120 and 240 seconds.
		assert!(stream.run(570, 10, 10).0 <= 4 * 2 * FPS);
	}

	#[test]
	fn a_link_that_loses_frames_at_any_pace_mostly_keeps_full_speed() {
		// Each frame has the same chance to be lost.
		for (per_minute, seed) in [(20, 1), (20, 2), (50, 3), (80, 4), (120, 5), (600, 6)] {
			let mut stream = Stream::new();
			let mut random = seed;
			let slower: u32 = (0..1800 * FPS)
				.map(|_| {
					random = u32::wrapping_add(u32::wrapping_mul(random, 1_664_525), 1_013_904_223);
					let every = u32::from((random >> 16) % (60 * FPS) < per_minute);
					stream.run_frame(every, every).0
				})
				.sum();
			assert!(slower < 1800 * FPS / 8, "{per_minute} lost a minute: {slower}");
		}
	}

	#[test]
	fn short_outages_mostly_keep_full_speed() {
		for seconds in [5, 10, 20, 60, 120, 300] {
			let mut stream = Stream::new();
			let slower: u32 = (0..3600 * FPS)
				.map(|frame| {
					let every = u32::from(frame % (seconds * FPS) < 4);
					stream.run_frame(every, every).0
				})
				.sum();
			assert!(slower < 3600 * FPS / 3, "every {seconds} seconds: {slower}");
		}
	}

	#[test]
	fn a_loss_that_ended_long_ago_counts_for_nothing() {
		let mut stream = Stream::new();
		for _ in 0..2 {
			// The second time is as short as the first.
			stream.run(3, 0, 5);
			assert_eq!(stream.run(35, 0, 0).0, 35 * FPS);
			assert!(stream.run(60, 0, 0).0 < FPS);
		}
	}

	#[test]
	fn another_client_or_network_starts_at_full_speed() {
		for path in [
			(AuthorizationGeneration::new(1), 0),
			(AuthorizationGeneration::new(1), 1),
			(AuthorizationGeneration::new(2), 0),
		] {
			let mut stream = Stream::new();
			stream.run(3, 0, 5);
			assert_eq!(stream.run(1, 0, 0).0, FPS);
			stream.path = path;
			// A new client's frames count from 1.
			stream.frame = 0;
			assert_eq!(stream.run(1, 0, 0).0, 0);
		}
	}

	#[test]
	fn the_pace_leaves_room_above_the_stream_and_in_small_buffers() {
		let slow = |wire_bps| {
			let pace = SlowPace::for_stream(wire_bps, 1408);
			(pace.burst_bps, pace.datagrams)
		};
		assert_eq!(slow(150_000_000), (225_000_000, 4));
		assert_eq!(slow(50_000_000), (75_000_000, 1));
		assert_eq!(slow(10_000_000), (FLOOR_BPS, 1));
		assert_eq!(slow(2_000_000_000).1, 66);
	}
}
