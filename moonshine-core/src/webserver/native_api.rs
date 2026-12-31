//! Rubylight's native API (`/api/native/v1`), as far as Pyroshine serves it:
//! what this host offers a paired client, its games, and the running session.
//!
//! Nightjar reads the capabilities, the library and the session together and
//! treats them as one answer, so none of the three may be served without the
//! others. It takes a library it cannot read for a PC without games, and matches
//! games to `/applist` by their Moonlight ID: that list has no UUIDs, because
//! Nightjar would then look for a game's saved settings under the UUID only.
//!
//! Everything here is for the certificate of a paired client; the
//! `uniqueid` and `uuid` it adds to every query are ignored. Refusals carry the
//! real HTTP status, unlike GameStream's (`responses`).

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::client_list::Read;
use super::responses::json_response;
use super::{Caller, Webserver};
use crate::app_scanner::play_data::{PlayRecords, record_key};
use crate::app_scanner::updates::{GameUpdates, UpdateState, steam_runs};
use crate::app_scanner::{CatalogEntry, CatalogSnapshot, Origin, ScannerKind, app_uuid};
use crate::sandbox::FreezeError;
use crate::session::SessionScope;
use crate::session::error::SessionError;
use crate::session::manager::{ClientCurtain, ClientSession, SessionOwner};
use crate::session::pause::GamePause;
use crate::session::status::SessionPhase;
use crate::session::stream::control::{CurtainPhase, ShownCurtain};

pub(super) const PREFIX: &str = "/api/native/v1/";
/// `NativeApiVersion` in `/serverinfo`.
pub(crate) const VERSION: u32 = 1;

/// No request needs more.
const MAX_BODY: usize = 16 * 1024;

#[derive(Debug)]
pub(super) struct Refusal {
	status: StatusCode,
	/// What clients branch on.
	code: &'static str,
	/// What they show.
	pub(super) message: String,
}

impl Refusal {
	pub(super) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
		Self {
			status,
			code,
			message: message.into(),
		}
	}

	#[cfg(test)]
	pub(super) fn status(&self) -> StatusCode {
		self.status
	}

	pub(super) fn not_offered() -> Self {
		Self::new(StatusCode::NOT_FOUND, "not_found", "This PC does not offer that.")
	}

	pub(super) fn no_session() -> Self {
		Self::new(StatusCode::CONFLICT, "no_session", "Nothing is running on this PC.")
	}

	fn not_owner() -> Self {
		Self::new(
			StatusCode::CONFLICT,
			"not_session_owner",
			"Another device is using this PC.",
		)
	}

	fn response(self) -> Response<Full<Bytes>> {
		let error = json!({
			"code": self.code,
			"message": self.message,
			"setting": null,
			"retry_after_ms": null,
		});
		json_response(self.status, &json!({ "error": error }))
	}
}

pub(super) type Answer = Result<Response<Full<Bytes>>, Refusal>;

impl Webserver {
	/// A request under [`PREFIX`].
	pub(super) async fn native_api(
		&self,
		request: Request<hyper::body::Incoming>,
		caller: &Caller,
	) -> Response<Full<Bytes>> {
		self.answer_native(request, caller)
			.await
			.unwrap_or_else(Refusal::response)
	}

	async fn answer_native(&self, request: Request<hyper::body::Incoming>, caller: &Caller) -> Answer {
		// Nobody else's body is read.
		self.require_paired(caller)?;
		let route = request.uri().path().strip_prefix(PREFIX).unwrap_or_default().to_owned();
		let known = request
			.headers()
			.get(header::IF_NONE_MATCH)
			.and_then(|tag| tag.to_str().ok())
			.map(str::to_owned);
		let method = request.method().clone();
		let body = match method {
			Method::POST => read_body(request, self.limits.header_read_timeout).await?,
			_ => Bytes::new(),
		};
		// A session may not end or change while its client's trust is revoked. The gate comes after
		// the body: a client that never sends it would hold up its own revocation, and with it
		// every other device's launch, resume and quit.
		let authorization = if method == Method::GET {
			None
		} else {
			let gate = self.client_manager.authorization_gate.read().await;
			// The client may have been revoked since.
			self.require_paired(caller)?;
			Some(gate)
		};
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		let permissions = self.client_manager.permissions(client);
		if let (&Method::POST, Some(action)) = (&method, route.strip_prefix("power/")) {
			return self.power_action(client, permissions, action, &body).await;
		}
		if let (&Method::POST, "stream/doctor/apply") = (&method, route.as_str()) {
			return self.apply_remedy(client, permissions, &body).await;
		}
		if let (&Method::GET | &Method::POST, Some(action)) = (&method, route.strip_prefix("pairing/")) {
			if (action == "requests") != (method == Method::GET) {
				return Err(Refusal::not_offered());
			}
			// Waits for the new client, which must not hold a revocation up.
			drop(authorization);
			return self.device_approval(client, permissions, action, &body).await;
		}
		if let (&Method::POST, "audio/settings") = (&method, route.as_str()) {
			return self.change_listening(client, &body).await;
		}
		no_arguments(&body)?;
		// What the client may do with the session, not in general.
		let mut permissions = permissions;
		let mut sessions = self.session_scope(Some(client));
		if route.starts_with("session") && permissions.other_sessions {
			sessions = self
				.sessions_of(client)
				.await
				.unwrap_or_else(|_| SessionScope::OwnedBy(client.to_owned()));
			permissions.other_sessions = !matches!(sessions, SessionScope::OwnedBy(_));
		}
		match (method, route.as_str()) {
			(Method::GET, "audio") => self.listening(client).await,
			(Method::GET, "capabilities") => Ok(json_response(StatusCode::OK, &self.capabilities(permissions).await)),
			(Method::GET, "stream/doctor") => self.examine_stream(client, permissions).await,
			(Method::GET, "power") => self.power_offer(client, permissions).await,
			(Method::GET, "library") => self.native_library(client, known.as_deref()).await,
			(Method::GET, "wake") => super::wake::status(caller.local_address.map(|local| local.ip())).await,
			(Method::GET, "session") => self.native_session(client, permissions).await,
			(Method::GET, "session/curtain") if self.offers.launch_curtain => self.curtain(client, permissions).await,
			(Method::POST, "session/curtain/dismiss") if self.offers.launch_curtain => {
				match self.session_manager.lift_curtain(client).await {
					Ok(()) => self.curtain(client, permissions).await,
					Err(SessionError::NoSession) => Err(Refusal::no_session()),
					Err(_) => Err(Refusal::not_owner()),
				}
			},
			(Method::POST, "session/continue-here") => self.continue_here(client, permissions).await,
			(Method::POST, "session/disconnect") => self.end_stream(client, permissions).await,
			// Promises that the game keeps running. Game Mode's lives in its session
			// and never took this PC's screen or sound: only the stream has to end.
			(Method::POST, "session/end") => {
				let (_, session) = self.session_manager.client_session(client).await;
				match session {
					Some(session) if session.desktop && session.owner == SessionOwner::You => {
						self.end_session(client, permissions, &sessions).await
					},
					_ => self.end_stream(client, permissions).await,
				}
			},
			(Method::POST, "session/close-game") => {
				// As for `/cancel`, that may be one that the client cannot go on with.
				let sessions = self.sessions_to_end(client).await;
				let sessions = sessions.unwrap_or_else(|_| SessionScope::OwnedBy(client.to_owned()));
				self.end_session(client, permissions, &sessions).await
			},
			(Method::GET, "session/suspend") => {
				let (_, session) = self.session_manager.client_session(client).await;
				let session = session.filter(|session| may_act(session, permissions));
				Ok(json_response(StatusCode::OK, &suspend_status(session.as_ref(), None)))
			},
			(Method::POST, "session/suspend" | "session/resume") => {
				let (_, session) = self.session_manager.client_session(client).await;
				if session.as_ref().is_some_and(|session| !may_act(session, permissions)) {
					return Ok(json_response(StatusCode::OK, &suspend_status(None, Some("not_owner"))));
				}
				let refused = match session.as_ref().and_then(|session| session.pause.as_ref()) {
					Some(pause) => pause_application(pause, route == "session/suspend").await,
					// The status says why.
					None => None,
				};
				Ok(json_response(
					StatusCode::OK,
					&suspend_status(session.as_ref(), refused),
				))
			},
			_ => Err(Refusal::not_offered()),
		}
	}

	fn require_paired(&self, caller: &Caller) -> Result<(), Refusal> {
		match self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			None => Ok(()),
			Some(_) => Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"not_paired",
				"This device is not paired with this PC.",
			)),
		}
	}

	/// How far the start of the application is, as the control stream tells it.
	async fn curtain(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let curtain = self.session_manager.client_curtain(client).await;
		Ok(json_response(
			StatusCode::OK,
			&curtain_view(curtain.as_ref(), permissions),
		))
	}

	/// End the client's stream; its session, and the game, go on.
	async fn end_stream(&self, client: &str, permissions: ClientPermissions) -> Answer {
		match self.session_manager.dismiss_client(client).await {
			Ok(()) => self.native_session(client, permissions).await,
			Err(SessionError::NoSession) => Err(Refusal::no_session()),
			Err(_) => Err(Refusal::not_owner()),
		}
	}

	/// Another device's stream ends, and this one resumes the session next.
	async fn continue_here(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let (_, session) = self.session_manager.client_session(client).await;
		let session = session.ok_or_else(Refusal::no_session)?;
		if !may_act(&session, permissions) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not take over what another one is playing.",
			));
		}
		self.session_manager
			.make_way(Some(client))
			.await
			.map_err(|_| Refusal::no_session())?;
		self.native_session(client, permissions).await
	}

	async fn end_session(&self, client: &str, permissions: ClientPermissions, sessions: &SessionScope) -> Answer {
		match self.session_manager.stop_session_in_scope(sessions).await {
			Ok(()) => self.native_session(client, permissions).await,
			Err(SessionError::OtherOwner) => Err(Refusal::not_owner()),
			Err(error) => {
				tracing::warn!(%error, "A client could not end the session");
				Err(Refusal::new(
					StatusCode::INTERNAL_SERVER_ERROR,
					"internal",
					"The session did not end cleanly.",
				))
			},
		}
	}

	async fn capabilities(&self, permissions: ClientPermissions) -> Value {
		let mut features = [
			"library",
			"session",
			"session.close_game",
			"session.continue_here",
			"session.quick_suspend",
			"stream.doctor_v2",
			"clipboard.image",
			"wake",
		]
		.map(String::from)
		.to_vec();
		features.extend(super::listening::FEATURES.map(String::from));
		features.extend(self.power_features().await);
		if self.offers.launch_curtain {
			features.push("session.launch_curtain".into());
		}
		if self.webserver_config.enable_pairing {
			features.push("pairing.approve".into());
		}
		json!({
			"api_version": VERSION,
			"host": {
				"name": self.name,
				"version": env!("CARGO_PKG_VERSION"),
				"unique_id": self.unique_id,
				"os": "linux",
			},
			"features": features,
			"permissions": {
				// Every paired client may see the games and stream.
				"list": true,
				"view": true,
				"launch": permissions.launch,
				// Rubylight's grant to close a game somebody else plays.
				"host_control": permissions.other_sessions,
				// Two grants there.
				"restart_shutdown": permissions.power,
				"sleep": permissions.power,
				"pairing_approve": permissions.approve_devices,
			},
		})
	}

	async fn native_library(&self, client: &str, known: Option<&str>) -> Answer {
		let (_, session) = self.session_manager.client_session(client).await;
		let running = session.map(|session| session.application_id);
		let list = self.client_list(Some(client), Read::Now).await;
		let session = self.session_manager.get_session_context().await;
		let played_in = session.and_then(|session| session.application.profile);
		// Reads the time and size of every cover.
		let library = tokio::task::spawn_blocking(move || {
			// A profile's Steam only runs in a session of that profile.
			let updates = list.updates(|profile| match profile {
				Some(profile) => played_in.as_deref() == Some(profile),
				None => steam_runs(),
			});
			library(&list.catalog, &list.play_records(), &updates, running)
		})
		.await
		.map_err(|error| {
			tracing::error!(%error, "Cannot list the games");
			Refusal::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The games could not be listed.",
			)
		})?;
		let tag = format!("\"{:016x}\"", hash(&library.to_string()));
		let mut response = if known == Some(tag.as_str()) {
			let mut response = Response::new(Full::default());
			*response.status_mut() = StatusCode::NOT_MODIFIED;
			response
		} else {
			json_response(StatusCode::OK, &library)
		};
		if let Ok(tag) = HeaderValue::from_str(&tag) {
			response.headers_mut().insert(header::ETAG, tag);
		}
		Ok(response)
	}

	async fn native_session(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let (phase, session) = self.session_manager.client_session(client).await;
		let name = |client: Option<&str>| match client {
			Some(client) => self
				.client_manager
				.label(client)
				.unwrap_or_else(|| "another device".into()),
			None => "a web browser".into(),
		};
		let view = session_view(phase, session.as_ref(), permissions, &name);
		Ok(json_response(StatusCode::OK, &view))
	}
}

fn invalid(message: &str) -> Refusal {
	Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// The whole body, if it arrives `within` that time.
async fn read_body(request: Request<hyper::body::Incoming>, within: Duration) -> Result<Bytes, Refusal> {
	let body = Limited::new(request.into_body(), MAX_BODY).collect();
	match tokio::time::timeout(within, body).await {
		Ok(Ok(body)) => Ok(body.to_bytes()),
		Ok(Err(_)) | Err(_) => Err(invalid("The request is too large or incomplete.")),
	}
}

/// An empty body or `{}`.
fn no_arguments(body: &[u8]) -> Result<(), Refusal> {
	if body.is_empty() {
		return Ok(());
	}
	match serde_json::from_slice(body) {
		Ok(Value::Object(fields)) if fields.is_empty() => Ok(()),
		_ => Err(invalid("The request has fields this PC does not know.")),
	}
}

pub(super) fn hash(value: &impl Hash) -> u64 {
	let mut hasher = DefaultHasher::new();
	value.hash(&mut hasher);
	hasher.finish()
}

fn unix_ms(time: SystemTime) -> u64 {
	time.duration_since(UNIX_EPOCH)
		.map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The updates of the last scan, of which only a running Steam downloads any.
pub(super) fn updates_now(updates: &GameUpdates, steam_runs: impl FnOnce() -> bool) -> GameUpdates {
	let updating = updates.values().any(|update| update.state == UpdateState::Updating);
	let running = updating && steam_runs();
	updates
		.iter()
		.map(|(identity, update)| (identity.clone(), update.with_steam(running)))
		.collect()
}

/// The games of `/applist`, with the same IDs and UUIDs. Reads files.
fn library(catalog: &CatalogSnapshot, play: &PlayRecords, updates: &GameUpdates, running: Option<i32>) -> Value {
	let mut revision = DefaultHasher::new();
	let mut listed = HashSet::new();
	let games: Vec<Value> = catalog
		.offered()
		.map(|entry| {
			let mut game = game(entry);
			// Clients show two entries of one game as one; both can be started here.
			if let Some(id) = game["game_id"].as_str()
				&& !listed.insert(id.to_owned())
			{
				game["game_id"] = Value::Null;
			}
			let identity = identity(entry);
			let played = identity.as_ref().and_then(|identity| play.get(&record_key(identity)));
			if let Some(played) = played.filter(|played| !played.collections.is_empty()) {
				game["collections"] = json!(played.collections);
			}
			game.to_string().hash(&mut revision);
			// Not part of the revision: playing or a download changes nothing about the games.
			game["running"] = (running == Some(entry.id)).into();
			if let Some(time) = played.and_then(|played| played.last_played) {
				game["last_played"] = time.into();
			}
			if let Some(minutes) = played.and_then(|played| played.minutes) {
				game["playtime_minutes"] = minutes.into();
			}
			if let Some(update) = identity.and_then(|identity| updates.get(&identity)) {
				game["update"] = json!(update);
			}
			game
		})
		.collect();
	json!({ "revision": format!("{:016x}", revision.finish()), "games": games })
}

fn game(entry: &CatalogEntry) -> Value {
	let store = store(entry);
	json!({
		"install_id": entry.uuid(),
		"app_id": entry.id,
		"title": entry.application.title,
		// The same game on two hosts has the same one, so a client can merge them.
		"game_id": store.as_ref().map(|(source, id, _)| format!("{source}:{id}")),
		"store": store.as_ref().map(|(source, id, name)| json!({ "source": source, "id": id, "name": name })),
		// Scanners list only what is installed.
		"installed": matches!(entry.origin, Origin::Discovered { .. }).then_some(true),
		"running": false,
		"artwork": artwork(entry),
	})
}

/// Where a game comes from: the launcher's name as Rubylight writes it, the
/// game's ID there, and the launcher's name to show.
fn store(entry: &CatalogEntry) -> Option<(&'static str, String, &'static str)> {
	match &entry.origin {
		Origin::Discovered {
			kind: kind @ (ScannerKind::Steam | ScannerKind::Epic | ScannerKind::Lutris | ScannerKind::Heroic),
			native_id,
			..
		} => Some((kind.id(), native_id.clone(), kind.short_label())),
		// An entry that starts a Steam game is that game.
		_ => crate::session::steam_game::steam_app_id(&entry.application.command).map(|id| {
			(
				ScannerKind::Steam.id(),
				id.to_string(),
				ScannerKind::Steam.short_label(),
			)
		}),
	}
}

/// The game's key in the play data: its own, or that of the Steam game it starts.
fn identity(entry: &CatalogEntry) -> Option<String> {
	match &entry.origin {
		Origin::Discovered { .. } => Some(entry.key.clone()),
		Origin::Manual { .. } => crate::app_scanner::launcher_target(&entry.application.command),
	}
}

fn artwork(entry: &CatalogEntry) -> Value {
	let cover = format!("/appasset?appid={}&AssetType=2&AssetIdx=0", entry.id);
	if entry.artwork.is_empty() {
		return json!({ "version": "" });
	}
	// Covers are kept offline until this changes.
	let files: Vec<_> = entry
		.artwork
		.iter()
		.map(|path| {
			let file = std::fs::metadata(path).ok();
			(
				path,
				file.as_ref().map(std::fs::Metadata::len),
				file.and_then(|file| file.modified().ok()),
			)
		})
		.collect();
	json!({
		"cover": cover,
		"version": format!("{:016x}", hash(&files)),
	})
}

/// Whether the client may take over, pause or end the session.
fn may_act(session: &ClientSession, permissions: ClientPermissions) -> bool {
	session.owner == SessionOwner::You || permissions.other_sessions
}

/// The session for a client.
///
/// A client that may take over another device's session is not told whose it is:
/// Nightjar offers neither Resume nor Quit for a game it knows to be another
/// device's. `playing_on` says so instead, while the other one streams, and
/// Nightjar then offers to continue here. A client that may not is told
/// `other_device`, without the game. `name` gives a client's name.
fn session_view(
	phase: SessionPhase,
	session: Option<&ClientSession>,
	permissions: ClientPermissions,
	name: &dyn Fn(Option<&str>) -> String,
) -> Value {
	let state = match phase {
		SessionPhase::Idle => "idle",
		SessionPhase::Starting | SessionPhase::Reconnecting => "launching",
		SessionPhase::Streaming => "streaming",
		SessionPhase::ClientDisconnected => "suspended",
		SessionPhase::Stopping | SessionPhase::Error => "stopping",
	};
	let yours = session.is_some_and(|session| session.owner == SessionOwner::You);
	let admitted = session.filter(|session| may_act(session, permissions));
	let owner = match session {
		_ if yours => "you",
		_ if admitted.is_some() => "unknown",
		None if state == "idle" => "none",
		_ => "other_device",
	};
	let app = admitted.map(|session| {
		json!({
			"install_id": app_uuid(session.application_id),
			"app_id": session.application_id,
			"title": session.title,
		})
	});
	let action = |id: &str, admitted: bool, refusal: Option<&str>| match (admitted, refusal) {
		(false, _) => json!({ "id": id, "allowed": false, "reason": "not_session_owner" }),
		(true, Some(reason)) => json!({ "id": id, "allowed": false, "reason": reason }),
		(true, None) => json!({ "id": id, "allowed": true }),
	};
	let settled = matches!(state, "streaming" | "suspended");
	let actions = if state == "idle" {
		Vec::new()
	} else {
		vec![
			action("resume", admitted.is_some(), (!settled).then_some("session_busy")),
			action("disconnect", yours, (state != "streaming").then_some("not_streaming")),
			action("end", yours, (!settled).then_some("session_busy")),
			action("close_game", admitted.is_some(), None),
		]
	};
	let mut view = json!({
		"state": state,
		"owner": owner,
		"app": app,
		"game_running": session.is_some(),
		"actions": actions,
	});
	if let Some(session) = admitted.filter(|_| !yours && matches!(state, "launching" | "streaming")) {
		view["playing_on"] = json!({ "device": name(session.owner_client.as_deref()), "app": view["app"] });
	}
	if let Some(moved) = session.and_then(|session| session.moved.as_ref()) {
		// Only a client that may see other clients' sessions learns whose it is.
		let device = if permissions.other_sessions {
			name(moved.to.as_deref())
		} else {
			String::new()
		};
		view["moved_to"] = json!({ "device": device, "since_unix_ms": unix_ms(moved.since) });
	}
	if let Some(session) = session.filter(|_| yours) {
		view["since_unix_ms"] = unix_ms(session.started_at).into();
		view["owns_game"] = true.into();
	}
	// Changes with everything above. JavaScript could not hold all 64 bits.
	view["revision"] = (hash(&view.to_string()) >> 16).into();
	view
}

/// The launch curtain for a client. One that may not see what others play is told
/// the same as without a session.
fn curtain_view(curtain: Option<&ClientCurtain>, permissions: ClientPermissions) -> Value {
	let curtain = curtain.filter(|curtain| curtain.owner == SessionOwner::You || permissions.other_sessions);
	let shown = curtain.map_or(ShownCurtain::new(CurtainPhase::Ready), |curtain| curtain.shown);
	json!({
		"revision": curtain.map_or(0, |curtain| curtain.revision),
		"active": shown.phase.covers(),
		"phase": shown.phase.id(),
		"dismissible": shown.phase.covers() && curtain.is_some_and(|curtain| curtain.owner == SessionOwner::You),
		"elapsed_ms": curtain.map_or(0, |curtain| {
			curtain.started_at.elapsed().unwrap_or_default().as_millis() as u64
		}),
		"prompt": shown.prompt.id().map(|kind| json!({
			// Only Steam's own state tells of one.
			"launcher": "steam",
			"kind": kind,
			// All of Steam is one window, whose title says nothing.
			"window_title": "",
			"since_unix_ms": unix_ms(shown.prompt_since),
		})),
		"reason": shown.phase.reason(),
	})
}

/// Pause or resume; the reason if that failed.
async fn pause_application(pause: &GamePause, wanted: bool) -> Option<&'static str> {
	let done = if wanted {
		pause.pause().await.map(|_| ())
	} else {
		pause.resume().await
	};
	done.err().map(|error| {
		tracing::warn!(%error, wanted, "A client could not pause or resume the application");
		match error {
			FreezeError::Unavailable => "no_owned_process",
			FreezeError::TimedOut | FreezeError::Io(_) => "io_or_os_error",
		}
	})
}

/// The application's pause; `refused` is why the client's request failed.
fn suspend_status(session: Option<&ClientSession>, refused: Option<&'static str>) -> Value {
	let pause = session.and_then(|session| session.pause.as_ref());
	let paused = pause.and_then(|pause| pause.state());
	let (state, reason) = match (session, pause) {
		_ if refused.is_some() => ("refused", refused.unwrap_or_default()),
		(None, _) => ("unavailable", "no_session"),
		(_, None) => ("unavailable", "no_owned_process"),
		_ if paused.is_some() => ("suspended", "none"),
		_ => ("ready", "none"),
	};
	let message = match reason {
		"none" => None,
		"no_session" => Some("Nothing is running on this PC."),
		"no_owned_process" => Some("This application cannot be paused."),
		"not_owner" => Some("Another device is using this PC."),
		_ => Some("The PC could not pause or resume the application."),
	};
	json!({
		"state": state,
		"reason": reason,
		"message": message,
		"app_title": session.map(|session| &session.title),
		"suspended_count": paused.map_or(0, |paused| paused.processes),
		"suspended_since_unix_ms": paused.map(|paused| unix_ms(paused.since)),
		"suspended_by": null,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	fn session(owner: SessionOwner) -> ClientSession {
		ClientSession {
			owner,
			owner_client: (owner != SessionOwner::NoDevice).then(|| "tv".into()),
			moved: None,
			application_id: 7,
			title: "Portal 2".into(),
			started_at: UNIX_EPOCH + std::time::Duration::from_secs(5),
			desktop: false,
			pause: Some(Arc::new(GamePause::for_test())),
		}
	}

	#[test]
	fn games_carry_what_their_launcher_knows() {
		use crate::app_scanner::play_data::PlayData;
		use crate::app_scanner::updates::GameUpdate;
		let catalog = CatalogSnapshot::from_applications(&[crate::session::application::ApplicationConfig {
			title: "Portal 2".into(),
			command: vec!["steam".into(), "steam://rungameid/620".into()],
			..Default::default()
		}]);
		let unknown = library(&catalog, &PlayRecords::new(), &GameUpdates::new(), None);
		assert!(
			unknown["games"][0].get("last_played").is_none(),
			"not 0, which means never"
		);
		assert!(unknown["games"][0].get("collections").is_none());
		let played = |minutes, collections: &[&str]| {
			let data = PlayData {
				last_played: Some(1_788_025_796),
				minutes: Some(minutes),
				collections: collections.iter().map(|name| name.to_string()).collect(),
			};
			library(
				&catalog,
				&[("steam:620".to_string(), data)].into(),
				&GameUpdates::new(),
				None,
			)
		};
		let game = &played(5412, &["Puzzles"])["games"][0];
		assert_eq!(
			(&game["last_played"], &game["playtime_minutes"]),
			(&json!(1_788_025_796), &json!(5412))
		);
		assert_eq!(game["collections"], json!(["Puzzles"]));
		assert_eq!(
			played(1, &[])["revision"],
			played(2, &[])["revision"],
			"playing is no change"
		);
		assert_ne!(played(1, &[])["revision"], played(1, &["Puzzles"])["revision"]);

		let updating = GameUpdate::of(1030, Some(100), Some(40)).unwrap();
		let updates = GameUpdates::from([("steam:620".to_string(), updating)]);
		let found = |steam_runs: bool| {
			let updates = updates_now(&updates, || steam_runs);
			library(&catalog, &PlayRecords::new(), &updates, None)
		};
		assert_eq!(
			found(true)["games"][0]["update"],
			json!({ "state": "updating", "bytes_total": 100, "bytes_done": 40 })
		);
		assert_eq!(
			found(false)["games"][0]["update"]["state"],
			"waiting",
			"Steam is closed"
		);
		assert_eq!(
			found(true)["revision"],
			unknown["revision"],
			"a download is no change of the games"
		);
	}

	fn name(client: Option<&str>) -> String {
		client.map_or("a browser", |_| "Living room TV").to_owned()
	}

	#[test]
	fn another_devices_game_can_be_continued_here() {
		let view = |phase, owner, permissions| session_view(phase, Some(&session(owner)), permissions, &name);
		let playing = view(
			SessionPhase::Streaming,
			SessionOwner::OtherDevice,
			ClientPermissions::ALL,
		);
		assert_eq!(playing["playing_on"]["device"], "Living room TV");
		assert_eq!(playing["playing_on"]["app"], playing["app"]);
		let browser = view(SessionPhase::Streaming, SessionOwner::NoDevice, ClientPermissions::ALL);
		assert_eq!(browser["playing_on"]["device"], "a browser");
		for (phase, owner, permissions) in [
			// It just goes on here: nobody plays.
			(
				SessionPhase::ClientDisconnected,
				SessionOwner::OtherDevice,
				ClientPermissions::ALL,
			),
			(SessionPhase::Streaming, SessionOwner::You, ClientPermissions::ALL),
			(
				SessionPhase::Streaming,
				SessionOwner::OtherDevice,
				ClientPermissions::NONE,
			),
		] {
			assert!(
				view(phase, owner, permissions).get("playing_on").is_none(),
				"{phase:?} {owner:?}"
			);
		}
	}

	#[test]
	fn the_state_follows_the_stream() {
		let own = session(SessionOwner::You);
		let view = |phase| session_view(phase, Some(&own), ClientPermissions::NONE, &name);
		let allowed = |view: &Value| -> Vec<String> {
			let actions = view["actions"].as_array().unwrap().iter();
			actions
				.filter(|action| action["allowed"] == true)
				.map(|action| action["id"].as_str().unwrap().to_owned())
				.collect()
		};
		let streaming = view(SessionPhase::Streaming);
		assert_eq!(streaming["state"], "streaming");
		assert_eq!(streaming["since_unix_ms"], 5000);
		assert_eq!(allowed(&streaming), ["resume", "disconnect", "end", "close_game"]);
		let suspended = view(SessionPhase::ClientDisconnected);
		assert_eq!(suspended["state"], "suspended");
		assert_eq!(allowed(&suspended), ["resume", "end", "close_game"]);
		assert_ne!(suspended["revision"], streaming["revision"]);
		assert_eq!(view(SessionPhase::Streaming)["revision"], streaming["revision"]);
		assert_eq!(allowed(&view(SessionPhase::Starting)), ["close_game"]);
		// Its session is gone already.
		let stopping = session_view(SessionPhase::Stopping, None, ClientPermissions::ALL, &name);
		assert_eq!(stopping["state"], "stopping");
		assert!(allowed(&stopping).is_empty());
	}

	#[tokio::test]
	async fn a_pause_is_reported_as_it_is() {
		let session = session(SessionOwner::You);
		let pause = session.pause.clone().unwrap();
		assert_eq!(suspend_status(Some(&session), None)["state"], "ready");
		assert_eq!(pause_application(&pause, true).await, None);
		let status = suspend_status(Some(&session), None);
		assert_eq!(
			(&status["state"], &status["suspended_count"]),
			(&json!("suspended"), &json!(3))
		);
		assert!(status["suspended_since_unix_ms"].is_u64());
		assert_eq!(pause_application(&pause, false).await, None);
		assert_eq!(suspend_status(Some(&session), None)["state"], "ready");
		assert_eq!(suspend_status(None, None)["reason"], "no_session");
		let refused = suspend_status(Some(&session), Some("io_or_os_error"));
		assert_eq!(refused["state"], "refused");
		assert!(refused["message"].is_string());
	}
}
