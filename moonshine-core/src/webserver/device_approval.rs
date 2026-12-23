//! The native API's `pairing/`: a paired client lets another one in with the PIN
//! that one shows, for a TV or handheld far from the PC.

use std::time::SystemTime;

use hyper::StatusCode;
use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::Webserver;
use super::native_api::{Answer, Refusal};
use super::responses::json_response;
use crate::clients::NotApproved;

const UNNAMED: &str = "Unnamed device";

impl Webserver {
	pub(super) async fn device_approval(
		&self,
		client: &str,
		permissions: ClientPermissions,
		action: &str,
		body: &[u8],
	) -> Answer {
		if !self.webserver_config.enable_pairing {
			return Err(Refusal::not_offered());
		}
		if !permissions.approve_devices {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not approve new devices.",
			));
		}
		let body = serde_json::from_slice::<Value>(body).unwrap_or_default();
		match action {
			"requests" => Ok(self.waiting_devices()),
			"approve" => {
				let pin = body["pin"].as_str().unwrap_or_default();
				if pin.len() != 4 || !pin.bytes().all(|digit| digit.is_ascii_digit()) {
					return Err(Refusal::new(
						StatusCode::UNPROCESSABLE_ENTITY,
						"invalid_value",
						"A PIN has four digits.",
					));
				}
				let approval = body["id"].as_str().unwrap_or_default();
				let name = self
					.client_manager
					.approve_for(client, approval, pin)
					.await
					.map_err(refusal)?;
				tracing::info!(approver = client, name, "A paired client let another one in");
				Ok(json_response(
					StatusCode::OK,
					&json!({ "name": name.as_deref().unwrap_or(UNNAMED) }),
				))
			},
			"deny" => {
				let denied = self
					.client_manager
					.waiting()
					.into_iter()
					.find(|request| body["id"] == request.approval.as_str())
					.is_some_and(|request| {
						self.client_manager
							.reject_pairing(&request.client_id, &request.approval)
					});
				if !denied {
					return Err(refusal(NotApproved::Gone));
				}
				tracing::info!(approver = client, "A paired client turned another one away");
				Ok(self.waiting_devices())
			},
			_ => Err(Refusal::not_offered()),
		}
	}

	fn waiting_devices(&self) -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
		let requests: Vec<Value> = self
			.client_manager
			.waiting()
			.into_iter()
			.map(|request| {
				let age = SystemTime::now()
					.duration_since(request.received_at)
					.unwrap_or_default();
				json!({
					"id": request.approval,
					"name": request.name.as_deref().unwrap_or(UNNAMED),
					"address": request.requester.to_canonical().to_string(),
					"age_seconds": age.as_secs(),
				})
			})
			.collect();
		json_response(StatusCode::OK, &json!({ "requests": requests }))
	}
}

fn refusal(reason: NotApproved) -> Refusal {
	let (status, code, message) = match reason {
		NotApproved::Gone => (
			StatusCode::NOT_FOUND,
			"not_found",
			"That device no longer waits to pair. Start pairing on it again.",
		),
		NotApproved::WrongPin => (
			StatusCode::UNPROCESSABLE_ENTITY,
			"wrong_pin",
			"The PIN was wrong. Start pairing on the new device again.",
		),
		NotApproved::Unconfirmed => (
			StatusCode::CONFLICT,
			"pairing_unconfirmed",
			"The new device did not finish pairing. The PIN was probably wrong. Start pairing on it again.",
		),
		NotApproved::TooSoon => (
			StatusCode::CONFLICT,
			"pairing_cooldown",
			"A wrong PIN was entered for that device just now. Try again in half a minute.",
		),
		NotApproved::TooMany => (
			StatusCode::CONFLICT,
			"pairing_ended",
			"Too many wrong PINs for that device. Pair it on the PC, or wait five minutes.",
		),
	};
	Refusal::new(status, code, message)
}
