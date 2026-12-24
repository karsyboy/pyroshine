//! The launch curtain in the native API: the screen that a client keeps over its
//! stream until the application is in front (`control::launch_curtain`).

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use hyper::StatusCode;
use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::Webserver;
use super::native_api::{Answer, Refusal};
use super::responses::json_response;
use crate::session::manager::ClientCurtain;

fn view(curtain: Option<&ClientCurtain>, permissions: ClientPermissions) -> Value {
	let Some(curtain) = curtain else {
		return json!({
			"revision": 0, "active": false, "phase": "ready", "dismissible": false,
			"elapsed_ms": 0, "prompt": null, "reason": null,
		});
	};
	let shown = &curtain.shown;
	// Before its stream runs, the client cannot be told that the screen lifted.
	let dismissible = curtain.own && shown.up;
	let elapsed = match shown.started {
		Some(started) => Instant::now().saturating_duration_since(started),
		None => SystemTime::now()
			.duration_since(curtain.launched_at)
			.unwrap_or_default(),
	};
	let prompt = shown.prompt.id().filter(|_| curtain.own || permissions.other_sessions);
	json!({
		"revision": shown.revision,
		"active": shown.up || curtain.starting.is_some(),
		"phase": curtain.starting.unwrap_or(shown.phase.id()),
		"dismissible": dismissible,
		"elapsed_ms": elapsed.as_millis() as u64,
		"prompt": prompt.map(|kind| json!({
			// Only Steam's own state tells of one.
			"launcher": "steam",
			"kind": kind,
			// All of Steam is one window, whose title says nothing.
			"window_title": "",
			"since_unix_ms": shown.prompt_since.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64),
		})),
		"reason": shown.phase.reason().filter(|_| curtain.starting.is_none()),
	})
}

impl Webserver {
	/// `GET session/curtain`.
	pub(super) async fn curtain(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let curtain = self.session_manager.client_curtain(client).await;
		Ok(json_response(StatusCode::OK, &view(curtain.as_ref(), permissions)))
	}

	/// `POST session/curtain/dismiss`: the player wants to see the PC's screen.
	/// Repeating it is safe.
	pub(super) async fn dismiss_curtain(&self, client: &str, permissions: ClientPermissions) -> Answer {
		let curtain = self.session_manager.client_curtain(client).await;
		let curtain = curtain.ok_or_else(Refusal::no_session)?;
		if !curtain.own {
			return Err(Refusal::not_owner());
		}
		if curtain.shared.dismiss() {
			tracing::info!("The player lifted the launch curtain");
		}
		self.curtain(client, permissions).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::control::{CurtainPhase, CurtainPrompt};

	#[test]
	fn the_curtain_is_shown_to_all_and_lifted_by_its_player() {
		let mut curtain = ClientCurtain {
			own: true,
			starting: Some("preparing"),
			launched_at: SystemTime::now(),
			shared: Default::default(),
			shown: Default::default(),
		};
		let preparing = view(Some(&curtain), ClientPermissions::NONE);
		assert_eq!(
			(&preparing["active"], &preparing["phase"], &preparing["dismissible"]),
			(&json!(true), &json!("preparing"), &json!(false))
		);
		curtain.starting = None;
		curtain.shown.up = true;
		curtain.shown.phase = CurtainPhase::AttentionNeeded;
		curtain.shown.prompt = CurtainPrompt::Other;
		curtain.shown.started = Some(Instant::now());
		let waiting = view(Some(&curtain), ClientPermissions::NONE);
		assert_eq!(
			(&waiting["phase"], &waiting["dismissible"], &waiting["prompt"]["kind"]),
			(&json!("attention_needed"), &json!(true), &json!("prompt"))
		);
		curtain.own = false;
		let other = view(Some(&curtain), ClientPermissions::NONE);
		assert_eq!((&other["dismissible"], &other["prompt"]), (&json!(false), &Value::Null));
		curtain.shown.up = false;
		curtain.shown.phase = CurtainPhase::TimedOut;
		assert!(view(Some(&curtain), ClientPermissions::NONE)["reason"].is_string());
		assert_eq!(view(None, ClientPermissions::ALL)["phase"], "ready");
	}
}
