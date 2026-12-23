//! What this host advertises beyond stock Moonlight, as Nightjar and the hosts
//! of the Sunshine family define it.
//!
//! A client learns about an extension from `/serverinfo` ([`serverinfo_fields`])
//! or from DESCRIBE ([`describe_lines`]), and may then wait for the host's
//! answer or turn its own handling off. Both are built here so they cannot
//! disagree, and only for messages the control stream handles
//! (`control::protocol` has the test).

use crate::session::capture::phase_lock;
use crate::session::stream::control::input::gamepad::ControllerIdentity;

/// What depends on the session a DESCRIBE answers for.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SessionOffers {
	/// Display phase lock: only Game Mode owns its capture clock.
	pub phase_lock: bool,
}

/// The Rubylight control messages a client may send to a session with `offers`.
/// Clients send them only when they are listed.
pub(crate) fn control_messages(offers: SessionOffers) -> Vec<u16> {
	let mut messages = Vec::new();
	if offers.phase_lock {
		messages.push(phase_lock::REPORT_MESSAGE_TYPE);
	}
	messages
}

/// The extension lines of a DESCRIBE answer, each ending in CRLF.
pub(crate) fn describe_lines(offers: SessionOffers) -> String {
	let messages = control_messages(offers);
	if messages.is_empty() {
		return String::new();
	}
	let ids: Vec<_> = messages.iter().map(|id| format!("{id:#06x}")).collect();
	format!("a=x-rl-control:{}\r\n", ids.join(","))
}

/// The extension elements of every `/serverinfo`.
pub(crate) fn serverinfo_fields() -> String {
	// Nightjar then names each controller's USB identity before its arrival,
	// from which the native virtual models are chosen.
	format!(
		"<ControllerIdentityVersion>{}</ControllerIdentityVersion>",
		ControllerIdentity::VERSION
	)
}
