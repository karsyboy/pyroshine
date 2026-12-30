//! Library worker behavior against real launcher metadata in temporary
//! directories: automatic refresh, failure retention, persistence and bounds.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::app_scanner::heroic::HeroicApplicationScannerConfig;
use crate::app_scanner::steam::tests::{config as steam_config, install, shortcuts, steam_root};
use crate::app_scanner::{EntryState, legacy_id};

const WAIT: Duration = Duration::from_secs(10);

fn fast() -> Timing {
	Timing {
		quiet: Duration::from_millis(100),
		max_delay: Duration::from_millis(500),
		min_interval: Duration::ZERO,
		retry: vec![Duration::from_millis(200); 5],
	}
}

fn paths(directory: &Path) -> LibraryPaths {
	LibraryPaths {
		identity: Some(directory.join("state/library.toml")),
		retained: Some(directory.join("cache/library-cache.json")),
		artwork: None,
		consoles: None,
	}
}

fn manual() -> Vec<ApplicationConfig> {
	vec![ApplicationConfig {
		title: "Steam".into(),
		command: vec!["steam".into(), "steam://open/bigpicture".into()],
		..Default::default()
	}]
}

fn start(directory: &Path, scanners: Vec<ApplicationScannerConfig>, options: LibraryConfig) -> Library {
	Library::start_with(manual(), scanners, Vec::new(), options, paths(directory), fast())
}

fn steam(root: &Path) -> ApplicationScannerConfig {
	ApplicationScannerConfig::Steam(steam_config(root))
}

/// Titles offered to clients, sorted.
fn offered(library: &Library) -> Vec<String> {
	titles(&library.catalog())
}

fn titles(catalog: &CatalogSnapshot) -> Vec<String> {
	let mut titles: Vec<String> = catalog.offered().map(|entry| entry.application.title.clone()).collect();
	titles.sort();
	titles
}

/// A worker after its first scan, driven by the test instead of its thread.
fn worker(directory: &Path, scanners: Vec<ApplicationScannerConfig>, options: LibraryConfig) -> Worker {
	let (publish, _) = watch::channel(Arc::new(initial_view(&manual(), &scanners, &options)));
	let input = LibraryInput {
		manual: manual(),
		scanners,
		overrides: Vec::new(),
		options,
		paths: paths(directory),
	};
	let (_, requests) = crossbeam_channel::unbounded();
	let wake = Arc::new(Wake::new().unwrap());
	let mut worker = Worker::new(input, publish, requests, wake, Arc::default(), fast());
	worker.scan_due(Instant::now());
	worker
}

fn published(worker: &Worker) -> Vec<String> {
	titles(&worker.publish.borrow().catalog)
}

async fn until(library: &Library, what: &str, condition: impl Fn(&LibraryView) -> bool) -> Arc<LibraryView> {
	let mut views = library.subscribe();
	match tokio::time::timeout(WAIT, views.wait_for(|view| condition(view))).await {
		Ok(Ok(view)) => view.clone(),
		_ => panic!("timed out waiting for {what}; last view: {:#?}", library.view()),
	}
}

async fn until_offered(library: &Library, titles: &[&str]) {
	let mut expected: Vec<String> = titles.iter().map(|title| title.to_string()).collect();
	expected.sort();
	until(library, &format!("{expected:?}"), |view| {
		let mut titles: Vec<String> = view
			.catalog
			.offered()
			.map(|entry| entry.application.title.clone())
			.collect();
		titles.sort();
		titles == expected && !view.scanning
	})
	.await;
}

fn id_of(library: &Library, title: &str) -> i32 {
	library
		.catalog()
		.offered()
		.find(|entry| entry.application.title == title)
		.unwrap_or_else(|| panic!("{title} offered"))
		.id
}

#[tokio::test]
async fn steam_shortcuts_refresh_keep_ids_and_survive_a_partial_rewrite() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let path = shortcuts(&root, "1234", &[(0xf123_4567, "Non-Steam Game")]);
	until_offered(&library, &["Steam", "Portal 2", "Non-Steam Game"]).await;
	let id = id_of(&library, "Non-Steam Game");
	shortcuts(&root, "1234", &[(0xf123_4567, "Renamed Game")]);
	until_offered(&library, &["Steam", "Portal 2", "Renamed Game"]).await;
	assert_eq!(id_of(&library, "Renamed Game"), id);

	let complete = std::fs::read(&path).unwrap();
	std::fs::write(&path, &complete[..40]).unwrap();
	install(&root, 400, "Portal");
	until(&library, "a partial shortcut scan", |view| {
		view.sources[0].health == SourceHealth::Partial && !view.scanning
	})
	.await;
	assert_eq!(offered(&library), vec!["Portal", "Portal 2", "Renamed Game", "Steam"]);
	assert!(matches!(
		library.catalog().find(id).unwrap().state,
		EntryState::Stale { .. }
	));
	std::fs::write(&path, complete).unwrap();
	until(&library, "shortcut recovery", |view| {
		view.sources[0].health == SourceHealth::Ok && !view.scanning
	})
	.await;
	assert_eq!(library.catalog().find(id).unwrap().state, EntryState::Available);
	std::fs::remove_file(path).unwrap();
	until_offered(&library, &["Steam", "Portal 2", "Portal"]).await;
}

#[tokio::test]
async fn installing_and_removing_games_updates_the_catalog_without_a_restart() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");

	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	assert_eq!(offered(&library), vec!["Portal 2", "Steam"]);
	let portal2 = id_of(&library, "Portal 2");
	assert_eq!(portal2, legacy_id("Portal 2"), "upgrades keep the IDs clients know");
	let generation = library.catalog().generation;

	install(&root, 400, "Portal");
	until_offered(&library, &["Steam", "Portal 2", "Portal"]).await;
	assert!(library.catalog().generation > generation);
	assert_eq!(id_of(&library, "Portal 2"), portal2);

	std::fs::remove_file(root.join("steamapps/appmanifest_620.acf")).unwrap();
	until_offered(&library, &["Steam", "Portal"]).await;
	assert_eq!(
		id_of(&library, "Steam"),
		legacy_id("Steam"),
		"manual entries are untouched"
	);

	// Reinstalling restores the same ID.
	install(&root, 620, "Portal 2");
	until_offered(&library, &["Steam", "Portal 2", "Portal"]).await;
	assert_eq!(id_of(&library, "Portal 2"), portal2);
}

#[tokio::test]
async fn renamed_games_keep_their_id() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let id = id_of(&library, "Portal 2");

	install(&root, 620, "Portal 2: Definitive Edition");
	until_offered(&library, &["Steam", "Portal 2: Definitive Edition"]).await;
	assert_eq!(id_of(&library, "Portal 2: Definitive Edition"), id);
}

#[tokio::test]
async fn library_folders_added_and_removed_in_steam_are_followed() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let second = directory.path().join("SteamLibrary");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	std::fs::create_dir_all(second.join("steamapps")).unwrap();
	install(&second, 70, "Half-Life");

	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	assert_eq!(offered(&library), vec!["Portal 2", "Steam"]);

	steam_root(&root, &[&root, &second]);
	until_offered(&library, &["Steam", "Portal 2", "Half-Life"]).await;
	let half_life = id_of(&library, "Half-Life");

	// A game installed into the new library is noticed too (it is watched).
	install(&second, 220, "Half-Life 2");
	until_offered(&library, &["Steam", "Portal 2", "Half-Life", "Half-Life 2"]).await;

	steam_root(&root, &[&root]);
	until_offered(&library, &["Steam", "Portal 2"]).await;
	steam_root(&root, &[&root, &second]);
	until_offered(&library, &["Steam", "Portal 2", "Half-Life", "Half-Life 2"]).await;
	assert_eq!(id_of(&library, "Half-Life"), half_life);
}

/// A library Steam still lists but that cannot be read (an unmounted drive)
/// keeps its games, marked stale, until it is back.
#[tokio::test]
async fn temporarily_inaccessible_storage_keeps_the_last_known_games() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let drive = directory.path().join("drive");
	steam_root(&root, &[&root, &drive]);
	install(&root, 620, "Portal 2");
	install(&drive, 70, "Half-Life");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let half_life = id_of(&library, "Half-Life");

	let unmounted = directory.path().join("drive-unmounted");
	std::fs::rename(&drive, &unmounted).unwrap();
	library.rescan().unwrap();
	let view = until(&library, "a partial scan", |view| {
		view.sources[0].health == SourceHealth::Partial && !view.scanning
	})
	.await;
	assert_eq!(view.sources[0].stale_entries, 1);
	assert!(
		view.sources[0]
			.hint
			.as_deref()
			.unwrap()
			.contains("last successful scan")
	);
	assert_eq!(offered(&library), vec!["Half-Life", "Portal 2", "Steam"]);
	let entry = library.catalog().find(half_life).unwrap().state.clone();
	assert!(matches!(entry, EntryState::Stale { .. }), "{entry:?}");

	std::fs::rename(&unmounted, &drive).unwrap();
	library.rescan().unwrap();
	until(&library, "recovery", |view| {
		view.sources[0].health == SourceHealth::Ok && !view.scanning
	})
	.await;
	assert_eq!(library.catalog().find(half_life).unwrap().state, EntryState::Available);
}

/// Games on a drive that stays away are dropped after seven days, although
/// nothing changes on disk any more, and are back when the drive is.
#[test]
fn games_of_a_missing_drive_expire_without_another_change() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let drive = directory.path().join("drive");
	let unmounted = directory.path().join("drive-unmounted");
	steam_root(&root, &[&root, &drive]);
	install(&root, 620, "Portal 2");
	install(&drive, 70, "Half-Life");
	let mut worker = worker(directory.path(), vec![steam(&root)], LibraryConfig::default());
	std::fs::rename(&drive, &unmounted).unwrap();
	worker.poll();
	worker.scan_due(Instant::now());
	let missing_since = |worker: &mut Worker, age: Duration| {
		let since = unix_millis() - age.as_millis() as u64;
		let units = &mut worker.sources[0].units;
		let unit = units.iter_mut().find(|unit| unit.stale_since.is_some()).unwrap();
		unit.stale_since = Some(since);
	};
	let hour = Duration::from_secs(3600);

	missing_since(&mut worker, STALE_RETENTION - hour);
	let scans = worker.sources[0].status.scans;
	let now = Instant::now();
	worker.poll();
	worker.scan_due(now);
	assert_eq!(
		worker.sources[0].status.scans, scans,
		"an unchanged drive is not scanned"
	);
	assert_eq!(published(&worker), ["Half-Life", "Portal 2", "Steam"]);
	let wait = worker.due(&worker.sources[0], now).unwrap() - now;
	assert!(wait <= hour && wait > hour - Duration::from_secs(60), "{wait:?}");

	missing_since(&mut worker, STALE_RETENTION);
	worker.scan_due(Instant::now());
	assert_eq!(published(&worker), ["Portal 2", "Steam"]);
	assert_eq!(worker.sources[0].status.scans, scans + 1);
	assert_eq!(
		worker.due(&worker.sources[0], Instant::now()),
		None,
		"nothing is left to expire"
	);

	std::fs::rename(&unmounted, &drive).unwrap();
	worker.poll();
	worker.scan_due(Instant::now());
	assert_eq!(published(&worker), ["Half-Life", "Portal 2", "Steam"]);
	assert_eq!(worker.due(&worker.sources[0], Instant::now()), None);
}

/// Without automatic refresh the list changes only at startup and on request.
#[test]
fn games_of_a_missing_drive_wait_for_a_rescan_without_auto_refresh() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let drive = directory.path().join("drive");
	steam_root(&root, &[&root, &drive]);
	install(&drive, 70, "Half-Life");
	let options = LibraryConfig {
		auto_refresh: false,
		..LibraryConfig::default()
	};
	let mut worker = worker(directory.path(), vec![steam(&root)], options);
	std::fs::rename(&drive, directory.path().join("drive-unmounted")).unwrap();
	worker.sources[0].forced = true;
	worker.scan_due(Instant::now());
	for unit in &mut worker.sources[0].units {
		unit.stale_since = unit.stale_since.map(|_| 1);
	}
	assert_eq!(worker.due(&worker.sources[0], Instant::now()), None);
	worker.scan_due(Instant::now());
	assert_eq!(published(&worker), ["Half-Life", "Steam"]);
	worker.sources[0].forced = true;
	worker.scan_due(Instant::now());
	assert_eq!(published(&worker), ["Steam"]);
}

/// A half-written library list fails the scan; the catalog stays as it was,
/// and the next write (or retry) brings the change in.
#[tokio::test]
async fn corrupt_metadata_never_erases_the_catalog_and_is_retried() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);

	let vdf = root.join("steamapps/libraryfolders.vdf");
	let complete = std::fs::read_to_string(&vdf).unwrap();
	std::fs::write(&vdf, &complete[..complete.len() / 2]).unwrap();
	let view = until(&library, "a failed scan", |view| {
		view.sources[0].health == SourceHealth::Failed && !view.scanning
	})
	.await;
	assert!(
		view.sources[0]
			.message
			.as_deref()
			.unwrap()
			.contains("library folder list")
	);
	assert_eq!(offered(&library), vec!["Portal 2", "Steam"]);

	// Steam finishes writing (the retry, not only the event, picks it up).
	install(&root, 400, "Portal");
	std::fs::write(&vdf, complete).unwrap();
	until_offered(&library, &["Steam", "Portal 2", "Portal"]).await;
	assert_eq!(library.view().sources[0].health, SourceHealth::Ok);
}

#[tokio::test]
async fn half_written_heroic_libraries_keep_their_games() {
	let directory = tempfile::tempdir().unwrap();
	let heroic = directory.path().join("heroic");
	std::fs::create_dir_all(heroic.join("store_cache")).unwrap();
	let library_file = heroic.join("store_cache/legendary_library.json");
	let game = |title: &str| {
		format!(
			r#"{{"library": [{{"app_name": "id", "title": "{title}", "runner": "legendary", "is_installed": true}}]}}"#
		)
	};
	std::fs::write(&library_file, game("Epic Game")).unwrap();
	let scanner = ApplicationScannerConfig::Heroic(HeroicApplicationScannerConfig {
		config_dir: heroic.clone(),
		command: vec![
			"heroic".into(),
			"heroic://launch?appName={app_name}&runner={runner}".into(),
		],
		pre_command: vec![],
		post_command: vec![],
		prep_command: vec![],
		stdout: None,
		stderr: None,
		launch_timeout_secs: 2,
		frame_limit: Default::default(),
		env: Default::default(),
		profile: None,
	});
	let library = start(directory.path(), vec![scanner], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let id = id_of(&library, "Epic Game");

	std::fs::write(&library_file, r#"{"library": [{"app_name": "id", "ti"#).unwrap();
	until(&library, "a partial scan", |view| {
		view.sources[0].health == SourceHealth::Failed && !view.scanning
	})
	.await;
	assert_eq!(offered(&library), vec!["Epic Game", "Steam"]);

	std::fs::write(&library_file, game("Epic Game: Renamed")).unwrap();
	until_offered(&library, &["Steam", "Epic Game: Renamed"]).await;
	assert_eq!(id_of(&library, "Epic Game: Renamed"), id);
}

/// Restarting (here: dropping the library while a rescan is queued) keeps
/// IDs, and a library unreadable at the next start is offered from the
/// retained results of the previous run.
#[tokio::test]
async fn a_restart_keeps_ids_and_retained_games() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let drive = directory.path().join("drive");
	steam_root(&root, &[&root, &drive]);
	install(&root, 1, "Hades");
	install(&drive, 2, "Hades");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let ids: Vec<(String, i32)> = library
		.catalog()
		.offered()
		.map(|entry| (entry.key.clone(), entry.id))
		.collect();
	library.rescan().unwrap();
	drop(library);

	std::fs::rename(&drive, directory.path().join("gone")).unwrap();
	let restarted = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(restarted.ready(WAIT).await);
	let again: Vec<(String, i32)> = restarted
		.catalog()
		.offered()
		.map(|entry| (entry.key.clone(), entry.id))
		.collect();
	assert_eq!(again, ids);
	assert!(matches!(
		restarted.catalog().find_key("steam:2").unwrap().state,
		EntryState::Stale { .. }
	));

	// A changed scanner configuration does not reuse retained results.
	let mut changed = steam_config(&root);
	changed.command.push("-silent".into());
	let reconfigured = start(
		directory.path(),
		vec![ApplicationScannerConfig::Steam(changed)],
		LibraryConfig::default(),
	);
	assert!(reconfigured.ready(WAIT).await);
	assert!(reconfigured.catalog().find_key("steam:2").is_none());
	assert_eq!(reconfigured.catalog().find_key("steam:1").unwrap().id, ids[1].1);
}

#[tokio::test]
async fn visibility_choices_apply_immediately_and_persist() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	install(&root, 400, "Portal");
	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let id = id_of(&library, "Portal");

	library.set_hidden("steam:400", true).await.unwrap();
	assert_eq!(offered(&library), vec!["Portal 2", "Steam"]);
	assert_eq!(library.catalog().find_key("steam:400").unwrap().id, id);
	assert_eq!(
		library.set_hidden("manual:0", true).await,
		Err(LibraryError::Invalid(
			"Manual applications are shown as configured; remove them in Settings instead.".into()
		))
	);
	assert!(matches!(
		library.set_hidden("steam:999", true).await,
		Err(LibraryError::NotFound(_))
	));
	drop(library);

	let restarted = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(restarted.ready(WAIT).await);
	assert_eq!(offered(&restarted), vec!["Portal 2", "Steam"]);
	restarted.set_hidden("steam:400", false).await.unwrap();
	assert_eq!(id_of(&restarted, "Portal"), id);
}

/// A visibility choice that cannot be saved is refused as a whole, also by the
/// next refresh, and the same request works once the disk has room again.
#[test]
fn a_choice_that_cannot_be_saved_changes_nothing_and_can_be_retried() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	install(&root, 400, "Portal");
	let path = paths(directory.path()).identity.unwrap();
	let mut worker = worker(directory.path(), vec![steam(&root)], LibraryConfig::default());
	let portal = HiddenApplication {
		key: "steam:400".into(),
		id: legacy_id("Portal"),
		title: "Portal".into(),
	};

	for from_a_backup in [false, true] {
		let request = |worker: &mut Worker| match from_a_backup {
			false => worker.set_hidden("steam:400", true),
			true => worker.restore_hidden(vec![portal.clone()]),
		};
		for (operation, errno, refresh) in [
			("write", libc::ENOSPC, false),
			("write", libc::ENOSPC, true),
			("file_sync", libc::EIO, true),
			("rename", libc::EIO, false),
		] {
			let before = std::fs::read(&path).unwrap();
			crate::durable::fail_next(operation, errno);
			assert!(
				matches!(request(&mut worker), Err(LibraryError::Failed(_))),
				"{operation}"
			);
			assert_eq!(published(&worker), ["Portal", "Portal 2", "Steam"], "{operation}");
			if refresh {
				worker.rebuild();
				assert_eq!(published(&worker), ["Portal", "Portal 2", "Steam"], "{operation}");
			}
			assert_eq!(std::fs::read(&path).unwrap(), before, "{operation}");

			assert_eq!(request(&mut worker), Ok(()), "{operation}");
			assert_eq!(published(&worker), ["Portal 2", "Steam"], "{operation}");
			assert!(IdentityStore::load(path.clone()).is_hidden("steam:400"), "{operation}");
			worker.set_hidden("steam:400", false).unwrap();
		}

		// Only syncing the directory failed: the new file is in place, so the
		// choice holds, in the catalog as after a restart.
		crate::durable::fail_next("dir_sync", libc::EIO);
		assert_eq!(request(&mut worker), Ok(()));
		assert_eq!(published(&worker), ["Portal 2", "Steam"]);
		assert!(IdentityStore::load(path.clone()).is_hidden("steam:400"));
		assert_eq!(worker.notice, None, "saved again, with success");
		worker.set_hidden("steam:400", false).unwrap();
	}
}

/// Choices in a file that this version does not write would be lost at the
/// next start, so they are refused.
#[test]
fn choices_are_refused_when_a_newer_version_wrote_the_file() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	install(&root, 400, "Portal");
	let path = paths(directory.path()).identity.unwrap();
	let text = "version = 99\n\n[[entry]]\nkey = \"steam:400\"\nid = 7\ntitle = \"Portal\"\nhidden = true\n";
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	std::fs::write(&path, text).unwrap();
	let mut worker = worker(directory.path(), vec![steam(&root)], LibraryConfig::default());

	for _ in 0..2 {
		for refused in [
			worker.set_hidden("steam:400", false),
			worker.set_hidden("steam:620", true),
			worker.restore_hidden(Vec::new()),
		] {
			assert!(matches!(refused, Err(LibraryError::Failed(_))), "{refused:?}");
		}
		worker.rebuild();
		assert_eq!(published(&worker), ["Portal 2", "Steam"]);
	}
	// What the file already says needs no write.
	assert_eq!(worker.set_hidden("steam:400", true), Ok(()));
	assert_eq!(worker.restore_hidden(worker.identity.hidden()), Ok(()));
	assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

/// Unrelated activity next to watched metadata does not scan; a burst of
/// relevant changes is scanned as one.
#[tokio::test]
async fn unrelated_activity_is_ignored_and_bursts_are_debounced() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	let timing = Timing {
		quiet: Duration::from_millis(300),
		max_delay: Duration::from_secs(5),
		min_interval: Duration::ZERO,
		retry: vec![],
	};
	let library = Library::start_with(
		manual(),
		vec![steam(&root)],
		Vec::new(),
		LibraryConfig::default(),
		paths(directory.path()),
		timing,
	);
	assert!(library.ready(WAIT).await);
	let scans = library.view().sources[0].scans;

	for index in 0..200 {
		std::fs::write(root.join(format!("steamapps/download_{index}.tmp")), "x").unwrap();
	}
	std::fs::create_dir_all(root.join("steamapps/shadercache/1")).unwrap();
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(library.view().sources[0].scans, scans, "no scan for unrelated files");

	for app_id in 1..=30 {
		install(&root, app_id, &format!("Game {app_id}"));
	}
	until(&library, "the burst", |view| {
		view.catalog.offered().count() == 31 && !view.scanning
	})
	.await;
	let burst_scans = library.view().sources[0].scans - scans;
	assert!(burst_scans <= 2, "{burst_scans} scans for one burst");
}

#[tokio::test]
async fn without_auto_refresh_only_a_rescan_updates_the_catalog() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	steam_root(&root, &[&root]);
	let options = LibraryConfig {
		auto_refresh: false,
		..LibraryConfig::default()
	};
	let library = start(directory.path(), vec![steam(&root)], options);
	assert!(library.ready(WAIT).await);
	install(&root, 620, "Portal 2");
	tokio::time::sleep(Duration::from_millis(800)).await;
	assert_eq!(offered(&library), vec!["Steam"]);
	assert!(!library.view().sources[0].watched);
	library.rescan().unwrap();
	until_offered(&library, &["Steam", "Portal 2"]).await;
}

/// The periodic check finds changes file notifications cannot report (here:
/// a library created after the last scan under a path that did not exist).
#[tokio::test]
async fn the_periodic_check_finds_libraries_that_appear_later() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let options = LibraryConfig {
		auto_refresh: true,
		poll_interval_secs: 1,
	};
	let library = start(directory.path(), vec![steam(&root)], options);
	assert!(library.ready(WAIT).await);
	assert_eq!(library.view().sources[0].health, SourceHealth::Failed);
	assert_eq!(offered(&library), vec!["Steam"]);

	steam_root(&root, &[&root]);
	install(&root, 620, "Portal 2");
	until_offered(&library, &["Steam", "Portal 2"]).await;
}

#[tokio::test]
async fn sources_without_scanners_publish_the_manual_catalog() {
	let directory = tempfile::tempdir().unwrap();
	let library = start(directory.path(), Vec::new(), LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	assert_eq!(offered(&library), vec!["Steam"]);
	assert!(!library.view().scanning);
}

/// Updates of Steam games follow the manifests in every library folder without
/// changing the catalog, and are only told as long as they are known.
#[tokio::test]
async fn updates_follow_the_manifests_of_every_library_folder() {
	use crate::app_scanner::updates::{GameUpdate, UpdateState};

	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().join("Steam");
	let disk = directory.path().join("disk");
	let other = disk.join("Library");
	steam_root(&root, &[&root, &other]);
	install(&root, 620, "Portal 2");
	install(&other, 400, "Portal");
	let manifest = other.join("steamapps/appmanifest_400.acf");
	let complete = std::fs::read_to_string(&manifest).unwrap();
	let write = |flags: u32, sizes: &str| {
		let text = complete.replace(
			"\"StateFlags\"\t\t\"4\"",
			&format!("\"StateFlags\"\t\t\"{flags}\"\n{sizes}"),
		);
		assert_ne!(text, complete);
		std::fs::write(&manifest, &text).unwrap();
		text
	};
	let waiting = write(6, "\"BytesToDownload\" \"70\"\n\"BytesDownloaded\" \"0\"");
	let manual = LibraryConfig {
		auto_refresh: false,
		..Default::default()
	};
	let still = start(&directory.path().join("still"), vec![steam(&root)], manual);
	assert!(still.ready(WAIT).await);
	assert!(still.view().updates.is_empty(), "nothing would take it back");

	let library = start(directory.path(), vec![steam(&root)], LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let update = |view: &LibraryView| view.updates.get("steam:400").copied();
	let expected = |state, done| {
		Some(GameUpdate {
			state,
			bytes_total: Some(70),
			bytes_done: Some(done),
		})
	};
	let view = library.view();
	assert_eq!(update(&view), expected(UpdateState::Waiting, 0));
	assert_eq!(view.updates.len(), 1);
	let generation = library.catalog().generation;

	write(1030, "\"BytesToDownload\" \"70\"\n\"BytesDownloaded\" \"30\"");
	let downloading = expected(UpdateState::Updating, 30);
	until(&library, "a download", |view| update(view) == downloading).await;
	// Steam has written only a part of it.
	for end in [0, 20, waiting.len() - 3] {
		std::fs::write(&manifest, &waiting[..end]).unwrap();
		until(&library, "a half-written manifest", |view| {
			update(view).is_none() && view.sources[0].health == SourceHealth::Partial
		})
		.await;
		std::fs::write(&manifest, &waiting).unwrap();
		until(&library, "the whole manifest", |view| update(view).is_some()).await;
	}
	std::fs::write(&manifest, &complete).unwrap();
	until(&library, "the end of the update", |view| view.updates.is_empty()).await;
	assert_eq!(library.catalog().generation, generation, "the games are the same");

	// Its disk is gone: the game is still offered, but nothing is known of it.
	std::fs::write(&manifest, &waiting).unwrap();
	until(&library, "another update", |view| update(view).is_some()).await;
	std::fs::rename(&disk, directory.path().join("unmounted")).unwrap();
	library.rescan().unwrap();
	until(&library, "a missing disk", |view| view.updates.is_empty()).await;
	assert_eq!(offered(&library), vec!["Portal", "Portal 2", "Steam"]);
}

/// The consoles of a library in a temporary folder, whose `home` stands for the home folder.
fn console(directory: &Path, id: &str) -> ConsoleFolders {
	ConsoleFolders {
		id: id.into(),
		host_home: directory.join("home"),
		home: directory.join("profiles").join(id),
		layers: None,
		shared: None,
		visible: None,
	}
}

#[tokio::test]
async fn a_console_has_its_own_steam_games_and_the_other_applications() {
	let directory = tempfile::tempdir().unwrap();
	let host = directory.path().join("home/.local/share/Steam");
	let desktop = directory.path().join("applications");
	std::fs::create_dir_all(&desktop).unwrap();
	let shortcut = |file: &str, name: &str, exec: &str| {
		let text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n");
		std::fs::write(desktop.join(file), text).unwrap();
	};
	shortcut("editor.desktop", "Editor", "/bin/true");
	shortcut(
		"lantern.desktop",
		"Lantern on the desktop",
		"steam steam://rungameid/7001",
	);
	steam_root(&host, &[&host]);
	install(&host, 7001, "Lantern and Tide");
	install(&host, 7002, "Only Here");
	install(&host, 7003, "In a Console of Its Own");
	let cover = host.join("appcache/librarycache/7001/library_600x900.jpg");
	std::fs::create_dir_all(cover.parent().unwrap()).unwrap();
	std::fs::write(&cover, "jpg").unwrap();
	let scanners = vec![
		steam(&host),
		toml::from_str(&format!(
			"type = \"desktop\"\ndirectories = [{:?}]\ninclude_terminal = false\nresolve_icons = false\n",
			desktop.display().to_string()
		))
		.unwrap(),
	];
	let own_console: ApplicationOverride = toml::from_str("key = 'steam:7003'\nconsole = 'sam'").unwrap();
	let library = Library::start_with(
		manual(),
		scanners,
		vec![own_console],
		LibraryConfig::default(),
		paths(directory.path()),
		fast(),
	);
	assert!(library.ready(WAIT).await);
	let before = library.catalog();
	let record = directory.path().join("state/library.toml");
	let ids = std::fs::read(&record).unwrap();

	let alex = console(directory.path(), "alex");
	let new = library.console(alex.clone()).await;
	assert_eq!(titles(&new.catalog), ["Editor", "In a Console of Its Own", "Steam"]);
	assert_eq!(std::fs::read(&record).unwrap(), ids, "nothing new to record");

	let steam = alex.home.join(".local/share/Steam");
	std::fs::create_dir_all(steam.join("steamapps")).unwrap();
	// The list in the console names the folder by the path of the host's.
	std::fs::copy(
		host.join("steamapps/libraryfolders.vdf"),
		steam.join("steamapps/libraryfolders.vdf"),
	)
	.unwrap();
	install(&steam, 7001, "Lantern and Tide");
	install(&steam, 7004, "Own Game");
	shortcuts(&steam, "1", &[(0xf123_4567, "Own Shortcut")]);
	let found = library.console(alex.clone()).await.catalog;
	let expected = [
		"Editor",
		"In a Console of Its Own",
		"Lantern and Tide",
		"Own Game",
		"Own Shortcut",
		"Steam",
	];
	assert_eq!(titles(&found), expected);
	assert_eq!(titles(&library.last_of_console("alex").unwrap().catalog), expected);
	for entry in before.offered().filter(|entry| found.find_key(&entry.key).is_some()) {
		assert_eq!(found.find(entry.id).map(|found| &found.key), Some(&entry.key));
	}
	let lantern = found.find_key("steam:7001").unwrap();
	assert_eq!(lantern.artwork, [cover], "until its Steam has art");
	assert_eq!(lantern.application.profile, None, "the client says where it runs");

	// Another console has the same IDs, also for what is not installed here, and so has this one
	// after a restart.
	let sam = console(directory.path(), "sam");
	let sams = sam.home.join(".local/share/Steam");
	std::fs::create_dir_all(sams.join("steamapps")).unwrap();
	install(&sams, 7004, "Own Game");
	let id = found.find_key("steam:7004").unwrap().id;
	assert_eq!(
		library
			.console(sam.clone())
			.await
			.catalog
			.find_key("steam:7004")
			.unwrap()
			.id,
		id
	);
	let unchanged = library.console(alex.clone()).await.catalog;
	assert!(Arc::ptr_eq(&unchanged, &found), "nothing is read again");
	assert!(
		Arc::ptr_eq(&library.catalog(), &before),
		"the host's catalog is as it was"
	);
	assert_eq!(library.view().sources.len(), 2);
	drop(library);
	let restarted = start(directory.path(), vec![self::steam(&host)], LibraryConfig::default());
	assert!(restarted.ready(WAIT).await);
	assert_eq!(
		restarted.console(sam).await.catalog.find_key("steam:7004").unwrap().id,
		id
	);

	// Steam is writing a manifest: the game stays.
	std::fs::write(steam.join("steamapps/appmanifest_7004.acf"), "\"AppState\"\n{").unwrap();
	let known = restarted.console(alex.clone()).await.catalog;
	assert!(known.find_key("steam:7004").is_none(), "never seen by this run");
	install(&steam, 7004, "Own Game");
	assert!(
		restarted
			.console(alex.clone())
			.await
			.catalog
			.find_key("steam:7004")
			.is_some()
	);
	std::fs::write(steam.join("steamapps/appmanifest_7004.acf"), "\"AppState\"\n{").unwrap();
	assert!(
		restarted
			.console(alex.clone())
			.await
			.catalog
			.find_key("steam:7004")
			.is_some()
	);
	std::fs::remove_file(steam.join("steamapps/appmanifest_7004.acf")).unwrap();
	assert!(restarted.console(alex).await.catalog.find_key("steam:7004").is_none());
}

/// A scanner may list the games of a console for every client. They run in that console, but not
/// for the client of another one that has the game itself.
#[tokio::test]
async fn a_clients_own_console_comes_before_a_scanners() {
	let directory = tempfile::tempdir().unwrap();
	let host = directory.path().join("Steam");
	let family = directory.path().join("profiles/family/.local/share/Steam");
	steam_root(&host, &[&host]);
	std::fs::create_dir_all(family.join("steamapps")).unwrap();
	let state = directory.path().join("state.toml");
	std::fs::write(&state, "[consoles.family]\nview = 'short'\n").unwrap();
	install(&family, 7001, "Shared Game");
	install(&family, 7002, "Family's Game");
	let of_family = ApplicationScannerConfig::Steam(crate::app_scanner::steam::SteamApplicationScannerConfig {
		// In the console, its home folder has the path of the host's.
		profile: Some("family".into()),
		..steam_config(&dirs::home_dir().unwrap().join(".local/share/Steam"))
	});
	let library = Library::start_with(
		manual(),
		vec![of_family, steam(&host)],
		Vec::new(),
		LibraryConfig::default(),
		LibraryPaths {
			consoles: Some(ConsoleFiles {
				state,
				config: Default::default(),
			}),
			..paths(directory.path())
		},
		fast(),
	);
	assert!(library.ready(WAIT).await);
	let alex = console(directory.path(), "alex");
	let steam = alex.home.join(".local/share/Steam");
	std::fs::create_dir_all(steam.join("steamapps")).unwrap();
	install(&steam, 7001, "Shared Game");
	let found = library.console(alex).await.catalog;
	let runs_in = |key: &str| found.find_key(key).unwrap().application.profile.as_deref();
	assert_eq!(titles(&found), ["Family's Game", "Shared Game", "Steam"]);
	assert_eq!((runs_in("steam:7001"), runs_in("steam:7002")), (None, Some("family")));
	assert_eq!(id_of(&library, "Shared Game"), found.find_key("steam:7001").unwrap().id);
}

#[tokio::test]
async fn games_of_two_steams_in_a_console_start_with_their_own_command() {
	let directory = tempfile::tempdir().unwrap();
	let alex = console(directory.path(), "alex");
	let mut scanners = Vec::new();
	for (id, folder, command) in [
		(7001, ".local/share/Steam", "steam"),
		(7002, ".var/app/com.valvesoftware.Steam/.local/share/Steam", "flatpak"),
	] {
		let host = alex.host_home.join(folder);
		steam_root(&host, &[&host]);
		let own = alex.home.join(folder);
		std::fs::create_dir_all(own.join("steamapps")).unwrap();
		let list = "steamapps/libraryfolders.vdf";
		std::fs::copy(host.join(list), own.join(list)).unwrap();
		install(&own, id, &format!("A {command} game"));
		scanners.push(ApplicationScannerConfig::Steam(
			crate::app_scanner::steam::SteamApplicationScannerConfig {
				command: vec![command.into(), "{game_id}".into()],
				..steam_config(&host)
			},
		));
	}
	let library = start(directory.path(), scanners, LibraryConfig::default());
	assert!(library.ready(WAIT).await);
	let found = library.console(alex).await.catalog;
	let command = |key: &str| found.find_key(key).unwrap().application.command.clone();
	assert_eq!(command("steam:7001"), ["steam", "7001"]);
	assert_eq!(command("steam:7002"), ["flatpak", "7002"]);
	assert_eq!(titles(&found), ["A flatpak game", "A steam game", "Steam"]);
}

/// Without a worker to ask, a console's client gets everything but the host's Steam games.
#[tokio::test]
async fn an_unread_console_offers_none_of_the_hosts_games() {
	let directory = tempfile::tempdir().unwrap();
	let library = Library::fixed(&manual());
	let found = library.console(console(directory.path(), "alex")).await;
	assert_eq!(titles(&found.catalog), ["Steam"]);
	assert!(library.last_of_console("alex").is_none());
}
