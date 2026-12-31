//! The sandbox that every application runs in, built with bubblewrap (`bwrap`).
//!
//! An application:
//!
//! - sees only the gamepads of its own session: its `/dev/input` starts empty, and a helper
//!   process mounts each pad of the session into it while the application runs;
//! - runs in its own PID namespace under a small init process, so stopping the session stops every
//!   process of the application, also the ones that forked into the background;
//! - gets a systemd user manager and a session bus of its own, when systemd is installed and
//!   Pyroshine's cgroup is delegated (see `user_manager.rs`);
//! - can have a profile: its own home folder, so that for example Steam in the stream can use
//!   another account than Steam on the desktop;
//! - sees the whole disk or, with a profile, only the system's files and its own home (see
//!   `view.rs`), and can have shared folders that it changes only for itself (see `layers.rs`).
//!
//! The sandbox is not a security boundary. The application can still write to the user's files
//! (outside a profile) and talk to the session bus. It stops well-behaved games from taking pads
//! that are not theirs.
//!
//! The design is upstream Moonshine's (see `spikes/bwrap/README.md` there for the tests behind
//! it). Pyroshine's launcher registers each sandbox by name, so the session's teardown stops it
//! (see `launcher.rs`), and only Game Mode sessions tag their pads for it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

mod device_helper;
mod devices;
mod freezer;
mod host_commands;
mod hostdev;
mod init;
mod launcher;
pub mod layers;
pub mod profiles;
mod uinput_proxy;
mod uinput_seat;
mod user_manager;
pub mod view;

pub(crate) use freezer::FreezeError;
pub(crate) use launcher::{
	ExitOutcome, LaunchError, LaunchSpec, STOP_DEADLINE, SandboxedApplication, StopError, gets_real_uinput, init_pid,
	is_running, pausable, pause, resume, stop_named,
};

/// Join a stopped host worker without waiting indefinitely on an unresponsive kernel or helper.
/// Failure is sticky at the lifecycle owner; a timed-out thread may still exist until process exit.
fn join_host_worker(thread: std::thread::JoinHandle<()>, name: &str) -> bool {
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
	while !thread.is_finished() {
		if std::time::Instant::now() >= deadline {
			tracing::error!(name, "Sandbox host worker did not stop in time");
			return false;
		}
		std::thread::sleep(std::time::Duration::from_millis(10));
	}
	if thread.join().is_err() {
		tracing::error!(name, "Sandbox host worker panicked");
		return false;
	}
	true
}

/// The name suffix of the sandbox's pads. The udev rule (`72-pyroshine-isolation.rules`) matches
/// the input nodes by this name or by the HID device's `phys`: the HID drivers leave `phys` empty
/// on their input devices (the HID device keeps it, in `HID_PHYS`), and some name their input
/// devices themselves (the Switch Pro Controller's driver).
pub(crate) const NAME_SUFFIX: &str = " (sandbox)";

/// The argument that makes the Pyroshine binary run the sandbox's init process.
const INIT_ARG: &str = "__moonshine-sandbox-init";

/// The argument that makes the Pyroshine binary run the device helper process.
const DEVICES_ARG: &str = "__moonshine-sandbox-devices";

/// How long applications get to exit after SIGTERM, by default. Steam needs about 4 s.
const DEFAULT_STOP_TIMEOUT_SECS: u64 = 5;

/// The longest `stop_timeout_secs`: it keeps the whole stop, with host cleanup, within
/// [`STOP_DEADLINE`] (see `launcher.rs`).
pub(crate) const MAX_STOP_TIMEOUT_SECS: u64 = 30;

/// The `[sandbox]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
	/// More device nodes or folders to make visible in the sandbox's `/dev`, for example
	/// `/dev/ttyACM0`. The GPU, `/dev/fuse`, `/dev/ntsync` and sound devices are always there.
	pub devices: Vec<PathBuf>,

	/// Files and folders of the host that applications must not see, for example Pyroshine's own
	/// private key. In the sandbox a folder is empty and a file cannot be opened. `~` and
	/// environment variables are expanded when an application launches; paths that do not exist
	/// then are skipped.
	pub hide: Vec<PathBuf>,

	/// Seconds that applications get to exit when the stream stops: every process in the sandbox
	/// gets SIGTERM, and SIGKILL after this time. Raise it for a game that saves when it exits.
	pub stop_timeout_secs: u64,
}

impl Default for SandboxConfig {
	fn default() -> Self {
		Self {
			devices: Vec::new(),
			hide: Vec::new(),
			stop_timeout_secs: DEFAULT_STOP_TIMEOUT_SECS,
		}
	}
}

impl SandboxConfig {
	/// The time applications get to exit, before SIGKILL.
	pub(crate) fn stop_timeout(&self) -> std::time::Duration {
		std::time::Duration::from_secs(self.stop_timeout_secs)
	}

	pub(crate) fn validate(&self) -> Result<(), String> {
		if self.stop_timeout_secs > MAX_STOP_TIMEOUT_SECS {
			return Err(format!(
				"sandbox.stop_timeout_secs must be between 0 and {MAX_STOP_TIMEOUT_SECS} seconds, not {}",
				self.stop_timeout_secs
			));
		}
		Ok(())
	}
}

/// Run a sandbox helper process if this process was started as one, and exit.
///
/// Pyroshine starts itself again for two helpers: the init process inside the sandbox, and the
/// helper that mounts the session's pads into it. Call this first in `main`, before any thread
/// starts (so before a tokio runtime): the device helper must be single-threaded to enter the sandbox's
/// namespaces. If the process was not started as a helper, this returns and does nothing.
///
/// A program that uses Pyroshine as a library and turns the sandbox on must call it too.
pub fn run_helper_if_requested() {
	let mut args = std::env::args_os().skip(1);
	let Some(first) = args.next() else {
		return;
	};
	let rest: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
	if first == INIT_ARG {
		std::process::exit(init::run(&rest));
	}
	if first == DEVICES_ARG {
		std::process::exit(device_helper::run(&rest));
	}
}

/// In this crate's test binary, act as the sandbox's helpers as `main` does: the sandbox starts
/// its init and device helper from the running executable, which in `cargo test` is the test
/// harness. glibc calls `.init_array` functions with `argc` and `argv` before `main`, while the
/// process is still single-threaded.
#[cfg(test)]
#[used]
#[unsafe(link_section = ".init_array")]
static TEST_HELPERS: extern "C" fn(libc::c_int, *const *const libc::c_char, *const *const libc::c_char) =
	run_test_helper;

#[cfg(test)]
extern "C" fn run_test_helper(argc: libc::c_int, argv: *const *const libc::c_char, _: *const *const libc::c_char) {
	if argc < 2 || argv.is_null() {
		return;
	}
	// SAFETY: glibc passes `argc` valid, NUL-terminated strings in `argv`.
	let args: Vec<String> = (0..argc as usize)
		.map(|i| {
			unsafe { std::ffi::CStr::from_ptr(*argv.add(i)) }
				.to_string_lossy()
				.into_owned()
		})
		.collect();
	match args[1].as_str() {
		INIT_ARG => std::process::exit(init::run(&args[2..])),
		DEVICES_ARG => std::process::exit(device_helper::run(&args[2..])),
		_ => {},
	}
}

/// Check that bubblewrap can create a sandbox, and a sandbox in it (Steam's games need that). On
/// success, returns the path of `bwrap`. On failure, returns what is wrong and how to fix it.
/// Blocking: it runs `bwrap`.
pub fn check() -> Result<PathBuf, String> {
	let bwrap = which::which("bwrap").map_err(|_| {
		"bubblewrap (bwrap) is not installed. Pyroshine starts every application in a bubblewrap sandbox: install the bubblewrap package.".to_string()
	})?;
	// The options that not every version has. `--ro-bind-fd` came with 0.10, and to Ubuntu 24.04's 0.9.0
	// with a security update.
	// Any file will do. It is not opened for reading: a setuid bubblewrap may be there to run only.
	let file = rustix::fs::open(
		&bwrap,
		rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
		rustix::fs::Mode::empty(),
	)
	.map_err(|e| format!("Cannot open {}: {e}", bwrap.display()))?;
	// On Ubuntu 26.04, AppArmor allows the outer sandbox but takes the capabilities that the inner one
	// needs. On Ubuntu 24.04, it does not allow the outer one.
	let output = std::process::Command::new(&bwrap)
		.args(CHECKED_OPTIONS)
		.arg(&bwrap)
		.args(["--unshare-user", "--dev-bind", "/", "/", "true"])
		.stdin(file)
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped())
		.output()
		.map_err(|e| format!("Cannot run bubblewrap ({}): {e}", bwrap.display()))?;
	if !output.status.success() {
		return Err(check_failure(String::from_utf8_lossy(&output.stderr).trim()));
	}
	Ok(bwrap)
}

/// What [`check`] starts bubblewrap with. Its standard input is a file.
const CHECKED_OPTIONS: &[&str] = &[
	"--unshare-user",
	"--unshare-pid",
	"--as-pid-1",
	"--bind",
	"/",
	"/",
	"--dev",
	"/dev",
	"--proc",
	"/proc",
	"--perms",
	"1777",
	"--tmpfs",
	"/tmp",
	"--ro-bind-fd",
	"0",
	"/tmp/file",
	"--bind-try",
	"/nonexistent/pyroshine",
	"/tmp/missing",
	"--ro-bind-try",
	"/nonexistent/pyroshine",
	"/tmp/missing",
	"--dev-bind-try",
	"/nonexistent/pyroshine",
	"/tmp/missing",
];

/// What to do about bubblewrap's message.
fn check_failure(message: &str) -> String {
	if message.contains("Unknown option") {
		return format!(
			"The installed bubblewrap is too old for Pyroshine ({message}), so no application can start. Update the \
			 bubblewrap package; on Ubuntu 24.04, install the security updates."
		);
	}
	format!(
		"bubblewrap cannot create a sandbox, or a sandbox in it (Steam's games need that): {message}. Unprivileged user \
		 namespaces must be allowed. On Ubuntu, install Pyroshine's AppArmor profile: see TIPS.md."
	)
}

/// A name for the devices of one session. The kernel shows every device to all containers, so a
/// Pyroshine in another container must not take them for its own.
pub(crate) fn unique_device_name(session_name: &str) -> String {
	let id = uuid::Uuid::new_v4().simple().to_string();
	format!("{session_name}-{}", &id[..8])
}

/// The pads of a session are tagged with this `phys` prefix, so the udev rule and the device task
/// can recognize them.
pub(crate) fn device_tag(device_name: &str) -> String {
	format!("moonshine/{device_name}/")
}

/// What [`run_test_sandbox`] runs, and what it sees.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct TestSandbox {
	pub command: Vec<String>,
	pub host_gamepads: bool,
	pub steam_integration: bool,
	pub pre_commands: Vec<Vec<String>>,
	pub post_commands: Vec<Vec<String>>,
	/// The home folder of a profile.
	pub home: Option<PathBuf>,
	/// Whether the profile is kept from the services of the PC, unlike one of a version before 0.27.
	pub kept_apart: bool,
	pub view: view::View,
	pub folders: Vec<view::OwnFolder>,
	pub layers: Vec<layers::LayerMount>,
}

/// Run `test.command` in a sandbox for the session `session_name` (no compositor, the caller's
/// environment and output), and wait until it exits or `stop` triggers. For tests and tools such
/// as `moonshine-sandbox-test`. Call [`run_helper_if_requested`] first in `main`.
#[doc(hidden)]
#[allow(clippy::result_unit_err)]
pub async fn run_test_sandbox(
	session_name: &str,
	test: TestSandbox,
	stop: async_shutdown::ShutdownManager<()>,
) -> Result<(), ()> {
	let config = SandboxConfig::default();
	let inherit = Some("inherit".to_string());
	let registry_name = format!("test-{session_name}");
	let own = (test.folders.iter().map(|folder| &folder.own))
		.chain(test.layers.iter().flat_map(|layer| [&layer.own, &layer.work]));
	let own_roots = own.filter_map(|own| Some(own.parent()?.to_path_buf())).collect();
	let spec = LaunchSpec {
		sandbox: config,
		registry_name: registry_name.clone(),
		name: session_name.to_string(),
		session_name: session_name.to_string(),
		runtime_folder: None,
		device_name: session_name.to_string(),
		command: test.command,
		envs: std::env::vars().map(|(key, value)| format!("{key}={value}")).collect(),
		x11_display: std::env::var("DISPLAY")
			.ok()
			.and_then(|display| display.strip_prefix(':')?.split('.').next()?.parse().ok()),
		working_directory: None,
		pre_commands: test.pre_commands,
		post_commands: test.post_commands,
		prep_commands: Vec::new(),
		stdout: inherit.clone(),
		stderr: inherit,
		host_gamepads: test.host_gamepads,
		steam_integration: test.steam_integration,
		launch_timeout: std::time::Duration::from_millis(200),
		kept_apart: test.kept_apart,
		profile_home: test.home,
		view: test.view,
		covered: Vec::new(),
		own_roots,
		emptied: Vec::new(),
		folders: test.folders,
		layers: test.layers,
		seat_input: None,
	};
	let application = tokio::select! {
		result = SandboxedApplication::spawn(spec) => result.map_err(|e| tracing::error!("The sandbox did not start: {e:?}"))?,
		_ = stop.wait_shutdown_triggered() => return launcher::stop_named(&registry_name).await.map_err(|error| tracing::error!(?error, "Sandbox teardown failed")),
	};
	let mut exited = application.exited();
	tokio::select! {
		_ = exited.wait_for(Option::is_some) => {},
		_ = stop.wait_shutdown_triggered() => {},
	}
	launcher::stop_named(&registry_name)
		.await
		.map_err(|error| tracing::error!(?error, "Sandbox teardown failed"))
}

/// The kind of a [`TestGamepad`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestPadKind {
	Xbox,
	XboxElite,
	DualSense,
	DualSenseUsb,
	DualSenseEdge,
	DualSenseEdgeUsb,
	DualShock4,
	DualShock4Usb,
	SwitchPro,
	SteamController,
	SteamControllerClassic,
	SteamDeck,
	EightBitDoUltimate2Wireless,
	EightBitDoUltimate2CWireless,
	EightBitDoPro2,
	EightBitDoPro3,
}

/// A virtual pad tagged for the sandbox of `session_name`, for tests and tools such as
/// `moonshine-bench`. The pad is removed when this is dropped.
#[doc(hidden)]
pub struct TestGamepad {
	pad: crate::session::stream::control::input::virtual_pad::VirtualPad,
	feedback: std::sync::mpsc::Receiver<String>,
}

#[doc(hidden)]
impl TestGamepad {
	/// An Xbox pad or, with `playstation`, a DualSense. Both are uhid pads with a `hidraw` node.
	pub fn new(session_name: &str, index: u8, playstation: bool) -> Result<Self, String> {
		let kind = if playstation {
			TestPadKind::DualSense
		} else {
			TestPadKind::Xbox
		};
		Self::with_kind(session_name, index, kind)
	}

	/// A pad of the given kind, made as a session makes it.
	pub fn with_kind(session_name: &str, index: u8, kind: TestPadKind) -> Result<Self, String> {
		use crate::session::stream::control::input::virtual_pad::{EightBitDoModel, ProfileKind, VirtualPad};

		let kind = match kind {
			TestPadKind::Xbox => ProfileKind::XboxOne,
			TestPadKind::XboxElite => ProfileKind::XboxElite,
			TestPadKind::DualSense => ProfileKind::DualSense,
			TestPadKind::DualSenseUsb => ProfileKind::DualSenseUsb,
			TestPadKind::DualSenseEdge => ProfileKind::DualSenseEdge,
			TestPadKind::DualSenseEdgeUsb => ProfileKind::DualSenseEdgeUsb,
			TestPadKind::DualShock4 => ProfileKind::DualShock4,
			TestPadKind::DualShock4Usb => ProfileKind::DualShock4Usb,
			TestPadKind::SwitchPro => ProfileKind::SwitchPro,
			TestPadKind::SteamController => ProfileKind::SteamController,
			TestPadKind::SteamControllerClassic => ProfileKind::SteamControllerClassic,
			TestPadKind::SteamDeck => ProfileKind::SteamDeck,
			TestPadKind::EightBitDoUltimate2Wireless => ProfileKind::EightBitDo(EightBitDoModel::Ultimate2Wireless),
			TestPadKind::EightBitDoUltimate2CWireless => ProfileKind::EightBitDo(EightBitDoModel::Ultimate2CWireless),
			TestPadKind::EightBitDoPro2 => ProfileKind::EightBitDo(EightBitDoModel::Pro2),
			TestPadKind::EightBitDoPro3 => ProfileKind::EightBitDo(EightBitDoModel::Pro3),
		};
		let tag = device_tag(session_name);
		let phys = format!("{tag}{index}");
		let name = if kind.sandbox_suffix() {
			format!("{}{NAME_SUFFIX}", kind.name())
		} else {
			kind.name().to_string()
		};
		let (sender, feedback) = std::sync::mpsc::channel();
		let pad = VirtualPad::new(kind, &name, &phys, [0x00, 0x11, 0x22, 0x33, index, 0x00], move |f| {
			let _ = sender.send(format!("{f:?}"));
		})
		.map_err(|e| e.to_string())?;
		Ok(Self { pad, feedback })
	}

	/// Set the pad's state: Moonlight's button flags, sticks (X right, Y up), triggers,
	/// acceleration (m/s²) and angular speed (degrees per second) in SDL's axes.
	pub fn set(
		&self,
		buttons: u32,
		sticks: [(i16, i16); 2],
		triggers: (u8, u8),
		accel: Option<[f32; 3]>,
		gyro: Option<[f32; 3]>,
	) {
		self.pad.update(|state| {
			state.buttons = buttons;
			state.left_stick = sticks[0];
			state.right_stick = sticks[1];
			(state.left_trigger, state.right_trigger) = triggers;
			if let Some(accel) = accel {
				state.accel = accel;
			}
			if let Some(gyro) = gyro {
				state.gyro = gyro;
			}
		});
	}

	/// The pad's nodes, once the driver made them (waits for up to a few seconds).
	pub fn nodes(&self) -> Vec<String> {
		self.pad.nodes()
	}

	/// The feedback (rumble, LED, trigger effects) that programs sent since the last call.
	pub fn feedback(&self) -> Vec<String> {
		self.feedback.try_iter().collect()
	}
}

#[cfg(test)]
mod tests {
	use super::{MAX_STOP_TIMEOUT_SECS, SandboxConfig, check_failure};

	#[test]
	fn an_old_bubblewrap_is_told_from_a_forbidden_sandbox() {
		let old = check_failure("bwrap: Unknown option --ro-bind-fd");
		assert!(
			old.contains("--ro-bind-fd") && old.contains("Update the bubblewrap package"),
			"{old}"
		);
		let forbidden = check_failure("bwrap: setting up uid map: Permission denied");
		assert!(
			forbidden.contains("uid map") && forbidden.contains("AppArmor"),
			"{forbidden}"
		);
	}

	#[test]
	fn the_stop_timeout_defaults_to_five_seconds() {
		let config: SandboxConfig = toml::from_str("").unwrap();
		assert_eq!(config.stop_timeout_secs, 5);
		assert_eq!(config, SandboxConfig::default());
		assert!(config.hide.is_empty());
	}

	#[test]
	fn a_stop_timeout_beyond_the_stop_deadline_is_refused() {
		let mut config = SandboxConfig {
			stop_timeout_secs: MAX_STOP_TIMEOUT_SECS,
			..SandboxConfig::default()
		};
		assert!(config.validate().is_ok());
		config.stop_timeout_secs += 1;
		assert!(config.validate().unwrap_err().contains("sandbox.stop_timeout_secs"));
	}
}
