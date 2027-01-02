//! OPTIONS, DESCRIBE, SETUP and PLAY.

use crate::session::authorization::{MediaStream, StreamAuthorization};
use crate::session::client_observation::{DescribeObservation, FamilyHint, RtspObservation};
use crate::session::error::{SessionError, StreamError};
use crate::session::failure::SEE_SERVICE_LOG;
use crate::session::stream::video::transport::packet_size;
use rtsp_types::headers;
use rtsp_types::headers::Transport;

use super::RtspServer;
use super::responses::rtsp_response;

static PING_PAYLOAD_HEADER: std::sync::LazyLock<headers::HeaderName> =
	std::sync::LazyLock::new(|| headers::HeaderName::from_static_str("X-SS-Ping-Payload").expect("ASCII header"));

static CONNECT_DATA_HEADER: std::sync::LazyLock<headers::HeaderName> =
	std::sync::LazyLock::new(|| headers::HeaderName::from_static_str("X-SS-Connect-Data").expect("ASCII header"));

impl RtspServer {
	pub(super) fn handle_options_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.header(headers::PUBLIC, "OPTIONS DESCRIBE SETUP PLAY")
			.build(Vec::new())
	}

	pub(super) async fn handle_describe_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		let Some(supported_codecs) = self.session_manager.codec_mask_for(grant, self.supported_codecs).await else {
			tracing::warn!("Codec capabilities are unavailable for this RTSP generation");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		};
		let surround_params = self.session_manager.requested_surround_params().await;
		let mut offers = self.session_manager.offers().await;
		offers.cursor_in_video = crate::clients::settings::cursor_in_video(&grant.options().settings);
		offers.qt_cursor =
			crate::clients::settings::qt_cursor_enabled(&grant.options().settings) && grant.browser().is_none();
		let peer = grant.client_ip();
		let mut description = self.description_for_codecs(peer, supported_codecs, surround_params, offers);
		if offers.game_mode
			&& self.packed_hdr10_plus
			&& self.packed_chroma.offers_hevc_main10(supported_codecs)
			&& self.session_manager.allows_dynamic_hdr(grant).await
		{
			let attribute = crate::session::stream::video::packed_chroma::HDR10_PLUS_DESCRIBE_ATTRIBUTE;
			description += &format!("a={attribute}:1\r\n");
		}
		if let Some(size) = packet_size::offer(peer, self.video_config.max_packet_size) {
			description += &format!("a=x-rl-max-packet-size:{size}\r\n");
		}
		tracing::debug!("SDP session data: \n{}", description.trim());
		self.session_manager
			.observe_rtsp(
				grant,
				RtspObservation::Describe(DescribeObservation {
					agent: client_product(request),
					host_codec_mask: supported_codecs,
				}),
			)
			.await;
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(description.into_bytes())
	}

	pub(super) fn handle_setup_request(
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

	pub(super) async fn handle_play_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> rtsp_types::Response<Vec<u8>> {
		if let Err(error) = self.session_manager.start_session(grant).await {
			let hint = match error {
				SessionError::Stream(StreamError::HdrMode) => {
					format!("Turn HDR off in the client, or see HDR on the Diagnostics page. {SEE_SERVICE_LOG}")
				},
				_ => SEE_SERVICE_LOG.to_string(),
			};
			self.report_rejection(
				"stream_start_failed",
				format!("The stream could not start after the client's settings were accepted: {error}."),
				hint,
			);
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}
}

pub(super) fn client_product(request: &rtsp_types::Request<Vec<u8>>) -> FamilyHint {
	request
		.header(&headers::USER_AGENT)
		.map_or(FamilyHint::Unknown, |value| FamilyHint::product(value.as_str()))
}
