//! Query parameters of launch and resume requests.

use crate::session::client_observation::{FamilyHint, Field, HttpObservation, HttpPhase, LuminanceOffer};
use crate::session::display_luminance::DisplayLuminance as RubylightDisplayLuminance;
use crate::session::negotiation::{self, DisplayMode};
use crate::session::stream::audio::ListeningChoice;
use crate::session::stream::audio::{AudioChannels, SurroundParams};
use crate::session::stream::control::input::gamepad::{self, GamepadInfo};
use crate::session::stream::video::transport::fec::FecChoice;
use crate::session::{ClientOptions, LaunchMetadata, ResumeRequest, SessionKeyData, SessionScope};
use moonshine_management::dto::{DisplayLuminance, DisplayLuminanceValues};
use std::collections::HashMap;

use super::responses::Rejection;

/// Extract only the allowlisted signals before the existing parsers consume
/// their parameters. An unusable display report falls back at authorization.
pub(super) fn observe_http(
	params: &HashMap<String, String>,
	phase: HttpPhase,
	agent: FamilyHint,
	paired: bool,
) -> HttpObservation {
	let get = |key| params.get(key).map(String::as_str);
	let sdr_white = match Field::<u32>::parse(get("sdrBrightness")) {
		Field::Absent => Field::Absent,
		Field::Value(50..=1000) => Field::Value(()),
		_ => Field::Invalid,
	};
	HttpObservation {
		phase,
		paired,
		profile: None,
		server_info_agent: None,
		agent,
		client_name: get("clientname").map_or(FamilyHint::Unknown, FamilyHint::client_name),
		hdr_mode: Field::parse(get("hdrMode")),
		vrr: Field::parse(get("clientVrrRequested")),
		luminance_triplet: luminance(params),
		display_report: display_report(params),
		sdr_white,
	}
}

/// The Rubylight display report, read without taking it from the launch or resume parser.
fn display_report(params: &HashMap<String, String>) -> Option<RubylightDisplayLuminance> {
	let mut report = ["rlHdrPeakNits", "rlHdrMaxFallNits", "rlHdrMinMillinits"]
		.into_iter()
		.filter_map(|name| Some((name.to_owned(), params.get(name)?.clone())))
		.collect();
	RubylightDisplayLuminance::from_params(&mut report)
}

fn luminance(params: &HashMap<String, String>) -> LuminanceOffer {
	const FIELDS: [&str; 3] = ["minBrightness", "maxBrightness", "maxAverageBrightness"];
	if FIELDS.iter().all(|field| !params.contains_key(*field)) {
		return LuminanceOffer::Absent;
	}
	let mut values = [0.0; 3];
	for (value, field) in values.iter_mut().zip(FIELDS) {
		let Some(parsed) = params.get(field).and_then(|value| value.parse::<f64>().ok()) else {
			return LuminanceOffer::Invalid(field);
		};
		*value = parsed;
	}
	let [min_nits, max_nits, max_average_nits] = values;
	match DisplayLuminance::try_from(DisplayLuminanceValues {
		min_nits,
		max_nits,
		max_average_nits,
	}) {
		Ok(limits) => LuminanceOffer::Value(limits),
		Err("min_nits") => LuminanceOffer::Invalid(FIELDS[0]),
		Err("max_nits") => LuminanceOffer::Invalid(FIELDS[1]),
		Err(_) => LuminanceOffer::Invalid(FIELDS[2]),
	}
}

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
	client: &str,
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
		observation: None,
		client_identity: Some(client.to_owned()),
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
		display_luminance: RubylightDisplayLuminance::from_params(params),
		settings: Default::default(),
		// Left for a launch's metadata, which describes it to the application.
		sound_on_pc: params.get("localAudioPlayMode").is_some_and(|value| value == "1"),
		vrr_requested,
		fec,
		launch_curtain: params.remove("rlLaunchCurtain").is_some_and(|value| value == "1"),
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn client_observation_keeps_only_product_hints_and_allowlisted_fields() {
		let cases = [
			("MoonlightEnhanced/1", "renamed", FamilyHint::MacEnhanced),
			("Moonlight-VPlus/2", "my workstation", FamilyHint::QtVPlus),
			(
				"com.moonlight-stream.Moonlight/3 CFNetwork/123",
				"",
				FamilyHint::MoonlightApple,
			),
			("Moonlight/4", "VoidLink", FamilyHint::VoidLink),
			("Nightjar", "", FamilyHint::Nightjar),
			("Moonlight/4", "Steam Deck", FamilyHint::Unknown),
			("Mozilla/5 (VoidLink/2)", "VoidLink bedroom", FamilyHint::Unknown),
			("NotVoidLink/1", "prefixVoidLink", FamilyHint::Unknown),
			("VoidLink/not/a/version", "", FamilyHint::Unknown),
			("", "", FamilyHint::Unknown),
			("MoonlightEnhanced/1", "VoidLink", FamilyHint::Conflicting),
		];
		for (agent, name, family) in cases {
			let mut params = HashMap::from([
				("hdrMode".into(), "0".into()),
				("rikey".into(), "private-test-value".into()),
				("uniqueid".into(), "private-unit-test-id".into()),
				("devicename".into(), "private-pairing-label".into()),
			]);
			if !name.is_empty() {
				params.insert("clientname".into(), name.into());
			}
			let http = observe_http(&params, HttpPhase::Launch, FamilyHint::product(agent), true);
			let summary = crate::session::client_observation::ClientObservation::new(http, None);
			assert_eq!(summary.family(), family, "{agent} {name}");
			assert!(summary.http.paired);
			assert_eq!(summary.http.hdr_mode, Field::Value(0));
			assert_eq!(summary.http.vrr, Field::Absent);
			assert!(!format!("{summary:?}").contains("private-"));
		}
	}

	#[test]
	fn client_observation_preserves_valid_display_limits_and_identifies_bad_fields() {
		let mut params = HashMap::from([
			("minBrightness".into(), "0.001234".into()),
			("maxBrightness".into(), "999.125".into()),
			("maxAverageBrightness".into(), "400".into()),
			("sdrBrightness".into(), "203".into()),
		]);
		let observe =
			|params: &HashMap<String, String>| observe_http(params, HttpPhase::Resume, FamilyHint::Unknown, true);
		let http = observe(&params);
		let LuminanceOffer::Value(limits) = http.luminance_triplet else {
			panic!("expected valid display luminance");
		};
		let values = DisplayLuminanceValues::from(limits);
		assert_eq!(values.min_nits, 0.001234);
		assert_eq!(values.max_nits, 999.125);
		assert_eq!(values.max_average_nits, 400.0);
		assert_eq!(http.sdr_white, Field::Value(()));
		for value in ["NaN", "inf", "-inf", "0", "10001"] {
			params.insert("maxBrightness".into(), value.into());
			assert_eq!(
				observe(&params).luminance_triplet,
				LuminanceOffer::Invalid("maxBrightness")
			);
		}
		params.remove("maxBrightness");
		params.insert("sdrBrightness".into(), "1001".into());
		let http = observe(&params);
		assert_eq!(http.luminance_triplet, LuminanceOffer::Invalid("maxBrightness"));
		assert_eq!(http.sdr_white, Field::Invalid);
	}

	/// The compositor tells applications the reported display unless limits are manual, so the
	/// active profile must show that range. The output keeps its own range for a client that
	/// stops reporting an HDR display.
	#[test]
	fn active_profile_shows_the_reported_display_unless_limits_are_manual() {
		use crate::session::client_observation::ClientObservation;
		use moonshine_management::dto::{ClientProfile, LuminanceSource, ResolvedLuminance};

		let limits = |min_nits, max_nits, max_average_nits| {
			DisplayLuminance::try_from(DisplayLuminanceValues {
				min_nits,
				max_nits,
				max_average_nits,
			})
			.unwrap()
		};
		let mut params = HashMap::from([
			("rlHdrPeakNits".into(), "800".into()),
			("rlHdrMaxFallNits".into(), "400".into()),
			("rlHdrMinMillinits".into(), "50".into()),
		]);
		let authorize = |params: &HashMap<String, String>, profile| {
			let mut http = observe_http(params, HttpPhase::Launch, FamilyHint::Unknown, true);
			http.profile = Some(profile);
			let observation = ClientObservation::new(http, Some("fingerprint"));
			let shown = observation.profile.as_ref().unwrap().effective.luminance.unwrap();
			(shown, observation.luminance())
		};
		let reported = ResolvedLuminance {
			source: LuminanceSource::Client,
			limits: limits(0.05, 800.0, 400.0),
		};

		let (shown, output) = authorize(&params, ClientProfile::default());
		assert_eq!(shown, reported);
		assert_eq!(output.source, LuminanceSource::Host);
		assert_eq!(params.len(), 3, "the launch parser still finds the report");

		// The report also wins over Moonlight's values, which stay the output's range.
		for (name, value) in [
			("minBrightness", "0.1"),
			("maxBrightness", "700"),
			("maxAverageBrightness", "300"),
		] {
			params.insert(name.into(), value.into());
		}
		let (shown, output) = authorize(&params, ClientProfile::default());
		assert_eq!(shown, reported);
		assert_eq!(output.limits, limits(0.1, 700.0, 300.0));

		let manual = ClientProfile {
			luminance: Some(limits(0.05, 600.0, 350.0)),
			..Default::default()
		};
		let (shown, output) = authorize(&params, manual);
		assert_eq!(shown.source, LuminanceSource::Manual);
		assert_eq!(shown, output);

		// A report that is no plausible display changes nothing.
		params.insert("rlHdrPeakNits".into(), "bright".into());
		let (shown, output) = authorize(&params, ClientProfile::default());
		assert_eq!(shown, output);
		assert_eq!(shown.source, LuminanceSource::Client);
	}

	#[test]
	fn repeated_http_hdr_parameters_do_not_select_an_arbitrary_value() {
		let params = super::super::parse_query(
			"hdrMode=0&hdrMode=1&maxBrightness=900&minBrightness=0&maxAverageBrightness=400&maxBrightness=900",
			true,
		);
		let http = observe_http(&params, HttpPhase::Resume, FamilyHint::Unknown, true);
		assert_eq!(http.hdr_mode, Field::Invalid);
		assert_eq!(http.luminance_triplet, LuminanceOffer::Invalid("maxBrightness"));
		assert!(resume_parameters(&mut params.clone(), "client", SessionScope::Any).is_err());
	}
}
