use super::announce::bitrate_bps_from_kbps;
use super::reference_frames;
use crate::healthcheck::CODEC_PYROWAVE;
use crate::healthcheck::CODEC_PYROWAVE_444;
use crate::healthcheck::CODEC_PYROWAVE_HDR;
use crate::rtsp::announce::check_pyrowave_client;
use crate::rtsp::announce::negotiated_pyrowave_sdr_as_sdr;
use crate::rtsp::announce::negotiated_video_axes;
use crate::rtsp::announce::{has_large_receive_buffer, negotiated_client_link_mbps};
use crate::session::stream::video::BitDepth;
use crate::session::stream::video::VideoChromaSampling;
use crate::session::stream::video::VideoCodec;
use crate::session::stream::video::VideoDynamicRange;

#[test]
fn host_choice_holds_the_invalidation_window() {
	assert_eq!(reference_frames(0, 60), 9);
	assert_eq!(reference_frames(0, 120), 16);
	assert_eq!(reference_frames(0, 10), 4);
	assert_eq!(reference_frames(3, 60), 3);
}

/// CFG-001: ANNOUNCE rejects values that timing, allocation, transport or
/// audio code cannot honor with a 400 before the session manager sees them,
/// while admitting high-end 4K/high-refresh/high-bitrate requests.
mod negotiation_domains {
	use super::super::*;
	use crate::healthcheck::CODEC_HEVC;
	use crate::rtsp::sdp::parse_sdp;
	use crate::session::authorization::StreamAuthorization;

	fn sdp(overrides: &[(&str, &str)]) -> String {
		let mut attributes = vec![
			("x-nv-video[0].clientViewportWd", "3840"),
			("x-nv-video[0].clientViewportHt", "2160"),
			("x-nv-video[0].maxFPS", "120"),
			("x-nv-video[0].packetSize", "1392"),
			("x-ml-video.configuredBitrateKbps", "900000"),
			("x-nv-vqos[0].fec.minRequiredFecPackets", "2"),
			("x-nv-vqos[0].qosTrafficType", "5"),
			("x-nv-vqos[0].bitStreamFormat", "1"),
			("x-nv-aqos.packetDuration", "5"),
			("x-nv-aqos.qosTrafficType", "4"),
			("x-ss-general.encryptionEnabled", "7"),
		];
		for (name, value) in overrides {
			match attributes.iter_mut().find(|(existing, _)| existing == name) {
				Some(attribute) => attribute.1 = value,
				None => attributes.push((name, value)),
			}
		}
		let mut body = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n".to_string();
		for (name, value) in attributes {
			body.push_str(&format!("a={name}:{value}\r\n"));
		}
		body
	}

	async fn announce(server: &RtspServer, grant: &StreamAuthorization, body: String) -> (u16, String) {
		let request = rtsp_types::Request::builder(Method::Announce, rtsp_types::Version::V1_0)
			.header(headers::CSEQ, "6")
			.build(body.into_bytes());
		let response = server.handle_announce_request(&request, 6, grant).await.response;
		(
			response.status().into(),
			String::from_utf8_lossy(response.body()).into_owned(),
		)
	}

	/// Frames of H.264, HEVC and AV1 go at the link's speed only if every condition holds.
	#[tokio::test]
	async fn only_a_wired_client_on_this_network_with_room_gets_the_links_pace() {
		use crate::session::stream::video::PyroWavePacing;
		use crate::session::stream::video::transport::link_budget::HostRoute;
		const LINK: &str = "x-ss-video[0].pyrowaveLinkMbps";
		const BUFFER: &str = "x-rl-video[0].recvBufKiB";
		const WIRELESS: &str = "x-rl-video[0].clientWireless";
		let wired = [(LINK, "1000"), (BUFFER, "4096")];
		let on_link: fn(IpAddr) -> HostRoute = |_| HostRoute {
			link_mbps: 2_500,
			on_link: true,
		};
		let (auto, home) = (PyroWavePacing::Auto, "192.168.1.20");
		for (case, client, route, mode, hints, expected) in [
			("wired at home", home, on_link, auto, &wired[..], 1_000),
			("IPv6", "fd00::20", on_link, auto, &wired, 1_000),
			(
				"behind a router with a VPN",
				home,
				|_| HostRoute {
					link_mbps: 2_500,
					on_link: false,
				},
				auto,
				&wired,
				0,
			),
			(
				"this PC's link is unknown",
				home,
				|_| HostRoute {
					link_mbps: 0,
					on_link: true,
				},
				auto,
				&wired,
				0,
			),
			("a public address", "8.8.8.8", on_link, auto, &wired, 0),
			("no receive buffer", home, on_link, auto, &wired[..1], 0),
			(
				"a small one",
				home,
				on_link,
				auto,
				&[(LINK, "1000"), (BUFFER, "416")],
				0,
			),
			("no link", home, on_link, auto, &wired[1..], 0),
			(
				"wireless",
				home,
				on_link,
				auto,
				&[(LINK, "1000"), (BUFFER, "4096"), (WIRELESS, "1")],
				0,
			),
			("turned off", home, on_link, PyroWavePacing::Bitrate, &wired, 0),
		] {
			let shutdown = ShutdownManager::new();
			let manager = SessionManager::for_test(shutdown.clone());
			let grant = manager.authorize_client_for_test(client.parse().unwrap()).await;
			let mut server = RtspServer::for_test(manager, RtspLimits::default());
			server.supported_codecs = CODEC_HEVC;
			server.video_config.pyrowave_pacing = mode;
			server.route_to = route;
			let video = server.video_for_test(&sdp(hints), &grant).await;
			assert_eq!(video.pacing_link_mbps, expected, "{case}");
			shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
		}
	}

	/// `encoderCscMode`: bit 0 is the range, the bits above it the SDR
	/// colorspace (0 Rec.601, 1 Rec.709). An HDR stream keeps the request for
	/// its SDR frames; PyroWave has no BT.601.
	#[tokio::test]
	async fn the_colour_mode_picks_the_range_and_the_sdr_matrix() {
		use crate::healthcheck::{CODEC_HEVC_MAIN10, CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR};
		use crate::session::stream::video::MatrixCoefficients::{Bt601, Bt709, Bt2020Ncl};
		use crate::session::stream::video::{ColorRange, NegotiatedVideoFormat, VideoCodec};
		const MODE: &str = "x-nv-video[0].encoderCscMode";
		const HDR: (&str, &str) = ("x-nv-video[0].dynamicRangeMode", "1");
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs =
			CODEC_HEVC | CODEC_HEVC_MAIN10 | CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
		let nightjar: Vec<(&str, &str)> = include_str!("../../tests/protocol/nightjar-announce.sdp")
			.lines()
			.filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
			.collect();

		for (mode, range, rec601) in [
			(None, ColorRange::Limited, false),
			(Some("0"), ColorRange::Limited, true),
			(Some("1"), ColorRange::Full, true),
			(Some("2"), ColorRange::Limited, false),
			(Some("3"), ColorRange::Full, false),
			// Rec.2020 for SDR is not encoded.
			(Some("4"), ColorRange::Limited, false),
		] {
			let mode: Vec<(&str, &str)> = mode.map(|mode| (MODE, mode)).into_iter().collect();
			let sdr_matrix = if rec601 { Bt601 } else { Bt709 };
			let colors = |format: NegotiatedVideoFormat| (format.range, format.matrix, format.sdr_matrix, format.hdr);

			let sdr = server.video_for_test(&sdp(&mode), &grant).await.format;
			assert_eq!(
				colors(sdr),
				(range, sdr_matrix, sdr_matrix, false),
				"SDR, mode {mode:?}"
			);

			let hdr = [&mode[..], &[HDR]].concat();
			let hdr = server.video_for_test(&sdp(&hdr), &grant).await.format;
			assert_eq!(colors(hdr), (range, Bt2020Ncl, sdr_matrix, true), "HDR, mode {mode:?}");

			let pyrowave = [&nightjar[..], &mode[..]].concat();
			let pyrowave = server.video_for_test(&sdp(&pyrowave), &grant).await.format;
			assert_eq!(pyrowave.codec, VideoCodec::PyroWave);
			assert_eq!(
				(pyrowave.range, pyrowave.sdr_matrix, pyrowave.matrix != Bt601),
				(range, Bt709, true),
				"PyroWave, mode {mode:?}"
			);
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn packed_chroma_offers_and_refusals_match_nightjar() {
		use crate::extensions::SessionOffers;
		use crate::healthcheck::{CODEC_AV1_MAIN10, CODEC_HEVC_MAIN10};
		use crate::session::stream::video::packed_chroma::{CodedLimits, ProbedModes, REQUEST_ATTRIBUTE};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let peer = "127.0.0.1".parse().unwrap();
		let grant = manager.authorize_client_for_test(peer).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC | CODEC_HEVC_MAIN10 | CODEC_AV1_MAIN10;
		let limit = |max| {
			Some(CodedLimits {
				min: (128, 128),
				max: (max, max),
			})
		};
		server.packed_chroma = ProbedModes([limit(4096), limit(4096), None, limit(8192)]);
		let game = SessionOffers {
			game_mode: true,
			..Default::default()
		};
		let describe = server.description_for_codecs(peer, server.supported_codecs, None, game);
		assert!(describe.contains("a=x-rl-video.packed444Version:1\r\n"));
		assert!(describe.contains("a=x-rl-video.packed444Modes:11\r\n"));
		assert!(
			!server
				.description_for_codecs(peer, server.supported_codecs, None, SessionOffers::default())
				.contains("packed444Version")
		);
		assert!(
			server
				.description_for_codecs(peer, CODEC_HEVC, None, game)
				.contains("packed444Modes:1")
		);

		let valid = [
			("x-nv-video[0].clientViewportWd", "1920"),
			("x-nv-video[0].clientViewportHt", "1080"),
			(REQUEST_ATTRIBUTE, "1"),
		];
		let mut wrong_version = valid;
		wrong_version[2].1 = "2";
		let mut too_tall = valid;
		too_tall[1].1 = "2160"; // Coded height 4320 exceeds the HEVC limit.
		for body in [
			sdp(&wrong_version),
			sdp(&too_tall),
			sdp(&valid) + "a=x-ss-video[0].chromaSamplingType:1\r\n",
			sdp(&valid) + "a=x-rl-video[0].chromaPacking:1\r\n",
		] {
			let request =
				rtsp_types::Request::builder(Method::Announce, rtsp_types::Version::V1_0).build(body.into_bytes());
			let response = server.handle_announce_request(&request, 6, &grant).await.response;
			assert_eq!(response.status(), rtsp_types::StatusCode::BadRequest);
			assert!(response.reason_phrase().to_ascii_lowercase().contains("packed"));
		}
		// With the bare RTSP test authorization, a valid request reaches the
		// session manager, which has no running app to apply that request to.
		assert_eq!(announce(&server, &grant, sdp(&valid)).await.0, 500);
		assert_eq!(announce(&server, &grant, sdp(&valid[..2])).await.0, 500);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn packed_hdr10_plus_requires_pq_main10_probe_and_nightjar_opt_in() {
		use crate::healthcheck::{CODEC_AV1_MAIN10, CODEC_HEVC_MAIN10};
		use crate::session::stream::video::packed_chroma::{CodedLimits, ProbedModes};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let peer = "127.0.0.1".parse().unwrap();
		let grant = manager.authorize_client_for_test(peer).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		let limit = Some(CodedLimits {
			min: (128, 128),
			max: (8192, 8192),
		});
		server.packed_chroma = ProbedModes([limit, limit, None, limit]);
		let describe = rtsp_types::Request::builder(Method::Describe, rtsp_types::Version::V1_0).build(Vec::new());
		let base = [
			("x-nv-video[0].clientViewportWd", "1920"),
			("x-nv-video[0].clientViewportHt", "1080"),
			("x-nv-video[0].dynamicRangeMode", "1"),
			("x-rl-video[0].chromaPacking", "1"),
		];
		let opt_in = ("x-rl-video[0].packed444Hdr10Plus", "1");
		let body = sdp(&[base.as_slice(), &[opt_in]].concat());
		for (codecs, probe, offered) in [
			(CODEC_HEVC_MAIN10 | CODEC_AV1_MAIN10, false, false),
			(CODEC_AV1_MAIN10, true, false),
			(CODEC_HEVC_MAIN10 | CODEC_AV1_MAIN10, true, true),
		] {
			server.supported_codecs = CODEC_HEVC | codecs;
			server.packed_hdr10_plus = probe;
			let response = server.handle_describe_request(&describe, 2, &grant).await;
			let description = std::str::from_utf8(response.body()).unwrap();
			assert_eq!(description.contains("a=x-rl-video.packed444Hdr10Plus:1\r\n"), offered);
			if codecs & CODEC_HEVC_MAIN10 != 0 {
				let video = server.video_for_test(&body, &grant).await;
				assert!(video.packed_chroma && video.format.hdr);
				assert_eq!(video.hdr10_plus, offered);
				assert!(video.validate().is_ok());
			}
		}

		for body in [
			sdp(&base),
			sdp(&[base.as_slice(), &[("x-ss-video[0].dynamicHdrCaps", "1")]].concat()),
			sdp(&[base.as_slice(), &[(opt_in.0, "0")]].concat()),
			sdp(&[base.as_slice(), &[opt_in]].concat()) + "a=x-rl-video[0].packed444Hdr10Plus:1\r\n",
			sdp(&[&base[..3], &[opt_in]].concat()),
			sdp(&[base.as_slice(), &[opt_in, ("x-nv-vqos[0].bitStreamFormat", "2")]].concat()),
			sdp(&[base.as_slice(), &[opt_in, ("x-nv-video[0].dynamicRangeMode", "0")]].concat()),
		] {
			assert!(!server.video_for_test(&body, &grant).await.hdr10_plus, "{body}");
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn client_observation_deduplicates_retries_and_ignores_stale_grants() {
		use crate::session::client_observation::{FamilyHint, Field, HttpObservation, HttpPhase};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let http = HttpObservation {
			phase: HttpPhase::Launch,
			paired: true,
			profile: None,
			server_info_agent: Some(FamilyHint::MacEnhanced),
			agent: FamilyHint::Unknown,
			client_name: FamilyHint::Unknown,
			hdr_mode: Field::Value(1),
			vrr: Field::Absent,
			luminance_triplet: Default::default(),
			display_report: None,
			sdr_white: Field::Absent,
		};
		let mac = "127.0.0.1".parse().unwrap();
		let grant = manager.authorize_observed_client_for_test(mac, http).await;
		let mut server = RtspServer::for_test(manager.clone(), RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		let describe = rtsp_types::Request::builder(Method::Describe, rtsp_types::Version::V1_0)
			.header(headers::CSEQ, "2")
			.header(headers::USER_AGENT, "MoonlightEnhanced/private-build-marker")
			.build(Vec::new());
		let response = server.handle_describe_request(&describe, 2, &grant).await;
		assert_eq!(response.status(), rtsp_types::StatusCode::Ok);
		let mut expected = server.description_for_codecs(
			mac,
			CODEC_HEVC,
			manager.requested_surround_params().await,
			manager.offers().await,
		);
		if let Some(size) =
			crate::session::stream::video::transport::packet_size::offer(mac, server.video_config.max_packet_size)
		{
			expected += &format!("a=x-rl-max-packet-size:{size}\r\n");
		}
		assert_eq!(response.body(), expected.as_bytes());

		let body = sdp(&[
			("x-nv-video[0].dynamicRangeMode", "1"),
			("x-ss-video[0].dynamicHdrCaps", "9"),
			("x-ss-video[0].dynamicHdrPreference", "0"),
			("x-ss-video[0].dolbyVisionDirectSurface", "1"),
		]) + "a=x-moonshine-video[0].bitDepth:10\r\na=x-moonshine-video[0].bitDepth:8\r\na=unknown:private-sdp-value\r\n";
		let refused = announce(&server, &grant, body.clone()).await;
		// The retired bit-depth field is observable. This host refuses the unsupported HDR profile.
		assert_eq!(refused.0, 415);
		let summary = manager.client_observation_for_test().await.unwrap();
		assert_eq!(summary.family(), FamilyHint::MacEnhanced);
		assert_eq!(summary.describe.unwrap().host_codec_mask, CODEC_HEVC);
		let announce_summary = summary.announce.unwrap();
		assert_eq!(announce_summary.accepted, None);
		let offer = announce_summary.offer.unwrap();
		assert_eq!(offer.dynamic_range, Field::Value(1));
		assert_eq!(offer.dynamic_hdr_caps, Field::Value(9));
		assert_eq!(offer.dynamic_hdr_preference, Field::Value(0));
		assert_eq!(offer.direct_surface, Field::Value(1));
		assert_eq!(offer.chroma, Field::Absent);
		assert_eq!(offer.bit_depth, Field::Invalid);
		assert!(!format!("{summary:?}").contains("private-"));
		assert_eq!(announce(&server, &grant, body).await, refused);
		assert_eq!(manager.client_observation_for_test().await, Some(summary));

		let hlg = sdp(&[("x-nv-video[0].dynamicRangeMode", "2")]);
		assert_eq!(
			announce(&server, &grant, hlg).await,
			(
				415,
				"HLG requires Game Mode, HDR enabled and a verified 10-bit HDR profile for the requested codec and chroma".into()
			)
		);
		let rejected = manager.client_observation_for_test().await.unwrap().announce.unwrap();
		assert_eq!(rejected.offer.unwrap().dynamic_range, Field::Value(2));
		assert!(rejected.accepted.is_none());

		let second_peer = "127.0.0.2".parse().unwrap();
		let second = manager
			.authorize_observed_client_for_test(
				second_peer,
				HttpObservation {
					phase: HttpPhase::Resume,
					server_info_agent: None,
					hdr_mode: Field::Absent,
					..http
				},
			)
			.await;
		assert_ne!(second.generation(), grant.generation());
		assert!(manager.authorize_stream(mac).await.is_none());
		assert_eq!(
			server.handle_describe_request(&describe, 2, &grant).await.status(),
			rtsp_types::StatusCode::BadRequest
		);
		announce(&server, &grant, sdp(&[])).await;
		let latest = manager.client_observation_for_test().await.unwrap();
		assert_eq!(latest.family(), FamilyHint::Unknown);
		assert_eq!(latest.describe, None);
		assert_eq!(latest.announce, None);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn mandatory_policy_requires_audio_and_video_on_announce() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("8.8.8.8".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		server.encryption_policy = EncryptionPolicy::new(0, 2);
		server.audio_config.microphone = false;
		let lan = server.description_for("192.168.1.2".parse().unwrap());
		let wan = server.description_for(grant.client_ip());
		assert!(lan.contains("a=x-ss-general.encryptionSupported:5\r\n"));
		assert!(lan.contains("a=x-ss-general.encryptionRequested:1\r\n"));
		assert!(wan.contains("a=x-ss-general.encryptionSupported:7\r\n"));
		assert!(wan.contains("a=x-ss-general.encryptionRequested:7\r\n"));
		for flags in ["0", "1", "3", "5"] {
			let (status, _) = announce(&server, &grant, sdp(&[("x-ss-general.encryptionEnabled", flags)])).await;
			assert_eq!(status, 403, "{flags}");
		}
		for flags in ["", "not-a-number"] {
			let (status, _) = announce(&server, &grant, sdp(&[("x-ss-general.encryptionEnabled", flags)])).await;
			assert_eq!(status, 400, "{flags}");
		}
		let duplicate = sdp(&[]) + "a=x-ss-general.encryptionEnabled:7\r\n";
		assert_eq!(announce(&server, &grant, duplicate).await.0, 400);
		// Full encryption passes negotiation and reaches the test manager (no live session).
		assert_eq!(announce(&server, &grant, sdp(&[])).await.0, 500);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// Reaches the test manager (500: no live session) with a cipher that DESCRIBE offers.
	#[tokio::test]
	async fn only_offered_ciphers_are_negotiated() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		assert!(
			server
				.description_for(grant.client_ip())
				.contains("a=x-rl-cipher:7\r\n")
		);
		for (choice, expected) in [
			("0", 500),
			("1", 500),
			("2", 500),
			("3", 400),
			("4", 400),
			("", 400),
			("x", 400),
		] {
			let (status, body) = announce(&server, &grant, sdp(&[("x-rl-cipher.choice", choice)])).await;
			assert_eq!(status, expected, "{choice:?}: {body}");
		}
		let twice = sdp(&[("x-rl-cipher.choice", "1")]) + "a=x-rl-cipher.choice:2\r\n";
		assert_eq!(announce(&server, &grant, twice).await.0, 400);
		for (value, expected) in [("0", 500), ("1", 500), ("2", 400), ("", 400)] {
			let (status, body) = announce(&server, &grant, sdp(&[("x-rl-audio.aead", value)])).await;
			assert_eq!(status, expected, "{value:?}: {body}");
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// Nightjar asks for PyroWave in limited range unless its *full range*
	/// setting is on, and converts with that setting rather than the
	/// bitstream header, so the host encodes the requested range.
	#[tokio::test]
	async fn nightjar_pyrowave_is_accepted_in_either_range() {
		use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR};
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;

		let nightjar: Vec<(&str, &str)> = include_str!("../../tests/protocol/nightjar-announce.sdp")
			.lines()
			.filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
			.collect();
		// encoderCscMode: Rec.709 (1 << 1) plus the range bit.
		for csc in ["2", "3"] {
			let mut overrides = nightjar.clone();
			overrides.push(("x-nv-video[0].encoderCscMode", csc));
			let (status, body) = announce(&server, &grant, sdp(&overrides)).await;
			assert_eq!(status, 500, "encoderCscMode {csc}: {body}");
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn hevc_hdr_444_rejects_ambiguous_range_and_missing_profile() {
		use crate::healthcheck::{CODEC_HEVC_MAIN10, CODEC_HEVC_REXT_10444};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		let request = |range| {
			sdp(&[
				("x-nv-video[0].dynamicRangeMode", "1"),
				("x-ss-video[0].chromaSamplingType", "1"),
				("x-nv-video[0].encoderCscMode", range),
			])
		};
		server.supported_codecs = CODEC_HEVC_MAIN10;
		assert_eq!(announce(&server, &grant, request("3")).await.0, 415);

		server.supported_codecs |= CODEC_HEVC_REXT_10444;
		for value in ["2", "3"] {
			// The profile passed negotiation and reached the manager without a running session.
			assert_eq!(announce(&server, &grant, request(value)).await.0, 500);
		}
		for body in [
			request(""),
			request("-1"),
			request("4294967296"),
			request("3") + "a=x-nv-video[0].encoderCscMode:2\r\n",
		] {
			assert_eq!(announce(&server, &grant, body).await.0, 400);
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// Frames carry capture times only for a client that says it reads them.
	#[test]
	fn capture_times_need_the_clients_opt_in() {
		use crate::rtsp::announce::negotiated_capture_timing;
		let offer = crate::extensions::describe_lines(Default::default());
		assert!(offer.contains("a=x-ss-video.captureTiming:1\r\n"), "{offer}");
		let negotiated =
			|attributes: &[(&str, &str)]| negotiated_capture_timing(&parse_sdp(sdp(attributes).as_bytes()).unwrap());
		assert!(!negotiated(&[]), "stock Moonlight");
		assert!(negotiated(&[("x-ml-video.captureTiming", "1")]));
		assert!(!negotiated(&[("x-ml-video.captureTiming", "0")]));
	}

	/// DESCRIBE names PyroWave with the rtpmap and bitstream ID Nightjar reads,
	/// and nothing of the retired client's. ANNOUNCE takes bitStreamFormat 3 from the
	/// record clients, with chroma and HDR from their own attributes; the
	/// values other forks sent, and anything upstream keeps, are no PyroWave.
	#[tokio::test]
	async fn pyrowave_announce_takes_the_record_clients_format() {
		use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR};
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
		let description = server.description();
		assert!(description.contains("a=rtpmap:99 PYROWAVE/90000\r\n"));
		assert!(description.contains("a=x-ss-pyrowave.bitstream:186f0393\r\n"));
		for gone in ["version", "dialects", "announceFormat", "fecBlocks", "linkMbps"] {
			assert!(!description.contains(&format!("x-ss-pyrowave.{gone}")), "{gone}");
		}

		for fixture in [
			include_str!("../../tests/protocol/nonary-announce.sdp"),
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
		] {
			let attributes: Vec<(&str, &str)> = fixture
				.lines()
				.filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
				.collect();
			for (chroma, range) in [("0", "0"), ("1", "0"), ("0", "1"), ("1", "1")] {
				let mut overrides = attributes.clone();
				overrides.push(("x-nv-vqos[0].bitStreamFormat", "3"));
				overrides.push(("x-ss-video[0].chromaSamplingType", chroma));
				overrides.push(("x-nv-video[0].dynamicRangeMode", range));
				// 500: negotiation passed and reached the test manager.
				let (status, body) = announce(&server, &grant, sdp(&overrides)).await;
				assert_eq!(status, 500, "{chroma} {range}: {body}\n{fixture}");
			}
			for format in ["5", "16", "100"] {
				let mut overrides = attributes.clone();
				overrides.push(("x-nv-vqos[0].bitStreamFormat", format));
				assert_eq!(announce(&server, &grant, sdp(&overrides)).await.0, 400, "{format}");
			}
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn foundation_pyrowave_offer_and_refusals_are_independent_of_records() {
		use crate::extensions::SessionOffers;
		use crate::healthcheck::{
			CODEC_HEVC_MAIN10, CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_EXTENDED_COLOR, CODEC_PYROWAVE_HDR,
		};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let peer = "127.0.0.1".parse().unwrap();
		let grant = manager.authorize_client_for_test(peer).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC | CODEC_HEVC_MAIN10 | CODEC_PYROWAVE | CODEC_PYROWAVE_HDR;
		let game = SessionOffers {
			game_mode: true,
			..Default::default()
		};
		let describe = server.description_for_codecs(peer, server.supported_codecs, None, game);
		for attribute in [
			"protocolVersion:2",
			"bitstreamVersion:2",
			"payloadVersion:3",
			"capabilityFlags:875",
			"maxPacketSize:65536",
		] {
			assert!(
				describe.contains(&format!("a=x-ss-pyrowave.{attribute}\r\n")),
				"{attribute}"
			);
		}
		assert!(describe.contains("a=x-ss-pyrowave.bitstream:186f0393\r\n"));
		assert!(!describe.contains("a=x-ss-pyrowave.chroma444:"));
		assert!(!server.description().contains("x-ss-pyrowave.protocolVersion"));
		assert!(
			!server
				.description_for_codecs(peer, CODEC_PYROWAVE, None, game)
				.contains("x-ss-pyrowave.protocolVersion")
		);

		assert!(!describe.contains("a=x-rl-video.hdrFormats:"));
		let record_hlg = [
			("x-nv-vqos[0].bitStreamFormat", "3"),
			("x-nv-video[0].dynamicRangeMode", "1"),
			("x-ss-video[0].pyrowaveFeatures", "1"),
			("x-rl-video[0].hdrFormat", "2"),
		];
		assert_eq!(announce(&server, &grant, sdp(&record_hlg)).await.0, 415);

		let offer = [
			("x-nv-vqos[0].bitStreamFormat", "65536"),
			("x-nv-video[0].dynamicRangeMode", "1"),
			("x-nv-video[0].encoderCscMode", "5"),
			("x-ml-pyrowave.protocolVersion", "2"),
			("x-ml-pyrowave.bitstreamVersion", "2"),
			("x-ml-pyrowave.payloadVersion", "3"),
			("x-ml-pyrowave.capabilityFlags", "635"),
			("x-ml-pyrowave.maxPacketSize", "1200"),
		];
		// 500 is the bare test manager, reached only after RTSP negotiation.
		assert_eq!(announce(&server, &grant, sdp(&offer)).await.0, 500);
		for (attribute, value, status) in [
			("x-nv-vqos[0].bitStreamFormat", "3", 400),
			("x-nv-video[0].dynamicRangeMode", "0", 415),
			("x-nv-video[0].dynamicRangeMode", "2", 400),
			("x-nv-video[0].encoderCscMode", "4", 400),
			("x-ss-video[0].chromaSamplingType", "1", 415),
			("x-ss-video[0].chromaSamplingType", "2", 400),
			("x-ml-pyrowave.capabilityFlags", "859", 400),
			("x-ml-pyrowave.protocolVersion", "65538", 400),
			("x-ml-pyrowave.bitstreamVersion", "1", 400),
			("x-ml-pyrowave.payloadVersion", "2", 400),
			("x-ml-pyrowave.capabilityFlags", "587", 400),
			("x-ml-pyrowave.maxPacketSize", "64", 400),
			("x-ml-pyrowave.maxPacketSize", "65537", 400),
		] {
			let mut invalid = offer.to_vec();
			invalid.push((attribute, value));
			assert_eq!(
				announce(&server, &grant, sdp(&invalid)).await.0,
				status,
				"{attribute}:{value}"
			);
		}
		let mut hlg = offer;
		hlg[1].1 = "2";
		hlg[6].1 = "699";
		assert_eq!(announce(&server, &grant, sdp(&hlg)).await.0, 415);
		server.supported_codecs |= CODEC_PYROWAVE_EXTENDED_COLOR;
		let describe = server.description_for_codecs(peer, server.supported_codecs, None, game);
		assert!(describe.contains("a=x-ss-pyrowave.capabilityFlags:1019\r\n"));
		// HEVC Main10 passed no HLG probe here, so only PyroWave's flag is set.
		assert!(describe.contains("a=x-rl-video.hdrFormats:129\r\n"));
		assert!(!server.description().contains("a=x-rl-video.hdrFormats:"));
		assert_eq!(announce(&server, &grant, sdp(&record_hlg)).await.0, 500);
		let sdr_mask = CODEC_PYROWAVE | CODEC_PYROWAVE_EXTENDED_COLOR;
		assert!(
			server
				.description_for_codecs(peer, sdr_mask, None, game)
				.contains("a=x-ss-pyrowave.capabilityFlags:827\r\n")
		);
		assert_eq!(announce(&server, &grant, sdp(&hlg)).await.0, 500);
		let mut sdr = offer;
		sdr[1].1 = "0";
		sdr[2].1 = "3";
		sdr[6].1 = "571";
		assert_eq!(announce(&server, &grant, sdp(&sdr)).await.0, 500);
		assert_eq!(announce(&server, &grant, sdp(&offer)).await.0, 500);

		server.supported_codecs |= CODEC_PYROWAVE_444;
		let describe = server.description_for_codecs(peer, server.supported_codecs, None, game);
		assert!(describe.contains("a=x-ss-pyrowave.chroma444:1\r\n"));
		assert!(!server.description().contains("a=x-ss-pyrowave.chroma444:"));
		for (mut profile, limited_csc, limited_flags) in [(sdr, "2", "795"), (offer, "4", "843"), (hlg, "4", "923")] {
			for chroma in ["0", "1"] {
				let mut attributes = profile.to_vec();
				attributes.push(("x-ss-video[0].chromaSamplingType", chroma));
				assert_eq!(announce(&server, &grant, sdp(&attributes)).await.0, 500);
			}
			profile[2].1 = limited_csc;
			profile[6].1 = limited_flags;
			for chroma in ["0", "1"] {
				let mut attributes = profile.to_vec();
				attributes.push(("x-ss-video[0].chromaSamplingType", chroma));
				assert_eq!(announce(&server, &grant, sdp(&attributes)).await.0, 500);
			}
			profile[2].1 = if limited_csc == "2" { "3" } else { "5" };
			assert_eq!(announce(&server, &grant, sdp(&profile)).await.0, 400);
			let without_csc = profile
				.into_iter()
				.filter(|(key, _)| *key != "x-nv-video[0].encoderCscMode")
				.collect::<Vec<_>>();
			assert_eq!(announce(&server, &grant, sdp(&without_csc)).await.0, 400);
		}

		let duplicate = sdp(&offer) + "a=x-ml-pyrowave.protocolVersion:2\r\n";
		assert_eq!(announce(&server, &grant, duplicate).await.0, 400);
		assert_eq!(announce(&server, &grant, sdp(&offer[..3])).await.0, 400);
		// Qt can keep its capabilities in a conventional codec ANNOUNCE.
		let mut hevc = offer;
		hevc[0].1 = "1";
		assert_eq!(announce(&server, &grant, sdp(&hevc)).await.0, 500);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn foundation_announce_checks_audio_before_streaming() {
		use crate::session::stream::audio::dolby::{self, DolbyCodec};
		use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference, ClientProfile};
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut options = grant.options().clone();
		options.settings.stream_profile = Some(ClientProfile {
			family: ClientFamilyPreference::MacEnhanced,
			compatibility: ClientCompatibility::Foundation,
			..Default::default()
		});
		let grant = grant.with_options(options);
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		server.encryption_policy = EncryptionPolicy::new(1, 1);
		let codec = "x-ml-audio.codec";
		let duration = "x-nv-aqos.packetDuration";
		let channels = "x-nv-audio.surround.numChannels";
		let bitrate = "x-ml-audio.bitrate";
		for (name, available, packet_ms) in [
			("pcm", true, "5"),
			("pcm_s16", true, "5"),
			("s16", true, "5"),
			("ac3", dolby::available(DolbyCodec::Ac3), "32"),
			("eac3", dolby::available(DolbyCodec::Eac3), "32"),
			("mat-live", false, "1"),
		] {
			for channel_count in ["2", "6", "8", "12"] {
				let offer = sdp(&[(codec, name), (duration, packet_ms), (channels, channel_count)]);
				let (status, body) = announce(&server, &grant, offer).await;
				let expected = if available && matches!(channel_count, "2" | "6") {
					500
				} else {
					415
				};
				assert_eq!(status, expected, "{name} {channel_count}: {body}");
			}
		}
		for malformed in [
			sdp(&[(codec, "")]),
			sdp(&[(codec, "opus")]) + "a=x-ml-audio.codec:ac3\r\n",
			sdp(&[(codec, "eac3"), (bitrate, "fast")]),
			sdp(&[(codec, "ac3"), (bitrate, "384000")]) + "a=x-ml-audio.bitrate:192000\r\n",
			sdp(&[(codec, "pcm"), ("x-rl-audio.codec", "2")]),
			sdp(&[(codec, "opus"), (duration, "32")]),
		] {
			let (status, body) = announce(&server, &grant, malformed).await;
			assert_eq!(status, 400, "{body}");
		}
		// With Opus the fixture reaches stream setup, which has no production backend.
		for opus in [vec![], vec![(codec, "opus")]] {
			assert_eq!(announce(&server, &grant, sdp(&opus)).await.0, 500);
		}
		// The requests are explicit and use the same contract with no family override.
		let ordinary = grant.clone().with_options(Default::default());
		assert_eq!(announce(&server, &ordinary, sdp(&[(codec, "pcm")])).await.0, 500);
		let mut standard = grant.options().clone();
		standard.settings.stream_profile.as_mut().unwrap().compatibility = ClientCompatibility::Standard;
		let standard = grant.clone().with_options(standard);
		assert_eq!(announce(&server, &standard, sdp(&[(codec, "pcm")])).await.0, 415);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn rubylight_dolby_follows_the_describe_offer_and_cbc_contract() {
		use crate::session::stream::audio::dolby::{self, DolbyCodec};
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let peer = "127.0.0.1".parse().unwrap();
		let grant = manager.authorize_client_for_test(peer).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		server.encryption_policy = EncryptionPolicy::new(1, 1);
		let codec = "x-rl-audio.codec";
		let channels = "x-nv-audio.surround.numChannels";
		let game = crate::extensions::SessionOffers {
			game_mode: true,
			..Default::default()
		};
		let game_describe = server.description_for_codecs(peer, CODEC_HEVC, None, game);
		let desktop_describe = server.description_for_codecs(peer, CODEC_HEVC, None, Default::default());
		let mask = 3 | dolby::rubylight_codecs();
		assert!(game_describe.contains(&format!("a=x-rl-audio.codecs:{mask}\r\n")));
		assert!(
			crate::extensions::serverinfo_fields(Default::default())
				.contains(&format!("<AudioCodecs>{mask}</AudioCodecs>"))
		);
		assert!(desktop_describe.contains("a=x-rl-audio.codecs:3\r\n"));

		for (bit, available) in [
			("4", dolby::available(DolbyCodec::Ac3)),
			("8", dolby::available(DolbyCodec::Eac3)),
		] {
			for layout in ["2", "6", "8", "12"] {
				// Nightjar still sends the Opus QoS duration and opts into
				// redundancy through the PCM format offer, even for Dolby.
				let body = sdp(&[(codec, bit), (channels, layout), ("x-rl-audio.redundancy", "1")]);
				let (status, body) = announce(&server, &grant, body).await;
				let expected = if available && matches!(layout, "2" | "6") {
					500
				} else {
					415
				};
				assert_eq!(status, expected, "{bit} {layout}: {body}");
			}
			let aead = sdp(&[(codec, bit), ("x-rl-audio.aead", "1")]);
			assert_eq!(announce(&server, &grant, aead).await.0, 415);
			let pcm = sdp(&[(codec, bit), ("x-rl-audio.pcmFormat", "48000,16")]);
			assert_eq!(announce(&server, &grant, pcm).await.0, 400);
		}
		assert_eq!(announce(&server, &grant, sdp(&[(codec, "2")])).await.0, 500);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn announce_validates_numeric_domains_before_the_session() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		server.encryption_policy = EncryptionPolicy::new(1, 1);

		// Valid requests pass validation and reach the manager, which refuses
		// them only because no session was launched (500, not 400).
		for overrides in [
			&[][..],
			&[("x-nv-video[0].maxFPS", "240")][..],
			&[("x-ml-video.configuredBitrateKbps", "650000")][..],
			&[
				("x-nv-video[0].clientViewportWd", "7680"),
				("x-nv-video[0].clientViewportHt", "4320"),
			][..],
			&[("x-nv-aqos.packetDuration", "10")][..],
			&[
				("x-nv-audio.surround.enable", "1"),
				("x-nv-audio.surround.numChannels", "8"),
			][..],
			&[
				("x-nv-audio.surround.enable", "1"),
				("x-nv-audio.surround.numChannels", "12"),
				("x-nv-audio.surround.channelMask", "63039"),
			][..],
			&[("x-rl-audio.codec", "2")][..],
			&[
				("x-rl-audio.codec", "2"),
				("x-rl-audio.pcmFormat", "48000,16"),
				("x-rl-audio.redundancy", "1"),
			][..],
			// Encrypted jumbo packets that still fit one datagram.
			&[("x-nv-video[0].packetSize", "65459")][..],
			// The retired audio quality request is no longer read, even malformed.
			&[("x-moonshine-audio.quality", "high")][..],
		] {
			let (status, body) = announce(&server, &grant, sdp(overrides)).await;
			assert_eq!(status, 500, "{overrides:?}: {body}");
		}

		for (overrides, reason) in [
			(&[("x-nv-video[0].maxFPS", "0")][..], "refresh rate"),
			(&[("x-nv-video[0].clientViewportWd", "0")][..], "width"),
			(&[("x-nv-video[0].clientViewportHt", "100000")][..], "height"),
			(&[("x-nv-video[0].packetSize", "0")][..], "packet size"),
			(&[("x-nv-video[0].packetSize", "16")][..], "packet size"),
			// Fits without, but not with, the 32-byte encryption prefix.
			(&[("x-nv-video[0].packetSize", "65460")][..], "UDP datagram"),
			(
				&[("x-nv-video[0].packetSize", "18446744073709551615")][..],
				"UDP datagram",
			),
			(&[("x-ml-video.configuredBitrateKbps", "0")][..], "bitrate"),
			(&[("x-ml-video.configuredBitrateKbps", "5000000")][..], "32-bit"),
			(&[("x-nv-aqos.packetDuration", "20")][..], "audio packet duration"),
			(&[("x-rl-audio.codec", "16")][..], "audio codec"),
			(
				&[("x-rl-audio.codec", "2"), ("x-rl-audio.pcmFormat", "96000,24")][..],
				"PCM format",
			),
			(&[("x-nv-aqos.packetDuration", "0")][..], "audio packet duration"),
			(
				&[
					("x-nv-audio.surround.enable", "1"),
					("x-nv-audio.surround.numChannels", "4"),
				][..],
				"channel count",
			),
			(
				&[
					("x-nv-audio.surround.enable", "1"),
					("x-nv-audio.surround.numChannels", "258"),
				][..],
				"channel count",
			),
		] {
			let (status, body) = announce(&server, &grant, sdp(overrides)).await;
			assert_eq!(status, 400, "{overrides:?}: {body}");
			assert!(body.contains(reason), "{overrides:?}: {body}");
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}
	/// A malformed line after the session lines made `sdp-types` panic
	/// (found by the ANNOUNCE fuzz test); it is now a 400.
	#[tokio::test]
	async fn malformed_sdp_lines_are_a_bad_request() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let server = RtspServer::for_test(manager, RtspLimits::default());
		for body in [
			"v=0\r\nbad\r\na=x:1\r\n",
			"v=0\r\ns=x\r\nab=c\r\na=x:1\r\n",
			"v=0\r\n=x\r\na=x:1\r\n",
		] {
			assert!(parse_sdp(body.as_bytes()).is_err(), "{body:?}");
			let (status, _) = announce(&server, &grant, body.to_string()).await;
			assert_eq!(status, 400, "{body:?}");
		}
		// Well-formed bodies, including blank lines, still parse.
		assert!(parse_sdp(b"v=0\r\n\r\ns=x\r\na=x:1\r\n").is_ok());
		assert!(parse_sdp(sdp(&[]).as_bytes()).is_ok());
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// Section 9 B: mutated SDP bodies (bad numbers, duplicated or cut
	/// attributes, non-UTF-8) are refused with a defined status and never
	/// panic; no session is launched, so none can be accepted.
	#[tokio::test]
	async fn mutated_announcements_are_rejected_without_panicking() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.supported_codecs = CODEC_HEVC;
		server.encryption_policy = EncryptionPolicy::new(1, 1);
		let corpus = [
			sdp(&[]),
			sdp(&[
				("x-nv-audio.surround.enable", "1"),
				("x-nv-audio.surround.numChannels", "8"),
			]),
			sdp(&[
				("x-ss-video[0].chromaSamplingType", "1"),
				("x-nv-video[0].dynamicRangeMode", "1"),
			]),
		]
		.map(String::into_bytes);
		let mut fuzz = crate::test_fuzz::Mutator::new("rtsp-announce");
		for _ in 0..crate::test_fuzz::iterations(2_000) {
			let body = fuzz.mutate(&corpus);
			let request = rtsp_types::Request::builder(Method::Announce, rtsp_types::Version::V1_0)
				.header(headers::CSEQ, "6")
				.build(body.clone());
			let status: u16 = server
				.handle_announce_request(&request, 6, &grant)
				.await
				.response
				.status()
				.into();
			// 400 invalid, 415 unsupported combination, 500 no session.
			assert!(
				matches!(status, 400 | 415 | 500),
				"{status} for {:?}",
				String::from_utf8_lossy(&body)
			);
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}
}

/// Review 2026-10-05 CFG-001: SETUP advertises configured listener ports.
/// A configuration that passes startup validation must not make it hand a
/// client port 0: either validation rejects ephemeral advertised ports or
mod audio_layout {
	use crate::rtsp::announce::negotiated_audio_layout;
	use crate::rtsp::sdp::parse_sdp;
	use crate::session::stream::audio::AudioChannels;

	fn layout(attributes: &str, requested: Option<(AudioChannels, u32)>) -> Result<(AudioChannels, u32), String> {
		let body = format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n{attributes}");
		negotiated_audio_layout(&parse_sdp(body.as_bytes()).unwrap(), requested)
	}

	/// A reconnect that switches from 5.1 to stereo announces `enable=0`.
	/// It must select stereo, not the surround layout of the live epoch
	/// or launch, or the client decodes 6-channel Opus as stereo.
	#[test]
	fn stated_stereo_overrides_the_previous_surround_layout() {
		let surround = Some((AudioChannels::Surround51, 0x3f));
		let stereo = "a=x-nv-audio.surround.numChannels:2\r\na=x-nv-audio.surround.channelMask:3\r\na=x-nv-audio.surround.enable:0\r\n";
		assert_eq!(layout(stereo, surround), Ok((AudioChannels::Stereo, 0x3)));
		let surround71 = "a=x-nv-audio.surround.numChannels:8\r\na=x-nv-audio.surround.channelMask:1599\r\na=x-nv-audio.surround.enable:1\r\n";
		assert_eq!(
			layout(surround71, Some((AudioChannels::Stereo, 0x3))),
			Ok((AudioChannels::Surround71, 1599))
		);
		assert!(layout("a=x-nv-audio.surround.numChannels:4\r\n", None).is_err());
	}

	/// Clients that state no layout keep the current launch/resume request's.
	#[test]
	fn unstated_layout_uses_the_http_request() {
		assert_eq!(
			layout("", Some((AudioChannels::Surround51, 0x3f))),
			Ok((AudioChannels::Surround51, 0x3f))
		);
		assert_eq!(layout("", None), Ok((AudioChannels::Stereo, 0x3)));
	}
}

/// SETUP reports the ports actually bound.
mod advertised_ports {
	use super::super::*;
	use crate::rtsp::capabilities::EncryptionFlags;

	#[tokio::test]
	async fn validated_configuration_never_advertises_port_zero() {
		let mut config = crate::config::Config::default();
		config.stream.video.port = 0;
		config.stream.audio.port = 0;
		config.stream.control.port = 0;
		if config.validate().is_err() {
			return;
		}
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.video_config = config.stream.video.clone();
		server.audio_config = config.stream.audio.clone();
		server.control_config = config.stream.control.clone();
		for stream in ["video", "audio", "control"] {
			let raw = normalize_request_target(
				format!(
					"SETUP streamid={stream}/0/0 RTSP/1.0\r\nCSeq: 3\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\n\r\n"
				)
				.into_bytes(),
			);
			let (rtsp_types::Message::Request(request), _) = rtsp_types::Message::<Vec<u8>>::parse(&raw).unwrap()
			else {
				panic!("SETUP fixture is a request");
			};
			let response = server.handle_setup_request(&request, 3, &grant);
			assert_eq!(response.status(), rtsp_types::StatusCode::Ok, "{stream}");
			let transport = response.header(&headers::TRANSPORT).unwrap().as_str().to_owned();
			assert_ne!(
				transport, "server_port=0",
				"review 2026-10-05 CFG-001: SETUP advertised port 0 for {stream} from a validated configuration"
			);
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// The microphone is offered as Apollo does (mono Opus rtpmap after an
	/// `m=audio` line with the port, encryption bit 8) and set up on its
	/// port; with the microphone off there is neither.
	#[tokio::test]
	async fn the_microphone_is_offered_and_set_up_only_when_on() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		let setup = |server: &RtspServer| {
			let raw = normalize_request_target(
				b"SETUP streamid=mic/0/0 RTSP/1.0\r\nCSeq: 5\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\n\r\n"
					.to_vec(),
			);
			let (rtsp_types::Message::Request(request), _) = rtsp_types::Message::<Vec<u8>>::parse(&raw).unwrap()
			else {
				panic!("SETUP fixture is a request");
			};
			server.handle_setup_request(&request, 5, &grant)
		};

		server.audio_config.microphone_port = 48123;
		let description = server.description();
		let offer = description
			.find("m=audio 48123 RTP/AVP 96\r\n")
			.expect("the port is offered");
		assert!(description[offer..].contains("a=rtpmap:96 opus/48000/1\r\n"));
		let supported = server.encryption_flags_supported(EncryptionMode::Never);
		assert_ne!(supported & EncryptionFlags::Microphone as u8, 0);
		let response = setup(&server);
		assert_eq!(response.status(), rtsp_types::StatusCode::Ok);
		assert_eq!(
			response.header(&headers::TRANSPORT).unwrap().as_str(),
			"server_port=48123"
		);

		server.audio_config.microphone = false;
		let description = server.description();
		assert!(!description.contains("m=audio") && !description.contains("opus/48000/1"));
		assert_eq!(
			server.encryption_flags_supported(EncryptionMode::Never) & EncryptionFlags::Microphone as u8,
			0
		);
		assert_eq!(setup(&server).status(), rtsp_types::StatusCode::BadRequest);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}
}

mod framing {
	use super::super::*;
	use crate::rtsp::framing::MAX_RTSP_BODY_BYTES;
	use crate::rtsp::framing::MAX_RTSP_HEADER_BYTES;
	use crate::rtsp::framing::RtspRequestError;
	use crate::rtsp::framing::RtspRequestFramer;

	const OPTIONS: &[u8] = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 1\r\n\r\n";

	fn announce(body: &str) -> Vec<u8> {
		format!(
			"ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 6\r\nContent-type: application/sdp\r\nContent-length: {}\r\n\r\n{body}",
			body.len()
		)
		.into_bytes()
	}

	#[test]
	fn frames_complete_and_fragmented_requests() {
		let mut framer = RtspRequestFramer::default();
		assert_eq!(framer.push(OPTIONS), Ok(Some(OPTIONS.to_vec())));

		// Byte-by-byte delivery, including the terminator and a multi-byte
		// UTF-8 sequence split across reads, with trailing data ignored.
		let request = announce("s=caf\u{e9}\r\na=x-nv-video[0].maxFPS:60\r\n");
		let mut stream = request.clone();
		stream.extend_from_slice(b"TRAILING");
		let mut framer = RtspRequestFramer::default();
		let mut complete = None;
		for (index, byte) in stream.iter().enumerate() {
			if let Some(framed) = framer.push(std::slice::from_ref(byte)).unwrap() {
				assert_eq!(index + 1, request.len());
				complete = Some(framed);
				break;
			}
		}
		assert_eq!(complete, Some(request));
	}

	#[test]
	fn rejects_oversized_and_invalid_requests() {
		let mut framer = RtspRequestFramer::default();
		let header = vec![b'a'; MAX_RTSP_HEADER_BYTES];
		assert_eq!(framer.push(&header), Ok(None));
		assert_eq!(framer.push(b"a"), Err(RtspRequestError::HeaderTooLarge));

		// Declared bodies are bounded before any body bytes arrive.
		let mut framer = RtspRequestFramer::default();
		let request = format!(
			"ANNOUNCE streamid=x RTSP/1.0\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
			MAX_RTSP_BODY_BYTES + 1
		);
		assert_eq!(framer.push(request.as_bytes()), Err(RtspRequestError::BodyTooLarge));

		for length in ["-1", "1x", "", "99999999999", "1, 2"] {
			let request = format!("ANNOUNCE x RTSP/1.0\r\nContent-Length: {length}\r\n\r\n");
			assert_eq!(
				RtspRequestFramer::default().push(request.as_bytes()),
				Err(RtspRequestError::InvalidContentLength),
				"{length:?}"
			);
		}
		let conflicting = b"ANNOUNCE x RTSP/1.0\r\nContent-Length: 1\r\ncontent-length: 2\r\n\r\nab";
		assert_eq!(
			RtspRequestFramer::default().push(conflicting),
			Err(RtspRequestError::InvalidContentLength)
		);
	}

	/// Section 9 B: mutated requests delivered in arbitrary reads either
	/// frame within the bounds (and then parse or fail cleanly) or are
	/// rejected; the buffer never grows past the header bound unframed.
	#[test]
	fn mutated_requests_frame_within_bounds() {
		let corpus = vec![
			OPTIONS.to_vec(),
			announce("v=0\r\ns=x\r\na=x-nv-video[0].maxFPS:60\r\n"),
			b"SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 3\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\n\r\n"
				.to_vec(),
			b"PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n".to_vec(),
			b"DESCRIBE rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 2\r\n\r\n".to_vec(),
		];
		let mut fuzz = crate::test_fuzz::Mutator::new("rtsp-framing");
		let mut framed = 0;
		for _ in 0..crate::test_fuzz::iterations(20_000) {
			let input = fuzz.mutate(&corpus);
			let mut framer = RtspRequestFramer::default();
			for chunk in fuzz.chunks(&input) {
				match framer.push(chunk) {
					Ok(Some(request)) => {
						assert!(request.len() <= MAX_RTSP_HEADER_BYTES + MAX_RTSP_BODY_BYTES);
						assert!(input.starts_with(&request));
						let request = normalize_request_target(request);
						let _ = rtsp_types::Message::<Vec<u8>>::parse(&request);
						framed += 1;
						break;
					},
					Ok(None) => {
						assert!(framer.total_length.is_some() || framer.buffer.len() <= MAX_RTSP_HEADER_BYTES)
					},
					Err(_) => break,
				}
			}
		}
		assert!(framed > 1_000, "the corpus still frames: {framed}");
	}

	#[tokio::test]
	async fn incomplete_request_is_an_error() {
		let mut partial: &[u8] = b"OPTIONS rtsp://x RTSP/1.0\r\nCSeq: 1\r\n";
		assert_eq!(read_rtsp_request(&mut partial).await, Err(RtspRequestError::Incomplete));
		let mut short_body: &[u8] = &announce("v=0\r\n")[..60];
		assert_eq!(
			read_rtsp_request(&mut short_body).await,
			Err(RtspRequestError::Incomplete)
		);
	}

	#[test]
	fn normalizes_only_moonlight_request_targets() {
		let setup = b"SETUP streamid=video/0/0 RTSP/1.0\r\nX-Note: streamid\r\n\r\n".to_vec();
		assert_eq!(
			normalize_request_target(setup),
			b"SETUP rtsp://localhost?streamid=video/0/0 RTSP/1.0\r\nX-Note: streamid\r\n\r\n"
		);
		let play = b"PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n".to_vec();
		assert_eq!(
			normalize_request_target(play),
			b"PLAY rtsp://localhost/ RTSP/1.0\r\nCSeq: 7\r\n\r\n"
		);
		let body = announce("a=streamid\r\nPLAY /\r\n");
		let normalized = normalize_request_target(body.clone());
		assert!(normalized.starts_with(b"ANNOUNCE rtsp://localhost?streamid=control/13/0 RTSP/1.0\r\n"));
		assert!(normalized.ends_with(b"a=streamid\r\nPLAY /\r\n"), "body untouched");
		assert_eq!(normalize_request_target(OPTIONS.to_vec()), OPTIONS);
		assert_eq!(
			normalize_request_target(b"\xff\xfe /x y\r\n".to_vec()),
			b"\xff\xfe /x y\r\n"
		);
	}
}

mod server {
	use crate::rtsp::framing::MAX_RTSP_HEADER_BYTES;
	use crate::session::authorization::StreamAuthorization;
	use std::time::{Duration, Instant};

	use async_shutdown::ShutdownManager;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	use tokio::net::{TcpListener, TcpSocket, TcpStream};

	use super::super::*;
	use crate::session::authorization::MediaStream;

	const LIMITS: RtspLimits = RtspLimits {
		request_timeout: Duration::from_millis(300),
		response_timeout: Duration::from_millis(300),
	};

	async fn start() -> (
		std::net::SocketAddr,
		StreamAuthorization,
		ShutdownManager<crate::ShutdownReason>,
	) {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let server = RtspServer::for_test(manager, LIMITS);
		let ingress = Ingress::new("rtsp-test", MAX_RTSP_CONNECTIONS, shutdown.clone());
		let cancel = shutdown.clone();
		tokio::spawn(async move { cancel.wrap_cancel(server.serve_listener(listener, ingress)).await });
		(address, grant, shutdown)
	}

	async fn connect_from(source: &str, server: std::net::SocketAddr) -> TcpStream {
		let socket = TcpSocket::new_v4().unwrap();
		socket.bind(format!("{source}:0").parse().unwrap()).unwrap();
		socket.connect(server).await.unwrap()
	}

	async fn exchange(source: &str, server: std::net::SocketAddr, request: &[u8]) -> String {
		let mut stream = connect_from(source, server).await;
		stream.write_all(request).await.unwrap();
		let mut response = Vec::new();
		// A refused connection may be reset because its request was never read.
		let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
			.await
			.unwrap();
		String::from_utf8(response).unwrap()
	}

	#[tokio::test]
	async fn a_failed_accept_does_not_end_the_server() {
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let listener = crate::ingress::FailsOnce::new(listener, libc::EMFILE);
		let server = RtspServer::for_test(manager, LIMITS);
		let ingress = Ingress::new("rtsp-test", MAX_RTSP_CONNECTIONS, shutdown);
		tokio::spawn(async move { server.serve_listener(listener, ingress).await });
		let options = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 1\r\n\r\n";
		let answer = exchange("127.0.0.1", address, options).await;
		assert!(answer.starts_with("RTSP/1.0 200 "), "{answer:?}");
	}

	#[tokio::test]
	async fn only_the_authorized_client_negotiates() {
		let (server, grant, shutdown) = start().await;
		let options = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 1\r\n\r\n";
		assert_eq!(exchange("127.0.0.2", server, options).await, "", "unauthorized host");
		assert!(
			exchange("127.0.0.1", server, options)
				.await
				.starts_with("RTSP/1.0 200 ")
		);

		// SETUP hands out the generation's Sunshine session identifiers.
		for (stream, header) in [
			(
				"audio",
				format!("X-SS-Ping-Payload: {}", grant.ping_payload(MediaStream::Audio)),
			),
			(
				"video",
				format!("X-SS-Ping-Payload: {}", grant.ping_payload(MediaStream::Video)),
			),
			(
				"control",
				format!("X-SS-Connect-Data: {}", grant.control_connect_data()),
			),
		] {
			let request = format!(
				"SETUP streamid={stream}/0/0 RTSP/1.0\r\nCSeq: 3\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\nIf-Modified-Since: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
			);
			let response = exchange("127.0.0.1", server, request.as_bytes()).await;
			assert!(response.starts_with("RTSP/1.0 200 "), "{response}");
			assert!(response.contains(&format!("{header}\r\n")), "{response}");
		}

		// ANNOUNCE and PLAY without an initialized session are refused rather
		// than committing anything.
		let play = b"PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n";
		assert!(exchange("127.0.0.1", server, play).await.starts_with("RTSP/1.0 500"));
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn stalled_and_oversized_requests_are_bounded() {
		let (server, _grant, shutdown) = start().await;
		// A stalled request does not delay other clients and is closed at its deadline.
		let mut stalled = connect_from("127.0.0.1", server).await;
		stalled
			.write_all(b"OPTIONS rtsp://x RTSP/1.0\r\nCSeq: 1\r\n")
			.await
			.unwrap();
		let started = Instant::now();
		let options = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 2\r\n\r\n";
		let response = exchange("127.0.0.1", server, options).await;
		assert!(response.starts_with("RTSP/1.0 200 "), "{response:?}");
		assert!(started.elapsed() < LIMITS.request_timeout);
		let mut rest = Vec::new();
		tokio::time::timeout(Duration::from_secs(2), stalled.read_to_end(&mut rest))
			.await
			.expect("stalled request is closed at its deadline")
			.unwrap();
		assert!(rest.is_empty());

		// An oversized header is rejected as soon as it exceeds the bound.
		let mut oversized = connect_from("127.0.0.1", server).await;
		let started = Instant::now();
		let _ = oversized.write_all(&vec![b'a'; MAX_RTSP_HEADER_BYTES + 4096]).await;
		let mut rest = Vec::new();
		let _ = tokio::time::timeout(Duration::from_secs(2), oversized.read_to_end(&mut rest)).await;
		assert!(started.elapsed() < LIMITS.request_timeout, "closed before the deadline");
		assert!(rest.is_empty());

		// A request delivered byte by byte is still served.
		let mut fragmented = connect_from("127.0.0.1", server).await;
		for byte in options {
			fragmented.write_all(std::slice::from_ref(byte)).await.unwrap();
		}
		let mut response = Vec::new();
		fragmented.read_to_end(&mut response).await.unwrap();
		assert!(response.starts_with(b"RTSP/1.0 200 "));
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// Section 9 B: mutated requests from the authorized client are each
	/// answered or closed within the request deadline, concurrently, and a
	/// valid request still succeeds afterwards.
	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn mutated_requests_are_answered_or_closed_in_time() {
		let (server, grant, shutdown) = start().await;
		let corpus = vec![
			b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec(),
			format!(
				"SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 3\r\nX-SS-Ping-Payload: {}\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\n\r\n",
				grant.ping_payload(MediaStream::Video)
			)
			.into_bytes(),
			b"ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 6\r\nContent-length: 12\r\n\r\nv=0\r\ns=x\r\n\r\n".to_vec(),
			b"PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n".to_vec(),
		];
		let mut fuzz = crate::test_fuzz::Mutator::new("rtsp-server");
		let deadline = LIMITS.request_timeout + LIMITS.response_timeout + Duration::from_secs(1);
		for _ in 0..crate::test_fuzz::iterations(32) {
			// Below the connection limit, so every request is admitted.
			let mut exchanges = tokio::task::JoinSet::new();
			for request in (0..8).map(|_| fuzz.mutate(&corpus)) {
				exchanges.spawn(async move {
					let mut stream = connect_from("127.0.0.1", server).await;
					let started = Instant::now();
					let _ = stream.write_all(&request).await;
					let mut response = Vec::new();
					let closed = tokio::time::timeout(deadline, stream.read_to_end(&mut response)).await;
					assert!(
						closed.is_ok(),
						"held past {deadline:?}: {:?}",
						String::from_utf8_lossy(&request)
					);
					assert!(started.elapsed() < deadline);
					assert!(
						response.is_empty() || response.starts_with(b"RTSP/"),
						"{:?}",
						String::from_utf8_lossy(&response)
					);
				});
			}
			while let Some(exchange) = exchanges.join_next().await {
				exchange.unwrap();
			}
		}
		let options = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 2\r\n\r\n";
		assert!(
			exchange("127.0.0.1", server, options)
				.await
				.starts_with("RTSP/1.0 200 ")
		);
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}
}

#[test]
fn negotiation_fixtures_and_conventional_isolation() {
	use super::*;
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=fixture\r\nt=0 0\r\n";
	for attributes in [
		include_str!("../../tests/protocol/nonary-announce.sdp"),
		// Nightjar (Android): records by feature bit, plus pacing and link
		// hints Pyroshine does not use.
		include_str!("../../tests/protocol/nightjar-announce.sdp"),
	] {
		let session = sdp_types::Session::parse(attributes.as_bytes()).unwrap();
		assert_eq!(check_pyrowave_client(VideoCodec::PyroWave, &session), Ok(()));
	}
	// Without record markers there is no PyroWave client to serve: a
	// native wire v1 (version 1 alone) included.
	for attributes in [
		"",
		"a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.dialect:native-wire-v1\r\na=x-ss-pyrowave.bitstream:186f0393\r\n",
		"a=x-ss-pyrowave.version:1\r\n",
		"a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-pyrowave.bitstream:unknown\r\n",
		"a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-video[0].pyrowaveFeatures:1\r\n",
		// Nonary's attribute decides only the colors of SDR frames, not the framing.
		"a=x-ss-video[0].pyrowaveAdaptiveFec:0\r\n",
		"a=x-ss-video[0].pyrowaveAdaptiveFec:1\r\n",
	] {
		let session = sdp_types::Session::parse(format!("{base}{attributes}").as_bytes()).unwrap();
		assert!(check_pyrowave_client(VideoCodec::PyroWave, &session).is_err());
		for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
			assert_eq!(check_pyrowave_client(codec, &session), Ok(()));
		}
	}
	assert_eq!(pyrowave_profiles(CODEC_PYROWAVE), "420-sdr8");
	assert_eq!(
		pyrowave_profiles(CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR),
		"444-sdr8 444-hdr10"
	);
}

/// Only a record client that presents by HDR mode (Nightjar: feature bit 1
/// without Nonary's adaptive attributes) gets SDR frames as SDR. Nonary builds
/// with the adaptive attributes and the conventional codecs keep every frame
/// in HDR10.
#[test]
fn only_hdr_mode_record_clients_receive_sdr_frames_as_sdr() {
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=fixture\r\nt=0 0\r\n";
	let nonary_bitrate_only =
		format!("{base}a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-video[0].pyrowaveAdaptiveBitrate:1\r\n");
	let repeated_marker = format!(
		"{base}a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-video[0].pyrowaveAdaptiveBitrate:1\r\na=x-ss-video[0].pyrowaveAdaptiveBitrate:1\r\n"
	);
	let nightjar_without_hints = format!("{base}a=x-ss-video[0].pyrowaveFeatures:1\r\n");
	for (attributes, codec, expected) in [
		(
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
			VideoCodec::PyroWave,
			true,
		),
		(nightjar_without_hints.as_str(), VideoCodec::PyroWave, true),
		(
			include_str!("../../tests/protocol/nonary-announce.sdp"),
			VideoCodec::PyroWave,
			false,
		),
		(nonary_bitrate_only.as_str(), VideoCodec::PyroWave, false),
		(repeated_marker.as_str(), VideoCodec::PyroWave, false),
		(
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
			VideoCodec::Hevc,
			false,
		),
	] {
		let session = sdp_types::Session::parse(attributes.as_bytes()).unwrap();
		check_pyrowave_client(codec, &session).unwrap();
		assert_eq!(
			negotiated_pyrowave_sdr_as_sdr(codec, &session, false),
			expected,
			"{codec:?} {attributes}"
		);
		assert_eq!(
			negotiated_pyrowave_sdr_as_sdr(codec, &session, true),
			codec == VideoCodec::PyroWave,
		);
	}
}

#[test]
fn profile_axes_follow_dynamic_range_and_chroma() {
	for (hdr, depth) in [(0, BitDepth::Eight), (1, BitDepth::Ten), (2, BitDepth::Ten)] {
		for chroma in [0, 1] {
			// A retired client's bit-depth attribute changes nothing.
			let data = format!(
				"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=x-nv-video[0].dynamicRangeMode:{hdr}\r\na=x-ss-video[0].chromaSamplingType:{chroma}\r\na=x-moonshine-video[0].bitDepth:8\r\n"
			);
			let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
			assert_eq!(
				negotiated_video_axes(&session, VideoCodec::Hevc, None, None).unwrap(),
				(
					VideoDynamicRange::try_from(hdr).unwrap(),
					VideoChromaSampling::try_from(chroma).unwrap(),
					depth
				)
			);
		}
	}
}

#[test]
fn invalid_profile_attributes_are_rejected_and_absence_defaults() {
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let session = sdp_types::Session::parse(base.as_bytes()).unwrap();
	assert_eq!(
		negotiated_video_axes(&session, VideoCodec::Hevc, None, None).unwrap(),
		(VideoDynamicRange::Sdr, VideoChromaSampling::Yuv420, BitDepth::Eight)
	);
	for (attribute, value) in [
		("x-nv-video[0].dynamicRangeMode", "3"),
		("x-ss-video[0].chromaSamplingType", "2"),
		("x-nv-video[0].dynamicRangeMode", "hdr"),
		("x-ss-video[0].chromaSamplingType", "444"),
	] {
		let data = format!("{base}a={attribute}:{value}\r\n");
		let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
		assert!(negotiated_video_axes(&session, VideoCodec::Hevc, None, None).is_err());
	}
}

/// Nightjar's 10-bit SDR: `dynamicRangeMode=1` without a bit depth, after a
/// launch or resume that said `hdrMode=0` outright. Moonlight clients send
/// `hdrMode=1` for HDR and nothing otherwise, so they keep HDR10.
#[test]
fn explicit_sdr_launch_turns_ten_bit_dynamic_range_into_sdr() {
	let data = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=x-nv-video[0].dynamicRangeMode:1\r\n";
	let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
	let axes = |codec, hdr_mode| negotiated_video_axes(&session, codec, hdr_mode, None).unwrap();
	for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
		assert_eq!(
			axes(codec, Some(false)),
			(VideoDynamicRange::Sdr, VideoChromaSampling::Yuv420, BitDepth::Ten)
		);
		for hdr_mode in [None, Some(true)] {
			assert_eq!(
				axes(codec, hdr_mode),
				(VideoDynamicRange::Hdr, VideoChromaSampling::Yuv420, BitDepth::Ten)
			);
		}
	}
	// PyroWave has no 10-bit SDR format.
	assert_eq!(
		axes(VideoCodec::PyroWave, Some(false)),
		(VideoDynamicRange::Hdr, VideoChromaSampling::Yuv420, BitDepth::Ten)
	);
}

/// Nightjar reports its wired link speed unasked; Pyroshine paces frames by it,
/// ignores what the client could not have meant, and never uses it on a wireless
/// route.
#[test]
fn client_link_speed_is_read_from_nightjars_hint() {
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let link = |extra: &str| {
		negotiated_client_link_mbps(&sdp_types::Session::parse(format!("{base}{extra}").as_bytes()).unwrap())
	};
	assert_eq!(link(""), 0);
	assert_eq!(link("a=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"), 2_500);
	assert_eq!(link("a=x-ss-video[0].pyrowaveLinkMbps:1000000\r\n"), 1_000_000);
	for ignored in [
		"a=x-ss-video[0].pyrowaveLinkMbps:0\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:-1\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:1000001\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:fast\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:1000\r\na=x-ss-video[0].pyrowaveLinkMbps:1000\r\n",
		// The retired `x-ss-pyrowave.linkMbps` is no longer read.
		"a=x-ss-pyrowave.linkMbps:2500\r\n",
	] {
		assert_eq!(link(ignored), 0, "{ignored}");
	}
	// A wireless route keeps bitrate pacing whatever speed is reported.
	for wireless in [
		"a=x-rl-video[0].clientWireless:1\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n",
		"a=x-rl-video[0].clientWireless\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n",
	] {
		assert_eq!(link(wireless), 0, "{wireless}");
	}
	assert_eq!(
		link("a=x-rl-video[0].clientWireless:0\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"),
		2_500
	);
	// The Nightjar fixture is on Wi-Fi.
	let nightjar = include_str!("../../tests/protocol/nightjar-announce.sdp");
	assert_eq!(
		negotiated_client_link_mbps(&sdp_types::Session::parse(nightjar.as_bytes()).unwrap()),
		0
	);
}

/// Nightjar also reports how large its receive buffer is.
#[test]
fn a_large_receive_buffer_is_read_from_nightjars_hint() {
	let large = |extra: &str| {
		let sdp = format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n{extra}");
		has_large_receive_buffer(&sdp_types::Session::parse(sdp.as_bytes()).unwrap())
	};
	assert!(!large(""), "unknown");
	assert!(large("a=x-rl-video[0].recvBufKiB:1024\r\n"));
	assert!(!large("a=x-rl-video[0].recvBufKiB:1023\r\n"));
	assert!(!large("a=x-rl-video[0].recvBufKiB:much\r\n"));
	assert!(!large("a=x-rl-video[0].recvBufKiB\r\n"));
}

/// The pace that Nightjar measured replaces the one from the links, unless the
/// operator wants frames spread at the bitrate.
#[test]
fn the_measured_pace_is_read_from_nightjars_hint() {
	use crate::rtsp::announce::negotiated_pace_mbps;
	let pace = |pyrowave: bool, extra: &str| {
		let sdp = format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n{extra}");
		negotiated_pace_mbps(pyrowave, &sdp_types::Session::parse(sdp.as_bytes()).unwrap())
	};
	assert_eq!(pace(true, "a=x-ss-video[0].pyrowavePaceMbps:950\r\n"), 950);
	assert_eq!(pace(false, "a=x-ss-video[0].pyrowavePaceMbps:950\r\n"), 0);
	for ignored in ["", "0", "4", "10000", "-1", "fast"] {
		assert_eq!(
			pace(true, &format!("a=x-ss-video[0].pyrowavePaceMbps:{ignored}\r\n")),
			0
		);
	}
	assert_eq!(pace(true, ""), 0);
}

/// The retired audio quality request is gone: DESCRIBE offers no level, and
/// an ANNOUNCE that still asks for one gets the configured quality.
#[tokio::test]
async fn audio_quality_is_the_hosts_setting() {
	use super::*;
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	assert!(!server.description().contains("x-moonshine-audio.quality"));
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

#[test]
fn bitrate_conversion_is_wide_and_checked() {
	for mbps in [400u64, 424, 425, 426, 500, 750, 1_000, 2_000] {
		assert_eq!(bitrate_bps_from_kbps(mbps * 1000), Some((mbps * 1_000_000) as usize));
	}
	if usize::BITS >= 64 {
		assert_eq!(bitrate_bps_from_kbps(4_294_967), Some(4_294_967_000));
		assert_eq!(bitrate_bps_from_kbps(4_294_968), Some(4_294_968_000));
	}
	let max_safe_kbps = (usize::MAX as u64) / 1000;
	assert_eq!(
		bitrate_bps_from_kbps(max_safe_kbps),
		Some((max_safe_kbps * 1000) as usize)
	);
	assert_eq!(bitrate_bps_from_kbps(max_safe_kbps + 1), None);
	assert_eq!(bitrate_bps_from_kbps(u64::MAX), None);
	assert_eq!(bitrate_bps_from_kbps(u64::MAX / 1000 + 1), None);
}

/// A client's `surroundParams` layout replaces both standard layouts of its
/// channel count in DESCRIBE, so moonlight-common-c picks it at either quality.
#[tokio::test]
async fn describe_advertises_the_clients_surround_layout() {
	use super::*;
	use crate::session::stream::audio::SurroundParams;
	fn layouts(description: &str, channels: char) -> Vec<String> {
		description
			.lines()
			.filter_map(|line| line.strip_prefix("a=fmtp:97 surround-params="))
			.filter(|value| value.starts_with(channels))
			.map(str::to_owned)
			.collect()
	}
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
	let standard = server.description_for_codecs(peer, server.supported_codecs, None, Default::default());
	// The normal-quality 5.1 entry is GFE-rotated (LFE last); high quality is uncoupled.
	assert_eq!(layouts(&standard, '6'), ["642014235", "660012345"]);

	let webos = SurroundParams::parse("642014523").ok();
	let client = server.description_for_codecs(peer, server.supported_codecs, webos, Default::default());
	// Rotated for normal quality, which moonlight-common-c undoes to [0, 1, 4, 5, 2, 3].
	assert_eq!(layouts(&client, '6'), ["642014235", "642014523"]);
	assert_eq!(layouts(&client, '2'), layouts(&standard, '2'));
	assert_eq!(layouts(&client, '8'), layouts(&standard, '8'));
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

/// 7.1.4 comes after the layouts that every client knows, normal quality first,
/// and moonlight-common-c's search for its own channel count finds what it did before.
#[tokio::test]
async fn describe_lists_seven_one_four_where_other_clients_skip_it() {
	use super::*;
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	let description = server.description();
	let found = |channels: u8| -> Vec<&str> {
		let prefix = format!("a=fmtp:97 surround-params={channels}");
		(description.split(prefix.as_str()).skip(1))
			.map(|rest| rest.lines().next().unwrap())
			.collect()
	};
	assert_eq!(found(6), ["42014235", "60012345"]);
	assert_eq!(found(8), ["5301467235", "8001234567"]);
	assert_eq!(
		found(12),
		[",8,4,0,1,2,3,4,5,6,7,8,9,10,11", ",12,0,0,1,2,3,4,5,6,7,8,9,10,11"]
	);
	assert!(description.find("surround-params=8") < description.find("surround-params=12,"));
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn qt_cursor_feature_flag_is_specific_to_opted_in_game_mode() {
	use super::*;
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	let peer = std::net::Ipv4Addr::LOCALHOST.into();
	for (game_mode, qt_cursor, flags) in [(true, true, 67), (true, false, 3), (false, true, 3)] {
		let offers = crate::extensions::SessionOffers {
			game_mode,
			qt_cursor,
			..Default::default()
		};
		let description = server.description_for_codecs(peer, server.supported_codecs, None, offers);
		assert!(description.contains(&format!("a=x-ss-general.featureFlags:{flags}\r\n")));
		assert!(!description.contains("0x5509"), "Qt uses the Sunshine feature flag");
	}
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn describe_omits_local_cursor_capabilities_when_the_client_prefers_video() {
	use super::*;
	use moonshine_management::dto::{ClientDevice, ClientFamilyPreference, ClientProfile};

	let shutdown = ShutdownManager::new();
	let manager = SessionManager::for_test(shutdown.clone());
	let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
	let server = RtspServer::for_test(manager, RtspLimits::default());
	let describe = rtsp_types::Request::builder(Method::Describe, rtsp_types::Version::V1_0).build(Vec::new());
	for (family, device, cursor_in_video, flags) in [
		(
			ClientFamilyPreference::Nightjar,
			Some(ClientDevice::Smartphone),
			true,
			3,
		),
		(ClientFamilyPreference::Auto, None, true, 3),
		(ClientFamilyPreference::Auto, None, false, 3),
		(ClientFamilyPreference::QtVPlus, Some(ClientDevice::Pc), true, 3),
		(ClientFamilyPreference::QtVPlus, Some(ClientDevice::Pc), false, 67),
	] {
		let mut options = grant.options().clone();
		options.settings.stream_profile = Some(ClientProfile {
			family,
			device,
			cursor_in_video,
			..Default::default()
		});
		let response = server
			.handle_describe_request(&describe, 2, &grant.clone().with_options(options))
			.await;
		assert_eq!(response.status(), rtsp_types::StatusCode::Ok);
		let sdp = std::str::from_utf8(response.body()).unwrap();
		assert!(
			sdp.lines()
				.any(|line| line == format!("a=x-ss-general.featureFlags:{flags}"))
		);
		let control = sdp
			.lines()
			.find_map(|line| line.strip_prefix("a=x-rl-control:"))
			.unwrap();
		for cursor_message in ["0x5540", "0x5542"] {
			assert_eq!(
				control.split(',').any(|id| id == cursor_message),
				!cursor_in_video,
				"{family:?} {device:?}"
			);
		}
		assert!(control.split(',').any(|id| id == "0x5530"));
	}
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

/// `a=x-rl-control` lists Nightjar's messages in the hex form it parses: the
/// statistics overlay's in both modes, phase lock and the pointer in Game Mode only.
#[tokio::test]
async fn describe_offers_what_needs_our_compositor_in_game_mode_only() {
	use super::*;
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
	let control = |game_mode, pause| {
		let offers = crate::extensions::SessionOffers {
			game_mode,
			cursor_in_video: false,
			qt_cursor: false,
			pause,
			launch_curtain: false,
			client_keyboard: false,
			clipboard: false,
			adaptive_bitrate: false,
		};
		server
			.description_for_codecs(peer, server.supported_codecs, None, offers)
			.lines()
			.filter_map(|line| line.strip_prefix("a=x-rl-control:").map(str::to_owned))
			.collect::<Vec<_>>()
	};
	assert_eq!(
		control(true, false),
		["0x5536,0x5537,0x553d,0x5539,0x5530,0x5540,0x5532,0x5531,0x5542"]
	);
	// Only for an application that can be paused.
	assert!(control(true, true)[0].contains("0x554b"));
	assert_eq!(control(false, false), ["0x5536,0x5537,0x553d,0x5539"]);
	// Only while the host adapts: a client then stops lowering the bitrate itself.
	let adapting = crate::extensions::SessionOffers {
		adaptive_bitrate: true,
		..Default::default()
	};
	let lines = server.description_for_codecs(peer, server.supported_codecs, None, adapting);
	assert!(
		lines.contains("a=x-rl-control:0x5536,0x5537,0x553d,0x5539,0x5547,0x5538\r\n"),
		"{lines}"
	);
	let pen = |game_mode| {
		let offers = crate::extensions::SessionOffers {
			game_mode,
			..Default::default()
		};
		crate::extensions::describe_lines(offers).contains("a=x-ss-general.penBarrelRoll:1\r\n")
	};
	assert!(pen(true) && !pen(false));
	// Only to a client whose launch asked, and where the operator turned it on.
	let asked = crate::extensions::SessionOffers {
		launch_curtain: true,
		client_keyboard: true,
		..Default::default()
	};
	assert!(crate::extensions::describe_lines(asked).contains(",0x553e,0x5548"));
	// Without a live session (as here) DESCRIBE offers it.
	assert!(server.session_manager.offers().await.game_mode);
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}
