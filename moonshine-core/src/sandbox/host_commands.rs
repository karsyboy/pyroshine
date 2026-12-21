//! Application commands run on the host with the launch's environment and working directory.
//! The lifecycle owner awaits them; a cancelled launch stops the current pre or Do command before cleanup.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::launcher::{Priority, standard_io};
use crate::session::application::PrepCommand;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// Aggregate cleanup budget, including time spent terminating commands.
pub(super) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(180);

pub(super) type StopRequest = watch::Receiver<bool>;

pub(super) async fn stop_requested(stop: &mut StopRequest) {
	let _ = stop.wait_for(|requested| *requested).await;
}

/// A failed command is distinct from a command whose termination is unconfirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommandError {
	Failed,
	Unterminated,
}

/// How the commands run: the application's environment, folder and output.
#[derive(Clone)]
pub(super) struct HostCommands {
	pub name: String,
	pub envs: Vec<String>,
	pub working_directory: PathBuf,
	pub stdout: Option<String>,
	pub stderr: Option<String>,
}

impl HostCommands {
	fn command(&self, argv: &[String]) -> Result<std::process::Command, String> {
		let (program, args) = argv.split_first().ok_or("the command is empty")?;
		let mut command = std::process::Command::new(program);
		command.args(args).env_clear().current_dir(&self.working_directory);
		// Isolate each command for cancellation without signalling Pyroshine or other applications.
		std::os::unix::process::CommandExt::process_group(&mut command, 0);
		for entry in &self.envs {
			if let Some((key, value)) = entry.split_once('=') {
				command.env(key, value);
			}
		}
		command
			.stdin(Stdio::null())
			.stdout(standard_io(&self.stdout, &self.name, Priority::Info)?)
			.stderr(standard_io(&self.stderr, &self.name, Priority::Error)?);
		// SAFETY: umask is async-signal-safe and cannot fail.
		unsafe {
			std::os::unix::process::CommandExt::pre_exec(&mut command, || {
				libc::umask(super::launcher::APPLICATION_UMASK);
				Ok(())
			});
		}
		Ok(command)
	}

	/// Run the pre commands in order, cancelling the active command when stop is requested.
	pub async fn run_pre(&self, commands: &[Vec<String>], stop: &mut StopRequest) -> Result<(), CommandError> {
		for argv in commands {
			if *stop.borrow() {
				return Err(CommandError::Failed);
			}
			tracing::info!(command = ?argv, "Running a pre command.");
			self.run_command(argv, Some(&mut *stop), Instant::now() + COMMAND_TIMEOUT + REAP_TIMEOUT)
				.await?;
		}
		Ok(())
	}

	/// Execute Do in order, recording each completed operation (including empty Do).
	/// The caller owns the completed prefix until cleanup, including on failure or cancellation.
	pub async fn run_prep(
		&self,
		commands: &[PrepCommand],
		completed: &mut usize,
		stop: &mut StopRequest,
	) -> Result<(), CommandError> {
		for pair in commands {
			if *stop.borrow() {
				return Err(CommandError::Failed);
			}
			if !pair.do_command.is_empty() {
				tracing::info!(command = ?pair.do_command, "Running a Do command.");
				self.run_command(
					&pair.do_command,
					Some(&mut *stop),
					Instant::now() + COMMAND_TIMEOUT + REAP_TIMEOUT,
				)
				.await?;
			}
			*completed += 1;
		}
		Ok(())
	}

	/// Undo only completed Do operations, in reverse order, then run legacy post commands.
	/// Both stages share the same absolute deadline.
	///
	/// A command that exits non-zero, or that is killed at the deadline and confirmed gone, is
	/// logged and cleanup continues: like systemd's `ExecStopPost`, a failing hook does not make
	/// the service unusable, and restarting Pyroshine would not restore what the hook left behind.
	/// `Err` means only that a command's termination is unconfirmed: it may still run, so no
	/// further command starts and the lifecycle owner stays registered (see [`CommandError`]).
	pub async fn run_cleanup(&self, completed: &[PrepCommand], post: &[Vec<String>]) -> Result<(), CommandError> {
		self.run_cleanup_until(completed, post, Instant::now() + CLEANUP_TIMEOUT)
			.await
	}

	async fn run_cleanup_until(
		&self,
		completed: &[PrepCommand],
		post: &[Vec<String>],
		deadline: Instant,
	) -> Result<(), CommandError> {
		let undo = completed
			.iter()
			.rev()
			.filter(|pair| !pair.undo.is_empty())
			.map(|pair| (true, &pair.undo));
		for (is_undo, argv) in undo.chain(post.iter().map(|argv| (false, argv))) {
			if Instant::now() + REAP_TIMEOUT >= deadline {
				tracing::error!(
					"Host cleanup did not finish in {} seconds; the remaining Undo/post commands are skipped.",
					CLEANUP_TIMEOUT.as_secs()
				);
				return Ok(());
			}
			let stage = if is_undo { "Undo" } else { "post" };
			if is_undo {
				tracing::info!(command = ?argv, "Running an Undo command.");
			} else {
				tracing::info!(command = ?argv, "Running a post command.");
			}
			match self.run_command(argv, None, deadline).await {
				Ok(()) => {},
				Err(CommandError::Failed) => {
					tracing::warn!(command = ?argv, "The {stage} command failed; continuing with cleanup.");
				},
				Err(error @ CommandError::Unterminated) => return Err(error),
			}
		}
		Ok(())
	}

	async fn run_command(
		&self,
		argv: &[String],
		stop: Option<&mut StopRequest>,
		deadline: Instant,
	) -> Result<(), CommandError> {
		let command_deadline = (Instant::now() + COMMAND_TIMEOUT).min(deadline - REAP_TIMEOUT);
		if Instant::now() >= command_deadline {
			return Err(CommandError::Failed);
		}
		// Only the lifecycle owner may signal the group. In particular, do not
		// implicitly kill a numeric PID on Drop after losing wait ownership.
		let mut child = self
			.command(argv)
			.and_then(|command| {
				tokio::process::Command::from(command)
					.spawn()
					.map_err(|e| e.to_string())
			})
			.map_err(|e| {
				tracing::error!("Cannot start host command {argv:?}: {e}");
				CommandError::Failed
			})?;
		let pid = child.id().ok_or(CommandError::Unterminated)?;
		let outcome = tokio::select! {
			biased;
			// Check exit first: a completed pre must not be mistaken for an interrupted one.
			// WNOWAIT keeps the group leader's PID reserved until failure cleanup has
			// signalled its group. Calling Child::wait here would reap it too soon.
			status = observe_exit(pid) => Some(status),
			_ = async {
				match stop {
					Some(stop) => stop_requested(stop).await,
					None => std::future::pending().await,
				}
			} => None,
			_ = tokio::time::sleep_until(command_deadline) => None,
		};
		// Cancellation may wake us while observe_exit is sleeping. Check once more
		// before signalling so a completed Do is still recorded by its owner.
		let outcome = match outcome {
			Some(status) => Some(status),
			None => probe_exit(pid).transpose(),
		};
		let failed = matches!(&outcome, Some(Ok(false)));
		match outcome {
			Some(Ok(true)) => {
				// The leader has exited successfully; preserve legacy commands that
				// intentionally start a background service on success.
				return match child.wait().await {
					Ok(status) if status.success() => Ok(()),
					_ => Err(CommandError::Unterminated),
				};
			},
			Some(Ok(false)) => {},
			Some(Err(e)) => {
				// The leader's ownership could not be established. Never signal a
				// group whose numeric identifier may already have been reused.
				tracing::error!("Cannot observe host command {argv:?}: {e}");
				return Err(CommandError::Unterminated);
			},
			None => tracing::warn!("Host command {argv:?} cancelled or timed out; stopping its process group."),
		}
		// The child is still owned and has not been reaped, even on a failed exit.
		// Signal only its newly created group before allowing the PID to be reused.
		let reap_deadline = deadline.min(Instant::now() + REAP_TIMEOUT);
		{
			// SAFETY: negative PID selects this command's private process group.
			let result = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
			if result < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
				tracing::error!("Cannot terminate host command group {pid}.");
				let _ = child.start_kill();
				let _ = tokio::time::timeout_at(reap_deadline, child.wait()).await;
				return Err(CommandError::Unterminated);
			}
		}
		let status = tokio::time::timeout_at(reap_deadline, child.wait()).await;
		if let Ok(Ok(status)) = status {
			if failed {
				// The caller decides what a failure means: it fails a launch for pre/Do,
				// and is only a warning for Undo/post.
				tracing::warn!("Host command {argv:?} failed ({status}).");
			}
			if group_gone(pid, reap_deadline).await {
				return Err(CommandError::Failed);
			}
		}
		tracing::error!("Host command {argv:?} or its process group did not terminate in time.");
		Err(CommandError::Unterminated)
	}
}

/// Observe the exit status without reaping the leader. No other code waits on this Child
/// while this future is live. WNOHANG keeps the syscall nonblocking on runtime workers.
async fn observe_exit(pid: u32) -> std::io::Result<bool> {
	loop {
		if let Some(success) = probe_exit(pid)? {
			return Ok(success);
		}
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

fn probe_exit(pid: u32) -> std::io::Result<Option<bool>> {
	loop {
		// SAFETY: zero is a valid initial siginfo_t; waitid writes the exit information.
		let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
		// SAFETY: valid output pointer and the PID of our unreaped child.
		let result = unsafe {
			libc::waitid(
				libc::P_PID,
				pid as libc::id_t,
				&mut info,
				libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
			)
		};
		if result < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			return Err(error);
		}
		// SAFETY: waitid returned successfully; si_pid is zero when no exit is pending.
		if unsafe { info.si_pid() } == 0 {
			return Ok(None);
		}
		// SAFETY: the siginfo_t contains the observed child's exit status.
		let status = unsafe { info.si_status() };
		return Ok(Some(info.si_code == libc::CLD_EXITED && status == 0));
	}
}

/// Only probe the group after reaping: its numeric ID could eventually be reused, so never
/// send another signal. A lingering group (including unreaped descendants) fails closed.
async fn group_gone(pid: u32, deadline: Instant) -> bool {
	loop {
		// SAFETY: signal 0 only probes existence of the isolated process group.
		let result = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
		if result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
			return true;
		}
		if Instant::now() >= deadline {
			return false;
		}
		tokio::time::sleep_until((Instant::now() + Duration::from_millis(10)).min(deadline)).await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn commands(dir: &std::path::Path) -> HostCommands {
		HostCommands {
			name: "test".into(),
			envs: vec![format!("TEST_DIR={}", dir.display()), "PATH=/usr/bin:/bin".into()],
			working_directory: dir.to_path_buf(),
			stdout: None,
			stderr: None,
		}
	}

	fn sh(script: &str) -> Vec<String> {
		vec!["sh".into(), "-c".into(), script.into()]
	}

	#[tokio::test]
	async fn pre_commands_run_in_order_and_stop_at_a_failure() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let (_stop, mut request) = watch::channel(false);
		assert!(
			host.run_pre(&[sh("echo a >> log"), sh("echo b >> \"$TEST_DIR/log\"")], &mut request)
				.await
				.is_ok()
		);
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "a\nb\n");
		assert!(
			host.run_pre(&[sh("exit 3"), sh("echo c >> log")], &mut request)
				.await
				.is_err()
		);
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "a\nb\n");
	}

	#[tokio::test]
	async fn post_commands_are_awaited_and_continue_after_failure() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		// A failing post command is logged; it neither stops cleanup nor fails it.
		assert_eq!(
			host.run_cleanup(&[], &[sh("echo a >> log"), sh("exit 3"), sh("echo b >> log")])
				.await,
			Ok(())
		);
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "a\nb\n");
	}

	#[tokio::test]
	async fn prep_rolls_back_completed_pairs_in_reverse_order() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let (_stop, mut request) = watch::channel(false);
		let pairs = [
			PrepCommand {
				do_command: sh("echo do1 >> log"),
				undo: sh("echo undo1 >> log"),
			},
			PrepCommand {
				do_command: vec![],
				undo: sh("echo undo2 >> log"),
			},
			PrepCommand {
				do_command: sh("echo do3 >> log"),
				undo: vec![],
			},
			PrepCommand {
				do_command: sh("echo do4 >> log; exit 3"),
				undo: sh("echo unexpected >> log"),
			},
			PrepCommand {
				do_command: sh("echo unexpected >> log"),
				undo: sh("echo unexpected >> log"),
			},
		];
		let mut completed = 0;
		assert_eq!(host.run_pre(&[sh("echo pre >> log")], &mut request).await, Ok(()));
		assert_eq!(
			host.run_prep(&pairs, &mut completed, &mut request).await,
			Err(CommandError::Failed)
		);
		assert_eq!(completed, 3);
		assert_eq!(
			host.run_cleanup(&pairs[..completed], &[sh("echo post >> log")]).await,
			Ok(())
		);
		assert_eq!(
			std::fs::read_to_string(dir.path().join("log")).unwrap(),
			"pre\ndo1\ndo3\ndo4\nundo2\nundo1\npost\n"
		);
	}

	#[tokio::test]
	async fn undo_failure_does_not_skip_other_cleanup() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let (_stop, mut request) = watch::channel(false);
		let pairs = [
			PrepCommand {
				do_command: vec![],
				undo: sh("echo undo1 >> log"),
			},
			PrepCommand {
				do_command: sh("true"),
				undo: sh("echo undo2 >> log; exit 4"),
			},
		];
		let mut completed = 0;
		assert_eq!(host.run_prep(&pairs, &mut completed, &mut request).await, Ok(()));
		assert_eq!(completed, 2);
		assert_eq!(
			host.run_cleanup(&pairs[..completed], &[sh("echo post >> log")]).await,
			Ok(())
		);
		assert_eq!(
			std::fs::read_to_string(dir.path().join("log")).unwrap(),
			"undo2\nundo1\npost\n"
		);
	}

	#[tokio::test]
	async fn expired_cleanup_budget_skips_commands_without_failing() {
		let dir = tempfile::tempdir().unwrap();
		assert!(
			commands(dir.path())
				.run_cleanup_until(
					&[PrepCommand {
						do_command: vec![],
						undo: sh("touch unexpected")
					}],
					&[sh("touch unexpected")],
					Instant::now(),
				)
				.await
				.is_ok()
		);
		assert!(!dir.path().join("unexpected").exists());
	}

	#[tokio::test]
	async fn cancelled_pre_reaps_the_leader_and_does_not_start_the_next_command() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let (stop, mut request) = watch::channel(false);
		let log = dir.path().join("pid");
		let task = tokio::spawn(async move {
			host.run_pre(
				&[sh("echo $$ > pid; exec sleep 300"), sh("touch unexpected")],
				&mut request,
			)
			.await
		});
		let pid = tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				if let Some(pid) = std::fs::read_to_string(&log)
					.ok()
					.and_then(|s| s.trim().parse::<u32>().ok())
				{
					break pid;
				}
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
		stop.send_replace(true);
		assert_eq!(
			tokio::time::timeout(Duration::from_secs(5), task)
				.await
				.unwrap()
				.unwrap(),
			Err(CommandError::Failed)
		);
		assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
		assert!(!dir.path().join("unexpected").exists());
	}

	#[tokio::test]
	async fn failed_command_kills_its_process_group_before_cleanup() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let argv = sh("(echo ready > ready; exec sleep 300) & echo $! > pid; \
			 while [ ! -f ready ]; do sleep 0.01; done; exit 7");
		let result = host
			.run_command(&argv, None, Instant::now() + REAP_TIMEOUT + Duration::from_secs(5))
			.await;
		assert!(result.is_err());
		let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
		let path = format!("/proc/{}/stat", pid.trim());
		assert!(
			std::fs::read_to_string(path)
				.map(|stat| stat.rsplit(") ").next().is_some_and(|rest| rest.starts_with('Z')))
				.unwrap_or(true),
			"descendant survived a failed hook"
		);
	}

	#[tokio::test]
	async fn timed_out_command_kills_its_process_group() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let argv = sh("sleep 300 & echo $$ $! > pids; wait");
		let deadline = Instant::now() + REAP_TIMEOUT + Duration::from_secs(1);
		let result = host.run_command(&argv, None, deadline).await;
		assert!(result.is_err());
		let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
		// PID 1 in some CI containers does not reap orphaned zombies. Such a lingering
		// group is conservatively an Unterminated error, but no member may keep running.
		for pid in pids.split_whitespace() {
			let path = format!("/proc/{pid}/stat");
			assert!(
				std::fs::read_to_string(path)
					.map(|stat| stat.rsplit(") ").next().is_some_and(|rest| rest.starts_with('Z')))
					.unwrap_or(true),
				"process {pid} survived cancellation"
			);
		}
	}
}
