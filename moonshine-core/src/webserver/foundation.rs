//! The Game Mode subset of Enhanced's Foundation host integration.

use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Bytes, header};
use serde::Deserialize;

use super::{Caller, Params, Webserver, responses::json_response};
use crate::app_scanner::CatalogSnapshot;
use crate::session::display_scale::{STEPS, ScaleError};

pub(super) const DISPLAYS: &str = "/displays";
pub(super) const SCALE_OPTIONS: &str = "/display-scale-options";
pub(super) const SCALE: &str = "/display-scale";

const DISPLAY_ID: &str = "pyroshine-game-output";
const DISPLAY_NAME: &str = "Pyroshine Game Mode";
const MAX_SCALE_BODY: usize = 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(1);

/// Enhanced's Connect button finds a Desktop entry by role or by name. Require
/// an actual isolated entry with that name and no selectable Desktop Mode.
pub(super) fn supports_catalog(catalog: &CatalogSnapshot) -> bool {
	let mut desktop = 0;
	for entry in catalog.offered() {
		if !entry.application.mode.is_game() {
			return false;
		}
		desktop += usize::from(is_isolated_desktop_title(&entry.application.title));
	}
	desktop == 1
}

pub(super) fn is_isolated_desktop_title(title: &str) -> bool {
	let title = title.trim();
	title.eq_ignore_ascii_case("desktop") || title == "桌面"
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScaleBody {
	scale_percent: u16,
	device_id: Option<String>,
	display_name: Option<String>,
}

fn current_output(device: Option<&str>, name: Option<&str>) -> bool {
	device.is_none_or(|id| id.is_empty() || id == DISPLAY_ID)
		&& name.is_none_or(|name| name.is_empty() || name == DISPLAY_NAME)
}

fn error(status: StatusCode, code: &str) -> Response<Full<Bytes>> {
	json_response(
		status,
		&serde_json::json!({ "status_code": status.as_u16(), "success": false, "error_code": code }),
	)
}

impl Webserver {
	pub(super) async fn foundation_enabled(&self, client: &str) -> bool {
		crate::clients::settings::mac_foundation(&self.client_manager.settings(client))
			&& supports_catalog(&self.client_list(client, super::client_list::Read::Last).await.catalog)
	}

	pub(super) async fn foundation_display(
		&self,
		request: Request<hyper::body::Incoming>,
		params: Params,
		caller: &Caller,
	) -> Response<Full<Bytes>> {
		let client = match self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			Ok(client) => client,
			Err(refusal) => return refusal,
		};
		let path = request.uri().path();
		let list = path == DISPLAYS;
		let percent = match (request.method(), path) {
			(&Method::GET, DISPLAYS | SCALE_OPTIONS) => {
				if !current_output(
					params.get("device_id").map(String::as_str),
					params.get("display_name").map(String::as_str),
				) {
					return error(StatusCode::NOT_FOUND, "display_not_found");
				}
				None
			},
			(&Method::POST, SCALE) => {
				let is_json = request
					.headers()
					.get(header::CONTENT_TYPE)
					.and_then(|value| value.to_str().ok())
					.and_then(|value| value.split(';').next())
					.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
				if !is_json {
					return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request");
				}
				// Before the body, which a device without the profile could hold back.
				if !self.foundation_enabled(client).await {
					return error(StatusCode::NOT_FOUND, "display_not_found");
				}
				let body = Limited::new(request.into_body(), MAX_SCALE_BODY).collect();
				let body = match tokio::time::timeout(BODY_TIMEOUT, body).await {
					Ok(Ok(body)) => body,
					Ok(Err(_)) => return error(StatusCode::BAD_REQUEST, "invalid_request"),
					Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "invalid_request"),
				};
				let Ok(body) = serde_json::from_slice::<ScaleBody>(&body.to_bytes()) else {
					return error(StatusCode::BAD_REQUEST, "invalid_request");
				};
				if !current_output(body.device_id.as_deref(), body.display_name.as_deref()) {
					return error(StatusCode::NOT_FOUND, "display_not_found");
				}
				Some(body.scale_percent)
			},
			_ => return error(StatusCode::METHOD_NOT_ALLOWED, "invalid_request"),
		};
		let authorization = self.client_manager.authorization_gate.read().await;
		if let Err(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal;
		}
		if !self.foundation_enabled(client).await {
			return error(StatusCode::NOT_FOUND, "display_not_found");
		}
		if list {
			// A Game Mode output is created per session. There are no
			// separately selectable physical displays in this integration.
			return json_response(
				StatusCode::OK,
				&serde_json::json!({
					"status_code": 200, "status_message": "OK", "displays": [], "count": 0
				}),
			);
		}
		let request = self.session_manager.request_display_scale(client, percent).await;
		// A slow compositor must not delay a revocation.
		drop(authorization);
		let scale = match request {
			Ok(answer) => match tokio::time::timeout(super::session::LIVE_BITRATE_REPLY_TIMEOUT, answer).await {
				Ok(answer) => answer.unwrap_or(Err(ScaleError::Stopped)),
				// The compositor skips a request that nobody waits for.
				Err(_) => Err(ScaleError::Busy),
			},
			Err(error) => Err(error),
		};
		match scale {
			Ok(scale) => {
				let mut steps = STEPS.to_vec();
				steps.push(scale.recommended);
				steps.sort_unstable();
				steps.dedup();
				json_response(
					StatusCode::OK,
					&serde_json::json!({
						"status_code": 200, "success": true, "device_id": DISPLAY_ID,
						"display_name": DISPLAY_NAME, "friendly_name": DISPLAY_NAME, "is_primary": true,
						"previous_scale_percent": scale.previous, "current_scale_percent": scale.current,
						"recommended_scale_percent": scale.recommended, "supported_scale_percents": steps,
						"scale_set_supported": true,
						"effective_immediately": percent.is_none_or(|value| value == scale.current), "restart_required": false
					}),
				)
			},
			Err(ScaleError::NoStream) => error(StatusCode::FORBIDDEN, "permission_denied"),
			Err(ScaleError::Busy) => error(StatusCode::SERVICE_UNAVAILABLE, "apply_failed"),
			Err(ScaleError::Unsupported) => error(StatusCode::BAD_REQUEST, "unsupported_scale"),
			Err(ScaleError::Stopped) => error(StatusCode::SERVICE_UNAVAILABLE, "display_target_unavailable"),
		}
	}
}
