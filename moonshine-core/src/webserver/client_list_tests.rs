//! What each client is offered, over the wire: `/applist`, box art and the native library.

use std::net::SocketAddr;

use moonshine_management::dto::{ClientSettings, NewProfile};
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

/// [`host`] with a Steam that has one game, and the profiles `alex` and `sam`, which have games
/// of their own.
async fn host_with_profiles() -> (Fixture, tempfile::TempDir) {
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
	let registry = &host.server.profiles.registry;
	for (name, color, games) in [
		(
			"Alex",
			Some("#3f7fd0"),
			&[(7003, "Shared Game"), (7004, "Alex's Game")][..],
		),
		("Sam", None, &[(7003, "Shared Game")]),
	] {
		let new: NewProfile = serde_json::from_value(json!({ "name": name, "color": color })).unwrap();
		let profile = registry.create(new).unwrap();
		let steam = registry.home(&profile.id).join(".local/share/Steam");
		std::fs::create_dir_all(steam.join("steamapps")).unwrap();
		for (id, title) in games {
			install(&steam, *id, title);
		}
	}
	(host, folder)
}

/// The settings of a client that is assigned to these profiles, of which `@host` is the Main profile
/// and the first one was used last.
fn assigned(profiles: &[&str]) -> ClientSettings {
	let mut settings = ClientSettings {
		profile: profiles.first().map(|profile| profile.to_string()),
		profile_choices: profiles.iter().map(|profile| profile.to_string()).collect(),
		..Default::default()
	};
	settings.settle();
	settings
}

/// One without any profile, not even the Main profile.
fn nothing() -> ClientSettings {
	assigned(&["@none"])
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

/// Neither profiles nor other clients' settings change what a client without any is sent. The
/// bytes are the ones that the versions before 0.27 sent.
#[tokio::test]
async fn a_client_without_settings_gets_the_lists_from_before_profiles() {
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
	host.client_manager.set_settings("other", &assigned(&["alex"])).unwrap();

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

	// Nor does it make a difference to say that it has the Main profile.
	host.set(assigned(&["@host"]));
	assert_eq!(host.read("/applist?uniqueid=1").await, (200, APP_LIST.into()));
	let list = host.server.client_list(Some("tv"), Read::Now).await;
	assert!(std::sync::Arc::ptr_eq(&list.catalog, &host.server.library.catalog()));
}

const HOST: [&str; 5] = ["Steam", "Lantern & Tide", "Browser", "Family", "Desktop"];

#[tokio::test]
async fn a_client_is_offered_what_its_profiles_have() {
	let (host, _folder) = host_with_profiles().await;
	assert_eq!(host.titles().await, [&HOST[..], &["Host's Game"]].concat());
	let before = host.entries().await;

	// One profile: what runs in it, and nothing of this PC.
	host.set(assigned(&["alex"]));
	assert_eq!(
		host.titles().await,
		["Steam", "Lantern & Tide", "Alex's Game", "Shared Game"]
	);
	assert_eq!(host.entries().await[..2], before[..2]);
	let shared = host.id("Shared Game").await;
	let game = &host.native_games().await[3];
	assert_eq!(
		(&game["game_id"], &game["installed"], &game["install_id"]),
		(&json!("steam:7003"), &json!(true), &json!(app_uuid(shared as i32)))
	);
	host.set(assigned(&["family"]));
	assert_eq!(
		host.titles().await,
		["Steam", "Lantern & Tide", "Family"],
		"what the configuration runs in it"
	);

	// Several: the games of all, each once and with the ID that it has everywhere.
	host.set(assigned(&["sam", "alex"]));
	let of_both = ["Steam", "Lantern & Tide", "Alex's Game", "Shared Game"];
	assert_eq!(host.titles().await, of_both);
	assert_eq!(host.id("Shared Game").await, shared);

	// With the Main profile, also everything of this PC.
	host.set(assigned(&["alex", "@host"]));
	let games = ["Alex's Game", "Host's Game", "Shared Game"];
	assert_eq!(host.titles().await, [&HOST[..], &games].concat());
	assert_eq!(host.entries().await[..5], before[..5]);

	// A profile nobody made yet, as an old state file may name one.
	host.set(assigned(&["new"]));
	assert_eq!(host.titles().await, ["Steam", "Lantern & Tide"]);
	host.set(nothing());
	assert!(host.titles().await.is_empty());
}

#[tokio::test]
async fn games_of_two_people_with_one_title_are_told_apart() {
	let (host, _folder) = host_with_profiles().await;
	let registry = &host.server.profiles.registry;
	for (profile, id) in [("alex", 7010), ("sam", 7011)] {
		install(&registry.home(profile).join(".local/share/Steam"), id, "Toolbox");
	}
	host.set(assigned(&["alex", "sam"]));
	let titles = host.titles().await;
	assert_eq!(titles[4..], ["Toolbox (Alex)", "Toolbox (Sam)"], "{titles:?}");
	let id = host.id("Toolbox (Sam)").await as i32;
	let list = host.server.client_list(Some("tv"), Read::Last).await;
	let [place] = &list.places(id)[..] else { panic!() };
	assert_eq!(place.profile.as_deref(), Some("sam"));
	assert_eq!(place.entry.application.title, "Toolbox");
}

#[tokio::test]
async fn a_client_without_the_main_profile_starts_nothing_of_this_pc() {
	let (host, _folder) = host_with_profiles().await;
	let own = [
		host.id("Host's Game").await,
		host.id("Browser").await,
		host.id("Family").await,
		host.id("Desktop").await,
	];
	host.set(assigned(&["alex", "sam"]));
	for id in own {
		let answer = host.launch(id).await;
		assert!(answer.contains("status_code=\"400\""), "{answer}");
		assert!(answer.contains("find application with ID"), "{answer}");
		let art = host.read(&format!("/appasset?appid={id}")).await;
		assert_eq!(art, (404, format!("Couldn't find application with ID {id}.")));
	}
}

/// The operator takes Desktop Mode from single clients, also on a PC without profiles.
#[tokio::test]
async fn desktop_mode_is_only_for_clients_that_may_have_it() {
	let host = host();
	let desktop = host.id("Desktop").await;
	let sessions = &host.server.session_manager;
	let without = |profiles: &[&str]| ClientSettings {
		desktop_mode: false,
		..assigned(profiles)
	};
	for settings in [without(&[]), without(&["@host"])] {
		host.set(settings);
		assert_eq!(host.titles().await, HOST[..4]);
		let answer = host.launch(desktop).await;
		assert!(answer.contains("find application with ID"), "{answer}");
	}
	for (key, profile, joins) in [
		("manual:4", None, false),
		("manual:0", None, true),
		("manual:0", Some("sam"), true),
	] {
		let started_by = assigned(&[profile.unwrap_or("@host"), "@host"]);
		let _foreground = play(&host, started_by, key).await;
		let resumed = host.resume().await;
		assert_eq!(resumed.contains("find application with ID"), !joins, "{key}: {resumed}");
		let moved = host.native(Some("tv"), "POST", "session/continue-here", "", "").await;
		assert_eq!(moved.status, if joins { 200 } else { 403 }, "{key}");
		sessions.stop_session().await.unwrap();
	}
	host.set(ClientSettings::default());
	assert_eq!(host.titles().await, HOST);
}

/// Where Steam, a game and everything else may start, by the profiles of a client.
#[tokio::test]
async fn a_launch_has_the_profiles_that_have_the_game() {
	let (host, _folder) = host_with_profiles().await;
	let library = &host.server.library;
	for profile in ["alex", "sam"] {
		host.set(assigned(&[profile]));
		host.titles().await;
	}
	let id = |key: &str| {
		let of_profile = |profile| library.last_of_profile(profile).unwrap().catalog;
		let mut catalogs = [library.catalog(), of_profile("alex"), of_profile("sam")].into_iter();
		catalogs.find_map(|catalog| Some(catalog.find_key(key)?.id)).unwrap()
	};
	for (profiles, key, places) in [
		(&["sam", "alex"][..], "manual:0", &["sam", "alex"][..]),
		(&["alex", "@host", "sam"], "manual:0", &["alex", "@host", "sam"]),
		(&["sam", "alex"], "steam:7003", &["sam", "alex"]),
		(&["sam", "alex"], "steam:7004", &["alex"]),
		(&["sam", "alex", "@host"], "steam:7002", &["@host"]),
		// Nobody has the game that this one starts, so each of them may get it.
		(&["sam", "alex"], "manual:1", &["sam", "alex"]),
		(&["sam", "@host"], "manual:2", &["@host"]),
		(&["sam", "@host"], "manual:3", &["family"]),
		(&["sam", "@host"], "manual:4", &["@host"]),
		(&["sam"], "manual:3", &[]),
		(&["sam"], "steam:7004", &[]),
	] {
		host.set(assigned(profiles));
		let list = host.server.client_list(Some("tv"), Read::Now).await;
		let found = list.places(id(key)).into_iter();
		let found: Vec<_> = found.map(|place| place.profile.unwrap_or("@host".into())).collect();
		assert_eq!(found, places, "{key} for {profiles:?}");
	}

	// Once somebody has it, only they do.
	install(
		&host.server.profiles.registry.home("sam").join(".local/share/Steam"),
		7001,
		"Lantern",
	);
	host.set(assigned(&["alex", "sam"]));
	let list = host.server.client_list(Some("tv"), Read::Now).await;
	let places = list.places(id("manual:1"));
	assert_eq!(places.len(), 1);
	assert_eq!(places[0].profile.as_deref(), Some("sam"));
}

#[tokio::test]
async fn the_profile_used_last_is_remembered() {
	let (host, _folder) = host_with_profiles().await;
	let server = &host.server;
	let last = || host.client_manager.settings("tv").profile;
	host.set(ClientSettings {
		night_mode: Some(true),
		..assigned(&["alex", "sam", "@host"])
	});
	server.remember_profile("tv", Some("sam".into()));
	assert_eq!(last().as_deref(), Some("sam"));
	server.remember_profile("tv", None);
	assert_eq!(last(), None);
	server.remember_profile("tv", Some("robin".into()));
	assert_eq!(last(), None, "taken away while it started");
	assert_eq!(host.client_manager.settings("tv").night_mode, Some(true));
	// One without a choice has nothing to remember.
	host.set(ClientSettings::default());
	server.remember_profile("tv", Some("alex".into()));
	assert_eq!(host.client_manager.settings("tv"), ClientSettings::default());
}

/// What each client is told when it resumes a session of a profile.
#[tokio::test]
async fn a_resumed_session_in_another_profile_is_told() {
	let (host, _folder) = host_with_profiles().await;
	let server = &host.server;
	server
		.client_manager
		.persistent_state()
		.add_paired_cert("phone".into())
		.unwrap();
	host.client_manager
		.set_settings("phone", &assigned(&["alex", "@host"]))
		.unwrap();
	let list = server.client_list(Some("phone"), Read::Now).await;
	for (key, tv, told) in [
		("manual:0", assigned(&[]), true),
		("manual:0", assigned(&["alex"]), false),
		("manual:0", assigned(&["sam", "alex"]), false),
		("steam:7004", assigned(&[]), true),
		("steam:7004", assigned(&["sam"]), true),
		("steam:7004", assigned(&["sam", "alex"]), false),
		("manual:3", assigned(&["sam"]), false),
	] {
		host.set(tv.clone());
		let id = list.catalog.find_key(key).unwrap().id;
		let place = list.places(id).remove(0);
		let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
		context.application_id = id;
		context.launch_metadata.set_application(place.entry);
		context.application = ApplicationConfig {
			profile: place.profile,
			..place.entry.application.clone()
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
	let id = list.catalog.find_key(key).unwrap().id;
	let place = list.places(id).remove(0);
	let mut context = session_context("192.168.1.60".parse().unwrap());
	context.application_id = id;
	context.client_identity = Some("phone".into());
	context.launch_metadata.set_application(place.entry);
	context.application = ApplicationConfig {
		profile: place.profile,
		..place.entry.application.clone()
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

/// A client without the Main profile neither joins nor ends what runs elsewhere, whoever it is
/// allowed to take sessions from.
#[tokio::test]
async fn a_client_without_the_main_profile_joins_only_sessions_of_its_profiles() {
	let (host, _folder) = host_with_profiles().await;
	let sessions = &host.server.session_manager;
	let phone = |profile: Option<&str>| {
		let mut settings = assigned(&["@host", "alex", "sam"]);
		settings.profile = profile.map(str::to_owned);
		settings
	};
	for (key, profile, tv, joins) in [
		// This PC's own Steam, a game with the ID that it has in the profile, and Desktop Mode.
		("manual:0", None, assigned(&["alex", "sam"]), false),
		("steam:7002", None, assigned(&["alex"]), false),
		("manual:4", None, assigned(&["alex"]), false),
		("manual:2", None, assigned(&["alex"]), false),
		// The same game in both profiles.
		("steam:7003", Some("sam"), assigned(&["alex"]), false),
		("steam:7003", Some("sam"), assigned(&["alex", "sam"]), true),
		("steam:7003", Some("alex"), assigned(&["alex"]), true),
		("manual:0", Some("alex"), assigned(&["alex"]), true),
		("manual:0", Some("sam"), assigned(&["alex"]), false),
		("manual:0", Some("alex"), nothing(), false),
		// Everybody else as before.
		("steam:7003", Some("sam"), assigned(&["alex", "@host"]), true),
		("manual:0", None, assigned(&["alex", "@host"]), true),
		("manual:4", None, assigned(&[]), true),
	] {
		let case = format!("{key} in {profile:?} for {tv:?}");
		let _foreground = play(&host, phone(profile), key).await;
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
	host.set(assigned(&["alex"]));
	assert_eq!(
		host.server.sessions_of("tv").await.unwrap(),
		SessionScope::Session(SessionEpoch::new(1))
	);
	assert_eq!(
		scope,
		SessionScope::Session(SessionEpoch::new(1)),
		"a client with the Main profile"
	);
	sessions.stop_session().await.unwrap();

	// With nothing to protect, the answers are the usual ones.
	host.set(assigned(&["alex"]));
	assert!(host.resume().await.contains("No running app to resume"));
	assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));

	// Its own game goes on being its own when it is no longer in the list, such as after it was
	// uninstalled, while the client may still open that profile.
	for (profile, title, desktop, tv, resumes) in [
		(Some("alex"), "Gone", false, assigned(&["alex"]), true),
		(Some("sam"), "Gone", false, assigned(&["alex", "sam"]), true),
		(Some("sam"), "Gone", false, assigned(&["alex"]), false),
		(None, "Gone", false, assigned(&["alex"]), false),
		(None, "Gone", false, nothing(), false),
		(None, "Desktop", true, assigned(&["alex"]), false),
	] {
		let case = format!("{title} in {profile:?} for {tv:?}");
		let run = |owner: &str| {
			let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
			context.client_identity = Some(owner.into());
			context.application_id = 4711;
			context.application = ApplicationConfig {
				profile: profile.map(str::to_owned),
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

	// What it started itself before the Main profile was taken from it, it can still end.
	host.set(assigned(&["alex"]));
	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.client_identity = Some("tv".into());
	let _foreground = sessions.reporting_session_for_test(context).await;
	assert!(host.resume().await.contains("find application with ID"));
	assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));
	assert!(!host.runs().await);
}

/// The PIN of a profile keeps other people out of what runs in it, also those whose device has the Main
/// profile. They can only end it, so that a session that somebody left does not keep them from playing.
#[tokio::test]
async fn a_session_behind_a_pin_is_for_the_profiles_devices_and_the_one_that_started_it() {
	use crate::profiles::pin::{Pin, stored};

	let (host, _folder) = host_with_profiles().await;
	let server = &host.server;
	let sessions = &server.session_manager;
	let steam = host.id("Steam").await;
	let no_desktop = ClientSettings {
		desktop_mode: false,
		..assigned(&[])
	};
	let trust = server.client_manager.persistent_state();
	trust.add_paired_cert("phone".into()).unwrap();
	let stored = stored(Pin::parse("1234").unwrap()).unwrap();
	server.profiles.registry.set_pin(Some("alex"), Some(stored)).unwrap();

	for (profile, starts, has, tv, continues) in [
		("alex", "phone", "phone", assigned(&[]), false),
		("alex", "phone", "phone", no_desktop.clone(), false),
		("alex", "phone", "phone", assigned(&["@host", "sam"]), false),
		// It went on with the session before there was a PIN.
		("alex", "phone", "tv", assigned(&[]), false),
		("alex", "phone", "phone", assigned(&["alex"]), true),
		("alex", "phone", "phone", assigned(&["@host", "alex"]), true),
		// Its player typed the PIN, whoever went on since.
		("alex", "tv", "tv", assigned(&[]), true),
		("alex", "tv", "phone", assigned(&[]), true),
		("alex", "tv", "phone", no_desktop.clone(), true),
		// No PIN.
		("sam", "phone", "phone", assigned(&[]), true),
		("sam", "phone", "phone", no_desktop, true),
		("sam", "phone", "phone", assigned(&["alex"]), false),
	] {
		let case = format!("in {profile}, started by {starts}, now of {has}, for {tv:?}");
		let mine = has == "tv";
		let ends = mine || tv.has_main_profile() || continues;
		host.set(tv);
		let run = async || {
			let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
			context.application_id = steam as i32;
			context.client_identity = Some(starts.into());
			context.application = ApplicationConfig {
				profile: Some(profile.into()),
				..application("Steam", &["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"])
			};
			let foreground = sessions.reporting_session_for_test(context).await;
			sessions.taken_over_for_test(has).await;
			foreground
		};
		let _foreground = run().await;

		let resumed = host.resume().await;
		let refusal = format!("find application with ID {steam}.");
		assert_eq!(resumed.contains(&refusal), !continues, "{case}: {resumed}");
		// A launch of what runs is no way in.
		let launched = host.launch(steam).await;
		assert!(!launched.contains("status_code=\"200\""), "{case}: {launched}");

		// A client's own session is shown to it whatever happens to its profiles.
		let shown = continues || mine;
		let view = host.get("tv", "session").await;
		let owner = match (mine, shown) {
			(true, _) => "you",
			(_, true) => "unknown",
			_ => "other_device",
		};
		assert_eq!(view["owner"], owner, "{case}");
		assert_eq!(view["app"] != Value::Null, shown, "{case}: {view}");
		for route in ["session/suspend", "session/resume"] {
			let pause = host.native(Some("tv"), "POST", route, "", "").await.body;
			assert_eq!(pause["reason"] == "not_owner", !shown, "{case}: {pause}");
		}
		let moved = host.native(Some("tv"), "POST", "session/continue-here", "", "").await;
		assert_eq!(moved.status, if shown { 200 } else { 403 }, "{case}");
		assert_eq!(
			host.get("phone", "session").await.get("moved_to").is_some(),
			shown && !mine,
			"{case}"
		);
		assert!(host.runs().await, "{case}");

		let closed = host.native(Some("tv"), "POST", "session/close-game", "", "").await;
		assert_eq!(closed.status, if ends { 200 } else { 409 }, "{case}");
		assert_eq!(host.runs().await, !ends, "{case}");
		if ends {
			let _foreground = run().await;
			assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"), "{case}");
			assert!(!host.runs().await, "{case}");
		} else {
			sessions.stop_session().await.unwrap();
		}
	}
}

/// The selection that a client with these profiles gets for Steam: the names in their order.
#[tokio::test]
async fn the_selection_begins_with_the_profile_used_last() {
	let (host, _folder) = host_with_profiles().await;
	let steam = host.id("Steam").await as i32;
	let offered = async |profiles: &[&str]| {
		host.set(assigned(profiles));
		let list = host.server.client_list(Some("tv"), Read::Now).await;
		let selection = host
			.server
			.profile_selection("Steam".into(), list.places(steam))
			.unwrap();
		let choices = selection.choices.iter();
		choices
			.map(|choice| (choice.name.clone(), choice.profile.clone(), choice.color.clone()))
			.collect::<Vec<_>>()
	};
	let names = async |profiles: &[&str]| {
		let offered = offered(profiles).await.into_iter();
		offered.map(|(name, ..)| name).collect::<Vec<_>>()
	};
	assert_eq!(names(&["sam", "alex", "@host"]).await, ["Sam", "Main profile", "Alex"]);
	assert_eq!(names(&["@host", "sam", "alex"]).await, ["Main profile", "Alex", "Sam"]);
	let first = offered(&["alex", "sam"]).await.remove(0);
	assert_eq!(first, ("Alex".into(), Some("alex".into()), Some("#3f7fd0".into())));

	// A restored backup may bring a name twice.
	let registry = &host.server.profiles.registry;
	let twice = registry.get("sam").unwrap().unwrap().settings;
	registry.restore("alex", &twice, None).unwrap();
	assert_eq!(names(&["alex", "sam"]).await, ["Sam (alex)", "Sam (sam)"]);
}

/// A profile with a PIN is asked for it in the stream, also when it is the only one of the client,
/// and nothing starts in it without the PIN, whatever the window sends.
#[tokio::test]
async fn nothing_starts_in_a_profile_without_its_pin() {
	use crate::profiles::pin::{Pin, stored};
	use crate::session::profile_choice::{Answer, PinReply};

	let (host, _folder) = host_with_profiles().await;
	let server = &host.server;
	let registry = &server.profiles.registry;
	let (steam, desktop) = (host.id("Steam").await as i32, host.id("Desktop").await as i32);
	let pin = |digits: &str| Pin::parse(digits).unwrap();
	let set = |profile, digits: &str| registry.set_pin(profile, Some(stored(pin(digits)).unwrap())).unwrap();
	let asks = async |profiles: &[&str], application| {
		host.set(assigned(profiles));
		let list = server.client_list(Some("tv"), Read::Now).await;
		server.asks(&list.places(application))
	};
	assert!(!asks(&["alex"], steam).await && !asks(&["@host"], steam).await);
	assert!(set(Some("alex"), "1234"));
	assert!(asks(&["alex"], steam).await, "the only profile, with a PIN");
	assert!(!asks(&["sam"], steam).await);
	assert!(asks(&["sam", "alex"], steam).await);
	assert!(set(None, "0000"));
	assert!(asks(&["@host"], steam).await);
	// Desktop Mode has no window of ours to ask in.
	assert!(!asks(&["@host"], desktop).await);

	host.set(assigned(&["alex", "sam"]));
	let list = server.client_list(Some("tv"), Read::Now).await;
	let selection = server.profile_selection("Steam".into(), list.places(steam)).unwrap();
	let locked: Vec<_> = selection
		.choices
		.iter()
		.map(|choice| (&*choice.name, choice.locked))
		.collect();
	assert_eq!(locked, [("Alex", true), ("Sam", false)]);
	let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
	context.application_id = steam;
	context.client_identity = Some("tv".into());
	context.launch_metadata.selection = Some(selection.clone());
	let _foreground = server.session_manager.reporting_session_for_test(context).await;
	let following = tokio::spawn(server.clone().follow_selection(selection.clone(), "tv".into(), steam));
	let told = async |answer| {
		selection.answer_for_test(answer);
		loop {
			let told = selection.pin_replies();
			if !told.is_empty() {
				break told;
			}
			tokio::time::sleep(std::time::Duration::from_millis(5)).await;
		}
	};
	// The window does as if there were no PIN, or guesses.
	assert_eq!(told(Answer::Profile(0, None)).await, [Some(PinReply::Needed)]);
	assert_eq!(
		told(Answer::Profile(0, Some(pin("0000")))).await,
		[Some(PinReply::Wrong)]
	);
	// With the PIN the start begins. This session has nothing to start in, which the window hears.
	assert_eq!(told(Answer::Profile(0, Some(pin("1234")))).await, [None]);
	// Sam has no PIN, and one that is typed for it does not matter.
	assert_eq!(told(Answer::Profile(1, None)).await, [None]);
	assert_eq!(told(Answer::Profile(1, Some(pin("9999")))).await, [None]);
	// The fifth wrong one in a row costs a wait, and then the right one does not count either.
	for _ in 0..4 {
		assert_eq!(
			told(Answer::Profile(0, Some(pin("0000")))).await,
			[Some(PinReply::Wrong)]
		);
	}
	let waits = |told: Vec<Option<PinReply>>| matches!(told[..], [Some(PinReply::Wait(_))]);
	assert!(waits(told(Answer::Profile(0, Some(pin("0000")))).await));
	assert!(waits(told(Answer::Profile(0, Some(pin("1234")))).await));
	selection.answer_for_test(Answer::Leave);
	following.await.unwrap();
}

/// Nothing runs yet. The device that started it may go on or start something else, and nobody can take
/// it over.
#[tokio::test]
async fn a_selection_is_only_for_the_client_that_makes_it() {
	let (host, _folder) = host_with_profiles().await;
	let server = &host.server;
	let sessions = &server.session_manager;
	let steam = host.id("Steam").await as i32;
	let _ = server.client_manager.persistent_state().add_paired_cert("phone".into());
	let choosing = async |owner: &str| {
		let list = server.client_list(Some(owner), Read::Now).await;
		let selection = server.profile_selection("Steam".into(), list.places(steam)).unwrap();
		let mut context = session_context(PEER.parse::<SocketAddr>().unwrap().ip());
		context.application_id = steam;
		context.client_identity = Some(owner.into());
		context.launch_metadata.selection = Some(selection);
		sessions.reporting_session_for_test(context).await
	};
	let both = assigned(&["alex", "sam"]);
	server.client_manager.set_settings("phone", &both).unwrap();
	for settings in [both.clone(), assigned(&[])] {
		host.set(settings);
		let _foreground = choosing("phone").await;
		let resumed = host.resume().await;
		assert!(resumed.contains("status_code=\"403\""), "{resumed}");
		let moved = host.native(Some("tv"), "POST", "session/continue-here", "", "").await;
		assert_eq!(moved.status, 403);
		assert_eq!(host.get("tv", "session").await["owner"], "other_device");
		// Some clients end what runs before they start something themselves.
		assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));
		assert!(!host.runs().await);
	}
	host.set(both);
	let _foreground = choosing("tv").await;
	let resumed = host.resume().await;
	assert!(!resumed.contains("status_code=\"403\""), "{resumed}");
	assert_eq!(host.get("tv", "session").await["owner"], "you");
	assert_eq!(
		server.sessions_of("tv").await.unwrap(),
		SessionScope::OwnedBy("tv".into())
	);
	assert!(host.read("/cancel").await.1.contains("<cancel>1</cancel>"));
}

/// The device plays in its other profile, and only the note of that is lost.
#[tokio::test]
async fn a_profile_that_cannot_be_remembered_on_a_full_disk_locks_nobody_out() {
	let (host, _folder) = host_with_profiles().await;
	let state = host.client_manager.persistent_state();
	state.add_paired_cert("other".into()).unwrap();
	host.set(assigned(&["alex", "sam"]));
	crate::durable::set_disk_full(true);
	host.server.remember_profile("tv", Some("sam".into()));
	crate::durable::set_disk_full(false);
	assert_eq!(host.client_manager.settings("tv").profile.as_deref(), Some("alex"));
	assert_eq!(host.read("/applist").await.0, 200);
	assert!(host.client_manager.is_cert_paired("other").unwrap());
	host.server.remember_profile("tv", Some("sam".into()));
	assert_eq!(host.client_manager.settings("tv").profile.as_deref(), Some("sam"));
}
