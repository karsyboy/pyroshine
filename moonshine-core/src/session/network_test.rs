//! Admission of network tests: one at a time, and none beside a session.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedMutexGuard};

/// Nightjar's pace calibration makes a few dozen tests in a row, at worst about 200.
const TESTS_PER_HOUR: u32 = 400;

/// Why a client may not test its network now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
	/// A session exists.
	Session,
	/// Another test runs, or enough did lately.
	Busy,
}

#[derive(Clone, Default)]
pub(crate) struct NetworkTests {
	/// Held while a test runs.
	running: Arc<Mutex<Hour>>,
	/// Sessions that are being created.
	sessions: Arc<AtomicUsize>,
}

/// The tests since an hour began.
#[derive(Default)]
struct Hour {
	began: Option<Instant>,
	tests: u32,
}

impl Hour {
	fn admit(&mut self, now: Instant) -> bool {
		if self
			.began
			.is_none_or(|began| now.saturating_duration_since(began) >= Duration::from_secs(3600))
		{
			*self = Self {
				began: Some(now),
				tests: 0,
			};
		}
		self.tests += 1;
		self.tests <= TESTS_PER_HOUR
	}
}

/// A running test. The next one, or a session, waits until it is dropped.
pub(crate) struct NetworkTest {
	_running: OwnedMutexGuard<Hour>,
	sessions: Arc<AtomicUsize>,
}

impl NetworkTest {
	/// A session wants to start: end the test.
	pub(crate) fn must_stop(&self) -> bool {
		self.sessions.load(Ordering::Acquire) > 0
	}
}

/// Keeps tests from starting while a session is created.
pub(crate) struct NoNetworkTest(Arc<AtomicUsize>);

impl Drop for NoNetworkTest {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::AcqRel);
	}
}

impl NetworkTests {
	/// The caller checks that no session exists once it holds the test: one that is created
	/// from then on ends it first.
	pub(crate) fn start(&self) -> Result<NetworkTest, Refused> {
		let mut hour = self.running.clone().try_lock_owned().map_err(|_| Refused::Busy)?;
		if self.sessions.load(Ordering::Acquire) > 0 {
			return Err(Refused::Session);
		}
		if !hour.admit(Instant::now()) {
			return Err(Refused::Busy);
		}
		Ok(NetworkTest {
			_running: hour,
			sessions: self.sessions.clone(),
		})
	}

	/// End a running test and wait until its socket is closed; no other starts while the
	/// result lives.
	pub(crate) async fn hold_off(&self) -> NoNetworkTest {
		self.sessions.fetch_add(1, Ordering::AcqRel);
		let held = NoNetworkTest(self.sessions.clone());
		drop(self.running.lock().await);
		held
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_session_ends_the_test_and_keeps_others_from_starting() {
		let tests = NetworkTests::default();
		let test = tests.start().unwrap();
		assert_eq!(tests.start().err(), Some(Refused::Busy), "one at a time");
		assert!(!test.must_stop());
		let running = std::thread::spawn(move || {
			while !test.must_stop() {
				std::thread::sleep(Duration::from_millis(1));
			}
		});
		let held = tests.hold_off().await;
		running.join().unwrap();
		// A second session is not kept waiting by the first.
		let second = tests.hold_off().await;
		assert_eq!(tests.start().err(), Some(Refused::Session));
		drop(held);
		assert_eq!(tests.start().err(), Some(Refused::Session));
		drop(second);
		assert!(tests.start().is_ok());
	}

	#[tokio::test]
	async fn a_launch_that_is_given_up_does_not_block_tests() {
		let tests = NetworkTests::default();
		let test = tests.start().unwrap();
		let waited = tokio::time::timeout(Duration::from_millis(10), tests.hold_off()).await;
		assert!(waited.is_err());
		assert!(!test.must_stop());
	}

	#[test]
	fn tests_are_limited_per_hour() {
		let start = Instant::now();
		let mut hour = Hour::default();
		for _ in 0..TESTS_PER_HOUR {
			assert!(hour.admit(start));
		}
		assert!(!hour.admit(start + Duration::from_secs(3599)));
		assert!(hour.admit(start + Duration::from_secs(3600)));
	}
}
