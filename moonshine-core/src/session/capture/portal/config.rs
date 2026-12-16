//! What Desktop Mode captures and how it asks for consent.

use super::desktop::DesktopSession;
use super::input::InputTransport;
use crate::session::capture::CaptureCapabilities;
use crate::session::stream::video::{ConversionQueueMode, EncoderPreference, EncoderTable};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Desktop entry the portal associates Pyroshine with (`pyroshine.desktop`).
pub(super) const APP_ID: &str = "pyroshine";

/// Desktop Mode settings (`[desktop]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
	/// Offer Desktop Mode to clients as its own application entry.
	pub enabled: bool,
	/// Optional GPU matching the desktop compositor's main DMA-BUF device.
	pub gpu: Option<String>,
	/// Conventional encoders for Desktop Mode, independent of Game Mode.
	pub encoder: EncoderPreference,
	/// Title of that entry in Moonlight.
	pub title: String,
	/// Let the client control the desktop's keyboard and pointer (the desktop
	/// asks for consent). Off: view-only.
	pub input: bool,
	/// Stream the desktop's audio output.
	pub audio: bool,
	/// Time to retain takeover after the controlling client disconnects.
	pub disconnect_grace_secs: u64,
}

impl Default for DesktopConfig {
	fn default() -> Self {
		Self {
			enabled: false,
			gpu: None,
			encoder: EncoderPreference::Auto,
			title: "Desktop Mode".to_string(),
			input: true,
			audio: true,
			disconnect_grace_secs: 30,
		}
	}
}

/// What Desktop Mode needs from the session configuration.
#[derive(Clone, Debug)]
pub(crate) struct PortalCaptureConfig {
	pub desktop: DesktopConfig,
	pub client_identity: Option<String>,
	/// Production sessions probe encoders before takeover. Capture-only tools
	/// do not need an encoder.
	pub conversion_queue: Option<ConversionQueueMode>,
	/// Where the restore token is kept; `None` disables restoring.
	pub restore_token: Option<PathBuf>,
	/// Frame rate asked of the compositor: the launching client's.
	pub refresh_rate: u32,
	pub resolution: (u32, u32),
	pub diagnostics: bool,
	pub implicit_sync: bool,
	/// Production sessions defer the sole-output takeover until the first PLAY.
	pub defer_takeover: bool,
}

/// The captured output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CapturedOutput {
	pub width: u32,
	pub height: u32,
	/// Frame rate in millihertz: the declared rate, else the maximum rate the
	/// compositor agreed to (its output refresh, or the client's rate if lower).
	pub refresh_millihertz: Option<u32>,
	pub logical_position: Option<(i32, i32)>,
	pub logical_size: Option<(i32, i32)>,
}

/// How the desktop's consent was asked for. The portal alone decides whether
/// to show its dialog: a saved permission that no longer covers the request
/// (another source, input added) makes it ask again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Consent {
	/// A saved permission (restore token) of an earlier session was offered.
	Restored,
	/// No saved permission: the desktop asked, or granted it by its policy.
	Requested,
}

/// Codec support belongs to this desktop capture context and launch only.
#[derive(Clone, Debug)]
pub(crate) struct DesktopVideoCapabilities {
	pub supported_codecs: u32,
	pub gpu_name: String,
	pub encoder: EncoderPreference,
	pub encoder_table: EncoderTable,
}

/// Desktop Mode readiness, reported once.
#[derive(Clone, Debug)]
pub(crate) struct DesktopReady {
	pub capabilities: CaptureCapabilities,
	pub video: Option<DesktopVideoCapabilities>,
	pub desktop: DesktopSession,
	pub output: CapturedOutput,
	pub input: InputTransport,
	pub consent: Consent,
	pub lease: String,
}
