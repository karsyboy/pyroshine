//! What goes wrong with a client's input, for the Stream Doctor.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Refused input stays a problem this long after the last of it.
const REFUSED_FOR: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct InputTrouble {
	/// Controllers for which no virtual one could be made.
	padless: AtomicU16,
	/// When the client last sent input that its permissions do not allow.
	refused: Mutex<Option<Instant>>,
}

impl InputTrouble {
	pub(super) fn pad(&self, index: usize, made: bool) {
		let bit = 1u16.checked_shl(index as u32).unwrap_or(0);
		if made {
			self.padless.fetch_and(!bit, Ordering::Relaxed);
		} else {
			self.padless.fetch_or(bit, Ordering::Relaxed);
		}
	}

	/// Only the controllers in `mask` are still connected.
	pub(super) fn keep_pads(&self, mask: u16) {
		self.padless.fetch_and(mask, Ordering::Relaxed);
	}

	pub(super) fn refuse(&self) {
		*self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
	}

	/// The client that this was about is gone.
	pub(super) fn forget(&self) {
		self.keep_pads(0);
		*self.refused.lock().unwrap_or_else(PoisonError::into_inner) = None;
	}

	/// Applications do not see one of the client's controllers.
	pub(crate) fn pads_fail(&self) -> bool {
		self.padless.load(Ordering::Relaxed) != 0
	}

	pub(crate) fn input_refused(&self) -> bool {
		let refused = *self.refused.lock().unwrap_or_else(PoisonError::into_inner);
		refused.is_some_and(|at| at.elapsed() < REFUSED_FOR)
	}
}
