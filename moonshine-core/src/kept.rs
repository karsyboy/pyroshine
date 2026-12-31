//! Objects that are kept until the process ends, because a stopped GPU or its
//! driver may still use them.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static KEPT: AtomicBool = AtomicBool::new(false);

/// Never free `value`. The process must then end through [`exit_process`].
pub(crate) fn keep<T>(value: T) {
	std::mem::forget(value);
	KEPT.store(true, Ordering::Release);
}

/// A thread of a session did not end, and may never. The process must then end through [`exit_process`].
pub(crate) fn left_behind() {
	KEPT.store(true, Ordering::Release);
}

/// End the process. A driver's exit handlers wait for sessions that are still
/// open (NVENC's without end) and for threads that are still busy (Mesa's), so they do not
/// run once something was kept or left behind.
pub fn exit_process(code: i32) -> ! {
	if KEPT.load(Ordering::Acquire) {
		let _ = std::io::stdout().flush();
		let _ = std::io::stderr().flush();
		// SAFETY: ends the process at once; the kernel frees what it held.
		unsafe { libc::_exit(code) }
	}
	std::process::exit(code)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::{Duration, Instant};

	const CHILD: &str = "MOONSHINE_TEST_KEPT_CHILD";

	extern "C" fn a_driver_that_waits() {
		std::thread::sleep(Duration::from_secs(60));
	}

	#[test]
	fn an_exit_handler_that_waits_does_not_hold_up_the_process() {
		if let Ok(child) = std::env::var(CHILD) {
			// SAFETY: a handler without arguments that only sleeps.
			assert_eq!(unsafe { libc::atexit(a_driver_that_waits) }, 0);
			if child == "kept" {
				keep(())
			} else {
				left_behind()
			}
			exit_process(7);
		}
		["kept", "left behind"].into_iter().for_each(ends);
	}

	fn ends(because: &str) {
		let mut child = std::process::Command::new(std::env::current_exe().unwrap())
			.args([
				"--exact",
				"kept::tests::an_exit_handler_that_waits_does_not_hold_up_the_process",
			])
			.env(CHILD, because)
			.stdout(std::process::Stdio::null())
			.spawn()
			.unwrap();
		let deadline = Instant::now() + Duration::from_secs(30);
		let status = loop {
			match child.try_wait().unwrap() {
				None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
				status => break status,
			}
		};
		if status.is_none() {
			child.kill().unwrap();
			child.wait().unwrap();
		}
		assert_eq!(status.expect("the process ends").code(), Some(7));
	}
}
