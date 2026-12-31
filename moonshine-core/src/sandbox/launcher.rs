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
//! [`stop_named`]: SIGTERM to the init, which stops every process in the sandbox and sends SIGKILL
//! after the stop timeout; Pyroshine sends SIGKILL to the init [`STOP_MARGIN`] later. Then the device helper, the uinput proxy and the cgroup go, and host cleanup
//! commands (Undo, then legacy post) run and are awaited. Dropping a [`SandboxedApplication`] only releases the handle.

use crate::sandbox::launcher::process_io::pipe_with;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::device_helper::{KEEP_X11_LOCKS, READY, SOCKET_FD};
use super::devices::DeviceTask;
use super::host_commands::{CLEANUP_TIMEOUT, CommandError, HostCommands, StopRequest, stop_requested};
use super::hostdev::Entry;
use super::init::{GO_FD, InitSpec, READY_FD};
use super::layers::{LayerError, LayerMount, LayerReport, Layers};
use super::uinput_proxy::UinputProxy;
use super::user_manager::{self, SandboxCgroup, UserManagerSpec};
use super::view::{self, OwnFolder, View};
use super::{DEVICES_ARG, INIT_ARG, SandboxConfig};
use crate::session::application::PrepCommand;
use crate::untrusted::Folder;

mod mounts;
mod process_io;
mod registry;
mod users;

use self::mounts::{
	CONTROL_GROUPS, INIT_PATH, STEAMOS_SESSION_SELECT, Sight, private_runtime, sandbox_devices, steam_path, x11_sockets,
};
pub(in crate::sandbox) use self::mounts::{MountPlan, bwrap_args, x11_locks};
pub(in crate::sandbox) use self::process_io::{Priority, standard_io};
use self::process_io::{describe_exit, dup_to_fixed, open_own_executable, pipe, read_child_pid, read_ready, write_all};
use self::registry::{Resources, Running, registry, unregister};
pub(crate) use self::registry::{init_pid, is_running, pausable, pause, resume, stop_named};

/// How much longer than the init's own budget (the stop timeout) Pyroshine waits for the sandbox
/// to stop, before it sends SIGKILL to the init.
const STOP_MARGIN: Duration = Duration::from_secs(3);

/// How long the sandbox gets to go after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Budget for stopping even during setup: the longest stop timeout and its margin, the kill and
/// reap waits, the host cleanup budget and slack.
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
const USERS_FD: RawFd = 9;

/// What to start in the sandbox.
pub(crate) struct LaunchSpec {
	pub sandbox: SandboxConfig,
	/// Registers the sandbox for [`stop_named`]; one sandbox per name runs at a time.
	pub registry_name: String,
	/// The application's name, for its lines in the journal.
	pub name: String,
	/// Names the sandbox's cgroup.
	pub session_name: String,
	/// The session's own folder in the runtime folder, which the application sees and may write to.
	pub runtime_folder: Option<PathBuf>,
	/// Tags the session's pads (see [`super::device_tag`]) and names its uinput proxy.
	pub device_name: String,
	pub command: Vec<String>,
	/// `KEY=value` entries; the whole environment of the application.
	pub envs: Vec<String>,
	/// The display of the session's X server. The application sees no other.
	pub x11_display: Option<u32>,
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
	/// Whether the application's profile is kept from the services of the PC. One of a version before
	/// 0.27 is not, and neither is the host; needs a `profile_home`.
	pub kept_apart: bool,
	/// How much of the computer's files the application sees.
	pub view: View,
	/// Paths that the short view does not show, wherever another folder has them. What the application
	/// has of its own in them is on top.
	pub covered: Vec<PathBuf>,
	/// Folders of the application's own, shown at other paths. The layers are mounted after them.
	pub folders: Vec<OwnFolder>,
	/// Shared folders with a folder of the application's own on top.
	pub layers: Vec<LayerMount>,
	/// The folders that hold what the application has of its own in `folders` and `layers`. It may
	/// have written anything below them, so no link is followed there.
	pub own_roots: Vec<PathBuf>,
	/// Paths where the application sees an empty folder, whatever `folders` and `layers` show there.
	pub emptied: Vec<PathBuf>,
	/// Game Mode: the compositor's input channel for the uinput proxy's keyboard and pointer
	/// relay. `None` keeps devices on the kernel path alone (Desktop Mode, sandbox tests).
	pub seat_input: Option<super::uinput_seat::InputSender>,
}

/// Why a launch failed. The log has the details.
#[derive(Debug)]
pub(crate) enum LaunchError {
	/// bubblewrap is missing, or the sandbox could not be set up.
	Setup(String),
	/// The application's layers could not be mounted.
	Layers(LayerError),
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

/// Partial setup and running state are owned by the same task. Even a failed setup retains
/// bwrap and its pidfd until termination has been checked.
#[derive(Default)]
struct SandboxProcess {
	child: Option<tokio::process::Child>,
	init: Option<OwnedFd>,
	resources: Resources,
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
		let bwrap = which::which("bwrap")
			.map_err(|_| "Applications need bubblewrap (bwrap), which is not installed.".to_string())?;
		let home = dirs::home_dir().ok_or_else(|| "Cannot find the home folder.".to_string())?;
		if let Some(profile) = &spec.profile_home {
			std::fs::create_dir_all(profile)
				.map_err(|e| format!("Cannot create the profile folder {}: {e}", profile.display()))?;
		}
		Self::spawn_owned(spec, bwrap, home).await
	}

	async fn spawn_owned(spec: LaunchSpec, bwrap: PathBuf, home: PathBuf) -> Result<Self, LaunchError> {
		let (stop, stop_rx) = tokio::sync::watch::channel(false);
		let (done_tx, done) = tokio::sync::watch::channel(None);
		let owner = Arc::new(Running {
			init_pid: AtomicU32::new(0),
			freezer: Default::default(),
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
			spec.sandbox.stop_timeout() + STOP_MARGIN,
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
	owner: &Arc<Running>,
	host: &HostCommands,
	completed: &[PrepCommand],
	post: &[Vec<String>],
	exit_report: Option<tokio::sync::watch::Sender<Option<ExitOutcome>>>,
	stop_wait: Duration,
) -> Result<(), StopError> {
	let stopped = if let Some(init) = process.init.take() {
		let owner = owner.clone();
		tokio::task::spawn_blocking(move || {
			owner.freezer.retire();
			stop_init(&init, stop_wait)
		})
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

/// SIGTERM to the init, and SIGKILL when it still runs after `stop_wait`.
fn stop_init(init: &OwnedFd, stop_wait: Duration) -> bool {
	let mut stopped = wait_for_exit(init, Duration::ZERO);
	if !stopped {
		let _ = rustix::process::pidfd_send_signal(init, rustix::process::Signal::TERM);
		stopped = wait_for_exit(init, stop_wait);
	}
	if !stopped {
		tracing::warn!("The sandbox did not stop in time; killing it.");
		let _ = rustix::process::pidfd_send_signal(init, rustix::process::Signal::KILL);
		stopped = wait_for_exit(init, KILL_WAIT);
	}
	stopped
}

/// The descriptors bwrap and the init get, at fixed numbers.
struct ChildPipes {
	/// bwrap reports the init's PID here.
	info: OwnedFd,
	/// The init starts the application once this has a byte.
	go: OwnedFd,
	/// The init reports that bwrap's setup is done.
	ready: OwnedFd,
	executable: OwnedFd,
	/// The content of `/run/host/container-manager`.
	manager: OwnedFd,
	session_select: Option<OwnedFd>,
	/// See [`users::with_own_user`].
	users: Option<OwnedFd>,
}

/// Pyroshine's ends of the pipes.
struct ParentPipes {
	info: OwnedFd,
	go: OwnedFd,
	ready: OwnedFd,
}

impl ChildPipes {
	fn open(steam_integration: bool, users: Option<&[u8]>) -> Result<(Self, ParentPipes), LaunchError> {
		let executable = open_own_executable()?;
		let (info_read, info) = pipe()?;
		let (go, go_write) = pipe()?;
		let (ready_read, ready) = pipe()?;
		let child = Self {
			info,
			go,
			ready,
			executable,
			manager: pipe_with(CONTAINER_MANAGER.as_bytes())?,
			session_select: steam_integration
				.then(|| pipe_with(STEAMOS_SESSION_SELECT.as_bytes()))
				.transpose()?,
			users: users.map(users::file_with).transpose()?,
		};
		let parent = ParentPipes {
			info: info_read,
			go: go_write,
			ready: ready_read,
		};
		Ok((child, parent))
	}

	fn numbers(&self) -> [Option<(RawFd, RawFd)>; 7] {
		[
			Some((self.info.as_raw_fd(), INFO_FD)),
			Some((self.go.as_raw_fd(), GO_FD)),
			Some((self.ready.as_raw_fd(), READY_FD)),
			Some((self.executable.as_raw_fd(), EXE_FD)),
			Some((self.manager.as_raw_fd(), MANAGER_FD)),
			self.session_select
				.as_ref()
				.map(|read| (read.as_raw_fd(), SESSION_SELECT_FD)),
			self.users.as_ref().map(|file| (file.as_raw_fd(), USERS_FD)),
		]
	}
}

/// Make the folder `own`, unless it is there. An error when it, or a folder between it and the one of
/// `roots` that holds it, is a link: the application could have put it there, and bwrap would show
/// what it leads to.
fn make_own_folder(own: &Path, roots: &[PathBuf]) -> std::io::Result<()> {
	// The outermost one: another root may be in it, below a link.
	let root = roots
		.iter()
		.filter(|root| own.starts_with(root))
		.min_by_key(|root| root.components().count());
	let (Some(root), Some(inside)) = (root, root.and_then(|root| own.strip_prefix(root).ok())) else {
		return Err(std::io::Error::other("it is in none of the folders for such files"));
	};
	std::fs::create_dir_all(root)?;
	Folder::open(root)?.make(inside).map(|_| ())
}

async fn start_sandbox(
	spec: &LaunchSpec,
	bwrap: &Path,
	home: &Path,
	owner: &Running,
	stop: &StopRequest,
	process: &mut SandboxProcess,
) -> Result<(), LaunchError> {
	if matches!(spec.view, View::Short { .. }) && spec.profile_home.is_none() {
		return Err(LaunchError::Setup(
			"The short view needs a home folder of its own.".into(),
		));
	}
	for folder in &spec.folders {
		make_own_folder(&folder.own, &spec.own_roots)
			.map_err(|e| format!("Cannot create the folder {}: {e}", folder.own.display()))?;
	}
	for path in spec.layers.iter().flat_map(|layer| [&layer.own, &layer.work]) {
		make_own_folder(path, &spec.own_roots).map_err(|error| {
			LaunchError::Layers(LayerError::Create {
				path: path.clone(),
				error,
			})
		})?;
	}
	let (layers, layer_report) = match spec.layers.as_slice() {
		[] => (None, None),
		layers => {
			let (layers, report) = Layers::prepare(layers).map_err(LaunchError::Layers)?;
			(Some(layers), Some(report))
		},
	};
	// What only a profile that is kept apart is kept from, or has of its own.
	let kept_apart = spec.kept_apart || matches!(spec.view, View::Short { .. });
	let users = kept_apart.then(users::with_own_user).flatten();
	let (child_pipes, pipes) = ChildPipes::open(spec.steam_integration, users.as_deref())?;
	// The compositor's sockets live in the service runtime, not in a runtime
	// named by the application's configuration. Always isolate that directory.
	let runtime_dir = dirs::runtime_dir()
		.filter(|dir| dir.is_absolute() && dir.is_dir())
		.ok_or_else(|| LaunchError::Setup("No usable service runtime directory".into()))?;
	let user_manager = prepare_user_manager(spec, &runtime_dir).map(|(cgroup, manager)| {
		owner.freezer.attach(cgroup.path().into());
		process.resources.cgroup = Some(cgroup);
		manager
	});
	let init_arg = serde_json::to_string(&InitSpec {
		command: spec.command.clone(),
		stop_timeout: spec.sandbox.stop_timeout(),
		user_manager,
		// In place of the PC's, which `view::keep_run_entries` keeps from it.
		empty_system_bus: kept_apart,
	})
	.map_err(|e| format!("Cannot encode the init's spec: {e}"))?;
	process.resources.uinput_proxy = start_uinput_proxy(spec).await;

	let mut devices = sandbox_devices(&spec.sandbox, spec.host_gamepads);
	// Without CUSE, the sandbox gets the real /dev/uinput, and the device task adds the virtual
	// controllers that appear from now on. With CUSE, a proxy that fails can be repaired, so the
	// sandbox stays isolated.
	let mut others_virtual = None;
	if process.resources.uinput_proxy.is_none() {
		if gets_real_uinput() {
			tracing::warn!(
				"Applications in the sandbox get the real /dev/uinput: other sessions and the desktop can also get the input devices that they create (such as Steam Input's controllers)."
			);
			others_virtual = Some(super::hostdev::virtual_gamepads());
			devices.push(Entry::Bind(HOST_UINPUT.into()));
		} else {
			tracing::warn!(
				"Applications in the sandbox cannot create input devices (such as Steam Input's controllers). This needs access to /dev/cuse, or to /dev/uinput when there is no /dev/cuse."
			);
		}
	}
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
	let sight = Sight::new(spec, home);
	let extra = sight
		.short
		.as_ref()
		.map(|short| short.extra.clone())
		.unwrap_or_default();
	let (x11_socket, x11_covered) = x11_sockets(spec.x11_display);
	let mut args = bwrap_args(&MountPlan {
		short: sight.short,
		covers: sight.covers,
		folders: sight.folders,
		emptied: spec.emptied.clone(),
		devices,
		uinput: process
			.resources
			.uinput_proxy
			.as_ref()
			.map(|proxy| proxy.node().to_path_buf()),
		control_groups: (spec.kept_apart && Path::new(CONTROL_GROUPS).is_dir()).then(|| {
			process
				.resources
				.cgroup
				.as_ref()
				.map(|cgroup| cgroup.path().to_path_buf())
		}),
		run_entries: sight.run_entries,
		own_locks: kept_apart,
		own_users: users.is_some(),
		home: home.to_path_buf(),
		profile_home: spec.profile_home.clone(),
		working_directory: sight.working_directory,
		steam_helpers: spec.steam_integration,
		private_runtime: Some(private_runtime(&runtime_dir, spec)),
		x11_socket,
		x11_covered,
		hidden: sight.hidden,
	});
	args.extend(["--".into(), INIT_PATH.into(), INIT_ARG.into(), init_arg.into()]);

	check_stop(stop)?;
	let mut command = bwrap_command(spec, bwrap, &args, &runtime_dir)?;
	let fds = child_pipes.numbers();
	let cgroup_procs = process.resources.cgroup.as_ref().map(SandboxCgroup::procs_fd);
	// SAFETY: only async-signal-safe calls (write, umask, dup2 and those of `Layers::enter`)
	// between fork and exec.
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
			// Before the fds move, too. bwrap then runs in the namespace with the layers.
			if let Some(layers) = &layers {
				layers.enter()?;
			}
			dup_to_fixed(&fds)
		});
	}
	tracing::info!(
		command = ?spec.command,
		profile = ?spec.profile_home,
		view = ?spec.view,
		layers = spec.layers.len(),
		user_manager = process.resources.cgroup.is_some(),
		"Launching application in a sandbox."
	);
	tracing::debug!(?args, "bwrap arguments");
	// Store bwrap immediately: partial setup is also stopped and reaped by the owner.
	command.kill_on_drop(true);
	// `--die-with-parent` means the thread that starts bwrap, and this one may end while the
	// application runs. The command, whose `pre_exec` holds this side's copy of the layers, is
	// dropped there.
	let started = crate::parent_thread::spawn(command);
	process.child = Some(started.map_err(|e| {
		layer_report.and_then(LayerReport::failure).map_or_else(
			|| LaunchError::Setup(format!("Failed to start bwrap: {e}")),
			LaunchError::Layers,
		)
	})?);
	// The child has its copies now.
	drop(child_pipes);

	let init_pid = match tokio::time::timeout(SETUP_TIMEOUT, read_child_pid(pipes.info)).await {
		Ok(Some(pid)) => pid,
		_ => {
			return Err(LaunchError::Setup(
				"bwrap did not start the sandbox. Check that unprivileged user namespaces are allowed.".into(),
			));
		},
	};
	let pid = rustix::process::Pid::from_raw(init_pid).ok_or_else(|| format!("bwrap reported PID {init_pid}."))?;
	process.init = Some(
		rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
			.map_err(|e| format!("Cannot watch the sandbox's init: {e}"))?,
	);
	owner.init_pid.store(init_pid as u32, Ordering::Release);

	// The init runs, so bwrap's setup is done.
	if !matches!(
		tokio::time::timeout(SETUP_TIMEOUT, read_ready(pipes.ready)).await,
		Ok(true)
	) {
		return Err(LaunchError::Setup("The sandbox's init did not start.".into()));
	}
	// bwrap goes on without a folder that went away since it was listed.
	view::existing(&extra);
	check_stop(stop)?;
	let helper_socket = start_device_helper(init_pid, spec.profile_home.is_none(), &mut process.resources.helper)
		.await
		.map_err(|e| format!("The sandbox-devices helper failed: {e}"))?;
	check_stop(stop)?;
	// Release the init.
	write_all(pipes.go, b"1")?;

	process.resources.devices = DeviceTask::start(
		super::device_tag(&spec.device_name),
		helper_socket,
		spec.host_gamepads,
		others_virtual,
		bound_nodes,
	)
	.inspect_err(|error| tracing::error!(%error, "Controllers connected later will not reach the sandbox"))
	.ok();
	Ok(())
}

/// The real uinput device.
const HOST_UINPUT: &str = "/dev/uinput";

/// Whether sandboxes get the real `/dev/uinput`: the kernel has no CUSE for the proxy.
pub(crate) fn gets_real_uinput() -> bool {
	!Path::new("/dev/cuse").exists() && super::devices::is_ready(HOST_UINPUT)
}

/// The uinput proxy, at `/dev/uinput` in the sandbox. Applications work without it.
async fn start_uinput_proxy(spec: &LaunchSpec) -> Option<UinputProxy> {
	let (device_name, tag) = (spec.device_name.clone(), super::device_tag(&spec.device_name));
	let seat_input = spec.seat_input.clone();
	tokio::task::spawn_blocking(move || UinputProxy::start(&device_name, &tag, seat_input))
		.await
		.map_err(|e| e.to_string())
		.and_then(|result| result)
		.inspect_err(|e| tracing::warn!("The uinput proxy failed: {e}."))
		.ok()
}

/// bwrap with the application's environment and output, without its descriptors.
fn bwrap_command(
	spec: &LaunchSpec,
	bwrap: &Path,
	args: &[OsString],
	runtime_dir: &Path,
) -> Result<tokio::process::Command, LaunchError> {
	let mut command = tokio::process::Command::new(bwrap);
	command.args(args).env_clear();
	// bwrap sets NO_NEW_PRIVS, so fusermount (setuid) cannot mount an AppImage. With this, the
	// AppImage runtime extracts the image instead. The application's environment can override it.
	command.env("APPIMAGE_EXTRACT_AND_RUN", "1");
	command.envs(spec.envs.iter().filter_map(|entry| entry.split_once('=')));
	if spec.steam_integration {
		command.env("PATH", steam_path(&spec.envs));
	}
	// Always use the isolated runtime, even without a delegated cgroup. The
	// init can provide a standalone session bus in that same namespace.
	command.env("XDG_RUNTIME_DIR", runtime_dir);
	command.env(
		"DBUS_SESSION_BUS_ADDRESS",
		crate::runtime::unix_address(&runtime_dir.join("bus")),
	);
	if spec.kept_apart {
		// It does not get the PC's system bus (see `view::keep_run_entries`). Its init gives it
		// an empty one of its own (`user_manager::empty_system_bus`).
		command.env_remove("DBUS_SYSTEM_BUS_ADDRESS");
	}
	for variable in [
		"DBUS_SESSION_BUS_PID",
		"DBUS_SESSION_BUS_WINDOWID",
		"MOONSHINE_MANAGEMENT_BUS",
		// Its other name before 0.27, which a browser opened by an earlier tray still has.
		"PYROSHINE_MANAGEMENT_BUS",
	] {
		command.env_remove(variable);
	}
	command
		.stdin(Stdio::null())
		.stdout(standard_io(&spec.stdout, &spec.name, Priority::Info)?)
		.stderr(standard_io(&spec.stderr, &spec.name, Priority::Error)?);
	Ok(command)
}

impl From<String> for LaunchError {
	fn from(reason: String) -> Self {
		Self::Setup(reason)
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

/// Start the device helper for the sandbox whose init has `init_pid`, and wait for its `ready`.
/// `hosts_tmp`: whether the sandbox has the host's `/tmp`.
async fn start_device_helper(
	init_pid: i32,
	hosts_tmp: bool,
	helper: &mut Option<std::process::Child>,
) -> Result<OwnedFd, String> {
	let (ours, theirs) = rustix::net::socketpair(
		rustix::net::AddressFamily::UNIX,
		rustix::net::SocketType::SEQPACKET,
		rustix::net::SocketFlags::CLOEXEC,
		None,
	)
	.map_err(|e| format!("cannot create its socket: {e}"))?;

	let mut command = std::process::Command::new("/proc/self/exe");
	command.arg(DEVICES_ARG).arg(init_pid.to_string());
	if hosts_tmp {
		command.arg(KEEP_X11_LOCKS);
	}
	let fds = [Some((theirs.as_raw_fd(), SOCKET_FD))];
	// SAFETY: only async-signal-safe calls (dup2) between fork and exec.
	unsafe {
		command.pre_exec(move || dup_to_fixed(&fds));
	}
	// Keep partial setup under the same owner, including a failed readiness handshake.
	*helper = Some(
		command
			.stdin(Stdio::null())
			.spawn()
			.map_err(|e| format!("cannot start it: {e}"))?,
	);
	drop(theirs);

	tokio::task::spawn_blocking(move || -> Result<OwnedFd, String> {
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
	.await
	.map_err(|e| e.to_string())?
}

// The longest configurable stop, the init's SIGKILL wait and bwrap's reap with its kill, and the
// host cleanup budget fit in the stop deadline.
const _: () = assert!(
	super::MAX_STOP_TIMEOUT_SECS + STOP_MARGIN.as_secs() + 3 * KILL_WAIT.as_secs() + CLEANUP_TIMEOUT.as_secs()
		< STOP_DEADLINE.as_secs()
);

#[cfg(test)]
mod view_tests;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::sandbox::device_helper::HOSTDEV;
	use crate::sandbox::launcher::mounts::PrivateRuntime;
	use crate::sandbox::launcher::mounts::STEAM_HELPERS;
	use crate::sandbox::launcher::mounts::env_value;
	use crate::sandbox::launcher::mounts::hidden_paths;
	use crate::sandbox::launcher::mounts::is_x11_lock;
	use crate::sandbox::launcher::mounts::start_directory;
	use crate::sandbox::launcher::process_io::parse_child_pid;
	use crate::sandbox::launcher::registry::terminate_helper;
	use crate::sandbox::launcher::registry::wait_for_helper_exit;
	use std::io::Write;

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

	pub(super) fn hook_spec(dir: &Path) -> LaunchSpec {
		let name = format!("lifecycle-test-{}", uuid::Uuid::new_v4());
		LaunchSpec {
			sandbox: SandboxConfig::default(),
			registry_name: name.clone(),
			name: name.clone(),
			device_name: name.clone(),
			session_name: name,
			runtime_folder: None,
			command: hook("exit 0"),
			envs: vec!["PATH=/usr/bin:/bin".into()],
			x11_display: None,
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
			kept_apart: false,
			view: View::Whole,
			covered: Vec::new(),
			folders: Vec::new(),
			layers: Vec::new(),
			own_roots: Vec::new(),
			emptied: Vec::new(),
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
	fn hidden_paths_are_covered_after_every_other_mount() {
		use self::mounts::Hidden;
		let plan = MountPlan {
			home: "/home/alice".into(),
			run_entries: vec![("/run/user".into(), None)],
			hidden: vec![
				Hidden::Folder("/run/user/1000/secrets".into()),
				Hidden::File("/home/alice/.config/moonshine/key.pem".into()),
			],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--tmpfs", "/run/user/1000/secrets"]));
		assert!(has(
			&a,
			&["--ro-bind", "/dev/null", "/home/alice/.config/moonshine/key.pem"]
		));
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/run/user") < pos("/run/user/1000/secrets"));
		assert!(pos("/run/user/1000/secrets") < pos(INIT_PATH));
	}

	#[test]
	fn hidden_paths_that_exist_are_resolved() {
		use self::mounts::Hidden;
		let dir = tempfile::tempdir().unwrap();
		let folder = dir.path().join("folder");
		let file = dir.path().join("key.pem");
		let link = dir.path().join("link");
		std::fs::create_dir(&folder).unwrap();
		std::fs::write(&file, "secret").unwrap();
		std::os::unix::fs::symlink(&folder, &link).unwrap();
		let configured = [
			folder.clone(),
			file.clone(),
			link,
			dir.path().join("missing"),
			"relative/path".into(),
		];
		let hidden = hidden_paths(&configured, Path::new("/nonexistent-home"), false);
		let folder = folder.canonicalize().unwrap();
		assert_eq!(
			hidden,
			vec![
				Hidden::Folder(folder.clone()),
				Hidden::File(file.canonicalize().unwrap()),
				Hidden::Folder(folder),
			]
		);
		// A profile's home folder covers the host's home already.
		let home = dir.path().canonicalize().unwrap();
		assert!(hidden_paths(&configured, &home, true).is_empty());
		assert_eq!(hidden_paths(&configured, &home, false).len(), 3);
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
		assert!(has(&a, &["--dev-bind-try", "/dev/dri", "/dev/dri"]));
		assert!(has(&a, &["--symlink", "/run/systemd/journal/dev-log", "/dev/log"]));
		assert!(has(&a, &["--bind-try", "/run/user", "/run/user"]));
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
		assert!(!has(&a, &["--bind-try", "/run/user", "/run/user"]));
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
		assert!(!has(&a, &["--bind-try", "/run/user", "/run/user"]));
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
			x11_socket: Some("/tmp/.X11-unix/X1".into()),
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(
			&a,
			&[
				"--bind",
				"/home/alice/.local/share/moonshine/profiles/bob",
				"/home/alice"
			]
		));
		assert!(has(&a, &["--tmpfs", "/tmp"]));
		// The sandbox's own X11 folder over the private /tmp, and the session's socket in it.
		assert!(has(&a, &["--perms", "1777", "--tmpfs", "/tmp/.X11-unix"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix/X1", "/tmp/.X11-unix/X1"]));
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/tmp") < pos("/tmp/.X11-unix"));
		assert!(pos("/tmp/.X11-unix") < pos("/tmp/.X11-unix/X1"));
		assert!(!has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--chdir", "/home/alice/Games"]));
	}

	#[test]
	fn a_profile_without_the_working_directory_starts_in_its_home() {
		let dir = tempfile::tempdir().unwrap();
		let (home, profile) = (dir.path().join("home"), dir.path().join("profile"));
		std::fs::create_dir_all(home.join("Games")).unwrap();
		std::fs::create_dir_all(&profile).unwrap();
		let mut spec = hook_spec(&home.join("Games"));
		let configured = spec.working_directory.clone();
		assert_eq!(start_directory(&spec, &home), configured);
		spec.profile_home = Some(profile.clone());
		assert_eq!(start_directory(&spec, &home), None);
		std::fs::create_dir(profile.join("Games")).unwrap();
		assert_eq!(start_directory(&spec, &home), configured);
		spec.working_directory = Some("/usr".into());
		assert_eq!(start_directory(&spec, &home).as_deref(), Some("/usr"));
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
