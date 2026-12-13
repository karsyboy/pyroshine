//! Public application environment captured once, at the original launch.
//!
//! This is launch metadata, not the negotiated stream format. A resume must
//! not rebuild it: the application and its host commands share the snapshot.

use std::collections::HashMap;

use super::SessionContext;
use super::stream::audio::AudioChannels;

pub(super) fn snapshot(context: &SessionContext, hdr_supported: bool) -> HashMap<String, String> {
	// hdrMode is the original client request (including an absent SDR flag).
	// Do not substitute capture capability or the subsequently negotiated HDR
	// state. DXVK_HDR continues to be managed separately by the launcher.
	let hdr = context.hdr_mode.unwrap_or(context.hdr);
	if hdr && !hdr_supported {
		tracing::warn!("The launching client requested HDR, but the capture backend does not support HDR");
	}

	let audio_configuration = match context.audio_channels {
		AudioChannels::Stereo => "2.0",
		AudioChannels::Surround51 => "5.1",
		AudioChannels::Surround71 => "7.1",
	};
	let mut env = HashMap::new();
	// Generate both spellings from the same value. The existing per-application
	// env table is still applied last, and can override individual names.
	for (suffix, value) in [
		("APP_ID", context.application_id.to_string()),
		("APP_NAME", context.application.title.clone()),
		("CLIENT_WIDTH", context.resolution.0.to_string()),
		("CLIENT_HEIGHT", context.resolution.1.to_string()),
		("CLIENT_FPS", context.refresh_rate.to_string()),
		("CLIENT_HDR", hdr.to_string()),
		("CLIENT_AUDIO_CONFIGURATION", audio_configuration.to_string()),
	] {
		env.insert(format!("MOONSHINE_{suffix}"), value.clone());
		env.insert(format!("SUNSHINE_{suffix}"), value);
	}
	env.insert("MOONSHINE_CLIENT_FRAMERATE".into(), context.refresh_rate.to_string());
	env.insert(
		"MOONSHINE_CLIENT_AUDIO_CHANNELS".into(),
		(context.audio_channels as u8).to_string(),
	);
	env.insert(
		"MOONSHINE_CLIENT_AUDIO_CHANNEL_MASK".into(),
		context.audio_channel_mask.to_string(),
	);
	env.insert("MOONSHINE_CLIENT_VRR".into(), context.vrr_requested.to_string());
	// Unlike an epoch or an application ID, this identifies one launch even
	// across service restarts. It is not a credential and is not used for auth.
	env.insert("MOONSHINE_SESSION_ID".into(), uuid::Uuid::new_v4().to_string());
	env
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::application::ApplicationConfig;
	use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData, SessionKeys};

	fn context() -> SessionContext {
		SessionContext {
			application: ApplicationConfig {
				title: "Example game".into(),
				..ApplicationConfig::default()
			},
			application_id: 123,
			resolution: (2796, 1290),
			refresh_rate: 120,
			keys: SessionKeys::Keys(SessionKeyData::new(
				RemoteInputKey::from_bytes([1; 16]),
				RemoteInputKeyId::new(1),
			)),
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			hdr: false,
			hdr_mode: None,
			client_ip: std::net::Ipv4Addr::LOCALHOST.into(),
			client_identity: Some("not-an-environment-value".into()),
			vrr_requested: true,
			browser: None,
		}
	}

	#[test]
	fn request_and_capability_are_independent() {
		for requested in [false, true] {
			for supported in [false, true] {
				let mut context = context();
				context.hdr = requested;
				context.hdr_mode = Some(requested);
				let env = snapshot(&context, supported);
				assert_eq!(env["MOONSHINE_CLIENT_HDR"], requested.to_string());
				assert_eq!(env["SUNSHINE_CLIENT_HDR"], requested.to_string());
				assert!(!env.contains_key("DXVK_HDR"));
				assert!(!env.contains_key("MOONSHINE_HDR"));
			}
		}
		let env = snapshot(&context(), true);
		assert_eq!(env["MOONSHINE_CLIENT_HDR"], "false");
		let mut context = context();
		context.hdr = true;
		assert_eq!(snapshot(&context, false)["MOONSHINE_CLIENT_HDR"], "true");
		context.hdr_mode = Some(false);
		assert_eq!(snapshot(&context, true)["MOONSHINE_CLIENT_HDR"], "false");
	}

	#[test]
	fn names_and_aliases_describe_the_launch() {
		let env = snapshot(&context(), true);
		for (suffix, value) in [
			("APP_ID", "123"),
			("APP_NAME", "Example game"),
			("CLIENT_WIDTH", "2796"),
			("CLIENT_HEIGHT", "1290"),
			("CLIENT_FPS", "120"),
			("CLIENT_HDR", "false"),
			("CLIENT_AUDIO_CONFIGURATION", "2.0"),
		] {
			assert_eq!(env[&format!("MOONSHINE_{suffix}")], value);
			assert_eq!(env[&format!("SUNSHINE_{suffix}")], value);
		}
		assert_eq!(env["MOONSHINE_CLIENT_FRAMERATE"], "120");
		assert_eq!(env["MOONSHINE_CLIENT_VRR"], "true");
		// Only explicitly supported launch metadata is exported by this builder.
		assert_eq!(env.len(), 19);
		assert!(!env.values().any(|value| value == "not-an-environment-value"));
	}

	#[test]
	fn audio_layout_and_mask_match_the_launch() {
		for (channels, count, mask, configuration) in [
			(AudioChannels::Stereo, "2", 0x3, "2.0"),
			(AudioChannels::Surround51, "6", 0x3f, "5.1"),
			(AudioChannels::Surround71, "8", 0x63f, "7.1"),
		] {
			let mut context = context();
			context.audio_channels = channels;
			context.audio_channel_mask = mask;
			let env = snapshot(&context, false);
			assert_eq!(env["MOONSHINE_CLIENT_AUDIO_CHANNELS"], count);
			assert_eq!(env["MOONSHINE_CLIENT_AUDIO_CHANNEL_MASK"], mask.to_string());
			assert_eq!(env["MOONSHINE_CLIENT_AUDIO_CONFIGURATION"], configuration);
			assert_eq!(env["SUNSHINE_CLIENT_AUDIO_CONFIGURATION"], configuration);
		}
	}

	#[test]
	fn distinct_launches_have_distinct_session_ids() {
		let context = context();
		let first = snapshot(&context, true);
		let second = snapshot(&context, true);
		let first = uuid::Uuid::parse_str(&first["MOONSHINE_SESSION_ID"]).unwrap();
		let second = uuid::Uuid::parse_str(&second["MOONSHINE_SESSION_ID"]).unwrap();
		assert_eq!(first.get_version_num(), 4);
		assert_eq!(second.get_version_num(), 4);
		assert_ne!(first, second);
	}
}
