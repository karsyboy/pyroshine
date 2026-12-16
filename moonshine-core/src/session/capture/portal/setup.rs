//! Opens the portal session: consent, the PipeWire node and input.

use super::dbus::{PortalError, PortalSession, SessionRequest};
use super::desktop::{DesktopKind, DesktopSession};
use crate::session::failure::SessionFailure;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use super::config::{APP_ID, Consent, PortalCaptureConfig};
use super::failure::{capture_failure, portal_failure};
use super::{dbus, desktop, device, token};

/// How long the desktop's consent dialog may stay unanswered. Bounded by the
/// launch request (`APP_LAUNCH_HTTP_TIMEOUT_SECS`).
pub(super) const CONSENT_TIMEOUT: Duration = Duration::from_secs(45);

/// Everything the portal handed over for one session.
pub(super) struct PortalSetup {
	pub(super) desktop: DesktopSession,
	pub(super) session: Option<PortalSession>,
	pub(super) consent: Consent,
}

pub(super) async fn setup(
	config: &PortalCaptureConfig,
	desktop_kind: &OnceLock<DesktopKind>,
) -> Result<PortalSetup, SessionFailure> {
	let connection = crate::runtime::desktop_bus().await.map_err(|error| {
		SessionFailure::new(
			"desktop_session_unavailable",
			format!("Pyroshine cannot reach the desktop's session bus: {error}."),
		)
		.with_hint("Desktop Mode streams the desktop of the user Pyroshine runs as; log in to it first.")
	})?;
	let desktop = desktop::discover(&connection).await.map_err(|unavailable| {
		SessionFailure::new(
			"desktop_session_unavailable",
			format!("There is no desktop to stream: {unavailable}."),
		)
		.with_hint("Log in to a Wayland desktop session (Plasma, GNOME) as the user Pyroshine runs as.")
	})?;
	let _ = desktop_kind.set(desktop.kind);
	tracing::info!(
		desktop = desktop.kind.as_str(),
		current_desktop = desktop.current_desktop,
		socket = %desktop.wayland_socket.display(),
		"Starting Desktop Mode"
	);
	// A capability probe never changes outputs. Consent is obtained before the
	// guard begins the durable display transaction.
	let support = crate::desktop::status().map_err(|e| capture_failure("desktop_guard_unavailable", e))?;
	if !support.supported {
		return Err(capture_failure(
			"desktop_capture_unsupported",
			support.reason.unwrap_or_else(|| "Desktop Mode is unsupported".into()),
		));
	}
	if !config.desktop.input {
		return Ok(PortalSetup {
			desktop,
			session: None,
			consent: Consent::Requested,
		});
	}
	dbus::register(&connection, APP_ID).await;
	let restore_token = config.restore_token.as_deref().and_then(token::load);
	let offered = restore_token.is_some();
	let session = PortalSession::start(&connection, SessionRequest { restore_token })
		.await
		.map_err(|e| {
			if matches!(e, PortalError::Denied | PortalError::Failed(_))
				&& let Some(path) = &config.restore_token
			{
				token::forget(path);
			}
			portal_failure(&e, Some(desktop.kind))
		})?;
	let required = dbus::DEVICE_KEYBOARD | dbus::DEVICE_POINTER;
	if session.devices & required != required {
		let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
		return Err(capture_failure(
			"desktop_input_denied",
			"Desktop Mode requires keyboard and pointer authorization",
		));
	}
	if let (Some(path), Some(token)) = (&config.restore_token, &session.restore_token) {
		token::store(path, token);
	}
	Ok(PortalSetup {
		desktop,
		session: Some(session),
		consent: if offered { Consent::Restored } else { Consent::Requested },
	})
}

/// The desktop's announced device is authoritative. When feedback is absent,
/// an explicit desktop GPU or an unambiguous single render node is required.
pub(super) fn capture_render_node(
	config: &PortalCaptureConfig,
	desktop: &DesktopSession,
) -> Result<PathBuf, SessionFailure> {
	let main = device::compositor_main_device(&desktop.wayland_socket).map_err(|error| {
		capture_failure(
			"desktop_capture_failed",
			format!("Cannot identify the desktop's GPU: {error}."),
		)
	})?;
	let configured = config
		.desktop
		.gpu
		.as_ref()
		.map(|_| {
			crate::healthcheck::find_render_node_without_override(&config.desktop.gpu)
				.map_err(|error| capture_failure("desktop_gpu_mismatch", error))
		})
		.transpose()?;
	if let Some(main) = main {
		let node = device::render_node(main).ok_or_else(|| {
			capture_failure(
				"desktop_gpu_mismatch",
				"The desktop's announced DRM device has no render node",
			)
		})?;
		if let Some(configured) = configured {
			let number = device::device_number(&node);
			if number.is_none() || number != device::device_number(&configured) {
				return Err(SessionFailure::new(
					"desktop_gpu_mismatch",
					format!(
						"The desktop renders on {} but desktop.gpu selects {}.",
						node.display(),
						configured.display()
					),
				)
				.with_hint("Remove desktop.gpu or select the desktop compositor's GPU."));
			}
		}
		return Ok(node);
	}
	if let Some(node) = configured {
		return Ok(node);
	}
	let nodes: Vec<_> = std::fs::read_dir("/dev/dri")
		.map_err(|e| capture_failure("desktop_capture_failed", format!("Cannot list render nodes: {e}")))?
		.filter_map(Result::ok)
		.filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
		.map(|entry| entry.path())
		.collect();
	match nodes.as_slice() {
		[node] => Ok(node.clone()),
		_ => Err(SessionFailure::new(
			"desktop_gpu_mismatch",
			"The desktop did not announce a DMA-BUF device and no unique render node is available.",
		)
		.with_hint("Set desktop.gpu to the GPU used by the desktop compositor.")),
	}
}
