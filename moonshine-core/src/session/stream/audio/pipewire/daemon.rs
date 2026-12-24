//! The session's own `pipewire` and `wireplumber` processes.
//!
//! They run in the session's folder (`$XDG_RUNTIME_DIR/<session>`) with an
//! environment of their own: sockets, configuration and state stay in that
//! folder, and they do not use the desktop's session bus. They cannot open the
//! computer's sound cards, and the desktop's PipeWire does not see them.
//!
//! - `pipewire` runs the graph and, in the same process, PipeWire's PulseAudio
//!   server.
//! - `wireplumber` links the applications' streams to the session's sink and
//!   microphone. Its profile has no device monitors, so it opens no sound card,
//!   camera or Bluetooth device. WirePlumber before 0.5 does not read this
//!   profile: it would take the desktop's devices, so it is never started.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The oldest WirePlumber whose configuration can be given (SPA-JSON).
const MIN_WIREPLUMBER: Version = Version(0, 5, 0);
/// How long a daemon has to stop before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// How often in a session WirePlumber may be started again. The sound that
/// plays goes on without it.
const WIREPLUMBER_RESTARTS: u32 = 5;

/// No sound card: Pyroshine creates the sink and the microphone itself, and
/// its clock drives the graph.
///
/// Every graph cycle is 240 frames ([`super::CYCLE_FRAMES`]), and the PulseAudio
/// server asks an application for more after each cycle: `req` is one cycle,
/// rounded down for other sample rates. The two belong together. SDL writes only
/// whole buffers, when it was asked for that much. If less than a cycle could be
/// left while the server still waits to ask for `req`, both would wait forever,
/// and a game would stay silent after its first gap.
///
/// An application that asks for no latency gets 60 ms instead of PipeWire's 2 s,
/// and a stream plays from the speakers it names only.
const PIPEWIRE_CONF: &str = r#"# The PipeWire of one Pyroshine session. Written at each session's start.
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    link.max-buffers = 16
    default.clock.rate = 48000
    default.clock.allowed-rates = [ 48000 ]
    default.clock.quantum = 240
    default.clock.min-quantum = 240
    default.clock.max-quantum = 240
    settings.check-quantum = true
    settings.check-rate = true
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt
        args = { nice.level = -11 rt.prio = 88 }
        flags = [ ifexists nofail ]
    }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-profiler }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access args = { } }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-protocol-pulse }
]
pulse.properties = {
    server.address = [ "unix:native" ]
    pulse.min.req = 239/48000
    pulse.default.req = 239/48000
    pulse.min.quantum = 240/48000
    pulse.default.tlength = 2880/48000
}
stream.properties = {
    adapter.auto-port-config = { mode = dsp }
    channelmix.upmix = false
}
context.objects = [
    { factory = spa-node-factory
        args = {
            factory.name = support.node.driver
            node.name = Dummy-Driver
            node.group = pipewire.dummy
            priority.driver = 20000
        }
    }
    { factory = spa-node-factory
        args = {
            factory.name = support.node.driver
            node.name = Freewheel-Driver
            priority.driver = 19000
            node.group = pipewire.freewheel
            node.freewheel = true
        }
    }
]
"#;

/// A policy of the session's own, for WirePlumber.
const KEEP_TARGET: &str = include_str!("keep-target.lua");

/// No device monitors, nothing that needs the session bus, and nothing kept
/// from one session for the next.
const WIREPLUMBER_CONF: &str = r#"# The WirePlumber of one Pyroshine session. Written at each session's start.
wireplumber.components = [
  { name = moonshine/keep-target.lua, type = script/lua
    provides = moonshine.keep-target
    requires = [ api.default-nodes ] }
  # Wanted, not required: a WirePlumber that cannot run it still links.
  { type = virtual, provides = moonshine.policy, wants = [ moonshine.keep-target ] }
]
wireplumber.profiles = {
  main = {
    moonshine.policy = required
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.bluez.seat-monitoring = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
    support.dbus = disabled
    support.reserve-device = disabled
    support.logind = disabled
    support.portal-permissionstore = disabled
    hooks.default-nodes.state = disabled
    hooks.stream.state = disabled
  }
}
"#;

/// Why the host cannot run a session's audio server.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Unsupported {
	#[error("{0} is not installed")]
	Missing(&'static str),
	#[error("cannot run `wireplumber --version`: {0}")]
	Run(#[source] std::io::Error),
	#[error("cannot read the version of WirePlumber from {0:?}")]
	Version(String),
	#[error("WirePlumber {0} is too old: {MIN_WIREPLUMBER} or newer is needed")]
	Old(Version),
}

/// Why the session's audio server did not start, or stopped.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DaemonError {
	#[error(transparent)]
	Unsupported(#[from] Unsupported),
	#[error("cannot write its configuration in {}: {source}", directory.display())]
	Configuration { directory: PathBuf, source: std::io::Error },
	#[error("cannot start {name}: {source}")]
	Spawn { name: &'static str, source: std::io::Error },
	#[error("{name} exited ({status})")]
	Exited { name: &'static str, status: ExitStatus },
}

/// WirePlumber's version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version(u32, u32, u32);

impl std::fmt::Display for Version {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}.{}.{}", self.0, self.1, self.2)
	}
}

/// Where the session's PipeWire keeps its files.
#[derive(Clone, Debug)]
pub(super) struct Layout {
	/// The session's folder: the daemons' `$XDG_RUNTIME_DIR`.
	runtime_dir: PathBuf,
}

impl Layout {
	pub fn new(session_dir: &Path) -> Self {
		Self {
			runtime_dir: session_dir.to_path_buf(),
		}
	}

	pub fn pipewire_socket(&self) -> PathBuf {
		self.runtime_dir.join("pipewire-0")
	}

	pub fn pulse_socket(&self) -> PathBuf {
		self.runtime_dir.join("pulse/native")
	}

	fn own_dir(&self) -> PathBuf {
		self.runtime_dir.join("pipewire")
	}

	/// Not named `pipewire.conf`: PipeWire would add the host's
	/// `pipewire.conf.d` fragments to it.
	fn pipewire_conf(&self) -> PathBuf {
		self.own_dir().join("moonshine-session.conf")
	}

	fn config_home(&self) -> PathBuf {
		self.own_dir().join("config")
	}

	fn state_home(&self) -> PathBuf {
		self.own_dir().join("state")
	}

	fn data_home(&self) -> PathBuf {
		self.own_dir().join("data")
	}

	/// Write the configuration, and remove what an earlier session left.
	fn prepare(&self) -> std::io::Result<()> {
		match std::fs::remove_dir_all(self.own_dir()) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
			_ => {},
		}
		for stale in [
			"pipewire-0",
			"pipewire-0.lock",
			"pipewire-0-manager",
			"pipewire-0-manager.lock",
			"pulse/native",
			"pulse/pid",
		] {
			let _ = std::fs::remove_file(self.runtime_dir.join(stale));
		}
		let fragments = self.config_home().join("wireplumber/wireplumber.conf.d");
		let scripts = self.data_home().join("wireplumber/scripts/moonshine");
		std::fs::create_dir_all(&fragments)?;
		std::fs::create_dir_all(&scripts)?;
		std::fs::create_dir_all(self.state_home())?;
		std::fs::create_dir_all(self.runtime_dir.join("pulse"))?;
		std::fs::write(self.pipewire_conf(), PIPEWIRE_CONF)?;
		std::fs::write(scripts.join("keep-target.lua"), KEEP_TARGET)?;
		std::fs::write(fragments.join("99-moonshine.conf"), WIREPLUMBER_CONF)
	}

	/// The daemons' environment: their own folders and no session bus. The
	/// variables that say where an installation keeps its modules are kept.
	fn environment(&self) -> Vec<(&'static str, std::ffi::OsString)> {
		let mut environment: Vec<(&'static str, std::ffi::OsString)> = vec![
			("XDG_RUNTIME_DIR", self.runtime_dir.clone().into()),
			("PIPEWIRE_RUNTIME_DIR", self.runtime_dir.clone().into()),
			("XDG_CONFIG_HOME", self.config_home().into()),
			("XDG_STATE_HOME", self.state_home().into()),
			("XDG_DATA_HOME", self.data_home().into()),
			("DBUS_SESSION_BUS_ADDRESS", "disabled:".into()),
			("PIPEWIRE_LOG_SYSTEMD", "false".into()),
		];
		for kept in [
			"PATH",
			"HOME",
			"LD_LIBRARY_PATH",
			"XDG_DATA_DIRS",
			"SPA_PLUGIN_DIR",
			"SPA_DATA_DIR",
			"PIPEWIRE_MODULE_DIR",
			"WIREPLUMBER_MODULE_DIR",
			"WIREPLUMBER_DATA_DIR",
		] {
			if let Some(value) = std::env::var_os(kept) {
				environment.push((kept, value));
			}
		}
		environment
	}
}

/// The running daemons. Dropping them stops them, which takes at most
/// [`STOP_TIMEOUT`] for each.
pub(super) struct Daemons {
	layout: Layout,
	// WirePlumber goes first: it is a client of PipeWire.
	wireplumber: Option<Daemon>,
	pipewire: Daemon,
	restarts: u32,
}

impl Daemons {
	/// Start PipeWire. The kernel ends the daemons with the thread that starts
	/// them, so that thread must live as long as they should.
	pub fn start(layout: Layout) -> Result<Self, DaemonError> {
		check_host()?;
		layout.prepare().map_err(|source| DaemonError::Configuration {
			directory: layout.own_dir(),
			source,
		})?;
		let mut command = command("pipewire", &layout);
		command.arg("-c").arg(layout.pipewire_conf());
		let pipewire = Daemon::spawn("pipewire", command)?;
		Ok(Self {
			layout,
			wireplumber: None,
			pipewire,
			restarts: 0,
		})
	}

	/// Whether PipeWire accepts connections yet.
	pub fn listens(&self) -> bool {
		std::os::unix::net::UnixStream::connect(self.layout.pipewire_socket()).is_ok()
	}

	/// Start WirePlumber, once PipeWire listens.
	pub fn start_wireplumber(&mut self) -> Result<(), DaemonError> {
		self.wireplumber = Some(Daemon::spawn("wireplumber", command("wireplumber", &self.layout))?);
		Ok(())
	}

	/// Fails when the session's sound is over. A WirePlumber that exited is
	/// started again.
	pub fn supervise(&mut self) -> Result<(), DaemonError> {
		self.pipewire.running()?;
		let Some(Err(error)) = self.wireplumber.as_mut().map(Daemon::running) else {
			return Ok(());
		};
		if self.restarts == WIREPLUMBER_RESTARTS {
			return Err(error);
		}
		self.restarts += 1;
		tracing::warn!(%error, "Starting the session's WirePlumber again");
		self.start_wireplumber()
	}
}

/// One child process, stopped when dropped.
struct Daemon {
	name: &'static str,
	child: Child,
}

impl Daemon {
	fn spawn(name: &'static str, mut command: Command) -> Result<Self, DaemonError> {
		let mut child = command.spawn().map_err(|source| DaemonError::Spawn { name, source })?;
		if let Some(output) = child.stderr.take() {
			forward_log(name, output);
		}
		Ok(Self { name, child })
	}

	fn running(&mut self) -> Result<(), DaemonError> {
		match self.child.try_wait() {
			Ok(Some(status)) => Err(DaemonError::Exited {
				name: self.name,
				status,
			}),
			_ => Ok(()),
		}
	}
}

impl Drop for Daemon {
	fn drop(&mut self) {
		if self.running().is_err() {
			return;
		}
		// SAFETY: the child has not been reaped, so its pid is still its own.
		unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
		let started = Instant::now();
		while started.elapsed() < STOP_TIMEOUT {
			if self.running().is_err() {
				return;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		tracing::warn!("The session's {} did not stop and was killed", self.name);
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

fn command(program: &str, layout: &Layout) -> Command {
	let mut command = Command::new(program);
	command
		.env_clear()
		.envs(layout.environment())
		.current_dir(&layout.runtime_dir)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped());
	// SAFETY: prctl is async-signal-safe.
	unsafe {
		command.pre_exec(|| {
			// Also when Pyroshine is killed.
			if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
				return Err(std::io::Error::last_os_error());
			}
			Ok(())
		});
	}
	command
}

/// Repeat a daemon's messages in Pyroshine's log. The thread ends with the daemon.
fn forward_log(name: &'static str, output: impl std::io::Read + Send + 'static) {
	let _ = std::thread::Builder::new().name(format!("{name}-log")).spawn(move || {
		for line in BufReader::new(output).lines().map_while(Result::ok) {
			tracing::debug!(target: "moonshine::pipewire", "{name}: {line}");
		}
	});
}

/// Whether this host can run a session's audio server.
pub(crate) fn check_host() -> Result<Version, Unsupported> {
	for program in ["pipewire", "wireplumber"] {
		if which::which(program).is_err() {
			return Err(Unsupported::Missing(program));
		}
	}
	let output = Command::new("wireplumber")
		.arg("--version")
		.env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
		.stdin(Stdio::null())
		.output()
		.map_err(Unsupported::Run)?;
	let text = String::from_utf8_lossy(&output.stdout);
	let version = wireplumber_version(&text).ok_or_else(|| Unsupported::Version(text.trim().to_owned()))?;
	if version < MIN_WIREPLUMBER {
		return Err(Unsupported::Old(version));
	}
	Ok(version)
}

/// The version in a line such as `Compiled with libwireplumber 0.5.21`.
fn wireplumber_version(text: &str) -> Option<Version> {
	let line = text.lines().find(|line| line.contains("libwireplumber"))?;
	let mut parts = line
		.split_whitespace()
		.last()?
		.split('.')
		.map(|part| part.parse::<u32>().ok());
	Some(Version(
		parts.next()??,
		parts.next()??,
		parts.next().flatten().unwrap_or(0),
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_version_of_wireplumber_is_read() {
		let text = "wireplumber\nCompiled with libwireplumber 0.5.21\nLinked with libwireplumber 0.5.21\n";
		assert_eq!(wireplumber_version(text), Some(Version(0, 5, 21)));
		assert_eq!(
			wireplumber_version("Compiled with libwireplumber 0.4.17"),
			Some(Version(0, 4, 17))
		);
		assert_eq!(wireplumber_version("something else"), None);
		assert_eq!(
			Unsupported::Old(Version(0, 4, 17)).to_string(),
			"WirePlumber 0.4.17 is too old: 0.5.0 or newer is needed"
		);
	}

	/// A session's PipeWire must reach neither the desktop's sound server nor
	/// its devices.
	#[test]
	fn the_daemons_have_their_own_folders_and_no_devices() {
		let layout = Layout::new(Path::new("/run/user/1000/moonshine"));
		let environment = layout.environment();
		let value = |key: &str| {
			let (_, value) = environment.iter().find(|(name, _)| *name == key).unwrap();
			value.to_str().unwrap()
		};
		assert_eq!(value("DBUS_SESSION_BUS_ADDRESS"), "disabled:");
		assert_eq!(value("XDG_RUNTIME_DIR"), "/run/user/1000/moonshine");
		assert_eq!(value("PIPEWIRE_RUNTIME_DIR"), "/run/user/1000/moonshine");
		assert_eq!(value("XDG_STATE_HOME"), "/run/user/1000/moonshine/pipewire/state");
		assert_eq!(value("XDG_CONFIG_HOME"), "/run/user/1000/moonshine/pipewire/config");
		assert_eq!(
			layout.pulse_socket(),
			Path::new("/run/user/1000/moonshine/pulse/native")
		);
		for monitor in ["monitor.alsa", "monitor.bluez", "monitor.v4l2", "monitor.libcamera"] {
			assert!(WIREPLUMBER_CONF.contains(&format!("{monitor} = disabled")), "{monitor}");
		}
		assert!(!PIPEWIRE_CONF.contains("api.alsa"));
	}

	#[test]
	fn a_new_session_starts_without_what_the_last_one_left() {
		let directory = tempfile::tempdir().unwrap();
		let layout = Layout::new(directory.path());
		layout.prepare().unwrap();
		for leftover in ["pipewire-0", "pulse/native", "pipewire/state/default-nodes"] {
			std::fs::write(directory.path().join(leftover), b"old").unwrap();
		}
		layout.prepare().unwrap();
		assert!(!layout.pipewire_socket().exists());
		assert!(!layout.pulse_socket().exists());
		assert_eq!(std::fs::read_dir(layout.state_home()).unwrap().count(), 0);
		assert!(layout.pipewire_conf().is_file());
	}
}
