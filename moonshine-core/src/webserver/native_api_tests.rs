//! The native API over the wire, as Nightjar uses it.

use std::net::SocketAddr;

use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::security_tests::{Fixture, caller, exchange, fixture, raw_exchange, session_context};
use super::{Caller, WebLimits};
use crate::app_scanner::{Library, app_uuid, legacy_id};
use crate::power::tests::FakeLogind;
use crate::session::application::ApplicationConfig;

const PEER: &str = "192.168.1.50:50000";

pub(super) struct Answer {
	pub(super) status: u16,
	head: String,
	pub(super) body: Value,
}

impl Fixture {
	async fn permit(&self, client: &str, permissions: ClientPermissions) {
		self.client_manager
			.set_permissions(&self.server.session_manager, client, permissions)
			.await
			.unwrap();
	}

	/// A request as the paired client `client`; `headers` each end in CRLF.
	pub(super) async fn native(
		&self,
		client: Option<&str>,
		method: &str,
		route: &str,
		headers: &str,
		body: &str,
	) -> Answer {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!(
			"{method} /api/native/v1/{route}{}uniqueid=1&uuid=2 HTTP/1.1\r\nHost: pc\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
			if route.contains('?') { "&" } else { "?" },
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

	/// A GET with a query of its own.
	async fn native_query(&self, client: &str, route: &str, query: &str, headers: &str) -> Answer {
		self.native(Some(client), "GET", &format!("{route}?{query}&x=1"), headers, "")
			.await
	}

	pub(super) async fn get(&self, client: &str, route: &str) -> Value {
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
		..Default::default()
	};
	fixture.permit("restricted", permissions).await;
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
	let answer = host.native(Some("owner"), "GET", "dvr", "", "").await;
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
	let all = json!({
		"list": true, "view": true, "launch": true, "host_control": true, "restart_shutdown": false, "sleep": false,
		"pairing_approve": false, "usb": false, "file_upload": false, "file_download": false, "shared_folders": false,
	});
	assert_eq!(capabilities["permissions"], all);
	let restricted = host.get("restricted", "capabilities").await;
	assert_eq!(restricted["permissions"]["host_control"], false);
}

#[tokio::test]
async fn a_client_learns_how_to_wake_this_pc_and_how_it_gets_here() {
	let host = host().await;
	let features = host.get("owner", "capabilities").await["features"].clone();
	assert!(features.as_array().unwrap().contains(&json!("wake")));
	let wake = host.get("owner", "wake").await;
	assert!(
		wake["targets"].is_array() && wake["system"]["sleep"].is_string(),
		"{wake}"
	);
	assert_eq!(host.native(Some("stranger"), "GET", "wake", "", "").await.status, 403);

	let send = async |client: Option<&str>, path: &str| {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!("GET {path} HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n");
		exchange(&host.server, caller, request).await
	};
	let path = "/api/network-path?uniqueid=1";
	let answer = send(Some("owner"), path).await;
	assert!(answer.ends_with(r#"{"kind":"unknown","version":1}"#), "{answer}");
	assert!(send(Some("stranger"), path).await.starts_with("HTTP/1.1 401"));
	assert!(send(None, path).await.starts_with("HTTP/1.1 401"));
	let info = send(Some("owner"), "/serverinfo").await;
	assert!(info.contains("<NetworkPathVersion>1</NetworkPathVersion>"));
}

#[tokio::test]
async fn a_paired_client_measures_its_link_while_nobody_streams() {
	let host = host().await;
	let send = async |client: Option<&str>, https: bool, query: &str| {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, https)
		};
		let request = format!("GET /bandwidth-probe{query} HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n");
		raw_exchange(&host.server, caller, request).await
	};
	let status = |answer: &[u8]| String::from_utf8_lossy(&answer[9..12]).parse::<u16>().unwrap();
	assert_eq!(status(&send(None, true, "").await), 401);
	assert_eq!(status(&send(Some("stranger"), true, "").await), 401);
	assert_eq!(status(&send(Some("owner"), false, "").await), 404, "not over HTTP");
	assert_eq!(status(&send(Some("owner"), true, "?bytes=many").await), 400);
	let answer = send(Some("owner"), true, "?bytes=100000&uniqueid=1").await;
	assert_eq!(status(&answer), 200);
	let head = String::from_utf8_lossy(&answer[..200]).to_ascii_lowercase();
	assert!(head.contains("content-type: application/octet-stream") && !head.contains("content-length"));
	assert!((100_000..101_000).contains(&answer.len()), "{}", answer.len());

	let permit = host.server.link_probe_slots.clone().acquire_owned().await.unwrap();
	assert_eq!(status(&send(Some("owner"), true, "").await), 429);
	drop(permit);
	let info = send(Some("owner"), true, "").await;
	assert_eq!(status(&info), 200);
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
	assert_eq!(host.post("owner", "session/continue-here").await.status, 409);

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

	let refused = host.post("restricted", "session/continue-here").await;
	assert_eq!(
		(refused.status, &refused.body["error"]["code"]),
		(403, &json!("permission_required"))
	);
	assert_eq!(host.post("trusted", "session/continue-here").await.status, 200);
	assert_eq!(
		host.get("owner", "session").await["moved_to"]["device"],
		"another device"
	);

	let closed = host.post("trusted", "session/close-game").await;
	assert_eq!((closed.status, &closed.body["state"]), (200, &json!("idle")));
	assert_eq!(closed.body["game_running"], false);
	assert_eq!(
		host.post("owner", "session/close-game").await.status,
		200,
		"repeating it is safe"
	);
}

#[tokio::test]
async fn the_launch_curtain_is_offered_when_it_is_on_and_lifted_by_its_player() {
	let mut host = host().await;
	let offered = async |host: &Fixture| {
		let features = host.get("owner", "capabilities").await["features"].clone();
		features.as_array().unwrap().contains(&json!("session.launch_curtain"))
	};
	assert!(!offered(&host).await);
	host.server.offers.launch_curtain = true;
	assert!(offered(&host).await);
	let dismiss = "session/curtain/dismiss";
	assert_eq!(host.get("owner", "session/curtain").await["active"], false);
	let refused = host.post("owner", dismiss).await;
	assert_eq!(
		(refused.status, &refused.body["error"]["code"]),
		(409, &json!("no_session"))
	);

	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.client_identity = Some("owner".into());
	context.options.launch_curtain = true;
	let _foreground = host.server.session_manager.reporting_session_for_test(context).await;
	let starting = host.get("owner", "session/curtain").await;
	assert_eq!(
		(&starting["active"], &starting["phase"]),
		(&json!(true), &json!("starting_app"))
	);
	let refused = host.post("restricted", dismiss).await;
	assert_eq!(
		(refused.status, &refused.body["error"]["code"]),
		(409, &json!("not_session_owner"))
	);
	assert_eq!(host.native(None, "POST", dismiss, "", "{}").await.status, 403);
	let answer = host.native(Some("owner"), "POST", dismiss, "", "{\"all\":true}").await;
	assert_eq!(answer.status, 400);
	assert_eq!(host.post("owner", dismiss).await.status, 200);
}

#[tokio::test]
async fn devices_keep_their_stream_profiles_on_this_pc() {
	let mut host = host().await;
	let directory = tempfile::tempdir().unwrap();
	let cover = directory.path().join("cover.png");
	image::RgbImage::new(60, 80).save(&cover).unwrap();
	host.server.library = Library::fixed(&[ApplicationConfig {
		title: "Portal 2".into(),
		boxart: Some(cover),
		..toml::from_str("title = ''\ncommand = ['steam']\nstream_max_fps = 60").unwrap()
	}]);
	let portal = legacy_id("Portal 2");
	let snapshot = async |client: &str, query: &str| host.get(client, &format!("hub/snapshot{query}")).await;
	let first = snapshot("owner", "").await;
	assert_eq!(
		(&first["profiles"], &first["snapshot_revision"]),
		(&json!([]), &json!(0))
	);
	assert_eq!(first["host_unique_id"], host.server.unique_id.as_str());
	assert_eq!(
		first["host_overrides_summary"],
		json!([{ "app_id": portal, "source": "app", "locked_keys": ["fps"] }])
	);
	let device = first["caller_device_uuid"].as_str().unwrap().to_owned();
	assert!(device != "owner" && device.len() == 32, "{device}");

	// The digest is that of the cover it serves.
	let entry = &first["covers"][0];
	let etag = format!("etag: \"{}\"", entry["etag"].as_str().unwrap());
	assert_eq!(
		(&entry["app_id"], &entry["mime"]),
		(&json!(portal), &json!("image/png"))
	);
	let known = format!("If-None-Match: \"{}\"\r\n", entry["etag"].as_str().unwrap());
	let unchanged = host
		.native(Some("owner"), "GET", &format!("hub/covers/{portal}"), &known, "")
		.await;
	assert!(unchanged.status == 304 && unchanged.head.contains(&etag));
	assert_eq!(
		host.native(Some("owner"), "GET", "hub/covers/7", "", "").await.status,
		404
	);

	let change = async |client: Option<&str>, method: &str, base: &str, body: &Value| {
		let headers = match base {
			"" => String::new(),
			base => format!("If-Match: {base}\r\n"),
		};
		let body = if body.is_null() {
			String::new()
		} else {
			body.to_string()
		};
		host.native(client, method, "hub/profiles/couch", &headers, &body).await
	};
	let couch = json!({ "scope": "device", "name": "Couch", "stream": { "fps": 90 } });
	assert_eq!(change(None, "PUT", "0", &couch).await.status, 403);
	assert_eq!(change(Some("stranger"), "PUT", "0", &couch).await.status, 403);
	assert_eq!(change(Some("owner"), "PUT", "", &couch).await.status, 428);
	let saved = change(Some("owner"), "PUT", "\"0\"", &couch).await;
	assert_eq!((saved.status, &saved.body["revision"]), (200, &json!(1)));
	assert_eq!(saved.body["owner_device_uuid"], device.as_str());
	let conflict = change(Some("owner"), "PUT", "\"0\"", &couch).await;
	assert_eq!(
		(conflict.status, &conflict.body["error"]["code"]),
		(409, &json!("revision_conflict"))
	);
	assert!(conflict.head.contains("x-hub-current-revision: 1"), "{}", conflict.head);
	let large = json!({ "scope": "device", "name": "Couch", "stream": { "x": "y".repeat(70_000) } });
	assert_eq!(change(Some("owner"), "PUT", "\"1\"", &large).await.status, 413);
	assert_eq!(
		change(Some("trusted"), "DELETE", "\"1\"", &Value::Null).await.status,
		403
	);

	// Another device finds it only if it may use the others' sessions.
	assert_eq!(snapshot("owner", "").await["profiles"][0]["name"], "Couch");
	let count = async |client: &str, query: &str| {
		// `native` ends each path with its own query.
		let headers = "";
		let answer = host.native_query(client, "hub/snapshot", query, headers).await;
		answer.body["profiles"].as_array().unwrap().len()
	};
	assert_eq!(count("trusted", "").await, 0);
	assert_eq!(count("trusted", "all_devices=1").await, 1);
	assert_eq!(count("restricted", "all_devices=1").await, 0);
	let deleted = change(Some("owner"), "DELETE", "\"1\"", &Value::Null).await;
	assert_eq!(deleted.body, json!({ "deleted": true, "snapshot_revision": 2 }));
}

/// Whether `logind` was asked for something within the time an accepted request
/// takes, and for what.
async fn done(logind: &FakeLogind) -> Vec<&'static str> {
	for _ in 0..30 {
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		let done = std::mem::take(&mut logind.state().done);
		if !done.is_empty() {
			return done;
		}
	}
	Vec::new()
}

/// A host with a logind of its own, where only `trusted` may turn it off.
async fn host_with_logind() -> (Fixture, FakeLogind, impl Sized) {
	let mut host = host().await;
	let (power, logind, bus) = crate::power::tests::fake().await;
	host.server.power = std::sync::Arc::new(power);
	host.permit("trusted", ClientPermissions::ALL).await;
	(host, logind, bus)
}

#[tokio::test]
async fn restart_and_shutdown_need_the_permission_a_token_and_an_idle_pc() {
	let (host, logind, _bus) = host_with_logind().await;
	let act = async |client: &str, action: &str, token: &Value| {
		let body = json!({ "token": token }).to_string();
		let answer = host
			.native(Some(client), "POST", &format!("power/{action}"), "", &body)
			.await;
		(answer.status, answer.body["error"]["code"].clone())
	};

	let capabilities = host.get("owner", "capabilities").await;
	let features = capabilities["features"].as_array().unwrap();
	assert!(features.contains(&json!("power.restart")) && features.contains(&json!("power.shutdown")));
	assert!(!features.contains(&json!("power.hibernate")), "this PC cannot");
	assert_eq!(
		host.get("trusted", "capabilities").await["permissions"]["restart_shutdown"],
		true
	);

	let refused = host.get("owner", "power").await;
	assert_eq!(
		(&refused["restart"]["available"], &refused["token"]),
		(&json!(false), &Value::Null)
	);
	assert_eq!(
		act("owner", "restart", &json!("x")).await,
		(403, json!("permission_required"))
	);

	let offer = host.get("trusted", "power").await;
	assert_eq!(offer["shutdown"], json!({ "available": true, "reason": null }));
	assert_eq!(offer["hibernate"]["available"], false);
	assert_eq!(
		act("trusted", "shutdown", &Value::Null).await,
		(400, json!("invalid_request"))
	);
	assert_eq!(
		act("trusted", "shutdown", &json!("x")).await,
		(409, json!("token_expired"))
	);
	assert_eq!(
		act("trusted", "hibernate", &offer["token"]).await,
		(404, json!("not_found"))
	);
	assert_eq!(
		act("trusted", "explode", &offer["token"]).await,
		(404, json!("not_found"))
	);
	assert_eq!(act("trusted", "shutdown", &offer["token"]).await, (202, Value::Null));
	assert_eq!(
		act("trusted", "shutdown", &offer["token"]).await,
		(409, json!("token_expired"))
	);
	assert_eq!(done(&logind).await, ["power off"], "once");

	// The permission is taken away while the answer travels.
	let offer = host.get("trusted", "power").await;
	assert_eq!(act("trusted", "restart", &offer["token"]).await, (202, Value::Null));
	host.permit("trusted", ClientPermissions::default()).await;
	assert!(done(&logind).await.is_empty());
	host.permit("trusted", ClientPermissions::ALL).await;

	// Something came up between the offer and the confirmation.
	let offer = host.get("trusted", "power").await;
	logind.block("shutdown", "Updater", "block");
	assert_eq!(
		act("trusted", "restart", &offer["token"]).await,
		(409, json!("host_in_use"))
	);
	logind.state().inhibitors.clear();
	let context = session_context("10.0.0.2".parse().unwrap());
	let _foreground = host.server.session_manager.reporting_session_for_test(context).await;
	let busy = host.get("trusted", "power").await;
	assert_eq!(busy["restart"]["available"], false);
	assert!(
		busy["restart"]["reason"].as_str().unwrap().contains("still running"),
		"{busy}"
	);
	assert_eq!(
		act("trusted", "restart", &offer["token"]).await,
		(409, json!("host_in_use"))
	);
	assert!(done(&logind).await.is_empty());
}

#[tokio::test]
async fn sleep_follows_vibepollos_requests() {
	let (host, logind, _bus) = host_with_logind().await;
	let send = async |client: Option<&str>, method: &str, path: &str| {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!("{method} {path} HTTP/1.1\r\nHost: pc\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
		let answer = exchange(&host.server, caller, request).await;
		let status: u16 = answer[9..12].parse().unwrap();
		if path.starts_with("/power-actions") {
			assert!(answer.contains(&format!("status_code=\"{status}\"")), "{answer}");
		}
		(status, answer)
	};
	let (_, info) = send(Some("trusted"), "GET", "/serverinfo").await;
	assert!(
		info.contains("<PowerActionVersion>1</PowerActionVersion><SleepSupported>1</SleepSupported><SleepAllowed>1<")
	);
	let (_, info) = send(Some("owner"), "GET", "/serverinfo").await;
	assert!(info.contains("<SleepSupported>1</SleepSupported><SleepAllowed>0<"));
	assert!(!send(None, "GET", "/serverinfo").await.1.contains("Sleep"));

	assert_eq!(send(None, "GET", "/power-actions/v1").await.0, 401);
	let (status, offer) = send(Some("owner"), "GET", "/power-actions/v1").await;
	assert!(status == 200 && offer.contains("<SleepAvailable>0<") && !offer.contains("SleepToken>"));
	assert_eq!(
		send(Some("owner"), "POST", "/power-actions/v1/sleep?token=x").await.0,
		403
	);

	let (_, offer) = send(Some("trusted"), "GET", "/power-actions/v1").await;
	let token = offer.split_once("<SleepToken>").unwrap().1.split_once('<').unwrap().0;
	let sleep = format!("/power-actions/v1/sleep?token={token}");
	assert_eq!(send(Some("trusted"), "GET", &sleep).await.0, 405);
	assert_eq!(send(Some("trusted"), "POST", "/power-actions/v1/sleep").await.0, 409);
	let (status, accepted) = send(Some("trusted"), "POST", &sleep).await;
	assert!(status == 202 && accepted.contains("<SleepAccepted>1<"));
	assert_eq!(done(&logind).await, ["suspend"]);
	assert_eq!(send(Some("trusted"), "POST", &sleep).await.0, 409, "spent");

	logind.state().answer = "challenge".into();
	assert_eq!(send(Some("trusted"), "POST", &sleep).await.0, 501);
}

#[tokio::test]
async fn pc_commands_are_named_only_to_clients_that_may_run_them() {
	let mut host = host().await;
	host.server.pc_commands = ["Lock & leave".to_string(), "Mute".to_string()].into();
	host.permit("trusted", ClientPermissions::ALL).await;
	let info = async |client: Option<&str>| {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = "GET /serverinfo HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n";
		exchange(&host.server, caller, request.into()).await
	};
	let listed = info(Some("trusted")).await;
	assert!(
		listed.contains("<ServerCommand>Lock &amp; leave</ServerCommand><ServerCommand>Mute</ServerCommand>"),
		"{listed}"
	);
	for client in [None, Some("owner")] {
		assert!(!info(client).await.contains("ServerCommand"), "{client:?}");
	}
	// Apollo's bits: list, view, launch, all input; with everything also the
	// clipboard and commands.
	assert!(info(Some("owner")).await.contains("<Permission>117448448</Permission>"));
	assert!(listed.contains("<Permission>118693632</Permission>"), "{listed}");
	assert!(
		!info(None).await.contains("Permission"),
		"it would offer a one-time PIN"
	);
}

#[tokio::test]
async fn the_clipboard_is_for_a_permitted_client_that_streams() {
	let host = host().await;
	host.permit("trusted", ClientPermissions::ALL).await;
	let send = async |client: Option<&str>, query: &str| {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!("GET /actions/clipboard?{query} HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n");
		exchange(&host.server, caller, request).await[9..12]
			.parse::<u16>()
			.unwrap()
	};
	assert_eq!(send(None, "type=text").await, 401);
	assert_eq!(send(Some("owner"), "type=text").await, 403, "no permission");
	assert_eq!(send(Some("trusted"), "type=files").await, 400);
	assert_eq!(send(Some("trusted"), "type=text").await, 403, "no stream");
}

/// Both are offered, and say so when there is no stream to change.
#[tokio::test]
async fn listening_needs_the_clients_own_stream() {
	let host = host().await;
	let features = host.get("owner", "capabilities").await["features"].clone();
	for feature in ["audio.night_mode", "audio.headphone_surround"] {
		assert!(features.as_array().unwrap().contains(&json!(feature)), "{features}");
	}
	let audio = host.get("owner", "audio").await;
	assert_eq!(audio["settings"][0]["reason"], "no_session");
	let change = json!({ "changes": [{ "id": "audio.night_mode", "value": true }] }).to_string();
	let answer = host.native(Some("owner"), "POST", "audio/settings", "", &change).await;
	assert_eq!(
		(answer.status, &answer.body["error"]["code"]),
		(409, &json!("no_session"))
	);
	let answer = host.native(None, "GET", "audio", "", "").await;
	assert_eq!(answer.status, 403);
}

/// The upgrade, then USB/IP over the same connection until the tunnel closes.
#[tokio::test]
async fn a_usb_tunnel_opens_once_for_the_client_that_streams() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	let mut host = host().await;
	let tunnel = async |host: &Fixture, client: &str, headers: String| {
		let caller = Caller {
			fingerprint: Some(client.to_owned()),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let (mut connection, serving) = tokio::io::duplex(64 * 1024);
		let server = host.server.clone();
		tokio::spawn(async move {
			let activity = crate::ingress::ConnectionActivity::untracked();
			server
				.serve_http(hyper_util::rt::TokioIo::new(serving), caller, activity)
				.await;
		});
		let request = format!("GET /api/native/v1/usb/tunnel HTTP/1.1\r\nHost: pc\r\n{headers}\r\n");
		connection.write_all(request.as_bytes()).await.unwrap();
		let mut head = Vec::new();
		while !head.ends_with(b"\r\n\r\n") {
			head.push(connection.read_u8().await.unwrap());
		}
		(String::from_utf8(head).unwrap(), connection)
	};
	let upgrade = |token: &str| {
		format!("Connection: Upgrade\r\nUpgrade: rubylight-usbip/1\r\nX-Rubylight-Usb-Token: {token}\r\n")
	};
	host.permit("owner", ClientPermissions::ALL).await;
	host.permit("trusted", ClientPermissions::ALL).await;
	let (head, _) = tunnel(&host, "owner", upgrade("00")).await;
	assert!(head.starts_with("HTTP/1.1 403"), "off by default: {head}");
	assert_eq!(host.get("owner", "capabilities").await["permissions"]["usb"], true);

	let (_driver, usb) = crate::usb::UsbHost::for_test();
	host.server.session_manager.set_usb(usb.clone());
	let features = host.get("owner", "capabilities").await["features"].clone();
	assert!(features.as_array().unwrap().contains(&json!("usb")));

	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.client_identity = Some("owner".into());
	let _session = host.server.session_manager.reporting_session_for_test(context).await;
	let (sender, mut answers) = tokio::sync::mpsc::channel(4);
	let stream = usb.stream("tag", sender);
	let mut attach = vec![1, 0, 0, 0, 1, 0, 0, 0, 0x09, 0x12, 1, 0, 0, 3, 3, 4];
	attach.extend(b"1-1Test");
	stream.message(&attach, true);
	let token = hex::encode(&answers.recv().await.unwrap()[8..]);

	let (head, _) = tunnel(&host, "owner", format!("X-Rubylight-Usb-Token: {token}\r\n")).await;
	assert!(head.starts_with("HTTP/1.1 400"), "no upgrade: {head}");
	let (head, _) = tunnel(&host, "trusted", upgrade(&token)).await;
	assert!(head.starts_with("HTTP/1.1 404"), "it does not stream: {head}");
	let (head, mut connection) = tunnel(&host, "owner", upgrade(&token)).await;
	assert!(head.starts_with("HTTP/1.1 101"), "{head}");
	let mut import = [0; 40];
	connection.read_exact(&mut import).await.unwrap();
	assert_eq!(import[..12], [1, 0x11, 0x80, 3, 0, 0, 0, 0, b'1', b'-', b'1', 0]);
	let (head, _) = tunnel(&host, "owner", upgrade(&token)).await;
	assert!(head.starts_with("HTTP/1.1 404"), "a token works once: {head}");
	drop(connection);
	assert_eq!(answers.recv().await.unwrap()[8..10], [3, 6], "the device never came");

	host.permit("owner", ClientPermissions::default()).await;
	let (head, _) = tunnel(&host, "owner", upgrade(&token)).await;
	assert!(head.starts_with("HTTP/1.1 403"), "{head}");
}
