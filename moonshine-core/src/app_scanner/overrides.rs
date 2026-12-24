//! Persistent, sparse overrides of discovered applications. The discovery cache
//! and identity store never contain these settings: they are applied to a clone
//! of the winning catalog entry on each reconciliation.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::ScannerKind;
use crate::session::application::{
	ApplicationConfig, PrepCommand, ScreenSize, SessionMode, StreamLimits, validate_environment, validate_prep_commands,
};
use crate::session::frame_limit::{FrameLimitMethod, FrameLimitMode, FrameLimitOverride};
use crate::session::stream::control::input::{
	gamepad::{GamepadEmulation, MotionProfile, PlayStationFallback, SonyTransport, XboxFallback},
	touchpad::{GamepadOverride, TouchpadGesture, TouchpadMode, TouchpadToggle},
};

/// How a per-application hook list combines with the scanner's list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
	#[default]
	Inherit,
	Append,
	Replace,
}

impl HookMode {
	fn is_inherit(&self) -> bool {
		*self == Self::Inherit
	}

	fn apply<T: Clone>(self, inherited: &mut Vec<T>, own: &[T], reverse: bool) {
		match self {
			Self::Inherit => {},
			Self::Replace => *inherited = own.to_vec(),
			Self::Append if reverse => drop(inherited.splice(..0, own.iter().cloned())),
			Self::Append => inherited.extend_from_slice(own),
		}
	}
}

/// Optional settings that can explicitly be cleared instead of inherited.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClearField {
	WorkingDirectory,
	Boxart,
	OutputScale,
	Stdout,
	Stderr,
	Profile,
	FrameLimitMode,
	FrameLimitFps,
	FrameLimitMethod,
}

/// One `[[application_override]]`, keyed by the exact discovered catalog key.
/// Missing scalar fields inherit; `clear` removes an optional inherited value.
/// Unknown fields are rejected so a misspelled override cannot silently do nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationOverride {
	pub key: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mode: Option<SessionMode>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub working_directory: Option<PathBuf>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub boxart: Option<PathBuf>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub output_scale: Option<f64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub launch_timeout_secs: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub host_gamepads: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub frame_limit_mode: Option<FrameLimitMode>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub frame_limit_fps: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub frame_limit_method: Option<FrameLimitMethod>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_bitrate_kbps: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_size: Option<ScreenSize>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_max_fps: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_sdr_only: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) gamepad_emulation: Option<GamepadEmulation>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) gamepad_sony_transport: Option<SonyTransport>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) gamepad_xbox_fallback: Option<XboxFallback>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) gamepad_playstation_fallback: Option<PlayStationFallback>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) gamepad_motion_profile: Option<MotionProfile>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_mode: Option<TouchpadMode>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_options_switch: Option<TouchpadToggle>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_scroll: Option<TouchpadGesture>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_sensitivity: Option<u16>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_tap: Option<TouchpadGesture>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_press: Option<TouchpadGesture>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_two_finger: Option<TouchpadGesture>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) touchpad_corner: Option<TouchpadGesture>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub clear: Vec<ClearField>,
	#[serde(default, skip_serializing_if = "HookMode::is_inherit")]
	pub pre_command_mode: HookMode,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,
	#[serde(default, skip_serializing_if = "HookMode::is_inherit")]
	pub post_command_mode: HookMode,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,
	#[serde(default, skip_serializing_if = "HookMode::is_inherit")]
	pub prep_command_mode: HookMode,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub prep_command: Vec<PrepCommand>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub env: BTreeMap<String, String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub env_remove: Vec<String>,
}

impl ApplicationOverride {
	fn stream_limits(&self) -> StreamLimits {
		StreamLimits {
			stream_max_bitrate_kbps: self.stream_max_bitrate_kbps,
			stream_max_size: self.stream_max_size,
			stream_max_fps: self.stream_max_fps,
			stream_sdr_only: self.stream_sdr_only.unwrap_or_default(),
		}
	}

	fn gamepad(&self) -> GamepadOverride {
		GamepadOverride {
			gamepad_emulation: self.gamepad_emulation,
			gamepad_sony_transport: self.gamepad_sony_transport,
			gamepad_xbox_fallback: self.gamepad_xbox_fallback,
			gamepad_playstation_fallback: self.gamepad_playstation_fallback,
			gamepad_motion_profile: self.gamepad_motion_profile,
			touchpad_mode: self.touchpad_mode,
			touchpad_options_switch: self.touchpad_options_switch,
			touchpad_scroll: self.touchpad_scroll,
			touchpad_sensitivity: self.touchpad_sensitivity,
			touchpad_tap: self.touchpad_tap,
			touchpad_press: self.touchpad_press,
			touchpad_two_finger: self.touchpad_two_finger,
			touchpad_corner: self.touchpad_corner,
		}
	}

	pub(crate) fn validate(&self) -> Result<(), String> {
		let owner = format!("application_override '{}'", self.key);
		let fail = |reason: &str| format!("{owner}: {reason}");
		let kinds = [
			ScannerKind::Steam,
			ScannerKind::Lutris,
			ScannerKind::Heroic,
			ScannerKind::Epic,
			ScannerKind::Bottles,
			ScannerKind::Faugus,
			ScannerKind::Desktop,
		];
		if !self.key.split_once(':').is_some_and(|(source, id)| {
			kinds.iter().any(|kind| kind.id() == source) && !id.trim().is_empty() && !id.contains('\0')
		}) {
			return Err(fail(
				"key must be a discovered catalog key, such as lutris:petit-planet",
			));
		}
		let mut cleared = HashSet::new();
		for field in &self.clear {
			if !cleared.insert(*field) {
				return Err(fail("duplicate field in clear"));
			}
			let set = match field {
				ClearField::WorkingDirectory => self.working_directory.is_some(),
				ClearField::Boxart => self.boxart.is_some(),
				ClearField::OutputScale => self.output_scale.is_some(),
				ClearField::Stdout => self.stdout.is_some(),
				ClearField::Stderr => self.stderr.is_some(),
				ClearField::Profile => self.profile.is_some(),
				ClearField::FrameLimitMode => self.frame_limit_mode.is_some(),
				ClearField::FrameLimitFps => self.frame_limit_fps.is_some(),
				ClearField::FrameLimitMethod => self.frame_limit_method.is_some(),
			};
			if set {
				return Err(fail("a field cannot be set and cleared at the same time"));
			}
		}
		if self
			.title
			.as_ref()
			.is_some_and(|title| title.trim().is_empty() || title.contains('\0'))
		{
			return Err(fail("title must not be empty or contain NUL"));
		}
		// An explicit empty command is valid only for Desktop Mode, which ignores it.
		if let Some(command) = &self.command
			&& !(command.is_empty() && self.mode == Some(SessionMode::Desktop))
		{
			validate_argv(command, "command", &owner)?;
		}
		if self.output_scale.is_some_and(|scale| !(0.25..=8.0).contains(&scale)) {
			return Err(fail("output_scale must be between 0.25 and 8"));
		}
		if self.launch_timeout_secs.is_some_and(|secs| secs > 3600) {
			return Err(fail("launch_timeout_secs must be between 0 and 3600"));
		}
		FrameLimitOverride {
			frame_limit_mode: self.frame_limit_mode,
			frame_limit_fps: self.frame_limit_fps,
			frame_limit_method: self.frame_limit_method,
		}
		.validate(&owner)?;
		self.stream_limits().validate(&owner)?;
		self.gamepad().validate(&owner)?;
		if let Some(profile) = &self.profile {
			crate::sandbox::profiles::validate_name(profile).map_err(|e| format!("profile of {owner}: {e}"))?;
		}
		for (name, mode, empty) in [
			("pre_command", self.pre_command_mode, self.pre_command.is_empty()),
			("post_command", self.post_command_mode, self.post_command.is_empty()),
			("prep_command", self.prep_command_mode, self.prep_command.is_empty()),
		] {
			if mode == HookMode::Inherit && !empty {
				return Err(format!("{owner}: {name} requires append or replace mode"));
			}
		}
		for (name, commands) in [("pre_command", &self.pre_command), ("post_command", &self.post_command)] {
			for command in commands {
				validate_argv(command, name, &owner)?;
			}
		}
		validate_prep_commands(&self.prep_command, &owner)?;
		validate_environment(&self.env, &owner)?;
		let mut removed = HashSet::new();
		for name in &self.env_remove {
			let mut chars = name.chars();
			if !chars.next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
				|| !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
			{
				return Err(fail("env_remove contains an invalid variable name"));
			}
			if self.env.contains_key(name) || !removed.insert(name) {
				return Err(fail("env_remove contains a duplicate or a variable also set in env"));
			}
		}
		Ok(())
	}

	/// Apply to the discovered values, never to the scanner's cache. The
	/// caller handles explicit artwork changes together with its provenance.
	pub(crate) fn apply(&self, app: &mut ApplicationConfig) {
		if let Some(value) = &self.title {
			app.title = value.clone();
		}
		if let Some(value) = &self.mode {
			app.mode = *value;
		}
		if let Some(value) = &self.command {
			app.command = value.clone();
		}
		if self.clear.contains(&ClearField::WorkingDirectory) {
			app.working_directory = None;
		} else if let Some(value) = &self.working_directory {
			app.working_directory = Some(value.clone());
		}
		if self.clear.contains(&ClearField::Boxart) {
			app.boxart = None;
		} else if let Some(value) = &self.boxart {
			app.boxart = Some(value.clone());
		}
		if self.clear.contains(&ClearField::OutputScale) {
			app.output_scale = None;
		} else if let Some(value) = &self.output_scale {
			app.output_scale = Some(*value);
		}
		if self.clear.contains(&ClearField::Stdout) {
			app.stdout = None;
		} else if let Some(value) = &self.stdout {
			app.stdout = Some(value.clone());
		}
		if self.clear.contains(&ClearField::Stderr) {
			app.stderr = None;
		} else if let Some(value) = &self.stderr {
			app.stderr = Some(value.clone());
		}
		if let Some(value) = &self.launch_timeout_secs {
			app.launch_timeout_secs = *value;
		}
		if self.clear.contains(&ClearField::Profile) {
			app.profile = None;
		} else if let Some(value) = &self.profile {
			app.profile = Some(value.clone());
		}
		if let Some(value) = &self.host_gamepads {
			app.host_gamepads = *value;
		}
		// Scanners set none.
		app.stream_limits = self.stream_limits();
		app.gamepad = self.gamepad();
		if self.clear.contains(&ClearField::FrameLimitMode) {
			app.frame_limit.frame_limit_mode = None;
		} else if let Some(value) = &self.frame_limit_mode {
			app.frame_limit.frame_limit_mode = Some(*value);
		}
		if self.clear.contains(&ClearField::FrameLimitFps) {
			app.frame_limit.frame_limit_fps = None;
		} else if let Some(value) = &self.frame_limit_fps {
			app.frame_limit.frame_limit_fps = Some(*value);
		}
		if self.clear.contains(&ClearField::FrameLimitMethod) {
			app.frame_limit.frame_limit_method = None;
		} else if let Some(value) = &self.frame_limit_method {
			app.frame_limit.frame_limit_method = Some(*value);
		}
		self.pre_command_mode
			.apply(&mut app.pre_command, &self.pre_command, false);
		self.post_command_mode
			.apply(&mut app.post_command, &self.post_command, true);
		self.prep_command_mode
			.apply(&mut app.prep_command, &self.prep_command, false);
		for name in &self.env_remove {
			app.env.remove(name);
		}
		app.env.extend(self.env.clone());
	}
}

fn validate_argv(argv: &[String], name: &str, owner: &str) -> Result<(), String> {
	if argv.first().is_none_or(|program| program.trim().is_empty()) || argv.iter().any(|arg| arg.contains('\0')) {
		return Err(format!("{owner}: {name} needs an executable and arguments without NUL"));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(text: &str) -> ApplicationOverride {
		let item: ApplicationOverride = toml::from_str(text).unwrap();
		item.validate().unwrap();
		item
	}

	#[test]
	fn sparse_override_preserves_inheritance_and_explicit_false_zero_and_clear() {
		let mut app = ApplicationConfig {
			title: "Original".into(),
			command: vec!["launcher".into(), "game".into()],
			working_directory: Some("/games".into()),
			boxart: Some("/art.png".into()),
			output_scale: Some(2.0),
			stdout: Some("journal".into()),
			stderr: Some("journal".into()),
			launch_timeout_secs: 5,
			profile: Some("scanner".into()),
			host_gamepads: true,
			frame_limit: FrameLimitOverride {
				frame_limit_mode: Some(FrameLimitMode::Stream),
				frame_limit_fps: Some(90),
				frame_limit_method: Some(FrameLimitMethod::Mangohud),
			},
			..Default::default()
		};
		let original = app.clone();
		parse(r#"key = "lutris:game""#).apply(&mut app);
		assert_eq!(app, original);
		let settings = parse(
			r#"
key = "lutris:game"
title = "New title"
mode = "game"
command = ["custom", "", "argument"]
working_directory = "/new"
output_scale = 1.25
stderr = "null"
host_gamepads = false
launch_timeout_secs = 0
frame_limit_mode = "off"
frame_limit_method = "proton"
clear = ["profile", "boxart", "stdout", "frame_limit_fps"]
"#,
		);
		settings.apply(&mut app);
		assert_eq!(app.title, "New title");
		assert_eq!(app.command, ["custom", "", "argument"]);
		assert_eq!(app.mode, SessionMode::Game);
		assert_eq!(app.working_directory, Some("/new".into()));
		assert_eq!(app.output_scale, Some(1.25));
		assert_eq!(app.stderr.as_deref(), Some("null"));
		assert!(!app.host_gamepads);
		assert_eq!(app.launch_timeout_secs, 0);
		assert_eq!(app.frame_limit.frame_limit_mode, Some(FrameLimitMode::Off));
		assert_eq!(app.frame_limit.frame_limit_method, Some(FrameLimitMethod::Proton));
		assert_eq!(app.frame_limit.frame_limit_fps, None);
		assert_eq!(app.profile, None);
		assert_eq!(app.boxart, None);
		assert_eq!(app.stdout, None);
		let roundtrip: ApplicationOverride = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
		assert_eq!(settings, roundtrip);
	}

	#[test]
	fn hooks_append_in_lifecycle_order_replace_empty_and_merge_environment() {
		let pair = |name: &str| PrepCommand {
			do_command: vec![format!("{name}-do")],
			undo: vec![format!("{name}-undo")],
		};
		let mut app = ApplicationConfig {
			pre_command: vec![vec!["scanner-pre".into()]],
			post_command: vec![vec!["scanner-post".into()]],
			prep_command: vec![pair("scanner")],
			env: BTreeMap::from([
				("KEEP".into(), "scanner".into()),
				("REMOVE".into(), "old".into()),
				("SET".into(), "old".into()),
			]),
			..Default::default()
		};
		let settings = parse(
			r#"
key = "lutris:game"
pre_command_mode = "append"
pre_command = [["app-pre"]]
post_command_mode = "append"
post_command = [["app-post"]]
prep_command_mode = "append"
prep_command = [{ do = ["app-do"], undo = ["app-undo"] }]
env_remove = ["REMOVE"]
env = { SET = "", NEW = "app" }
"#,
		);
		settings.apply(&mut app);
		assert_eq!(app.pre_command, vec![vec!["scanner-pre"], vec!["app-pre"]]);
		assert_eq!(app.post_command, vec![vec!["app-post"], vec!["scanner-post"]]);
		assert_eq!(app.prep_command, vec![pair("scanner"), pair("app")]);
		assert_eq!(
			app.env,
			BTreeMap::from([
				("KEEP".into(), "scanner".into()),
				("SET".into(), String::new()),
				("NEW".into(), "app".into()),
			])
		);
		let replace = parse(
			r#"
key = "lutris:game"
pre_command_mode = "replace"
post_command_mode = "replace"
prep_command_mode = "replace"
"#,
		);
		replace.apply(&mut app);
		assert!(app.pre_command.is_empty() && app.post_command.is_empty() && app.prep_command.is_empty());
		let roundtrip: ApplicationOverride = toml::from_str(&toml::to_string(&replace).unwrap()).unwrap();
		assert_eq!(replace, roundtrip);
	}

	#[test]
	fn rejects_invalid_overrides_without_requiring_the_game_to_be_installed() {
		for settings in [
			"key = 'manual:0'",
			"key = 'lutris:'",
			"key = 'unknown:game'",
			"key = 'lutris:game'\nclear = ['profile']\nprofile = 'abc'",
			"key = 'lutris:game'\nclear = ['profile', 'profile']",
			"key = 'lutris:game'\npre_command = [['true']]",
			"key = 'lutris:game'\ncommand = []",
			"key = 'lutris:game'\nframe_limit_fps = 0",
			"key = 'lutris:game'\noutput_scale = 0.0",
			"key = 'lutris:game'\nenv_remove = ['INVALID=NAME']",
			"key = 'lutris:game'\nenv_remove = ['VAR']\nenv = {VAR = 'value'}",
			"key = 'lutris:game'\nunknown = 1",
		] {
			assert!(
				toml::from_str::<ApplicationOverride>(settings).map_or(true, |item| item.validate().is_err()),
				"{settings}"
			);
		}
		for kind in ["steam", "lutris", "heroic", "epic", "bottles", "faugus", "desktop"] {
			parse(&format!("key = '{kind}:absent:game'"));
		}
		let config: crate::config::Config = toml::from_str(
			r#"
[[application_override]]
key = "lutris:game"
[[application_override]]
key = "lutris:game"
"#,
		)
		.unwrap();
		assert!(
			config
				.validate()
				.unwrap_err()
				.contains("duplicate application_override key")
		);
	}
}
