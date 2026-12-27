//! Programs, device permissions and directories of the host.

use crate::config::Config;
use crate::session::stream::video::KcmpProbe;
use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::linux::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::report::HealthReport;

// ---------------------------------------------------------------------------
// GPU helpers
// ---------------------------------------------------------------------------

pub(super) fn group_name_of(path: &Path) -> String {
	let Ok(meta) = std::fs::metadata(path) else {
		return "unknown".into();
	};
	let gid = meta.st_gid();
	let grp = unsafe { libc::getgrgid(gid) };
	if grp.is_null() {
		format!("gid {gid}")
	} else {
		unsafe { CStr::from_ptr((*grp).gr_name) }.to_string_lossy().into_owned()
	}
}

/// GID of a group by name, or `None` if it doesn't exist.
fn group_gid(name: &str) -> Option<libc::gid_t> {
	let cname = CString::new(name).ok()?;
	let grp = unsafe { libc::getgrnam(cname.as_ptr()) };
	if grp.is_null() {
		None
	} else {
		Some(unsafe { (*grp).gr_gid })
	}
}

/// Whether the current process is a member of the given group (primary or supplementary).
fn is_member_of_group(name: &str) -> bool {
	let Some(gid) = group_gid(name) else {
		return false;
	};
	if unsafe { libc::getgid() } == gid {
		return true;
	}
	let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
	if n <= 0 {
		return false;
	}
	let mut groups = vec![0 as libc::gid_t; n as usize];
	let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
	if n < 0 {
		return false;
	}
	groups.iter().take(n as usize).any(|&g| g == gid)
}

// ---------------------------------------------------------------------------
// External dependencies
// ---------------------------------------------------------------------------

pub(super) fn check_xwayland(report: &mut HealthReport) {
	let start = Instant::now();
	match which::which("Xwayland") {
		Ok(path) => {
			report.add_passed(
				"Xwayland",
				path.display().to_string(),
				start.elapsed().as_millis() as u64,
			);
		},
		Err(_) => {
			report.add_warn(
				"Xwayland",
				"  Xwayland not found in PATH.\n  Ubuntu: `sudo apt install xwayland`\n  Fedora: `sudo dnf install xorg-x11-server-Xwayland`\n  Arch: `sudo pacman -S xorg-x11-server`".into(),
				start.elapsed().as_millis() as u64,
			);
		},
	}
}

pub(super) fn check_dbus_daemon(report: &mut HealthReport) {
	let start = Instant::now();
	match which::which("dbus-daemon") {
		Ok(path) => report.add_passed(
			"D-Bus daemon",
			path.display().to_string(),
			start.elapsed().as_millis() as u64,
		),
		Err(_) => report.add_warn(
			"D-Bus daemon",
			"  dbus-daemon not found in PATH. Local private management and the standalone sandbox bus are unavailable.\n  Ubuntu: `sudo apt install dbus-daemon`\n  Fedora: `sudo dnf install dbus-daemon`\n  Arch: `sudo pacman -S dbus`".into(),
			start.elapsed().as_millis() as u64,
		),
	}
}

pub(super) fn check_xdg_runtime(report: &mut HealthReport) {
	let start = Instant::now();
	match std::env::var("XDG_RUNTIME_DIR") {
		Ok(dir) => {
			let path = Path::new(&dir);
			if !path.is_dir() {
				report.add_failed(
					"Runtime dir",
					format!(
						"  XDG_RUNTIME_DIR ({dir}) is not a directory.\n  Check the service RuntimeDirectory or the standalone runtime directory."
					),
					start.elapsed().as_millis() as u64,
				);
			} else {
				// Quick writability test: try to create a temp file.
				match tempfile::NamedTempFile::new_in(path).and_then(|mut f| f.write_all(b"x")) {
					Ok(_) => {
						report.add_passed("Runtime dir", dir, start.elapsed().as_millis() as u64);
					},
					Err(e) => {
						report.add_failed(
							"Runtime dir",
							format!(
								"  Cannot write to XDG_RUNTIME_DIR ({dir}): {e}\n  Check permissions on the runtime directory."
							),
							start.elapsed().as_millis() as u64,
						);
					},
				}
			}
		},
		Err(_) => {
			report.add_failed(
				"Runtime dir",
				"  XDG_RUNTIME_DIR is not set.\n  Use the Pyroshine executable or set a private runtime for development.".into(),
				start.elapsed().as_millis() as u64,
			);
		},
	}
}

/// Where the gamepad isolation rule can be installed: by a native package, a portable install
/// or Nix (`services.udev.packages` links it under /etc).
const ISOLATION_RULE_PATHS: &[&str] = &[
	"/usr/lib/udev/rules.d/72-pyroshine-isolation.rules",
	"/etc/udev/rules.d/72-pyroshine-isolation.rules",
	"/run/udev/rules.d/72-pyroshine-isolation.rules",
];

/// The group that the isolation rule gives the stream's gamepads, and the uinput proxy's CUSE
/// device, to. The service runs with it.
const SANDBOX_GROUP: &str = "pyroshine";

/// The application sandbox: bubblewrap and a test sandbox (fatal: every Game Mode application
/// runs in a sandbox), the udev rule that keeps the session's pads from the desktop's user and
/// the group that rule gives them to, and the CUSE device of the uinput proxy that Steam Input
/// needs in the sandbox.
pub(super) fn check_sandbox(report: &mut HealthReport) {
	let elapsed = |start: Instant| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

	let start = Instant::now();
	match crate::sandbox::check() {
		Ok(bwrap) => report.add_passed(
			"Sandbox",
			format!("bubblewrap works ({})", bwrap.display()),
			elapsed(start),
		),
		Err(e) => {
			report.add_failed("Sandbox", format!("  {e}"), elapsed(start));
			return;
		},
	}

	let start = Instant::now();
	let in_group = is_member_of_group(SANDBOX_GROUP);
	if !ISOLATION_RULE_PATHS.iter().any(|path| Path::new(path).exists()) {
		report.add_warn(
			"Gamepad isolation",
			"  The rule 72-pyroshine-isolation.rules is not installed. Games in the sandbox see only the stream's \
			 gamepads, but the desktop's user also gets them.\n  Reinstall the Pyroshine package, or install \
			 dist/72-pyroshine-isolation.rules to /etc/udev/rules.d/ and run `sudo udevadm control --reload`."
				.into(),
			elapsed(start),
		);
	} else if in_group {
		report.add_passed(
			"Gamepad isolation",
			format!("The rule is installed, and Pyroshine runs in the {SANDBOX_GROUP} group"),
			elapsed(start),
		);
	} else {
		report.add_warn(
			"Gamepad isolation",
			format!(
				"  The rule gives the stream's gamepads to the {SANDBOX_GROUP} group, but Pyroshine does not run \
				 in it, so games cannot open them.\n  The pyroshine@USER service runs with the group. When you \
				 run Pyroshine yourself, add your user to it: `sudo usermod -aG {SANDBOX_GROUP} $USER`."
			),
			elapsed(start),
		);
	}

	let start = Instant::now();
	match std::fs::OpenOptions::new().read(true).write(true).open("/dev/cuse") {
		Ok(_) => report.add_passed("uinput proxy", "/dev/cuse is usable".into(), elapsed(start)),
		Err(_) if crate::sandbox::gets_real_uinput() => report.add_warn(
			"uinput proxy",
			"  There is no /dev/cuse, so applications in the sandbox get the real /dev/uinput. Steam Input's \
			 controllers work, but other sessions and the desktop can see them too.\n  If your kernel has the cuse \
			 module, load it: `sudo modprobe cuse`."
				.into(),
			elapsed(start),
		),
		Err(e) => report.add_warn(
			"uinput proxy",
			format!(
				"  Cannot open /dev/cuse ({e}). Applications in the sandbox cannot create input devices, such as \
				 Steam Input's controllers.\n  Load the cuse module (`sudo modprobe cuse`) and install the package's \
				 udev rule, which gives /dev/cuse to the {SANDBOX_GROUP} group."
			),
			elapsed(start),
		),
	}
}

/// The layers over the shared games, if a console has any.
pub(super) fn check_shared_games(report: &mut HealthReport, config: &Config) {
	let start = Instant::now();
	let checked = crate::state::state_path().and_then(|state| crate::consoles::check_layers(&state, &config.consoles));
	let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
	match checked {
		None => {},
		Some(Ok(())) => report.add_passed("Shared games", "Consoles can use this PC's games".into(), elapsed),
		Some(Err(reason)) => report.add_warn(
			"Shared games",
			format!("  Consoles cannot use this PC's games, so they do not start. {reason}\n  Until that is solved, set their shared games to none."),
			elapsed,
		),
	}
}

pub(super) fn check_inhibit(report: &mut HealthReport) {
	let start = Instant::now();

	let conn = match zbus::blocking::Connection::system() {
		Ok(conn) => conn,
		Err(e) => {
			report.add_warn(
				"Sleep inhibit",
				format!("  Cannot connect to system D-Bus: {e}\n  systemd-logind may not be running."),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let msg = match conn.call_method(
		Some("org.freedesktop.login1"),
		"/org/freedesktop/login1",
		Some("org.freedesktop.login1.Manager"),
		"Inhibit",
		&("sleep", "Moonshine", "healthcheck", "block"),
	) {
		Ok(msg) => msg,
		Err(e) => {
			report.add_warn(
				"Sleep inhibit",
				format!(
					"  Cannot acquire sleep inhibit: {e}\n  \
					 The packaged service joins the 'pyroshine' group, which polkit allows to block sleep\n  \
					 (NixOS: 'moonshine'). A server started from a terminal needs your user in that group:\n  \
					 `sudo usermod -aG pyroshine $USER`, then log out and back in."
				),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let raw = match msg.data().fds().first().map(|fd| fd.as_raw_fd()) {
		Some(fd) => fd,
		None => {
			report.add_warn(
				"Sleep inhibit",
				"  logind returned no file descriptor in inhibit response.".into(),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let duped = unsafe { libc::dup(raw) };
	if duped < 0 {
		report.add_warn(
			"Sleep inhibit",
			"  Failed to duplicate inhibit file descriptor.".into(),
			start.elapsed().as_millis() as u64,
		);
		return;
	}
	let _fd = unsafe { OwnedFd::from_raw_fd(duped) };

	report.add_passed(
		"Sleep inhibit",
		"Can acquire logind sleep inhibit (polkit rule and group membership ok)".into(),
		start.elapsed().as_millis() as u64,
	);
}

pub(super) fn check_kcmp(report: &mut HealthReport) {
	let start = Instant::now();
	let probe = KcmpProbe::get();
	let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
	report_kcmp(report, probe, duration_ms);
}

fn report_kcmp(report: &mut HealthReport, probe: &KcmpProbe, duration_ms: u64) {
	/// Explains the fallback when `kcmp(2)` is unavailable.
	const FALLBACK: &str = "  Pyroshine compares inode numbers instead to check that the planes of a captured image belong to one buffer (needs Linux 5.3 or later).";

	let error = match probe {
		KcmpProbe::Available => {
			report.add_passed("kcmp(2)", "Available".into(), duration_ms);
			return;
		},
		KcmpProbe::NoProbeFile(e) => {
			report.add_failed(
				"kcmp(2)",
				format!("  Cannot open /dev/null for kcmp(2) probe: {e}\n{FALLBACK}"),
				duration_ms,
			);
			return;
		},
		KcmpProbe::Unavailable(error) => error,
	};

	match error.raw_os_error() {
		Some(libc::ENOSYS) => report.add_warn(
			"kcmp(2)",
			format!(
				"  kcmp(2) not available: {error}\n  Kernel was compiled without CONFIG_CHECKPOINT_RESTORE.\n{FALLBACK}"
			),
			duration_ms,
		),
		Some(libc::EPERM) => report.add_warn(
			"kcmp(2)",
			format!(
				"  kcmp(2) not available: {error}\n  kcmp(2) is blocked by a seccomp filter (e.g. Flatpak/container).\n{FALLBACK}"
			),
			duration_ms,
		),
		_ => report.add_failed(
			"kcmp(2)",
			format!("  kcmp(2) not available: {error}\n{FALLBACK}"),
			duration_ms,
		),
	}
}

// ---------------------------------------------------------------------------
// Warning checks
// ---------------------------------------------------------------------------

/// Whether a kernel module is loaded (also true for modules built into the kernel).
fn kernel_module_loaded(name: &str) -> bool {
	Path::new("/sys/module").join(name).exists()
}

pub(super) fn check_uinput(report: &mut HealthReport) {
	let start = Instant::now();
	match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
		Ok(_fd) => {
			report.add_passed("uinput", "Writable".into(), start.elapsed().as_millis() as u64);
		},
		Err(e) => {
			let msg = if kernel_module_loaded("uinput") {
				format!(
					"  Cannot access /dev/uinput: {e}\n  \
					 The uinput module is loaded, so this is a permissions problem.\n  \
					 Ensure the udev rules are installed: /usr/lib/udev/rules.d/60-pyroshine.rules\n  \
					 And that your user is in the 'input' group: `sudo usermod -aG input $USER`\n  \
					 Then log out and back in (or reboot)."
				)
			} else {
				format!(
					"  Cannot access /dev/uinput: {e}\n  \
					 The uinput kernel module is not loaded.\n  \
					 Load it now: `sudo modprobe uinput`\n  \
					 Persistent: the pyroshine package ships a modules-load.d drop-in\n  \
					 (pyroshine.conf) that loads it at boot."
				)
			};
			report.add_warn("uinput", msg, start.elapsed().as_millis() as u64);
		},
	}
}

pub(super) fn check_uhid(report: &mut HealthReport) {
	let start = Instant::now();
	match std::fs::OpenOptions::new().write(true).open("/dev/uhid") {
		Ok(_fd) => {
			report.add_passed("uhid", "Writable".into(), start.elapsed().as_millis() as u64);
		},
		Err(e) => {
			let msg = if kernel_module_loaded("uhid") {
				format!(
					"  Cannot access /dev/uhid: {e}\n  \
					 The uhid module is loaded, so this is a permissions problem.\n  \
					 Ensure the udev rules are installed: /usr/lib/udev/rules.d/60-pyroshine.rules\n  \
					 And that your user is in the 'input' group: `sudo usermod -aG input $USER`\n  \
					 Then log out and back in (or reboot)."
				)
			} else {
				format!(
					"  Cannot access /dev/uhid: {e}\n  \
					 The uhid kernel module is not loaded.\n  \
					 Load it now: `sudo modprobe uhid`\n  \
					 Persistent: the pyroshine package ships a modules-load.d drop-in\n  \
					 (pyroshine.conf) that loads it at boot."
				)
			};
			report.add_warn("uhid", msg, start.elapsed().as_millis() as u64);
		},
	}
}

pub(super) fn check_input_group(report: &mut HealthReport) {
	let start = Instant::now();
	if is_member_of_group("input") {
		report.add_passed(
			"input group",
			"User is in the 'input' group; streamed games can read virtual gamepads when headless.".into(),
			start.elapsed().as_millis() as u64,
		);
	} else {
		report.add_warn(
			"input group",
			"  The user is not a member of the 'input' group.\n  \
			 When streaming headless (no active desktop session), streamed games need this group\n  \
			 to read the virtual gamepads that moonshine creates.\n  \
			 Add yourself to the group and log out and back in (or reboot):\n  \
			 `sudo usermod -aG input $USER`\n  \
			 If you always stream while a desktop session is active, this is not required: the\n  \
			 active seat user is granted access to input devices via ACLs (uaccess)."
				.into(),
			start.elapsed().as_millis() as u64,
		);
	}
}

pub(super) fn check_dirs(report: &mut HealthReport, config: &Config) {
	let start = Instant::now();

	let mut failed = Vec::new();

	// Pure read-only check: verify each required directory either exists and is
	// writable, or its parent is writable so the daemon can create it at startup.
	// We intentionally do NOT create directories here (a healthcheck should be
	// side-effect free and must not mask permission issues).
	let check_dir = |dir: &Path, label: &str, failed: &mut Vec<String>| {
		if dir.exists() {
			let test = dir.join(".moonshine-healthcheck-test");
			if let Err(e) = std::fs::File::create(&test).and_then(|mut f| f.write_all(b"x")) {
				failed.push(format!("{label} {}: {e}", dir.display()));
			} else {
				let _ = std::fs::remove_file(&test);
			}
		} else if let Some(parent) = dir.parent() {
			let test = parent.join(".moonshine-healthcheck-test");
			if let Err(e) = std::fs::File::create(&test).and_then(|mut f| f.write_all(b"x")) {
				failed.push(format!(
					"{label} {} does not exist and cannot be created (parent not writable): {e}",
					dir.display()
				));
			} else {
				let _ = std::fs::remove_file(&test);
			}
		} else {
			failed.push(format!("{label} {} has no parent directory", dir.display()));
		}
	};

	// Check state directory
	let state_dir = dirs::data_dir()
		.map(|d| d.join("moonshine"))
		.unwrap_or_else(|| PathBuf::from("/var/lib/moonshine"));
	check_dir(&state_dir, "State dir", &mut failed);

	// Check cert/key directories
	let cert_dir = config.webserver.certificate.parent();
	let key_dir = config.webserver.private_key.parent();
	for dir in [cert_dir, key_dir].iter().flatten() {
		check_dir(dir, "Config dir", &mut failed);
	}

	if failed.is_empty() {
		report.add_passed(
			"Config dirs",
			format!(
				"{}, {}",
				state_dir.display(),
				cert_dir.map(|d| d.display().to_string()).unwrap_or_default()
			),
			start.elapsed().as_millis() as u64,
		);
	} else {
		report.add_warn(
			"Config dirs",
			format!(
				"  Directory issues:\n    {}\n  Check permissions.",
				failed.join("\n    ")
			),
			start.elapsed().as_millis() as u64,
		);
	}
}

/// Frame limiting status: what the configured limiter covers, and whether a
/// configured MangoHud limiter is available. Never fatal.
pub(super) fn check_frame_limit(report: &mut HealthReport, config: &Config) {
	use crate::session::frame_limit::{FrameLimitMethod, mangohud_layer_installed, support_summary};
	let start = Instant::now();
	let wants_mangohud = config.frame_limit.method == FrameLimitMethod::Mangohud
		|| config
			.applications
			.iter()
			.any(|a| a.frame_limit.frame_limit_method == Some(FrameLimitMethod::Mangohud))
		|| config
			.application_scanners
			.iter()
			.any(|s| s.frame_limit().frame_limit_method == Some(FrameLimitMethod::Mangohud))
		|| config
			.application_overrides
			.iter()
			.any(|a| a.frame_limit_method == Some(FrameLimitMethod::Mangohud));
	let mangohud = mangohud_layer_installed();
	let (supported, message) = support_summary(&config.frame_limit, mangohud);
	let elapsed = start.elapsed().as_millis() as u64;
	if supported && (!wants_mangohud || mangohud) {
		report.add_passed("Frame limiter", message, elapsed);
	} else if supported {
		report.add_warn(
			"Frame limiter",
			format!(
				"  {message}\n  An application, override or scanner selects the MangoHud limiter, which is not installed; \
				 those launches use the Proton limiters."
			),
			elapsed,
		);
	} else {
		report.add_warn("Frame limiter", format!("  {message}"), elapsed);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::healthcheck::report::CheckOutcome;
	use std::io::Error;

	/// Whatever makes `kcmp(2)` unavailable, the report names the method that
	/// `KcmpProbe::method` then selects.
	#[test]
	fn an_unavailable_kcmp_names_the_method_used_instead() {
		let unavailable = |errno| KcmpProbe::Unavailable(Error::from_raw_os_error(errno));
		for (probe, outcome) in [
			(unavailable(libc::ENOSYS), CheckOutcome::Warning),
			(unavailable(libc::EPERM), CheckOutcome::Warning),
			(unavailable(libc::EACCES), CheckOutcome::Failed),
			(
				KcmpProbe::NoProbeFile(Error::from_raw_os_error(libc::ENOENT)),
				CheckOutcome::Failed,
			),
		] {
			let mut report = HealthReport::empty();
			report_kcmp(&mut report, &probe, 0);
			let check = &report.checks[0];
			assert_eq!(check.outcome, outcome, "{probe:?}");
			assert!(
				check.message.contains("compares inode numbers instead"),
				"{}",
				check.message
			);
			assert!(!check.message.contains("cache"), "{}", check.message);
		}
	}
}
