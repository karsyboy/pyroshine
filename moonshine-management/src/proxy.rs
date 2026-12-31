//! Client-side proxies. The daemon implements the same method and signal
//! names; every structured value is a JSON document described in [`crate::dto`].

/// Proxy for the daemon's management interface: what the tray and the commands
/// call. `get_clients` and `revoke_client` are for administrators without a
/// browser (`docs/SECURITY_ADMINISTRATION.md`).
#[zbus::proxy(
	interface = "io.github.karsyboy.Pyroshine.Management1",
	default_service = "io.github.karsyboy.Pyroshine",
	default_path = "/io/github/karsyboy/Pyroshine"
)]
pub trait Management {
	/// [`crate::dto::ServerInfo`].
	fn get_server(&self) -> zbus::Result<String>;
	/// [`crate::dto::SessionSnapshot`].
	fn get_session(&self) -> zbus::Result<String>;
	/// End the current session through the daemon's canonical teardown. This
	/// also stops the launched application.
	fn end_session(&self) -> zbus::Result<()>;
	/// Show the desktop tray again after it was hidden from its menu (no
	/// effect without a desktop session or with the tray turned off).
	fn show_tray(&self) -> zbus::Result<()>;

	/// [`crate::dto::PairingSnapshot`].
	fn get_pairing(&self) -> zbus::Result<String>;
	/// Approve exactly the pending request identified by `request` with the
	/// PIN shown by the client. `label` optionally names the client once paired.
	fn approve_pairing(&self, client_id: &str, request: &str, pin: &str, label: &str) -> zbus::Result<()>;

	/// [`crate::dto::ClientsSnapshot`].
	fn get_clients(&self) -> zbus::Result<String>;
	/// Revoke one paired certificate (and its known client IDs).
	fn revoke_client(&self, fingerprint: &str) -> zbus::Result<()>;

	/// A redacted support bundle: a gzip-compressed tar archive with the
	/// diagnostic report, recent statistics, host and GPU details, the
	/// configuration and the service log. See `pyroshine diag`.
	fn get_support_bundle(&self) -> zbus::Result<Vec<u8>>;

	/// The web management interface's address on this host (for example
	/// `http://127.0.0.1:47990/`), or an empty string when it is disabled.
	fn get_web_url(&self) -> zbus::Result<String>;
	/// A one-time code that sets the web administrator password within 15
	/// minutes. Fails with `Conflict` once a password is set, unless `reset`
	/// (which also signs out every browser when the code is used).
	fn create_web_setup_code(&self, reset: bool) -> zbus::Result<String>;

	#[zbus(signal)]
	fn session_changed(&self, snapshot: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn pairing_changed(&self, snapshot: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn pairing_resolved(&self, resolution: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn server_event(&self, event: String) -> zbus::Result<()>;
}

/// Proxy for the running desktop tray.
#[zbus::proxy(
	interface = "io.github.karsyboy.PyroshineUi1",
	default_service = "io.github.karsyboy.PyroshineUi",
	default_path = "/io/github/karsyboy/PyroshineUi"
)]
pub trait Ui {
	/// Open the web interface at `page` (for example `dashboard` or
	/// `clients?request=<token>`) in the default browser.
	fn show(&self, page: &str) -> zbus::Result<()>;
	/// [`Self::show`], passing the XDG activation token the caller received
	/// for the user's action, so the browser may take focus on Wayland.
	fn activate(&self, page: &str, activation_token: &str) -> zbus::Result<()>;
}
