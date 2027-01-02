//! The web management API over a real listener: authentication, browser
//! protections and the shared operations it exposes.

use crate::management::HostCapabilities;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use moonshine_management::dto::{ClientFrameLimit, ClientPermissions, ClientSettings};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::{Assets, Hosts, WebServer};
use crate::clients::{ClientManager, PendingClient, new_approval_token};
use crate::config::Config;
use crate::management::auth::Auth;
use crate::management::hub::EventKind;
use crate::management::true_hdr::TrueHdr;
use crate::management::updates::{Installation, Updates};
use crate::management::{Management, ServerFacts};
use crate::session::manager::SessionManager;
use crate::true_hdr_runtime::Runtime;
use crate::true_hdr_runtime::tests as fake_runtime;

const CONFIG: &str = "name = \"Test host\"\n# kept\naddress = \"0.0.0.0\"\n";

struct Server {
	address: SocketAddr,
	management: Arc<Management>,
	clients: ClientManager,
	shutdown: async_shutdown::ShutdownManager<crate::ShutdownReason>,
	_directory: tempfile::TempDir,
}

async fn start() -> Server {
	start_with(|_, _| ()).await
}

/// `change` gets the server's folder before the server runs.
async fn start_with(change: impl FnOnce(&mut Management, &std::path::Path)) -> Server {
	let directory = tempfile::tempdir().unwrap();
	let config_path = directory.path().join("config.toml");
	std::fs::write(&config_path, CONFIG).unwrap();
	let shutdown = async_shutdown::ShutdownManager::new();
	let certificate = rcgen::generate_simple_self_signed(vec!["host".into()])
		.unwrap()
		.cert
		.pem();
	let clients =
		ClientManager::isolated_with_identity(directory.path().join("state.toml"), certificate, String::new());
	clients.ensure_cleanup(shutdown.clone());
	let mut config = Config::default();
	config.profiles.shared_libraries =
		crate::profiles::SharedLibraries::Folders(vec![directory.path().join("library")]);
	config.profiles.layers_dir = directory.path().join("changed").display().to_string();
	config.webserver.enable_pairing = true;
	let profiles = crate::profiles::ProfileUpkeep::open(clients.persistent_state(), &config);
	let sessions = SessionManager::with_profiles_for_test(shutdown.clone(), Some(profiles));
	let facts = ServerFacts {
		version: "test".into(),
		config_path,
		host: HostCapabilities {
			supported_codecs: crate::healthcheck::CODEC_H264,
			dma_buf: true,
			gpu_name: "Test GPU".into(),
			..Default::default()
		},
		hdr_advertised: false,
		health: None,
	};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	listener.set_nonblocking(true).unwrap();
	let address = listener.local_addr().unwrap();
	let mut management = Management::new(
		facts,
		&config,
		crate::management::Services {
			library: crate::app_scanner::Library::fixed(&config.applications),
			sessions,
			clients: clients.clone(),
			auth: Arc::new(Auth::open(directory.path().join("management.json"))),
		},
		Some(format!("http://{address}/")),
		shutdown.clone(),
	);
	// Never asks the real release server.
	management.updates = Arc::new(Updates::with(
		directory.path().join("updates.json"),
		env!("CARGO_PKG_VERSION"),
		Installation::Portable,
		Arc::new(|| Box::pin(async { Ok(br#"[{"tag_name":"v999.0.0"}]"#.to_vec()) })),
	));
	// Nor NVIDIA's, and it leaves the download of the user who runs the test alone.
	management.true_hdr = Arc::new(TrueHdr::for_test(
		Arc::new(Runtime::new(
			directory.path().join("truehdr"),
			fake_runtime::pin("https://localhost/", b""),
		)),
		Err("There is no graphics card in this test.".into()),
		|| Err("There is no server in this test.".into()),
		management.hub.clone(),
	));
	change(&mut management, directory.path());
	let management = Arc::new(management);
	let server = WebServer {
		listener,
		address,
		browser_streaming: true,
		tls: None,
		url: format!("http://{address}/"),
		assets: Assets::from_files(
			&[
				("index.html", "<!doctype html><title>Pyroshine</title>"),
				("assets/app.js", "export {}"),
			],
			Some(env!("CARGO_PKG_VERSION")),
		),
		hosts: Hosts::new(address.port(), address.ip(), &[]),
	};
	tokio::spawn({
		let management = management.clone();
		async move { crate::management::observers::follow(&management).await }
	});
	tokio::spawn(server.serve(management.clone(), shutdown.clone()));
	Server {
		address,
		management,
		clients,
		shutdown,
		_directory: directory,
	}
}

struct Reply {
	status: u16,
	headers: Vec<(String, String)>,
	body: String,
}

impl Reply {
	fn header(&self, name: &str) -> Option<&str> {
		self.headers
			.iter()
			.find(|(key, _)| key.eq_ignore_ascii_case(name))
			.map(|(_, value)| value.as_str())
	}

	fn json(&self) -> Value {
		serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
	}

	fn kind(&self) -> String {
		self.json()["error"]["kind"].as_str().unwrap_or_default().to_string()
	}
}

/// A browser-like client: it keeps the cookie and sends same-origin headers.
struct Browser {
	address: SocketAddr,
	cookie: Option<String>,
	csrf: Option<String>,
}

impl Browser {
	fn new(server: &Server) -> Self {
		Self {
			address: server.address,
			cookie: None,
			csrf: None,
		}
	}

	fn host(&self) -> String {
		self.address.to_string()
	}

	async fn send(&mut self, method: &str, path: &str, extra: &[(&str, String)], body: Option<&str>) -> Reply {
		let mut request = format!(
			"{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
			self.host()
		);
		if let Some(cookie) = &self.cookie {
			request.push_str(&format!("Cookie: {cookie}\r\n"));
		}
		for (name, value) in extra {
			request.push_str(&format!("{name}: {value}\r\n"));
		}
		match body {
			Some(body) => request.push_str(&format!(
				"Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
				body.len()
			)),
			None => request.push_str("\r\n"),
		}
		let reply = raw(self.address, &request).await;
		if let Some(cookie) = reply.header("set-cookie") {
			let pair = cookie.split(';').next().unwrap().to_string();
			self.cookie = (!pair.ends_with('=')).then_some(pair);
		}
		if let Some(csrf) = serde_json::from_str::<Value>(&reply.body)
			.ok()
			.and_then(|body| body["csrf_token"].as_str().map(str::to_string))
		{
			self.csrf = Some(csrf);
		}
		reply
	}

	fn same_origin(&self) -> Vec<(&'static str, String)> {
		let mut headers = vec![
			("Origin", format!("http://{}", self.host())),
			("Sec-Fetch-Site", "same-origin".to_string()),
		];
		if let Some(csrf) = &self.csrf {
			headers.push(("X-CSRF-Token", csrf.clone()));
		}
		headers
	}

	async fn get(&mut self, path: &str) -> Reply {
		let headers = vec![("Sec-Fetch-Site", "same-origin".to_string())];
		self.send("GET", path, &headers, None).await
	}

	async fn post(&mut self, path: &str, body: Value) -> Reply {
		let headers = self.same_origin();
		self.send("POST", path, &headers, Some(&body.to_string())).await
	}

	async fn put(&mut self, path: &str, body: Value) -> Reply {
		let headers = self.same_origin();
		self.send("PUT", path, &headers, Some(&body.to_string())).await
	}

	async fn sign_in(&mut self, server: &Server) {
		let code = server.management.op_create_setup_code(false).unwrap();
		let reply = self
			.post(
				"/api/v1/auth/setup",
				json!({ "code": code, "password": "correct horse battery" }),
			)
			.await;
		assert_eq!(reply.status, 200, "{}", reply.body);
	}
}

/// What the server answers, byte by byte.
async fn exchange(address: SocketAddr, request: &[u8]) -> Vec<u8> {
	let mut stream = TcpStream::connect(address).await.unwrap();
	// It may answer, and close, before it has read all.
	let _ = stream.write_all(request).await;
	let mut response = Vec::new();
	let read = stream.read_to_end(&mut response);
	let _ = tokio::time::timeout(Duration::from_secs(10), read)
		.await
		.expect("response in time");
	response
}

async fn raw(address: SocketAddr, request: &str) -> Reply {
	reply(&exchange(address, request.as_bytes()).await)
}

fn reply(response: &[u8]) -> Reply {
	let text = String::from_utf8_lossy(response).to_string();
	let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
	let mut lines = head.lines();
	let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
	let headers = lines
		.filter_map(|line| line.split_once(':'))
		.map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
		.collect();
	Reply {
		status,
		headers,
		body: body.to_string(),
	}
}

#[tokio::test]
async fn the_api_requires_a_session_even_from_loopback() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	for path in [
		"/api/v1/overview",
		"/api/v1/server",
		"/api/v1/clients",
		"/api/v1/config",
		"/api/v1/profiles",
		"/api/v1/profiles/games",
		"/api/v1/profiles/icons",
		"/api/v1/profiles/icon?icon=star",
		"/api/v1/profiles/played",
		"/api/v1/diagnostics/report",
		"/api/v1/stream",
		"/api/v1/auth/sessions",
		"/api/v1/library/artwork?key=manual:0",
		"/api/v1/true-hdr",
	] {
		let reply = browser.get(path).await;
		assert_eq!(
			(reply.status, reply.kind().as_str()),
			(401, "unauthenticated"),
			"{path}"
		);
	}
	for (path, body) in [
		("/api/v1/session/end", json!({})),
		("/api/v1/server/restart", json!({})),
		("/api/v1/clients/revoke", json!({ "fingerprint": "00".repeat(32) })),
		("/api/v1/profiles", json!({ "name": "Alex" })),
		("/api/v1/profiles/delete", json!({ "id": "alex" })),
		("/api/v1/profiles/copy", json!({ "id": "alex", "name": "Sam" })),
		("/api/v1/profiles/copy/cancel", json!({})),
		(
			"/api/v1/pairing/approve",
			json!({ "client_id": "a", "request": "b", "pin": "1234" }),
		),
		("/api/v1/diagnostics/bundle", json!({})),
		("/api/v1/true-hdr/download", json!({ "accept_terms": true })),
		("/api/v1/true-hdr/cancel", json!({})),
		("/api/v1/true-hdr/remove", json!({})),
	] {
		let reply = browser.post(path, body).await;
		assert_eq!(reply.status, 401, "{path}");
	}
	// A cookie that is not a live session is cleared and refused.
	browser.cookie = Some(format!("pyroshine_session={}", "ab".repeat(32)));
	let reply = browser.get("/api/v1/auth").await;
	assert_eq!(reply.json()["authenticated"], false);
	assert!(reply.header("set-cookie").unwrap().contains("Max-Age=0"));
}

#[tokio::test]
async fn first_run_setup_signs_in_with_a_hardened_cookie() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	let state = browser.get("/api/v1/auth").await.json();
	assert_eq!(
		(state["configured"].clone(), state["authenticated"].clone()),
		(json!(false), json!(false))
	);
	assert!(state["csrf_token"].is_null());

	let reply = browser
		.post(
			"/api/v1/auth/setup",
			json!({ "code": "0000-0000-0000-0000", "password": "correct horse battery" }),
		)
		.await;
	assert_eq!((reply.status, reply.kind().as_str()), (401, "invalid_credentials"));
	assert!(browser.cookie.is_none());

	let code = server.management.op_create_setup_code(false).unwrap();
	let reply = browser
		.post("/api/v1/auth/setup", json!({ "code": code, "password": "short" }))
		.await;
	assert_eq!(reply.status, 422);
	let reply = browser
		.post(
			"/api/v1/auth/setup",
			json!({ "code": code, "password": "correct horse battery" }),
		)
		.await;
	assert_eq!(reply.status, 200, "{}", reply.body);
	let cookie = reply.header("set-cookie").unwrap();
	for attribute in ["HttpOnly", "SameSite=Strict", "Path=/"] {
		assert!(cookie.contains(attribute), "{cookie}");
	}
	assert_eq!(reply.json()["authenticated"], true);
	assert!(browser.csrf.is_some());
	// The setup code is single use and the password cannot be replaced
	// without an explicit reset.
	assert!(server.management.op_create_setup_code(false).is_err());

	let overview = browser.get("/api/v1/overview").await;
	assert_eq!(overview.status, 200);
	let overview = overview.json();
	assert_eq!(overview["connected"], true);
	assert_eq!(overview["server"]["name"], "Pyroshine");
	assert_eq!(overview["session"]["phase"], "idle");
	assert_eq!(overview["web"]["assets_version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn changes_need_this_origin_and_the_session_csrf_token() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let rename = json!({ "fingerprint": "00".repeat(32), "label": "Laptop" }).to_string();

	// No token, a wrong token, or another site's origin.
	let host = browser.host();
	let attempts: Vec<Vec<(&str, String)>> = vec![
		vec![("Origin", format!("http://{host}"))],
		vec![("Origin", format!("http://{host}")), ("X-CSRF-Token", "0".repeat(64))],
		vec![
			("Origin", "http://attacker.example".into()),
			("X-CSRF-Token", browser.csrf.clone().unwrap()),
		],
		vec![
			("Sec-Fetch-Site", "cross-site".into()),
			("X-CSRF-Token", browser.csrf.clone().unwrap()),
		],
	];
	for headers in attempts {
		let reply = browser
			.send("POST", "/api/v1/clients/rename", &headers, Some(&rename))
			.await;
		assert_eq!(reply.status, 403, "{headers:?}: {}", reply.body);
	}
	// A form post cannot carry JSON.
	let mut headers = browser.same_origin();
	headers.push(("Content-Type", "application/x-www-form-urlencoded".into()));
	let form = format!(
		"POST /api/v1/auth/login HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Type: \
		 application/x-www-form-urlencoded\r\nContent-Length: 10\r\nConnection: close\r\n\r\npassword=x"
	);
	assert_eq!(raw(server.address, &form).await.status, 415);
	// The real page's request reaches the operation (no such client).
	let reply = browser
		.post(
			"/api/v1/clients/rename",
			json!({ "fingerprint": "00".repeat(32), "label": "Laptop" }),
		)
		.await;
	assert_eq!((reply.status, reply.kind().as_str()), (404, "not_found"));

	// Permissions follow the same rules, and a request must name each one.
	let mut permissions = json!({
		"launch": true, "other_sessions": false, "keyboard": true,
		"pointer": true, "controllers": true, "microphone": true, "power": true, "approve_devices": false, "commands": false, "clipboard": false,
	});
	let change =
		|permissions: &serde_json::Value| json!({ "fingerprint": "00".repeat(32), "permissions": permissions });
	let path = "/api/v1/clients/permissions";
	assert_eq!(
		browser
			.send("POST", path, &[], Some(&change(&permissions).to_string()))
			.await
			.status,
		403
	);
	let reply = browser.post(path, change(&permissions)).await;
	assert_eq!((reply.status, reply.kind().as_str()), (404, "not_found"));
	permissions.as_object_mut().unwrap().remove("launch");
	assert_eq!(browser.post(path, change(&permissions)).await.status, 400);

	// And so do its stream settings.
	let path = "/api/v1/clients/settings";
	let change = |limit| json!({ "fingerprint": "00".repeat(32), "settings": { "max_bitrate_kbps": limit } });
	let body = change(20_000).to_string();
	assert_eq!(browser.send("POST", path, &[], Some(&body)).await.status, 403);
	assert_eq!(browser.post(path, change(20_000)).await.status, 404);
	assert_eq!(browser.post(path, change(1)).await.status, 422);
	let outside = json!({ "fingerprint": "00".repeat(32), "settings": { "profile": "../alice" } });
	assert_eq!(browser.post(path, outside).await.status, 422);
}

#[tokio::test]
async fn client_profile_api_requires_admin_and_validates_each_field() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	let path = "/api/v1/clients/settings";
	let fingerprint = "ab".repeat(32);
	let request = json!({ "fingerprint": fingerprint, "settings": { "max_bitrate_kbps": 35_000, "stream_profile": { "family": "mac_enhanced", "compatibility": "foundation", "device": "smartphone" } } });
	assert_eq!(
		browser.send("POST", path, &[], Some(&request.to_string())).await.status,
		401
	);
	browser.sign_in(&server).await;
	assert_eq!(
		browser.send("POST", path, &[], Some(&request.to_string())).await.status,
		403
	);
	assert_eq!(browser.post(path, request.clone()).await.status, 404);

	server
		.clients
		.persistent_state()
		.pair("client".into(), fingerprint)
		.unwrap();
	for (field, invalid) in [
		("family", json!("unexpected")),
		("device", json!("unexpected")),
		("compatibility", json!(17)),
		("auto_hdr_veto", json!("yes")),
	] {
		let mut bad = request.clone();
		bad["settings"]["stream_profile"][field] = invalid;
		let reply = browser.post(path, bad).await;
		assert_eq!((reply.status, reply.kind().as_str()), (400, "invalid"));
	}
	let reply = browser.get("/api/v1/clients").await;
	assert_eq!(reply.json()["clients"][0]["settings"]["stream_profile"], Value::Null);
	assert_eq!(browser.post(path, request).await.status, 204);
	let reply = browser.get("/api/v1/clients").await;
	assert_eq!(
		reply.json()["clients"][0]["settings"]["stream_profile"],
		json!({ "family": "mac_enhanced", "compatibility": "foundation", "device": "smartphone" })
	);
	assert_eq!(reply.json()["clients"][0]["authorized_profile"], Value::Null);
	let request = json!({
		"fingerprint": "ab".repeat(32), "settings": { "max_bitrate_kbps": 35_000, "stream_profile": {
			"family": "mac_enhanced", "compatibility": "foundation", "device": "smartphone", "auto_hdr_veto": true,
			"luminance": { "min_nits": 0.001234, "max_nits": 650.25, "max_average_nits": 350 }
		}}
	});
	assert_eq!(browser.post(path, request.clone()).await.status, 204);
	let mut invalid = request.clone();
	invalid["settings"]["stream_profile"]["luminance"]["max_average_nits"] = json!(1000);
	let reply = browser.post(path, invalid).await;
	assert_eq!((reply.status, reply.kind().as_str()), (400, "invalid"));
	assert!(
		reply.json()["error"]["message"]
			.as_str()
			.unwrap()
			.contains("max_average_nits")
	);
	let reply = browser.get("/api/v1/clients").await;
	assert_eq!(
		reply.json()["clients"][0]["settings"]["stream_profile"]["luminance"]["max_nits"],
		json!(650.25)
	);
	let mut clear = request;
	clear["settings"]["stream_profile"]["luminance"] = Value::Null;

	assert_eq!(browser.post(path, clear).await.status, 204);
	let reply = browser.get("/api/v1/clients").await;
	assert!(
		reply.json()["clients"][0]["settings"]["stream_profile"]
			.get("luminance")
			.is_none()
	);
	assert_eq!(
		reply.json()["clients"][0]["settings"]["stream_profile"]["auto_hdr_veto"],
		true
	);
	assert_eq!(reply.json()["clients"][0]["settings"]["max_bitrate_kbps"], 35_000);
	assert_eq!(
		browser
			.post(
				path,
				json!({ "fingerprint": "ab".repeat(32), "settings": { "max_bitrate_kbps": 30_000 } })
			)
			.await
			.status,
		204
	);
	let reply = browser.get("/api/v1/clients").await;
	assert_eq!(
		reply.json()["clients"][0]["settings"]["stream_profile"]["auto_hdr_veto"],
		true
	);
	assert_eq!(
		reply.json()["clients"][0]["settings"]["stream_profile"]["device"],
		"smartphone"
	);
	assert_eq!(reply.json()["clients"][0]["settings"]["max_bitrate_kbps"], 30_000);
}

#[tokio::test]
async fn desktop_controls_require_authentication_and_csrf_before_any_host_action() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	assert_eq!(browser.send("GET", "/api/v1/desktop", &[], None).await.status, 401);
	for path in ["/api/v1/desktop/authorize", "/api/v1/desktop/restore"] {
		assert_eq!(browser.send("POST", path, &[], Some("{}")).await.status, 401);
	}
	browser.sign_in(&server).await;
	for path in ["/api/v1/desktop/authorize", "/api/v1/desktop/restore"] {
		assert_eq!(browser.send("POST", path, &[], Some("{}")).await.status, 403);
	}
}

#[tokio::test]
async fn a_backup_restores_the_settings_after_a_check() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	assert_eq!(browser.get("/api/v1/backup").await.status, 401);
	browser.sign_in(&server).await;
	let fingerprint = "ab".repeat(32);
	let state = server.clients.persistent_state();
	state
		.pair_with_label("tv".into(), fingerprint.clone(), Some("TV".into()))
		.unwrap();
	let settings = ClientSettings {
		night_mode: Some(true),
		profile: Some("alice".into()),
		profile_choices: vec!["alice".into()],
		stream_profile: Some(moonshine_management::dto::ClientProfile {
			auto_hdr_veto: true,
			..Default::default()
		}),
		..Default::default()
	};
	server.clients.set_settings(&fingerprint, &settings).unwrap();
	let backup = browser.get("/api/v1/backup").await.json();
	let text = backup.to_string();
	assert!(!text.contains("PRIVATE") && !text.contains("\"unique_id"), "{text}");

	// Another state, then back.
	let config = browser.get("/api/v1/config").await.json()["document"].clone();
	let mut values = config["values"].clone();
	values["name"] = json!("Renamed");
	let save = json!({ "values": values, "revision": config["revision"] });
	assert_eq!(browser.put("/api/v1/config", save).await.status, 200);
	server
		.clients
		.set_settings(
			&fingerprint,
			&moonshine_management::dto::ClientSettings {
				stream_profile: Some(Default::default()),
				..Default::default()
			},
		)
		.unwrap();
	server.clients.set_client_label(&fingerprint, None).unwrap();

	let plan = browser
		.post("/api/v1/backup/check", json!({ "backup": backup }))
		.await
		.json();
	assert_eq!(plan["changed_paths"], json!(["name"]));
	assert_eq!(plan["clients"], json!([fingerprint]));
	assert_eq!(
		(&plan["unknown_clients"], &plan["applications"]),
		(&json!(0), &json!(0))
	);

	let restore = |revision: &Value| json!({ "backup": backup, "revision": revision });
	let body = restore(&plan["revision"]).to_string();
	let forged = browser.send("POST", "/api/v1/backup/restore", &[], Some(&body)).await;
	assert_eq!(forged.status, 403);
	// The configuration changed after the check: nothing is restored.
	let stale = browser
		.post("/api/v1/backup/restore", restore(&config["revision"]))
		.await;
	assert_eq!(stale.status, 409);
	assert_eq!(state.client_settings(&fingerprint).unwrap(), Default::default());

	let restored = browser.post("/api/v1/backup/restore", restore(&plan["revision"])).await;
	assert_eq!(restored.status, 200, "{}", restored.body);
	let copy = std::fs::read_to_string(restored.json()["copy"].as_str().unwrap()).unwrap();
	assert!(copy.contains("Renamed"));
	assert_eq!(state.client_settings(&fingerprint).unwrap(), settings);
	assert_eq!(server.clients.label(&fingerprint).as_deref(), Some("TV"));
	let again = browser
		.post("/api/v1/backup/check", json!({ "backup": backup }))
		.await
		.json();
	assert_eq!((&again["changed_paths"], &again["clients"]), (&json!([]), &json!([])));

	// A backup that would not start the server is refused by the check.
	let mut broken = backup.clone();
	broken["config"]["address"] = json!("nowhere");
	for refused in [broken, json!({ "format": "other" })] {
		let reply = browser.post("/api/v1/backup/check", json!({ "backup": refused })).await;
		assert_eq!(reply.status, 422, "{}", reply.body);
	}
}

/// A session of `application`, without its processes.
fn session_of(application: crate::session::application::ApplicationConfig) -> crate::session::SessionContext {
	use crate::session::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
	crate::session::SessionContext {
		output_luminance: None,
		application,
		application_id: 42,
		launch_metadata: Default::default(),
		resolution: (1920, 1080),
		refresh_rate: 60,
		hdr: false,
		hdr_mode: None,
		audio_channels: crate::session::stream::audio::AudioChannels::Stereo,
		audio_channel_mask: 3,
		client_ip: "127.0.0.1".parse().unwrap(),
		client_identity: None,
		options: Default::default(),
		browser: None,
		keys: crate::session::SessionKeys::Keys(SessionKeyData::new(
			RemoteInputKey::from_bytes([7; 16]),
			RemoteInputKeyId::new(1),
		)),
	}
}

/// The reason that this PC cannot share its games goes away once the operator solved it.
#[tokio::test]
async fn sharing_games_is_tried_again_after_it_failed() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	// A file where the folder for changed games belongs.
	let blocked = server._directory.path().join("changed");
	std::fs::write(&blocked, "").unwrap();
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	let mut reason = Value::Null;
	for _ in 0..500 {
		reason = browser.get("/api/v1/profiles").await.json()["shared_games_unavailable"].clone();
		if !reason.is_null() {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	assert!(
		reason.as_str().unwrap().contains("the folder for changed games"),
		"{reason}"
	);

	std::fs::remove_file(&blocked).unwrap();
	assert_eq!(
		browser.get("/api/v1/profiles").await.json()["shared_games_unavailable"],
		reason
	);
	server.management.sharing_was_tried_long_ago();
	for _ in 0..500 {
		// Where the tests run, there may be another reason.
		if browser.get("/api/v1/profiles").await.json()["shared_games_unavailable"] != reason {
			assert!(blocked.is_dir());
			return;
		}
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	panic!("not tried again");
}

/// A sync that takes long keeps a reset waiting, but no client's request.
#[tokio::test]
async fn a_reset_does_not_wait_for_a_sync_with_the_authorization_gate() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	let turn = server.management.turn_of_profiles().await;
	let reset = tokio::spawn({
		let management = server.management.clone();
		async move { management.op_reset_profile("alex", false, "test").await }
	});
	for _ in 0..10 {
		tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		let gate = server.clients.authorization_gate.clone();
		let free = tokio::time::timeout(std::time::Duration::from_millis(500), gate.read_owned());
		assert!(free.await.is_ok(), "requests of clients wait for the sync");
	}
	assert!(!reset.is_finished());
	drop(turn);
	reset.await.unwrap().unwrap();

	// A launch has the gate, and may wait for the turn: neither waits for the other for long.
	let launch = server.clients.authorization_gate.clone().read_owned().await;
	let refused = server.management.op_reset_profile("alex", false, "test").await;
	assert!(matches!(
		refused,
		Err(moonshine_management::ManagementError::Conflict(_))
	));
	drop((server.management.turn_of_profiles().await, launch));
}

/// A launch holds the gate until its application has started. Saving a device's settings must
/// not wait for that, because the requests of every other client would queue behind it.
#[tokio::test]
async fn a_settings_save_does_not_queue_behind_a_launch_for_long() {
	let server = start().await;
	let fingerprint = "ab".repeat(32);
	let state = server.clients.persistent_state();
	state
		.pair_with_label("tv".into(), fingerprint.clone(), Some("TV".into()))
		.unwrap();
	let night = ClientSettings {
		night_mode: Some(true),
		..Default::default()
	};
	let launch = server.clients.authorization_gate.clone().read_owned().await;
	let refused = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		server
			.management
			.op_set_client_settings(&fingerprint, night.clone(), "test"),
	)
	.await
	.expect("the save waits for the launch");
	assert!(matches!(
		refused,
		Err(moonshine_management::ManagementError::Conflict(_))
	));
	assert_eq!(state.client_settings(&fingerprint).unwrap(), Default::default());
	// Nothing is left waiting at the gate, and the save goes through once the launch is over.
	let gate = server.clients.authorization_gate.clone();
	drop(
		tokio::time::timeout(std::time::Duration::from_millis(500), gate.read_owned())
			.await
			.unwrap(),
	);
	drop(launch);
	server
		.management
		.op_set_client_settings(&fingerprint, night.clone(), "test")
		.await
		.unwrap();
	assert_eq!(state.client_settings(&fingerprint).unwrap(), night);
}

#[tokio::test]
async fn profiles_are_made_changed_reset_and_deleted() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let none = json!({ "profiles": [], "shared_games_unavailable": null });
	assert_eq!(browser.get("/api/v1/profiles").await.json(), none);
	assert_eq!(browser.get("/api/v1/overview").await.json()["profiles"], none);
	let games = async |browser: &mut Browser| browser.get("/api/v1/profiles/games").await.json();
	assert_eq!(games(&mut browser).await, json!({ "games": [] }));
	let library = server._directory.path().join("library/steamapps");
	std::fs::create_dir_all(library.join("common")).unwrap();
	for (id, name, size) in [
		(20, "Star Kitchen", "\"SizeOnDisk\" \"7000\""),
		(10, "Meadow Racer", ""),
		(30, "Proton 1.0", ""),
	] {
		let manifest = format!(
			"\"AppState\" {{ \"appid\" \"{id}\" \"name\" \"{name}\" \"installdir\" \"{name}\" \"StateFlags\" \"4\" {size} }}"
		);
		std::fs::write(library.join(format!("appmanifest_{id}.acf")), manifest).unwrap();
	}
	assert_eq!(
		games(&mut browser).await,
		json!({ "games": [
			{ "app_id": 10, "title": "Meadow Racer", "size_bytes": null },
			{ "app_id": 20, "title": "Star Kitchen", "size_bytes": 7000 },
		] })
	);

	let body = json!({ "name": "Alex" }).to_string();
	let forged = browser.send("POST", "/api/v1/profiles", &[], Some(&body)).await;
	assert_eq!(forged.status, 403);
	let created = browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	assert_eq!(created.status, 200, "{}", created.body);
	let created = created.json();
	let expected = json!({
		"id": "alex", "name": "Alex", "color": null, "view": "short", "shared_games": "all",
		"created_at_ms": created["created_at_ms"], "home": created["home"], "sizes": null,
		"clients": [], "applications": [], "in_session": false,
	});
	assert_eq!(created, expected);
	let home = std::path::PathBuf::from(created["home"].as_str().unwrap());
	assert!(home.starts_with(server._directory.path()) && !home.exists());
	assert_eq!(
		browser.get("/api/v1/profiles").await.json()["profiles"],
		json!([expected])
	);

	let taken = browser.post("/api/v1/profiles", json!({ "name": "alex" })).await;
	assert_eq!((taken.status, taken.kind().as_str()), (409, "conflict"));
	assert_eq!(
		browser.post("/api/v1/profiles", json!({ "name": "" })).await.status,
		422
	);

	// A change names everything but the color.
	let change = |id: &str, settings: Value| json!({ "id": id, "settings": settings });
	let path = "/api/v1/profiles/change";
	let settings = json!({ "name": "Alex", "color": "#3F7FD0", "view": "whole", "shared_games": [20, 10] });
	let changed = browser.post(path, change("alex", settings.clone())).await.json();
	assert_eq!(
		(&changed["color"], &changed["view"], &changed["shared_games"]),
		(&json!("#3f7fd0"), &json!("whole"), &json!([10, 20]))
	);
	assert_eq!(browser.post(path, change("sam", settings)).await.status, 404);
	for refused in [
		json!({ "name": "Alex" }),
		json!({ "name": "Alex", "view": "wide", "shared_games": "all" }),
		json!({ "name": "Alex", "view": "short", "shared_games": "some" }),
	] {
		assert_eq!(browser.post(path, change("alex", refused)).await.status, 400);
	}

	// A client gets only a profile that exists.
	let fingerprint = "ab".repeat(32);
	let state = server.clients.persistent_state();
	state
		.pair_with_label("tv".into(), fingerprint.clone(), Some("TV".into()))
		.unwrap();
	let use_profile = |id: &str| json!({ "fingerprint": fingerprint, "settings": { "profile_choices": [id] } });
	let unknown = browser.post("/api/v1/clients/settings", use_profile("sam")).await;
	assert_eq!((unknown.status, unknown.kind().as_str()), (422, "invalid"));
	let used = browser.post("/api/v1/clients/settings", use_profile("alex")).await;
	assert_eq!(used.status, 204, "{}", used.body);
	let profile = browser.get("/api/v1/profiles").await.json()["profiles"][0].clone();
	assert_eq!(
		profile["clients"],
		json!([{ "fingerprint": fingerprint, "label": "TV", "current": true }])
	);

	std::fs::create_dir_all(&home).unwrap();
	std::fs::write(home.join("save"), "x").unwrap();
	let reset = browser.post("/api/v1/profiles/reset", json!({ "id": "alex" })).await;
	assert_eq!(reset.status, 204, "{}", reset.body);
	assert!(home.is_dir() && !home.join("save").exists());

	let delete = |clear: bool| json!({ "id": "alex", "clear_clients": clear });
	let in_use = browser.post("/api/v1/profiles/delete", delete(false)).await;
	assert_eq!((in_use.status, in_use.kind().as_str()), (409, "conflict"));
	assert!(in_use.body.contains("TV"), "{}", in_use.body);
	let deleted = browser.post("/api/v1/profiles/delete", delete(true)).await;
	assert_eq!(deleted.status, 204, "{}", deleted.body);
	assert!(!home.exists());
	assert_eq!(browser.get("/api/v1/profiles").await.json(), none);
	assert_eq!(state.client_settings(&fingerprint).unwrap(), Default::default());
	assert_eq!(browser.post("/api/v1/profiles/delete", delete(true)).await.status, 404);
}

/// Each change of a profile, its sizes and its copy reach an open page.
#[tokio::test]
async fn changes_of_profiles_are_announced() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	read_until(&mut reader, &mut seen, "event: overview").await;
	// Until the profiles are so.
	let mut announced = async |is: &dyn Fn(&Value) -> bool| loop {
		let snapshot = next_event(&mut reader, &mut seen, "profiles").await;
		assert_eq!(snapshot["copy"]["error"], Value::Null, "the copy failed");
		if is(&snapshot) {
			return snapshot;
		}
	};

	let alex = browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await.json();
	assert_eq!(alex["id"], "alex");
	announced(&|now| now["profiles"] == json!([alex])).await;
	// Asking for the profiles measures them.
	assert_eq!(browser.get("/api/v1/profiles").await.json()["profiles"], json!([alex]));
	announced(&|now| now["profiles"][0]["sizes"]["home_bytes"] == json!(0)).await;

	let settings = json!({ "name": "Sam", "view": "whole", "shared_games": "none" });
	let change = json!({ "id": "alex", "settings": settings });
	let sam = browser.post("/api/v1/profiles/change", change).await.json();
	assert_eq!((&sam["id"], &sam["name"]), (&json!("alex"), &json!("Sam")));
	announced(&|now| now["profiles"] == json!([sam])).await;
	let taken = browser.post("/api/v1/profiles", json!({ "name": "sam" })).await;
	assert_eq!((taken.status, taken.kind().as_str()), (409, "conflict"));
	let reset = "/api/v1/profiles/reset";
	let unknown = browser.post(reset, json!({ "id": "nobody" })).await;
	assert_eq!((unknown.status, unknown.kind().as_str()), (404, "not_found"));

	let copy = json!({ "id": "alex", "name": "Alex", "reset": true });
	assert_eq!(browser.post("/api/v1/profiles/copy", copy).await.status, 204);
	let is_over = |copy: &Value| copy["state"] == "finished" || copy["state"] == "failed";
	let copied = copy_when(&mut browser, is_over).await;
	assert_eq!(
		(&copied["error"], &copied["id"]),
		(&Value::Null, &json!("alex-2")),
		"the first name of the other one is its id"
	);
	announced(&|now| now["profiles"].as_array().unwrap().len() == 2).await;
	let cancelled = browser.post("/api/v1/profiles/copy/cancel", json!({})).await;
	assert_eq!(cancelled.status, 204);

	let delete = "/api/v1/profiles/delete";
	assert_eq!(browser.post(delete, json!({ "id": "alex-2" })).await.status, 204);
	let games = json!({ "id": "alex", "remove_games": true });
	assert_eq!(browser.post(reset, games).await.status, 204);
	assert_eq!(browser.post(delete, json!({ "id": "alex" })).await.status, 204);
	announced(&|now| now["profiles"] == json!([])).await;
	let gone = browser.post(delete, json!({ "id": "alex" })).await;
	assert_eq!((gone.status, gone.kind().as_str()), (404, "not_found"));
}

/// The clients of each profile, the Main profile's and who may have Desktop Mode, by an administrator.
#[tokio::test]
async fn profiles_are_assigned_to_clients() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let (tv, tablet) = ("ab".repeat(32), "cd".repeat(32));
	let state = server.clients.persistent_state();
	for (client, name) in [(&tv, "TV"), (&tablet, "Tablet")] {
		state
			.pair_with_label("client".into(), client.clone(), Some(name.into()))
			.unwrap();
	}
	assert!(
		browser
			.get("/api/v1/profiles")
			.await
			.json()
			.get("main_profile")
			.is_none()
	);
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	let one = |fingerprint: &str, label: &str, current: bool| json!({ "fingerprint": fingerprint, "label": label, "current": current });
	let by_default = |fingerprint: &str, label: &str| json!({ "fingerprint": fingerprint, "label": label, "current": true, "by_default": true });
	let snapshot = browser.get("/api/v1/profiles").await.json();
	assert_eq!(
		snapshot["main_profile"],
		json!({ "clients": [by_default(&tv, "TV"), by_default(&tablet, "Tablet")], "in_session": false })
	);

	let path = "/api/v1/profiles/clients";
	let assign = |id: &str, clients: &[&str]| json!({ "id": id, "clients": clients });
	let forged = browser
		.send("POST", path, &[], Some(&assign("alex", &[&tablet]).to_string()))
		.await;
	assert_eq!(forged.status, 403);
	let assigned = browser.post(path, assign("alex", &[&tablet])).await;
	assert_eq!(assigned.status, 204, "{}", assigned.body);
	let snapshot = browser.get("/api/v1/profiles").await.json();
	assert_eq!(
		snapshot["profiles"][0]["clients"],
		json!([one(&tablet, "Tablet", true)])
	);
	assert_eq!(snapshot["main_profile"]["clients"], json!([by_default(&tv, "TV")]));
	let assigned = browser.post(path, assign("@host", &[&tablet.to_uppercase()])).await;
	assert_eq!(assigned.status, 204, "{}", assigned.body);
	let snapshot = browser.get("/api/v1/profiles").await.json();
	assert_eq!(
		snapshot["main_profile"]["clients"],
		json!([by_default(&tv, "TV"), one(&tablet, "Tablet", false)])
	);
	let settings = state.client_settings(&tablet).unwrap();
	assert_eq!(settings.profile_choices, ["alex", "@host"]);

	let stranger = "ef".repeat(32);
	for (refused, status) in [
		(assign("nobody", &[&tv]), 404),
		(assign("alex", &[&stranger]), 404),
		(assign("alex", &["TV"]), 422),
	] {
		assert_eq!(browser.post(path, refused.clone()).await.status, status, "{refused}");
	}
	assert_eq!(state.client_settings(&tablet).unwrap(), settings);

	let path = "/api/v1/clients/desktop-mode";
	let allow = |client: &str, allowed: bool| json!({ "fingerprint": client, "allowed": allowed });
	let forged = browser
		.send("POST", path, &[], Some(&allow(&tablet, false).to_string()))
		.await;
	assert_eq!(forged.status, 403);
	assert_eq!(browser.post(path, allow(&tablet, false)).await.status, 204);
	assert_eq!(browser.post(path, allow(&stranger, false)).await.status, 404);
	let changed = state.client_settings(&tablet).unwrap();
	assert!(!changed.desktop_mode && changed.profile_choices == settings.profile_choices);
	let clients = browser.get("/api/v1/clients").await.json();
	assert_eq!(clients["clients"][1]["settings"]["desktop_mode"], json!(false));

	// Deleting its last profile gives a client the Main profile again.
	browser.post("/api/v1/profiles/clients", assign("@host", &[])).await;
	let delete = json!({ "id": "alex", "clear_clients": true });
	assert_eq!(browser.post("/api/v1/profiles/delete", delete).await.status, 204);
	assert!(state.client_settings(&tablet).unwrap().has_main_profile());
}

/// Send `file` as the page does, with other or more headers.
async fn upload(browser: &Browser, file: &[u8], kind: &str, headers: &[(&str, String)]) -> Reply {
	let mut head = format!(
		"POST /api/v1/profiles/icons HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nCookie: {}\r\nContent-Type: {kind}\r\n\
		 Content-Length: {}\r\n",
		browser.host(),
		browser.cookie.as_deref().unwrap_or("none=0"),
		file.len()
	);
	for (name, value) in headers {
		head.push_str(&format!("{name}: {value}\r\n"));
	}
	reply(&exchange(browser.address, &[head.as_bytes(), b"\r\n", file].concat()).await)
}

/// The operator sets, changes and removes the PIN of a profile. It is stored so that nobody reads
/// it, and no answer, event or backup has it.
#[tokio::test]
async fn a_profile_gets_a_pin_that_nothing_gives_away() {
	use crate::profiles::pin::{Pin, Tried};

	let server = start().await;
	let mut browser = Browser::new(&server);
	let path = "/api/v1/profiles/pin";
	let pin = |id: &str, pin: Option<&str>| json!({ "id": id, "pin": pin });
	assert_eq!(browser.post(path, pin("alex", Some("1904"))).await.status, 401);
	browser.sign_in(&server).await;
	let forged = browser
		.send("POST", path, &[], Some("{\"id\":\"alex\",\"pin\":\"1904\"}"))
		.await;
	assert_eq!(forged.status, 403);

	// The Main profile's would lock nothing while there is no other profile.
	let alone = browser.post(path, pin("@host", Some("1904"))).await;
	assert_eq!((alone.status, alone.kind().as_str()), (422, "invalid"));
	assert_eq!(browser.post(path, pin("alex", Some("1904"))).await.status, 404);
	let created = browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	assert_eq!(created.status, 200, "{}", created.body);
	assert!(created.json().get("has_pin").is_none());
	for wrong in ["", "123", "12345", "12a4", " 1234"] {
		let refused = browser.post(path, pin("alex", Some(wrong))).await;
		assert_eq!((refused.status, refused.kind().as_str()), (422, "invalid"), "{wrong:?}");
		assert!(refused.body.contains("four digits"), "{}", refused.body);
	}

	let has = async |browser: &mut Browser| {
		let profiles = browser.get("/api/v1/profiles").await;
		assert!(
			!profiles.body.contains("\"1904\"") && !profiles.body.contains("pbkdf2"),
			"{}",
			profiles.body
		);
		let profiles = profiles.json();
		let has = |profile: &Value| profile.get("has_pin").is_some_and(|has| has == true);
		(has(&profiles["profiles"][0]), has(&profiles["main_profile"]))
	};
	assert_eq!(has(&mut browser).await, (false, false));
	assert_eq!(browser.post(path, pin("alex", Some("1904"))).await.status, 204);
	assert_eq!(browser.post(path, pin("@host", Some("0042"))).await.status, 204);
	assert_eq!(has(&mut browser).await, (true, true));
	// A request that forgot the PIN, or misspelled it, opens nothing.
	for forgot in [json!({ "id": "alex" }), json!({ "id": "alex", "PIN": null })] {
		let refused = browser.post(path, forgot).await;
		assert!(
			(400..500).contains(&refused.status),
			"{} {}",
			refused.status,
			refused.body
		);
	}
	assert_eq!(has(&mut browser).await, (true, true));

	let state = server.clients.persistent_state();
	let text = std::fs::read_to_string(state.path()).unwrap();
	// No value of the file is a PIN. Its digits in a row may be part of an ID, a salt or a hash.
	let holds = |pin: &str| {
		text.split(|c: char| !c.is_ascii_alphanumeric())
			.any(|value| value == pin)
	};
	assert!(!holds("1904") && !holds("0042"), "{text}");
	assert_eq!(text.matches("pbkdf2-sha256$").count(), 2, "{text}");
	let profiles = crate::profiles::Profiles::open(state, &Default::default());
	let tried = |profile, digits: &str| profiles.try_pin(profile, Pin::parse(digits)).unwrap();
	assert_eq!(tried(Some("alex"), "1904"), Tried::Right);
	assert_eq!(tried(Some("alex"), "0042"), Tried::Wrong(None));
	assert_eq!(tried(None, "0042"), Tried::Right);

	// A change of the profile keeps it, and a backup does not have it.
	let settings = json!({ "name": "Alexandra", "color": null, "view": "short", "shared_games": "all" });
	let changed = browser
		.post("/api/v1/profiles/change", json!({ "id": "alex", "settings": settings }))
		.await;
	assert_eq!(changed.status, 200, "{}", changed.body);
	assert_eq!(has(&mut browser).await, (true, true));
	let backup = browser.get("/api/v1/backup").await.body;
	assert!(!backup.contains("pbkdf2") && !backup.contains("pin"), "{backup}");

	// Another PIN, and none.
	assert_eq!(browser.post(path, pin("alex", Some("2222"))).await.status, 204);
	assert_eq!(tried(Some("alex"), "1904"), Tried::Wrong(None));
	assert_eq!(tried(Some("alex"), "2222"), Tried::Right);
	for id in ["alex", "@host", "alex"] {
		assert_eq!(browser.post(path, pin(id, None)).await.status, 204, "{id}");
	}
	assert_eq!(has(&mut browser).await, (false, false));
	assert_eq!(tried(Some("alex"), "2222"), Tried::Open);
	assert!(!std::fs::read_to_string(state.path()).unwrap().contains("pbkdf2"));
}

#[tokio::test]
async fn a_profile_gets_a_built_in_or_an_uploaded_icon() {
	const FILE: &str = "application/octet-stream";
	let server = start().await;
	let mut browser = Browser::new(&server);
	let picture = {
		let mut png = std::io::Cursor::new(Vec::new());
		let red = image::RgbImage::from_pixel(30, 20, image::Rgb([200, 10, 10]));
		red.write_to(&mut png, image::ImageFormat::Png).unwrap();
		png.into_inner()
	};
	assert_eq!(upload(&browser, &picture, FILE, &[]).await.status, 401);
	browser.sign_in(&server).await;

	// Only the page itself may upload, and only a picture that is not too large.
	let own = browser.same_origin();
	assert_eq!(upload(&browser, &picture, FILE, &[]).await.status, 403);
	for form in ["multipart/form-data; boundary=x", "text/plain", "image/png"] {
		assert_eq!(upload(&browser, &picture, form, &own).await.status, 415, "{form}");
	}
	let refused = upload(&browser, b"<svg/>", FILE, &own).await;
	assert_eq!((refused.status, refused.kind().as_str()), (422, "invalid"));
	assert!(refused.body.contains("PNG, JPEG or WebP"), "{}", refused.body);
	let long = vec![0; crate::profiles::MAX_UPLOAD + 1];
	let refused = upload(&browser, &long, FILE, &own).await;
	assert_eq!(refused.status, 413);
	assert!(refused.body.contains("8 MB"), "{}", refused.body);

	let uploaded = upload(&browser, &picture, FILE, &own).await;
	assert_eq!(uploaded.status, 200, "{}", uploaded.body);
	let uploaded = uploaded.json()["icon"].as_str().unwrap().to_string();
	let icons = browser.get("/api/v1/profiles/icons").await.json();
	assert!(
		icons["icons"]
			.as_array()
			.unwrap()
			.contains(&json!({ "name": "star", "label": "Star" }))
	);

	let body = json!({ "name": "Alex", "color": "#3f7fd0", "icon": uploaded });
	let created = browser.post("/api/v1/profiles", body).await;
	assert_eq!(
		(created.status, &created.json()["icon"]),
		(200, &json!(uploaded)),
		"{}",
		created.body
	);
	let settings = |icon: Option<&str>| {
		let settings =
			json!({ "name": "Alex", "color": "#3f7fd0", "view": "short", "shared_games": "all", "icon": icon });
		json!({ "id": "alex", "settings": settings })
	};
	let profiles = crate::profiles::Profiles::open(server.clients.persistent_state(), &Default::default());
	for icon in [uploaded.as_str(), "rocket"] {
		let changed = browser.post("/api/v1/profiles/change", settings(Some(icon))).await;
		assert_eq!(changed.status, 200, "{}", changed.body);
		assert_eq!(
			browser.get("/api/v1/profiles").await.json()["profiles"][0]["icon"],
			json!(icon)
		);
		// The page and the stream show the same.
		let request = format!(
			"GET /api/v1/profiles/icon?icon={icon}&color=%233f7fd0 HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nCookie: {}\r\n\r\n",
			browser.host(),
			browser.cookie.as_deref().unwrap()
		);
		let answer = exchange(browser.address, request.as_bytes()).await;
		let png = profiles.icon("alex").unwrap();
		assert!(answer.ends_with(&png) && answer.len() < png.len() + 2000, "{icon}");
		let answer = reply(&answer);
		assert_eq!(answer.header("content-type"), Some("image/png"));
		assert_eq!(answer.header("cache-control"), Some("private, max-age=86400"));
		assert_eq!(answer.header("x-content-type-options"), Some("nosniff"));
	}
	// Nobody has the uploaded one any more.
	let gone = format!("/api/v1/profiles/icon?icon={uploaded}");
	assert_eq!(browser.get(&gone).await.status, 404);
	assert_eq!(browser.get("/api/v1/profiles/icon?icon=../state").await.status, 404);
	assert_eq!(
		browser
			.post("/api/v1/profiles/change", settings(Some(&uploaded)))
			.await
			.status,
		422
	);
	let letter = browser.post("/api/v1/profiles/change", settings(None)).await.json();
	assert!(letter.get("icon").is_none(), "{letter}");

	let path = "/api/v1/profiles/main-icon";
	let forged = browser.send("POST", path, &[], Some("{\"icon\":\"tv\"}")).await;
	assert_eq!(forged.status, 403);
	assert_eq!(browser.post(path, json!({ "icon": "tv" })).await.status, 204);
	assert_eq!(browser.post(path, json!({ "icon": "../tv" })).await.status, 422);
	assert_eq!(
		browser.get("/api/v1/profiles").await.json()["main_profile"]["icon"],
		json!("tv")
	);
	let backup = browser.get("/api/v1/backup").await.json();
	assert_eq!(backup["main_profile_icon"], json!("tv"));
	assert_eq!(browser.post(path, json!({ "icon": null })).await.status, 204);

	// A restore brings it back, and says so before.
	let plan = browser
		.post("/api/v1/backup/check", json!({ "backup": backup }))
		.await
		.json();
	assert_eq!(plan["profiles"], json!(["Main profile"]));
	let restore = |backup: &Value| json!({ "backup": backup, "revision": plan["revision"] });
	assert_eq!(
		browser.post("/api/v1/backup/restore", restore(&backup)).await.status,
		200
	);
	assert_eq!(
		server
			.clients
			.persistent_state()
			.main_profile_icon()
			.unwrap()
			.as_deref(),
		Some("tv")
	);
	let mut wrong = backup.clone();
	wrong["main_profile_icon"] = json!("../tv");
	assert_eq!(
		browser
			.post("/api/v1/backup/check", json!({ "backup": wrong }))
			.await
			.status,
		422
	);
}

/// The setting comes and goes with a change, and whoever follows the profiles hears of an emptied one.
#[tokio::test]
async fn a_profile_that_empties_itself_is_set_shown_and_told() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let body = json!({ "name": "Visitors", "shared_games": "none", "empties_itself": true });
	let created = browser.post("/api/v1/profiles", body).await.json();
	assert_eq!(created["empties_itself"], json!(true));
	let settings = json!({ "name": "Visitors", "view": "short", "shared_games": "none" });
	let change = |settings: &Value| json!({ "id": "visitors", "settings": settings });
	let path = "/api/v1/profiles/change";
	let changed = browser.post(path, change(&settings)).await.json();
	assert!(changed.get("empties_itself").is_none(), "{changed}");
	let mut on = settings.clone();
	on["empties_itself"] = json!("yes");
	assert_eq!(browser.post(path, change(&on)).await.status, 400);
	on["empties_itself"] = json!(true);
	on["view"] = json!("whole");
	let refused = browser.post(path, change(&on)).await;
	assert_eq!((refused.status, refused.kind().as_str()), (422, "invalid"));
	on["view"] = json!("short");
	assert_eq!(browser.post(path, change(&on)).await.status, 200);

	let profiles = server.management.sessions.profiles().unwrap();
	profiles.prepare("visitors").await.unwrap();
	let save = std::path::PathBuf::from(created["home"].as_str().unwrap()).join("save");
	std::fs::create_dir_all(save.parent().unwrap()).unwrap();
	std::fs::write(&save, "x").unwrap();
	profiles.prepare("visitors").await.unwrap();
	assert!(!save.exists());
	let events = tokio::time::timeout(Duration::from_secs(5), async {
		loop {
			let events = browser.get("/api/v1/events/recent").await.json();
			if events.as_array().is_some_and(|events| !events.is_empty()) {
				break events;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	});
	let events = events.await.unwrap();
	assert_eq!(
		(&events[0]["level"], &events[0]["code"]),
		(&json!("info"), &json!("profile_emptied"))
	);
	assert!(events[0]["message"].as_str().unwrap().contains("\"Visitors\""));
}

/// What an interrupted reset left is looked at in the background, when nobody else changes files of
/// profiles, and whoever resets the profile again hears of it.
#[tokio::test]
async fn files_that_a_reset_left_are_told() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	let homes = server._directory.path().join("profiles");
	let id = "0123456789abcdef0123456789abcdef";
	let (emptied, gone) = (
		homes.join(format!(".pyroshine-emptied-alex-{id}")),
		homes.join(format!(".pyroshine-removed-sam-{id}")),
	);
	std::fs::create_dir_all(emptied.join(".local/share/Steam/steamapps/common/Own")).unwrap();
	std::fs::create_dir_all(&gone).unwrap();

	let turn = server.management.turn_of_profiles().await;
	let look = tokio::spawn({
		let management = server.management.clone();
		async move { crate::management::profiles::delete_leftovers(&management).await }
	});
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(!look.is_finished() && gone.exists(), "it waits for its turn");
	drop(turn);
	look.await.unwrap();
	let told = async |browser: &mut Browser| {
		let events = browser.get("/api/v1/events/recent").await.json();
		let events = events.as_array().unwrap().iter();
		let path = emptied.to_str().unwrap();
		events
			.filter(|event| event["code"] == "profile_files_left" && event["level"] == "warning")
			.filter(|event| event["message"].as_str().unwrap().contains(path))
			.count()
	};
	assert_eq!(told(&mut browser).await, 1);

	let reset = json!({ "id": "alex" });
	let answer = browser.post("/api/v1/profiles/reset", reset).await;
	assert_eq!(answer.status, 500, "{}", answer.body);
	assert!(answer.body.contains("This is done, but") && answer.body.contains("together with the games"));
	assert_eq!(told(&mut browser).await, 2);
	let with_games = json!({ "id": "alex", "remove_games": true });
	assert_eq!(browser.post("/api/v1/profiles/reset", with_games).await.status, 204);
	tokio::time::timeout(Duration::from_secs(5), async {
		while emptied.exists() || gone.exists() {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn a_running_sessions_profile_is_left_alone() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	for name in ["Alex", "Sam"] {
		assert_eq!(
			browser.post("/api/v1/profiles", json!({ "name": name })).await.status,
			200
		);
	}
	let sessions = server.management.sessions.clone();
	let _foreground = sessions
		.reporting_session_for_test(session_of(crate::session::application::ApplicationConfig {
			title: "Steam".into(),
			profile: Some("alex".into()),
			..Default::default()
		}))
		.await;
	// Wakes the observers, as a launch does.
	sessions.authorize_client_for_test("127.0.0.1".parse().unwrap()).await;
	let session = tokio::time::timeout(Duration::from_secs(5), async {
		loop {
			let session = browser.get("/api/v1/session").await.json();
			if !session["session"].is_null() {
				break session;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap();
	assert_eq!(session["session"]["profile"], json!({ "id": "alex", "name": "Alex" }));
	let profiles = browser.get("/api/v1/profiles").await.json();
	let in_session = |index: usize| profiles["profiles"][index]["in_session"].clone();
	assert_eq!((in_session(0), in_session(1)), (json!(true), json!(false)));

	for path in [
		"/api/v1/profiles/reset",
		"/api/v1/profiles/delete",
		"/api/v1/profiles/copy",
	] {
		let refused = browser.post(path, json!({ "id": "alex", "name": "Alex copy" })).await;
		assert_eq!((refused.status, refused.kind().as_str()), (409, "conflict"), "{path}");
	}

	// One that is copied stays as it is, too.
	let copy = json!({ "id": "sam", "name": "Sam copy" });
	let registry = &server.management.profiles.registry;
	let copying = registry
		.begin_copy("sam", serde_json::from_value(copy.clone()).unwrap())
		.unwrap();
	for path in [
		"/api/v1/profiles/reset",
		"/api/v1/profiles/delete",
		"/api/v1/profiles/copy",
	] {
		let refused = browser.post(path, copy.clone()).await;
		assert_eq!((refused.status, refused.kind().as_str()), (409, "conflict"), "{path}");
	}
	drop(copying);

	// Another profile is not in its way.
	let deleted = browser.post("/api/v1/profiles/delete", json!({ "id": "sam" })).await;
	assert_eq!(deleted.status, 204, "{}", deleted.body);
	sessions.stop_session().await.unwrap();
	let deleted = browser.post("/api/v1/profiles/delete", json!({ "id": "alex" })).await;
	assert_eq!(deleted.status, 204, "{}", deleted.body);
}

/// What the profiles say of a copy, as soon as it `is` so.
async fn copy_when(browser: &mut Browser, is: impl Fn(&Value) -> bool) -> Value {
	// Its files are synced, which takes as long as the disk is busy with other things.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
	loop {
		let copy = browser.get("/api/v1/profiles").await.json()["copy"].clone();
		if is(&copy) {
			return copy;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the copy does not get there: {copy}"
		);
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

#[tokio::test]
async fn a_profile_is_copied() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let new = json!({ "name": "Alex", "color": "#3f7fd0", "shared_games": [10] });
	let alex = browser.post("/api/v1/profiles", new).await.json();
	assert_eq!(browser.get("/api/v1/profiles").await.json().get("copy"), None);
	let home = std::path::PathBuf::from(alex["home"].as_str().unwrap());
	std::fs::create_dir_all(&home).unwrap();
	std::fs::write(home.join("save"), "x").unwrap();
	let _socket = std::os::unix::net::UnixListener::bind(home.join("socket")).unwrap();

	let copy = |id: &str, name: &str| json!({ "id": id, "name": name });
	let path = "/api/v1/profiles/copy";
	assert_eq!(browser.post(path, copy("sam", "Sam")).await.status, 404);
	assert_eq!(browser.post(path, copy("alex", "alex")).await.status, 409);
	assert_eq!(browser.post(path, copy("alex", "")).await.status, 422);
	assert_eq!(browser.post(path, json!({ "id": "alex" })).await.status, 400);
	let begun = browser.post(path, copy("alex", "Alex copy")).await;
	assert_eq!(begun.status, 204, "{}", begun.body);
	let finished = copy_when(&mut browser, |copy| copy["state"] == "finished").await;
	assert_eq!(
		(&finished["id"], &finished["left_out"], &finished["error"]),
		(&json!("alex-copy"), &json!(1), &Value::Null)
	);
	let copied = browser.get("/api/v1/profiles").await.json()["profiles"][1].clone();
	assert_eq!(
		(
			&copied["name"],
			&copied["color"],
			&copied["shared_games"],
			&copied["clients"]
		),
		(&json!("Alex copy"), &alex["color"], &alex["shared_games"], &json!([]))
	);
	let copied = std::path::PathBuf::from(copied["home"].as_str().unwrap());
	assert_eq!(std::fs::read(copied.join("save")).unwrap(), b"x");

	// Dismissed, it is as if nothing had been copied.
	assert_eq!(
		browser.post("/api/v1/profiles/copy/cancel", json!({})).await.status,
		204
	);
	assert_eq!(browser.get("/api/v1/profiles").await.json().get("copy"), None);
	// The size of a copy comes with the others.
	for _ in 0..500 {
		let sizes = browser.get("/api/v1/profiles").await.json()["profiles"][0]["sizes"].clone();
		if !sizes.is_null() {
			assert!(sizes["copy_bytes"].is_u64(), "{sizes}");
			return;
		}
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
	panic!("not measured");
}

#[tokio::test]
async fn play_times_are_those_of_the_profiles_that_exist() {
	use moonshine_management::dto::{SessionPhase, SessionProfile, SessionSnapshot, StreamStats};
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let history = &server.management.history;
	let played = async |browser: &mut Browser| browser.get("/api/v1/profiles/played").await.json();
	let none = json!({ "recent_days": 7, "days": 30, "profiles": [] });
	assert_eq!(played(&mut browser).await, none);
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	assert_eq!(played(&mut browser).await, none);

	let mut fixture: Value =
		serde_json::from_str(include_str!("../../../../web/src/api/session.fixture.json")).unwrap();
	let now = crate::management::telemetry::unix_millis(std::time::SystemTime::now());
	fixture["session"]["started_at_ms"] = json!(now + 1000);
	let mut snapshot: SessionSnapshot = serde_json::from_value(fixture).unwrap();
	snapshot.phase = SessionPhase::Streaming;
	let session = snapshot.session.as_mut().unwrap();
	session.profile = Some(SessionProfile {
		id: "alex".into(),
		name: "Alex".into(),
	});
	let epoch = session.epoch;
	// The history opens its database in the background.
	while browser.get("/api/v1/history").await.json()["available"] != true {
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
	history.observe(&snapshot, |_| None);
	let window: StreamStats = serde_json::from_value(json!({
		"epoch": epoch, "at_ms": now, "window_ms": 90_000, "frames": 0, "fps": 0.0, "key_frames": 0,
		"encoded_bitrate_bps": 0.0, "wire_bitrate_bps": 0.0, "transport_overhead_percent": null, "packets": 0,
		"failed_packets": 0, "discarded_packets": 0, "stale_frames_dropped": 0, "samples_dropped": 0,
		"stages": [], "findings": [], "gpu": null,
	}))
	.unwrap();
	history.observe_stats(&window, false);
	let alex = json!({ "id": "alex", "recent_ms": 90_000, "played_ms": 90_000, "games": [] });
	assert_eq!(played(&mut browser).await["profiles"], json!([alex]));

	// A new profile with the same id was not played.
	(snapshot.phase, snapshot.session) = (SessionPhase::Idle, None);
	history.observe(&snapshot, |_| None);
	assert_eq!(played(&mut browser).await["profiles"], json!([alex]));
	browser.post("/api/v1/profiles/delete", json!({ "id": "alex" })).await;
	browser.post("/api/v1/profiles", json!({ "name": "Alex" })).await;
	assert_eq!(played(&mut browser).await, none);
	assert_eq!(browser.get("/api/v1/history").await.json()["total"], 1);
}

/// A restore must not delete a person's files later, or open the PC to a device, without a word.
#[tokio::test]
async fn the_plan_of_a_restore_warns_of_lost_files_and_of_other_access() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let state = server.clients.persistent_state();
	let (tablet, tv) = ("ab".repeat(32), "cd".repeat(32));
	for (cert, fingerprint, name) in [("tablet", &tablet, "Tablet"), ("tv", &tv, "TV")] {
		state
			.pair_with_label(cert.into(), fingerprint.clone(), Some(name.into()))
			.unwrap();
	}
	for name in ["Guest", "Alex", "Sam"] {
		browser.post("/api/v1/profiles", json!({ "name": name })).await;
	}
	let mut backup = browser.get("/api/v1/backup").await.json();
	let plan = async |browser: &mut Browser, backup: &Value| {
		let checked = browser.post("/api/v1/backup/check", json!({ "backup": backup })).await;
		assert_eq!(checked.status, 200, "{}", checked.body);
		checked.json()
	};
	let same = plan(&mut browser, &backup).await;
	assert_eq!(
		(&same["emptied_profiles"], &same["reassigned_clients"]),
		(&json!([]), &json!([]))
	);

	for id in ["guest", "new"] {
		backup["profiles"][id] = json!({ "name": id, "view": "short", "shared_games": "all", "empties_itself": true });
	}
	backup["profiles"]["alex"]["color"] = json!("#3f7fd0");
	backup["clients"][&tv]["settings"]["max_bitrate_kbps"] = json!(20_000);
	let settings = |change: &dyn Fn(&mut ClientSettings)| {
		let mut settings = ClientSettings::default();
		change(&mut settings);
		settings
	};
	state
		.set_client_settings(&tablet, &settings(&|settings| settings.assign("alex", true)))
		.unwrap();
	let warned = plan(&mut browser, &backup).await;
	assert_eq!(
		warned["emptied_profiles"],
		json!(["Guest"]),
		"not a new one: it has no files"
	);
	assert_eq!(
		warned["reassigned_clients"],
		json!(["Tablet"]),
		"not one with another bitrate"
	);
	assert_eq!(warned["clients"].as_array().unwrap().len(), 2);

	// The last choice in the stream gives a device nothing.
	backup["clients"][&tablet]["settings"]["desktop_mode"] = json!(false);
	state.set_client_settings(&tablet, &ClientSettings::default()).unwrap();
	assert_eq!(
		plan(&mut browser, &backup).await["reassigned_clients"],
		json!(["Tablet"])
	);
}

#[tokio::test]
async fn a_backup_brings_profiles_back_and_an_old_one_still_works() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let fingerprint = "ab".repeat(32);
	let state = server.clients.persistent_state();
	state
		.pair_with_label("tv".into(), fingerprint.clone(), Some("TV".into()))
		.unwrap();
	browser
		.post("/api/v1/profiles", json!({ "name": "Alex", "color": "#3f7fd0" }))
		.await;
	let backup = browser.get("/api/v1/backup").await.json();
	assert_eq!(backup["profiles"]["alex"]["name"], "Alex");
	let record = state.profile("alex").unwrap().unwrap();
	browser.post("/api/v1/profiles/delete", json!({ "id": "alex" })).await;

	let plan = browser
		.post("/api/v1/backup/check", json!({ "backup": backup }))
		.await
		.json();
	assert_eq!(plan["profiles"], json!(["Alex"]));
	let restore = |backup: &Value| json!({ "backup": backup, "revision": plan["revision"] });
	let restored = browser.post("/api/v1/backup/restore", restore(&backup)).await;
	assert_eq!(restored.status, 200, "{}", restored.body);
	assert_eq!(state.profile("alex").unwrap(), Some(record.clone()));

	// From a prerelease of 0.27 whose backups had no profiles yet, with a profile that this PC
	// does not have.
	let mut old = backup.clone();
	old.as_object_mut().unwrap().remove("profiles");
	old["clients"][&fingerprint]["settings"] = json!({
		"max_bitrate_kbps": null, "adaptive_bitrate": null, "frame_limit": null, "night_mode": null,
		"headphone_surround": null, "profile": "sam",
	});
	old["config"].as_object_mut().unwrap().remove("profiles");
	old["config"]["application"][0]["profile"] = json!("family");
	// The restore before this one changed the configuration.
	let plan = browser
		.post("/api/v1/backup/check", json!({ "backup": old }))
		.await
		.json();
	let restore = |backup: &Value| json!({ "backup": backup, "revision": plan["revision"] });
	let restored = browser.post("/api/v1/backup/restore", restore(&old)).await;
	assert_eq!(restored.status, 200, "{}", restored.body);
	let settings = state.client_settings(&fingerprint).unwrap();
	assert_eq!(settings.profile.as_deref(), Some("sam"));
	let config = browser.get("/api/v1/config").await.json();
	assert_eq!(config["document"]["values"]["application"][0]["profile"], "family");
	assert!(state.profile("alex").unwrap().is_some(), "not in the backup, and stays");

	for (id, name) in [("../alex", "Alex"), ("alex", "")] {
		let mut broken = backup.clone();
		broken["profiles"] = json!({ id: { "name": name, "view": "short", "shared_games": "all" } });
		let refused = browser.post("/api/v1/backup/check", json!({ "backup": broken })).await;
		assert_eq!(refused.status, 422, "{}", refused.body);
	}
}

#[tokio::test]
async fn browser_stream_tokens_need_a_session_and_csrf_and_pin_the_certificate() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	assert_eq!(
		browser
			.send("POST", "/api/v1/stream/token", &[], Some("{}"))
			.await
			.status,
		401
	);
	browser.sign_in(&server).await;
	// Without this page's origin and CSRF token.
	assert_eq!(
		browser
			.send("POST", "/api/v1/stream/token", &[], Some("{}"))
			.await
			.status,
		403
	);
	let reply = browser.post("/api/v1/stream/token", serde_json::json!({})).await;
	assert_eq!(reply.status, 200);
	let token = reply.json();
	assert_eq!(token["port"], server.address.port());
	assert_eq!(token["token"].as_str().map(str::len), Some(48));
	// SHA-256 of the self-signed certificate, for `serverCertificateHashes`.
	assert_eq!(token["certificate_hash"].as_array().map(Vec::len), Some(32));
}

#[tokio::test]
async fn unknown_hosts_are_refused_to_defeat_dns_rebinding() {
	let server = start().await;
	let port = server.address.port();
	for host in [format!("attacker.example:{port}"), "127.0.0.1:1".into()] {
		let reply = raw(
			server.address,
			&format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
		)
		.await;
		assert_eq!(reply.status, 421, "{host}");
		let reply = raw(
			server.address,
			&format!("GET /api/v1/auth HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
		)
		.await;
		assert_eq!(reply.status, 421, "{host}");
	}
	let reply = raw(
		server.address,
		&format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"),
	)
	.await;
	assert_eq!(reply.status, 200);
	for header in [
		"content-security-policy",
		"x-content-type-options",
		"x-frame-options",
		"referrer-policy",
	] {
		assert!(reply.header(header).is_some(), "{header}");
	}
	assert!(
		reply
			.header("content-security-policy")
			.unwrap()
			.contains("frame-ancestors 'none'")
	);
	assert!(reply.header("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn bodies_are_bounded_and_routes_are_exact() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let huge = json!({ "password": "x".repeat(64 * 1024) });
	let reply = browser.post("/api/v1/auth/login", huge).await;
	assert_eq!(reply.status, 413);
	assert_eq!(browser.get("/api/v1/nothing").await.status, 404);
	assert_eq!(browser.get("/api/v2/overview").await.status, 404);
	assert_eq!(browser.get("/api/v1/session/end").await.status, 405);
	let reply = browser.get("/api/v1/overview").await;
	assert_eq!(reply.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn repeated_wrong_passwords_are_rate_limited() {
	let server = start().await;
	let mut owner = Browser::new(&server);
	owner.sign_in(&server).await;
	let mut guesser = Browser::new(&server);
	let mut statuses = Vec::new();
	for _ in 0..6 {
		let reply = guesser
			.post("/api/v1/auth/login", json!({ "password": "wrong password" }))
			.await;
		statuses.push(reply.status);
		if reply.status == 429 {
			assert!(reply.header("retry-after").is_some());
		}
	}
	assert_eq!(statuses, [401, 401, 401, 401, 401, 429]);
}

#[tokio::test]
async fn sign_out_and_password_changes_end_sessions() {
	let server = start().await;
	let mut first = Browser::new(&server);
	first.sign_in(&server).await;
	let mut second = Browser::new(&server);
	let reply = second
		.post("/api/v1/auth/login", json!({ "password": "correct horse battery" }))
		.await;
	assert_eq!(reply.status, 200);
	assert_ne!(first.cookie, second.cookie, "every sign-in gets a new session");
	let sessions = first.get("/api/v1/auth/sessions").await.json();
	assert_eq!(sessions.as_array().unwrap().len(), 2);
	assert!(
		!sessions
			.to_string()
			.contains(first.cookie.as_ref().unwrap().split('=').nth(1).unwrap())
	);

	let reply = first
		.post(
			"/api/v1/auth/password",
			json!({ "current": "correct horse battery", "new": "a new long password" }),
		)
		.await;
	assert_eq!(reply.status, 204, "{}", reply.body);
	assert_eq!(second.get("/api/v1/overview").await.status, 401, "other sessions end");
	assert_eq!(first.get("/api/v1/overview").await.status, 200);

	let reply = first.post("/api/v1/auth/logout", json!({})).await;
	assert_eq!(reply.status, 204);
	assert!(first.cookie.is_none(), "the cookie is cleared");
	first.cookie = second.cookie.clone();
	assert_eq!(first.get("/api/v1/overview").await.status, 401);
}

#[tokio::test]
async fn a_pairing_link_is_made_only_for_the_operator() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	let path = "/api/v1/pairing/link";
	assert_eq!(browser.send("POST", path, &[], Some("{}")).await.status, 401);
	browser.sign_in(&server).await;
	assert_eq!(browser.send("POST", path, &[], Some("{}")).await.status, 403);
	assert_eq!(browser.get(path).await.status, 405);
	let made = browser.post(path, json!({"device": "smartphone"})).await;
	assert_eq!(made.status, 200, "{}", made.body);
	let made = made.json();
	let link = made["link"].as_str().unwrap();
	assert!(
		link.starts_with("rubylight://pair?v=1&host=") && !link.contains('+'),
		"{link}"
	);
	for part in ["&port=", "&otp=", "&pass=", "&id=", "&fp=", "&name="] {
		assert!(link.contains(part), "{link}");
	}
	assert_eq!(made["expires_in_ms"], 180_000);
}

#[tokio::test]
async fn pairing_is_approved_for_exactly_the_shown_request() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let approval = new_approval_token().unwrap();
	server
		.clients
		.start_pairing(PendingClient {
			deadline: tokio::time::Instant::now() + Duration::from_secs(360),
			id: "0123456789ABCDEF".into(),
			pem: rcgen::generate_simple_self_signed(vec!["client".into()])
				.unwrap()
				.cert
				.pem(),
			salt: [3; 16],
			pin_notify: Arc::new(tokio::sync::Notify::new()),
			approval: approval.clone(),
			requester: "192.168.1.50".parse().unwrap(),
			received_at: SystemTime::now(),
			approval_deadline: tokio::time::Instant::now() + Duration::from_secs(300),
			name: None,
			label: None,
			profile: None,
			approver: None,
			key: None,
			server_secret: None,
			server_challenge: None,
			client_hash: None,
			pake: None,
		})
		.unwrap();
	let pairing = browser.get("/api/v1/pairing").await.json();
	assert_eq!(pairing["requests"][0]["request"], approval.as_str());
	assert_eq!(pairing["requests"][0]["requester"], "192.168.1.50");

	let stale = browser
		.post(
			"/api/v1/pairing/approve",
			json!({ "client_id": "0123456789ABCDEF", "request": "0".repeat(32), "pin": "1234" }),
		)
		.await;
	assert_eq!((stale.status, stale.kind().as_str()), (409, "conflict"));
	let invalid = browser
		.post(
			"/api/v1/pairing/approve",
			json!({ "client_id": "0123456789ABCDEF", "request": approval, "pin": "12ab" }),
		)
		.await;
	assert_eq!(invalid.status, 422);
	let approved = browser
		.post(
			"/api/v1/pairing/approve",
			json!({ "client_id": "0123456789ABCDEF", "request": approval, "pin": "1234", "label": "Laptop" }),
		)
		.await;
	assert_eq!(approved.status, 204, "{}", approved.body);
	assert!(server.clients.pending_approval("0123456789ABCDEF").unwrap().approved);
	let again = browser
		.post(
			"/api/v1/pairing/approve",
			json!({ "client_id": "0123456789ABCDEF", "request": approval, "pin": "1234" }),
		)
		.await;
	assert_eq!(again.status, 409);
	let gone = browser
		.post(
			"/api/v1/pairing/reject",
			json!({ "client_id": "unknown", "request": approval }),
		)
		.await;
	assert_eq!(gone.status, 404);
}

/// The name, permissions and stream settings of a client: stored, listed and announced to an open page.
#[tokio::test]
async fn clients_are_renamed_and_get_permissions_and_settings() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let fingerprint = "ab".repeat(32);
	let state = server.clients.persistent_state();
	state.pair("moonlight".into(), fingerprint.clone()).unwrap();
	state.pair("moonlight".into(), "cd".repeat(32)).unwrap();
	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	read_until(&mut reader, &mut seen, "event: overview").await;
	let mut announced = async || {
		let snapshot = next_event(&mut reader, &mut seen, "clients").await;
		let clients = snapshot["clients"].as_array().unwrap().clone();
		clients
			.into_iter()
			.find(|client| client["fingerprint"] == fingerprint.as_str())
			.unwrap()
	};

	let path = "/api/v1/clients/rename";
	let rename = |label: &str| json!({ "fingerprint": fingerprint, "label": label });
	assert_eq!(browser.post(path, rename("  Steam Deck ")).await.status, 204);
	let client = announced().await;
	assert_eq!(client["label"], "Steam Deck");
	let refused = browser.post(path, rename(&"x".repeat(65))).await;
	assert_eq!((refused.status, refused.kind().as_str()), (422, "invalid"));

	// A request that omits a permission is refused.
	assert_eq!(client["permissions"], json!(ClientPermissions::default()));
	let restricted = json!(ClientPermissions {
		launch: false,
		..ClientPermissions::ALL
	});
	let path = "/api/v1/clients/permissions";
	let permit = |permissions: &Value| json!({ "fingerprint": fingerprint, "permissions": permissions });
	assert_eq!(browser.post(path, permit(&restricted)).await.status, 204);
	let client = announced().await;
	assert_eq!(client["permissions"], restricted);
	let refused = browser.post(path, permit(&json!({ "launch": true }))).await;
	assert_eq!((refused.status, refused.kind().as_str()), (400, "invalid"));

	// Stream settings only name what differs.
	assert_eq!(client["settings"], json!(ClientSettings::default()));
	let limited = ClientSettings {
		max_bitrate_kbps: Some(20_000),
		frame_limit: Some(ClientFrameLimit::Fps(60)),
		..Default::default()
	};
	let path = "/api/v1/clients/settings";
	let set = |settings: Value| json!({ "fingerprint": fingerprint, "settings": settings });
	let changed = set(json!({ "max_bitrate_kbps": 20_000, "frame_limit": { "fps": 60 } }));
	assert_eq!(browser.post(path, changed).await.status, 204);
	assert_eq!(announced().await["settings"], json!(limited));
	for (refused, status) in [
		(json!({ "max_bitrate_kbps": 1 }), 422),
		(json!({ "frame_limit": "sometimes" }), 400),
		(json!({ "profile": "" }), 422),
		(json!({ "profile": "a\u{0}" }), 422),
		(json!({ "profile": "../../etc" }), 422),
		(json!({ "profile": "nobody" }), 422),
		(json!({ "profile_choices": ["nobody"] }), 422),
	] {
		let reply = browser.post(path, set(refused.clone())).await;
		assert_eq!((reply.status, reply.kind().as_str()), (status, "invalid"), "{refused}");
	}
	assert_eq!(state.client_settings(&fingerprint).unwrap(), limited);
}

#[tokio::test]
async fn configuration_saves_are_validated_and_announced() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let config_path = server.management.op_server().config_path;
	let loaded = browser.get("/api/v1/config").await.json();
	let document = &loaded["document"];
	assert_eq!(
		(&document["writable"], &document["restart_required"]),
		(&json!(true), &json!(false))
	);
	assert_eq!(document["values"]["name"], "Test host");
	let fields = loaded["schema"]["fields"].as_array().unwrap();
	assert!(fields.iter().any(|field| field["path"] == "stream.video.fec_mode"));

	let mut values = document["values"].clone();
	values["stream"]["video"]["fec_mode"] = json!("auto");
	let report = browser
		.post("/api/v1/config/validate", json!({ "values": values }))
		.await
		.json();
	assert_eq!(
		(&report["valid"], &report["restart_required"], &report["changed_paths"]),
		(&json!(true), &json!(true), &json!(["stream.video.fec_mode"]))
	);
	assert_eq!(
		std::fs::read_to_string(&config_path).unwrap(),
		CONFIG,
		"validation writes nothing"
	);

	let save = |values: &Value| json!({ "values": values, "revision": document["revision"] });
	let mut invalid = values.clone();
	invalid["stream"]["video"]["port"] = invalid["stream"]["audio"]["port"].clone();
	let refused = browser.put("/api/v1/config", save(&invalid)).await;
	assert_eq!((refused.status, refused.kind().as_str()), (422, "invalid"));

	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	read_until(&mut reader, &mut seen, "event: overview").await;
	let outcome = browser.put("/api/v1/config", save(&values)).await.json();
	assert_eq!(outcome["restart_required"], true, "{outcome}");
	let saved = next_event(&mut reader, &mut seen, "config-saved").await;
	assert_eq!(saved["revision"], outcome["revision"]);
	let text = std::fs::read_to_string(&config_path).unwrap();
	assert!(text.starts_with(CONFIG), "{text}");
	assert!(text.contains("fec_mode = \"auto\""));

	// The first revision is stale now.
	let stale = browser.put("/api/v1/config", save(&values)).await;
	assert_eq!((stale.status, stale.kind().as_str()), (409, "conflict"));
}

#[tokio::test]
async fn configuration_saves_check_the_revision() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let loaded = browser.get("/api/v1/config").await.json();
	assert!(loaded["schema"]["sections"].is_array());
	let revision = loaded["document"]["revision"].as_str().unwrap().to_string();
	let mut values = loaded["document"]["values"].clone();
	values["name"] = json!("Renamed host");
	let report = browser
		.post("/api/v1/config/validate", json!({ "values": values }))
		.await
		.json();
	assert_eq!(report["valid"], true, "{report}");
	let stale = browser
		.put("/api/v1/config", json!({ "values": values, "revision": "stale" }))
		.await;
	assert_eq!((stale.status, stale.kind().as_str()), (409, "conflict"));
	let saved = browser
		.put("/api/v1/config", json!({ "values": values, "revision": revision }))
		.await;
	assert_eq!(saved.status, 200, "{}", saved.body);
	assert_eq!(saved.json()["restart_required"], true);
	let text = std::fs::read_to_string(server.management.op_server().config_path).unwrap();
	assert!(text.contains("Renamed host") && text.contains("# kept"), "{text}");
}

async fn read_until(reader: &mut BufReader<TcpStream>, seen: &mut String, needle: &str) {
	tokio::time::timeout(Duration::from_secs(5), async {
		while !seen.contains(needle) {
			let mut line = String::new();
			if reader.read_line(&mut line).await.unwrap() == 0 {
				break;
			}
			seen.push_str(&line);
		}
	})
	.await
	.unwrap_or_else(|_| panic!("no {needle} in {seen}"));
	assert!(seen.contains(needle), "stream ended before {needle}: {seen}");
}

/// The event stream of a signed-in browser, and what was read of it.
async fn open_stream(server: &Server, browser: &Browser) -> (BufReader<TcpStream>, String) {
	let mut stream = TcpStream::connect(server.address).await.unwrap();
	let request = format!(
		"GET /api/v1/stream HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nAccept: text/event-stream\r\n\r\n",
		browser.host(),
		browser.cookie.as_ref().unwrap()
	);
	stream.write_all(request.as_bytes()).await.unwrap();
	(BufReader::new(stream), String::new())
}

/// The document of the next event with this name.
async fn next_event(reader: &mut BufReader<TcpStream>, seen: &mut String, name: &str) -> Value {
	seen.clear();
	read_until(reader, seen, &format!("event: {name}\n")).await;
	seen.clear();
	read_until(reader, seen, "data: ").await;
	serde_json::from_str(seen.trim_start_matches("data: ")).unwrap()
}

#[tokio::test]
async fn the_event_stream_starts_with_state_and_ends_with_the_session() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	read_until(&mut reader, &mut seen, "event: overview").await;
	assert!(seen.contains("text/event-stream"));
	assert!(
		server.management.hub.is_observed(),
		"an open page counts as an observer"
	);
	server
		.management
		.hub
		.publish(EventKind::Pairing, r#"{"enabled":true,"requests":[]}"#.into());
	read_until(&mut reader, &mut seen, "event: pairing").await;
	// Signing out elsewhere ends this stream.
	let mut other = Browser::new(&server);
	other.cookie = browser.cookie.clone();
	other.csrf = browser.csrf.clone();
	assert_eq!(other.post("/api/v1/auth/logout", json!({})).await.status, 204);
	read_until(&mut reader, &mut seen, "event: auth").await;
	let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
	while server.management.hub.is_observed() {
		assert!(
			tokio::time::Instant::now() < deadline,
			"the stream released its observer"
		);
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

#[tokio::test]
async fn the_support_bundle_downloads_as_an_attachment() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let headers = vec![("Origin", format!("http://{}", browser.host()))];
	let reply = browser
		.send("POST", "/api/v1/diagnostics/bundle", &headers, Some("{}"))
		.await;
	assert_eq!(reply.status, 403, "the bundle needs the CSRF token");
	let reply = browser.post("/api/v1/diagnostics/bundle", json!({})).await;
	assert_eq!(reply.status, 200);
	assert_eq!(reply.header("content-type"), Some("application/gzip"));
	let disposition = reply.header("content-disposition").unwrap();
	assert!(
		disposition.starts_with("attachment; filename=\"pyroshine-diag-"),
		"{disposition}"
	);
}

#[tokio::test]
async fn a_restart_is_a_protected_change_that_shuts_down_to_start_again() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let headers = vec![("Origin", format!("http://{}", browser.host()))];
	let reply = browser
		.send("POST", "/api/v1/server/restart", &headers, Some("{}"))
		.await;
	assert_eq!(reply.status, 403, "a restart needs the CSRF token");
	assert!(!server.shutdown.is_shutdown_triggered());
	let reply = browser.post("/api/v1/server/restart", json!({})).await;
	assert_eq!(reply.status, 204, "{}", reply.body);
	let reason = tokio::time::timeout(Duration::from_secs(2), server.shutdown.wait_shutdown_triggered())
		.await
		.expect("the restart begins after the answer");
	assert_eq!(reason, crate::ShutdownReason::Restart);
}

#[tokio::test]
async fn artwork_of_unknown_applications_is_not_found() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	for path in [
		"/api/v1/library/artwork?key=steam:404",
		"/api/v1/library/artwork?key=../../etc/passwd",
	] {
		assert_eq!(browser.get(path).await.status, 404, "{path}");
	}
	assert_eq!(browser.get("/api/v1/library/artwork").await.status, 422);
}

#[tokio::test]
async fn history_and_updates_are_served_to_the_signed_in_operator() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	assert_eq!(browser.get("/api/v1/history").await.status, 401);
	assert_eq!(browser.get("/api/v1/updates").await.status, 401);
	browser.sign_in(&server).await;

	let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
	let history = loop {
		let history = browser.get("/api/v1/history?limit=5").await.json();
		if history["available"] == true || tokio::time::Instant::now() > deadline {
			break history;
		}
		tokio::time::sleep(Duration::from_millis(20)).await;
	};
	assert_eq!(history["available"], true, "{history}");
	assert_eq!(history["total"], 0);
	assert_eq!(history["retention_days"], 90);
	assert_eq!(browser.get("/api/v1/history/12345").await.status, 404);
	assert_eq!(browser.get("/api/v1/history/not-a-number").await.status, 404);
	let cleared = browser
		.send("DELETE", "/api/v1/history", &browser.same_origin(), None)
		.await;
	assert_eq!(cleared.status, 204, "{}", cleared.body);

	let updates = browser.get("/api/v1/updates").await.json();
	assert_eq!(updates["automatic"], false, "checks are off until enabled");
	assert_eq!(updates["current_version"], env!("CARGO_PKG_VERSION"));
	let invalid = browser
		.put(
			"/api/v1/updates/settings",
			json!({ "automatic": true, "channel": "nightly" }),
		)
		.await;
	assert_eq!(invalid.status, 422);
	let set = browser
		.put(
			"/api/v1/updates/settings",
			json!({ "automatic": false, "channel": "prerelease" }),
		)
		.await;
	assert_eq!(set.json()["channel"], "prerelease");
	let dismiss = browser
		.post("/api/v1/updates/dismiss", json!({ "version": "../etc" }))
		.await;
	assert_eq!(dismiss.status, 422);
}

#[tokio::test]
async fn every_page_learns_of_an_update_whenever_it_opens() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;

	// The daily check runs while no page is open.
	server.management.updates.check().await;
	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	let first = next_event(&mut reader, &mut seen, "overview").await;
	assert_eq!(first["update"]["update_available"], true);
	assert_eq!(first["update"]["latest"]["version"], "999.0.0");
	let update = browser.get("/api/v1/overview").await.json()["update"].clone();
	assert_eq!(update, first["update"]);

	// What one page does, the others see.
	let reply = browser
		.post("/api/v1/updates/dismiss", json!({ "version": "999.0.0" }))
		.await;
	assert_eq!(reply.status, 200);
	let dismissed = next_event(&mut reader, &mut seen, "update").await;
	assert_eq!(dismissed["dismissed"], true);
	assert_eq!(dismissed, reply.json());

	let reply = browser
		.put(
			"/api/v1/updates/settings",
			json!({ "automatic": false, "channel": "prerelease" }),
		)
		.await;
	assert_eq!(reply.status, 200);
	let changed = next_event(&mut reader, &mut seen, "update").await;
	assert_eq!(changed["channel"], "prerelease");
	assert_eq!(changed["update_available"], false, "not known yet for this channel");

	assert_eq!(browser.post("/api/v1/updates/check", json!({})).await.status, 200);
	let checked = next_event(&mut reader, &mut seen, "update").await;
	assert_eq!(checked["update_available"], true);
}

/// A server that can download a small runtime from `nvidia`.
async fn start_with_runtime(nvidia: &fake_runtime::Server, gpu: Result<(), String>) -> (Server, Arc<Runtime>) {
	let (url, client) = (nvidia.url("/wheel"), nvidia.client());
	let client = std::sync::Mutex::new(Some(client));
	let mut runtime = None;
	let server = start_with(|management, folder| {
		let pin = fake_runtime::pin(&url, &fake_runtime::wheel());
		let installs = Arc::new(Runtime::new(folder.join("truehdr"), pin));
		runtime = Some(installs.clone());
		management.true_hdr = Arc::new(TrueHdr::for_test(
			installs,
			gpu,
			move || client.lock().unwrap().take().ok_or("one download per test".into()),
			management.hub.clone(),
		));
	})
	.await;
	(server, runtime.unwrap())
}

#[tokio::test]
async fn true_hdr_is_downloaded_only_when_the_administrator_accepts_the_terms() {
	let wheel = fake_runtime::wheel();
	let nvidia = fake_runtime::Server::start({
		let wheel = wheel.clone();
		move |_| fake_runtime::Answer::All(fake_runtime::ok(&wheel))
	})
	.await;
	let requests = nvidia.requests.clone();
	let requests = move || requests.load(std::sync::atomic::Ordering::SeqCst);
	let (server, runtime) = start_with_runtime(&nvidia, Ok(())).await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let accepted = json!({ "accept_terms": true });

	// Without the session's token, or from another page.
	for action in ["download", "cancel", "remove"] {
		let path = format!("/api/v1/true-hdr/{action}");
		let body = accepted.to_string();
		assert_eq!(
			browser.send("POST", &path, &[], Some(&body)).await.status,
			403,
			"{action}"
		);
		let mut headers = browser.same_origin();
		headers[0].1 = "http://attacker.example".into();
		assert_eq!(
			browser.send("POST", &path, &headers, Some(&body)).await.status,
			403,
			"{action}"
		);
		assert_eq!(browser.get(&path).await.status, 405, "{action}");
	}
	let status = browser.get("/api/v1/true-hdr").await.json();
	assert_eq!(status["state"], "not_installed");
	assert_eq!(status["version"], "1.2.3");
	assert_eq!(status["download_bytes"], wheel.len());
	assert_eq!(status["source"], "localhost");
	assert!(
		status["terms"][0]["url"]
			.as_str()
			.unwrap()
			.starts_with("https://www.nvidia.com/")
	);

	let path = "/api/v1/true-hdr/download";
	for body in [json!({}), json!({ "accept_terms": false })] {
		let reply = browser.post(path, body).await;
		assert_eq!((reply.status, reply.kind().as_str()), (422, "invalid"));
	}
	assert_eq!(browser.post(path, json!({ "accept_terms": "yes" })).await.status, 400);
	assert_eq!(browser.post("/api/v1/true-hdr/remove", json!({})).await.status, 404);
	assert_eq!(requests(), 0, "nothing was asked of NVIDIA's server so far");

	let (mut reader, mut seen) = open_stream(&server, &browser).await;
	let overview = next_event(&mut reader, &mut seen, "overview").await;
	assert_eq!(overview["true_hdr"]["state"], "not_installed");
	// A request cannot choose what is downloaded.
	let reply = browser
		.post(
			path,
			json!({ "accept_terms": true, "url": "https://attacker.example/", "sha256": "00" }),
		)
		.await;
	assert_eq!(
		(reply.status, reply.json()["state"].as_str()),
		(200, Some("downloading"))
	);
	let mut states = Vec::new();
	while states.last().is_none_or(|state| state != "installed") {
		let status = next_event(&mut reader, &mut seen, "true-hdr").await;
		assert!(status["reason"].is_null(), "{status}");
		states.push(status["state"].as_str().unwrap().to_string());
	}
	states.dedup();
	assert_eq!(states, ["downloading", "unpacking", "installed"]);
	assert_eq!(requests(), 1);
	let installed = browser.get("/api/v1/overview").await.json()["true_hdr"].clone();
	assert_eq!(installed["state"], "installed");
	assert_eq!(browser.post(path, accepted.clone()).await.status, 409, "it is there");

	// A stream loads it: it stays until the server restarts.
	let remove = "/api/v1/true-hdr/remove";
	runtime.load(|_| Ok(())).unwrap();
	assert_eq!(browser.get("/api/v1/true-hdr").await.json()["in_use"], true);
	let reply = browser.post(remove, json!({})).await;
	assert_eq!((reply.status, reply.kind().as_str()), (409, "conflict"));
	assert!(reply.body.contains("Restart Pyroshine first"), "{}", reply.body);
	assert_eq!(runtime.state(), crate::true_hdr_runtime::State::Complete);
	server
		.shutdown
		.trigger_shutdown(crate::ShutdownReason::AppQuit)
		.unwrap();
}

#[tokio::test]
async fn a_download_of_true_hdr_is_cancelled_and_removed() {
	let nvidia = fake_runtime::Server::start(|_| {
		let mut half = fake_runtime::ok(&fake_runtime::wheel());
		half.truncate(half.len() / 2);
		fake_runtime::Answer::Hang(half)
	})
	.await;
	let (server, runtime) = start_with_runtime(&nvidia, Ok(())).await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let accepted = json!({ "accept_terms": true });
	let started = browser.post("/api/v1/true-hdr/download", accepted.clone()).await;
	assert_eq!(started.status, 200);
	when_true_hdr(&mut browser, |status| status["received_bytes"] != 0).await;
	assert_eq!(
		browser.post("/api/v1/true-hdr/download", accepted).await.status,
		409,
		"one at a time"
	);
	assert_eq!(browser.post("/api/v1/true-hdr/remove", json!({})).await.status, 409);
	assert_eq!(browser.post("/api/v1/true-hdr/cancel", json!({})).await.status, 200);
	let status = when_true_hdr(&mut browser, |status| status["state"] != "downloading").await;
	assert_eq!(
		(&status["state"], &status["received_bytes"]),
		(&json!("not_installed"), &json!(0))
	);
	let root = runtime.folder().parent().unwrap().to_path_buf();
	assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);

	// An installed one goes at once.
	let (attempt, mut file) = runtime.begin().unwrap();
	std::io::Write::write_all(&mut file, &fake_runtime::wheel()).unwrap();
	runtime.install(attempt, file, &|| false).unwrap();
	let removed = browser.post("/api/v1/true-hdr/remove", json!({})).await;
	assert_eq!(
		(removed.status, removed.json()["state"].as_str()),
		(200, Some("not_installed"))
	);
	assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[tokio::test]
async fn a_failed_download_of_true_hdr_says_why_and_an_unsuitable_pc_gets_none() {
	let missing = |_: &str| fake_runtime::Answer::All(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
	let nvidia = fake_runtime::Server::start(missing).await;
	let (server, _) = start_with_runtime(&nvidia, Ok(())).await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let accepted = json!({ "accept_terms": true });
	assert_eq!(
		browser.post("/api/v1/true-hdr/download", accepted.clone()).await.status,
		200
	);
	let failed = when_true_hdr(&mut browser, |status| status["state"] == "failed").await;
	assert!(failed["reason"].as_str().unwrap().contains("404"), "{failed}");
	// Dismissed.
	let status = browser.post("/api/v1/true-hdr/cancel", json!({})).await.json();
	assert_eq!(
		(&status["state"], &status["reason"]),
		(&json!("not_installed"), &Value::Null)
	);

	let nvidia = fake_runtime::Server::start(missing).await;
	let (server, _) = start_with_runtime(&nvidia, Err("Another maker's graphics card.".into())).await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let status = browser.get("/api/v1/true-hdr").await.json();
	assert_eq!(
		(&status["state"], &status["reason"]),
		(&json!("unavailable"), &json!("Another maker's graphics card."))
	);
	let refused = browser.post("/api/v1/true-hdr/download", accepted).await;
	assert_eq!((refused.status, refused.kind().as_str()), (409, "conflict"));
	assert_eq!(nvidia.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// The status of TrueHDR once it `is` as the test wants.
async fn when_true_hdr(browser: &mut Browser, is: impl Fn(&Value) -> bool) -> Value {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
	loop {
		let status = browser.get("/api/v1/true-hdr").await.json();
		if is(&status) {
			return status;
		}
		assert!(tokio::time::Instant::now() < deadline, "{status}");
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

/// The service may start before a VPN or DHCP has assigned the configured
/// address: both listeners must open anyway.
#[test]
fn listens_on_an_address_the_host_does_not_have_yet() {
	use socket2::{Domain, Protocol, Socket, Type};

	// TEST-NET-1 and the IPv6 documentation prefix: never on a host.
	for ip in ["192.0.2.1", "2001:db8::1"] {
		let address = SocketAddr::new(ip.parse().unwrap(), 0);
		if address.is_ipv6() && std::net::TcpListener::bind("[::1]:0").is_err() {
			continue;
		}
		// A host with ip_nonlocal_bind already permits an ordinary bind.
		let requires_freebind = match std::net::TcpListener::bind(address) {
			Ok(_) => false,
			Err(error) => {
				assert_eq!(error.kind(), std::io::ErrorKind::AddrNotAvailable);
				true
			},
		};
		let tcp = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP)).unwrap();
		assert_eq!(super::bind_early(&tcp, address).unwrap(), requires_freebind);
		let freebind = if address.is_ipv6() {
			tcp.freebind_v6()
		} else {
			tcp.freebind_v4()
		};
		assert_eq!(freebind.unwrap(), requires_freebind);
		let listener = super::bind(address).unwrap();
		assert_eq!(listener.local_addr().unwrap().ip(), address.ip());
		let socket = super::stream::bind(address).unwrap();
		assert_eq!(socket.local_addr().unwrap().ip(), address.ip());
		// A port in use stays an error.
		let taken = listener.local_addr().unwrap();
		assert_eq!(super::bind(taken).unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
	}
}

#[tokio::test]
async fn a_pc_command_is_saved() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let config = browser.get("/api/v1/config").await.json()["document"].clone();
	let mut values = config["values"].clone();
	values["stream"]["control"]["command"] = json!([{"name": "Lock", "command": ["loginctl", "lock-sessions"]}]);
	let save = json!({ "values": values, "revision": config["revision"] });
	let saved = browser.put("/api/v1/config", save).await;
	assert_eq!(saved.status, 200, "{}", saved.body);
}

/// The backup is of a PC with a command that this one does not have.
#[tokio::test]
async fn a_backup_with_other_pc_commands_is_restored() {
	let server = start().await;
	let mut browser = Browser::new(&server);
	browser.sign_in(&server).await;
	let mut backup = browser.get("/api/v1/backup").await.json();
	backup["config"]["stream"]["control"]["command"] =
		json!([{"name": "Lock", "command": ["loginctl", "lock-sessions"]}]);
	let checked = browser.post("/api/v1/backup/check", json!({ "backup": backup })).await;
	assert_eq!(checked.status, 200, "{}", checked.body);
	let restore = json!({ "backup": backup, "revision": checked.json()["revision"] });
	let restored = browser.post("/api/v1/backup/restore", restore).await;
	assert_eq!(restored.status, 200, "{}", restored.body);
}
