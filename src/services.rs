//! The running server: every service, built from the runtime configuration.

use async_shutdown::ShutdownManager;
use moonshine_core::ShutdownReason;
use moonshine_core::app_scanner::Library;
use moonshine_core::clients::ClientManager;
use moonshine_core::config::RuntimeConfig;
use moonshine_core::consoles::{ConsoleUpkeep, UpkeepTask};
use moonshine_core::discovery::MdnsDiscovery;
use moonshine_core::management::{ManagementService, ServerFacts};
use moonshine_core::rtsp::RtspServer;
use moonshine_core::session::manager::{SessionManager, SessionManagerConfig};
use moonshine_core::webserver::{HostIdentity, Webserver};

use crate::daemon::StartupError;
use crate::tray;

pub struct Services {
	// Dropped first: the tray, then management clients see the daemon leave
	// before listeners close.
	_tray: Option<tray::Launcher>,
	_management: ManagementService,
	_consoles: UpkeepTask,
	_rtsp_server: RtspServer,
	pub session_manager: SessionManager,
	_client_manager: ClientManager,
	_webserver: Webserver,
	_discovery: MdnsDiscovery,
}

impl Services {
	pub fn start(
		runtime: &RuntimeConfig,
		library: Library,
		facts: ServerFacts,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, StartupError> {
		let settings = &runtime.settings;
		let (certificate, private_key) = moonshine_core::tls::load_or_create_certificate(settings)?;

		let client_manager = ClientManager::new(certificate.clone(), private_key)?;
		let consoles = ConsoleUpkeep::open(client_manager.persistent_state(), settings);
		let session_manager = SessionManager::new(
			SessionManagerConfig {
				consoles: Some(consoles.clone()),
				..runtime.into()
			},
			shutdown.clone(),
		)?;
		// Optional: without a management bus name the server runs unchanged.
		let management = ManagementService::spawn(
			facts,
			settings,
			library.clone(),
			session_manager.clone(),
			client_manager.clone(),
			shutdown.clone(),
		);
		// In desktop sessions only; a headless host never starts it.
		let tray = settings
			.management
			.tray
			.then(|| tray::Launcher::spawn(management.tray_requests()));
		let rtsp_server = RtspServer::new(runtime, session_manager.clone(), shutdown.clone());
		let consoles = consoles.spawn(session_manager.clone(), shutdown.clone());
		let unique_id = client_manager.persistent_state().get_uuid()?;
		let webserver = Webserver::new(
			runtime,
			HostIdentity { unique_id, certificate },
			library,
			client_manager.clone(),
			session_manager.clone(),
			shutdown,
		)?;

		Ok(Self {
			_tray: tray,
			_management: management,
			_consoles: consoles,
			_rtsp_server: rtsp_server,
			session_manager,
			_client_manager: client_manager,
			_webserver: webserver,
			_discovery: MdnsDiscovery::spawn(&settings.address, settings.webserver.port, &settings.name),
		})
	}
}
