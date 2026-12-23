//! What a conventional encoder still owes the client after a loss.
//!
//! The client numbers the frames it receives from 1 within an epoch; the
//! encoder counts every picture it was given (its display order). The packet
//! consumer numbers frames as it sends them, and the display order advances
//! once per submitted frame, so within an epoch
//!
//! ```text
//! display order = epoch_base + (client frame number - 1 - skipped)
//! ```
//!
//! where `skipped` are the frames that the client already had from an earlier
//! encoder of the same epoch.
//!
//! A rare readback drop can skew this by a frame, which at worst invalidates
//! one reference too many and ends in a (safe) IDR.

/// How to answer the client's report of frames it could not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LossAnswer {
	/// The frame that answers an earlier report has not reached the client yet.
	AlreadyAnswered,
	/// The numbers are ambiguous (wrapped or not sent yet), so no reference is
	/// known to be safe.
	KeyFrame,
	/// Stop predicting from this display order and everything after it.
	InvalidateFrom(u64),
}

#[derive(Debug, Default)]
pub(super) struct LossRecovery {
	/// A key frame was requested from the encoder but not submitted. Kept
	/// across iterations, so a recovery that cannot be admitted yet is retried.
	pub(super) key_frame: bool,
	/// References were invalidated and the frame that recovers from it is not
	/// submitted: the client drops everything until it arrives, so a static
	/// screen encodes its last frame again.
	pub(super) replay: bool,
	/// Display order the next submitted frame will carry.
	submitted: u64,
	/// Display order of the epoch's first frame.
	epoch_base: u64,
	/// The client's frames from before this encoder.
	skipped: u32,
	/// The last invalidation: its first lost display order, and the display
	/// order of the frame answering it.
	answered: Option<(u64, u64)>,
}

impl LossRecovery {
	/// A new encoder for a client that already received `skipped` frames.
	pub(super) fn continuing(skipped: u32) -> Self {
		Self {
			skipped,
			..Self::default()
		}
	}

	/// Start an epoch at `next` with a key frame: the client's numbering
	/// restarts and nothing it lost before matters.
	pub(super) fn restart(&mut self, next: u64) {
		*self = Self {
			key_frame: true,
			submitted: next,
			epoch_base: next,
			..Self::default()
		};
	}

	/// Decide how to answer the loss of the client's frames `first..=last`.
	pub(super) fn lost(&self, first: u32, last: u32) -> LossAnswer {
		if first == 0 || first > last || self.submitted - self.epoch_base >= u64::from(u32::MAX) {
			return LossAnswer::KeyFrame;
		}
		// This encoder began with a key frame, which answers what came before.
		if last <= self.skipped {
			return LossAnswer::AlreadyAnswered;
		}
		let at = |frame: u32| self.epoch_base + u64::from(frame.saturating_sub(1).saturating_sub(self.skipped));
		let first = at(first);
		if covered_by(self.answered, first, at(last)) {
			return LossAnswer::AlreadyAnswered;
		}
		LossAnswer::InvalidateFrom(first)
	}

	/// The display order of the client's frame `frame`, if it was sent.
	pub(super) fn display_order(&self, frame: u32) -> Option<u64> {
		let place = u64::from(frame.checked_sub(1)?.checked_sub(self.skipped)?);
		(place < self.submitted - self.epoch_base && self.submitted - self.epoch_base < u64::from(u32::MAX))
			.then(|| self.epoch_base + place)
	}

	/// The encoder dropped the references from `first` on. Without a surviving
	/// one (`recovered` is false) the next frame is a key frame instead.
	pub(super) fn invalidated(&mut self, first: u64, recovered: bool) {
		if recovered {
			self.replay = true;
		} else {
			self.key_frame = true;
		}
		self.answered = Some((first, self.submitted));
	}

	/// A frame was submitted; `next` is the display order after it. Returns
	/// whether it is the frame that recovers from an invalidation.
	pub(super) fn submitted(&mut self, next: u64) -> bool {
		self.key_frame = false;
		self.submitted = next;
		std::mem::take(&mut self.replay)
	}

	/// Whether the client waits for a frame even if the screen does not change.
	pub(super) fn awaits_frame(&self) -> bool {
		self.key_frame || self.replay
	}
}

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`. The client reports every
/// frame it drops until that answer reaches it; a request that reaches the
/// answering frame means the answer was lost too.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn another_encoder_goes_on_with_the_clients_numbers() {
		let mut recovery = LossRecovery::continuing(500);
		recovery.submitted(20);
		assert_eq!(recovery.display_order(501), Some(0));
		assert_eq!(recovery.display_order(500), None);
		assert_eq!(recovery.lost(490, 500), LossAnswer::AlreadyAnswered);
		// The key frame itself was lost too.
		assert_eq!(recovery.lost(499, 502), LossAnswer::InvalidateFrom(0));
		assert_eq!(recovery.lost(511, 512), LossAnswer::InvalidateFrom(10));
	}

	/// An epoch that started at display order 100 and submitted `frames`.
	fn epoch(frames: u64) -> LossRecovery {
		let mut recovery = LossRecovery::default();
		recovery.restart(100);
		recovery.submitted(100 + frames);
		recovery
	}

	#[test]
	fn client_frames_map_to_display_orders_of_their_epoch() {
		let recovery = epoch(20);
		assert_eq!(recovery.lost(1, 1), LossAnswer::InvalidateFrom(100));
		assert_eq!(recovery.lost(11, 12), LossAnswer::InvalidateFrom(110));
		assert_eq!(recovery.display_order(1), Some(100));
		assert_eq!(recovery.display_order(20), Some(119));
		assert_eq!(recovery.display_order(21), None, "not sent yet");
		assert_eq!(recovery.display_order(0), None);
	}

	#[test]
	fn ambiguous_ranges_ask_for_a_key_frame() {
		let recovery = epoch(20);
		assert_eq!(recovery.lost(0, 3), LossAnswer::KeyFrame);
		assert_eq!(recovery.lost(5, 4), LossAnswer::KeyFrame);
		assert_eq!(epoch(u64::from(u32::MAX)).lost(1, 1), LossAnswer::KeyFrame, "wrapped");
	}

	#[test]
	fn repeated_reports_are_answered_once_until_the_answer_is_lost() {
		let mut recovery = epoch(20);
		recovery.invalidated(110, true);
		assert!(recovery.awaits_frame());
		assert!(recovery.submitted(121), "the next frame carries the answer");
		assert!(!recovery.submitted(122), "and only that one");
		// Frames 11..=20 (110..=119) were lost before the answer (120).
		assert_eq!(recovery.lost(11, 20), LossAnswer::AlreadyAnswered);
		assert_eq!(recovery.lost(15, 20), LossAnswer::AlreadyAnswered);
		assert_eq!(
			recovery.lost(11, 21),
			LossAnswer::InvalidateFrom(110),
			"the answer was lost too"
		);
		assert_eq!(
			recovery.lost(10, 12),
			LossAnswer::InvalidateFrom(109),
			"an earlier loss is new"
		);
	}

	#[test]
	fn no_surviving_reference_means_a_key_frame() {
		let mut recovery = epoch(20);
		recovery.invalidated(110, false);
		assert!(recovery.key_frame && !recovery.replay);
		assert!(!recovery.submitted(121));
		assert!(!recovery.awaits_frame());
	}

	#[test]
	fn a_new_epoch_forgets_the_losses_of_the_old_one() {
		let mut recovery = epoch(20);
		recovery.invalidated(110, true);
		recovery.restart(140);
		assert!(recovery.key_frame && !recovery.replay);
		recovery.submitted(150);
		assert_eq!(recovery.lost(1, 1), LossAnswer::InvalidateFrom(140));
	}
}
