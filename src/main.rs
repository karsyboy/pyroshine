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
	// A capability that the service manager gave the server is not for the programs it starts.
	// Before any thread starts: a thread's set goes to the threads that it makes.
	moonshine_core::service_capabilities::keep_from_children();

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
		.with(log_filter(std::env::var("MOONSHINE_LOG").ok().as_deref()))
		.init();
}

/// The filter that `MOONSHINE_LOG` asks for, or errors only.
///
/// The security audit log has a target of its own, `pyroshine::audit`, which a filter by the
/// name of the crates (`moonshine=info`, as the packaged service sets) does not cover. It is
/// written unless the filter itself says something about `pyroshine`.
fn log_filter(wanted: Option<&str>) -> EnvFilter {
	let filter = wanted
		.and_then(|wanted| EnvFilter::try_new(wanted).ok())
		.unwrap_or_else(|| EnvFilter::new("error"));
	if wanted.is_some_and(|wanted| wanted.contains("pyroshine")) {
		return filter;
	}
	match "pyroshine::audit=info".parse() {
		Ok(audit) => filter.add_directive(audit),
		Err(_) => filter,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Mutex};

	use super::*;

	#[derive(Clone, Default)]
	struct Lines(Arc<Mutex<Vec<u8>>>);

	impl std::io::Write for Lines {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	impl tracing_subscriber::fmt::MakeWriter<'_> for Lines {
		type Writer = Self;

		fn make_writer(&self) -> Self {
			self.clone()
		}
	}

	/// What reaches the log with `wanted` as `MOONSHINE_LOG`.
	fn written(wanted: Option<&str>) -> String {
		let lines = Lines::default();
		let log = tracing_subscriber::registry()
			.with(
				tracing_subscriber::fmt::layer()
					.with_ansi(false)
					.with_writer(lines.clone()),
			)
			.with(log_filter(wanted));
		tracing::subscriber::with_default(log, || {
			tracing::warn!(target: "pyroshine::audit", "a wrong password");
			tracing::info!(target: "moonshine_core::session", "a session");
			tracing::info!(target: "another_crate", "a line of a library");
		});
		let lines = lines.0.lock().unwrap().clone();
		String::from_utf8(lines).unwrap()
	}

	#[test]
	fn the_audit_log_is_written_unless_the_filter_says_otherwise() {
		// What the packaged service sets.
		let packaged = written(Some("moonshine=info"));
		assert!(packaged.contains("a wrong password"), "{packaged}");
		assert!(packaged.contains("a session"), "{packaged}");
		assert!(!packaged.contains("a line of a library"), "{packaged}");

		let unset = written(None);
		assert!(unset.contains("a wrong password"), "{unset}");
		assert!(!unset.contains("a session"), "{unset}");

		let unreadable = written(Some("moonshine=loud"));
		assert!(unreadable.contains("a wrong password"), "{unreadable}");

		let turned_off = written(Some("moonshine=info,pyroshine=off"));
		assert!(!turned_off.contains("a wrong password"), "{turned_off}");
		assert!(turned_off.contains("a session"), "{turned_off}");
	}
}
