//! Description of every user-editable `config.toml` setting for the desktop
//! configuration editor.
//!
//! The schema lives next to the typed configuration it describes. Choice
//! values are serialized from the Rust enums themselves, and the tests require
//! the schema to cover exactly the settings that `Config` serializes, so a
//! new setting cannot be added without deciding how the editor presents it.
//! Labels and help text follow `docs/CONFIGURATION.md`.

use moonshine_management::dto::{ChoiceOption, ConfigSchema, FieldKind, FieldSpec, ScannerVariant, SchemaSection};
use serde::Serialize;

use crate::app_scanner::overrides::HookMode;
use crate::session::application::SessionMode;
use crate::session::compositor::{CaptureMode, VirtualConnectorStrategy, VrrCapture};
use crate::session::frame_limit::{FrameLimitMethod, FrameLimitMode};
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::control::input::gamepad::{GamepadEmulation, HomeTrigger, MotionProfile};
use crate::session::stream::video::{
	ConversionQueueMode, EncoderPreference, FecMode, PyroWavePacing, PyroWaveQueueMode,
};

/// Paths of the list settings edited as structured entries.
pub(crate) const APPLICATIONS: &str = "application";
pub(crate) const SCANNERS: &str = "application_scanner";
pub(crate) const OVERRIDES: &str = "application_override";

fn section(id: &str, title: &str, description: &str) -> SchemaSection {
	SchemaSection {
		id: id.into(),
		title: title.into(),
		description: description.into(),
	}
}

struct Field(FieldSpec);

impl Field {
	fn new(path: &str, section: &str, label: &str, help: &str, kind: FieldKind) -> Self {
		Self(FieldSpec {
			path: path.into(),
			section: section.into(),
			label: label.into(),
			help: help.into(),
			kind,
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

fn emulation(mode: GamepadEmulation) -> (&'static str, &'static str) {
	match mode {
		GamepadEmulation::Auto => (
			"Automatic",
			"Preserve supported native controller models; Xbox for unknown or older model metadata.",
		),
		GamepadEmulation::Xbox => ("Xbox", "Always emulate Xbox controllers."),
		GamepadEmulation::Playstation => (
			"PlayStation",
			"Always emulate PlayStation controllers (motion and touchpad).",
		),
		GamepadEmulation::Nintendo => ("Nintendo", "Always emulate Nintendo controllers."),
	}
}

fn motion_profile(profile: MotionProfile) -> (&'static str, &'static str) {
	match profile {
		MotionProfile::Off => ("Off", "An Xbox controller without motion."),
		MotionProfile::Dualsense => ("DualSense", "A DualSense (PS5) controller."),
		MotionProfile::Dualshock4 => ("DualShock 4", "A DualShock 4 (PS4) controller."),
		MotionProfile::SwitchPro => ("Switch Pro Controller", "A Nintendo Switch Pro Controller."),
		MotionProfile::SteamController => (
			"Steam Controller",
			"A Steam Controller (2026 model); only Steam and SDL see it.",
		),
	}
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
	let sections = vec![
		section("general", "General", "Host identity and power management."),
		section("network", "Network", "Address, ports and client timeout."),
		section(
			"security",
			"Pairing & security",
			"Client pairing, TLS identity and stream encryption.",
		),
		section(
			"video",
			"Video",
			"Forward error correction, packet size and GPU queues.",
		),
		section(
			"audio",
			"Audio",
			"Audio quality for clients that do not choose one, and the client microphone.",
		),
		section(
			"input",
			"Input & controllers",
			"Virtual controllers and the Home button shortcut.",
		),
		section(
			"display",
			"Compositor & display",
			"GPU selection, capture, HDR and window focus.",
		),
		section("keyboard", "Keyboard", "XKB layout of the streaming session."),
		section("applications", "Applications", "Applications offered to clients."),
		section(
			"desktop",
			"Desktop Mode",
			"Stream your logged-in desktop as its own entry.",
		),
		section(
			"scanners",
			"Application discovery",
			"Scanners that find installed games and keep the application list current.",
		),
		section(
			"web",
			"Web management",
			"Address, HTTPS and allowed host names for this web interface.",
		),
		section(
			"history",
			"Session history",
			"How long finished sessions are kept and what is recorded about them.",
		),
		section(
			"frame_limit",
			"Frame limiting",
			"Cap the frame rate of launched games so they don't render frames the stream can't send.",
		),
		section(
			"sandbox",
			"Application sandbox",
			"Game Mode applications run in a sandbox that only sees the stream's controllers.",
		),
		section("diagnostics", "Diagnostics", "Logging for performance investigation."),
	];

	let port =
		|path: &str, section: &str, label: &str, help: &str| Field::new(path, section, label, help, FieldKind::Port);
	let fields = vec![
		Field::new(
			"name",
			"general",
			"Host name",
			"Name shown to clients and advertised on the network.",
			text(false, Some("Pyroshine"), &[]),
		),
		Field::new(
			"inhibit_sleep",
			"general",
			"Prevent sleep while streaming",
			"Ask logind to block suspend during a session. Needs the shipped polkit rule and pyroshine group access.",
			FieldKind::Bool,
		),
		Field::new(
			"address",
			"network",
			"Bind address",
			"IP address for the GameStream and stream listeners. 0.0.0.0 is IPv4 only; :: listens on IPv4 and IPv6.",
			text(false, Some("0.0.0.0"), &["0.0.0.0", "::"]),
		)
		.caution("Clients must be able to reach this address."),
		port(
			"webserver.port",
			"network",
			"HTTP port",
			"GameStream HTTP API and host-local revocation (TCP).",
		)
		.caution("Clients and firewalls expect the default ports unless reconfigured."),
		port(
			"webserver.port_https",
			"network",
			"HTTPS port",
			"GameStream HTTPS API (TCP).",
		)
		.caution("Clients and firewalls expect the default ports unless reconfigured."),
		port("stream.port", "network", "RTSP port", "Stream negotiation (TCP)."),
		port("stream.video.port", "network", "Video port", "Video stream (UDP)."),
		port("stream.audio.port", "network", "Audio port", "Audio stream (UDP)."),
		port("stream.control.port", "network", "Control port", "Input and control stream (UDP)."),
		port(
			"stream.audio.microphone_port",
			"network",
			"Microphone port",
			"Client microphone stream (UDP), used while the microphone is on.",
		),
		Field::new(
			"stream.timeout",
			"network",
			"Client timeout",
			"Seconds without a ping before a client counts as disconnected. The game keeps running so the client can resume.",
			integer(1.0, 86_400.0, Some("s")),
		),
		Field::new(
			"management.tray",
			"general",
			"Desktop tray icon",
			"Show a tray icon and pairing notifications on your desktop.",
			FieldKind::Bool,
		),
		Field::new(
			"management.enabled",
			"web",
			"Web management interface",
			"Serve this interface. Without it, manage Pyroshine with the tray and `pyroshine pair`.",
			FieldKind::Bool,
		)
		.caution("Turning it off closes this page after the restart."),
		Field::new(
			"management.address",
			"web",
			"Listen address",
			"127.0.0.1 keeps it on this computer; reach it from elsewhere through an SSH tunnel or VPN. \
			 Any other address requires HTTPS.",
			text(false, Some("127.0.0.1"), &["127.0.0.1", "::1", "0.0.0.0", "::"]),
		)
		.caution("Another address shows the sign-in page to your network; use a strong password."),
		port(
			"management.port",
			"web",
			"Port",
			"TCP port of this interface (default 47990).",
		),
		Field::new(
			"management.tls",
			"web",
			"HTTPS",
			"Serve HTTPS. Required when the listen address is not a loopback address.",
			FieldKind::Bool,
		),
		Field::new(
			"management.certificate",
			"web",
			"HTTPS certificate",
			"PEM certificate for HTTPS. Empty uses the server's own certificate, which browsers show a \
			 warning for until you accept it.",
			path(true, true, false),
		)
		.advanced(),
		Field::new(
			"management.private_key",
			"web",
			"HTTPS private key",
			"Private key of the HTTPS certificate (PEM).",
			path(true, true, false),
		)
		.advanced(),
		Field::new(
			"management.browser_streaming",
			"web",
			"Stream to the browser",
			"Let the Play page stream to this browser over WebTransport, on this interface's port over \
			 UDP. Chrome, Edge and Firefox; the page must be opened as localhost or over HTTPS.",
			FieldKind::Bool,
		),
		Field::new(
			"management.allowed_hosts",
			"web",
			"Allowed host names",
			"Further names browsers use to reach this interface, such as streambox.lan or a reverse \
			 proxy's name (name or name:port). Addresses and localhost always work.",
			FieldKind::TextList {
				placeholder: Some("streambox.lan".into()),
			},
		)
		.advanced(),
		Field::new(
			"management.web_root",
			"web",
			"Interface files",
			"Directory holding this interface's files. Empty uses the packaged location.",
			path(true, true, true),
		)
		.advanced(),
		Field::new(
			"history.enabled",
			"history",
			"Record session history",
			"Keep a record of each session: application, client, negotiated mode, reconnects, how it \
			 ended and a performance summary measured on this host.",
			FieldKind::Bool,
		),
		Field::new(
			"history.retention_days",
			"history",
			"Keep sessions for",
			"Sessions older than this are removed.",
			integer(
				f64::from(*crate::management::history::RETENTION_DAYS.start()),
				f64::from(*crate::management::history::RETENTION_DAYS.end()),
				Some("days"),
			),
		),
		Field::new(
			"history.max_sessions",
			"history",
			"Most sessions kept",
			"The oldest sessions are removed beyond this count.",
			integer(
				f64::from(*crate::management::history::MAX_SESSIONS.start()),
				f64::from(*crate::management::history::MAX_SESSIONS.end()),
				None,
			),
		)
		.advanced(),
		Field::new(
			"history.record_client_address",
			"history",
			"Record client addresses",
			"Store each session's client IP address and the name you gave that client.",
			FieldKind::Bool,
		),
		Field::new(
			"webserver.enable_pairing",
			"security",
			"Allow new pairings",
			"Allow new clients to pair. Disable after pairing your devices.",
			FieldKind::Bool,
		),
		Field::new(
			"stream.lan_encryption_mode",
			"security",
			"LAN encryption mode",
			"0: unencrypted video; 1: negotiate encryption; 2: require encrypted RTSP, audio and video. Unset uses 0 (or 1 with the legacy video setting).",
			optional(integer(0.0, 2.0, None), ""),
		),
		Field::new(
			"stream.wan_encryption_mode",
			"security",
			"WAN encryption mode",
			"0: unencrypted video; 1: negotiate encryption; 2: require encrypted RTSP, audio and video. Unset uses 1.",
			optional(integer(0.0, 2.0, None), ""),
		),
		Field::new(
			"stream.video.encrypt",
			"security",
			"Legacy LAN video encryption opt-in",
			"Used only when LAN encryption mode is unset. Prefer the LAN and WAN policies above.",
			FieldKind::Bool,
		).advanced(),
		Field::new(
			"webserver.certificate",
			"security",
			"TLS certificate",
			"Server certificate, created if missing. ~ and environment variables are expanded.",
			path(false, true, false),
		)
		.advanced()
		.caution("Changing the server identity requires pairing every client again."),
		Field::new(
			"webserver.private_key",
			"security",
			"TLS private key",
			"Private key of the server certificate, created if missing. Keep it private.",
			path(false, true, false),
		)
		.advanced()
		.caution("Changing the server identity requires pairing every client again."),
		Field::new(
			"stream.audio.microphone",
			"audio",
			"Client microphone",
			"Let clients that offer it (Pyrolight, Nightjar) send their microphone. Applications hear it as the session's microphone; in Desktop Mode, select \"Pyroshine client microphone\" as the input.",
			FieldKind::Bool,
		),
		Field::new(
			"stream.audio.quality",
			"audio",
			"Quality",
			"Opus bitrate for clients that do not request a quality. Pyrolight chooses its own; any client decodes the higher bitrates.",
			choices(
				&[AudioQuality::Standard, AudioQuality::High, AudioQuality::Maximum],
				audio_quality,
			),
		),
		Field::new(
			"stream.audio.opus_complexity",
			"audio",
			"Opus complexity",
			"Opus encoder CPU and quality tradeoff. Lower values reduce host CPU use; 10 is the default.",
			integer(0.0, 10.0, None),
		),
		Field::new(
			"stream.video.fec_mode",
			"video",
			"Error correction",
			"How video parity (forward error correction) is chosen.",
			choices(&[FecMode::Off, FecMode::Fixed, FecMode::Auto], fec_mode),
		),
		Field::new(
			"stream.video.fec_percentage",
			"video",
			"Parity",
			"Parity as a percentage of data packets in fixed mode; the starting value in automatic mode.",
			integer(0.0, 255.0, Some("%")),
		),
		Field::new(
			"stream.video.fec_min_percentage",
			"video",
			"Automatic minimum",
			"Lower bound for automatic error correction.",
			integer(0.0, 255.0, Some("%")),
		),
		Field::new(
			"stream.video.fec_max_percentage",
			"video",
			"Automatic maximum",
			"Upper bound for automatic error correction; keep it at least the minimum.",
			integer(0.0, 255.0, Some("%")),
		),
		Field::new(
			"stream.video.max_packet_size",
			"video",
			"Packet size cap",
			"Upper bound for the client's video packet size in bytes; 0 disables the cap and values below 200 are ignored. Lower it for VPNs and tunnels with a small MTU.",
			integer(0.0, 65_000.0, Some("bytes")),
		),
		Field::new(
			"stream.video.fec_threads",
			"video",
			"Error correction threads",
			"CPU threads used for error correction on large frames. 0 picks automatically (a quarter of your CPU threads, 1 to 4). Takes effect on the next stream.",
			integer(0.0, 256.0, Some("threads")),
		)
		.advanced(),
		Field::new(
			"stream.video.pyrowave_queue",
			"video",
			"PyroWave GPU queue",
			"GPU queue preference for PyroWave encoding.",
			choices(
				&[
					PyroWaveQueueMode::Auto,
					PyroWaveQueueMode::Graphics,
					PyroWaveQueueMode::Compute,
				],
				queue_mode,
			),
		)
		.advanced(),
		Field::new(
			"stream.video.pyrowave_pacing",
			"video",
			"PyroWave pacing",
			"How fast PyroWave frames are sent. A frame can't be shown until all of it arrives, so on a wired link sending it in a quick burst lowers latency. Takes effect on the next stream.",
			choices(
				&[PyroWavePacing::Auto, PyroWavePacing::Bitrate, PyroWavePacing::Link],
				pacing_mode,
			),
		)
		.advanced(),
		Field::new(
			"stream.video.encoder",
			"video",
			"H.264/HEVC/AV1 encoder",
			"Which encoder implementations encode the conventional codecs. Takes effect after a restart: the startup check decides each codec profile's encoder.",
			choices(
				&[
					EncoderPreference::Auto,
					EncoderPreference::Vulkan,
					EncoderPreference::Vaapi,
					EncoderPreference::Nvenc,
				],
				encoder_preference,
			),
		)
		.advanced(),
		Field::new(
			"stream.video.conversion_queue",
			"video",
			"Color conversion queue",
			"GPU queue for H.264/HEVC/AV1 color conversion.",
			choices(
				&[
					ConversionQueueMode::Auto,
					ConversionQueueMode::Graphics,
					ConversionQueueMode::Compute,
				],
				conversion_mode,
			),
		)
		.advanced(),
		Field::new(
			"stream.control.gamepad.emulation",
			"input",
			"Controller type",
			"Virtual controller family presented to games.",
			choices(
				&[
					GamepadEmulation::Auto,
					GamepadEmulation::Xbox,
					GamepadEmulation::Playstation,
					GamepadEmulation::Nintendo,
				],
				emulation,
			),
		),
		Field::new(
			"stream.control.gamepad.motion_profile",
			"input",
			"Motion controls",
			"With the automatic controller type, a controller of unknown type that has a gyroscope shows as this controller, so games get its motion. Xbox, PlayStation, Nintendo and Steam controllers keep their own type.",
			choices(&MotionProfile::ALL, motion_profile),
		),
		Field::new(
			"stream.control.gamepad.home_button.trigger",
			"input",
			"Home shortcut",
			"Button combination that sends Home/Guide. Unset keeps older configurations working: a nonzero hold time selects Hold Back.",
			match choices(
				&[HomeTrigger::Disabled, HomeTrigger::HoldBack, HomeTrigger::BackStart],
				home_trigger,
			) {
				FieldKind::Choice { options, .. } => FieldKind::Choice {
					options,
					unset_label: Some("Legacy (from hold time)".into()),
				},
				kind => kind,
			},
		),
		Field::new(
			"stream.control.gamepad.home_button.hold_ms",
			"input",
			"Hold time",
			"How long the shortcut must be held. 0 disables the shortcut for every trigger.",
			integer(0.0, 10_000.0, Some("ms")),
		),
		Field::new(
			"stream.control.gamepad.home_button.rumble_duration_ms",
			"input",
			"Activation rumble",
			"Length of the rumble pulse when the shortcut fires; 0 disables it.",
			integer(0.0, 5_000.0, Some("ms")),
		),
		Field::new(
			"stream.control.gamepad.home_button.rumble_intensity",
			"input",
			"Rumble strength",
			"Strength of the activation pulse.",
			FieldKind::Number {
				min: 0.0,
				max: 1.0,
				step: 0.05,
				unit: None,
				optional: false,
			},
		),
		Field::new(
			"stream.control.gamepad.home_button.suppress_home",
			"input",
			"Ignore the physical Home button",
			"Drop the client's physical Home/Guide button. The shortcut still works.",
			FieldKind::Bool,
		),
		Field::new(
			"compositor.gpu",
			"display",
			"GPU",
			"Render node path (/dev/dri/renderD128), node name, or part of the device's uevent (such as a PCI ID). Unset selects automatically.",
			text(true, Some("Automatic"), &["/dev/dri/renderD128", "/dev/dri/renderD129"]),
		)
		.caution("The capture GPU must be the GPU Vulkan encodes on, or startup fails."),
		Field::new(
			"compositor.hdr",
			"display",
			"HDR",
			"Allow HDR when the GPU and client support it. Disabling it stops advertising HDR.",
			FieldKind::Bool,
		),
		Field::new(
			"compositor.steam_mode",
			"display",
			"Steam mode",
			"Steam window filtering and Steam-controlled focus, like Gamescope's -e.",
			FieldKind::Bool,
		),
		Field::new(
			"compositor.virtual_connector_strategy",
			"display",
			"Window focus",
			"Focus policy when Steam mode is off.",
			choices(
				&[
					VirtualConnectorStrategy::SingleApplication,
					VirtualConnectorStrategy::SteamControlled,
					VirtualConnectorStrategy::PerAppId,
					VirtualConnectorStrategy::PerWindow,
				],
				connector_strategy,
			),
		)
		.advanced(),
		Field::new(
			"compositor.capture_mode",
			"display",
			"Capture",
			"How frames are captured.",
			choices(&[CaptureMode::Auto, CaptureMode::Composited], capture_mode),
		)
		.advanced()
		.caution("Always compositing costs GPU time; use it to diagnose capture problems."),
		Field::new(
			"desktop.enabled",
			"desktop",
			"Offer Desktop Mode",
			"Offer Desktop Mode on KDE Plasma or GNOME (Wayland). While streaming, a virtual display sized for the client replaces your monitors, which come back when the stream ends.",
			FieldKind::Bool,
		),
        Field::new(
            "desktop.disconnect_grace_secs", "desktop", "Reconnect grace",
            "How long to keep the virtual display after the client disconnects, so it can reconnect. 0 restores your monitors right away. Ending the session always restores them immediately.",
            integer(0.0,86400.0,Some("s")),
        ),
		Field::new(
			"desktop.title",
			"desktop",
			"Entry title",
			"Name of the Desktop Mode entry in the client's app list. Changing it also changes the entry's ID.",
			text(false, Some("Desktop Mode"), &[]),
		),
		Field::new(
			"desktop.input",
			"desktop",
			"Remote control",
			"Let the client use the desktop's keyboard and pointer. Off streams the desktop view-only.",
			FieldKind::Bool,
		),
		Field::new(
			"desktop.audio",
			"desktop",
			"Desktop audio",
			"Send desktop sound to the client during Desktop Mode, then switch it back afterward. Off leaves host audio alone.",
			FieldKind::Bool,
		),
		Field::new(
			"sandbox.devices",
			"sandbox",
			"Extra devices",
			"More device nodes or folders to show in the sandbox's /dev, for example /dev/ttyACM0. The GPU, /dev/fuse, /dev/ntsync and sound devices are always there. Takes effect at the next launch.",
			FieldKind::PathList { expands: false },
		)
		.advanced(),
		Field::new(
			"frame_limit.mode",
			"frame_limit",
			"Frame limit",
			"Limit games launched by Pyroshine to this frame rate, saving GPU time on frames the stream would drop. Takes effect the next time a game is launched. Games can override it.",
			choices(
				&[FrameLimitMode::Off, FrameLimitMode::Stream, FrameLimitMode::Custom],
				frame_limit_mode,
			),
		),
		Field::new(
			"frame_limit.fps",
			"frame_limit",
			"Custom FPS",
			"Frame rate for the custom frame limit.",
			integer(10.0, 1000.0, Some("FPS")),
		),
		Field::new(
			"frame_limit.method",
			"frame_limit",
			"Limiter",
			"How the limit is enforced. Values set in your user environment (DXVK_FRAME_RATE, VKD3D_FRAME_RATE, MangoHud configuration) and game launch options take precedence. See the health check for what is available.",
			choices(&[FrameLimitMethod::Proton, FrameLimitMethod::Mangohud], frame_limit_method),
		),
		Field::new(
			"compositor.vrr_capture",
			"display",
			"VRR capture",
			"Presentation-driven capture for clients that request VRR presentation, such as Pyrolight.",
			choices(&[VrrCapture::Auto, VrrCapture::Off], vrr_capture),
		)
		.advanced(),
		Field::new(
			"compositor.detached_frame_rate",
			"display",
			"Frame rate without a client",
			"Frame rate while no client is connected, to save power. 0 keeps the stream's frame rate. Games that don't wait for the compositor ignore this.",
			integer(0.0, 1000.0, Some("FPS")),
		)
		.advanced(),
		Field::new(
			"compositor.keyboard.layout",
			"keyboard",
			"Layout",
			"XKB layout, for example us or de; empty uses the host's keyboard layout (localectl).",
			text(false, Some("host layout"), &["us", "gb", "de", "fr", "es", "it", "jp"]),
		),
		Field::new(
			"compositor.keyboard.variant",
			"keyboard",
			"Variant",
			"XKB layout variant; empty uses the layout's default.",
			text(false, None, &[]),
		),
		Field::new(
			"compositor.keyboard.model",
			"keyboard",
			"Model",
			"XKB keyboard model; empty uses XKB's default.",
			text(false, None, &[]),
		),
		Field::new(
			"compositor.keyboard.options",
			"keyboard",
			"Options",
			"XKB options such as caps:escape. Unset uses none.",
			text(true, None, &["caps:escape", "compose:ralt"]),
		),
		Field::new(
			APPLICATIONS,
			"applications",
			"Applications",
			"Applications you define. Discovered games are listed with them; a discovered game with the same title as one of these is replaced by it.",
			FieldKind::Applications {
				item: application_fields(),
			},
		),
		Field::new(
			OVERRIDES,
			"applications",
			"Discovered application overrides",
			"Sparse overrides by catalog key. Omitted values inherit; changes take effect after restart.",
			FieldKind::Applications { item: override_fields() },
		),
		Field::new(
			SCANNERS,
			"scanners",
			"Scanners",
			"Launchers whose installed games are offered to clients. Adding or editing a scanner takes effect after a restart; installed and removed games do not need one.",
			FieldKind::Scanners {
				variants: scanner_variants(),
			},
		),
		Field::new(
			"library.auto_refresh",
			"scanners",
			"Follow installs automatically",
			"Update the application list when games are installed, removed or renamed, without restarting Pyroshine. When off, use Rescan on the Applications page.",
			FieldKind::Bool,
		),
		Field::new(
			"library.poll_interval_secs",
			"scanners",
			"Periodic check",
			"Seconds between checks for changes that file notifications miss (network drives, libraries that appear later). Only metadata is compared; a launcher is scanned again only if it changed.",
			integer(
				*crate::app_scanner::service::POLL_INTERVAL_SECS.start() as f64,
				*crate::app_scanner::service::POLL_INTERVAL_SECS.end() as f64,
				Some("s"),
			),
		)
		.advanced(),
		Field::new(
			"stream.video.log_stats",
			"diagnostics",
			"Periodic statistics",
			"Log five-second capture, pipeline, transport and runtime summaries. Disabling also skips their collection.",
			FieldKind::Bool,
		),
		Field::new(
			"stream.video.log_frame_spikes",
			"diagnostics",
			"Frame spike warnings",
			"Warn when one frame's encoding and packetization exceeds the frame budget.",
			FieldKind::Bool,
		)
		.advanced(),
	];

	ConfigSchema {
		sections,
		fields: fields.into_iter().map(|field| field.0).collect(),
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use std::collections::BTreeSet;

	use serde_json::{Value, json};

	use super::*;
	use crate::config::Config;

	/// A configuration in which every optional setting is set and every list
	/// and scanner type is present, so its serialization names every setting.
	pub(crate) fn complete_config() -> Value {
		let mut config = serde_json::to_value(Config::default()).unwrap();
		config["compositor"]["gpu"] = json!("/dev/dri/renderD128");
		config["management"]["certificate"] = json!("/tmp/web.pem");
		config["management"]["private_key"] = json!("/tmp/web.key");
		config["management"]["web_root"] = json!("/usr/share/pyroshine/web");
		config["management"]["allowed_hosts"] = json!(["streambox.lan"]);
		config["compositor"]["keyboard"]["options"] = json!("caps:escape");
		config["stream"]["control"]["gamepad"]["home_button"]["trigger"] = json!("back_start");
		config["stream"]["lan_encryption_mode"] = json!(0);
		config["stream"]["wan_encryption_mode"] = json!(2);
		config["sandbox"] = json!({"devices": ["/dev/ttyACM0"]});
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
		});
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
