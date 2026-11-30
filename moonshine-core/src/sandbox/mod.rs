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
//!   another account than Steam on the desktop.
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
mod host_commands;
mod hostdev;
mod init;
mod launcher;
pub mod profiles;
mod uinput_proxy;
mod user_manager;

pub(crate) use devices::announce as announce_nodes;
pub(crate) use launcher::{
	ExitOutcome, LaunchError, LaunchSpec, STOP_DEADLINE, SandboxedApplication, init_pid, is_running, stop_named,
};

/// The name suffix of the sandbox's pads. The udev rule (`72-pyroshine-isolation.rules`) matches
/// the input nodes by this name: inputtino does not set `phys` for uinput pads, and the DualSense
/// driver leaves `phys` empty on its input devices (the HID device keeps it, in `HID_PHYS`).
pub(crate) const NAME_SUFFIX: &str = " (sandbox)";

/// The argument that makes the Pyroshine binary run the sandbox's init process.
const INIT_ARG: &str = "__moonshine-sandbox-init";

/// The argument that makes the Pyroshine binary run the device helper process.
const DEVICES_ARG: &str = "__moonshine-sandbox-devices";

/// The `[sandbox]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
	/// More device nodes or folders to make visible in the sandbox's `/dev`, for example
	/// `/dev/ttyACM0`. The GPU, `/dev/fuse`, `/dev/ntsync` and sound devices are always there.
	pub devices: Vec<PathBuf>,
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
	// On Ubuntu 26.04, AppArmor allows the outer sandbox but takes the capabilities that the inner one
	// needs. On Ubuntu 24.04, it does not allow the outer one.
	let output = std::process::Command::new(&bwrap)
		.args([
			"--unshare-user",
			"--unshare-pid",
			"--bind",
			"/",
			"/",
			"--dev",
			"/dev",
			"--proc",
			"/proc",
		])
		.arg(&bwrap)
		.args(["--unshare-user", "--dev-bind", "/", "/", "true"])
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped())
		.output()
		.map_err(|e| format!("Cannot run bubblewrap ({}): {e}", bwrap.display()))?;
	if !output.status.success() {
		return Err(format!(
			"bubblewrap cannot create a sandbox, or a sandbox in it (Steam's games need that): {}. Unprivileged user namespaces must be allowed. On Ubuntu, install Pyroshine's AppArmor profile: see TIPS.md.",
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}
	Ok(bwrap)
}

/// The pads of a session are tagged with this `phys` prefix, so the udev rule and the device task
/// can recognize them.
pub(crate) fn device_tag(session_name: &str) -> String {
	format!("moonshine/{session_name}/")
}

/// Run `command` in a sandbox for the session `session_name` (no compositor, the caller's
/// environment and output), and wait until it exits or `stop` triggers. For tests and tools such
/// as `moonshine-sandbox-test`. Call [`run_helper_if_requested`] first in `main`.
#[doc(hidden)]
pub async fn run_test_sandbox(
	session_name: &str,
	command: &[String],
	host_gamepads: bool,
	steam_integration: bool,
	pre_commands: &[Vec<String>],
	post_commands: &[Vec<String>],
	stop: async_shutdown::ShutdownManager<()>,
) -> Result<(), ()> {
	let config = SandboxConfig::default();
	let inherit = Some("inherit".to_string());
	let registry_name = format!("test-{session_name}");
	let application = SandboxedApplication::spawn(LaunchSpec {
		sandbox: &config,
		registry_name: &registry_name,
		name: session_name,
		session_name,
		command,
		envs: std::env::vars().map(|(key, value)| format!("{key}={value}")).collect(),
		working_directory: None,
		pre_commands,
		post_commands,
		stdout: &inherit,
		stderr: &inherit,
		host_gamepads,
		steam_integration,
		launch_timeout: std::time::Duration::from_millis(200),
		profile_home: None,
	})
	.await
	.map_err(|e| tracing::error!("The sandbox did not start: {e:?}"))?;
	let mut exited = application.exited();
	tokio::select! {
		_ = exited.wait_for(Option::is_some) => {},
		_ = stop.wait_shutdown_triggered() => {},
	}
	launcher::stop_named(&registry_name).await
}

/// A virtual pad tagged for the sandbox of `session_name`, for tests and tools such as
/// `moonshine-bench`. The pad is removed when this is dropped.
#[doc(hidden)]
pub struct TestGamepad(#[allow(dead_code)] inputtino::Joypad);

#[doc(hidden)]
impl TestGamepad {
	/// An Xbox pad (uinput) or, with `playstation`, a DualSense (uhid, with a `hidraw` node).
	pub fn new(session_name: &str, index: u8, playstation: bool) -> Result<Self, String> {
		let phys = format!("{}{index}", device_tag(session_name));
		let uniq = format!("00:11:22:33:{index:02x}");
		let pad = if playstation {
			let name = format!("Moonshine PS5 controller{NAME_SUFFIX}");
			let definition = inputtino::DeviceDefinition::new(&name, 0x054C, 0x0CE6, 0x8111, &phys, &uniq);
			inputtino::Joypad::PS5(inputtino::PS5Joypad::new(&definition).map_err(|e| e.to_string())?)
		} else {
			let name = format!("Moonshine XOne controller{NAME_SUFFIX}");
			let definition = inputtino::DeviceDefinition::new(&name, 0x045e, 0x02dd, 0x0100, &phys, &uniq);
			let pad = inputtino::XboxOneJoypad::new(&definition).map_err(|e| e.to_string())?;
			if let Ok(nodes) = pad.get_nodes() {
				let nodes: Vec<String> = nodes.iter().map(|n| n.to_string_lossy().into_owned()).collect();
				announce_nodes(&device_tag(session_name), &nodes);
			}
			inputtino::Joypad::XboxOne(pad)
		};
		Ok(Self(pad))
	}
}
