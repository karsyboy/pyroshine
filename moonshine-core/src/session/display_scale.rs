//! Scale of the isolated output, as requested by the current control peer.

use tokio::sync::watch;

use super::AuthorizationReceiver;
use super::ids::AuthorizationGeneration;
use super::status::ClientPresence;

pub(crate) const STEPS: [u16; 9] = [75, 100, 125, 150, 175, 200, 225, 250, 300];

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct DisplayScale {
	pub previous: u16,
	pub current: u16,
	pub recommended: u16,
}

impl DisplayScale {
	pub(crate) fn percent(scale: f64) -> u16 {
		(scale * 100.0).round() as u16
	}
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum ScaleError {
	NoStream,
	Busy,
	Unsupported,
	Stopped,
}

/// Recheck at the compositor, where the scale actually changes. Keeping the
/// authorization read guard across the synchronous update orders it against a
/// grant replacement without holding the manager's mutex across an await.
pub(crate) struct ScalePeer {
	pub authorization: AuthorizationReceiver,
	pub presence: watch::Receiver<ClientPresence>,
	pub generation: AuthorizationGeneration,
}

impl ScalePeer {
	pub(crate) fn apply<T>(&self, require_attached: bool, action: impl FnOnce() -> T) -> Result<T, ScaleError> {
		let grant = self.authorization.borrow();
		let peer = self.presence.borrow();
		let attached = peer.generation == self.generation && peer.attached;
		if grant.generation() != self.generation || grant.dismissed() || (require_attached && !attached) {
			return Err(ScaleError::NoStream);
		}
		Ok(action())
	}
}
