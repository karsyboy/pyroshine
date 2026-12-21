use super::announce::bitrate_bps_from_kbps;
use super::reference_frames;
use crate::healthcheck::CODEC_PYROWAVE;
use crate::healthcheck::CODEC_PYROWAVE_444;
use crate::healthcheck::CODEC_PYROWAVE_HDR;
use crate::rtsp::announce::negotiated_audio_quality;
use crate::rtsp::announce::negotiated_client_link_mbps;
use crate::rtsp::announce::negotiated_fec_layout;
use crate::rtsp::announce::negotiated_pyrowave_dialect;
use crate::rtsp::announce::negotiated_pyrowave_sdr_as_sdr;
use crate::rtsp::announce::negotiated_video_axes;
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::video::BitDepth;
use crate::session::stream::video::VideoChromaSampling;
use crate::session::stream::video::VideoCodec;
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::pyrowave_protocol::FEC_BLOCKS_ATTRIBUTE;
use crate::session::stream::video::pyrowave_protocol::FecBlockLayout;
use crate::session::stream::video::pyrowave_protocol::LINK_MBPS_ATTRIBUTE;
use crate::session::stream::video::pyrowave_protocol::PyroWaveDialect;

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
	use crate::session::stream::video::pyrowave_protocol::ANNOUNCE_FORMAT_ATTRIBUTE;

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
		let response = server.handle_announce_request(&request, 6, grant).await;
		(
			response.status().into(),
			String::from_utf8_lossy(response.body()).into_owned(),
		)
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

	/// DESCRIBE asks PyroWave clients for upstream's `bitStreamFormat`
	/// 100; ANNOUNCE also takes older Pyrolight's 16 and the legacy 3, in
	/// either dialect, with chroma and HDR from their own attributes.
	#[tokio::test]
	async fn pyrowave_announce_accepts_upstream_fork_and_legacy_formats() {
		use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR};
		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let grant = manager.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		assert_eq!(server.description().matches(ANNOUNCE_FORMAT_ATTRIBUTE).count(), 0);
		server.supported_codecs = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
		let description = server.description();
		assert_eq!(description.matches(ANNOUNCE_FORMAT_ATTRIBUTE).count(), 1);
		assert!(description.contains("a=x-ss-pyrowave.announceFormat:100\r\n"));

		for fixture in [
			include_str!("../../tests/protocol/native-announce.sdp"),
			include_str!("../../tests/protocol/nonary-announce.sdp"),
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
		] {
			let attributes: Vec<(&str, &str)> = fixture
				.lines()
				.filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
				.collect();
			for format in ["100", "16", "3"] {
				for (chroma, range) in [("0", "0"), ("1", "0"), ("0", "1"), ("1", "1")] {
					let mut overrides = attributes.clone();
					overrides.push(("x-nv-vqos[0].bitStreamFormat", format));
					overrides.push(("x-ss-video[0].chromaSamplingType", chroma));
					overrides.push(("x-nv-video[0].dynamicRangeMode", range));
					// 500: negotiation passed and reached the test manager.
					let (status, body) = announce(&server, &grant, sdp(&overrides)).await;
					assert_eq!(status, 500, "{format} {chroma} {range}: {body}\n{fixture}");
				}
			}
			// Values upstream keeps for itself are no PyroWave.
			let mut overrides = attributes.clone();
			overrides.push(("x-nv-vqos[0].bitStreamFormat", "5"));
			assert_eq!(announce(&server, &grant, sdp(&overrides)).await.0, 400);
		}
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
			// Encrypted jumbo packets that still fit one datagram.
			&[("x-nv-video[0].packetSize", "65459")][..],
			&[("x-moonshine-audio.quality", "0")][..],
			&[("x-moonshine-audio.quality", "2")][..],
			// A newer client's higher level selects the highest known one.
			&[("x-moonshine-audio.quality", "7")][..],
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
			(&[("x-nv-aqos.packetDuration", "0")][..], "audio packet duration"),
			(&[("x-moonshine-audio.quality", "high")][..], "audio.quality"),
			(&[("x-moonshine-audio.quality", "-1")][..], "audio.quality"),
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
	for (attributes, expected) in [
		(
			include_str!("../../tests/protocol/native-announce.sdp"),
			PyroWaveDialect::NativeWireV1,
		),
		(
			include_str!("../../tests/protocol/nonary-announce.sdp"),
			PyroWaveDialect::RecordFramed,
		),
		// Nightjar (Android): records by feature bit, plus pacing and link
		// hints Pyroshine does not use.
		(
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
			PyroWaveDialect::RecordFramed,
		),
	] {
		let session = sdp_types::Session::parse(attributes.as_bytes()).unwrap();
		assert_eq!(
			negotiated_pyrowave_dialect(VideoCodec::PyroWave, &session),
			Ok(Some(expected))
		);
	}
	for attributes in [
		"",
		"a=x-ss-pyrowave.dialect:native-wire-v1\r\n",
		"a=x-ss-pyrowave.version:2\r\n",
		"a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.version:1\r\n",
		"a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.dialect:unknown\r\n",
		"a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.bitstream:unknown\r\n",
		"a=x-ss-pyrowave.version\r\n",
	] {
		let session = sdp_types::Session::parse(format!("{base}{attributes}").as_bytes()).unwrap();
		assert!(negotiated_pyrowave_dialect(VideoCodec::PyroWave, &session).is_err());
		for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
			assert_eq!(negotiated_pyrowave_dialect(codec, &session), Ok(None));
		}
	}
	assert_eq!(pyrowave_profiles(CODEC_PYROWAVE), "420-sdr8");
	assert_eq!(
		pyrowave_profiles(CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR),
		"444-sdr8 444-hdr10"
	);
}

/// Only a record client that presents by HDR mode (Nightjar: feature bit 1
/// alone) gets SDR frames as SDR. Clients that normalize zero header color
/// bits to the negotiated format keep every frame in HDR10: Pyrolight's
/// record mode (explicit dialect echo), Nonary builds with the adaptive
/// attributes, native clients and the conventional codecs.
#[test]
fn only_hdr_mode_record_clients_receive_sdr_frames_as_sdr() {
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=fixture\r\nt=0 0\r\n";
	let pyrolight_record = format!(
		"{base}a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-pyrowave.dialect:record-framed\r\na=x-ss-pyrowave.bitstream:186f0393\r\n"
	);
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
		(pyrolight_record.as_str(), VideoCodec::PyroWave, false),
		(
			include_str!("../../tests/protocol/native-announce.sdp"),
			VideoCodec::PyroWave,
			false,
		),
		(
			include_str!("../../tests/protocol/nightjar-announce.sdp"),
			VideoCodec::Hevc,
			false,
		),
	] {
		let session = sdp_types::Session::parse(attributes.as_bytes()).unwrap();
		let dialect = negotiated_pyrowave_dialect(codec, &session).unwrap();
		assert_eq!(
			negotiated_pyrowave_sdr_as_sdr(dialect, &session),
			expected,
			"{codec:?} {attributes}"
		);
	}
}

#[test]
fn profile_axes_preserve_hdr_chroma_and_explicit_sdr_depth() {
	for hdr in [0, 1] {
		for chroma in [0, 1] {
			for depth in [8, 10] {
				let data = format!(
					"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=x-nv-video[0].dynamicRangeMode:{hdr}\r\na=x-ss-video[0].chromaSamplingType:{chroma}\r\na=x-moonshine-video[0].bitDepth:{depth}\r\n"
				);
				let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
				// An explicit depth is never reinterpreted by the launch's hdrMode.
				for hdr_mode in [None, Some(false), Some(true)] {
					assert_eq!(
						negotiated_video_axes(&session, VideoCodec::Hevc, hdr_mode).unwrap(),
						(
							VideoDynamicRange::try_from(hdr).unwrap(),
							VideoChromaSampling::try_from(chroma).unwrap(),
							BitDepth::try_from(depth).unwrap()
						)
					);
				}
			}
		}
	}
}

#[test]
fn invalid_profile_attributes_are_rejected_and_absence_defaults() {
	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let session = sdp_types::Session::parse(base.as_bytes()).unwrap();
	assert_eq!(
		negotiated_video_axes(&session, VideoCodec::Hevc, None).unwrap(),
		(VideoDynamicRange::Sdr, VideoChromaSampling::Yuv420, BitDepth::Eight)
	);
	for (attribute, value) in [
		("x-nv-video[0].dynamicRangeMode", "2"),
		("x-ss-video[0].chromaSamplingType", "2"),
		("x-moonshine-video[0].bitDepth", "12"),
		("x-nv-video[0].dynamicRangeMode", "hdr"),
		("x-ss-video[0].chromaSamplingType", "444"),
		("x-moonshine-video[0].bitDepth", "ten"),
	] {
		let data = format!("{base}a={attribute}:{value}\r\n");
		let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
		assert!(negotiated_video_axes(&session, VideoCodec::Hevc, None).is_err());
	}
}

/// Nightjar's 10-bit SDR: `dynamicRangeMode=1` without a bit depth, after a
/// launch or resume that said `hdrMode=0` outright. Moonlight clients send
/// `hdrMode=1` for HDR and nothing otherwise, so they keep HDR10.
#[test]
fn explicit_sdr_launch_turns_ten_bit_dynamic_range_into_sdr() {
	let data = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=x-nv-video[0].dynamicRangeMode:1\r\n";
	let session = sdp_types::Session::parse(data.as_bytes()).unwrap();
	let axes = |codec, hdr_mode| negotiated_video_axes(&session, codec, hdr_mode).unwrap();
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

/// DESCRIBE advertises the extended FEC block layout with PyroWave; only a
/// PyroWave client that echoes it receives more than four blocks per frame.
#[tokio::test]
async fn extended_fec_blocks_are_advertised_and_require_an_echo() {
	use super::*;
	use crate::healthcheck::{CODEC_HEVC, CODEC_PYROWAVE};
	let shutdown = ShutdownManager::new();
	let mut server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	server.supported_codecs = CODEC_HEVC;
	assert!(!server.description().contains(FEC_BLOCKS_ATTRIBUTE));
	server.supported_codecs = CODEC_PYROWAVE;
	assert!(server.description().contains("a=x-ss-pyrowave.fecBlocks:16\r\n"));

	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let layout = |pyrowave: bool, extra: &str| {
		negotiated_fec_layout(
			pyrowave,
			&sdp_types::Session::parse(format!("{base}{extra}").as_bytes()).unwrap(),
		)
	};
	let native = include_str!("../../tests/protocol/native-announce.sdp");
	let native = sdp_types::Session::parse(native.as_bytes()).unwrap();
	assert_eq!(negotiated_fec_layout(true, &native), Ok(FecBlockLayout::GameStream));
	assert_eq!(layout(true, ""), Ok(FecBlockLayout::GameStream));
	assert_eq!(
		layout(true, "a=x-ss-pyrowave.fecBlocks:16\r\n"),
		Ok(FecBlockLayout::Extended)
	);
	for malformed in [
		"a=x-ss-pyrowave.fecBlocks:8\r\n",
		"a=x-ss-pyrowave.fecBlocks\r\n",
		"a=x-ss-pyrowave.fecBlocks:16\r\na=x-ss-pyrowave.fecBlocks:16\r\n",
	] {
		assert!(layout(true, malformed).is_err(), "{malformed}");
		// Conventional codecs ignore the PyroWave attribute entirely.
		assert_eq!(layout(false, malformed), Ok(FecBlockLayout::GameStream));
	}
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

/// DESCRIBE offers the client link speed with PyroWave; a PyroWave client
/// answers with its wired speed or nothing, and nothing else is accepted.
#[tokio::test]
async fn client_link_speed_is_offered_and_validated() {
	use super::*;
	use crate::healthcheck::{CODEC_HEVC, CODEC_PYROWAVE};
	let shutdown = ShutdownManager::new();
	let mut server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	server.supported_codecs = CODEC_HEVC;
	assert!(!server.description().contains(LINK_MBPS_ATTRIBUTE));
	server.supported_codecs = CODEC_PYROWAVE;
	assert!(server.description().contains("a=x-ss-pyrowave.linkMbps:1\r\n"));

	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let link = |pyrowave: bool, extra: &str| {
		negotiated_client_link_mbps(
			pyrowave,
			&sdp_types::Session::parse(format!("{base}{extra}").as_bytes()).unwrap(),
		)
	};
	let native = include_str!("../../tests/protocol/native-announce.sdp");
	let native = sdp_types::Session::parse(native.as_bytes()).unwrap();
	assert_eq!(negotiated_client_link_mbps(true, &native), Ok(0));
	assert_eq!(link(true, "a=x-ss-pyrowave.linkMbps:2500\r\n"), Ok(2_500));
	assert_eq!(link(true, "a=x-ss-pyrowave.linkMbps:1000000\r\n"), Ok(1_000_000));
	for malformed in [
		"a=x-ss-pyrowave.linkMbps:0\r\n",
		"a=x-ss-pyrowave.linkMbps:-1\r\n",
		"a=x-ss-pyrowave.linkMbps:1000001\r\n",
		"a=x-ss-pyrowave.linkMbps:fast\r\n",
		"a=x-ss-pyrowave.linkMbps\r\n",
		"a=x-ss-pyrowave.linkMbps:1000\r\na=x-ss-pyrowave.linkMbps:1000\r\n",
	] {
		assert!(link(true, malformed).is_err(), "{malformed}");
		assert_eq!(link(false, malformed), Ok(0));
	}

	// Nightjar sends its own form unasked, on every wired route of known speed.
	assert_eq!(link(true, "a=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"), Ok(2_500));
	assert_eq!(link(false, "a=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"), Ok(0));
	assert_eq!(
		link(
			true,
			"a=x-ss-pyrowave.linkMbps:2500\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"
		),
		Ok(2_500)
	);
	assert!(
		link(
			true,
			"a=x-ss-pyrowave.linkMbps:2500\r\na=x-ss-video[0].pyrowaveLinkMbps:1000\r\n"
		)
		.is_err()
	);
	// An unasked value the offer could not have produced is ignored, not refused.
	for ignored in [
		"a=x-ss-video[0].pyrowaveLinkMbps:0\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:fast\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps\r\n",
		"a=x-ss-video[0].pyrowaveLinkMbps:1000\r\na=x-ss-video[0].pyrowaveLinkMbps:1000\r\n",
	] {
		assert_eq!(link(true, ignored), Ok(0), "{ignored}");
	}
	assert_eq!(
		link(
			true,
			"a=x-ss-pyrowave.linkMbps:1000\r\na=x-ss-video[0].pyrowaveLinkMbps:fast\r\n"
		),
		Ok(1_000)
	);
	// A wireless route keeps bitrate pacing whatever speed is reported.
	for wireless in [
		"a=x-rl-video[0].clientWireless:1\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n",
		"a=x-rl-video[0].clientWireless:1\r\na=x-ss-pyrowave.linkMbps:2500\r\n",
		"a=x-rl-video[0].clientWireless\r\na=x-ss-pyrowave.linkMbps:2500\r\n",
	] {
		assert_eq!(link(true, wireless), Ok(0), "{wireless}");
	}
	assert_eq!(
		link(
			true,
			"a=x-rl-video[0].clientWireless:0\r\na=x-ss-video[0].pyrowaveLinkMbps:2500\r\n"
		),
		Ok(2_500)
	);
	shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
}

/// DESCRIBE advertises the highest audio quality level, ANNOUNCE requests a
/// level, and clients that send none get the configured default.
#[tokio::test]
async fn audio_quality_is_advertised_and_parsed() {
	use super::*;
	let shutdown = ShutdownManager::new();
	let server = RtspServer::for_test(SessionManager::for_test(shutdown.clone()), RtspLimits::default());
	assert!(server.description().contains("a=x-moonshine-audio.quality:2\r\n"));

	let base = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n";
	let parse = |extra: &str| {
		negotiated_audio_quality(&sdp_types::Session::parse(format!("{base}{extra}").as_bytes()).unwrap())
	};
	assert_eq!(parse(""), Ok(None));
	for (level, quality) in [
		("0", AudioQuality::Standard),
		("1", AudioQuality::High),
		("2", AudioQuality::Maximum),
		("3", AudioQuality::Maximum),
	] {
		assert_eq!(
			parse(&format!("a=x-moonshine-audio.quality:{level}\r\n")),
			Ok(Some(quality))
		);
	}
	for invalid in [
		"a=x-moonshine-audio.quality:max\r\n",
		"a=x-moonshine-audio.quality:\r\n",
		"a=x-moonshine-audio.quality:1\r\na=x-moonshine-audio.quality:2\r\n",
	] {
		assert!(parse(invalid).is_err(), "{invalid:?}");
	}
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
