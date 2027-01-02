//! ANNOUNCE: validates a client's stream request and hands the negotiated
//! contexts to the session manager.

use crate::healthcheck::{codec_profile_labels, profile_bit, supports_video_format};
use crate::session::authorization::{ML_FF_SESSION_ID_V1, StreamAuthorization};
use crate::session::client_observation::{AnnounceObservation, AnnounceOffer, Field, RtspObservation};
use crate::session::dynamic_hdr::{AcceptedAnnounce, Caps, Format as DynamicHdrFormat, Offer, Preference, Selection};
use crate::session::failure::{Problem, SEE_SERVICE_LOG};
use crate::session::negotiation;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioCodec;
use crate::session::stream::audio::AudioConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::audio::dolby::{self as dolby_audio, DOLBY_PACKET_MS, DolbyCodec, DolbyFraming};
use crate::session::stream::audio::pcm;
use crate::session::stream::cipher::{self, SessionCiphers};
use crate::session::stream::encryption::{EncryptionMode, on_local_network};
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::pyrowave_protocol::{
	BITSTREAM_ID, CLIENT_WIRELESS_ATTRIBUTE, LINK_MBPS_ATTRIBUTE, MEASURED_PACE_ATTRIBUTE, PyroWaveDialect,
	RECEIVE_BUFFER_ATTRIBUTE, check_record_client, foundation, record_client_follows_hdr_mode,
};
use crate::session::stream::video::transport::link_budget::{self, PyroWavePacing};
use crate::session::stream::video::transport::packet_size;
use crate::session::stream::video::{
	BitDepth, ColorRange, DolbyVisionProfile, NegotiatedVideoFormat, VideoChromaSampling, VideoCodec,
	video_bitrate_within,
};
use crate::session::stream::video::{VideoStreamContext, packed_chroma};
use rtsp_types::StatusCode;
use sdp_types::Session;
use sha2::{Digest, Sha256};
use std::str::FromStr;

use super::RtspServer;
use super::capabilities::EncryptionFlags;
use super::requests::client_product;
use super::responses::{Reply, rtsp_response, text_response};
use super::sdp::{get_optional_sdp_attribute, get_sdp_attribute, parse_sdp, unique_sdp_attribute};

/// Why an ANNOUNCE is refused: what the client is told, and what the operator
/// is when the client can show no more than the RTSP status.
#[derive(Debug)]
struct Refusal {
	status: StatusCode,
	send_reason_phrase: bool,
	/// Details for the client's response body or RTSP status line.
	body: Option<String>,
	problem: Option<Problem>,
}

impl Refusal {
	fn status(status: StatusCode) -> Self {
		Self {
			status,
			send_reason_phrase: false,
			body: None,
			problem: None,
		}
	}

	fn malformed() -> Self {
		Self::status(StatusCode::BadRequest)
	}

	fn with_body(mut self, body: impl Into<String>) -> Self {
		self.body = Some(body.into());
		self
	}

	fn with_problem(mut self, code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
		self.problem = Some(Problem::new(code, message, Some(hint.into())));
		self
	}

	/// The client's PyroWave framing, link speed or FEC layout is unusable.
	fn pyrowave(reason: &str) -> Self {
		tracing::warn!(reason, "PyroWave ANNOUNCE rejected");
		Self::malformed()
			.with_body(format!("PyroWave ANNOUNCE rejected: {reason}"))
			.with_problem(
				"pyrowave_negotiation_failed",
				format!("The client's PyroWave stream request was rejected: {reason}."),
				"Select a compatible PyroWave profile or use a conventional codec.",
			)
	}

	fn packed_chroma(reason: &'static str) -> Self {
		tracing::debug!(reason, "Packed full-chroma ANNOUNCE refused");
		// Nightjar retries without packing only on a 400 with this reason
		// phrase. The prose body alone does not trigger its fallback.
		Self {
			send_reason_phrase: true,
			..Self::malformed().with_body(reason)
		}
	}

	fn audio(reason: &str, hint: &str) -> Self {
		tracing::warn!(reason, "Rejecting invalid audio negotiation");
		Self::malformed().with_body(reason).with_problem(
			"audio_settings_invalid",
			format!("The client's audio settings were rejected: {reason}."),
			hint,
		)
	}
}

/// An attribute every client sends.
fn required<F: FromStr>(sdp: &Session, name: &str) -> Result<F, Refusal> {
	get_sdp_attribute(sdp, name).map_err(|reason| {
		tracing::warn!("The ANNOUNCE attribute {name} {reason}");
		Refusal::malformed()
	})
}

/// The output mode and packet size a client asks for.
struct OutputRequest {
	width: u32,
	height: u32,
	fps: u32,
	packet_size: usize,
}

impl OutputRequest {
	fn parse(sdp: &Session) -> Result<Self, Refusal> {
		Ok(Self {
			width: required(sdp, "x-nv-video[0].clientViewportWd")?,
			height: required(sdp, "x-nv-video[0].clientViewportHt")?,
			fps: required(sdp, "x-nv-video[0].maxFPS")?,
			packet_size: required(sdp, "x-nv-video[0].packetSize")?,
		})
	}
}

struct Encryption {
	ciphers: SessionCiphers,
	/// What the policy asked for.
	mode: EncryptionMode,
	video: bool,
	audio: bool,
}

/// What PyroWave clients negotiate beyond the GameStream attributes.
struct PyroWaveOptions {
	dialect: Option<PyroWaveDialect>,
	sdr_as_sdr: bool,
	measured_pace_mbps: u64,
}

impl PyroWaveOptions {
	fn parse(codec: VideoCodec, sdp: &Session, nightjar: bool) -> Result<Self, Refusal> {
		check_pyrowave_client(codec, sdp).map_err(Refusal::pyrowave)?;
		Ok(Self {
			dialect: (codec == VideoCodec::PyroWave).then_some(PyroWaveDialect::RecordFramed),
			sdr_as_sdr: negotiated_pyrowave_sdr_as_sdr(codec, sdp, nightjar),
			measured_pace_mbps: negotiated_pace_mbps(codec == VideoCodec::PyroWave, sdp),
		})
	}
}

fn observe_offer(sdp: &Session) -> AnnounceOffer {
	fn field<T: FromStr>(sdp: &Session, key: &str) -> Field<T> {
		match unique_sdp_attribute(sdp, key) {
			Ok(value) => Field::parse(value),
			Err(_) => Field::Invalid,
		}
	}
	fn dynamic_field<T: FromStr>(sdp: &Session, key: &str) -> Field<T> {
		match unique_sdp_attribute(sdp, key) {
			Ok(Some(value)) if value.bytes().all(|byte| byte.is_ascii_digit()) => Field::parse(Some(value)),
			Ok(None) => Field::Absent,
			_ => Field::Invalid,
		}
	}

	AnnounceOffer {
		dynamic_range: field(sdp, "x-nv-video[0].dynamicRangeMode"),
		bit_depth: field(sdp, "x-moonshine-video[0].bitDepth"),
		bitstream_format: field(sdp, "x-nv-vqos[0].bitStreamFormat"),
		chroma: field(sdp, "x-ss-video[0].chromaSamplingType"),
		encoder_csc: field(sdp, "x-nv-video[0].encoderCscMode"),
		feature_flags: field(sdp, "x-ml-general.featureFlags"),
		dynamic_hdr_caps: dynamic_field(sdp, "x-ss-video[0].dynamicHdrCaps"),
		dynamic_hdr_preference: dynamic_field(sdp, "x-ss-video[0].dynamicHdrPreference"),
		direct_surface: dynamic_field(sdp, "x-ss-video[0].dolbyVisionDirectSurface"),
	}
}

fn dynamic_hdr_offer(offer: AnnounceOffer) -> Result<Option<Offer>, Refusal> {
	let caps = match offer.dynamic_hdr_caps {
		Field::Absent => None,
		Field::Value(bits) => Some(Caps::from_wire(bits)),
		Field::Invalid => return Err(Refusal::malformed().with_body("Invalid dynamicHdrCaps")),
	};
	let preference = match offer.dynamic_hdr_preference {
		Field::Absent | Field::Value(0) => Preference::Auto,
		Field::Value(1) => Preference::DolbyVision,
		Field::Value(2) => Preference::Hdr10Plus,
		Field::Value(3) => Preference::Base,
		_ => return Err(Refusal::malformed().with_body("Invalid dynamicHdrPreference")),
	};
	let direct_surface = match offer.direct_surface {
		Field::Absent | Field::Value(0) => false,
		Field::Value(1) => true,
		_ => return Err(Refusal::malformed().with_body("Invalid dolbyVisionDirectSurface")),
	};
	let reported =
		caps.is_some() || offer.dynamic_hdr_preference != Field::Absent || offer.direct_surface != Field::Absent;
	Ok(reported.then_some(Offer {
		caps,
		preference,
		direct_surface,
	}))
}

fn announce_response(cseq: i32, version: rtsp_types::Version, selection: Option<Selection>) -> Reply {
	use rtsp_types::headers;

	let Some(selection) = selection else {
		return rtsp_response(cseq, version, StatusCode::Ok).into();
	};
	let header = headers::HeaderName::from_static_str("X-SS-Dynamic-HDR").expect("ASCII header");
	let response = rtsp_types::Response::builder(version, StatusCode::Ok)
		.header(headers::CSEQ, cseq.to_string())
		.header(header, (selection.format as u8).to_string())
		.build(Vec::new());
	Reply::dynamic_hdr(response, selection.fallback)
}

impl RtspServer {
	fn dynamic_hdr_caps(&self, format: NegotiatedVideoFormat) -> Caps {
		if !profile_bit(format).is_some_and(|bit| self.dynamic_hdr_profiles & bit != 0) {
			return Caps::default();
		}
		if self.dolby_vision {
			match DolbyVisionProfile::for_base(format) {
				Some(DolbyVisionProfile::Pq) => return Caps::HDR10_PLUS_WITH_DOLBY_VISION81,
				Some(DolbyVisionProfile::Hlg) => return Caps::DOLBY_VISION84,
				None => {},
			}
		}
		if VideoStreamContext::hdr10_plus_base(format) {
			Caps::HDR10_PLUS
		} else {
			Caps::default()
		}
	}

	pub(super) async fn handle_announce_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		grant: &StreamAuthorization,
	) -> Reply {
		let mut offer = None;
		let result = match parse_sdp(request.body()) {
			Ok(sdp) => {
				let observed = observe_offer(&sdp);
				offer = Some(observed);
				self.announce(&sdp, observed, request.body(), grant).await
			},
			Err(_) => {
				tracing::warn!("Failed to parse ANNOUNCE request as SDP session");
				Err(Refusal::malformed())
			},
		};
		self.session_manager
			.observe_rtsp(
				grant,
				RtspObservation::Announce(AnnounceObservation {
					agent: client_product(request),
					offer,
					accepted: result.as_ref().ok().map(|(format, _)| *format),
					dynamic_hdr: result.as_ref().ok().and_then(|(_, selection)| *selection),
				}),
			)
			.await;
		match result {
			Ok((_, selection)) => announce_response(cseq, request.version(), selection),
			Err(Refusal {
				status,
				send_reason_phrase,
				body,
				problem,
			}) => {
				if let Some(problem) = problem {
					self.session_manager.report_problem(problem);
				}
				match (send_reason_phrase, body) {
					(true, Some(reason)) => rtsp_types::Response::builder(request.version(), status)
						.header(rtsp_types::headers::CSEQ, cseq.to_string())
						.reason_phrase(reason)
						.build(Vec::new()),
					(false, Some(body)) => text_response(cseq, request.version(), status, &body),
					(_, None) => rtsp_response(cseq, request.version(), status),
				}
				.into()
			},
		}
	}

	/// Negotiate the streams a client announces and hand them to the session
	/// manager. Nothing in the session changes before every value is accepted.
	async fn announce(
		&self,
		sdp: &Session,
		observed: AnnounceOffer,
		body: &[u8],
		grant: &StreamAuthorization,
	) -> Result<(NegotiatedVideoFormat, Option<Selection>), Refusal> {
		let packed_chroma = requested_packing(sdp)?;
		let dynamic = if !packed_chroma
			&& (observed.dynamic_hdr_caps != Field::Absent
				|| observed.dynamic_hdr_preference != Field::Absent
				|| observed.direct_surface != Field::Absent)
			&& self.session_manager.allows_dynamic_hdr(grant).await
		{
			dynamic_hdr_offer(observed)?.map(|offer| (offer, Sha256::digest(body).into()))
		} else {
			None
		};
		if let Some((_, body)) = dynamic
			&& let Some(accepted) = self.session_manager.cached_announce(grant, body).await
		{
			return Ok((accepted.base, Some(accepted.selection)));
		}
		let output = OutputRequest::parse(sdp)?;
		let encryption = self.negotiate_encryption(sdp, grant)?;
		let mut video = self
			.negotiate_video(sdp, &output, &encryption, grant, packed_chroma)
			.await?;
		let audio = self.negotiate_audio(sdp, &encryption, grant).await?;
		self.fit_conventional_bitrate(&mut video, &audio);

		let client_features: u32 = get_optional_sdp_attribute(sdp, "x-ml-general.featureFlags").unwrap_or(0);
		let session_id_v1 = client_features & ML_FF_SESSION_ID_V1 != 0;
		let ciphers = encryption.ciphers;
		if !self.session_manager.choose_ciphers(grant, ciphers).await {
			tracing::warn!(?ciphers, "The client changed its ciphers after choosing them");
			return Err(Refusal::malformed().with_body("The session cipher was already chosen"));
		}
		let format = video.format;
		let candidate = dynamic.map(|(offer, body)| AcceptedAnnounce {
			body,
			peer: grant.client_ip(),
			base: format,
			selection: offer.select(format.into(), self.dynamic_hdr_caps(format)),
		});
		let dynamic_format = candidate.map_or(DynamicHdrFormat::Base, |candidate| candidate.selection.format);
		video.hdr10_plus |= dynamic_format == DynamicHdrFormat::Hdr10Plus;
		video.dolby_vision = match dynamic_format {
			DynamicHdrFormat::DolbyVision81 => Some(DolbyVisionProfile::Pq),
			DynamicHdrFormat::DolbyVision84 => Some(DolbyVisionProfile::Hlg),
			_ => None,
		};
		let accepted = self
			.session_manager
			.commit_announce(grant, video, audio, session_id_v1, candidate)
			.await
			.map_err(|error| {
				Refusal::status(StatusCode::InternalServerError).with_problem(
					"stream_negotiation_failed",
					format!("Pyroshine could not apply the client's stream settings to the session: {error}."),
					SEE_SERVICE_LOG,
				)
			})?;
		self.session_manager
			.record_encryption_mode(grant, encryption.mode)
			.await;
		Ok(accepted.map_or((format, None), |accepted| (accepted.base, Some(accepted.selection))))
	}

	/// The video stream that [`Self::announce`] would negotiate.
	#[cfg(test)]
	pub(super) async fn video_for_test(&self, body: &str, grant: &StreamAuthorization) -> VideoStreamContext {
		let sdp = parse_sdp(body.as_bytes()).unwrap();
		let output = OutputRequest::parse(&sdp).ok().unwrap();
		let encryption = self.negotiate_encryption(&sdp, grant).ok().unwrap();
		let packed_chroma = requested_packing(&sdp).ok().unwrap();
		self.negotiate_video(&sdp, &output, &encryption, grant, packed_chroma)
			.await
			.ok()
			.unwrap()
	}

	/// The current authorized generation's address selects the policy. Malformed
	/// or duplicate encryption attributes are refused instead of silently
	/// falling back.
	fn negotiate_encryption(&self, sdp: &Session, grant: &StreamAuthorization) -> Result<Encryption, Refusal> {
		let flags: u32 = match unique_sdp_attribute(sdp, "x-ss-general.encryptionEnabled") {
			Ok(None) => 0,
			Ok(Some(value)) => value
				.parse()
				.map_err(|_| Refusal::malformed().with_body("Invalid encryption flags"))?,
			Err(reason) => return Err(Refusal::malformed().with_body(reason)),
		};
		let requested = |flag: EncryptionFlags| flags & flag as u32 != 0;
		let mode = self.encryption_policy.mode_for(grant.client_ip());
		let ciphers = unique_sdp_attribute(sdp, cipher::CHOICE_ATTRIBUTE)
			.and_then(|choice| {
				let audio_aead = unique_sdp_attribute(sdp, cipher::AUDIO_AEAD_ATTRIBUTE)?;
				SessionCiphers::negotiate(choice, audio_aead)
			})
			.map_err(|reason| {
				tracing::warn!(reason, "Rejecting the client's session cipher");
				Refusal::malformed().with_body(reason)
			})?;
		let encryption = Encryption {
			ciphers,
			mode,
			video: mode != EncryptionMode::Never && requested(EncryptionFlags::Video),
			audio: requested(EncryptionFlags::Audio),
		};
		if mode == EncryptionMode::Mandatory && !(encryption.video && encryption.audio) {
			return Err(Refusal::status(StatusCode::Forbidden).with_problem(
				"encryption_required",
				"The client did not negotiate mandatory audio and video encryption.",
				"Use a client that supports Sunshine encryption.",
			));
		}
		tracing::info!(
			peer = %grant.client_ip(),
			?mode,
			encrypt_video = encryption.video,
			encrypt_audio = encryption.audio,
			cipher = ?ciphers.stream,
			audio_aead = ciphers.audio_aead,
			"Negotiated stream encryption"
		);
		if self.audio_config.microphone && requested(EncryptionFlags::Microphone) {
			tracing::info!("The client will send its microphone (encrypted)");
		}
		Ok(encryption)
	}

	async fn negotiate_video(
		&self,
		sdp: &Session,
		output: &OutputRequest,
		encryption: &Encryption,
		grant: &StreamAuthorization,
		packed_chroma: bool,
	) -> Result<VideoStreamContext, Refusal> {
		let packet_size = packet_size::admit(output.packet_size, encryption.video, grant.client_ip());
		let packet_size = self.video_config.clamp_packet_size(packet_size, encryption.video);
		if packet_size != output.packet_size {
			tracing::info!(
				"Clamping client video packet size from {} to {packet_size} bytes.",
				output.packet_size
			);
		}
		let bitrate_kbps: u64 = required(sdp, "x-ml-video.configuredBitrateKbps")?;
		let bitrate = bitrate_bps_from_kbps(bitrate_kbps).ok_or_else(|| {
			tracing::warn!(
				bitrate_kbps,
				"Configured video bitrate is outside the supported numeric range"
			);
			Refusal::malformed()
		})?;
		let settings = &grant.options().settings;
		let requested = bitrate;
		let bitrate = crate::clients::settings::within_limit(settings, requested);
		if bitrate < requested {
			tracing::info!(
				requested_bitrate_bps = requested,
				bitrate_bps = bitrate,
				"Lowering the bitrate to this client's limit"
			);
		}
		let minimum_fec_packets = required(sdp, "x-nv-vqos[0].fec.minRequiredFecPackets")?;
		let qos_type: String = required(sdp, "x-nv-vqos[0].qosTrafficType")?;
		// PyroWave is 3 (`PYROWAVE_BITSTREAM_FORMAT`). The values that other forks
		// sent for it, 16 and 100, are refused like any unknown one.
		let bit_stream_format: u32 = required(sdp, "x-nv-vqos[0].bitStreamFormat")?;
		let foundation = bit_stream_format == foundation::FORMAT;
		let codec = if foundation {
			VideoCodec::PyroWave
		} else {
			VideoFormat::try_from(bit_stream_format).map_err(|()| {
				tracing::warn!("Invalid video format: {bit_stream_format}");
				Refusal::malformed()
			})?
		};
		let (mut pyrowave, packet_size, foundation_offer) = if foundation {
			let mut offer = [None; 5];
			for (field, name) in offer.iter_mut().zip(foundation::CLIENT_FIELDS) {
				*field = unique_sdp_attribute(sdp, name).map_err(Refusal::pyrowave)?;
			}
			let offer = foundation::negotiate(offer).map_err(Refusal::pyrowave)?;
			(
				PyroWaveOptions {
					dialect: Some(PyroWaveDialect::Foundation),
					sdr_as_sdr: false,
					measured_pace_mbps: 0,
				},
				crate::session::stream::video::transport::limit_foundation_packet_size(
					packet_size,
					offer.max_packet_size,
				),
				Some(offer),
			)
		} else {
			let nightjar =
				grant.options().settings.stream_profile.is_some_and(|profile| {
					profile.family == moonshine_management::dto::ClientFamilyPreference::Nightjar
				});
			(PyroWaveOptions::parse(codec, sdp, nightjar)?, packet_size, None)
		};
		let hdr_request = self
			.session_manager
			.requested_hdr(grant)
			.await
			.ok_or_else(Refusal::malformed)?;
		let axes =
			negotiated_video_axes(sdp, codec, hdr_request.hdr, pyrowave.dialect).map_err(|error| match error {
				VideoAxesError::HlgUnavailable => hlg_unavailable(),
				VideoAxesError::Invalid => {
					tracing::warn!("Client requested malformed or unsupported video profile attributes");
					Refusal::malformed().with_problem(
						"video_profile_invalid",
						"The client requested a malformed or unsupported video profile (dynamic range or chroma).",
						"Reset the client's video settings, or update the client.",
					)
				},
			})?;
		// Record HLG is static, even for clients that use the control HDR mode
		// to switch between PQ and SDR in their ordinary HDR sessions.
		if axes.0 == VideoDynamicRange::Hlg {
			pyrowave.sdr_as_sdr = false;
		}
		let max_reference_frames = reference_frames(
			get_optional_sdp_attribute(sdp, "x-nv-video[0].maxNumReferenceFrames").unwrap_or(1),
			output.fps,
		);
		tracing::info!("Requesting {max_reference_frames} reference frames (the encoder may hold fewer).");
		let supported_codecs = self
			.session_manager
			.codec_mask_for(grant, self.supported_codecs)
			.await
			.ok_or_else(Refusal::malformed)?;
		let color = requested_color(sdp, axes.0, foundation)?;
		if let Some(offer) = foundation_offer {
			if !hdr_request.game_mode || (axes.0 != VideoDynamicRange::Sdr && hdr_request.hdr == Some(false)) {
				return Err(Refusal::pyrowave(
					"Foundation PyroWave requires Game Mode and matching HDR settings",
				));
			}
			if !offer.supports(axes.0, color.range) {
				return Err(Refusal::pyrowave(
					"Missing Foundation PyroWave capability for the selected signal or range",
				));
			}
		}
		let mut format = if packed_chroma {
			let result = Self::supported_format(supported_codecs, codec, axes, color);
			let Ok(format) = result else {
				return Err(Refusal::packed_chroma("Packed full-chroma carrier is unavailable"));
			};
			if !hdr_request.game_mode
				|| axes.0 == VideoDynamicRange::Hlg
				|| axes.1 != VideoChromaSampling::Yuv420
				|| !self.packed_chroma.permits(codec, axes.2, output.width, output.height)
			{
				return Err(Refusal::packed_chroma(
					"Packed full chroma is unavailable for this mode or size",
				));
			}
			format
		} else {
			if axes.0 == VideoDynamicRange::Hlg && !hdr_request.game_mode {
				return Err(hlg_unavailable());
			}
			Self::supported_format(supported_codecs, codec, axes, color)?
		};

		if foundation && axes.0 == VideoDynamicRange::Sdr {
			format.transfer = crate::session::stream::video::TransferFunction::Bt709;
			if !supports_video_format(supported_codecs, format) {
				return Err(Refusal::status(StatusCode::UnsupportedMediaType)
					.with_body("Foundation SDR requires the BT.709 output of PyroWave 1.1.1"));
			}
		}

		let hdr10_plus = packed_chroma
			&& self.packed_hdr10_plus
			&& packed_chroma::hdr10_plus_base(format)
			&& matches!(
				unique_sdp_attribute(sdp, packed_chroma::HDR10_PLUS_ANNOUNCE_ATTRIBUTE),
				Ok(Some("1"))
			)
			&& self.session_manager.allows_dynamic_hdr(grant).await;

		tracing::info!(
			codec = %format.codec,
			chroma = %format.chroma,
			packed_chroma,
			hdr10_plus,
			bit_depth = format.bit_depth.bits(),
			primaries = ?format.primaries,
			transfer = ?format.transfer,
			matrix = format.matrix.label(),
			sdr_matrix = format.sdr_matrix.label(),
			range = ?format.range,
			hdr = format.hdr,
			width = output.width,
			height = output.height,
			fps = output.fps,
			pyrowave_sdr_as_sdr = pyrowave.sdr_as_sdr,
			pyrowave_bitstream = BITSTREAM_ID,
			bit_stream_format,
			packet_size,
			"Selected video mode"
		);
		let route = (self.route_to)(grant.client_ip());
		let mut video = VideoStreamContext {
			packed_chroma,
			hdr10_plus,
			dolby_vision: None,
			pyrowave_sdr_as_sdr: pyrowave.sdr_as_sdr,
			pyrowave_dialect: pyrowave.dialect,
			width: output.width,
			height: output.height,
			fps: output.fps,
			packet_size,
			bitrate,
			minimum_fec_packets: if foundation { 0 } else { minimum_fec_packets },
			fec_choice: grant.options().fec,
			qos: qos_type != "0",
			format,
			output_luminance: hdr_request.luminance.filter(|_| format.hdr),
			auto_hdr_permission: hdr_request.auto_hdr_permission,
			max_reference_frames,
			acknowledged_references: grant.options().acknowledges_frames,
			adaptive_bitrate: settings.adaptive_bitrate.unwrap_or(self.video_config.adaptive_bitrate),
			encrypt_video: encryption.video,
			capture_timing: !foundation && negotiated_capture_timing(sdp),
			link_mbps: route.link_mbps,
			client_link_mbps: negotiated_client_link_mbps(sdp),
			pacing_link_mbps: 0,
			measured_pace_mbps: 0,
		};
		if codec == VideoCodec::PyroWave {
			self.fit_pyrowave_to_link(&mut video, pyrowave.measured_pace_mbps);
		} else if route.on_link && on_local_network(grant.client_ip()) && has_large_receive_buffer(sdp) {
			// The way across the internet has a slower hop than both ends, always, and a router
			// with a VPN gives a client there an address like those at home.
			video.pace_by_link(self.video_config.pyrowave_pacing);
			if video.pacing_link_mbps > 0 {
				tracing::info!(
					host_link_mbps = video.link_mbps,
					client_link_mbps = video.client_link_mbps,
					burst_bps = link_budget::burst_bps(video.pacing_link_mbps),
					"Video frames are sent at the wired link's burst share"
				);
			}
		}
		// Reject before the session manager pauses or reconfigures anything.
		video.validate().map_err(|reason| {
			tracing::warn!(reason, "Rejecting invalid video negotiation");
			Refusal::malformed().with_body(&reason).with_problem(
				"video_settings_invalid",
				format!("The client's video settings were rejected: {reason}."),
				"Change the resolution, frame rate or bitrate in the client.",
			)
		})?;
		Ok(video)
	}

	/// The requested format, if it is consistent and this GPU encodes it.
	/// Pyroshine never substitutes another one.
	fn supported_format(
		supported_codecs: u32,
		codec: VideoCodec,
		(dynamic_range, chroma, bit_depth): (VideoDynamicRange, VideoChromaSampling, BitDepth),
		color: RequestedColor,
	) -> Result<NegotiatedVideoFormat, Refusal> {
		let mut format = match dynamic_range {
			VideoDynamicRange::Hdr => NegotiatedVideoFormat::hdr10(codec, chroma, color.range),
			VideoDynamicRange::Hlg => NegotiatedVideoFormat::hlg(codec, chroma, color.range),
			VideoDynamicRange::Sdr => NegotiatedVideoFormat::sdr(codec, chroma, bit_depth, color.range),
		};
		// Validate the explicitly chosen depth for both HDR transfers.
		format.bit_depth = bit_depth;
		// PyroWave's sequence header has no code for BT.601, and its clients
		// convert with BT.709, so it keeps that matrix whatever the mode says.
		let format = if color.rec601 && codec != VideoCodec::PyroWave {
			format.with_bt601_sdr()
		} else {
			format
		};
		if let Err(reason) = format.validate() {
			tracing::warn!(?format, reason, "Rejecting contradictory video format request");
			return Err(Refusal::malformed().with_problem(
				"video_format_invalid",
				format!("The client requested a contradictory video format: {reason}."),
				"Check the client's HDR, 4:4:4 and codec settings.",
			));
		}
		if supports_video_format(supported_codecs, format) {
			return Ok(format);
		}
		tracing::warn!(
			codec = %format.codec,
			chroma = %format.chroma,
			bit_depth = format.bit_depth.bits(),
			hdr = format.hdr,
			range = ?format.range,
			"Requested video combination was not detected on this GPU/encoder; refusing silent fallback"
		);
		if dynamic_range == VideoDynamicRange::Hlg {
			return Err(hlg_unavailable());
		}
		let verified = codec_profile_labels(supported_codecs);
		let hint = if verified.is_empty() {
			"No codec profile passed the checks for this session; see the Diagnostics page.".to_string()
		} else {
			format!(
				"Choose a verified profile in the client: {}. Pyroshine never falls back silently.",
				verified.join(", ")
			)
		};
		Err(Refusal::status(StatusCode::UnsupportedMediaType).with_problem(
			"codec_unsupported",
			format!(
				"The client requested {}, which the selected GPU did not pass during its capability probe.",
				requested_profile(format)
			),
			hint,
		))
	}

	/// Choose how PyroWave frames are paced, and keep the bitrate within what
	/// the host's own link can send.
	fn fit_pyrowave_to_link(&self, video: &mut VideoStreamContext, measured_pace_mbps: u64) {
		if self.video_config.pyrowave_pacing != PyroWavePacing::Bitrate {
			video.measured_pace_mbps = measured_pace_mbps;
		}
		video.pace_by_link(self.video_config.pyrowave_pacing);
		tracing::info!(
			mode = ?self.video_config.pyrowave_pacing,
			host_link_mbps = video.link_mbps,
			client_link_mbps = video.client_link_mbps,
			burst_bps = video.pyrowave_burst_bps(),
			"PyroWave frames are {}",
			if video.measured_pace_mbps > 0 {
				"sent at the pace the client measured"
			} else if video.pacing_link_mbps == 0 {
				"spread across their bitrate window"
			} else {
				"sent at the wired link's burst share"
			}
		);
		if let Some(link_bitrate) = self.video_config.pyrowave_link_bitrate(video)
			&& link_bitrate < video.bitrate
		{
			// The host would otherwise drop its own datagrams in front of the NIC,
			// which no FEC recovers (see link_budget).
			tracing::warn!(
				requested_bitrate_bps = video.bitrate,
				bitrate_bps = link_bitrate,
				link_mbps = video.link_mbps,
				fec_percentage = self.video_config.fec(video).least(),
				"Lowering the PyroWave bitrate to the transport limit"
			);
			video.bitrate = link_bitrate;
		}
	}

	async fn negotiate_audio(
		&self,
		sdp: &Session,
		encryption: &Encryption,
		grant: &StreamAuthorization,
	) -> Result<AudioStreamContext, Refusal> {
		let options = grant.options();
		let hint = "Select Opus or choose a supported layout in the client.";
		let unavailable = |reason| Refusal {
			status: StatusCode::UnsupportedMediaType,
			..Refusal::audio(reason, hint)
		};
		let attribute = |name| unique_sdp_attribute(sdp, name).map_err(|reason| Refusal::audio(reason, hint));
		let foundation = attribute("x-ml-audio.codec")?.filter(|codec| *codec != "opus");
		let rubylight = attribute(pcm::CODEC_ATTRIBUTE)?;
		let pcm_format = attribute(pcm::PCM_FORMAT_ATTRIBUTE)?;
		let redundancy = attribute(pcm::REDUNDANCY_ATTRIBUTE)?;
		if foundation.is_some() && (rubylight.is_some() || pcm_format.is_some() || redundancy.is_some()) {
			return Err(Refusal::audio("Mixed Foundation and Rubylight audio attributes", hint));
		}
		let rubylight_dolby = rubylight
			.and_then(|bit| bit.parse().ok())
			.and_then(DolbyCodec::from_rubylight_bit);
		let dolby = match foundation {
			Some("ac3") => Some((DolbyCodec::Ac3, DolbyFraming::Foundation)),
			Some("eac3") => Some((DolbyCodec::Eac3, DolbyFraming::Foundation)),
			Some("pcm" | "pcm_s16" | "s16") => None,
			Some(_) => return Err(unavailable("The requested Foundation audio codec is unavailable")),
			None => rubylight_dolby.map(|codec| (codec, DolbyFraming::Rubylight)),
		};
		if foundation.is_some()
			&& options.settings.stream_profile.is_some_and(|profile| {
				profile.compatibility == moonshine_management::dto::ClientCompatibility::Standard
			}) {
			return Err(unavailable(
				"Foundation audio is disabled by the client's Standard profile",
			));
		}
		if (foundation.is_some() || dolby.is_some()) && !self.session_manager.offers().await.game_mode {
			return Err(unavailable("The requested audio format requires Game Mode"));
		}
		let packet_duration_ms: u32 = required(sdp, "x-nv-aqos.packetDuration")?;
		// 32 ms is a Dolby transport duration. Capture still runs at 5 ms.
		if !(dolby.is_some() && packet_duration_ms == DOLBY_PACKET_MS) {
			negotiation::validate_audio_packet_duration(packet_duration_ms).map_err(|reason| {
				Refusal::audio(&reason, "Reset the client's audio settings, or update the client.")
			})?;
		}
		let qos_type: String = required(sdp, "x-nv-aqos.qosTrafficType")?;
		let quality_flag: u8 = get_optional_sdp_attribute(sdp, "x-nv-audio.surround.AudioQuality").unwrap_or(1);
		let requested_layout = self.session_manager.requested_audio_layout().await;
		let (channels, channel_mask) = negotiated_audio_layout(sdp, requested_layout)
			.map_err(|reason| Refusal::audio(&reason, "Choose stereo, 5.1, 7.1 or 7.1.4 audio in the client."))?;
		// DESCRIBE advertised the same layout, from the same launch or resume.
		let surround_params = self.session_manager.requested_surround_params().await;
		let mut audio_config = AudioConfig::from_channels(channels, channel_mask, quality_flag != 0)
			.with_surround_params(surround_params)
			.with_quality(self.audio_config.quality);
		audio_config.opus_complexity = self.audio_config.opus_complexity;
		if (foundation.is_some() || dolby.is_some())
			&& !matches!(channels, AudioChannels::Stereo | AudioChannels::Surround51)
		{
			return Err(unavailable("The requested audio codec supports stereo and 5.1"));
		}
		let foundation_bitrate = || {
			attribute("x-ml-audio.bitrate")?
				.map(str::parse::<u32>)
				.transpose()
				.map(|bitrate| bitrate.unwrap_or_default())
				.map_err(|_| Refusal::audio("Invalid Foundation audio bitrate", hint))
		};
		// The client commits to its decoder when it sends ANNOUNCE.
		let choice = match dolby {
			Some((codec, framing)) => {
				let bitrate = match framing {
					DolbyFraming::Foundation => codec.foundation_bitrate(foundation_bitrate()?, channels),
					DolbyFraming::Rubylight => {
						if pcm_format.is_some() {
							return Err(Refusal::audio("PCM format supplied with Dolby audio", hint));
						}
						// Chunks share timestamps. The client can recover CBC shards with its
						// constant-step FEC header reconstruction, which would break AEAD.
						if encryption.ciphers.audio_aead {
							return Err(unavailable("Rubylight Dolby audio requires CBC or plaintext audio"));
						}
						codec.rubylight_bitrate(channels)
					},
				};
				if !dolby_audio::available(codec) {
					return Err(unavailable("The requested audio codec is unavailable in FFmpeg"));
				}
				pcm::AudioChoice {
					codec: AudioCodec::Dolby {
						codec,
						bitrate,
						framing,
					},
					redundancy: redundancy == Some("1"),
				}
			},
			None if foundation.is_some() => {
				foundation_bitrate()?;
				pcm::AudioChoice {
					codec: AudioCodec::Pcm(pcm::PcmFraming::Foundation),
					redundancy: false,
				}
			},
			None => pcm::negotiate(rubylight, pcm_format, redundancy)
				.map_err(|reason| Refusal::audio(&reason, "Turn off PCM audio in the client, or update it."))?,
		};
		// LPCM and Dolby pack the short capture ticks according to their own wire clocks.
		let packet_duration_ms = match choice.codec {
			AudioCodec::Opus => packet_duration_ms,
			AudioCodec::Pcm(_) | AudioCodec::Dolby { .. } => pcm::CAPTURE_MS,
		};
		tracing::info!(
			channels = %audio_config.channels,
			channel_mask = format_args!("{:#x}", audio_config.channel_mask),
			high_quality = audio_config.high_quality,
			quality = ?audio_config.quality,
			opus_complexity = audio_config.opus_complexity,
			bitrate = audio_config.stream_config.bitrate,
			codec = %choice.codec,
			repeats = choice.redundancy,
			packet_duration_ms,
			"Selected audio mode"
		);
		Ok(AudioStreamContext {
			packet_duration_ms,
			qos: qos_type != "0",
			audio_config,
			encrypt_audio: encryption.audio,
			listening: options
				.listening
				.or(options.remembered_listening)
				.or(crate::clients::settings::listening(&options.settings))
				.unwrap_or(self.audio_config.listening()),
			sound_on_pc: options.sound_on_pc,
			codec: choice.codec,
			redundancy: choice.redundancy,
		})
	}

	/// Moonlight sends the bitrate the user picked so the host can fit the
	/// stream's FEC and other traffic inside it, as Sunshine does. PyroWave
	/// keeps the requested rate, bounded above only by the host's own link (see
	/// [`Self::fit_pyrowave_to_link`]): the network beyond it is measured by
	/// calibration, and its FEC comes from its own block layout.
	fn fit_conventional_bitrate(&self, video: &mut VideoStreamContext, audio: &AudioStreamContext) {
		if video.format.codec == VideoCodec::PyroWave {
			return;
		}
		let requested = video.bitrate;
		video.bitrate = video_bitrate_within(
			requested,
			self.video_config.fec(video).reserved(),
			audio.reserved_bitrate() as usize,
		);
		tracing::info!(
			"Encoding video at {} kb/s to keep the stream, with FEC, audio and packet overhead, within the client's {} kb/s.",
			video.bitrate / 1_000,
			requested / 1_000
		);
	}
}

/// What `x-nv-video[0].encoderCscMode` asks for: bit 0 selects full-range
/// samples, the bits above it an SDR colorspace, as in Sunshine's
/// `colorspace_from_client_config()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequestedColor {
	range: ColorRange,
	/// Whether SDR is to be encoded with the Rec.601 matrix instead of Rec.709's.
	rec601: bool,
}

/// A client that sends no mode gets Rec.709 in limited range. Colorspace 0 is
/// Rec.601, which Moonlight on Apple TV asks for and then decodes with; an SDR
/// colorspace other than 0 and 1 is encoded as Rec.709.
fn requested_color(sdp: &Session, dynamic: VideoDynamicRange, foundation: bool) -> Result<RequestedColor, Refusal> {
	const ATTRIBUTE: &str = "x-nv-video[0].encoderCscMode";
	const CSC_COLORSPACE_REC601: u32 = 0;
	const CSC_COLORSPACE_REC709: u32 = 1;
	let invalid = || {
		tracing::warn!("Rejecting a malformed or repeated {ATTRIBUTE}");
		Refusal::malformed().with_body("Invalid encoderCscMode").with_problem(
			"video_profile_invalid",
			"The client sent an invalid or repeated encoderCscMode.",
			"Reset the client's video settings, or update the client.",
		)
	};
	let mode = unique_sdp_attribute(sdp, ATTRIBUTE)
		.map_err(|_| invalid())?
		.map(|value| value.parse::<u32>().map_err(|_| invalid()))
		.transpose()?;

	if foundation && mode.is_none() {
		return Err(Refusal::pyrowave(
			"Foundation PyroWave requires an explicit color range",
		));
	}

	let rec601 = match mode.map(|mode| mode >> 1) {
		Some(CSC_COLORSPACE_REC601) => true,
		None | Some(CSC_COLORSPACE_REC709) => false,
		Some(colorspace) if dynamic == VideoDynamicRange::Sdr => {
			tracing::warn!(
				"Client requested SDR colorspace {colorspace} via encoderCscMode, encoding Rec.709 instead."
			);
			false
		},
		Some(_) => false,
	};
	let range = if mode.unwrap_or_default() & 0x1 != 0 {
		ColorRange::Full
	} else {
		ColorRange::Limited
	};
	tracing::debug!(?range, rec601, "Client requested video range and SDR colorspace");
	Ok(RequestedColor { range, rec601 })
}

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

/// Refuses a PyroWave client that does not take records. Other codecs pass.
pub(super) fn check_pyrowave_client(codec: VideoCodec, session: &sdp_types::Session) -> Result<(), &'static str> {
	if codec != VideoCodec::PyroWave {
		return Ok(());
	}
	check_record_client(
		unique_sdp_attribute(session, "x-ss-pyrowave.bitstream")?,
		unique_sdp_attribute(session, "x-ss-video[0].pyrowaveFeatures")?,
	)
}

/// The wired link speed a client reported for its end
/// ([`LINK_MBPS_ATTRIBUTE`]); 0 when it reported none. The client sends it
/// unasked, so a value outside 1 Mb/s to 1 Tb/s, or a repeated one, is ignored
/// rather than refused. A client that says its route is wireless
/// ([`CLIENT_WIRELESS_ATTRIBUTE`]) gets none: an access point cannot take a
/// burst at a wired link's speed.
pub(super) fn negotiated_client_link_mbps(session: &sdp_types::Session) -> u64 {
	let mbps = match unique_sdp_attribute(session, LINK_MBPS_ATTRIBUTE) {
		Ok(Some(value)) => value
			.parse::<u64>()
			.ok()
			.filter(|mbps| (1..=1_000_000).contains(mbps))
			.unwrap_or_else(|| {
				tracing::warn!(value, "Ignoring the client's invalid {LINK_MBPS_ATTRIBUTE}");
				0
			}),
		Ok(None) => 0,
		Err(_) => {
			tracing::warn!("Ignoring the client's empty or repeated {LINK_MBPS_ATTRIBUTE}");
			0
		},
	};
	let wireless = unique_sdp_attribute(session, CLIENT_WIRELESS_ATTRIBUTE).unwrap_or(Some("1")) == Some("1");
	if wireless && mbps != 0 {
		tracing::warn!(mbps, "The client reports a wireless route; ignoring its link speed");
		return 0;
	}
	mbps
}

/// A client whose receive buffer ([`RECEIVE_BUFFER_ATTRIBUTE`]) is below this loses packets of a
/// large frame that arrives at its link's speed, unless it reads them at once. Rubylight draws the
/// line at the same size.
const LARGE_RECEIVE_BUFFER_KIB: u32 = 1024;

/// Whether a client says that its receive buffer is large. Older versions of Nightjar send their
/// link's speed but not this, also from TV boxes with 256 KiB.
pub(super) fn has_large_receive_buffer(session: &sdp_types::Session) -> bool {
	unique_sdp_attribute(session, RECEIVE_BUFFER_ATTRIBUTE)
		.ok()
		.flatten()
		.and_then(|kib| kib.parse().ok())
		.is_some_and(|kib: u32| kib >= LARGE_RECEIVE_BUFFER_KIB)
}

/// The pace at which a PyroWave client measured that frames reach it whole
/// ([`path_test`](crate::session::stream::video::path_test)); 0 without one, or for a value
/// that no test gives.
pub(super) fn negotiated_pace_mbps(pyrowave: bool, session: &sdp_types::Session) -> u64 {
	unique_sdp_attribute(session, MEASURED_PACE_ATTRIBUTE)
		.ok()
		.flatten()
		.and_then(|value| value.parse().ok())
		.filter(|mbps| pyrowave && (5..10_000).contains(mbps))
		.unwrap_or(0)
}

/// Whether a record-framed PyroWave client presents by the control stream's
/// HDR mode. With an explicit Nightjar profile we know the renderer.
/// For other profiles, use the presentation hints in the record offer.
pub(super) fn negotiated_pyrowave_sdr_as_sdr(codec: VideoCodec, session: &sdp_types::Session, nightjar: bool) -> bool {
	let attribute = |name| unique_sdp_attribute(session, name).unwrap_or(Some(""));
	codec == VideoCodec::PyroWave
		&& (nightjar
			|| record_client_follows_hdr_mode(
				attribute("x-ss-video[0].pyrowaveAdaptiveFec"),
				attribute("x-ss-video[0].pyrowaveAdaptiveBitrate"),
			))
}

/// The channel layout an ANNOUNCE asks for.
///
/// Whether the client reads a capture time after each frame header, which
/// DESCRIBE offers as `x-ss-video.captureTiming:1`.
pub(super) fn negotiated_capture_timing(session: &Session) -> bool {
	get_optional_sdp_attribute::<u32>(session, "x-ml-video.captureTiming") == Some(1)
}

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
		None => {
			// UPGRADE: from 0.26, remove in 0.29 unless this line shows a client that needs it.
			// Moonlight and Nightjar always state the count.
			tracing::info!(
				?requested,
				"The client's ANNOUNCE states no audio channel count; using the layout of its launch or resume"
			);
			Ok(requested.unwrap_or((AudioChannels::Stereo, 0x3)))
		},
	}
}

fn requested_packing(sdp: &Session) -> Result<bool, Refusal> {
	match unique_sdp_attribute(sdp, packed_chroma::REQUEST_ATTRIBUTE) {
		Ok(None) => Ok(false),
		Ok(Some(packed_chroma::VERSION)) => Ok(true),
		_ => Err(Refusal::packed_chroma("Unsupported packed full-chroma version")),
	}
}

fn hlg_unavailable() -> Refusal {
	Refusal::status(StatusCode::UnsupportedMediaType)
		.with_body(
			"HLG requires Game Mode, HDR enabled and a verified 10-bit HDR profile for the requested codec and chroma",
		)
		.with_problem(
			"hlg_unsupported",
			"The requested HLG transfer is unavailable for this session.",
			"Choose a verified 10-bit HDR profile with HDR enabled in Game Mode, or select PQ HDR or SDR.",
		)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum VideoAxesError {
	Invalid,
	HlgUnavailable,
}

/// Dynamic range, chroma and bit depth of an ANNOUNCE. Missing legacy
/// attributes have defaults; malformed or unknown values do not.
///
/// `dynamicRangeMode=1` asks for HDR10 unless the launch or resume said
/// `hdrMode=0` outright: Sunshine reads the mode as 10-bit encoding and HDR as
/// a separate launch choice, and Nightjar asks for 10-bit SDR that way. Only
/// the conventional codecs negotiate 10-bit SDR.
pub(super) fn negotiated_video_axes(
	session: &sdp_types::Session,
	codec: VideoCodec,
	requested_hdr_mode: Option<bool>,
	dialect: Option<PyroWaveDialect>,
) -> Result<(VideoDynamicRange, VideoChromaSampling, BitDepth), VideoAxesError> {
	fn optional_u32(session: &sdp_types::Session, name: &str) -> Result<Option<u32>, VideoAxesError> {
		unique_sdp_attribute(session, name)
			.map_err(|_| VideoAxesError::Invalid)?
			.map(|value| value.parse().map_err(|_| VideoAxesError::Invalid))
			.transpose()
	}
	let dynamic_value = optional_u32(session, "x-nv-video[0].dynamicRangeMode")?.unwrap_or(0);
	let mut dynamic = VideoDynamicRange::try_from(dynamic_value).map_err(|_| VideoAxesError::Invalid)?;
	use crate::extensions::{HDR_FORMAT_ANNOUNCE, HDR_FORMAT_HLG, HDR_FORMAT_PQ};
	let named_format = optional_u32(session, HDR_FORMAT_ANNOUNCE)?;
	let named_hlg = named_format == Some(u32::from(HDR_FORMAT_HLG));
	if named_format.is_some_and(|format| format != 0) {
		if dynamic != VideoDynamicRange::Hdr || dialect == Some(PyroWaveDialect::Foundation) {
			return Err(VideoAxesError::Invalid);
		}
		if named_hlg {
			dynamic = VideoDynamicRange::Hlg;
		} else if named_format != Some(u32::from(HDR_FORMAT_PQ)) {
			return Err(VideoAxesError::Invalid);
		}
	}
	let chroma = VideoChromaSampling::try_from(optional_u32(session, "x-ss-video[0].chromaSamplingType")?.unwrap_or(0))
		.map_err(|_| VideoAxesError::Invalid)?;
	let depth = match dynamic {
		VideoDynamicRange::Hdr => {
			if requested_hdr_mode == Some(false) && codec != VideoCodec::PyroWave {
				return Ok((VideoDynamicRange::Sdr, chroma, BitDepth::Ten));
			}
			BitDepth::Ten
		},
		VideoDynamicRange::Hlg => {
			let supported = match codec {
				VideoCodec::Hevc | VideoCodec::Av1 => true,
				VideoCodec::PyroWave => {
					if named_hlg {
						dialect == Some(PyroWaveDialect::RecordFramed)
					} else {
						dialect == Some(PyroWaveDialect::Foundation)
					}
				},
				VideoCodec::H264 => false,
			};
			if requested_hdr_mode == Some(false) || !supported {
				return Err(VideoAxesError::HlgUnavailable);
			}
			BitDepth::Ten
		},
		VideoDynamicRange::Sdr => BitDepth::Eight,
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

#[cfg(test)]
mod observation_tests {
	use super::*;

	#[test]
	fn client_observation_distinguishes_signals_without_assigning_family() {
		const HDR_RANGE: &str = "x-nv-video[0].dynamicRangeMode";
		const HDR_CAPS: &str = "x-ss-video[0].dynamicHdrCaps";
		const HDR_PREFERENCE: &str = "x-ss-video[0].dynamicHdrPreference";
		const SURFACE: &str = "x-ss-video[0].dolbyVisionDirectSurface";
		let parse = |attributes: &[(&str, &str)]| {
			let mut sdp = "v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=test\r\nt=0 0\r\n".to_string();
			for (key, value) in attributes {
				sdp.push_str(&format!("a={key}:{value}\r\n"));
			}
			observe_offer(&parse_sdp(sdp.as_bytes()).unwrap())
		};
		// The iOS/tvOS Moonlight and VoidLink stock HDR paths share this SDP.
		let apple_and_voidlink = parse(&[(HDR_RANGE, "1")]);
		assert_eq!(apple_and_voidlink.dynamic_range, Field::Value(1));
		assert_eq!(apple_and_voidlink.dynamic_hdr_caps, Field::Absent);
		let mac = parse(&[(HDR_RANGE, "1"), (HDR_CAPS, "9"), (HDR_PREFERENCE, "0"), (SURFACE, "1")]);
		assert_eq!(mac.dynamic_hdr_caps, Field::Value(9));
		assert_eq!(mac.direct_surface, Field::Value(1));
		let vplus = parse(&[(HDR_RANGE, "1"), (HDR_CAPS, "1"), (HDR_PREFERENCE, "0"), (SURFACE, "0")]);
		assert_eq!(vplus.dynamic_hdr_caps, Field::Value(1));
		assert_eq!(vplus.direct_surface, Field::Value(0));
		let explicit_sdr10 = parse(&[(HDR_RANGE, "0"), ("x-moonshine-video[0].bitDepth", "10")]);
		assert_eq!(explicit_sdr10.dynamic_range, Field::Value(0));
		assert_eq!(explicit_sdr10.bit_depth, Field::Value(10));
		assert_eq!(parse(&[(HDR_RANGE, "0")]).bit_depth, Field::Absent);
		assert_eq!(parse(&[(HDR_CAPS, "junk")]).dynamic_hdr_caps, Field::Invalid);
		assert_eq!(
			parse(&[(HDR_CAPS, "2147483648")]).dynamic_hdr_caps,
			Field::Value(1 << 31)
		);
	}
}

#[cfg(test)]
mod dynamic_hdr_tests {
	use super::*;

	#[tokio::test]
	async fn vivid_wire_ids_require_both_an_offer_and_a_verified_backend() {
		use crate::ShutdownReason;
		use crate::healthcheck::{CODEC_HEVC_MAIN10, CODEC_HEVC_MAIN10_HLG};
		use crate::session::manager::SessionManager;
		use crate::session::stream::video::{EncoderBackend, EncoderTable};

		let shutdown = async_shutdown::ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let mut server = RtspServer::for_test(manager, crate::rtsp::RtspLimits::default());
		let mut encoders = EncoderTable::default();
		encoders.insert(CODEC_HEVC_MAIN10, EncoderBackend::Nvenc);
		encoders.insert(CODEC_HEVC_MAIN10_HLG, EncoderBackend::Nvenc);
		server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);

		let (codec, chroma, range) = (VideoCodec::Hevc, VideoChromaSampling::Yuv420, ColorRange::Limited);
		let pq = NegotiatedVideoFormat::hdr10(codec, chroma, range);
		let hlg = NegotiatedVideoFormat::hlg(codec, chroma, range);
		let response = |selection| {
			String::from_utf8(
				announce_response(7, rtsp_types::Version::V1_0, selection)
					.serialize()
					.unwrap(),
			)
			.unwrap()
		};
		for (format, vivid_bit, wire_id) in [(pq, 2, 2), (hlg, 4, 3)] {
			let offer = dynamic_hdr_offer(parse(&format!("a=x-ss-video[0].dynamicHdrCaps:{vivid_bit}\r\n")))
				.unwrap()
				.unwrap();
			// Exercise the reserved wire value with a synthetic backend capability.
			let synthetic = response(Some(offer.select(format.into(), Caps::from_wire(vivid_bit))));
			assert!(synthetic.contains(&format!("\r\nX-SS-Dynamic-HDR: {wire_id}\r\n")));
			assert!(!synthetic.contains("X-SS-Dynamic-HDR-Fallback"));

			let actual_caps = server.dynamic_hdr_caps(format);
			let actual = response(Some(offer.select(format.into(), actual_caps)));
			assert!(actual.contains("\r\nX-SS-Dynamic-HDR: 0\r\n"));
			assert!(actual.contains("\r\nX-SS-Dynamic-HDR-Fallback: encoder_unsupported\r\n"));

			let legacy = dynamic_hdr_offer(parse("")).unwrap();
			assert!(legacy.is_none());
			assert!(
				!response(legacy.map(|offer| offer.select(format.into(), actual_caps))).contains("X-SS-Dynamic-HDR")
			);
		}

		let offer = dynamic_hdr_offer(parse("a=x-ss-video[0].dynamicHdrCaps:3\r\n"))
			.unwrap()
			.unwrap();
		let actual = response(Some(offer.select(pq.into(), server.dynamic_hdr_caps(pq))));
		assert!(actual.contains("\r\nX-SS-Dynamic-HDR: 1\r\n"));
		assert!(!actual.contains("X-SS-Dynamic-HDR-Fallback"));
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	}

	#[test]
	fn nightjar_hlg_requires_an_explicit_ten_bit_record_offer() {
		let parse = |attributes| {
			parse_sdp(format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n{attributes}").as_bytes()).unwrap()
		};
		let hlg = parse("a=x-nv-video[0].dynamicRangeMode:1\r\na=x-rl-video[0].hdrFormat:2\r\n");
		let stock = parse("a=x-nv-video[0].dynamicRangeMode:1\r\n");
		let mode2 = parse("a=x-nv-video[0].dynamicRangeMode:2\r\n");
		let offer_flag = parse("a=x-nv-video[0].dynamicRangeMode:1\r\na=x-rl-video[0].hdrFormat:128\r\n");
		let record = Some(PyroWaveDialect::RecordFramed);
		let foundation = Some(PyroWaveDialect::Foundation);
		let axes = |sdp, hdr, dialect| negotiated_video_axes(sdp, VideoCodec::PyroWave, hdr, dialect);
		let hlg_axes = (VideoDynamicRange::Hlg, VideoChromaSampling::Yuv420, BitDepth::Ten);
		assert_eq!(axes(&hlg, Some(true), record), Ok(hlg_axes));
		assert_eq!(axes(&hlg, Some(false), record), Err(VideoAxesError::HlgUnavailable));
		assert_eq!(axes(&hlg, None, None), Err(VideoAxesError::HlgUnavailable));
		assert_eq!(axes(&hlg, None, foundation), Err(VideoAxesError::Invalid));
		assert_eq!(axes(&mode2, None, record), Err(VideoAxesError::HlgUnavailable));
		assert_eq!(axes(&offer_flag, None, record), Err(VideoAxesError::Invalid));
		assert_eq!(axes(&mode2, None, foundation), Ok(hlg_axes));
		assert_eq!(
			axes(&stock, None, record),
			Ok((VideoDynamicRange::Hdr, VideoChromaSampling::Yuv420, BitDepth::Ten))
		);
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			assert_eq!(negotiated_video_axes(&hlg, codec, None, None), Ok(hlg_axes));
		}
	}

	#[test]
	fn hlg_uses_sdp_and_requires_a_separate_probe() {
		use crate::healthcheck::{
			CODEC_AV1_HIGH_10444, CODEC_AV1_HIGH_10444_HLG, CODEC_AV1_MAIN10, CODEC_AV1_MAIN10_HLG, CODEC_HEVC_MAIN10,
			CODEC_HEVC_MAIN10_HLG, CODEC_HEVC_REXT_10444, CODEC_HEVC_REXT_10444_HLG,
		};
		let parse = |extra| {
			parse_sdp(
				format!(
					"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=x-nv-video[0].dynamicRangeMode:2\r\n{extra}"
				)
				.as_bytes(),
			)
			.unwrap()
		};
		let sdp = parse("");
		let axes = negotiated_video_axes(&sdp, VideoCodec::Hevc, Some(true), None).unwrap();
		assert_eq!(
			axes,
			(VideoDynamicRange::Hlg, VideoChromaSampling::Yuv420, BitDepth::Ten)
		);
		assert_eq!(negotiated_video_axes(&sdp, VideoCodec::Hevc, None, None), Ok(axes));
		assert_eq!(
			negotiated_video_axes(&sdp, VideoCodec::Hevc, Some(false), None),
			Err(VideoAxesError::HlgUnavailable)
		);
		assert_eq!(
			negotiated_video_axes(&sdp, VideoCodec::H264, Some(true), None),
			Err(VideoAxesError::HlgUnavailable)
		);
		let yuv444 = parse("a=x-ss-video[0].chromaSamplingType:1\r\n");
		let axes444 = negotiated_video_axes(&yuv444, VideoCodec::Hevc, Some(true), None).unwrap();
		assert_eq!(
			axes444,
			(VideoDynamicRange::Hlg, VideoChromaSampling::Yuv444, BitDepth::Ten)
		);
		let offer = dynamic_hdr_offer(self::parse("a=x-ss-video[0].dynamicHdrCaps:1\r\n"))
			.unwrap()
			.unwrap();
		for (codec, axes, base, probe, other) in [
			(
				VideoCodec::Hevc,
				axes,
				CODEC_HEVC_MAIN10,
				CODEC_HEVC_MAIN10_HLG,
				CODEC_HEVC_REXT_10444_HLG,
			),
			(
				VideoCodec::Hevc,
				axes444,
				CODEC_HEVC_REXT_10444,
				CODEC_HEVC_REXT_10444_HLG,
				CODEC_HEVC_MAIN10_HLG,
			),
			(
				VideoCodec::Av1,
				axes,
				CODEC_AV1_MAIN10,
				CODEC_AV1_MAIN10_HLG,
				CODEC_AV1_HIGH_10444_HLG,
			),
			(
				VideoCodec::Av1,
				axes444,
				CODEC_AV1_HIGH_10444,
				CODEC_AV1_HIGH_10444_HLG,
				CODEC_AV1_MAIN10_HLG,
			),
		] {
			let sdp = if axes.1 == VideoChromaSampling::Yuv444 {
				&yuv444
			} else {
				&sdp
			};
			assert_eq!(negotiated_video_axes(sdp, codec, Some(true), None), Ok(axes));
			assert_eq!(
				negotiated_video_axes(sdp, codec, Some(false), None),
				Err(VideoAxesError::HlgUnavailable)
			);
			for range in [ColorRange::Limited, ColorRange::Full] {
				let select =
					|mask| RtspServer::supported_format(mask, codec, axes, RequestedColor { range, rec601: false });
				assert_eq!(
					select(base | other).unwrap_err().status,
					StatusCode::UnsupportedMediaType
				);
				assert_eq!(select(base).unwrap_err().status, StatusCode::UnsupportedMediaType);
				assert_eq!(select(probe).unwrap_err().status, StatusCode::UnsupportedMediaType);
				let mask = base | probe;
				assert_eq!(crate::healthcheck::server_codec_mode_support(mask), base);
				let format = select(mask).unwrap();
				assert_eq!(format, NegotiatedVideoFormat::hlg(codec, axes.1, range));
				let selection = offer.select(format.into(), Caps::HDR10_PLUS);
				assert_eq!(selection.format, DynamicHdrFormat::Base);
				assert_eq!(
					selection.fallback,
					Some(crate::session::dynamic_hdr::Fallback::ColorspaceUnsupported)
				);
			}
		}
	}

	#[tokio::test]
	async fn hdr10_plus_uses_the_backend_of_each_hevc_profile() {
		use crate::ShutdownReason;
		use crate::healthcheck::{CODEC_HEVC_MAIN10, CODEC_HEVC_REXT_10444};
		use crate::session::manager::SessionManager;
		use crate::session::stream::video::{EncoderBackend, EncoderTable};

		let shutdown = async_shutdown::ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let mut server = RtspServer::for_test(manager, crate::rtsp::RtspLimits::default());
		let offer = dynamic_hdr_offer(parse("a=x-ss-video[0].dynamicHdrCaps:1\r\n"))
			.unwrap()
			.unwrap();
		let pq = |chroma| NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, chroma, ColorRange::Limited);
		let select = |server: &RtspServer, format: NegotiatedVideoFormat| {
			offer.select(format.into(), server.dynamic_hdr_caps(format)).format
		};
		let mut encoders = EncoderTable::default();
		for (bit, chroma, other_bit, other_chroma) in [
			(
				CODEC_HEVC_MAIN10,
				VideoChromaSampling::Yuv420,
				CODEC_HEVC_REXT_10444,
				VideoChromaSampling::Yuv444,
			),
			(
				CODEC_HEVC_REXT_10444,
				VideoChromaSampling::Yuv444,
				CODEC_HEVC_MAIN10,
				VideoChromaSampling::Yuv420,
			),
		] {
			encoders.insert(bit, EncoderBackend::Nvenc);
			encoders.insert(other_bit, EncoderBackend::Vulkan);
			server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);
			assert_eq!(select(&server, pq(chroma)), DynamicHdrFormat::Hdr10Plus);
			assert_eq!(select(&server, pq(other_chroma)), DynamicHdrFormat::Base);
			let sdr = NegotiatedVideoFormat::sdr(VideoCodec::Hevc, chroma, BitDepth::Ten, ColorRange::Limited);
			assert_eq!(select(&server, sdr), DynamicHdrFormat::Base);
		}
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn av1_hdr10_plus_requires_a_probed_main10_profile() {
		use crate::ShutdownReason;
		use crate::healthcheck::{CODEC_AV1_HIGH_10444, CODEC_AV1_MAIN8, CODEC_AV1_MAIN10, CODEC_HEVC_MAIN10};
		use crate::session::dynamic_hdr::Fallback;
		use crate::session::manager::SessionManager;
		use crate::session::stream::video::{EncoderBackend, EncoderTable};

		let shutdown = async_shutdown::ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let mut server = RtspServer::for_test(manager, crate::rtsp::RtspLimits::default());
		let offer = dynamic_hdr_offer(parse("a=x-ss-video[0].dynamicHdrCaps:1\r\n"))
			.unwrap()
			.unwrap();
		let axes = (VideoDynamicRange::Hdr, VideoChromaSampling::Yuv420, BitDepth::Ten);
		let range = ColorRange::Limited;
		let mut encoders = EncoderTable::default();
		encoders.insert(CODEC_HEVC_MAIN10, EncoderBackend::Nvenc);
		encoders.insert(CODEC_AV1_MAIN8, EncoderBackend::Vaapi);
		encoders.insert(CODEC_AV1_HIGH_10444, EncoderBackend::Vulkan);
		server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);
		let av1 = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, axes.1, range);
		let rejection = RtspServer::supported_format(
			CODEC_HEVC_MAIN10 | CODEC_AV1_MAIN8,
			VideoCodec::Av1,
			axes,
			RequestedColor { range, rec601: false },
		)
		.expect_err("AV1 Main8 cannot satisfy an AV1 Main10 offer");
		assert_eq!(rejection.status, StatusCode::UnsupportedMediaType);
		let hevc = RtspServer::supported_format(
			CODEC_HEVC_MAIN10,
			VideoCodec::Hevc,
			axes,
			RequestedColor { range, rec601: false },
		)
		.ok()
		.unwrap();
		assert_eq!(
			offer.select(hevc.into(), server.dynamic_hdr_caps(hevc)).format,
			DynamicHdrFormat::Hdr10Plus
		);
		assert_eq!(
			offer.select(av1.into(), server.dynamic_hdr_caps(av1)).fallback,
			Some(Fallback::EncoderUnsupported)
		);

		for backend in [EncoderBackend::Vulkan, EncoderBackend::Vaapi, EncoderBackend::Nvenc] {
			encoders.insert(CODEC_AV1_MAIN10, backend);
			server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);
			for range in [ColorRange::Limited, ColorRange::Full] {
				let av1 = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, axes.1, range);
				assert_eq!(
					offer.select(av1.into(), server.dynamic_hdr_caps(av1)).format,
					DynamicHdrFormat::Hdr10Plus
				);
			}
			let base = Offer {
				preference: Preference::Base,
				..offer
			};
			assert_eq!(
				base.select(av1.into(), server.dynamic_hdr_caps(av1)).format,
				DynamicHdrFormat::Base
			);
			let av1_sdr = NegotiatedVideoFormat::sdr(VideoCodec::Av1, axes.1, BitDepth::Ten, range);
			assert_eq!(
				offer.select(av1_sdr.into(), server.dynamic_hdr_caps(av1_sdr)).fallback,
				Some(Fallback::ColorspaceUnsupported)
			);
			let av1_444 = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, VideoChromaSampling::Yuv444, range);
			assert_eq!(
				offer.select(av1_444.into(), server.dynamic_hdr_caps(av1_444)).format,
				DynamicHdrFormat::Base
			);
		}
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	}

	#[tokio::test]
	async fn dolby_vision_requires_host_permission_matching_nvenc_base_and_direct_surface() {
		use crate::ShutdownReason;
		use crate::healthcheck::{CODEC_HEVC_MAIN10, CODEC_HEVC_REXT_10444};
		use crate::session::manager::SessionManager;

		let shutdown = async_shutdown::ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		let mut server = RtspServer::for_test(manager, crate::rtsp::RtspLimits::default());
		let limited = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, VideoChromaSampling::Yuv420, ColorRange::Limited);
		let full = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, VideoChromaSampling::Yuv420, ColorRange::Full);
		let yuv444 = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, VideoChromaSampling::Yuv444, ColorRange::Limited);
		let hlg = |chroma, range| NegotiatedVideoFormat::hlg(VideoCodec::Hevc, chroma, range);
		let hlg_limited = hlg(VideoChromaSampling::Yuv420, ColorRange::Limited);
		let reply = |server: &RtspServer, format: NegotiatedVideoFormat, caps, preference, surface| {
			let attributes = format!(
				"a=x-ss-video[0].dynamicHdrCaps:{caps}\r\na=x-ss-video[0].dynamicHdrPreference:{preference}\r\na=x-ss-video[0].dolbyVisionDirectSurface:{surface}\r\n"
			);
			let offer = dynamic_hdr_offer(parse(&attributes)).unwrap().unwrap();
			let selection = offer.select(format.into(), server.dynamic_hdr_caps(format));
			String::from_utf8(
				announce_response(7, rtsp_types::Version::V1_0, Some(selection))
					.serialize()
					.unwrap(),
			)
			.unwrap()
		};
		let assert_reply = |response: String, format, fallback: Option<&str>| {
			assert!(
				response.contains(&format!("\r\nX-SS-Dynamic-HDR: {format}\r\n")),
				"{response}"
			);
			if let Some(fallback) = fallback {
				assert!(
					response.contains(&format!("\r\nX-SS-Dynamic-HDR-Fallback: {fallback}\r\n")),
					"{response}"
				);
			} else {
				assert!(!response.contains("X-SS-Dynamic-HDR-Fallback"), "{response}");
			}
		};
		assert_reply(reply(&server, limited, 9, 0, 1), 0, Some("encoder_unsupported"));
		server.dynamic_hdr_profiles = CODEC_HEVC_MAIN10 | CODEC_HEVC_REXT_10444;
		assert_reply(reply(&server, hlg_limited, 16, 1, 1), 0, Some("encoder_unsupported"));
		let mut encoders = crate::session::stream::video::EncoderTable::default();
		use crate::healthcheck::CODEC_HEVC_MAIN10_HLG;
		use crate::session::stream::video::EncoderBackend;
		encoders.insert(CODEC_HEVC_MAIN10, EncoderBackend::Nvenc);
		encoders.insert(CODEC_HEVC_REXT_10444, EncoderBackend::Nvenc);
		encoders.insert(CODEC_HEVC_MAIN10_HLG, EncoderBackend::Nvenc);
		server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);
		for preference in [0, 1] {
			assert_reply(
				reply(&server, limited, 9, preference, 1),
				1,
				Some("encoder_unsupported"),
			);
			assert_reply(
				reply(&server, hlg_limited, 16, preference, 1),
				0,
				Some("encoder_unsupported"),
			);
		}
		assert_reply(reply(&server, limited, 1, 0, 0), 1, None);
		server.dolby_vision = true;
		for preference in [0, 1] {
			assert_reply(reply(&server, limited, 9, preference, 1), 4, None);
			assert_reply(reply(&server, hlg_limited, 16, preference, 1), 5, None);
		}
		assert_reply(reply(&server, limited, 1, 0, 0), 1, None);
		assert_reply(reply(&server, limited, 9, 0, 0), 1, Some("direct_surface_missing"));
		assert_reply(reply(&server, limited, 8, 1, 0), 0, Some("direct_surface_missing"));
		assert_reply(reply(&server, limited, 9, 3, 1), 0, Some("preference"));
		assert_reply(reply(&server, hlg_limited, 16, 0, 0), 0, Some("direct_surface_missing"));
		assert_reply(reply(&server, hlg_limited, 16, 3, 1), 0, Some("preference"));
		assert_reply(reply(&server, hlg_limited, 24, 0, 1), 0, Some("colorspace_unsupported"));
		assert_reply(reply(&server, limited, 16, 1, 1), 0, Some("colorspace_unsupported"));
		for format in [
			hlg(VideoChromaSampling::Yuv420, ColorRange::Full),
			hlg(VideoChromaSampling::Yuv444, ColorRange::Limited),
		] {
			assert_reply(reply(&server, format, 16, 1, 1), 0, Some("colorspace_unsupported"));
		}
		for format in [full, yuv444] {
			assert_reply(reply(&server, format, 9, 1, 1), 1, Some("colorspace_unsupported"));
		}
		encoders.insert(CODEC_HEVC_MAIN10_HLG, EncoderBackend::Vulkan);
		server.dynamic_hdr_profiles = crate::rtsp::dynamic_hdr_profiles(&encoders);
		assert_reply(reply(&server, hlg_limited, 16, 1, 1), 0, Some("encoder_unsupported"));
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	}

	fn parse(attributes: &str) -> AnnounceOffer {
		observe_offer(
			&parse_sdp(format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n{attributes}").as_bytes())
				.unwrap(),
		)
	}

	#[test]
	fn absent_and_explicit_reports_have_different_responses() {
		assert!(dynamic_hdr_offer(parse("")).unwrap().is_none());
		let offer = parse("a=x-ss-video[0].dynamicHdrCaps:0\r\na=x-ss-video[0].dynamicHdrPreference:3\r\n");
		assert_eq!(offer.dynamic_hdr_caps, Field::Value(0));
		assert_eq!(offer.direct_surface, Field::Absent);
		let offer = dynamic_hdr_offer(offer).unwrap().unwrap();
		assert_eq!(offer.caps, Some(Caps::default()));
		assert_eq!(offer.preference, Preference::Base);

		let response = |selection| {
			String::from_utf8(
				announce_response(6, rtsp_types::Version::V1_0, selection)
					.serialize()
					.unwrap(),
			)
			.unwrap()
		};
		assert!(!response(None).contains("X-SS-Dynamic-HDR"));
		let result = response(Some(Selection::default()));
		assert!(result.contains("\r\nX-SS-Dynamic-HDR: 0\r\n"));
		assert!(!result.contains("X-SS-Dynamic-HDR-Fallback"));

		let dv = dynamic_hdr_offer(parse("a=x-ss-video[0].dynamicHdrPreference:1\r\n"))
			.unwrap()
			.unwrap();
		let base = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, VideoChromaSampling::Yuv420, ColorRange::Limited);
		let result = response(Some(dv.select(base.into(), Caps::default())));
		assert!(result.contains("\r\nX-SS-Dynamic-HDR: 0\r\n"));
		assert!(result.contains("\r\nX-SS-Dynamic-HDR-Fallback: client_caps_missing\r\n"));
		assert!(result.contains("\r\nCSeq: 6\r\n"));
		assert!(result.ends_with("\r\n\r\n"));
	}

	#[test]
	fn malformed_fields_and_repeated_attributes_refuse_the_offer() {
		for (field, values) in [
			("dynamicHdrCaps", ["-1", "18446744073709551616", "+1"]),
			("dynamicHdrPreference", ["4", "NaN", ""]),
			("dolbyVisionDirectSurface", ["2", "-1", ""]),
		] {
			let attribute = format!("a=x-ss-video[0].{field}");
			for value in values {
				let offer = parse(&format!("{attribute}:{value}\r\n"));
				let error = dynamic_hdr_offer(offer).err().unwrap();
				assert_eq!(error.status, StatusCode::BadRequest);
				assert_eq!(error.body.as_deref(), Some(format!("Invalid {field}").as_str()));
			}
			let duplicate = parse(&format!("{attribute}:0\r\n{attribute}:0\r\n"));
			assert!(dynamic_hdr_offer(duplicate).is_err());
		}
	}
}
