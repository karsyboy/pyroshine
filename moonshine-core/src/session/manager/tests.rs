use super::*;
use crate::session::manager::reconnect::ReconnectDecision;
use crate::session::manager::reconnect::reconnect_decision;
use crate::session::manager::state::PendingStreams;
use crate::session::stream::audio::{AudioChannels, AudioConfig};
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};

fn video(codec: VideoCodec) -> VideoStreamContext {
	VideoStreamContext {
		packed_chroma: false,
		pyrowave_dialect: None,
		hdr10_plus: false,
		dolby_vision: None,
		acknowledged_references: false,
		adaptive_bitrate: false,
		fec_choice: Default::default(),
		output_luminance: None,
		auto_hdr_permission: Default::default(),
		pyrowave_sdr_as_sdr: false,
		width: 1920,
		height: 1080,
		fps: 60,
		packet_size: 1392,
		bitrate: 20_000_000,
		minimum_fec_packets: 2,
		qos: true,
		format: NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, BitDepth::Eight, ColorRange::Limited),
		max_reference_frames: 1,
		encrypt_video: false,
		capture_timing: false,
		link_mbps: 0,
		client_link_mbps: 0,
		pacing_link_mbps: 0,
		measured_pace_mbps: 0,
	}
}

fn audio() -> AudioStreamContext {
	AudioStreamContext {
		packet_duration_ms: 5,
		qos: true,
		audio_config: AudioConfig::from_channels(AudioChannels::Stereo, 0x3, true),
		encrypt_audio: false,
		listening: Default::default(),
		sound_on_pc: false,
		..Default::default()
	}
}

fn assert_video_reconfigure(active: &VideoStreamContext, requested: &VideoStreamContext) {
	assert!(matches!(
		reconnect_decision(active, requested, &audio(), &audio()),
		ReconnectDecision::Reconfigure {
			audio_changed: false,
			..
		}
	));
}

#[tokio::test]
async fn stream_grants_are_bound_to_client_and_generation() {
	let shutdown = ShutdownManager::new();
	let manager = SessionManager::for_test(shutdown);
	let client: IpAddr = "192.168.1.20".parse().unwrap();
	assert!(manager.authorize_stream(client).await.is_none(), "no launch yet");

	let first = manager.authorize_client_for_test(client).await;
	let mapped: IpAddr = "::ffff:192.168.1.20".parse().unwrap();
	assert_eq!(manager.authorize_stream(mapped).await, Some(first.clone()));
	assert!(
		manager
			.authorize_stream("192.168.1.21".parse().unwrap())
			.await
			.is_none()
	);

	// A resume (new generation) invalidates grants handed out earlier, even
	// for the same client, and its PLAY cannot commit contexts it did not announce.
	let second = manager.authorize_client_for_test(client).await;
	assert!(second.generation() > first.generation());
	{
		let mut guard = manager.core.inner.lock().await;
		assert!(!guard.is_current(&first));
		assert!(guard.is_current(&second));
		guard.pending = Some(PendingStreams {
			video: video(VideoCodec::H264),
			audio: audio(),
			generation: first.generation(),
		});
	}
	assert!(manager.start_session(&first).await.is_err());
	assert!(manager.start_session(&second).await.is_err());
	assert_eq!(
		manager.core.inner.lock().await.pending.as_ref().map(|p| p.generation),
		Some(first.generation()),
		"rejected PLAY must not consume pending contexts"
	);
	assert!(
		manager
			.set_stream_context(&first, video(VideoCodec::H264), audio(), false)
			.await
			.is_err()
	);

	// Another client resuming takes the session over.
	let other: IpAddr = "192.168.1.30".parse().unwrap();
	let third = manager.authorize_client_for_test(other).await;
	assert!(manager.authorize_stream(client).await.is_none());
	assert_eq!(manager.authorize_stream(other).await, Some(third));
}

#[test]
fn hdr10_plus_changes_require_a_new_video_epoch() {
	let base = VideoStreamContext {
		format: NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited),
		..video(VideoCodec::Hevc)
	};
	let plus = VideoStreamContext {
		hdr10_plus: true,
		dolby_vision: None,
		..base.clone()
	};
	assert!(plus.validate().is_ok());
	assert_video_reconfigure(&base, &plus);
	assert_video_reconfigure(&plus, &base);
	assert_eq!(
		reconnect_decision(&plus, &plus, &audio(), &audio()),
		ReconnectDecision::FastResume
	);
	let mut packed = plus.clone();
	packed.packed_chroma = true;
	assert!(packed.validate().is_ok());
	let mut packed_static = packed.clone();
	packed_static.hdr10_plus = false;
	assert_video_reconfigure(&packed_static, &packed);
	assert_video_reconfigure(&packed, &packed_static);
	assert_eq!(
		reconnect_decision(&packed, &packed, &audio(), &audio()),
		ReconnectDecision::FastResume
	);

	let mut plus_444 = plus.clone();
	plus_444.format.chroma = ChromaFormat::Yuv444;
	assert!(plus_444.validate().is_ok());
	assert_video_reconfigure(&plus, &plus_444);
	assert_video_reconfigure(&plus_444, &plus);
	let mut base_444 = plus_444.clone();
	base_444.hdr10_plus = false;
	assert_video_reconfigure(&plus_444, &base_444);
	assert_video_reconfigure(&base_444, &plus_444);
	let mut av1_plus = plus.clone();
	av1_plus.format.codec = VideoCodec::Av1;
	assert!(av1_plus.validate().is_ok());
	assert_video_reconfigure(&plus, &av1_plus);
	assert_video_reconfigure(&av1_plus, &plus);
	let mut av1_base = av1_plus.clone();
	av1_base.hdr10_plus = false;
	assert_video_reconfigure(&av1_base, &av1_plus);
	assert_video_reconfigure(&av1_plus, &av1_base);
	assert_eq!(
		reconnect_decision(&av1_plus, &av1_plus, &audio(), &audio()),
		ReconnectDecision::FastResume
	);
	av1_plus.packed_chroma = true;
	assert!(av1_plus.validate().is_err());
	av1_plus.packed_chroma = false;
	av1_plus.format.chroma = ChromaFormat::Yuv444;
	assert!(av1_plus.validate().is_err());

	let sdr = VideoStreamContext {
		hdr10_plus: true,
		dolby_vision: None,
		..video(VideoCodec::Hevc)
	};
	assert!(sdr.validate().is_err());
}

#[test]
fn identical_reconnect_uses_fast_resume() {
	assert_eq!(
		reconnect_decision(&video(VideoCodec::H264), &video(VideoCodec::H264), &audio(), &audio()),
		ReconnectDecision::FastResume
	);
}

#[test]
fn resolution_change_reconfigures() {
	let active = video(VideoCodec::H264);
	let mut requested = active.clone();
	requested.width = 3840;
	requested.height = 2160;
	assert_video_reconfigure(&active, &requested);
}

#[test]
fn fps_change_reconfigures() {
	let active = video(VideoCodec::H264);
	let mut requested = active.clone();
	requested.fps = 120;
	assert_video_reconfigure(&active, &requested);
}

#[test]
fn bitrate_only_change_reconfigures() {
	let active = video(VideoCodec::H264);
	let mut requested = active.clone();
	requested.bitrate *= 2;
	assert_video_reconfigure(&active, &requested);
}

#[test]
fn codec_transitions_reconfigure() {
	for (from, to) in [
		(VideoCodec::H264, VideoCodec::Hevc),
		(VideoCodec::Hevc, VideoCodec::Av1),
		(VideoCodec::Av1, VideoCodec::PyroWave),
		(VideoCodec::PyroWave, VideoCodec::H264),
	] {
		assert_video_reconfigure(&video(from), &video(to));
	}
}

#[test]
fn dynamic_range_transitions_reconfigure() {
	let sdr = video(VideoCodec::Hevc);
	let mut hdr = sdr.clone();
	hdr.format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	assert_video_reconfigure(&sdr, &hdr);
	assert_video_reconfigure(&hdr, &sdr);
}

#[test]
fn chroma_and_bit_depth_changes_reconfigure() {
	let active = video(VideoCodec::Hevc);
	let mut chroma = active.clone();
	chroma.format.chroma = ChromaFormat::Yuv444;
	assert_video_reconfigure(&active, &chroma);
	let mut ten_bit = active.clone();
	ten_bit.format.bit_depth = BitDepth::Ten;
	assert_video_reconfigure(&active, &ten_bit);
}

#[test]
fn packet_size_change_reconfigures() {
	let active = video(VideoCodec::H264);
	let mut requested = active.clone();
	requested.packet_size = 1200;
	assert_video_reconfigure(&active, &requested);
}

#[test]
fn packetizer_transport_reference_and_color_changes_reconfigure() {
	let active = video(VideoCodec::Hevc);
	for requested in [
		{
			let mut value = active.clone();
			value.minimum_fec_packets += 1;
			value
		},
		{
			let mut value = active.clone();
			value.qos = !value.qos;
			value
		},
		{
			let mut value = active.clone();
			value.max_reference_frames += 1;
			value
		},
		{
			let mut value = active.clone();
			value.format.range = ColorRange::Full;
			value
		},
	] {
		assert_video_reconfigure(&active, &requested);
	}
}

#[test]
fn audio_context_change_reconfigures_audio() {
	let active_audio = audio();
	let mut requested_audio = active_audio.clone();
	requested_audio.audio_config = AudioConfig::from_channels(AudioChannels::Surround51, 0x3f, true);
	assert_eq!(
		reconnect_decision(
			&video(VideoCodec::H264),
			&video(VideoCodec::H264),
			&active_audio,
			&requested_audio
		),
		ReconnectDecision::Reconfigure {
			video_changed_fields: Vec::new(),
			audio_changed: true,
		}
	);
}

#[test]
fn encryption_mode_change_reconfigures_but_key_refresh_does_not() {
	let active = video(VideoCodec::H264);
	let mut encrypted = active.clone();
	encrypted.encrypt_video = true;
	assert_video_reconfigure(&active, &encrypted);
	// Session keys are refreshed through a watch channel and deliberately do
	// not participate in negotiated-context equality.
	assert_eq!(
		reconnect_decision(&active, &active, &audio(), &audio()),
		ReconnectDecision::FastResume
	);
}

/// What was agreed for one address does not hold at the one a client moves to,
/// where others may be too.
#[tokio::test]
async fn a_moved_client_negotiates_only_over_encrypted_rtsp() {
	use crate::session::authorization::ClientMover;
	use crate::session::stream::encryption::EncryptionPolicy;
	let manager = SessionManager::for_test(ShutdownManager::new());
	let (home, away) = ("192.168.1.20".parse().unwrap(), "203.0.113.9".parse().unwrap());
	let before = manager.authorize_client_for_test(home).await;
	assert!(manager.authorize_rtsp(home).await.is_some(), "plaintext, as before");
	{
		let guard = manager.core.lock().await;
		let tx = guard.authorization_tx.as_ref().unwrap();
		tx.send_modify(|authorization| {
			authorization.require_session_id();
			authorization.record_media_encryption(true);
		});
		let mover = ClientMover::new(tx);
		assert!(mover.move_client(before.generation(), away, EncryptionPolicy::default()));
		assert!(!guard.is_current(&before), "an ANNOUNCE from before the move");
	}
	assert!(manager.authorize_rtsp(home).await.is_none());
	assert!(manager.authorize_rtsp(away).await.is_none());
}

/// A browser is as a client with the Main profile: what a client started behind a PIN is not for it.
#[tokio::test]
async fn a_browser_does_not_join_a_clients_session_behind_a_pin() {
	use crate::profiles::{ProfileUpkeep, pin};
	use crate::session::browser::{BrowserEndpoint, BrowserStart, BrowserVideoOffer};

	let folder = tempfile::tempdir().unwrap();
	let path = folder.path().join("state.toml");
	let stored = pin::stored(pin::Pin::parse("1234").unwrap()).unwrap();
	let profiles = format!("[profiles.alex]\nname = 'Alex'\npin = '{stored}'\n[profiles.sam]\nname = 'Sam'\n");
	std::fs::write(&path, format!("unique_id = 'u'\n{profiles}")).unwrap();
	let state = crate::state::PersistentState::load(path).unwrap();
	let profiles = ProfileUpkeep::open(&state, &Default::default());
	let sessions = SessionManager::with_profiles_for_test(ShutdownManager::new(), Some(profiles));
	let peer: IpAddr = "192.168.1.20".parse().unwrap();
	for (profile, client, joins) in [
		(Some("alex"), Some("tv"), false),
		(Some("alex"), None, true),
		(Some("sam"), Some("tv"), true),
		(None, Some("tv"), true),
	] {
		let mut context = super::lifecycle_tests::context();
		context.application.profile = profile.map(str::to_owned);
		context.client_identity = client.map(str::to_owned);
		let _foreground = sessions.reporting_session_for_test(context).await;
		sessions.negotiated_for_test("/dev/null".into()).await;
		sessions.authorize_client_for_test(peer).await;
		let start = BrowserStart {
			application: None,
			launch_metadata: Default::default(),
			peer,
			// It decodes nothing, so a browser that may join is refused for that.
			video: BrowserVideoOffer {
				template: video(VideoCodec::H264),
				sdr: Vec::new(),
				hdr: Vec::new(),
				game_codecs: 0,
				game_hdr: false,
			},
			audio: audio(),
		};
		let refused = sessions.stream_to_browser(start, BrowserEndpoint::new().0).await;
		let refused = refused.unwrap_err();
		let expected = if joins {
			"no codec that this browser decodes"
		} else {
			"a profile with a PIN"
		};
		assert!(refused.contains(expected), "{profile:?} {client:?}: {refused}");
		sessions.stop_session().await.unwrap();
	}
}
