//! The native API over the wire, as Nightjar uses it.

use std::net::SocketAddr;

use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::security_tests::{Fixture, caller, exchange, fixture, session_context};
use super::{Caller, WebLimits};
use crate::app_scanner::{Library, app_uuid, legacy_id};
use crate::session::application::ApplicationConfig;

const PEER: &str = "192.168.1.50:50000";

struct Answer {
	status: u16,
	head: String,
	body: Value,
}

impl Fixture {
	/// A request as the paired client `client`; `headers` each end in CRLF.
	async fn native(&self, client: Option<&str>, method: &str, route: &str, headers: &str, body: &str) -> Answer {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!(
			"{method} /api/native/v1/{route}?uniqueid=1&uuid=2 HTTP/1.1\r\nHost: pc\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
			body.len()
		);
		let response = exchange(&self.server, caller, request).await;
		let (head, body) = response.split_once("\r\n\r\n").unwrap();
		Answer {
			status: head[9..12].parse().unwrap(),
			head: head.to_ascii_lowercase(),
			body: serde_json::from_str(body).unwrap_or(Value::Null),
		}
	}

	async fn get(&self, client: &str, route: &str) -> Value {
		let answer = self.native(Some(client), "GET", route, "", "").await;
		assert_eq!(answer.status, 200, "{route}: {}", answer.body);
		answer.body
	}

	async fn post(&self, client: &str, route: &str) -> Answer {
		self.native(Some(client), "POST", route, "", "{}").await
	}
}

fn action(session: &Value, id: &str) -> Value {
	let actions = session["actions"].as_array().unwrap();
	actions.iter().find(|action| action["id"] == id).unwrap().clone()
}

/// A host with two games and three paired clients, of which `restricted` may only
/// touch its own sessions.
async fn host() -> Fixture {
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[
		ApplicationConfig {
			title: "Steam".into(),
			command: vec!["/usr/bin/steam".into()],
			..Default::default()
		},
		ApplicationConfig {
			title: "Portal 2".into(),
			command: vec!["/usr/bin/steam".into(), "steam://rungameid/620".into()],
			..Default::default()
		},
	]);
	let trust = fixture.client_manager.persistent_state();
	for client in ["owner", "restricted", "trusted"] {
		trust.pair(client.into(), client.into()).unwrap();
	}
	let permissions = ClientPermissions {
		other_sessions: false,
		..ClientPermissions::ALL
	};
	fixture
		.client_manager
		.set_permissions(&fixture.server.session_manager, "restricted", permissions)
		.await
		.unwrap();
	fixture
}

#[tokio::test]
async fn only_paired_clients_are_served() {
	let host = host().await;
	for client in [None, Some("stranger")] {
		for (method, route) in [
			("GET", "capabilities"),
			("GET", "library"),
			("POST", "session/close-game"),
		] {
			let answer = host.native(client, method, route, "", "").await;
			assert_eq!(
				(answer.status, &answer.body["error"]["code"]),
				(403, &json!("not_paired")),
				"{route}"
			);
		}
	}
	let answer = host.native(Some("owner"), "GET", "wake", "", "").await;
	assert_eq!(
		(answer.status, &answer.body["error"]["code"]),
		(404, &json!("not_found"))
	);
	let answer = host
		.native(Some("owner"), "POST", "session/close-game", "", "{\"force\": true}")
		.await;
	assert_eq!(
		(answer.status, &answer.body["error"]["code"]),
		(400, &json!("invalid_request"))
	);
}

#[tokio::test]
async fn capabilities_name_this_host_and_the_clients_permissions() {
	let host = host().await;
	let capabilities = host.get("owner", "capabilities").await;
	assert_eq!(capabilities["api_version"], 1);
	// Nightjar refuses a PC whose ID differs from the one in /serverinfo.
	assert_eq!(capabilities["host"]["unique_id"], host.server.unique_id.as_str());
	let all = json!({ "list": true, "view": true, "launch": true, "host_control": true });
	assert_eq!(capabilities["permissions"], all);
	let restricted = host.get("restricted", "capabilities").await;
	assert_eq!(restricted["permissions"]["host_control"], false);
}

#[tokio::test]
async fn the_library_lists_the_games_of_the_app_list() {
	let host = host().await;
	let library = host.get("owner", "library").await;
	let portal = legacy_id("Portal 2");
	assert_eq!(library["games"].as_array().unwrap().len(), 2);
	assert_eq!(
		library["games"][1],
		json!({
			"install_id": app_uuid(portal),
			"app_id": portal,
			"title": "Portal 2",
			"game_id": "steam:620",
			"store": { "source": "steam", "id": "620", "name": "Steam" },
			"installed": null,
			"running": false,
			"artwork": { "version": "" },
		})
	);
	assert_eq!(library["games"][0]["game_id"], Value::Null);

	// Unchanged: nothing to send. A game that runs is a change, but not of the games.
	let first = host.native(Some("owner"), "GET", "library", "", "").await;
	let tag = first
		.head
		.split("etag: ")
		.nth(1)
		.unwrap()
		.lines()
		.next()
		.unwrap()
		.to_owned();
	let headers = format!("If-None-Match: {tag}\r\n");
	assert_eq!(
		host.native(Some("owner"), "GET", "library", &headers, "").await.status,
		304
	);
	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.application_id = portal;
	let _foreground = host.server.session_manager.reporting_session_for_test(context).await;
	let playing = host.native(Some("owner"), "GET", "library", &headers, "").await;
	assert_eq!(playing.status, 200);
	assert_eq!(playing.body["games"][1]["running"], true);
	assert_eq!(playing.body["revision"], library["revision"]);
}

#[tokio::test]
async fn a_session_is_shown_and_ended_as_the_client_is_allowed() {
	let host = host().await;
	let idle = host.get("owner", "session").await;
	assert_eq!((&idle["state"], &idle["owner"]), (&json!("idle"), &json!("none")));
	assert_eq!(idle["actions"], json!([]));
	assert_eq!(host.post("owner", "session/disconnect").await.status, 409);

	let run = || async {
		let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
		context.client_identity = Some("owner".into());
		host.server.session_manager.reporting_session_for_test(context).await
	};
	let _foreground = run().await;
	let own = host.get("owner", "session").await;
	assert_eq!((&own["owner"], &own["owns_game"]), (&json!("you"), &json!(true)));
	assert!(own["app"]["app_id"].is_i64());
	assert_eq!(action(&own, "close_game")["allowed"], true);

	// Another client that may take the game over still gets Resume and Quit.
	let trusted = host.get("trusted", "session").await;
	assert_eq!(trusted["owner"], "unknown");
	assert_eq!(trusted["app"], own["app"]);
	assert_eq!(action(&trusted, "close_game")["allowed"], true);
	assert_eq!(action(&trusted, "disconnect")["reason"], "not_session_owner");

	let restricted = host.get("restricted", "session").await;
	assert_eq!(
		(&restricted["owner"], &restricted["app"]),
		(&json!("other_device"), &Value::Null)
	);
	assert_eq!(restricted["game_running"], true);
	assert_eq!(action(&restricted, "close_game")["reason"], "not_session_owner");
	for route in ["session/disconnect", "session/end", "session/close-game"] {
		let answer = host.post("restricted", route).await;
		assert_eq!(
			(answer.status, &answer.body["error"]["code"]),
			(409, &json!("not_session_owner")),
			"{route}"
		);
	}
	let suspend = host.post("restricted", "session/suspend").await.body;
	assert_eq!(
		(&suspend["state"], &suspend["reason"]),
		(&json!("refused"), &json!("not_owner"))
	);
	assert_eq!(suspend["app_title"], Value::Null);

	// Nothing to freeze in this session.
	let suspend = host.get("owner", "session/suspend").await;
	assert_eq!(
		(&suspend["state"], &suspend["reason"]),
		(&json!("unavailable"), &json!("no_owned_process"))
	);

	// The game keeps running, as End session promises.
	assert_eq!(host.post("owner", "session/end").await.status, 200);
	assert_eq!(host.get("owner", "session").await["game_running"], true);
	let peer = PEER.parse::<SocketAddr>().unwrap().ip();
	assert!(host.server.session_manager.authorize_stream(peer).await.is_none());

	let closed = host.post("trusted", "session/close-game").await;
	assert_eq!((closed.status, &closed.body["state"]), (200, &json!("idle")));
	assert_eq!(closed.body["game_running"], false);
	assert_eq!(
		host.post("owner", "session/close-game").await.status,
		200,
		"repeating it is safe"
	);
}
