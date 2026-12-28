use std::io::IsTerminal;
use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::cli::{Args, Command};
use crate::daemon::StartupError;

mod cli;
mod commands;
mod daemon;
mod diag;
mod pair;
mod probe;
mod restart;
mod runtime;
mod services;
mod shutdown;
mod tray;
mod web;

/// Why the process failed, by where its reason is reported.
enum Failure {
	/// A command line user reads it on standard error.
	Command(String),
	/// The server logs it with its other messages.
	Startup(StartupError),
}

impl From<String> for Failure {
	fn from(error: String) -> Self {
		Self::Command(error)
	}
}

impl From<StartupError> for Failure {
	fn from(error: StartupError) -> Self {
		Self::Startup(error)
	}
}

fn main() -> ExitCode {
	// The sandbox's helper processes are this binary too. They must start before any thread does:
	// the device helper enters the sandbox's namespaces, which needs a single-threaded process.
	moonshine_core::sandbox::run_helper_if_requested();

	match bootstrap(Args::parse()) {
		Ok(()) => ExitCode::SUCCESS,
		Err(Failure::Command(error)) => {
			eprintln!("{error}");
			ExitCode::FAILURE
		},
		Err(Failure::Startup(error)) => {
			tracing::error!("{error}");
			ExitCode::FAILURE
		},
	}
}

fn bootstrap(args: Args) -> Result<(), Failure> {
	// The commands that open an encoder.
	if matches!(
		&args.command,
		None | Some(Command::Healthcheck | Command::Probe { .. } | Command::Diag { .. })
	) {
		// SAFETY: no thread was started yet.
		unsafe { moonshine_core::request_low_latency_encoding() };
	}
	let _runtime = if matches!(&args.command, None | Some(Command::Healthcheck))
		|| matches!(&args.command, Some(Command::Diag { .. })) && std::env::var_os("XDG_RUNTIME_DIR").is_none()
	{
		Some(runtime::prepare(args.command.is_none())?)
	} else {
		None
	};
	// Media encoding, compositing, audio and FEC run on dedicated OS threads.
	// Capping Tokio workers avoids multi-core work-stealing bounce and extra
	// glibc malloc arenas while keeping concurrency for network, control and UI.
	let worker_threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 2));
	tokio::runtime::Builder::new_multi_thread()
		.worker_threads(worker_threads)
		.on_thread_start(moonshine_core::session::scheduling::wake_early_on_the_runtime)
		.enable_all()
		.build()
		.map_err(|e| format!("Failed to start the async runtime: {e}"))?
		.block_on(run(args))
}

async fn run(args: Args) -> Result<(), Failure> {
	init_tracing();
	let config_path = args.config_path();
	let bus = moonshine_core::runtime::management_address;
	match args.command {
		None => daemon::run(config_path, !args.no_health_check).await?,
		Some(Command::Healthcheck) => daemon::health_check(config_path).await?,
		Some(Command::Probe {
			capabilities_only,
			output,
		}) => probe::run_child(capabilities_only, &output).await?,
		Some(Command::Desktop { action }) => commands::desktop(action).await?,
		Some(Command::Web { action }) => commands::web(action).await?,
		Some(Command::Open { page }) => tray::open(&page).await.map_err(|e| e.to_string())?,
		Some(Command::Tray { attached }) => tray::run(attached).await.map_err(|e| e.to_string())?,
		Some(Command::Pair { name }) => pair::run(name.as_deref().unwrap_or(""), bus())
			.await
			.map_err(|error| format!("Pairing failed: {error}"))?,
		Some(Command::Diag {
			output,
			offline,
			no_health_check,
		}) => diag::run(config_path, output, offline, !no_health_check, bus())
			.await
			.map_err(|e| e.to_string())?,
	}
	Ok(())
}

fn init_tracing() {
	tracing_subscriber::registry()
		.with(tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal()))
		.with(EnvFilter::try_from_env("MOONSHINE_LOG").unwrap_or_else(|_| EnvFilter::new("error")))
		.init();
}
