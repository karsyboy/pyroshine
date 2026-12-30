//! What each client is offered, over the wire: `/applist`, box art and the native library.

use std::net::SocketAddr;

use moonshine_management::dto::{ClientSettings, NewConsole};
use serde_json::{Value, json};

use super::client_list::Read;
use super::security_tests::{Fixture, caller, exchange, fixture, launch_params, session_context};
use super::{Caller, WebLimits};
use crate::app_scanner::steam::tests::{config, install, steam_root};
use crate::app_scanner::{ApplicationScannerConfig, Library, LibraryConfig, app_uuid};
use crate::session::SessionScope;
use crate::session::application::{ApplicationConfig, SessionMode};
use crate::session::ids::SessionEpoch;

const PEER: &str = "192.168.1.50:50000";

fn application(title: &str, command: &[&str]) -> ApplicationConfig {
	ApplicationConfig {
		title: title.into(),
		command: command.iter().map(|part| part.to_string()).collect(),
		..Default::default()
	}
}

/// A host with its Steam, a game, another program, an application that has a home folder of
/// its own and Desktop Mode, and with the paired client `tv`.
fn host() -> Fixture {
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[
		application("Steam", &["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]),
		application("Lantern & Tide", &["/usr/bin/steam", "steam://rungameid/7001"]),
		application("Browser", &["/usr/bin/firefox"]),
		ApplicationConfig {
			profile: Some("family".into()),
			..application("Family", &["/usr/bin/steam"])
		},
		ApplicationConfig {
			mode: SessionMode::Desktop,
			..application("Desktop", &[])
		},
	]);
	fixture
		.client_manager
		.persistent_state()
		.add_paired_cert("tv".into())
		.unwrap();
	fixture
}

/// [`host`] with a Steam that has one game, and the consoles `alex` and `sam`, which have games
/// of their own.
async fn host_with_consoles() -> (Fixture, tempfile::TempDir) {
	let mut host = host();
	let folder = tempfile::tempdir().unwrap();
	let steam = folder.path().join("Steam");
	steam_root(&steam, &[&steam]);
	install(&steam, 7002, "Host's Game");
	let applications: Vec<_> = host
		.server
		.library
		.catalog()
		.offered()
		.map(|entry| entry.application.clone())
		.collect();
	host.server.library = Library::start(
		applications,
		vec![ApplicationScannerConfig::Steam(config(&steam))],
		LibraryConfig::default(),
		Default::default(),
	);
	assert!(host.server.library.ready(std::time::Duration::from_secs(10)).await);
	let registry = &host.server.consoles.registry;
	for (name, color, games) in [
		(
			"Alex",
			Some("#3f7fd0"),
			&[(7003, "Shared Game"), (7004, "Alex's Game")][..],
		),
		("Sam", None, &[(7003, "Shared Game")]),
	] {
		let new: NewConsole = serde_json::from_value(json!({ "name": name, "color": color })).unwrap();
		let console = registry.create(new).unwrap();
		let steam = registry.home(&console.id).join(".local/share/Steam");
		std::fs::create_dir_all(steam.join("steamapps")).unwrap();
		for (id, title) in games {
			install(&steam, *id, title);
		}
	}
	(host, folder)
}

fn settings(console: Option<&str>, choices: &[&str], only: bool) -> ClientSettings {
	ClientSettings {
		console: console.map(str::to_owned),
		console_choices: choices.iter().map(|choice| choice.to_string()).collect(),
		console_only: only,
		..Default::default()
	}
}

impl Fixture {
	/// The titles and IDs of the client `tv`, which `/applist` and the native library agree on.
	async fn entries(&self) -> Vec<(String, i64)> {
		let (status, list) = self.read("/applist").await;
		assert_eq!(status, 200);
		assert!(!list.contains("UUID"), "{list}");
		let entries: Vec<(String, i64)> = list
			.split("<App>")
			.skip(1)
			.map(|entry| {
				let value = |tag: &str| {
					let (_, value) = entry.split_once(&format!("<{tag}>")).unwrap();
					value.split_once("</").unwrap().0.to_owned()
				};
				(
					value("AppTitle").replace("&apos;", "'").replace("&amp;", "&"),
					value("ID").parse().unwrap(),
				)
			})
			.collect();
		let native: Vec<_> = self
			.native_games()
			.await
			.iter()
			.map(|game| {
				(
					game["title"].as_str().unwrap().to_owned(),
					game["app_id"].as_i64().unwrap(),
				)
			})
			.collect();
		assert_eq!(native, entries);
		native
	}

	async fn titles(&self) -> Vec<String> {
		self.entries().await.into_iter().map(|(title, _)| title).collect()
	}

	async fn id(&self, title: &str) -> i64 {
		let entries = self.entries().await;
		entries
			.iter()
			.find(|entry| entry.0 == title)
			.unwrap_or_else(|| panic!("{title}: {entries:?}"))
			.1
	}

	async fn native_games(&self) -> Vec<Value> {
		let (status, library) = self.read("/api/native/v1/library").await;
		assert_eq!(status, 200);
		let library: Value = serde_json::from_str(&library).unwrap();
		library["games"].as_array().unwrap().clone()
	}

	fn set(&self, settings: ClientSettings) {
		self.client_manager.set_settings("tv", &settings).unwrap();
	}

	/// The answer to a launch by the client `tv`.
	async fn launch(&self, id: i64) -> String {
		let params = launch_params(&[("appid", Some(&id.to_string()))]);
		let query: Vec<_> = params.iter().map(|(name, value)| format!("{name}={value}")).collect();
		self.read(&format!("/launch?{}", query.join("&"))).await.1
	}

	/// The status and body of the answer to `GET path` from the client `tv`.
	async fn read(&self, path: &str) -> (u16, String) {
		let caller = Caller {
			fingerprint: Some("tv".into()),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!("GET {path} HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n");
		let answer = exchange(&self.server, caller, request).await;
		let (head, body) = answer.split_once("\r\n\r\n").unwrap();
		(head[9..12].parse().unwrap(), body.to_owned())
	}
}

/// Neither consoles nor other clients' settings change what a client without any is sent. The
/// bytes are the ones that the versions before consoles sent.
#[tokio::test]
async fn a_client_without_settings_gets_the_lists_from_before_consoles() {
	const APP_LIST: &str = "<root status_code=\"200\">\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Steam</AppTitle><ID>1794942107</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Lantern &amp; Tide</AppTitle><ID>439476847</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Browser</AppTitle><ID>870178041</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Family</AppTitle><ID>160398020</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Desktop</AppTitle><ID>227226473</ID></App></root>";
	const LIBRARY: &str = concat!(
		r#"{"games":["#,
		r#"{"app_id":1794942107,"artwork":{"version":""},"game_id":null,"install_id":"50c657c6-7c2b-86fb-805b-18b25e1b848b","#,
		r#""installed":null,"running":false,"store":null,"title":"Steam"},"#,
		r#"{"app_id":439476847,"artwork":{"version":""},"game_id":"steam:7001","install_id":"c1bcee53-6819-89b1-9ae1-50a765c1a972","#,
		r#""installed":null,"running":false,"store":{"id":"7001","name":"Steam","source":"steam"},"title":"Lantern & Tide"},"#,
		r#"{"app_id":870178041,"artwork":{"version":""},"game_id":null,"install_id":"e8f1dc96-c3dc-833e-a10d-e643108709b3","#,
		r#""installed":null,"running":false,"store":null,"title":"Browser"},"#,
		r#"{"app_id":160398020,"artwork":{"version":""},"game_id":null,"install_id":"6c4a44a7-894e-88e3-899c-cdb0a93bce27","#,
		r#""installed":null,"running":false,"store":null,"title":"Family"},"#,
		r#"{"app_id":227226473,"artwork":{"version":""},"game_id":null,"install_id":"c3b7363f-06c5-89d9-8969-ca762a160160","#,
		r#""installed":null,"running":false,"store":null,"title":"Desktop"}],"revision":""#,
	);
	let host = host();
	let trust = host.client_manager.persistent_state();
	trust.add_paired_cert("other".into()).unwrap();
	let console = ClientSettings {
		console: Some("alex".into()),
		console_choices: vec!["alex".into()],
		console_only: true,
		..Default::default()
	};
	host.client_manager.set_settings("other", &console).unwrap();

	assert_eq!(host.read("/applist?uniqueid=1").await, (200, APP_LIST.into()));
	let (status, library) = host.read("/api/native/v1/library").await;
	// The hash behind it may change with a toolchain.
	let revision = library.strip_prefix(LIBRARY).unwrap_or_else(|| panic!("{library}"));
	assert_eq!((status, revision.len()), (200, r#"0123456789abcdef"}"#.len()));
	let art = |id: &str| format!("/appasset?appid={id}&AssetType=2&AssetIdx=0");
	let missing = "No boxart defined for app 'Browser'.";
	assert_eq!(host.read(&art("870178041")).await, (404, missing.into()));
	let unknown = "Couldn't find application with ID 1.";
	assert_eq!(host.read(&art("1")).await, (404, unknown.into()));
}

const HOST: [&str; 5] = ["Steam", "Lantern & Tide", "Browser", "Family", "Desktop"];

#[tokio::test]
async fn a_console_replaces_the_steam_games_and_nothing_else() {
	let (host, _folder) = host_with_consoles().await;
	assert_eq!(host.titles().await, [&HOST[..], &["Host's Game"]].concat());
	let before = host.entries().await;

	// As after an upgrade from a version that called it a Steam profile.
	host.set(settings(Some("alex"), &[], false));
	assert_eq!(
		host.titles().await,
		[&HOST[..], &["Alex's Game", "Shared Game"]].concat()
	);
	assert_eq!(host.entries().await[..5], before[..5]);
	let shared = host.id("Shared Game").await;
	let game = &host.native_games().await[6];
	assert_eq!(
		(&game["game_id"], &game["installed"], &game["install_id"]),
		(&json!("steam:7003"), &json!(true), &json!(app_uuid(shared as i32)))
	);

	host.set(settings(Some("sam"), &[], false));
	assert_eq!(host.titles().await, [&HOST[..], &["Shared Game"]].concat());
	assert_eq!(host.id("Shared Game").await, shared, "one ID in every console");
	// A console nobody made yet, as an old state file may name one.
	host.set(settings(Some("new"), &[], false));
	assert_eq!(host.titles().await, HOST);
}

#[tokio::test]
async fn choices_are_entries_that_open_consoles() {
	let (host, _folder) = host_with_consoles().await;
	host.set(settings(None, &["sam", "gone", "alex", "@host"], false));
	let consoles = ["Sam", "Alex", "This PC"];
	assert_eq!(host.titles().await, [&consoles[..], &HOST, &["Host's Game"]].concat());
	let entries = host.entries().await;
	host.set(settings(Some("alex"), &["alex", "sam", "@host"], false));
	for (title, id) in &entries[..3] {
		assert_eq!(host.id(title).await, *id, "{title} has one ID in every list");
	}

	let game = &host.native_games().await[0];
	assert_eq!(
		(&game["title"], &game["game_id"], &game["store"], &game["installed"]),
		(&json!("Alex"), &Value::Null, &Value::Null, &Value::Null)
	);
	let version = game["artwork"]["version"].clone();
	assert_eq!(version.as_str().unwrap().len(), 16);
	let list = host.server.client_list(Some("tv"), Read::Last).await;
	let steam = list.catalog.find_key("manual:0").unwrap();
	for (entry, runs_in) in list.catalog.offered().zip([Some("alex"), Some("sam"), None]) {
		assert_eq!(list.console_of(entry).as_deref(), runs_in, "{}", entry.key);
		assert_eq!(entry.application.command, steam.application.command);
	}

	// Renamed and in another color, it is the same entry with another cover.
	let registry = &host.server.consoles.registry;
	let mut changed = registry.get("alex").unwrap().unwrap().settings;
	(changed.name, changed.color) = ("Sam & Alex".into(), Some("#ffffff".into()));
	registry.change("alex", changed).unwrap();
	assert_eq!(host.id("Sam & Alex").await, entries[1].1);
	assert_ne!(host.native_games().await[0]["artwork"]["version"], version);
	// A restored backup may bring a name twice.
	let twice = registry.get("sam").unwrap().unwrap().settings;
	registry.restore("alex", &twice, None).unwrap();
	assert_eq!(host.titles().await[..3], ["Sam (alex)", "Sam (sam)", "This PC"]);
}

#[tokio::test]
async fn a_client_limited_to_consoles_sees_nothing_of_this_pc() {
	let (host, _folder) = host_with_consoles().await;
	let host_game = host.id("Host's Game").await;
	let browser = host.id("Browser").await;
	host.set(settings(Some("alex"), &["alex", "sam"], true));
	let expected = ["Alex", "Sam", "Steam", "Lantern & Tide", "Alex's Game", "Shared Game"];
	assert_eq!(host.titles().await, expected);
	for id in [host_game, browser] {
		let answer = host.launch(id).await;
		assert!(answer.contains("status_code=\"400\""), "{answer}");
		assert!(answer.contains("find application with ID"), "{answer}");
		let art = host.read(&format!("/appasset?appid={id}")).await;
		assert_eq!(art, (404, format!("Couldn't find application with ID {id}.")));
	}
	host.set(settings(Some("family"), &[], true));
	assert_eq!(
		host.titles().await,
		["Steam", "Lantern & Tide", "Family"],
		"one pinned to it"
	);

	// Without a console, such as after its deletion or with damaged settings.
	host.set(settings(None, &["sam"], true));
	assert_eq!(host.titles().await, ["Sam"]);
	host.set(settings(None, &[], true));
	assert!(host.titles().await.is_empty());
}

#[tokio::test]
async fn opening_a_console_makes_it_the_clients() {
	let (host, _folder) = host_with_consoles().await;
	let server = &host.server;
	let current = || host.client_manager.settings("tv").console;
	host.set(settings(None, &["alex", "@host"], false));
	let alex = host.id("Alex").await;
	host.set(ClientSettings {
		night_mode: Some(true),
		..settings(Some("sam"), &["sam", "@host"], false)
	});
	let refused = host.launch(alex).await;
	assert!(
		refused.contains("find application with ID"),
		"not one of its choices: {refused}"
	);
	assert_eq!(current().as_deref(), Some("sam"));

	server.enter_console("tv", None);
	assert_eq!(current(), None);
	server.enter_console("tv", Some("alex".into()));
	assert_eq!(current(), None, "taken away while it started");
	server.enter_console("tv", Some("sam".into()));
	assert_eq!(current().as_deref(), Some("sam"));
	assert_eq!(host.client_manager.settings("tv").night_mode, Some(true));

	// Another application runs: the first request only asks, and changes nothing.
	host.set(settings(None, &["alex"], false));
	let context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	let _foreground = server.session_manager.reporting_session_for_test(context).await;
	let asked = host.launch(alex).await;
	assert!(asked.contains("status_code=\"410\""), "{asked}");
	assert_eq!(current(), None);
	server.session_manager.stop_session().await.unwrap();

	let permissions = moonshine_management::dto::ClientPermissions {
		launch: false,
		..Default::default()
	};
	let sessions = &server.session_manager;
	host.client_manager
		.set_permissions(sessions, "tv", permissions)
		.await
		.unwrap();
	let refused = host.launch(alex).await;
	assert!(refused.contains("status_code=\"403\""), "{refused}");
	assert_eq!(current(), None);
}

/// What each client is told when it resumes a session of a console.
#[tokio::test]
async fn a_resumed_session_in_another_console_is_told() {
	let (host, _folder) = host_with_consoles().await;
	let server = &host.server;
	server
		.client_manager
		.persistent_state()
		.add_paired_cert("phone".into())
		.unwrap();
	host.client_manager
		.set_settings("phone", &settings(Some("alex"), &["alex"], false))
		.unwrap();
	let list = server.client_list(Some("phone"), Read::Now).await;
	for (key, tv, told) in [
		("console:alex", settings(None, &[], false), true),
		("console:alex", settings(Some("alex"), &[], false), false),
		("console:alex", settings(Some("sam"), &["alex", "sam"], false), false),
		("steam:7004", settings(None, &[], false), true),
		("steam:7004", settings(Some("sam"), &[], false), true),
		("steam:7004", settings(Some("alex"), &[], false), false),
		("manual:3", settings(Some("sam"), &[], true), false),
	] {
		host.set(tv.clone());
		let entry = list.catalog.find_key(key).unwrap();
		let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
		context.application_id = entry.id;
		context.launch_metadata.set_application(entry);
		context.application = ApplicationConfig {
			profile: list.console_of(entry),
			..entry.application.clone()
		};
		let _foreground = server.session_manager.reporting_session_for_test(context).await;
		assert_eq!(server.resume_warning("tv").await.is_some(), told, "{key} {tv:?}");
		assert!(server.resume_warning("phone").await.is_none(), "{key}");
		server.session_manager.stop_session().await.unwrap();
	}
}

/// A session of the entry `key` of the list of a client with `settings`, started by the client
/// `phone`.
async fn play(host: &Fixture, settings: ClientSettings, key: &str) -> impl Sized {
	let server = &host.server;
	let _ = server.client_manager.persistent_state().add_paired_cert("phone".into());
	server.client_manager.set_settings("phone", &settings).unwrap();
	let list = server.client_list(Some("phone"), Read::Now).await;
	let entry = list.catalog.find_key(key).unwrap();
	let mut context = session_context("192.168.1.60".parse().unwrap());
	context.application_id = entry.id;
	context.client_identity = Some("phone".into());
	context.launch_metadata.set_application(entry);
	context.application = ApplicationConfig {
		profile: list.console_of(entry),
		..entry.application.clone()
	};
	server.session_manager.reporting_session_for_test(context).await
}

impl Fixture {
	async fn resume(&self) -> String {
		self.read("/resume?rikey=00112233445566778899aabbccddeeff&rikeyid=1&corever=0")
			.await
			.1
	}

	async fn runs(&self) -> bool {
		self.server.session_manager.session_view().await.is_some()
	}
}

/// A client limited to its consoles neither joins nor ends what runs elsewhere, whoever it is
/// allowed to take sessions from.
#[tokio::test]
async fn a_client_limited_to_consoles_joins_only_their_sessions() {
	let (host, _folder) = host_with_consoles().await;
	let sessions = &host.server.session_manager;
	let phone = |console| settings(console, &["alex", "sam", "@host"], false);
	let limited = |choices: &[&str]| settings(Some("alex"), choices, true);
	for (key, console, tv, joins) in [
		// This PC's own Steam, a game with the ID that it has in the console, and Desktop Mode.
		("manual:0", None, limited(&["alex", "sam"]), false),
		("steam:7002", None, limited(&["alex"]), false),
		("manual:4", None, limited(&["alex", "@host"]), false),
		("manual:2", None, limited(&["alex", "@host"]), false),
		// The same game in both consoles.
		("steam:7003", Some("sam"), limited(&[]), false),
		("steam:7003", Some("sam"), limited(&["alex"]), false),
		("steam:7003", Some("sam"), limited(&["alex", "sam"]), true),
		("steam:7003", Some("alex"), limited(&[]), true),
		("manual:0", Some("alex"), limited(&[]), true),
		("console:sam", None, limited(&["alex"]), false),
		("console:sam", None, limited(&["alex", "sam"]), true),
		("console:@host", None, limited(&["alex"]), false),
		("console:@host", None, limited(&["alex", "@host"]), true),
		// Without a console, and with damaged settings.
		("manual:0", Some("alex"), settings(None, &[], true), false),
		("console:sam", None, settings(None, &["sam"], true), true),
		// Everybody else as before.
		(
			"steam:7003",
			Some("sam"),
			settings(Some("alex"), &["alex"], false),
			true,
		),
		("manual:4", None, settings(None, &[], false), true),
	] {
		let case = format!("{key} in {console:?} for {tv:?}");
		let _foreground = play(&host, phone(console), key).await;
		host.set(tv);
		let id = sessions.session_view().await.unwrap().application_id;
		let refusal = format!("Couldn't find application with ID {id}.").replace('\'', "&apos;");

		let view = host.get("tv", "session").await;
		assert_eq!(view["app"] != Value::Null, joins, "{case}: {view}");
		assert_eq!(view["owner"], if joins { "unknown" } else { "other_device" }, "{case}");
		let pause = host.native(Some("tv"), "POST", "session/suspend", "", "").await.body;
		assert_eq!(pause["reason"] == "not_owner", !joins, "{case}: {pause}");
		let moved = host.native(Some("tv"), "POST", "session/continue-here", "", "").await;
		assert_eq!(moved.status, if joins { 200 } else { 403 }, "{case}");
		assert_eq!(
			host.get("phone", "session").await.get("moved_to").is_some(),
			joins,
			"{case}"
		);

		let resumed = host.resume().await;
		assert_eq!(resumed.contains(&refusal), !joins, "{case}: {resumed}");
		assert!(joins || resumed.contains("status_code=\"400\""), "{case}: {resumed}");
		if !joins {
			let closed = host.native(Some("tv"), "POST", "session/close-game", "", "").await;
			assert_eq!(closed.status, 409, "{case}");
			let cancelled = host.read("/cancel").await.1;
			assert!(cancelled.contains(&refusal), "{case}: {cancelled}");
			assert!(host.runs().await, "{case}");
			sessions.stop_session().await.unwrap();
		} else {
			assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"), "{case}");
			assert!(!host.runs().await, "{case}");
		}
	}

	// Another session took the place of the one that was looked at.
	let _foreground = play(&host, phone(Some("alex")), "steam:7003").await;
	let scope = host.server.sessions_of("tv").await.unwrap();
	let replaced = SessionScope::Session(SessionEpoch::new(99));
	assert!(!sessions.admits_scope(&replaced).await);
	host.set(limited(&[]));
	assert_eq!(
		host.server.sessions_of("tv").await.unwrap(),
		SessionScope::Session(SessionEpoch::new(1))
	);
	assert_eq!(scope, SessionScope::Any, "a client without the limit");
	sessions.stop_session().await.unwrap();

	// With nothing to protect, the answers are the usual ones.
	host.set(limited(&[]));
	assert!(host.resume().await.contains("No running app to resume"));
	assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));

	// Its own game goes on being its own when it is no longer in the list, such as after it was
	// uninstalled, while the client may still open that console.
	for (console, title, desktop, tv, resumes) in [
		(Some("alex"), "Gone", false, limited(&[]), true),
		(Some("sam"), "Gone", false, limited(&["alex", "sam"]), true),
		(Some("sam"), "Gone", false, limited(&["alex"]), false),
		(Some("sam"), "Gone", false, settings(None, &["sam"], true), true),
		(None, "Gone", false, limited(&["@host"]), true),
		(None, "Gone", false, limited(&[]), false),
		(None, "Gone", false, settings(None, &[], true), false),
		(None, "Desktop", true, limited(&["@host"]), false),
	] {
		let case = format!("{title} in {console:?} for {tv:?}");
		let run = |owner: &str| {
			let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
			context.client_identity = Some(owner.into());
			context.application_id = 4711;
			context.application = ApplicationConfig {
				profile: console.map(str::to_owned),
				mode: if desktop {
					SessionMode::Desktop
				} else {
					SessionMode::Game
				},
				..application(title, &["steam", "steam://rungameid/7099"])
			};
			sessions.reporting_session_for_test(context)
		};
		host.set(tv);
		let _foreground = run("tv").await;
		let answer = host.resume().await;
		assert_eq!(
			answer.contains("find application with ID"),
			!resumes,
			"{case}: {answer}"
		);
		assert_eq!(host.get("tv", "session").await["owner"], "you", "{case}");
		assert_eq!(
			host.native(Some("tv"), "POST", "session/continue-here", "", "")
				.await
				.status,
			200,
			"{case}"
		);
		assert_eq!(
			host.native(Some("tv"), "POST", "session/close-game", "", "")
				.await
				.status,
			200
		);
		assert!(!host.runs().await, "{case}");
		// Another client's is not.
		let _foreground = run("phone").await;
		assert!(host.resume().await.contains("find application with ID"), "{case}");
		assert_eq!(host.get("tv", "session").await["owner"], "other_device", "{case}");
		sessions.stop_session().await.unwrap();
	}

	// What it started itself before it was limited, it can still end.
	host.set(limited(&[]));
	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.client_identity = Some("tv".into());
	let _foreground = sessions.reporting_session_for_test(context).await;
	assert!(host.resume().await.contains("find application with ID"));
	assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));
	assert!(!host.runs().await);
}
