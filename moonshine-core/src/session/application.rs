use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::sandbox::{ExitOutcome, LaunchError, LaunchSpec, SandboxConfig, SandboxedApplication};

pub fn default_launch_timeout() -> u64 {
	2
}

/// What a session of an application entry streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
	/// Game Mode: the application in Pyroshine's own isolated compositor.
	#[default]
	Game,
	/// Desktop Mode: the user's running desktop; no application is launched.
	Desktop,
}

impl SessionMode {
	pub fn is_game(&self) -> bool {
		*self == Self::Game
	}

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Game => "game",
			Self::Desktop => "desktop",
		}
	}
}

/// One host preparation operation and its optional rollback, as argument vectors.
/// Empty vectors are no-ops; an empty Do still registers its Undo.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepCommand {
	#[serde(default, rename = "do")]
	pub do_command: Vec<String>,
	#[serde(default)]
	pub undo: Vec<String>,
}

/// Configuration for a single application that can be launched in a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApplicationConfig {
	/// Title of the application.
	pub title: String,

	/// `game` (default) launches `command` in the isolated compositor;
	/// `desktop` streams the running desktop and ignores `command`.
	#[serde(default, skip_serializing_if = "SessionMode::is_game")]
	pub mode: SessionMode,

	/// Path to a boxart image.
	pub boxart: Option<PathBuf>,

	/// The command to run.
	pub command: Vec<String>,

	/// The directory to start the application in. `~` and environment
	/// variables are expanded; the result has to be an absolute path to an
	/// existing directory. If not set, the application starts in the home
	/// directory. The pre and post commands run there too.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub working_directory: Option<PathBuf>,

	/// Optional scale advertised by the compositor for this application's output.
	/// The stream resolution remains the physical framebuffer size.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub output_scale: Option<f64>,

	/// Commands to run before launching the application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,

	/// Commands to run after the streaming session ends.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,

	/// Paired preparation and rollback commands. Do follows the legacy pre list;
	/// Undo of completed pairs precedes the legacy post list, in reverse order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub prep_command: Vec<PrepCommand>,

	/// Where the application's output goes, with systemd's `StandardOutput` names: `null` (the
	/// default), `journal`, `inherit` (Pyroshine's own output), `file:<path>`, `append:<path>`
	/// or `truncate:<path>`. The pre and post commands write there too.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// Where the application's error output goes, with the same values as `stdout`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds after the launch in which an exit counts as a failed launch.
	#[serde(default = "default_launch_timeout")]
	pub launch_timeout_secs: u64,

	/// Overrides of `[frame_limit]` (`frame_limit_mode`, `frame_limit_fps`,
	/// `frame_limit_method`).
	#[serde(flatten)]
	pub frame_limit: crate::session::frame_limit::FrameLimitOverride,

	/// Extra environment variables for the application. They override the
	/// variables Pyroshine sets, such as `DISPLAY`.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub env: BTreeMap<String, String>,

	/// A profile: the application runs with a home folder of its own
	/// (`~/.local/share/moonshine/profiles/<name>`) and a private `/tmp`, so for example Steam
	/// in the stream can use another account than Steam on the desktop.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,

	/// Whether the application also gets the computer's own controllers, besides the stream's
	/// gamepads. Off by default.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub host_gamepads: bool,
}

impl Default for ApplicationConfig {
	fn default() -> Self {
		Self {
			title: String::new(),
			mode: SessionMode::Game,
			boxart: None,
			command: Vec::new(),
			working_directory: None,
			output_scale: None,
			pre_command: Vec::new(),
			post_command: Vec::new(),
			prep_command: Vec::new(),
			stdout: None,
			stderr: None,
			launch_timeout_secs: default_launch_timeout(),
			frame_limit: Default::default(),
			env: BTreeMap::new(),
			profile: None,
			host_gamepads: false,
		}
	}
}

use crate::session::failure::{SessionFailure, StopCause, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;

/// Upper bound of [`stop_application_unit`]. The session manager's teardown allows exactly this
/// long.
pub(crate) const APPLICATION_STOP_DEADLINE: Duration = crate::sandbox::STOP_DEADLINE;

/// Runtime context required to launch an application.
pub(crate) struct ApplicationContext {
	/// The sandbox's registry name (see [`super::application_unit_name`]): one application
	/// runs under it at a time, and the session's teardown stops it by this name.
	pub unit_name: String,
	/// Names the session: tags its pads for the sandbox (see [`crate::sandbox::device_tag`])
	/// and names its folder in `$XDG_RUNTIME_DIR`.
	pub session_name: String,
	/// The `[sandbox]` settings.
	pub sandbox: SandboxConfig,
	/// Game Mode: the compositor's input channel, for the keyboards and mice the
	/// application creates through the uinput proxy.
	pub seat_input: Option<calloop::channel::Sender<crate::session::capture::input::CaptureInputEvent>>,
	/// Path to the PulseAudio socket created by the audio stream.
	pub pulse_socket_path: PathBuf,
	/// X11 display number reported by XWayland (e.g. `0` → `":0"`).
	pub xdisplay: u32,
	/// Wayland socket name reported by the compositor.
	pub wayland_display: String,
	/// Effective HDR mode — `true` only when the compositor confirmed an HDR-capable DMA-BUF format is in use.
	pub hdr: bool,
	/// Environment variables to pass on.
	pub extra_env: HashMap<String, String>,
	/// Frame limit for this launch (`None`: the application launches unchanged).
	pub frame_limit: Option<crate::session::frame_limit::FrameLimit>,
}

/// A launched application in its sandbox, and its exit monitor.
///
/// Dropping this only stops observing the application. Stopping the sandbox is owned by the
/// session manager's teardown (see [`stop_application_unit`]), which records the sandbox's name
/// before the launch starts, so a cancelled launch is cleaned up as well.
pub(crate) struct Application {
	config: ApplicationConfig,
	exit_monitor: Option<JoinHandle<()>>,
}

impl Application {
	/// Launch the application in a sandbox. `cause` receives the application's exit status if
	/// it ends the session.
	pub async fn spawn(
		config: ApplicationConfig,
		context: ApplicationContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
	) -> Result<Self, SessionFailure> {
		if config.command.is_empty() {
			tracing::error!("Application command is empty.");
			return Err(SessionFailure::new(
				"application_command_empty",
				format!("The application \"{}\" has no command.", config.title),
			)
			.with_hint("Set its command in the Pyroshine configuration."));
		}
		let working_directory = config
			.working_directory
			.as_deref()
			.map(|directory| resolve_working_directory(&config.title, directory))
			.transpose()?;
		let profile_home = config
			.profile
			.as_deref()
			.map(|name| {
				crate::sandbox::profiles::profile_dir(name).map_err(|e| {
					tracing::error!("{e}");
					SessionFailure::new("application_profile_invalid", e)
						.with_hint("Fix the application's profile in the Pyroshine configuration.")
				})
			})
			.transpose()?;

		tracing::info!(command = ?config.command, ?working_directory, profile = ?config.profile, "Launching application.");

		// The previous session's application must be gone: two sandboxes would share the
		// session's sockets and pads.
		if crate::sandbox::is_running(&context.unit_name) {
			crate::sandbox::stop_named(&context.unit_name).await.map_err(|error| {
				tracing::error!(
					name = context.unit_name,
					?error,
					"The previous application lifecycle is incomplete; refusing to launch over it"
				);
				SessionFailure::new(
					"previous_application_running",
					"The previous session's application lifecycle is incomplete.",
				)
				.with_hint("Restart Pyroshine to stop it.")
			})?;
		}

		// A running Steam belongs to someone else and would take this launch over (see
		// `steam_instance`). A profile has its own Steam.
		if config.profile.is_none()
			&& let Some(failure) = crate::session::steam_instance::check_current_user(&config).await
		{
			return Err(failure);
		}

		// The service supplies the runtime; optional user settings may supplement it.
		let base = base_environment().await;
		let limit_env = match context.frame_limit {
			Some(limit) => frame_limit_environment(&base, &config.title, limit).await,
			None => Vec::new(),
		};
		let mut envs = base;
		envs.extend(make_envs(&context, &limit_env, &config.env)?);

		// Check the commands before anything runs, with the application's own `PATH`.
		tokio::task::spawn_blocking({
			let config = config.clone();
			let path = env_value(&envs, "PATH").map(str::to_string);
			move || check_commands(&config, path.as_deref())
		})
		.await
		.map_err(|e| SessionFailure::see_log("application_start_failed", format!("The command check failed: {e}")))??;

		let launched_at = Instant::now();
		let sandbox = SandboxedApplication::spawn(LaunchSpec {
			sandbox: context.sandbox,
			registry_name: context.unit_name.clone(),
			name: config.title.clone(),
			session_name: context.session_name,
			command: config.command.clone(),
			envs,
			working_directory,
			pre_commands: config.pre_command.clone(),
			post_commands: config.post_command.clone(),
			prep_commands: config.prep_command.clone(),
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			host_gamepads: config.host_gamepads,
			steam_integration: crate::session::steam_instance::launches_steam(&config.command),
			launch_timeout: Duration::from_secs(config.launch_timeout_secs),
			profile_home,
			seat_input: context.seat_input,
		})
		.await
		.map_err(|error| launch_failure(&config, error, launched_at))?;

		let exit_monitor = spawn_exit_monitor(
			ExitReport {
				title: config.title.clone(),
				output: output_hint(&config.title, &config.stdout, &config.stderr),
				launched_at,
			},
			sandbox,
			context.unit_name,
			stop,
			cause,
		);
		Ok(Self {
			config,
			exit_monitor: Some(exit_monitor),
		})
	}
}

impl Drop for Application {
	fn drop(&mut self) {
		// Never block here: this runs on runtime workers. The owning session's teardown stops
		// the sandbox before it reports completion.
		tracing::debug!("Releasing application '{}' handle.", self.config.title);
		if let Some(handle) = self.exit_monitor.take() {
			handle.abort();
		}
	}
}

/// The last value of `key` in `KEY=value` entries: a later entry wins.
fn env_value<'a>(envs: &'a [String], key: &str) -> Option<&'a str> {
	envs.iter()
		.rev()
		.find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
		.filter(|value| !value.is_empty())
}

/// Find `program` as the launch would: a path as it is, a name in `path` (`PATH`).
fn resolve_program(program: &str, path: Option<&str>) -> Result<PathBuf, which::Error> {
	let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
	which::which_in(program, path.or(std::env::var("PATH").ok().as_deref()), cwd)
}

/// Check every pre and post command, in order: each must name a program that can be found.
/// Fails on the first that is empty or cannot be resolved, naming the stage, its index and the
/// program. Arguments are never in the error: users may keep secrets in them.
fn check_hooks(stage: &str, commands: &[Vec<String>], path: Option<&str>) -> Result<(), String> {
	for (index, command) in commands.iter().enumerate() {
		let program = command
			.first()
			.filter(|program| !program.trim().is_empty())
			.ok_or_else(|| format!("{stage}[{index}] is empty"))?;
		resolve_program(program, path)
			.map_err(|error| format!("{stage}[{index}]: executable '{program}' cannot be resolved: {error}"))?;
	}
	Ok(())
}

/// Validate paired hook syntax without requiring a particular host PATH at config-save time.
pub(crate) fn validate_prep_commands(commands: &[PrepCommand], owner: &str) -> Result<(), String> {
	for (index, pair) in commands.iter().enumerate() {
		for (phase, argv) in [("do", &pair.do_command), ("undo", &pair.undo)] {
			if argv.first().is_some_and(|program| program.trim().is_empty()) {
				return Err(format!(
					"{owner}: prep_command[{index}].{phase} needs an executable or an empty array"
				));
			}
			if argv.iter().any(|arg| arg.contains('\0')) {
				return Err(format!("{owner}: prep_command[{index}].{phase} contains a NUL"));
			}
		}
	}
	Ok(())
}

fn check_prep_commands(commands: &[PrepCommand], path: Option<&str>) -> Result<(), String> {
	validate_prep_commands(commands, "application")?;
	for (index, pair) in commands.iter().enumerate() {
		for (phase, argv) in [("do", &pair.do_command), ("undo", &pair.undo)] {
			if let Some(program) = argv.first() {
				resolve_program(program, path).map_err(|error| {
					format!("prep_command[{index}].{phase}: executable '{program}' cannot be resolved: {error}")
				})?;
			}
		}
	}
	Ok(())
}

/// Check the application's commands before the launch: the hooks run on the host, and the
/// application's program must exist. With a profile, the home folder differs in the sandbox, so
/// the program is left to the sandbox, which reports a missing one with exit status 127.
fn check_commands(config: &ApplicationConfig, path: Option<&str>) -> Result<(), SessionFailure> {
	for (stage, commands) in [
		("pre_command", &config.pre_command),
		("post_command", &config.post_command),
	] {
		check_hooks(stage, commands, path).map_err(|error| {
			tracing::error!(%error, "Application hook cannot run; not launching");
			SessionFailure::new("application_hook_invalid", format!("Application hook {error}."))
				.with_hint("Fix the application's pre_command/post_command in the Pyroshine configuration.")
		})?;
	}
	check_prep_commands(&config.prep_command, path).map_err(|error| {
		tracing::error!(%error, "Application prep command cannot run; not launching");
		SessionFailure::new("application_hook_invalid", format!("Application hook {error}."))
			.with_hint("Fix the application's prep_command in the Pyroshine configuration.")
	})?;
	let Some(program) = config.command.first() else {
		return Ok(());
	};
	if config.profile.is_none() && resolve_program(program, path).is_err() {
		tracing::error!("Main program '{program}' not found in PATH.");
		return Err(SessionFailure::new(
			"application_not_found",
			format!("The application command '{program}' was not found."),
		)
		.with_hint(
			"Install it, or use an absolute path in the application's command (commands are looked up in the \
			 PATH of the user's systemd manager, or of the Pyroshine service).",
		));
	}
	Ok(())
}

/// The session failure for a launch that did not get its application running.
fn launch_failure(config: &ApplicationConfig, error: LaunchError, launched_at: Instant) -> SessionFailure {
	let output = output_hint(&config.title, &config.stdout, &config.stderr);
	match error {
		LaunchError::Setup(message) => {
			tracing::error!("{message}");
			SessionFailure::new(
				"application_sandbox_failed",
				format!(
					"Pyroshine could not start the sandbox for \"{}\": {message}",
					config.title
				),
			)
			.with_hint(
				"Run `pyroshine --health-check` (the sandbox check) and see Pyroshine's log. bubblewrap must be \
				 installed and unprivileged user namespaces allowed.",
			)
		},
		LaunchError::Cancelled => SessionFailure::cancelled(),
		LaunchError::PreCommand | LaunchError::PreCommandUnterminated => SessionFailure::new(
			"application_pre_command_failed",
			format!("A pre command of \"{}\" failed.", config.title),
		)
		.with_hint(output),
		LaunchError::PrepCommand | LaunchError::PrepCommandUnterminated => SessionFailure::new(
			"application_prep_command_failed",
			format!("A preparation (Do) command of \"{}\" failed.", config.title),
		)
		.with_hint(output),
		LaunchError::EarlyExit(outcome) => {
			let exit = ExitStatus::from(&outcome);
			let cause = ExitReport {
				title: config.title.clone(),
				output,
				launched_at,
			}
			.cause(&exit);
			let mut failure = SessionFailure::new("application_exited", cause.detail);
			if let Some(hint) = cause.hint {
				failure = failure.with_hint(hint);
			}
			failure
		},
	}
}

/// Where the operator can read the application's output, as configured by its `stdout`/`stderr`
/// settings. The journal lines carry the application's title as their identifier.
fn output_hint(title: &str, stdout: &Option<String>, stderr: &Option<String>) -> String {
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

/// Stop the application and await its owned host cleanup. Idempotent on success.
pub(crate) async fn stop_application_unit(unit_name: &str) -> Result<(), crate::sandbox::StopError> {
	tracing::info!(name = unit_name, "Stopping the application's sandbox.");
	crate::sandbox::stop_named(unit_name).await
}

/// The processes of the running application: its sandbox's init and every process below it,
/// also in nested sandboxes such as Steam's runtime. Empty when no application runs. Blocking:
/// it reads `/proc`.
pub(crate) fn application_pids() -> Vec<u32> {
	sandbox_pids(super::application_unit_name())
}

/// The processes of the sandbox registered under `name` (see [`application_pids`]).
fn sandbox_pids(name: &str) -> Vec<u32> {
	let Some(init) = crate::sandbox::init_pid(name) else {
		return Vec::new();
	};
	let mut pids = Vec::new();
	let mut pending = vec![init];
	let mut seen = HashSet::new();
	while let Some(pid) = pending.pop() {
		if !seen.insert(pid) {
			continue;
		}
		pids.push(pid);
		let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
			continue;
		};
		for task in tasks.filter_map(Result::ok) {
			if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
				pending.extend(
					children
						.split_whitespace()
						.filter_map(|child| child.parse::<u32>().ok()),
				);
			}
		}
	}
	pids.sort_unstable();
	pids
}

/// Preserve the user's exported configuration where available, without letting a
/// desktop's runtime or activation environment replace the service's. The service
/// environment is sufficient on its own and explicitly configured values win.
async fn base_environment() -> Vec<String> {
	let from_manager = async {
		let conn = crate::runtime::desktop_bus().await.ok()?;
		// One read: no property cache, which would log a warning on buses without systemd.
		let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&conn)
			.destination("org.freedesktop.systemd1")
			.ok()?
			.path("/org/freedesktop/systemd1")
			.ok()?
			.interface("org.freedesktop.systemd1.Manager")
			.ok()?
			.cache_properties(zbus::proxy::CacheProperties::No)
			.build()
			.await
			.ok()?;
		proxy.get_property::<Vec<String>>("Environment").await.ok()
	};
	let mut environment = BTreeMap::new();
	if let Ok(Some(entries)) = tokio::time::timeout(Duration::from_secs(2), from_manager).await {
		for entry in entries {
			if let Some((key, value)) = entry.split_once('=') {
				environment.insert(key.to_string(), value.to_string());
			}
		}
	}
	environment.remove("XDG_RUNTIME_DIR");
	let user_path = environment.remove("PATH");
	environment.extend(std::env::vars());
	let path = application_path(
		environment.get("PATH").map(String::as_str),
		user_path.as_deref(),
		dirs::home_dir().as_deref(),
	);
	environment.insert("PATH".into(), path);
	application_environment(environment)
}

/// The service's explicit search order wins, followed by the user's exported
/// paths and conventional home bin directories. Never add implicit cwd entries
/// from empty or relative paths to an unattended service's search path.
fn application_path(service: Option<&str>, user: Option<&str>, home: Option<&Path>) -> String {
	let mut seen = HashSet::new();
	let mut paths = Vec::new();
	let mut add = |path: PathBuf| {
		if path.is_absolute() && std::env::join_paths([&path]).is_ok() && seen.insert(path.clone()) {
			paths.push(path);
		}
	};
	for path in std::env::split_paths(service.unwrap_or("/usr/local/bin:/usr/bin:/bin")) {
		add(path);
	}
	if let Some(user) = user {
		for path in std::env::split_paths(user) {
			add(path);
		}
	}
	if let Some(home) = home.filter(|home| home.is_absolute()) {
		for path in [home.join(".local/bin"), home.join("bin")] {
			if path.is_dir() {
				add(path);
			}
		}
	}
	// These paths are used by packaged games on Debian-derived distributions.
	for path in ["/usr/local/games", "/usr/games"] {
		if Path::new(path).is_dir() {
			add(PathBuf::from(path));
		}
	}
	if paths.is_empty() {
		return "/usr/local/bin:/usr/bin:/bin".into();
	}
	std::env::join_paths(paths)
		.unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
		.to_string_lossy()
		.into_owned()
}

/// Keep the service's configuration environment, but not inherited desktop identity,
/// service activation descriptors or management credentials. The compositor and sandbox
/// supply their own session endpoints. Application-specific `env` overrides still apply.
fn application_environment(entries: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
	entries
		.into_iter()
		.filter(|(key, _)| {
			!matches!(
				key.as_str(),
				"DBUS_SESSION_BUS_ADDRESS"
					| "DBUS_SESSION_BUS_PID"
					| "DBUS_SESSION_BUS_WINDOWID"
					| "DISPLAY"
					| "WAYLAND_DISPLAY"
					| "WAYLAND_SOCKET"
					| "XAUTHORITY"
					| "SESSION_MANAGER"
					| "XDG_SESSION_ID"
					| "XDG_SESSION_TYPE"
					| "XDG_SESSION_DESKTOP"
					| "XDG_CURRENT_DESKTOP"
					| "XDG_ACTIVATION_TOKEN"
					| "DESKTOP_SESSION"
					| "DESKTOP_STARTUP_ID"
					| "PULSE_SERVER"
					| "PULSE_RUNTIME_PATH"
					| "PIPEWIRE_REMOTE"
					| "PIPEWIRE_RUNTIME_DIR"
					| "NOTIFY_SOCKET"
					| "LISTEN_PID"
					| "LISTEN_FDS"
					| "LISTEN_FDNAMES"
					| "INVOCATION_ID"
					| "JOURNAL_STREAM"
					| "RUNTIME_DIRECTORY"
					| "MOONSHINE_DESKTOP_RUNTIME_DIR"
					| "MOONSHINE_DESKTOP_BUS"
					| "MOONSHINE_MANAGEMENT_BUS"
					| "PYROSHINE_MANAGEMENT_BUS"
			)
		})
		.map(|(key, value)| format!("{key}={value}"))
		.collect()
}

/// Environment that applies `limit` to the application (see `session::frame_limit`). Only runs
/// when a limit is configured.
async fn frame_limit_environment(
	base: &[String],
	title: &str,
	limit: crate::session::frame_limit::FrameLimit,
) -> Vec<(String, String)> {
	use crate::session::frame_limit;
	// A limit configured in the inherited environment is the user's to keep.
	let inherited: HashSet<String> = base
		.iter()
		.filter_map(|entry| entry.split_once('=').map(|(key, _)| key.to_string()))
		.collect();
	let mangohud = limit.method == frame_limit::FrameLimitMethod::Mangohud
		&& tokio::task::spawn_blocking(frame_limit::mangohud_layer_installed)
			.await
			.unwrap_or(false);
	let applied = frame_limit::environment(limit, &inherited, mangohud);
	for note in &applied.notes {
		tracing::warn!(application = title, "Frame limit: {note}");
	}
	match applied.method {
		Some(method) => tracing::info!(
			application = title,
			fps = limit.fps,
			?method,
			variables = ?applied.variables,
			"Frame limit applied to the application"
		),
		None => tracing::info!(application = title, "Frame limit left to the user environment"),
	}
	applied.variables
}

#[cfg(test)]
#[test]
fn application_environment_keeps_configuration_but_not_host_session_endpoints() {
	let entries = [
		("PATH", "/custom/bin:/usr/bin"),
		("LANG", "it_IT.UTF-8"),
		("DXVK_FRAME_RATE", "60"),
		("XDG_RUNTIME_DIR", "/run/pyroshine-user"),
		("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
		("WAYLAND_DISPLAY", "wayland-0"),
		("DESKTOP_SESSION", "ubuntu"),
		("XDG_SESSION_TYPE", "x11"),
		("PIPEWIRE_RUNTIME_DIR", "/run/user/1000"),
		("MOONSHINE_MANAGEMENT_BUS", "unix:path=/private/bus"),
		("NOTIFY_SOCKET", "/run/systemd/notify"),
	];
	let filtered = application_environment(entries.map(|(key, value)| (key.into(), value.into())));
	assert_eq!(
		filtered,
		[
			"PATH=/custom/bin:/usr/bin",
			"LANG=it_IT.UTF-8",
			"DXVK_FRAME_RATE=60",
			"XDG_RUNTIME_DIR=/run/pyroshine-user",
		]
	);
}

#[cfg(test)]
#[test]
fn application_path_keeps_service_order_and_supports_headless_user_tools() {
	let home = tempfile::tempdir().unwrap();
	let local = home.path().join(".local/bin");
	let bin = home.path().join("bin");
	std::fs::create_dir_all(&local).unwrap();
	std::fs::create_dir_all(&bin).unwrap();
	let path = application_path(
		Some("/opt/service:/usr/bin::relative"),
		Some("/opt/user:/usr/bin"),
		Some(home.path()),
	);
	let paths: Vec<_> = std::env::split_paths(&path).collect();
	assert_eq!(
		&paths[..5],
		&[
			PathBuf::from("/opt/service"),
			PathBuf::from("/usr/bin"),
			PathBuf::from("/opt/user"),
			local.clone(),
			bin.clone(),
		]
	);
	assert!(paths.iter().all(|path| path.is_absolute()));
	let path = application_path(Some("/usr/bin"), None, Some(home.path()));
	let paths: Vec<_> = std::env::split_paths(&path).collect();
	assert_eq!(&paths[..3], &[PathBuf::from("/usr/bin"), local, bin]);
}

/// File name, in the session's audio directory, that `PIPEWIRE_REMOTE` names.
/// Nothing ever listens there (see [`make_envs`]).
const NO_PIPEWIRE_REMOTE: &str = "no-pipewire";

/// Build environment variables for the application based on the context (e.g. display, PulseAudio socket).
pub(crate) fn make_envs(
	context: &ApplicationContext,
	frame_limit: &[(String, String)],
	config_env: &BTreeMap<String, String>,
) -> Result<Vec<String>, SessionFailure> {
	let audio_dir = context.pulse_socket_path.parent().ok_or_else(|| {
		tracing::error!("Failed to get parent directory of PulseAudio socket.");
		SessionFailure::see_log("internal_error", "The audio socket path is invalid.")
	})?;
	// Build environment variables as "KEY=value" strings for systemd.
	let mut envs: Vec<String> = vec![
		format!("PULSE_SERVER=unix:{}", context.pulse_socket_path.display()),
		format!("PULSE_RUNTIME_PATH={}", audio_dir.to_string_lossy()),
		// The stream's audio server speaks only the PulseAudio protocol. Native
		// PipeWire clients ignore PULSE_SERVER and would reach the user's real
		// PipeWire through $XDG_RUNTIME_DIR, playing on the host's devices
		// instead of the stream. SDL3 (and SDL2 through sdl2-compat) and OpenAL
		// Soft prefer PipeWire; a remote that never exists makes them fall back
		// to their PulseAudio backend, as PROTON_USE_PIPEWIRE does for Proton.
		// Portal clients connect through a passed fd and are unaffected.
		format!(
			"PIPEWIRE_REMOTE={}",
			audio_dir.join(NO_PIPEWIRE_REMOTE).to_string_lossy()
		),
		format!("DISPLAY=:{}", context.xdisplay),
		format!("WAYLAND_DISPLAY={}", context.wayland_display),
		// The isolated compositor is Wayland, even when XWayland is available.
		// Applications such as input remappers use this to select their backend.
		"XDG_SESSION_TYPE=wayland".to_string(),
		// Force Proton to use winepulse.drv instead of winepipewire.drv,
		// so it respects PULSE_SERVER and routes audio through Moonshine.
		"PROTON_USE_PIPEWIRE=0".to_string(),
	];

	// Impersonate gamescope so Steam uses its external-overlay mode.
	envs.push("XDG_CURRENT_DESKTOP=gamescope".to_string());
	envs.push(format!("GAMESCOPE_WAYLAND_DISPLAY={}", context.wayland_display));
	envs.push(format!("STEAM_GAME_DISPLAY_0=:{}", context.xdisplay));
	envs.push("STEAM_GAMESCOPE_FANCY_SCALING_SUPPORT=1".to_string());
	envs.push("STEAM_GAMESCOPE_NIS_SUPPORTED=1".to_string());
	envs.push("STEAM_GAMESCOPE_VRR_SUPPORTED=1".to_string());

	if context.hdr {
		// DXVK's dxgi.dll gates HDR color space exposure on this env var.
		// Without it, both DX11 (DXVK) and DX12 (vkd3d-proton via DXVK dxgi)
		// games will not see HDR as available.
		envs.push("DXVK_HDR=1".to_string());
	}

	for (key, value) in context.extra_env.iter().chain(config_env) {
		if obsolete_presentation_environment(key, value) {
			tracing::error!(
				key,
				"Removed presentation-layer setting; remove it from the application environment"
			);
			return Err(SessionFailure::new(
				"application_environment_obsolete",
				format!("The application environment sets {key}, a removed presentation-layer setting."),
			)
			.with_hint("Remove it from the application's environment."));
		}
	}
	envs.extend(context.extra_env.iter().map(|(key, value)| format!("{key}={value}")));

	// Only this application and its children see these.
	envs.extend(frame_limit.iter().map(|(key, value)| format!("{key}={value}")));

	// The application's own variables come last: the last assignment wins, so they override
	// everything above.
	envs.extend(config_env.iter().map(|(key, value)| format!("{key}={value}")));

	Ok(envs)
}

// Upgrade validation only: these settings have no supported native equivalent.
/// Check an `env` table: a launch whose environment has an invalid name or a NUL fails, so
/// report it where the setting is entered instead.
pub fn validate_environment(env: &BTreeMap<String, String>, owner: &str) -> Result<(), String> {
	for (key, value) in env {
		let mut chars = key.chars();
		let valid_name = chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
			&& chars.all(|c| c == '_' || c.is_ascii_alphanumeric());
		if !valid_name {
			return Err(format!(
				"env of {owner}: '{key}' is not a valid variable name (letters, digits and _, not starting with a digit)"
			));
		}
		if value.contains('\0') {
			return Err(format!("env of {owner}: the value of {key} contains a NUL character"));
		}
		if obsolete_presentation_environment(key, value) {
			return Err(format!(
				"env of {owner}: {key} is a removed presentation-layer setting; remove it"
			));
		}
	}
	Ok(())
}

fn obsolete_presentation_environment(key: &str, value: &str) -> bool {
	key.starts_with("MOONSHINE_WSI_")
		|| matches!(
			key,
			"ENABLE_MOONSHINE_WSI"
				| "DISABLE_MOONSHINE_WSI"
				| "MOONSHINE_WAYLAND_DISPLAY"
				| "MOONSHINE_HDR"
				| "MOONSHINE_LIMITER_FILE"
		)
		|| (key == "VK_INSTANCE_LAYERS" && value.split(':').any(|layer| layer == "VK_LAYER_MOONSHINE_wsi"))
}

/// How the application's main process ended. The sandbox's init exits with the application's
/// status, 128 + the signal number when a signal ended it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ExitStatus {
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
	fn describe(&self) -> String {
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
	fn failed(&self) -> bool {
		match (self.code, self.signal) {
			(Some(status), _) => status != 0,
			(None, Some(_)) => true,
			(None, None) => false,
		}
	}

	/// A crash rather than an exit the application chose.
	fn crashed(&self) -> bool {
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
struct ExitReport {
	title: String,
	/// Where the application's output can be read.
	output: String,
	launched_at: Instant,
}

impl ExitReport {
	fn cause(&self, exit: &ExitStatus) -> StopCause {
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

fn spawn_exit_monitor(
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

/// Expand a configured working directory and check it before launch.
///
/// The sandbox needs an absolute path, and fails with a bare `chdir` error when the directory
/// does not exist; checking here gives a clear error.
fn resolve_working_directory(title: &str, directory: &Path) -> Result<String, SessionFailure> {
	let configured = directory.to_string_lossy();
	let invalid = |reason: String| {
		tracing::error!(directory = %configured, "{reason}");
		SessionFailure::new(
			"application_working_directory_invalid",
			format!("The working directory of \"{title}\" {reason}."),
		)
		.with_hint("Fix the application's working_directory in the Pyroshine configuration.")
	};
	let expanded =
		shellexpand::full(&configured).map_err(|e| invalid(format!("cannot be expanded ({configured}: {e})")))?;
	let path = Path::new(expanded.as_ref());
	if !path.is_absolute() {
		return Err(invalid(format!("{} is not an absolute path", path.display())));
	}
	if !path.is_dir() {
		return Err(invalid(format!(
			"{} does not exist or is not a directory",
			path.display()
		)));
	}
	path.to_str()
		.map(str::to_string)
		.ok_or_else(|| invalid(format!("{} is not valid UTF-8", path.display())))
}

#[cfg(test)]
mod tests {
	use super::ApplicationConfig;

	fn test_context() -> super::ApplicationContext {
		super::ApplicationContext {
			unit_name: "test.service".into(),
			session_name: "test".into(),
			sandbox: Default::default(),
			seat_input: None,
			pulse_socket_path: "/tmp/audio/socket".into(),
			xdisplay: 5,
			wayland_display: "wayland-pyroshine-test".into(),
			hdr: true,
			extra_env: Default::default(),
			frame_limit: None,
		}
	}

	/// An executable that exists regardless of `PATH`.
	fn absolute_executable() -> String {
		std::env::current_exe().unwrap().to_str().unwrap().to_string()
	}

	/// Review 2026-10-05 CFG-002: every configured pre/post hook can run, or the launch fails
	/// naming the stage, index and executable. An empty or unresolvable entry is never silently
	/// dropped, and arguments never reach the error.
	#[test]
	fn unresolvable_hooks_fail_with_their_position() {
		let error = super::check_hooks(
			"pre_command",
			&[
				vec![absolute_executable()],
				vec![
					"pyroshine-review-missing-hook".to_string(),
					"--secret=hunter2".to_string(),
				],
				vec!["/bin/sh".to_string(), "-c".to_string(), "exit 0".to_string()],
			],
			None,
		)
		.unwrap_err();
		assert!(
			error.starts_with("pre_command[1]: executable 'pyroshine-review-missing-hook'"),
			"{error}"
		);
		assert!(!error.contains("hunter2"), "arguments are not logged: {error}");
		for empty in [Vec::new(), vec![String::new()], vec!["  ".to_string()]] {
			let error = super::check_hooks("post_command", &[vec![absolute_executable()], empty], None).unwrap_err();
			assert_eq!(error, "post_command[1] is empty");
		}
		assert_eq!(super::check_hooks("post_command", &[], None), Ok(()));
		// The application's PATH decides.
		assert!(super::check_hooks("pre_command", &[vec!["sh".to_string()]], Some("/nonexistent")).is_err());
		assert!(super::check_hooks("pre_command", &[vec!["sh".to_string()]], Some("/usr/bin:/bin")).is_ok());
	}

	#[test]
	fn prep_commands_round_trip_and_validate_both_phases() {
		let config: ApplicationConfig = toml::from_str(
			r#"
			title = "Game"
			command = ["sh"]
			[[prep_command]]
			undo = ["sh", "-c", "true", ""]
			[[prep_command]]
			do = ["sh"]
		"#,
		)
		.unwrap();
		assert_eq!(config.prep_command.len(), 2);
		assert!(config.prep_command[0].do_command.is_empty());
		assert!(config.prep_command[1].undo.is_empty());
		assert_eq!(config.prep_command[0].undo[3], "");
		assert_eq!(
			super::check_prep_commands(&config.prep_command, Some("/usr/bin:/bin")),
			Ok(())
		);
		assert_eq!(
			toml::from_str::<ApplicationConfig>(&toml::to_string(&config).unwrap()).unwrap(),
			config
		);
		let mut invalid = config.prep_command;
		invalid[1].undo = vec!["missing-pyroshine-test-program".into(), "secret-argument".into()];
		let error = super::check_prep_commands(&invalid, Some("/usr/bin:/bin")).unwrap_err();
		assert!(error.starts_with("prep_command[1].undo:"));
		assert!(!error.contains("secret-argument"));
		invalid[1].undo = vec![" ".into()];
		assert!(super::validate_prep_commands(&invalid, "test").is_err());
		invalid[1].undo = vec!["sh".into(), "bad\0arg".into()];
		assert!(super::validate_prep_commands(&invalid, "test").is_err());
		assert!(toml::from_str::<super::PrepCommand>("elevated = true").is_err());
	}

	#[test]
	fn a_missing_program_fails_before_the_launch_unless_a_profile_has_it() {
		let mut config: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"pyroshine-no-such-program\"]").unwrap();
		let failure = super::check_commands(&config, None).unwrap_err();
		assert_eq!(failure.code, "application_not_found");
		config.profile = Some("bob".into());
		assert!(super::check_commands(&config, None).is_ok());
		config.pre_command = vec![vec![String::new()]];
		assert_eq!(
			super::check_commands(&config, None).unwrap_err().code,
			"application_hook_invalid"
		);
	}

	#[test]
	fn env_value_takes_the_last_entry() {
		let envs = [
			"PATH=/a".to_string(),
			"PATHX=/x".into(),
			"PATH=/b".into(),
			"EMPTY=".into(),
		];
		assert_eq!(super::env_value(&envs, "PATH"), Some("/b"));
		assert_eq!(super::env_value(&envs, "EMPTY"), None);
	}

	/// The sandbox tests need bubblewrap: `MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core
	/// sandbox_ -- --ignored`.
	mod sandbox {
		use std::time::Duration;

		use async_shutdown::ShutdownManager;

		use super::super::{Application, ApplicationConfig, ApplicationContext, stop_application_unit};
		use crate::session::failure::{SessionFailure, StopCauseSlot};
		use crate::session::manager::SessionShutdownReason;

		fn require_sandbox() {
			assert!(
				std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some(),
				"set MOONSHINE_TEST_SANDBOX=1"
			);
		}

		fn context(name: &str) -> ApplicationContext {
			let session_name = format!("pyroshine-test-{}-{name}", std::process::id());
			ApplicationContext {
				unit_name: format!("{session_name}.service"),
				session_name,
				sandbox: Default::default(),
				seat_input: None,
				pulse_socket_path: "/tmp/pyroshine-test-audio/native".into(),
				xdisplay: 99,
				wayland_display: "wayland-pyroshine-test".into(),
				hdr: false,
				extra_env: Default::default(),
				frame_limit: None,
			}
		}

		fn shell(title: &str, script: &str, launch_timeout_secs: u64) -> ApplicationConfig {
			ApplicationConfig {
				title: title.into(),
				command: vec!["sh".into(), "-c".into(), script.into()],
				launch_timeout_secs,
				..Default::default()
			}
		}

		async fn launch(
			name: &str,
			config: ApplicationConfig,
		) -> (
			Result<Application, SessionFailure>,
			String,
			ShutdownManager<SessionShutdownReason>,
			StopCauseSlot,
		) {
			let context = context(name);
			let unit = context.unit_name.clone();
			let stop = ShutdownManager::new();
			let cause = StopCauseSlot::default();
			let launched = Application::spawn(config, context, stop.clone(), cause.clone()).await;
			(launched, unit, stop, cause)
		}

		fn alive(pid: u32) -> bool {
			std::fs::read_to_string(format!("/proc/{pid}/stat"))
				.is_ok_and(|stat| stat.rsplit(") ").next().is_some_and(|rest| !rest.starts_with('Z')))
		}

		fn children(pid: u32) -> Vec<u32> {
			std::fs::read_dir(format!("/proc/{pid}/task"))
				.into_iter()
				.flatten()
				.filter_map(Result::ok)
				.filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
				.flat_map(|children| {
					children
						.split_whitespace()
						.filter_map(|pid| pid.parse().ok())
						.collect::<Vec<u32>>()
				})
				.collect()
		}

		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_launch_failures_and_exits_report_the_exit_status() {
			require_sandbox();
			for (name, script, expected) in [
				("exit-3", "exit 3", "exited with status 3, "),
				("immediate-success", "exit 0", "exited normally, "),
			] {
				let (launched, unit, _, _) = launch(name, shell("Test game", script, 2)).await;
				let failure = launched.err().expect(name);
				eprintln!("{name}: {failure:?}");
				assert_eq!(failure.code, "application_exited", "{name}");
				assert!(failure.message.starts_with("Test game "), "{name}: {}", failure.message);
				assert!(failure.message.contains(expected), "{name}: {}", failure.message);
				let hint = failure.hint.as_deref().unwrap();
				assert!(hint.contains("stdout = \"journal\""), "{name}");
				assert_eq!(
					hint.contains("hands off"),
					name == "immediate-success",
					"{name}: {hint}"
				);
				assert!(
					!crate::sandbox::is_running(&unit),
					"{name}: an early exit leaves nothing registered"
				);
			}

			// A program that does not exist never reaches the sandbox.
			let mut missing = shell("Missing", "", 2);
			missing.command = vec!["pyroshine-test-no-such-program".into()];
			let (launched, _, _, _) = launch("missing", missing).await;
			assert_eq!(launched.err().unwrap().code, "application_not_found");

			// An exit after the launch window reaches the exit monitor, which records the cause
			// before it stops the session.
			let mut late = shell("Late game", "sleep 1; exit 7", 0);
			late.stdout = Some("journal".into());
			late.stderr = Some("journal".into());
			let (launched, unit, stop, cause) = launch("late-exit", late).await;
			let application = launched.unwrap();
			let reason = tokio::time::timeout(Duration::from_secs(10), stop.wait_shutdown_triggered())
				.await
				.unwrap();
			assert_eq!(reason, SessionShutdownReason::ApplicationStopped);
			let recorded = cause.get().expect("the exit monitor records a cause");
			eprintln!("late exit: {recorded:?}");
			assert!(
				recorded.detail.starts_with("Late game exited with status 7, "),
				"{}",
				recorded.detail
			);
			assert!(recorded.unexpected, "an early failing exit is unexpected");
			assert_eq!(
				recorded.hint.as_deref(),
				Some("Read its output with: journalctl -t 'Late game' -e")
			);
			drop(application);
			stop_application_unit(&unit).await.unwrap();

			// A crash after launch is unexpected and names the signal.
			let (launched, unit, stop, cause) = launch("crash", shell("Crashing game", "exec sleep 60", 0)).await;
			let application = launched.unwrap();
			let init = crate::sandbox::init_pid(&unit).unwrap();
			// The init starts the sandbox's own user manager first, then the game.
			let mut game = None;
			for _ in 0..50 {
				game = children(init).into_iter().find(|pid| {
					std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "sleep")
				});
				if game.is_some() {
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			let game = game.expect("the game runs");
			// SAFETY: plain syscall.
			assert_eq!(unsafe { libc::kill(game as i32, libc::SIGSEGV) }, 0);
			tokio::time::timeout(Duration::from_secs(30), stop.wait_shutdown_triggered())
				.await
				.unwrap();
			let recorded = cause.get().unwrap();
			eprintln!("crash: {recorded:?}");
			assert!(recorded.detail.contains("SIGSEGV"), "{}", recorded.detail);
			assert!(recorded.unexpected);
			drop(application);
			stop_application_unit(&unit).await.unwrap();
		}

		/// A natural exit keeps the session alive until Undo and legacy post have completed.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn natural_exit_waits_for_host_cleanup_before_session_shutdown() {
			require_sandbox();
			let directory = tempfile::tempdir().unwrap();
			let mut config = shell("Cleanup barrier", "while [ ! -f game-exit ]; do sleep 0.02; done", 0);
			config.working_directory = Some(directory.path().to_path_buf());
			config.prep_command = vec![super::super::PrepCommand {
				do_command: vec![],
				undo: vec![
					"sh".into(),
					"-c".into(),
					"touch entered; while [ ! -f release ]; do sleep 0.02; done".into(),
				],
			}];
			config.post_command = vec![vec!["sh".into(), "-c".into(), "touch post".into()]];
			let (launched, unit, stop, _) = launch("natural-cleanup", config).await;
			let application = launched.unwrap();
			std::fs::write(directory.path().join("game-exit"), "").unwrap();
			let entered = tokio::time::timeout(Duration::from_secs(10), async {
				while !directory.path().join("entered").exists() {
					tokio::time::sleep(Duration::from_millis(10)).await;
				}
			})
			.await;
			let stopped_early = tokio::time::timeout(Duration::from_millis(100), stop.wait_shutdown_triggered())
				.await
				.is_ok();
			// Release before assertions, even when the regression reproduces.
			std::fs::write(directory.path().join("release"), "").unwrap();
			entered.unwrap();
			assert!(!stopped_early);
			assert_eq!(
				tokio::time::timeout(Duration::from_secs(10), stop.wait_shutdown_triggered())
					.await
					.unwrap(),
				SessionShutdownReason::ApplicationStopped
			);
			assert!(directory.path().join("post").exists());
			drop(application);
			stop_application_unit(&unit).await.unwrap();
		}

		/// Stopping the sandbox ends every process in it, also ones that ignore SIGTERM and ones
		/// that went to the background, within the stop deadline.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_stop_establishes_termination() {
			require_sandbox();
			let script = "trap '' TERM; sleep 300 & exec sleep 300";
			let (launched, unit, _, _) = launch("stop", shell("Stubborn game", script, 0)).await;
			let application = launched.unwrap();
			let init = crate::sandbox::init_pid(&unit).unwrap();
			let mut pids = vec![init];
			let sleeping = |pids: &[u32]| {
				pids.iter()
					.filter(|pid| {
						std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "sleep")
					})
					.count()
			};
			for _ in 0..50 {
				pids = super::super::sandbox_pids(&unit);
				if sleeping(&pids) >= 2 {
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			assert!(pids.contains(&init), "{pids:?}");
			assert_eq!(sleeping(&pids), 2, "the game and its background child: {pids:?}");
			drop(application);
			let started = std::time::Instant::now();
			tokio::time::timeout(super::super::APPLICATION_STOP_DEADLINE, stop_application_unit(&unit))
				.await
				.expect("the stop is bounded")
				.expect("the stop establishes termination");
			eprintln!("stopped in {:?}", started.elapsed());
			assert!(pids.iter().all(|&pid| !alive(pid)), "every process is gone: {pids:?}");
			assert!(!crate::sandbox::is_running(&unit));
			// Idempotent.
			stop_application_unit(&unit).await.unwrap();
		}

		/// The application, and its pre and post commands, start in the configured working
		/// directory.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_working_directory_reaches_the_application_and_its_hooks() {
			require_sandbox();
			let directory = tempfile::tempdir().unwrap();
			let resolved = super::super::resolve_working_directory("Game", directory.path()).unwrap();
			let mut config = shell("Game", "pwd > main.txt; exec sleep 30", 0);
			config.working_directory = Some(directory.path().to_path_buf());
			let hook = |file: &str| vec!["sh".to_string(), "-c".to_string(), format!("pwd > {file}")];
			config.pre_command = vec![hook("pre.txt")];
			config.post_command = vec![hook("post.txt")];
			config.prep_command = vec![super::super::PrepCommand {
				do_command: hook("do.txt"),
				undo: hook("undo.txt"),
			}];
			let (launched, unit, _, _) = launch("working-directory", config).await;
			let application = launched.unwrap();
			let wait_for = |file: &str| {
				let path = directory.path().join(file);
				async move {
					for _ in 0..100 {
						if std::fs::read_to_string(&path).is_ok_and(|text| text.ends_with('\n')) {
							return std::fs::read_to_string(&path).unwrap();
						}
						tokio::time::sleep(Duration::from_millis(100)).await;
					}
					panic!("{} was not written", path.display());
				}
			};
			let main = wait_for("main.txt").await;
			drop(application);
			stop_application_unit(&unit).await.unwrap();
			let post = std::fs::read_to_string(directory.path().join("post.txt"))
				.expect("successful stop includes the post command");
			for (file, written) in [
				(
					"pre.txt",
					std::fs::read_to_string(directory.path().join("pre.txt")).unwrap(),
				),
				(
					"do.txt",
					std::fs::read_to_string(directory.path().join("do.txt")).unwrap(),
				),
				("main.txt", main),
				(
					"undo.txt",
					std::fs::read_to_string(directory.path().join("undo.txt")).unwrap(),
				),
				("post.txt", post),
			] {
				assert_eq!(written.trim(), resolved, "{file}");
			}
		}
	}

	#[test]
	fn exit_status_descriptions() {
		use super::{ExitOutcome, ExitStatus};
		use std::os::unix::process::ExitStatusExt;
		let status = |raw: i32| ExitStatus::from(&ExitOutcome::Status(std::process::ExitStatus::from_raw(raw)));
		// Raw wait statuses: an exit status in the second byte, a signal in the first.
		let clean = status(0);
		assert_eq!(clean.describe(), "exited normally");
		assert!(!clean.failed() && !clean.crashed());
		let failed = status(2 << 8);
		assert_eq!(failed.describe(), "exited with status 2");
		assert!(failed.failed() && !failed.crashed());
		// The init reports a signal as 128 + its number.
		let segv = status((128 + libc::SIGSEGV) << 8);
		assert_eq!(segv.describe(), "crashed (SIGSEGV)");
		assert!(segv.crashed());
		let killed = status((128 + libc::SIGKILL) << 8);
		assert_eq!(killed.describe(), "was killed by SIGKILL");
		assert!(killed.crashed(), "SIGKILL from outside Pyroshine's stop is a crash");
		assert!(!status((128 + libc::SIGTERM) << 8).crashed());
		assert!(status(127 << 8).describe().contains("not found"));
		assert!(status(125 << 8).describe().contains("sandbox"));
		// bwrap itself killed by a signal.
		assert_eq!(status(libc::SIGKILL).describe(), "was killed by SIGKILL");
		assert_eq!(
			ExitStatus::from(&ExitOutcome::Unknown("gone".into())).describe(),
			"exited"
		);
	}

	#[test]
	fn output_hints_follow_the_configured_destination() {
		assert!(super::output_hint("Game", &None, &None).starts_with("Its output is discarded"));
		assert_eq!(
			super::output_hint("Game", &None, &Some("journal".into())),
			"Read its output with: journalctl -t 'Game' -e"
		);
		assert_eq!(
			super::output_hint("It's", &Some("journal".into()), &None),
			"Read its output with: journalctl -t 'It'\\''s' -e"
		);
		assert_eq!(
			super::output_hint("Game", &Some("append:/tmp/game.log".into()), &None),
			"Its output is in /tmp/game.log."
		);
		assert_eq!(
			super::output_hint("Game", &Some("inherit".into()), &None),
			"Its output is in Pyroshine's log."
		);
	}

	#[test]
	fn profile_and_host_gamepads_are_optional() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert_eq!((unset.profile.as_deref(), unset.host_gamepads), (None, false));
		let set: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"g\"]\nprofile = \"bob\"\nhost_gamepads = true").unwrap();
		assert_eq!((set.profile.as_deref(), set.host_gamepads), (Some("bob"), true));
		let written = toml::to_string(&unset).unwrap();
		assert!(
			!written.contains("profile") && !written.contains("host_gamepads"),
			"{written}"
		);
	}

	#[test]
	fn application_pids_are_empty_without_a_sandbox() {
		assert!(super::application_pids().is_empty());
	}

	#[test]
	fn launch_environment_exposes_real_displays_without_presentation_injection() {
		let context = test_context();
		let env = super::make_envs(&context, &[], &Default::default()).unwrap();
		// Disabled limiting adds nothing.
		assert!(
			!env.iter()
				.any(|e| e.starts_with("DXVK_FRAME_RATE") || e.starts_with("MANGOHUD"))
		);
		let limited = super::make_envs(
			&context,
			&[("DXVK_FRAME_RATE".into(), "60".into())],
			&Default::default(),
		)
		.unwrap();
		assert_eq!(limited.len(), env.len() + 1);
		assert_eq!(limited.last().unwrap(), "DXVK_FRAME_RATE=60");
		assert!(env.contains(&"DISPLAY=:5".into()));
		assert!(env.contains(&"WAYLAND_DISPLAY=wayland-pyroshine-test".into()));
		assert!(env.contains(&"XDG_SESSION_TYPE=wayland".into()));
		// Audio reaches only the stream's server: PulseAudio clients by
		// PULSE_SERVER, native PipeWire clients by a remote that never exists
		// (they fall back to PulseAudio) instead of the user's PipeWire.
		assert!(env.contains(&"PULSE_SERVER=unix:/tmp/audio/socket".into()));
		assert!(env.contains(&"PIPEWIRE_REMOTE=/tmp/audio/no-pipewire".into()));
		assert!(env.iter().all(|e| !super::obsolete_presentation_environment(
			e.split('=').next().unwrap(),
			e.split_once('=').unwrap().1
		)));
		let configured = std::collections::BTreeMap::from([
			("DISPLAY".to_string(), ":9".to_string()),
			("DXVK_FRAME_RATE".to_string(), "30".to_string()),
		]);
		let overridden = super::make_envs(&context, &[("DXVK_FRAME_RATE".into(), "60".into())], &configured).unwrap();
		// The last assignment wins, so the application's own values win.
		assert_eq!(
			&overridden[overridden.len() - 2..],
			["DISPLAY=:9", "DXVK_FRAME_RATE=30"]
		);
		let obsolete_configured =
			std::collections::BTreeMap::from([("ENABLE_MOONSHINE_WSI".to_string(), "1".to_string())]);
		assert!(super::make_envs(&context, &[], &obsolete_configured).is_err());
		let mut obsolete = context;
		obsolete.extra_env.insert("ENABLE_MOONSHINE_WSI".into(), "1".into());
		assert!(super::make_envs(&obsolete, &[], &Default::default()).is_err());
		assert!(super::obsolete_presentation_environment(
			"MOONSHINE_WSI_DISABLE_BYPASS",
			"1"
		));
		assert!(super::obsolete_presentation_environment(
			"VK_INSTANCE_LAYERS",
			"VK_LAYER_MESA_device_select:VK_LAYER_MOONSHINE_wsi"
		));
	}

	#[test]
	fn configured_launch_variables_keep_exact_name_precedence() {
		let mut context = test_context();
		context.extra_env.extend([
			("MOONSHINE_CLIENT_FRAMERATE".into(), "120".into()),
			("MOONSHINE_CLIENT_FPS".into(), "120".into()),
			("SUNSHINE_CLIENT_FPS".into(), "120".into()),
		]);
		let configured =
			std::collections::BTreeMap::from([("MOONSHINE_CLIENT_FRAMERATE".to_string(), "60".to_string())]);
		let env = super::make_envs(&context, &[], &configured).unwrap();
		let effective: std::collections::BTreeMap<_, _> =
			env.iter().filter_map(|entry| entry.split_once('=')).collect();
		assert_eq!(effective["MOONSHINE_CLIENT_FRAMERATE"], "60");
		assert_eq!(effective["MOONSHINE_CLIENT_FPS"], "120");
		assert_eq!(effective["SUNSHINE_CLIENT_FPS"], "120");
	}

	#[test]
	fn working_directory_is_optional() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert_eq!(unset.working_directory, None);
		let set: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"g\"]\nworking_directory = \"~/Games/Game\"").unwrap();
		assert_eq!(set.working_directory, Some(std::path::PathBuf::from("~/Games/Game")));
	}

	#[test]
	fn working_directory_is_expanded_and_checked() {
		use super::resolve_working_directory as resolve;
		use std::path::Path;
		let tempdir = tempfile::tempdir().unwrap();
		let directory = tempdir.path().to_str().unwrap();
		assert_eq!(resolve("Game", tempdir.path()).unwrap(), directory);

		let home = dirs::home_dir().unwrap();
		assert_eq!(resolve("Game", Path::new("~")).unwrap(), home.to_str().unwrap());

		let relative = resolve("Game", Path::new("relative/directory")).unwrap_err();
		assert_eq!(relative.code, "application_working_directory_invalid");
		assert!(relative.message.contains("\"Game\""), "{}", relative.message);
		assert!(resolve("Game", &tempdir.path().join("missing")).is_err());
		let file = tempdir.path().join("file");
		std::fs::write(&file, b"").unwrap();
		assert!(resolve("Game", &file).is_err());
	}

	#[test]
	fn application_env_names_are_validated() {
		use std::collections::BTreeMap;
		let check = |key: &str, value: &str| {
			super::validate_environment(&BTreeMap::from([(key.to_string(), value.to_string())]), "test")
		};
		assert!(check("COSMIC_BACKEND", "winit").is_ok());
		assert!(check("_x1", "").is_ok());
		for invalid in ["", "1ABC", "A-B", "A=B", "A B"] {
			assert!(check(invalid, "1").is_err(), "{invalid:?}");
		}
		assert!(check("A", "a\0b").is_err());
		assert!(check("ENABLE_MOONSHINE_WSI", "1").is_err());
	}

	#[test]
	fn application_env_is_read_from_toml() {
		let config: ApplicationConfig = toml::from_str(
			r#"
title = "COSMIC"
command = ["/usr/bin/start-cosmic"]
env = { COSMIC_BACKEND = "winit" }
"#,
		)
		.unwrap();
		assert_eq!(config.env.get("COSMIC_BACKEND").map(String::as_str), Some("winit"));
	}

	#[test]
	fn application_output_scale_is_optional_and_deserializes() {
		let unscaled: ApplicationConfig = toml::from_str(
			r#"
title = "Example"
command = ["example"]
"#,
		)
		.unwrap();
		assert_eq!(unscaled.output_scale, None);

		let scaled: ApplicationConfig = toml::from_str(
			r#"
title = "Example"
command = ["example"]
output_scale = 1.5
"#,
		)
		.unwrap();
		assert_eq!(scaled.output_scale, Some(1.5));
	}
}
