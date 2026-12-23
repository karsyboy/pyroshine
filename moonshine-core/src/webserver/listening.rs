//! Night mode and headphone surround in the native API: what the client's stream does with the
//! sound for its listener ([`crate::session::stream::audio::Listening`]).
//!
//! A change applies to the client's own stream from the next packet and is never saved. The
//! client's next stream of the same application starts with it, unless the launch named the
//! setting.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use hyper::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::Webserver;
use super::native_api::{Answer, Refusal};
use super::responses::json_response;
use crate::session::manager::ClientListening;
use crate::session::stream::audio::{ListeningChoice, ListeningSwitches};

pub(super) const FEATURES: [&str; 2] = [NIGHT_MODE, HEADPHONE_SURROUND];
const NIGHT_MODE: &str = "audio.night_mode";
const HEADPHONE_SURROUND: &str = "audio.headphone_surround";

/// What clients last switched, by client and application, until the server ends.
#[derive(Default)]
pub(super) struct ListeningChoices {
	choices: Mutex<HashMap<(String, i32), ListeningChoice>>,
	/// Goes up with every change.
	revision: AtomicU64,
}

impl ListeningChoices {
	pub(super) fn of(&self, client: &str, application: i32) -> ListeningChoice {
		let choices = self.choices.lock().unwrap_or_else(PoisonError::into_inner);
		choices
			.get(&(client.to_string(), application))
			.copied()
			.unwrap_or_default()
	}

	fn remember(&self, client: &str, application: i32, change: ListeningChoice) {
		let mut choices = self.choices.lock().unwrap_or_else(PoisonError::into_inner);
		let choice = choices.entry((client.to_string(), application)).or_default();
		*choice = change.or(*choice);
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Changes {
	changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
	id: String,
	value: Value,
}

fn choice(body: &[u8]) -> Result<ListeningChoice, Refusal> {
	let request: Changes = serde_json::from_slice(body).map_err(|_| {
		Refusal::new(
			StatusCode::BAD_REQUEST,
			"invalid_request",
			"The request is not a list of changes.",
		)
	})?;
	let mut choice = ListeningChoice::default();
	for change in request.changes {
		let setting = match change.id.as_str() {
			NIGHT_MODE => &mut choice.night_mode,
			HEADPHONE_SURROUND => &mut choice.headphone_surround,
			_ => return Err(Refusal::not_offered()),
		};
		let Value::Bool(on) = change.value else {
			return Err(Refusal::new(
				StatusCode::UNPROCESSABLE_ENTITY,
				"invalid_value",
				"This setting is on or off.",
			));
		};
		*setting = Some(on);
	}
	Ok(choice)
}

/// The settings of the stream; `None` without one.
fn view(revision: u64, switches: Option<&ListeningSwitches>) -> Value {
	let setting = |id: &str| json!({ "id": id, "group": "sound", "kind": "toggle" });
	let settings = [NIGHT_MODE, HEADPHONE_SURROUND].map(|id| {
		let mut setting = setting(id);
		let Some(switches) = switches else {
			setting["state"] = "temporarily_unavailable".into();
			setting["reason"] = "no_session".into();
			setting["message"] = "This device does not stream anything.".into();
			return setting;
		};
		let on = |switch: &AtomicBool| switch.load(Ordering::Relaxed);
		setting["state"] = "configurable".into();
		if id == NIGHT_MODE {
			setting["value"] = on(&switches.night_mode).into();
			return setting;
		}
		let surround = on(&switches.headphone_surround);
		setting["value"] = surround.into();
		let note = if switches.surround_stream() {
			Some((
				"client_surround",
				"This device asked for surround sound and places it itself.",
			))
		} else if surround && !switches.surround_capture() {
			Some(("next_stream", "Headphone surround applies from the next stream."))
		} else {
			None
		};
		if let Some((reason, message)) = note {
			setting["reason"] = reason.into();
			setting["message"] = message.into();
		}
		setting
	});
	json!({
		"revision": revision,
		"changes_end_with_stream": true,
		"settings": settings,
	})
}

impl Webserver {
	pub(super) async fn listening(&self, client: &str) -> Answer {
		let stream = self.session_manager.listening(client).await;
		let revision = self.listening_choices.revision.load(Ordering::Relaxed);
		let view = view(revision, stream.as_ref().map(|stream| &*stream.switches));
		Ok(json_response(StatusCode::OK, &view))
	}

	pub(super) async fn change_listening(&self, client: &str, body: &[u8]) -> Answer {
		let change = choice(body)?;
		let Some(ClientListening {
			switches,
			named,
			application_id,
		}) = self.session_manager.listening(client).await
		else {
			return Err(Refusal::new(
				StatusCode::CONFLICT,
				"no_session",
				"This device does not stream anything.",
			));
		};
		let mut remembered = ListeningChoice::default();
		for (switch, value, named, remembered) in [
			(
				&switches.night_mode,
				change.night_mode,
				named.night_mode,
				&mut remembered.night_mode,
			),
			(
				&switches.headphone_surround,
				change.headphone_surround,
				named.headphone_surround,
				&mut remembered.headphone_surround,
			),
		] {
			let Some(on) = value else {
				continue;
			};
			if switch.swap(on, Ordering::Relaxed) != on {
				self.listening_choices.revision.fetch_add(1, Ordering::Relaxed);
			}
			*remembered = value.filter(|_| named.is_none());
		}
		self.listening_choices.remember(client, application_id, remembered);
		self.listening(client).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::audio::{AudioChannels, AudioConfig, AudioStreamContext, Listening};

	fn switches(channels: AudioChannels, headphone_surround: bool) -> ListeningSwitches {
		ListeningSwitches::new(&AudioStreamContext {
			packet_duration_ms: 5,
			audio_config: AudioConfig::from_channels(channels, 0, false),
			listening: Listening {
				night_mode: true,
				headphone_surround,
			},
			..Default::default()
		})
	}

	#[test]
	fn the_view_says_what_does_not_apply() {
		let nothing = view(4, None);
		assert_eq!(nothing["revision"], 4);
		for setting in nothing["settings"].as_array().unwrap() {
			assert_eq!(setting["state"], "temporarily_unavailable");
			assert_eq!(setting["reason"], "no_session");
			assert!(setting.get("value").is_none());
		}
		let reason = |switches: &ListeningSwitches| view(0, Some(switches))["settings"][1]["reason"].clone();
		let stereo = switches(AudioChannels::Stereo, false);
		let settings = &view(0, Some(&stereo))["settings"];
		assert_eq!(
			(&settings[0]["value"], &settings[1]["value"]),
			(&json!(true), &json!(false))
		);
		assert_eq!(reason(&stereo), Value::Null);
		// The application already plays in stereo.
		stereo.headphone_surround.store(true, Ordering::Relaxed);
		assert_eq!(reason(&stereo), "next_stream");
		assert_eq!(reason(&switches(AudioChannels::Stereo, true)), Value::Null);
		assert_eq!(reason(&switches(AudioChannels::Surround71, true)), "client_surround");
	}

	#[test]
	fn changes_are_checked() {
		let status = |body: Value| choice(body.to_string().as_bytes()).map_err(|refusal| refusal.status());
		let change = |id: &str, value: Value| json!({ "changes": [{ "id": id, "value": value }] });
		assert_eq!(
			status(change(NIGHT_MODE, json!(false))).unwrap(),
			ListeningChoice {
				night_mode: Some(false),
				headphone_surround: None
			}
		);
		assert_eq!(status(change("audio.party", json!(true))).unwrap_err(), 404);
		assert_eq!(status(change(NIGHT_MODE, json!("on"))).unwrap_err(), 422);
		assert_eq!(status(json!({ "changes": [], "more": 1 })).unwrap_err(), 400);
	}

	#[test]
	fn a_choice_is_kept_for_its_client_and_application() {
		let choices = ListeningChoices::default();
		let night = |on| ListeningChoice {
			night_mode: Some(on),
			..Default::default()
		};
		choices.remember("phone", 7, night(true));
		let surround = ListeningChoice {
			headphone_surround: Some(true),
			..Default::default()
		};
		choices.remember("phone", 7, surround);
		assert_eq!(choices.of("phone", 7), night(true).or(surround));
		assert_eq!(choices.of("phone", 8), ListeningChoice::default());
		assert_eq!(choices.of("tablet", 7), ListeningChoice::default());
	}
}
