//! Management of the running server: the web interface, the desktop tray
//! and the `pyroshine pair`/`diag` commands.
//!
//! One control surface over the daemon's own components, not a parallel
//! implementation: sessions end through `SessionManager`, pairing approval
//! goes through `ClientManager` with its request tokens, revocation uses the
//! same path as a client's own `/unpair`, and configuration edits go
//! through the configuration store (`config_store`). The operations live in
//! `ops`; two transports expose them:
//!
//! - `web`: the browser management interface (HTTP API, event stream and the
//!   frontend's files) with its own administrator authentication (`auth`).
//! - `dbus`: [`moonshine_management::INTERFACE`] on the daemon's private bus
//!   and optional desktop bridge, restricted to the user running Pyroshine:
//!   the few operations that the tray and the commands need.
//!
//! Nothing here is on a media path. Session state arrives through `watch`
//! channels published on lifecycle and peer-ownership changes; pairing events
//! through a bounded `broadcast` channel; frame statistics and GPU readings
//! while a client is streaming (see `telemetry`). Changes are published once
//! to the `hub`, which every transport follows; statistics are published
//! only while someone watches, and the last two minutes are kept for support
//! bundles (`crate::support`). Sessions are recorded in the persistent
//! history (`history`) by its own writer thread, and release notifications
//! (`updates`) are checked only when the operator asks. So is the download of
//! NVIDIA's TrueHDR runtime (`true_hdr`). A slow or crashed
//! consumer cannot block any of this, and the daemon runs unchanged when the
//! management bus name or the web listener is unavailable.

pub(crate) mod auth;
mod backup;
mod config_store;
mod dbus;
#[cfg(test)]
pub(crate) mod dbus_tests;
mod findings;
pub(crate) mod history;
mod hub;
mod library;
mod local_bus;
mod ops;
mod profiles;
pub(crate) mod schema;
pub(crate) mod telemetry;
mod timeline;
pub(crate) mod true_hdr;
mod updates;
pub mod web;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use moonshine_management::dto::{ServerEvent, ServerInfo, SessionPhase, SessionSnapshot, StreamStats};
use tokio::sync::{Notify, watch};

use self::config_store::ConfigStore;
use self::hub::{EventKind, Hub};
use crate::ShutdownReason;
use crate::app_scanner::Library;
use crate::clients::ClientManager;
use crate::config::{Config, HostCapabilities};
use crate::healthcheck;
use crate::profiles::Profiles;
use crate::session::manager::SessionManager;

mod capabilities;
mod diagnostics;
mod observers;
mod service;
mod snapshots;

use self::capabilities::server_info;
pub(crate) use self::diagnostics::health_report;
use self::observers::json;
pub use self::service::ManagementService;

/// Facts established at startup, reported by `GetServer`.
pub struct ServerFacts {
	pub version: String,
	pub config_path: PathBuf,
	pub host: HostCapabilities,
	/// HDR is supported and enabled, so clients are offered it.
	pub hdr_advertised: bool,
	/// The startup health check, unless `--no-health-check` skipped it.
	pub health: Option<healthcheck::HealthReport>,
}

/// Events kept for the web interface and the diagnostic report.
const EVENT_LOG: usize = 50;
/// Statistics windows kept for support bundles: two minutes.
const STATS_HISTORY: usize = 120;

/// Shared state behind the transports and the event tasks.
pub(crate) struct Management {
	/// Where changes are published for the transports.
	hub: Arc<Hub>,
	/// Administrator authentication of the web interface.
	auth: Arc<auth::Auth>,
	/// The web interface's address, when it is enabled.
	web_url: Option<String>,
	/// Finished sessions, for the web interface's history.
	history: history::History,
	/// Release notifications.
	updates: Arc<updates::Updates>,
	/// The optional download of NVIDIA's TrueHDR runtime.
	true_hdr: Arc<true_hdr::TrueHdr>,
	sessions: SessionManager,
	library: Library,
	clients: ClientManager,
	config: ConfigStore,
	profiles: profiles::ProfileManagement,
	/// `health` is replaced by `op_run_health_check`; the rest is fixed at startup.
	server: Mutex<ServerInfo>,
	/// The running configuration, for re-running the health check.
	running_config: Config,
	/// The latest health check, from startup or `op_run_health_check`.
	health: Mutex<Option<healthcheck::HealthReport>>,
	/// Serializes `op_run_health_check`: GPU probes must not run concurrently.
	health_running: tokio::sync::Mutex<()>,
	/// Recent operator-relevant events, oldest first.
	events: Mutex<VecDeque<ServerEvent>>,
	pairing_enabled: bool,
	/// What the startup probes found; `supported_codecs` is what GameStream advertises.
	host: HostCapabilities,
	/// Whether HDR is advertised.
	hdr_advertised: bool,
	/// How long a session waits for its client before it is reported as
	/// disconnected (the configured stream timeout).
	client_patience: Duration,
	session: watch::Sender<SessionSnapshot>,
	stats: watch::Sender<Option<StreamStats>>,
	/// Recent statistics windows, oldest first. Kept after the stream ends,
	/// so a bundle collected afterwards still shows it.
	stats_history: Mutex<VecDeque<StreamStats>>,
	/// Shuts the server down for an operator restart.
	shutdown: ShutdownManager<ShutdownReason>,
	/// Asks the server's tray launcher to show a tray hidden from its menu.
	tray_requests: Arc<Notify>,
	/// The server's Tokio runtime. zbus serves methods on its own executor,
	/// so work that needs Tokio (session teardown, blocking file I/O) is
	/// handed to this runtime.
	runtime: tokio::runtime::Handle,
}

/// The parts of the server that the operations act on.
struct Services {
	library: Library,
	sessions: SessionManager,
	clients: ClientManager,
	auth: Arc<auth::Auth>,
}

impl Management {
	fn new(
		facts: ServerFacts,
		config: &Config,
		services: Services,
		web_url: Option<String>,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let Services {
			library,
			sessions,
			clients,
			auth,
		} = services;
		let hub = Arc::new(Hub::default());
		let state_path = clients.persistent_state().path().to_path_buf();
		let history = history::History::start(history::history_path(&state_path), &config.history, {
			let hub = hub.clone();
			move |entry| hub.publish(EventKind::History, json(entry))
		});
		let true_hdr = Arc::new(true_hdr::TrueHdr::new(config.compositor.gpu.clone(), hub.clone()));
		Self {
			hub,
			auth,
			web_url,
			history,
			updates: Arc::new(updates::Updates::open(updates::updates_path(&state_path))),
			true_hdr,
			server: Mutex::new(server_info(&facts, config)),
			running_config: config.clone(),
			health: Mutex::new(facts.health),
			health_running: tokio::sync::Mutex::new(()),
			events: Mutex::new(VecDeque::with_capacity(EVENT_LOG)),
			config: ConfigStore::open(facts.config_path),
			profiles: profiles::ProfileManagement::new(Profiles::open(clients.persistent_state(), config)),
			pairing_enabled: config.webserver.enable_pairing,
			host: facts.host,
			hdr_advertised: facts.hdr_advertised,
			client_patience: Duration::from_secs(config.stream.timeout.max(1)),
			session: watch::channel(SessionSnapshot {
				phase: SessionPhase::Idle,
				session: None,
				last_stop: None,
			})
			.0,
			stats: watch::channel(None).0,
			stats_history: Mutex::new(VecDeque::with_capacity(STATS_HISTORY)),
			shutdown,
			tray_requests: Arc::new(Notify::new()),
			runtime: tokio::runtime::Handle::current(),
			library,
			sessions,
			clients,
		}
	}

	fn server(&self) -> ServerInfo {
		self.server.lock().unwrap().clone()
	}

	/// Keep `event` for `op_events` and publish it.
	fn publish_event(&self, event: ServerEvent) {
		{
			let mut events = self.events.lock().unwrap();
			if events.len() == EVENT_LOG {
				events.pop_front();
			}
			events.push_back(event.clone());
		}
		self.hub.publish(EventKind::ServerEvent, json(&event));
	}

	pub(crate) fn web_url(&self) -> Option<String> {
		self.web_url.clone()
	}

	fn events(&self) -> Vec<ServerEvent> {
		self.events.lock().unwrap().iter().cloned().collect()
	}

	fn record_stats(&self, stats: &StreamStats) {
		let mut history = self.stats_history.lock().unwrap();
		if history.len() == STATS_HISTORY {
			history.pop_front();
		}
		history.push_back(stats.clone());
	}
}
