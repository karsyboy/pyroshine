//! Slows video packets down for a client that loses frames to their bursts.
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
//! PyroWave's frames are sent at the speed of the link, not at a multiple of the bitrate, so for
//! them the slower pace comes from the loss itself. Once the buffer in front of a slow hop is
//! full, that hop passes on what it can carry and drops the rest: the share of a FEC block that
//! arrives, times the pace, is the hop's speed. A frame sent just below that is not much later
//! than one that fills the hop, and the size of the buffer and the bitrate do not matter.
//!
//! The other codecs' frames go at the speed of the link too when both of its ends are known. A few
//! lost frames end that for a while: they then go at their multiple of the bitrate, and all of the
//! above starts from there, as if the link were unknown.
//!
//! After an idea of upstream Moonshine (c6025cc2).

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

/// A PyroWave block counts as lost to a burst, also when parity repaired it, when it misses at
/// least one packet in this many from the first missing one on. A hop that loses fewer carries
/// nearly the pace.
const MISSING_ONE_IN: u32 = 10;
/// It must also miss this many. Random loss seldom takes as many so close together, and parity
/// repairs it without delay.
const MISSING: u16 = 8;
/// A PyroWave frame then goes at this many tenths of what the slowest hop seems to carry: that is
/// a little too much while its buffer still fills, and other traffic needs room as well.
const CARRIED_TENTHS: u64 = 9;
/// How often a trial goes on at a still slower pace because PyroWave frames are lost at it too.
const STEPS: u8 = 3;

/// Frames of H.264, HEVC or AV1 leave at the link's pace until [`FRAMES`] are lost within this time.
/// A wired link loses next to none, and a hop that loses only the largest ones may do so rarely.
const LINK_WITHIN: Duration = Duration::from_secs(600);
/// A frame with a block that misses this many packets counts there too, also when parity repaired it:
/// a larger frame, or less parity, and it is lost.
const LINK_MISSING: u16 = 3;
/// So does a second in which one datagram in this many does not arrive, by the client's arrival
/// reports. The FEC reports leave out parity that a block completed without, which is what a
/// buffer that is a little too small drops of each frame. The controller of the bitrate stops
/// raising it at twice this loss.
const LINK_MISSING_ONE_IN: usize = 100;

/// The client that a verdict is about, and how often it changed its address.
pub(super) type Path = (AuthorizationGeneration, u32);

/// How fast a frame of H.264, HEVC or AV1 leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pace {
	/// At the share of the link that both ends report.
	Link,
	/// At a multiple of the bitrate.
	Usual,
	/// At [`SlowPace`].
	Slower,
}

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
	/// The pace of the last PyroWave frame at full speed; 0 with the other codecs, whose slower
	/// pace is [`SlowPace`].
	full_bps: u64,
	/// The slower pace of PyroWave frames.
	pace_bps: u64,
	/// What the slowest hop seemed to carry when each of the frames in `lost` passed it.
	carried: VecDeque<u64>,
	/// How often [`Self::pace_bps`] was lowered since the last frame at full speed.
	steps: u8,
	/// Since when the usual pace has replaced [`Pace::Link`], and how long it must do without loss
	/// before the link's is tried again.
	link_rest: Option<(Instant, Duration)>,
	/// The last frame left at [`Pace::Link`].
	at_link: bool,
	/// Since when arrival reports are added up for [`LINK_MISSING_ONE_IN`], and the datagrams that
	/// were missing and all that they count.
	missing: Option<(Instant, usize, usize)>,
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
		self.carried.clear();
	}

	fn lost_at(&mut self, now: Instant) {
		self.lost_frames = self.lost_frames.saturating_add(1);
		if self.lost.len() == FRAMES as usize {
			self.lost.pop_front();
		}
		self.lost.push_back(now);
	}

	fn losing(&self) -> bool {
		self.lost.len() == FRAMES as usize && self.lost[self.lost.len() - 1] - self.lost[0] <= WITHIN
	}

	/// The same loss as before the slower pace, whose answer has just ended: for PyroWave a single
	/// lost frame brings that pace back.
	fn losing_again(&self, now: Instant) -> bool {
		let recent = |(ended, _)| now.saturating_duration_since(ended) <= ANSWER;
		self.full_bps > 0 && !self.lost.is_empty() && self.kept.is_some_and(recent)
	}

	/// Lower the pace of PyroWave frames to what the lost ones say; `false` if that changes nothing.
	fn step_down(&mut self) -> bool {
		let mut carried: Vec<u64> = self.carried.iter().copied().collect();
		carried.sort_unstable();
		let Some(middle) = carried.get(carried.len() / 2) else {
			return false;
		};
		let pace = middle / 10 * CARRIED_TENTHS;
		if self.steps == STEPS || pace >= self.pace_bps {
			return false;
		}
		self.pace_bps = pace;
		self.steps += 1;
		true
	}

	/// How much a PyroWave block says that the slowest hop carries, if it misses enough packets
	/// to tell.
	fn carried(&self, status: &FrameFecStatus) -> Option<u64> {
		let received = status
			.received_data_packets
			.saturating_add(status.received_parity_packets);
		let seen = received.saturating_add(status.missing_packets_before_highest);
		let sent = if received < status.total_data_packets {
			status.total_data_packets.saturating_add(status.total_parity_packets)
		} else {
			// Reported when enough had arrived to repair it, with the rest still on the way.
			seen
		};
		// Up to the first missing packet, the buffer still took what the hop did not pass on.
		let first = status
			.highest_received_sequence_number
			.wrapping_sub(seen)
			.wrapping_add(1);
		let before = status.next_contiguous_sequence_number.wrapping_sub(first);
		let before = if before <= received { before } else { 0 };
		let (missing, sent) = (sent.saturating_sub(received), sent.saturating_sub(before));
		if missing < MISSING || u32::from(missing) * MISSING_ONE_IN < u32::from(sent) {
			return None;
		}
		let pace = if self.slower() { self.pace_bps } else { self.full_bps };
		Some(pace / u64::from(sent) * u64::from(sent - missing))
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
			pace_mbps = (self.full_bps > 0).then_some(self.pace_bps / 1_000_000),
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
		let too_fast = matches!(self.phase, Phase::Trial { .. } | Phase::Slower { compared: true, .. });
		if too_fast && self.losing() && self.step_down() {
			self.enter(Phase::Trial { since: now }, frame);
			return;
		}
		match self.phase {
			Phase::Full if self.losing() || self.losing_again(now) => {
				self.steps = 0;
				if !self.losing_again(now) {
					self.pace_bps = u64::MAX;
					self.step_down();
				}
				self.enter(Phase::Trial { since: now }, frame);
			},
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
			Phase::Slower { until, .. } | Phase::Rest { until } if now >= until => {
				self.enter(Phase::Full, frame);
				if let Some((since, _)) = &mut self.link_rest {
					*since = now;
				}
			},
			_ => {},
		}
	}

	/// Whether a frame may leave at the link's pace: not after it lost some.
	fn at_link_pace(&mut self, frame: u32, now: Instant) -> bool {
		let rests = |(since, holds)| now.saturating_duration_since(since) < holds;
		if self.phase != Phase::Full || self.link_rest.is_some_and(rests) {
			return false;
		}
		if self.lost.len() < FRAMES as usize || self.lost[self.lost.len() - 1] - self.lost[0] > LINK_WITHIN {
			return true;
		}
		let holds = self
			.link_rest
			.map_or(ANSWER, |(_, held)| (held * 2).min(LONGEST_ANSWER));
		self.link_rest = Some((now, holds));
		tracing::info!(
			seconds = holds.as_secs(),
			"The client loses frames sent at the speed of its link: sending them more slowly for a while"
		);
		self.enter(Phase::Full, frame);
		false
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
		let mut state = self.state();
		if status.frame_index < state.first_frame {
			return;
		}
		let again = state.last_frame == Some(status.frame_index);
		if state.full_bps > 0 {
			let Some(carried) = state.carried(status) else {
				return;
			};
			match state.carried.back_mut() {
				// The later blocks of a frame meet a fuller buffer.
				Some(least) if again => *least = carried.min(*least),
				_ => state.carried.push_back(carried),
			}
			if state.carried.len() > FRAMES as usize {
				state.carried.pop_front();
			}
		} else if received >= u32::from(status.total_data_packets)
			&& !(state.at_link && status.missing_packets_before_highest >= LINK_MISSING)
		{
			// The client also reports a block that it could repair.
			return;
		}
		if again {
			return;
		}
		state.last_frame = Some(status.frame_index);
		state.lost_at(now);
	}

	/// The client's arrival report misses `lost` of `counted` datagrams.
	pub(in crate::session::stream::video) fn missing(&self, lost: usize, counted: usize, now: Instant) {
		let mut state = self.state();
		if !state.at_link {
			state.missing = None;
			return;
		}
		let (since, before, all) = state.missing.unwrap_or((now, 0, 0));
		let (lost, counted) = (before + lost, all + counted);
		if now.saturating_duration_since(since) < Duration::from_secs(1) {
			state.missing = Some((since, lost, counted));
			return;
		}
		state.missing = None;
		if lost >= usize::from(LINK_MISSING) && lost * LINK_MISSING_ONE_IN >= counted {
			state.lost_at(now);
		}
	}

	/// Whether `frame`, sent to `path` at `now`, goes at the slower pace.
	pub(super) fn slows(&self, path: Path, frame: u32, now: Instant) -> bool {
		self.pace(path, frame, now, false) == Pace::Slower
	}

	/// How fast `frame` goes to `path` at `now`; `link` if that may be at the link's pace.
	pub(super) fn pace(&self, path: Path, frame: u32, now: Instant, link: bool) -> Pace {
		let mut state = self.state();
		if state.path != Some(path) || frame < state.first_frame {
			// Another client or network, or a stream that counts its frames from 1 again.
			*state = State {
				path: Some(path),
				first_frame: frame,
				..State::default()
			};
		}
		state.at_link = link && state.at_link_pace(frame, now);
		if state.at_link {
			return Pace::Link;
		}
		state.advance(frame, now);
		if state.slower() { Pace::Slower } else { Pace::Usual }
	}

	/// The pace that PyroWave's `frame`, sent to `path` at `now`, must not exceed.
	pub(super) fn limit(&self, path: Path, frame: u32, now: Instant) -> Option<u64> {
		self.slows(path, frame, now).then(|| self.state().pace_bps)
	}

	/// A PyroWave frame was sent at `pace_bps`, without a [`Self::limit`].
	pub(super) fn sent(&self, pace_bps: u64) {
		self.state().full_bps = pace_bps;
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

		/// Send frames for `seconds` between two known ends. Each frame whose number `lost_at`
		/// accepts for its pace is lost. Returns how many went at each pace, and how many were lost.
		fn run_linked(&mut self, seconds: u32, lost_at: impl Fn(Pace, u32) -> bool) -> ([u32; 3], u32) {
			let (mut paces, mut lost) = ([0; 3], 0);
			for _ in 0..seconds * FPS {
				self.frame += 1;
				let now = self.start + Duration::from_secs(1) * self.frame / FPS;
				let pace = self.pace.pace(self.path, self.frame, now, true);
				paces[pace as usize] += 1;
				if lost_at(pace, self.frame) {
					lost += 1;
					self.pace.report(&report(self.frame, 60, 10), now);
				}
			}
			(paces, lost)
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
	fn a_link_that_carries_its_pace_keeps_it() {
		// A frame lost now and then has another reason.
		let mut stream = Stream::new();
		assert_eq!(
			stream.run_linked(3600, |_, frame| frame.is_multiple_of(6 * 60 * FPS)),
			([3600 * FPS, 0, 0], 10)
		);
	}

	#[test]
	fn a_link_that_loses_frames_at_its_pace_gets_the_usual_one() {
		// A hop behind the link loses every frame, one in five, or only the largest, every 12 seconds.
		for every in [1, 5, 12 * FPS] {
			let mut stream = Stream::new();
			let ([link, _, slower], lost) =
				stream.run_linked(3600, |pace, frame| pace == Pace::Link && frame.is_multiple_of(every));
			// Tried again after 30, 60, 120, 240, 480 and then always 600 seconds.
			assert!((9 * FRAMES..=10 * FRAMES).contains(&lost), "{every}: {lost}");
			assert_eq!(slower, 0);
			assert!(link <= lost * every, "{every}: {link}");
		}
	}

	#[test]
	fn gaps_that_parity_repairs_end_the_link_pace_but_not_the_usual_one() {
		for (link, paces) in [(true, [3, 57, 0]), (false, [0, 60, 0])] {
			let mut stream = Stream::new();
			stream.run_linked(1, |_, _| false);
			let mut counts = [0; 3];
			for _ in 0..FPS {
				stream.frame += 1;
				let now = stream.start + Duration::from_secs(1) * stream.frame / FPS;
				counts[stream.pace.pace(stream.path, stream.frame, now, link) as usize] += 1;
				for (number, missing) in [(stream.frame, LINK_MISSING), (stream.frame + 1, 1)] {
					let status = FrameFecStatus {
						missing_packets_before_highest: missing,
						..report(number, 100 - missing, missing)
					};
					stream.pace.report(&status, now);
				}
			}
			assert_eq!(counts, paces, "{link}");
		}
	}

	/// The arrival reports come ten times a second.
	#[test]
	fn missing_parity_ends_the_link_pace_when_the_client_reports_every_datagram() {
		// Lost of 1,000 datagrams while a frame goes at the link's pace, and how long that lasts.
		for (lost, seconds) in [(20, Some(3)), (10, Some(3)), (9, None), (1, None), (0, None)] {
			let mut stream = Stream::new();
			let mut linked = 0;
			for _ in 0..20 * FPS {
				stream.frame += 1;
				let now = stream.start + Duration::from_secs(1) * stream.frame / FPS;
				let pace = stream.pace.pace(stream.path, stream.frame, now, true);
				linked += u32::from(pace == Pace::Link);
				if stream.frame.is_multiple_of(FPS / 10) {
					let lost = if pace == Pace::Link { lost } else { 0 };
					stream.pace.missing(lost, 1000, now);
				}
			}
			match seconds {
				Some(seconds) => assert!(linked.abs_diff(seconds * FPS) < FPS, "{lost}: {linked}"),
				None => assert_eq!(linked, 20 * FPS, "{lost}"),
			}
		}
		// The usual pace has its own rules.
		let stream = Stream::new();
		for frame in 1..=600 {
			let now = stream.start + Duration::from_millis(100) * frame;
			assert_eq!(stream.pace.pace(stream.path, frame, now, false), Pace::Usual);
			stream.pace.missing(50, 1000, now);
		}
	}

	#[test]
	fn a_link_that_loses_frames_at_the_usual_pace_too_gets_the_slower_one() {
		let mut stream = Stream::new();
		let ([link, usual, slower], lost) =
			stream.run_linked(3600, |pace, frame| pace != Pace::Slower && frame.is_multiple_of(5));
		// Three frames at the link's pace, once, and then as without a known link.
		let mut unknown = Stream::new();
		let (unknown_slower, unknown_lost) = unknown.run(3600, 0, 5);
		assert_eq!(lost, unknown_lost + FRAMES);
		assert_eq!(link, 5 * FRAMES);
		assert!(usual < 200, "{usual}");
		assert!(slower.abs_diff(unknown_slower) < FPS, "{slower} {unknown_slower}");
	}

	#[test]
	fn a_link_that_loses_frames_at_any_pace_loses_no_more_than_an_unknown_one() {
		let mut stream = Stream::new();
		let ([link, ..], _) = stream.run_linked(3600, |_, frame| frame.is_multiple_of(10));
		assert!(link < 60 * FPS, "{link}");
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

	/// PyroWave frames of `blocks` FEC blocks (190 data and 38 parity packets) at 60 frames a
	/// second, which leave at 2 Gb/s and pass a slower hop that can hold `buffer` packets.
	struct PyroWave {
		pace: LossPace,
		start: Instant,
		frame: u32,
		blocks: u8,
		hop_bps: u64,
		buffer: f64,
		/// The chance of a packet to be lost anywhere else.
		random_loss: f64,
		random: u64,
		/// Every so many seconds, four frames lose this many packets in a row in each block.
		gaps: (u32, u16),
	}

	const FAST_BPS: u64 = 2_000_000_000;

	impl PyroWave {
		fn new(blocks: u8, hop_bps: u64, buffer: f64) -> Self {
			Self {
				pace: LossPace::default(),
				start: Instant::now(),
				frame: 0,
				blocks,
				hop_bps,
				buffer,
				random_loss: 0.0,
				random: 1,
				gaps: (1, 0),
			}
		}

		/// Returns the frames that were slower, those that lost packets to the hop, and the
		/// last pace.
		fn run(&mut self, seconds: u32) -> (u32, u32, u64) {
			let (mut slower, mut lost, mut pace) = (0, 0, 0);
			for _ in 0..seconds * FPS {
				self.frame += 1;
				let now = self.start + Duration::from_secs(1) * self.frame / FPS;
				let limit = self.pace.limit((AuthorizationGeneration::new(1), 0), self.frame, now);
				pace = limit.unwrap_or(FAST_BPS);
				slower += u32::from(limit.is_some());
				if limit.is_none() {
					self.pace.sent(FAST_BPS);
				}
				lost += u32::from(self.send(pace, now));
			}
			(slower, lost, pace)
		}

		fn send(&mut self, pace: u64, now: Instant) -> bool {
			let leaves = self.hop_bps as f64 / pace as f64;
			let (mut queued, mut overflowed) = (0.0_f64, false);
			let gap = if self.frame % (self.gaps.0 * FPS) < 4 {
				self.gaps.1
			} else {
				0
			};
			for block_index in 0..self.blocks {
				let (mut received, mut first_missing) = (0_u16, None);
				for index in 0..228 {
					queued = (queued - leaves).max(0.0);
					self.random = self
						.random
						.wrapping_mul(6_364_136_223_846_793_005)
						.wrapping_add(1_442_695_040_888_963_407);
					let fits = queued + 1.0 <= self.buffer;
					overflowed |= !fits;
					queued += f64::from(u8::from(fits));
					let gone = (100..100 + gap).contains(&index);
					if fits && !gone && (self.random >> 33) as f64 / f64::from(1_u32 << 31) >= self.random_loss {
						received += 1;
					} else {
						first_missing.get_or_insert(index);
					}
				}
				// A block is reported once enough arrived to repair it, or else when the next begins.
				let missing = 228 - received;
				let repaired = received >= 190;
				let status = FrameFecStatus {
					frame_index: self.frame,
					total_data_packets: 190,
					total_parity_packets: 38,
					received_data_packets: if repaired { 190 - missing } else { received },
					received_parity_packets: if repaired { missing } else { 0 },
					missing_packets_before_highest: missing,
					next_contiguous_sequence_number: first_missing.unwrap_or(228),
					highest_received_sequence_number: 227,
					block_index,
					block_count: self.blocks,
					..Default::default()
				};
				if missing > 0 {
					self.pace.report(&status, now);
				}
			}
			overflowed
		}
	}

	#[test]
	fn pyrowave_goes_just_below_what_the_slowest_hop_carries() {
		for (blocks, hop_bps) in [
			(2, 1_000_000_000),
			(4, 1_000_000_000),
			(4, 700_000_000),
			(2, 400_000_000),
		] {
			for buffer in [24.0, 85.0, 170.0, 340.0] {
				let mut stream = PyroWave::new(blocks, hop_bps, buffer);
				let (_, lost, pace) = stream.run(30);
				if lost == 0 {
					// The buffer holds the whole rest of each frame.
					assert_eq!(pace, FAST_BPS);
					continue;
				}
				assert!(lost <= 2 * FRAMES, "{hop_bps} with {buffer}: {lost}");
				let share = pace as f64 / hop_bps as f64;
				assert!((0.8..1.35).contains(&share), "{hop_bps} with {buffer}: {pace}");
			}
		}
	}

	#[test]
	fn pyrowave_loses_one_frame_when_an_answer_ends() {
		let mut stream = PyroWave::new(2, 1_000_000_000, 85.0);
		let (_, first, pace) = stream.run(20);
		assert_eq!(first, FRAMES);
		// One frame says less about the hop than the three did.
		stream.random_loss = 0.02;
		// The answers hold 30, 60, 120, 240, 480 and then always 600 seconds.
		let (slower, lost, last) = stream.run(3600);
		assert_eq!(last, pace);
		assert_eq!(lost, 9);
		assert_eq!(slower, 3600 * FPS - lost);
	}

	#[test]
	fn pyrowave_keeps_its_pace_when_packets_are_lost_at_random() {
		for random_loss in [0.005, 0.02, 0.03] {
			let mut stream = PyroWave::new(4, 10_000_000_000, 1000.0);
			stream.random_loss = random_loss;
			assert_eq!(stream.run(120).0, 0, "{random_loss}");
		}
	}

	#[test]
	fn a_link_that_loses_much_at_any_pace_keeps_pyrowaves_pace_mostly() {
		let mut stream = PyroWave::new(1, 10_000_000_000, 1000.0);
		stream.random_loss = 0.3;
		let slower = stream.run(1800).0;
		assert!(slower < 1800 * FPS / 20, "{slower}");
	}

	#[test]
	fn short_gaps_mostly_leave_pyrowaves_pace_alone() {
		for seconds in [5, 60] {
			let mut stream = PyroWave::new(1, 10_000_000_000, 1000.0);
			stream.gaps = (seconds, 60);
			let slower = stream.run(3600).0;
			assert!(slower < 3600 * FPS / 3, "every {seconds} seconds: {slower}");
		}
	}
}
