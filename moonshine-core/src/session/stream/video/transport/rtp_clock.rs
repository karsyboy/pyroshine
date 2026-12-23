//! The 90 kHz RTP timeline of one client epoch.
//!
//! A frame's RTP timestamp is its content time ([`ExportedFrame::source_time`])
//! relative to the epoch origin, as Sunshine and GameStream do. It is not
//! derived from a frame counter and the negotiated rate: that synthetic grid
//! claims one period per *sent* frame, so static screens or a game below the
//! stream rate made RTP time run faster than real time, and a client that
//! learns source cadence from RTP (VRR presentation) could not recover it.
//!
//! Moonlight clients use the value as frame PTS only; loss detection uses
//! sequence and frame numbers. Timestamps are strictly increasing within an
//! epoch, wrap at 32 bits (about 13 hours) like any RTP clock, and restart
//! near zero when a reconnecting client starts a new epoch.
//!
//! [`ExportedFrame::source_time`]: crate::session::capture::frame::ExportedFrame

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const RTP_CLOCK_HZ: u128 = 90_000;

/// The start of the current epoch's RTP timeline, for the control stream.
///
/// Everything the host tells a client about when something happened (capture
/// times in the frame header, clock probe answers, host timing reports) is in
/// microseconds since this instant. Nightjar compares those times with each
/// other and, when one is missing, with the frame's RTP timestamp, so they must
/// all share the RTP clock's origin.
#[derive(Debug, Default)]
pub(crate) struct MediaClock {
	origin: Mutex<Option<Instant>>,
}

impl MediaClock {
	fn set(&self, origin: Option<Instant>) {
		*self.origin.lock().unwrap_or_else(PoisonError::into_inner) = origin;
	}

	/// The epoch ended; nothing has a time until the next one starts.
	pub(crate) fn stop(&self) {
		self.set(None);
	}

	/// Microseconds from the epoch's start to `at`; `None` before it.
	pub(crate) fn micros(&self, at: Instant) -> Option<u64> {
		let origin = (*self.origin.lock().unwrap_or_else(PoisonError::into_inner))?;
		at.checked_duration_since(origin)
			.map(|elapsed| elapsed.as_micros() as u64)
	}
}

#[derive(Debug, Default)]
pub(crate) struct RtpClock {
	origin: Option<Instant>,
	/// Told every origin.
	shared: Arc<MediaClock>,
	last: Option<u64>,
	/// Content time of the last frame with new content, for diagnostics.
	last_content: Option<Instant>,
}

impl RtpClock {
	/// A clock whose epoch starts now, published in `shared`.
	pub(crate) fn new(shared: Arc<MediaClock>) -> Self {
		let mut clock = Self {
			shared,
			..Self::default()
		};
		clock.reset(Instant::now());
		clock
	}

	/// Start a new epoch (client reconnect/resume) at `origin`.
	pub(crate) fn reset(&mut self, origin: Instant) {
		self.origin = Some(origin);
		self.shared.set(Some(origin));
		self.last = None;
		self.last_content = None;
	}

	/// When the content became current, as the client's frame header carries it:
	/// microseconds on the [`MediaClock`], 0 (no time) before the epoch.
	pub(crate) fn capture_time(&self, source_time: Instant) -> u64 {
		self.origin
			.and_then(|origin| source_time.checked_duration_since(origin))
			.map_or(0, |elapsed| elapsed.as_micros() as u64)
	}

	/// Content-time interval since the previous frame with new content: the
	/// source's frame time as a client sees it in RTP. Zero for the first
	/// frame of an epoch. Replays show old content and must not be passed.
	pub(crate) fn content_interval(&mut self, source_time: Instant) -> Duration {
		let interval = self
			.last_content
			.map_or(Duration::ZERO, |last| source_time.saturating_duration_since(last));
		self.last_content = Some(self.last_content.map_or(source_time, |last| last.max(source_time)));
		interval
	}

	/// RTP timestamp of a frame whose content became current at `source_time`.
	///
	/// A frame whose content time does not advance (a replayed or repeated
	/// frame, or content older than the epoch) still gets the next tick, so
	/// the timeline stays strictly increasing. Zero is never produced: Moonlight
	/// treats a zero timestamp after the first frame as "no PTS" and
	/// substitutes its own receive time.
	pub(crate) fn timestamp(&mut self, source_time: Instant) -> u32 {
		let origin = *self.origin.get_or_insert(source_time);
		let nanos = source_time.saturating_duration_since(origin).as_nanos();
		// Round to the nearest tick; u64 ticks cover thousands of years.
		let mut ticks = ((nanos * RTP_CLOCK_HZ + 500_000_000) / 1_000_000_000) as u64;
		if let Some(last) = self.last
			&& ticks <= last
		{
			ticks = last + 1;
		}
		if ticks as u32 == 0 {
			ticks += 1;
		}
		self.last = Some(ticks);
		ticks as u32
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn content_intervals_follow_new_content_and_restart_per_epoch() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		assert_eq!(
			clock.content_interval(origin + Duration::from_millis(5)),
			Duration::ZERO
		);
		assert_eq!(
			clock.content_interval(origin + Duration::from_millis(16)),
			Duration::from_millis(11)
		);
		// Content time never runs backwards.
		assert_eq!(
			clock.content_interval(origin + Duration::from_millis(10)),
			Duration::ZERO
		);
		assert_eq!(
			clock.content_interval(origin + Duration::from_millis(27)),
			Duration::from_millis(11)
		);
		clock.reset(origin + Duration::from_secs(1));
		assert_eq!(clock.content_interval(origin + Duration::from_secs(2)), Duration::ZERO);
	}

	/// The control stream's times and the frames' share one origin, which moves
	/// with the client's epoch.
	#[test]
	fn the_media_clock_follows_the_epoch() {
		let shared = Arc::new(MediaClock::default());
		let start = Instant::now();
		assert_eq!(shared.micros(start), None, "no epoch yet");
		let mut clock = RtpClock::new(shared.clone());
		clock.reset(start);
		let content = start + Duration::from_millis(40);
		assert_eq!(shared.micros(content), Some(40_000));
		assert_eq!(clock.capture_time(content), 40_000);
		assert_eq!(clock.timestamp(content), 3600, "the same instant at 90 kHz");

		let resumed = start + Duration::from_secs(9);
		clock.reset(resumed);
		assert_eq!(shared.micros(resumed + Duration::from_micros(7)), Some(7));
		assert_eq!(shared.micros(content), None, "content of the previous epoch");
		assert_eq!(clock.capture_time(content), 0);
		shared.stop();
		assert_eq!(shared.micros(resumed), None);
	}

	#[test]
	fn timestamps_follow_content_time_not_frame_count() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		// A 60 FPS source on a 120 FPS stream: one frame every 16.67 ms.
		let stamps: Vec<u32> = (1..=4)
			.map(|frame| clock.timestamp(origin + Duration::from_nanos(16_666_667 * frame)))
			.collect();
		assert_eq!(stamps, [1500, 3000, 4500, 6000]);
	}

	#[test]
	fn uneven_source_cadence_is_preserved() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		let a = clock.timestamp(origin + Duration::from_micros(10_000));
		let b = clock.timestamp(origin + Duration::from_micros(22_000));
		let c = clock.timestamp(origin + Duration::from_micros(43_333));
		// 12 ms and 21.333 ms at 90 kHz.
		assert_eq!(b - a, 1080);
		assert_eq!(c - b, 1920);
	}

	#[test]
	fn repeated_or_stale_content_stays_strictly_increasing() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		let content = origin + Duration::from_millis(5);
		let first = clock.timestamp(content);
		assert_eq!(clock.timestamp(content), first + 1);
		assert_eq!(clock.timestamp(origin), first + 2);
		// Content captured before the epoch began.
		let mut fresh = RtpClock::default();
		fresh.reset(origin + Duration::from_secs(1));
		assert_eq!(fresh.timestamp(origin), 1);
	}

	#[test]
	fn reset_restarts_the_timeline_for_a_new_epoch() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		assert_eq!(clock.timestamp(origin + Duration::from_secs(100)), 9_000_000);
		let resumed = origin + Duration::from_secs(200);
		clock.reset(resumed);
		assert_eq!(clock.timestamp(resumed + Duration::from_millis(10)), 900);
	}

	#[test]
	fn timeline_wraps_at_32_bits_without_producing_zero() {
		let origin = Instant::now();
		let mut clock = RtpClock::default();
		clock.reset(origin);
		// 2^32 ticks of 90 kHz is 47721.858... seconds.
		let wrap = Duration::from_nanos((1u128 << 32).checked_mul(1_000_000_000).unwrap().div_ceil(90_000) as u64);
		let before = clock.timestamp(origin + wrap - Duration::from_millis(10));
		assert_eq!(before, u32::MAX - 899);
		let at_wrap = clock.timestamp(origin + wrap);
		assert_eq!(at_wrap, 1, "zero is skipped");
		let after = clock.timestamp(origin + wrap + Duration::from_millis(10));
		assert_eq!(after, 900);
		// Wrapping differences, as a receiver computes them, stay positive.
		assert_eq!(at_wrap.wrapping_sub(before), 901);
	}

	#[test]
	fn lazily_anchored_clock_starts_at_the_first_frame() {
		let mut clock = RtpClock::default();
		let first = Instant::now();
		assert_eq!(clock.timestamp(first), 1);
		assert_eq!(clock.timestamp(first + Duration::from_millis(1)), 90);
	}
}
