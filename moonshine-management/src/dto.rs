//! JSON documents exchanged over the management interface.
//!
//! Every type is a sanitized view built from daemon state. Timestamps are Unix
//! milliseconds; durations carry their unit in the field name.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Externally visible session lifecycle.
///
/// An application can outlive its client: Pyroshine keeps the session (and
/// the game) running after a disconnect so Moonlight can resume. A session
/// therefore does not imply that media is flowing; only `Streaming` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
	/// No session and no owned resources.
	Idle,
	/// A launch is creating the compositor and application, or the first
	/// client is negotiating and has not connected its control stream yet.
	Starting,
	/// The authenticated client owns the control stream; media is delivered.
	Streaming,
	/// The application keeps running without a client; media is paused until
	/// Moonlight resumes.
	ClientDisconnected,
	/// A client resumed the retained session and is renegotiating.
	Reconnecting,
	/// Teardown is stopping the application and every session worker.
	Stopping,
	/// Teardown exceeded its deadline; the service is shutting down so its
	/// supervisor can restart it.
	Error,
}

impl SessionPhase {
	/// Whether the canonical "end session" operation applies.
	pub fn can_end(self) -> bool {
		matches!(
			self,
			Self::Starting | Self::Streaming | Self::ClientDisconnected | Self::Reconnecting
		)
	}
}

/// Current session state, sent by `GetSession` and `SessionChanged`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
	pub phase: SessionPhase,
	/// Details of the live session; `None` when idle or stopping.
	pub session: Option<SessionDetails>,
	/// How the most recent session ended, if one ended since startup.
	pub last_stop: Option<LastStop>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDetails {
	/// Session lifetime number (unrelated to client identity).
	pub epoch: u64,
	/// Configured Moonlight launch entry; its identity never follows focus.
	pub application: ApplicationSummary,
	/// Primary application presented by the embedded compositor, if named.
	pub foreground_application: Option<ForegroundApplication>,
	/// Address of the client authorized by the latest accepted launch/resume.
	pub client_address: String,
	pub started_at_ms: u64,
	/// Values from the client's launch or latest resume request.
	pub requested: RequestedMode,
	/// Negotiated video stream, once RTSP PLAY committed one.
	pub video: Option<VideoDetails>,
	/// Negotiated audio stream, once RTSP PLAY committed one.
	pub audio: Option<AudioDetails>,
	/// What the session streams and how, once capture is running.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub capture: Option<CaptureDetails>,
	/// What Steam reports about the game, when the application launches a
	/// Steam game (`steam://rungameid/<id>`).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub steam_game: Option<SteamGameDetails>,
	/// Absent when it runs in the account that runs Pyroshine.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub profile: Option<SessionProfile>,
	/// The player chooses the profile in the stream now, or it is being started; the application does
	/// not run yet. Absent when not.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub choosing_profile: bool,
}

/// Steam's own state of the game a session launched, read from Steam's logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamGameState {
	/// Steam is starting or launching the game; nothing reported yet.
	Launching,
	/// Steam is downloading or applying an update before launching.
	Updating,
	/// The game's processes are running.
	Running,
	/// The game ran and exited; Steam itself may still be open.
	Exited,
}

impl SteamGameState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Launching => "launching",
			Self::Updating => "updating",
			Self::Running => "running",
			Self::Exited => "exited",
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamGameDetails {
	pub app_id: u32,
	pub state: SteamGameState,
	/// When the state was entered.
	pub since_ms: u64,
}

/// The capture backend of a running session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureDetails {
	/// `game` (the isolated compositor) or `desktop` (the running desktop).
	pub mode: String,
	/// `Game Mode` or `Desktop Mode`.
	pub mode_label: String,
	/// `isolated` or `desktop` (XDG Desktop Portal).
	pub backend: String,
	/// DRM render node frames are captured and encoded on.
	pub render_node: String,
	/// `SDR` or `HDR`: what the captured content delivers.
	pub dynamic_range: String,
	/// Desktop Mode: the captured desktop output.
	pub output: Option<CapturedOutputDetails>,
	/// Desktop Mode: `kde`, `gnome` or `other`, and `XDG_CURRENT_DESKTOP`.
	pub desktop: Option<String>,
	pub current_desktop: Option<String>,
	/// Desktop Mode: how remote input reaches the desktop: `libei` or `none`
	/// (view-only).
	pub input: Option<String>,
	/// Desktop Mode: `restored` (a saved permission was offered; the desktop
	/// still asks when it does not cover the request) or `requested`.
	pub consent: Option<String>,
}

/// A captured desktop output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedOutputDetails {
	pub width: u32,
	pub height: u32,
	/// Declared refresh in millihertz, when the desktop declared one.
	pub refresh_millihertz: Option<u32>,
}

/// Which encoder backend produces the video stream and on which GPU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderDetails {
	/// `vulkan_video` (Pixelforge H.264/HEVC/AV1), `vaapi`, `nvenc` or `pyrowave`.
	pub backend: String,
	/// Display name, for example `Vulkan Video`.
	pub backend_label: String,
	/// GPU that encodes; the capture GPU as well (Pyroshine captures and
	/// encodes on one device).
	pub gpu: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationSummary {
	/// Application ID as reported to clients.
	pub id: i32,
	pub title: String,
}

/// Display metadata only: compositor app IDs are not Moonlight entry IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundApplication {
	pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedMode {
	pub width: u32,
	pub height: u32,
	pub refresh_rate: u32,
	pub hdr: bool,
	pub audio_channels: u8,
	pub audio_channel_mask: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoDetails {
	/// The negotiated PyroWave frame envelope.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pyrowave_dialect: Option<String>,
	/// `h264`, `hevc`, `av1` or `pyrowave`.
	pub codec: String,
	/// Display name, for example `HEVC`.
	pub codec_label: String,
	/// `4:2:0` or `4:4:4`.
	pub chroma: String,
	pub bit_depth: u8,
	/// `SDR` or `HDR10`.
	pub dynamic_range: String,
	/// `sRGB` or `PQ`.
	pub transfer: String,
	/// `BT.709` or `BT.2020`.
	pub primaries: String,
	/// `BT.709` or `BT.2020 NCL`.
	pub matrix: String,
	/// `limited` or `full`.
	pub range: String,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	/// Client-requested target bitrate.
	pub bitrate_bps: u64,
	/// Negotiated packet size (after any configured cap).
	pub packet_size: u32,
	pub encrypted: bool,
	/// Client-requested minimum parity shards per frame.
	pub minimum_fec_packets: u32,
	pub max_reference_frames: u32,
	/// Encoder backend and GPU. Absent in Desktop Mode when its encoder check has no result for the format.
	pub encoder: Option<EncoderDetails>,
	/// Parity policy and transport pacing.
	pub transport: Option<TransportDetails>,
}

/// How the video stream is protected and paced on the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportDetails {
	/// `off`, `fixed` or `auto` (`[stream.video] fec_mode`).
	pub fec_mode: String,
	/// The fixed percentage, or where automatic FEC starts.
	pub fec_percentage: u8,
	pub fec_min_percentage: u8,
	pub fec_max_percentage: u8,
	/// PyroWave only: `measured` when frames are sent at the pace the client's
	/// network test found, `link` at the wired link's burst share, `bitrate` when
	/// spread across their bitrate window.
	pub pacing: Option<String>,
	/// Speed of the host's and the client's wired links in Mb/s, when known.
	pub host_link_mbps: Option<u64>,
	pub client_link_mbps: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDetails {
	pub channels: u8,
	pub channel_mask: u32,
	/// GameStream high-quality surround layout (one mono Opus stream per channel).
	pub high_quality: bool,
	/// The encoded audio bitrate. The field name dates to Opus-only streams.
	pub opus_bitrate_bps: u32,
	pub packet_duration_ms: u32,
	pub encrypted: bool,
	/// Audio quality level: `standard`, `high` or `maximum`.
	pub quality: Option<String>,
	/// Opus streams in the layout, of which `opus_coupled_streams` are stereo pairs.
	pub opus_streams: u8,
	pub opus_coupled_streams: u8,
	/// Capture and encoding sample rate.
	pub sample_rate_hz: u32,
	/// `opus`, lossless `pcm`, `ac3` or `eac3`.
	pub codec: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastStop {
	pub epoch: u64,
	/// Machine-readable reason, for example `user_stopped` or `application_stopped`.
	pub reason: String,
	/// Human-readable explanation.
	pub message: String,
	/// Whether something other than a user or service stop ended the session.
	pub unexpected: bool,
	/// Whether teardown completed: false when it exceeded its deadline or the
	/// application could not be confirmed stopped.
	pub completed: bool,
	pub at_ms: u64,
	/// What ended the session, when the component that ended it said, for
	/// example "Steam exited with status 1, 4 s after launch."
	pub detail: Option<String>,
	/// What the operator can do about it.
	pub hint: Option<String>,
}

/// Static server information, sent by `GetServer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerInfo {
	pub api_version: u32,
	pub version: String,
	pub name: String,
	pub pid: u32,
	pub started_at_ms: u64,
	pub config_path: String,
	pub capabilities: Capabilities,
	/// Startup health check, when it ran (it is skipped by `--no-health-check`).
	pub health: Option<HealthReport>,
	pub listeners: Listeners,
	pub pairing_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
	/// Codec profiles verified at startup.
	pub codecs: Vec<CodecCapability>,
	/// HDR is advertised to clients (probe result and `compositor.hdr`).
	pub hdr_advertised: bool,
	pub dma_buf: bool,
	pub gpu: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecCapability {
	pub id: String,
	pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
	pub all_fatal_passed: bool,
	pub checks: Vec<HealthCheck>,
	/// When the checks ran.
	pub checked_at_ms: Option<u64>,
	/// The report comes from a health check that was asked for, not from startup.
	pub rechecked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
	pub name: String,
	/// `passed`, `warning` or `failed`.
	pub outcome: String,
	pub message: String,
	pub duration_ms: u64,
	/// Stable identifier, for example `render_node`.
	pub id: Option<String>,
	/// What to change when the check did not pass.
	pub hint: Option<String>,
	/// A failure keeps Pyroshine from starting.
	pub fatal: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listeners {
	pub address: String,
	pub http_port: u16,
	pub https_port: u16,
	pub rtsp_port: u16,
	pub video_port: u16,
	pub audio_port: u16,
	pub control_port: u16,
}

/// Pending pairing requests, sent by `GetPairing` and `PairingChanged`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSnapshot {
	/// `webserver.enable_pairing` of the running configuration.
	pub enabled: bool,
	pub requests: Vec<PendingPairing>,
}

/// A pairing request waiting for the operator.
///
/// `request` identifies this exact request. Approval and rejection must echo
/// it; a request that replaced it under the same client ID has another token,
/// so stale input can never approve the replacement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairing {
	/// Client ID sent by Moonlight. Many clients send the same ID, so it does
	/// not identify a device; the certificate fingerprint does.
	pub client_id: String,
	/// What the client calls itself, which proves nothing. Moonlight sends none.
	pub name: Option<String>,
	pub request: String,
	pub requester: String,
	/// SHA-256 of the client certificate (hex).
	pub fingerprint: Option<String>,
	pub received_at_ms: u64,
	/// Time left to enter the PIN.
	pub approval_expires_in_ms: u64,
	/// A PIN was accepted; the client is completing the protocol.
	pub approved: bool,
}

/// A link that lets one client pair without a PIN, until it is used or expires.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingLink {
	pub link: String,
	/// The address that the link names.
	pub address: String,
	pub expires_in_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingOutcome {
	/// The client completed pairing and is now trusted.
	Paired,
	/// The operator rejected the request.
	Rejected,
	/// The client gave up or the approval wait ended.
	Cancelled,
	/// The request expired.
	Expired,
	/// The client sent a new request under the same client ID.
	Replaced,
	/// The cryptographic exchange failed (for example a wrong PIN).
	Failed,
	/// A revocation or shutdown cleared every pending request.
	Cleared,
}

/// Sent by `PairingResolved` when a pending request leaves the queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingResolution {
	pub client_id: String,
	pub request: String,
	pub outcome: PairingOutcome,
}

/// Paired clients, sent by `GetClients` and by the web interface when they change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientsSnapshot {
	pub clients: Vec<PairedClient>,
	/// Client IDs from older state files without a known certificate. They
	/// cannot authorize HTTPS on their own.
	pub legacy_client_ids: Vec<String>,
}

/// What a paired client may do. The defaults are what a newly paired client
/// gets; only differences from them are stored, so a permission added later
/// applies to existing clients with its default. A document must name every
/// permission: an omitted one is an error, never a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientPermissions {
	/// Start applications.
	pub launch: bool,
	/// End, replace or take over a session that another client owns. A client
	/// may always resume and end its own.
	pub other_sessions: bool,
	/// Keyboard and text input.
	pub keyboard: bool,
	/// Mouse, touch and pen input.
	pub pointer: bool,
	/// Game controllers.
	pub controllers: bool,
	/// Send its microphone to the host.
	pub microphone: bool,
	/// Make the host sleep, hibernate, restart or shut down.
	pub power: bool,
	/// Let new clients pair, with the PIN they show.
	pub approve_devices: bool,
	/// Run the commands that the configuration names.
	pub commands: bool,
	/// Share the clipboard with the session's applications, both ways.
	pub clipboard: bool,
}

impl ClientPermissions {
	pub const ALL: Self = Self {
		launch: true,
		other_sessions: true,
		keyboard: true,
		pointer: true,
		controllers: true,
		microphone: true,
		power: true,
		approve_devices: true,
		commands: true,
		clipboard: true,
	};
	pub const NONE: Self = Self {
		launch: false,
		other_sessions: false,
		keyboard: false,
		pointer: false,
		controllers: false,
		microphone: false,
		power: false,
		approve_devices: false,
		commands: false,
		clipboard: false,
	};
}

impl Default for ClientPermissions {
	/// Only what a stream needs: not turning the host off, which nobody may be
	/// there to undo, nor letting others in, running commands or reading what is
	/// copied.
	fn default() -> Self {
		Self {
			power: false,
			approve_devices: false,
			commands: false,
			clipboard: false,
			..Self::ALL
		}
	}
}

/// How a paired client's streams differ from the configuration, where `None` is what the
/// configuration says, and which profiles it has. Reading one brings the profiles in the one form
/// that [`Self::settle`] describes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ReadClientSettings")]
pub struct ClientSettings {
	/// The most the client gets of what it asks for, in kbit/s.
	pub max_bitrate_kbps: Option<u32>,
	pub adaptive_bitrate: Option<bool>,
	/// For applications that the client starts and that have no limit of their
	/// own.
	pub frame_limit: Option<ClientFrameLimit>,
	pub night_mode: Option<bool>,
	pub headphone_surround: Option<bool>,
	/// The profile, by id, that the client used last, or if it used none yet the first of
	/// [`Self::profile_choices`]. `None` is the Main profile, the account that runs Pyroshine.
	pub profile: Option<String>,
	/// Device-specific compatibility and HDR settings.
	pub stream_profile: Option<ClientProfile>,
	/// The profiles that the client is assigned to, by id or [`HOST_PROFILE`]. It is offered what
	/// runs in them and nothing else. Empty: it is assigned to none, and has the Main profile.
	/// Only [`NO_PROFILE`]: it has not even that.
	pub profile_choices: Vec<String>,
	/// Whether the client is offered Desktop Mode. Only a client that has the Main profile ever is.
	pub desktop_mode: bool,
}

impl Default for ClientSettings {
	fn default() -> Self {
		ReadClientSettings::default().into()
	}
}

/// Previous builds of the Game Mode branch wrote the stream profile under
/// the same key that now holds the last game profile ID.
#[derive(Deserialize)]
#[serde(untagged)]
enum ReadClientProfile {
	Id(String),
	Stream(ClientProfile),
}

/// [`ClientSettings`] as they are written anywhere.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ReadClientSettings {
	max_bitrate_kbps: Option<u32>,
	adaptive_bitrate: Option<bool>,
	frame_limit: Option<ClientFrameLimit>,
	night_mode: Option<bool>,
	headphone_surround: Option<bool>,
	profile: Option<ReadClientProfile>,
	stream_profile: Option<ClientProfile>,
	profile_choices: Vec<String>,
	desktop_mode: Option<bool>,
	/// UPGRADE: from the nightlies of 0.27, remove in 0.28. The names under which they wrote a
	/// client's profiles, in any form. No stable release wrote them, and they are no longer read.
	/// Settings that have one give the client nothing: without them it would read as a client of
	/// the Main profile, which it may have been kept from.
	steam_profile: Option<serde::de::IgnoredAny>,
	profile_only: Option<serde::de::IgnoredAny>,
}

impl From<ReadClientSettings> for ClientSettings {
	fn from(read: ReadClientSettings) -> Self {
		let (profile, legacy_stream_profile) = match read.profile {
			Some(ReadClientProfile::Id(id)) => (Some(id), None),
			Some(ReadClientProfile::Stream(stream)) => (None, Some(stream)),
			None => (None, None),
		};
		let unreadable_assignment = legacy_stream_profile.is_some() && read.profile_choices.is_empty();
		let mut settings = Self {
			max_bitrate_kbps: read.max_bitrate_kbps,
			adaptive_bitrate: read.adaptive_bitrate,
			frame_limit: read.frame_limit,
			night_mode: read.night_mode,
			headphone_surround: read.headphone_surround,
			profile,
			stream_profile: read.stream_profile.or(legacy_stream_profile),
			profile_choices: read.profile_choices,
			desktop_mode: read.desktop_mode.unwrap_or(true),
		};
		if read.steam_profile.is_some() || read.profile_only.is_some() || unreadable_assignment {
			settings.profile = None;
			settings.profile_choices = vec![NO_PROFILE.into()];
		}
		settings.settle();
		settings
	}
}

/// How much of this PC a profile sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileView {
	/// Everything, except that its home folder takes the place of the host's.
	Whole,
	/// The system, its own home folder and the folders that the configuration adds.
	Short,
}

/// The games of the shared Steam libraries that a profile has: `"all"`, `"none"` or a list of
/// Steam app IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedGames {
	All,
	None,
	#[serde(untagged)]
	Only(Vec<u32>),
}

/// What the operator sets for a profile. A change names every field but `color`, `icon` and
/// `empties_itself`, which it clears if it does not name them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSettings {
	/// Shown to people: 1 to 40 characters, different from the other profiles'.
	pub name: String,
	/// `#rrggbb`.
	pub color: Option<String>,
	/// The name of a [`BuiltinIcon`], or `picture:` and the SHA-256 of a picture that was uploaded. Absent: the
	/// first letter of the name, which also stands for a name that the server does not know.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub icon: Option<String>,
	pub view: ProfileView,
	pub shared_games: SharedGames,
	/// After each session in it that ended, it is reset as a reset of the profile does without the games.
	/// Absent when it is not.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub empties_itself: bool,
}

/// A profile to create. Pyroshine makes its id from the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProfile {
	pub name: String,
	pub color: Option<String>,
	/// As [`ProfileSettings::icon`].
	#[serde(skip_serializing_if = "Option::is_none")]
	pub icon: Option<String>,
	#[serde(default = "NewProfile::view")]
	pub view: ProfileView,
	#[serde(default = "NewProfile::shared_games")]
	pub shared_games: SharedGames,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub empties_itself: bool,
}

impl NewProfile {
	fn view() -> ProfileView {
		ProfileView::Short
	}

	fn shared_games() -> SharedGames {
		SharedGames::All
	}
}

impl From<NewProfile> for ProfileSettings {
	fn from(new: NewProfile) -> Self {
		Self {
			name: new.name,
			color: new.color,
			icon: new.icon,
			view: new.view,
			shared_games: new.shared_games,
			empties_itself: new.empties_itself,
		}
	}
}

/// What a copy of a profile is to be.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProfileCopy {
	/// Its name, by the rules of [`ProfileSettings::name`].
	pub name: String,
	/// `#rrggbb`. Absent: the original's.
	pub color: Option<String>,
	/// Only what a reset of the original would keep: the games that it installed.
	#[serde(default)]
	pub reset: bool,
}

/// The profiles of this PC, sent when asked for and when they change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesSnapshot {
	/// By name, without the Main profile.
	pub profiles: Vec<Profile>,
	/// Absent without other profiles: every client has it then.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub main_profile: Option<MainProfile>,
	/// Why this PC cannot give profiles the shared games, and what to do, in sentences for the
	/// administrator. `None`: it can, or that has not been checked.
	pub shared_games_unavailable: Option<String>,
	/// The copy of a profile that runs, or how the last one ended until `CancelProfileCopy`
	/// or the next one.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub copy: Option<ProfileCopy>,
}

/// How far a copy of a profile is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileCopyState {
	Copying,
	/// Until a session ends, so that it does not disturb the game.
	Waiting,
	/// The new profile is in the list.
	Finished,
	/// There is no new profile, and nothing is left of it.
	Failed,
}

/// A copy of a profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCopy {
	/// The id of the profile that is copied.
	pub source: String,
	/// What the new profile is called.
	pub name: String,
	pub state: ProfileCopyState,
	pub done_bytes: u64,
	/// 0 until it is known.
	pub total_bytes: u64,
	/// The id of the new profile, once it is finished.
	pub id: Option<String>,
	/// How many entries were left out: pipes, sockets, devices and files that nobody may read.
	pub left_out: u64,
	/// A copy of only the games may lack some, because a folder could not be read.
	pub games_left_out: bool,
	/// Why it failed, in sentences for the administrator.
	pub error: Option<String>,
}

/// One profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
	/// Names its folders and never changes. [`ClientSettings::profile`] and an application's
	/// `profile` refer to it.
	pub id: String,
	#[serde(flatten)]
	pub settings: ProfileSettings,
	/// Absent for a home folder from before 0.27.
	pub created_at_ms: Option<u64>,
	/// Its home folder on this PC, which its first launch makes.
	pub home: String,
	/// Absent until measured, which starts when somebody asks for the profiles and no session
	/// runs; the changed profiles follow.
	pub sizes: Option<ProfileSizes>,
	/// The paired clients that are assigned to it.
	pub clients: Vec<ProfileClient>,
	/// The configured applications and scanners that always run in it. While there are any,
	/// it cannot be deleted.
	pub applications: Vec<String>,
	/// A session runs in it. It can be neither reset nor deleted.
	pub in_session: bool,
	/// The player types a PIN before something starts in it. The PIN itself is never sent.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub has_pin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSizes {
	/// Settings, saves and the launchers themselves: what a reset deletes.
	pub home_bytes: u64,
	/// Games that it installed, and its changes to shared ones: what a reset keeps.
	pub games_bytes: u64,
	/// What a copy of the profile takes at most. 0 where the file system lets both share the space: usually
	/// a copy takes none then, but single files may not be shared.
	pub copy_bytes: u64,
	pub measured_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileClient {
	pub fingerprint: String,
	pub label: Option<String>,
	/// It is the one that the client used last, [`ClientSettings::profile`].
	pub current: bool,
	/// Only for the Main profile: the client has it because it is assigned to no profile. Assigned
	/// to one, it does not have the Main profile any more.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub by_default: bool,
}

/// The Main profile: the account that runs Pyroshine, with its own Steam and all its applications.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainProfile {
	/// The paired clients that have it. Only these can have Desktop Mode, unless
	/// [`ClientSettings::desktop_mode`] says no.
	pub clients: Vec<ProfileClient>,
	/// A session runs in it, which may be Desktop Mode.
	pub in_session: bool,
	/// As [`ProfileSettings::icon`].
	#[serde(skip_serializing_if = "Option::is_none")]
	pub icon: Option<String>,
	/// As [`Profile::has_pin`].
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub has_pin: bool,
}

/// An icon that Pyroshine brings for profiles, sent by `GET profiles/icons`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinIcon {
	/// What [`ProfileSettings::icon`] names. The same in every version.
	pub name: String,
	/// For people.
	pub label: String,
}

/// The games of the shared Steam libraries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedGamesSnapshot {
	/// By title.
	pub games: Vec<SharedGame>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedGame {
	/// What [`SharedGames::Only`] lists.
	pub app_id: u32,
	pub title: String,
	/// The space it uses, once, for all profiles.
	pub size_bytes: Option<u64>,
}

/// How long the profiles were played, from the session history, sent by `GET profiles/played`.
/// Time counts while a client streams and the game is not paused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayTimesSnapshot {
	/// The shorter period, in days up to now: 7, or less if the history keeps less.
	pub recent_days: u32,
	/// The longer period: 30, or less if the history keeps less.
	pub days: u32,
	/// Those that were played in the longer period, by id. Without a history there are none.
	pub profiles: Vec<ProfilePlayTime>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePlayTime {
	/// [`Profile::id`].
	pub id: String,
	/// In the shorter period.
	pub recent_ms: u64,
	/// In the longer period, which includes the shorter one.
	pub played_ms: u64,
	/// Up to three games with the most time in the longer period, most played first. Empty if
	/// only Steam itself was open.
	pub games: Vec<PlayedGame>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayedGame {
	/// The title in the application list, or of the game's window. A program in the profile can
	/// choose the latter, so it is nothing but text to show.
	pub title: String,
	pub played_ms: u64,
}

/// The profile a session runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfile {
	pub id: String,
	pub name: String,
}

/// Stands for the account that runs Pyroshine where a list of profiles needs it. No profile
/// can have this id.
pub const HOST_PROFILE: &str = "@host";

/// In place of the profiles of a client that has none at all, not even the Main profile. No operation
/// takes a client's last profile away like that; it is what a client keeps that an earlier version
/// limited to profiles that it did not have, or whose profiles cannot be read.
pub const NO_PROFILE: &str = "@none";

impl ClientSettings {
	/// The names of the fields.
	pub const NAMES: [&str; 9] = [
		"max_bitrate_kbps",
		"adaptive_bitrate",
		"frame_limit",
		"night_mode",
		"headphone_surround",
		"profile",
		"profile_choices",
		"desktop_mode",
		"stream_profile",
	];

	/// Whether the client has the Main profile: it is assigned to it, or to none.
	pub fn has_main_profile(&self) -> bool {
		self.profile_choices.is_empty() || self.is_assigned_to(HOST_PROFILE)
	}

	/// Whether the client is assigned to the profile `id`, or with [`HOST_PROFILE`] to the Main profile.
	pub fn is_assigned_to(&self, id: &str) -> bool {
		self.profile_choices.iter().any(|choice| choice == id)
	}

	/// Assign the client to the profile `id`, or no longer.
	pub fn assign(&mut self, id: &str, assigned: bool) {
		if assigned == self.is_assigned_to(id) {
			return;
		}
		if assigned {
			self.profile_choices.push(id.into());
		} else {
			self.profile_choices.retain(|choice| choice != id);
			self.profile.take_if(|profile| profile == id);
		}
		self.settle();
	}

	/// Bring the profiles in their one form: each is named once, [`Self::profile`] is one of
	/// [`Self::profile_choices`], and it is `None` only for a client that has the Main profile or
	/// no profile at all.
	pub fn settle(&mut self) {
		let choices = &mut self.profile_choices;
		let last = self.profile.take().filter(|profile| profile != HOST_PROFILE);
		if let Some(last) = &last
			&& !choices.contains(last)
		{
			choices.insert(0, last.clone());
		}
		let mut seen = std::collections::HashSet::new();
		choices.retain(|choice| seen.insert(choice.clone()));
		if choices.len() > 1 {
			choices.retain(|choice| choice != NO_PROFILE);
		}
		let first = || choices.iter().find(|choice| *choice != NO_PROFILE).cloned();
		self.profile = last.or_else(|| match choices.iter().any(|choice| choice == HOST_PROFILE) {
			true => None,
			false => first(),
		});
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientFrameLimit {
	Off,
	/// The frame rate of the stream.
	Stream,
	Fps(u32),
}

/// Per-certificate overrides of Auto HDR rendering parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoHdrTuning {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub peak_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sdr_white_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub middle_gray_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub intensity_percent: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub contrast_percent: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub saturation_percent: Option<u16>,
}

/// Operator preferences for the next native Game Mode authorization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientProfile {
	/// The kind of hardware selected by the operator.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub device: Option<ClientDevice>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub auto_hdr_tuning: Option<AutoHdrTuning>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub auto_hdr_veto: bool,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub cursor_in_video: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub moonlight_tvos_workaround: Option<bool>,
	pub family: ClientFamilyPreference,
	pub compatibility: ClientCompatibility,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub luminance: Option<DisplayLuminance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientDevice {
	Pc,
	Smartphone,
	Tablet,
	Console,
	Tv,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientFamilyPreference {
	#[default]
	Auto,
	MacEnhanced,
	QtVPlus,
	MoonlightApple,
	VoidLink,
	Nightjar,
}

impl ClientProfile {
	/// Resolve the operator's compatibility choice for the selected family.
	pub fn effective_compatibility(self) -> ClientCompatibility {
		match (self.compatibility, self.family) {
			(
				ClientCompatibility::Auto,
				ClientFamilyPreference::MacEnhanced
				| ClientFamilyPreference::QtVPlus
				| ClientFamilyPreference::VoidLink,
			) => ClientCompatibility::Foundation,
			(compatibility, _) => compatibility,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientCompatibility {
	#[default]
	Auto,
	Standard,
	Foundation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientFamilySource {
	Manual,
	Detected,
	Unknown,
	Conflicting,
}

/// Validated display limits in cd/m², distinct from the content's light levels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "DisplayLuminanceValues", into = "DisplayLuminanceValues")]
pub struct DisplayLuminance(DisplayLuminanceValues);

// Validation excludes NaN and infinity.
impl Eq for DisplayLuminance {}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayLuminanceValues {
	pub min_nits: f64,
	pub max_nits: f64,
	pub max_average_nits: f64,
}

impl TryFrom<DisplayLuminanceValues> for DisplayLuminance {
	type Error = &'static str;

	fn try_from(values: DisplayLuminanceValues) -> Result<Self, Self::Error> {
		if !(0.0..=100.0).contains(&values.min_nits) {
			return Err("min_nits");
		}
		if !(1.0..=10_000.0).contains(&values.max_nits) {
			return Err("max_nits");
		}
		if !(1.0..=values.max_nits).contains(&values.max_average_nits) || values.min_nits > values.max_average_nits {
			return Err("max_average_nits");
		}
		Ok(Self(values))
	}
}

impl From<DisplayLuminance> for DisplayLuminanceValues {
	fn from(luminance: DisplayLuminance) -> Self {
		luminance.0
	}
}

impl DisplayLuminance {
	/// The virtual output's existing PQ luminance range.
	pub const HOST_REFERENCE: Self = Self(DisplayLuminanceValues {
		min_nits: 0.0,
		max_nits: 10_000.0,
		max_average_nits: 10_000.0,
	});
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LuminanceSource {
	Manual,
	Client,
	Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLuminance {
	pub source: LuminanceSource,
	pub limits: DisplayLuminance,
}

/// Policy snapshot for the current authorization. An unresolved family is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveClientProfile {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub auto_hdr_tuning: Option<AutoHdrTuning>,
	#[serde(default)]
	pub auto_hdr_veto: bool,
	pub family: Option<ClientFamilyPreference>,
	pub family_source: ClientFamilySource,
	pub compatibility: ClientCompatibility,
	/// Display limits selected at authorization. PQ uses these on the virtual output.
	#[serde(default)]
	pub luminance: Option<ResolvedLuminance>,
}

/// One trusted client certificate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
	/// SHA-256 of the client certificate (hex); the credential's identity.
	pub fingerprint: String,
	/// Client IDs associated with this certificate when it was paired.
	pub client_ids: Vec<String>,
	/// Name assigned by the host operator.
	pub label: Option<String>,
	/// Recorded for pairings completed by versions that store it.
	pub paired_at_ms: Option<u64>,
	/// Last authenticated request since the daemon started.
	pub last_seen_ms: Option<u64>,
	pub last_address: Option<String>,
	pub permissions: ClientPermissions,
	pub settings: ClientSettings,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub legacy_moonlight_tvos_workaround: bool,
	#[serde(default)]
	pub authorized_profile: Option<EffectiveClientProfile>,
}

/// The configuration file as the daemon reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigDocument {
	pub path: String,
	/// Opaque content revision; pass it back with a save.
	pub revision: String,
	pub writable: bool,
	pub read_only_reason: Option<String>,
	/// The file differs from the configuration the daemon started with.
	pub restart_required: bool,
	/// The complete configuration, with defaults for omitted settings, using
	/// the same names as `config.toml`.
	pub values: serde_json::Value,
	/// The default configuration.
	pub defaults: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigIssue {
	/// Dotted setting path, for example `stream.video.port` or `application[2].command`.
	pub path: Option<String>,
	pub message: String,
}

/// Result of validating a configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
	pub valid: bool,
	pub issues: Vec<ConfigIssue>,
	/// Settings that differ from the file.
	pub changed_paths: Vec<String>,
	/// Saving would leave the file different from the running configuration.
	pub restart_required: bool,
}

/// Result of saving a configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveOutcome {
	pub revision: String,
	pub changed_paths: Vec<String>,
	pub restart_required: bool,
}

/// Sent after a configuration was saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSaved {
	pub revision: String,
	pub restart_required: bool,
}

/// Auto HDR processing applied to a transmitted HDR frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHdrStatus {
	Inactive,
	VulkanItm,
	TrueHdr,
}

/// Aggregated statistics of the live video stream, sent about once per
/// second while a client is streaming.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamStats {
	pub epoch: u64,
	/// Processing on the latest transmitted content, absent for SDR or before a frame arrives.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr: Option<AutoHdrStatus>,
	pub at_ms: u64,
	/// Length of the aggregation window.
	pub window_ms: u64,
	pub frames: u64,
	pub fps: f64,
	pub key_frames: u64,
	/// Encoder output rate.
	pub encoded_bitrate_bps: f64,
	/// Submitted UDP payload rate, including FEC, headers and encryption.
	pub wire_bitrate_bps: f64,
	/// Wire bytes above encoded bytes, in percent of encoded bytes.
	pub transport_overhead_percent: Option<f64>,
	pub packets: u64,
	pub failed_packets: u64,
	pub discarded_packets: u64,
	pub stale_frames_dropped: u64,
	/// Frame samples the aggregator could not read in time. Telemetry never
	/// slows the stream; it drops samples instead.
	pub samples_dropped: u64,
	pub stages: Vec<StageStats>,
	/// Frame pacing of the captured content; absent when no frame was
	/// captured in the window.
	pub capture: Option<CaptureStats>,
	/// The daemon's reading of this window: bottlenecks and causes worth
	/// the operator's attention, most important first. Empty when nothing
	/// stands out.
	pub findings: Vec<Finding>,
	/// Activity of the capture GPU over the window; absent when its driver
	/// exposes no sensors.
	pub gpu: Option<GpuStats>,
	/// Parity the window's frames carried and the client's loss reports;
	/// absent when no frame was sampled in the window.
	pub fec: Option<FecStats>,
	/// Round-trip time, socket waits, host queue drops, client recovery
	/// requests and audio underruns.
	pub network: Option<NetworkStats>,
}

/// Forward error correction over one statistics window (or a span of them
/// in the session history's timeline).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FecStats {
	/// Parity percentage the frames' layouts carried, averaged over frames.
	pub percent_avg: f64,
	pub percent_min: u8,
	pub percent_max: u8,
	/// Highest percentage configured or chosen by automatic FEC; above
	/// `percent_max` when a frame's block layout could not carry it.
	pub requested_percent_max: u8,
	pub data_shards: u64,
	pub parity_shards: u64,
	/// FEC status reports the client sent. Moonlight reports only blocks
	/// that lost packets, so none means no loss was reported.
	pub client_reports: u64,
	/// Data packets the client did not receive.
	pub client_missing_packets: u64,
	/// Blocks that lost packets and were repaired from parity.
	pub client_recovered_blocks: u64,
	/// Blocks that lost more packets than their parity could repair.
	pub client_unrecoverable_blocks: u64,
	/// Largest share of one reported block's data the client did not
	/// receive, in percent: a burst larger than the parity percentage cannot
	/// be repaired.
	pub client_worst_block_loss_percent: f64,
	/// Data packets of the reported blocks; with `client_reports`, their
	/// average size.
	pub client_block_data_packets: u64,
}

/// The network around the video stream over one statistics window (or a span
/// of them, or a whole session in its summary).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetworkStats {
	/// Round-trip time to the client, as acknowledgements on the control channel
	/// measured it. Absent when none arrived.
	pub rtt_avg_ms: Option<f64>,
	pub rtt_max_ms: Option<f64>,
	/// Times the video socket's send buffer was full, and the time spent
	/// waiting for room. Waits pace the stream; they lose nothing.
	pub socket_waits: u64,
	pub socket_wait_ms: f64,
	/// Packets the host's network queue dropped (all traffic on the
	/// interface, read every few seconds).
	pub host_queue_drops: u64,
	/// Keyframes and reference-frame invalidations the client requested
	/// after losing frames.
	pub idr_requests: u64,
	pub reference_invalidations: u64,
	/// Times an application's audio stream ran dry.
	pub audio_underruns: u64,
}

/// Activity of the capture GPU over one statistics window. Every reading is
/// optional: drivers expose different sensors, and an unreadable sensor is
/// omitted rather than reported as zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpuStats {
	/// Kernel driver, for example `amdgpu`, `i915`, `xe` or `nvidia`.
	pub driver: String,
	/// Where the readings come from: `sysfs` (kernel interfaces) or `nvml`.
	pub source: String,
	/// Share of the window the GPU's graphics/compute engines were busy, in percent.
	pub busy_percent: Option<f64>,
	/// Share of the window the video encode engine was busy, in percent.
	pub encoder_busy_percent: Option<f64>,
	pub core_clock_mhz: Option<f64>,
	pub memory_clock_mhz: Option<f64>,
	/// Edge (or the only reported) temperature.
	pub temperature_c: Option<f64>,
	/// Hottest point (junction or hotspot) where the driver reports it.
	pub hotspot_c: Option<f64>,
	pub power_w: Option<f64>,
	pub power_limit_w: Option<f64>,
	pub vram_used_bytes: Option<u64>,
	pub vram_total_bytes: Option<u64>,
	/// GPU time of the streamed application and of Pyroshine itself, where the
	/// driver attributes it to processes.
	pub processes: Vec<GpuProcessStats>,
}

/// GPU use of one group of processes over the window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpuProcessStats {
	/// `application` (the launched application's unit) or `pyroshine`
	/// (capture, composition, color conversion and encoding).
	pub role: String,
	pub label: String,
	/// Busy share per engine, busiest first. An engine shared by several
	/// queues can exceed 100 %.
	pub engines: Vec<GpuEngineStats>,
	/// Video memory resident for the group, where reported.
	pub vram_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpuEngineStats {
	/// The driver's engine name, for example `gfx`, `enc` or `render`.
	pub engine: String,
	/// `graphics`, `compute`, `video_encode`, `video_decode`, `video`
	/// (shared encode/decode engine), `copy` or `other`.
	pub class: String,
	pub busy_percent: f64,
}

/// One conclusion drawn from a statistics window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
	/// Stable identifier, for example `encoder_bound`.
	pub id: String,
	/// `info` or `warning`.
	pub severity: String,
	/// One line, for example "The encoder limits the frame rate".
	pub title: String,
	/// The numbers behind it.
	pub detail: String,
	/// What the operator can change.
	pub hint: Option<String>,
}

/// How the application's frames reached the encoder over the window: their
/// content-time intervals (the frame times a client sees in RTP timestamps
/// and paces VRR presentation by) and the capture pacing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureStats {
	/// `vrr` when frames were captured as the application presented them
	/// (the client requested VRR presentation), `fixed` when captured on the
	/// stream's refresh clock, `mixed` when the pacing changed in the window.
	pub pacing: String,
	/// New frames per second of content time; zero when the content was static.
	pub source_fps: f64,
	/// Content-time interval between consecutive new frames, in microseconds.
	pub interval_p50_us: f64,
	pub interval_p95_us: f64,
	pub interval_p99_us: f64,
	pub interval_max_us: f64,
	pub interval_stddev_us: f64,
	/// Share of intervals that differ from the previous one by more than 2 ms,
	/// in percent: visible unevenness when a display follows the frame times.
	pub uneven_percent: f64,
	/// Time from content becoming current to its capture, in microseconds.
	pub content_age_p50_us: f64,
	pub content_age_p95_us: f64,
	/// How the frames were produced (direct export or composition).
	pub path: Option<CapturePathStats>,
}

/// How the window's frames reached the encoder.
///
/// Direct export hands the application's own DMA-BUF to the encoder;
/// composition renders the scene into a capture buffer first, which costs
/// GPU time on the game's GPU and adds latency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturePathStats {
	/// `direct`, `direct_late`, `composited` or `mixed`: the path of every
	/// frame in the window, or `mixed`.
	pub current: String,
	/// The application's buffer, exported unchanged.
	pub direct_frames: u64,
	/// Direct export with the cursor or a Steam notification drawn by the
	/// encoder's color conversion.
	pub direct_late_frames: u64,
	/// Composited by the compositor.
	pub composited_frames: u64,
	/// Why frames were composited, most frequent first.
	pub composition_reasons: Vec<CompositionReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionReason {
	/// Stable identifier, for example `scaling` or `steam_overlay`.
	pub id: String,
	pub label: String,
	pub hint: Option<String>,
	pub frames: u64,
}

/// Timing of one pipeline stage over the window, in microseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StageStats {
	pub id: String,
	pub label: String,
	pub avg_us: f64,
	pub p50_us: f64,
	pub p95_us: f64,
	pub max_us: f64,
}

/// Notable backend event, sent by `ServerEvent` and listed in the event log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEvent {
	/// `info`, `warning` or `error`.
	pub level: String,
	pub code: String,
	pub message: String,
	pub at_ms: u64,
	/// What the operator can do about it, when something is known.
	pub hint: Option<String>,
}

/// Everything needed to diagnose the host in one document, as copied by
/// the web interface's "Copy diagnostics".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticReport {
	pub generated_at_ms: u64,
	/// Includes the most recent health report.
	pub server: ServerInfo,
	pub session: SessionSnapshot,
	pub stats: Option<StreamStats>,
	/// Recent events, oldest first.
	pub events: Vec<ServerEvent>,
	/// Operating system, kernel, CPU and GPUs. Absent when reading them failed.
	pub host: Option<HostInfo>,
	/// The optional TrueHDR runtime. Absent from a server that cannot download it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub true_hdr: Option<TrueHdrStatus>,
}

/// The host's hardware and software, for support reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
	/// Kernel release, for example `6.17.2-arch1-1`.
	pub kernel: String,
	/// `PRETTY_NAME` from os-release.
	pub os: Option<String>,
	pub cpu: Option<String>,
	pub cpu_threads: u32,
	pub memory_total_bytes: Option<u64>,
	/// The systemd unit Pyroshine runs in, for example `pyroshine@user.service`.
	pub service_unit: Option<String>,
	/// `system` or `user`: which systemd instance runs the unit.
	pub service_scope: Option<String>,
	pub gpus: Vec<GpuDevice>,
}

/// A DRM render node and the device behind it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDevice {
	pub render_node: String,
	pub pci_address: Option<String>,
	/// PCI vendor and device IDs, for example `0x1002` and `0x7550`.
	pub vendor_id: Option<String>,
	pub device_id: Option<String>,
	pub driver: Option<String>,
	/// Version of an out-of-tree kernel driver (NVIDIA); in-tree drivers
	/// follow the kernel.
	pub driver_version: Option<String>,
	pub vbios: Option<String>,
	/// The device Pyroshine captures and encodes on.
	pub capture: bool,
}

/// The application catalog, sent when asked for and when it changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibrarySnapshot {
	/// Increments whenever the applications offered to clients change.
	pub generation: u64,
	/// A scan is running.
	pub scanning: bool,
	/// Launcher changes update the catalog automatically (`[library]`).
	pub auto_refresh: bool,
	pub poll_interval_secs: u64,
	/// When the catalog was last reconciled.
	pub last_refresh_ms: Option<u64>,
	/// A problem not tied to one source, for example that visibility choices
	/// cannot be saved.
	pub notice: Option<String>,
	pub sources: Vec<LibrarySource>,
	/// Manual entries first, then discovered ones, in catalog order.
	/// Includes entries clients are not offered (hidden, replaced, duplicate).
	pub applications: Vec<LibraryApplication>,
}

/// One `[[application_scanner]]` and how its last scan went.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibrarySource {
	/// Position among the configured scanners.
	pub scanner: u32,
	/// `steam`, `lutris`, `heroic`, `epic`, `bottles`, `faugus` or `desktop`.
	pub kind: String,
	pub label: String,
	/// The configured location it reads.
	pub root: String,
	/// `pending`, `ok`, `partial` (some locations failed) or `failed`.
	pub status: String,
	pub message: Option<String>,
	pub hint: Option<String>,
	pub applications: u32,
	/// Applications offered from an earlier scan because their location is
	/// currently unreadable.
	pub stale_applications: u32,
	pub last_scan_ms: Option<u64>,
	pub duration_ms: Option<u64>,
	/// Changes are noticed immediately (file notifications); otherwise by
	/// the periodic check only.
	pub watched: bool,
}

/// One catalog entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryApplication {
	/// Capture mode (`game` or `desktop`), independent of launcher origin.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mode: Option<String>,
	/// Stable identity: `manual:<index>` or `<launcher>:<native id>`
	/// (`steam:620`). Hiding an application names it by this.
	pub key: String,
	/// Moonlight application ID; 0 for entries never offered.
	pub id: i32,
	/// Title as clients see it.
	pub title: String,
	/// `manual`, `steam`, `lutris`, `heroic`, `epic`, `bottles`, `faugus` or `desktop`.
	pub source: String,
	pub source_label: String,
	pub manual: bool,
	/// Index of the scanner that found it.
	pub scanner: Option<u32>,
	/// Launcher-native identity (Steam app ID, Lutris slug, ...).
	pub native_id: Option<String>,
	/// `available`, `stale`, `hidden`, `shadowed` or `duplicate`.
	pub state: String,
	/// Clients see it in their app list.
	pub offered: bool,
	/// Why it is not offered, or why it is stale.
	pub state_detail: Option<String>,
	/// Whether it can be hidden from clients.
	pub can_hide: bool,
	/// Where its box art comes from (`steam`, `steam_custom`, `launcher`,
	/// `desktop_icon`, `manual`, `icon_theme`); `None` without box art.
	pub artwork: Option<String>,
	pub command: Vec<String>,
}

/// Editable configuration settings. The daemon
/// builds it next to the typed configuration it describes, and a test
/// requires it to cover every setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigSchema {
	pub sections: Vec<SchemaSection>,
	pub fields: Vec<FieldSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaSection {
	pub id: String,
	/// Heading of the menu's group that holds the section.
	pub group: String,
	pub title: String,
	pub description: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FieldSpec {
	/// Dotted path in `config.toml` (relative to the item for list items).
	pub path: String,
	pub section: String,
	pub label: String,
	pub help: String,
	pub kind: FieldKind,
	/// Heading within the section, shared by neighbouring settings.
	pub heading: Option<String>,
	/// The conditions under which the setting has an effect.
	pub applies_when: Vec<AppliesWhen>,
	/// Require every condition to hold. The default is to require any one.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub applies_when_all: bool,
	/// Rarely needed or diagnostic; shown under "advanced".
	pub advanced: bool,
	/// Changing it can break streaming or weaken security if misused.
	pub caution: Option<String>,
	/// The setting must be present in an item (list items only).
	pub required: bool,
}

/// Another setting that decides whether a setting has an effect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliesWhen {
	/// Dotted path in `config.toml`; `list[].key` is `key` of any entry.
	pub path: String,
	/// Values for which the setting has an effect; null is "unset".
	pub values: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldKind {
	Text {
		/// `None` is a valid value (the setting is omitted from the file).
		optional: bool,
		placeholder: Option<String>,
		/// Suggested values for free-form settings.
		suggestions: Vec<String>,
	},
	Path {
		optional: bool,
		/// `~` and environment variables are expanded by Pyroshine.
		expands: bool,
		directory: bool,
	},
	Bool,
	Integer {
		min: f64,
		max: f64,
		unit: Option<String>,
		optional: bool,
	},
	Number {
		min: f64,
		max: f64,
		step: f64,
		unit: Option<String>,
		optional: bool,
	},
	Port,
	Choice {
		options: Vec<ChoiceOption>,
		/// Label for "unset" when the setting is optional.
		unset_label: Option<String>,
	},
	/// A choice saved as a number.
	IntegerChoice {
		options: Vec<IntegerOption>,
		/// Label for "unset" when the setting is optional.
		unset_label: Option<String>,
	},
	/// One argument vector (`["/usr/bin/steam", "-bigpicture"]`).
	Command {
		placeholders: Vec<String>,
	},
	/// A list of argument vectors (pre/post hooks).
	CommandList,
	/// Ordered pairs of Do and Undo argument vectors.
	/// `{ name, command }` entries.
	NamedCommandList,
	PrepCommandList,
	/// A list of paths.
	PathList {
		expands: bool,
		/// The string `auto` is a value too: Pyroshine finds the paths itself.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		automatic: bool,
	},
	/// A list of short strings (for example host names).
	TextList {
		placeholder: Option<String>,
	},
	/// Environment variables: a table of names to values.
	Environment,
	/// `[[application]]` entries.
	Applications {
		item: Vec<FieldSpec>,
	},
	/// `[[application_scanner]]` entries, one field set per `type`.
	Scanners {
		variants: Vec<ScannerVariant>,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
	pub value: String,
	pub label: String,
	pub description: String,
	/// A saved compatibility value, displayed only when already selected.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub legacy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegerOption {
	pub value: i64,
	pub label: String,
	pub description: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScannerVariant {
	/// Value of the `type` key.
	pub id: String,
	pub label: String,
	pub description: String,
	pub fields: Vec<FieldSpec>,
}

/// One session in the persistent history. Every value was measured or
/// negotiated on the host; nothing here is reported by the client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
	/// Row identifier, stable while the entry is kept.
	pub id: i64,
	pub epoch: u64,
	/// The application the client launched.
	pub application: String,
	/// The last foreground application, when it differed (for example a
	/// game started from Steam).
	pub foreground_application: Option<String>,
	/// Absent when `[history] record_client_address` is off.
	pub client_address: Option<String>,
	/// The operator's name for the client that streamed from that address,
	/// when it is known.
	pub client_label: Option<String>,
	/// The profile it ran in, by the name it had then. Absent when it ran in the account that
	/// runs Pyroshine, and from older records.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<SessionProfile>,
	pub started_at_ms: u64,
	/// Absent while the session runs.
	pub ended_at_ms: Option<u64>,
	/// What the client asked for.
	pub requested: Option<HistoryMode>,
	/// What was negotiated for the first stream of the session.
	pub video: Option<HistoryVideo>,
	pub audio_channels: Option<u8>,
	/// Times the client disconnected while the application kept running.
	pub disconnects: u32,
	/// Times a client resumed the session.
	pub reconnects: u32,
	/// Disconnects, resumes and the stop, oldest first (bounded).
	pub events: Vec<HistoryEvent>,
	pub stop: Option<HistoryStop>,
	/// Absent when the session never streamed a full statistics window.
	pub performance: Option<PerformanceSummary>,
	/// Version of Pyroshine that recorded the session. Absent from older
	/// records.
	pub server_version: Option<String>,
	/// The session's statistics over time, for its graphs. Stored apart from
	/// the entry and returned only when one session is requested; absent from
	/// pages and from sessions recorded before timelines were kept.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub timeline: Option<Vec<TimelinePoint>>,
}

/// One point of a session's timeline: one or more consecutive statistics
/// windows. Long sessions merge neighbouring windows so the timeline stays
/// bounded; `span_ms` says how much streaming a point covers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TimelinePoint {
	/// End of the point's last window (Unix milliseconds).
	pub at_ms: u64,
	/// Streaming time the point covers.
	pub span_ms: u64,
	pub windows: u32,
	pub frames: u64,
	pub fps: f64,
	/// The slowest window in the point.
	pub fps_min: f64,
	/// The game's own frame rate, when content was captured.
	pub source_fps: Option<f64>,
	pub key_frames: u64,
	pub encoded_bitrate_bps: f64,
	pub wire_bitrate_bps: f64,
	/// Average time per pipeline stage in microseconds, by stage id
	/// (including `total`).
	pub stage_avg_us: BTreeMap<String, f64>,
	/// The worst window's 95th percentile and slowest frame of the total
	/// pipeline time.
	pub latency_p95_us: f64,
	pub latency_max_us: f64,
	pub stale_frames_dropped: u64,
	pub failed_packets: u64,
	pub discarded_packets: u64,
	/// Frames composited instead of exported directly.
	pub composited_frames: u64,
	pub fec: Option<FecStats>,
	pub network: Option<NetworkStats>,
	pub gpu_busy_percent: Option<f64>,
	pub encoder_busy_percent: Option<f64>,
	pub gpu_temperature_c: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMode {
	pub width: u32,
	pub height: u32,
	pub refresh_rate: u32,
	pub hdr: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryVideo {
	pub codec: String,
	pub codec_label: String,
	pub chroma: String,
	pub bit_depth: u8,
	pub hdr: bool,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub bitrate_bps: u64,
	pub encoder: Option<String>,
	pub gpu: Option<String>,
	/// Absent from older records.
	pub packet_size: Option<u32>,
	pub encrypted: Option<bool>,
	pub transport: Option<TransportDetails>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEvent {
	pub at_ms: u64,
	/// `disconnected`, `reconnected` or `stopped`.
	pub kind: String,
	pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryStop {
	/// Machine-readable reason (see [`LastStop::reason`]); `interrupted`
	/// when Pyroshine stopped before the session ended.
	pub reason: String,
	pub message: String,
	pub detail: Option<String>,
	pub hint: Option<String>,
	pub unexpected: bool,
}

/// Host-side performance over every statistics window of a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerformanceSummary {
	/// Statistics windows aggregated (about one per second of streaming).
	pub windows: u32,
	pub streaming_ms: u64,
	pub frames: u64,
	pub fps_avg: f64,
	/// The slowest window.
	pub fps_min: f64,
	pub encoded_bitrate_avg_bps: f64,
	pub wire_bitrate_avg_bps: f64,
	pub stale_frames_dropped: u64,
	pub failed_packets: u64,
	pub discarded_packets: u64,
	/// Pipeline stages: mean of the windows' averages (weighted by frames)
	/// and the worst window's 95th percentile.
	pub stages: Vec<StageSummary>,
	pub gpu_busy_avg_percent: Option<f64>,
	pub encoder_busy_avg_percent: Option<f64>,
	pub gpu_temperature_max_c: Option<f64>,
	/// Findings by how many windows reported them, most frequent first.
	pub findings: Vec<FindingCount>,
	/// Absent from older records.
	pub key_frames: Option<u64>,
	/// The game's own frame rate, averaged over windows that captured
	/// content.
	pub source_fps_avg: Option<f64>,
	/// Share of captured frames that were composited instead of exported
	/// directly.
	pub composited_percent: Option<f64>,
	/// Frame samples telemetry could not read in time (never the stream's
	/// frames).
	pub samples_dropped: Option<u64>,
	/// Parity and the client's loss reports over the session.
	pub fec: Option<FecSummary>,
	/// Round-trip time (average and highest), and the session's totals of
	/// socket waits, host queue drops, client recovery requests and audio
	/// underruns.
	pub network: Option<NetworkStats>,
}

/// Forward error correction over a whole session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FecSummary {
	pub percent_avg: f64,
	pub percent_max: u8,
	/// Streaming time with any parity, in milliseconds.
	pub protected_ms: u64,
	pub client_reports: u64,
	pub client_missing_packets: u64,
	pub client_recovered_blocks: u64,
	pub client_unrecoverable_blocks: u64,
	/// Statistics windows in which the client reported loss, and in which a
	/// block was lost for good.
	pub windows_with_loss: u32,
	pub windows_with_unrecoverable_loss: u32,
	/// Largest share of one block the client lost, in percent.
	pub worst_block_loss_percent: f64,
	/// Average data packets per reported block.
	pub block_data_packets_avg: Option<f64>,
	/// Streaming time with parity at the configured maximum.
	pub at_max_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StageSummary {
	pub id: String,
	pub label: String,
	pub avg_us: f64,
	pub p95_max_us: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingCount {
	pub id: String,
	pub severity: String,
	pub title: String,
	pub windows: u32,
}

/// A page of the session history, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
	/// Whether history is recorded (`[history] enabled` and storage works).
	pub available: bool,
	/// Why history is unavailable or the last write failed.
	pub error: Option<String>,
	pub retention_days: u32,
	pub max_sessions: u32,
	pub total: u64,
	pub entries: Vec<HistoryEntry>,
}

/// Release notifications (see the web interface's Updates page).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
	pub current_version: String,
	/// Check automatically once a day.
	pub automatic: bool,
	/// `stable` or `prerelease`.
	pub channel: String,
	pub checking: bool,
	pub last_checked_ms: Option<u64>,
	pub last_error: Option<String>,
	/// The newest release on the channel, when a check succeeded.
	pub latest: Option<ReleaseInfo>,
	/// `latest` is newer than the running server.
	pub update_available: bool,
	/// The operator dismissed the notice for `latest`.
	pub dismissed: bool,
	pub install: InstallGuidance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
	pub version: String,
	pub prerelease: bool,
	pub published_at: Option<String>,
	/// The release page on the project's repository.
	pub url: String,
}

/// NVIDIA's TrueHDR runtime, which the server downloads from NVIDIA when the
/// administrator asks for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrueHdrStatus {
	pub state: TrueHdrState,
	/// Why it is unavailable or failed; for an installed one, why this PC does not use it.
	pub reason: Option<String>,
	/// The release that is, or would be, installed.
	pub version: String,
	pub download_bytes: u64,
	pub installed_bytes: u64,
	/// Of the download that runs.
	pub received_bytes: u64,
	/// A stream loaded it, so it cannot be removed before the server restarts.
	pub in_use: bool,
	/// The administrator configured a library of their own (`MOONSHINE_TRUEHDR_LIBRARY`),
	/// which is used instead.
	pub custom_library: bool,
	/// The server that the download comes from.
	pub source: String,
	/// NVIDIA's terms, to accept before the download.
	pub terms: Vec<LicenseTerms>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrueHdrState {
	/// This PC cannot use it.
	Unavailable,
	NotInstalled,
	Downloading,
	/// The download is complete; its files are checked and unpacked.
	Unpacking,
	Installed,
	Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseTerms {
	pub title: String,
	pub url: String,
}

/// How this installation is updated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallGuidance {
	/// `arch`, `debian`, `rpm`, `ostree`, `nix`, `portable` or `unknown`.
	pub kind: String,
	pub label: String,
	/// Commands or steps, in order.
	pub steps: Vec<String>,
}

/// Managed desktop state. This is independent of the streaming daemon's media
/// workers so an orphaned display remains visible and recoverable.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DesktopStatus {
	pub supported: bool,
	pub desktop: String,
	pub phase: String,
	pub reason: Option<String>,
	pub mode: Option<DesktopOutputMode>,
	pub grace_deadline_ms: Option<u64>,
	pub audio_remote_only: bool,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct DesktopOutputMode {
	pub width: u32,
	pub height: u32,
	pub refresh_millihertz: u32,
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The profiles of the settings that `json` describes: the last one, and those it is assigned to.
	fn profiles(json: serde_json::Value) -> (Option<String>, Vec<String>) {
		let settings: ClientSettings = serde_json::from_value(json).unwrap();
		let again = serde_json::from_value(serde_json::to_value(&settings).unwrap()).unwrap();
		assert_eq!(settings, again, "one form");
		(settings.profile, settings.profile_choices)
	}

	#[test]
	fn the_profiles_of_a_client_are_read_in_one_form() {
		use serde_json::json;
		for (stored, last, choices) in [
			(json!({}), None, &[][..]),
			(json!({ "profile": "alex" }), Some("alex"), &["alex"]),
			(json!({ "profile": "@host" }), None, &[]),
			(json!({ "profile_choices": ["@host"] }), None, &["@host"]),
			(
				json!({ "profile_choices": ["alex", "sam"] }),
				Some("alex"),
				&["alex", "sam"],
			),
			(
				json!({ "profile_choices": ["alex", "@host", "alex"] }),
				None,
				&["alex", "@host"],
			),
			(
				json!({ "profile": "sam", "profile_choices": ["alex", "sam"] }),
				Some("sam"),
				&["alex", "sam"],
			),
			(
				json!({ "profile": "robin", "profile_choices": ["alex", "@host"] }),
				Some("robin"),
				&["robin", "alex", "@host"],
			),
			// The names of the nightlies of 0.27 give nothing, whatever stands beside them.
			(json!({ "steam_profile": "alex" }), None, &["@none"]),
			(json!({ "profile": "alex", "profile_only": false }), None, &["@none"]),
			(
				json!({ "profile": "alex", "profile_choices": ["alex", "@host"], "profile_only": true }),
				None,
				&["@none"],
			),
			(json!({ "profile_only": "yes", "steam_profile": 5 }), None, &["@none"]),
			(json!({ "profile_choices": ["@none", "alex"] }), Some("alex"), &["alex"]),
		] {
			let expected = (
				last.map(str::to_owned),
				choices.iter().map(|id| id.to_string()).collect(),
			);
			assert_eq!(profiles(stored.clone()), expected, "{stored}");
		}
	}

	#[test]
	fn a_client_without_an_assignment_has_the_main_profile() {
		let mut settings = ClientSettings::default();
		assert!(settings.has_main_profile() && settings.desktop_mode);
		settings.assign("alex", true);
		assert!(!settings.has_main_profile(), "its first profile takes its place");
		settings.assign("sam", true);
		assert_eq!(settings.profile.as_deref(), Some("alex"));
		settings.assign("alex", false);
		assert_eq!(settings.profile.as_deref(), Some("sam"));
		settings.assign(HOST_PROFILE, true);
		assert!(settings.has_main_profile());
		assert_eq!(settings.profile.as_deref(), Some("sam"), "it goes on with the last one");
		settings.assign("sam", false);
		assert_eq!(settings.profile_choices, [HOST_PROFILE]);
		settings.assign(HOST_PROFILE, false);
		assert_eq!(settings, ClientSettings::default());

		let mut nothing: ClientSettings = serde_json::from_str(r#"{ "profile_choices": ["@none"] }"#).unwrap();
		assert!(!nothing.has_main_profile());
		nothing.assign("alex", true);
		assert_eq!(nothing.profile_choices, ["alex"]);
	}

	#[test]
	fn session_fixture_preserves_launch_identity_and_round_trips() {
		let fixture: serde_json::Value =
			serde_json::from_str(include_str!("../../web/src/api/session.fixture.json")).unwrap();
		let snapshot: SessionSnapshot = serde_json::from_value(fixture.clone()).unwrap();
		let session = snapshot.session.as_ref().unwrap();
		assert_eq!(
			session.application,
			ApplicationSummary {
				id: 42,
				title: "Steam".into()
			}
		);
		assert_eq!(session.foreground_application.as_ref().unwrap().title, "Grim Dawn");
		assert_eq!(serde_json::to_value(snapshot).unwrap(), fixture);
	}

	/// History records written before FEC, transport and timelines were
	/// reported (before 0.21.0) still parse, and a page entry never
	/// serializes an absent timeline.
	#[test]
	fn records_without_fec_transport_or_timeline_still_parse() {
		let entry: HistoryEntry = serde_json::from_value(serde_json::json!({
			"id": 1, "epoch": 1, "application": "Steam", "started_at_ms": 0,
			"disconnects": 0, "reconnects": 0, "events": [],
			"video": {
				"codec": "pyrowave", "codec_label": "PyroWave", "chroma": "4:4:4", "bit_depth": 8,
				"hdr": false, "width": 1920, "height": 1080, "fps": 120, "bitrate_bps": 1
			},
			"performance": {
				"windows": 1, "streaming_ms": 1000, "frames": 60, "fps_avg": 60.0, "fps_min": 60.0,
				"encoded_bitrate_avg_bps": 1.0, "wire_bitrate_avg_bps": 1.0, "stale_frames_dropped": 0,
				"failed_packets": 0, "discarded_packets": 0, "stages": [], "findings": []
			}
		}))
		.unwrap();
		assert_eq!(entry.timeline, None);
		assert_eq!(entry.video.as_ref().unwrap().transport, None);
		assert_eq!(entry.performance.as_ref().unwrap().fec, None);
		let json = serde_json::to_value(&entry).unwrap();
		assert!(json.get("timeline").is_none());
		let round: HistoryEntry = serde_json::from_value(json).unwrap();
		assert_eq!(round, entry);
	}

	#[test]
	fn phases_use_stable_snake_case_names() {
		for (phase, name) in [
			(SessionPhase::Idle, "idle"),
			(SessionPhase::Starting, "starting"),
			(SessionPhase::Streaming, "streaming"),
			(SessionPhase::ClientDisconnected, "client_disconnected"),
			(SessionPhase::Reconnecting, "reconnecting"),
			(SessionPhase::Stopping, "stopping"),
			(SessionPhase::Error, "error"),
		] {
			assert_eq!(serde_json::to_value(phase).unwrap(), name);
		}
		assert!(!SessionPhase::Idle.can_end());
		assert!(!SessionPhase::Stopping.can_end());
		assert!(SessionPhase::ClientDisconnected.can_end());
	}

	#[test]
	fn field_kinds_are_tagged() {
		let kind = FieldKind::Integer {
			min: 0.0,
			max: 10.0,
			unit: Some("s".into()),
			optional: false,
		};
		let value = serde_json::to_value(&kind).unwrap();
		assert_eq!(value["type"], "integer");
		assert_eq!(serde_json::from_value::<FieldKind>(value).unwrap(), kind);
	}
}
