//! Starts the management interfaces and the tasks that feed them.

use super::hub::EventKind;
use crate::ShutdownReason;
use crate::app_scanner::Library;
use crate::clients::ClientManager;
use crate::config::Config;
use crate::management::Services;
use crate::session::manager::SessionManager;
use async_shutdown::ShutdownManager;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::observers::{follow, json};
use super::{Management, ServerFacts, auth, consoles, dbus, local_bus, web};

/// Running management service. Dropping it closes the web listener,
/// releases the bus name and stops its tasks; it never affects sessions.
pub struct ManagementService {
	tasks: Vec<JoinHandle<()>>,
	web_url: Option<String>,
	tray_requests: Arc<Notify>,
}

impl Drop for ManagementService {
	fn drop(&mut self) {
		for task in &self.tasks {
			task.abort();
		}
	}
}

impl ManagementService {
	/// The web interface's address, for the server's own pairing notice.
	pub fn web_url(&self) -> Option<String> {
		self.web_url.clone()
	}

	/// Notified when a management client asks for the desktop tray
	/// (`ShowTray`); the server's tray launcher waits on it.
	pub fn tray_requests(&self) -> Arc<Notify> {
		self.tray_requests.clone()
	}

	/// Start the event tasks, web interface and local management transports.
	/// A transport that cannot start is logged; the server keeps running
	/// without it, and the other transport is unaffected.
	pub fn spawn(
		facts: ServerFacts,
		config: &Config,
		library: Library,
		sessions: SessionManager,
		clients: ClientManager,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let web = web::WebServer::bind(&config.management, &config.webserver);
		let auth = Arc::new(auth::Auth::open(auth::auth_path(clients.persistent_state().path())));
		let web_url = web.as_ref().map(web::WebServer::url);
		clients.set_operator_page(web_url.as_ref().map(|url| format!("{url}#/clients")));
		let management = Arc::new(Management::new(
			facts,
			config,
			Services {
				library,
				sessions,
				clients,
				auth,
			},
			web_url.clone(),
			shutdown.clone(),
		));
		let tray_requests = management.tray_requests.clone();
		let mut tasks = vec![tokio::spawn({
			let management = management.clone();
			async move { consoles::delete_leftovers(&management).await }
		})];
		tasks.push(tokio::spawn({
			let management = management.clone();
			let shutdown = shutdown.clone();
			async move {
				let _ = shutdown.wrap_cancel(follow(&management)).await;
			}
		}));
		if std::env::var_os("MOONSHINE_MANAGEMENT_BUS").is_some() {
			// An explicit test bus must not claim the live desktop's name.
			tasks.push(tokio::spawn({
				let management = management.clone();
				let shutdown = shutdown.clone();
				async move {
					let _ = shutdown.wrap_cancel(dbus::serve(management, management_bus)).await;
				}
			}));
		} else {
			// CLI works on the private bus before login. The desktop bridge
			// exposes the same operations for older clients and tracks tray presence.
			// The private bus task owns a shutdown delay token and reaps its
			// daemon before an in-place restart; do not abort it in Drop.
			local_bus::spawn(management.clone(), shutdown.clone());
			tasks.push(tokio::spawn({
				let management = management.clone();
				let shutdown = shutdown.clone();
				async move {
					let _ = shutdown
						.wrap_cancel(dbus::serve(management, || {
							zbus::connection::Builder::address(crate::runtime::desktop_bus_address().as_str())
						}))
						.await;
				}
			}));
		}
		tasks.push(tokio::spawn({
			let management = management.clone();
			let shutdown = shutdown.clone();
			async move {
				let hub = management.hub.clone();
				let checks = management
					.updates
					.run(move |status| hub.publish(EventKind::Update, json(status)));
				let _ = shutdown.wrap_cancel(checks).await;
			}
		}));
		if let Some(web) = web {
			tasks.push(tokio::spawn(async move {
				let _ = shutdown.clone().wrap_cancel(web.serve(management, shutdown)).await;
			}));
		}
		Self {
			tasks,
			web_url,
			tray_requests,
		}
	}
}

/// An explicit management transport for a test instance beside the live
/// service. The default private bus is started by `local_bus` instead.
fn management_bus() -> zbus::Result<zbus::connection::Builder<'static>> {
	match std::env::var("MOONSHINE_MANAGEMENT_BUS") {
		Ok(address) => {
			tracing::info!(address, "Serving the management interface on MOONSHINE_MANAGEMENT_BUS");
			zbus::connection::Builder::address(address.as_str())
		},
		Err(_) => zbus::connection::Builder::session(),
	}
}
