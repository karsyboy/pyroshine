//! Query parameters of launch and resume requests.

use crate::session::display_luminance::DisplayLuminance;
use crate::session::negotiation::{self, DisplayMode};
use crate::session::stream::audio::ListeningChoice;
use crate::session::stream::audio::{AudioChannels, SurroundParams};
use crate::session::stream::control::input::gamepad::{self, GamepadInfo};
use crate::session::stream::video::transport::fec::FecChoice;
use crate::session::{ClientOptions, LaunchMetadata, ResumeRequest, SessionKeyData, SessionScope};
use std::collections::HashMap;

use super::responses::Rejection;

/// A validated `/launch` request.
pub(super) struct LaunchRequest {
	pub(super) application_id: i32,
	pub(super) display: DisplayMode,
	pub(super) encrypted_rtsp: bool,
	pub(super) keys: SessionKeyData,
	pub(super) metadata: LaunchMetadata,
	pub(super) audio_channels: AudioChannels,
	pub(super) audio_channel_mask: u32,
	pub(super) hdr_mode: Option<bool>,
	/// The host may not grant all of it (see `Webserver::grant_options`).
	pub(super) options: ClientOptions,
}

impl LaunchRequest {
	pub(super) fn application_id(params: &mut HashMap<String, String>) -> Result<i32, Rejection> {
		required(params, "appid")?
			.parse()
			.map_err(|e| Rejection::invalid(format!("Failed to parse application ID: {e}")))
	}

	pub(super) fn display(params: &mut HashMap<String, String>) -> Result<DisplayMode, Rejection> {
		DisplayMode::parse(&required(params, "mode")?)
			.map_err(|reason| Rejection::invalid(format!("Invalid mode in launch request: {reason}.")))
	}

	pub(super) fn parse(
		params: &mut HashMap<String, String>,
		application_id: i32,
		display: DisplayMode,
		encrypted_rtsp: bool,
	) -> Result<Self, Rejection> {
		let keys = request_keys(params, "launch")
			.map_err(Rejection::invalid)?
			.with_rtsp_encryption(encrypted_rtsp);
		// The options read what the metadata takes away.
		let options = client_options(params, "launch")?;
		let metadata = launch_client_metadata(params);
		// Default: stereo (0x30002).
		let (audio_channels, audio_channel_mask) = surround_audio(params)
			.map_err(|reason| Rejection::invalid(format!("Invalid launch request: {reason}.")))?
			.unwrap_or((AudioChannels::Stereo, 0x3));
		let hdr_mode = flag(params, "hdrMode")
			.map_err(|error| Rejection::invalid(format!("Invalid hdrMode in launch request: {error}.")))?;
		Ok(Self {
			application_id,
			display,
			encrypted_rtsp,
			keys,
			metadata,
			audio_channels,
			audio_channel_mask,
			hdr_mode,
			options,
		})
	}
}

fn required(params: &mut HashMap<String, String>, name: &str) -> Result<String, Rejection> {
	params
		.remove(name)
		.ok_or_else(|| Rejection::invalid(format!("Expected '{name}' in launch request, got {:?}.", params.keys())))
}

/// An optional numeric flag; any value but zero sets it.
fn flag(params: &mut HashMap<String, String>, name: &str) -> Result<Option<bool>, std::num::ParseIntError> {
	params
		.remove(name)
		.map(|value| value.parse::<u32>().map(|value| value != 0))
		.transpose()
}

fn surround_audio(params: &mut HashMap<String, String>) -> Result<Option<(AudioChannels, u32)>, String> {
	params
		.remove("surroundAudioInfo")
		.map(|value| negotiation::surround_audio_info(&value))
		.transpose()
}

/// The session-level values of a `/resume` request.
pub(super) fn resume_parameters(
	params: &mut HashMap<String, String>,
	client_identity: Option<String>,
	scope: SessionScope,
) -> Result<ResumeRequest, Rejection> {
	let display = params
		.remove("mode")
		.map(|mode| DisplayMode::parse(&mode))
		.transpose()
		.map_err(|reason| Rejection::invalid(format!("Invalid mode in resume request: {reason}.")))?;
	let hdr = flag(params, "hdrMode")
		.map_err(|error| Rejection::invalid(format!("Invalid hdrMode in resume request: {error}.")))?;
	let audio =
		surround_audio(params).map_err(|reason| Rejection::invalid(format!("Invalid resume request: {reason}.")))?;
	// Per connection: a client that does not ask (any standard Moonlight)
	// gets fixed pacing even when the previous client asked for VRR.
	let options = client_options(params, "resume")?;
	let surround_params = params
		.remove("surroundParams")
		.and_then(|value| surround_layout(&value));
	Ok(ResumeRequest {
		client_identity,
		scope,
		resolution: display.as_ref().map(|mode| (mode.width, mode.height)),
		refresh_rate: display.as_ref().map(|mode| mode.refresh_rate),
		hdr,
		audio_channels: audio.map(|(channels, _)| channels),
		audio_channel_mask: audio.map(|(_, mask)| mask),
		surround_params,
		options,
		browser: None,
	})
}

/// Longest `surroundParams` accepted: channel count, stream count, coupled
/// stream count and a mapping of at most 8 channels (11 digits), with margin.
const SURROUND_PARAMS_MAX_LEN: usize = 16;

/// Read the optional Sunshine launch metadata. Missing fields retain Sunshine's
/// defaults, including host audio disabled for clients which omit
/// localAudioPlayMode (Pyroshine has always allowed it).
///
/// These values only describe the launch to the application and its hooks, so
/// like Sunshine an unreadable value falls back to its default instead of
/// refusing the launch. `surroundParams` is kept only in its documented form
/// (ASCII digits): it reaches host commands that run outside the sandbox.
pub(super) fn launch_client_metadata(params: &mut HashMap<String, String>) -> LaunchMetadata {
	fn ignored(name: &str, value: &str) {
		tracing::warn!(
			name,
			length = value.len(),
			"Ignoring an unreadable launch parameter; using its default."
		);
	}
	fn flag(params: &mut HashMap<String, String>, name: &str) -> bool {
		let Some(value) = params.remove(name) else {
			return false;
		};
		value.parse::<u32>().map(|value| value != 0).unwrap_or_else(|_| {
			ignored(name, &value);
			false
		})
	}

	let gcmap = params.remove("gcmap").map_or(0, |value| {
		// A signed int on Sunshine, but also accept an unsigned spelling of
		// the same 32-bit mask (as clients may format it either way).
		value
			.parse::<i32>()
			.or_else(|_| value.parse::<u32>().map(|mask| mask as i32))
			.unwrap_or_else(|_| {
				ignored("gcmap", &value);
				0
			})
	});
	let host_audio = flag(params, "localAudioPlayMode");
	let enable_sops = flag(params, "sops");
	let surround_params = params
		.remove("surroundParams")
		.filter(|value| {
			let valid = value.len() <= SURROUND_PARAMS_MAX_LEN && value.bytes().all(|b| b.is_ascii_digit());
			if !valid {
				ignored("surroundParams", value);
			}
			valid
		})
		.inspect(|value| {
			surround_layout(value);
		})
		.unwrap_or_default();
	LaunchMetadata {
		gcmap,
		host_audio,
		enable_sops,
		surround_params,
		..Default::default()
	}
}

/// The Opus layout of a `surroundParams` value. Like Sunshine, a value that
/// is not one falls back to the standard layouts instead of refusing the
/// request.
fn surround_layout(value: &str) -> Option<SurroundParams> {
	SurroundParams::parse(value)
		.inspect_err(|error| {
			tracing::warn!(
				length = value.len(),
				%error,
				"Ignoring surroundParams; using the standard Opus layouts."
			);
		})
		.ok()
}

/// `clientVrrRequested` launch/resume parameter: the client presents video
/// on a variable-refresh display and paces playback from RTP timestamps
/// (Nightjar, Nonary's Moonlight fork). Hosts that do not know it ignore it;
/// absent means not requested.
pub(super) fn client_vrr_requested(params: &mut HashMap<String, String>) -> Result<bool, std::num::ParseIntError> {
	Ok(flag(params, "clientVrrRequested")?.unwrap_or(false))
}

/// `on` or `off`; anything else is as if the client had not asked.
fn on_or_off(params: &mut HashMap<String, String>, name: &str) -> Option<bool> {
	match params.remove(name)?.as_str() {
		"on" => Some(true),
		"off" => Some(false),
		value => {
			tracing::debug!(name, value, "Ignoring a launch parameter that is neither on nor off");
			None
		},
	}
}

/// What the client asks for besides the stream itself.
fn client_options(params: &mut HashMap<String, String>, request: &str) -> Result<ClientOptions, Rejection> {
	let vrr_requested = client_vrr_requested(params)
		.map_err(|error| Rejection::invalid(format!("Invalid clientVrrRequested in {request} request: {error}.")))?;
	let fec = match params.remove("rlFecPercentage") {
		Some(value) => FecChoice::parse(&value)
			.ok_or_else(|| Rejection::invalid(format!("Invalid rlFecPercentage in {request} request.")))?,
		None => FecChoice::Host,
	};
	Ok(ClientOptions {
		listening: ListeningChoice {
			night_mode: on_or_off(params, "audioNightMode"),
			headphone_surround: on_or_off(params, "audioHeadphoneSurround"),
		},
		remembered_listening: Default::default(),
		display_luminance: DisplayLuminance::from_params(params),
		screen_change: {
			let other = params.remove("rlOtherScreen").is_some();
			params.remove("rlScreenChange").is_some_and(|value| value == "1") && other
		},
		display_scale: params
			.remove("rlDisplayScale")
			.and_then(|value| value.trim().parse().ok())
			.filter(|percent| (100..=500).contains(percent)),
		settings: Default::default(),
		// Left for a launch's metadata, which describes it to the application.
		sound_on_pc: params.get("localAudioPlayMode").is_some_and(|value| value == "1"),
		vrr_requested,
		fec,
		launch_curtain: params.remove("rlLaunchCurtain").is_some_and(|value| value == "1"),
		no_hdr10_plus: params.remove("rlHdrDynamic").is_some_and(|value| value.trim() == "0"),
		acknowledges_frames: params.remove("rlLtrAck").is_some_and(|value| value.trim() == "1"),
		gamepad: params
			.remove("rlGamepad")
			.and_then(|name| gamepad::client_choice(&name)),
		controllers: params
			.remove("rlControllers")
			.map(|list| GamepadInfo::parse_list(&list))
			.unwrap_or_default(),
	})
}

/// Validate the `rikey`/`rikeyid` pair of a launch/resume request. The error
/// is a client-facing message that never contains key material.
pub(super) fn request_keys(params: &mut HashMap<String, String>, request: &str) -> Result<SessionKeyData, String> {
	let (Some(key), Some(key_id)) = (params.remove("rikey"), params.remove("rikeyid")) else {
		return Err(format!("Expected 'rikey' and 'rikeyid' in {request} request."));
	};
	SessionKeyData::from_params(&key, &key_id)
		.map_err(|error| format!("Invalid key parameters in {request} request: {error}."))
}
