//! Periodic monotonic timerfd for the audio packet clocks. Replaces the
//! unmaintained `mio-timerfd` crate (which pinned the vulnerable mio 0.7); the
//! fd is polled directly or registered with mio through `SourceFd`.
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;

use rustix::time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, timerfd_create, timerfd_settime};

pub(crate) struct IntervalTimer {
	fd: OwnedFd,
}

impl IntervalTimer {
	/// A disarmed, non-blocking, close-on-exec `CLOCK_MONOTONIC` timer.
	pub fn new() -> io::Result<Self> {
		let fd = timerfd_create(
			TimerfdClockId::Monotonic,
			TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
		)?;
		Ok(Self { fd })
	}

	/// Fires after `period` and every `period` after that; a zero period disarms.
	pub fn set_interval(&mut self, period: Duration) -> io::Result<()> {
		let period = rustix::time::Timespec {
			tv_sec: period
				.as_secs()
				.try_into()
				.map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
			tv_nsec: period.subsec_nanos().into(),
		};
		timerfd_settime(
			&self.fd,
			TimerfdTimerFlags::empty(),
			&Itimerspec {
				it_interval: period,
				it_value: period,
			},
		)?;
		Ok(())
	}

	/// Expirations since the last read; 0 when none are pending.
	pub fn read(&self) -> io::Result<u64> {
		let mut expirations = [0u8; 8];
		loop {
			match rustix::io::read(&self.fd, &mut expirations) {
				Ok(8) => return Ok(u64::from_ne_bytes(expirations)),
				Ok(_) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
				Err(rustix::io::Errno::AGAIN) => return Ok(0),
				Err(rustix::io::Errno::INTR) => continue,
				Err(error) => return Err(error.into()),
			}
		}
	}
}

impl AsRawFd for IntervalTimer {
	fn as_raw_fd(&self) -> RawFd {
		self.fd.as_raw_fd()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Instant;

	fn wait_readable(timer: &IntervalTimer, timeout_ms: i32) -> bool {
		let mut fd = libc::pollfd {
			fd: timer.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		};
		// SAFETY: one valid pollfd for the duration of the call.
		unsafe { libc::poll(&mut fd, 1, timeout_ms) == 1 && fd.revents & libc::POLLIN != 0 }
	}

	#[test]
	fn disarmed_timer_reads_zero() {
		let timer = IntervalTimer::new().unwrap();
		assert_eq!(timer.read().unwrap(), 0);
		assert!(!wait_readable(&timer, 20));
	}

	#[test]
	fn interval_repeats_and_counts_missed_expirations() {
		let mut timer = IntervalTimer::new().unwrap();
		let start = Instant::now();
		timer.set_interval(Duration::from_millis(5)).unwrap();
		assert!(wait_readable(&timer, 1000));
		assert!(start.elapsed() >= Duration::from_millis(5));
		assert!(timer.read().unwrap() >= 1);
		assert_eq!(timer.read().unwrap(), 0, "a read drains the count");

		std::thread::sleep(Duration::from_millis(30));
		assert!(timer.read().unwrap() >= 3, "expirations accumulate while unread");
	}

	#[test]
	fn zero_interval_disarms() {
		let mut timer = IntervalTimer::new().unwrap();
		timer.set_interval(Duration::from_millis(5)).unwrap();
		timer.set_interval(Duration::ZERO).unwrap();
		assert!(!wait_readable(&timer, 30));
	}
}
