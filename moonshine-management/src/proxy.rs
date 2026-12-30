//! Client-side proxies. The daemon implements the same method and signal
//! names; every structured value is a JSON document described in [`crate::dto`].

/// Proxy for the daemon's management interface.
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
	/// Managed display state, independent of media workers.
	fn get_desktop(&self) -> zbus::Result<String>;
	fn authorize_desktop(&self) -> zbus::Result<()>;
	fn restore_desktop(&self) -> zbus::Result<String>;
	/// End the current session through the daemon's canonical teardown. This
	/// also stops the launched application.
	fn end_session(&self) -> zbus::Result<()>;
	/// Shut down normally and start again (ends a running session).
	fn restart(&self) -> zbus::Result<()>;
	/// Show the desktop tray again after it was hidden from its menu (no
	/// effect without a desktop session or with the tray turned off).
	fn show_tray(&self) -> zbus::Result<()>;

	/// [`crate::dto::PairingSnapshot`].
	fn get_pairing(&self) -> zbus::Result<String>;
	/// Approve exactly the pending request identified by `request` with the
	/// PIN shown by the client. `label` optionally names the client once paired.
	fn approve_pairing(&self, client_id: &str, request: &str, pin: &str, label: &str) -> zbus::Result<()>;
	/// Reject exactly the pending request identified by `request`.
	fn reject_pairing(&self, client_id: &str, request: &str) -> zbus::Result<()>;

	/// [`crate::dto::ClientsSnapshot`].
	fn get_clients(&self) -> zbus::Result<String>;
	/// Revoke one paired certificate (and its known client IDs).
	fn revoke_client(&self, fingerprint: &str) -> zbus::Result<()>;
	/// Set (or clear, with an empty string) the operator's name for a client.
	fn rename_client(&self, fingerprint: &str, label: &str) -> zbus::Result<()>;
	/// Set what a paired client may do: [`crate::dto::ClientPermissions`] as
	/// JSON.
	fn set_client_permissions(&self, fingerprint: &str, permissions: &str) -> zbus::Result<()>;
	/// Set how a paired client's streams differ from the configuration:
	/// [`crate::dto::ClientSettings`] as JSON.
	fn set_client_settings(&self, fingerprint: &str, settings: &str) -> zbus::Result<()>;

	/// Whether a paired client is offered Desktop Mode, if it has the Main console:
	/// [`crate::dto::ClientSettings::desktop_mode`], without its other settings.
	fn allow_desktop_mode(&self, fingerprint: &str, allowed: bool) -> zbus::Result<()>;

	/// [`crate::dto::ConsolesSnapshot`].
	fn get_consoles(&self) -> zbus::Result<String>;
	/// Add the console that `console`, a [`crate::dto::NewConsole`] as JSON, describes; returns
	/// its [`crate::dto::Console`]. Fails with `Conflict` if its name is taken.
	fn create_console(&self, console: &str) -> zbus::Result<String>;
	/// Set a console's [`crate::dto::ConsoleSettings`], as JSON, for its next session; returns
	/// its [`crate::dto::Console`].
	fn change_console(&self, id: &str, settings: &str) -> zbus::Result<String>;
	/// Assign the paired clients with the fingerprints `clients` to the console `id`, or with
	/// [`crate::dto::HOST_CONSOLE`] to the Main console, and take it from all others. A client's first
	/// console takes the place of the Main console, which it had because it was assigned to none; one
	/// that has no console left has the Main console again. Changes nothing if it fails: with
	/// `NotFound` for an unknown console or a client that is not paired, with `Invalid` for a client
	/// with too many consoles.
	fn set_console_clients(&self, id: &str, clients: &[String]) -> zbus::Result<()>;
	/// Delete the settings, sign-ins and saves in a console, and with `remove_games` also the
	/// games that it installed and its changes to shared ones. Fails with `Conflict` while a
	/// session runs in it.
	fn reset_console(&self, id: &str, remove_games: bool) -> zbus::Result<()>;
	/// Delete a console with its files. Fails with `Conflict` while a session runs in it, while
	/// the configuration names it and, unless `clear_clients` takes it from them, while clients are
	/// assigned to it. One that has no console left has the Main console then.
	fn delete_console(&self, id: &str, clear_clients: bool) -> zbus::Result<()>;
	/// Begin to copy a console to a new one, with its files and settings but no client, as `copy`, a
	/// [`crate::dto::NewConsoleCopy`] as JSON, says. How it goes is in
	/// [`crate::dto::ConsolesSnapshot::copy`]. Fails with `Conflict` while a session runs in the
	/// console, while another copy runs and if the name is taken.
	fn copy_console(&self, id: &str, copy: &str) -> zbus::Result<()>;
	/// Stop the copy that runs, of which nothing stays. Without one, forget how the last one ended.
	fn cancel_console_copy(&self) -> zbus::Result<()>;
	/// [`crate::dto::SharedGamesSnapshot`].
	fn get_shared_games(&self) -> zbus::Result<String>;

	/// [`crate::dto::ConfigDocument`].
	fn get_config(&self) -> zbus::Result<String>;
	/// [`crate::dto::ConfigSchema`].
	fn get_config_schema(&self) -> zbus::Result<String>;
	/// Validate a complete configuration value without writing it;
	/// returns [`crate::dto::ValidationReport`].
	fn validate_config(&self, values: &str) -> zbus::Result<String>;
	/// Validate and persist a complete configuration value; returns
	/// [`crate::dto::SaveOutcome`]. Fails with `Conflict` if the file changed
	/// since `base_revision` was read.
	fn save_config(&self, values: &str, base_revision: &str) -> zbus::Result<String>;

	/// Latest [`crate::dto::StreamStats`], or JSON `null`.
	fn get_stats(&self) -> zbus::Result<String>;

	/// Recent [`crate::dto::ServerEvent`]s, oldest first, as a JSON array.
	fn get_events(&self) -> zbus::Result<String>;
	/// Run the host checks again and return the [`crate::dto::HealthReport`].
	/// While a session runs, checks that would disturb it (GPU encoder
	/// probes, port binding) report their startup result instead.
	fn run_health_check(&self) -> zbus::Result<String>;
	/// [`crate::dto::DiagnosticReport`].
	fn get_diagnostic_report(&self) -> zbus::Result<String>;
	/// A redacted support bundle: a gzip-compressed tar archive with the
	/// diagnostic report, recent statistics, host and GPU details, the
	/// configuration and the service log. See `pyroshine diag`.
	fn get_support_bundle(&self) -> zbus::Result<Vec<u8>>;

	/// [`crate::dto::LibrarySnapshot`].
	fn get_library(&self) -> zbus::Result<String>;
	/// Scan every application source now. Returns once the scan is queued;
	/// `LibraryChanged` reports its progress and result.
	fn rescan_library(&self) -> zbus::Result<()>;
	/// Hide (or show again) a discovered application from clients. The
	/// choice persists across restarts. Manual entries cannot be hidden.
	fn set_application_hidden(&self, key: &str, hidden: bool) -> zbus::Result<()>;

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
	fn pairing_requested(&self, request: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn pairing_resolved(&self, resolution: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn clients_changed(&self, snapshot: String) -> zbus::Result<()>;
	/// A new [`crate::dto::ConsolesSnapshot`]: a console, its clients, its sizes or whether a
	/// session runs in it changed.
	#[zbus(signal)]
	fn consoles_changed(&self, snapshot: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn config_saved(&self, saved: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn stats_updated(&self, stats: String) -> zbus::Result<()>;
	#[zbus(signal)]
	fn server_event(&self, event: String) -> zbus::Result<()>;
	/// A new [`crate::dto::HealthReport`] (after `RunHealthCheck`).
	#[zbus(signal)]
	fn health_changed(&self, report: String) -> zbus::Result<()>;
	/// A new [`crate::dto::LibrarySnapshot`] (scan started or finished,
	/// catalog changed). Sent while a web interface page is open.
	#[zbus(signal)]
	fn library_changed(&self, snapshot: String) -> zbus::Result<()>;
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
