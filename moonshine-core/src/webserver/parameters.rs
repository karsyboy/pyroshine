//! Query parameters of launch and resume requests.

use crate::session::{LaunchMetadata, SessionKeyData};
use std::collections::HashMap;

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
		.unwrap_or_default();
	LaunchMetadata {
		gcmap,
		host_audio,
		enable_sops,
		surround_params,
		..Default::default()
	}
}

/// `clientVrrRequested` launch/resume parameter: the client presents video
/// on a variable-refresh display and paces playback from RTP timestamps
/// (Pyrolight, Nonary's Moonlight fork). Hosts that do not know it ignore it;
/// absent means not requested.
pub(super) fn client_vrr_requested(params: &mut HashMap<String, String>) -> Result<bool, std::num::ParseIntError> {
	params
		.remove("clientVrrRequested")
		.map_or(Ok(false), |value| value.parse::<u32>().map(|value| value != 0))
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
