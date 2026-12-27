//! The server process: configuration, probes, services, shutdown and restart.

use std::path::PathBuf;

use async_shutdown::ShutdownManager;
use moonshine_core::ShutdownReason;
use moonshine_core::app_scanner::{self, Library};
use moonshine_core::clients::StateError;
use moonshine_core::config::{Config, ConfigError, RuntimeConfig};
use moonshine_core::healthcheck;
use moonshine_core::management::ServerFacts;
use moonshine_core::session::error::SessionManagerError;
use moonshine_core::tls::TlsError;
use moonshine_core::webserver::WebserverError;

use crate::services::Services;
use crate::{probe, restart, shutdown};

/// Longest the server waits for the initial application scan before it
/// starts serving clients.
const INITIAL_SCAN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Why the server did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
	#[error(transparent)]
	Config(#[from] ConfigError),
	#[error("{0}")]
	Sandbox(String),
	#[error("a required health check failed; refusing to start")]
	HealthCheck,
	#[error(
		"DMA-BUF import is not supported by the GPU/Vulkan driver. This is required for video encoding; refusing to \
		 start. Update GPU drivers to the latest version."
	)]
	NoDmaBuf,
	#[error(transparent)]
	Identity(#[from] TlsError),
	#[error(transparent)]
	State(#[from] StateError),
	#[error("cannot start the web server: {0}")]
	Webserver(#[from] WebserverError),
	#[error("cannot handle termination signals: {0}")]
	Signals(std::io::Error),
	#[error(transparent)]
	Sessions(#[from] SessionManagerError),
	#[error("a startup task failed: {0}")]
	Task(#[from] tokio::task::JoinError),
}

/// Run the server until it is told to stop. Returns only if it cannot start;
/// a server that ran ends the process itself.
pub async fn run(config_path: PathBuf, health_check: bool) -> Result<(), StartupError> {
	let settings = Config::load_or_create(&config_path)?;
	// Before anything can replace the executable (an upgrade).
	let invocation = restart::Invocation::current();
	tracing::debug!("Using configuration:\n{:#?}", *settings);

	// The library scans on its own thread while the host checks run, and
	// keeps the catalog current afterwards (see `app_scanner::service`).
	let library = Library::start_with_overrides(
		settings.offered_applications(),
		settings.application_scanners.clone(),
		settings.application_overrides.clone(),
		settings.library.clone(),
		app_scanner::service::LibraryPaths::standard(&settings.consoles),
	);
	let (host, health) = probe::host(&settings, health_check).await?;
	if !host.dma_buf {
		return Err(StartupError::NoDmaBuf);
	}
	let runtime = RuntimeConfig { settings, host };

	let shutdown = ShutdownManager::new();
	shutdown::on_signals(shutdown.clone()).map_err(StartupError::Signals)?;
	// Offer the complete catalog from the first `/applist`, but never let a
	// hung file system hold up the server: past the deadline, the configured
	// applications are offered and discovered ones follow when the scan ends.
	if !library.ready(INITIAL_SCAN_DEADLINE).await {
		tracing::warn!(
			"The initial application scan is taking longer than {} s; discovered games appear when it finishes",
			INITIAL_SCAN_DEADLINE.as_secs()
		);
	}
	let facts = ServerFacts {
		version: env!("CARGO_PKG_VERSION").to_string(),
		config_path,
		host: runtime.host.clone(),
		hdr_advertised: runtime.hdr_advertised(),
		health,
	};
	let services = Services::start(&runtime, library, facts, shutdown.clone())?;
	tracing::info!("Pyroshine is ready and waiting for connections.");

	shutdown.wait_shutdown_triggered().await;
	let session_manager = services.session_manager.clone();
	drop(services);

	let reason = shutdown.wait_shutdown_complete().await;
	tracing::debug!("Successfully waited for shutdown to complete.");
	let session_is_idle = session_manager.is_idle();
	if reason == ShutdownReason::Restart {
		restart_in_place(invocation, session_is_idle);
	}
	moonshine_core::kept::exit_process(shutdown::exit_code(reason, session_is_idle));
}

/// Replace this process with a new start. Returns only if that is not possible.
fn restart_in_place(invocation: Option<restart::Invocation>, session_is_idle: bool) {
	if !session_is_idle {
		tracing::error!("Cannot restart in place: application or session cleanup is incomplete.");
		return;
	}
	let Some(invocation) = invocation else {
		tracing::error!("Could not start Pyroshine again: its executable is unknown");
		return;
	};
	tracing::info!("Starting Pyroshine again");
	let error = invocation.exec();
	tracing::error!("Could not start Pyroshine again: {error}");
}

/// The `healthcheck` subcommand: run every check, print them and exit.
pub async fn health_check(config_path: PathBuf) -> Result<(), StartupError> {
	let settings = Config::load_or_create(&config_path)?;
	let report = tokio::task::spawn_blocking(move || healthcheck::run_healthcheck(Some(&settings))).await?;
	healthcheck::print_health_report(&report);
	moonshine_core::kept::exit_process(if report.all_fatal_passed { 0 } else { 1 });
}
