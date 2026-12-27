use std::fs;
use std::os::unix::fs::symlink;

use super::*;
use crate::app_scanner::steam::tests::{config, install, shortcuts, steam_root};

/// A console beside a home folder, both in a temporary folder.
struct Place {
	directory: tempfile::TempDir,
	folders: ConsoleFolders,
}

fn place() -> Place {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	let folders = ConsoleFolders {
		id: "alex".into(),
		host_home: root.join("home"),
		home: root.join("profiles/alex"),
		layers: Some(root.join("consoles/alex/layers")),
		shared: Some(vec![root.join("shared")]),
		visible: Some(vec![root.join("extra")]),
	};
	Place { directory, folders }
}

impl Place {
	fn path(&self, path: &str) -> PathBuf {
		self.directory.path().join(path)
	}

	/// The scanner of the host's Steam.
	fn config(&self) -> SteamApplicationScannerConfig {
		config(&self.folders.host_home.join(STEAM))
	}

	fn titles(&self) -> Vec<String> {
		let scan = self.folders.scan(&self.config(), &[]);
		assert!(scan.failure.is_none(), "{:?}", scan.failure);
		scan.applications().into_iter().map(|game| game.title).collect()
	}
}

#[test]
fn paths_and_links_lead_to_where_they_lead_in_the_console() {
	let place = place();
	let (host, home) = (&place.folders.host_home, &place.folders.home);
	fs::create_dir_all(home.join(".steam")).unwrap();
	// As Steam makes them: by the path that the console knows.
	symlink(host.join(".local/share/Steam"), home.join(".steam/steam")).unwrap();
	symlink("../.steam/steam/steamapps", home.join(".steam/apps")).unwrap();
	symlink("/srv/mods", home.join("mods")).unwrap();
	symlink("circle", home.join("circle")).unwrap();
	let locate = |path: &str| place.folders.locate(&host.join(path));
	assert_eq!(locate(""), *home);
	assert_eq!(locate(".local/share/Steam"), home.join(".local/share/Steam"));
	assert_eq!(
		locate(".steam/steam/userdata"),
		home.join(".local/share/Steam/userdata")
	);
	assert_eq!(locate(".steam/apps/x"), home.join(".local/share/Steam/steamapps/x"));
	assert_eq!(locate("mods/a"), Path::new("/srv/mods/a"));
	assert_eq!(place.folders.locate(Path::new("/srv/games")), Path::new("/srv/games"));
	locate("circle");
}

#[test]
fn a_console_has_the_games_of_its_home_and_its_layers() {
	let place = place();
	let host_steam = place.folders.host_home.join(STEAM);
	let steam = place.folders.home.join(STEAM);
	assert!(place.titles().is_empty(), "never started, and that is no failure");

	// The host's games are the host's, though both know the folder by the same path.
	steam_root(&host_steam, &[&host_steam]);
	install(&host_steam, 1, "Host's Game");
	let (shared, extra, hidden) = (place.path("shared"), place.path("extra/games"), place.path("hidden"));
	for (library, id, title) in [
		(&shared, 2, "Not Chosen"),
		(&extra, 3, "Visible"),
		(&hidden, 4, "Not Visible"),
	] {
		fs::create_dir_all(library.join("steamapps")).unwrap();
		install(library, id, title);
	}
	// Manifests that are there before Steam runs for the first time.
	fs::create_dir_all(steam.join("steamapps")).unwrap();
	install(&steam, 5, "Own Game");
	assert_eq!(place.titles(), ["Own Game"]);

	fs::write(
		steam.join("steamapps/libraryfolders.vdf"),
		fs::read(host_steam.join("steamapps/libraryfolders.vdf")).unwrap(),
	)
	.unwrap();
	let list = |libraries: &[&Path]| {
		let scratch = place.path("scratch");
		steam_root(&scratch, libraries);
		let from = scratch.join("steamapps/libraryfolders.vdf");
		fs::rename(from, steam.join("steamapps/libraryfolders.vdf")).unwrap();
	};
	list(&[&host_steam, &shared, &extra, &hidden]);
	let layer = place.path("consoles/alex/layers/shared-1/");
	fs::create_dir_all(layer.join("steamapps")).unwrap();
	install(&layer, 6, "Chosen");
	assert_eq!(place.titles(), ["Own Game", "Visible", "Chosen"]);

	// One that sees the whole disk and has no shared games has what its Steam lists.
	let whole = ConsoleFolders {
		layers: None,
		visible: None,
		..place.folders.clone()
	};
	let scan = whole.scan(&place.config(), &[]);
	let titles: Vec<_> = scan.applications().into_iter().map(|game| game.title).collect();
	assert_eq!(titles, ["Own Game", "Not Chosen", "Visible", "Not Visible"]);

	fs::write(
		steam.join("steamapps/libraryfolders.vdf"),
		"\"libraryfolders\"\n{\n\t\"0\"",
	)
	.unwrap();
	let failure = place.folders.scan(&place.config(), &[]).failure;
	assert!(
		matches!(failure, Some(UnitError::Corrupt(_))),
		"Steam is writing it: {failure:?}"
	);
}

#[test]
fn a_steam_that_is_not_in_the_usual_place_is_found_where_it_is() {
	let place = place();
	let root = |path: &str| place.folders.steam(&config(&place.folders.host_home.join(path)));
	let flatpak = ".var/app/com.valvesoftware.Steam/.local/share/Steam";
	assert_eq!(root(flatpak), place.folders.home.join(STEAM), "nothing is there yet");
	fs::create_dir_all(place.folders.home.join(flatpak)).unwrap();
	assert_eq!(root(flatpak), place.folders.home.join(flatpak));
	assert_eq!(root("Games/Steam"), place.folders.home.join(STEAM));
}

/// The scanner reads the host's Steam at `scanned`, whose library is also shared, and the console's own
/// Steam is at `own`. Every game of the console is listed, wherever it is.
#[test]
fn every_steam_of_a_console_is_read() {
	const DEBIAN: &str = ".steam/debian-installation";
	const FLATPAK: &str = ".var/app/com.valvesoftware.Steam/.local/share/Steam";
	for (scanned, own) in [
		(STEAM, STEAM),
		// A folder that the host's usual place links to, and one that is only on this PC.
		("Games/Steam", STEAM),
		("Games/Steam", DEBIAN),
		(DEBIAN, DEBIAN),
		(FLATPAK, FLATPAK),
		// The host has it as a Flatpak, and the console starts the PC's own.
		(FLATPAK, STEAM),
		("../disk/Steam", STEAM),
		("../disk/Steam", DEBIAN),
	] {
		let case = format!("{scanned}, {own}");
		let mut place = place();
		let (host, home) = (place.folders.host_home.clone(), place.folders.home.clone());
		let library = plain(&host.join(scanned));
		place.folders.shared = Some(vec![library.clone()]);
		let titles = |place: &Place| {
			let scan = place.folders.scan(&config(&library), &[]);
			assert!(scan.failure.is_none(), "{case}: {:?}", scan.failure);
			let mut titles: Vec<_> = scan.applications().into_iter().map(|game| game.title).collect();
			titles.sort();
			titles
		};
		// What the sync makes before the first start: the console's part of the shared library.
		let part = match library.strip_prefix(&host) {
			Ok(inside) => home.join(inside),
			Err(_) => place.path("consoles/alex/layers/Steam-1"),
		};
		fs::create_dir_all(part.join("steamapps")).unwrap();
		install(&part, 1, "Shared Game");
		assert_eq!(titles(&place), ["Shared Game"], "{case}");

		// Then Steam's own folder, with a list by the paths that the console knows.
		let scratch = place.path("scratch");
		steam_root(&scratch, &[&host.join(own), &library]);
		fs::create_dir_all(home.join(own).join("steamapps")).unwrap();
		let list = home.join(own).join("steamapps/libraryfolders.vdf");
		fs::rename(scratch.join("steamapps/libraryfolders.vdf"), &list).unwrap();
		install(&home.join(own), 2, "Own Game");
		install(&part, 3, "Installed in the Shared Library");
		assert_eq!(
			titles(&place),
			["Installed in the Shared Library", "Own Game", "Shared Game"],
			"{case}"
		);
		assert_eq!(
			place.folders.steam(&config(&library)),
			home.join(own),
			"{case}: art and play times"
		);
		let targets = place.folders.watch_targets(&config(&library), &[]);
		assert!(
			targets
				.iter()
				.any(|target| target.path == home.join(own).join("steamapps")
					&& target
						.filter
						.is_some_and(|filter| filter.matches("libraryfolders.vdf".as_ref()))),
			"{case}: changes of the list are noticed"
		);
	}
}

/// A console can have a native Steam and a Flatpak one, and the configuration a scanner for each. A game
/// only starts with the command of the scanner that reads its Steam.
#[test]
fn each_steam_of_a_console_belongs_to_one_scanner() {
	const DEBIAN: &str = ".steam/debian-installation";
	const FLATPAK: &str = ".var/app/com.valvesoftware.Steam/.local/share/Steam";
	let place = place();
	let host = |folder: &str| plain(&place.folders.host_home.join(folder));
	let scanner = |folder: &str, command: &[&str]| SteamApplicationScannerConfig {
		command: command.iter().map(|part| part.to_string()).collect(),
		..config(&host(folder))
	};
	let native = |folder| scanner(folder, &["steam", "steam://rungameid/{game_id}"]);
	let flatpak = |folder| {
		scanner(
			folder,
			&[
				"flatpak",
				"run",
				"com.valvesoftware.Steam",
				"steam://rungameid/{game_id}",
			],
		)
	};
	// The games that each scanner finds in the console, in the order of the configuration.
	let found = |scanners: &[SteamApplicationScannerConfig]| -> Vec<Vec<String>> {
		let beside: Vec<_> = scanners.iter().collect();
		let scan = |config| {
			place.folders.scan(
				Scanner {
					config,
					beside: &beside,
				},
				&[],
			)
		};
		let titles = |scan: SourceScan| scan.applications().into_iter().map(|game| game.title).collect();
		beside.iter().map(|config| titles(scan(config))).collect()
	};
	let layer = place.path("consoles/alex/layers/shared-1");
	fs::create_dir_all(layer.join("steamapps")).unwrap();
	install(&layer, 3, "Shared Game");
	// Only the native one, whose list also has the folder of the other one.
	let make = |folder: &str, id: u32, title: &str| {
		let scratch = place.path("scratch");
		steam_root(&scratch, &[&host(folder), &host(FLATPAK)]);
		let steamapps = place.folders.home.join(folder).join("steamapps");
		fs::create_dir_all(&steamapps).unwrap();
		let list = steamapps.join("libraryfolders.vdf");
		fs::rename(scratch.join("steamapps/libraryfolders.vdf"), list).unwrap();
		install(&place.folders.home.join(folder), id, title);
	};
	make(STEAM, 1, "Native Game");
	shortcuts(
		&place.folders.home.join(STEAM),
		"1",
		&[(0xf123_4567, "Native Shortcut")],
	);
	let own = ["Native Game", "Shared Game", "Native Shortcut"]
		.map(String::from)
		.to_vec();
	assert_eq!(found(&[flatpak(FLATPAK), native(STEAM)]), [Vec::new(), own.clone()]);

	make(FLATPAK, 2, "Flatpak Game");
	let with = |games: &[&str]| -> Vec<String> { games.iter().map(|game| game.to_string()).collect() };
	let other = with(&["Flatpak Game", "Shared Game"]);
	assert_eq!(found(&[native(STEAM), flatpak(FLATPAK)]), [own.clone(), other.clone()]);
	assert_eq!(found(&[flatpak(FLATPAK), native(STEAM)]), [other.clone(), own.clone()]);
	// No scanner reads the one in the usual place: it goes to one that starts such a Steam.
	assert_eq!(found(&[flatpak(FLATPAK), native("Games/Steam")]), [other, own.clone()]);
	assert_eq!(
		found(&[native("../a/Steam"), flatpak("../b/Steam")]),
		[own.clone(), with(&["Flatpak Game", "Shared Game"])]
	);
	// Without one, the first reads it, so that no game is lost.
	let every = with(&["Native Game", "Flatpak Game", "Shared Game", "Native Shortcut"]);
	let one = [native(STEAM)];
	assert_eq!(found(&one), std::slice::from_ref(&every));
	assert_eq!(found(&[native(STEAM), native("../a/Steam")]), [every, Vec::new()]);

	make(DEBIAN, 4, "Debian Game");
	let found = found(&[flatpak(FLATPAK), native(STEAM), native(DEBIAN)]);
	assert!(found[2].contains(&"Debian Game".to_string()), "{found:?}");
	assert!(!found[1].contains(&"Debian Game".to_string()), "{found:?}");
}

/// What is left of another Steam in the console does not hide the games of the one in use.
#[test]
fn a_broken_list_of_another_steam_is_passed_over() {
	let place = place();
	let steam = place.folders.home.join(STEAM);
	fs::create_dir_all(steam.join("steamapps")).unwrap();
	install(&steam, 1, "Own Game");
	let list = place.path("scratch");
	steam_root(&list, &[&place.folders.host_home.join(STEAM)]);
	fs::rename(
		list.join("steamapps/libraryfolders.vdf"),
		steam.join("steamapps/libraryfolders.vdf"),
	)
	.unwrap();
	let other = place
		.folders
		.home
		.join("snap/steam/common/.local/share/Steam/steamapps");
	fs::create_dir_all(&other).unwrap();
	fs::write(other.join("libraryfolders.vdf"), "\"libraryfolders\"\n{").unwrap();
	assert_eq!(place.titles(), ["Own Game"]);
}

/// The host's Steam may be anywhere; the console's is where Steam installs itself.
#[test]
fn a_steam_outside_the_home_folder_is_the_hosts() {
	let place = place();
	let elsewhere = place.path("disk/Steam");
	steam_root(&elsewhere, &[&elsewhere]);
	install(&elsewhere, 1, "Host's Game");
	assert_eq!(place.folders.steam(&config(&elsewhere)), place.folders.home.join(STEAM));
	assert!(place.folders.scan(&config(&elsewhere), &[]).applications().is_empty());
}

#[test]
fn a_console_starts_steam_as_the_configuration_does() {
	let application = |title: &str, command: &[&str], profile: Option<&str>| ApplicationConfig {
		title: title.into(),
		command: command.iter().map(|part| part.to_string()).collect(),
		profile: profile.map(str::to_owned),
		..Default::default()
	};
	let steam = ApplicationConfig {
		pre_command: vec![vec!["prepare".into()]],
		..application("My Steam", &["steam", "-gamepadui"], None)
	};
	let manual = [
		application("Browser", &["firefox"], None),
		application("Family", &["steam"], Some("family")),
		application("Lantern", &["steam", "steam://rungameid/7001"], None),
		steam.clone(),
	];
	assert_eq!(big_picture(&manual, &[]), steam);

	let mut flatpak = config(Path::new("/x"));
	flatpak.command = [
		"flatpak",
		"run",
		"com.valvesoftware.Steam",
		"steam://rungameid/{game_id}",
	]
	.map(String::from)
	.to_vec();
	let family = SteamApplicationScannerConfig {
		profile: Some("family".into()),
		..config(Path::new("/x"))
	};
	let scanners = [family, flatpak].map(ApplicationScannerConfig::Steam);
	assert_eq!(
		big_picture(&manual[..3], &scanners).command,
		["flatpak", "run", "com.valvesoftware.Steam", "steam://open/bigpicture"]
	);
	let default = crate::config::Config::default().applications.remove(0);
	assert_eq!(big_picture(&[], &[]), default);
}

#[test]
fn only_a_scanner_of_a_console_with_more_than_a_home_is_read_as_one() {
	let place = place();
	let state = place.path("state.toml");
	fs::write(
		&state,
		"[consoles.sam]\nname = 'Sam'\n[consoles.alex]\nshared_games = 'all'\n[consoles.kim]\nview = 'short'\n",
	)
	.unwrap();
	let files = ConsoleFiles {
		state,
		config: Default::default(),
	};
	let read_as_one = |console: Option<&str>| {
		let mut config = place.config();
		config.profile = console.map(str::to_owned);
		files.of(&ApplicationScannerConfig::Steam(config)).is_some()
	};
	assert!(!read_as_one(None), "the host's");
	assert!(!read_as_one(Some("bob")), "a profile from before there were consoles");
	assert!(!read_as_one(Some("sam")));
	assert!(read_as_one(Some("alex")) && read_as_one(Some("kim")));
}

/// A game in the console can write everything that is read here.
#[test]
fn files_that_are_none_and_links_out_of_the_console_are_not_read() {
	let place = place();
	let steam = place.folders.home.join(STEAM);
	let layer = place.path("consoles/alex/layers/shared-1");
	for library in [&steam, &layer] {
		fs::create_dir_all(library.join("steamapps")).unwrap();
	}
	install(&steam, 1, "Meadow Racer");
	install(&layer, 2, "Star Kitchen");
	// Another console's.
	let other = place.path("profiles/sam/.local/share/Steam");
	steam_root(&other, &[&other]);
	install(&other, 3, "Sam's Game");
	shortcuts(&other, "7", &[(0xf123_4567, "Sam's Shortcut")]);
	let pipe = |path: PathBuf| {
		let mode = rustix::fs::Mode::from_raw_mode(0o600);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, mode, 0).unwrap();
	};
	for library in [&steam, &layer] {
		pipe(library.join("steamapps/appmanifest_10.acf"));
		symlink("/dev/zero", library.join("steamapps/appmanifest_11.acf")).unwrap();
		symlink(
			other.join("steamapps/appmanifest_3.acf"),
			library.join("steamapps/appmanifest_3.acf"),
		)
		.unwrap();
	}
	pipe(steam.join("userdata/1/config/shortcuts.vdf"));
	pipe(steam.join("userdata/1/config/localconfig.vdf"));
	symlink(other.join("userdata/7"), steam.join("userdata/7")).unwrap();
	fs::create_dir_all(place.path("consoles/alex/layers")).unwrap();
	symlink(&other, place.path("consoles/alex/layers/link")).unwrap();

	let scan = |folders: ConsoleFolders, config| {
		let (done, result) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			let scan = folders.scan(&config, &[]);
			assert!(
				folders
					.read(&folders.home.join(STEAM).join("userdata/1/config/localconfig.vdf"), 100)
					.is_none()
			);
			done.send(scan)
		});
		result
			.recv_timeout(std::time::Duration::from_secs(20))
			.expect("it ends")
	};
	let found = scan(place.folders.clone(), place.config());
	let titles: Vec<_> = found.applications().into_iter().map(|game| game.title).collect();
	assert_eq!(titles, ["Meadow Racer", "Star Kitchen"]);
	// The same for its list of libraries.
	pipe(steam.join("steamapps/libraryfolders.vdf"));
	assert!(scan(place.folders.clone(), place.config()).failure.is_some());
}

/// The administrator, or Steam, may have put a library's `steamapps` on another disk.
#[test]
fn a_steamapps_folder_on_another_disk_is_read_if_the_console_sees_it() {
	let place = place();
	let steam = place.folders.home.join(STEAM);
	let host_steam = place.folders.host_home.join(STEAM);
	fs::create_dir_all(&steam).unwrap();
	let disk = place.path("disk");
	steam_root(&disk, &[&host_steam]);
	install(&disk, 1, "Meadow Racer");
	symlink(disk.join("steamapps"), steam.join("steamapps")).unwrap();
	let titles = |folders: &ConsoleFolders| {
		let scan = folders.scan(&place.config(), &[]);
		let failed = scan.failure.is_some();
		(
			failed,
			scan.applications()
				.into_iter()
				.map(|game| game.title)
				.collect::<Vec<_>>(),
		)
	};
	let whole = ConsoleFolders {
		layers: None,
		visible: None,
		..place.folders.clone()
	};
	let racer = || (false, vec!["Meadow Racer".to_string()]);
	assert_eq!(titles(&whole), racer());
	let targets = whole.watch_targets(&place.config(), &[]);
	assert!(
		targets.iter().any(|target| target.path == disk.join("steamapps")),
		"{targets:?}"
	);
	// The short view shows the disk only if it is one of the extra folders.
	assert_eq!(titles(&place.folders).1, Vec::<String>::new());
	let with_disk = ConsoleFolders {
		visible: Some(vec![disk.clone()]),
		..place.folders.clone()
	};
	assert_eq!(titles(&with_disk), racer());

	// By the path that the console knows, it is in the console's own home, never in the host's.
	let other = "Games/steamapps";
	fs::remove_file(steam.join("steamapps")).unwrap();
	symlink(place.folders.host_home.join(other), steam.join("steamapps")).unwrap();
	for (home, id, title) in [
		(&place.folders.host_home, 2, "Host's Game"),
		(&place.folders.home, 3, "Star Kitchen"),
	] {
		steam_root(&home.join("Games"), &[&host_steam]);
		install(&home.join("Games"), id, title);
	}
	assert_eq!(titles(&whole), (false, vec!["Star Kitchen".to_string()]));
	// Another way to write the host's home does not lead there either.
	fs::remove_file(steam.join("steamapps")).unwrap();
	symlink(&place.folders.host_home, place.path("alias")).unwrap();
	symlink(place.path("alias").join(other), steam.join("steamapps")).unwrap();
	assert_eq!(titles(&whole).1, Vec::<String>::new());
}
