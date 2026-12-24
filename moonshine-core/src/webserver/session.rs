//! `/launch`, `/resume`, `/cancel` and `/bitrate`.

use crate::session::client_observation::{FamilyHint, Field, HttpObservation, HttpPhase};
use crate::session::{
	APP_LAUNCH_HTTP_TIMEOUT_SECS, ClientOptions, SessionContext, SessionKeyData, SessionKeys, SessionScope,
	application::SessionMode,
	error::SessionError,
	failure::{Problem, SessionFailure},
	keys::RtspKeyError,
	manager::LiveBitrateRefusal,
	steam_instance::runs_steam,
	stream::video::rate::{RateState, RateUpdate},
};
use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use std::{
	borrow::Cow,
	collections::HashMap,
	net::{IpAddr, SocketAddr},
};

use super::Webserver;
use super::client_list::{Place, Read, follows_client};
use super::parameters::{LaunchRequest, observe_http, request_keys, resume_parameters};
use super::replacement::REPLACEMENT_CONFIRMATION;
use super::responses::{Rejection, bad_request, escape_xml, xml_document, xml_error, xml_response};

/// Why a `/launch` did not start its application.
enum LaunchError {
	/// The request itself was refused.
	Rejected(Rejection),
	/// The application or its session could not start.
	Failed { title: String, failure: SessionFailure },
}

impl From<Rejection> for LaunchError {
	fn from(rejection: Rejection) -> Self {
		Self::Rejected(rejection)
	}
}

/// What Nightjar shows once the stream runs (`<clientWarning>`): a code it knows
/// and the text. Other clients ignore it.
#[derive(Debug)]
pub(super) struct ClientWarning {
	pub(super) code: &'static str,
	pub(super) message: Cow<'static, str>,
}

const STEAM_ACCOUNT_KEPT: ClientWarning = ClientWarning {
	code: "steam_account_kept",
	message: Cow::Borrowed(
		"This game runs with the Steam account it started with, not with the one for this device. \
		 To change that, quit the game and start it again.",
	),
};

/// The answer to a request for an application that is not in the client's list.
pub(super) fn unknown_application(id: i32) -> Rejection {
	Rejection::invalid(format!("Couldn't find application with ID {id}."))
}

/// The answer to a request for a session that the client may not touch.
pub(super) fn other_owner() -> Rejection {
	Rejection::new(403, "Another device is using this PC")
}

impl Webserver {
	/// The sessions the client's permissions let it end, replace or resume.
	pub(super) fn session_scope(&self, client: &str) -> SessionScope {
		if self.client_manager.permissions(client).other_sessions {
			SessionScope::Any
		} else {
			SessionScope::OwnedBy(client.to_owned())
		}
	}

	/// Leave out what the operator does not offer or allow the client, and add
	/// its settings and what it last switched for `application`.
	pub(super) fn grant_options(
		&self,
		mut options: ClientOptions,
		client: &str,
		application: Option<i32>,
	) -> ClientOptions {
		if let Some(application) = application {
			options.remembered_listening = self.listening_choices.of(client, application);
		}
		options.settings = self.client_manager.settings(client);
		options.launch_curtain &= self.offers.launch_curtain;
		if !self.client_manager.permissions(client).controllers {
			options.controllers.clear();
		}
		options
	}

	/// What `client`, which resumed the session, should know: Steam runs with
	/// another account than if this client had started it, or games changed on
	/// this PC under the session's profile.
	pub(super) async fn resume_warning(&self, client: &str) -> Option<ClientWarning> {
		let session = self.session_manager.get_session_context().await?;
		let list = self.client_list(client, Read::Last).await;
		let differs = self.starts_elsewhere(&list, &session);
		if differs && runs_steam(&session.application.command) {
			return Some(STEAM_ACCOUNT_KEPT);
		}
		let profiles = self.session_manager.profiles()?;
		let games = profiles.replaced_games(session.application.profile.as_deref());
		(!games.is_empty()).then(|| ClientWarning {
			code: "shared_game_changed",
			message: format!(
				"{} changed on this PC in the meantime. If it does not work, quit it and start it again.",
				games.join(", ")
			)
			.into(),
		})
	}

	/// Apply the stored permissions of the session's client, which may send no
	/// input before.
	async fn apply_permissions(&self) {
		self.session_manager
			.refresh_permissions(|owner| self.client_manager.permissions(owner))
			.await;
	}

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
	) -> Result<bool, Rejection> {
		use crate::session::stream::encryption::EncryptionMode;
		let corever = params
			.get("corever")
			.map(|value| value.parse::<u32>())
			.transpose()
			.map_err(|_| Rejection::invalid("Invalid corever in launch/resume request"))?
			.unwrap_or(0);
		let encrypted = corever >= 1;
		if !encrypted && self.encryption_policy.mode_for(peer.ip()) == EncryptionMode::Mandatory {
			return Err(Rejection::new(
				403,
				"Encryption is mandatory for this host but unsupported by the client",
			));
		}
		Ok(encrypted)
	}

	/// Admission is independent of the media policy: even a LAN mode-0
	/// client negotiating encrypted RTSP must supply a fresh key.
	pub(super) async fn reserve_rtsp_key(&self, keys: &SessionKeyData) -> Result<(), Rejection> {
		self.session_manager
			.reserve_rtsp_key(keys)
			.await
			.map_err(|error| match error {
				RtspKeyError::Reused => {
					Rejection::invalid("Encrypted RTSP requires a fresh session key; reconnect with a new key")
				},
				RtspKeyError::NotReserved => Rejection::new(500, "Internal encrypted RTSP key admission error"),
			})
	}

	/// Use only the operator's label attached to the authenticated certificate.
	/// Unlabelled clients have no name; never export their fingerprint,
	/// caller-supplied uniqueid or a guessed hostname.
	pub(super) fn launch_client_name(&self, fingerprint: &str) -> String {
		self.client_manager
			.persistent_state()
			.paired_client_label(fingerprint)
			.ok()
			.flatten()
			.and_then(|label| crate::clients::normalize_client_label(&label).ok().flatten())
			.unwrap_or_default()
	}

	/// The response to an accepted `/launch` or `/resume`: `element` and where
	/// the client continues with RTSP.
	fn session_started(
		&self,
		element: &str,
		local_address: Option<SocketAddr>,
		encrypted_rtsp: bool,
		warning: Option<ClientWarning>,
	) -> Response<Full<Bytes>> {
		let session_url = local_address.map_or_else(String::new, |address| {
			let scheme = if encrypted_rtsp { "rtspenc" } else { "rtsp" };
			format!(
				"<sessionUrl0>{scheme}://{}:{}</sessionUrl0>",
				rtsp_host(address.ip()),
				self.rtsp_port
			)
		});
		let warning = warning.map_or_else(String::new, |ClientWarning { code, message }| {
			let message = escape_xml(&message);
			format!("<clientWarning>{code}</clientWarning><clientWarningMessage>{message}</clientWarningMessage>")
		});
		// Keep GameStream's element order.
		xml_document(match element {
			"resume" => format!("<root status_code=\"200\">{session_url}<resume>1</resume>{warning}</root>"),
			_ => format!("<root status_code=\"200\"><{element}>1</{element}>{session_url}</root>"),
		})
	}

	pub(super) async fn launch(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		client: &str,
		agent: FamilyHint,
	) -> Response<Full<Bytes>> {
		let mut observation = observe_http(&params, HttpPhase::Launch, agent, true);
		// Validate every negotiated value before the session is touched.
		let request = match self.launch_request(&mut params, peer_address) {
			Ok(request) => request,
			Err(rejection) => return rejection.response(),
		};
		let encrypted_rtsp = request.encrypted_rtsp;
		if let Err(rejection) =
			self.observe_paired_profile(&mut observation, Some(client), peer_address.ip())
		{
			return rejection.response();
		}
		match self
			.start_application(request, peer_address, client, observation)
			.await
		{
			Ok(()) => self.session_started("gamesession", local_address, encrypted_rtsp, None),
			Err(LaunchError::Rejected(rejection)) => rejection.response(),
			Err(LaunchError::Failed { title, failure }) => self.launch_failed(&title, &failure),
		}
	}

	fn launch_request(
		&self,
		params: &mut HashMap<String, String>,
		peer_address: SocketAddr,
	) -> Result<LaunchRequest, Rejection> {
		let application_id = LaunchRequest::application_id(params)?;
		let display = LaunchRequest::display(params)?;
		let encrypted_rtsp = self.rtsp_encryption(params, peer_address)?;
		LaunchRequest::parse(params, application_id, display, encrypted_rtsp)
	}

	fn observe_paired_profile(
		&self,
		observation: &mut HttpObservation,
		identity: Option<&str>,
		peer: IpAddr,
	) -> Result<(), Rejection> {
		if let Some(identity) = identity {
			observation.profile = Some(
				self.client_manager
					.persistent_state()
					.client_settings(identity)
					.map_err(|error| {
						tracing::warn!(%error, "Cannot read the paired client's profile");
						Rejection::new(503, "Pairing state is unavailable")
					})?
					.stream_profile
					.unwrap_or_default(),
			);
			observation.server_info_agent = self.client_manager.take_server_info(identity, peer);
		}
		Ok(())
	}

	/// Start the requested application, replacing the running one if the client
	/// confirmed that. Returns once it runs and waits for RTSP.
	async fn start_application(
		&self,
		request: LaunchRequest,
		peer_address: SocketAddr,
		client: &str,
		observation: HttpObservation,
	) -> Result<(), LaunchError> {
		let application_id = request.application_id;
		// The session takes its own copy of the entry: later catalog refreshes
		// cannot change or stop what this launch starts.
		let list = self.client_list(client, Read::Now).await;
		let places = list.places(application_id);
		let Some(first) = places.first() else {
			return Err(unknown_application(application_id).into());
		};
		// The player chooses in the stream, or types the PIN of the one profile there. Until then it
		// is the first one's, in no profile.
		let asks = self.asks(&places);
		let place = Place {
			profile: first.profile.clone().filter(|_| !asks),
			entry: first.entry,
		};
		let entry = place.entry;
		let mut application = entry.application.clone();
		if application.profile != place.profile {
			tracing::info!(profile = place.profile, "Steam runs in this client's profile");
			application.profile = place.profile;
		}
		let mut launch_metadata = request.metadata;
		launch_metadata.set_application(entry);
		launch_metadata.client_name = self.launch_client_name(client);
		let selection = asks
			.then(|| self.profile_selection(application.title.clone(), places))
			.transpose()
			.map_err(|error| {
				tracing::error!(%error, "Cannot prepare the selection of a profile");
				Rejection::new(503, "The selection of a profile could not be shown")
			})?;
		launch_metadata.selection.clone_from(&selection);

		let options = self.grant_options(request.options, client, Some(application_id));
		let scope = self.session_scope(client);
		if !self.session_manager.admits_scope(&scope).await {
			return Err(other_owner().into());
		}
		// A client that starts something else, or the same again, leaves the selection that it did not
		// make. Nothing runs yet, so there is nothing to ask.
		if let Some(selection) = self.session_manager.selection().await
			&& self
				.session_manager
				.admits_scope(&SessionScope::OwnedBy(client.to_owned()))
				.await
		{
			self.session_manager.end_selection(&selection, None).await;
		}
		let replaced = self.confirm_replacement(application_id, client).await?;
		// Do not consume a key on the initial replacement prompt. Once the
		// request is complete, reject stale keys before stopping the old app.
		self.reserve_rtsp_key(&request.keys).await?;
		if let Some(running) = replaced {
			tracing::info!(
				running,
				requested = application_id,
				"Client confirmed replacing the running application"
			);
			match self.session_manager.stop_session_if_application(running, &scope).await {
				Ok(_) => {},
				Err(SessionError::OtherOwner) => return Err(other_owner().into()),
				Err(_) => return Err(Rejection::new(503, "Failed to stop the running application").into()),
			}
		}

		// An explicit HLG hint cannot initialize the virtual output as PQ.
		let hdr =
			request.hdr_mode == Some(true) && (!application.mode.is_game() || observation.hdr_mode != Field::Value(2));
		if application.mode == SessionMode::Desktop && hdr {
			// The client negotiates its codec profile before it launches. The
			// stream keeps that format and carries the desktop's SDR frames
			// (see `LaunchedSession::apply_output_mode`).
			tracing::info!("Desktop Mode streams SDR content; the client's HDR request falls back to SDR");
		}

		let used = follows_client(&entry.application).then(|| application.profile.clone());
		let title = application.title.clone();
		let failed = |failure| LaunchError::Failed {
			title: title.clone(),
			failure,
		};
		self.session_manager
			.initialize_session_observed(
				SessionContext {
					application,
					application_id,
					launch_metadata,
					resolution: (request.display.width, request.display.height),
					refresh_rate: request.display.refresh_rate,
					keys: SessionKeys::Keys(request.keys),
					audio_channels: request.audio_channels,
					audio_channel_mask: request.audio_channel_mask,
					hdr,
					hdr_mode: request.hdr_mode,
					output_luminance: None,
					client_ip: peer_address.ip(),
					client_identity: Some(client.to_owned()),
					options,
					browser: None,
				},
				observation,
			)
			.await
			.map_err(failed)?;
		self.apply_permissions().await;
		// Before the launch: that goes on if the client does not wait for it, and then somebody still has to
		// hear the player. If the launch fails, there is no selection any more.
		let chooses = selection.is_some();
		if let Some(selection) = selection {
			tokio::spawn(
				self.clone()
					.follow_selection(selection, client.to_owned(), application_id),
			);
		}

		let launched = tokio::time::timeout(
			std::time::Duration::from_secs(APP_LAUNCH_HTTP_TIMEOUT_SECS),
			self.session_manager.launch_session(),
		)
		.await
		.unwrap_or_else(|_| {
			tracing::error!("Timed out waiting for application launch result.");
			Err(SessionFailure::new(
				"launch_timeout",
				format!("{title} did not finish launching within {APP_LAUNCH_HTTP_TIMEOUT_SECS} seconds."),
			)
			.with_hint(
				"A pre_command or prep_command may be waiting for something; check the application's hooks and the service log.",
			))
		});
		if let Err(failure) = launched {
			// Clean up the partially-initialized session to allow retries.
			let _ = self.session_manager.stop_session().await;
			return Err(failed(failure));
		}
		if let Some(profile) = used.filter(|_| !chooses) {
			self.remember_profile(client, profile);
		}
		Ok(())
	}

	/// Note that the client used `profile` last, or the Main profile, if it has the choice.
	pub(super) fn remember_profile(&self, client: &str, profile: Option<String>) {
		let settings = self.client_manager.settings(client);
		if settings.profile == profile || settings.profile_choices.len() < 2 {
			return;
		}
		if let Err(error) = self.client_manager.remember_profile(client, profile) {
			// It plays all the same.
			tracing::error!(%error, "Cannot save which profile a client used last");
		}
	}

	/// The running application a launch of `application_id` replaces, if any.
	///
	/// Another application is replaced only once this client confirms by
	/// repeating the request (Vibepollo's protocol, which Nightjar follows
	/// instead of cancelling first). Other clients cancel first and never reach
	/// this; without confirmation the launch reports the session.
	async fn confirm_replacement(&self, application_id: i32, client: &str) -> Result<Option<i32>, Rejection> {
		let Some(running) = self.session_manager.session_view().await else {
			return Ok(None);
		};
		if running.application_id == application_id {
			return Ok(None);
		}
		let confirmed = self
			.replacements
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.arm_or_confirm(client, running.epoch, application_id, std::time::Instant::now());
		if confirmed {
			return Ok(Some(running.application_id));
		}
		tracing::info!(
			running = running.application_id,
			requested = application_id,
			"Launch of another application awaits the client's confirmation"
		);
		Err(Rejection::new(410, REPLACEMENT_CONFIRMATION))
	}

	pub(super) async fn resume(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		client: &str,
		agent: FamilyHint,
	) -> Response<Full<Bytes>> {
		match self.resume_session(&mut params, peer_address, client, agent).await {
			Ok(encrypted_rtsp) => {
				let warning = self.resume_warning(client).await;
				self.session_started("resume", local_address, encrypted_rtsp, warning)
			},
			Err(rejection) => rejection.response(),
		}
	}

	/// Give the session to the requesting client; returns whether its RTSP is
	/// encrypted.
	async fn resume_session(
		&self,
		params: &mut HashMap<String, String>,
		peer_address: SocketAddr,
		client: &str,
		agent: FamilyHint,
	) -> Result<bool, Rejection> {
		// The whole request is validated before the session manager publishes
		// keys or rotates authorization, so a malformed resume changes nothing.
		let encrypted_rtsp = self.rtsp_encryption(params, peer_address)?;
		let keys = request_keys(params, "resume")
			.map_err(Rejection::invalid)?
			.with_rtsp_encryption(encrypted_rtsp);
		let mut observation = observe_http(params, HttpPhase::Resume, agent, true);
		let mut request = resume_parameters(params, client, self.session_scope(client))?;
		let (_, session) = self.session_manager.client_session(client).await;
		let application = session.map(|session| session.application_id);
		request.options = self.grant_options(request.options, client, application);
		// Do not consume the key when nothing runs: the client answers this by
		// launching instead, and Nightjar sends the same key again for that.
		if self.session_manager.nothing_to_resume().await {
			return Err(nothing_to_resume());
		}
		if !self.session_manager.admits_scope(&request.scope).await {
			return Err(other_owner());
		}
		request.scope = self.sessions_of(client).await?;
		self.observe_paired_profile(&mut observation, Some(client), peer_address.ip())?;
		request.observation = Some(observation);
		// Complete admission before rotating the current authorization or keys.
		self.reserve_rtsp_key(&keys).await?;
		// A session that ended meanwhile is reported below.
		let _ = self.session_manager.make_way(client).await;
		self.session_manager
			.resume_session(keys, request, peer_address.ip())
			.await
			.map_err(|error| match error {
				// It ended since the check above.
				SessionError::NoSession | SessionError::Stopping => nothing_to_resume(),
				SessionError::OtherOwner => other_owner(),
				error => {
					tracing::warn!(%error, "Cannot resume the session");
					Rejection::invalid("Failed to update session keys")
				},
			})?;
		self.apply_permissions().await;
		Ok(encrypted_rtsp)
	}

	/// End the session, if it is the client's own or its permissions cover
	/// other clients' sessions and it is one of [`Self::sessions_to_end`].
	pub(super) async fn cancel(&self, client: &str) -> Response<Full<Bytes>> {
		// Nothing runs while the player still chooses a profile, so whoever may end the sessions of others
		// may end that: some clients do so before they start something themselves.
		let sessions = match self.session_manager.selection().await {
			Some(_) => Ok(self.session_scope(client)),
			None => self.sessions_to_end(client).await,
		};
		let (scope, refusal) = match sessions {
			Ok(scope) => (scope, other_owner()),
			Err(refusal) => (SessionScope::OwnedBy(client.to_owned()), refusal),
		};
		if let Err(error) = self.session_manager.stop_session_in_scope(&scope).await {
			if matches!(error, SessionError::OtherOwner) {
				return refusal.response();
			}
			let message = "Failed to stop session".to_string();
			tracing::warn!(%error, "{message}");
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
		client: &str,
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
		match self.apply_live_bitrate(client, kbps).await {
			Ok(LiveBitrate::Applied(accepted)) => bitrate_reply(200, None, accepted),
			Ok(LiveBitrate::Staged) => bitrate_reply(200, Some("Applies with the next frame"), kbps),
			Err((status, message)) => bitrate_reply(status, Some(&message), 0),
		}
	}

	/// Change the bitrate of the client's own stream, and wait until the encoder
	/// took it. Fails with the status and message for the client.
	pub(super) async fn apply_live_bitrate(&self, client: &str, kbps: u32) -> Result<LiveBitrate, (u16, String)> {
		let update = match self
			.session_manager
			.client_set_bitrate(client, kbps.saturating_mul(1000))
			.await
		{
			Ok(update) => update,
			Err(refusal @ LiveBitrateRefusal::NoStream) => return Err((404, refusal.to_string())),
			Err(refusal) => return Err((409, refusal.to_string())),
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
				Ok(LiveBitrate::Applied(accepted))
			},
			Ok(Ok(update)) => {
				let message = update
					.error
					.unwrap_or_else(|| "The bitrate was replaced by a newer request or a reconnect".into());
				tracing::info!(requested_kbps = kbps, state = ?update.state, "Live bitrate not applied: {message}");
				Err((409, message))
			},
			Ok(Err(_)) => Err((409, "The video encoder stopped".into())),
			// No picture was encoded in time (a static VRR scene sends none): the
			// request stays staged for this generation and applies with the next
			// one, unless a newer request or a reconnect replaces it first.
			Err(_) => Ok(LiveBitrate::Staged),
		}
	}
}

/// The answer to a `/resume` while no session runs or the running one is
/// ending. GameStream clients recognize Sunshine's status and launch instead.
fn nothing_to_resume() -> Rejection {
	Rejection::new(503, "No running app to resume")
}

/// Format an IP address for use as the host part of an RTSP URL. IPv6 addresses
/// must be wrapped in brackets (`rtsp://[::1]:48010`) to be a valid URL.
fn rtsp_host(ip: IpAddr) -> String {
	match ip {
		IpAddr::V4(v4) => v4.to_string(),
		IpAddr::V6(v6) => format!("[{v6}]"),
	}
}

/// What became of a live bitrate.
pub(super) enum LiveBitrate {
	/// The encoder runs with this many kbps.
	Applied(u32),
	/// It takes effect with the next frame.
	Staged,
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
