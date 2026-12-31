//! A profile's PIN: four digits that the player types before something starts in the profile.
//!
//! It keeps the people of one household out of each other's profiles, on a device that has
//! several. It is no more than that: there are ten thousand PINs, so what is stored of one (a
//! PBKDF2 hash with a salt of its own) only keeps it from being read at a glance, and whoever reads
//! the state file can try them all. No program in a profile sees that file, and it is in no backup.
//!
//! Wrong tries are counted for each profile, whichever device they come from: after
//! [`FREE_TRIES`] in a row, each further one costs a wait of [`WAIT`].

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aws_lc_rs::{pbkdf2, rand};

/// How many digits a PIN has.
pub(crate) const DIGITS: usize = 4;
/// The wrong tries in a row with which the waiting begins: after this one and after each further one.
pub(crate) const FREE_TRIES: u32 = 5;
/// How long nobody can try after such a wrong try.
pub(crate) const WAIT: Duration = Duration::from_secs(60);
/// Wrong tries are forgotten when nobody tried for so long.
const FORGET: Duration = Duration::from_secs(15 * 60);

const SCHEME: &str = "pbkdf2-sha256";
/// As for the password of the web interface (`management/auth.rs`).
#[cfg(not(test))]
const ITERATIONS: u32 = 600_000;
/// Unit tests check many PINs in unoptimized builds.
#[cfg(test)]
const ITERATIONS: u32 = 1_000;
/// The most iterations that a stored PIN may ask for: the file could be damaged.
const MAX_ITERATIONS: u32 = 10_000_000;

/// A PIN as somebody typed it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pin([u8; DIGITS]);

impl Pin {
	/// From digits as numbers, 0 to 9.
	pub(crate) fn from_digits(digits: [u8; DIGITS]) -> Option<Self> {
		digits.iter().all(|digit| *digit <= 9).then_some(Self(digits))
	}

	/// From text with nothing but the digits.
	pub(crate) fn parse(text: &str) -> Option<Self> {
		let digits: [u8; DIGITS] = text.as_bytes().try_into().ok()?;
		digits
			.iter()
			.all(u8::is_ascii_digit)
			.then(|| Self(digits.map(|digit| digit - b'0')))
	}

	fn text(self) -> [u8; DIGITS] {
		self.0.map(|digit| digit + b'0')
	}
}

impl std::fmt::Debug for Pin {
	/// Never the digits: this may end up in a log.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Pin(…)")
	}
}

/// What is stored of `pin`. Takes a moment on purpose: not for an async worker.
pub(crate) fn stored(pin: Pin) -> Result<String, NoRandomNumbers> {
	let mut salt = [0_u8; 16];
	rand::fill(&mut salt).map_err(|_| NoRandomNumbers)?;
	let mut hash = [0_u8; 32];
	let iterations = NonZeroU32::new(ITERATIONS).expect("not zero");
	pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iterations, &salt, &pin.text(), &mut hash);
	Ok(format!(
		"{SCHEME}${ITERATIONS}${}${}",
		hex::encode(salt),
		hex::encode(hash)
	))
}

/// Why a PIN could not be stored.
#[derive(Debug, thiserror::Error)]
#[error("The system has no random numbers.")]
pub(crate) struct NoRandomNumbers;

/// Whether `stored` is something that [`matches`] can check.
pub(crate) fn is_stored(stored: &str) -> bool {
	parts(stored).is_some()
}

fn parts(stored: &str) -> Option<(NonZeroU32, Vec<u8>, Vec<u8>)> {
	let mut parts = stored.split('$');
	let (scheme, iterations, salt, hash) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
	if scheme != SCHEME || parts.next().is_some() {
		return None;
	}
	let iterations = iterations
		.parse()
		.ok()
		.filter(|iterations| *iterations <= MAX_ITERATIONS)?;
	let (salt, hash) = (hex::decode(salt).ok()?, hex::decode(hash).ok()?);
	(!salt.is_empty() && hash.len() == 32).then_some((NonZeroU32::new(iterations)?, salt, hash))
}

/// Whether `pin` is the one that `stored` was made from. Nothing matches what cannot be read.
/// Takes a moment, as [`stored`].
pub(crate) fn matches(stored: &str, pin: Pin) -> bool {
	parts(stored).is_some_and(|(iterations, salt, hash)| {
		pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, iterations, &salt, &pin.text(), &hash).is_ok()
	})
}

/// What became of a try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tried {
	/// The profile has no PIN.
	Open,
	/// It has one, and none was given.
	Needed,
	Right,
	/// With the wait that this try cost, if any.
	Wrong(Option<Duration>),
	/// Not looked at: nobody can try for so long.
	Wait(Duration),
}

impl Tried {
	/// Whether something may start in the profile.
	pub(crate) fn lets_in(self) -> bool {
		matches!(self, Self::Open | Self::Right)
	}
}

#[derive(Debug)]
struct Failures {
	/// What was stored of the PIN that they were tries for. Another PIN starts anew.
	stored: String,
	count: u32,
	last: Instant,
	wait_until: Option<Instant>,
}

/// The wrong tries for each profile, by id, with `None` for the Main profile.
#[derive(Debug, Default)]
pub(crate) struct Attempts {
	failures: Mutex<HashMap<Option<String>, Failures>>,
}

impl Attempts {
	/// Try `pin` for `profile`, whose PIN is stored as `stored`. Takes a moment, as [`matches`].
	pub(crate) fn try_pin(&self, profile: Option<&str>, stored: &str, pin: Pin, now: Instant) -> Tried {
		let key = profile.map(str::to_owned);
		{
			let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
			let stale = |failures: &Failures| {
				failures.stored != stored || now.saturating_duration_since(failures.last) >= FORGET
			};
			if failures.get(&key).is_some_and(stale) {
				failures.remove(&key);
			}
			let waits = failures.get(&key).and_then(|failures| failures.wait_until);
			if let Some(left) = waits
				.and_then(|until| until.checked_duration_since(now))
				.filter(|left| !left.is_zero())
			{
				return Tried::Wait(left);
			}
			// Counted as wrong before it is compared, so that tries at the same moment cannot all
			// be compared as the last one that costs nothing.
			let entry = failures.entry(key.clone()).or_insert_with(|| Failures {
				stored: stored.to_owned(),
				count: 0,
				last: now,
				wait_until: None,
			});
			(entry.count, entry.last) = (entry.count.saturating_add(1), now);
			entry.wait_until = (entry.count >= FREE_TRIES).then(|| now + WAIT);
		}
		// Not while the others are locked out of the list.
		let right = matches(stored, pin);
		let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
		if right {
			failures.remove(&key);
			return Tried::Right;
		}
		let waits = failures.get(&key).and_then(|failures| failures.wait_until);
		Tried::Wrong(waits.map(|until| until.saturating_duration_since(now)))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn pin(text: &str) -> Pin {
		Pin::parse(text).unwrap()
	}

	#[test]
	fn a_pin_is_four_digits_and_nothing_else() {
		assert_eq!(Pin::parse("0420"), Pin::from_digits([0, 4, 2, 0]));
		for text in ["", "123", "12345", "12a4", " 123", "１２３４", "-123", "1 23"] {
			assert_eq!(Pin::parse(text), None, "{text:?}");
		}
		assert_eq!(Pin::from_digits([1, 2, 3, 10]), None);
		assert_eq!(format!("{:?}", pin("1234")), "Pin(…)");
	}

	#[test]
	fn what_is_stored_matches_only_its_pin_and_differs_each_time() {
		let stored_pin = stored(pin("0420")).unwrap();
		assert!(is_stored(&stored_pin) && stored_pin.split('$').all(|part| part != "0420"));
		assert!(matches(&stored_pin, pin("0420")));
		assert!(!matches(&stored_pin, pin("0421")) && !matches(&stored_pin, pin("4200")));
		assert_ne!(stored(pin("0420")).unwrap(), stored_pin, "its own salt");
	}

	#[test]
	fn nothing_matches_what_cannot_be_read() {
		let good = stored(pin("1234")).unwrap();
		let parts: Vec<_> = good.split('$').collect();
		let with = |index: usize, part: &str| {
			let mut parts = parts.clone();
			parts[index] = part;
			parts.join("$")
		};
		for damaged in [
			String::new(),
			"1234".into(),
			with(0, "plain"),
			with(1, "0"),
			with(1, "-5"),
			with(1, "99999999999"),
			with(2, ""),
			with(2, "xyz"),
			with(3, "00"),
			format!("{good}$more"),
		] {
			assert!(!is_stored(&damaged) && !matches(&damaged, pin("1234")), "{damaged:?}");
		}
	}

	#[test]
	fn wrong_tries_cost_a_wait_after_the_free_ones() {
		let attempts = Attempts::default();
		let stored_pin = stored(pin("1234")).unwrap();
		let start = Instant::now();
		let alex = Some("alex");
		for count in 1..FREE_TRIES {
			let tried = attempts.try_pin(alex, &stored_pin, pin("0000"), start);
			assert_eq!(tried, Tried::Wrong(None), "{count}");
		}
		assert_eq!(
			attempts.try_pin(alex, &stored_pin, pin("0000"), start),
			Tried::Wrong(Some(WAIT))
		);
		// Not even the right one is looked at meanwhile.
		let soon = start + WAIT - Duration::from_secs(1);
		let waiting = attempts.try_pin(alex, &stored_pin, pin("1234"), soon);
		assert_eq!(waiting, Tried::Wait(Duration::from_secs(1)));
		// Another profile, and the Main profile, have their own count.
		assert_eq!(
			attempts.try_pin(Some("sam"), &stored_pin, pin("0000"), soon),
			Tried::Wrong(None)
		);
		assert_eq!(attempts.try_pin(None, &stored_pin, pin("1234"), soon), Tried::Right);

		// After the wait, each wrong one costs another.
		let later = start + WAIT;
		assert_eq!(
			attempts.try_pin(alex, &stored_pin, pin("0000"), later),
			Tried::Wrong(Some(WAIT))
		);
		let later = later + WAIT;
		assert_eq!(attempts.try_pin(alex, &stored_pin, pin("1234"), later), Tried::Right);
		assert_eq!(
			attempts.try_pin(alex, &stored_pin, pin("0000"), later),
			Tried::Wrong(None),
			"anew"
		);
	}

	#[test]
	fn wrong_tries_are_forgotten_with_time_and_with_another_pin() {
		let attempts = Attempts::default();
		let stored_pin = stored(pin("1234")).unwrap();
		let start = Instant::now();
		let fail = |stored: &str, now: Instant| attempts.try_pin(None, stored, pin("0000"), now);
		for _ in 1..FREE_TRIES {
			assert_eq!(fail(&stored_pin, start), Tried::Wrong(None));
		}
		assert_eq!(fail(&stored_pin, start + FORGET), Tried::Wrong(None));
		for _ in 2..FREE_TRIES {
			assert_eq!(fail(&stored_pin, start + FORGET), Tried::Wrong(None));
		}
		assert_eq!(fail(&stored_pin, start + FORGET), Tried::Wrong(Some(WAIT)));
		// The operator set it again.
		let other = stored(pin("1234")).unwrap();
		assert_eq!(fail(&other, start + FORGET), Tried::Wrong(None));
		assert!(Tried::Open.lets_in() && Tried::Right.lets_in());
		assert!(!Tried::Needed.lets_in() && !Tried::Wrong(None).lets_in() && !Tried::Wait(WAIT).lets_in());
	}

	/// Tries at the same moment are not all compared as the last one that costs nothing.
	#[test]
	fn tries_at_once_do_not_get_around_the_wait() {
		let (attempts, stored, now) = (Attempts::default(), stored(pin("1234")).unwrap(), Instant::now());
		for _ in 1..FREE_TRIES - 1 {
			assert_eq!(
				attempts.try_pin(Some("alex"), &stored, pin("0000"), now),
				Tried::Wrong(None)
			);
		}
		let tries: Vec<_> = std::thread::scope(|scope| {
			let tries: Vec<_> = (0..8)
				.map(|_| scope.spawn(|| attempts.try_pin(Some("alex"), &stored, pin("0000"), now)))
				.collect();
			tries.into_iter().map(|tried| tried.join().unwrap()).collect()
		});
		let compared = tries.iter().filter(|tried| matches!(tried, Tried::Wrong(_))).count();
		let waited = tries.iter().filter(|tried| matches!(tried, Tried::Wait(_))).count();
		assert_eq!((compared, waited), (2, 6), "{tries:?}");
	}
}
