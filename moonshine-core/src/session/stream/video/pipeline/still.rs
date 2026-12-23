//! Sharpening a picture that stopped changing.
//!
//! A frame of a moving scene gets one frame's share of the bitrate, and a scene that stops keeps
//! whatever that bought. Each time the encoder is given the same picture again it spends another
//! share on what is still missing, so a few repeats in quick succession make it sharp. The
//! compositor's own repeat, once a second, takes much longer.

use std::time::{Duration, Instant};

/// No repeats between the frames of a slow game.
const QUIET: Duration = Duration::from_millis(100);
/// How long repeats come at the stream's rate.
const SHARPEN: Duration = Duration::from_millis(500);
/// From here on the compositor's repeats are enough.
const LONGEST_INTERVAL: Duration = Duration::from_millis(500);

pub(super) struct StillPicture {
	frame_interval: Duration,
	/// When the picture last changed; `None` before the first and once it is
	/// sharp.
	changed: Option<Instant>,
	next: Instant,
	interval: Duration,
}

impl StillPicture {
	pub(super) fn new(frame_interval: Duration) -> Self {
		Self {
			frame_interval,
			changed: None,
			next: Instant::now(),
			interval: frame_interval,
		}
	}

	pub(super) fn changed(&mut self, now: Instant) {
		self.changed = Some(now);
		self.next = now + QUIET;
		self.interval = self.frame_interval;
	}

	/// Whether the last picture should be encoded again.
	pub(super) fn due(&self, now: Instant) -> bool {
		self.changed.is_some() && now >= self.next
	}

	/// It was encoded again, for whatever reason.
	pub(super) fn repeated(&mut self, now: Instant) {
		let Some(changed) = self.changed else {
			return;
		};
		if now.saturating_duration_since(changed) >= QUIET + SHARPEN {
			self.interval *= 2;
			if self.interval >= LONGEST_INTERVAL {
				self.changed = None;
				return;
			}
		}
		self.next = now + self.interval;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Milliseconds after a change at which a loop that wakes every frame
	/// interval repeats the picture.
	fn repeats(fps: u32) -> Vec<u64> {
		let interval = Duration::from_secs(1) / fps;
		let start = Instant::now();
		let mut still = StillPicture::new(interval);
		assert!(!still.due(start), "nothing to repeat yet");
		still.changed(start);
		let mut repeats = Vec::new();
		for tick in 1..=fps * 5 {
			let now = start + interval * tick;
			if still.due(now) {
				repeats.push((now - start).as_millis() as u64);
				still.repeated(now);
			}
		}
		repeats
	}

	#[test]
	fn a_picture_that_stops_is_repeated_quickly_then_left_alone() {
		for fps in [30, 60, 120, 240] {
			let repeats = repeats(fps);
			assert!(repeats[0] >= 100, "{fps}: {repeats:?}");
			let quick = repeats.iter().filter(|at| **at < 600).count();
			let expected = fps as usize / 2;
			assert!(quick.abs_diff(expected) <= 1, "{fps}: {repeats:?}");
			assert!(repeats.len() - quick <= 7, "{fps}: {repeats:?}");
			assert!(*repeats.last().unwrap() < 1700, "{fps}: {repeats:?}");
		}
	}

	#[test]
	fn a_game_above_ten_frames_a_second_is_never_repeated() {
		let start = Instant::now();
		let mut still = StillPicture::new(Duration::from_millis(16));
		for tick in 0..600 {
			let now = start + Duration::from_millis(16) * tick;
			assert!(!still.due(now));
			if tick % 6 == 0 {
				still.changed(now);
			}
		}
	}
}
