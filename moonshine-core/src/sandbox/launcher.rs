//! Starts an application in a bubblewrap sandbox, and stops it.
//!
//! The steps:
//!
//! 1. Start `bwrap` with the sandbox's mounts. It runs the init (Pyroshine's own binary).
//! 2. Read the init's host PID from `--info-fd`, and open a pidfd on it.
//! 3. Wait until the init reports that it runs. bwrap writes `--info-fd` before it sets up the
//!    mounts, so only now is the sandbox's mount namespace complete.
//! 4. Start the device helper, and wait until it has hidden the host's `/dev` in the sandbox.
//! 5. Send the init its go. It runs the application.
//! 6. Start the device task, which adds the session's pads through the device helper.
//!
//! Each sandbox has a private `$XDG_RUNTIME_DIR`. When systemd is installed and Pyroshine's
//! cgroup is delegated, the init starts its own user manager there (see `user_manager.rs`).
//!
//! Each running sandbox is registered by name. The session's teardown stops it with
//! [`stop_named`]: SIGTERM to the init, which stops every process in the sandbox; SIGKILL after
//! [`STOP_WAIT`]. Then the device helper, the uinput proxy and the cgroup go, and host cleanup
//! commands (Undo, then legacy post) run and are awaited. Dropping a [`SandboxedApplication`] only releases the handle.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::device_helper::{HOSTDEV, READY, SOCKET_FD};
use super::devices::DeviceTask;
use super::host_commands::{CommandError, HostCommands, StopRequest, stop_requested};
use super::hostdev::Entry;
use super::init::{GO_FD, InitSpec, READY_FD, STOP_TIMEOUT};
use super::uinput_proxy::UinputProxy;
use super::user_manager::{self, SandboxCgroup, UserManagerSpec};
use super::{DEVICES_ARG, INIT_ARG, SandboxConfig};
use crate::session::application::PrepCommand;

/// Where the init (Pyroshine's own binary) is mounted in the sandbox.
const INIT_PATH: &str = "/run/.moonshine-init";

/// How long Pyroshine waits for the sandbox to stop before SIGKILL. Longer than the init's own
/// budget ([`STOP_TIMEOUT`]), shorter than the session's shutdown timeout.
const STOP_WAIT: Duration = Duration::from_secs(8);

/// How long the sandbox gets to go after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Budget for stopping even during setup, including the host cleanup budget and slack.
pub(crate) const STOP_DEADLINE: Duration = Duration::from_secs(240);

/// How long to wait for bwrap and the device helper to be ready.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The value of `/run/host/container-manager` in the sandbox. SDL then watches `/dev/input` with
/// inotify instead of udev, so it sees the pads that the device helper adds later.
const CONTAINER_MANAGER: &str = "moonshine";

/// The file mode mask of the applications and their pre and post commands: the user manager's
/// default, not the stricter one of Pyroshine's service.
pub(super) const APPLICATION_UMASK: libc::mode_t = 0o022;

/// Fixed fd numbers in bwrap's process.
const INFO_FD: RawFd = 3;
const EXE_FD: RawFd = 5;
const MANAGER_FD: RawFd = 6;
const SESSION_SELECT_FD: RawFd = 8;

/// The folder in the sandbox with Pyroshine's helpers for Steam. It comes first in `PATH`.
const STEAM_HELPERS: &str = "/run/moonshine/bin";

/// Steam started with `-steamos3` runs `steamos-session-select` for "Switch to Desktop" in its power
/// menu. Pyroshine's version shuts Steam down, which ends the session.
const STEAMOS_SESSION_SELECT: &str = include_str!("../../../dist/steamos-session-select");

/// What to start in the sandbox.
pub(crate) struct LaunchSpec {
	pub sandbox: SandboxConfig,
	/// Registers the sandbox for [`stop_named`]; one sandbox per name runs at a time.
	pub registry_name: String,
	/// The application's name, for its lines in the journal.
	pub name: String,
	/// Tags the session's pads (see [`super::device_tag`]).
	pub session_name: String,
	pub command: Vec<String>,
	/// `KEY=value` entries; the whole environment of the application.
	pub envs: Vec<String>,
	/// The expanded, absolute working directory.
	pub working_directory: Option<String>,
	pub pre_commands: Vec<Vec<String>>,
	pub post_commands: Vec<Vec<String>>,
	pub prep_commands: Vec<PrepCommand>,
	pub stdout: Option<String>,
	pub stderr: Option<String>,
	/// Whether the application also gets the computer's own controllers.
	pub host_gamepads: bool,
	/// Whether Steam gets Pyroshine's `steamos-session-select`, first in `PATH`.
	pub steam_integration: bool,
	pub launch_timeout: Duration,
	/// The profile's home folder, mounted over `$HOME`.
	pub profile_home: Option<PathBuf>,
	/// Game Mode: the compositor's input channel for the uinput proxy's keyboard and pointer
	/// relay. `None` keeps devices on the kernel path alone (Desktop Mode, sandbox tests).
	pub seat_input: Option<super::uinput_seat::InputSender>,
}

/// Why a launch failed. The log has the details.
#[derive(Debug)]
pub(crate) enum LaunchError {
	/// bubblewrap is missing, or the sandbox could not be set up.
	Setup(String),
	/// A pre command failed or took too long.
	PreCommand,
	/// The pre command could not be confirmed terminated.
	PreCommandUnterminated,
	/// A Do command failed or timed out.
	PrepCommand,
	/// Termination of a Do command could not be established.
	PrepCommandUnterminated,
	/// Stop was requested before launch completed.
	Cancelled,
	/// The application exited within the launch timeout.
	EarlyExit(ExitOutcome),
}

/// How the sandbox (bwrap, the init, so the application) exited.
#[derive(Clone, Debug)]
pub(crate) enum ExitOutcome {
	Status(std::process::ExitStatus),
	/// The status could not be read.
	Unknown(String),
}

impl ExitOutcome {
	/// The status as the log shows it.
	pub fn describe(&self) -> String {
		match self {
			Self::Status(status) => describe_exit(*status),
			Self::Unknown(e) => format!("an unknown status ({e})"),
		}
	}
}

/// An application running in a sandbox. Dropping it releases the handle only; [`stop_named`]
/// stops the sandbox.
pub(crate) struct SandboxedApplication {
	/// Set to the exit status when the sandbox exits.
	exited: tokio::sync::watch::Receiver<Option<ExitOutcome>>,
}

/// Failure is sticky: subsequent stops must not report success or permit replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopError {
	/// The sandbox's termination could not be established.
	ApplicationNotStopped,
	/// The sandbox stopped, but a host command or a sandbox helper could not be confirmed
	/// terminated, so the next launch could overlap it. A hook that merely exits non-zero is
	/// not a cleanup failure.
	CleanupFailed,
}

/// One owner is registered before any host command runs. It is not replaced until cleanup succeeds.
struct Running {
	init_pid: AtomicU32,
	stop: tokio::sync::watch::Sender<bool>,
	done: tokio::sync::watch::Receiver<Option<Result<(), StopError>>>,
}

/// What the sandbox holds on the host, released after it stopped.
#[derive(Default)]
struct Resources {
	devices: Option<DeviceTask>,
	helper: Option<std::process::Child>,
	uinput_proxy: Option<UinputProxy>,
	cgroup: Option<SandboxCgroup>,
}

impl Resources {
	/// Release on the lifecycle's blocking worker. Attempt every release even after a failure.
	fn release(mut self) -> Result<(), StopError> {
		let stopped = self.stop_workers();
		let cgroup_empty = self.cgroup.take().is_none_or(SandboxCgroup::remove);
		if !cgroup_empty {
			Err(StopError::ApplicationNotStopped)
		} else if !stopped {
			Err(StopError::CleanupFailed)
		} else {
			Ok(())
		}
	}

	fn stop_workers(&mut self) -> bool {
		// Kill the helper first: the device thread may be blocked waiting for its reply.
		let helper_stopped = self
			.helper
			.take()
			.is_none_or(|mut helper| terminate_helper(&mut helper));
		let devices_stopped = self.devices.take().is_none_or(DeviceTask::stop);
		let proxy_stopped = self.uinput_proxy.take().is_none_or(UinputProxy::stop);
		helper_stopped && devices_stopped && proxy_stopped
	}
}

impl Drop for Resources {
	fn drop(&mut self) {
		// Fallback for unwinding, not the normal ownership path.
		let _ = self.stop_workers();
		self.cgroup.take();
	}
}

fn terminate_helper(helper: &mut std::process::Child) -> bool {
	// Child owns the PID until try_wait reaps it. Do not kill an already reaped PID.
	match helper.try_wait() {
		Ok(Some(_)) => return true,
		Ok(None) => {},
		Err(e) => {
			tracing::error!("Cannot establish sandbox device helper status: {e}");
			return false;
		},
	}
	let _ = helper.kill();
	wait_for_helper_exit(helper, std::time::Instant::now() + KILL_WAIT)
}

fn wait_for_helper_exit(helper: &mut std::process::Child, deadline: std::time::Instant) -> bool {
	loop {
		match helper.try_wait() {
			Ok(Some(_)) => return true,
			Ok(None) if std::time::Instant::now() < deadline => {
				std::thread::sleep(Duration::from_millis(10));
			},
			result => {
				tracing::error!(?result, "Sandbox device helper termination could not be established");
				return false;
			},
		}
	}
}

/// Partial setup and running state are owned by the same task. Even a failed setup retains
/// bwrap and its pidfd until termination has been checked.
#[derive(Default)]
struct SandboxProcess {
	child: Option<tokio::process::Child>,
	init: Option<OwnedFd>,
	resources: Resources,
}

static RUNNING: Mutex<Option<HashMap<String, Arc<Running>>>> = Mutex::new(None);

fn registry() -> std::sync::MutexGuard<'static, Option<HashMap<String, Arc<Running>>>> {
	RUNNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn init_pid(name: &str) -> Option<u32> {
	registry()
		.as_ref()
		.and_then(|running| running.get(name))
		.map(|running| running.init_pid.load(Ordering::Acquire))
		.filter(|pid| *pid != 0)
}

fn unregister(name: &str, running: &Arc<Running>) {
	let mut registry = registry();
	if let Some(map) = registry.as_mut()
		&& map.get(name).is_some_and(|current| Arc::ptr_eq(current, running))
	{
		map.remove(name);
	}
}

/// Includes preparation, cleanup and failed owners, not just live init processes.
pub(crate) fn is_running(name: &str) -> bool {
	registry().as_ref().is_some_and(|running| running.contains_key(name))
}

/// Join the same completion result from any number of callers. Dropping a waiter cannot cancel
/// cleanup. A failed owner stays registered so another stop cannot report false success.
pub(crate) async fn stop_named(name: &str) -> Result<(), StopError> {
	let running = registry().as_ref().and_then(|running| running.get(name)).cloned();
	let Some(running) = running else {
		return Ok(());
	};
	running.stop.send_replace(true);
	let mut done = running.done.clone();
	let result = tokio::time::timeout(STOP_DEADLINE, done.wait_for(Option::is_some))
		.await
		.map_err(|_| StopError::ApplicationNotStopped)?
		.map_err(|_| StopError::ApplicationNotStopped)?;
	(*result).expect("waited for completion")
}

/// A cancelled launch waiter requests stop but never runs cleanup from Drop.
struct LaunchWaiter(Option<Arc<Running>>);

impl Drop for LaunchWaiter {
	fn drop(&mut self) {
		if let Some(owner) = self.0.take() {
			owner.stop.send_replace(true);
		}
	}
}

fn check_stop(stop: &StopRequest) -> Result<(), LaunchError> {
	if *stop.borrow() {
		Err(LaunchError::Cancelled)
	} else {
		Ok(())
	}
}

impl SandboxedApplication {
	/// The task owns the launch through teardown, even if the manager cancels its launch future.
	pub async fn spawn(spec: LaunchSpec) -> Result<Self, LaunchError> {
		let bwrap = which::which("bwrap").map_err(|_| {
			tracing::error!("The sandbox is on, but bubblewrap (bwrap) is not installed.");
		})?;
		let home = dirs::home_dir().ok_or_else(|| tracing::error!("Cannot find the home folder."))?;
		if let Some(profile) = &spec.profile_home {
			std::fs::create_dir_all(profile)
				.map_err(|e| tracing::error!("Cannot create the profile folder {}: {e}", profile.display()))?;
		}
		Self::spawn_owned(spec, bwrap, home).await
	}

	async fn spawn_owned(spec: LaunchSpec, bwrap: PathBuf, home: PathBuf) -> Result<Self, LaunchError> {
		let (stop, stop_rx) = tokio::sync::watch::channel(false);
		let (done_tx, done) = tokio::sync::watch::channel(None);
		let owner = Arc::new(Running {
			init_pid: AtomicU32::new(0),
			stop,
			done,
		});
		{
			let mut registry = registry();
			let map = registry.get_or_insert_with(HashMap::new);
			if map.contains_key(&spec.registry_name) {
				return Err(LaunchError::Setup(
					"An application lifecycle is already registered under this name.".into(),
				));
			}
			map.insert(spec.registry_name.clone(), owner.clone());
		}
		let (ready_tx, ready) = tokio::sync::oneshot::channel();
		let mut waiter = LaunchWaiter(Some(owner.clone()));
		tokio::spawn(run_lifecycle(spec, bwrap, home, owner, stop_rx, done_tx, ready_tx));
		let result = ready
			.await
			.map_err(|_| LaunchError::Setup("Application lifecycle task failed.".into()))?;
		let _ = waiter.0.take();
		result
	}

	pub fn exited(&self) -> tokio::sync::watch::Receiver<Option<ExitOutcome>> {
		self.exited.clone()
	}
}

async fn run_lifecycle(
	spec: LaunchSpec,
	bwrap: PathBuf,
	home: PathBuf,
	owner: Arc<Running>,
	mut stop: StopRequest,
	done: tokio::sync::watch::Sender<Option<Result<(), StopError>>>,
	ready: tokio::sync::oneshot::Sender<Result<SandboxedApplication, LaunchError>>,
) {
	let host = HostCommands {
		name: spec.name.clone(),
		envs: spec.envs.clone(),
		working_directory: spec
			.working_directory
			.as_ref()
			.map(PathBuf::from)
			.unwrap_or_else(|| home.clone()),
		stdout: spec.stdout.clone(),
		stderr: spec.stderr.clone(),
	};
	let mut process = SandboxProcess::default();
	let mut completed = 0;
	let result = async {
		host.run_pre(&spec.pre_commands, &mut stop)
			.await
			.map_err(|error| match error {
				CommandError::Unterminated => LaunchError::PreCommandUnterminated,
				CommandError::Failed if *stop.borrow() => LaunchError::Cancelled,
				CommandError::Failed => LaunchError::PreCommand,
			})?;
		host.run_prep(&spec.prep_commands, &mut completed, &mut stop)
			.await
			.map_err(|error| match error {
				CommandError::Unterminated => LaunchError::PrepCommandUnterminated,
				CommandError::Failed if *stop.borrow() => LaunchError::Cancelled,
				CommandError::Failed => LaunchError::PrepCommand,
			})?;
		check_stop(&stop)?;
		start_sandbox(&spec, &bwrap, &home, &owner, &stop, &mut process).await?;
		let child = process.child.as_mut().expect("setup started bwrap");
		let early = tokio::select! {
			biased;
			_ = stop_requested(&mut stop) => return Err(LaunchError::Cancelled),
			status = child.wait() => Some(exit_outcome(status)),
			_ = tokio::time::sleep(spec.launch_timeout) => None,
		};
		if let Some(outcome) = early {
			let hint = match spec.stderr.as_deref() {
				None | Some("null") => " Set `stderr = \"journal\"` for the application to see its output.",
				Some(_) => " See the application's stderr output for the reason.",
			};
			tracing::warn!(
				"The application exited within {} s of its launch, with {}.{hint}",
				spec.launch_timeout.as_secs_f32(),
				outcome.describe()
			);
			return Err(LaunchError::EarlyExit(outcome));
		}
		Ok(())
	}
	.await;
	let mut launch_error = None;
	let mut pending_ready = Some(ready);
	let mut exit_report = None;
	match result {
		Ok(()) => {
			let (exited_tx, exited) = tokio::sync::watch::channel(None);
			let ready = pending_ready.take().expect("launch result not sent");
			if ready.send(Ok(SandboxedApplication { exited })).is_ok() {
				tracing::info!("Application launched in a sandbox.");
				let child = process.child.as_mut().expect("setup started bwrap");
				tokio::select! {
					biased;
					_ = stop_requested(&mut stop) => {},
					status = child.wait() => {
						let outcome = exit_outcome(status);
						tracing::info!(status = outcome.describe(), "Application exited.");
						exited_tx.send_replace(Some(outcome));
					},
				}
				exit_report = Some(exited_tx);
			}
		},
		Err(error) => launch_error = Some(error),
	}
	let result = if matches!(
		&launch_error,
		Some(LaunchError::PreCommandUnterminated | LaunchError::PrepCommandUnterminated)
	) {
		tracing::error!("Preparation command termination is unconfirmed; skipping host cleanup.");
		Err(StopError::CleanupFailed)
	} else {
		finish_lifecycle(
			process,
			&owner,
			&host,
			&spec.prep_commands[..completed],
			&spec.post_commands,
			exit_report,
		)
		.await
	};
	if result.is_ok() {
		unregister(&spec.registry_name, &owner);
	}
	done.send_replace(Some(result));
	if let Some(ready) = pending_ready {
		let _ = ready.send(Err(launch_error.expect("failed launch")));
	}
}

fn exit_outcome(status: std::io::Result<std::process::ExitStatus>) -> ExitOutcome {
	match status {
		Ok(status) => ExitOutcome::Status(status),
		Err(e) => ExitOutcome::Unknown(e.to_string()),
	}
}

async fn finish_lifecycle(
	mut process: SandboxProcess,
	owner: &Running,
	host: &HostCommands,
	completed: &[PrepCommand],
	post: &[Vec<String>],
	exit_report: Option<tokio::sync::watch::Sender<Option<ExitOutcome>>>,
) -> Result<(), StopError> {
	let stopped = if let Some(init) = process.init.take() {
		tokio::task::spawn_blocking(move || stop_init(&init))
			.await
			.unwrap_or(false)
	} else {
		// No pidfd means the init was never released to start the application.
		true
	};
	if stopped {
		owner.init_pid.store(0, Ordering::Release);
	}
	let mut explicit_exit = None;
	let reaped = if let Some(mut child) = process.child.take() {
		// After the namespace is gone bwrap must exit. During partial setup it may still be alive.
		let status = match tokio::time::timeout(KILL_WAIT, child.wait()).await {
			Ok(Ok(status)) => Some(status),
			_ => {
				let _ = child.start_kill();
				match tokio::time::timeout(KILL_WAIT, child.wait()).await {
					Ok(Ok(status)) => Some(status),
					_ => None,
				}
			},
		};
		explicit_exit = status;
		status.is_some()
	} else {
		true
	};
	if !stopped || !reaped {
		tracing::error!("Cannot establish sandbox termination; skipping host cleanup.");
		// The resources are released on a blocking worker, but no host command is run.
		let _ = tokio::task::spawn_blocking(move || process.resources.release()).await;
		return Err(StopError::ApplicationNotStopped);
	}
	let resources = tokio::task::spawn_blocking(move || process.resources.release())
		.await
		.unwrap_or(Err(StopError::CleanupFailed));
	if let Err(error) = resources {
		tracing::error!(
			?error,
			"Sandbox resource release is unconfirmed; skipping host cleanup."
		);
		return Err(error);
	}
	let commands = host.run_cleanup(completed, post).await;
	// A natural exit was published immediately. On an explicit stop, keep the compositor and
	// audio alive during post commands by delaying the exit notification until cleanup finishes.
	if let (Some(report), Some(status)) = (exit_report, explicit_exit) {
		report.send_if_modified(|outcome| {
			if outcome.is_none() {
				*outcome = Some(ExitOutcome::Status(status));
				true
			} else {
				false
			}
		});
	}
	if commands.is_err() {
		Err(StopError::CleanupFailed)
	} else {
		Ok(())
	}
}

fn stop_init(init: &OwnedFd) -> bool {
	let mut stopped = wait_for_exit(init, Duration::ZERO);
	if !stopped {
		let _ = rustix::process::pidfd_send_signal(init, rustix::process::Signal::TERM);
		stopped = wait_for_exit(init, STOP_WAIT);
	}
	if !stopped {
		tracing::warn!("The sandbox did not stop in time; killing it.");
		let _ = rustix::process::pidfd_send_signal(init, rustix::process::Signal::KILL);
		stopped = wait_for_exit(init, KILL_WAIT);
	}
	stopped
}

async fn start_sandbox(
	spec: &LaunchSpec,
	bwrap: &Path,
	home: &Path,
	owner: &Running,
	stop: &StopRequest,
	process: &mut SandboxProcess,
) -> Result<(), LaunchError> {
	let exe = open_own_executable()?;
	let (info_read, info_write) = pipe()?;
	let (go_read, go_write) = pipe()?;
	let (ready_read, ready_write) = pipe()?;
	let (manager_read, manager_write) = pipe()?;
	write_all(&manager_write, CONTAINER_MANAGER.as_bytes())?;
	drop(manager_write);
	let session_select = match spec.steam_integration {
		true => {
			let (read, write) = pipe()?;
			write_all(&write, STEAMOS_SESSION_SELECT.as_bytes())?;
			Some(read)
		},
		false => None,
	};

	// The compositor's sockets live in the service runtime, not in a runtime
	// named by the application's configuration. Always isolate that directory.
	let runtime_dir = dirs::runtime_dir()
		.filter(|dir| dir.is_absolute() && dir.is_dir())
		.ok_or_else(|| LaunchError::Setup("No usable service runtime directory".into()))?;
	let user_manager = prepare_user_manager(spec, &runtime_dir).map(|(cgroup, manager)| {
		process.resources.cgroup = Some(cgroup);
		manager
	});
	let init_spec = InitSpec {
		command: spec.command.to_vec(),
		user_manager: user_manager.clone(),
	};
	let init_arg =
		serde_json::to_string(&init_spec).map_err(|e| tracing::error!("Failed to encode the init's spec: {e}"))?;

	let devices = sandbox_devices(&spec.sandbox, spec.host_gamepads);
	// The nodes directly in /dev, so the device task can remove them when they go away.
	let bound_nodes: Vec<String> = devices
		.iter()
		.filter_map(|entry| match entry {
			Entry::Bind(path) if path.parent() == Some(Path::new("/dev")) && !path.is_dir() => {
				path.to_str().map(str::to_string)
			},
			_ => None,
		})
		.collect();
	// The uinput proxy, at /dev/uinput in the sandbox.
	process.resources.uinput_proxy = {
		let (session_name, tag) = (spec.session_name.to_string(), super::device_tag(&spec.session_name));
		let seat_input = spec.seat_input.clone();
		tokio::task::spawn_blocking(move || UinputProxy::start(&session_name, &tag, seat_input))
			.await
			.map_err(|e| e.to_string())
			.and_then(|result| result)
			.map_err(|e| {
				tracing::warn!(
					"Applications in the sandbox cannot create input devices (such as Steam Input's controllers): the uinput proxy failed: {e}."
				)
			})
			.ok()
	};
	let plan = MountPlan {
		devices,
		uinput: process
			.resources
			.uinput_proxy
			.as_ref()
			.map(|proxy| proxy.node().to_path_buf()),
		run_entries: run_entries(),
		home: home.to_path_buf(),
		profile_home: spec.profile_home.clone(),
		working_directory: spec.working_directory.clone(),
		steam_helpers: spec.steam_integration,
		private_runtime: Some(private_runtime(&runtime_dir, spec)),
		x11_sockets: x11_sockets(),
		x11_locks: x11_locks(),
	};
	let mut args = bwrap_args(&plan);
	args.extend(["--".into(), INIT_PATH.into(), INIT_ARG.into(), init_arg.into()]);

	check_stop(stop)?;
	let mut command = tokio::process::Command::new(bwrap);
	command.args(&args).env_clear();
	// bwrap sets NO_NEW_PRIVS, so fusermount (setuid) cannot mount an AppImage. With this, the
	// AppImage runtime extracts the image instead. The application's environment can override it.
	command.env("APPIMAGE_EXTRACT_AND_RUN", "1");
	for entry in &spec.envs {
		if let Some((key, value)) = entry.split_once('=') {
			command.env(key, value);
		}
	}
	if spec.steam_integration {
		command.env("PATH", steam_path(&spec.envs));
	}
	// Always use the isolated runtime, even without a delegated cgroup. The
	// init can provide a standalone session bus in that same namespace.
	command.env("XDG_RUNTIME_DIR", &runtime_dir);
	command.env(
		"DBUS_SESSION_BUS_ADDRESS",
		crate::runtime::unix_address(&runtime_dir.join("bus")),
	);
	command.env_remove("DBUS_SESSION_BUS_PID");
	command.env_remove("DBUS_SESSION_BUS_WINDOWID");
	command.env_remove("MOONSHINE_MANAGEMENT_BUS");
	command.env_remove("PYROSHINE_MANAGEMENT_BUS");
	command
		.stdin(Stdio::null())
		.stdout(standard_io(&spec.stdout, &spec.name, Priority::Info)?)
		.stderr(standard_io(&spec.stderr, &spec.name, Priority::Error)?);

	// Give bwrap its fds at fixed numbers.
	let mut fds = vec![
		(info_write.as_raw_fd(), INFO_FD),
		(go_read.as_raw_fd(), GO_FD),
		(ready_write.as_raw_fd(), READY_FD),
		(exe.as_raw_fd(), EXE_FD),
		(manager_read.as_raw_fd(), MANAGER_FD),
	];
	if let Some(read) = &session_select {
		fds.push((read.as_raw_fd(), SESSION_SELECT_FD));
	}
	let cgroup_procs = process.resources.cgroup.as_ref().map(SandboxCgroup::procs_fd);
	// SAFETY: only async-signal-safe calls (write, dup2) between fork and exec.
	unsafe {
		command.pre_exec(move || {
			// Into the sandbox's cgroup, before the fds move: the fixed numbers could replace
			// this one. On a failure, the init sees that it is not in the cgroup, and starts the
			// application without the user manager.
			if let Some(fd) = cgroup_procs {
				libc::write(fd, c"0".as_ptr().cast(), 1);
			}
			// Pyroshine's service keeps its own files private (`UMask=0077`); applications
			// get the usual mask, as a user service would.
			libc::umask(APPLICATION_UMASK);
			dup_to_fixed(&fds)
		});
	}

	tracing::info!(
		command = ?spec.command,
		profile = ?spec.profile_home,
		user_manager = process.resources.cgroup.is_some(),
		"Launching application in a sandbox."
	);
	tracing::debug!(?args, "bwrap arguments");
	// Store bwrap immediately: partial setup is also stopped and reaped by the owner.
	process.child = Some(
		command
			.kill_on_drop(true)
			.spawn()
			.map_err(|e| LaunchError::Setup(format!("Failed to start bwrap: {e}")))?,
	);
	// The child has its copies now.
	drop((info_write, go_read, ready_write, exe, manager_read, session_select));

	// 2. The init's host PID.
	let init_pid = match tokio::time::timeout(SETUP_TIMEOUT, read_child_pid(info_read)).await {
		Ok(Ok(pid)) => pid,
		Ok(Err(())) | Err(_) => {
			return Err(LaunchError::Setup(
				"bwrap did not start the sandbox. Check that unprivileged user namespaces are allowed.".into(),
			));
		},
	};
	process.init = Some(
		rustix::process::pidfd_open(
			rustix::process::Pid::from_raw(init_pid)
				.ok_or_else(|| tracing::error!("bwrap reported PID {init_pid}."))?,
			rustix::process::PidfdFlags::empty(),
		)
		.map_err(|e| tracing::error!("Failed to open a pidfd for the sandbox: {e}"))?,
	);
	owner.init_pid.store(init_pid as u32, Ordering::Release);

	// 3. The init runs, so bwrap's setup is done.
	if !matches!(
		tokio::time::timeout(SETUP_TIMEOUT, read_ready(ready_read)).await,
		Ok(true)
	) {
		return Err(LaunchError::Setup("The sandbox's init did not start.".into()));
	}

	check_stop(stop)?;
	// 4. The device helper.
	let helper_socket = match start_device_helper(init_pid, &mut process.resources.helper).await {
		Ok(helper) => helper,
		Err(()) => {
			return Err(LaunchError::Setup(
				"The sandbox-devices helper failed; see the log.".into(),
			));
		},
	};

	check_stop(stop)?;
	// 5. Release the init.
	write_all(&go_write, b"1")?;
	drop(go_write);

	// 6. The device task.
	process.resources.devices = DeviceTask::start(
		super::device_tag(&spec.session_name),
		helper_socket,
		spec.host_gamepads,
		bound_nodes,
	)
	.ok();

	Ok(())
}

impl From<()> for LaunchError {
	fn from((): ()) -> Self {
		Self::Setup("The sandbox could not be set up; see the log.".into())
	}
}

/// Wait until the process of a pidfd exits. Returns whether it did within `timeout`.
fn wait_for_exit(pidfd: &OwnedFd, timeout: Duration) -> bool {
	let deadline = std::time::Instant::now() + timeout;
	loop {
		let remaining = deadline.saturating_duration_since(std::time::Instant::now());
		let mut fds = [libc::pollfd {
			fd: pidfd.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		}];
		// SAFETY: valid array.
		let result = unsafe { libc::poll(fds.as_mut_ptr(), 1, remaining.as_millis() as libc::c_int) };
		if result > 0 {
			return fds[0].revents & libc::POLLIN != 0;
		}
		if result == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
			return false;
		}
	}
}

/// What the sandbox mounts, from the host's state.
#[derive(Debug, Default)]
pub(super) struct MountPlan {
	/// The entries of `/dev` (see [`hostdev`](super::hostdev)), and the configured extra devices.
	pub devices: Vec<Entry>,
	/// The session's uinput proxy, bound at `/dev/uinput`.
	pub uinput: Option<PathBuf>,
	/// The entries of the host's `/run` (without `udev`), and the target of each symbolic link.
	pub run_entries: Vec<(PathBuf, Option<PathBuf>)>,
	pub home: PathBuf,
	pub profile_home: Option<PathBuf>,
	pub working_directory: Option<String>,
	/// Whether to add Pyroshine's `steamos-session-select` in [`STEAM_HELPERS`].
	pub steam_helpers: bool,
	/// A private `$XDG_RUNTIME_DIR`, independent of the sandbox's user manager.
	pub private_runtime: Option<PrivateRuntime>,
	/// The host's X11 sockets (the compositor's Xwayland among them), bound in the sandbox's own
	/// `/tmp/.X11-unix`.
	pub x11_sockets: Vec<PathBuf>,
	/// The host's X11 lock files (`/tmp/.X<n>-lock`), bound over themselves when the sandbox shares
	/// the host's `/tmp`.
	pub x11_locks: Vec<PathBuf>,
}

/// A tmpfs over `$XDG_RUNTIME_DIR`, with only the session's own sockets from the host's.
#[derive(Debug, Default)]
pub(super) struct PrivateRuntime {
	pub dir: PathBuf,
	/// The host's entries to keep: the compositor's Wayland socket and the PulseAudio folder.
	pub binds: Vec<PathBuf>,
}

/// The bwrap arguments, without the command.
pub(super) fn bwrap_args(plan: &MountPlan) -> Vec<OsString> {
	let mut args: Vec<OsString> = Vec::new();
	let mut push = |items: &[&dyn AsRef<std::ffi::OsStr>]| args.extend(items.iter().map(|i| i.as_ref().to_os_string()));

	push(&[
		&"--die-with-parent",
		&"--unshare-user",
		&"--unshare-pid",
		&"--as-pid-1",
		&"--info-fd",
		&INFO_FD.to_string(),
		// The host's files, writable as before: a game can still write to a library on another disk.
		&"--bind",
		&"/",
		&"/",
	]);

	// A profile has its own home folder, `/tmp` and `/dev/shm`, like another user. Without one, the
	// application shares them with the host as before (a host wineserver needs both).
	if let Some(profile) = &plan.profile_home {
		push(&[&"--bind", profile, &plan.home, &"--tmpfs", &"/tmp"]);
	}

	// A new /dev with the basic nodes, an empty /dev/input and the host's other devices. The pads
	// come later, through the device helper.
	push(&[&"--dev", &"/dev", &"--dir", &"/dev/input"]);
	if plan.profile_home.is_none() {
		push(&[&"--bind", &"/dev/shm", &"/dev/shm"]);
	}
	for device in &plan.devices {
		match device {
			Entry::Bind(path) => push(&[&"--dev-bind", path, path]),
			Entry::Symlink(path, target) => push(&[&"--symlink", target, path]),
		}
	}
	if let Some(proxy) = &plan.uinput {
		push(&[&"--dev-bind", proxy, &"/dev/uinput"]);
	}
	push(&[&"--proc", &"/proc"]);

	// /run without udev's database: SDL then lists only the devices it can see.
	push(&[&"--tmpfs", &"/run"]);
	for (entry, link) in &plan.run_entries {
		// With a private runtime the desktop's /run/user tree is not needed.
		// Keeping it would reintroduce the host bus through hard-coded paths.
		if plan.private_runtime.is_some() && entry == Path::new("/run/user") {
			continue;
		}
		match link {
			Some(target) => push(&[&"--symlink", target, entry]),
			None => push(&[&"--bind", entry, entry]),
		}
	}
	if let Some(runtime) = &plan.private_runtime {
		push(&[&"--dir", &"/run/user"]);
		push(&[&"--perms", &"0700", &"--tmpfs", &runtime.dir]);
		for path in &runtime.binds {
			push(&[&"--bind", path, path]);
		}
		// Some applications assume the conventional runtime path. In this
		// namespace only, point it at the private runtime, never the host's.
		let conventional = crate::runtime::logind_runtime_dir();
		if !runtime.dir.starts_with(&conventional) {
			push(&[&"--symlink", &runtime.dir, &conventional]);
		}
	}
	if plan.steam_helpers {
		push(&[
			&"--perms",
			&"0755",
			&"--ro-bind-data",
			&SESSION_SELECT_FD.to_string(),
			&format!("{STEAM_HELPERS}/steamos-session-select"),
		]);
	}
	// A /tmp/.X11-unix of the sandbox's own user, with the host's X11 sockets (the compositor's
	// Xwayland). The host's folder belongs to root, which the user namespace shows as `nobody`: an
	// Xwayland started in the sandbox (pyroshine-gamescope's) does not accept such a folder.
	push(&[&"--perms", &"1777", &"--tmpfs", &X11_SOCKETS]);
	for socket in &plan.x11_sockets {
		push(&[&"--bind", socket, socket]);
	}
	// An Xwayland in the sandbox cannot see the host's processes, so it takes each lock file of the
	// host's /tmp for a stale one and removes it, taking the display of a running X server. A mount
	// point cannot be removed: it skips them.
	if plan.profile_home.is_none() {
		for lock in &plan.x11_locks {
			push(&[&"--ro-bind", lock, lock]);
		}
	}
	push(&[
		&"--ro-bind-data",
		&MANAGER_FD.to_string(),
		&"/run/host/container-manager",
		&"--ro-bind-fd",
		&EXE_FD.to_string(),
		&INIT_PATH,
		&"--dev-bind",
		&"/dev",
		&HOSTDEV,
	]);

	if let Some(directory) = &plan.working_directory {
		push(&[&"--chdir", directory]);
	} else {
		push(&[&"--chdir", &plan.home]);
	}
	args
}

/// The last value of `key` in `KEY=value` entries. A later entry wins, as in `Command::env`.
fn env_value<'a>(envs: &'a [String], key: &str) -> Option<&'a str> {
	envs.iter()
		.rev()
		.find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
		.filter(|value| !value.is_empty())
}

/// A cgroup and the init's spec for the sandbox's own user manager, when systemd is installed and
/// Pyroshine's cgroup is delegated.
fn prepare_user_manager(spec: &LaunchSpec, runtime_dir: &Path) -> Option<(SandboxCgroup, UserManagerSpec)> {
	let Some(systemd) = user_manager::find_systemd() else {
		tracing::debug!("systemd is not installed; the sandbox gets no user manager of its own.");
		return None;
	};
	let cgroup = SandboxCgroup::create(&spec.session_name)
		.map_err(|e| user_manager::warn_unavailable(&e.message, e.denied))
		.ok()?;
	let manager = UserManagerSpec {
		systemd: systemd.to_string_lossy().into_owned(),
		runtime_dir: runtime_dir.to_string_lossy().into_owned(),
		cgroup: cgroup.cgroup().to_owned(),
	};
	Some((cgroup, manager))
}

/// The private runtime retains only the session's PulseAudio folder and the
/// compositor's Wayland socket. It never mounts a host session bus.
fn private_runtime(dir: &Path, spec: &LaunchSpec) -> PrivateRuntime {
	let mut binds = vec![dir.join(&spec.session_name)];
	if let Some(display) = env_value(&spec.envs, "WAYLAND_DISPLAY") {
		let socket = dir.join(display);
		binds.push(PathBuf::from(format!("{}.lock", socket.display())));
		binds.push(socket);
	}
	binds.retain(|path| path.starts_with(dir) && path.exists());
	binds.sort();
	PrivateRuntime {
		dir: dir.to_path_buf(),
		binds,
	}
}

/// The application's `PATH` with [`STEAM_HELPERS`] first. A later entry wins, as in `Command::env`.
fn steam_path(envs: &[String]) -> String {
	let path = env_value(envs, "PATH").unwrap_or("/usr/local/bin:/usr/bin:/bin");
	format!("{STEAM_HELPERS}:{path}")
}

/// The host's devices for the sandbox, and the configured extra devices that exist.
fn sandbox_devices(config: &SandboxConfig, host_gamepads: bool) -> Vec<Entry> {
	let mut devices = super::hostdev::initial_entries(host_gamepads);
	for extra in &config.devices {
		if extra.exists() && !devices.contains(&Entry::Bind(extra.clone())) {
			devices.push(Entry::Bind(extra.clone()));
		}
	}
	devices
}

/// The folder of the X11 sockets.
const X11_SOCKETS: &str = "/tmp/.X11-unix";

/// The host's X11 sockets, when the sandbox starts. The compositor's Xwayland is listening by then
/// (its display is part of the application's launch context).
fn x11_sockets() -> Vec<PathBuf> {
	let Ok(entries) = std::fs::read_dir(X11_SOCKETS) else {
		return Vec::new();
	};
	let mut sockets: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_socket()))
		.map(|entry| entry.path())
		.collect();
	sockets.sort();
	sockets
}

/// The host's X11 lock files.
fn x11_locks() -> Vec<PathBuf> {
	let Ok(entries) = std::fs::read_dir("/tmp") else {
		return Vec::new();
	};
	let mut locks: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|entry| {
			is_x11_lock(&entry.file_name().to_string_lossy()) && entry.file_type().is_ok_and(|kind| kind.is_file())
		})
		.map(|entry| entry.path())
		.collect();
	locks.sort();
	locks
}

/// `.X<display>-lock`.
fn is_x11_lock(name: &str) -> bool {
	name.strip_prefix(".X")
		.and_then(|rest| rest.strip_suffix("-lock"))
		.is_some_and(|display| !display.is_empty() && display.bytes().all(|b| b.is_ascii_digit()))
}

/// The entries of the host's `/run`, except udev's database and Pyroshine's own mount points.
fn run_entries() -> Vec<(PathBuf, Option<PathBuf>)> {
	let Ok(entries) = std::fs::read_dir("/run") else {
		return Vec::new();
	};
	let mut entries: Vec<(PathBuf, Option<PathBuf>)> = entries
		.filter_map(Result::ok)
		.filter(|e| {
			let name = e.file_name();
			name != "udev" && name != "host" && !name.to_string_lossy().starts_with(".moonshine")
		})
		.map(|e| {
			let path = e.path();
			let link = e
				.file_type()
				.is_ok_and(|t| t.is_symlink())
				.then(|| std::fs::read_link(&path).ok())
				.flatten();
			(path, link)
		})
		.collect();
	entries.sort();
	entries
}

/// journald's socket for output streams (what `systemd-cat` and systemd's own units use).
const JOURNAL_STREAM_SOCKET: &str = "/run/systemd/journal/stdout";

/// The syslog priority of the lines of an output stream in the journal.
#[derive(Clone, Copy)]
pub(super) enum Priority {
	Error = 3,
	Info = 6,
}

/// Map a systemd `StandardOutput`/`StandardError` value to a file for bwrap. The journal values
/// connect to journald's stream socket, with `identifier` as the lines' `SYSLOG_IDENTIFIER`.
pub(super) fn standard_io(value: &Option<String>, identifier: &str, priority: Priority) -> Result<Stdio, ()> {
	let Some(value) = value.as_deref() else {
		return Ok(Stdio::null());
	};
	let open = |path: &str, append: bool, truncate: bool| -> Result<Stdio, ()> {
		std::fs::OpenOptions::new()
			.create(true)
			.write(true)
			.append(append)
			.truncate(truncate)
			.open(path)
			.map(Stdio::from)
			.map_err(|e| tracing::error!("Cannot open the output file {path}: {e}"))
	};
	if let Some(path) = value.strip_prefix("file:") {
		return open(path, false, false);
	}
	if let Some(path) = value.strip_prefix("append:") {
		return open(path, true, false);
	}
	if let Some(path) = value.strip_prefix("truncate:") {
		return open(path, false, true);
	}
	if value == "null" {
		return Ok(Stdio::null());
	}
	// systemd sends "kmsg" and "syslog" to the journal too.
	if ["journal", "kmsg", "syslog"]
		.iter()
		.any(|prefix| value.starts_with(prefix))
	{
		match journal_stream(identifier, priority) {
			Ok(stream) => return Ok(Stdio::from(OwnedFd::from(stream))),
			Err(e) => {
				tracing::debug!("Cannot connect to the journal ({e}); the output goes to Pyroshine's own output.")
			},
		}
	} else if value != "inherit" {
		tracing::debug!("Output \"{value}\" in the sandbox goes to Pyroshine's own output.");
	}
	Ok(Stdio::inherit())
}

/// The exit status of bwrap (which is the init's, which is the application's), for the log.
fn describe_exit(status: std::process::ExitStatus) -> String {
	use std::os::unix::process::ExitStatusExt;
	match (status.code(), status.signal()) {
		(Some(code @ 125), _) => format!("exit code {code} (the sandbox's init failed)"),
		(Some(code @ 127), _) => format!("exit code {code} (the command could not be started)"),
		(Some(code), _) if code > 128 => format!("exit code {code} (signal {})", code - 128),
		(Some(code), _) => format!("exit code {code}"),
		(None, Some(signal)) => format!("signal {signal}"),
		(None, None) => format!("{status}"),
	}
}

/// Open an output stream to journald. The header is the one of journald's stdout protocol: the
/// identifier, the unit (empty: journald takes it from the cgroup), the priority, and four flags
/// (level prefix, forward to syslog, kmsg, console).
fn journal_stream(identifier: &str, priority: Priority) -> std::io::Result<std::os::unix::net::UnixStream> {
	use std::io::Write;
	let mut stream = std::os::unix::net::UnixStream::connect(JOURNAL_STREAM_SOCKET)?;
	stream.shutdown(std::net::Shutdown::Read)?;
	let identifier: String = identifier.chars().filter(|c| !c.is_control()).collect();
	write!(stream, "{identifier}\n\n{}\n0\n0\n0\n0\n", priority as u8)?;
	Ok(stream)
}

/// Open Pyroshine's own executable as an `O_PATH` fd, for `--ro-bind-fd`.
fn open_own_executable() -> Result<OwnedFd, ()> {
	let exe = std::env::current_exe().map_err(|e| tracing::error!("Cannot find Pyroshine's executable: {e}"))?;
	// After a rebuild, the running binary is deleted and a new one has its path.
	let exe = match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
		Some(path) => PathBuf::from(path),
		None => exe,
	};
	rustix::fs::open(
		&exe,
		rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
		rustix::fs::Mode::empty(),
	)
	.map_err(|e| tracing::error!("Cannot open Pyroshine's executable {}: {e}", exe.display()))
}

fn pipe() -> Result<(OwnedFd, OwnedFd), ()> {
	rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
		.map_err(|e| tracing::error!("Failed to create a pipe: {e}"))
}

fn write_all(fd: &OwnedFd, data: &[u8]) -> Result<(), ()> {
	let mut file = std::fs::File::from(
		fd.try_clone()
			.map_err(|e| tracing::error!("Failed to clone an fd: {e}"))?,
	);
	file.write_all(data)
		.map_err(|e| tracing::error!("Failed to write to bwrap: {e}"))
}

/// In the child, between fork and exec: put each fd at its fixed number. The sources are moved
/// above the targets first, so a source that already sits on a target number is not overwritten.
fn dup_to_fixed(fds: &[(RawFd, RawFd)]) -> std::io::Result<()> {
	let mut moved = Vec::with_capacity(fds.len());
	for &(source, target) in fds {
		// SAFETY: async-signal-safe syscall.
		let high = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 100) };
		if high < 0 {
			return Err(std::io::Error::last_os_error());
		}
		moved.push((high, target));
	}
	for (high, target) in moved {
		// SAFETY: async-signal-safe syscall. dup2 clears close-on-exec on the target.
		if unsafe { libc::dup2(high, target) } < 0 {
			return Err(std::io::Error::last_os_error());
		}
	}
	Ok(())
}

/// Wait for the init's byte on the ready pipe. False at end of file (the sandbox failed).
async fn read_ready(ready: OwnedFd) -> bool {
	tokio::task::spawn_blocking(move || {
		let mut byte = [0u8; 1];
		std::fs::File::from(ready).read(&mut byte).is_ok_and(|n| n == 1)
	})
	.await
	.unwrap_or(false)
}

/// Read `"child-pid": N` from bwrap's info fd.
async fn read_child_pid(info: OwnedFd) -> Result<i32, ()> {
	tokio::task::spawn_blocking(move || {
		let mut file = std::fs::File::from(info);
		let mut text = String::new();
		let mut buffer = [0u8; 256];
		loop {
			let n = file.read(&mut buffer).map_err(|_| ())?;
			if n == 0 {
				break;
			}
			text.push_str(&String::from_utf8_lossy(&buffer[..n]));
			if text.contains('}') {
				break;
			}
		}
		parse_child_pid(&text).ok_or(())
	})
	.await
	.map_err(|_| ())?
}

pub(super) fn parse_child_pid(info: &str) -> Option<i32> {
	let value: serde_json::Value = serde_json::from_str(info.trim()).ok()?;
	value.get("child-pid")?.as_i64().map(|pid| pid as i32)
}

/// Start the device helper for the sandbox whose init has `init_pid`, and wait for its `ready`.
async fn start_device_helper(init_pid: i32, helper: &mut Option<std::process::Child>) -> Result<OwnedFd, ()> {
	let (ours, theirs) = rustix::net::socketpair(
		rustix::net::AddressFamily::UNIX,
		rustix::net::SocketType::SEQPACKET,
		rustix::net::SocketFlags::CLOEXEC,
		None,
	)
	.map_err(|e| tracing::error!("Failed to create the device helper's socket: {e}"))?;

	let mut command = std::process::Command::new("/proc/self/exe");
	command.arg(DEVICES_ARG).arg(init_pid.to_string());
	let fds = [(theirs.as_raw_fd(), SOCKET_FD)];
	// SAFETY: only async-signal-safe calls (dup2) between fork and exec.
	unsafe {
		command.pre_exec(move || dup_to_fixed(&fds));
	}
	// Keep partial setup under the same owner, including a failed readiness handshake.
	*helper = Some(
		command
			.stdin(Stdio::null())
			.spawn()
			.map_err(|e| tracing::error!("Failed to start the sandbox-devices helper: {e}"))?,
	);
	drop(theirs);

	let ours = tokio::task::spawn_blocking(move || -> Result<OwnedFd, String> {
		let timeout =
			rustix::net::sockopt::set_socket_timeout(&ours, rustix::net::sockopt::Timeout::Recv, Some(SETUP_TIMEOUT));
		timeout.map_err(|e| e.to_string())?;
		let mut reply = [0u8; 512];
		let n = rustix::net::recv(&ours, &mut reply, rustix::net::RecvFlags::empty()).map_err(|e| e.to_string())?;
		let reply = String::from_utf8_lossy(&reply[..n.0]).into_owned();
		rustix::net::sockopt::set_socket_timeout(&ours, rustix::net::sockopt::Timeout::Recv, None)
			.map_err(|e| e.to_string())?;
		if reply == READY {
			Ok(ours)
		} else {
			Err(reply.trim_start_matches("error ").to_string())
		}
	})
	.await;

	match ours {
		Ok(Ok(socket)) => Ok(socket),
		failure => {
			tracing::error!(?failure, "The sandbox-devices helper failed");
			Err(())
		},
	}
}

const _: () = assert!(STOP_TIMEOUT.as_secs() < STOP_WAIT.as_secs());

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn helper_wait_is_bounded_and_only_success_after_reaping() {
		let mut helper = std::process::Command::new("sleep").arg("30").spawn().unwrap();
		assert!(!wait_for_helper_exit(&mut helper, std::time::Instant::now()));
		assert!(terminate_helper(&mut helper));
		assert!(helper.try_wait().unwrap().is_some());
	}

	fn hook(script: &str) -> Vec<String> {
		vec!["sh".into(), "-c".into(), script.into()]
	}

	fn hook_spec(dir: &Path) -> LaunchSpec {
		let name = format!("lifecycle-test-{}", uuid::Uuid::new_v4());
		LaunchSpec {
			sandbox: SandboxConfig::default(),
			registry_name: name.clone(),
			name: name.clone(),
			session_name: name,
			command: hook("exit 0"),
			envs: vec!["PATH=/usr/bin:/bin".into()],
			working_directory: Some(dir.to_string_lossy().into_owned()),
			pre_commands: Vec::new(),
			post_commands: Vec::new(),
			prep_commands: Vec::new(),
			stdout: None,
			stderr: None,
			host_gamepads: false,
			steam_integration: false,
			launch_timeout: Duration::ZERO,
			profile_home: None,
			seat_input: None,
		}
	}

	async fn wait_for_file(path: &Path) {
		tokio::time::timeout(Duration::from_secs(5), async {
			while !path.exists() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
	}

	// These tests deliberately fail or cancel before bwrap is called. They exercise the real
	// host-command owner and registry without requiring a GPU, namespaces or a device helper.
	#[tokio::test]
	async fn cancelled_launch_waiter_keeps_cleanup_owned_and_serializes_stops() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.pre_commands = vec![hook(": > pre; exec sleep 300")];
		// A FIFO makes cleanup observably in flight, without a timing-dependent sleep.
		let fifo = dir.path().join("release");
		assert!(
			std::process::Command::new("mkfifo")
				.arg(&fifo)
				.status()
				.unwrap()
				.success()
		);
		spec.post_commands = vec![hook(": > post; read -r line < release; echo done >> log")];
		let launch = tokio::spawn(SandboxedApplication::spawn_owned(
			spec,
			"/unused-bwrap".into(),
			dir.path().into(),
		));
		wait_for_file(&dir.path().join("pre")).await;
		launch.abort();
		assert!(matches!(launch.await, Err(error) if error.is_cancelled()));
		wait_for_file(&dir.path().join("post")).await;
		assert!(is_running(&name));
		let mut replacement = hook_spec(dir.path());
		replacement.registry_name = name.clone();
		assert!(
			SandboxedApplication::spawn_owned(replacement, "/unused-bwrap".into(), dir.path().into())
				.await
				.is_err()
		);
		let first = stop_named(&name);
		let second = stop_named(&name);
		tokio::pin!(first, second);
		std::future::poll_fn(|cx| {
			use std::future::Future;
			assert!(first.as_mut().poll(cx).is_pending());
			assert!(second.as_mut().poll(cx).is_pending());
			std::task::Poll::Ready(())
		})
		.await;
		// Dropping a third stop waiter must not cancel the shared cleanup.
		{
			let abandoned = stop_named(&name);
			tokio::pin!(abandoned);
			std::future::poll_fn(|cx| {
				use std::future::Future;
				assert!(abandoned.as_mut().poll(cx).is_pending());
				std::task::Poll::Ready(())
			})
			.await;
		}
		// Wait for the FIFO reader without an unbounded blocking open on a test failure.
		use std::os::unix::fs::OpenOptionsExt;
		tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				match std::fs::OpenOptions::new()
					.write(true)
					.custom_flags(libc::O_NONBLOCK)
					.open(&fifo)
				{
					Ok(mut writer) => {
						writer.write_all(b"go\n").unwrap();
						break;
					},
					Err(e) if e.raw_os_error() == Some(libc::ENXIO) => tokio::task::yield_now().await,
					Err(e) => panic!("FIFO open failed: {e}"),
				}
			}
		})
		.await
		.unwrap();
		assert_eq!(first.await, Ok(()));
		assert_eq!(second.await, Ok(()));
		assert!(!is_running(&name));
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "done\n");
	}

	#[tokio::test]
	async fn failed_do_rolls_back_before_launch_returns() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.pre_commands = vec![hook("echo pre >> log")];
		spec.prep_commands = vec![
			PrepCommand {
				do_command: hook("echo do1 >> log"),
				undo: hook("echo undo1 >> log"),
			},
			PrepCommand {
				do_command: hook("exit 3"),
				undo: hook("echo unexpected >> log"),
			},
		];
		spec.post_commands = vec![hook("echo post >> log")];
		assert!(matches!(
			SandboxedApplication::spawn_owned(spec, "/unused-bwrap".into(), dir.path().into()).await,
			Err(LaunchError::PrepCommand)
		));
		assert_eq!(
			std::fs::read_to_string(dir.path().join("log")).unwrap(),
			"pre\ndo1\nundo1\npost\n"
		);
		assert!(!is_running(&name));
		assert_eq!(stop_named(&name).await, Ok(()));
	}

	#[tokio::test]
	async fn failed_do_with_descendant_only_rolls_back_after_confirmed_termination() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.prep_commands = vec![
			PrepCommand {
				do_command: hook("echo do1 >> log"),
				undo: hook("echo undo1 >> log"),
			},
			PrepCommand {
				do_command: hook(
					"(touch ready; exec sleep 300) & echo $! > pid; \
					 while [ ! -f ready ]; do sleep 0.01; done; exit 7",
				),
				undo: hook("echo unexpected >> log"),
			},
		];
		spec.post_commands = vec![hook("echo post >> log")];
		let result = SandboxedApplication::spawn_owned(spec, "/unused-bwrap".into(), dir.path().into()).await;
		let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
		let path = format!("/proc/{}/stat", pid.trim());
		assert!(
			std::fs::read_to_string(path)
				.map(|stat| stat.rsplit(") ").next().is_some_and(|rest| rest.starts_with('Z')))
				.unwrap_or(true),
			"the failed Do left a running descendant"
		);
		let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
		match result {
			Err(LaunchError::PrepCommand) => {
				assert_eq!(log, "do1\nundo1\npost\n");
				assert!(!is_running(&name));
			},
			Err(LaunchError::PrepCommandUnterminated) => {
				// Some containers do not reap orphan zombies. Fail closed even then.
				assert_eq!(log, "do1\n");
				assert_eq!(stop_named(&name).await, Err(StopError::CleanupFailed));
				registry().as_mut().unwrap().remove(&name);
			},
			_ => panic!("the failed Do must abort the launch"),
		}
	}

	#[tokio::test]
	async fn launch_wait_timeout_then_cancelled_do_rolls_back_before_idle() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.prep_commands = vec![
			PrepCommand {
				do_command: hook("echo do1 >> log"),
				undo: hook("echo undo1 >> log"),
			},
			PrepCommand {
				do_command: hook(": > started; exec sleep 300"),
				undo: hook("echo unexpected >> log"),
			},
		];
		spec.post_commands = vec![hook("echo post >> log")];
		let mut launch = tokio::spawn(SandboxedApplication::spawn_owned(
			spec,
			"/unused-bwrap".into(),
			dir.path().into(),
		));
		wait_for_file(&dir.path().join("started")).await;
		// The HTTP timeout abandons its wait; the manager then cancels the launch
		// and awaits the same registered owner. Use a short test deadline here.
		assert!(
			tokio::time::timeout(Duration::from_millis(10), &mut launch)
				.await
				.is_err()
		);
		assert!(is_running(&name));
		launch.abort();
		assert!(matches!(launch.await, Err(error) if error.is_cancelled()));
		assert_eq!(stop_named(&name).await, Ok(()));
		assert_eq!(
			std::fs::read_to_string(dir.path().join("log")).unwrap(),
			"do1\nundo1\npost\n"
		);
		assert!(!is_running(&name));
	}

	#[tokio::test]
	async fn cancelled_do_keeps_only_completed_pairs_and_failed_undo_is_not_fatal() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.prep_commands = vec![
			PrepCommand {
				do_command: vec![],
				undo: hook("echo undo >> log; exit 4"),
			},
			PrepCommand {
				do_command: hook(": > started; exec sleep 300"),
				undo: hook("echo unexpected >> log"),
			},
		];
		spec.post_commands = vec![hook("echo post >> log")];
		let launch = tokio::spawn(SandboxedApplication::spawn_owned(
			spec,
			"/unused-bwrap".into(),
			dir.path().into(),
		));
		wait_for_file(&dir.path().join("started")).await;
		launch.abort();
		assert!(matches!(launch.await, Err(error) if error.is_cancelled()));
		assert_eq!(stop_named(&name).await, Ok(()));
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "undo\npost\n");
		assert!(!is_running(&name));
	}

	#[tokio::test]
	async fn failed_post_is_logged_and_later_post_still_runs() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = hook_spec(dir.path());
		let name = spec.registry_name.clone();
		spec.pre_commands = vec![hook("exit 3")];
		spec.post_commands = vec![hook("exit 4"), hook("echo done > log")];
		assert!(matches!(
			SandboxedApplication::spawn_owned(spec, "/unused-bwrap".into(), dir.path().into()).await,
			Err(LaunchError::PreCommand)
		));
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "done\n");
		// A non-zero post command does not keep the owner registered: the next launch may run.
		assert!(!is_running(&name));
		assert_eq!(stop_named(&name).await, Ok(()));
	}

	fn args(plan: &MountPlan) -> Vec<String> {
		bwrap_args(plan)
			.into_iter()
			.map(|a| a.to_string_lossy().into_owned())
			.collect()
	}

	fn has(args: &[String], seq: &[&str]) -> bool {
		args.windows(seq.len()).any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
	}

	#[test]
	fn without_a_profile_the_home_tmp_and_shm_are_shared() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			devices: vec![
				Entry::Bind("/dev/dri".into()),
				Entry::Symlink("/dev/log".into(), "/run/systemd/journal/dev-log".into()),
			],
			run_entries: vec![
				("/run/user".into(), None),
				("/run/lock".into(), Some("/var/lock".into())),
			],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--bind", "/", "/"]));
		assert!(!a.iter().any(|x| x == "/tmp"));
		assert!(has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--dev-bind", "/dev/dri", "/dev/dri"]));
		assert!(has(&a, &["--symlink", "/run/systemd/journal/dev-log", "/dev/log"]));
		assert!(has(&a, &["--bind", "/run/user", "/run/user"]));
		assert!(has(&a, &["--symlink", "/var/lock", "/run/lock"]));
		assert!(has(&a, &["--chdir", "/home/alice"]));
		assert!(has(&a, &["--dev-bind", "/dev", HOSTDEV]));
		assert!(has(&a, &["--ro-bind-fd", "5", INIT_PATH]));
		// /dev comes before the devices, /run before its entries.
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("--dev") < pos("/dev/dri"));
		assert!(pos("--tmpfs") < pos("/run/user"));
	}

	#[test]
	fn a_sandbox_gets_a_private_runtime_folder_without_the_host_bus() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			run_entries: vec![("/run/user".into(), None)],
			private_runtime: Some(PrivateRuntime {
				dir: "/run/user/1000".into(),
				binds: vec!["/run/user/1000/moonshine".into(), "/run/user/1000/wayland-1".into()],
			}),
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--perms", "0700", "--tmpfs", "/run/user/1000"]));
		assert!(has(
			&a,
			&["--bind", "/run/user/1000/moonshine", "/run/user/1000/moonshine"]
		));
		assert!(has(
			&a,
			&["--bind", "/run/user/1000/wayland-1", "/run/user/1000/wayland-1"]
		));
		assert!(!a.iter().any(|arg| arg.ends_with("/bus")));
		assert!(!has(&a, &["--bind", "/run/user", "/run/user"]));
		// Under the private /run/user, and the session's sockets over the tmpfs.
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/run/user") < pos("/run/user/1000"));
		assert!(pos("/run/user/1000") < pos("/run/user/1000/wayland-1"));
	}

	#[test]
	fn independent_runtime_hides_host_user_runtime_and_provides_conventional_alias() {
		let runtime = PathBuf::from("/run/pyroshine-test");
		let conventional = crate::runtime::logind_runtime_dir();
		let plan = MountPlan {
			home: "/home/alice".into(),
			run_entries: vec![("/run/user".into(), None)],
			private_runtime: Some(PrivateRuntime {
				dir: runtime.clone(),
				binds: vec![runtime.join("wayland-1")],
			}),
			..Default::default()
		};
		let a = args(&plan);
		assert!(!has(&a, &["--bind", "/run/user", "/run/user"]));
		assert!(has(&a, &["--perms", "0700", "--tmpfs", "/run/pyroshine-test"]));
		assert!(has(
			&a,
			&["--symlink", "/run/pyroshine-test", conventional.to_str().unwrap()]
		));
	}

	#[test]
	fn env_value_takes_the_last_entry() {
		let envs = ["A=1".to_string(), "AB=2".into(), "A=3".into(), "B=".into()];
		assert_eq!(env_value(&envs, "A"), Some("3"));
		assert_eq!(env_value(&envs, "AB"), Some("2"));
		assert_eq!(env_value(&envs, "B"), None);
		assert_eq!(env_value(&envs, "C"), None);
	}

	#[test]
	fn steam_integration_adds_steamos_session_select() {
		let plain = args(&MountPlan::default());
		assert!(!plain.iter().any(|x| x.starts_with(STEAM_HELPERS)));

		let a = args(&MountPlan {
			steam_helpers: true,
			..Default::default()
		});
		let target = format!("{STEAM_HELPERS}/steamos-session-select");
		assert!(has(&a, &["--perms", "0755", "--ro-bind-data", "8", &target]));
		// After the tmpfs on /run, which would hide it.
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("--tmpfs") < pos(&target));
		assert!(STEAMOS_SESSION_SELECT.starts_with("#!/bin/sh"));
	}

	#[test]
	fn steam_path_puts_the_helpers_first() {
		let envs = [
			"PATH=/usr/bin".to_string(),
			"HOME=/h".into(),
			"PATH=/opt/bin:/usr/bin".into(),
		];
		assert_eq!(steam_path(&envs), format!("{STEAM_HELPERS}:/opt/bin:/usr/bin"));
		assert_eq!(
			steam_path(&["PATH=".to_string()]),
			format!("{STEAM_HELPERS}:/usr/local/bin:/usr/bin:/bin")
		);
	}

	#[test]
	fn the_host_x11_lock_files_cannot_be_removed_without_a_profile() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			x11_sockets: vec!["/tmp/.X11-unix/X1".into()],
			x11_locks: vec!["/tmp/.X1-lock".into()],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--perms", "1777", "--tmpfs", "/tmp/.X11-unix"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix/X1", "/tmp/.X11-unix/X1"]));
		assert!(has(&a, &["--ro-bind", "/tmp/.X1-lock", "/tmp/.X1-lock"]));
	}

	#[test]
	fn only_display_lock_files_are_protected() {
		assert!(is_x11_lock(".X0-lock"));
		assert!(is_x11_lock(".X12-lock"));
		assert!(!is_x11_lock(".X-lock"));
		assert!(!is_x11_lock(".Xa-lock"));
		assert!(!is_x11_lock(".X11-unix"));
		assert!(!is_x11_lock("X1-lock"));
	}

	#[test]
	fn a_profile_gets_its_own_home_and_tmp() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			profile_home: Some("/home/alice/.local/share/moonshine/profiles/bob".into()),
			working_directory: Some("/home/alice/Games".into()),
			x11_sockets: vec!["/tmp/.X11-unix/X1".into()],
			x11_locks: vec!["/tmp/.X1-lock".into()],
			..Default::default()
		};
		let a = args(&plan);
		// The private /tmp has no lock files of the host.
		assert!(!a.iter().any(|x| x == "/tmp/.X1-lock"));
		assert!(has(
			&a,
			&[
				"--bind",
				"/home/alice/.local/share/moonshine/profiles/bob",
				"/home/alice"
			]
		));
		assert!(has(&a, &["--tmpfs", "/tmp"]));
		// The sandbox's own X11 folder over the private /tmp, and the host's sockets in it.
		assert!(has(&a, &["--perms", "1777", "--tmpfs", "/tmp/.X11-unix"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix/X1", "/tmp/.X11-unix/X1"]));
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/tmp") < pos("/tmp/.X11-unix"));
		assert!(pos("/tmp/.X11-unix") < pos("/tmp/.X11-unix/X1"));
		assert!(!has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--chdir", "/home/alice/Games"]));
	}

	#[test]
	fn child_pid_is_read_from_the_info() {
		assert_eq!(parse_child_pid("{\n    \"child-pid\": 4242\n}\n"), Some(4242));
		assert_eq!(parse_child_pid("{}"), None);
		assert_eq!(parse_child_pid("garbage"), None);
	}

	#[test]
	fn standard_io_values() {
		assert!(standard_io(&None, "test", Priority::Info).is_ok());
		assert!(standard_io(&Some("journal".into()), "test", Priority::Info).is_ok());
		let tempdir = tempfile::tempdir().unwrap();
		let file = tempdir.path().join("out.log");
		assert!(standard_io(&Some(format!("append:{}", file.display())), "test", Priority::Error).is_ok());
		assert!(file.exists());
	}
}
