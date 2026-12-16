//! The running server: every service, built from the runtime configuration.

use async_shutdown::ShutdownManager;
use moonshine_core::ShutdownReason;
use moonshine_core::app_scanner::Library;
use moonshine_core::clients::ClientManager;
use moonshine_core::config::RuntimeConfig;
use moonshine_core::discovery::MdnsDiscovery;
use moonshine_core::management::{ManagementService, ServerFacts};
use moonshine_core::rtsp::RtspServer;
use moonshine_core::session::manager::SessionManager;
use moonshine_core::webserver::{HostIdentity, Webserver};

use crate::daemon::StartupError;
use crate::tray;

pub struct Services {
	// Dropped first: the tray, then management clients see the daemon leave
	// before listeners close.
	_tray: Option<tray::Launcher>,
	_management: ManagementService,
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
		// Each service logs why it could not start.
		let failed = |service: &'static str| move |()| StartupError::Service(service);
		let (certificate, private_key) =
			moonshine_core::tls::load_or_create_certificate(settings).map_err(failed("TLS identity"))?;

		let session_manager =
			SessionManager::new(runtime.into(), shutdown.clone()).map_err(failed("session manager"))?;
		let client_manager = ClientManager::new(certificate.clone(), private_key).map_err(failed("client manager"))?;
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
		let unique_id = client_manager
			.persistent_state()
			.get_uuid()
			.map_err(failed("client manager"))?
			.to_string();
		let webserver = Webserver::new(
			runtime,
			HostIdentity { unique_id, certificate },
			library,
			client_manager.clone(),
			session_manager.clone(),
			shutdown,
		)
		.map_err(failed("web server"))?;

		Ok(Self {
			_tray: tray,
			_management: management,
			_rtsp_server: rtsp_server,
			session_manager,
			_client_manager: client_manager,
			_webserver: webserver,
			_discovery: MdnsDiscovery::spawn(&settings.address, settings.webserver.port, &settings.name),
		})
	}
}
