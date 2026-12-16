//! How an application ended, and what that means for the session.

use crate::sandbox::{ExitOutcome, SandboxedApplication};
use crate::session::failure::{StopCause, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;
use async_shutdown::ShutdownManager;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

/// How the application's main process ended. The sandbox's init exits with the application's
/// status, 128 + the signal number when a signal ended it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ExitStatus {
	/// The exit status, when the process exited.
	code: Option<i32>,
	/// The signal that ended it.
	signal: Option<i32>,
}

/// The init's own failure (see `sandbox::init`).
const INIT_FAILED: i32 = 125;

/// The command could not be started.
const COMMAND_NOT_STARTED: i32 = 127;

impl From<&ExitOutcome> for ExitStatus {
	fn from(outcome: &ExitOutcome) -> Self {
		use std::os::unix::process::ExitStatusExt;
		let ExitOutcome::Status(status) = outcome else {
			return Self::default();
		};
		match (status.code(), status.signal()) {
			(Some(code), _) if code > 128 && code < 128 + 65 => Self {
				code: None,
				signal: Some(code - 128),
			},
			(code, signal) => Self { code, signal },
		}
	}
}

impl ExitStatus {
	/// What happened to the process, completing "<title> ...".
	pub(super) fn describe(&self) -> String {
		match (self.code, self.signal) {
			(Some(0), _) => "exited normally".into(),
			(Some(INIT_FAILED), _) => "could not be started in the sandbox (status 125)".into(),
			(Some(COMMAND_NOT_STARTED), _) => "could not be started: its command was not found (status 127)".into(),
			(Some(status), _) => format!("exited with status {status}"),
			(None, Some(signal)) if signal_crashes(signal) => format!("crashed ({})", signal_name(signal)),
			(None, Some(signal)) => format!("was killed by {}", signal_name(signal)),
			(None, None) => "exited".into(),
		}
	}

	/// The process failed rather than quitting on its own: a non-zero status or a fatal signal.
	pub(super) fn failed(&self) -> bool {
		match (self.code, self.signal) {
			(Some(status), _) => status != 0,
			(None, Some(_)) => true,
			(None, None) => false,
		}
	}

	/// A crash rather than an exit the application chose.
	pub(super) fn crashed(&self) -> bool {
		self.signal
			.is_some_and(|signal| ![libc::SIGTERM, libc::SIGINT, libc::SIGHUP].contains(&signal))
	}
}

/// Signals whose default action dumps core: a crash of the program itself.
fn signal_crashes(signal: i32) -> bool {
	[
		libc::SIGQUIT,
		libc::SIGILL,
		libc::SIGABRT,
		libc::SIGBUS,
		libc::SIGFPE,
		libc::SIGSEGV,
	]
	.contains(&signal)
}

fn signal_name(signal: i32) -> String {
	let name = match signal {
		libc::SIGHUP => "SIGHUP",
		libc::SIGINT => "SIGINT",
		libc::SIGQUIT => "SIGQUIT",
		libc::SIGILL => "SIGILL",
		libc::SIGABRT => "SIGABRT",
		libc::SIGBUS => "SIGBUS",
		libc::SIGFPE => "SIGFPE",
		libc::SIGKILL => "SIGKILL",
		libc::SIGSEGV => "SIGSEGV",
		libc::SIGPIPE => "SIGPIPE",
		libc::SIGTERM => "SIGTERM",
		_ => return format!("signal {signal}"),
	};
	name.to_string()
}

/// An exit within this long after launch is reported as a startup failure.
const EARLY_EXIT: Duration = Duration::from_secs(30);

/// What to do about an early or failed exit. A command that quits cleanly
/// right away usually handed off to a process that was already running (a
/// second `steam` launch does this), so it gets no stream of its own.
fn exit_hint(exit: &ExitStatus, output: &str) -> String {
	if exit.failed() {
		output.to_string()
	} else {
		format!(
			"A command that exits right away often hands off to an instance that is already running, or starts \
			 another process and returns; Pyroshine ends the session when the launched command exits. Close the \
			 running instance, or launch a command that stays running. {output}"
		)
	}
}

/// What the exit monitor needs to explain an exit.
pub(super) struct ExitReport {
	pub(super) title: String,
	/// Where the application's output can be read.
	pub(super) output: String,
	pub(super) launched_at: Instant,
}

impl ExitReport {
	pub(super) fn cause(&self, exit: &ExitStatus) -> StopCause {
		let elapsed = self.launched_at.elapsed();
		let early = elapsed < EARLY_EXIT;
		let detail = format!(
			"{} {}, {} after launch.",
			self.title,
			exit.describe(),
			crate::session::failure::human_duration(elapsed)
		);
		let hint = (exit.failed() || early).then(|| exit_hint(exit, &self.output));
		StopCause {
			detail,
			hint,
			unexpected: exit.crashed() || (early && exit.failed()),
			reported: false,
		}
	}
}

pub(super) fn spawn_exit_monitor(
	report: ExitReport,
	sandbox: SandboxedApplication,
	unit_name: String,
	stop: ShutdownManager<SessionShutdownReason>,
	cause: StopCauseSlot,
) -> JoinHandle<()> {
	let mut exited = sandbox.exited();
	tokio::spawn(async move {
		tokio::select! {
			outcome = async {
				// Return an owned status, not a watch read guard, before awaiting cleanup.
				exited.wait_for(Option::is_some).await.map(|outcome| {
					(*outcome).clone().expect("waited for an exit status")
				})
			} => {
				let Ok(outcome) = outcome else {
					tracing::warn!("Application exit monitor stopped unexpectedly.");
					return;
				};
				let exit = ExitStatus::from(&outcome);
				let exit_cause = report.cause(&exit);
				tracing::info!(status = outcome.describe(), "{} Stopping session.", exit_cause.detail);
				// Recorded before the stop so teardown reports it.
				cause.record(exit_cause);
				// A natural exit is published before host cleanup. Do not stop workers
				// until that cleanup finishes; the manager will also join any sticky failure.
				let _ = crate::sandbox::stop_named(&unit_name).await;
				let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
			},
			_ = stop.wait_shutdown_triggered() => {},
		}
		drop(sandbox);
	})
}

/// Where the operator can read the application's output, as configured by its `stdout`/`stderr`
/// settings. The journal lines carry the application's title as their identifier.
pub(super) fn output_hint(title: &str, stdout: &Option<String>, stderr: &Option<String>) -> String {
	let identifier: String = title.chars().filter(|c| !c.is_control()).collect();
	let journal = format!("journalctl -t '{}' -e", identifier.replace('\'', "'\\''"));
	for value in [stderr, stdout].into_iter().flatten() {
		for prefix in ["file:", "append:", "truncate:"] {
			if let Some(path) = value.strip_prefix(prefix) {
				return format!("Its output is in {path}.");
			}
		}
		if ["journal", "kmsg", "syslog"]
			.iter()
			.any(|prefix| value.starts_with(prefix))
		{
			return format!("Read its output with: {journal}");
		}
		if value == "inherit" {
			return "Its output is in Pyroshine's log.".to_string();
		}
	}
	format!(
		"Its output is discarded: set stdout = \"journal\" and stderr = \"journal\" for this application, \
		 launch it again, then read it with: {journal}"
	)
}
