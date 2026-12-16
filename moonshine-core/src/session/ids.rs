//! Identifiers of sessions, transitions and client authorizations.
//!
//! All three are counters, so plain integers would let one stand in for
//! another: an authorization generation changes with every `/launch` and
//! `/resume`, while the session epoch stays the same for the application's
//! whole lifetime.

use std::fmt;

macro_rules! counter_id {
	($(#[$doc:meta])* $name:ident) => {
		$(#[$doc])*
		#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
		pub struct $name(u64);

		impl $name {
			/// The first identifier a server process hands out; the default
			/// value (zero) never names an existing one.
			pub(crate) const FIRST: Self = Self(1);

			pub const fn get(self) -> u64 {
				self.0
			}

			/// Return the current identifier and advance to the next one.
			pub(crate) fn advance(&mut self) -> Self {
				let current = *self;
				self.0 += 1;
				current
			}
		}

		impl fmt::Display for $name {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				self.0.fmt(f)
			}
		}
	};
}

counter_id! {
	/// Lifetime of one session, from launch to completed teardown. Unaffected
	/// by clients that leave, resume or take over.
	SessionEpoch
}

counter_id! {
	/// Authorization created by one `/launch` or `/resume`. Media, control and
	/// RTSP serve only the current one; it is never reused within a server
	/// process.
	AuthorizationGeneration
}

counter_id! {
	/// One transition of the session manager's lifecycle.
	TransitionId
}

impl SessionEpoch {
	/// The session a management document or request names.
	pub(crate) const fn from_document(epoch: u64) -> Self {
		Self(epoch)
	}
}

// Outside tests only the session manager creates these, by advancing its
// counters, so a worker can never make up an authorization.
#[cfg(test)]
impl SessionEpoch {
	pub(crate) const fn new(value: u64) -> Self {
		Self(value)
	}
}

#[cfg(test)]
impl AuthorizationGeneration {
	pub(crate) const fn new(value: u64) -> Self {
		Self(value)
	}
}
