//! The D-Bus adapter behind [`moonshine_management::INTERFACE`], used by the
//! desktop tray and `pyroshine pair`/`web`/`diag`/`open`. It has only what they
//! call, and what `docs/SECURITY_ADMINISTRATION.md` tells administrators to call:
//! `GetClients` and `RevokeClient`. Everything else is on the web interface.
//!
//! Every method checks that the caller runs as the same user as the daemon.
//! The private bus already only admits that user; the check keeps a
//! misconfigured bus from widening access to pairing, revocation and the
//! configuration file. Methods call the shared operations in `ops`; signals
//! are events of the hub (see `hub`).

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use moonshine_management::{BUS_NAME, ManagementError, OBJECT_PATH, UI_BUS_NAME};
use tokio::sync::broadcast;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;

use super::Management;
use super::hub::EventKind;
use super::observers::json;

/// Recorded in the log as who asked for an operation.
const ACTOR: &str = "dbus";

pub(super) struct ManagementInterface {
	pub(super) management: Arc<Management>,
}

async fn authorize(connection: &zbus::Connection, header: &Header<'_>) -> Result<(), ManagementError> {
	let sender = header
		.sender()
		.ok_or_else(|| ManagementError::AccessDenied("Unknown caller.".into()))?;
	let proxy = zbus::fdo::DBusProxy::new(connection)
		.await
		.map_err(|e| ManagementError::Failed(e.to_string()))?;
	let uid = proxy
		.get_connection_unix_user(sender.clone().into())
		.await
		.map_err(|e| ManagementError::AccessDenied(format!("Cannot identify the caller: {e}")))?;
	// SAFETY: geteuid has no preconditions and cannot fail.
	if uid != unsafe { libc::geteuid() } {
		tracing::warn!(%sender, uid, "Rejected management call from another user");
		return Err(ManagementError::AccessDenied(
			"Only the user running Pyroshine can manage it.".into(),
		));
	}
	Ok(())
}

/// Run `work` on the server's Tokio runtime and wait for it from zbus's executor.
async fn on_runtime<T: Send + 'static>(
	management: &Arc<Management>,
	work: impl Future<Output = Result<T, ManagementError>> + Send + 'static,
) -> Result<T, ManagementError> {
	management
		.runtime
		.spawn(work)
		.await
		.map_err(|e| ManagementError::Failed(format!("The operation was interrupted: {e}")))?
}

#[zbus::interface(name = "io.github.karsyboy.Pyroshine.Management1")]
impl ManagementInterface {
	async fn get_server(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		Ok(json(&self.management.op_server()))
	}

	async fn get_session(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		Ok(json(&self.management.op_session()))
	}

	async fn end_session(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<(), ManagementError> {
		authorize(connection, &header).await?;
		let management = self.management.clone();
		on_runtime(&self.management, async move { management.op_end_session(ACTOR).await }).await
	}

	async fn show_tray(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<(), ManagementError> {
		authorize(connection, &header).await?;
		self.management.op_show_tray();
		Ok(())
	}

	async fn get_pairing(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		Ok(json(&self.management.op_pairing()))
	}

	async fn approve_pairing(
		&self,
		client_id: &str,
		request: &str,
		pin: &str,
		label: &str,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<(), ManagementError> {
		authorize(connection, &header).await?;
		self.management
			.op_approve_pairing(client_id, request, pin, label, ACTOR)
	}

	async fn get_clients(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		self.management.op_clients().map(|clients| json(&clients))
	}

	async fn revoke_client(
		&self,
		fingerprint: &str,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<(), ManagementError> {
		authorize(connection, &header).await?;
		let management = self.management.clone();
		let fingerprint = fingerprint.to_string();
		on_runtime(&self.management, async move {
			management.op_revoke_client(&fingerprint, ACTOR).await
		})
		.await
	}

	async fn get_support_bundle(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<Vec<u8>, ManagementError> {
		authorize(connection, &header).await?;
		let management = self.management.clone();
		on_runtime(&self.management, async move { management.op_support_bundle().await }).await
	}

	/// The browser address of the web management interface, or an empty
	/// string when it is disabled. The tray and launcher open it.
	async fn get_web_url(
		&self,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		Ok(self.management.web_url().unwrap_or_default())
	}

	/// Issue a one-time code that sets (or, after `reset`, replaces) the web
	/// administrator password. Only the user running Pyroshine can ask, so
	/// the code proves that the browser's operator controls this account.
	async fn create_web_setup_code(
		&self,
		reset: bool,
		#[zbus(connection)] connection: &zbus::Connection,
		#[zbus(header)] header: Header<'_>,
	) -> Result<String, ManagementError> {
		authorize(connection, &header).await?;
		let management = self.management.clone();
		on_runtime(&self.management, async move { management.op_create_setup_code(reset) }).await
	}

	#[zbus(signal)]
	pub(super) async fn session_changed(emitter: &SignalEmitter<'_>, snapshot: &str) -> zbus::Result<()>;
	#[zbus(signal)]
	pub(super) async fn pairing_changed(emitter: &SignalEmitter<'_>, snapshot: &str) -> zbus::Result<()>;
	#[zbus(signal)]
	pub(super) async fn pairing_resolved(emitter: &SignalEmitter<'_>, resolution: &str) -> zbus::Result<()>;
	#[zbus(signal)]
	pub(super) async fn server_event(emitter: &SignalEmitter<'_>, event: &str) -> zbus::Result<()>;
}

/// The first wait before connecting again to a bus that is not there yet, and the longest.
const RECONNECT_DELAY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// Serve the same management interface on a bus, reconnecting after it is
/// replaced. Desktop presence belongs only to the desktop transport.
pub(super) async fn serve(
	management: Arc<Management>,
	bus: impl Fn() -> zbus::Result<zbus::connection::Builder<'static>>,
) {
	serve_transport(management, bus, true).await;
}

pub(super) async fn serve_transport(
	management: Arc<Management>,
	bus: impl Fn() -> zbus::Result<zbus::connection::Builder<'static>>,
	desktop: bool,
) {
	let mut delay = RECONNECT_DELAY.0;
	let mut unavailable_reported = false;
	loop {
		// Subscribe before the name is visible to clients.
		let events = management.hub.subscribe();
		let connection = match bus().and_then(|builder| builder.name(BUS_NAME)).and_then(|builder| {
			builder.serve_at(
				OBJECT_PATH,
				ManagementInterface {
					management: management.clone(),
				},
			)
		}) {
			Ok(builder) => builder.build().await,
			Err(error) => Err(error),
		};
		match connection {
			Ok(connection) => {
				delay = RECONNECT_DELAY.0;
				unavailable_reported = false;
				tracing::info!(desktop, "Local management interface available");
				if let Ok(emitter) = SignalEmitter::new(&connection, OBJECT_PATH) {
					let emitter = emitter.into_owned();
					let disconnected = async {
						let mut stream = zbus::MessageStream::from(&connection);
						while let Some(Ok(_)) = stream.next().await {}
					};
					let presence = async {
						if desktop {
							follow_desktop(&connection, &management).await;
						} else {
							std::future::pending::<()>().await;
						}
					};
					tokio::select! {
						() = disconnected => {},
						() = presence => {},
						() = forward(events, &emitter) => {},
					}
				}
				if desktop {
					management.clients.set_operator_ui_present(false);
					management.hub.set_desktop_present(false);
				}
				tracing::debug!(desktop, "Management bus disconnected; reconnecting");
			},
			Err(error @ zbus::Error::NameTaken) => {
				tracing::warn!(desktop, %error, "Another process owns the management name");
				return;
			},
			Err(error) => {
				if !unavailable_reported {
					if desktop {
						tracing::debug!(%error, "Desktop session bus is not available");
					} else {
						tracing::debug!(%error, "Waiting for the local management bus");
					}
					unavailable_reported = true;
				}
			},
		}
		tokio::time::sleep(delay).await;
		delay = (delay * 2).min(RECONNECT_DELAY.1);
	}
}

/// Emit the hub events that the tray and `pyroshine pair` follow as signals.
/// Only the web interface shows the others.
async fn forward(mut events: broadcast::Receiver<super::hub::Event>, emitter: &SignalEmitter<'static>) {
	loop {
		let event = match events.recv().await {
			Ok(event) => event,
			Err(broadcast::error::RecvError::Lagged(missed)) => {
				tracing::debug!(missed, "D-Bus signals fell behind management events");
				continue;
			},
			Err(broadcast::error::RecvError::Closed) => return,
		};
		let json = &*event.json;
		let result = match event.kind {
			EventKind::Session => ManagementInterface::session_changed(emitter, json).await,
			EventKind::Pairing => ManagementInterface::pairing_changed(emitter, json).await,
			EventKind::PairingResolved => ManagementInterface::pairing_resolved(emitter, json).await,
			EventKind::ServerEvent => ManagementInterface::server_event(emitter, json).await,
			EventKind::PairingRequested
			| EventKind::Clients
			| EventKind::Profiles
			| EventKind::ConfigSaved
			| EventKind::Stats
			| EventKind::Health
			| EventKind::Library
			| EventKind::History
			| EventKind::Update => Ok(()),
		};
		if result.is_err() {
			return;
		}
	}
}

/// Track whether the desktop tray runs (it owns [`UI_BUS_NAME`]). While it
/// does, it shows pairing notifications, so the daemon's own fallback
/// notification is suppressed.
async fn follow_desktop(connection: &zbus::Connection, management: &Management) {
	let proxy = match zbus::fdo::DBusProxy::new(connection).await {
		Ok(proxy) => proxy,
		Err(error) => {
			tracing::debug!("Cannot follow the desktop tray's presence: {error}");
			return;
		},
	};
	let mut changes = match proxy.receive_name_owner_changed_with_args(&[(0, UI_BUS_NAME)]).await {
		Ok(changes) => changes,
		Err(error) => {
			tracing::debug!("Cannot follow the desktop tray's presence: {error}");
			return;
		},
	};
	let name = zbus::names::BusName::try_from(UI_BUS_NAME).expect("valid bus name");
	let set = |owned: bool| {
		if management.hub.desktop_present() != owned {
			tracing::debug!(present = owned, "Desktop tray presence changed");
		}
		management.clients.set_operator_ui_present(owned);
		management.hub.set_desktop_present(owned);
	};
	set(proxy.name_has_owner(name).await.unwrap_or(false));
	while let Some(change) = changes.next().await {
		if let Ok(args) = change.args() {
			set(args.new_owner().is_some());
		}
	}
	// The bus went away; nobody on it watches any more.
	set(false);
}
