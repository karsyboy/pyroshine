//! Confirmation before a `/launch` replaces the running application.

use crate::session::ids::SessionEpoch;
use std::collections::HashMap;

/// Vibepollo's prompt for replacing the running application. Clients match
/// this text exactly to ask the user, then repeat the launch to confirm.
pub(super) const REPLACEMENT_CONFIRMATION: &str =
	"An app is already running. Launch this app again within 60 seconds to confirm that you want to close it.";

/// How long a client has to confirm a replacement.
pub(super) const REPLACEMENT_CONFIRMATION_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// One pending replacement per client certificate.
#[derive(Default)]
pub(super) struct ReplacementConfirmations(HashMap<String, PendingReplacement>);

pub(super) struct PendingReplacement {
	/// Session epoch of the application to be replaced.
	epoch: SessionEpoch,
	requested: i32,
	expires: std::time::Instant,
}

impl ReplacementConfirmations {
	/// True when `client` repeats an unexpired request for `requested` against
	/// the same session; otherwise (re)arm the confirmation and return false.
	pub(super) fn arm_or_confirm(
		&mut self,
		client: &str,
		epoch: SessionEpoch,
		requested: i32,
		now: std::time::Instant,
	) -> bool {
		self.0.retain(|_, pending| pending.expires > now);
		if self
			.0
			.remove(client)
			.is_some_and(|pending| pending.epoch == epoch && pending.requested == requested)
		{
			return true;
		}
		self.0.insert(
			client.to_string(),
			PendingReplacement {
				epoch,
				requested,
				expires: now + REPLACEMENT_CONFIRMATION_WINDOW,
			},
		);
		false
	}
}
