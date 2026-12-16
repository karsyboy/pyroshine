//! `/launch`, `/resume`, `/cancel` and `/bitrate`.

use crate::session::stream::audio::AudioChannels;
use crate::session::{
	APP_LAUNCH_HTTP_TIMEOUT_SECS, SessionContext, SessionKeyData, SessionKeys,
	application::SessionMode,
	failure::{Problem, SessionFailure},
	keys::RtspKeyError,
	manager::LiveBitrateRefusal,
	negotiation::{self, DisplayMode},
	stream::video::rate::{RateState, RateUpdate},
};
use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use std::{
	collections::HashMap,
	net::{IpAddr, SocketAddr},
};

use super::Webserver;
use super::parameters::{client_vrr_requested, launch_client_metadata, request_keys};
use super::replacement::REPLACEMENT_CONFIRMATION;
use super::responses::{bad_request, escape_xml, xml_error, xml_response};

impl Webserver {
	/// Answer a failed `/launch` with the cause, which Moonlight shows in its
	/// error dialog, and report it to the management interface.
	fn launch_failed(&self, title: &str, failure: &SessionFailure) -> Response<Full<Bytes>> {
		if failure.code != SessionFailure::cancelled().code {
			let mut problem = Problem::from(failure);
			problem.message = format!("Launching {title} failed: {}", failure.message);
			self.session_manager.report_problem(problem);
		}
		xml_error(503, &failure.client_message())
	}

	/// Sunshine uses encrypted RTSP whenever the client advertises corever >= 1,
	/// independently of the audio/video policy. Mandatory mode rejects legacy
	/// clients before launching an app, changing keys or replacing a session.
	pub(super) fn rtsp_encryption(
		&self,
		params: &HashMap<String, String>,
		peer: SocketAddr,
	) -> Result<bool, (u16, &'static str)> {
		use crate::session::stream::encryption::EncryptionMode;
		let corever = params
			.get("corever")
			.map(|value| value.parse::<u32>())
			.transpose()
			.map_err(|_| (400, "Invalid corever in launch/resume request"))?
			.unwrap_or(0);
		let encrypted = corever >= 1;
		if !encrypted && self.encryption_policy.mode_for(peer.ip()) == EncryptionMode::Mandatory {
			return Err((
				403,
				"Encryption is mandatory for this host but unsupported by the client",
			));
		}
		Ok(encrypted)
	}

	/// Admission is independent of the media policy: even a LAN mode-0
	/// client negotiating encrypted RTSP must supply a fresh key.
	pub(super) async fn reserve_rtsp_key(&self, keys: &SessionKeyData) -> Result<(), (u16, &'static str)> {
		self.session_manager
			.reserve_rtsp_key(keys)
			.await
			.map_err(|error| match error {
				RtspKeyError::Reused => (
					400,
					"Encrypted RTSP requires a fresh session key; reconnect with a new key",
				),
				RtspKeyError::NotReserved => (500, "Internal encrypted RTSP key admission error"),
			})
	}

	/// Use only the operator's label attached to the authenticated certificate.
	/// Unlabelled clients and local callers have no name; never export their
	/// fingerprint, caller-supplied uniqueid or a guessed hostname.
	pub(super) fn launch_client_name(&self, fingerprint: Option<&str>) -> String {
		let Some(fingerprint) = fingerprint else {
			return String::new();
		};
		self.client_manager
			.persistent_state()
			.paired_client_label(fingerprint)
			.ok()
			.flatten()
			.and_then(|label| crate::clients::normalize_client_label(&label).ok().flatten())
			.unwrap_or_default()
	}

	pub(super) async fn launch(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		client_identity: Option<String>,
	) -> Response<Full<Bytes>> {
		let application_id = match params.remove("appid") {
			Some(application_id) => application_id,
			None => {
				let message = format!("Expected 'appid' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let application_id: i32 = match application_id.parse() {
			Ok(application_id) => application_id,
			Err(e) => {
				let message = format!("Failed to parse application ID: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		// Validate every negotiated value before the session is touched.
		let mode = match params.remove("mode") {
			Some(mode) => mode,
			None => {
				let message = format!("Expected 'mode' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let DisplayMode {
			width,
			height,
			refresh_rate,
		} = match DisplayMode::parse(&mode) {
			Ok(mode) => mode,
			Err(reason) => {
				let message = format!("Invalid mode in launch request: {reason}.");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let encrypted_rtsp = match self.rtsp_encryption(&params, peer_address) {
			Ok(encrypted) => encrypted,
			Err((code, message)) => return xml_error(code, message),
		};
		let keys = match request_keys(&mut params, "launch") {
			Ok(keys) => keys.with_rtsp_encryption(encrypted_rtsp),
			Err(message) => {
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		// These are launch metadata only; they do not enable host audio, game
		// optimization or any new input/audio behavior.
		let mut launch_metadata = launch_client_metadata(&mut params);

		// Default: stereo (0x30002).
		let (audio_channels, audio_channel_mask) = match params.remove("surroundAudioInfo") {
			None => (AudioChannels::Stereo, 0x3),
			Some(value) => match negotiation::surround_audio_info(&value) {
				Ok(audio) => audio,
				Err(reason) => {
					let message = format!("Invalid launch request: {reason}.");
					tracing::warn!("{message}");
					return xml_error(400, &message);
				},
			},
		};

		let hdr_mode = match params.remove("hdrMode").map(|value| value.parse::<u32>()) {
			None => None,
			Some(Ok(value)) => Some(value != 0),
			Some(Err(error)) => return xml_error(400, &format!("Invalid hdrMode in launch request: {error}.")),
		};
		let hdr = hdr_mode == Some(true);
		let vrr_requested = match client_vrr_requested(&mut params) {
			Ok(requested) => requested,
			Err(error) => return xml_error(400, &format!("Invalid clientVrrRequested in launch request: {error}.")),
		};

		// The session takes its own copy of the entry: later catalog refreshes
		// cannot change or stop what this launch starts.
		let catalog = self.library.catalog();
		let entry = match catalog.find(application_id) {
			Some(entry) => entry,
			None => {
				let message = format!("Couldn't find application with ID {application_id}.");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let application = &entry.application;
		launch_metadata.set_application(entry);
		launch_metadata.client_name = self.launch_client_name(client_identity.as_deref());

		// Another application runs: replace it only once this client confirms
		// by repeating the request (Vibepollo's protocol, which Nightjar follows
		// instead of cancelling first). Other clients cancel first and never
		// reach this; without confirmation the launch reports the session.
		let replacement = if let Some(running) = self.session_manager.session_view().await
			&& running.application_id != application_id
			&& let Some(client) = client_identity.as_deref()
		{
			let now = std::time::Instant::now();
			let confirmed = self
				.replacements
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.arm_or_confirm(client, running.epoch, application_id, now);
			if !confirmed {
				tracing::info!(
					running = running.application_id,
					requested = application_id,
					"Launch of another application awaits the client's confirmation"
				);
				return xml_error(410, REPLACEMENT_CONFIRMATION);
			}
			Some(running.application_id)
		} else {
			None
		};

		// Do not consume a key on the initial replacement prompt. Once the
		// request is complete, reject stale keys before stopping the old app.
		if let Err((code, message)) = self.reserve_rtsp_key(&keys).await {
			return xml_error(code, message);
		}
		if let Some(running) = replacement {
			tracing::info!(
				running,
				requested = application_id,
				"Client confirmed replacing the running application"
			);
			if self.session_manager.stop_session_if_application(running).await.is_err() {
				return xml_error(503, "Failed to stop the running application");
			}
		}

		if application.mode == SessionMode::Desktop && hdr {
			// The client negotiates its codec profile before it launches. The
			// stream keeps that format and carries the desktop's SDR frames
			// (see `LaunchedSession::apply_output_mode`).
			tracing::info!("Desktop Mode streams SDR content; the client's HDR request falls back to SDR");
		}

		let initialize_result = self
			.session_manager
			.initialize_session(SessionContext {
				application: application.clone(),
				application_id,
				launch_metadata,
				resolution: (width, height),
				refresh_rate,
				keys: SessionKeys::Keys(keys),
				audio_channels,
				audio_channel_mask,
				hdr,
				hdr_mode,
				client_ip: peer_address.ip(),
				client_identity,
				vrr_requested,
				browser: None,
			})
			.await;

		if let Err(failure) = initialize_result {
			return self.launch_failed(&application.title, &failure);
		}

		match tokio::time::timeout(
			std::time::Duration::from_secs(APP_LAUNCH_HTTP_TIMEOUT_SECS),
			self.session_manager.launch_session(),
		)
		.await
		{
			Ok(Ok(())) => {},
			Ok(Err(failure)) => {
				let _ = self.session_manager.stop_session().await;
				return self.launch_failed(&application.title, &failure);
			},
			Err(_) => {
				tracing::error!("Timed out waiting for application launch result.");
				// Clean up the partially-initialized session to allow retries.
				let _ = self.session_manager.stop_session().await;
				let failure = SessionFailure::new(
					"launch_timeout",
					format!(
						"{} did not finish launching within {APP_LAUNCH_HTTP_TIMEOUT_SECS} seconds.",
						application.title
					),
				)
				.with_hint(
					"A pre_command or prep_command may be waiting for something; check the application's hooks and the service log.",
				);
				return self.launch_failed(&application.title, &failure);
			},
		}

		let mut response = "<root status_code=\"200\">".to_string();
		response += "<gamesession>1</gamesession>";
		if let Some(addr) = local_address {
			let scheme = if encrypted_rtsp { "rtspenc" } else { "rtsp" };
			response += &format!(
				"<sessionUrl0>{scheme}://{}:{}</sessionUrl0>",
				rtsp_host(addr.ip()),
				self.rtsp_port
			);
		}
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));

		response
	}

	pub(super) async fn resume(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		client_identity: Option<String>,
	) -> Response<Full<Bytes>> {
		// The whole request is validated before the session manager publishes
		// keys or rotates authorization, so a malformed resume changes nothing.
		let encrypted_rtsp = match self.rtsp_encryption(&params, peer_address) {
			Ok(encrypted) => encrypted,
			Err((code, message)) => return xml_error(code, message),
		};
		let keys = match request_keys(&mut params, "resume") {
			Ok(keys) => keys.with_rtsp_encryption(encrypted_rtsp),
			Err(message) => {
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let mut resume_request = crate::session::ResumeRequest {
			client_identity,
			..Default::default()
		};
		if let Some(mode) = params.remove("mode") {
			match DisplayMode::parse(&mode) {
				Ok(mode) => {
					resume_request.resolution = Some((mode.width, mode.height));
					resume_request.refresh_rate = Some(mode.refresh_rate);
				},
				Err(reason) => return xml_error(400, &format!("Invalid mode in resume request: {reason}.")),
			}
		}
		if let Some(hdr_mode) = params.remove("hdrMode") {
			match hdr_mode.parse::<u32>() {
				Ok(value) => resume_request.hdr = Some(value != 0),
				Err(error) => return xml_error(400, &format!("Invalid hdrMode in resume request: {error}.")),
			}
		}
		if let Some(surround_audio_info) = params.remove("surroundAudioInfo") {
			match negotiation::surround_audio_info(&surround_audio_info) {
				Ok((channels, mask)) => {
					resume_request.audio_channels = Some(channels);
					resume_request.audio_channel_mask = Some(mask);
				},
				Err(reason) => return xml_error(400, &format!("Invalid resume request: {reason}.")),
			}
		}
		// Per connection: a client that does not ask (any standard Moonlight)
		// gets fixed pacing even when the previous client asked for VRR.
		match client_vrr_requested(&mut params) {
			Ok(requested) => resume_request.vrr_requested = requested,
			Err(error) => return xml_error(400, &format!("Invalid clientVrrRequested in resume request: {error}.")),
		}

		// Complete admission before rotating the current authorization or keys.
		if let Err((code, message)) = self.reserve_rtsp_key(&keys).await {
			return xml_error(code, message);
		}
		match self
			.session_manager
			.resume_session(keys, resume_request, peer_address.ip())
			.await
		{
			Ok(()) => {},
			Err(()) => {
				let message = "Failed to update session keys".to_string();
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		}

		let mut response = "<root status_code=\"200\">".to_string();
		if let Some(addr) = local_address {
			let scheme = if encrypted_rtsp { "rtspenc" } else { "rtsp" };
			response += &format!(
				"<sessionUrl0>{scheme}://{}:{}</sessionUrl0>",
				rtsp_host(addr.ip()),
				self.rtsp_port
			);
		}
		response += "<resume>1</resume>";
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));

		response
	}

	pub(super) async fn cancel(&self, params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let stopped = if let Some(expected) = params.get("expectedAppId") {
			let Ok(expected) = expected.parse::<i32>() else {
				return xml_error(400, "Invalid expectedAppId");
			};
			if expected <= 0 {
				return xml_error(400, "Invalid expectedAppId");
			}
			match self.session_manager.stop_session_if_application(expected).await {
				Ok(false) => return xml_error(409, "The running application changed"),
				Ok(true) => Ok(()),
				Err(()) => Err(()),
			}
		} else {
			self.session_manager.stop_session().await
		};
		if stopped.is_err() {
			let message = "Failed to stop session".to_string();
			tracing::warn!("{message}");
			return bad_request(message);
		}

		let mut response = "<root status_code=\"200\">".to_string();
		response += "<cancel>1</cancel>";
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	/// `GET /bitrate?bitrate=KBPS`: change the encoder bitrate of the requesting
	/// client's own stream without reconnecting. This is the runtime call that
	/// Vibepollo and Foundation Sunshine define and their clients (Nightjar,
	/// Moonlight V+ and its client-side adaptive bitrate) send; the reply's
	/// `<bitrate>` is the accepted kbps, which the profile's maximum (or
	/// PyroWave's word-aligned frame budget) may lower, and `0` with an error
	/// status otherwise.
	pub(super) async fn set_live_bitrate(
		&self,
		params: HashMap<String, String>,
		peer_address: SocketAddr,
	) -> Response<Full<Bytes>> {
		let Some(kbps) = params
			.get("bitrate")
			.and_then(|value| value.parse::<u32>().ok())
			.filter(|kbps| (1..=MAX_LIVE_BITRATE_KBPS).contains(kbps))
		else {
			return bitrate_reply(
				400,
				Some(&format!(
					"Expected bitrate in kbps between 1 and {MAX_LIVE_BITRATE_KBPS}"
				)),
				0,
			);
		};
		let update = match self
			.session_manager
			.client_set_bitrate(peer_address.ip(), kbps * 1000)
			.await
		{
			Ok(update) => update,
			Err(refusal @ LiveBitrateRefusal::NoStream) => return bitrate_reply(404, Some(&refusal.to_string()), 0),
			Err(refusal) => return bitrate_reply(409, Some(&refusal.to_string()), 0),
		};
		match tokio::time::timeout(LIVE_BITRATE_REPLY_TIMEOUT, update).await {
			Ok(Ok(RateUpdate {
				state: RateState::Applied,
				accepted_bps: Some(accepted),
				..
			})) => {
				let accepted = accepted.div_ceil(1000);
				tracing::info!(
					requested_kbps = kbps,
					accepted_kbps = accepted,
					"Client changed the live bitrate"
				);
				bitrate_reply(200, None, accepted)
			},
			Ok(Ok(update)) => {
				let message = update
					.error
					.unwrap_or_else(|| "The bitrate was replaced by a newer request or a reconnect".into());
				tracing::info!(requested_kbps = kbps, state = ?update.state, "Live bitrate not applied: {message}");
				bitrate_reply(409, Some(&message), 0)
			},
			Ok(Err(_)) => bitrate_reply(409, Some("The video encoder stopped"), 0),
			// No picture was encoded in time (a static VRR scene sends none): the
			// request stays staged for this generation and applies with the next
			// one, unless a newer request or a reconnect replaces it first.
			Err(_) => bitrate_reply(200, Some("Applies with the next frame"), kbps),
		}
	}
}

/// Format an IP address for use as the host part of an RTSP URL. IPv6 addresses
/// must be wrapped in brackets (`rtsp://[::1]:48010`) to be a valid URL.
fn rtsp_host(ip: IpAddr) -> String {
	match ip {
		IpAddr::V4(v4) => v4.to_string(),
		IpAddr::V6(v6) => format!("[{v6}]"),
	}
}

/// Largest live bitrate: the encoder's rate is in bits per second as a `u32`.
const MAX_LIVE_BITRATE_KBPS: u32 = u32::MAX / 1000;

/// How long `/bitrate` waits for the encoder to apply a rate before answering.
const LIVE_BITRATE_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// A `/bitrate` reply. Errors keep the `<bitrate>0</bitrate>` element the
/// reference hosts send, which the clients read before the status.
fn bitrate_reply(status_code: u16, message: Option<&str>, kbps: u32) -> Response<Full<Bytes>> {
	let message = message
		.map(|message| format!(" status_message=\"{}\"", escape_xml(message)))
		.unwrap_or_default();
	xml_response(format!(
		"<root status_code=\"{status_code}\"{message}><bitrate>{kbps}</bitrate></root>"
	))
}
