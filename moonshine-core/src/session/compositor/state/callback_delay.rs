//! Late frame callbacks (`[compositor] late_frame_callbacks`): when a game may
//! draw its next frame so that it is finished just before its capture.
//!
//! Sent right after a capture, the callbacks of a game with time to spare
//! produce a frame that then waits for the next capture, with the input the
//! game read that much too early. This learns how long the game takes from the
//! callbacks to a finished (latched) frame and holds the callbacks back by the
//! time that is left over.
//!
//! A frame that misses its capture costs a whole interval, more than the wait
//! it saves, so the delay is offered only after a run of frames in time, and
//! ends with the first one that is not. The longest render time of at least
//! that whole run is what the delay leaves room for. A late frame doubles the
//! run, so a long frame that comes back now and then ends up inside it and is
//! allowed for. A game that draws nothing for a while (a pause, a loading
//! screen) only has to prove itself again.

use std::time::{Duration, Instant};

use smithay::desktop::Window;

/// Frames in time before callbacks are held back.
const PROVEN_FRAMES: u32 = 120;
/// Longest run asked for after repeated late frames.
const PROVEN_FRAMES_MAX: u32 = PROVEN_FRAMES * 16;
/// Kept free before the capture, besides an eighth of the interval.
const MARGIN: Duration = Duration::from_millis(1);
/// A frame that took longer was not being rendered all the time.
const PAUSE: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub(super) struct CallbackDelay {
	enabled: bool,
	/// The game the rest was learned from.
	game: Option<Window>,
	/// When the callbacks went out that the game has not answered yet.
	sent_at: Option<Instant>,
	/// The game answered them with a frame since the last capture opportunity.
	answered: bool,
	/// A delayed frame was not there for its capture. Whether it is late or the
	/// game paused shows when it comes.
	missed: bool,
	/// Frames in time in a row, up to `needed`.
	proven: u32,
	needed: u32,
	/// Longest callback-to-latch time of the current and of the last block of
	/// `needed` frames.
	longest: [Duration; 2],
	/// Frames in the current block.
	block: u32,
}

impl CallbackDelay {
	pub(super) fn new(enabled: bool) -> Self {
		Self {
			enabled,
			game: None,
			sent_at: None,
			answered: false,
			missed: false,
			proven: 0,
			needed: PROVEN_FRAMES,
			longest: [Duration::ZERO; 2],
			block: 0,
		}
	}

	pub(super) fn enabled(&self) -> bool {
		self.enabled
	}

	/// The focused game; another one starts from nothing.
	pub(super) fn follow(&mut self, game: Option<&Window>) {
		if self.game.as_ref() != game {
			self.reset();
			self.game = game.cloned();
		}
	}

	/// Forget what was learned.
	pub(super) fn reset(&mut self) {
		*self = Self::new(self.enabled);
	}

	/// The callbacks went out. A game still busy with the last ones gets no new
	/// ones, and its frame counts from those.
	pub(super) fn sent(&mut self, now: Instant) {
		self.sent_at.get_or_insert(now);
	}

	/// The game's next frame is finished.
	pub(super) fn latched(&mut self, now: Instant) {
		let Some(sent_at) = self.sent_at.take() else {
			return;
		};
		self.answered = true;
		let took = now.saturating_duration_since(sent_at);
		let missed = std::mem::take(&mut self.missed);
		if took >= PAUSE {
			return;
		}
		self.longest[0] = self.longest[0].max(took);
		self.block += 1;
		if missed {
			self.back_off();
		}
		if self.block >= self.needed {
			self.block = 0;
			self.longest = [Duration::ZERO, self.longest[0]];
		}
	}

	/// A capture opportunity. `held` tells whether a frame that is there had to
	/// wait for it: always at a refresh tick, and under VRR pacing when the rate
	/// limit or the locked grid held the flip.
	pub(super) fn capture_opportunity(&mut self, held: bool) {
		let delaying = self.delaying();
		if std::mem::take(&mut self.answered) {
			if held {
				self.proven = (self.proven + 1).min(self.needed);
				if !delaying && self.delaying() {
					tracing::debug!(
						longest_us = self.longest().as_micros() as u64,
						frames = self.needed,
						"Holding back the game's frame callbacks"
					);
				}
				return;
			}
			if delaying {
				self.back_off();
			}
		} else {
			self.missed |= delaying;
		}
		self.proven = 0;
	}

	/// A frame came late although the delay left it the longest time known.
	fn back_off(&mut self) {
		self.needed = (self.needed * 2).min(PROVEN_FRAMES_MAX);
		tracing::debug!(
			longest_us = self.longest().as_micros() as u64,
			frames_needed = self.needed,
			"A game frame came late; sending its callbacks at once again"
		);
	}

	fn longest(&self) -> Duration {
		self.longest[0].max(self.longest[1])
	}

	/// The game proved it has time to spare.
	pub(super) fn delaying(&self) -> bool {
		self.enabled && self.proven >= self.needed
	}

	/// How long after `now` the callbacks go out for a capture at `deadline`,
	/// one `interval` after the last. At most three quarters of an interval.
	pub(super) fn delay(&self, now: Instant, deadline: Instant, interval: Duration) -> Duration {
		if !self.delaying() {
			return Duration::ZERO;
		}
		let reserved = self.longest() + MARGIN + interval / 8;
		deadline
			.saturating_duration_since(now)
			.saturating_sub(reserved)
			.min(interval * 3 / 4)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const INTERVAL: Duration = Duration::from_micros(16_667);
	const MS: Duration = Duration::from_millis(1);

	/// A game on refresh ticks that starts a frame at every callback it gets and
	/// needs `render(frame)` for it.
	struct Game {
		delay: CallbackDelay,
		tick: Instant,
		frame: u32,
		/// The frame being rendered is finished then.
		finishes: Option<Instant>,
		/// Captures without a new frame.
		lost: u32,
		/// How long the last frame lay finished before its capture.
		wait: Duration,
	}

	impl Game {
		fn new() -> Self {
			Self {
				delay: CallbackDelay::new(true),
				tick: Instant::now(),
				frame: 0,
				finishes: None,
				lost: 0,
				wait: Duration::ZERO,
			}
		}

		fn play(&mut self, ticks: u32, render: impl Fn(u32) -> Duration) -> &mut Self {
			for _ in 0..ticks {
				if self.finishes.is_none() {
					let sent = self.tick + self.delay.delay(self.tick, self.tick + INTERVAL, INTERVAL);
					self.delay.sent(sent);
					self.finishes = Some(sent + render(self.frame));
					self.frame += 1;
				} else {
					// It asked for no callback; the compositor cannot tell.
					self.delay.sent(self.tick);
				}
				self.tick += INTERVAL;
				if let Some(at) = self.finishes.filter(|at| *at <= self.tick) {
					self.delay.latched(at);
					self.wait = self.tick - at;
					self.finishes = None;
				} else {
					self.lost += 1;
				}
				self.delay.capture_opportunity(true);
			}
			self
		}
	}

	#[test]
	fn a_steady_game_finishes_just_before_its_capture() {
		let mut game = Game::new();
		game.play(PROVEN_FRAMES, |_| 4 * MS);
		assert_eq!(game.wait, INTERVAL - 4 * MS, "not held back while it proves itself");
		game.play(100, |_| 4 * MS);
		assert_eq!((game.lost, game.wait), (0, MARGIN + INTERVAL / 8));
	}

	#[test]
	fn callbacks_are_never_held_by_default_or_for_a_game_without_time_to_spare() {
		let mut off = Game::new();
		off.delay = CallbackDelay::new(false);
		off.play(400, |_| MS);
		assert_eq!(off.wait, INTERVAL - MS);
		for render in [15 * MS, 18 * MS] {
			let mut busy = Game::new();
			busy.play(400, |_| render);
			assert_eq!(
				busy.delay.delay(busy.tick, busy.tick + INTERVAL, INTERVAL),
				Duration::ZERO
			);
		}
	}

	/// 12 ms fit into the slot without the delay, so a game that needs them now
	/// and then must not lose frames to it: the long frame was there in the run
	/// that proved the game, however long ago, and the delay leaves room for it.
	#[test]
	fn a_rare_long_frame_seen_before_is_not_lost() {
		let every = |n: u32| move |frame: u32| if frame % n == n - 1 { 12 * MS } else { 4 * MS };
		for n in [45, 100, PROVEN_FRAMES] {
			assert_eq!(Game::new().play(20_000, every(n)).lost, 0, "every {n} frames");
		}
		// A rarer one costs one frame per doubling until the run contains it.
		assert_eq!(Game::new().play(100_000, every(1_000)).lost, 4);
	}

	#[test]
	fn a_late_frame_ends_the_delay_is_remembered_and_doubles_the_run() {
		let mut game = Game::new();
		game.play(PROVEN_FRAMES + 10, |_| 4 * MS);
		let frame = game.frame;
		game.play(2, |f| if f == frame { 13 * MS } else { 4 * MS });
		assert_eq!((game.lost, game.delay.needed), (1, PROVEN_FRAMES * 2));
		assert_eq!(game.delay.longest(), 13 * MS, "counted from its own callbacks");
		game.play(PROVEN_FRAMES * 2 - 2, |_| 4 * MS);
		assert_eq!(game.wait, INTERVAL - 4 * MS, "not held back again yet");
		game.play(5, |_| 4 * MS);
		assert_eq!(game.lost, 1);
		assert!(game.wait < INTERVAL - 4 * MS, "held back again");
		assert!(game.wait >= 9 * MS, "with room for the long frame");
	}

	/// Neither pauses nor loading screens say anything about how long a frame
	/// takes: the game only proves itself again.
	#[test]
	fn a_pause_costs_no_more_than_a_new_run() {
		let mut game = Game::new();
		for _ in 0..10 {
			game.play(PROVEN_FRAMES + 5, |_| 4 * MS);
			assert_eq!(game.delay.needed, PROVEN_FRAMES);
			assert_eq!(game.wait, MARGIN + INTERVAL / 8);
			let frame = game.frame;
			game.play(121, |f| if f == frame { 120 * INTERVAL } else { 4 * MS });
			assert_eq!(game.delay.longest(), 4 * MS);
			assert!(!game.delay.delaying());
		}
	}

	#[test]
	fn the_delay_is_bounded() {
		let mut game = Game::new();
		game.play(200, |_| Duration::ZERO);
		let now = game.tick;
		assert_eq!(game.delay.delay(now, now + INTERVAL, INTERVAL), INTERVAL * 3 / 4);
		assert_eq!(game.delay.delay(now, now, INTERVAL), Duration::ZERO);
	}
}
