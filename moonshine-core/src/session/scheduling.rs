//! What the stream's threads ask of the scheduler. Nothing here needs a privilege.

use std::io;
use std::sync::Once;

/// End the calling thread's sleeps on time: Linux otherwise lets each one last
/// up to 50 µs longer to save wakeups. For the first line of a thread that
/// sleeps until a deadline.
///
/// Timer slack passes to everything the thread starts, so only a thread that
/// starts nothing may use this.
pub(crate) fn wake_on_time() {
	static REFUSED: Once = Once::new();
	// SAFETY: changes only the calling thread's timer slack. The kernel takes
	// an unsigned long; 0 would mean the default, so 1 ns is the shortest.
	let result = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong) };
	report(&REFUSED, "exact timers", outcome(result.into()));
}

fn outcome(result: libc::c_long) -> io::Result<()> {
	if result == 0 {
		Ok(())
	} else {
		Err(io::Error::last_os_error())
	}
}

/// A refusal costs only the improvement, and every thread would be refused for
/// the same reason, so log it once per request.
fn report(refused: &Once, what: &str, result: io::Result<()>) {
	if let Err(error) = result {
		refused.call_once(|| {
			tracing::info!(%error, "The kernel refused the stream's threads {what}; the stream may be a little less steady");
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn timer_slack() -> i32 {
		// SAFETY: reads the calling thread's timer slack.
		unsafe { libc::prctl(libc::PR_GET_TIMERSLACK) }
	}

	#[test]
	fn exact_timers_stay_with_the_thread_that_asked() {
		let slack = timer_slack();
		std::thread::spawn(|| {
			wake_on_time();
			assert_eq!(timer_slack(), 1);
		})
		.join()
		.unwrap();
		assert_eq!(timer_slack(), slack);
	}
}
