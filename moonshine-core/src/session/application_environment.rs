//! Public application environment captured once, at the original launch.
//!
//! This is launch metadata, not the negotiated stream format. A resume must
//! not rebuild it: the application and its host commands share the snapshot.

use std::collections::HashMap;

use super::SessionContext;
use super::stream::audio::AudioChannels;

pub(super) fn snapshot(context: &SessionContext, hdr_supported: bool) -> HashMap<String, String> {
	// Moonlight's hdrMode and the browser's pre-negotiation preference are
	// requests, not capture capability or the subsequently negotiated HDR
	// state. DXVK_HDR continues to be managed separately by the launcher.
	let metadata = &context.launch_metadata;
	let hdr = metadata.requested_hdr.or(context.hdr_mode).unwrap_or(context.hdr);
	if hdr && !hdr_supported {
		tracing::warn!("The launching client requested HDR, but the capture backend does not support HDR");
	} else if hdr && metadata.requested_hdr == Some(true) && !context.hdr {
		tracing::warn!("The browser requested HDR, but the initial stream format is SDR");
	}

	let audio_configuration = match context.audio_channels {
		AudioChannels::Stereo => "2.0",
		AudioChannels::Surround51 => "5.1",
		AudioChannels::Surround71 => "7.1",
		AudioChannels::Surround714 => "7.1.4",
	};
	let mut env = HashMap::new();
	// Generate both spellings from the same value. The existing per-application
	// env table is still applied last, and can override individual names.
	for (suffix, value) in [
		("APP_ID", context.application_id.to_string()),
		("APP_NAME", context.application.title.clone()),
		("CLIENT_NAME", metadata.client_name.clone()),
		("CLIENT_WIDTH", context.resolution.0.to_string()),
		("CLIENT_HEIGHT", context.resolution.1.to_string()),
		("CLIENT_FPS", context.refresh_rate.to_string()),
		("CLIENT_HDR", hdr.to_string()),
		("CLIENT_GCMAP", metadata.gcmap.to_string()),
		("CLIENT_HOST_AUDIO", metadata.host_audio.to_string()),
		("CLIENT_ENABLE_SOPS", metadata.enable_sops.to_string()),
		("CLIENT_AUDIO_CONFIGURATION", audio_configuration.to_string()),
		("CLIENT_AUDIO_SURROUND_PARAMS", metadata.surround_params.clone()),
	] {
		env.insert(format!("MOONSHINE_{suffix}"), value.clone());
		env.insert(format!("SUNSHINE_{suffix}"), value);
	}
	env.insert("MOONSHINE_APP_KEY".into(), metadata.application_key.clone());
	env.insert("MOONSHINE_APP_SOURCE".into(), metadata.application_source.clone());
	env.insert("MOONSHINE_APP_NATIVE_ID".into(), metadata.application_native_id.clone());
	env.insert("MOONSHINE_CLIENT_FRAMERATE".into(), context.refresh_rate.to_string());
	env.insert(
		"MOONSHINE_CLIENT_AUDIO_CHANNELS".into(),
		(context.audio_channels as u8).to_string(),
	);
	env.insert(
		"MOONSHINE_CLIENT_AUDIO_CHANNEL_MASK".into(),
		context.audio_channel_mask.to_string(),
	);
	env.insert("MOONSHINE_CLIENT_VRR".into(), context.options.vrr_requested.to_string());
	env.extend(context.options.display_scale.into_iter().flat_map(scale));
	// Unlike an epoch or an application ID, this identifies one launch even
	// across service restarts. It is not a credential and is not used for auth.
	env.insert("MOONSHINE_SESSION_ID".into(), uuid::Uuid::new_v4().to_string());
	env
}

/// The variables that make an application draw its text and controls at `percent` of their size, for
/// the toolkits that take one: Qt, GTK 3, Enlightenment and the Steam client's windows. A game draws
/// its own interface and does not look at them.
fn scale(percent: u32) -> [(String, String); 5] {
	let factor = f64::from(percent) / 100.0;
	[
		("QT_SCALE_FACTOR", factor.to_string()),
		// `GDK_SCALE` takes whole numbers only, and works on X11 only.
		("GDK_DPI_SCALE", factor.to_string()),
		("ELM_SCALE", factor.to_string()),
		("STEAM_FORCE_DESKTOPUI_SCALING", factor.to_string()),
		("XCURSOR_SIZE", (24 * percent / 100).to_string()),
	]
	.map(|(name, value)| (name.to_string(), value))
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
			launch_metadata: Default::default(),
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
			options: crate::session::ClientOptions::with_vrr(true),
			browser: None,
		}
	}

	#[test]
	fn text_is_scaled_only_for_a_client_that_asks() {
		let mut context = context();
		assert!(!snapshot(&context, false).contains_key("QT_SCALE_FACTOR"));
		context.options.display_scale = Some(150);
		let env = snapshot(&context, false);
		assert_eq!((&*env["QT_SCALE_FACTOR"], &*env["XCURSOR_SIZE"]), ("1.5", "36"));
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
			("CLIENT_NAME", ""),
			("CLIENT_WIDTH", "2796"),
			("CLIENT_HEIGHT", "1290"),
			("CLIENT_FPS", "120"),
			("CLIENT_HDR", "false"),
			("CLIENT_GCMAP", "0"),
			("CLIENT_HOST_AUDIO", "false"),
			("CLIENT_ENABLE_SOPS", "false"),
			("CLIENT_AUDIO_CONFIGURATION", "2.0"),
			("CLIENT_AUDIO_SURROUND_PARAMS", ""),
		] {
			assert_eq!(env[&format!("MOONSHINE_{suffix}")], value);
			assert_eq!(env[&format!("SUNSHINE_{suffix}")], value);
		}
		assert_eq!(env["MOONSHINE_CLIENT_FRAMERATE"], "120");
		assert_eq!(env["MOONSHINE_CLIENT_VRR"], "true");
		for name in ["MOONSHINE_APP_KEY", "MOONSHINE_APP_SOURCE", "MOONSHINE_APP_NATIVE_ID"] {
			assert_eq!(env[name], "");
		}
		// Only explicitly supported launch metadata is exported by this builder.
		assert_eq!(env.len(), 32);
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
	fn browser_hdr_preference_survives_sdr_fallback() {
		let mut context = context();
		context.browser = Some(crate::session::browser::BrowserEndpoint::new().0);
		context.hdr = false;
		context.hdr_mode = Some(false);
		context.launch_metadata.requested_hdr = Some(true);
		for supported in [false, true] {
			let env = snapshot(&context, supported);
			assert_eq!(env["MOONSHINE_CLIENT_HDR"], "true");
			assert_eq!(env["SUNSHINE_CLIENT_HDR"], "true");
		}
	}

	#[test]
	fn discovered_identity_and_client_metadata_are_exported_without_secrets() {
		use crate::app_scanner::{CatalogEntry, EntryState, Origin, ScannerKind};

		let mut context = context();
		let mut entry = CatalogEntry {
			key: "lutris:game#123".into(),
			id: context.application_id,
			origin: Origin::Discovered {
				scanner: 0,
				kind: ScannerKind::Lutris,
				native_id: "game#123".into(),
				unit: "not-an-environment-value".into(),
			},
			application: context.application.clone(),
			artwork: Vec::new(),
			artwork_origin: None,
			state: EntryState::Available,
		};
		context.launch_metadata.set_application(&entry);
		context.launch_metadata.client_name = "Living room".into();
		context.launch_metadata.gcmap = 3;
		context.launch_metadata.host_audio = true;
		context.launch_metadata.enable_sops = true;
		context.launch_metadata.surround_params = "opaque=parameter".into();
		// The copied catalog identity is independent of later entry changes.
		entry.application.title = "Renamed game".into();
		entry.key = "lutris:another".into();
		let env = snapshot(&context, true);
		assert_eq!(env["MOONSHINE_APP_KEY"], "lutris:game#123");
		assert_eq!(env["MOONSHINE_APP_SOURCE"], "lutris");
		assert_eq!(env["MOONSHINE_APP_NATIVE_ID"], "game#123");
		for (suffix, value) in [
			("CLIENT_NAME", "Living room"),
			("CLIENT_GCMAP", "3"),
			("CLIENT_HOST_AUDIO", "true"),
			("CLIENT_ENABLE_SOPS", "true"),
			("CLIENT_AUDIO_SURROUND_PARAMS", "opaque=parameter"),
		] {
			assert_eq!(env[&format!("MOONSHINE_{suffix}")], value);
			assert_eq!(env[&format!("SUNSHINE_{suffix}")], value);
		}
		assert!(!env.values().any(|value| value == "not-an-environment-value"));
		entry.key = "manual:0".into();
		entry.origin = Origin::Manual { index: 0 };
		context.launch_metadata.set_application(&entry);
		let env = snapshot(&context, true);
		assert_eq!(env["MOONSHINE_APP_KEY"], "manual:0");
		assert_eq!(env["MOONSHINE_APP_SOURCE"], "manual");
		assert_eq!(env["MOONSHINE_APP_NATIVE_ID"], "");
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
