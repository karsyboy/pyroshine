//! How a paired client makes this PC sleep, hibernate, restart or shut down.
//!
//! Sleep is Vibepollo's `/power-actions/v1` (XML), the rest Rubylight's native
//! API (JSON); both hand out a token that confirms one request. Nothing happens
//! while a session exists, whoever's, or while a program asks logind to wait.

use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::dto::{ClientPermissions, SessionPhase};
use serde_json::{Value, json};

use super::native_api::{Answer, Refusal};
use super::responses::{escape_xml, json_response, xml_response};
use super::{Caller, Webserver};
use crate::power::{Confirms, PowerAction, TOKEN_LIFETIME};

pub(super) const SLEEP_OFFER: &str = "/power-actions/v1";
pub(super) const SLEEP: &str = "/power-actions/v1/sleep";
/// `PowerActionVersion` in `/serverinfo`.
const VERSION: u32 = 1;
/// Lets the answer reach the client first.
const DELAY: Duration = Duration::from_millis(500);

const NOT_ALLOWED: &str = "This device may not turn off or restart this PC. Allow it on the PC under Clients.";
const CONFIRM_AGAIN: &str = "The confirmation expired. Try again.";

/// The native API's name for each action.
const NATIVE: [(PowerAction, &str); 3] = [
	(PowerAction::Restart, "restart"),
	(PowerAction::ShutDown, "shutdown"),
	(PowerAction::Hibernate, "hibernate"),
];

/// Vibepollo's answer about sleep. The HTTP status repeats `status`.
#[derive(Default)]
struct SleepReply {
	status: StatusCode,
	message: String,
	supported: bool,
	allowed: bool,
	token: Option<String>,
	accepted: bool,
}

impl SleepReply {
	fn response(self) -> Response<Full<Bytes>> {
		let token = self
			.token
			.as_ref()
			.map(|token| format!("<SleepToken>{token}</SleepToken>"))
			.unwrap_or_default();
		let mut response = xml_response(format!(
			"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
			 <root status_code=\"{}\" status_message=\"{}\">\
			 <PowerActionVersion>{VERSION}</PowerActionVersion>\
			 <SleepSupported>{}</SleepSupported><SleepAllowed>{}</SleepAllowed>\
			 <SleepAvailable>{}</SleepAvailable>\
			 <SleepActiveSessionPolicy>idle-only</SleepActiveSessionPolicy>{token}\
			 <SleepTokenLifetimeSeconds>{}</SleepTokenLifetimeSeconds>\
			 <SleepAccepted>{}</SleepAccepted></root>",
			self.status.as_u16(),
			escape_xml(self.message),
			u8::from(self.supported),
			u8::from(self.allowed),
			u8::from(self.token.is_some()),
			TOKEN_LIFETIME.as_secs(),
			u8::from(self.accepted),
		));
		*response.status_mut() = self.status;
		response
	}
}

impl Webserver {
	/// What `/serverinfo` tells a paired client: with the permission off, that
	/// this PC could.
	pub(super) async fn sleep_fields(&self, caller: &Caller) -> [(&'static str, u32); 3] {
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		[
			("PowerActionVersion", VERSION),
			("SleepSupported", self.power.can(PowerAction::Sleep).await.into()),
			("SleepAllowed", self.client_manager.permissions(client).power.into()),
		]
	}

	/// [`SLEEP_OFFER`] and [`SLEEP`].
	pub(super) async fn sleep_action(
		&self,
		request: Request<hyper::body::Incoming>,
		caller: &Caller,
	) -> Response<Full<Bytes>> {
		let _authorization = self.client_manager.authorization_gate.read().await;
		let mut reply = SleepReply::default();
		if self
			.verify_paired_client(&caller.fingerprint, caller.address.ip())
			.is_some()
		{
			reply.status = StatusCode::UNAUTHORIZED;
			reply.message = "This device is not paired with this PC.".into();
			return reply.response();
		}
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		let sleep = PowerAction::Sleep;
		reply.supported = self.power.can(sleep).await;
		reply.allowed = self.client_manager.permissions(client).power;
		let offer = request.uri().path() == SLEEP_OFFER;
		let expected = if offer { Method::GET } else { Method::POST };
		let refusal = if request.method() != expected {
			Some((
				StatusCode::METHOD_NOT_ALLOWED,
				"This request has another method.".into(),
			))
		} else if !reply.allowed {
			Some((StatusCode::FORBIDDEN, NOT_ALLOWED.into()))
		} else if !reply.supported {
			Some((
				StatusCode::NOT_IMPLEMENTED,
				"Pyroshine may not put this PC to sleep.".into(),
			))
		} else {
			let busy = self.keeps_awake(sleep).await;
			busy.map(|reason| (StatusCode::CONFLICT, reason))
		};
		match refusal {
			// An offer is always answered; without a token it says why.
			Some((status, message)) => {
				reply.status = match status {
					StatusCode::METHOD_NOT_ALLOWED => status,
					_ if offer => StatusCode::OK,
					_ => status,
				};
				reply.message = message;
			},
			None if offer => reply.token = self.power.issue(client, Confirms::Sleep, Instant::now()),
			None => {
				let token = request.uri().query().and_then(|query| query.strip_prefix("token="));
				if token.is_some_and(|token| self.power.spend(client, Confirms::Sleep, token, Instant::now())) {
					reply.status = StatusCode::ACCEPTED;
					reply.accepted = true;
					self.act_soon(client, sleep);
				} else {
					reply.status = StatusCode::CONFLICT;
					reply.message = CONFIRM_AGAIN.into();
				}
			},
		}
		reply.response()
	}

	/// The native API's features for what this PC can do, whoever may.
	pub(super) async fn power_features(&self) -> Vec<String> {
		let mut features = Vec::new();
		for (action, name) in NATIVE {
			if self.power.can(action).await {
				features.push(format!("power.{name}"));
			}
		}
		features
	}

	/// `GET power`: what the client may do now, with the token for it.
	pub(super) async fn power_offer(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let mut offer = serde_json::Map::new();
		let mut any = false;
		for (action, name) in NATIVE {
			let refusal = self.power_refusal(action, permissions).await;
			any |= refusal.is_none();
			let reason = refusal.map(|refusal| refusal.message);
			offer.insert(name.into(), json!({ "available": reason.is_none(), "reason": reason }));
		}
		let token = any
			.then(|| self.power.issue(client, Confirms::Power, Instant::now()))
			.flatten();
		offer.insert("token".into(), token.into());
		offer.insert("token_lifetime_s".into(), TOKEN_LIFETIME.as_secs().into());
		// Unknown: clients then warn that somebody may have to press the button.
		offer.insert("wake_from_off".into(), false.into());
		offer.insert("last_refusal".into(), Value::Null);
		offer.insert("last_refusal_unconfirmed".into(), false.into());
		Ok(json_response(StatusCode::OK, &offer))
	}

	/// `POST power/<name>` with the body `{"token": "..."}`.
	pub(super) async fn power_action(
		&self,
		client: &str,
		permissions: ClientPermissions,
		name: &str,
		body: &[u8],
	) -> Answer {
		let Some((action, name)) = NATIVE.into_iter().find(|(_, known)| *known == name) else {
			return Err(Refusal::not_offered());
		};
		let fields = serde_json::from_slice::<Value>(body).unwrap_or_default();
		let Some(token) = fields["token"].as_str() else {
			return Err(Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_request",
				"The request carries no confirmation.",
			));
		};
		if let Some(refusal) = self.power_refusal(action, permissions).await {
			return Err(refusal);
		}
		if !self.power.spend(client, Confirms::Power, token, Instant::now()) {
			return Err(Refusal::new(StatusCode::CONFLICT, "token_expired", CONFIRM_AGAIN));
		}
		self.act_soon(client, action);
		let mut response = json_response(StatusCode::ACCEPTED, &json!({ "action": name }));
		response
			.headers_mut()
			.insert(header::CONNECTION, HeaderValue::from_static("close"));
		Ok(response)
	}

	async fn power_refusal(&self, action: PowerAction, permissions: ClientPermissions) -> Option<Refusal> {
		if !permissions.power {
			return Some(Refusal::new(StatusCode::FORBIDDEN, "permission_required", NOT_ALLOWED));
		}
		if !self.power.can(action).await {
			return Some(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"This PC cannot do that, or does not let Pyroshine.",
			));
		}
		self.keeps_awake(action)
			.await
			.map(|reason| Refusal::new(StatusCode::CONFLICT, "host_in_use", reason))
	}

	/// Why this PC has to stay on now.
	async fn keeps_awake(&self, action: PowerAction) -> Option<String> {
		// Whose session it is does not matter here, only that it runs.
		let (phase, session) = self.session_manager.client_session("").await;
		if let Some(session) = session {
			return Some(format!("{} is still running on this PC.", session.title));
		}
		if phase != SessionPhase::Idle {
			return Some("This PC is starting or ending a stream.".into());
		}
		self.power
			.blocker(action)
			.await
			.map(|program| format!("{program} keeps this PC on."))
	}

	/// Do `action` once the answer had time to leave, if nothing has changed.
	fn act_soon(&self, client: &str, action: PowerAction) {
		let (server, client) = (self.clone(), client.to_owned());
		tokio::spawn(async move {
			tokio::time::sleep(DELAY).await;
			if !server.client_manager.permissions(&client).power {
				tracing::warn!(?action, "Not done: the client lost its permission meanwhile");
			} else if let Some(reason) = server.keeps_awake(action).await {
				tracing::warn!(?action, "Not done: {reason}");
			} else {
				tracing::info!(?action, "A paired client asked for it");
				if let Err(error) = server.power.run(action).await {
					tracing::warn!(?action, %error, "logind did not do it");
				}
			}
		});
	}
}
