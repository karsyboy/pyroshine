//! The sections of the settings page: which settings each holds, in the order
//! they are shown.
//!
//! Sections follow what a setting is for, not its table in `config.toml`.

use moonshine_management::dto::{FieldKind, IntegerOption, SchemaSection};
use serde_json::{Value, json};

use super::*;

/// One section and its settings.
pub(super) struct Section {
	pub(super) section: SchemaSection,
	pub(super) fields: Vec<Field>,
}

impl Section {
	fn new(id: &str, group: &str, title: &str, description: &str) -> Self {
		Self {
			section: SchemaSection {
				id: id.into(),
				group: group.into(),
				title: title.into(),
				description: description.into(),
			},
			fields: Vec::new(),
		}
	}

	fn add(mut self, fields: Vec<Field>) -> Self {
		self.fields.extend(fields.into_iter().map(|mut field| {
			field.0.section = self.section.id.clone();
			field
		}));
		self
	}

	/// Settings shown below a heading of their own.
	fn part(self, heading: &str, mut fields: Vec<Field>) -> Self {
		for field in &mut fields {
			field.0.heading = Some(heading.into());
		}
		self.add(fields)
	}
}

/// A setting; the section it is added to names itself.
fn setting(path: &str, label: &str, help: &str, kind: FieldKind) -> Field {
	Field::new(path, "", label, help, kind)
}

fn port(path: &str, label: &str, help: &str) -> Field {
	setting(path, label, help, FieldKind::Port)
}

/// The policies of `EncryptionMode`, by their number in `config.toml`.
fn encryption_policy() -> FieldKind {
	let option = |value, label: &str, description: &str| IntegerOption {
		value,
		label: label.into(),
		description: description.into(),
	};
	FieldKind::IntegerChoice {
		options: vec![
			option(0, "Off", "Video is not encrypted."),
			option(1, "When supported", "Encrypt with clients that support it."),
			option(
				2,
				"Required",
				"Refuse clients that cannot encrypt the connection, audio and video.",
			),
		],
		unset_label: Some("Not set".into()),
	}
}

/// Every section, in menu order.
pub(super) fn sections() -> Vec<Section> {
	vec![
		video(),
		audio(),
		input(),
		connection(),
		game_mode(),
		desktop(),
		security(),
		files(),
		network(),
		web(),
		general(),
		history(),
		applications(),
		scanners(),
	]
}

fn video() -> Section {
	Section::new("video", "Streaming", "Video", "Picture, GPU and encoding.")
		.part(
			"Picture",
			vec![
				setting(
					"compositor.hdr",
					"HDR",
					"Allow HDR when the GPU and client support it. Disabling it stops advertising HDR.",
					FieldKind::Bool,
				),
				setting(
					"compositor.gpu",
					"GPU",
					"Render node path (/dev/dri/renderD128), node name, or part of the device's uevent (such as a PCI \
					 ID). Unset selects automatically.",
					text(true, Some("Automatic"), &["/dev/dri/renderD128", "/dev/dri/renderD129"]),
				)
				.caution("The capture GPU must be the GPU Vulkan encodes on, or startup fails."),
			],
		)
		.part(
			"Capture and encoding",
			vec![
				setting(
					"stream.video.encoder",
					"H.264/HEVC/AV1 encoder",
					"Which encoder implementations encode the conventional codecs. Takes effect after a restart: the \
					 startup check decides each codec profile's encoder.",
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
				setting(
					"compositor.capture_mode",
					"Capture",
					"How frames are captured.",
					choices(&[CaptureMode::Auto, CaptureMode::Composited], capture_mode),
				)
				.advanced()
				.caution("Always compositing costs GPU time; use it to diagnose capture problems."),
				setting(
					"compositor.vrr_capture",
					"VRR capture",
					"Presentation-driven capture for clients that request VRR presentation, such as Nightjar.",
					choices(&[VrrCapture::Auto, VrrCapture::Off], vrr_capture),
				)
				.advanced(),
				setting(
					"stream.video.conversion_queue",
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
				setting(
					"stream.video.pyrowave_queue",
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
			],
		)
}

fn audio() -> Section {
	Section::new(
		"audio",
		"Streaming",
		"Audio & microphone",
		"Sound sent to the client, and the client's microphone.",
	)
	.add(vec![
		setting(
			"stream.audio.quality",
			"Quality",
			"Opus bitrate of stereo and normal-quality surround audio. Every client decodes the higher \
			 bitrates.",
			choices(
				&[AudioQuality::Standard, AudioQuality::High, AudioQuality::Maximum],
				audio_quality,
			),
		),
		setting(
			"stream.audio.opus_complexity",
			"Opus complexity",
			"Opus encoder CPU and quality tradeoff. Lower values reduce host CPU use; 10 is the default.",
			integer(0.0, 10.0, None),
		),
		setting(
			"stream.audio.night_mode",
			"Night mode",
			"Streams start with quiet sounds louder and loud ones softer, for listening at a low volume. \
			 Nightjar can switch it for its own stream.",
			FieldKind::Bool,
		),
		setting(
			"stream.audio.headphone_surround",
			"Headphone surround",
			"Stereo streams start with the application's 7.1 sound placed around a headphone listener. \
			 Nightjar can switch it for its own stream.",
			FieldKind::Bool,
		),
		setting(
			"stream.audio.microphone",
			"Client microphone",
			"Let clients that offer it (Nightjar) send their microphone. Applications hear it as the \
			 session's microphone; in Desktop Mode, select \"Pyroshine client microphone\" as the input.",
			FieldKind::Bool,
		),
	])
}

fn input() -> Section {
	Section::new(
		"input",
		"Streaming",
		"Controllers & keyboard",
		"Virtual controllers, the Home button shortcut and the keyboard layout.",
	)
	.part(
		"Controllers",
		controller_fields()
			.into_iter()
			.map(|(path, label, help, kind)| {
				let field = setting(&format!("stream.control.gamepad.{path}"), label, help, kind);
				if matches!(path, "emulation" | "sony_transport") {
					field
				} else {
					field
						.applies_when("stream.control.gamepad.emulation", &[json!("auto")])
						.applies_when("application[].gamepad_emulation", &[json!("auto")])
						.applies_when("application_override[].gamepad_emulation", &[json!("auto")])
				}
			})
			.chain([setting(
				"stream.control.gamepad.moonlight_tvos_workaround",
				"Moonlight tvOS Share and Options workaround",
				"For Moonlight on Apple TV: filter a stuck Share button and restore Options on PlayStation controllers without a reported Home button. Turn this on only if Share seems stuck or Options opens the Home menu.",
				FieldKind::Bool,
			)])
			.collect(),
	)
	.part(
		"Touchpad mouse",
		touchpad_fields()
			.into_iter()
			.map(|(path, label, help, kind)| {
				let field = setting(&format!("stream.control.gamepad.{path}"), label, help, kind);
				match path {
					"touchpad_mode" | "touchpad_options_switch" => field,
					_ => field
						.applies_when("stream.control.gamepad.touchpad_mode", &[json!("mouse"), json!("both")])
						.applies_when(
							"stream.control.gamepad.touchpad_options_switch",
							&[json!("share"), json!("options"), json!("l3_r3")],
						),
				}
			})
			.collect(),
	)
	.part(
		"Home button",
		vec![
			setting(
				"stream.control.gamepad.home_button.trigger",
				"Home shortcut",
				"Button combination that sends Home/Guide. Unset keeps older configurations working: a nonzero hold \
				 time selects Hold Back.",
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
			setting(
				"stream.control.gamepad.home_button.hold_ms",
				"Hold time",
				"How long the shortcut must be held. 0 disables the shortcut for every trigger.",
				integer(0.0, 10_000.0, Some("ms")),
			)
			.applies_when(
				"stream.control.gamepad.home_button.trigger",
				&[Value::Null, json!("hold_back"), json!("back_start")],
			),
			setting(
				"stream.control.gamepad.home_button.rumble_duration_ms",
				"Activation rumble",
				"Length of the rumble pulse when the shortcut fires; 0 disables it.",
				integer(0.0, 5_000.0, Some("ms")),
			)
			.applies_when(
				"stream.control.gamepad.home_button.trigger",
				&[Value::Null, json!("hold_back"), json!("back_start")],
			),
			setting(
				"stream.control.gamepad.home_button.rumble_intensity",
				"Rumble strength",
				"Strength of the activation pulse.",
				FieldKind::Number {
					min: 0.0,
					max: 1.0,
					step: 0.05,
					unit: None,
					optional: false,
				},
			)
			.applies_when(
				"stream.control.gamepad.home_button.trigger",
				&[Value::Null, json!("hold_back"), json!("back_start")],
			),
			setting(
				"stream.control.gamepad.home_button.suppress_home",
				"Ignore the physical Home button",
				"Drop the client's physical Home/Guide button. The shortcut still works.",
				FieldKind::Bool,
			),
		],
	)
	.part(
		"Keyboard layout",
		vec![
			setting(
				"compositor.keyboard.layout",
				"Layout",
				"XKB layout, for example us or de; empty uses the host's keyboard layout (localectl). client uses \
				 the layout of the client's keyboard, which Nightjar on Windows and Linux tells; for others, the \
				 host's.",
				text(false, Some("host layout"), &["client", "us", "gb", "de", "fr", "es", "it", "jp"]),
			),
			setting(
				"compositor.keyboard.variant",
				"Variant",
				"XKB layout variant; empty uses the layout's default.",
				text(false, None, &[]),
			),
			setting(
				"compositor.keyboard.model",
				"Model",
				"XKB keyboard model; empty uses XKB's default.",
				text(false, None, &[]),
			),
			setting(
				"compositor.keyboard.options",
				"Options",
				"XKB options such as caps:escape. Unset uses none.",
				text(true, None, &["caps:escape", "compose:ralt"]),
			),
		],
	)
}

fn connection() -> Section {
	Section::new(
		"connection",
		"Streaming",
		"Connection quality",
		"Repairing lost packets, packet size and pacing, and when a client counts as gone.",
	)
	.part(
		"Error correction",
		vec![
			setting(
				"stream.video.fec_mode",
				"Error correction",
				"How video parity (forward error correction) is chosen.",
				choices(&[FecMode::Off, FecMode::Fixed, FecMode::Auto], fec_mode),
			),
			setting(
				"stream.video.fec_percentage",
				"Parity",
				"Parity as a percentage of data packets in fixed mode; the starting value in automatic mode.",
				integer(0.0, 255.0, Some("%")),
			)
			.applies_when("stream.video.fec_mode", &[json!("fixed"), json!("auto")]),
			setting(
				"stream.video.fec_min_percentage",
				"Automatic minimum",
				"Lower bound for automatic error correction.",
				integer(0.0, 255.0, Some("%")),
			)
			.applies_when("stream.video.fec_mode", &[json!("auto")]),
			setting(
				"stream.video.fec_max_percentage",
				"Automatic maximum",
				"Upper bound for automatic error correction; keep it at least the minimum.",
				integer(0.0, 255.0, Some("%")),
			)
			.applies_when("stream.video.fec_mode", &[json!("auto")]),
			setting(
				"stream.video.fec_threads",
				"Error correction threads",
				"CPU threads used for error correction on large frames. 0 picks automatically (a quarter of your CPU \
				 threads, 1 to 4). Takes effect on the next stream.",
				integer(0.0, 256.0, Some("threads")),
			)
			.advanced(),
		],
	)
	.part(
		"HDR",
		vec![setting(
			"stream.video.dynamic_hdr",
			"Tell HDR screens about each picture",
			"Measure how bright each HDR picture is and send it along: as HDR10+ in HEVC and AV1, or as Dolby \
			 Vision for a Nightjar client that asks for it. A screen without them shows HDR10 as before. Costs a \
			 little GPU time for each picture.",
			FieldKind::Bool,
		)],
	)
	.part(
		"Sending",
		vec![
			setting(
				"stream.video.adaptive_bitrate",
				"Adapt the bitrate to the network",
				"Lower the bitrate while the network cannot carry it, and raise it again. For Nightjar, which then no \
				 longer does so itself.",
				FieldKind::Bool,
			),
			setting(
				"stream.video.max_packet_size",
				"Packet size cap",
				"Upper bound for the client's video packet size in bytes; 0 disables the cap and values below 200 \
				 are ignored. Lower it for VPNs and tunnels with a small MTU.",
				integer(0.0, 65_000.0, Some("bytes")),
			),
			setting(
				"stream.video.pyrowave_pacing",
				"PyroWave pacing",
				"How fast PyroWave frames are sent. A frame can't be shown until all of it arrives, so on a wired \
				 link sending it in a quick burst lowers latency. Takes effect on the next stream.",
				choices(
					&[PyroWavePacing::Auto, PyroWavePacing::Bitrate, PyroWavePacing::Link],
					pacing_mode,
				),
			)
			.advanced(),
		],
	)
	.part(
		"Starting a game",
		vec![setting(
			"stream.launch_curtain",
			"Cover the screen while a game starts",
			"Nightjar shows the game's cover until the game's window is in front, instead of a black screen or \
			 Steam's windows. It tells you when Steam updates the game or waits for you, and you can always \
			 show the screen. Not for Desktop Mode.",
			FieldKind::Bool,
		)],
	)
	.part(
		"Lost connections",
		vec![setting(
			"stream.timeout",
			"Client timeout",
			"Seconds without a ping before a client counts as disconnected. The game keeps running so the client \
			 can resume.",
			integer(1.0, 86_400.0, Some("s")),
		)],
	)
	.part(
		"After a disconnect",
		vec![
			setting(
				"stream.pause_after_disconnect_secs",
				"Pause the game after a disconnect",
				"How long after the client disconnects the game is paused, until a client streams it again. 0 never \
			 pauses it. A paused game uses no CPU or GPU time, but online games lose their connection, and \
			 downloads stop, also Steam's. Desktop Mode is never paused.",
				integer(0.0, 86_400.0, Some("s")),
			),
			setting(
				"stream.close_after_disconnect_secs",
				"End the game after a disconnect",
				"How long after the client disconnects the game is closed and the session ended, if no client streams \
			 it again. 0 never ends it. The game is asked to exit, as when you quit it in the client: progress \
			 it has not saved may be lost. Desktop Mode has its own reconnect grace.",
				integer(0.0, 86_400.0, Some("s")),
			),
		],
	)
}

fn game_mode() -> Section {
	Section::new(
		"game_mode",
		"Games & desktop",
		"Game Mode",
		"How launched games run: Steam windows, frame rate and the sandbox.",
	)
	.part(
		"Windows",
		vec![
			setting(
				"compositor.steam_mode",
				"Steam mode",
				"Steam window filtering and Steam-controlled focus, like Gamescope's -e.",
				FieldKind::Bool,
			),
			setting(
				"compositor.virtual_connector_strategy",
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
			.advanced()
			.applies_when("compositor.steam_mode", &[json!(false)]),
		],
	)
	.part(
		"Frame rate",
		vec![
			setting(
				"frame_limit.mode",
				"Frame limit",
				"Limit games launched by Pyroshine to this frame rate, saving GPU time on frames the stream would \
				 drop. Takes effect the next time a game is launched. Games can override it.",
				choices(
					&[FrameLimitMode::Off, FrameLimitMode::Stream, FrameLimitMode::Custom],
					frame_limit_mode,
				),
			),
			setting(
				"frame_limit.fps",
				"Custom FPS",
				"Frame rate for the custom frame limit.",
				integer(10.0, 1000.0, Some("FPS")),
			)
			.applies_when("frame_limit.mode", &[json!("custom")])
			.applies_when("application[].frame_limit_mode", &[json!("custom")])
			.applies_when("application_override[].frame_limit_mode", &[json!("custom")])
			.applies_when("application_scanner[].frame_limit_mode", &[json!("custom")]),
			setting(
				"frame_limit.method",
				"Limiter",
				"How the limit is enforced. Values set in your user environment (DXVK_FRAME_RATE, VKD3D_FRAME_RATE, \
				 MangoHud configuration) and game launch options take precedence. See the health check for what is \
				 available.",
				choices(
					&[FrameLimitMethod::Proton, FrameLimitMethod::Mangohud],
					frame_limit_method,
				),
			)
			.applies_when("frame_limit.mode", &[json!("stream"), json!("custom")])
			.applies_when("application[].frame_limit_mode", &[json!("stream"), json!("custom")])
			.applies_when(
				"application_override[].frame_limit_mode",
				&[json!("stream"), json!("custom")],
			)
			.applies_when(
				"application_scanner[].frame_limit_mode",
				&[json!("stream"), json!("custom")],
			),
			setting(
				"compositor.detached_frame_rate",
				"Frame rate without a client",
				"Frame rate while no client is connected, to save power. 0 keeps the stream's frame rate. Games that \
				 don't wait for the compositor ignore this.",
				integer(0.0, 1000.0, Some("FPS")),
			)
			.advanced(),
		],
	)
	.part(
		"Sandbox",
		vec![
			setting(
				"sandbox.devices",
				"Extra devices",
				"More device nodes or folders to show in the sandbox's /dev, for example /dev/ttyACM0. The GPU, \
				 /dev/fuse, /dev/ntsync and sound devices are always there. Takes effect at the next launch.",
				FieldKind::PathList { expands: false },
			)
			.advanced(),
			setting(
				"sandbox.hide",
				"Hidden paths",
				"Files and folders that applications must not see, for example ~/.config/moonshine with \
				 Pyroshine's private key. In the sandbox a folder is empty and a file cannot be opened. Paths that \
				 do not exist are skipped. Takes effect at the next launch.",
				FieldKind::PathList { expands: true },
			)
			.advanced(),
			setting(
				"sandbox.stop_timeout_secs",
				"Stop timeout",
				"How long applications get to exit when a stream stops, before Pyroshine kills them. Raise it for \
				 a game that saves when it exits. Clients wait for the application to exit before they start the \
				 next stream. Takes effect at the next launch.",
				integer(0.0, crate::sandbox::MAX_STOP_TIMEOUT_SECS as f64, Some("s")),
			)
			.advanced(),
		],
	)
}

fn desktop() -> Section {
	Section::new(
		"desktop",
		"Games & desktop",
		"Desktop Mode",
		"Stream your logged-in desktop as its own entry.",
	)
	.add(vec![
		setting(
			"desktop.enabled",
			"Offer Desktop Mode",
			"Offer Desktop Mode on KDE Plasma or GNOME (Wayland). While streaming, a virtual display sized for \
			 the client replaces your monitors, which come back when the stream ends.",
			FieldKind::Bool,
		),
		setting(
			"desktop.gpu",
			"Desktop GPU",
			"Optional render node path, name or PCI address matching the desktop compositor. Automatic uses Wayland DMA-BUF feedback or a unique render node.",
			text(true, Some("Automatic"), &[]),
		)
		.advanced(),
		setting(
			"desktop.encoder",
			"Desktop encoder",
			"Conventional encoder for Desktop Mode, probed on the desktop GPU at each launch.",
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
		setting(
			"desktop.title",
			"Entry title",
			"Name of the Desktop Mode entry in the client's app list. Changing it also changes the entry's ID.",
			text(false, Some("Desktop Mode"), &[]),
		)
		.applies_when("desktop.enabled", &[json!(true)]),
		setting(
			"desktop.input",
			"Remote control",
			"Let the client use the desktop's keyboard and pointer. Off streams the desktop view-only.",
			FieldKind::Bool,
		)
		.applies_when("desktop.enabled", &[json!(true)])
		.applies_when("application[].mode", &[json!("desktop")])
		.applies_when("application_override[].mode", &[json!("desktop")]),
		setting(
			"desktop.audio",
			"Desktop audio",
			"Send desktop sound to the client during Desktop Mode, then switch it back afterward. Off leaves \
			 host audio alone.",
			FieldKind::Bool,
		)
		.applies_when("desktop.enabled", &[json!(true)])
		.applies_when("application[].mode", &[json!("desktop")])
		.applies_when("application_override[].mode", &[json!("desktop")]),
		setting(
			"desktop.disconnect_grace_secs",
			"Reconnect grace",
			"How long to keep the virtual display after the client disconnects, so it can reconnect. 0 restores \
			 your monitors right away. Ending the session always restores them immediately.",
			integer(0.0, 86400.0, Some("s")),
		)
		.applies_when("desktop.enabled", &[json!(true)])
		.applies_when("application[].mode", &[json!("desktop")])
		.applies_when("application_override[].mode", &[json!("desktop")]),
	])
}

fn security() -> Section {
	Section::new(
		"security",
		"Access",
		"Pairing & encryption",
		"Which clients may connect, and how streams are encrypted.",
	)
	.part(
		"Pairing",
		vec![setting(
			"webserver.enable_pairing",
			"Allow new pairings",
			"Allow new clients to pair. Disable after pairing your devices.",
			FieldKind::Bool,
		)],
	)
	.part(
		"Encryption",
		vec![
			setting(
				"stream.lan_encryption_mode",
				"LAN encryption",
				"Encryption for clients on your local network. Not set means Off, or When supported with the legacy option.",
				encryption_policy(),
			),
			setting(
				"stream.wan_encryption_mode",
				"WAN encryption",
				"Encryption for clients that connect over the internet. Not set means When supported.",
				encryption_policy(),
			),
			setting(
				"stream.video.encrypt",
				"Legacy LAN video encryption",
				"Used only while LAN encryption is not set. Prefer choosing LAN encryption above.",
				FieldKind::Bool,
			)
			.advanced()
			.applies_when("stream.lan_encryption_mode", &[Value::Null]),
		],
	)
	.part(
		"Server identity",
		vec![
			setting(
				"webserver.certificate",
				"TLS certificate",
				"Server certificate, created if missing. ~ and environment variables are expanded.",
				path(false, true, false),
			)
			.advanced()
			.caution("Changing the server identity requires pairing every client again."),
			setting(
				"webserver.private_key",
				"TLS private key",
				"Private key of the server certificate, created if missing. Keep it private.",
				path(false, true, false),
			)
			.advanced()
			.caution("Changing the server identity requires pairing every client again."),
		],
	)
}

fn files() -> Section {
	let limits = crate::webserver::files::FILE_LIMITS;
	Section::new(
		"files",
		"Access",
		"File transfer",
		"Files between this PC and Nightjar. Each device also needs its permission (Clients).",
	)
	.part(
		"Transfer folder",
		vec![
			setting(
				"files.transfer",
				"Transfer folder",
				"Let devices send files to one folder on this PC and take them from it. A device needs \"Send files to \
				 this PC\" or \"Take files from this PC\".",
				FieldKind::Bool,
			),
			setting(
				"files.folder",
				"Folder",
				"Unset is Pyroshine in your download folder. ~ and environment variables are expanded. Hidden files are \
				 left out.",
				path(true, true, true),
			)
			.applies_when("files.transfer", &[json!(true)]),
			setting(
				"files.max_file_mib",
				"Largest file",
				"What a device may send at most, also to a shared folder.",
				integer(*limits.start() as f64, *limits.end() as f64, Some("MiB")),
			),
		],
	)
	.part(
		"Shared folders",
		vec![setting(
			"files.shared_folder",
			"Shared folders",
			"Folders on this PC that devices with \"Take files from this PC\" browse. Names that start with a dot and \
			 links are left out.",
			FieldKind::SharedFolderList,
		)],
	)
}

fn network() -> Section {
	Section::new(
		"network",
		"Access",
		"Network & ports",
		"Address and ports that clients connect to.",
	)
	.part(
		"Address",
		vec![
			setting(
				"address",
				"Bind address",
				"IP address for the GameStream and stream listeners. 0.0.0.0 is IPv4 only; :: listens on IPv4 and \
				 IPv6.",
				text(false, Some("0.0.0.0"), &["0.0.0.0", "::"]),
			)
			.caution("Clients must be able to reach this address."),
		],
	)
	.part(
		"Ports",
		vec![
			port(
				"webserver.port",
				"HTTP port",
				"GameStream HTTP API and host-local revocation (TCP).",
			)
			.caution("Clients and firewalls expect the default ports unless reconfigured."),
			port("webserver.port_https", "HTTPS port", "GameStream HTTPS API (TCP).")
				.caution("Clients and firewalls expect the default ports unless reconfigured."),
			port("stream.port", "RTSP port", "Stream negotiation (TCP)."),
			port("stream.video.port", "Video port", "Video stream (UDP)."),
			port("stream.audio.port", "Audio port", "Audio stream (UDP)."),
			port("stream.control.port", "Control port", "Input and control stream (UDP)."),
			port(
				"stream.audio.microphone_port",
				"Microphone port",
				"Client microphone stream (UDP), used while the microphone is on.",
			),
		],
	)
}

fn web() -> Section {
	Section::new(
		"web",
		"Access",
		"Web interface",
		"Address, HTTPS and browser streaming of this interface.",
	)
	.part(
		"Access",
		vec![
			setting(
				"management.enabled",
				"Web management interface",
				"Serve this interface. Without it, manage Pyroshine with the tray and `pyroshine pair`.",
				FieldKind::Bool,
			)
			.caution("Turning it off closes this page after the restart."),
			setting(
				"management.address",
				"Listen address",
				"127.0.0.1 keeps it on this computer; reach it from elsewhere through an SSH tunnel or VPN. Any \
				 other address requires HTTPS.",
				text(false, Some("127.0.0.1"), &["127.0.0.1", "::1", "0.0.0.0", "::"]),
			)
			.caution("Another address shows the sign-in page to your network; use a strong password."),
			port("management.port", "Port", "TCP port of this interface (default 47990)."),
			setting(
				"management.tls",
				"HTTPS",
				"Serve HTTPS. Required when the listen address is not a loopback address.",
				FieldKind::Bool,
			),
			setting(
				"management.certificate",
				"HTTPS certificate",
				"PEM certificate for HTTPS. Empty uses the server's own certificate, which browsers show a warning \
				 for until you accept it.",
				path(true, true, false),
			)
			.advanced()
			.applies_when("management.tls", &[json!(true)]),
			setting(
				"management.private_key",
				"HTTPS private key",
				"Private key of the HTTPS certificate (PEM).",
				path(true, true, false),
			)
			.advanced()
			.applies_when("management.tls", &[json!(true)]),
			setting(
				"management.allowed_hosts",
				"Allowed host names",
				"Further names browsers use to reach this interface, such as streambox.lan or a reverse proxy's name \
				 (name or name:port). Addresses and localhost always work.",
				FieldKind::TextList {
					placeholder: Some("streambox.lan".into()),
				},
			)
			.advanced(),
		],
	)
	.part(
		"Interface",
		vec![
			setting(
				"management.browser_streaming",
				"Stream to the browser",
				"Let the Play page stream to this browser over WebTransport, on this interface's port over UDP. \
				 Chrome, Edge and Firefox; the page must be opened as localhost or over HTTPS.",
				FieldKind::Bool,
			),
			setting(
				"management.web_root",
				"Interface files",
				"Directory holding this interface's files. Empty uses the packaged location.",
				path(true, true, true),
			)
			.advanced(),
		],
	)
}

fn general() -> Section {
	Section::new(
		"general",
		"Server",
		"General",
		"Host name, power management and the tray.",
	)
	.add(vec![
		setting(
			"name",
			"Host name",
			"Name shown to clients and advertised on the network.",
			text(false, Some("Pyroshine"), &[]),
		),
		setting(
			"inhibit_sleep",
			"Prevent sleep while streaming",
			"Ask logind to block suspend during a session. Needs the shipped polkit rule and pyroshine group access.",
			FieldKind::Bool,
		),
		setting(
			"management.tray",
			"Desktop tray icon",
			"Show a tray icon and pairing notifications on your desktop.",
			FieldKind::Bool,
		),
		setting(
			"stream.control.command",
			"PC commands",
			"Commands that a device can run on this PC from Nightjar's stream menu, by the names given here. Only \
			 devices with the permission \"Run PC commands\" see them (Clients).",
			FieldKind::NamedCommandList,
		),
		setting(
			"usb.enabled",
			"USB forwarding",
			"Let a device plug its own USB devices into this PC from Nightjar, as if they were here: every program on \
			 this PC can use them, not only the game. Only devices with the permission \"USB devices\" may (Clients). \
			 Needs the kernel module vhci-hcd.",
			FieldKind::Bool,
		),
		setting(
			"usb.max_devices",
			"Most USB devices",
			"How many can be plugged in at once.",
			integer(1.0, crate::usb::MAX_DEVICES as f64, None),
		)
		.advanced()
		.applies_when("usb.enabled", &[json!(true)]),
	])
}

fn history() -> Section {
	Section::new(
		"history",
		"Server",
		"History & logs",
		"What is kept about finished sessions, and extra logging.",
	)
	.part(
		"Session history",
		vec![
			setting(
				"history.enabled",
				"Record session history",
				"Keep a record of each session: application, client, negotiated mode, reconnects, how it ended and a \
				 performance summary measured on this host.",
				FieldKind::Bool,
			),
			setting(
				"history.retention_days",
				"Keep sessions for",
				"Sessions older than this are removed.",
				integer(
					f64::from(*crate::management::history::RETENTION_DAYS.start()),
					f64::from(*crate::management::history::RETENTION_DAYS.end()),
					Some("days"),
				),
			)
			.applies_when("history.enabled", &[json!(true)]),
			setting(
				"history.max_sessions",
				"Most sessions kept",
				"The oldest sessions are removed beyond this count.",
				integer(
					f64::from(*crate::management::history::MAX_SESSIONS.start()),
					f64::from(*crate::management::history::MAX_SESSIONS.end()),
					None,
				),
			)
			.advanced()
			.applies_when("history.enabled", &[json!(true)]),
			setting(
				"history.record_client_address",
				"Record client addresses",
				"Store each session's client IP address and the name you gave that client.",
				FieldKind::Bool,
			)
			.applies_when("history.enabled", &[json!(true)]),
		],
	)
	.part(
		"Logging",
		vec![
			setting(
				"stream.video.log_stats",
				"Periodic statistics",
				"Log five-second capture, pipeline, transport and runtime summaries. Disabling also skips their \
				 collection.",
				FieldKind::Bool,
			),
			setting(
				"stream.video.log_frame_spikes",
				"Frame spike warnings",
				"Warn when one frame's encoding and packetization exceeds the frame budget.",
				FieldKind::Bool,
			)
			.advanced(),
		],
	)
}

fn applications() -> Section {
	Section::new(
		"applications",
		"Applications",
		"Applications",
		"Applications offered to clients.",
	)
	.add(vec![
		setting(
			APPLICATIONS,
			"Applications",
			"Applications you define. Discovered games are listed with them; a discovered game with the same \
			 title as one of these is replaced by it.",
			FieldKind::Applications {
				item: application_fields(),
			},
		),
		setting(
			OVERRIDES,
			"Discovered application overrides",
			"Sparse overrides by catalog key. Omitted values inherit; changes take effect after restart.",
			FieldKind::Applications {
				item: override_fields(),
			},
		),
	])
}

fn scanners() -> Section {
	Section::new(
		"scanners",
		"Applications",
		"Application discovery",
		"Scanners that find installed games and keep the application list current.",
	)
	.add(vec![
		setting(
			SCANNERS,
			"Scanners",
			"Launchers whose installed games are offered to clients. Adding or editing a scanner takes effect \
			 after a restart; installed and removed games do not need one.",
			FieldKind::Scanners {
				variants: scanner_variants(),
			},
		),
		setting(
			"library.auto_refresh",
			"Follow installs automatically",
			"Update the application list when games are installed, removed or renamed, without restarting \
			 Pyroshine. When off, use Rescan on the Applications page.",
			FieldKind::Bool,
		),
		setting(
			"library.poll_interval_secs",
			"Periodic check",
			"Seconds between checks for changes that file notifications miss (network drives, libraries that \
			 appear later). Only metadata is compared; a launcher is scanned again only if it changed.",
			integer(
				*crate::app_scanner::service::POLL_INTERVAL_SECS.start() as f64,
				*crate::app_scanner::service::POLL_INTERVAL_SECS.end() as f64,
				Some("s"),
			),
		)
		.advanced(),
	])
}
