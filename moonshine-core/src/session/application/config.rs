//! The configuration of one application, and the checks on it.

use crate::session::failure::SessionFailure;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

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
	#[serde(skip_serializing_if = "Option::is_none")]
	pub working_directory: Option<PathBuf>,

	/// Optional scale advertised by the compositor for this application's output.
	/// The stream resolution remains the physical framebuffer size.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub output_scale: Option<f64>,

	/// Commands to run before launching the application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,

	/// Commands to run after the streaming session ends.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,

	/// Paired preparation and rollback commands. Do follows the pre list;
	/// Undo of completed pairs precedes the post list, in reverse order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub prep_command: Vec<PrepCommand>,

	/// Where the application's output goes, with systemd's `StandardOutput` names: `null` (the
	/// default), `journal`, `inherit` (Pyroshine's own output), `file:<path>`, `append:<path>`
	/// or `truncate:<path>`. The pre and post commands write there too.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// Where the application's error output goes, with the same values as `stdout`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds after the launch in which an exit counts as a failed launch.
	#[serde(default = "default_launch_timeout")]
	pub launch_timeout_secs: u64,

	/// Overrides of `[frame_limit]` (`frame_limit_mode`, `frame_limit_fps`,
	/// `frame_limit_method`).
	#[serde(flatten)]
	pub frame_limit: crate::session::frame_limit::FrameLimitOverride,

	#[serde(flatten)]
	pub auto_hdr: crate::session::auto_hdr::AutoHdrConfig,

	/// Discovered Windows executable for Automatic Auto HDR window identification.
	#[serde(skip)]
	pub auto_hdr_game_executable: Option<String>,

	/// Controller settings resolved when a new session starts.
	#[serde(flatten)]
	pub gamepad: crate::session::stream::control::GamepadOverride,

	/// Extra environment variables for the application. They override the
	/// variables Pyroshine sets, such as `DISPLAY`.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub env: BTreeMap<String, String>,

	/// A profile, by id: the application runs with a home folder of its own
	/// (`~/.local/share/moonshine/profiles/<name>`) and a private `/tmp`, so for example Steam
	/// in the stream can use another account than Steam on the desktop.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,

	/// Whether the application also gets the computer's own controllers, besides the stream's
	/// gamepads. Off by default.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub host_gamepads: bool,
}

impl ApplicationConfig {
	pub(crate) fn apply_gamepad_settings(&self, gamepad: &mut crate::session::stream::control::GamepadConfig) {
		use crate::session::stream::control::{TouchpadMode, TouchpadToggle};

		self.gamepad.apply(gamepad);
		// The desktop can already turn native controller contacts into pointer events.
		if self.mode == SessionMode::Desktop {
			gamepad.touchpad.touchpad_mode = TouchpadMode::Native;
			gamepad.touchpad.touchpad_options_switch = TouchpadToggle::Disabled;
		}
	}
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
			auto_hdr: Default::default(),
			auto_hdr_game_executable: None,
			gamepad: Default::default(),
			env: BTreeMap::new(),
			profile: None,
			host_gamepads: false,
		}
	}
}

/// Find `program` as the launch would: a path as it is, a name in `path` (`PATH`).
fn resolve_program(program: &str, path: Option<&str>) -> Result<PathBuf, which::Error> {
	let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
	which::which_in(program, path.or(std::env::var("PATH").ok().as_deref()), cwd)
}

/// Check every pre and post command, in order: each must name a program that can be found.
/// Fails on the first that is empty or cannot be resolved, naming the stage, its index and the
/// program. Arguments are never in the error: users may keep secrets in them.
pub(super) fn check_hooks(stage: &str, commands: &[Vec<String>], path: Option<&str>) -> Result<(), String> {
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

pub(super) fn check_prep_commands(commands: &[PrepCommand], path: Option<&str>) -> Result<(), String> {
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
pub(super) fn check_commands(config: &ApplicationConfig, path: Option<&str>) -> Result<(), SessionFailure> {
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

pub(super) fn obsolete_presentation_environment(key: &str, value: &str) -> bool {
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
