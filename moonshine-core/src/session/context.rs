//! What a launch or resume request asks of a session.

use super::application::ApplicationConfig;
use super::keys::SessionKeyData;
use crate::session::display_luminance::DisplayLuminance;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::{Listening, ListeningChoice};
use crate::session::stream::control::input::gamepad::{GamepadInfo, VirtualIdentity};
use crate::session::stream::video::transport::fec::FecChoice;
use moonshine_management::dto::ClientSettings;
use std::net::IpAddr;

use super::{SessionKeysReceiver, browser};

/// Session keys — validated keys from launch, then the manager-published watch.
#[derive(Clone, Debug)]
pub enum SessionKeys {
	Keys(SessionKeyData),
	Rx(SessionKeysReceiver),
}

impl SessionKeys {
	pub(crate) fn clone_rx(&self) -> Option<SessionKeysReceiver> {
		match self {
			Self::Rx(rx) => Some(rx.clone()),
			_ => None,
		}
	}
}

/// Additional metadata from the original application launch, used for the
/// application environment. Only `surround_params` also reaches stream
/// negotiation, as the launch's Opus layout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchMetadata {
	/// Catalog key, empty for an application launched without a catalog.
	pub application_key: String,
	/// Catalog source (`manual` or the scanner kind); empty for local tools.
	pub application_source: String,
	/// Launcher-native ID, empty for manual applications and local tools.
	pub application_native_id: String,
	/// Operator-assigned name of the authenticated client, if available.
	pub client_name: String,
	/// Requested gamepad mask, in Sunshine's signed 32-bit representation.
	pub gcmap: i32,
	/// Client requests only: these do not enable host audio or game optimization.
	pub host_audio: bool,
	pub enable_sops: bool,
	/// Original surround parameters (ASCII digits). When they parse as a
	/// [`SurroundParams`](crate::session::stream::audio::SurroundParams) layout
	/// they are also the launch's Opus layout.
	pub surround_params: String,
	/// Original browser HDR preference before capability-based negotiation.
	/// Other launch paths use `SessionContext::hdr_mode` (or `hdr`).
	pub requested_hdr: Option<bool>,
}

impl LaunchMetadata {
	/// Copy identity from the same immutable catalog entry as the application.
	pub(crate) fn set_application(&mut self, entry: &crate::app_scanner::CatalogEntry) {
		use crate::app_scanner::Origin;
		self.application_key.clone_from(&entry.key);
		match &entry.origin {
			Origin::Manual { .. } => {
				self.application_source = "manual".into();
				self.application_native_id.clear();
			},
			Origin::Discovered { kind, native_id, .. } => {
				self.application_source = kind.id().into();
				self.application_native_id.clone_from(native_id);
			},
		}
	}
}

/// What a client asks for in its launch or resume request, for as long as it
/// owns the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientOptions {
	/// It presents on a VRR display and paces itself (`clientVrrRequested`).
	pub vrr_requested: bool,
	/// It wants to hear how far the application's start is
	/// (`control::launch_curtain`).
	pub launch_curtain: bool,
	/// It confirms the frames marked for it, so that the encoder can fall back on
	/// one of them after a loss (`rlLtrAck`).
	pub acknowledges_frames: bool,
	/// A foldable that says which of its screens it plays on (`rlScreenChange`).
	pub(crate) screen_change: bool,
	/// The size of text and controls that suits its screen, in percent
	/// (`rlDisplayScale`, 100 to 500).
	pub(crate) display_scale: Option<u32>,
	/// It wants no HDR10+ (`rlHdrDynamic=0`), whatever the host's setting says.
	pub no_hdr10_plus: bool,
	/// How bright its HDR display is, when it knows.
	pub(crate) display_luminance: Option<DisplayLuminance>,
	/// How it wants to listen: as its launch says, or else as it last switched
	/// it for this application.
	pub listening: ListeningChoice,
	pub remembered_listening: ListeningChoice,
	/// What the operator set for it.
	pub settings: ClientSettings,
	/// It wants to hear the sound on the PC too (`localAudioPlayMode`).
	pub sound_on_pc: bool,
	/// Its error correction for the video (`rlFecPercentage`).
	pub fec: FecChoice,
	/// The virtual pad for all its controllers (`rlGamepad`), before the host's
	/// own choice.
	pub(crate) gamepad: Option<VirtualIdentity>,
	/// Its controllers at a launch (`rlControllers`), whose pads are made before
	/// the application starts.
	pub(crate) controllers: Vec<GamepadInfo>,
}

impl ClientOptions {
	/// For local tools.
	pub fn with_vrr(vrr_requested: bool) -> Self {
		Self {
			vrr_requested,
			..Default::default()
		}
	}

	/// How it listens: its own choice, or else the operator's for it, or else
	/// the host's.
	pub(crate) fn listening_or(&self, host: Listening) -> Listening {
		self.listening
			.or(self.remembered_listening)
			.or(crate::clients::settings::listening(&self.settings))
			.unwrap_or(host)
	}
}

/// Context for a session.
///
/// This is created at launch time and contains all the information about the session
/// that is needed to start the compositor, application, and streams.
#[derive(Clone, Debug)]
pub struct SessionContext {
	/// Application to launch.
	pub application: ApplicationConfig,

	/// ID of the application as reported to the client.
	pub application_id: i32,

	/// Application and client metadata captured at the original launch.
	pub launch_metadata: LaunchMetadata,

	/// Resolution of the video stream (width, height).
	pub resolution: (u32, u32),

	/// Refresh rate of the video stream (in Hz).
	pub refresh_rate: u32,

	/// Encryption keys for encoding traffic.
	pub keys: SessionKeys,

	/// Audio channel count (2, 6, 8 or 12).
	pub audio_channels: AudioChannels,

	/// Audio channel mask.
	pub audio_channel_mask: u32,

	/// If true, the compositor will be launched with HDR support.
	pub hdr: bool,

	/// The launch's `hdrMode`, when it sent one. Moonlight clients send
	/// `hdrMode=1` for HDR and nothing otherwise; an explicit `hdrMode=0` is how
	/// Sunshine-family clients (Nightjar) ask for 10-bit SDR alongside an
	/// ANNOUNCE `dynamicRangeMode=1`, which alone means 10-bit (see `rtsp`).
	pub hdr_mode: Option<bool>,

	/// Address of the paired client that authenticated the original launch.
	/// The current launch/resume client is owned by `StreamAuthorization`;
	/// this launch metadata does not change when the retained session resumes.
	pub client_ip: IpAddr,
	/// Verified TLS certificate fingerprint for per-client desktop preferences.
	/// Absent for local tools; never derived from a request's uniqueid or IP.
	pub client_identity: Option<String>,

	/// What the launching client asked for. Carried by its authorization
	/// generation, like a resume's.
	pub options: ClientOptions,

	/// The browser that launched the session from the web interface, instead of a network
	/// client (see `session::browser`). Carried by its authorization generation.
	pub browser: Option<std::sync::Arc<browser::BrowserEndpoint>>,
}

/// The sessions a request may act on. The session manager checks it under its
/// lock, together with the change it guards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum SessionScope {
	/// Whoever owns the session: the host operator, local tools, and clients
	/// permitted to act on other clients' sessions.
	#[default]
	Any,
	/// Only a session this certificate launched or last resumed.
	OwnedBy(String),
}

/// Session-level values carried by the authenticated HTTP `/resume` request.
/// RTSP ANNOUNCE remains authoritative for encoded stream properties; these
/// values are retained to drive and diagnose compositor/capture changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResumeRequest {
	pub client_identity: Option<String>,
	/// Whose session the client may resume.
	pub scope: SessionScope,
	pub resolution: Option<(u32, u32)>,
	pub refresh_rate: Option<u32>,
	pub hdr: Option<bool>,
	pub audio_channels: Option<AudioChannels>,
	pub audio_channel_mask: Option<u32>,
	/// `surroundParams`: this client's own Opus layout, if it sent a valid one.
	pub surround_params: Option<crate::session::stream::audio::SurroundParams>,
	/// What this client asked for; nothing carries over from the last one.
	pub options: ClientOptions,
	/// A browser resumes the session from the web interface.
	pub browser: Option<std::sync::Arc<browser::BrowserEndpoint>>,
}
