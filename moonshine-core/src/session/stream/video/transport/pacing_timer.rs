//! Linux high-resolution packet deadlines without spinning or a pacing thread.
//! Tokio's timer wheel rounds short waits to milliseconds, material at 120 Hz.
use std::io;
use std::os::fd::OwnedFd;
use std::task::{Poll, ready};
use std::time::Instant;

use rustix::time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, timerfd_create, timerfd_settime};
use tokio::io::{Interest, unix::AsyncFd};

pub(crate) struct PacingTimer {
	fd: AsyncFd<OwnedFd>,
}

impl PacingTimer {
	pub fn new() -> io::Result<Self> {
		let fd = timerfd_create(
			TimerfdClockId::Monotonic,
			TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
		)?;
		Ok(Self {
			// SAFETY: The timer owns its descriptor and never closes or replaces it.
			fd: unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? },
		})
	}

	/// Only the deadline matters. Rearming a one-shot timer resets the kernel
	/// expiration count, so there is no need to read it between sends.
	/// Returns the monotonic `Instant` observed once the deadline is reached so
	/// callers avoid a redundant `clock_gettime`.
	pub async fn sleep_until(&mut self, deadline: Instant) -> io::Result<Instant> {
		let now = Instant::now();
		let remaining = deadline.saturating_duration_since(now);
		if remaining.is_zero() {
			return Ok(now);
		}
		let setting = Itimerspec {
			it_interval: Default::default(),
			it_value: remaining.try_into().map_err(|_| io::ErrorKind::InvalidInput)?,
		};
		timerfd_settime(self.fd.get_ref(), TimerfdTimerFlags::empty(), &setting)?;

		// The mutable borrow guarantees a single waiter, so use Tokio's
		// dedicated reader slot. Even a cancelled wait may leave a ready event.
		std::future::poll_fn(|cx| {
			loop {
				let mut event = ready!(self.fd.poll_read_ready(cx))?;
				let now = Instant::now();
				if now >= deadline {
					event.retain_ready();
					return Poll::Ready(Ok(now));
				}
				// The new relative timer cannot have expired before this monotonic
				// deadline. Only clear the stale event we observed, then register
				// again so an expiry racing this check still wakes the task.
				event.clear_ready();
			}
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::future::Future;
	use std::time::Duration;

	#[tokio::test]
	async fn deadlines_do_not_fire_early_and_can_be_reused() {
		let mut timer = PacingTimer::new().unwrap();
		for _ in 0..3 {
			let deadline = Instant::now() + Duration::from_micros(300);
			timer.sleep_until(deadline).await.unwrap();
			assert!(Instant::now() >= deadline);
		}
		timer.sleep_until(Instant::now()).await.unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn short_deadlines_survive_cancellation_and_rearming() {
		let mut timer = PacingTimer::new().unwrap();
		tokio::time::timeout(Duration::from_secs(5), async {
			for i in 0..512 {
				if i % 3 == 0 {
					let mut cancelled = std::pin::pin!(timer.sleep_until(Instant::now() + Duration::from_millis(50)));
					std::future::poll_fn(|cx| {
						let _ = cancelled.as_mut().poll(cx);
						Poll::Ready(())
					})
					.await;
				}
				let deadline = Instant::now() + Duration::from_micros(10 + i % 100);
				timer.sleep_until(deadline).await.unwrap();
				assert!(Instant::now() >= deadline);
			}
		})
		.await
		.expect("rearming must not lose a wakeup");
	}

	#[tokio::test]
	async fn cancelled_expiry_cannot_complete_a_new_wait_early() {
		let mut timer = PacingTimer::new().unwrap();
		let mut wait = Box::pin(timer.sleep_until(Instant::now() + Duration::from_millis(10)));
		// Poll to arm the fd, then cancel. Let that old expiry become readable.
		assert!(matches!(
			std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx))).await,
			std::task::Poll::Pending
		));
		drop(wait);
		tokio::time::sleep(Duration::from_millis(15)).await;
		let deadline = Instant::now() + Duration::from_millis(5);
		timer.sleep_until(deadline).await.unwrap();
		assert!(Instant::now() >= deadline);
	}
}
