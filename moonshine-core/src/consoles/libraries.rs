//! The Steam libraries that consoles share: where they are and what is installed in them. They
//! are only ever read.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use steamlocate::{Library, SteamDir};

use super::ConsolesConfig;
use crate::app_scanner::steam::is_tool;

/// Where Steam may live in a home folder, the usual place first.
const STEAM_FOLDERS: [&str; 6] = [
	super::files::STEAM,
	// Debian's own package.
	".steam/debian-installation",
	".steam/root",
	".steam/steam",
	".var/app/com.valvesoftware.Steam/.local/share/Steam",
	"snap/steam/common/.local/share/Steam",
];

/// Of the custom Proton versions in Steam's folder, what tells one version from another.
pub(super) const TOOL_FILES: [&str; 3] = ["version", "compatibilitytool.vdf", "toolmanifest.vdf"];
/// Custom Proton versions, beside `steamapps` in Steam's own folder.
pub(super) const TOOLS: &str = "compatibilitytools.d";

/// A Steam library folder of this PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SharedLibrary {
	/// As the configuration or Steam has it.
	pub configured: PathBuf,
	/// Without links. As configured while the folder is not there, such as on a disk that is not
	/// connected.
	pub path: PathBuf,
}

/// What tells one installation of an app from another: Steam's build, and the parts of the app
/// (such as a language or a DLC) with their versions.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Version {
	pub build: u64,
	pub depots: String,
}

/// An installed app, from its manifest.
#[derive(Clone, Debug)]
pub(super) struct App {
	pub title: String,
	/// Its folder in `common`.
	pub folder: PathBuf,
	pub version: Version,
	pub size: Option<u64>,
	/// Proton, a Steam runtime or what else only games use.
	pub tool: bool,
	/// Its files are complete and Steam is not replacing them at this moment.
	pub ready: bool,
	/// Steam has begun to update it.
	pub updating: bool,
}

/// The apps in a library by their ID. `None` for a manifest that cannot be read, for example
/// because Steam is writing it.
pub(super) type Apps = BTreeMap<u32, Option<App>>;

impl SharedLibrary {
	fn new(configured: PathBuf) -> Self {
		let path = configured.canonicalize().unwrap_or_else(|_| configured.clone());
		Self { configured, path }
	}

	/// What records know it by.
	pub fn name(&self) -> String {
		self.path.to_string_lossy().into_owned()
	}

	pub fn steamapps(&self) -> PathBuf {
		self.path.join("steamapps")
	}

	pub fn common(&self) -> PathBuf {
		self.steamapps().join("common")
	}

	/// What is installed in it. `None` when the folder is not there, which says nothing about its
	/// games: its disk may not be connected.
	pub fn apps(&self) -> Option<Apps> {
		self.common().is_dir().then(|| apps(&self.path)).flatten()
	}

	pub fn tools(&self) -> BTreeMap<String, String> {
		tools(&self.path)
	}
}

/// Whether custom Proton versions are in Steam's folder `steam`.
pub(super) fn has_tools(steam: &Path) -> bool {
	std::fs::read_dir(steam.join(TOOLS)).is_ok_and(|entries| entries.flatten().any(|entry| entry.path().is_dir()))
}

/// The custom Proton versions in Steam's folder `steam`, by the names of their folders, with
/// what tells one version from another.
pub(super) fn tools(steam: &Path) -> BTreeMap<String, String> {
	std::fs::read_dir(steam.join(TOOLS))
		.into_iter()
		.flatten()
		.flatten()
		.filter(|entry| entry.path().is_dir())
		.filter_map(|entry| {
			let mut files = String::new();
			for name in TOOL_FILES {
				if let Ok(content) = std::fs::read(entry.path().join(name)) {
					let _ = write!(files, "{name} {};", hex::encode(Sha256::digest(content)));
				}
			}
			Some((entry.file_name().into_string().ok()?, digest(&files)))
		})
		.collect()
}

/// 16 hex digits that stand for `text`, in every version of Pyroshine.
pub(super) fn digest(text: &str) -> String {
	hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// The shared libraries of the configuration, without repetitions. `home` is the one of the
/// account that runs Pyroshine. An error when Steam's list of libraries cannot be read, for
/// example because Steam is writing it.
pub(super) fn shared(config: &ConsolesConfig, home: &Path) -> Result<Vec<SharedLibrary>, String> {
	let folders = match config.library_folders()? {
		Some(folders) => folders,
		None => steam_libraries(home).map_err(|error| error.to_string())?,
	};
	let mut libraries: Vec<SharedLibrary> = Vec::new();
	for library in folders.into_iter().map(SharedLibrary::new) {
		if !libraries.iter().any(|known| known.path == library.path) {
			libraries.push(library);
		}
	}
	Ok(libraries)
}

/// Every library of the Steam in `home`.
fn steam_libraries(home: &Path) -> Result<Vec<PathBuf>, steamlocate::Error> {
	let steam = STEAM_FOLDERS
		.iter()
		.map(|folder| home.join(folder))
		.find(|folder| folder.join("steamapps").is_dir());
	let Some(steam) = steam else {
		return Ok(Vec::new());
	};
	let mut libraries = vec![steam.clone()];
	// A Steam that has only its own folder may not have a list yet.
	if steam.join("steamapps/libraryfolders.vdf").exists() {
		libraries.extend(SteamDir::from_dir(&steam)?.library_paths()?);
	}
	Ok(libraries)
}

/// Steam's own folder in a console's `home`, relative to it: where it is, or for a home without
/// Steam where the host's is.
pub(super) fn steam_folder(home: &Path, host_home: Option<&Path>) -> &'static Path {
	let installed = |home: &Path| {
		STEAM_FOLDERS[..2]
			.iter()
			.find(|folder| home.join(folder).join("steamapps").is_dir())
	};
	Path::new(
		installed(home)
			.or_else(|| host_home.and_then(installed))
			.unwrap_or(&STEAM_FOLDERS[0]),
	)
}

/// What is installed in the library at `library`. `None` when it cannot be read.
pub(super) fn apps(library: &Path) -> Option<Apps> {
	let found = Library::from_dir(library).ok()?;
	let read = |id: u32| {
		let app = found.app(id)?.ok()?;
		let folder = PathBuf::from(&app.install_dir);
		let inside = folder.components().all(|part| matches!(part, Component::Normal(_)));
		if folder.as_os_str().is_empty() || !inside {
			tracing::warn!(app = id, folder = %folder.display(), "Ignoring a Steam app with an unusable folder");
			return None;
		}
		let title = app.name.clone().unwrap_or_else(|| id.to_string());
		let flags = app.state_flags.map_or(0, |flags| flags.0);
		let mut depots = String::new();
		for (depot, installed) in &app.installed_depots {
			let _ = write!(depots, "{depot}:{};", installed.manifest);
		}
		Some(App {
			tool: is_tool(&title)
				|| found
					.path()
					.join("steamapps/common")
					.join(&folder)
					.join("toolmanifest.vdf")
					.is_file(),
			title,
			folder,
			version: Version {
				build: app.build_id.unwrap_or_default(),
				depots: digest(&depots),
			},
			size: app.size_on_disk,
			ready: is_ready(flags),
			updating: flags & (UPDATE_RUNNING | UPDATE_STARTED) != 0,
		})
	};
	Some(found.app_ids().iter().map(|&id| (id, read(id))).collect())
}

const UPDATE_RUNNING: u64 = 1 << 8;
const UPDATE_STARTED: u64 = 1 << 10;

/// From a manifest's `StateFlags` (Steam's `EAppState`). An installed game stays complete while
/// Steam downloads an update for it, until it puts the new files in place.
fn is_ready(flags: u64) -> bool {
	const FULLY_INSTALLED: u64 = 1 << 2;
	const FILES_MISSING: u64 = 1 << 5;
	const UNINSTALLING: u64 = 1 << 11;
	const COMMITTING: u64 = 1 << 22;
	flags & FULLY_INSTALLED != 0 && flags & (FILES_MISSING | UNINSTALLING | COMMITTING) == 0
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::app_scanner::steam::tests::{install, steam_root};

	#[test]
	fn the_libraries_are_steams_or_the_configured_ones() {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path().canonicalize().unwrap();
		let (home, games) = (root.join("home"), root.join("games"));
		let steam = home.join(".local/share/Steam");
		assert_eq!(shared(&Default::default(), &home), Ok(Vec::new()), "no Steam");
		steam_root(&steam, &[&steam, &games]);
		std::fs::create_dir_all(home.join(".steam")).unwrap();
		std::os::unix::fs::symlink(&steam, home.join(".steam/root")).unwrap();
		let paths = |config: &str| {
			let config: ConsolesConfig = toml::from_str(config).unwrap();
			let libraries = shared(&config, &home).unwrap();
			libraries.into_iter().map(|library| library.path).collect::<Vec<_>>()
		};
		assert_eq!(paths(""), [steam.clone(), games.clone()]);
		assert_eq!(paths("shared_libraries = []"), Vec::<PathBuf>::new());
		// A link is the library it leads to; a folder that is not there keeps its name.
		let link = home.join(".steam/root").display().to_string();
		let config = format!(
			"shared_libraries = ['{link}', '{}', '/missing/library']",
			steam.display()
		);
		assert_eq!(paths(&config), [steam.clone(), "/missing/library".into()]);
		// Steam is writing its list.
		std::fs::write(steam.join("steamapps/libraryfolders.vdf"), "\"libraryfolders\"\n{").unwrap();
		assert!(shared(&Default::default(), &home).is_err());
	}

	#[test]
	fn a_console_has_steam_where_it_is_installed() {
		let folder = tempfile::tempdir().unwrap();
		let (host, console) = (folder.path().join("host"), folder.path().join("console"));
		assert_eq!(steam_folder(&console, Some(&host)), Path::new(".local/share/Steam"));
		std::fs::create_dir_all(host.join(".steam/debian-installation/steamapps")).unwrap();
		assert_eq!(
			steam_folder(&console, Some(&host)),
			Path::new(".steam/debian-installation")
		);
		std::fs::create_dir_all(console.join(".local/share/Steam/steamapps")).unwrap();
		assert_eq!(steam_folder(&console, Some(&host)), Path::new(".local/share/Steam"));
	}

	#[test]
	fn apps_are_read_from_their_manifests() {
		let folder = tempfile::tempdir().unwrap();
		let library = SharedLibrary::new(folder.path().to_path_buf());
		assert!(library.apps().is_none(), "nothing is there");
		std::fs::create_dir_all(library.common().join("Runtime")).unwrap();
		install(folder.path(), 10, "Meadow Racer");
		install(folder.path(), 11, "Runtime");
		install(folder.path(), 12, "..");
		std::fs::write(library.common().join("Runtime/toolmanifest.vdf"), "").unwrap();
		std::fs::write(library.steamapps().join("appmanifest_13.acf"), "\"AppState\"\n{").unwrap();
		let apps = library.apps().unwrap();
		let game = apps[&10].as_ref().unwrap();
		assert_eq!(
			(game.title.as_str(), game.tool, game.ready),
			("Meadow Racer", false, true)
		);
		assert!(apps[&11].as_ref().unwrap().tool);
		assert!(apps[&12].is_none(), "its folder would be outside");
		assert!(apps[&13].is_none(), "half written");
	}

	#[test]
	fn a_game_is_complete_until_an_update_is_put_in_place() {
		assert!(is_ready(4));
		// Update required, and one that downloads.
		assert!(is_ready(6) && is_ready(4 | 2 | 256 | 1024 | 1 << 20));
		assert!(!is_ready(1026), "the first installation");
		assert!(!is_ready(4 | 1 << 22));
		assert!(!is_ready(4 | 2048) && !is_ready(0));
	}
}
