//! `/api/v1/`: the management API.
//!
//! Requests and responses are JSON; resources are the
//! `moonshine_management::dto` documents the D-Bus interface also returns.
//! Errors are `{"error": {"kind", "message"}}` with an HTTP status matching
//! the kind (see `http::management_error`). Everything except the sign-in
//! routes requires a session; changes also require its CSRF token
//! (`X-CSRF-Token`, from `GET /api/v1/auth`).
//!
//! | Route | |
//! | --- | --- |
//! | `GET auth`, `POST auth/setup`, `POST auth/login` | Sign-in state, first-run setup, sign-in |
//! | `POST auth/logout`, `POST auth/password` | Sign out; change the password (signs out other browsers) |
//! | `GET auth/sessions`, `DELETE auth/sessions/{id}` | Signed-in browsers; sign one out |
//! | `GET overview` | Server, session, pairing, clients, statistics and update status at once |
//! | `GET server`, `POST server/restart`, `GET session`, `POST session/end` | |
//! | `POST pairing/link`, `DELETE pairing/link` | A link that lets one client pair without a PIN |
//! | `GET pairing`, `POST pairing/approve`, `POST pairing/reject` | Exact request token required |
//! | `GET clients`, `POST clients/rename`, `POST clients/revoke` | |
//! | `POST clients/permissions`, `POST clients/settings` | What a client may do; how its streams differ |
//! | `GET profiles`, `POST profiles`, `POST profiles/change` | The profiles; add one; change its settings |
//! | `POST profiles/reset`, `POST profiles/delete` | Empty or delete a profile no session runs in |
//! | `POST profiles/copy`, `POST profiles/copy/cancel` | Copy a profile; stop that, or forget how it ended |
//! | `GET profiles/icons`, `POST profiles/icons` | The built-in icons; make one of an uploaded picture |
//! | `GET profiles/icon?icon=&color=` | What a profile with that icon and color shows, as a PNG |
//! | `POST profiles/main-icon` | The icon of the Main profile |
//! | `GET profiles/games` | The games that profiles can share |
//! | `GET profiles/played` | How long each profile was played, and its most played games |
//! | `GET config`, `POST config/validate`, `PUT config` | `PUT` needs the revision it edits |
//! | `GET backup`, `POST backup/check`, `POST backup/restore` | The settings in one file; a restore needs the revision that the check named |
//! | `GET library`, `GET library/artwork?key=`, `POST library/rescan`, `POST library/hidden` | |
//! | `GET events/recent`, `POST health/run`, `GET diagnostics/report`, `POST diagnostics/bundle` | |
//! | `GET history?limit&before`, `GET history/{id}`, `DELETE history` | Session history, newest first |
//! | `GET updates`, `POST updates/check`, `PUT updates/settings`, `POST updates/dismiss` | Release notifications |
//! | `GET true-hdr`, `POST true-hdr/download`, `POST true-hdr/cancel`, `POST true-hdr/remove` | NVIDIA's optional TrueHDR runtime; a download needs `accept_terms` |
//! | `GET stream` | Server-Sent Events (see `events`) |

use std::net::SocketAddr;

use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::ManagementError;
use moonshine_management::dto::{
	ClientDevice, ClientFamilyPreference, ClientPermissions, ClientProfile, ClientSettings, NewProfile, NewProfileCopy,
	ProfileSettings, UpdateStatus,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::http::{
	Body, MAX_BODY, auth_error, authenticate, changes_state, clear_cookie, error, json, json_bytes, management_error,
	no_content, read_json, read_picture, same_origin, session_cookie,
};
use crate::management::Management;
use crate::management::auth::{Auth, AuthError, AuthStatus, MAX_LIFETIME, NewSession, Session};
use crate::management::backup::Backup;
use crate::management::hub::EventKind;

/// Body limit of everything but configuration saves.
const SMALL_BODY: usize = 16 * 1024;

#[derive(Deserialize)]
struct SetupRequest {
	code: String,
	password: String,
}

#[derive(Deserialize)]
struct LoginRequest {
	password: String,
}

#[derive(Deserialize)]
struct PasswordRequest {
	current: String,
	new: String,
}

#[derive(Deserialize)]
struct PairingLinkRequest {
	device: Option<ClientDevice>,
}

#[derive(Deserialize)]
struct PairingRequest {
	client_id: String,
	request: String,
	#[serde(default)]
	pin: String,
	#[serde(default)]
	label: String,
	device: Option<ClientDevice>,
	#[serde(default)]
	family: ClientFamilyPreference,
}

#[derive(Deserialize)]
struct ClientRequest {
	fingerprint: String,
	#[serde(default)]
	label: String,
}

#[derive(Deserialize)]
struct PermissionsRequest {
	fingerprint: String,
	permissions: ClientPermissions,
}

#[derive(Deserialize)]
struct SettingsRequest {
	fingerprint: String,
	settings: ClientSettings,
}

#[derive(Deserialize)]
struct DesktopModeRequest {
	fingerprint: String,
	allowed: bool,
}

#[derive(Deserialize)]
struct ProfileClientsRequest {
	id: String,
	/// By fingerprint.
	clients: Vec<String>,
}

#[derive(Deserialize)]
struct ProfileRequest {
	id: String,
	settings: ProfileSettings,
}

#[derive(Deserialize)]
struct ResetProfileRequest {
	id: String,
	#[serde(default)]
	remove_games: bool,
}

#[derive(Deserialize)]
struct DeleteProfileRequest {
	id: String,
	#[serde(default)]
	clear_clients: bool,
}

#[derive(Deserialize)]
struct MainIconRequest {
	icon: Option<String>,
}

#[derive(Deserialize)]
struct ProfilePinRequest {
	/// `@host` for the Main profile.
	id: String,
	/// Four digits, or `null` to take the PIN away. A request without it changes nothing: it is
	/// refused, because it would open the profile.
	#[serde(deserialize_with = "given")]
	pin: Option<String>,
}

/// A field that has to be there, also when it is `null`.
fn given<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
	Option::deserialize(deserializer)
}

#[derive(Deserialize)]
struct CopyProfileRequest {
	id: String,
	#[serde(flatten)]
	copy: NewProfileCopy,
}

#[derive(Deserialize)]
struct RestoreRequest {
	backup: Value,
	/// The configuration that the plan named.
	#[serde(default)]
	revision: String,
}

#[derive(Deserialize)]
struct ValuesRequest {
	values: Value,
}

#[derive(Deserialize)]
struct SaveRequest {
	values: Value,
	revision: String,
}

#[derive(Deserialize)]
struct UpdateSettings {
	automatic: bool,
	channel: String,
}

#[derive(Deserialize)]
struct DismissRequest {
	version: String,
}

#[derive(Deserialize)]
struct TrueHdrRequest {
	/// The administrator accepted NVIDIA's license terms.
	#[serde(default)]
	accept_terms: bool,
}

/// `limit` and `before` of a history page.
fn page_query(query: Option<&str>) -> (u32, Option<i64>) {
	let mut limit = 50;
	let mut before = None;
	for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
		match &*key {
			"limit" => limit = value.parse().unwrap_or(50),
			"before" => before = value.parse().ok(),
			_ => {},
		}
	}
	(limit, before)
}

#[derive(Deserialize)]
struct HiddenRequest {
	key: String,
	hidden: bool,
}

fn agent(request: &Request<Incoming>) -> String {
	request
		.headers()
		.get(header::USER_AGENT)
		.and_then(|value| value.to_str().ok())
		.unwrap_or_default()
		.to_string()
}

fn status_json(status: AuthStatus, authenticated: Option<(&str, &Session)>) -> Value {
	json!({
		"configured": status.configured,
		"setup_pending": status.setup_pending,
		"locked": status.locked,
		"min_password_length": status.min_password_length,
		"authenticated": authenticated.is_some(),
		"csrf_token": authenticated.map(|(token, _)| Auth::csrf_token(token)),
		"session": authenticated.map(|(_, session)| json!({
			"id": session.id,
			"expires_at_ms": session.expires_at_ms,
		})),
		"api_version": moonshine_management::API_VERSION,
	})
}

/// Sign-in succeeded: the session cookie plus the new sign-in state.
fn signed_in(context: &Context, created: NewSession) -> Response<Body> {
	let mut response = json(&status_json(
		context.management.auth.status(),
		Some((&created.token, &created.session)),
	));
	response.headers_mut().insert(
		header::SET_COOKIE,
		session_cookie(&created.token, context.https, MAX_LIFETIME),
	);
	response
}

/// A request that was not carried out: the error response for it.
struct Refusal(Box<Response<Body>>);

impl From<Response<Body>> for Refusal {
	fn from(response: Response<Body>) -> Self {
		Self(Box::new(response))
	}
}

impl From<ManagementError> for Refusal {
	fn from(failure: ManagementError) -> Self {
		Self(Box::new(management_error(&failure)))
	}
}

impl From<AuthError> for Refusal {
	fn from(failure: AuthError) -> Self {
		Self(Box::new(auth_error(&failure)))
	}
}

type Answer = Result<Response<Body>, Refusal>;

pub(crate) async fn handle(context: &Context, request: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
	route(context, request, peer)
		.await
		.unwrap_or_else(|Refusal(response)| *response)
}

async fn route(context: &Context, request: Request<Incoming>, peer: SocketAddr) -> Answer {
	let method = request.method().clone();
	let path = request.uri().path().to_string();
	let Some(route) = path.strip_prefix("/api/v1/") else {
		return Err(error(StatusCode::NOT_FOUND, "not_found", "Unknown API version.").into());
	};
	let mutating = changes_state(&method);
	if let Err(reason) = same_origin(request.headers(), context.https, mutating) {
		tracing::warn!(target: "pyroshine::audit", %peer, reason, route, "Rejected a cross-origin web management request");
		return Err(error(
			StatusCode::FORBIDDEN,
			"cross_origin",
			"This request did not come from the Pyroshine page.",
		)
		.into());
	}

	// Routes available without a session.
	match (&method, route) {
		(&Method::GET, "auth") => return Ok(sign_in_state(context, &request)),
		(&Method::POST, "auth/setup") => return set_up(context, request, peer).await,
		(&Method::POST, "auth/login") => return log_in(context, request, peer).await,
		_ => {},
	}

	let (session, _token) = authenticate(context, request.headers(), mutating)?;
	SignedIn {
		context,
		management: &context.management,
		actor: format!("web:{}", session.id),
		session,
		peer,
	}
	.route(&method, route, request)
	.await
}

/// `GET auth`: what the sign-in page shows. An expired session's cookie is cleared.
fn sign_in_state(context: &Context, request: &Request<Incoming>) -> Response<Body> {
	let auth = &context.management.auth;
	let token = super::http::session_token(request.headers(), context.https);
	let session = token
		.as_deref()
		.and_then(|token| auth.authenticate(token).ok().map(|session| (token, session)));
	let mut response = json(&status_json(
		auth.status(),
		session.as_ref().map(|(token, session)| (*token, session)),
	));
	if token.is_some() && session.is_none() {
		response
			.headers_mut()
			.insert(header::SET_COOKIE, clear_cookie(context.https));
	}
	response
}

/// `POST auth/setup`: the first password, proven by the setup code.
async fn set_up(context: &Context, request: Request<Incoming>, peer: SocketAddr) -> Answer {
	let agent = agent(&request);
	let setup: SetupRequest = read_json(request, SMALL_BODY).await?;
	let auth = &context.management.auth;
	let created = auth.setup(&setup.code, &setup.password, peer.ip(), &agent).await?;
	Ok(signed_in(context, created))
}

async fn log_in(context: &Context, request: Request<Incoming>, peer: SocketAddr) -> Answer {
	let agent = agent(&request);
	let login: LoginRequest = read_json(request, SMALL_BODY).await?;
	let auth = &context.management.auth;
	let created = auth.login(&login.password, peer.ip(), &agent).await?;
	Ok(signed_in(context, created))
}

/// A request of a signed-in browser, whose CSRF token was checked if it changes anything.
struct SignedIn<'a> {
	context: &'a Context,
	management: &'a Management,
	session: Session,
	/// Names the session in the audit log and to the operations that record who asked.
	actor: String,
	peer: SocketAddr,
}

macro_rules! audit {
	($caller:expr, $action:literal $(, $($field:tt)*)?) => {
		tracing::info!(target: "pyroshine::audit", peer = %$caller.peer, session = $caller.session.id, action = $action $(, $($field)*)?, "Web management action")
	};
}

impl SignedIn<'_> {
	async fn route(self, method: &Method, route: &str, request: Request<Incoming>) -> Answer {
		let management = self.management;
		match (method, route) {
			(&Method::POST, "auth/logout") => Ok(self.log_out()),
			(&Method::POST, "auth/password") => self.change_password(request).await,
			(&Method::GET, "auth/sessions") => Ok(json(&management.auth.sessions(&self.session))),
			(&Method::DELETE, route) if route.starts_with("auth/sessions/") => {
				management
					.auth
					.revoke(&route["auth/sessions/".len()..], &self.session)?;
				Ok(no_content())
			},

			(&Method::GET, "overview") => Ok(self.overview()),
			(&Method::GET, "server") => Ok(json(&management.op_server())),
			(&Method::POST, "server/restart") => {
				audit!(self, "restart");
				management.op_restart(&self.actor)?;
				Ok(no_content())
			},
			(&Method::GET, "desktop") => Ok(json(&management.op_desktop_status().await)),
			(&Method::POST, "desktop/authorize") => {
				audit!(self, "authorize_desktop_input");
				management.op_desktop_authorize().await?;
				Ok(no_content())
			},
			(&Method::POST, "desktop/restore") => {
				audit!(self, "restore_desktop");
				Ok(json(&management.op_desktop_restore().await?))
			},
			(&Method::GET, "session") => Ok(json(&management.op_session())),
			(&Method::POST, "session/end") => {
				audit!(self, "end_session");
				management.op_end_session(&self.actor).await?;
				Ok(no_content())
			},
			(&Method::POST, "stream/token") => self.stream_token(),

			(&Method::GET, "pairing") => Ok(json(&management.op_pairing())),
			(&Method::POST, "pairing/approve") => self.approve_pairing(request).await,
			(&Method::POST, "pairing/reject") => self.reject_pairing(request).await,
			(&Method::POST, "pairing/link") => {
				let device = if request.body().size_hint().exact() == Some(0) {
					None
				} else {
					read_json::<PairingLinkRequest>(request, SMALL_BODY).await?.device
				};
				audit!(self, "create_pairing_link");
				Ok(json(&management.op_create_pairing_link(device, &self.actor)?))
			},
			(&Method::DELETE, "pairing/link") => {
				management.op_withdraw_pairing_link();
				Ok(no_content())
			},
			(&Method::GET, "clients") => Ok(json(&management.op_clients()?)),
			(&Method::POST, "clients/rename") => self.rename_client(request).await,
			(&Method::POST, "clients/permissions") => self.set_client_permissions(request).await,
			(&Method::POST, "clients/settings") => self.set_client_settings(request).await,
			(&Method::POST, "clients/desktop-mode") => self.allow_desktop_mode(request).await,
			(&Method::POST, "clients/revoke") => self.revoke_client(request).await,

			(&Method::GET, "profiles") => Ok(json(&management.op_profiles()?)),
			(&Method::GET, "profiles/games") => Ok(json(&management.op_shared_games().await)),
			(&Method::GET, "profiles/played") => Ok(json(&management.op_play_times().await?)),
			(&Method::GET, "profiles/icons") => Ok(json(&json!({ "icons": management.op_builtin_icons() }))),
			(&Method::POST, "profiles/icons") => self.add_profile_icon(request).await,
			(&Method::GET, "profiles/icon") => self.profile_icon(request.uri().query()).await,
			(&Method::POST, "profiles/main-icon") => self.set_main_profile_icon(request).await,
			(&Method::POST, "profiles/pin") => self.set_profile_pin(request).await,
			(&Method::POST, "profiles") => self.create_profile(request).await,
			(&Method::POST, "profiles/change") => self.change_profile(request).await,
			(&Method::POST, "profiles/clients") => self.set_profile_clients(request).await,
			(&Method::POST, "profiles/reset") => self.reset_profile(request).await,
			(&Method::POST, "profiles/delete") => self.delete_profile(request).await,
			(&Method::POST, "profiles/copy") => self.copy_profile(request).await,
			(&Method::POST, "profiles/copy/cancel") => {
				audit!(self, "cancel_profile_copy");
				management.op_cancel_profile_copy(&self.actor);
				Ok(no_content())
			},

			(&Method::GET, "config") => Ok(json(&json!({
				"document": management.op_config()?,
				"schema": management.op_config_schema(),
			}))),
			(&Method::POST, "config/validate") => {
				let validate: ValuesRequest = read_json(request, MAX_BODY).await?;
				Ok(json(&management.op_validate_config(&validate.values.to_string())?))
			},
			(&Method::PUT, "config") => self.save_config(request).await,

			(&Method::GET, "backup") => {
				audit!(self, "backup");
				Ok(json(&management.op_backup().await?))
			},
			(&Method::POST, "backup/check") => {
				let restore: RestoreRequest = read_json(request, MAX_BODY).await?;
				Ok(json(
					&management.op_plan_restore(&Backup::parse(restore.backup)?).await?,
				))
			},
			(&Method::POST, "backup/restore") => {
				let restore: RestoreRequest = read_json(request, MAX_BODY).await?;
				audit!(self, "restore_backup");
				let backup = Backup::parse(restore.backup)?;
				Ok(json(
					&management.op_restore(&backup, &restore.revision, &self.actor).await?,
				))
			},

			(&Method::GET, "library") => Ok(json(&management.op_library())),
			(&Method::GET, "library/artwork") => self.artwork(request.uri().query()).await,
			(&Method::POST, "library/rescan") => {
				audit!(self, "rescan_library");
				management.op_rescan_library()?;
				Ok(no_content())
			},
			(&Method::POST, "library/hidden") => self.hide_application(request).await,

			(&Method::GET, "events/recent") => Ok(json(&management.op_events())),
			(&Method::POST, "health/run") => {
				audit!(self, "run_health_check");
				Ok(json(&management.op_run_health_check().await))
			},
			(&Method::GET, "diagnostics/report") => Ok(json_bytes(management.op_diagnostic_report().await)),
			// POST: collecting is expensive and the archive holds logs, so it
			// needs the CSRF token like a change.
			(&Method::POST, "diagnostics/bundle") => self.support_bundle().await,

			(&Method::GET, "history") => {
				let (limit, before) = page_query(request.uri().query());
				Ok(json(&management.history.page(limit, before).await))
			},
			(&Method::DELETE, "history") => {
				audit!(self, "clear_history");
				management.history.clear().await?;
				Ok(no_content())
			},
			(&Method::GET, route) if route.starts_with("history/") => {
				let id = route["history/".len()..]
					.parse::<i64>()
					.map_err(|_| error(StatusCode::NOT_FOUND, "not_found", "Unknown session."))?;
				Ok(json(&management.history.entry(id).await?))
			},

			(&Method::GET, "updates") => Ok(json(&management.updates.status())),
			(&Method::POST, "updates/check") => {
				audit!(self, "check_updates");
				Ok(self.updated(&management.updates.check().await))
			},
			(&Method::PUT, "updates/settings") => {
				let settings: UpdateSettings = read_json(request, SMALL_BODY).await?;
				audit!(self, "update_settings", automatic = settings.automatic);
				Ok(self.updated(&management.updates.set(settings.automatic, &settings.channel)?))
			},
			(&Method::POST, "updates/dismiss") => {
				let dismiss: DismissRequest = read_json(request, SMALL_BODY).await?;
				Ok(self.updated(&management.updates.dismiss(&dismiss.version)?))
			},

			(&Method::GET, "true-hdr") => Ok(json(&management.true_hdr.status())),
			(&Method::POST, "true-hdr/download") => {
				let download: TrueHdrRequest = read_json(request, SMALL_BODY).await?;
				audit!(self, "download_true_hdr", terms_accepted = download.accept_terms);
				Ok(json(&management.true_hdr.start(download.accept_terms, &self.actor)?))
			},
			(&Method::POST, "true-hdr/cancel") => {
				audit!(self, "cancel_true_hdr");
				Ok(json(&management.true_hdr.cancel(&self.actor)))
			},
			(&Method::POST, "true-hdr/remove") => {
				audit!(self, "remove_true_hdr");
				Ok(json(&management.true_hdr.remove(&self.actor).await?))
			},

			(&Method::GET, "stream") => Ok(super::events::stream(self.context, self.session).await),

			(_, route) if is_known(route) => Err(error(
				StatusCode::METHOD_NOT_ALLOWED,
				"invalid",
				"This method is not supported here.",
			)
			.into()),
			_ => Err(error(StatusCode::NOT_FOUND, "not_found", "Unknown management API route.").into()),
		}
	}

	fn log_out(&self) -> Response<Body> {
		self.management.auth.logout(&self.session);
		let mut response = no_content();
		response
			.headers_mut()
			.insert(header::SET_COOKIE, clear_cookie(self.context.https));
		response
	}

	async fn change_password(&self, request: Request<Incoming>) -> Answer {
		let change: PasswordRequest = read_json(request, SMALL_BODY).await?;
		self.management
			.auth
			.change_password(&self.session, &change.current, &change.new, self.peer.ip())
			.await?;
		Ok(no_content())
	}

	fn overview(&self) -> Response<Body> {
		let management = self.management;
		json(&json!({
			"connected": true,
			"server": management.op_server(),
			"session": management.op_session(),
			"pairing": management.op_pairing(),
			"clients": management.op_clients().ok(),
			"profiles": management.profiles_snapshot().ok(),
			"stats": management.op_stats(),
			"update": management.updates.status(),
			"true_hdr": management.true_hdr.status(),
			"web": {
				"url": management.web_url(),
				"assets_version": self.context.assets.version(),
			},
		}))
	}

	/// Answers with the update status, and tells every open page about it.
	fn updated(&self, status: &UpdateStatus) -> Response<Body> {
		let document = serde_json::to_string(status).expect("management documents serialize");
		self.management.hub.publish(EventKind::Update, document);
		json(status)
	}

	/// A single-use token for the WebTransport endpoint that streams to this browser.
	fn stream_token(&self) -> Answer {
		let webtransport = self.context.webtransport.as_ref().ok_or_else(|| {
			error(
				StatusCode::NOT_FOUND,
				"stream_unavailable",
				"Streaming to the browser is off ([management] browser_streaming).",
			)
		})?;
		audit!(self, "browser_stream_token");
		let token = webtransport
			.issue_token(self.peer.ip())
			.map_err(|reason| error(StatusCode::INTERNAL_SERVER_ERROR, "stream_unavailable", &reason))?;
		Ok(json(&token))
	}

	async fn approve_pairing(&self, request: Request<Incoming>) -> Answer {
		let approval: PairingRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "approve_pairing");
		self.management.op_approve_pairing(
			&approval.client_id,
			&approval.request,
			&approval.pin,
			&approval.label,
			Some(ClientProfile {
				device: approval.device,
				family: approval.family,
				..Default::default()
			}),
			&self.actor,
		)?;
		Ok(no_content())
	}

	async fn reject_pairing(&self, request: Request<Incoming>) -> Answer {
		let rejection: PairingRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "reject_pairing");
		self.management
			.op_reject_pairing(&rejection.client_id, &rejection.request, &self.actor)?;
		Ok(no_content())
	}

	async fn rename_client(&self, request: Request<Incoming>) -> Answer {
		let rename: ClientRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "rename_client");
		self.management.op_rename_client(&rename.fingerprint, &rename.label)?;
		Ok(no_content())
	}

	async fn set_client_permissions(&self, request: Request<Incoming>) -> Answer {
		let change: PermissionsRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "set_client_permissions");
		self.management
			.op_set_client_permissions(&change.fingerprint, change.permissions, &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn set_client_settings(&self, request: Request<Incoming>) -> Answer {
		let change: SettingsRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "set_client_settings");
		self.management
			.op_set_client_settings(&change.fingerprint, change.settings, &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn allow_desktop_mode(&self, request: Request<Incoming>) -> Answer {
		let change: DesktopModeRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "allow_desktop_mode", allowed = change.allowed);
		self.management
			.op_allow_desktop_mode(&change.fingerprint, change.allowed, &self.actor)?;
		Ok(no_content())
	}

	async fn revoke_client(&self, request: Request<Incoming>) -> Answer {
		let revoke: ClientRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "revoke_client");
		self.management
			.op_revoke_client(&revoke.fingerprint, &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn create_profile(&self, request: Request<Incoming>) -> Answer {
		let new: NewProfile = read_json(request, SMALL_BODY).await?;
		audit!(self, "create_profile");
		Ok(json(&self.management.op_create_profile(new, &self.actor)?))
	}

	async fn change_profile(&self, request: Request<Incoming>) -> Answer {
		// Its list of games can be long.
		let change: ProfileRequest = read_json(request, MAX_BODY).await?;
		audit!(self, "change_profile", profile = change.id);
		let changed = self
			.management
			.op_change_profile(&change.id, change.settings, &self.actor)?;
		Ok(json(&changed))
	}

	async fn set_profile_clients(&self, request: Request<Incoming>) -> Answer {
		// A fingerprint for each paired client.
		let change: ProfileClientsRequest = read_json(request, MAX_BODY).await?;
		audit!(self, "set_profile_clients", profile = change.id);
		self.management
			.op_set_profile_clients(&change.id, &change.clients, &self.actor)?;
		Ok(no_content())
	}

	/// `POST profiles/icons`: the body is the picture's file.
	async fn add_profile_icon(&self, request: Request<Incoming>) -> Answer {
		let upload = read_picture(request).await?;
		audit!(self, "add_profile_icon", bytes = upload.len());
		let icon = self.management.op_add_profile_icon(upload, &self.actor).await?;
		Ok(json(&json!({ "icon": icon })))
	}

	/// `GET profiles/icon?icon=&color=`. An address never gets another picture, but for a version with other
	/// built-in ones.
	async fn profile_icon(&self, query: Option<&str>) -> Answer {
		let find = |wanted: &str| {
			url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
				.find(|(name, _)| name == wanted)
				.map(|(_, value)| value.into_owned())
		};
		let icon = find("icon").unwrap_or_default();
		Ok(png(self.management.op_profile_icon(icon, find("color")).await?))
	}

	async fn set_main_profile_icon(&self, request: Request<Incoming>) -> Answer {
		let change: MainIconRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "set_main_profile_icon");
		self.management.op_set_main_profile_icon(change.icon, &self.actor)?;
		Ok(no_content())
	}

	async fn set_profile_pin(&self, request: Request<Incoming>) -> Answer {
		let change: ProfilePinRequest = read_json(request, SMALL_BODY).await?;
		// Never the PIN.
		audit!(self, "set_profile_pin", profile = change.id, set = change.pin.is_some());
		self.management
			.op_set_profile_pin(&change.id, change.pin.as_deref(), &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn reset_profile(&self, request: Request<Incoming>) -> Answer {
		let reset: ResetProfileRequest = read_json(request, SMALL_BODY).await?;
		audit!(
			self,
			"reset_profile",
			profile = reset.id,
			remove_games = reset.remove_games
		);
		self.management
			.op_reset_profile(&reset.id, reset.remove_games, &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn delete_profile(&self, request: Request<Incoming>) -> Answer {
		let delete: DeleteProfileRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "delete_profile", profile = delete.id);
		self.management
			.op_delete_profile(&delete.id, delete.clear_clients, &self.actor)
			.await?;
		Ok(no_content())
	}

	async fn copy_profile(&self, request: Request<Incoming>) -> Answer {
		let CopyProfileRequest { id, copy } = read_json(request, SMALL_BODY).await?;
		audit!(self, "copy_profile", profile = id, reset = copy.reset);
		self.management.op_copy_profile(&id, copy, &self.actor).await?;
		Ok(no_content())
	}

	async fn save_config(&self, request: Request<Incoming>) -> Answer {
		let save: SaveRequest = read_json(request, MAX_BODY).await?;
		audit!(self, "save_config");
		let outcome = self
			.management
			.op_save_config(&save.values.to_string(), &save.revision, &self.actor)
			.await?;
		Ok(json(&outcome))
	}

	async fn hide_application(&self, request: Request<Incoming>) -> Answer {
		let hidden: HiddenRequest = read_json(request, SMALL_BODY).await?;
		audit!(self, "set_application_hidden", hidden = hidden.hidden);
		self.management
			.op_set_application_hidden(&hidden.key, hidden.hidden)
			.await?;
		Ok(no_content())
	}

	/// `GET library/artwork?key=`: the box art of an application.
	async fn artwork(&self, query: Option<&str>) -> Answer {
		let key = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
			.find(|(name, _)| name == "key")
			.map(|(_, value)| value.into_owned())
			.unwrap_or_default();
		// The page versions the address with the catalog generation.
		Ok(png(self.management.op_library_artwork(&key).await?))
	}

	async fn support_bundle(&self) -> Answer {
		audit!(self, "support_bundle");
		let archive = self.management.op_support_bundle().await?;
		let seconds = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map_or(0, |elapsed| elapsed.as_secs());
		let name = moonshine_management::support_bundle_name(seconds);
		let mut response = Response::new(super::http::body(archive));
		let headers = response.headers_mut();
		headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
		headers.insert(
			header::CONTENT_DISPOSITION,
			HeaderValue::from_str(&format!("attachment; filename=\"{name}.tar.gz\"")).expect("bundle names are ASCII"),
		);
		Ok(response)
	}
}

/// A picture that the browser keeps for a day, for this user alone.
fn png(png: Vec<u8>) -> Response<Body> {
	let mut response = Response::new(super::http::body(png));
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
	headers.insert(
		header::CACHE_CONTROL,
		HeaderValue::from_static("private, max-age=86400"),
	);
	response
}

fn is_known(route: &str) -> bool {
	const ROUTES: &[&str] = &[
		"auth",
		"auth/setup",
		"auth/login",
		"auth/logout",
		"auth/password",
		"auth/sessions",
		"overview",
		"server",
		"server/restart",
		"desktop",
		"desktop/authorize",
		"desktop/restore",
		"session",
		"session/end",
		"pairing",
		"pairing/approve",
		"pairing/link",
		"pairing/reject",
		"clients",
		"clients/desktop-mode",
		"clients/permissions",
		"clients/rename",
		"clients/revoke",
		"clients/settings",
		"backup",
		"backup/check",
		"backup/restore",
		"profiles",
		"profiles/change",
		"profiles/clients",
		"profiles/copy",
		"profiles/copy/cancel",
		"profiles/delete",
		"profiles/games",
		"profiles/icon",
		"profiles/icons",
		"profiles/main-icon",
		"profiles/pin",
		"profiles/played",
		"profiles/reset",
		"config",
		"config/validate",
		"library",
		"library/artwork",
		"library/rescan",
		"library/hidden",
		"events/recent",
		"health/run",
		"diagnostics/report",
		"diagnostics/bundle",
		"history",
		"updates",
		"updates/check",
		"updates/settings",
		"updates/dismiss",
		"true-hdr",
		"true-hdr/download",
		"true-hdr/cancel",
		"true-hdr/remove",
		"stream",
		"stream/token",
	];
	ROUTES.contains(&route) || route.starts_with("auth/sessions/") || route.starts_with("history/")
}
