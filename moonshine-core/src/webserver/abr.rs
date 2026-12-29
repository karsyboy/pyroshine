//! Paired HTTPS bitrate control used by Enhanced and Moonlight Qt V+.
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request, Response, StatusCode,
	body::{Bytes, Incoming},
	header,
};
use serde_json::json;
use tokio::sync::oneshot;

use super::{Caller, Webserver, json_error, json_response};
use crate::session::stream::video::rate::{
	RateState, RateUpdate,
	abr::{AbrConfig, AbrFeedback, AbrRefusal},
};

pub(super) const CAPABILITIES: &str = "/api/abr/capabilities";
pub(super) const CONFIGURE: &str = "/api/abr";
pub(super) const FEEDBACK: &str = "/api/abr/feedback";
const NO_STREAM: &str = "No active Game Mode stream for this client";
const MAX_BODY: usize = 1024;

impl Webserver {
	pub(super) async fn foundation_abr(&self, request: Request<Incoming>, caller: &Caller) -> Response<Full<Bytes>> {
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal;
		}
		let client = caller.fingerprint.as_deref().expect("paired client");
		let path = request.uri().path();
		if path == CAPABILITIES {
			if request.method() != Method::GET {
				return method_not_allowed("GET");
			}
			let ceiling = self
				.session_manager
				.with_foundation_abr(client, None, |_, _, bps| bps.div_ceil(1000))
				.await;
			return json_response(
				StatusCode::OK,
				&json!({
					"version": 1,
					"supported": ceiling.is_some(),
					"features": ["bitrate_cap"],
					"llmEnabled": false,
					"hostMaxBitrate": ceiling.unwrap_or(0),
				}),
			);
		}
		if request.method() != Method::POST {
			return method_not_allowed("POST");
		}
		let configure = path == CONFIGURE;
		let Some(expected) = self
			.session_manager
			.with_foundation_abr(client, None, |generation, _, _| generation)
			.await
		else {
			return json_error(StatusCode::BAD_REQUEST, NO_STREAM);
		};
		let body = match tokio::time::timeout(
			Duration::from_secs(1),
			Limited::new(request.into_body(), MAX_BODY).collect(),
		)
		.await
		{
			Ok(Ok(body)) => body,
			Ok(Err(_)) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "ABR body exceeds the allowed size"),
			Err(_) => return json_error(StatusCode::REQUEST_TIMEOUT, "ABR request body timed out"),
		};
		let body = body.to_bytes();
		let authorization = self.client_manager.authorization_gate.read().await;
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal;
		}
		if configure {
			let Ok(config) = serde_json::from_slice::<AbrConfig>(&body) else {
				return json_error(StatusCode::BAD_REQUEST, "Invalid ABR configuration");
			};
			let (enabled, requested_max) = (config.enabled, config.max_bitrate);
			let applied = self
				.session_manager
				.with_foundation_abr(client, Some(expected), |generation, rate, bps| {
					(
						rate.configure_abr(generation, bps, config, Instant::now()),
						bps.div_ceil(1000),
					)
				})
				.await;
			drop(authorization);
			let (configured, ceiling) = match applied {
				Some((Ok(configured), ceiling)) => (configured, ceiling),
				Some((Err(refusal), _)) => return rejected(refusal),
				None => return json_error(StatusCode::BAD_REQUEST, NO_STREAM),
			};
			if !enabled {
				return json_response(StatusCode::OK, &json!({"success": true, "enabled": false}));
			}
			let (initial, ok) = encoder_reply(configured.current_kbps, configured.update).await;
			return json_response(
				StatusCode::OK,
				&json!({
					"success": true,
					"enabled": true,
					"mode": "balanced",
					"minBitrate": configured.min_kbps,
					"maxBitrate": configured.max_kbps,
					"initialBitrate": initial,
					"hostMaxBitrate": ceiling,
					"requestedMaxBitrate": requested_max,
					"maxBitrateCapped": requested_max > configured.max_kbps,
					"maxBitrateInheritedFromHost": requested_max == 0,
					"bitrateApplied": ok && (configured.min_kbps..=configured.max_kbps).contains(&initial),
				}),
			);
		}

		let Ok(feedback) = serde_json::from_slice::<AbrFeedback>(&body) else {
			return json_error(StatusCode::BAD_REQUEST, "Invalid ABR feedback");
		};
		if !feedback.valid() {
			return json_error(StatusCode::BAD_REQUEST, "ABR feedback is out of range");
		}
		let decision = self
			.session_manager
			.with_foundation_abr(client, Some(expected), |generation, rate, bps| {
				rate.abr_feedback(generation, bps, feedback, Instant::now())
			})
			.await;
		drop(authorization);
		let decision = match decision {
			Some(Ok(decision)) => decision,
			Some(Err(refusal)) => return rejected(refusal),
			None => return json_error(StatusCode::BAD_REQUEST, NO_STREAM),
		};
		let (current, ok) = encoder_reply(decision.current_kbps, decision.update).await;
		let mut response =
			json!({ "reason": decision.reason, "bitrateApplied": ok && decision.reason != "encoder_pending" });
		if ok && decision.reason != "encoder_pending" && current != feedback.current_bitrate {
			response["newBitrate"] = json!(current);
			tracing::debug!(
				generation = expected.get(),
				current_kbps = current,
				reason = decision.reason,
				packet_loss_percent = feedback.packet_loss,
				rtt_ms = feedback.rtt_ms,
				decode_fps = feedback.decode_fps,
				dropped_frames = feedback.dropped_frames,
				"Foundation ABR reported the active bitrate"
			);
		}
		json_response(StatusCode::OK, &response)
	}
}

fn rejected(refusal: AbrRefusal) -> Response<Full<Bytes>> {
	let status = match refusal {
		AbrRefusal::Manual | AbrRefusal::Encoder => StatusCode::CONFLICT,
		AbrRefusal::Stale | AbrRefusal::Disabled | AbrRefusal::Range => StatusCode::BAD_REQUEST,
	};
	json_error(status, &refusal.to_string())
}

async fn encoder_reply(current: u32, update: Option<oneshot::Receiver<RateUpdate>>) -> (u32, bool) {
	let Some(update) = update else { return (current, true) };
	match tokio::time::timeout(super::session::LIVE_BITRATE_REPLY_TIMEOUT, update).await {
		Ok(Ok(RateUpdate {
			state: RateState::Applied,
			accepted_bps: Some(bps),
			..
		})) => (bps.div_ceil(1000), true),
		_ => (current, false),
	}
}

pub(super) fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
	let mut response = json_error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
	response
		.headers_mut()
		.insert(header::ALLOW, hyper::header::HeaderValue::from_static(allow));
	response
}
