use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub use crate::app_scanner::ApplicationScannerConfig;
pub use crate::app_scanner::LibraryConfig;
pub use crate::app_scanner::lutris::LutrisApplicationScannerConfig;
pub use crate::app_scanner::overrides::ApplicationOverride;
pub use crate::app_scanner::steam::SteamApplicationScannerConfig;
pub use crate::management::history::HistoryConfig;
pub use crate::management::web::ManagementConfig;
pub use crate::profiles::ProfilesConfig;
pub use crate::sandbox::SandboxConfig;
pub use crate::session::application::{ApplicationConfig, SessionMode};
pub use crate::session::capture::portal::DesktopConfig;
use crate::session::compositor::CompositorConfig;
pub use crate::session::frame_limit::FrameLimitConfig;
use crate::session::stream::StreamConfig;
pub use crate::session::stream::control::input::gamepad::GamepadConfig;
use crate::session::stream::video::EncoderTable;
use crate::webserver::WebserverConfig;

/// The configuration file: user-editable settings, not yet checked (see
/// [`ValidatedConfig`] and [`RuntimeConfig`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
	/// Name of the Moonshine host.
	pub name: String,

	/// Address to bind to.
	///
	/// Use IPv4 (eg. `0.0.0.0`) for IPv4-only, or IPv6 (eg. `::`) for dual-stack (IPv4 + IPv6).
	pub address: String,

	/// Configuration for the webserver.
	pub webserver: WebserverConfig,

	/// The web management interface (separate from the GameStream webserver).
	pub management: ManagementConfig,

	/// The persistent session history.
	pub history: HistoryConfig,

	/// Configuration for the streams.
	pub stream: StreamConfig,

	/// List of applications to expose to clients.
	#[serde(rename = "application")]
	pub applications: Vec<ApplicationConfig>,

	/// List of scanners that dynamically adds applications when started.
	#[serde(rename = "application_scanner")]
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	pub application_scanners: Vec<ApplicationScannerConfig>,

	/// Persistent overrides of discovered applications by catalog key.
	#[serde(rename = "application_override", default)]
	pub application_overrides: Vec<ApplicationOverride>,

	/// How the application catalog follows launcher changes.
	pub library: LibraryConfig,

	/// Configuration for the compositor.
	pub compositor: CompositorConfig,

	/// Desktop Mode: streaming the running desktop (off by default).
	pub desktop: DesktopConfig,

	/// Optional frame limiting of launched applications (off by default).
	pub frame_limit: FrameLimitConfig,

	/// Inhibit system sleep (suspend) while a session is active.
	///
	/// Pyroshine asks logind to block sleep for the duration of a stream. This
	/// requires the server to run in the `pyroshine` group and the polkit rule
	/// shipped with Pyroshine to be installed (handled by the packages and the
	/// NixOS module). Set to `false` to disable.
	#[serde(default = "default_inhibit_sleep")]
	pub inhibit_sleep: bool,

	/// The sandbox every Game Mode application runs in: only the session's own gamepads, and
	/// profiles.
	#[serde(default)]
	pub sandbox: SandboxConfig,

	/// What the profiles, a home folder of its own per person, share. The prereleases of 0.27 called
	/// the table `[consoles]`.
	#[serde(alias = "consoles")]
	pub profiles: ProfilesConfig,
}

fn default_inhibit_sleep() -> bool {
	true
}

impl Config {
	pub fn read_from_file<P: AsRef<Path>>(file: P) -> Result<Config, ConfigError> {
		let path = file.as_ref();
		let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
			path: path.to_path_buf(),
			source,
		})?;
		toml::from_str(&text).map_err(|source| ConfigError::Parse {
			path: path.to_path_buf(),
			source: Box::new(source),
		})
	}

	/// Read the configuration file, writing a default one first if there is
	/// none, and check it.
	pub fn load_or_create(path: &Path) -> Result<ValidatedConfig, ConfigError> {
		if path.exists() {
			return ValidatedConfig::new(Self::read_from_file(path)?);
		}
		tracing::info!(
			"No config file found at {}, creating a default config file.",
			path.display()
		);
		let config = Self::default();
		let text = created_text(&config)?;
		let write = || {
			if let Some(directory) = path.parent() {
				std::fs::create_dir_all(directory)?;
			}
			std::fs::write(path, text)
		};
		write().map_err(|source| ConfigError::Create {
			path: path.to_path_buf(),
			source,
		})?;
		ValidatedConfig::new(config)
	}

	/// Reject settings that would otherwise fail only once a client connects:
	/// listeners that cannot bind together or that clients cannot be told
	/// about, a bind address the stream listeners cannot parse, or a client
	/// timeout outside its safe domain. Values with a documented fallback (for
	/// example an undersized `max_packet_size`, which is ignored) are left to it.
	///
	/// Startup and the management interface both apply this check, so a setting
	/// is rejected with the same reason wherever it is entered.
	pub fn validate(&self) -> Result<(), String> {
		if !(0..=10).contains(&self.stream.audio.opus_complexity) {
			return Err("stream.audio.opus_complexity must be between 0 and 10".into());
		}
		if self.desktop.disconnect_grace_secs > 86400 {
			return Err("desktop.disconnect_grace_secs must be between 0 and 86400".into());
		}

		for (name, seconds) in [
			("pause_after_disconnect_secs", self.stream.pause_after_disconnect_secs),
			("close_after_disconnect_secs", self.stream.close_after_disconnect_secs),
		] {
			if seconds > 86400 {
				return Err(format!("stream.{name} must be between 0 and 86400"));
			}
		}

		crate::session::stream::control::validate_pc_commands(&self.stream.control.commands)?;

		self.address
			.parse::<std::net::IpAddr>()
			.map_err(|error| format!("address '{}' is not an IP address: {error}", self.address))?;
		self.management.validate()?;
		self.history.validate()?;
		self.sandbox.validate()?;
		self.profiles.validate()?;

		for (path, mode) in [
			("stream.lan_encryption_mode", self.stream.lan_encryption_mode),
			("stream.wan_encryption_mode", self.stream.wan_encryption_mode),
		] {
			if mode.is_some_and(|mode| mode > 2) {
				return Err(format!("{path} must be 0, 1 or 2"));
			}
		}
		let tcp = [
			("webserver.port", self.webserver.port),
			("webserver.port_https", self.webserver.port_https),
			("stream.port", self.stream.port),
		];
		if self.management.enabled
			&& let Some((name, _)) = tcp.iter().find(|(_, port)| *port == self.management.port)
		{
			return Err(format!(
				"management.port and {name} both use TCP port {}",
				self.management.port
			));
		}
		let mut udp = vec![
			("stream.video.port", self.stream.video.port),
			("stream.audio.port", self.stream.audio.port),
			("stream.control.port", self.stream.control.port),
		];
		if self.stream.audio.microphone {
			udp.push(("stream.audio.microphone_port", self.stream.audio.microphone_port));
		}
		for (protocol, ports) in [("TCP", tcp.to_vec()), ("UDP", udp)] {
			for (index, (name, port)) in ports.iter().enumerate() {
				// Clients are told these ports (RTSP SETUP, serverinfo); an
				// ephemeral port would be advertised as 0 and be unreachable.
				if *port == 0 {
					return Err(format!("{name} must be a fixed port between 1 and 65535, not 0"));
				}
				if let Some((other, _)) = ports[index + 1..].iter().find(|(_, other)| other == port) {
					return Err(format!("{name} and {other} both use {protocol} port {port}"));
				}
			}
		}
		let poll = crate::app_scanner::service::POLL_INTERVAL_SECS;
		if !poll.contains(&self.library.poll_interval_secs) {
			return Err(format!(
				"library.poll_interval_secs must be between {} and {} seconds, not {}",
				poll.start(),
				poll.end(),
				self.library.poll_interval_secs
			));
		}
		self.frame_limit.validate()?;
		self.stream.control.gamepad.touchpad.validate()?;
		for application in &self.applications {
			let owner = format!("application '{}'", application.title);
			application.frame_limit.validate(&owner)?;
			application.gamepad.validate(&owner)?;
			crate::session::application::validate_environment(&application.env, &owner)?;
			crate::session::application::validate_prep_commands(&application.prep_command, &owner)?;
			if let Some(profile) = &application.profile {
				crate::profiles::validate_id(profile).map_err(|e| format!("profile of {owner}: {e}"))?;
			}
		}
		for scanner in &self.application_scanners {
			let owner = format!("the {} scanner", scanner.kind().id());
			scanner.frame_limit().validate(&owner)?;
			crate::session::application::validate_environment(scanner.env(), &owner)?;
			crate::session::application::validate_prep_commands(scanner.prep_commands(), &owner)?;
			if let Some(profile) = scanner.profile() {
				crate::profiles::validate_id(profile).map_err(|e| format!("profile of {owner}: {e}"))?;
			}
		}
		let mut override_keys = std::collections::HashSet::new();
		for entry in &self.application_overrides {
			entry.validate()?;
			if !override_keys.insert(&entry.key) {
				return Err(format!("duplicate application_override key: {}", entry.key));
			}
		}
		if !STREAM_TIMEOUT_SECS.contains(&self.stream.timeout) {
			return Err(format!(
				"stream.timeout must be between {} and {} seconds, not {}",
				STREAM_TIMEOUT_SECS.start(),
				STREAM_TIMEOUT_SECS.end(),
				self.stream.timeout
			));
		}
		Ok(())
	}

	/// The configured entries clients are offered: `[[application]]`, then
	/// the Desktop Mode entry when `[desktop]` enables it and no application
	/// entry already streams the desktop.
	pub fn offered_applications(&self) -> Vec<ApplicationConfig> {
		let mut applications = self.applications.clone();
		if self.desktop.enabled && !applications.iter().any(|a| a.mode == SessionMode::Desktop) {
			applications.push(ApplicationConfig {
				title: self.desktop.title.clone(),
				mode: SessionMode::Desktop,
				..Default::default()
			});
		}
		applications
	}

	/// Expand `~` and environment variables in the TLS identity paths.
	fn resolve_paths(&mut self) -> Result<(), ConfigError> {
		let expand = |setting: &'static str, path: &mut PathBuf| {
			*path = shellexpand::full(&path.to_string_lossy())
				.map_err(|source| ConfigError::Path { setting, source })?
				.as_ref()
				.into();
			Ok(())
		};
		expand("webserver.certificate", &mut self.webserver.certificate)?;
		expand("webserver.private_key", &mut self.webserver.private_key)
	}
}

/// Why the configuration cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
	#[error("cannot read the configuration file {}: {source}", path.display())]
	Read { path: PathBuf, source: std::io::Error },
	#[error("cannot parse the configuration file {}: {source}", path.display())]
	Parse {
		path: PathBuf,
		source: Box<toml::de::Error>,
	},
	#[error("cannot create the configuration file {}: {source}", path.display())]
	Create { path: PathBuf, source: std::io::Error },
	#[error("cannot serialize the default configuration: {0}")]
	Serialize(#[from] toml::ser::Error),
	#[error("cannot expand {setting}: {source}")]
	Path {
		setting: &'static str,
		source: shellexpand::LookupError<std::env::VarError>,
	},
	#[error("invalid configuration: {0}")]
	Invalid(String),
}

/// Settings that passed [`Config::validate`], with paths expanded.
///
/// [`Config`] is what the file says; services are built only from this type,
/// so none of them can start from unchecked settings.
#[derive(Clone, Debug)]
pub struct ValidatedConfig(Config);

impl ValidatedConfig {
	pub fn new(mut config: Config) -> Result<Self, ConfigError> {
		config.resolve_paths()?;
		config.validate().map_err(ConfigError::Invalid)?;
		Ok(Self(config))
	}
}

impl std::ops::Deref for ValidatedConfig {
	type Target = Config;

	fn deref(&self) -> &Config {
		&self.0
	}
}

/// What the startup probes found this host can do.
#[derive(Clone, Debug, Default)]
pub struct HostCapabilities {
	/// Codec profile bits (`healthcheck::CODEC_*`) that passed their probe.
	pub supported_codecs: u32,
	/// The GPU and encoders can stream HDR.
	pub hdr: bool,
	/// DMA-BUF import, without which no stream is possible.
	pub dma_buf: bool,
	pub gpu_name: String,
	/// The encoder backend that passed for each conventional profile.
	pub encoder_table: EncoderTable,
}

/// The configuration a server runs with: checked settings and what its host
/// can do. Derived at startup and never written back to the file.
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
	pub settings: ValidatedConfig,
	pub host: HostCapabilities,
}

impl RuntimeConfig {
	/// HDR is advertised only when the host supports it and the operator
	/// left it enabled.
	pub fn hdr_advertised(&self) -> bool {
		self.host.hdr && self.settings.compositor.hdr
	}
}

/// Safe domain of `[stream].timeout`, the active client's liveness deadline.
/// Zero would retire every authenticated client immediately; the upper bound
/// (one day) keeps deadline arithmetic far from overflow and matches the
/// management editor's range.
pub const STREAM_TIMEOUT_SECS: std::ops::RangeInclusive<u64> = 1..=86_400;

impl Default for Config {
	fn default() -> Self {
		Self {
			name: "Pyroshine".to_string(),
			// IPv4-only by default; set to `::` to bind dual-stack (the webserver
			// disables IPV6_V6ONLY, so that single address covers both).
			address: "0.0.0.0".to_string(),
			webserver: Default::default(),
			management: Default::default(),
			history: Default::default(),
			stream: Default::default(),
			applications: vec![ApplicationConfig {
				title: "Steam".to_string(),
				command: vec![
					"/usr/bin/steam".to_string(),
					"-steamos3".to_string(),
					"steam://open/bigpicture".to_string(),
				],
				boxart: None,
				..Default::default()
			}],
			application_scanners: vec![ApplicationScannerConfig::Steam(SteamApplicationScannerConfig {
				library: "$HOME/.local/share/Steam".into(),
				command: vec![
					"/usr/bin/steam".to_string(),
					"-steamos3".to_string(),
					"-bigpicture".to_string(),
					"steam://rungameid/{game_id}".to_string(),
				],
				pre_command: Vec::new(),
				post_command: Vec::new(),
				prep_command: Vec::new(),
				stdout: None,
				stderr: None,
				launch_timeout_secs: 2,
				frame_limit: Default::default(),
				env: Default::default(),
				profile: None,
			})],
			application_overrides: Vec::new(),
			library: LibraryConfig::default(),
			compositor: CompositorConfig::default(),
			desktop: DesktopConfig::default(),
			frame_limit: FrameLimitConfig::default(),
			inhibit_sleep: true,
			sandbox: SandboxConfig::default(),
			profiles: ProfilesConfig::default(),
		}
	}
}

/// The text of a new configuration file: the default settings, without the lists of tables that are
/// empty. `key = []` would make a `[[key]]` table, which the guides show for these lists, a second
/// definition of the key, and the file could not be read any more.
fn created_text(config: &Config) -> Result<String, toml::ser::Error> {
	let text = toml::to_string_pretty(config)?;
	let Ok(mut document) = text.parse::<toml_edit::DocumentMut>() else {
		return Ok(text);
	};
	for path in [&["application_override"][..], &["stream", "control", "command"]] {
		let (key, tables) = path.split_last().expect("a path has a key");
		let table = tables
			.iter()
			.try_fold(document.as_item_mut(), |item, name| item.get_mut(name));
		if let Some(table) = table.and_then(toml_edit::Item::as_table_like_mut)
			&& table
				.get(key)
				.and_then(toml_edit::Item::as_array)
				.is_some_and(toml_edit::Array::is_empty)
		{
			table.remove(key);
		}
	}
	Ok(document.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn gamepad_overrides_distinguish_inherit_from_auto() {
		use crate::session::stream::control::input::gamepad::{
			GamepadEmulation, MotionProfile, PlayStationFallback, SonyTransport, XboxFallback,
		};
		use crate::session::stream::control::input::touchpad::{TouchpadGesture, TouchpadMode, TouchpadToggle};

		let config: Config = toml::from_str(
			r#"
[stream.control.gamepad]
emulation = "xbox"
xbox_fallback = "xbox_elite"
playstation_fallback = "dualsense_edge"
touchpad_mode = "both"
touchpad_sensitivity = 160
touchpad_options_switch = "on"

[[application]]
title = "Inherit"
command = ["game"]

[[application]]
title = "Auto"
command = ["game"]
gamepad_emulation = "auto"
gamepad_xbox_fallback = "xbox"
gamepad_playstation_fallback = "dualsense"
gamepad_sony_transport = "usb"
touchpad_mode = "native"
touchpad_options_switch = "off"

[[application_override]]
key = "lutris:game"
gamepad_emulation = "auto"
gamepad_xbox_fallback = "xbox"
gamepad_motion_profile = "dualsense_edge"
gamepad_sony_transport = "usb"
touchpad_scroll = "off"
touchpad_options_switch = "l3_r3"
"#,
		)
		.unwrap();
		config.validate().unwrap();
		let resolve = |app: &ApplicationConfig| {
			let mut gamepad = config.stream.control.gamepad.clone();
			app.apply_gamepad_settings(&mut gamepad);
			gamepad
		};
		let inherited = resolve(&config.applications[0]);
		assert_eq!(inherited.emulation, GamepadEmulation::Xbox);
		assert_eq!(inherited.sony_transport, SonyTransport::Bluetooth);
		assert_eq!(inherited.xbox_fallback, XboxFallback::XboxElite);
		assert_eq!(inherited.playstation_fallback, PlayStationFallback::DualsenseEdge);
		assert_eq!(inherited.touchpad.touchpad_mode, TouchpadMode::Both);
		assert_eq!(inherited.touchpad.touchpad_options_switch, TouchpadToggle::Options);
		assert_eq!(inherited.touchpad.touchpad_scroll, TouchpadGesture::On);
		let auto = resolve(&config.applications[1]);
		assert_eq!(auto.emulation, GamepadEmulation::Auto);
		assert_eq!(auto.sony_transport, SonyTransport::Usb);
		assert_eq!(auto.xbox_fallback, XboxFallback::Xbox);
		assert_eq!(auto.playstation_fallback, PlayStationFallback::Dualsense);
		assert_eq!(auto.motion_profile, MotionProfile::Dualsense);
		assert_eq!(auto.touchpad.touchpad_mode, TouchpadMode::Native);
		assert_eq!(auto.touchpad.touchpad_sensitivity, 160);
		assert_eq!(auto.touchpad.touchpad_options_switch, TouchpadToggle::Disabled);
		let mut discovered = ApplicationConfig::default();
		config.application_overrides[0].apply(&mut discovered);
		let discovered = resolve(&discovered);
		assert_eq!(discovered.emulation, GamepadEmulation::Auto);
		assert_eq!(discovered.sony_transport, SonyTransport::Usb);
		assert_eq!(discovered.xbox_fallback, XboxFallback::Xbox);
		assert_eq!(discovered.motion_profile, MotionProfile::DualsenseEdge);
		assert_eq!(discovered.touchpad.touchpad_scroll, TouchpadGesture::Off);
		assert_eq!(discovered.touchpad.touchpad_options_switch, TouchpadToggle::L3R3);
	}

	#[test]
	fn desktop_mode_is_offered_once_after_the_configured_entries_when_enabled() {
		let mut config = Config::default();
		assert!(
			config.offered_applications().iter().all(|a| a.mode.is_game()),
			"Desktop Mode is off by default"
		);
		config.desktop.enabled = true;
		let offered = config.offered_applications();
		let last = offered.last().unwrap();
		assert_eq!((last.title.as_str(), last.mode), ("Desktop Mode", SessionMode::Desktop));
		assert_eq!(offered.len(), config.applications.len() + 1);
		// A configured desktop entry is the user's choice of title; no second one.
		config.applications.push(ApplicationConfig {
			title: "My desktop".into(),
			mode: SessionMode::Desktop,
			..Default::default()
		});
		let offered = config.offered_applications();
		assert_eq!(offered.iter().filter(|a| a.mode == SessionMode::Desktop).count(), 1);
		assert_eq!(offered.last().unwrap().title, "My desktop");
	}

	#[test]
	fn application_mode_round_trips_and_defaults_to_game() {
		let entry: ApplicationConfig = toml::from_str("title = \"Desk\"\ncommand = []\nmode = \"desktop\"\n").unwrap();
		assert_eq!(entry.mode, SessionMode::Desktop);
		let game: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"/bin/game\"]\n").unwrap();
		assert_eq!(game.mode, SessionMode::Game);
		assert!(
			!toml::to_string(&game).unwrap().contains("mode"),
			"Game Mode stays implicit"
		);
	}

	#[test]
	fn desktop_encoder_and_gpu_defaults_are_independent() {
		use crate::session::stream::video::EncoderPreference;
		let legacy: Config = toml::from_str("[stream.video]\nencoder = \"nvenc\"\n[desktop]\nenabled = true").unwrap();
		assert_eq!(legacy.stream.video.encoder, EncoderPreference::Nvenc);
		assert_eq!(legacy.desktop.encoder, EncoderPreference::Auto);
		assert_eq!(legacy.desktop.gpu, None);
		let explicit: Config = toml::from_str(
			"[compositor]\ngpu = \"0000:01:00.0\"\n[stream.video]\nencoder = \"nvenc\"\n[desktop]\ngpu = \"0000:00:02.0\"\nencoder = \"vaapi\"",
		).unwrap();
		let roundtrip: Config = toml::from_str(&toml::to_string(&explicit).unwrap()).unwrap();
		assert_eq!(roundtrip.compositor.gpu.as_deref(), Some("0000:01:00.0"));
		assert_eq!(roundtrip.desktop.gpu.as_deref(), Some("0000:00:02.0"));
		assert_eq!(roundtrip.stream.video.encoder, EncoderPreference::Nvenc);
		assert_eq!(roundtrip.desktop.encoder, EncoderPreference::Vaapi);
	}

	#[test]
	fn desktop_grace_defaults_round_trips_and_is_bounded() {
		assert_eq!(Config::default().desktop.disconnect_grace_secs, 30);
		for seconds in [0, 30, 86400] {
			let config: Config = toml::from_str(&format!("[desktop]\ndisconnect_grace_secs = {seconds}")).unwrap();
			assert_eq!(config.validate(), Ok(()));
			let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
			assert_eq!(roundtrip.desktop.disconnect_grace_secs, seconds);
		}
		let mut config = Config::default();
		config.desktop.disconnect_grace_secs = 86401;
		assert!(config.validate().unwrap_err().contains("desktop.disconnect_grace_secs"));
	}

	/// The guides show these lists as `[[…]]` tables. The file that Pyroshine creates must take them.
	#[test]
	fn the_created_file_takes_lists_of_tables_added_by_hand() {
		let created = created_text(&Config::default()).unwrap();
		let added = r#"
[[stream.control.command]]
name = "Lock the screen"
command = ["loginctl", "lock-sessions"]

[[application_override]]
key = "steam:1"
"#;
		let config: Config = toml::from_str(&format!("{created}{added}")).unwrap();
		assert_eq!(config.stream.control.commands.len(), 1);
		assert_eq!(config.application_overrides.len(), 1);
		// Nothing else is left out, and nothing is in another place.
		let whole = toml::to_string_pretty(&Config::default()).unwrap();
		let left_out: Vec<_> = whole
			.lines()
			.filter(|line| !created.lines().any(|kept| kept == *line))
			.collect();
		assert_eq!(left_out, ["application_override = []", "command = []"]);
		let read: Config = toml::from_str(&created).unwrap();
		assert_eq!(toml::to_string_pretty(&read).unwrap(), whole);
	}

	#[test]
	fn default_configuration_is_valid() {
		assert_eq!(Config::default().validate(), Ok(()));
	}

	#[test]
	fn frame_limits_are_off_by_default_validated_and_omitted_when_unset() {
		let config = Config::default();
		assert_eq!(
			config.frame_limit.mode,
			crate::session::frame_limit::FrameLimitMode::Off
		);
		// Existing configurations serialize without any frame limit override.
		let application = toml::to_string(&config.applications[0]).unwrap();
		assert!(!application.contains("frame_limit"), "{application}");
		let parse = |toml: &str| toml::from_str::<Config>(toml).unwrap().validate();
		assert!(
			parse("[frame_limit]\nmode = \"custom\"\nfps = 5")
				.unwrap_err()
				.contains("frame_limit.fps")
		);
		let application = "[[application]]\ntitle = \"Game\"\ncommand = [\"game\"]\nframe_limit_mode = \"custom\"\nframe_limit_fps = 2000";
		assert!(parse(application).unwrap_err().contains("application 'Game'"));
		let scanner =
			"[[application_scanner]]\ntype = \"steam\"\nlibrary = \"/tmp\"\ncommand = [\"steam\"]\nframe_limit_fps = 1";
		assert!(parse(scanner).unwrap_err().contains("steam scanner"));
		let valid = "[frame_limit]\nmode = \"stream\"\nmethod = \"mangohud\"\n\n[[application]]\ntitle = \"Game\"\ncommand = [\"game\"]\nframe_limit_mode = \"off\"";
		let config: Config = toml::from_str(valid).unwrap();
		assert_eq!(config.validate(), Ok(()));
		assert_eq!(
			config.applications[0].frame_limit.frame_limit_mode,
			Some(crate::session::frame_limit::FrameLimitMode::Off)
		);
	}

	/// Review 2026-10-05 CFG-001: a hand-written file is held to the same
	/// safety domains as the management editor: advertised listener ports are
	/// fixed and nonzero, and the client timeout is within 1..=86400 seconds.
	#[test]
	fn unsafe_file_values_fail_with_the_setting_name() {
		let parse = |toml: &str| toml::from_str::<Config>(toml).unwrap().validate();
		for (toml, reason) in [
			("[stream.audio]\nopus_complexity = -1", "stream.audio.opus_complexity"),
			("[stream.audio]\nopus_complexity = 11", "stream.audio.opus_complexity"),
			("[stream.audio]\nopus_complexity = 255", "stream.audio.opus_complexity"),
			("[stream]\ntimeout = 0", "stream.timeout"),
			("[stream]\nlan_encryption_mode = 3", "stream.lan_encryption_mode"),
			("[stream]\nwan_encryption_mode = 3", "stream.wan_encryption_mode"),
			("[stream]\ntimeout = 86401", "stream.timeout"),
			("[stream]\ntimeout = 9223372036854775807", "stream.timeout"),
			(
				"[stream]\npause_after_disconnect_secs = 86401",
				"stream.pause_after_disconnect_secs",
			),
			(
				"[stream]\nclose_after_disconnect_secs = 86401",
				"stream.close_after_disconnect_secs",
			),
			("[library]\npoll_interval_secs = 0", "library.poll_interval_secs"),
			("[library]\npoll_interval_secs = 86401", "library.poll_interval_secs"),
			("[stream]\nport = 0", "stream.port"),
			("[stream.video]\nport = 0", "stream.video.port"),
			("[stream.audio]\nport = 0", "stream.audio.port"),
			("[stream.control]\nport = 0", "stream.control.port"),
			("[stream.audio]\nmicrophone_port = 0", "stream.audio.microphone_port"),
			(
				"[webserver]\nport = 0\nport_https = 47984\ncertificate = \"c\"\nprivate_key = \"k\"",
				"webserver.port",
			),
		] {
			let error = parse(toml).unwrap_err();
			assert!(error.starts_with(reason), "{toml}: {error}");
		}
		for timeout in [1, 60, 86_400] {
			assert_eq!(parse(&format!("[stream]\ntimeout = {timeout}")), Ok(()), "{timeout}");
		}
	}

	#[test]
	fn opus_complexity_defaults_parses_and_validates() {
		assert_eq!(Config::default().stream.audio.opus_complexity, 10);
		for value in [0, 6, 10] {
			let config: Config = toml::from_str(&format!("[stream.audio]\nopus_complexity = {value}")).unwrap();
			assert_eq!(config.stream.audio.opus_complexity, value);
			assert_eq!(config.validate(), Ok(()));
		}
	}

	/// The management editor's range for the timeout is the runtime domain.
	#[test]
	fn timeout_domain_matches_the_editor_schema() {
		let schema = crate::management::schema::config_schema();
		let field = schema
			.fields
			.iter()
			.find(|field| field.path == "stream.timeout")
			.unwrap();
		let moonshine_management::dto::FieldKind::Integer { min, max, .. } = field.kind else {
			panic!("stream.timeout is an integer field");
		};
		assert_eq!(
			(min as u64, max as u64),
			(*STREAM_TIMEOUT_SECS.start(), *STREAM_TIMEOUT_SECS.end())
		);
	}

	#[test]
	fn conflicting_listeners_and_bad_addresses_are_rejected() {
		let mut config = Config::default();
		config.stream.port = config.webserver.port_https;
		assert!(config.validate().unwrap_err().contains("TCP port"));

		let mut config = Config::default();
		config.stream.audio.port = config.stream.control.port;
		assert!(config.validate().unwrap_err().contains("UDP port"));

		// The microphone port counts only while the microphone is on.
		let mut config = Config::default();
		config.stream.audio.microphone_port = config.stream.video.port;
		assert!(config.validate().unwrap_err().contains("stream.audio.microphone_port"));
		config.stream.audio.microphone = false;
		assert_eq!(config.validate(), Ok(()));

		// TCP and UDP listeners may share a number.
		let mut config = Config::default();
		config.stream.video.port = config.stream.port;
		assert_eq!(config.validate(), Ok(()));

		for address in ["", "localhost", "0.0.0.0:47989", "300.1.1.1"] {
			let config = Config {
				address: address.to_string(),
				..Config::default()
			};
			assert!(config.validate().is_err(), "{address}");
		}
		for address in ["::", "127.0.0.1", "::ffff:192.168.1.2"] {
			let config = Config {
				address: address.to_string(),
				..Config::default()
			};
			assert_eq!(config.validate(), Ok(()), "{address}");
		}
	}

	/// The prereleases of 0.27 called a profile a console: that of an application, a scanner and an
	/// override, and the table of what profiles share.
	#[test]
	fn profiles_are_read_by_the_name_of_the_prereleases_too() {
		let read = |name: &str| {
			toml::from_str::<Config>(&format!(
				r#"
[[application]]
title = "Steam"
command = ["steam"]
{name} = "alex"

[[application_scanner]]
type = "steam"
library = "/games"
command = ["steam"]
{name} = "sam"

[[application_override]]
key = "steam:10"
{name} = "alex"

[[application_override]]
key = "steam:20"
clear = ["{name}"]
"#
			))
			.unwrap()
		};
		let config = read("console");
		assert_eq!(config.validate(), Ok(()));
		assert_eq!(config.applications[0].profile.as_deref(), Some("alex"));
		assert_eq!(config.application_scanners[0].profile(), Some("sam"));
		assert_eq!(config.application_overrides[0].profile.as_deref(), Some("alex"));
		let json = |config| serde_json::to_value::<Config>(config).unwrap();
		assert_eq!(json(config), json(read("profile")));

		let shared = |name: &str| {
			let text = format!("[{name}]\nlayers_dir = '/srv/layers'\n");
			toml::from_str::<Config>(&text).unwrap().profiles
		};
		assert_eq!(shared("consoles").layers_dir, "/srv/layers");
		assert_eq!(shared("consoles"), shared("profiles"));

		for name in ["../alex", ""] {
			let text = format!("[[application]]\ntitle = 'Steam'\ncommand = ['steam']\nprofile = '{name}'");
			let error = toml::from_str::<Config>(&text).unwrap().validate().unwrap_err();
			assert!(error.contains("profile ID"), "{error}");
		}
	}
}
