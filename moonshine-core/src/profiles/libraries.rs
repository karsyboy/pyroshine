//! The Steam libraries that profiles share: where they are and what is installed in them. They
//! are only ever read.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use steamlocate::SteamDir;

use super::ProfilesConfig;
use super::steam_files::{LONGEST_MANIFEST, MOST_APPS, MOST_MANIFEST_BYTES, Manifest, app_of};
use crate::app_scanner::steam::is_tool;
use crate::untrusted::{Folder, is_inside, read_file};

/// Where Steam may live in a home folder, the usual place first.
pub(crate) const STEAM_FOLDERS: [&str; 6] = [
	super::files::STEAM,
	// Debian's own package.
	".steam/debian-installation",
	".steam/root",
	".steam/steam",
	".var/app/com.valvesoftware.Steam/.local/share/Steam",
	"snap/steam/common/.local/share/Steam",
];

/// What Proton versions and Steam's runtimes have in their folder.
const TOOL_MANIFEST: &str = "toolmanifest.vdf";
/// The longest of [`TOOL_FILES`] that is read, in bytes.
const LONGEST_TOOL_FILE: u64 = 1 << 20;
/// Of the custom Proton versions in Steam's folder, what tells one version from another.
pub(super) const TOOL_FILES: [&str; 3] = ["version", "compatibilitytool.vdf", TOOL_MANIFEST];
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
	/// Its folder in `common`, usually with one part. Another app's may be in it.
	pub folder: PathBuf,
	pub version: Version,
	pub size: Option<u64>,
	/// Proton, a Steam runtime or what else only games use.
	pub tool: bool,
	/// Its files are complete and Steam is not replacing them at this moment.
	pub ready: bool,
	/// Steam has begun to update it.
	pub updating: bool,
	/// Steam does nothing with its files, though it may know of an update or run the game.
	pub settled: bool,
}

/// The apps in a library by their ID. `None` for a manifest that cannot be read, for example
/// because Steam is writing it.
pub(super) type Apps = BTreeMap<u32, Option<App>>;

impl App {
	/// Whether files of both may be in the same folder.
	pub fn shares_folder_with(&self, other: &Self) -> bool {
		self.folder.starts_with(&other.folder) || other.folder.starts_with(&self.folder)
	}
}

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

/// The custom Proton versions in this PC's Steam folder `steam`, by the names of their folders,
/// with what tells one version from another.
fn tools(steam: &Path) -> BTreeMap<String, String> {
	std::fs::read_dir(steam.join(TOOLS))
		.into_iter()
		.flatten()
		.flatten()
		.filter(|entry| entry.path().is_dir())
		.filter_map(|entry| {
			let version = version_of_tool(|name| read_file(&entry.path().join(name), LONGEST_TOOL_FILE).ok());
			Some((entry.file_name().into_string().ok()?, version))
		})
		.collect()
}

/// What tells the version of a custom Proton version, with a function that reads its files.
fn version_of_tool(read: impl Fn(&str) -> Option<Vec<u8>>) -> String {
	let mut files = String::new();
	for name in TOOL_FILES {
		if let Some(content) = read(name) {
			let _ = write!(files, "{name} {};", hex::encode(Sha256::digest(content)));
		}
	}
	digest(&files)
}

/// The version of the tool `name` that a person has in a profile's `tools`. `None` when there is
/// none, or only some files of one.
pub(super) fn own_tool(tools: &Folder, name: &str) -> Option<String> {
	let folder = tools.folder(OsStr::new(name)).ok()??;
	let read = |name: &str| folder.read(OsStr::new(name), LONGEST_TOOL_FILE).ok()?;
	let complete = TOOL_FILES[1..].iter().all(|name| read(name).is_some());
	complete.then(|| version_of_tool(read))
}

/// 16 hex digits that stand for `text`, in every version of Pyroshine.
pub(super) fn digest(text: &str) -> String {
	hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// The shared libraries of the configuration, without repetitions. `home` is the one of the
/// account that runs Pyroshine. An error when Steam's list of libraries cannot be read, for
/// example because Steam is writing it.
pub(super) fn shared(config: &ProfilesConfig, home: &Path) -> Result<Vec<SharedLibrary>, String> {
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
	// When nobody can say, reading it is the error.
	if steam.join("steamapps/libraryfolders.vdf").try_exists().unwrap_or(true) {
		libraries.extend(SteamDir::from_dir(&steam)?.library_paths()?);
	}
	Ok(libraries)
}

/// Steam's own folder in a profile's `home`, relative to it: where it is, or for a home without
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

/// What is installed in the library of this PC at `library`. `None` when it cannot be read.
pub(super) fn apps(library: &Path) -> Option<Apps> {
	let steamapps = library.join("steamapps");
	let read = |name: &OsStr| read_file(&steamapps.join(name), LONGEST_MANIFEST);
	let is_tool = |folder: &Path| steamapps.join("common").join(folder).join(TOOL_MANIFEST).is_file();
	apps_in(&Folder::open(&steamapps).ok()?, &read, &is_tool)
}

/// What is installed in a library of a profile, whose `steamapps` folder this is.
pub(super) fn own_apps(steamapps: &Folder) -> Option<Apps> {
	let read = |name: &OsStr| Ok(steamapps.read(name, LONGEST_MANIFEST)?.unwrap_or_default());
	let is_tool = |folder: &Path| {
		let folder = steamapps.walk(&Path::new("common").join(folder)).ok().flatten();
		let found = folder.and_then(|folder| folder.find(OsStr::new(TOOL_MANIFEST)).ok()?);
		found.is_some_and(|found| found.is_file())
	};
	apps_in(steamapps, &read, &is_tool)
}

fn apps_in(
	steamapps: &Folder,
	read: &dyn Fn(&OsStr) -> io::Result<Vec<u8>>,
	has_tool_manifest: &dyn Fn(&Path) -> bool,
) -> Option<Apps> {
	let mut apps = Apps::new();
	let mut unreadable = Vec::new();
	let mut bytes = 0;
	for name in steamapps.names().ok()? {
		let name = name.ok()?;
		let id = name.to_str().and_then(app_of);
		let Some(id) = id else {
			continue;
		};
		if apps.len() == MOST_APPS {
			tracing::warn!("Ignoring the rest of a Steam library with more than {MOST_APPS} apps");
			break;
		}
		if bytes > MOST_MANIFEST_BYTES {
			// As one that cannot be read: the app is there.
			apps.insert(id, None);
			continue;
		}
		let content = read(&name);
		// One that is too long was read up to the limit.
		bytes += content
			.as_ref()
			.map_or(LONGEST_MANIFEST, |content| content.len() as u64);
		let manifest = match content {
			Ok(content) => String::from_utf8(content).ok().and_then(|text| Manifest::read(&text)),
			Err(error) => {
				unreadable.push((id, error));
				None
			},
		};
		apps.insert(id, manifest.and_then(|manifest| app(id, manifest, has_tool_manifest)));
	}
	if let Some((id, error)) = unreadable.first() {
		tracing::warn!(
			app = id,
			count = unreadable.len(),
			"Cannot read manifests of Steam apps: {error}"
		);
	}
	Some(apps)
}

fn app(id: u32, manifest: Manifest, has_tool_manifest: &dyn Fn(&Path) -> bool) -> Option<App> {
	// Written in one way only, as it is compared and recorded.
	let folder: PathBuf = Path::new(&manifest.folder).components().collect();
	if !is_inside(&folder) {
		tracing::debug!(app = id, folder = %folder.display(), "Ignoring a Steam app with an unusable folder");
		return None;
	}
	let title = manifest.name.unwrap_or_else(|| id.to_string());
	let mut depots = String::new();
	for (depot, version) in manifest.depots {
		let _ = write!(depots, "{depot}:{version};");
	}
	Some(App {
		tool: is_tool(&title) || has_tool_manifest(&folder),
		title,
		folder,
		version: Version {
			build: manifest.build,
			depots: digest(&depots),
		},
		size: manifest.size,
		ready: is_ready(manifest.flags),
		updating: manifest.flags & (UPDATE_RUNNING | UPDATE_STARTED) != 0,
		settled: is_ready(manifest.flags) && manifest.flags & !SETTLED == 0,
	})
}

/// Installed, an update that is required, queued or optional, and running.
const SETTLED: u64 = 1 << 2 | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 6;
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

	/// Also of manifests that are too long, which are read up to the limit.
	#[test]
	fn a_library_is_read_up_to_a_limit() {
		let folder = tempfile::tempdir().unwrap();
		let most = (MOST_MANIFEST_BYTES / LONGEST_MANIFEST) as usize;
		for app in 0..most + 50 {
			std::fs::write(folder.path().join(format!("appmanifest_{app}.acf")), "").unwrap();
		}
		let reads = std::cell::Cell::new(0);
		let read = |_: &OsStr| {
			reads.set(reads.get() + 1);
			Err(io::ErrorKind::FileTooLarge.into())
		};
		let apps = apps_in(&Folder::open(folder.path()).unwrap(), &read, &|_| false).unwrap();
		assert_eq!((apps.len(), reads.get()), (most + 50, most + 1), "each is still known");
	}

	/// Otherwise the games in the other libraries would seem to be gone.
	#[test]
	fn a_list_that_cannot_be_looked_at_is_an_error() {
		use std::os::unix::fs::PermissionsExt;
		let home = tempfile::tempdir().unwrap();
		let steam = home.path().join(".local/share/Steam");
		steam_root(&steam, &[&steam, &home.path().join("games")]);
		let steamapps = steam.join("steamapps");
		let allow = |mode| std::fs::set_permissions(&steamapps, std::fs::Permissions::from_mode(mode)).unwrap();
		allow(0o000);
		let found = shared(&Default::default(), home.path());
		allow(0o700);
		assert!(found.is_err(), "{found:?}");
	}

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
			let config: ProfilesConfig = toml::from_str(config).unwrap();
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
	fn a_profile_has_steam_where_it_is_installed() {
		let folder = tempfile::tempdir().unwrap();
		let (host, profile) = (folder.path().join("host"), folder.path().join("profile"));
		assert_eq!(steam_folder(&profile, Some(&host)), Path::new(".local/share/Steam"));
		std::fs::create_dir_all(host.join(".steam/debian-installation/steamapps")).unwrap();
		assert_eq!(
			steam_folder(&profile, Some(&host)),
			Path::new(".steam/debian-installation")
		);
		std::fs::create_dir_all(profile.join(".local/share/Steam/steamapps")).unwrap();
		assert_eq!(steam_folder(&profile, Some(&host)), Path::new(".local/share/Steam"));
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
		// The profile's own ones are read the same way.
		let own = own_apps(&Folder::open(&library.steamapps()).unwrap()).unwrap();
		assert_eq!(own[&10].as_ref().unwrap().version, game.version);
		assert!(own[&11].as_ref().unwrap().tool && own[&12].is_none() && own[&13].is_none());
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
