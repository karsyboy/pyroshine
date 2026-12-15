use moonshine_core::app_scanner;
use moonshine_core::healthcheck;
use std::io::IsTerminal;
use std::path::PathBuf;

use async_shutdown::ShutdownManager;
use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

mod diag;
mod pair;
mod restart;
mod runtime;
mod tray;
mod web;

pub use moonshine_core::ShutdownReason;
use moonshine_core::clients::ClientManager;
use moonshine_core::config::Config;
use moonshine_core::discovery::MdnsDiscovery;
use moonshine_core::management::{ManagementService, ServerFacts};
use moonshine_core::rtsp::RtspServer;
use moonshine_core::session::manager::SessionManager;
use moonshine_core::webserver::Webserver;

#[derive(Parser, Debug)]
#[clap(version)]
struct Args {
	/// Path to the configuration file.
	config: Option<PathBuf>,

	/// Skip health checks on startup.
	#[arg(long)]
	no_health_check: bool,

	#[command(subcommand)]
	command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
	/// Inspect, authorize, or recover managed Desktop Mode.
	Desktop {
		#[command(subcommand)]
		action: DesktopCommand,
	},
	/// Run health checks and report results, then exit.
	Healthcheck,
	/// Pair a Moonlight or Pyrolight device with the running server.
	Pair {
		/// Optional name for the paired device.
		#[arg(long)]
		name: Option<String>,
	},
	/// Write a redacted support bundle (.tar.gz) for a bug report.
	///
	/// Asks the running server for it; without a reachable server, collects
	/// the configuration, host and GPU details, the service log and a health
	/// check itself.
	Diag {
		/// File or directory to write to (default: the current directory).
		#[arg(long, short)]
		output: Option<PathBuf>,
		/// Do not ask the running server; collect locally.
		#[arg(long)]
		offline: bool,
		/// Skip the health check when collecting locally.
		#[arg(long)]
		no_health_check: bool,
	},
	/// The web management interface of the running server.
	Web {
		#[command(subcommand)]
		action: WebCommand,
	},
	/// Open the web interface in the default browser.
	Open {
		/// Page to open: dashboard, library, clients, history, settings,
		/// diagnostics, updates or maintenance.
		#[arg(default_value = "dashboard")]
		page: String,
	},
	/// Show the desktop tray (the server starts it in desktop sessions).
	#[command(hide = true)]
	Tray {
		/// Exit when standard input closes (started by the server).
		#[arg(long)]
		attached: bool,
	},
	/// Run startup health/GPU probes in a short-lived child process so probe
	/// drivers (EGL, Gallium, unused Vulkan ICDs) do not stay mapped in the daemon.
	#[command(hide = true)]
	Probe {
		/// Run only the lightweight GPU capability probe (`--no-health-check`).
		#[arg(long)]
		capabilities_only: bool,
		/// Write the JSON probe payload to this file instead of stdout.
		#[arg(long)]
		output: PathBuf,
	},
}

#[derive(Subcommand, Debug)]
enum DesktopCommand {
	/// Inspect native output capabilities and takeover state.
	Status,
	/// Restore displays and audio even when the streaming daemon is stopped.
	Restore,
	/// Authorize remote keyboard and pointer control on this desktop.
	Authorize,
	/// Independently supervised desktop owner (started automatically).
	#[command(hide = true)]
	Guard,
}

#[derive(Subcommand, Debug)]
enum WebCommand {
	/// Print the web interface's address.
	Url,
	/// Print a one-time code that sets the administrator password in the browser.
	Setup {
		/// Replace a forgotten password (signs out every browser).
		#[arg(long)]
		reset: bool,
	},
}

/// Longest the server waits for the initial application scan before it
/// starts serving clients.
const INITIAL_SCAN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

fn default_config_path() -> PathBuf {
	match std::env::var("XDG_CONFIG_HOME") {
		Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("moonshine/config.toml"),
		_ => {
			let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
			PathBuf::from(home).join(".config/moonshine/config.toml")
		},
	}
}

fn main() -> Result<(), ()> {
	// The sandbox's helper processes are this binary too. They must start before any thread does:
	// the device helper enters the sandbox's namespaces, which needs a single-threaded process.
	moonshine_core::sandbox::run_helper_if_requested();

	let args = Args::parse();
	let _runtime = if matches!(&args.command, None | Some(Command::Healthcheck))
		|| matches!(&args.command, Some(Command::Diag { .. })) && std::env::var_os("XDG_RUNTIME_DIR").is_none()
	{
		Some(runtime::prepare(args.command.is_none()).map_err(|error| eprintln!("{error}"))?)
	} else {
		None
	};
	// Media encoding, compositing, audio and FEC run on dedicated OS threads.
	// Capping Tokio workers avoids multi-core work-stealing bounce and extra
	// glibc malloc arenas while keeping concurrency for network, control and UI.
	let worker_threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 2));
	tokio::runtime::Builder::new_multi_thread()
		.worker_threads(worker_threads)
		.enable_all()
		.build()
		.map_err(|e| eprintln!("Failed to start the async runtime: {e}"))?
		.block_on(run(args))
}

async fn run(args: Args) -> Result<(), ()> {
	init_tracing();

	if let Some(Command::Desktop { action }) = &args.command {
		if matches!(action, DesktopCommand::Authorize) {
			return moonshine_core::desktop::authorize().await.map_err(|e| eprintln!("{e}"));
		}
		let guard = matches!(action, DesktopCommand::Guard);
		let restore = matches!(action, DesktopCommand::Restore);
		return tokio::task::spawn_blocking(move || {
			if guard {
				moonshine_core::desktop::run_guard()
			} else {
				let status = if restore {
					moonshine_core::desktop::restore()?
				} else {
					moonshine_core::desktop::status()?
				};
				println!("{}", serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?);
				Ok(())
			}
		})
		.await
		.map_err(|e| eprintln!("Desktop command failed: {e}"))?
		.map_err(|e| eprintln!("{e}"));
	}

	// Pairing talks to the running server; it must not load/create a config,
	// probe the GPU, or acquire the daemon's state lock.
	if let Some(Command::Pair { name }) = &args.command {
		let bus = moonshine_core::runtime::management_address();
		return pair::run(name.as_deref().unwrap_or(""), bus).await.map_err(|error| {
			eprintln!("Pairing failed: {error}");
		});
	}

	// Like pairing, these talk to the running server only.
	if let Some(Command::Web { action }) = &args.command {
		let action = match action {
			WebCommand::Url => web::Action::Url,
			WebCommand::Setup { reset } => web::Action::Setup { reset: *reset },
		};
		let bus = moonshine_core::runtime::management_address();
		return web::run(action, bus).await.map_err(|error| eprintln!("{error}"));
	}

	// The desktop side talks to the running server only, too.
	match &args.command {
		Some(Command::Open { page }) => return tray::open(page).await.map_err(|error| eprintln!("{error}")),
		Some(Command::Tray { attached }) => return tray::run(*attached).await.map_err(|error| eprintln!("{error}")),
		_ => {},
	}

	// Like pairing, collection must not create a config or touch server state.
	if let Some(Command::Diag {
		output,
		offline,
		no_health_check,
	}) = args.command
	{
		let config_path = args.config.unwrap_or_else(default_config_path);
		let bus = moonshine_core::runtime::management_address();
		return diag::run(config_path, output, offline, !no_health_check, bus)
			.await
			.map_err(|error| eprintln!("{error}"));
	}

	// The isolated startup probe: the parent's loaded configuration arrives on
	// stdin and the result goes to `--output`, since logging uses stdout.
	if let Some(Command::Probe {
		capabilities_only,
		output,
	}) = args.command
	{
		let config: Config = serde_json::from_reader(std::io::stdin())
			.map_err(|e| tracing::error!("Failed to read probe configuration snapshot: {e}"))?;
		let json = tokio::task::spawn_blocking(move || {
			if capabilities_only {
				serde_json::to_vec(&healthcheck::probe_capabilities(Some(&config)))
			} else {
				serde_json::to_vec(&healthcheck::run_healthcheck(Some(&config)))
			}
		})
		.await
		.map_err(|e| tracing::error!("Failed to run isolated probe task: {e}"))?
		.map_err(|e| tracing::error!("Failed to serialize probe result: {e}"))?;
		std::fs::write(&output, json).map_err(|e| tracing::error!("Failed to write probe output: {e}"))?;
		return Ok(());
	}

	let config_path = args.config.unwrap_or_else(default_config_path);
	let config = Config::load_or_create(&config_path)?;
	// Before anything can replace the executable (an upgrade).
	let invocation = restart::Invocation::current();

	// Standalone healthcheck subcommand — run checks and exit.
	if let Some(Command::Healthcheck) = args.command {
		let report = tokio::task::spawn_blocking(move || healthcheck::run_healthcheck(Some(&config)))
			.await
			.map_err(|e| tracing::error!("Failed to run health check task: {e}"))?;
		healthcheck::print_health_report(&report);
		std::process::exit(if report.all_fatal_passed { 0 } else { 1 });
	}

	tracing::debug!("Using configuration:\n{:#?}", config);

	// The library scans on its own thread while the host checks run, and
	// keeps the catalog current afterwards (see `app_scanner::service`).
	let library = app_scanner::Library::start_with_overrides(
		config.offered_applications(),
		config.application_scanners.clone(),
		config.application_overrides.clone(),
		config.library.clone(),
		app_scanner::service::LibraryPaths::standard(),
	);

	// Health checks run in a short-lived child process, so the EGL, Gallium and
	// unused Vulkan drivers they load do not stay mapped in the daemon.
	let (supported_codecs, hdr_supported, dma_buf_supported, gpu_name, encoder_table, health) = if args.no_health_check
	{
		tracing::info!("Health checks disabled (--no-health-check); probing GPU capabilities only.");
		// Every Game Mode application runs in a sandbox, so this check stays.
		tokio::task::spawn_blocking(moonshine_core::sandbox::check)
			.await
			.map_err(|e| tracing::error!("Failed to run the sandbox check: {e}"))?
			.map_err(|e| tracing::error!("{e}"))?;
		let capabilities = match run_isolated_probe::<healthcheck::Capabilities>(&config, true).await {
			Ok(capabilities) => capabilities,
			Err(error) => {
				tracing::warn!(%error, "Isolated capability probe failed; probing in-process");
				tokio::task::spawn_blocking({
					let cfg = config.clone();
					move || healthcheck::probe_capabilities(Some(&cfg))
				})
				.await
				.map_err(|e| tracing::error!("Failed to run health check task: {e}"))?
			},
		};

		(
			capabilities.supported_codecs,
			capabilities.hdr_supported,
			capabilities.dma_buf_supported,
			capabilities.gpu_name,
			capabilities.gpu.encoder_table(),
			None,
		)
	} else {
		tracing::debug!("Running health checks...");
		let report = match run_isolated_probe::<healthcheck::HealthReport>(&config, false).await {
			Ok(report) => report,
			Err(error) => {
				tracing::warn!(%error, "Isolated health check failed; probing in-process");
				tokio::task::spawn_blocking({
					let cfg = config.clone();
					move || healthcheck::run_healthcheck(Some(&cfg))
				})
				.await
				.map_err(|e| tracing::error!("Failed to run health check task: {e}"))?
			},
		};

		healthcheck::log_health_report(&report);
		if !report.all_fatal_passed {
			return Err(());
		}

		(
			report.supported_codecs,
			report.hdr_supported,
			report.dma_buf_supported,
			report.gpu_name.clone(),
			report.gpu.encoder_table(),
			Some(report),
		)
	};
	// Streams use the backend the probe verified for their profile.
	let mut config = config;
	config.stream.video.encoder_table = encoder_table;

	if !dma_buf_supported {
		tracing::error!(
			"DMA-BUF import is not supported by the GPU/Vulkan driver. \
			 This is required for video encoding; refusing to start. \
			 Update GPU drivers to the latest version."
		);
		return Err(());
	}

	// HDR is only advertised when both the probe detects HDR-capable formats and the user enabled it in the configuration.
	let hdr_supported = hdr_supported && config.compositor.hdr;

	let shutdown = ShutdownManager::new();
	tokio::spawn({
		let shutdown = shutdown.clone();
		async move {
			let mut terminate = signal(SignalKind::terminate()).unwrap();
			tokio::select! {
				_ = tokio::signal::ctrl_c() => {
					tracing::info!("Received SIGINT, shutting down...");
				},
				_ = terminate.recv() => {
					tracing::info!("Received SIGTERM, shutting down...");
				}
			}
			shutdown.trigger_shutdown(ShutdownReason::AppQuit).ok();
		}
	});

	let facts = ServerFacts {
		version: env!("CARGO_PKG_VERSION").to_string(),
		config_path,
		supported_codecs,
		hdr_advertised: hdr_supported,
		dma_buf: dma_buf_supported,
		gpu_name,
		health,
	};
	// Offer the complete catalog from the first `/applist`, but never let a
	// hung file system hold up the server: past the deadline, the configured
	// applications are offered and discovered ones follow when the scan ends.
	if !library.ready(INITIAL_SCAN_DEADLINE).await {
		tracing::warn!(
			"The initial application scan is taking longer than {} s; discovered games appear when it finishes",
			INITIAL_SCAN_DEADLINE.as_secs()
		);
	}
	let moonshine = Moonshine::new(
		config,
		library,
		supported_codecs,
		hdr_supported,
		facts,
		shutdown.clone(),
	)?;
	tracing::info!("Pyroshine is ready and waiting for connections.");

	shutdown.wait_shutdown_triggered().await;
	let session_manager = moonshine.session_manager.clone();
	drop(moonshine);

	let reason = shutdown.wait_shutdown_complete().await;
	tracing::debug!("Successfully waited for shutdown to complete.");
	let session_is_idle = session_manager.is_idle();
	if reason == ShutdownReason::Restart && !session_is_idle {
		tracing::error!("Cannot restart in place: application or session cleanup is incomplete.");
	} else if reason == ShutdownReason::Restart {
		match &invocation {
			Some(invocation) => {
				tracing::info!("Starting Pyroshine again");
				let error = invocation.exec();
				tracing::error!("Could not start Pyroshine again: {error}");
			},
			None => tracing::error!("Could not start Pyroshine again: its executable is unknown"),
		}
	}
	std::process::exit(shutdown_exit_code(reason, session_is_idle));
}

fn shutdown_exit_code(reason: ShutdownReason, session_is_idle: bool) -> i32 {
	match reason {
		ShutdownReason::AppQuit if session_is_idle => 0,
		_ => reason as i32,
	}
}

/// A new private (0600) file for the probe child's result, removed on drop.
struct TempProbeFile(PathBuf);

impl TempProbeFile {
	fn create() -> std::io::Result<Self> {
		use std::os::unix::fs::OpenOptionsExt;
		let dir = std::env::temp_dir();
		let pid = std::process::id();
		for attempt in 0u32..32 {
			let path = dir.join(format!("moonshine-probe-{pid}-{attempt}.json"));
			match std::fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.mode(0o600)
				.open(&path)
			{
				Ok(_) => return Ok(Self(path)),
				Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
				Err(e) => return Err(e),
			}
		}
		Err(std::io::Error::new(
			std::io::ErrorKind::AlreadyExists,
			"could not create unique probe output file",
		))
	}
}

impl Drop for TempProbeFile {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.0);
	}
}

async fn run_isolated_probe<T: serde::de::DeserializeOwned>(
	config: &Config,
	capabilities_only: bool,
) -> Result<T, String> {
	use tokio::io::AsyncWriteExt;

	let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
	let output = TempProbeFile::create().map_err(|e| format!("temp probe file failed: {e}"))?;
	let config_json = serde_json::to_vec(config).map_err(|e| format!("failed to serialize probe config: {e}"))?;
	let mut cmd = tokio::process::Command::new(exe);
	cmd.arg("probe")
		.arg("--output")
		.arg(&output.0)
		.stdin(std::process::Stdio::piped())
		.kill_on_drop(true);
	if capabilities_only {
		cmd.arg("--capabilities-only");
	}
	let mut child = cmd.spawn().map_err(|e| format!("failed to spawn probe child: {e}"))?;
	if let Some(mut stdin) = child.stdin.take() {
		stdin
			.write_all(&config_json)
			.await
			.map_err(|e| format!("failed to write probe config: {e}"))?;
		stdin
			.shutdown()
			.await
			.map_err(|e| format!("failed to close probe stdin: {e}"))?;
	}
	let status = child
		.wait()
		.await
		.map_err(|e| format!("failed to wait on probe child: {e}"))?;
	if !status.success() {
		return Err(format!("probe child exited with {status}"));
	}
	let bytes = tokio::fs::read(&output.0)
		.await
		.map_err(|e| format!("failed to read probe output: {e}"))?;
	serde_json::from_slice(&bytes).map_err(|e| format!("failed to parse probe output: {e}"))
}

fn init_tracing() {
	tracing_subscriber::registry()
		.with(tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal()))
		.with(EnvFilter::try_from_env("MOONSHINE_LOG").unwrap_or_else(|_| EnvFilter::new("error")))
		.init();
}

pub struct Moonshine {
	// Dropped first: the tray, then management clients see the daemon leave
	// before listeners close.
	_tray: Option<tray::Launcher>,
	_management: ManagementService,
	_rtsp_server: RtspServer,
	session_manager: SessionManager,
	_client_manager: ClientManager,
	_webserver: Webserver,
	_discovery: MdnsDiscovery,
}

impl Moonshine {
	#[allow(clippy::result_unit_err)]
	pub fn new(
		config: Config,
		library: app_scanner::Library,
		supported_codecs: u32,
		hdr_supported: bool,
		facts: ServerFacts,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let (cert, pkey) = moonshine_core::tls::load_or_create_certificate(&config)?;

		let session_manager = SessionManager::new(
			config.compositor.clone(),
			config.desktop.clone(),
			config.stream.video.clone(),
			config.stream.audio.clone(),
			config.stream.control.clone(),
			config.address.clone(),
			config.stream.timeout,
			config.inhibit_sleep,
			config.frame_limit.clone(),
			config.sandbox.clone(),
			shutdown.clone(),
		)?;
		let client_manager = ClientManager::new(cert.clone(), pkey.clone())?;
		// Optional: without a management bus name the server runs unchanged.
		let management = ManagementService::spawn(
			facts,
			&config,
			library.clone(),
			session_manager.clone(),
			client_manager.clone(),
			shutdown.clone(),
		);

		// In desktop sessions only; a headless host never starts it.
		let tray = config
			.management
			.tray
			.then(|| tray::Launcher::spawn(management.tray_requests()));

		Ok(Self {
			_tray: tray,
			_management: management,
			_rtsp_server: RtspServer::new(
				config.address.clone(),
				config.stream.port,
				config.stream.encryption_policy(),
				config.stream.video.clone(),
				config.stream.audio.clone(),
				config.stream.control.clone(),
				session_manager.clone(),
				supported_codecs,
				shutdown.clone(),
			),
			session_manager: session_manager.clone(),
			_client_manager: client_manager.clone(),
			_webserver: Webserver::new(
				config.name.clone(),
				config.address.clone(),
				config.stream.port,
				config.stream.encryption_policy(),
				config.webserver.clone(),
				library,
				supported_codecs,
				hdr_supported,
				client_manager.persistent_state().get_uuid()?.to_string(),
				cert,
				client_manager,
				session_manager,
				config.frame_limit.clone(),
				shutdown.clone(),
			)?,
			_discovery: MdnsDiscovery::spawn(&config.address, config.webserver.port, &config.name),
		})
	}
}

#[cfg(test)]
mod cli_tests {
	use super::*;

	#[test]
	fn only_a_clean_signal_shutdown_exits_successfully() {
		assert_eq!(shutdown_exit_code(ShutdownReason::AppQuit, true), 0);
		assert_eq!(shutdown_exit_code(ShutdownReason::AppQuit, false), 1);
		assert_eq!(shutdown_exit_code(ShutdownReason::HttpShutdown, true), 2);
		assert_eq!(shutdown_exit_code(ShutdownReason::HttpsShutdown, true), 3);
		assert_eq!(shutdown_exit_code(ShutdownReason::RtspShutdown, true), 4);
		assert_eq!(shutdown_exit_code(ShutdownReason::SessionManagerShutdown, true), 5);
		assert_eq!(shutdown_exit_code(ShutdownReason::Restart, true), 6);
	}

	#[test]
	fn pairing_subcommand_needs_no_config_and_accepts_a_device_name() {
		let args = Args::try_parse_from(["pyroshine", "pair"]).unwrap();
		assert!(args.config.is_none());
		assert!(matches!(args.command, Some(Command::Pair { name: None })));
		let args = Args::try_parse_from(["pyroshine", "pair", "--name", "Living room"]).unwrap();
		assert!(matches!(args.command, Some(Command::Pair { name: Some(name) }) if name == "Living room"));
	}

	#[test]
	fn diag_takes_an_output_and_the_positional_config_path() {
		let args = Args::try_parse_from(["pyroshine", "diag"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Diag {
				output: None,
				offline: false,
				no_health_check: false
			})
		));
		let args = Args::try_parse_from([
			"pyroshine",
			"/tmp/config.toml",
			"diag",
			"-o",
			"/tmp",
			"--offline",
			"--no-health-check",
		])
		.unwrap();
		assert_eq!(args.config, Some(PathBuf::from("/tmp/config.toml")));
		assert!(matches!(
			args.command,
			Some(Command::Diag { output: Some(output), offline: true, no_health_check: true }) if output == std::path::Path::new("/tmp")
		));
	}

	#[test]
	fn web_setup_takes_an_optional_reset() {
		let args = Args::try_parse_from(["pyroshine", "web", "setup"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Setup { reset: false }
			})
		));
		let args = Args::try_parse_from(["pyroshine", "web", "setup", "--reset"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Setup { reset: true }
			})
		));
		let args = Args::try_parse_from(["pyroshine", "web", "url"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Url
			})
		));
	}

	#[test]
	fn healthcheck_keeps_its_positional_config_path() {
		let args = Args::try_parse_from(["pyroshine", "/tmp/config.toml", "healthcheck"]).unwrap();
		assert_eq!(args.config, Some(PathBuf::from("/tmp/config.toml")));
		assert!(matches!(args.command, Some(Command::Healthcheck)));
	}

	#[test]
	fn open_defaults_to_the_dashboard_and_the_tray_runs_attached_for_the_server() {
		let args = Args::try_parse_from(["pyroshine", "open"]).unwrap();
		assert!(matches!(args.command, Some(Command::Open { page }) if page == "dashboard"));
		let args = Args::try_parse_from(["pyroshine", "open", "clients"]).unwrap();
		assert!(matches!(args.command, Some(Command::Open { page }) if page == "clients"));
		let args = Args::try_parse_from(["pyroshine", "tray", "--attached"]).unwrap();
		assert!(matches!(args.command, Some(Command::Tray { attached: true })));
	}
}
