//! The sync of a profile with a shared library of its own making. The tests with real layers need
//! a kernel that lets a user mount them: `MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core
//! sync_tests -- --ignored`.

use std::os::unix::fs::symlink;

use moonshine_management::dto::SharedGames;

use super::libraries::SharedLibrary;
use super::steam_files::new_library_list;
use super::sync::{ProfileFolders, SyncError, Synced};
use super::*;
use crate::sandbox::layers::{LayerMount, run_in};

const STEAM: &str = ".local/share/Steam";
const RACER: u32 = 10;
const KITCHEN: u32 = 20;

/// The host's Steam, and one profile.
struct Pc {
	root: tempfile::TempDir,
	profile: ProfileFolders,
	library: PathBuf,
}

/// The text of a manifest. A build has one part with the same number.
fn manifest(id: u32, folder: &str, build: u64, flags: u64) -> String {
	format!(
		"\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{folder}\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"installdir\"\t\t\"{folder}\"\n\t\"SizeOnDisk\"\t\t\"12\"\n\t\"buildid\"\t\t\"{build}\"\n\t\"InstalledDepots\"\n\t{{\n\t\t\"{id}1\"\n\t\t{{\n\t\t\t\"manifest\"\t\t\"{build}\"\n\t\t\t\"size\"\t\t\"12\"\n\t\t}}\n\t}}\n}}\n"
	)
}

/// The time that a file gets may be some milliseconds behind the clock.
fn tick() {
	std::thread::sleep(std::time::Duration::from_millis(20));
}

fn at(path: &Path) -> files::Spot {
	files::Spot::at(path).unwrap().unwrap()
}

fn write(path: &Path, content: &str) {
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	std::fs::write(path, content).unwrap();
}

/// Every file below `root` with its content, but for the folders that only the kernel uses.
fn files(root: &Path) -> BTreeMap<String, String> {
	walkdir::WalkDir::new(root)
		.into_iter()
		.filter_entry(|entry| entry.file_name() != "work")
		.map(Result::unwrap)
		.filter(|entry| !entry.file_type().is_dir())
		.map(|entry| {
			let path = entry.path().strip_prefix(root).unwrap().to_str().unwrap().to_string();
			let content = match std::fs::read_link(entry.path()) {
				Ok(target) => format!("-> {}", target.display()),
				Err(_) if entry.file_type().is_file() => std::fs::read_to_string(entry.path()).unwrap(),
				Err(_) => "deleted".into(),
			};
			(path, content)
		})
		.collect()
}

fn pairs(files: &[(&str, &str)]) -> BTreeMap<String, String> {
	files
		.iter()
		.map(|(path, content)| (path.to_string(), content.to_string()))
		.collect()
}

impl Drop for Pc {
	/// The kernel leaves a folder that the temporary folder's own clean-up cannot delete.
	fn drop(&mut self) {
		let data = crate::untrusted::Folder::open(self.root.path());
		let _ = data.and_then(|root| root.remove_all(std::ffi::OsStr::new("data")));
	}
}

impl Pc {
	fn new() -> Self {
		Self::with_library(&format!("host/{STEAM}"))
	}

	fn with_library(library: &str) -> Self {
		let root = tempfile::tempdir().unwrap();
		let path = root.path().canonicalize().unwrap();
		let pc = Self {
			profile: ProfileFolders {
				home: path.join("data/profiles/alex"),
				layers: path.join("data/profile-layers/alex/layers"),
				record: path.join("data/profile-layers/alex/shared.toml"),
				host_home: path.join("host"),
			},
			library: path.join(library),
			root,
		};
		pc.install(RACER, "Meadow Racer", 1, &[("game", "v1"), ("data/level", "level 1")]);
		pc.install(100, "Proton 1.0", 1, &[("toolmanifest.vdf", ""), ("proton", "v1")]);
		pc
	}

	/// Install a game in the shared library, or another build of it.
	fn install(&self, id: u32, folder: &str, build: u64, files: &[(&str, &str)]) {
		tick();
		let place = self.shared(folder);
		let _ = std::fs::remove_dir_all(&place);
		std::fs::create_dir_all(&place).unwrap();
		for (name, content) in files {
			write(&place.join(name), content);
		}
		let path = self.library.join(format!("steamapps/appmanifest_{id}.acf"));
		write(&path, &manifest(id, folder, build, 4));
	}

	/// What Steam does when it updates a game: only the files that changed are written.
	fn update(&self, id: u32, folder: &str, build: u64, files: &[(&str, &str)]) {
		tick();
		for (name, content) in files {
			let path = self.shared(folder).join(name);
			write(&path, content);
			let written = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000 + build);
			let file = std::fs::File::options().write(true).open(path).unwrap();
			file.set_modified(written).unwrap();
		}
		let path = self.library.join(format!("steamapps/appmanifest_{id}.acf"));
		write(&path, &manifest(id, folder, build, 4));
	}

	fn uninstall(&self, id: u32, folder: &str) {
		std::fs::remove_dir_all(self.shared(folder)).unwrap();
		std::fs::remove_file(self.library.join(format!("steamapps/appmanifest_{id}.acf"))).unwrap();
	}

	fn shared(&self, folder: &str) -> PathBuf {
		self.library.join("steamapps/common").join(folder)
	}

	/// In the profile's library at the same place as the shared one in the host's home.
	fn own(&self, path: &str) -> PathBuf {
		self.profile.home.join(STEAM).join("steamapps").join(path)
	}

	fn own_files(&self, folder: &str) -> BTreeMap<String, String> {
		files(&self.own("common").join(folder))
	}

	/// The build that the profile's Steam knows.
	fn build(&self, id: u32) -> Option<u64> {
		let apps = libraries::apps(&self.profile.home.join(STEAM))?;
		Some(apps.get(&id)?.as_ref().unwrap().version.build)
	}

	/// What the profile's Steam does when it updates a game itself.
	fn set_build(&self, id: u32, folder: &str, build: u64) {
		write(
			&self.own(&format!("appmanifest_{id}.acf")),
			&manifest(id, folder, build, 4),
		);
	}

	fn libraries(&self) -> Vec<SharedLibrary> {
		let config = ProfilesConfig {
			shared_libraries: SharedLibraries::Folders(vec![self.library.clone()]),
			..Default::default()
		};
		libraries::shared(&config, &self.profile.host_home).unwrap()
	}

	fn try_sync(&self, games: &SharedGames) -> Result<Synced, SyncError> {
		let before = files(&self.library);
		let synced = self.profile.sync(Some(self.libraries()), games);
		assert_eq!(files(&self.library), before, "the shared library is only read");
		synced
	}

	fn sync(&self, games: &SharedGames) -> Synced {
		self.try_sync(games).unwrap()
	}

	fn drop_copies(&self) -> u64 {
		let before = files(&self.library);
		let freed = self
			.profile
			.drop_copies(self.libraries(), &SharedGames::All, &|| false)
			.unwrap()
			.unwrap();
		assert_eq!(files(&self.library), before);
		freed
	}

	/// Run a script in the profile's games, as its Steam and games see them.
	fn play(&self, script: &str) -> String {
		let synced = self.sync(&SharedGames::All);
		self.profile.begin().unwrap();
		self.play_in(&synced.layers[0], script)
	}

	fn play_in(&self, layer: &LayerMount, script: &str) -> String {
		let before = files(&self.library);
		let output = run_in(layer, script).unwrap();
		let error = String::from_utf8_lossy(&output.stderr);
		assert!(output.status.success(), "{script}: {error}");
		assert_eq!(files(&self.library), before, "{script}");
		String::from_utf8(output.stdout).unwrap()
	}
}

fn require_layers() {
	assert!(
		std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some(),
		"set MOONSHINE_TEST_SANDBOX=1"
	);
}

#[test]
fn a_profile_gets_the_games_and_what_they_need() {
	let pc = Pc::new();
	pc.install(KITCHEN, "Star Kitchen", 3, &[("game", "v3")]);
	let synced = pc.sync(&SharedGames::Only(vec![RACER]));
	assert_eq!(
		(pc.build(RACER), pc.build(100), pc.build(KITCHEN)),
		(Some(1), Some(1), None)
	);
	assert!(pc.own_files("").is_empty(), "no game is copied");
	let own = std::fs::read(pc.own("appmanifest_10.acf")).unwrap();
	assert_eq!(
		own,
		std::fs::read(pc.library.join("steamapps/appmanifest_10.acf")).unwrap()
	);
	let list = std::fs::read_to_string(pc.own("libraryfolders.vdf")).unwrap();
	assert_eq!(list, new_library_list(pc.library.to_str().unwrap()));

	// The application sees the shared games, with the profile's changes on top, at their path.
	let expected = LayerMount {
		shared: pc.library.join("steamapps/common"),
		own: pc.own("common"),
		work: synced.layers[0].work.clone(),
		at: pc.library.join("steamapps/common"),
	};
	assert_eq!(synced.layers, [expected]);
	assert!(synced.emptied.is_empty() && synced.libraries.is_empty());
	assert!(synced.layers[0].work.starts_with(&pc.profile.layers));
}

/// Row by row, what a sync does to a game that the profile has.
#[test]
fn the_newer_installation_wins_unless_the_profile_is_ahead() {
	let version = |build: u64, depots: &str| libraries::Version {
		build,
		depots: depots.into(),
	};
	use super::sync::{Decision, decide};
	let (one, two) = (version(1, "a"), version(2, "b"));
	for (shared, mine, given, expected) in [
		// The profile does not have the game.
		(&one, None, None, Decision::Take),
		(&one, None, Some(&one), Decision::Take),
		(&one, Some(&one), None, Decision::Same),
		(&one, Some(&one), Some(&two), Decision::Same),
		// The shared library is ahead.
		(&two, Some(&one), Some(&one), Decision::Take),
		(&two, Some(&one), None, Decision::Take),
		// The profile updated it first.
		(&one, Some(&two), Some(&one), Decision::Leave),
		(&one, Some(&two), None, Decision::Leave),
		// The host went back to an older version, and the profile did not change it.
		(&one, Some(&two), Some(&two), Decision::Take),
		// The host added a DLC, or the profile did.
		(&version(1, "a+"), Some(&one), Some(&one), Decision::Take),
		(&one, Some(&version(1, "a+")), Some(&one), Decision::Leave),
	] {
		assert_eq!(decide(shared, mine, given), expected, "{shared:?} {mine:?} {given:?}");
	}
}

#[test]
fn a_second_sync_does_nothing() {
	let pc = Pc::new();
	assert!(pc.sync(&SharedGames::All).changed);
	let data = pc.root.path().join("data");
	let times = || {
		let entries = walkdir::WalkDir::new(&data).into_iter().map(Result::unwrap);
		entries
			.map(|entry| {
				(
					entry.path().to_path_buf(),
					entry.metadata().unwrap().modified().unwrap(),
				)
			})
			.collect::<Vec<_>>()
	};
	let before = times();
	let again = pc.sync(&SharedGames::All);
	assert!(!again.changed);
	assert_eq!(again.given.len(), 2);
	assert_eq!(times(), before);
	// Something else to go by, and it looks again.
	assert!(pc.sync(&SharedGames::Only(vec![RACER])).changed);
	pc.install(KITCHEN, "Star Kitchen", 3, &[]);
	assert!(pc.sync(&SharedGames::Only(vec![RACER])).changed);
	std::fs::remove_file(pc.own("appmanifest_10.acf")).unwrap();
	assert!(pc.sync(&SharedGames::Only(vec![RACER])).changed);
	assert_eq!(pc.build(RACER), Some(1));
}

#[test]
fn a_new_build_replaces_copies_and_keeps_what_the_game_wrote() {
	let pc = Pc::new();
	pc.sync(&SharedGames::All);
	let own = pc.own("common/Meadow Racer");
	write(&own.join("game"), "patched");
	write(&own.join("data/level"), "level 1");
	write(&own.join("saves/slot1"), "gold: 7");
	let prefix = pc.own("compatdata/10/pfx/save");
	write(&prefix, "x");
	pc.install(RACER, "Meadow Racer", 2, &[("game", "v2"), ("data/level", "level 2")]);
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), Some(2));
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("saves/slot1", "gold: 7")]));
	assert!(prefix.exists());
}

#[test]
fn a_game_that_the_profile_updated_first_is_left_alone() {
	let pc = Pc::new();
	pc.sync(&SharedGames::All);
	write(&pc.own("common/Meadow Racer/game"), "v2");
	pc.set_build(RACER, "Meadow Racer", 2);
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), Some(2));
	assert_eq!(pc.drop_copies(), 0);
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("game", "v2")]));

	// The shared library catches up: the space comes back.
	pc.install(RACER, "Meadow Racer", 2, &[("game", "v2"), ("data/level", "level 2")]);
	pc.sync(&SharedGames::All);
	assert!(pc.drop_copies() > 0);
	assert!(!pc.own("common/Meadow Racer").exists());
	// From here on the profile has the shared installation again.
	pc.install(RACER, "Meadow Racer", 3, &[("game", "v3")]);
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), Some(3));
}

#[test]
fn a_game_goes_with_the_shared_one_and_its_saves_stay() {
	let pc = Pc::new();
	pc.install(KITCHEN, "Star Kitchen", 3, &[("game", "v3")]);
	pc.sync(&SharedGames::All);
	// One that the profile installed itself is its own.
	pc.set_build(30, "Quiet Harbor", 5);
	write(&pc.own("common/Quiet Harbor/game"), "own");
	for folder in ["Meadow Racer", "Star Kitchen"] {
		write(&pc.own("common").join(folder).join("save"), "7");
	}
	write(&pc.own("common/Star Kitchen/game"), "changed");
	write(&pc.own("compatdata/10/save"), "x");
	pc.uninstall(RACER, "Meadow Racer");
	// The operator takes another one off the profile's list.
	pc.sync(&SharedGames::Only(vec![RACER]));
	assert_eq!(
		(pc.build(RACER), pc.build(KITCHEN), pc.build(30)),
		(None, None, Some(5))
	);
	assert_eq!(pc.build(100), Some(1));
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("save", "7")]));
	// The shared file did not change, so this one is the player's.
	let own = pairs(&[("game", "changed"), ("save", "7")]);
	assert_eq!(pc.own_files("Star Kitchen"), own);
	assert!(pc.own("compatdata/10/save").exists());

	// Without shared games, only the profile's own are left, and the saves of the others.
	let synced = pc.sync(&SharedGames::None);
	assert!(synced.layers.is_empty() && synced.libraries.is_empty() && synced.given.is_empty());
	assert_eq!((pc.build(30), pc.build(100)), (Some(5), None));
	// A reset still knows whose these are.
	let common = Path::new(STEAM).join("steamapps/common");
	let games = pc.profile.games().home;
	let goes: Vec<_> = games
		.iter()
		.filter(|(_, fate)| **fate == Fate::Goes)
		.map(|(path, _)| path.clone())
		.collect();
	assert_eq!(goes, [common.join("Meadow Racer"), common.join("Star Kitchen")]);
}

/// A sandbox profile from before 0.27 may have the same games in full.
#[test]
fn a_profile_that_had_the_games_itself_gives_the_space_back() {
	let pc = Pc::new();
	pc.install(KITCHEN, "Star Kitchen", 3, &[("game", "v3"), ("old file", "x")]);
	for (name, content) in [("game", "v1"), ("data/level", "level 1"), ("data/mine", "track")] {
		write(&pc.own("common/Meadow Racer").join(name), content);
	}
	pc.set_build(RACER, "Meadow Racer", 1);
	write(&pc.own("common/Star Kitchen/game"), "version four");
	pc.set_build(KITCHEN, "Star Kitchen", 4);
	pc.sync(&SharedGames::All);
	pc.drop_copies();
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("data/mine", "track")]));
	// The newer one is complete without the shared files, which must not mix with it.
	assert_eq!(pc.own_files("Star Kitchen"), pairs(&[("game", "version four")]));
	let mut value = [0; 1];
	let opaque = rustix::fs::lgetxattr(pc.own("common/Star Kitchen"), "user.overlay.opaque", &mut value);
	assert_eq!((opaque, value), (Ok(1), *b"y"));
}

#[test]
fn a_disk_that_is_not_connected_changes_nothing() {
	let pc = Pc::with_library("disk/Games");
	pc.sync(&SharedGames::All);
	let own = || files(&pc.root.path().join("data"));
	let before = own();
	let away = pc.root.path().join("away");
	std::fs::rename(pc.library.parent().unwrap(), &away).unwrap();
	let synced = pc.profile.sync(Some(pc.libraries()), &SharedGames::All).unwrap();
	assert!(synced.layers.is_empty() && synced.libraries.is_empty());
	let without_record = |mut files: BTreeMap<String, String>| {
		files.remove("profile-layers/alex/shared.toml");
		files
	};
	assert_eq!(without_record(own()), without_record(before));
	std::fs::rename(&away, pc.library.parent().unwrap()).unwrap();
	assert_eq!(pc.sync(&SharedGames::All).layers.len(), 1);
	// The same goes for a list of libraries that cannot be read.
	assert_eq!(pc.profile.sync(None, &SharedGames::All).unwrap().layers.len(), 1);
}

#[test]
fn a_library_outside_the_home_has_the_profiles_own_files_in_its_layers() {
	let pc = Pc::with_library("disk/Games");
	let synced = pc.sync(&SharedGames::All);
	let own = synced.libraries[0].own.join("steamapps");
	assert!(own.starts_with(&pc.profile.layers) && synced.emptied.is_empty());
	assert!(own.join("appmanifest_10.acf").is_file());
	assert_eq!(synced.libraries[0].at, pc.library);
	assert_eq!(
		(&synced.layers[0].own, &synced.layers[0].at),
		(&own.join("common"), &pc.library.join("steamapps/common"))
	);
	// Steam learns about the library, and forgets it when it is not shared any more.
	let steam = pc.profile.home.join(STEAM);
	let paths = || {
		let steam = steamlocate::SteamDir::from_dir(&steam).unwrap();
		steam.library_paths().unwrap()
	};
	let host_steam = pc.profile.host_home.join(STEAM);
	assert_eq!(paths(), [host_steam.clone(), pc.library.clone()]);
	pc.profile.sync(Some(Vec::new()), &SharedGames::All).unwrap();
	assert_eq!(paths(), [host_steam]);
	assert!(!own.join("appmanifest_10.acf").exists());
}

#[test]
fn custom_proton_versions_come_with_the_games() {
	let pc = Pc::new();
	let tool = |root: &Path, version: &str| {
		for name in ["compatibilitytool.vdf", "toolmanifest.vdf"] {
			write(&root.join("compatibilitytools.d/Proton-X").join(name), "{}");
		}
		write(&root.join("compatibilitytools.d/Proton-X/version"), version);
	};
	tool(&pc.library, "1");
	let layer = pc.sync(&SharedGames::All).layers[1].clone();
	let own = pc.profile.home.join(STEAM).join("compatibilitytools.d");
	assert_eq!(
		(&layer.own, &layer.at),
		(&own, &pc.library.join("compatibilitytools.d"))
	);
	write(&own.join("Proton-X/dist.lock"), "");
	write(&own.join("Proton-X/version"), "1");
	pc.sync(&SharedGames::All);
	assert!(own.join("Proton-X/version").exists());
	tool(&pc.library, "2");
	pc.sync(&SharedGames::All);
	assert!(!own.join("Proton-X/version").exists());
	// One that the person installed with the same name is not mixed with it.
	std::fs::remove_file(&pc.profile.record).unwrap();
	tool(&pc.profile.home.join(STEAM), "3");
	pc.sync(&SharedGames::All);
	assert_eq!(std::fs::read_to_string(own.join("Proton-X/version")).unwrap(), "3");
}

/// A game with a Linux version whose Windows files are in the shared library, because the PC's Steam
/// is told to run it with Proton.
#[test]
fn the_profiles_steam_runs_a_shared_game_as_the_pcs_does() {
	let pc = Pc::new();
	pc.install(KITCHEN, "Star Kitchen", 3, &[("game", "v3")]);
	let config = |tool: &str| {
		let choice = |app, tool| format!("\"{app}\" {{ \"name\" \"{tool}\" \"config\" \"\" \"priority\" \"250\" }}");
		format!(
			"\"InstallConfigStore\" {{ \"Software\" {{ \"Valve\" {{ \"Steam\" {{ \"CompatToolMapping\" {{ {} {} }} }} }} }} }}",
			choice(RACER, tool),
			choice(KITCHEN, "proton_9")
		)
	};
	let theirs = pc.library.join("config/config.vdf");
	let mine = pc.profile.home.join(STEAM).join("config/config.vdf");
	write(&theirs, &config("proton_9"));
	// Before the profile's Steam starts for the first time, and only for the games that it has.
	pc.sync(&SharedGames::Only(vec![RACER]));
	let first = std::fs::read_to_string(&mine).unwrap();
	assert!(first.contains("\"10\"") && first.contains("\"proton_9\""), "{first}");
	assert!(!first.contains("\"20\""), "{first}");
	assert!(
		!pc.sync(&SharedGames::Only(vec![RACER])).changed,
		"nothing is left to do"
	);

	// Another choice on the PC changes no manifest.
	write(&theirs, &config("proton_experimental"));
	pc.sync(&SharedGames::Only(vec![RACER]));
	let second = std::fs::read_to_string(&mine).unwrap();
	assert_eq!(second, first.replace("proton_9", "proton_experimental"));

	// Without the game its choice goes.
	pc.sync(&SharedGames::None);
	assert!(!std::fs::read_to_string(&mine).unwrap().contains("proton"));

	// A link in the place of the file is not followed, and keeps nobody from playing.
	let victim = pc.root.path().join("victim");
	write(&victim, "Sam's");
	std::fs::remove_file(&mine).unwrap();
	symlink(&victim, &mine).unwrap();
	pc.sync(&SharedGames::All);
	assert_eq!(std::fs::read_to_string(&victim).unwrap(), "Sam's");
	assert!(mine.is_symlink());
}

#[test]
fn a_game_that_steam_is_working_on_waits() {
	let pc = Pc::new();
	pc.sync(&SharedGames::All);
	let path = pc.library.join("steamapps/appmanifest_10.acf");
	// The files are being replaced, or the manifest is half written.
	std::fs::write(&path, manifest(RACER, "Meadow Racer", 1, 4 | 1 << 22)).unwrap();
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), Some(1));
	std::fs::write(&path, "\"AppState\"\n{").unwrap();
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), Some(1));
	// An update that waits is the host's.
	std::fs::write(&path, manifest(RACER, "Meadow Racer", 2, 6)).unwrap();
	pc.sync(&SharedGames::All);
	let own = std::fs::read_to_string(pc.own("appmanifest_10.acf")).unwrap();
	assert_eq!(own, manifest(RACER, "Meadow Racer", 2, 4));
}

#[test]
fn folders_that_are_not_the_profiles_are_refused() {
	let pc = Pc::new();
	std::fs::create_dir_all(pc.own("")).unwrap();
	symlink(pc.library.join("steamapps/common"), pc.own("common")).unwrap();
	assert!(matches!(pc.try_sync(&SharedGames::All), Err(SyncError::Linked(_))));

	// The application list may follow this one, but nothing is changed through it.
	let pc = Pc::new();
	std::fs::create_dir_all(pc.profile.home.join(STEAM)).unwrap();
	symlink(
		pc.library.join("steamapps"),
		pc.profile.home.join(STEAM).join("steamapps"),
	)
	.unwrap();
	assert!(matches!(pc.try_sync(&SharedGames::All), Err(SyncError::Linked(_))));
	assert!(pc.profile.games().home.is_empty());

	// Another profile's games as the shared library.
	let mut pc = Pc::new();
	pc.library = pc.profile.home.join(STEAM);
	pc.install(RACER, "Meadow Racer", 1, &[("game", "v1")]);
	pc.profile.host_home = pc.profile.home.clone();
	assert!(matches!(pc.try_sync(&SharedGames::All), Err(SyncError::Nested { .. })));
}

#[test]
fn a_changed_shared_game_is_named_while_the_profile_is_on() {
	let pc = Pc::new();
	let given = pc.sync(&SharedGames::All).given;
	let replaced = || {
		let names = pc.profile.replaced(pc.libraries(), &given);
		names.into_values().collect::<Vec<_>>()
	};
	assert_eq!(replaced(), Vec::<String>::new());
	pc.install(RACER, "Meadow Racer", 2, &[]);
	assert_eq!(replaced(), ["Meadow Racer"]);
	pc.uninstall(RACER, "Meadow Racer");
	assert_eq!(replaced(), ["Meadow Racer"]);
}

/// Everything that Steam and a game do in a library, on real layers, and what a sync makes of it
/// in each case.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_layer_is_cleaned_by_the_rules() {
	require_layers();
	const CHANGES: &str = "cd 'Meadow Racer' && echo mine > game && rm data/level && rm -r extras && mkdir extras \
	                       && echo new > extras/new && mv logo logo.bak && mkdir saves && echo 7 > saves/slot1 \
	                       && touch same";
	const VIEW: &str = "cd 'Meadow Racer' && find . -type f | LC_ALL=C sort | xargs grep -H .";
	let game = |version: &'static str| {
		[
			("game", version),
			("data/level", "level"),
			("extras/a", "a"),
			("extras/b", "b"),
			("logo", "logo"),
			("same", "same"),
		]
	};
	let pc = Pc::new();
	pc.install(RACER, "Meadow Racer", 1, &game("v1"));
	pc.play(CHANGES);
	let mine = "./extras/new:new\n./game:mine\n./logo.bak:logo\n./same:same\n./saves/slot1:7\n";
	assert_eq!(pc.play(VIEW), mine);

	// The same build: the profile sees no difference, and only the copy goes.
	assert_eq!(pc.play("cat 'Meadow Racer/same'"), "same");
	assert!(pc.own("common/Meadow Racer/same").exists());
	pc.drop_copies();
	assert!(!pc.own("common/Meadow Racer/same").exists());
	assert_eq!(pc.play(VIEW), mine);
	pc.drop_copies();
	assert_eq!(pc.play(VIEW), mine);

	// A newer build: all of it shows, and what only the profile has stays.
	pc.install(RACER, "Meadow Racer", 2, &game("v2"));
	let all = "./data/level:level\n./extras/a:a\n./extras/b:b\n./extras/new:new\n./game:v2\n./logo:logo\n\
	           ./logo.bak:logo\n./same:same\n./saves/slot1:7\n";
	assert_eq!(pc.play(VIEW), all);
	assert_eq!(
		pc.own_files("Meadow Racer"),
		pairs(&[("extras/new", "new\n"), ("logo.bak", "logo"), ("saves/slot1", "7\n")])
	);

	// The profile's Steam is ahead: nothing changes.
	pc.play("cd 'Meadow Racer' && echo v3 > game && rm -r extras");
	pc.set_build(RACER, "Meadow Racer", 3);
	let ahead = pc.play(VIEW);
	pc.drop_copies();
	assert_eq!(pc.play(VIEW), ahead);
	assert!(ahead.contains("./game:v3") && !ahead.contains("extras"), "{ahead}");

	// The host removes the game: its copies and deletions go too.
	pc.uninstall(RACER, "Meadow Racer");
	let left = pc.play(VIEW);
	assert!(left.contains("./saves/slot1:7") && !left.contains("level"), "{left}");
	assert!(
		!pc.own_files("Meadow Racer")
			.values()
			.any(|content| content == "deleted")
	);

	// And installs it again.
	pc.install(RACER, "Meadow Racer", 4, &game("v4"));
	let back = pc.play(VIEW);
	assert!(back.contains("./extras/a:a") && back.contains("./game:v4"), "{back}");
}

/// The profile's Steam removes a game and installs it again, which hides the whole shared folder.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_game_installed_again_in_a_profile_gives_its_space_back() {
	require_layers();
	let pc = Pc::new();
	const AGAIN: &str = "cp -r 'Meadow Racer' copy && rm -r 'Meadow Racer' && mkdir 'Meadow Racer' && \
	                     cp -r copy/* 'Meadow Racer' && rm -r copy && echo 7 > 'Meadow Racer/data/save'";
	const VIEW: &str = "cd 'Meadow Racer' && find . -type f | LC_ALL=C sort | xargs grep -H .";
	pc.play(AGAIN);
	assert_eq!(pc.own_files("Meadow Racer").len(), 3);
	let before = pc.play(VIEW);
	assert!(pc.drop_copies() > 0);
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("data/save", "7\n")]));
	assert_eq!(pc.play(VIEW), before);

	// With a shared file deleted afterwards, the shared folder must stay hidden.
	pc.play(&format!("{AGAIN} && rm 'Meadow Racer/data/level'"));
	let before = pc.play(VIEW);
	pc.drop_copies();
	assert_eq!(pc.play(VIEW), before);
	assert!(!before.contains("level"), "{before}");
	// Until there is a newer build.
	pc.install(RACER, "Meadow Racer", 2, &[("game", "v2"), ("data/level", "level 2")]);
	assert!(pc.play(VIEW).contains("data/level:level 2"));

	// Removed in the profile, it is back with the next start, as long as it is chosen.
	pc.play("rm -r 'Meadow Racer'");
	std::fs::remove_file(pc.own("appmanifest_10.acf")).unwrap();
	assert!(pc.play(VIEW).contains("./game:v2"));
}

/// Steam's runtime links its own files into a folder of its own at each start.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_runtimes_copies_stay_until_it_changes() {
	require_layers();
	let pc = Pc::new();
	const START: &str = "cd 'Proton 1.0' && rm -rf var && mkdir var && ln proton var/proton";
	pc.play(START);
	let copies = pc.own_files("Proton 1.0");
	assert_eq!(copies, pairs(&[("proton", "v1"), ("var/proton", "v1")]));
	assert_eq!(pc.drop_copies(), 0);
	assert_eq!(pc.own_files("Proton 1.0"), copies);
	pc.play(START);

	pc.install(100, "Proton 1.0", 2, &[("toolmanifest.vdf", ""), ("proton", "v2")]);
	assert_eq!(pc.play("cat 'Proton 1.0/proton'"), "v2");
	assert!(!pc.own("common/Proton 1.0").exists());
}

/// An update replaces a file that the player changed only if it changed that file, as Steam does.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn an_update_keeps_the_players_files_that_it_did_not_change() {
	require_layers();
	let pc = Pc::new();
	const PLAY: &str = "cd 'Meadow Racer' && echo gold > progress.sav && echo fast > data/settings && rm intro";
	const VIEW: &str = "cd 'Meadow Racer' && cat progress.sav data/settings late.sav";
	let first = [
		("game", "v1"),
		("progress.sav", "new game"),
		("data/settings", "default"),
		("late.sav", "empty"),
		("intro", "film"),
	];
	pc.install(RACER, "Meadow Racer", 1, &first);
	pc.play(PLAY);
	// The sync after the session sees them. What is written later is unknown to it.
	pc.sync(&SharedGames::All);
	pc.play_in(
		&pc.sync(&SharedGames::All).layers[0],
		"echo late > 'Meadow Racer/late.sav'",
	);
	pc.update(
		RACER,
		"Meadow Racer",
		2,
		&[("game", "v2"), ("data/settings", "new default\n")],
	);
	assert_eq!(pc.play(VIEW), "gold\nnew default\nempty");
	assert_eq!(pc.play("cat 'Meadow Racer/game' 'Meadow Racer/intro'"), "v2film");
	assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("progress.sav", "gold\n")]));

	// It stays through more updates, also when the host's own play wrote the shared file.
	pc.update(RACER, "Meadow Racer", 3, &[("game", "v3")]);
	assert_eq!(pc.play(VIEW), "gold\nnew default\nempty");
	write(&pc.shared("Meadow Racer").join("progress.sav"), "the host's progress");
	pc.sync(&SharedGames::All);
	pc.update(RACER, "Meadow Racer", 4, &[("game", "v4")]);
	assert_eq!(pc.play(VIEW), "gold\nnew default\nempty");
	// Until an update changes it.
	pc.update(RACER, "Meadow Racer", 5, &[("progress.sav", "new game 2\n")]);
	assert_eq!(pc.play(VIEW), "new game 2\nnew default\nempty");
	assert!(!pc.own("common/Meadow Racer").exists());
	pc.sync(&SharedGames::All);
	assert!(!pc.sync(&SharedGames::All).changed);
}

/// The profile's Steam is ahead, and its copies are Steam's, not the player's.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_profile_that_updated_first_gets_every_file_of_the_newer_build() {
	require_layers();
	const VIEW: &str = "cd 'Meadow Racer' && cat game engine level progress.sav";
	let first = [
		("game", "v1 "),
		("engine", "e1 "),
		("level", "l1 "),
		("progress.sav", "new"),
	];
	// The PC gets the same build as the profile, or one after it. That one has the first engine
	// again, so that its file on the PC never changes.
	for (build, files, expected) in [
		(
			2,
			vec![("game", "v2 "), ("engine", "e2 "), ("level", "l2 ")],
			"v2 e2 l2 gold",
		),
		(3, vec![("game", "v3 "), ("level", "l3 ")], "v3 e1 l3 gold"),
	] {
		let pc = Pc::new();
		pc.install(RACER, "Meadow Racer", 1, &first);
		pc.play("printf gold > 'Meadow Racer/progress.sav'");
		pc.sync(&SharedGames::All);
		pc.play(
			"cd 'Meadow Racer' && printf 'v2 ' > game && printf 'e2 ' > new && mv new engine && printf 'l2 ' > level",
		);
		pc.set_build(RACER, "Meadow Racer", 2);
		assert_eq!(pc.play(VIEW), "v2 e2 l2 gold");
		pc.sync(&SharedGames::All);
		pc.update(RACER, "Meadow Racer", build, &files);
		assert_eq!(pc.play(VIEW), expected);
		assert_eq!(pc.build(RACER), Some(build));
		pc.drop_copies();
		assert_eq!(pc.own_files("Meadow Racer"), pairs(&[("progress.sav", "gold")]));
		assert_eq!(pc.play(VIEW), expected);
	}
}

#[test]
fn files_changed_during_an_update_are_not_taken_for_the_shared_ones() {
	let pc = Pc::new();
	pc.sync(&SharedGames::All);
	write(&pc.own("common/Meadow Racer/data/level"), "mine");
	// Steam works on the update: the file is new already, the build is not.
	let path = pc.library.join("steamapps/appmanifest_10.acf");
	write(&pc.shared("Meadow Racer").join("data/level"), "level 2");
	std::fs::write(&path, manifest(RACER, "Meadow Racer", 1, 4 | 1024 | 256)).unwrap();
	pc.sync(&SharedGames::All);
	pc.update(RACER, "Meadow Racer", 2, &[]);
	pc.sync(&SharedGames::All);
	assert!(!pc.own("common/Meadow Racer").exists());
}

/// Files that a player changed first in the session in which the PC updated the game.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn an_update_during_a_session_keeps_what_it_did_not_change() {
	require_layers();
	const PLAY: &str = "cd 'Meadow Racer' && for file in untouched saved rewritten replaced moved touched; do \
	                    printf mine > $file; done && printf mine > new && mv new saved";
	const VIEW: &str = "cd 'Meadow Racer' && for file in game untouched saved rewritten replaced moved touched; do \
	                    printf \"$(cat $file) \"; done";
	const KEPT: &str = "v2 mine mine new- new- old- old- ";
	let first = [
		("game", "v1"),
		("untouched", "old-"),
		("saved", "old-"),
		("rewritten", "old-"),
		("replaced", "old-"),
		("moved", "old-"),
		("elsewhere", "old-"),
		("touched", "old-"),
	];
	// What Steam does to the shared files. The size stays, and if `hidden` the time that they were
	// written.
	let change = |pc: &Pc, hidden: bool| {
		tick();
		let game = pc.shared("Meadow Racer");
		let staged = pc.library.join("steamapps/downloading/10/replaced");
		write(&staged, "new-");
		for (file, change) in [("rewritten", 0), ("replaced", 1), ("moved", 2), ("touched", 3)] {
			let path = game.join(file);
			let written = path.metadata().unwrap().modified().unwrap();
			match change {
				0 => write(&path, "new-"),
				1 => std::fs::rename(&staged, &path).unwrap(),
				2 => std::fs::rename(game.join("elsewhere"), &path).unwrap(),
				_ => {},
			}
			if hidden || file == "touched" {
				let written = if hidden { written } else { std::time::SystemTime::now() };
				let file = std::fs::File::options().write(true).open(&path).unwrap();
				file.set_modified(written).unwrap();
			}
		}
		std::fs::remove_dir_all(pc.library.join("steamapps/downloading")).unwrap();
	};
	let start = || {
		let pc = Pc::new();
		pc.install(RACER, "Meadow Racer", 1, &first);
		pc.play(PLAY);
		pc
	};

	let pc = start();
	change(&pc, true);
	pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
	assert_eq!(pc.play(VIEW), KEPT);
	pc.drop_copies();
	let kept = pairs(&[("saved", "mine"), ("untouched", "mine")]);
	assert_eq!(pc.own_files("Meadow Racer"), kept);
	// They are like the others from then on.
	pc.sync(&SharedGames::All);
	pc.update(RACER, "Meadow Racer", 3, &[("saved", "new")]);
	assert_eq!(pc.play(VIEW), "v2 mine new new- new- old- old- ");

	// The update is not over with the session.
	let pc = start();
	let path = pc.library.join("steamapps/appmanifest_10.acf");
	std::fs::write(&path, manifest(RACER, "Meadow Racer", 1, 4 | 1024 | 256)).unwrap();
	pc.sync(&SharedGames::All);
	assert!(!pc.profile.layers.join("played").exists());
	change(&pc, false);
	pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
	assert_eq!(pc.play(VIEW), KEPT);

	// The profile's Steam updated the game, too, so nobody can tell what is the player's.
	let pc = start();
	pc.set_build(RACER, "Meadow Racer", 2);
	pc.update(RACER, "Meadow Racer", 3, &[("game", "v3")]);
	assert_eq!(pc.play(VIEW), "v3 old- old- old- old- old- old- ");

	// Or it had begun to, also for another language: the version is still the one it was given.
	// The PC's update may also come after the session.
	for (begun, later) in [
		("downloading", false),
		("manifest", false),
		("downloading", true),
		("manifest", true),
	] {
		let pc = start();
		if begun == "downloading" {
			std::fs::create_dir_all(pc.own("downloading/10")).unwrap();
		} else {
			let flags = 4 | 2 | 1024 | 512;
			write(
				&pc.own("appmanifest_10.acf"),
				&manifest(RACER, "Meadow Racer", 1, flags),
			);
		}
		if later {
			pc.sync(&SharedGames::All);
		}
		pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
		assert_eq!(pc.play(VIEW), "v2 old- old- old- old- old- old- ", "{begun} {later}");
	}

	// Somebody put another folder in the place of the game's. Its files did not change since long.
	let pc = Pc::new();
	pc.install(RACER, "Meadow Racer", 1, &first);
	let other = pc.shared("Backup");
	for (file, _) in first {
		write(&other.join(file), "bak-");
	}
	pc.play(PLAY);
	std::fs::rename(pc.shared("Meadow Racer"), pc.shared("Before")).unwrap();
	std::fs::rename(&other, pc.shared("Meadow Racer")).unwrap();
	pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
	assert_eq!(pc.play(VIEW), "v2 bak- bak- bak- bak- bak- bak- ");

	// An update that had begun before the session may have made its files before it.
	for begun in ["downloading", "manifest"] {
		let pc = Pc::new();
		pc.install(RACER, "Meadow Racer", 1, &first);
		pc.sync(&SharedGames::All);
		if begun == "downloading" {
			std::fs::create_dir_all(pc.library.join("steamapps/downloading/10")).unwrap();
		} else {
			let path = pc.library.join("steamapps/appmanifest_10.acf");
			std::fs::write(&path, manifest(RACER, "Meadow Racer", 1, 4 | 1024 | 512)).unwrap();
		}
		pc.play(PLAY);
		pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
		assert_eq!(pc.play(VIEW), "v2 old- old- old- old- old- old- ", "{begun}");
	}

	// The clock was set back, the PC restarted, or the session left no note.
	let hour = 3600 * 1_000_000_000_i64;
	for doubt in ["clock", "boot", "nothing"] {
		let pc = start();
		let path = pc.profile.layers.join("played");
		let mut played: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
		let since = played["since"].as_table_mut().unwrap();
		match doubt {
			"clock" => since["clock"] = (since["clock"].as_integer().unwrap() + hour).into(),
			"boot" => since["boot"] = "another".into(),
			_ => played.clear(),
		}
		write(&path, &played.to_string());
		pc.update(RACER, "Meadow Racer", 2, &[("game", "v2")]);
		assert_eq!(pc.play(VIEW), "v2 old- old- old- old- old- old- ", "{doubt}");
	}
}

/// The host installs a game again, and only the content tells that a file is the same. A long
/// one is read by the background, a piece at a time.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_long_file_outlasts_a_new_installation_of_the_game() {
	require_layers();
	let size = layer::PIECE as usize * 2 + 1000;
	let shipped = "x".repeat(size);
	let another = format!("{}y", &shipped[1..]);
	let files = |world: &str| {
		[
			("game".to_string(), "v1".to_string()),
			("world".to_string(), world.to_string()),
		]
	};
	let install = |pc: &Pc, world: &str| {
		let files = files(world);
		let files: Vec<_> = files
			.iter()
			.map(|(name, content)| (name.as_str(), content.as_str()))
			.collect();
		pc.install(RACER, "Meadow Racer", 1, &files);
	};
	let compare = |pc: &Pc, pieces: usize| {
		let asked = std::cell::Cell::new(0);
		pc.profile
			.compare_changes(&|| asked.replace(asked.get() + 1) >= pieces)
			.unwrap()
	};
	let mine = |pc: &Pc| std::fs::read_to_string(pc.own("common/Meadow Racer/world")).ok();
	let removed = || {
		let pc = Pc::new();
		install(&pc, &shipped);
		pc.play("printf mine > 'Meadow Racer/world'");
		pc.sync(&SharedGames::All);
		// Interrupted twice, it goes on.
		for _ in 0..2 {
			let asked = std::cell::Cell::new(0);
			let once = || asked.replace(asked.get() + 1) >= 8;
			let _ = pc
				.profile
				.drop_copies(pc.libraries(), &SharedGames::All, &once)
				.unwrap();
		}
		pc.drop_copies();
		pc.uninstall(RACER, "Meadow Racer");
		pc.sync(&SharedGames::All);
		assert_eq!(mine(&pc).as_deref(), Some("mine"));
		pc
	};

	let pc = removed();
	install(&pc, &shipped);
	// A launch does not wait for it. The game comes when it is known whose file stays.
	assert!(!pc.sync(&SharedGames::All).given.iter().any(|((_, id), _)| *id == RACER));
	assert_eq!((pc.build(RACER), mine(&pc).as_deref()), (None, Some("mine")));
	assert!(!compare(&pc, 1) && !compare(&pc, 1));
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(RACER), None);
	assert!(compare(&pc, 1), "it went on after the first two pieces");
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(RACER), mine(&pc).as_deref()), (Some(1), Some("mine")));

	let pc = removed();
	install(&pc, &another);
	assert!(compare(&pc, 100));
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(RACER), mine(&pc)), (Some(1), None), "another file wins");

	// One that cannot be read holds nothing up.
	let pc = removed();
	install(&pc, &shipped);
	let world = pc.shared("Meadow Racer").join("world");
	std::fs::set_permissions(&world, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
	assert!(compare(&pc, 100));
	assert!(pc.profile.sync(Some(pc.libraries()), &SharedGames::All).is_ok());
	assert_eq!((pc.build(RACER), mine(&pc).as_deref()), (Some(1), Some("mine")));
}

/// Only a file that nobody may read is never compared. After any other error the game waits.
#[test]
fn a_file_that_cannot_be_read_now_is_compared_later() {
	let long = "x".repeat(layer::PIECE as usize * 2);
	let changed = format!("{}y", &long[1..]);
	for (shipped, again) in [("new game", "new life"), (&long, &changed)] {
		let pc = Pc::new();
		pc.install(RACER, "Meadow Racer", 1, &[("progress.sav", shipped)]);
		pc.sync(&SharedGames::All);
		let save = pc.own("common/Meadow Racer/progress.sav");
		write(&save, "gold");
		pc.profile.begin().unwrap();
		pc.sync(&SharedGames::All);
		pc.drop_copies();
		pc.uninstall(RACER, "Meadow Racer");
		pc.sync(&SharedGames::All);
		pc.install(RACER, "Meadow Racer", 1, &[("progress.sav", again)]);

		layer::FAIL.set(true);
		for _ in 0..2 {
			assert!(pc.profile.compare_changes(&|| false).unwrap(), "nothing more to do now");
			pc.sync(&SharedGames::All);
			assert_eq!(pc.build(RACER), None);
			assert_eq!(std::fs::read_to_string(&save).unwrap(), "gold");
		}
		layer::FAIL.set(false);
		assert!(pc.profile.compare_changes(&|| false).unwrap());
		pc.sync(&SharedGames::All);
		assert_eq!(pc.build(RACER), Some(1));
		assert!(!save.exists(), "it is another file");
	}
}

/// Taking a game off a profile's list, or the host removing it, costs a player nothing.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_players_files_outlast_the_game() {
	require_layers();
	const VIEW: &str = "cd 'Meadow Racer' && cat progress.sav game late.sav";
	let shipped = [
		("game", "v1 "),
		("progress.sav", "new"),
		("late.sav", " empty"),
		("same", "same"),
	];
	let pc = Pc::new();
	pc.install(KITCHEN, "Star Kitchen", 1, &[]);
	pc.install(RACER, "Meadow Racer", 1, &shipped);
	pc.play("cd 'Meadow Racer' && printf 'gold ' > progress.sav && touch same && rm game");
	pc.sync(&SharedGames::All);
	// Written after the last sync, but the shared game is still the same.
	write(&pc.own("common/Meadow Racer/late.sav"), " late");
	pc.sync(&SharedGames::Only(vec![KITCHEN]));
	assert_eq!(pc.build(RACER), None);
	pc.drop_copies();
	let kept = pairs(&[("late.sav", " late"), ("progress.sav", "gold ")]);
	assert_eq!(pc.own_files("Meadow Racer"), kept, "without copies and deletions");
	// Chosen again, it goes on, also after a time without any shared game.
	assert_eq!(pc.play(VIEW), "gold v1  late");
	pc.sync(&SharedGames::None);
	pc.drop_copies();
	assert_eq!((pc.build(RACER), pc.own_files("Meadow Racer")), (None, kept.clone()));
	assert_eq!(pc.play(VIEW), "gold v1  late");

	// The host removes the game and installs it again: every file is a new one.
	pc.sync(&SharedGames::All);
	pc.drop_copies();
	pc.uninstall(RACER, "Meadow Racer");
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(RACER), pc.own_files("Meadow Racer")), (None, kept));
	pc.update(RACER, "Meadow Racer", 2, &shipped);
	assert_eq!(pc.play(VIEW), "gold v1  late");
	// With another one in the game, that one wins.
	pc.uninstall(RACER, "Meadow Racer");
	pc.sync(&SharedGames::All);
	pc.update(RACER, "Meadow Racer", 3, &shipped);
	pc.update(RACER, "Meadow Racer", 3, &[("progress.sav", "neu")]);
	assert_eq!(pc.play(VIEW), "neuv1  late");
}

/// The application list reads what the sync wrote.
#[test]
fn a_profile_is_offered_exactly_the_games_that_it_was_given() {
	use crate::app_scanner::profile::{ProfileFolders as Reader, Scanner};
	for (linked, whole) in [(false, false), (false, true), (true, false), (true, true)] {
		let pc = Pc::with_library("disk/Games");
		pc.install(KITCHEN, "Star Kitchen", 1, &[]);
		let link = pc.root.path().join("link");
		symlink(&pc.library, &link).unwrap();
		let shared = if linked { link } else { pc.library.clone() };
		let config = ProfilesConfig {
			shared_libraries: SharedLibraries::Folders(vec![shared.clone()]),
			..Default::default()
		};
		let libraries = libraries::shared(&config, &pc.profile.host_home).unwrap();
		let synced = pc
			.profile
			.sync(Some(libraries), &SharedGames::Only(vec![RACER]))
			.unwrap();
		// One that the profile's Steam installed there itself.
		let own = synced.libraries[0].own.join("steamapps/appmanifest_30.acf");
		write(&own, &manifest(30, "Quiet Harbor", 1, 4));
		let scanner = crate::app_scanner::steam::tests::config(&pc.profile.host_home.join(STEAM));
		for shared in [Some(vec![shared]), None] {
			let reader = Reader {
				id: "alex".into(),
				host_home: pc.profile.host_home.clone(),
				home: pc.profile.home.clone(),
				layers: Some(pc.profile.layers.clone()),
				shared,
				visible: (!whole).then(Vec::new),
			};
			let only = Scanner {
				config: &scanner,
				beside: &[&scanner],
			};
			let found = reader.scan(only, &[]).applications().into_iter();
			let mut titles: Vec<_> = found.map(|game| game.title).collect();
			titles.sort();
			assert_eq!(titles, ["Meadow Racer", "Quiet Harbor"], "{linked} {whole}");
		}
	}
}

/// A scanner that the configuration runs in a profile finds the profile's games.
#[tokio::test]
async fn a_scanner_of_a_profile_finds_the_games_of_the_profile() {
	use crate::app_scanner::service::{LibraryPaths, ProfileFiles};
	use crate::app_scanner::{ApplicationScannerConfig, Library};
	let mut pc = Pc::with_library("disk/Games");
	// Whose path the scanner's one starts with. Nothing in it is read.
	pc.profile.host_home = dirs::home_dir().unwrap();
	pc.install(KITCHEN, "Star Kitchen", 1, &[]);
	let state = pc.root.path().join("data/state.toml");
	write(&state, "[profiles.alex]\nview = 'whole'\nshared_games = [10]\n");
	let synced = pc.sync(&SharedGames::Only(vec![RACER]));
	// Also where temporary folders are in the home folder.
	let own = synced.layers[0].own.with_file_name("appmanifest_30.acf");
	write(&own, &manifest(30, "Quiet Harbor", 1, 4));

	let steam = pc.profile.host_home.join(STEAM);
	let mut scanner = crate::app_scanner::steam::tests::config(&steam);
	scanner.profile = Some("alex".into());
	let files = ProfileFiles {
		state,
		config: ProfilesConfig {
			shared_libraries: SharedLibraries::Folders(vec![pc.library.clone()]),
			..Default::default()
		},
	};
	let library = Library::start(
		Vec::new(),
		vec![ApplicationScannerConfig::Steam(scanner)],
		Default::default(),
		LibraryPaths {
			profiles: Some(files),
			..Default::default()
		},
	);
	assert!(library.ready(std::time::Duration::from_secs(10)).await);
	let catalog = library.catalog();
	let mut found: Vec<_> = catalog
		.offered()
		.map(|entry| (entry.application.title.as_str(), entry.application.profile.as_deref()))
		.collect();
	found.sort();
	assert_eq!(found, [("Meadow Racer", Some("alex")), ("Quiet Harbor", Some("alex"))]);
}

/// A reset is for the next person: nothing of the last one's stays, and no game is downloaded
/// again.
#[test]
fn a_reset_leaves_only_games() {
	for library in [format!("host/{STEAM}"), "disk/Games".into()] {
		let pc = Pc::with_library(&library);
		pc.install(KITCHEN, "Star Kitchen", 1, &[("game", "v1"), ("progress.sav", "new")]);
		pc.install(50, "Paper Comets", 1, &[("game", "v1")]);
		let synced = pc.sync(&SharedGames::All);
		let own = synced.layers[0].own.parent().unwrap().to_path_buf();
		pc.profile.begin().unwrap();
		for (path, content) in [
			("compatdata/20/pfx/save", "Alex's"),
			("shadercache/20/cache", "Alex's"),
			("downloading/state", "Alex's"),
			("common/Star Kitchen/progress.sav", "Alex's"),
			("common/Star Kitchen/profile", "Alex's"),
			// Of a game that the profile does not have any more after the next sync.
			("common/Paper Comets/save", "Alex's"),
			// Nothing says what it is.
			("common/Unknown/game", "own"),
			// One that the profile's Steam updated, and one that it installed.
			("common/Meadow Racer/game", "v2"),
			("common/Quiet Harbor/game", "own"),
		] {
			write(&own.join(path), content);
		}
		write(&own.join("appmanifest_10.acf"), &manifest(RACER, "Meadow Racer", 2, 4));
		write(&own.join("appmanifest_30.acf"), &manifest(30, "Quiet Harbor", 1, 4));
		write(&pc.profile.home.join(".config/settings"), "Alex's");
		pc.uninstall(50, "Paper Comets");
		pc.sync(&SharedGames::All);
		assert!(pc.profile.layers.join("changes.toml").exists());
		assert!(own.join("common/Paper Comets/save").exists());

		let games = pc.profile.games();
		let mut removed = Removed::default();
		files::empty(&at(&pc.profile.home), &games.home, &mut removed).unwrap();
		files::empty(&at(&pc.profile.layers), &games.layers, &mut removed).unwrap();
		removed.delete();
		let mut left = files(&pc.root.path().join("data"));
		assert!(left.remove("profile-layers/alex/shared.toml").is_some());
		let manifests = left.extract_if(.., |path, _| path.contains("appmanifest_")).count();
		assert_eq!(manifests, 4, "{library}");
		let left: Vec<_> = left
			.into_iter()
			.map(|(path, content)| (path.split("common/").last().unwrap().to_string(), content))
			.collect();
		assert_eq!(
			left,
			[
				("Meadow Racer/game".to_string(), "v2".to_string()),
				("Quiet Harbor/game".to_string(), "own".to_string()),
				("Unknown/game".to_string(), "own".to_string())
			],
			"{library}"
		);
		// The next person has the game as new.
		pc.sync(&SharedGames::All);
		assert!(!own.join("common/Star Kitchen").exists());
	}
}

/// No manifest decides whether a game is deleted: Steam may have been writing it, or it is damaged.
#[test]
fn a_reset_keeps_games_whatever_their_manifests_say() {
	for library in [format!("host/{STEAM}"), "disk/Games".into()] {
		let pc = Pc::with_library(&library);
		pc.install(KITCHEN, "Star Kitchen", 1, &[("game", "v1")]);
		pc.install(40, "Studio", 1, &[("studio", "v1")]);
		pc.install(50, "Paper Comets", 1, &[("game", "v1")]);
		let own = pc.sync(&SharedGames::All).layers[0].own.parent().unwrap().to_path_buf();
		// Two that the profile installed, one of them in a shared game's folder, and one that it
		// updated. Two shared ones, of which one leaves the profile and is then installed by it.
		for (id, folder, build) in [
			(30, "Quiet Harbor", 1),
			(60, "Studio/Moss", 1),
			(RACER, "Meadow Racer", 2),
		] {
			write(&own.join(format!("common/{folder}/game")), "own");
			write(
				&own.join(format!("appmanifest_{id}.acf")),
				&manifest(id, folder, build, 4),
			);
		}
		for folder in ["Star Kitchen", "Studio", "Paper Comets"] {
			write(&own.join("common").join(folder).join("save"), "Alex's");
		}
		pc.profile.begin().unwrap();
		pc.uninstall(50, "Paper Comets");
		pc.sync(&SharedGames::All);
		write(&own.join("common/Paper Comets/game"), "own");
		write(&own.join("common/Unknown/game"), "own");
		let long = "x".repeat(steam_files::LONGEST_MANIFEST as usize + 1);
		for (id, damaged) in [
			(30, ""),
			(60, "\"AppState\" {"),
			(RACER, &long),
			(KITCHEN, ""),
			(50, "?"),
			(900, ""),
		] {
			write(&own.join(format!("appmanifest_{id}.acf")), damaged);
		}

		let games = pc.profile.games();
		let mut removed = Removed::default();
		files::empty(&at(&pc.profile.home), &games.home, &mut removed).unwrap();
		files::empty(&at(&pc.profile.layers), &games.layers, &mut removed).unwrap();
		removed.delete();
		let left = files(&own.join("common"));
		let kept = [
			("Meadow Racer/game", "own"),
			("Paper Comets/game", "own"),
			("Paper Comets/save", "Alex's"),
			("Quiet Harbor/game", "own"),
			("Studio/Moss/game", "own"),
			("Unknown/game", "own"),
		];
		assert_eq!(left, pairs(&kept), "{library}");
		assert_eq!(std::fs::read(own.join("appmanifest_10.acf")).unwrap().len(), long.len());
	}
}

/// A profile without shared games keeps all of its games, wherever they are in its home.
#[test]
fn a_reset_without_shared_games_keeps_every_game() {
	let pc = Pc::new();
	let steam = pc.profile.home.join(STEAM);
	for path in [
		"common/Racer/game",
		"common/Unknown/game",
		"appmanifest_10.acf",
		"compatdata/10/save",
	] {
		write(&steam.join("steamapps").join(path), "x");
	}
	write(&steam.join("compatibilitytools.d/proton/version"), "x");
	write(&pc.profile.home.join("More/steamapps/common/Star Kitchen/game"), "x");
	write(&pc.profile.home.join("Elsewhere/steamapps/common/Unlisted/game"), "x");
	let host = &pc.profile.host_home;
	let list = new_library_list(host.join(STEAM).to_str().unwrap());
	let more = [host.join("More").display().to_string(), "/mnt/games".into()];
	let list = super::steam_files::change_library_list(&list, &more, &[]).unwrap();
	write(&steam.join("steamapps/libraryfolders.vdf"), &list);
	let games = pc.profile.games();
	let expected = [
		format!("{STEAM}/compatibilitytools.d/proton"),
		format!("{STEAM}/steamapps/appmanifest_10.acf"),
		format!("{STEAM}/steamapps/common"),
		"More/steamapps/common".into(),
	];
	assert_eq!(games.home, expected.map(|path| (path.into(), Fate::Stays)).into());
	assert!(games.layers.is_empty());
}

/// Steam lets a game name a folder in a folder.
#[test]
fn a_game_in_a_folder_of_a_folder_is_like_any_other() {
	let pc = Pc::new();
	let folder = "Studio/Star Kitchen";
	pc.install(KITCHEN, folder, 1, &[("game", "v1"), ("progress.sav", "new")]);
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(KITCHEN), Some(1));
	write(&pc.own("common").join(folder).join("progress.sav"), "gold");
	pc.profile.begin().unwrap();
	pc.sync(&SharedGames::All);
	let kept = pairs(&[("progress.sav", "gold")]);
	assert_eq!(pc.own_files(folder), kept);
	pc.update(KITCHEN, folder, 2, &[("game", "v2")]);
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(KITCHEN), pc.own_files(folder)), (Some(2), kept));

	// One that the profile installed itself stays with a reset.
	pc.set_build(30, "Studio/Quiet Harbor", 1);
	write(&pc.own("common/Studio/Quiet Harbor/game"), "own");
	let games = pc.profile.games().home;
	let common = Path::new(STEAM).join("steamapps/common");
	assert_eq!(games.get(&common), Some(&Fate::Stays), "{games:?}");
	assert_eq!(games.get(&common.join(folder)), Some(&Fate::Goes), "{games:?}");
	assert_eq!(
		games.get(&common.join("Studio/Quiet Harbor")),
		None,
		"stays with the others"
	);

	// A game around another one is not cleaned while the profile has the inner one its own way.
	pc.install(40, "Studio", 1, &[("studio", "v1")]);
	pc.sync(&SharedGames::All);
	write(&pc.own("common/Studio/studio"), "mine");
	pc.install(40, "Studio", 2, &[("studio", "v2")]);
	pc.sync(&SharedGames::All);
	assert!(pc.own("common/Studio/Quiet Harbor/game").exists());
}

/// The outer game does not take the inner one's saves with it, whatever happens to either.
#[test]
fn games_inside_each_other_keep_each_others_saves() {
	let pc = Pc::new();
	let (outer, inner) = ("Studio", "Studio/Star Kitchen");
	pc.install(40, outer, 1, &[("studio", "v1"), ("options", "default")]);
	pc.install(KITCHEN, inner, 1, &[("game", "v1"), ("progress.sav", "new")]);
	// The profile gets the inner game first, and plays it.
	pc.sync(&SharedGames::Only(vec![KITCHEN]));
	let save = pc.own("common").join(inner).join("progress.sav");
	write(&save, "gold");
	pc.profile.begin().unwrap();
	let kept = pairs(&[("Star Kitchen/progress.sav", "gold")]);
	// Not even the session's own sync came before the outer one.
	pc.sync(&SharedGames::All);
	assert_eq!(pc.build(40), Some(1));
	assert_eq!(pc.own_files(outer), kept);
	pc.drop_copies();

	write(&pc.own("common/Studio/options"), "loud");
	pc.profile.begin().unwrap();
	pc.sync(&SharedGames::All);
	let both = pairs(&[("Star Kitchen/progress.sav", "gold"), ("options", "loud")]);
	pc.update(40, outer, 2, &[("studio", "v2")]);
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(40), pc.own_files(outer)), (Some(2), both.clone()));
	pc.update(KITCHEN, inner, 2, &[("game", "v2")]);
	pc.sync(&SharedGames::All);
	assert_eq!((pc.build(KITCHEN), pc.own_files(outer)), (Some(2), both.clone()));
	// The outer one goes and comes back, then the inner one.
	for games in [vec![KITCHEN], vec![40]] {
		pc.sync(&SharedGames::Only(games));
		pc.drop_copies();
		assert_eq!(pc.own_files(outer), both);
		pc.sync(&SharedGames::All);
		assert_eq!(pc.own_files(outer), both);
	}
	// An update that changes a save wins, whose ever it is.
	pc.update(KITCHEN, inner, 3, &[("progress.sav", "new game")]);
	pc.sync(&SharedGames::All);
	assert_eq!(pc.own_files(outer), pairs(&[("options", "loud")]));
}

/// What a program in a profile may leave behind in the profile's files. None of it may reach
/// anything outside of the profile, or stop the server.
mod hostile {
	use super::*;
	use std::time::Duration;

	/// Everything outside of the profile: the host's home, and another profile's.
	fn outside(pc: &Pc) -> BTreeMap<String, String> {
		let mut all = files(&pc.profile.host_home);
		all.extend(files(&pc.root.path().join("other")));
		all
	}

	fn pc_with_games() -> Pc {
		let pc = Pc::new();
		pc.install(KITCHEN, "Star Kitchen", 3, &[("game", "v3"), ("data/level", "level 3")]);
		write(&pc.root.path().join("other/data/level"), "Sam's");
		write(&pc.root.path().join("other/data/save"), "Sam's");
		pc.sync(&SharedGames::All);
		pc
	}

	/// Run something that must not wait forever.
	fn soon<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
		let (done, result) = std::sync::mpsc::channel();
		std::thread::spawn(move || done.send(work()));
		result.recv_timeout(Duration::from_secs(20)).expect("it ends")
	}

	fn fifo(path: &Path) {
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		let _ = std::fs::remove_file(path);
		rustix::fs::mknodat(
			rustix::fs::CWD,
			path,
			rustix::fs::FileType::Fifo,
			rustix::fs::Mode::from_raw_mode(0o600),
			0,
		)
		.unwrap();
	}

	/// A game's folder is a link to the host's, and the manifest of another game leads through it.
	#[test]
	fn a_link_in_the_middle_of_a_path_leads_nowhere() {
		for target in ["host", "other"] {
			let pc = pc_with_games();
			let link = pc.own("common/Meadow Racer");
			std::fs::create_dir_all(pc.own("common")).unwrap();
			let target = match target {
				"host" => pc.shared("Meadow Racer"),
				_ => pc.root.path().join("other"),
			};
			symlink(&target, &link).unwrap();
			let before = outside(&pc);
			pc.set_build(KITCHEN, "Meadow Racer/data", 0);
			pc.sync(&SharedGames::All);
			assert_eq!(outside(&pc), before);
			assert_eq!(pc.build(KITCHEN), Some(3), "and the profile has the game again");

			// The same for a game with the same build, one that is ahead, and one that goes.
			pc.set_build(KITCHEN, "Meadow Racer/data", 3);
			pc.drop_copies();
			pc.set_build(KITCHEN, "Meadow Racer/data", 9);
			std::fs::remove_file(&pc.profile.record).unwrap();
			pc.sync(&SharedGames::All);
			pc.drop_copies();
			pc.sync(&SharedGames::None);
			assert_eq!(outside(&pc), before);
		}
	}

	/// Links in the place of the folders and files that a sync changes.
	#[test]
	fn links_in_the_place_of_a_profiles_files_are_not_followed() {
		let pc = pc_with_games();
		let victim = pc.root.path().join("other/data/save");
		let before = outside(&pc);
		let manifest = pc.own("appmanifest_10.acf");
		std::fs::remove_file(&manifest).unwrap();
		symlink(&victim, &manifest).unwrap();
		symlink(&victim, pc.profile.layers.join("changes.toml")).unwrap();
		symlink(&victim, pc.profile.layers.join("played")).unwrap();
		write(&pc.own("common/Star Kitchen/game"), "mine");
		pc.sync(&SharedGames::All);
		symlink(&victim, pc.profile.layers.join("played")).unwrap();
		pc.profile.begin().unwrap();
		assert_eq!(outside(&pc), before);
		assert!(!manifest.is_symlink(), "the game is there again");

		for folder in [".local/share/Steam/config", ".local/share/Steam/compatibilitytools.d"] {
			let folder = pc.profile.home.join(folder);
			symlink(pc.root.path().join("other/data"), &folder).unwrap();
			pc.install(RACER, "Meadow Racer", 2, &[]);
			let _ = pc.try_sync(&SharedGames::All);
			let _ = pc.profile.drop_copies(pc.libraries(), &SharedGames::All, &|| false);
			std::fs::remove_file(&folder).unwrap();
		}
		assert_eq!(files(&pc.root.path().join("other")).len(), 2);
	}

	/// Where the layers are not in the home folder, a program that sees the whole disk can replace
	/// them.
	#[test]
	fn layers_that_are_a_link_are_refused() {
		let pc = Pc::with_library("disk/Games");
		pc.sync(&SharedGames::All);
		let victim = pc.root.path().join("other");
		write(&victim.join("changes.toml"), "Sam's");
		write(&victim.join("played"), "Sam's");
		let before = files(&victim);
		std::fs::rename(&pc.profile.layers, pc.root.path().join("away")).unwrap();
		symlink(&victim, &pc.profile.layers).unwrap();
		let refused = |result: Result<(), SyncError>| assert!(matches!(result, Err(SyncError::Linked(_))));
		refused(pc.try_sync(&SharedGames::All).map(drop));
		refused(pc.try_sync(&SharedGames::None).map(drop));
		refused(pc.profile.begin());
		let dropped = pc.profile.drop_copies(pc.libraries(), &SharedGames::All, &|| false);
		refused(dropped.map(drop));
		assert!(pc.profile.games().layers.is_empty());
		assert_eq!(files(&victim), before);
		assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 2);
	}

	/// The records name files, and may have been changed: here so that another profile's folder is
	/// both the profile's own and the shared one, and all of it the same.
	#[test]
	fn a_record_names_only_files_of_the_profile() {
		let pc = pc_with_games();
		let before = outside(&pc);
		let root = pc.root.path().canonicalize().unwrap();
		let library = root.join("far/a/b/c/library");
		let own = super::super::sync::own_library(&pc.profile.layers, &library);
		for folder in [&library, &own] {
			std::fs::create_dir_all(folder.join("steamapps/common")).unwrap();
		}
		let up = "../".repeat(7);
		assert_eq!(own.join("steamapps/common").join(&up).canonicalize().unwrap(), root);
		let folders = [format!("{up}other/data"), "ok".into()];
		for library in [library.display().to_string(), format!("{}/../../x", library.display())] {
			let files = folders
				.iter()
				.map(|folder| format!("'{folder}/level' = {{ file = [5, 0, 0], content = '' }}\n"));
			let changes = format!("['{library}']\n{}", files.collect::<String>());
			let path = pc.profile.layers.join("changes.toml");
			write(&path, &changes);
			// The background may come first.
			let _ = pc.profile.drop_copies(pc.libraries(), &SharedGames::All, &|| false);
			assert_eq!(outside(&pc), before);
			write(&path, &changes);
			pc.profile.begin().unwrap();
			pc.sync(&SharedGames::All);
			pc.drop_copies();
			assert_eq!(outside(&pc), before);
		}
	}

	/// The same for the folders that a reset takes out of the profile's library.
	#[test]
	fn a_reset_deletes_only_files_of_the_profile() {
		let pc = pc_with_games();
		let before = outside(&pc);
		let common = pc.own("common");
		write(&common.join("Star Kitchen/save"), "Alex's");
		symlink(pc.root.path(), common.join("link")).unwrap();
		let root = pc.root.path().canonicalize().unwrap();
		let up = "../".repeat(
			common
				.canonicalize()
				.unwrap()
				.strip_prefix(&root)
				.unwrap()
				.components()
				.count(),
		);
		let deep = |end: &str| format!("{}{end}", "a/".repeat(1 << 20));
		let mut record = format!("[folders.'{}']\n", pc.library.display());
		for folder in [
			"",
			".",
			"..",
			"/",
			"link/other",
			"link",
			&format!("{up}other"),
			&deep("b"),
			&deep("c"),
		] {
			record += &format!("'{folder}' = {{ app = 7, shared = true }}\n");
		}
		write(&pc.profile.record, &record);
		write(
			&pc.own("appmanifest_78.acf"),
			&manifest(78, &"a/".repeat(400_000), 1, 4),
		);
		let profile = pc.profile.clone();
		let games = soon(move || profile.games());
		let mut removed = Removed::default();
		files::empty(&at(&pc.profile.home), &games.home, &mut removed).unwrap();
		removed.delete();
		assert_eq!(outside(&pc), before);
		assert!(common.join("Star Kitchen/save").exists() && !common.join("link").exists());
	}

	#[test]
	fn a_manifest_that_is_no_file_does_not_stop_a_sync() {
		let pc = pc_with_games();
		fifo(&pc.own("appmanifest_10.acf"));
		std::fs::remove_file(pc.own("appmanifest_20.acf")).unwrap();
		symlink("/dev/zero", pc.own("appmanifest_20.acf")).unwrap();
		fifo(&pc.own("appmanifest_77.acf"));
		fifo(&pc.own("libraryfolders.vdf"));
		fifo(&pc.profile.layers.join("changes.toml"));
		fifo(&pc.profile.record);
		let (profile, libraries) = (pc.profile.clone(), pc.libraries());
		let synced = soon(move || {
			profile
				.sync(Some(libraries), &SharedGames::All)
				.map(|synced| synced.given.len())
		});
		assert_eq!(synced.unwrap(), 3);
		assert_eq!((pc.build(RACER), pc.build(KITCHEN)), (Some(1), Some(3)));
	}

	#[test]
	fn a_manifest_that_never_ends_is_not_read() {
		let pc = pc_with_games();
		let path = pc.own("appmanifest_30.acf");
		write(&path, &manifest(30, "Quiet Harbor", 1, 4));
		assert_eq!(pc.build(30), Some(1));
		write(
			&path,
			&format!("{}{}", manifest(30, "Quiet Harbor", 1, 4), " ".repeat(2 << 20)),
		);
		assert!(libraries::apps(&pc.profile.home.join(STEAM)).unwrap()[&30].is_none());
	}

	/// The kernel empties the folder that it is given to work in.
	#[test]
	#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
	fn the_kernels_folder_is_the_profiles() {
		require_layers();
		// Another file system than the home's.
		let shm = tempfile::tempdir_in("/dev/shm").unwrap();
		let mut pc = Pc::new();
		if rustix::fs::stat(shm.path()).unwrap().st_dev == rustix::fs::stat(pc.root.path()).unwrap().st_dev {
			pc.root = tempfile::tempdir_in("/var/tmp").unwrap();
			let root = pc.root.path().canonicalize().unwrap();
			pc.profile.home = root.join("data/profiles/alex");
			pc.profile.host_home = root.join("host");
			pc.profile.record = root.join("data/shared.toml");
			pc.library = pc.profile.host_home.join(STEAM);
			pc.install(RACER, "Meadow Racer", 1, &[("game", "v1")]);
		}
		pc.profile.layers = shm.path().join("layers");
		let synced = pc.sync(&SharedGames::All);
		assert_eq!(synced.emptied, [pc.profile.host_home.join(".pyroshine-work")]);
		let work = synced.layers[0].work.clone();
		let in_home = pc.profile.home.join(".pyroshine-work");
		assert!(work.starts_with(&in_home), "{}", work.display());
		assert_eq!(pc.play("cat 'Meadow Racer/game'"), "v1");

		let victim = pc.root.path().join("other");
		write(&victim.join("work/save"), "Sam's");
		for link in [work, in_home] {
			let _ = std::fs::remove_dir_all(&link);
			let _ = crate::sandbox::layers::remove_work_folder(&link);
			symlink(&victim, &link).unwrap();
			assert!(matches!(pc.try_sync(&SharedGames::All), Err(SyncError::Linked(_))));
			assert_eq!(files_with_work(&victim), 1);
			std::fs::remove_file(&link).unwrap();
		}
	}

	fn files_with_work(root: &Path) -> usize {
		let entries = walkdir::WalkDir::new(root).into_iter().map(Result::unwrap);
		entries.filter(|entry| entry.file_type().is_file()).count()
	}

	/// Folders inside each other, deeper than a path can name.
	#[test]
	fn a_very_deep_folder_is_left_alone_and_can_be_deleted() {
		let pc = pc_with_games();
		let mut folder = std::fs::File::open({
			std::fs::create_dir_all(pc.own("common/Star Kitchen")).unwrap();
			pc.own("common/Star Kitchen")
		})
		.unwrap();
		for _ in 0..20_000 {
			let mode = rustix::fs::Mode::from_raw_mode(0o700);
			rustix::fs::mkdirat(&folder, "d", mode).unwrap();
			let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY;
			folder = rustix::fs::openat(&folder, "d", flags, mode).unwrap().into();
		}
		pc.install(KITCHEN, "Star Kitchen", 4, &[("game", "v4")]);
		pc.sync(&SharedGames::All);
		assert_eq!(pc.build(KITCHEN), Some(4));
		let mut removed = Removed::default();
		assert!(removed.set_aside(&at(&pc.profile.home)).unwrap());
		soon(move || removed.delete());
		let left = std::fs::read_dir(pc.profile.home.parent().unwrap()).unwrap().count();
		assert_eq!(left, 0);
	}
}
