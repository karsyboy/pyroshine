//! The frame rate the content has, for the encoder's budget of each frame.
//!
//! The encoder gives each frame its bitrate divided by the frame rate it was made for, with a
//! buffer of one frame. Frames come only when the picture changes, so a 30 FPS game in a 60 FPS
//! stream would get half of the stream's bitrate. [`ContentRate`] counts the frames of each second
//! and says which rate to budget for, at least half of the stream's, so a frame takes at most
//! twice its share.
//!
//! From upstream Moonshine (ab0f08b1), with two changes. Frames can also be few because the
//! network cannot take more: larger frames would make that worse, so such a second counts as the
//! stream's own rate ([`ContentRate::limited`]). And when frames suddenly come faster than the
//! encoder budgets for, it goes back at once, not at the end of the second.

use std::time::{Duration, Instant};

/// How long each count of frames lasts.
const WINDOW: Duration = Duration::from_secs(1);
/// The rate to budget for is at least the stream's divided by this.
const MAX_STRETCH: u32 = 2;
/// A rate that differs by less than this share is not worth a change.
const HYSTERESIS: f64 = 0.1;
/// This many frames in a row that come clearly faster than budgeted end a stretched budget.
const FASTER_FRAMES: u32 = 3;

pub(super) struct ContentRate {
	/// The stream's frame rate, in mHz.
	stream_mhz: u32,
	/// The rate the encoder budgets for now, in mHz.
	budget_mhz: u32,
	window_start: Instant,
	last_frame: Instant,
	frames: u32,
	faster: u32,
	limited: bool,
}

impl ContentRate {
	/// For an encoder made for `fps` frames a second.
	pub(super) fn new(fps: u32, now: Instant) -> Self {
		let stream_mhz = fps.max(1).saturating_mul(1000);
		Self {
			stream_mhz,
			budget_mhz: stream_mhz,
			window_start: now,
			last_frame: now,
			frames: 0,
			faster: 0,
			limited: false,
		}
	}

	/// The pipeline or the network held frames back, so their number does not tell the content's rate.
	pub(super) fn limited(&mut self) {
		self.limited = true;
	}

	/// Start counting again, for a client that comes back. Returns the rate to budget for when it
	/// changed.
	pub(super) fn restart(&mut self, now: Instant) -> Option<u32> {
		self.begin_window(now);
		self.last_frame = now;
		self.budget(self.stream_mhz)
	}

	/// A frame went to the encoder at `now`. Returns the rate, in mHz, to budget for from the next
	/// one on, when it changed.
	pub(super) fn frame(&mut self, now: Instant) -> Option<u32> {
		let gap = now.saturating_duration_since(self.last_frame);
		self.last_frame = now;
		self.frames += 1;
		if self.budget_mhz < self.stream_mhz {
			let budgeted = Duration::from_secs_f64(1000.0 / f64::from(self.budget_mhz));
			self.faster = if gap < budgeted.mul_f64(0.75) {
				self.faster + 1
			} else {
				0
			};
			if self.faster >= FASTER_FRAMES {
				self.begin_window(now);
				return self.budget(self.stream_mhz);
			}
		}
		let elapsed = now.saturating_duration_since(self.window_start);
		if elapsed < WINDOW {
			return None;
		}
		let measured = (f64::from(self.frames) * 1000.0 / elapsed.as_secs_f64()).round() as u32;
		let limited = self.limited;
		self.begin_window(now);
		let mut rate = measured.clamp(self.stream_mhz / MAX_STRETCH, self.stream_mhz);
		// Near the stream's own rate, the encoder goes back to it exactly.
		if limited || f64::from(rate) >= (1.0 - HYSTERESIS) * f64::from(self.stream_mhz) {
			rate = self.stream_mhz;
		}
		let change = (f64::from(rate) - f64::from(self.budget_mhz)).abs() / f64::from(self.budget_mhz);
		if change < HYSTERESIS && rate != self.stream_mhz {
			return None;
		}
		self.budget(rate)
	}

	fn begin_window(&mut self, now: Instant) {
		self.window_start = now;
		self.frames = 0;
		self.faster = 0;
		self.limited = false;
	}

	fn budget(&mut self, rate: u32) -> Option<u32> {
		(std::mem::replace(&mut self.budget_mhz, rate) != rate).then_some(rate)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Frames at `hz` for `seconds` from `start`; every rate set.
	fn feed(rate: &mut ContentRate, start: Instant, hz: f64, seconds: f64) -> Vec<u32> {
		(1..=(hz * seconds) as u32)
			.filter_map(|i| rate.frame(start + Duration::from_secs_f64(f64::from(i) / hz)))
			.collect()
	}

	#[test]
	fn content_near_the_stream_rate_changes_nothing() {
		let start = Instant::now();
		for hz in [60.0, 56.0] {
			assert!(feed(&mut ContentRate::new(60, start), start, hz, 5.0).is_empty());
		}
	}

	#[test]
	fn content_at_half_the_rate_gets_twice_the_budget() {
		let start = Instant::now();
		let set = feed(&mut ContentRate::new(60, start), start, 30.0, 3.0);
		assert!((30_000..=31_000).contains(set.last().unwrap()), "{set:?}");
	}

	#[test]
	fn a_quiet_screen_gets_at_most_twice_the_budget() {
		let start = Instant::now();
		assert_eq!(feed(&mut ContentRate::new(60, start), start, 5.0, 4.0), [30_000]);
	}

	#[test]
	fn faster_content_ends_the_larger_budget_within_a_few_frames() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60, start);
		feed(&mut rate, start, 30.0, 3.0);
		let again = start + Duration::from_secs(3);
		// Three frames, 50 ms, not up to a second.
		assert_eq!(feed(&mut rate, again, 60.0, 0.06), [60_000]);
		assert!(feed(&mut rate, again + Duration::from_millis(50), 60.0, 3.0).is_empty());
	}

	#[test]
	fn a_full_network_never_makes_frames_larger() {
		let start = Instant::now();
		let mut rate = ContentRate::new(60, start);
		for second in 0..4 {
			rate.limited();
			assert!(feed(&mut rate, start + Duration::from_secs(second), 30.0, 1.0).is_empty());
		}
		// A slow game on a clear link, until the link fills up.
		let clear = start + Duration::from_secs(4);
		assert!(!feed(&mut rate, clear, 30.0, 2.0).is_empty());
		rate.limited();
		assert_eq!(feed(&mut rate, clear + Duration::from_secs(2), 30.0, 1.1), [60_000]);
	}

	#[test]
	fn a_client_that_comes_back_starts_with_the_stream_rate() {
		let start = Instant::now();
		let mut rate = ContentRate::new(120, start);
		feed(&mut rate, start, 30.0, 2.0);
		let back = start + Duration::from_secs(60);
		assert_eq!(rate.restart(back), Some(120_000));
		assert_eq!(rate.restart(back), None);
	}
}
