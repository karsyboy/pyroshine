use crate::session::stream::video::pyrowave_protocol::{
	ANNOUNCE_FORMAT_ATTRIBUTE, BITSTREAM_ID, FEC_BLOCKS_ATTRIBUTE, FecBlockLayout, LINK_MBPS_ATTRIBUTE,
	LINK_MBPS_OFFER, PyroWaveDialect, record_client_follows_hdr_mode,
};
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use rtsp_types::Method;
use rtsp_types::headers;
use rtsp_types::headers::Transport;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

use crate::ShutdownReason;
use crate::healthcheck::{
	CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR, CODEC_PYROWAVE_MASK, codec_profile_labels,
	supports_video_format,
};
use crate::ingress::Ingress;
use crate::session::authorization::{ML_FF_SESSION_ID_V1, MediaStream, StreamAuthorization, canonical_ip};
use crate::session::failure::{Problem, SEE_SERVICE_LOG};
use crate::session::manager::SessionManager;
use crate::session::negotiation;
use crate::session::stream::audio::ALL_AUDIO_CONFIGS;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioConfig;
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::encryption::{EncryptionMode, EncryptionPolicy};
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::{
	BitDepth, ColorRange, NegotiatedVideoFormat, PYROWAVE_BITSTREAM_FORMAT, VideoChromaSampling, VideoCodec,
};

mod secure;

#[repr(u8)]
enum ServerCapabilities {
	PenTouchEvents = 0x01,
	ControllerTouchEvents = 0x02,
}

#[repr(u8)]
enum EncryptionFlags {
	ControlV2 = 0x01,
	Video = 0x02,
	Audio = 0x04,
	/// Apollo's microphone stream; it is always encrypted.
	Microphone = 0x08,
}

/// Concurrent RTSP connections. Moonlight sends one request per connection,
/// sequentially; the headroom only absorbs abandoned connections.
const MAX_RTSP_CONNECTIONS: usize = 16;
/// Bound for the request line and headers.
const MAX_RTSP_HEADER_BYTES: usize = 16 * 1024;
/// Bound for a request body (Moonlight's ANNOUNCE SDP is a few KiB).
const MAX_RTSP_BODY_BYTES: usize = 64 * 1024;

/// Deadlines for one RTSP connection.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RtspLimits {
	/// Time to receive the complete request after the connection is accepted.
	pub request_timeout: Duration,
	/// Time to deliver the response.
	pub response_timeout: Duration,
}

impl Default for RtspLimits {
	fn default() -> Self {
		Self {
			request_timeout: Duration::from_secs(10),
			response_timeout: Duration::from_secs(10),
		}
	}
}

#[derive(Clone)]
pub struct RtspServer {
	address: String,
	rtsp_port: u16,
	encryption_policy: EncryptionPolicy,
	video_config: VideoStreamConfig,
	audio_config: AudioStreamConfig,
	control_config: ControlStreamConfig,
	session_manager: SessionManager,
	supported_codecs: u32,
	limits: RtspLimits,
}

impl RtspServer {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		address: String,
		rtsp_port: u16,
		encryption_policy: EncryptionPolicy,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		session_manager: SessionManager,
		supported_codecs: u32,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let server = Self {
			address,
			rtsp_port,
			encryption_policy,
			video_config: video_config.clone(),
			audio_config: audio_config.clone(),
			control_config: control_config.clone(),
			session_manager,
			supported_codecs,
			limits: RtspLimits::default(),
		};

		tokio::spawn({
			let server = server.clone();
			async move {
				let ingress = Ingress::new("rtsp", MAX_RTSP_CONNECTIONS, shutdown.clone());
				let _ = shutdown
					.wrap_cancel(shutdown.wrap_trigger_shutdown(ShutdownReason::RtspShutdown, {
						let server = server.clone();
						async move {
							let ip = server
								.address
								.parse::<IpAddr>()
								.map_err(|e| tracing::error!("Failed to parse address '{}': {}", server.address, e))?;
							let socket_addr = SocketAddr::new(ip, server.rtsp_port);
							let listener = TcpListener::bind(socket_addr)
								.await
								.map_err(|e| tracing::error!("Failed to bind to address {}: {}", socket_addr, e))?;

							tracing::debug!("RTSP server listening on {}", socket_addr);
							server.serve_listener(listener, ingress).await
						}
					}))
					.await;

				tracing::debug!("RTSP server shutting down.");
			}
		});

		server
	}

	/// Server without a listener, for tests that drive [`Self::serve_listener`].
	#[cfg(test)]
	pub(crate) fn for_test(session_manager: SessionManager, limits: RtspLimits) -> Self {
		Self {
			address: "127.0.0.1".into(),
			rtsp_port: 0,
			encryption_policy: Default::default(),
			video_config: Default::default(),
			audio_config: Default::default(),
			control_config: Default::default(),
			session_manager,
			supported_codecs: 0,
			limits,
		}
	}

	/// Accept connections, each handled in its own bounded, cancellable task.
	pub(crate) async fn serve_listener(&self, listener: TcpListener, ingress: Ingress) -> Result<(), ()> {
		loop {
			let (connection, address) = listener
				.accept()
				.await
				.map_err(|e| tracing::error!("Failed to accept connection: {}", e))?;
			tracing::trace!("Accepted connection from {}", address);

			let Some(permit) = ingress.admit(address) else {
				continue;
			};
			let server = self.clone();
			permit.spawn(async move {
				let _ = server.handle_connection(connection, address).await;
			});
		}
	}

	fn capabilities(&self) -> u8 {
		ServerCapabilities::PenTouchEvents as u8 | ServerCapabilities::ControllerTouchEvents as u8
	}

	fn encryption_flags_supported(&self, mode: EncryptionMode) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8 | EncryptionFlags::Audio as u8;
		if mode != EncryptionMode::Never {
			flags |= EncryptionFlags::Video as u8;
		}
		if self.audio_config.microphone {
			flags |= EncryptionFlags::Microphone as u8;
		}
		flags
	}

	fn encryption_flags_requested(mode: EncryptionMode) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8;
		if mode == EncryptionMode::Mandatory {
			flags |= EncryptionFlags::Video as u8 | EncryptionFlags::Audio as u8;
		}
		flags
	}

	/// Description for a loopback (LAN policy) peer. Real requests use
	/// [`Self::description_for`] with the authorized peer.
	#[cfg(test)]
	fn description(&self) -> String {
		self.description_for(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
	}

	fn description_for(&self, peer: IpAddr) -> String {
		let mode = self.encryption_policy.mode_for(peer);
		// This is a very simple SDP description, the minimal that Moonlight requires.
		// TODO: Fill this based on server settings.
		// TODO: Use:
		//       "a=x-ss-general.featureFlags: <FEATURE FLAGS>"
		//       "x-nv-video[0].refPicInvalidation=1"
		//       "a=rtpmap:98 AV1/90000" (For AV1 support)
		//       "a=fmtp:97 surround-params=<SURROUND PARAMS>"
		//       "<AUDIO STREAM MAPPING>"
		let mut result = String::new();

		result.push_str(&format!("a=x-ss-general.featureFlags:{}\r\n", self.capabilities()));
		result.push_str(&format!(
			"a=x-ss-general.encryptionSupported:{}\r\n",
			self.encryption_flags_supported(mode)
		));
		result.push_str(&format!(
			"a=x-ss-general.encryptionRequested:{}\r\n",
			Self::encryption_flags_requested(mode)
		));
		result.push_str("sprop-parameter-sets=AAAAAU\r\n");
		result.push_str("a=x-nv-video[0].refPicInvalidation:1\r\n");
		result.push_str("a=rtpmap:98 AV1/90000\r\n");
		result.push_str("a=fmtp:96 packetization-mode=1\r\n");
		if self.supported_codecs & CODEC_PYROWAVE_MASK != 0 {
			result.push_str("a=x-ss-pyrowave.version:1\r\na=rtpmap:99 PYROWAVE/90000\r\n");
			result.push_str(&format!("a=x-ss-pyrowave.bitstream:{BITSTREAM_ID}\r\na=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\na=x-ss-pyrowave.profiles:{}\r\n", pyrowave_profiles(self.supported_codecs)));
			result.push_str(&format!(
				"a={ANNOUNCE_FORMAT_ATTRIBUTE}:{PYROWAVE_BITSTREAM_FORMAT}\r\n"
			));
			result.push_str(&format!(
				"a={FEC_BLOCKS_ATTRIBUTE}:{}\r\n",
				FecBlockLayout::EXTENDED_VALUE
			));
			result.push_str(&format!("a={LINK_MBPS_ATTRIBUTE}:{LINK_MBPS_OFFER}\r\n"));
		}

		// Emit surround-params for each Opus configuration.
		// Moonlight selects the appropriate config at ANNOUNCE based on channel count and quality.
		// Values are packed as single digits with no separators, matching moonlight-common-c's
		// parseOpusConfigFromParamString() which reads one digit character at a time.
		for (i, config) in ALL_AUDIO_CONFIGS.iter().enumerate() {
			// GFE advertises an incorrect mapping for normal quality surround configurations,
			// rotating LFE (index 3) to the end. Moonlight undoes this rotation after parsing.
			// We must apply the same rotation for normal quality 5.1 and 7.1 configs.
			let mut mapping = config.mapping;
			let is_normal_surround = i == 2 || i == 4; // SURROUND51 or SURROUND71
			if is_normal_surround && config.channels >= AudioChannels::Surround51 {
				mapping[3..config.channels as usize].rotate_left(1);
			}

			let mut params = format!(
				"{}{}{}",
				config.channels as usize, config.streams, config.coupled_streams
			);
			for &m in mapping.iter().take(config.channels as usize) {
				params.push_str(&format!("{}", m));
			}
			result.push_str(&format!("a=fmtp:97 surround-params={}\r\n", params));
		}
		// The highest audio quality level a client may request in ANNOUNCE.
		result.push_str(&format!(
			"a=x-moonshine-audio.quality:{}\r\n",
			AudioQuality::MAX.level()
		));
		// Apollo's microphone offer: the mono Opus rtpmap is what clients look
		// for, after the `m=audio` line naming the port. Clients without
		// microphone support ignore these lines and the encryption bit.
		if self.audio_config.microphone {
			result.push_str(&format!(
				"m=audio {} RTP/AVP 96\r\na=rtpmap:96 opus/48000/1\r\na=fmtp:96 minptime=10;useinbandfec=1\r\n",
				self.audio_config.microphone_port
			));
		}

		result
	}

	fn handle_options_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.header(headers::PUBLIC, "OPTIONS DESCRIBE SETUP PLAY")
			.build(Vec::new())
	}

	fn handle_setup_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		let transports = match request.typed_header::<rtsp_types::headers::Transports>() {
			Ok(transports) => transports,
			Err(e) => {
				tracing::warn!("Failed to parse transport information from SETUP request: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let transports = match transports {
			Some(transports) => transports,
			None => {
				tracing::warn!("No transport information in SETUP request.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		if let Some(transport) = (*transports).first() {
			match transport {
				Transport::Other(_transport) => {
					let request_uri = match request.request_uri() {
						Some(query) => query,
						None => {
							tracing::warn!("No request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					let query = match request_uri.query_pairs().next() {
						Some(query) => query,
						None => {
							tracing::warn!("No query in request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					if query.0 != "streamid" {
						tracing::warn!("Expected only one query parameter with 'streamid', but didn't find it.");
						return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
					}

					// Example query: streamid=control/13/0
					let (stream_id, port) = match query.1.split('/').next() {
						Some("video") => ("video", self.video_config.port),
						Some("audio") => ("audio", self.audio_config.port),
						Some("control") => ("control", self.control_config.port),
						Some("mic") if self.audio_config.microphone => ("mic", self.audio_config.microphone_port),
						Some(stream) => {
							tracing::warn!("Unknown stream '{stream}'");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
						None => {
							tracing::warn!("Unexpected query format for query '{}'", query.1);
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};

					tracing::debug!("Responding with server_port={port} for stream '{stream_id}'.");

					let mut response = rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
						.header(headers::CSEQ, cseq.to_string())
						.header(headers::SESSION, "MoonshineSession;timeout = 90".to_string())
						.header(headers::TRANSPORT, format!("server_port={port}"));
					// Sunshine session identifiers (`ML_FF_SESSION_ID_V1`): supporting
					// clients echo them in media PINGs and ENet connect data. Moonlight
					// matches option names case-sensitively.
					response = match stream_id {
						"audio" => response.header(PING_PAYLOAD_HEADER.clone(), grant.ping_payload(MediaStream::Audio)),
						"video" => response.header(PING_PAYLOAD_HEADER.clone(), grant.ping_payload(MediaStream::Video)),
						// The microphone flows only from the client: nothing to discover.
						"mic" => response,
						_ => response.header(CONNECT_DATA_HEADER.clone(), grant.control_connect_data().to_string()),
					};
					return response.build(Vec::new());
				},
				t => {
					tracing::warn!("Received request for unsupported transport: {:?}", t);
					return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
				},
			}
		}

		tracing::warn!("No transports found in SETUP request.");
		rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
	}

	async fn handle_describe_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		let description = self.description_for(grant.client_ip());
		tracing::debug!("SDP session data: \n{}", description.trim());
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(description.into_bytes())
	}

	/// Report a rejected negotiation to the operator. Clients show only the
	/// RTSP status (stock Moonlight: "RTSP ANNOUNCE failed: 400"); the cause
	/// reaches the web interface and the tray.
	fn report_rejection(&self, code: &'static str, message: impl Into<String>, hint: impl Into<String>) {
		self.session_manager
			.report_problem(Problem::new(code, message, Some(hint.into())));
	}

	async fn handle_announce_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		let sdp_session = match parse_sdp(request.body()) {
			Ok(sdp_session) => sdp_session,
			Err(e) => {
				tracing::warn!("Failed to parse ANNOUNCE request as SDP session: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		tracing::trace!("Received SDP session from ANNOUNCE request: {sdp_session:#?}");

		let width = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportWd") {
			Ok(width) => width,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportWd in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let height = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportHt") {
			Ok(height) => height,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportHt in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let fps = match get_sdp_attribute(&sdp_session, "x-nv-video[0].maxFPS") {
			Ok(fps) => fps,
			Err(()) => {
				tracing::warn!("Failed to parse xx-nv-video[0].maxFPS in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let requested_packet_size: usize = match get_sdp_attribute(&sdp_session, "x-nv-video[0].packetSize") {
			Ok(packet_size) => packet_size,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].packetSize in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		// The current authorized generation's address selects the policy. Reject
		// malformed or duplicate encryption attributes instead of silently falling back.
		let client_encryption_flags: u32 = match unique_sdp_attribute(&sdp_session, "x-ss-general.encryptionEnabled") {
			Ok(None) => 0,
			Ok(Some(value)) => match value.parse() {
				Ok(flags) => flags,
				Err(_) => return bad_request(cseq, request.version(), "Invalid encryption flags"),
			},
			Err(reason) => return bad_request(cseq, request.version(), reason),
		};
		let mode = self.encryption_policy.mode_for(grant.client_ip());
		let encrypt_video =
			mode != EncryptionMode::Never && client_encryption_flags & EncryptionFlags::Video as u32 != 0;
		let encrypt_audio = client_encryption_flags & EncryptionFlags::Audio as u32 != 0;
		if mode == EncryptionMode::Mandatory && !(encrypt_video && encrypt_audio) {
			self.report_rejection(
				"encryption_required",
				"The client did not negotiate mandatory audio and video encryption.",
				"Use a client that supports Sunshine encryption.",
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::Forbidden);
		}
		tracing::info!(peer = %grant.client_ip(), ?mode, encrypt_video, encrypt_audio, "Negotiated stream encryption");
		if self.audio_config.microphone && client_encryption_flags & EncryptionFlags::Microphone as u32 != 0 {
			tracing::info!("The client will send its microphone (encrypted)");
		}
		let packet_size = self
			.video_config
			.clamp_packet_size(requested_packet_size, encrypt_video);
		if packet_size != requested_packet_size {
			tracing::info!("Clamping client video packet size from {requested_packet_size} to {packet_size} bytes.");
		}
		let bitrate_kbps: u64 = match get_sdp_attribute(&sdp_session, "x-ml-video.configuredBitrateKbps") {
			Ok(bitrate) => bitrate,
			Err(()) => {
				tracing::warn!("Failed to parse x-ml-video.configuredBitrateKbps in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let bitrate = match bitrate_bps_from_kbps(bitrate_kbps) {
			Some(bitrate) => bitrate,
			None => {
				tracing::warn!(
					bitrate_kbps,
					"Configured video bitrate is outside the supported numeric range"
				);
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let minimum_fec_packets = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].fec.minRequiredFecPackets") {
			Ok(minimum_fec_packets) => minimum_fec_packets,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].fec.minRequiredFecPackets in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_qos_type: String = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].qosTrafficType") {
			Ok(video_qos_type) => video_qos_type,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].qosTrafficType in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_format: u32 = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].bitStreamFormat") {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].bitStreamFormat in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		// Which PyroWave value arrived (100, 16 or 3) shows which clients still
		// need the older ones.
		let bit_stream_format = video_format;
		let video_format = match VideoFormat::try_from(video_format) {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Invalid video format: {}", video_format);
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let pyrowave_dialect = match negotiated_pyrowave_dialect(video_format, &sdp_session) {
			Ok(dialect) => dialect,
			Err(reason) => {
				tracing::warn!(reason, "PyroWave ANNOUNCE rejected");
				self.report_rejection(
					"pyrowave_negotiation_failed",
					format!("The client's PyroWave stream request was rejected: {reason}."),
					"Update Pyrolight and Pyroshine to releases that speak the same PyroWave version.",
				);
				return rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::BadRequest)
					.header(headers::CSEQ, cseq.to_string())
					.header(headers::CONTENT_TYPE, "text/plain")
					.build(format!("PyroWave ANNOUNCE rejected: {reason}").into_bytes());
			},
		};
		let pyrowave_sdr_as_sdr = negotiated_pyrowave_sdr_as_sdr(pyrowave_dialect, &sdp_session);
		let client_link_mbps = match negotiated_client_link_mbps(pyrowave_dialect.is_some(), &sdp_session) {
			Ok(mbps) => mbps,
			Err(reason) => {
				tracing::warn!(reason, "PyroWave ANNOUNCE rejected");
				self.report_rejection(
					"pyrowave_negotiation_failed",
					format!("The client's PyroWave stream request was rejected: {reason}."),
					"Update Pyrolight and Pyroshine to releases that speak the same PyroWave version.",
				);
				return rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::BadRequest)
					.header(headers::CSEQ, cseq.to_string())
					.header(headers::CONTENT_TYPE, "text/plain")
					.build(format!("PyroWave ANNOUNCE rejected: {reason}").into_bytes());
			},
		};
		let fec_layout = match negotiated_fec_layout(pyrowave_dialect.is_some(), &sdp_session) {
			Ok(layout) => layout,
			Err(reason) => {
				tracing::warn!(reason, "PyroWave ANNOUNCE rejected");
				self.report_rejection(
					"pyrowave_negotiation_failed",
					format!("The client's PyroWave stream request was rejected: {reason}."),
					"Update Pyrolight and Pyroshine to releases that speak the same PyroWave version.",
				);
				return rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::BadRequest)
					.header(headers::CSEQ, cseq.to_string())
					.header(headers::CONTENT_TYPE, "text/plain")
					.build(format!("PyroWave ANNOUNCE rejected: {reason}").into_bytes());
			},
		};

		let requested_hdr_mode = self.session_manager.requested_hdr_mode().await;
		let (dynamic_range, chroma_sampling_type, bit_depth) =
			match negotiated_video_axes(&sdp_session, video_format, requested_hdr_mode) {
				Ok(axes) => axes,
				Err(()) => {
					tracing::warn!("Client requested malformed or unsupported video profile attributes");
					self.report_rejection(
						"video_profile_invalid",
						"The client requested a malformed or unsupported video profile (dynamic range, chroma or bit depth).",
						"Reset the client's video settings, or update the client.",
					);
					return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
				},
			};

		let max_reference_frames = reference_frames(
			get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].maxNumReferenceFrames").unwrap_or(1),
			fps,
		);
		tracing::info!("Requesting {max_reference_frames} reference frames (the encoder may hold fewer).");

		// Bit 0 selects full-range luma, the remaining bits an SDR colorspace.
		// Sunshine: `colorspace_from_client_config()`
		const CSC_COLORSPACE_REC601: u32 = 0;
		const CSC_COLORSPACE_REC709: u32 = 1;
		let encoder_csc_mode: Option<u32> = get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].encoderCscMode");
		let full_range = encoder_csc_mode.unwrap_or_default() & 0x1 != 0;

		// Only Rec.709 is encoded. Rec.601 doubles as the protocol default for
		// clients that never chose a colorspace, so it stays quiet; higher
		// values are explicit requests worth a warning.
		match encoder_csc_mode.map(|mode| mode >> 1) {
			Some(CSC_COLORSPACE_REC601) => {
				tracing::debug!("Client sent SDR colorspace Rec.601 (the protocol default), encoding Rec.709.");
			},
			Some(colorspace) if colorspace != CSC_COLORSPACE_REC709 => {
				tracing::warn!(
					"Client requested SDR colorspace {colorspace} via encoderCscMode, encoding Rec.709 instead."
				);
			},
			_ => {},
		}
		tracing::debug!(
			"Client requested {} range video.",
			if full_range { "full" } else { "limited" }
		);

		let range = if full_range {
			ColorRange::Full
		} else {
			ColorRange::Limited
		};
		let format = if dynamic_range == VideoDynamicRange::Hdr {
			let mut format = NegotiatedVideoFormat::hdr10(video_format, chroma_sampling_type, range);
			// Preserve an explicit client bit-depth choice so validation rejects a
			// contradictory 8-bit HDR request rather than silently promoting it.
			format.bit_depth = bit_depth;
			format
		} else {
			NegotiatedVideoFormat::sdr(video_format, chroma_sampling_type, bit_depth, range)
		};
		if let Err(reason) = format.validate() {
			tracing::warn!(?format, reason, "Rejecting contradictory video format request");
			self.report_rejection(
				"video_format_invalid",
				format!("The client requested a contradictory video format: {reason}."),
				"Check the client's HDR, 4:4:4 and codec settings.",
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		}
		if !supports_video_format(self.supported_codecs, format) {
			tracing::warn!(
				codec = %format.codec,
				chroma = %format.chroma,
				bit_depth = format.bit_depth.bits(),
				hdr = format.hdr,
				range = ?format.range,
				"Requested video combination was not detected on this GPU/encoder; refusing silent fallback"
			);
			let verified = codec_profile_labels(self.supported_codecs);
			self.report_rejection(
				"codec_unsupported",
				format!(
					"The client requested {}, which this GPU did not pass at startup.",
					requested_profile(format)
				),
				if verified.is_empty() {
					"No codec profile passed the startup checks; see the Diagnostics page.".to_string()
				} else {
					format!(
						"Choose a verified profile in the client: {}. Pyroshine never falls back silently.",
						verified.join(", ")
					)
				},
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::UnsupportedMediaType);
		}

		tracing::info!(
			codec = %format.codec,
			chroma = %format.chroma,
			bit_depth = format.bit_depth.bits(),
			primaries = ?format.primaries,
			transfer = ?format.transfer,
			matrix = ?format.matrix,
			range = ?format.range,
			hdr = format.hdr,
			width,
			height,
			fps,
			pyrowave_dialect = ?pyrowave_dialect,
			pyrowave_sdr_as_sdr,
			fec_max_blocks = fec_layout.max_blocks(),
			pyrowave_bitstream = BITSTREAM_ID,
			bit_stream_format,
			packet_size,
			"Selected video mode"
		);

		let mut video_stream_context = VideoStreamContext {
			pyrowave_dialect,
			pyrowave_sdr_as_sdr,
			fec_layout,
			width,
			height,
			fps,
			packet_size,
			bitrate,
			minimum_fec_packets,
			qos: video_qos_type != "0",
			format,
			max_reference_frames,
			encrypt_video,
			link_mbps: 0,
			client_link_mbps,
			pacing_link_mbps: 0,
		};
		{
			use crate::session::stream::video::transport::link_budget;
			video_stream_context.link_mbps = link_budget::host_link_mbps(grant.client_ip());
			if video_stream_context.format.codec == VideoCodec::PyroWave {
				video_stream_context.pacing_link_mbps = link_budget::pacing_link_mbps(
					self.video_config.pyrowave_pacing,
					video_stream_context.link_mbps,
					client_link_mbps,
				);
				tracing::info!(
					mode = ?self.video_config.pyrowave_pacing,
					host_link_mbps = video_stream_context.link_mbps,
					client_link_mbps,
					burst_bps = link_budget::burst_bps(video_stream_context.pacing_link_mbps),
					"PyroWave frames are {}",
					if video_stream_context.pacing_link_mbps == 0 {
						"spread across their bitrate window"
					} else {
						"sent at the wired link's burst share"
					}
				);
				if let Some(link_bitrate) = self.video_config.pyrowave_link_bitrate(&video_stream_context)
					&& link_bitrate < video_stream_context.bitrate
				{
					// The host would otherwise drop its own datagrams in front of
					// the NIC, which no FEC recovers (see link_budget).
					tracing::warn!(
						requested_bitrate_bps = video_stream_context.bitrate,
						bitrate_bps = link_bitrate,
						link_mbps = video_stream_context.link_mbps,
						fec_percentage = self.video_config.least_fec_percentage(),
						"Lowering the PyroWave bitrate to what the host's network link can send"
					);
					video_stream_context.bitrate = link_bitrate;
				}
			}
		}
		// Reject before the session manager pauses or reconfigures anything.
		if let Err(reason) = video_stream_context.validate() {
			tracing::warn!(reason, "Rejecting invalid video negotiation");
			self.report_rejection(
				"video_settings_invalid",
				format!("The client's video settings were rejected: {reason}."),
				"Change the resolution, frame rate or bitrate in the client.",
			);
			return bad_request(cseq, request.version(), &reason);
		}

		let packet_duration: u32 = match get_sdp_attribute(&sdp_session, "x-nv-aqos.packetDuration") {
			Ok(packet_duration) => packet_duration,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-aqos.packetDuration in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		// Unsupported durations used to fall back to 5 ms silently.
		if let Err(reason) = negotiation::validate_audio_packet_duration(packet_duration) {
			tracing::warn!(reason, "Rejecting invalid audio negotiation");
			self.report_rejection(
				"audio_settings_invalid",
				format!("The client's audio settings were rejected: {reason}."),
				"Reset the client's audio settings, or update the client.",
			);
			return bad_request(cseq, request.version(), &reason);
		}
		let audio_qos_type: String = match get_sdp_attribute(&sdp_session, "x-nv-aqos.qosTrafficType") {
			Ok(audio_qos_type) => audio_qos_type,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-aqos.qosTrafficType in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		let audio_quality: u8 =
			get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.AudioQuality").unwrap_or(1);
		let requested_layout = self.session_manager.requested_audio_layout().await;
		let (channels, channel_mask) = match negotiated_audio_layout(&sdp_session, requested_layout) {
			Ok(layout) => layout,
			Err(reason) => {
				tracing::warn!(reason, "Rejecting invalid audio negotiation");
				self.report_rejection(
					"audio_settings_invalid",
					format!("The client's audio settings were rejected: {reason}."),
					"Choose stereo, 5.1 or 7.1 audio in the client.",
				);
				return bad_request(cseq, request.version(), &reason);
			},
		};
		let high_quality = audio_quality != 0;
		// Pyrolight requests a bitrate level; other clients get the configured default.
		let requested_quality = match negotiated_audio_quality(&sdp_session) {
			Ok(requested) => requested,
			Err(reason) => {
				tracing::warn!(reason, "Rejecting invalid audio negotiation");
				self.report_rejection(
					"audio_settings_invalid",
					format!("The client's audio settings were rejected: {reason}."),
					"Reset the client's audio quality setting, or update the client.",
				);
				return bad_request(cseq, request.version(), reason);
			},
		};
		let mut audio_config = AudioConfig::from_channels(channels, channel_mask, high_quality)
			.with_quality(requested_quality.unwrap_or(self.audio_config.quality));
		audio_config.opus_complexity = self.audio_config.opus_complexity;
		audio_config.quality_requested = requested_quality.is_some();

		tracing::info!(
			channels = %audio_config.channels,
			channel_mask = format_args!("{:#x}", audio_config.channel_mask),
			high_quality = audio_config.high_quality,
			quality = ?audio_config.quality,
			quality_requested = audio_config.quality_requested,
			opus_complexity = audio_config.opus_complexity,
			bitrate = audio_config.stream_config.bitrate,
			packet_duration_ms = packet_duration,
			"Selected audio mode"
		);

		// Moonlight sends the bitrate the user picked so the host can fit the
		// stream's FEC and other traffic inside it, as Sunshine does. PyroWave
		// keeps the requested rate, bounded above only by the host's own link
		// (see above): the network beyond it is measured by calibration, and
		// its FEC comes from its own block layout.
		if video_stream_context.format.codec != VideoCodec::PyroWave {
			let video_bitrate = crate::session::stream::video::video_bitrate_within(
				bitrate,
				self.video_config.worst_case_fec_percentage(),
				audio_config.stream_config.bitrate as usize,
			);
			tracing::info!(
				"Encoding video at {} kb/s to keep the stream, with FEC, audio and packet overhead, within the client's {bitrate_kbps} kb/s.",
				video_bitrate / 1_000
			);
			video_stream_context.bitrate = video_bitrate;
		}

		let audio_stream_context = AudioStreamContext {
			packet_duration_ms: packet_duration,
			qos: audio_qos_type != "0",
			audio_config,
			encrypt_audio,
		};

		let client_features: u32 = get_optional_sdp_attribute(&sdp_session, "x-ml-general.featureFlags").unwrap_or(0);
		let session_id_v1 = client_features & ML_FF_SESSION_ID_V1 != 0;

		if self
			.session_manager
			.set_stream_context(grant, video_stream_context, audio_stream_context, session_id_v1)
			.await
			.is_err()
		{
			self.report_rejection(
				"stream_negotiation_failed",
				"Pyroshine could not apply the client's stream settings to the session.",
				SEE_SERVICE_LOG,
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}

	async fn handle_play_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		if self.session_manager.start_session(grant).await.is_err() {
			self.report_rejection(
				"stream_start_failed",
				"The stream could not start after the client's settings were accepted.",
				format!(
					"A common cause is HDR requested while the host cannot present HDR (see HDR on the Diagnostics \
					 page). {SEE_SERVICE_LOG}"
				),
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}

	async fn handle_connection(&self, mut connection: TcpStream, address: SocketAddr) -> Result<(), ()> {
		// Gate RTSP access and snapshot the matching key generation atomically.
		let Some((grant, rtsp_keys)) = self.session_manager.authorize_rtsp(canonical_ip(address.ip())).await else {
			tracing::warn!(
				"Rejected RTSP connection from {}: no session authorized for this client",
				address
			);
			return Ok(());
		};
		if rtsp_keys.is_none() && self.encryption_policy.mode_for(grant.client_ip()) == EncryptionMode::Mandatory {
			tracing::warn!(%address, "Rejected plaintext RTSP under mandatory encryption policy");
			return Err(());
		}
		let read = async {
			match &rtsp_keys {
				Some(keys) => secure::read(&mut connection, keys).await,
				None => read_rtsp_request(&mut connection).await,
			}
		};
		let request = match tokio::time::timeout(self.limits.request_timeout, read).await {
			Ok(Ok(request)) => request,
			Ok(Err(error)) => {
				tracing::warn!(%address, ?error, "Rejected RTSP request");
				return Err(());
			},
			Err(_) => {
				tracing::warn!(%address, "RTSP request was not received in time");
				return Err(());
			},
		};
		let request = normalize_request_target(request);

		let message = match rtsp_types::Message::parse(&request) {
			Ok((message, _consumed)) => message,
			Err(e) => {
				tracing::warn!("Failed to parse request as RTSP message: {}", e);
				return Err(());
			},
		};

		let response = match message {
			rtsp_types::Message::Request(ref request) => {
				tracing::debug!("Received RTSP {:?} request", request.method());

				let cseq: i32 = request
					.header(&headers::CSEQ)
					.ok_or_else(|| tracing::warn!("RTSP request has no CSeq header"))?
					.as_str()
					.parse()
					.map_err(|e| tracing::warn!("Failed to parse CSeq header: {}", e))?;

				match request.method() {
					Method::Announce => self.handle_announce_request(request, cseq, &grant).await,
					Method::Describe => self.handle_describe_request(request, cseq, &grant).await,
					Method::Options => self.handle_options_request(request, cseq),
					Method::Setup => self.handle_setup_request(request, cseq, &grant),
					Method::Play => self.handle_play_request(request, cseq, &grant).await,
					method => {
						tracing::warn!("Received request with unsupported method {:?}", method);
						rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
					},
				}
			},
			_ => {
				tracing::warn!("Unknown RTSP message type received");
				rtsp_response(0, rtsp_types::Version::V2_0, rtsp_types::StatusCode::BadRequest)
			},
		};

		tracing::debug!(encrypted = rtsp_keys.is_some(), "Sending RTSP response");

		let mut buffer = Vec::new();
		response
			.write(&mut buffer)
			.map_err(|e| tracing::warn!("Failed to serialize RTSP response: {}", e))?;

		if let Some(keys) = &rtsp_keys {
			buffer =
				secure::seal(&buffer, keys).map_err(|error| tracing::warn!(?error, "Failed to seal RTSP response"))?;
		}

		let respond = async {
			connection.write_all(&buffer).await?;
			// For some reason, Moonlight expects a connection per request, so we close the connection here.
			connection.shutdown().await
		};
		match tokio::time::timeout(self.limits.response_timeout, respond).await {
			Ok(Ok(())) => Ok(()),
			Ok(Err(e)) => {
				tracing::warn!("Failed to send RTSP response: {e}");
				Err(())
			},
			Err(_) => {
				tracing::warn!(%address, "RTSP response was not delivered in time");
				Err(())
			},
		}
	}
}

static PING_PAYLOAD_HEADER: std::sync::LazyLock<headers::HeaderName> =
	std::sync::LazyLock::new(|| headers::HeaderName::from_static_str("X-SS-Ping-Payload").expect("ASCII header"));
static CONNECT_DATA_HEADER: std::sync::LazyLock<headers::HeaderName> =
	std::sync::LazyLock::new(|| headers::HeaderName::from_static_str("X-SS-Connect-Data").expect("ASCII header"));

/// Why an RTSP request could not be framed.
#[derive(Debug, PartialEq, Eq)]
enum RtspRequestError {
	/// The peer closed the connection before sending a complete request.
	Incomplete,
	HeaderTooLarge,
	BodyTooLarge,
	InvalidContentLength,
	InvalidEncryptedFrame,
	AuthenticationFailed,
	Replay,
	NonceExhausted,
	Io(std::io::ErrorKind),
}

/// Incremental, bounded framing of one RTSP request (request line, headers
/// and a `Content-Length` body). Bytes are scanned once; nothing is parsed or
/// copied until the request is complete.
#[derive(Default)]
struct RtspRequestFramer {
	buffer: Vec<u8>,
	scanned: usize,
	total_length: Option<usize>,
}

impl RtspRequestFramer {
	/// Append received bytes; returns the complete request once available.
	fn push(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, RtspRequestError> {
		self.buffer.extend_from_slice(data);
		if self.total_length.is_none() {
			// Resume the terminator search across reads that split it.
			let from = self.scanned.saturating_sub(3);
			match find_subsequence(&self.buffer[from..], b"\r\n\r\n") {
				Some(position) => {
					let header_length = from + position + 4;
					if header_length > MAX_RTSP_HEADER_BYTES {
						return Err(RtspRequestError::HeaderTooLarge);
					}
					let body_length = content_length(&self.buffer[..header_length])?;
					if body_length > MAX_RTSP_BODY_BYTES {
						return Err(RtspRequestError::BodyTooLarge);
					}
					self.total_length = Some(header_length + body_length);
				},
				None if self.buffer.len() > MAX_RTSP_HEADER_BYTES => return Err(RtspRequestError::HeaderTooLarge),
				None => {
					self.scanned = self.buffer.len();
					return Ok(None);
				},
			}
		}
		match self.total_length {
			Some(total) if self.buffer.len() >= total => {
				// One request per connection; ignore anything after it.
				self.buffer.truncate(total);
				Ok(Some(std::mem::take(&mut self.buffer)))
			},
			_ => Ok(None),
		}
	}
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	haystack.windows(needle.len()).position(|window| window == needle)
}

/// Body length declared by the request headers (absent means no body).
fn content_length(head: &[u8]) -> Result<usize, RtspRequestError> {
	let mut length = None;
	for line in head.split(|&byte| byte == b'\n').skip(1) {
		let line = line.strip_suffix(b"\r").unwrap_or(line);
		let Some(colon) = line.iter().position(|&byte| byte == b':') else {
			continue;
		};
		if !line[..colon].trim_ascii().eq_ignore_ascii_case(b"content-length") {
			continue;
		}
		let value = line[colon + 1..].trim_ascii();
		if value.is_empty() || value.len() > 10 || !value.iter().all(u8::is_ascii_digit) {
			return Err(RtspRequestError::InvalidContentLength);
		}
		let value: usize = std::str::from_utf8(value)
			.ok()
			.and_then(|value| value.parse().ok())
			.ok_or(RtspRequestError::InvalidContentLength)?;
		if length.is_some_and(|length| length != value) {
			return Err(RtspRequestError::InvalidContentLength);
		}
		length = Some(value);
	}
	Ok(length.unwrap_or(0))
}

async fn read_rtsp_request<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, RtspRequestError> {
	let mut framer = RtspRequestFramer::default();
	let mut chunk = [0u8; 4096];
	loop {
		let read = reader
			.read(&mut chunk)
			.await
			.map_err(|error| RtspRequestError::Io(error.kind()))?;
		if read == 0 {
			return Err(RtspRequestError::Incomplete);
		}
		if let Some(request) = framer.push(&chunk[..read])? {
			return Ok(request);
		}
	}
}

/// Rewrite Moonlight's request targets into URIs `rtsp_types` accepts: SETUP and
/// ANNOUNCE use a bare `streamid=...` and PLAY uses `/`. Only the request line
/// is changed; headers and the SDP body are passed through untouched.
fn normalize_request_target(request: Vec<u8>) -> Vec<u8> {
	let Some(line_end) = find_subsequence(&request, b"\r\n") else {
		return request;
	};
	let Ok(line) = std::str::from_utf8(&request[..line_end]) else {
		return request;
	};
	let mut parts = line.splitn(3, ' ');
	let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next()) else {
		return request;
	};
	let target = if target.starts_with("streamid") {
		format!("rtsp://localhost?{target}")
	} else if method == "PLAY" && target.starts_with('/') {
		format!("rtsp://localhost{target}")
	} else {
		return request;
	};
	let mut normalized = format!("{method} {target} {version}").into_bytes();
	normalized.extend_from_slice(&request[line_end..]);
	normalized
}

/// A 400 response whose body tells the client which value was rejected.
/// A requested format for the operator, for example "HEVC 4:4:4 10-bit HDR".
fn requested_profile(format: crate::session::stream::video::NegotiatedVideoFormat) -> String {
	format!(
		"{} {} {}-bit{}",
		format.codec,
		format.chroma,
		format.bit_depth.bits(),
		if format.hdr { " HDR" } else { "" }
	)
}

fn bad_request(cseq: i32, version: rtsp_types::Version, reason: &str) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, rtsp_types::StatusCode::BadRequest)
		.header(headers::CSEQ, cseq.to_string())
		.header(headers::CONTENT_TYPE, "text/plain")
		.build(reason.as_bytes().to_vec())
}

fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

pub(crate) fn pyrowave_profiles(capabilities: u32) -> String {
	let mut profiles = Vec::new();
	for (bit, sdr, hdr) in [
		(CODEC_PYROWAVE, "420-sdr8", "420-hdr10"),
		(CODEC_PYROWAVE_444, "444-sdr8", "444-hdr10"),
	] {
		if capabilities & bit != 0 {
			profiles.push(sdr);
			if capabilities & CODEC_PYROWAVE_HDR != 0 {
				profiles.push(hdr);
			}
		}
	}
	profiles.join(" ")
}

fn unique_sdp_attribute<'a>(session: &'a sdp_types::Session, name: &str) -> Result<Option<&'a str>, &'static str> {
	let mut attributes = session.attributes.iter().filter(|a| a.attribute == name);
	let Some(attribute) = attributes.next() else {
		return Ok(None);
	};
	if attributes.next().is_some() {
		return Err("Duplicate protocol attribute");
	}
	let value = attribute.value.as_deref().map(str::trim).filter(|v| !v.is_empty());
	value.map(Some).ok_or("Empty protocol attribute")
}

fn negotiated_pyrowave_dialect(
	codec: VideoCodec,
	session: &sdp_types::Session,
) -> Result<Option<PyroWaveDialect>, &'static str> {
	if codec != VideoCodec::PyroWave {
		return Ok(None);
	}
	PyroWaveDialect::negotiate(
		unique_sdp_attribute(session, "x-ss-pyrowave.version")?,
		unique_sdp_attribute(session, "x-ss-pyrowave.dialect")?,
		unique_sdp_attribute(session, "x-ss-pyrowave.bitstream")?,
		unique_sdp_attribute(session, "x-ss-video[0].pyrowaveFeatures")?,
		unique_sdp_attribute(session, "x-ss-video[0].pyrowaveAdaptiveFec")?,
	)
	.map(Some)
}

/// The wired link speed a PyroWave client reported for its end (see
/// [`LINK_MBPS_ATTRIBUTE`]); 0 when it reported none. Only a value DESCRIBE
/// could have asked for is accepted: a positive Mb/s no faster than
/// 1 Tb/s, once.
fn negotiated_client_link_mbps(pyrowave: bool, session: &sdp_types::Session) -> Result<u64, &'static str> {
	if !pyrowave {
		return Ok(0);
	}
	match unique_sdp_attribute(session, LINK_MBPS_ATTRIBUTE)? {
		None => Ok(0),
		Some(value) => value
			.parse::<u64>()
			.ok()
			.filter(|mbps| (1..=1_000_000).contains(mbps))
			.ok_or("Invalid client link speed"),
	}
}

/// The FEC block layout a PyroWave client echoed (see [`FecBlockLayout`]).
fn negotiated_fec_layout(pyrowave: bool, session: &sdp_types::Session) -> Result<FecBlockLayout, &'static str> {
	if !pyrowave {
		return Ok(FecBlockLayout::GameStream);
	}
	FecBlockLayout::negotiate(true, unique_sdp_attribute(session, FEC_BLOCKS_ATTRIBUTE)?)
}

/// Whether a record-framed PyroWave client presents by the control stream's
/// HDR mode (see [`record_client_follows_hdr_mode`]). A repeated attribute
/// counts as present, which keeps the conservative HDR10 behavior.
fn negotiated_pyrowave_sdr_as_sdr(dialect: Option<PyroWaveDialect>, session: &sdp_types::Session) -> bool {
	let attribute = |name| unique_sdp_attribute(session, name).unwrap_or(Some(""));
	dialect == Some(PyroWaveDialect::RecordFramed)
		&& record_client_follows_hdr_mode(
			attribute("x-ss-pyrowave.dialect"),
			attribute("x-ss-video[0].pyrowaveAdaptiveFec"),
			attribute("x-ss-video[0].pyrowaveAdaptiveBitrate"),
		)
}

/// The channel layout an ANNOUNCE asks for.
///
/// Moonlight states its layout in `x-nv-audio.surround.numChannels` and
/// `channelMask` on every ANNOUNCE (with `enable=0` for stereo). Only a client
/// that states no channel count falls back to `requested`, the layout of the
/// current HTTP launch/resume: the live session's context holds the previous
/// epoch's layout, and reusing it on a reconnect that switched from surround
/// to stereo kept encoding surround for a stereo decoder.
fn negotiated_audio_layout(
	session: &sdp_types::Session,
	requested: Option<(AudioChannels, u32)>,
) -> Result<(AudioChannels, u32), String> {
	let mask = get_optional_sdp_attribute(session, "x-nv-audio.surround.channelMask").unwrap_or(0x3);
	match get_optional_sdp_attribute::<u32>(session, "x-nv-audio.surround.numChannels") {
		Some(count) => Ok((negotiation::audio_channels(count)?, mask)),
		None if get_optional_sdp_attribute::<u8>(session, "x-nv-audio.surround.enable").unwrap_or(0) != 0 => {
			Ok((AudioChannels::Stereo, mask))
		},
		None => Ok(requested.unwrap_or((AudioChannels::Stereo, 0x3))),
	}
}

/// The audio quality level a Pyrolight client requested, if any.
fn negotiated_audio_quality(session: &sdp_types::Session) -> Result<Option<AudioQuality>, &'static str> {
	unique_sdp_attribute(session, "x-moonshine-audio.quality")?
		.map(|value| {
			value
				.parse::<u32>()
				.map(AudioQuality::from_level)
				.map_err(|_| "invalid x-moonshine-audio.quality")
		})
		.transpose()
}

fn get_optional_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Option<F> {
	sdp_session
		.get_first_attribute_value(attribute)
		.flatten()
		.map(|s| s.trim())
		.and_then(|s| s.parse().ok())
}

// Missing legacy attributes have defaults; malformed or unknown values do not.
/// Dynamic range, chroma and bit depth of an ANNOUNCE.
///
/// `dynamicRangeMode=1` asks for HDR10 unless the launch or resume said
/// `hdrMode=0` outright: Sunshine reads the mode as 10-bit encoding and HDR as
/// a separate launch choice, and Nightjar asks for 10-bit SDR that way. Only
/// the conventional codecs encode 10-bit SDR; PyroWave's 10-bit format is HDR10.
/// An explicit `x-moonshine-video[0].bitDepth` keeps its own meaning.
fn negotiated_video_axes(
	session: &sdp_types::Session,
	codec: VideoCodec,
	requested_hdr_mode: Option<bool>,
) -> Result<(VideoDynamicRange, VideoChromaSampling, BitDepth), ()> {
	fn optional_u32(session: &sdp_types::Session, name: &str) -> Result<Option<u32>, ()> {
		unique_sdp_attribute(session, name)
			.map_err(|_| ())?
			.map(|value| value.parse().map_err(|_| ()))
			.transpose()
	}
	let dynamic = VideoDynamicRange::try_from(optional_u32(session, "x-nv-video[0].dynamicRangeMode")?.unwrap_or(0))?;
	let chroma =
		VideoChromaSampling::try_from(optional_u32(session, "x-ss-video[0].chromaSamplingType")?.unwrap_or(0))?;
	let depth = match optional_u32(session, "x-moonshine-video[0].bitDepth")? {
		Some(value) => BitDepth::try_from(value)?,
		None if dynamic == VideoDynamicRange::Hdr => {
			if requested_hdr_mode == Some(false) && codec != VideoCodec::PyroWave {
				return Ok((VideoDynamicRange::Sdr, chroma, BitDepth::Ten));
			}
			BitDepth::Ten
		},
		None => BitDepth::Eight,
	};
	Ok((dynamic, chroma, depth))
}

/// Parse an ANNOUNCE body as SDP.
///
/// `sdp-types` 0.1.8 panics on some malformed bodies: its session loop stops
/// at a line that is not `<type>=<value>` and hands the following line to the
/// media parser, which asserts it is an `m=` line. Every line is checked for
/// that form first, as the parser's own tokenizer would, so such a body is an
/// error instead.
fn parse_sdp(body: &[u8]) -> Result<sdp_types::Session, String> {
	let malformed = body
		.split(|byte| *byte == b'\n')
		.map(|line| line.strip_suffix(b"\r").unwrap_or(line))
		.position(|line| !line.is_empty() && line.iter().position(|byte| *byte == b'=') != Some(1));
	if let Some(index) = malformed {
		return Err(format!("line {} is not in <type>=<value> form", index + 1));
	}
	sdp_types::Session::parse(body).map_err(|error| error.to_string())
}

fn bitrate_bps_from_kbps(bitrate_kbps: u64) -> Option<usize> {
	bitrate_kbps
		.checked_mul(1000)
		.and_then(|bitrate| usize::try_from(bitrate).ok())
}

/// How long ago a lost frame can be and still be recovered by invalidation
/// when the host chooses the count. It has to cover the round trip, the
/// client's loss detection and the frames already in flight.
const INVALIDATION_WINDOW_MS: u32 = 150;
/// Fewest references held for invalidation, for low frame rates.
const MIN_INVALIDATION_REFERENCES: u32 = 4;
/// Most references the codecs can hold (H.264 `max_num_ref_frames`).
const MAX_REFERENCES: u32 = 16;

/// The reference frames to hold for a client's `maxNumReferenceFrames`.
///
/// moonlight-common-c sends 0, "host's choice", when its decoder supports
/// reference frame invalidation, and 1 otherwise. The encoder predicts from
/// one; the rest let invalidation reach back to a frame before the loss.
pub(crate) fn reference_frames(requested: u32, fps: u32) -> u32 {
	match requested {
		0 => fps
			.saturating_mul(INVALIDATION_WINDOW_MS)
			.div_ceil(1000)
			.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES),
		n => n,
	}
}

fn get_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Result<F, ()> {
	sdp_session
		.get_first_attribute_value(attribute)
		.ok_or_else(|| tracing::warn!("No {attribute} attribute in request"))?
		.ok_or_else(|| tracing::warn!("Attribute {attribute} has no value in request"))?
		.trim()
		.parse()
		.map_err(|_| tracing::warn!("Attribute {attribute} can't be parsed."))
}

#[cfg(test)]
mod tests {
	use super::{bitrate_bps_from_kbps, reference_frames};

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

			let nightjar: Vec<(&str, &str)> = include_str!("../tests/protocol/nightjar-announce.sdp")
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
				include_str!("../tests/protocol/native-announce.sdp"),
				include_str!("../tests/protocol/nonary-announce.sdp"),
				include_str!("../tests/protocol/nightjar-announce.sdp"),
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
		use super::super::*;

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
				b"SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 3\r\nTransport: unicast;X-GS-ClientPort=50000-50001\r\n\r\n".to_vec(),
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
				include_str!("../tests/protocol/native-announce.sdp"),
				PyroWaveDialect::NativeWireV1,
			),
			(
				include_str!("../tests/protocol/nonary-announce.sdp"),
				PyroWaveDialect::RecordFramed,
			),
			// Nightjar (Android): records by feature bit, plus pacing and link
			// hints Pyroshine does not use.
			(
				include_str!("../tests/protocol/nightjar-announce.sdp"),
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
		use super::*;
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
				include_str!("../tests/protocol/nightjar-announce.sdp"),
				VideoCodec::PyroWave,
				true,
			),
			(nightjar_without_hints.as_str(), VideoCodec::PyroWave, true),
			(
				include_str!("../tests/protocol/nonary-announce.sdp"),
				VideoCodec::PyroWave,
				false,
			),
			(nonary_bitrate_only.as_str(), VideoCodec::PyroWave, false),
			(repeated_marker.as_str(), VideoCodec::PyroWave, false),
			(pyrolight_record.as_str(), VideoCodec::PyroWave, false),
			(
				include_str!("../tests/protocol/native-announce.sdp"),
				VideoCodec::PyroWave,
				false,
			),
			(
				include_str!("../tests/protocol/nightjar-announce.sdp"),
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
		use super::*;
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
		use super::*;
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
		use super::*;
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
		let native = include_str!("../tests/protocol/native-announce.sdp");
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
		let native = include_str!("../tests/protocol/native-announce.sdp");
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
}
