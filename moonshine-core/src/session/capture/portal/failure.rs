//! Desktop capture failures as the operator and the client see them.

use super::dbus::PortalError;
use super::desktop::DesktopKind;
use crate::session::failure::SessionFailure;
use std::sync::{Arc, OnceLock};

/// A thread failure with its operator-facing classification.
pub(super) type FailureSlot = Arc<OnceLock<SessionFailure>>;

pub(super) fn portal_failure(error: &PortalError, desktop: Option<DesktopKind>) -> SessionFailure {
	match error {
		PortalError::Unavailable(reason) => SessionFailure::new(
			"desktop_portal_unavailable",
			format!("The desktop does not offer screen capture to Pyroshine ({reason})."),
		)
		.with_hint(
			"Install the desktop's portal backend (xdg-desktop-portal-kde on Plasma, \
			 xdg-desktop-portal-gnome on GNOME) and log in again.",
		),
		PortalError::Denied => SessionFailure::new(
			"desktop_capture_denied",
			"Screen sharing was declined on the host desktop.",
		)
		.with_hint(consent_hint(desktop)),
		PortalError::TimedOut => SessionFailure::new(
			"desktop_consent_timeout",
			"Nobody answered the host desktop's screen-sharing request.",
		)
		.with_hint(consent_hint(desktop)),
		PortalError::Failed(reason) => SessionFailure::new(
			"desktop_capture_failed",
			format!("The desktop's screen capture failed: {reason}."),
		)
		.with_hint(crate::session::failure::SEE_SERVICE_LOG),
	}
}

fn consent_hint(desktop: Option<DesktopKind>) -> &'static str {
	match desktop {
		Some(DesktopKind::Kde) => {
			"Accept the request on the host once and keep \"Allow restoring\" checked, or allow \
			 Pyroshine permanently: flatpak permission-set kde-authorized remote-desktop pyroshine yes"
		},
		Some(DesktopKind::Gnome) => {
			"Accept the request on the host once and keep \"Remember this selection\" checked; \
			 later sessions then start without asking."
		},
		_ => "Authorize remote keyboard and pointer access on the host; saved permissions may be reused.",
	}
}

pub(super) fn capture_failure(code: &'static str, message: impl Into<String>) -> SessionFailure {
	SessionFailure::new(code, message).with_hint(crate::session::failure::SEE_SERVICE_LOG)
}

/// A failure of the host rather than of the desktop: `what` and the error.
pub(super) fn failed<E: std::fmt::Display>(what: &'static str) -> impl Fn(E) -> SessionFailure {
	move |error| capture_failure("desktop_capture_failed", format!("{what}: {error}."))
}

pub(super) fn insert_error<T>(error: calloop::InsertError<T>) -> SessionFailure {
	capture_failure(
		"desktop_capture_failed",
		format!("Cannot watch an event source: {}.", error.error),
	)
}
