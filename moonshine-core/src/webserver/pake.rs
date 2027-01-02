//! The HTTPS routes of pairing over SPAKE2 (`clients::pake`), which a client that is
//! not paired yet uses with the certificate that it wants to pair.
//!
//! Nightjar reads the status and shows the `error` text: 403, 408 and 429 mean that
//! the PC declined, also 403 in the second step that the PIN was wrong. After 404 it
//! would try Moonlight's pairing instead.

use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::dto::PairingOutcome;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::pairing::{NotAdmitted, Wish};
use super::responses::{json_error, json_response, not_found};
use super::{Caller, Webserver};
use crate::clients::PairingError;
use crate::clients::pake::{Fingerprint, MESSAGE_LEN, PROOF_LEN, Request as PakeRequest};

pub(super) const START: &str = "/access/v1/pake/start";
pub(super) const FINISH: &str = "/access/v1/pake/finish";

const MAX_BODY: usize = 4096;
/// How long a request's body may take.
const BODY_WITHIN: Duration = Duration::from_secs(10);
const MAX_ID: usize = 64;

#[derive(Deserialize)]
struct Start {
	unique_id: String,
	/// What the client calls itself.
	#[serde(default)]
	name: String,
	client_msg_hex: String,
	/// Instead of a PIN that somebody enters: the proof that the client has the
	/// pairing link, and its salt.
	otp_auth: Option<String>,
	salt_hex: Option<String>,
}

#[derive(Deserialize)]
struct Finish {
	session_id: String,
	client_confirm_hex: String,
}

/// A refusal: the status, and the text to show.
type Refused = (StatusCode, &'static str);
type Answer = Result<Response<Full<Bytes>>, Refused>;

const MALFORMED: Refused = (StatusCode::BAD_REQUEST, "The PC cannot read this pairing request.");

async fn read<T: DeserializeOwned>(request: Request<Incoming>) -> Result<T, Refused> {
	let body = Limited::new(request.into_body(), MAX_BODY).collect();
	let body = tokio::time::timeout(BODY_WITHIN, body).await;
	let body = body.map_err(|_| MALFORMED)?.map_err(|_| MALFORMED)?.to_bytes();
	serde_json::from_slice(&body).map_err(|_| MALFORMED)
}

fn bytes<const N: usize>(text: &str) -> Result<[u8; N], Refused> {
	let mut bytes = [0; N];
	hex::decode_to_slice(text, &mut bytes).map_err(|_| MALFORMED)?;
	Ok(bytes)
}

fn valid_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= MAX_ID
		&& id
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn refused(error: PairingError) -> Refused {
	tracing::warn!(%error, "Pairing failed");
	match error {
		PairingError::Exhausted => EXHAUSTED,
		PairingError::Malformed => MALFORMED,
		PairingError::Busy => (
			StatusCode::TOO_MANY_REQUESTS,
			"Too many devices want to pair. Try again later.",
		),
		PairingError::WrongProof | PairingError::NotPending | PairingError::NotApproved => (
			StatusCode::FORBIDDEN,
			"The PIN was wrong, or it took too long. Start pairing again.",
		),
		_ => (StatusCode::INTERNAL_SERVER_ERROR, "The PC could not pair this device."),
	}
}

const EXHAUSTED: Refused = (
	StatusCode::TOO_MANY_REQUESTS,
	"Pairing failed too often. Try again in five minutes.",
);

impl Webserver {
	/// A request to [`START`] or [`FINISH`].
	pub(super) async fn pair_with_pake(&self, request: Request<Incoming>, caller: &Caller) -> Response<Full<Bytes>> {
		if request.method() != Method::POST {
			return not_found();
		}
		let answer = if !self.webserver_config.enable_pairing {
			Err((StatusCode::FORBIDDEN, "Pairing is turned off on this PC."))
		} else if request.uri().path() == START {
			self.pake_start(request, caller).await
		} else {
			self.pake_finish(request, caller).await
		};
		answer.unwrap_or_else(|(status, message)| json_error(status, message))
	}

	/// Wait for the PIN, then answer the client's message.
	async fn pake_start(&self, request: Request<Incoming>, caller: &Caller) -> Answer {
		let certificate = certificate(caller)?;
		let start: Start = read(request).await?;
		let message = bytes::<MESSAGE_LEN>(&start.client_msg_hex)?;
		if !valid_id(&start.unique_id) {
			return Err(MALFORMED);
		}
		let pake = PakeRequest::new(start.unique_id, certificate, message).ok_or(MALFORMED)?;
		// Before somebody enters a PIN, or a link is used up, for nothing.
		if self.client_manager.pake_exhausted() {
			tracing::warn!(requester = %caller.address, "Refused to pair: too many attempts failed lately");
			return Err(EXHAUSTED);
		}
		let invited = match &start.otp_auth {
			Some(proof) => {
				let salt = bytes::<16>(start.salt_hex.as_deref().unwrap_or_default())?;
				let invitation = self.client_manager.redeem_invitation(&salt, proof);
				Some(invitation.ok_or_else(|| {
					tracing::warn!(requester = %caller.address, "Refused a pairing link that is wrong, used or expired");
					(StatusCode::FORBIDDEN, "This pairing link is wrong, used or expired.")
				})?)
			},
			None => None,
		};
		let id = pake.key();
		let wish = Wish {
			id: id.clone(),
			name: crate::clients::normalize_client_label(&start.name).ok().flatten(),
			pem: String::new(),
			salt: [0; 16],
			pake: Some(pake),
			invited,
		};
		let approval = self.pairing(caller).admit(wish).await.map_err(|reason| match reason {
			NotAdmitted::Failed(error) => refused(error),
			NotAdmitted::TimedOut => (StatusCode::REQUEST_TIMEOUT, "Nobody entered the PIN on the PC."),
			NotAdmitted::ShuttingDown => (StatusCode::SERVICE_UNAVAILABLE, "The PC is stopping."),
			NotAdmitted::Gone => (StatusCode::FORBIDDEN, "The PC turned this device away."),
		})?;
		let answer = self.client_manager.pake_answer(&id, &approval).map_err(|error| {
			self.client_manager
				.cancel_pairing(&id, &approval, PairingOutcome::Failed);
			refused(error)
		})?;
		Ok(json_response(
			StatusCode::OK,
			&json!({
				"session_id": answer.exchange,
				"host_msg_hex": hex::encode(&answer.message),
				"host_confirm_hex": hex::encode(answer.proof),
			}),
		))
	}

	/// Check the client's proof, and pair the certificate of this connection.
	async fn pake_finish(&self, request: Request<Incoming>, caller: &Caller) -> Answer {
		let certificate = certificate(caller)?;
		let finish: Finish = read(request).await?;
		let proof = bytes::<PROOF_LEN>(&finish.client_confirm_hex)?;
		self.client_manager
			.pake_finish(&finish.session_id, &certificate, &proof)
			.map_err(refused)?;
		tracing::info!(requester = %caller.address, "Paired a client over SPAKE2");
		Ok(json_response(StatusCode::OK, &json!({ "paired": true })))
	}
}

/// The certificate whose key the client proved to have in the TLS handshake.
fn certificate(caller: &Caller) -> Result<Fingerprint, Refused> {
	bytes(caller.fingerprint.as_deref().unwrap_or_default())
}
