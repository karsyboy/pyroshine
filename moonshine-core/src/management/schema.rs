//! Description of every user-editable `config.toml` setting for the desktop
//! configuration editor.
//!
//! The schema lives next to the typed configuration it describes. Choice
//! values are serialized from the Rust enums themselves, and the tests require
//! the schema to cover exactly the settings that `Config` serializes, so a
//! new setting cannot be added without deciding how the editor presents it.
//! Labels and help text follow `docs/CONFIGURATION.md`.

mod settings;

use moonshine_management::dto::{AppliesWhen, ChoiceOption, ConfigSchema, FieldKind, FieldSpec, ScannerVariant};
use serde::Serialize;
use serde_json::Value;

use crate::app_scanner::overrides::HookMode;
use crate::session::application::SessionMode;
use crate::session::auto_hdr::{AutoHdrBackend, AutoHdrConfig, AutoHdrMode};
use crate::session::compositor::{CaptureMode, VirtualConnectorStrategy, VrrCapture};
use crate::session::frame_limit::{FrameLimitMethod, FrameLimitMode};
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::control::input::gamepad::{
	GamepadEmulation, HomeTrigger, MotionProfile, PlayStationFallback, SonyTransport, XboxFallback,
};
use crate::session::stream::control::input::touchpad::{TouchpadGesture, TouchpadMode, TouchpadToggle};
use crate::session::stream::video::{
	ConversionQueueMode, EncoderPreference, FecMode, PyroWavePacing, PyroWaveQueueMode,
};

/// Paths of the list settings edited as structured entries.
pub(crate) const APPLICATIONS: &str = "application";
pub(crate) const SCANNERS: &str = "application_scanner";
pub(crate) const OVERRIDES: &str = "application_override";

struct Field(FieldSpec);

impl Field {
	fn new(path: &str, section: &str, label: &str, help: &str, kind: FieldKind) -> Self {
		Self(FieldSpec {
			path: path.into(),
			section: section.into(),
			label: label.into(),
			help: help.into(),
			kind,
			heading: None,
			applies_when: Vec::new(),
			advanced: false,
			caution: None,
			required: false,
		})
	}

	fn advanced(mut self) -> Self {
		self.0.advanced = true;
		self
	}

	fn caution(mut self, caution: &str) -> Self {
		self.0.caution = Some(caution.into());
		self
	}

	/// The setting has an effect only while the setting at `path` has one of
	/// `values`. Called more than once, any of the conditions is enough.
	fn applies_when(mut self, path: &str, values: &[Value]) -> Self {
		self.0.applies_when.push(AppliesWhen {
			path: path.into(),
			values: values.to_vec(),
		});
		self
	}

	fn required(mut self) -> Self {
		self.0.required = true;
		self
	}
}

fn text(optional: bool, placeholder: Option<&str>, suggestions: &[&str]) -> FieldKind {
	FieldKind::Text {
		optional,
		placeholder: placeholder.map(Into::into),
		suggestions: suggestions.iter().map(|value| value.to_string()).collect(),
	}
}

fn path(optional: bool, expands: bool, directory: bool) -> FieldKind {
	FieldKind::Path {
		optional,
		expands,
		directory,
	}
}

fn integer(min: f64, max: f64, unit: Option<&str>) -> FieldKind {
	FieldKind::Integer {
		min,
		max,
		unit: unit.map(Into::into),
		optional: false,
	}
}

/// Choice options whose values are the enum's serde names.
fn choices<T: Serialize + Copy>(variants: &[T], describe: impl Fn(T) -> (&'static str, &'static str)) -> FieldKind {
	FieldKind::Choice {
		options: variants
			.iter()
			.map(|variant| {
				let (label, description) = describe(*variant);
				ChoiceOption {
					value: serde_json::to_value(variant)
						.ok()
						.and_then(|value| value.as_str().map(str::to_string))
						.expect("choice enums serialize as strings"),
					label: label.into(),
					description: description.into(),
					legacy: false,
				}
			})
			.collect(),
		unset_label: None,
	}
}

fn fec_mode(mode: FecMode) -> (&'static str, &'static str) {
	match mode {
		FecMode::Off => ("Off", "Never send parity, even when the client requests a minimum."),
		FecMode::Fixed => ("Fixed", "Always use the configured percentage."),
		FecMode::Auto => (
			"Automatic",
			"Adjust between the minimum and maximum from the client's FEC feedback.",
		),
	}
}

fn queue_mode(mode: PyroWaveQueueMode) -> (&'static str, &'static str) {
	match mode {
		PyroWaveQueueMode::Auto => ("Automatic", "Graphics queue (recommended)."),
		PyroWaveQueueMode::Graphics => ("Graphics", "Graphics queue at medium priority."),
		PyroWaveQueueMode::Compute => (
			"Compute",
			"Request a compute queue (high priority when permitted); the library falls back to graphics.",
		),
	}
}

fn pacing_mode(mode: PyroWavePacing) -> (&'static str, &'static str) {
	match mode {
		PyroWavePacing::Auto => (
			"Automatic",
			"At 80% of the slower link when both ends report wired Ethernet; at the bitrate otherwise (recommended).",
		),
		PyroWavePacing::Bitrate => (
			"Bitrate",
			"Spread each frame across the time its size represents at the bitrate. Safest for Wi-Fi; most latency.",
		),
		PyroWavePacing::Link => (
			"Link",
			"At 80% of whichever link is known, also when the client's is not. Can overflow a slower hop downstream.",
		),
	}
}

fn encoder_preference(preference: EncoderPreference) -> (&'static str, &'static str) {
	match preference {
		EncoderPreference::Auto => (
			"Automatic",
			"Vulkan Video where the GPU supports a profile, otherwise VA-API or NVENC (recommended).",
		),
		EncoderPreference::Vulkan => ("Vulkan Video", "Only Vulkan Video."),
		EncoderPreference::Vaapi => ("VA-API", "Only VA-API (Intel, AMD)."),
		EncoderPreference::Nvenc => ("NVENC", "Only NVENC (NVIDIA)."),
	}
}

fn conversion_mode(mode: ConversionQueueMode) -> (&'static str, &'static str) {
	match mode {
		ConversionQueueMode::Auto => (
			"Automatic",
			"Dedicated compute family when the GPU has one, otherwise graphics.",
		),
		ConversionQueueMode::Graphics => ("Graphics", "The graphics-capable queue family."),
		ConversionQueueMode::Compute => (
			"Compute",
			"The dedicated compute family; graphics when the GPU has none.",
		),
	}
}

fn touchpad_fields() -> [(&'static str, &'static str, &'static str, FieldKind); 8] {
	let gesture = || {
		choices(&[TouchpadGesture::On, TouchpadGesture::Off], |value| match value {
			TouchpadGesture::On => ("On", "Enable this gesture."),
			TouchpadGesture::Off => ("Off", "Disable this gesture."),
		})
	};
	[
		(
			"touchpad_mode",
			"Controller touchpad",
			"Choose how Game Mode routes controller touchpad input. Desktop Mode always uses native input.",
			choices(&TouchpadMode::ALL, |mode| match mode {
				TouchpadMode::Native => ("Native", "Send touchpad input to the virtual controller."),
				TouchpadMode::Mouse => ("Mouse only", "Use the controller touchpad as a mouse."),
				TouchpadMode::Both => ("Native and mouse", "Send both. Games may respond to both inputs."),
			}),
		),
		(
			"touchpad_options_switch",
			"Touchpad mode shortcut",
			"In Game Mode, hold the selected buttons for 500 ms to cycle through Native, Mouse only, and Native and mouse. Release them before switching again. The mode survives reconnects to the same session, and the buttons retain their game actions.",
			choices(&TouchpadToggle::ALL, |shortcut| match shortcut {
				TouchpadToggle::Disabled => ("Disabled", "Use the configured touchpad mode."),
				TouchpadToggle::Share => ("Share", "Hold Share or Create on a PlayStation controller."),
				TouchpadToggle::Options => (
					"Options",
					"Hold Options on a PlayStation controller or Start on other controllers.",
				),
				TouchpadToggle::L3R3 => ("L3 + R3", "Hold both stick clicks together."),
			}),
		),
		(
			"touchpad_scroll",
			"Two-finger scrolling",
			"Scroll vertically or horizontally by moving two fingers on the controller touchpad in mouse mode.",
			gesture(),
		),
		(
			"touchpad_sensitivity",
			"Touchpad speed",
			"Relative pointer and scroll speed when the controller touchpad acts as a mouse.",
			integer(25.0, 400.0, Some("%")),
		),
		(
			"touchpad_tap",
			"Tap to click",
			"Click on a short tap with little movement in mouse modes.",
			gesture(),
		),
		(
			"touchpad_press",
			"Press to click",
			"Hold the mouse button while the touchpad is physically pressed in mouse modes.",
			gesture(),
		),
		(
			"touchpad_two_finger",
			"Two-finger right click",
			"Use a right click for two-finger taps and presses in mouse modes.",
			gesture(),
		),
		(
			"touchpad_corner",
			"Corner right click",
			"Use a right click in the lower-right corner in mouse modes.",
			gesture(),
		),
	]
}

fn controller_fields() -> [(&'static str, &'static str, &'static str, FieldKind); 5] {
	let mut emulation = choices(&GamepadEmulation::ALL, |mode| {
		if let Some(model) = mode.forced_model() {
			(model.model_label(), "Present this model to the game.")
		} else if mode == GamepadEmulation::Auto {
			("Automatic", "Use the client announcement and the configured fallbacks.")
		} else {
			(
				"PlayStation (legacy)",
				"Emulate DualSense and preserve an explicitly announced DualSense Edge.",
			)
		}
	});
	if let FieldKind::Choice { options, .. } = &mut emulation {
		for option in options {
			option.legacy = option.value == "playstation";
		}
	}
	[
		(
			"emulation",
			"Controller type",
			"Virtual controller model presented to games.",
			emulation,
		),
		(
			"sony_transport",
			"Sony controller transport",
			"Choose how DUALSHOCK 4, DualSense, and DualSense Edge appear to the game.",
			choices(&SonyTransport::ALL, |transport| match transport {
				SonyTransport::Bluetooth => ("Bluetooth", "Use the wireless Sony HID reports."),
				SonyTransport::Usb => ("USB", "Use the wired Sony HID reports."),
			}),
		),
		(
			"xbox_fallback",
			"Generic Xbox fallback",
			"With Automatic selected, choose the model for an Xbox controller announced without an identifiable model.",
			choices(&XboxFallback::ALL, |fallback| {
				(
					fallback.model().model_label(),
					"Use this model for generic Xbox announcements.",
				)
			}),
		),
		(
			"playstation_fallback",
			"Generic PlayStation fallback",
			"With Automatic selected, choose the model for a PlayStation controller announced without an identifiable model.",
			choices(&PlayStationFallback::ALL, |fallback| {
				(
					fallback.model().model_label(),
					"Use this model for generic PlayStation announcements.",
				)
			}),
		),
		(
			"motion_profile",
			"Unknown controller with motion",
			"With Automatic selected, choose the model for an unknown controller that reports a gyroscope or accelerometer.",
			choices(&MotionProfile::ALL, |profile| {
				if profile == MotionProfile::Off {
					("Off", "Use an Xbox Wireless Controller without motion.")
				} else {
					(
						profile.model().model_label(),
						"Use this model for unknown controllers with motion.",
					)
				}
			}),
		),
	]
}

fn home_trigger(trigger: HomeTrigger) -> (&'static str, &'static str) {
	match trigger {
		HomeTrigger::Disabled => ("Disabled", "No synthetic Home button."),
		HomeTrigger::HoldBack => (
			"Hold Back (legacy)",
			"Holding Back sends Home; a short press sends a 100 ms Back tap.",
		),
		HomeTrigger::BackStart => (
			"Hold Back + Start (recommended)",
			"Holding both buttons sends Home; single presses pass through.",
		),
	}
}

fn capture_mode(mode: CaptureMode) -> (&'static str, &'static str) {
	match mode {
		CaptureMode::Auto => (
			"Automatic",
			"Export the application's buffer directly when it is the whole scene.",
		),
		CaptureMode::Composited => (
			"Always composite",
			"Render every frame through the compositor. For diagnosing capture problems.",
		),
	}
}

fn audio_quality(quality: AudioQuality) -> (&'static str, &'static str) {
	match quality {
		AudioQuality::Standard => ("Standard", "GameStream bitrates: 96 kbit/s stereo."),
		AudioQuality::High => ("High", "256 kbit/s stereo; about twice the surround bitrate."),
		AudioQuality::Maximum => ("Maximum", "512 kbit/s stereo; about three times the surround bitrate."),
	}
}

fn vrr_capture(mode: VrrCapture) -> (&'static str, &'static str) {
	match mode {
		VrrCapture::Auto => (
			"Automatic",
			"Capture each new frame as it is presented when the client requests VRR presentation.",
		),
		VrrCapture::Off => ("Off", "Always capture on the fixed refresh clock."),
	}
}

fn connector_strategy(strategy: VirtualConnectorStrategy) -> (&'static str, &'static str) {
	match strategy {
		VirtualConnectorStrategy::SingleApplication => (
			"Single application",
			"One focus across the output; the highest-priority window wins.",
		),
		VirtualConnectorStrategy::SteamControlled => ("Steam controlled", "Steam chooses the focused windows."),
		VirtualConnectorStrategy::PerAppId => ("Per app ID", "Separate focus per application ID."),
		VirtualConnectorStrategy::PerWindow => ("Per window", "Separate focus per window."),
	}
}

fn session_mode(mode: SessionMode) -> (&'static str, &'static str) {
	match mode {
		SessionMode::Game => ("Game Mode", "Launch the command in an isolated display (default)."),
		SessionMode::Desktop => ("Desktop Mode", "Stream the running desktop; the command is not run."),
	}
}

fn frame_limit_mode(mode: FrameLimitMode) -> (&'static str, &'static str) {
	match mode {
		FrameLimitMode::Off => ("Off", "Launch applications unchanged."),
		FrameLimitMode::Stream => (
			"Match stream FPS",
			"Limit to the frame rate of the stream that launches the application.",
		),
		FrameLimitMode::Custom => ("Custom FPS", "Limit to the frame rate set below."),
	}
}

fn frame_limit_method(method: FrameLimitMethod) -> (&'static str, &'static str) {
	match method {
		FrameLimitMethod::Proton => (
			"Proton (DXVK, vkd3d-proton)",
			"Direct3D games under Proton or Wine. Native Linux games are not limited.",
		),
		FrameLimitMethod::Mangohud => (
			"MangoHud",
			"Vulkan games, including Proton's, through MangoHud's layer with its overlay hidden. Needs MangoHud installed; OpenGL is not limited.",
		),
	}
}

fn optional(kind: FieldKind, unset: &str) -> FieldKind {
	match kind {
		FieldKind::Choice { options, .. } => FieldKind::Choice {
			options,
			unset_label: Some(unset.into()),
		},
		FieldKind::Integer { min, max, unit, .. } => FieldKind::Integer {
			min,
			max,
			unit,
			optional: true,
		},
		kind => kind,
	}
}

const OUTPUT_SUGGESTIONS: &[&str] = &["null", "journal", "inherit", "file:/path/to/log", "append:/path/to/log"];

/// Settings shared by applications and every scanner type.
fn launch_fields(section: &str, scanner: bool) -> Vec<FieldSpec> {
	let of = if scanner {
		"each discovered application"
	} else {
		"the application"
	};
	vec![
		Field::new(
			"pre_command",
			section,
			"Before launch",
			&format!(
				"Commands run in order on the host, outside the sandbox, before launching {of}. A failing command stops the launch."
			),
			FieldKind::CommandList,
		)
		.advanced()
		.0,
		Field::new(
			"post_command",
			section,
			"After session",
			&format!("Commands run in order on the host after {of} stops, also after a failed launch. Useful for cleanup."),
			FieldKind::CommandList,
		)
		.advanced()
		.0,
		Field::new(
			"prep_command",
			section,
			"Preparation (Do / Undo)",
			"Run Do commands in order after the legacy pre commands. After the application stops, Undo completed pairs in reverse order before the legacy post commands. Either side may be empty.",
			FieldKind::PrepCommandList,
		)
		.advanced()
		.0,
		Field::new(
			"stdout",
			section,
			"Standard output",
			"Where the output goes, with systemd's StandardOutput names: journal, inherit (Pyroshine's log), file:, append: or truncate:. Unset discards it (\"null\").",
			text(true, Some("null"), OUTPUT_SUGGESTIONS),
		)
		.advanced()
		.0,
		Field::new(
			"stderr",
			section,
			"Standard error",
			"Where the error output goes, with the same names as standard output. Use \"journal\" to capture errors.",
			text(true, Some("null"), OUTPUT_SUGGESTIONS),
		)
		.advanced()
		.0,
		Field::new(
			"env",
			section,
			"Environment",
			&format!(
				"Extra environment variables for {of}. They override the variables Pyroshine sets, such as DISPLAY. Takes effect at the next launch."
			),
			FieldKind::Environment,
		)
		.advanced()
		.0,
		Field::new(
			"launch_timeout_secs",
			section,
			"Launch timeout",
			"An exit within this many seconds of the launch counts as a failed launch. The wait for the before-launch commands is separate.",
			integer(0.0, 3600.0, Some("s")),
		)
		.advanced()
		.0,
		Field::new(
			"frame_limit_mode",
			section,
			"Frame limit",
			&format!("Frame limiting for {of}. Unset uses the global frame limit setting. Takes effect at the next launch."),
			optional(
				choices(
					&[FrameLimitMode::Off, FrameLimitMode::Stream, FrameLimitMode::Custom],
					frame_limit_mode,
				),
				"Global setting",
			),
		)
		.advanced()
		.0,
		Field::new(
			"frame_limit_fps",
			section,
			"Frame limit FPS",
			"Frame rate for a custom frame limit. Unset uses the global value.",
			optional(integer(10.0, 1000.0, Some("FPS")), ""),
		)
		.advanced()
		.0,
		Field::new(
			"frame_limit_method",
			section,
			"Frame limiter",
			"Limiter used for this application. Unset uses the global limiter.",
			optional(
				choices(&[FrameLimitMethod::Proton, FrameLimitMethod::Mangohud], frame_limit_method),
				"Global setting",
			),
		)
		.advanced()
		.0,
		Field::new(
			"profile",
			section,
			"Profile",
			&if scanner {
				"Profile of the discovered applications: they start with its own home folder, and the scanner reads the launcher's data there. Letters, digits, _, - and . only.".to_string()
			} else {
				format!(
					"Run {of} with a home folder of its own (~/.local/share/moonshine/profiles/<name>) and a private /tmp, for example a second Steam account. Letters, digits, _, - and . only."
				)
			},
			text(true, Some("none"), &[]),
		)
		.advanced()
		.0,
	]
}

fn application_fields() -> Vec<FieldSpec> {
	let section = "applications";
	let mut fields = vec![
		Field::new(
			"title",
			section,
			"Title",
			"Name shown to clients. It also derives the application ID, so keep titles distinct and stable.",
			text(false, Some("Steam"), &[]),
		)
		.required()
		.0,
		Field::new(
			"command",
			section,
			"Command",
			"Executable followed by its arguments. Commands are argument lists, not shell scripts; run a shell explicitly for shell syntax.",
			FieldKind::Command {
				placeholders: Vec::new(),
			},
		)
		.required()
		.0,
		Field::new(
			"working_directory",
			section,
			"Working directory",
			"Directory the application, and its before-launch and after-session commands, start in. Unset uses the home directory. ~ and environment variables are expanded; the directory must exist.",
			path(true, true, true),
		)
		.advanced()
		.0,
		Field::new(
			"mode",
			section,
			"Mode",
			"Game Mode launches the command in Pyroshine's own isolated display; Desktop Mode streams your running desktop and launches nothing.",
			choices(&[SessionMode::Game, SessionMode::Desktop], session_mode),
		)
		.0,
		Field::new(
			"boxart",
			section,
			"Cover image",
			"Local image shown by clients. Missing art is resolved automatically when possible.",
			path(true, false, false),
		)
		.0,
		Field::new(
			"output_scale",
			section,
			"Output scale",
			"Wayland output scale for this application. The stream keeps the client's physical resolution.",
			FieldKind::Number {
				min: 0.25,
				max: 8.0,
				step: 0.25,
				unit: None,
				optional: true,
			},
		)
		.0,
	];
	fields.extend(launch_fields(section, false));
	fields.extend(auto_hdr_fields(section, ""));
	fields.extend(controller_fields().map(|(path, label, help, kind)| {
		Field::new(
			&format!("gamepad_{path}"),
			section,
			label,
			help,
			optional(kind, "Global setting"),
		)
		.0
	}));
	fields.extend(touchpad_fields().map(|(path, label, help, kind)| {
		Field::new(path, section, label, help, optional(kind, "Global setting"))
			.advanced()
			.0
	}));
	fields.push(
		Field::new(
			"host_gamepads",
			section,
			"Host controllers",
			"Also give the application the computer's own controllers, besides the stream's gamepads. Off: the sandbox shows it only the stream's gamepads.",
			FieldKind::Bool,
		)
		.advanced()
		.0,
	);
	fields
}

fn hook_mode(mode: HookMode) -> (&'static str, &'static str) {
	match mode {
		HookMode::Inherit => ("Inherit", "Use the scanner's hooks."),
		HookMode::Append => ("Append", "Combine scanner and application hooks in lifecycle order."),
		HookMode::Replace => ("Replace", "Use only application hooks; an empty list disables them."),
	}
}

fn override_fields() -> Vec<FieldSpec> {
	let section = "applications";
	let mut fields = vec![
		Field::new(
			"key",
			section,
			"Catalog key",
			"Exact discovered catalog key, not the displayed title or a shortcut alias.",
			text(false, Some("lutris:petit-planet"), &[]),
		)
		.required()
		.0,
	];
	for mut field in application_fields() {
		field.required = false;
		field.kind = match field.kind {
			FieldKind::Text {
				placeholder,
				suggestions,
				..
			} => FieldKind::Text {
				optional: true,
				placeholder,
				suggestions,
			},
			kind => optional(kind, "Inherit"),
		};
		if field.path == "title" {
			field.help = "Override the displayed name without changing the catalog key or Moonlight ID.".into();
		}
		if field.path == "profile" {
			field.help =
				"Override the launch profile without changing discovery. Clear it to use the normal home.".into();
		}
		let mode = match field.path.as_str() {
			"pre_command" => Some(("pre_command_mode", "Before launch policy")),
			"post_command" => Some(("post_command_mode", "After session policy")),
			"prep_command" => Some(("prep_command_mode", "Preparation policy")),
			_ => None,
		};
		if let Some((path, label)) = mode {
			fields.push(
				Field::new(
					path,
					section,
					label,
					"How these hooks combine with inherited hooks.",
					choices(&[HookMode::Inherit, HookMode::Append, HookMode::Replace], hook_mode),
				)
				.advanced()
				.0,
			);
		}
		fields.push(field);
	}
	fields.push(
		Field::new(
			"clear",
			section,
			"Clear optional settings",
			"Explicitly remove inherited optional values. A field cannot be set and cleared together.",
			FieldKind::TextList {
				placeholder: Some("profile".into()),
			},
		)
		.advanced()
		.0,
	);
	fields.push(
		Field::new(
			"env_remove",
			section,
			"Remove inherited environment variables",
			"Names to remove from the inherited application env table, not from the host or generated environment.",
			FieldKind::TextList {
				placeholder: Some("VARIABLE".into()),
			},
		)
		.advanced()
		.0,
	);
	fields
}

fn scanner_command(placeholders: &[&str]) -> FieldSpec {
	Field::new(
		"command",
		"scanners",
		"Launch command",
		"Command used for each discovered application; placeholders are replaced in every argument.",
		FieldKind::Command {
			placeholders: placeholders.iter().map(|value| value.to_string()).collect(),
		},
	)
	.required()
	.0
}

fn scanner_variants() -> Vec<ScannerVariant> {
	let section = "scanners";
	let variant = |id: &str, label: &str, description: &str, mut fields: Vec<FieldSpec>| {
		fields.extend(launch_fields(section, true));
		ScannerVariant {
			id: id.into(),
			label: label.into(),
			description: description.into(),
			fields,
		}
	};
	vec![
		variant(
			"steam",
			"Steam",
			"Installed games in the Steam installation and its libraries.",
			vec![
				Field::new(
					"library",
					section,
					"Steam directory",
					"Path to the Steam installation, for example $HOME/.local/share/Steam.",
					path(false, true, true),
				)
				.required()
				.0,
				scanner_command(&["{game_id}"]),
			],
		),
		variant(
			"lutris",
			"Lutris",
			"Installed entries from the Lutris database.",
			vec![
				Field::new(
					"pga_db",
					section,
					"Lutris database",
					"Path to pga.db. Defaults to the user's data directory (usually ~/.local/share/lutris/pga.db).",
					path(false, true, false),
				)
				.0,
				scanner_command(&["{slug}"]),
			],
		),
		variant(
			"heroic",
			"Heroic Games Launcher",
			"Installed games across Heroic stores and sideloaded apps, excluding DLC.",
			vec![
				Field::new(
					"config_dir",
					section,
					"Heroic configuration",
					"Heroic's configuration directory. Defaults to the native config when present, otherwise the Flatpak config.",
					path(false, true, true),
				)
				.0,
				scanner_command(&["{app_name}", "{runner}"]),
			],
		),
		variant(
			"epic",
			"Epic Games Launcher",
			"Games installed by the Linux Epic Games Launcher, started through its deep links so it keeps handling sign-in, updates and cloud saves. Add-ons and Fab content are left out.",
			vec![
				Field::new(
					"data_dir",
					section,
					"Epic data directory",
					"The directory holding installations.jsonl. Defaults to the user's data directory (usually ~/.local/share/com.epicgames.eglv2).",
					path(false, true, true),
				)
				.0,
				Field::new(
					"cache_dir",
					section,
					"Epic cache directory",
					"The directory whose images folder holds the box art the launcher has shown. Defaults to ~/.cache/com.epicgames.eglv2.",
					path(true, true, true),
				)
				.0,
				scanner_command(&[
					"{app_id}",
					"{namespace}",
					"{item_id}",
					"{artifact_id}",
					"{app_name}",
					"{install_dir}",
					"{name}",
				]),
			],
		),
		variant(
			"bottles",
			"Bottles",
			"Programs added to the Bottles Library, and its UMU games once they are ready.",
			vec![
				Field::new(
					"data_dir",
					section,
					"Bottles data directory",
					"Defaults to the native data directory when it holds a library, otherwise the Flatpak one (~/.var/app/com.usebottles.bottles/data/bottles).",
					path(false, true, true),
				)
				.0,
				scanner_command(&["{bottle}", "{program_id}", "{name}"]),
				Field::new(
					"umu_command",
					section,
					"UMU launch command",
					"Command for Library entries managed through Bottles' UMU integration. Without it, those entries are not offered.",
					FieldKind::Command {
						placeholders: vec!["{umu_game}".into(), "{name}".into()],
					},
				)
				.0,
			],
		),
		variant(
			"faugus",
			"Faugus Launcher",
			"Games in the Faugus Launcher library, each started in the folder holding its executable. Games using Faugus' Steam runner are left to the Steam scanner.",
			vec![
				Field::new(
					"data_dir",
					section,
					"Faugus data directory",
					"The directory holding games.json. Defaults to the native data directory when it holds a library, otherwise the Flatpak one (~/.var/app/io.github.Faugus.faugus-launcher/data/faugus-launcher), then the configuration directories older releases used.",
					path(false, true, true),
				)
				.0,
				scanner_command(&["{game_id}"]),
				Field::new(
					"include_hidden",
					section,
					"Include hidden games",
					"Also offer games hidden in the Faugus library.",
					FieldKind::Bool,
				)
				.0,
			],
		),
		variant(
			"desktop",
			"Desktop entries",
			"Recursively scan .desktop launchers; each entry's Exec line is its command.",
			vec![
				Field::new(
					"directories",
					section,
					"Directories",
					"Directories scanned recursively for .desktop files.",
					FieldKind::PathList { expands: true },
				)
				.required()
				.0,
				Field::new(
					"include_terminal",
					section,
					"Include terminal applications",
					"Include entries marked Terminal=true.",
					FieldKind::Bool,
				)
				.0,
				Field::new(
					"resolve_icons",
					section,
					"Resolve icons",
					"Resolve desktop entry icons into cover images.",
					FieldKind::Bool,
				)
				.0,
			],
		),
	]
}

/// The complete editor schema.
pub(crate) fn config_schema() -> ConfigSchema {
	let mut schema = ConfigSchema {
		sections: Vec::new(),
		fields: Vec::new(),
	};
	for section in settings::sections() {
		schema.sections.push(section.section);
		schema.fields.extend(section.fields.into_iter().map(|field| field.0));
	}
	schema
}

fn auto_hdr_fields(section: &str, prefix: &str) -> Vec<FieldSpec> {
	let mut fields = vec![
		Field::new(
			&format!("{prefix}auto_hdr_mode"),
			section,
			"Auto HDR",
			"Expand eligible Game Mode SDR content in HEVC Main10 HDR streams.",
			optional(
				choices(
					&[AutoHdrMode::Off, AutoHdrMode::Auto, AutoHdrMode::ExplicitSdr],
					|mode| match mode {
						AutoHdrMode::Off => ("Off", "Keep standard presentation."),
						AutoHdrMode::Auto => ("Automatic", "Requires an identified game."),
						AutoHdrMode::ExplicitSdr => ("Explicit SDR", "Allows an unidentified primary application."),
					},
				),
				if prefix.is_empty() {
					"Global setting"
				} else {
					"Automatic"
				},
			),
		)
		.0,
		Field::new(
			&format!("{prefix}auto_hdr_backend"),
			section,
			"Auto HDR backend",
			"Automatic uses configured TrueHDR when available and falls back to Vulkan ITM.",
			optional(
				choices(
					&[AutoHdrBackend::Auto, AutoHdrBackend::VulkanItm, AutoHdrBackend::TrueHdr],
					|backend| match backend {
						AutoHdrBackend::Auto => ("Automatic", "Select an available backend."),
						AutoHdrBackend::VulkanItm => ("Vulkan ITM", "Request Vulkan inverse tone mapping."),
						AutoHdrBackend::TrueHdr => (
							"TrueHDR",
							"Require the optional NVIDIA TrueHDR runtime on the capture GPU.",
						),
					},
				),
				if prefix.is_empty() {
					"Global setting"
				} else {
					"Automatic"
				},
			),
		)
		.advanced()
		.0,
	];
	fields.extend(
		AutoHdrConfig::FIELDS
			.iter()
			.map(|&(key, label, min, max, default, unit)| {
				Field::new(
					&format!("{prefix}{key}"),
					section,
					label,
					&format!("Built-in default {default} {unit}. Used when SDR expansion is available."),
					optional(
						integer(min.into(), max.into(), Some(unit)),
						if prefix.is_empty() {
							"Global setting"
						} else {
							"Built-in default"
						},
					),
				)
				.advanced()
				.0
			}),
	);
	fields
}

#[cfg(test)]
pub(crate) mod tests {
	use std::collections::BTreeSet;

	use serde_json::{Value, json};

	use super::*;
	use crate::config::Config;

	#[test]
	fn tvos_workaround_is_disabled_by_default_and_can_be_enabled() {
		let config: Config = toml::from_str("").unwrap();
		assert!(!config.stream.control.gamepad.moonlight_tvos_workaround);
		let config: Config = toml::from_str("[stream.control.gamepad]\nmoonlight_tvos_workaround = true").unwrap();
		assert!(config.stream.control.gamepad.moonlight_tvos_workaround);
	}

	/// A configuration in which every optional setting is set and every list
	/// and scanner type is present, so its serialization names every setting.
	pub(crate) fn complete_config() -> Value {
		let mut config = serde_json::to_value(Config::default()).unwrap();
		config["compositor"]["gpu"] = json!("/dev/dri/renderD128");
		config["desktop"]["gpu"] = json!("/dev/dri/renderD129");
		config["management"]["certificate"] = json!("/tmp/web.pem");
		config["management"]["private_key"] = json!("/tmp/web.key");
		config["management"]["web_root"] = json!("/usr/share/pyroshine/web");
		config["management"]["allowed_hosts"] = json!(["streambox.lan"]);
		config["compositor"]["keyboard"]["options"] = json!("caps:escape");
		config["stream"]["control"]["gamepad"]["home_button"]["trigger"] = json!("back_start");
		config["stream"]["lan_encryption_mode"] = json!(0);
		config["stream"]["wan_encryption_mode"] = json!(2);
		config["sandbox"] =
			json!({"devices": ["/dev/ttyACM0"], "hide": ["~/.config/moonshine"], "stop_timeout_secs": 30});
		let launch = json!({
			"pre_command": [["/usr/bin/true"]],
			"post_command": [["/usr/bin/true"]],
			"prep_command": [{"do": ["/usr/bin/true"], "undo": []}],
			"stdout": "journal",
			"stderr": "journal",
			"launch_timeout_secs": 5,
			"env": {"COSMIC_BACKEND": "winit"},
			"frame_limit_mode": "custom",
			"frame_limit_fps": 90,
			"frame_limit_method": "mangohud",
			"profile": "alice",
		});
		let mut application = json!({
			"title": "Game",
			"mode": "desktop",
			"command": ["/usr/bin/game"],
			"working_directory": "~/Games/Game",
			"boxart": "/tmp/art.png",
			"output_scale": 1.5,
			"host_gamepads": true,
			"auto_hdr_mode": "explicit_sdr",
			"auto_hdr_backend": "vulkan_itm",
			"auto_hdr_peak_nits": 750,
			"auto_hdr_sdr_white_nits": 203,
			"auto_hdr_middle_gray_nits": 36,
			"auto_hdr_intensity_percent": 80,
			"auto_hdr_contrast_percent": 110,
			"auto_hdr_saturation_percent": 120,
			"gamepad_emulation": "dualshock4",
			"gamepad_sony_transport": "usb",
			"gamepad_xbox_fallback": "xbox_elite",
			"gamepad_playstation_fallback": "dualsense",
			"gamepad_motion_profile": "dualsense_edge",
			"touchpad_mode": "both",
			"touchpad_options_switch": "disabled",
			"touchpad_scroll": "on",
			"touchpad_sensitivity": 150,
			"touchpad_tap": "off",
			"touchpad_press": "on",
			"touchpad_two_finger": "off",
			"touchpad_corner": "on",
		});
		config["compositor"]["auto_hdr"] = Value::Object(
			application
				.as_object()
				.unwrap()
				.iter()
				.filter(|(key, _)| key.starts_with("auto_hdr_"))
				.map(|(key, value)| (key.clone(), value.clone()))
				.collect(),
		);
		merge(&mut application, &launch);
		let mut application_override = application.clone();
		application_override["key"] = json!("lutris:game");
		application_override["pre_command_mode"] = json!("append");
		application_override["post_command_mode"] = json!("replace");
		application_override["prep_command_mode"] = json!("append");
		application_override["env_remove"] = json!(["OLD_SETTING"]);
		config[OVERRIDES] = json!([application_override, {"key": "steam:620", "clear": ["profile"]}]);
		config["application"] = json!([application]);
		let scanners = [
			json!({"type": "steam", "library": "~/.steam", "command": ["steam"]}),
			json!({"type": "lutris", "pga_db": "/tmp/pga.db", "command": ["lutris"]}),
			json!({"type": "heroic", "config_dir": "/tmp/heroic", "command": ["heroic"]}),
			json!({"type": "epic", "data_dir": "/tmp/egl", "cache_dir": "/tmp/egl-cache", "command": ["epic-games-launcher"]}),
			json!({"type": "bottles", "data_dir": "/tmp/bottles", "command": ["bottles-cli"], "umu_command": ["bottles-cli", "umu"]}),
			json!({"type": "faugus", "data_dir": "/tmp/faugus-launcher", "command": ["faugus-launcher"], "include_hidden": true}),
			json!({"type": "desktop", "directories": ["/tmp"], "include_terminal": true, "resolve_icons": false}),
		];
		config["application_scanner"] = Value::Array(
			scanners
				.into_iter()
				.map(|mut scanner| {
					merge(&mut scanner, &launch);
					scanner
				})
				.collect(),
		);
		// Every setting survives a typed round trip, so none was misspelled.
		let typed: Config = serde_json::from_value(config.clone()).unwrap();
		assert_eq!(serde_json::to_value(typed).unwrap(), config);
		config
	}

	fn merge(target: &mut Value, extra: &Value) {
		for (key, value) in extra.as_object().unwrap() {
			target[key] = value.clone();
		}
	}

	fn leaves(value: &Value, prefix: &str, out: &mut BTreeSet<String>) {
		match value {
			Value::Object(map) if prefix != APPLICATIONS && prefix != SCANNERS && prefix != OVERRIDES => {
				for (key, value) in map {
					let path = if prefix.is_empty() {
						key.clone()
					} else {
						format!("{prefix}.{key}")
					};
					leaves(value, &path, out);
				}
			},
			_ => {
				out.insert(prefix.to_string());
			},
		}
	}

	fn keys(value: &Value) -> BTreeSet<String> {
		value.as_object().unwrap().keys().cloned().collect()
	}

	fn paths(fields: &[FieldSpec]) -> BTreeSet<String> {
		fields.iter().map(|field| field.path.clone()).collect()
	}

	#[test]
	fn schema_covers_exactly_the_serialized_settings() {
		let config = complete_config();
		let schema = config_schema();

		let mut expected = BTreeSet::new();
		leaves(&config, "", &mut expected);
		assert_eq!(paths(&schema.fields), expected, "top-level settings");

		let field = |path: &str| schema.fields.iter().find(|field| field.path == path).unwrap();
		let FieldKind::Applications { item } = &field(APPLICATIONS).kind else {
			panic!("applications are structured");
		};
		assert_eq!(paths(item), keys(&config[APPLICATIONS][0]), "application settings");

		let FieldKind::Applications { item } = &field(OVERRIDES).kind else {
			panic!("overrides are structured");
		};
		let override_settings: BTreeSet<_> = config[OVERRIDES].as_array().unwrap().iter().flat_map(keys).collect();
		assert_eq!(paths(item), override_settings, "application override settings");

		let FieldKind::Scanners { variants } = &field(SCANNERS).kind else {
			panic!("scanners are structured");
		};
		let scanners = config[SCANNERS].as_array().unwrap();
		assert_eq!(variants.len(), scanners.len());
		for (variant, scanner) in variants.iter().zip(scanners) {
			assert_eq!(scanner["type"], variant.id.as_str());
			let mut settings = keys(scanner);
			settings.remove("type");
			assert_eq!(paths(&variant.fields), settings, "{} scanner settings", variant.id);
		}

		let sections: BTreeSet<_> = schema.sections.iter().map(|section| section.id.clone()).collect();
		for field in &schema.fields {
			assert!(sections.contains(&field.section), "{} has a known section", field.path);
			assert!(
				!field.label.is_empty() && !field.help.is_empty(),
				"{} is documented",
				field.path
			);
		}
	}

	#[test]
	fn every_choice_value_is_accepted_by_the_typed_configuration() {
		let schema = config_schema();
		for field in &schema.fields {
			let FieldKind::Choice { options, .. } = &field.kind else {
				continue;
			};
			assert!(options.len() >= 2, "{}", field.path);
			for option in options {
				let mut config = complete_config();
				let segments: Vec<_> = field.path.split('.').collect();
				let (last, parents) = segments.split_last().unwrap();
				let mut target = &mut config;
				for segment in parents {
					target = &mut target[*segment];
				}
				target[*last] = json!(option.value);
				let typed: Config = serde_json::from_value(config)
					.unwrap_or_else(|e| panic!("{} = {} is rejected: {e}", field.path, option.value));
				let value = serde_json::to_value(typed).unwrap();
				let mut target = &value;
				for segment in &segments {
					target = &target[*segment];
				}
				assert_eq!(target, &json!(option.value), "{}", field.path);
			}
		}
	}

	#[test]
	fn every_encryption_policy_is_a_valid_configuration() {
		for path in ["lan_encryption_mode", "wan_encryption_mode"] {
			let schema = config_schema();
			let field = schema
				.fields
				.iter()
				.find(|field| field.path == format!("stream.{path}"))
				.unwrap();
			let FieldKind::IntegerChoice { options, .. } = &field.kind else {
				panic!("{path} is a numbered choice");
			};
			for option in options {
				let mut config = serde_json::to_value(Config::default()).unwrap();
				config["stream"][path] = json!(option.value);
				let typed: Config = serde_json::from_value(config).unwrap();
				assert_eq!(typed.validate(), Ok(()), "{path} = {}", option.value);
			}
		}
	}

	/// The page hides a setting by these conditions, so a misspelled path or
	/// value would hide it for good.
	#[test]
	fn conditions_name_settings_and_values_that_exist() {
		let schema = config_schema();
		for field in &schema.fields {
			for condition in &field.applies_when {
				let (list, key) = match condition.path.split_once("[].") {
					Some((list, key)) => (Some(list), key),
					None => (None, condition.path.as_str()),
				};
				let fields = match list {
					None => schema.fields.clone(),
					Some(list) => match &schema.fields.iter().find(|field| field.path == list).unwrap().kind {
						FieldKind::Applications { item } => item.clone(),
						FieldKind::Scanners { variants } => variants[0].fields.clone(),
						_ => panic!("{list} is not a list"),
					},
				};
				let controlling = fields
					.iter()
					.find(|field| field.path == key)
					.unwrap_or_else(|| panic!("{} depends on unknown {}", field.path, condition.path));
				assert_ne!(controlling.path, field.path);
				assert!(!condition.values.is_empty());
				for value in &condition.values {
					let known = match &controlling.kind {
						FieldKind::Bool => value.is_boolean(),
						FieldKind::Choice { options, unset_label } => {
							options.iter().any(|option| *value == json!(option.value))
								|| value.is_null() && unset_label.is_some()
						},
						FieldKind::IntegerChoice { options, unset_label } => {
							options.iter().any(|option| *value == json!(option.value))
								|| value.is_null() && unset_label.is_some()
						},
						_ => false,
					};
					assert!(known, "{}: {value} is not a value of {}", field.path, condition.path);
				}
			}
		}
	}

	/// Groups and headings are shown where they change from one entry to the
	/// next, so their members must be neighbours.
	#[test]
	fn groups_and_headings_are_contiguous() {
		fn assert_contiguous(names: impl IntoIterator<Item = String>) {
			let mut seen = Vec::new();
			for name in names {
				if seen.last() != Some(&name) {
					assert!(!seen.contains(&name), "{name} appears twice");
					seen.push(name);
				}
			}
		}
		let schema = config_schema();
		assert_contiguous(schema.sections.iter().map(|section| section.group.clone()));
		for section in &schema.sections {
			let fields: Vec<_> = schema
				.fields
				.iter()
				.filter(|field| field.section == section.id)
				.collect();
			assert!(!fields.is_empty(), "{} has settings", section.id);
			assert!(
				fields.iter().any(|field| !field.advanced),
				"{} is not empty without advanced settings",
				section.id
			);
			assert_contiguous(fields.iter().map(|field| field.heading.clone().unwrap_or_default()));
		}
	}

	/// The web interface renders forms from this schema. Its tests and browser
	/// preview read a committed copy, which must match the daemon's schema.
	/// Regenerate it with `MOONSHINE_UPDATE_UI_FIXTURES=1 cargo test -p
	/// moonshine-core ui_schema_fixture_is_current`.
	#[test]
	fn ui_schema_fixture_is_current() {
		let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../web/src/api/schema.fixture.json");
		let fixture = serde_json::to_string_pretty(&json!({
			"schema": config_schema(),
			"defaults": Config::default(),
		}))
		.unwrap()
			+ "\n";
		if std::env::var_os("MOONSHINE_UPDATE_UI_FIXTURES").is_some() {
			std::fs::write(&path, &fixture).unwrap();
		}
		let committed = std::fs::read_to_string(&path).unwrap_or_default();
		assert!(
			committed == fixture,
			"{} is out of date; regenerate it with MOONSHINE_UPDATE_UI_FIXTURES=1 and check the web interface renders the change",
			path.display()
		);
	}
}
