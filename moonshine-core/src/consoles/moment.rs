//! A moment that the times of files can be compared with, although the clock may be set.

use std::io;

use rustix::time::{ClockId, clock_gettime};

/// How far the clock may fall behind the time since the PC started, in nanoseconds: setting it by
/// the network in small steps does that over a day.
const DRIFT: i64 = 30_000_000_000;
/// How much older than a moment a file has to be to count as from before it, in nanoseconds. More
/// than [`DRIFT`] and the few milliseconds that the time of a file may be behind the clock.
#[cfg(not(test))]
const MARGIN: i64 = 60_000_000_000;
/// No test waits for a minute.
#[cfg(test)]
const MARGIN: i64 = 0;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Moment {
	/// The kernel's name for the time since the PC started.
	boot: String,
	/// How long that was, in nanoseconds. Nobody can set it.
	up: i64,
	/// The clock that files get their times from, in nanoseconds.
	clock: i64,
}

impl Moment {
	pub fn now() -> io::Result<Self> {
		let read = |clock| {
			let time = clock_gettime(clock);
			nanoseconds(time.tv_sec, time.tv_nsec)
		};
		Ok(Self {
			boot: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
				.trim()
				.to_string(),
			up: read(ClockId::Boottime),
			clock: read(ClockId::Realtime),
		})
	}

	/// The latest time of a file that was certainly there at this moment, seen from `now`. `None`
	/// when the clock says nothing: it was set back since, or the PC was restarted.
	pub fn before(&self, now: &Self) -> Option<i64> {
		let passed = now.up.checked_sub(self.up).filter(|passed| *passed >= 0)?;
		let by_the_clock = now.clock.checked_sub(self.clock)?;
		(self.boot == now.boot && by_the_clock >= passed - DRIFT).then(|| self.clock.saturating_sub(MARGIN))
	}
}

pub(super) fn nanoseconds(seconds: i64, nanoseconds: i64) -> i64 {
	seconds.saturating_mul(1_000_000_000).saturating_add(nanoseconds)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_clock_that_was_set_back_says_nothing() {
		let hour = 3600 * 1_000_000_000;
		let at = |boot: &str, up: i64, clock: i64| Moment {
			boot: boot.into(),
			up: up * hour,
			clock: clock * hour,
		};
		let start = at("a", 1, 100);
		assert_eq!(start.before(&at("a", 3, 102)), Some(100 * hour - MARGIN));
		assert_eq!(start.before(&at("a", 3, 110)), Some(100 * hour - MARGIN), "set forward");
		assert_eq!(start.before(&at("a", 3, 101)), None, "set back");
		assert_eq!(start.before(&at("a", 3, 99)), None);
		assert_eq!(start.before(&at("b", 3, 102)), None, "restarted");
		assert_eq!(start.before(&at("a", 0, 102)), None);
		assert_eq!(at("a", i64::MIN / hour, i64::MIN / hour).before(&at("a", 3, 102)), None);
		let now = Moment::now().unwrap();
		assert!(now.before(&Moment::now().unwrap()).is_some());
	}
}
