//! What goes wrong with a client's input, for the Stream Doctor.
//!
//! Written on the input path, so without locks. Nothing else depends on these
//! values, hence the relaxed ordering.

use std::sync::atomic::{AtomicU16, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Refused input stays a problem this long after the last of it.
const REFUSED_FOR: Duration = Duration::from_secs(10);

pub(crate) struct InputTrouble {
	/// The client's controllers for which no virtual one could be made, a bit each.
	/// Only the gamepad thread writes it.
	padless: AtomicU16,
	since: Instant,
	/// When the client last sent input that its permissions do not allow, in
	/// milliseconds after `since`; [`NEVER`](Self::NEVER) if it did not.
	refused: AtomicU64,
}

impl Default for InputTrouble {
	fn default() -> Self {
		Self {
			padless: AtomicU16::new(0),
			since: Instant::now(),
			refused: AtomicU64::new(Self::NEVER),
		}
	}
}

impl InputTrouble {
	const NEVER: u64 = u64::MAX;

	/// A virtual controller was made for controller `index`, or could not be.
	pub(super) fn pad(&self, index: usize, made: bool) {
		let others = self.padless.load(Relaxed) & !(1 << index);
		self.padless.store(others | u16::from(!made) << index, Relaxed);
	}

	/// Only the controllers in `mask` are still connected.
	pub(super) fn keep_pads(&self, mask: u16) {
		self.padless.store(self.padless.load(Relaxed) & mask, Relaxed);
	}

	/// The client left, or lost its hold on the controllers for a moment. One that
	/// is still without a virtual controller is noted again when it is used.
	pub(super) fn forget_pads(&self) {
		self.keep_pads(0);
	}

	pub(super) fn refuse(&self) {
		self.refused.store(self.now(), Relaxed);
	}

	/// The client left, or may do something else now.
	pub(super) fn forget_refusals(&self) {
		self.refused.store(Self::NEVER, Relaxed);
	}

	/// Applications do not see one of the client's controllers.
	pub(crate) fn pads_fail(&self) -> bool {
		self.padless.load(Relaxed) != 0
	}

	/// The client does something that it may not.
	pub(crate) fn input_refused(&self) -> bool {
		self.refused_at(self.now())
	}

	fn refused_at(&self, now: u64) -> bool {
		let refused = self.refused.load(Relaxed);
		refused != Self::NEVER && now.saturating_sub(refused) < REFUSED_FOR.as_millis() as u64
	}

	fn now(&self) -> u64 {
		self.since.elapsed().as_millis() as u64
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refused_input_is_a_problem_for_a_while() {
		let trouble = InputTrouble::default();
		assert!(!trouble.input_refused());
		trouble.refuse();
		assert!(trouble.input_refused());
		let last = trouble.now() + REFUSED_FOR.as_millis() as u64;
		assert!(!trouble.refused_at(last));
		trouble.forget_refusals();
		assert!(!trouble.input_refused());
	}

	#[test]
	fn each_controller_is_told_apart() {
		let trouble = InputTrouble::default();
		trouble.pad(0, false);
		trouble.pad(15, false);
		trouble.pad(0, true);
		assert!(trouble.pads_fail());
		trouble.keep_pads(0b1);
		assert!(!trouble.pads_fail(), "controller 15 was unplugged");
	}
}
