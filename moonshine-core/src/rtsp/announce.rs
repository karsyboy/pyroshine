//! ANNOUNCE: validates a client's stream request and hands the negotiated
//! contexts to the session manager.

use crate::healthcheck::{codec_profile_labels, supports_video_format};
use crate::session::authorization::{ML_FF_SESSION_ID_V1, StreamAuthorization};
use crate::session::failure::SEE_SERVICE_LOG;
use crate::session::negotiation;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioConfig;
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::encryption::EncryptionMode;
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::pyrowave_protocol::{
	BITSTREAM_ID, FEC_BLOCKS_ATTRIBUTE, FecBlockLayout, LINK_MBPS_ATTRIBUTE, PyroWaveDialect,
	record_client_follows_hdr_mode,
};
use crate::session::stream::video::{BitDepth, ColorRange, NegotiatedVideoFormat, VideoChromaSampling, VideoCodec};
use rtsp_types::headers;

use super::RtspServer;
use super::capabilities::EncryptionFlags;
use super::responses::{bad_request, rtsp_response};
use super::sdp::{get_optional_sdp_attribute, get_sdp_attribute, parse_sdp, unique_sdp_attribute};

impl RtspServer {
	pub(super) async fn handle_announce_request(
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

pub(super) fn negotiated_pyrowave_dialect(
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
pub(super) fn negotiated_client_link_mbps(pyrowave: bool, session: &sdp_types::Session) -> Result<u64, &'static str> {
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
pub(super) fn negotiated_fec_layout(
	pyrowave: bool,
	session: &sdp_types::Session,
) -> Result<FecBlockLayout, &'static str> {
	if !pyrowave {
		return Ok(FecBlockLayout::GameStream);
	}
	FecBlockLayout::negotiate(true, unique_sdp_attribute(session, FEC_BLOCKS_ATTRIBUTE)?)
}

/// Whether a record-framed PyroWave client presents by the control stream's
/// HDR mode (see [`record_client_follows_hdr_mode`]). A repeated attribute
/// counts as present, which keeps the conservative HDR10 behavior.
pub(super) fn negotiated_pyrowave_sdr_as_sdr(dialect: Option<PyroWaveDialect>, session: &sdp_types::Session) -> bool {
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
pub(super) fn negotiated_audio_layout(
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
pub(super) fn negotiated_audio_quality(session: &sdp_types::Session) -> Result<Option<AudioQuality>, &'static str> {
	unique_sdp_attribute(session, "x-moonshine-audio.quality")?
		.map(|value| {
			value
				.parse::<u32>()
				.map(AudioQuality::from_level)
				.map_err(|_| "invalid x-moonshine-audio.quality")
		})
		.transpose()
}

// Missing legacy attributes have defaults; malformed or unknown values do not.
/// Dynamic range, chroma and bit depth of an ANNOUNCE.
///
/// `dynamicRangeMode=1` asks for HDR10 unless the launch or resume said
/// `hdrMode=0` outright: Sunshine reads the mode as 10-bit encoding and HDR as
/// a separate launch choice, and Nightjar asks for 10-bit SDR that way. Only
/// the conventional codecs encode 10-bit SDR; PyroWave's 10-bit format is HDR10.
/// An explicit `x-moonshine-video[0].bitDepth` keeps its own meaning.
pub(super) fn negotiated_video_axes(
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

pub(super) fn bitrate_bps_from_kbps(bitrate_kbps: u64) -> Option<usize> {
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
