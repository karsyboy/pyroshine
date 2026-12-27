//! Brings what a console has of the shared libraries in step with them, while nothing runs in it.
//!
//! The shared libraries are only read. In the console's own files this changes the manifests of
//! shared games, which make them installed for the console's Steam, the list of its library
//! folders, and its layers over the games. Prefixes, saves in them, shader caches and downloads
//! are never touched. What to do with a game is decided by [`decide`].

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

use moonshine_management::dto::SharedGames;
use serde::{Deserialize, Serialize};

use super::layer::{self, Changes};
use super::libraries::{self, App, Apps, SharedLibrary, TOOLS, Version, digest};
use super::steam_files;
use crate::app_scanner::watch::{Filter, WatchTarget, fingerprint};
use crate::sandbox::layers::LayerMount;
use crate::sandbox::view::OwnFolder;

/// Counts up when a sync does something else than before, so that it runs once more.
const RECORD_VERSION: u32 = 1;
const LIBRARY_LIST: &str = "libraryfolders.vdf";
/// In a console's layers: the shared files that the console has its own version of.
const CHANGES: &str = "changes.toml";
/// In a console's layers while its games may have changed files since the last sync.
const PLAYED: &str = "played";
/// In a console's layers, for the kernel's use.
const WORK: &str = "work";
/// The same in its home folder, when its layers are on another file system.
const WORK_IN_HOME: &str = ".pyroshine-work";

#[derive(Debug, thiserror::Error)]
pub(super) enum SyncError {
	#[error("{} is a link. A console can use shared games only in folders of its own", .0.display())]
	Linked(PathBuf),
	#[error("the shared library {} and the console's folder {} are inside one another", shared.display(), own.display())]
	Nested { shared: PathBuf, own: PathBuf },
	#[error("cannot {action} {}: {source}", path.display())]
	Files {
		action: &'static str,
		path: PathBuf,
		source: io::Error,
	},
	/// The source names the file.
	#[error("cannot change the console's files: {0}")]
	Layer(io::Error),
}

fn failed<'a>(action: &'static str, path: &'a Path) -> impl Fn(io::Error) -> SyncError + 'a {
	move |source| SyncError::Files {
		action,
		path: path.to_path_buf(),
		source,
	}
}

/// The folders of one console.
#[derive(Clone, Debug)]
pub(super) struct ConsoleFolders {
	pub home: PathBuf,
	pub layers: PathBuf,
	pub record: PathBuf,
	/// The home of the account that runs Pyroshine, whose path the console's has in the sandbox.
	pub host_home: PathBuf,
}

/// What the last sync did, in `shared.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Record {
	#[serde(default)]
	version: u32,
	/// Stands for everything a sync goes by. While it is the same, there is nothing to do.
	#[serde(default)]
	state: String,
	#[serde(default)]
	library: Vec<LibraryRecord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LibraryRecord {
	path: PathBuf,
	configured: PathBuf,
	/// The shared games that the console has, by app ID, and which installation it got.
	#[serde(default)]
	apps: BTreeMap<String, Version>,
	/// The same for custom Proton versions, by the names of their folders.
	#[serde(default)]
	tools: BTreeMap<String, String>,
}

/// The files that the console changed, by library and the game's folder. Those of a game that the
/// console does not have any more stay, for when it gets it again.
type AllChanges = BTreeMap<String, BTreeMap<String, Changes>>;

/// A shared library in a console.
#[derive(Clone, Debug)]
struct Place {
	library: SharedLibrary,
	/// The console's own folder for it, with a `steamapps`.
	own: PathBuf,
	/// The library's path in the console.
	at: PathBuf,
	/// Names the library in the console's layers.
	key: String,
	in_home: bool,
}

impl Place {
	fn steamapps(&self) -> PathBuf {
		self.own.join("steamapps")
	}

	fn common(&self) -> PathBuf {
		self.own.join("steamapps/common")
	}

	fn manifest(&self, app: u32) -> PathBuf {
		self.steamapps().join(manifest_name(app))
	}
}

fn manifest_name(app: u32) -> String {
	format!("appmanifest_{app}.acf")
}

/// What a console got of a shared library: the shared installation of each game that it has.
pub(super) type Given = BTreeMap<(PathBuf, u32), Version>;

/// How a console uses the shared games from now on.
#[derive(Clone, Debug, Default)]
pub(super) struct Synced {
	/// The console's own folders for the libraries outside of the home, each at the library's
	/// path. Of these at least `steamapps` belongs at its place.
	pub libraries: Vec<OwnFolder>,
	pub folders: Vec<OwnFolder>,
	pub layers: Vec<LayerMount>,
	pub given: Given,
	/// It did something, so that the layers may hold copies now.
	pub changed: bool,
}

/// What to do with a shared game in a console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
	/// The shared installation wins: its manifest and its files.
	Take,
	/// The console has the shared installation.
	Same,
	/// The console's own Steam is ahead, or installed the game its own way.
	Leave,
}

/// `mine` is the installation that the console has, and `given` the one that the last sync gave
/// it: while they are the same, the console did not change the game.
pub(super) fn decide(shared: &Version, mine: Option<&Version>, given: Option<&Version>) -> Decision {
	let Some(mine) = mine else {
		return Decision::Take;
	};
	if mine == shared {
		Decision::Same
	} else if given == Some(mine) || mine.build < shared.build {
		Decision::Take
	} else {
		Decision::Leave
	}
}

fn chosen(games: &SharedGames, id: u32, app: &App) -> bool {
	match games {
		SharedGames::All => true,
		SharedGames::None => false,
		// What the games need comes with them.
		SharedGames::Only(list) => !list.is_empty() && (app.tool || list.contains(&id)),
	}
}

/// Whether a console with this choice has shared games at all.
pub(super) fn any_chosen(games: &SharedGames) -> bool {
	match games {
		SharedGames::All => true,
		SharedGames::None => false,
		SharedGames::Only(list) => !list.is_empty(),
	}
}

/// What a console's layers call the library at `path`, which has no links in it.
fn key_of(path: &Path) -> String {
	let name = path.file_name().unwrap_or_default().to_string_lossy();
	let name: String = name
		.chars()
		.map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
		.take(32)
		.collect();
	format!("{name}-{}", digest(&path.to_string_lossy()))
}

/// Where a console with these `layers` keeps its own files for the shared library at `path`.
pub(crate) fn own_library(layers: &Path, path: &Path) -> PathBuf {
	layers.join(key_of(path))
}

impl ConsoleFolders {
	fn place(&self, library: SharedLibrary) -> Place {
		let host_home = self.host_home.canonicalize().unwrap_or_else(|_| self.host_home.clone());
		let key = key_of(&library.path);
		match library.path.strip_prefix(&host_home) {
			Ok(inside) => Place {
				own: self.home.join(inside),
				at: self.host_home.join(inside),
				in_home: true,
				key,
				library,
			},
			Err(_) => Place {
				own: own_library(&self.layers, &library.path),
				at: library.path.clone(),
				in_home: false,
				key,
				library,
			},
		}
	}

	/// Steam's own folder, relative to the home.
	fn steam(&self) -> &'static Path {
		libraries::steam_folder(&self.home, Some(&self.host_home))
	}

	fn read_record(&self) -> Record {
		let text = match std::fs::read_to_string(&self.record) {
			Ok(text) => text,
			Err(error) => {
				if error.kind() != io::ErrorKind::NotFound {
					tracing::warn!(path = %self.record.display(), %error, "Cannot read the record of a console's shared games");
				}
				return Record::default();
			},
		};
		toml::from_str(&text).unwrap_or_else(|error| {
			tracing::warn!(path = %self.record.display(), %error, "Ignoring an unreadable record of a console's shared games");
			Record::default()
		})
	}

	fn read_changes(&self) -> AllChanges {
		let path = self.layers.join(CHANGES);
		let Ok(text) = std::fs::read_to_string(&path) else {
			return AllChanges::new();
		};
		toml::from_str(&text).unwrap_or_else(|error| {
			tracing::warn!(path = %path.display(), %error, "Ignoring an unreadable record of a console's own files");
			AllChanges::new()
		})
	}

	fn write_changes(&self, changes: &AllChanges) -> Result<(), SyncError> {
		let path = self.layers.join(CHANGES);
		if changes.is_empty() {
			return remove(&path);
		}
		let text = toml::to_string(changes).map_err(|error| failed("write", &path)(io::Error::other(error)))?;
		crate::durable::replace(&path, text.as_bytes()).map_err(failed("write", &path))
	}

	/// The place of a library in the record of changed files.
	fn place_of(&self, library: &str) -> Result<Place, SyncError> {
		let place = self.place(SharedLibrary {
			configured: library.into(),
			path: library.into(),
		});
		self.check_place(&place)?;
		Ok(place)
	}

	/// Take the files out of the record that the console does not have its own version of any more.
	fn forget_missing(&self, changes: &mut AllChanges) -> Result<(), SyncError> {
		for (library, folders) in changes.iter_mut() {
			let Ok(place) = self.place_of(library) else {
				// Not the console's files any more.
				folders.clear();
				continue;
			};
			let own = place.common();
			for (folder, files) in folders.iter_mut() {
				let own = own.join(folder);
				files.retain(|name, _| layer::stamp(&own.join(name)).is_some());
			}
			folders.retain(|_, files| !files.is_empty());
		}
		changes.retain(|_, folders| !folders.is_empty());
		Ok(())
	}

	/// Its games are about to run, and may change files.
	pub fn begin(&self) -> Result<(), SyncError> {
		let path = self.layers.join(PLAYED);
		std::fs::write(&path, "").map_err(failed("write", &path))
	}

	/// Refuse to change the console's folder for `place` when a link in it leads elsewhere, or when
	/// it holds the shared one or is in it: the files would not be the console's.
	fn check_place(&self, place: &Place) -> Result<(), SyncError> {
		let base = if place.in_home { &self.home } else { &self.layers };
		refuse_links(base, &place.common())?;
		refuse_nested(&place.common(), &place.library.common())
	}

	/// Everything in the shared libraries that a sync goes by, by the times and sizes of files.
	fn shared_state(&self, places: &[Place], games: &SharedGames) -> u64 {
		let mut targets = Vec::new();
		for Place { library, .. } in places {
			targets.push(WatchTarget::directory(library.steamapps(), Filter::Suffix(".acf")));
			targets.extend(tool_targets(&library.path.join(TOOLS)));
		}
		let mut hasher = DefaultHasher::new();
		RECORD_VERSION.hash(&mut hasher);
		format!("{games:?}").hash(&mut hasher);
		for place in places {
			(&place.own, &place.at, place.library.common().is_dir()).hash(&mut hasher);
		}
		fingerprint(&targets).hash(&mut hasher);
		hasher.finish()
	}

	/// The same for the console.
	fn own_state(&self, places: &[Place]) -> u64 {
		let steam = self.home.join(self.steam());
		let mut targets = vec![
			WatchTarget::directory(steam.join("steamapps"), Filter::Names(&[LIBRARY_LIST])),
			WatchTarget::directory(steam.join("config"), Filter::Names(&[LIBRARY_LIST])),
		];
		targets.extend(
			places
				.iter()
				.map(|place| WatchTarget::directory(place.steamapps(), Filter::Suffix(".acf"))),
		);
		fingerprint(&targets)
	}

	/// The shared files that the console has its own version of, as they are now. The host's own
	/// play can change them without an update.
	fn changed_state(&self, places: &[Place], changes: &AllChanges) -> u64 {
		let mut hasher = DefaultHasher::new();
		for (path, folders) in changes {
			let Some(place) = places.iter().find(|place| place.library.name() == *path) else {
				continue;
			};
			for (folder, files) in folders {
				let shared = place.library.common().join(folder);
				for name in files.keys() {
					(folder, name, layer::stamp(&shared.join(name))).hash(&mut hasher);
				}
			}
		}
		hasher.finish()
	}

	/// Bring the console in step with `shared`, the libraries of the configuration. Blocking. No
	/// session may run in the console.
	///
	/// Without the list of `shared` libraries, because Steam is writing it, they are the ones of
	/// the last sync.
	pub fn sync(&self, shared: Option<Vec<SharedLibrary>>, games: &SharedGames) -> Result<Synced, SyncError> {
		let record = self.read_record();
		let shared = shared.unwrap_or_else(|| {
			let known = record.library.iter();
			known
				.map(|known| SharedLibrary {
					configured: known.configured.clone(),
					path: known.path.clone(),
				})
				.collect()
		});
		// A disk that is not connected leaves only the name that the configuration has for it.
		let shared: Vec<_> = shared
			.into_iter()
			.filter(|_| any_chosen(games))
			.map(|library| {
				let known = record
					.library
					.iter()
					.find(|known| known.configured == library.configured && !library.path.is_dir());
				let path = known.map_or(library.path, |known| known.path.clone());
				SharedLibrary { path, ..library }
			})
			.collect();
		let places: Vec<_> = shared.into_iter().map(|library| self.place(library)).collect();
		for place in &places {
			self.check_place(place)?;
		}

		let known = self.read_changes();
		let before = self.shared_state(&places, games);
		let state = |changes: &AllChanges| {
			let (own, changed) = (self.own_state(&places), self.changed_state(&places, changes));
			format!("{before:016x}{own:016x}{changed:016x}")
		};
		let played = self.layers.join(PLAYED);
		if record.version == RECORD_VERSION && !played.exists() && record.state == state(&known) {
			let given = given(&record);
			return self.mounts(&places, given, false);
		}

		let mut changes = known.clone();
		let library = self.apply(&places, &record.library, &mut changes, games)?;
		self.forget_missing(&mut changes)?;
		if changes != known {
			self.write_changes(&changes)?;
		}
		let new = Record {
			version: RECORD_VERSION,
			state: state(&changes),
			library,
		};
		if new.library.is_empty() && !any_chosen(games) {
			remove(&self.record)?;
		} else {
			let text = toml::to_string(&new).map_err(|error| failed("write", &self.record)(io::Error::other(error)))?;
			crate::durable::replace(&self.record, text.as_bytes()).map_err(failed("write", &self.record))?;
		}
		remove(&played)?;
		self.mounts(&places, given(&new), true)
	}

	fn apply(
		&self,
		places: &[Place],
		recorded: &[LibraryRecord],
		changes: &mut AllChanges,
		games: &SharedGames,
	) -> Result<Vec<LibraryRecord>, SyncError> {
		let mut libraries = Vec::new();
		for place in places {
			let known = recorded.iter().find(|known| known.path == place.library.path);
			libraries.push(LibrarySync {
				shared: place.library.apps(),
				own: libraries::apps(&place.own).unwrap_or_default(),
				record: known.cloned().unwrap_or_else(|| LibraryRecord {
					path: place.library.path.clone(),
					configured: place.library.configured.clone(),
					apps: BTreeMap::new(),
					tools: BTreeMap::new(),
				}),
				changes: changes.remove(&place.library.name()).unwrap_or_default(),
				first: known.is_none(),
				place,
			});
		}
		let steam = self.home.join(self.steam());
		// Libraries that are not shared any more.
		let mut unlisted = Vec::new();
		for known in recorded {
			if places.iter().any(|place| place.library.path == known.path) {
				continue;
			}
			let place = self.place(SharedLibrary {
				configured: known.configured.clone(),
				path: known.path.clone(),
			});
			self.check_place(&place)?;
			let mut library = LibrarySync {
				shared: Some(place.library.apps().unwrap_or_default()),
				own: libraries::apps(&place.own).unwrap_or_default(),
				record: known.clone(),
				changes: changes.get(&place.library.name()).cloned().unwrap_or_default(),
				first: false,
				place: &place,
			};
			library.withdraw(&SharedGames::None)?;
			self.sync_tools(&place, &known.tools, BTreeMap::new(), &steam)?;
			unlisted.push(place.at.to_string_lossy().into_owned());
		}
		// What leaves one library may come from another now.
		for library in &mut libraries {
			library.withdraw(games)?;
		}
		let mut installed: BTreeSet<u32> = libraries::apps(&steam).unwrap_or_default().into_keys().collect();
		installed.extend(libraries.iter().flat_map(|library| library.own.keys().copied()));
		for library in &mut libraries {
			library.give(games, &mut installed)?;
		}
		self.give_tools(&mut libraries, &steam)?;
		self.list_libraries(places, &unlisted)?;
		let mut records = Vec::new();
		for library in libraries {
			if !library.changes.is_empty() {
				changes.insert(library.place.library.name(), library.changes);
			}
			records.push(library.record);
		}
		Ok(records)
	}

	/// Custom Proton versions: the ones of the first library that has any.
	fn give_tools(&self, libraries: &mut [LibrarySync], steam: &Path) -> Result<(), SyncError> {
		let mut others_have_them = false;
		for library in libraries {
			// Its disk may not be connected.
			if library.shared.is_some() {
				let tools = if others_have_them {
					BTreeMap::new()
				} else {
					library.place.library.tools()
				};
				others_have_them |= !tools.is_empty();
				library.record.tools = self.sync_tools(library.place, &library.record.tools, tools, steam)?;
			}
		}
		Ok(())
	}

	/// Bring the custom Proton versions in step with `shared`, those in the library of `place`,
	/// and return which ones the console got. A console changes nothing in them that is worth
	/// keeping.
	fn sync_tools(
		&self,
		place: &Place,
		given: &BTreeMap<String, String>,
		mut shared: BTreeMap<String, String>,
		steam: &Path,
	) -> Result<BTreeMap<String, String>, SyncError> {
		let names: BTreeSet<String> = given.keys().chain(shared.keys()).cloned().collect();
		if names.is_empty() {
			return Ok(shared);
		}
		let (own, below) = (steam.join(TOOLS), place.library.path.join(TOOLS));
		refuse_links(&self.home, &own)?;
		refuse_nested(&own, &below)?;
		let mine = libraries::tools(steam);
		for name in names {
			let version = shared.get(&name);
			if version.is_some() && version == given.get(&name) {
				continue;
			}
			let folder = own.join(&name);
			let complete = libraries::TOOL_FILES[1..]
				.iter()
				.all(|file| folder.join(file).is_file());
			if !given.contains_key(&name) && complete && mine.get(&name) != version {
				// Another tool of the person's own with the same name.
				layer::keep_apart(&folder).map_err(SyncError::Layer)?;
				shared.remove(&name);
			} else {
				layer::take_back_tool(&folder, &below.join(&name)).map_err(SyncError::Layer)?;
			}
		}
		Ok(shared)
	}

	/// Tell the console's Steam where the shared libraries are, and where none is any more.
	fn list_libraries(&self, places: &[Place], unlisted: &[String]) -> Result<(), SyncError> {
		let steam = self.steam();
		let own = self.host_home.join(steam);
		let add: Vec<_> = places
			.iter()
			.filter(|place| place.at != own && place.library.common().is_dir())
			.map(|place| place.at.to_string_lossy().into_owned())
			.collect();
		let steam = self.home.join(steam);
		// Steam reads the first one and keeps both.
		for (folder, needed) in [("steamapps", !places.is_empty()), ("config", false)] {
			let path = steam.join(folder).join(LIBRARY_LIST);
			refuse_links(&self.home, &path)?;
			let text = match std::fs::read_to_string(&path) {
				Ok(text) => Some(text),
				Err(error) if error.kind() == io::ErrorKind::NotFound && !needed => continue,
				Err(error) if error.kind() == io::ErrorKind::NotFound => None,
				Err(error) => return Err(failed("read", &path)(error)),
			};
			let current = text
				.clone()
				.unwrap_or_else(|| steam_files::new_library_list(&own.to_string_lossy()));
			let Some(changed) = steam_files::change_library_list(&current, &add, unlisted) else {
				tracing::warn!(path = %path.display(), "Cannot read the console's list of Steam libraries; leaving it as it is");
				continue;
			};
			if text.as_ref() != Some(&changed) {
				write(&path, &changed)?;
			}
		}
		Ok(())
	}

	/// The folders and layers of a launch. Makes the folders, but for what is in them.
	fn mounts(&self, places: &[Place], given: Given, changed: bool) -> Result<Synced, SyncError> {
		let mut synced = Synced {
			given,
			changed,
			..Default::default()
		};
		let available = places.iter().filter(|place| place.library.common().is_dir());
		for place in available.clone() {
			if !place.in_home {
				synced.libraries.push(OwnFolder {
					own: place.own.clone(),
					at: place.at.clone(),
				});
			}
			synced.layers.push(LayerMount {
				shared: place.library.common(),
				work: self.work(&place.common(), &place.key)?,
				own: place.common(),
				at: place.at.join("steamapps/common"),
			});
		}
		if let Some(place) = available
			.into_iter()
			.find(|place| libraries::has_tools(&place.library.path))
		{
			let tools = self.steam().join(TOOLS);
			let own = self.home.join(&tools);
			synced.layers.push(LayerMount {
				shared: place.library.path.join(TOOLS),
				work: self.work(&own, TOOLS)?,
				own,
				at: self.host_home.join(tools),
			});
		}
		// Nothing may reach the kernel's folder while it is in use.
		let in_home = self.home.join(WORK_IN_HOME);
		if synced.layers.iter().any(|layer| layer.work.starts_with(&in_home)) {
			synced.folders.push(OwnFolder {
				own: self.layers.join(super::upkeep::EMPTY),
				at: self.host_home.join(WORK_IN_HOME),
			});
		}
		Ok(synced)
	}

	/// The kernel's folder for the layer in `own`: beside the console's layers, or if that is
	/// another file system than the one of `own`, in the home.
	fn work(&self, own: &Path, key: &str) -> Result<PathBuf, SyncError> {
		let work = self.layers.join(WORK).join(key);
		for folder in [own, &work] {
			std::fs::create_dir_all(folder).map_err(failed("create", folder))?;
		}
		if mount_of(own)? == mount_of(&work)? || !own.starts_with(&self.home) {
			return Ok(work);
		}
		Ok(self.home.join(WORK_IN_HOME).join(key))
	}

	/// Give back the space of files in the layers that are the same as the shared ones, and
	/// complete the record of the others. Blocking,
	/// and slow after a game was installed twice. No session may run in the console. Returns the
	/// bytes, or `None` once `cancelled`.
	pub fn drop_copies(
		&self,
		shared: Vec<SharedLibrary>,
		games: &SharedGames,
		cancelled: &dyn Fn() -> bool,
	) -> Result<Option<u64>, SyncError> {
		let mut freed = 0;
		for library in shared.into_iter().filter(|_| any_chosen(games)) {
			let place = self.place(library);
			self.check_place(&place)?;
			let Some(apps) = place.library.apps() else {
				continue;
			};
			let own = libraries::apps(&place.own).unwrap_or_default();
			let same = |id: &u32| {
				let (theirs, mine) = (apps.get(id)?.as_ref()?, own[id].as_ref()?);
				(theirs.ready && theirs.version == mine.version && theirs.folder == mine.folder).then_some(theirs)
			};
			for app in own.keys().filter_map(same) {
				let others = own.iter().filter(|(_, mine)| {
					let folder = mine.as_ref().map(|mine| &mine.folder);
					folder == Some(&app.folder)
				});
				// Steam's runtime links its files into a copy of itself at each start, which copies
				// them into the layer. Without them it would only copy them again.
				if app.tool || !others.into_iter().all(|(id, _)| same(id).is_some()) {
					continue;
				}
				let folder = (
					place.common().join(&app.folder),
					place.library.common().join(&app.folder),
				);
				match layer::drop_copies(&folder.0, &folder.1, cancelled).map_err(SyncError::Layer)? {
					Some(bytes) => freed += bytes,
					None => return Ok(None),
				}
			}
		}
		let known = self.read_changes();
		let mut changes = known.clone();
		let kept = self.complete_changes(&mut changes, cancelled)?;
		if changes != known {
			self.write_changes(&changes)?;
		}
		Ok(kept.map(|kept| freed + kept))
	}

	/// Look into the files of the record: drop those that are copies, of games that the console
	/// does not have any more, and read what the shared ones of the others are.
	fn complete_changes(
		&self,
		changes: &mut AllChanges,
		cancelled: &dyn Fn() -> bool,
	) -> Result<Option<u64>, SyncError> {
		let mut freed = 0;
		for (library, folders) in changes {
			let Ok(place) = self.place_of(library) else {
				continue;
			};
			let apps = libraries::apps(&place.own).unwrap_or_default();
			for (folder, files) in folders {
				let (own, below) = (place.common().join(folder), place.library.common().join(folder));
				let installed = |app: &Option<App>| app.as_ref().is_some_and(|app| app.folder == Path::new(folder));
				if !apps.values().any(installed) {
					match layer::drop_copies(&own, &below, cancelled).map_err(SyncError::Layer)? {
						Some(bytes) => freed += bytes,
						None => return Ok(None),
					}
				}
				for (name, original) in files {
					if cancelled() {
						return Ok(None);
					}
					if layer::stamp(&own.join(name)).is_some() {
						original.read(&below.join(name));
					}
				}
			}
		}
		Ok(Some(freed))
	}

	/// The names of the games in `given` whose shared installation is another one now.
	pub fn replaced(&self, shared: Vec<SharedLibrary>, given: &Given) -> BTreeMap<u32, String> {
		let mut replaced = BTreeMap::new();
		for library in shared {
			let place = self.place(library);
			let Some(apps) = place.library.apps() else {
				continue;
			};
			for ((path, id), version) in given {
				if *path != place.library.path {
					continue;
				}
				let name = match apps.get(id) {
					Some(Some(app)) if app.ready && app.version != *version => Some(app.title.clone()),
					Some(_) => None,
					// The console has the manifest still.
					None => libraries::apps(&place.own).and_then(|own| Some(own.get(id)?.as_ref()?.title.clone())),
				};
				replaced.extend(name.map(|name| (*id, name)));
			}
		}
		replaced
	}
}

/// The files that tell the versions of the custom Proton versions in `folder`.
fn tool_targets(folder: &Path) -> Vec<WatchTarget> {
	let mut tools: Vec<_> = std::fs::read_dir(folder)
		.into_iter()
		.flatten()
		.flatten()
		.map(|entry| WatchTarget::directory(entry.path(), Filter::Names(&libraries::TOOL_FILES)))
		.collect();
	tools.sort_by(|a, b| a.path.cmp(&b.path));
	tools
}

fn given(record: &Record) -> Given {
	let libraries = record.library.iter();
	libraries
		.flat_map(|library| {
			let apps = library.apps.iter();
			apps.filter_map(|(id, version)| Some(((library.path.clone(), id.parse().ok()?), version.clone())))
		})
		.collect()
}

/// Refuse `path` when it, or a folder on its way from `base`, is a link.
fn refuse_links(base: &Path, path: &Path) -> Result<(), SyncError> {
	let mut current = base.to_path_buf();
	for part in path.strip_prefix(base).unwrap_or(path).components() {
		current.push(part);
		if current.is_symlink() {
			return Err(SyncError::Linked(current));
		}
	}
	Ok(())
}

fn refuse_nested(own: &Path, shared: &Path) -> Result<(), SyncError> {
	// As far as the path exists.
	let real = |path: &Path| {
		path.ancestors()
			.find_map(|known| Some(known.canonicalize().ok()?.join(path.strip_prefix(known).ok()?)))
			.unwrap_or_else(|| path.to_path_buf())
	};
	let (own, shared) = (real(own), real(shared));
	if own.starts_with(&shared) || shared.starts_with(&own) {
		return Err(SyncError::Nested { shared, own });
	}
	Ok(())
}

/// The mount and file system that `path` is on.
fn mount_of(path: &Path) -> Result<(u32, u32, u64), SyncError> {
	use rustix::fs::{AtFlags, CWD, StatxFlags};
	let found = rustix::fs::statx(
		CWD,
		path,
		AtFlags::empty(),
		StatxFlags::BASIC_STATS | StatxFlags::MNT_ID,
	)
	.map_err(|error| failed("read", path)(error.into()))?;
	Ok((found.stx_dev_major, found.stx_dev_minor, found.stx_mnt_id))
}

/// Replace a file of the console's Steam, readable as Steam makes it. A crash may leave the old
/// one or, for a manifest, an unreadable one, which counts as none.
fn write(path: &Path, text: &str) -> Result<(), SyncError> {
	let folder = crate::durable::directory(path);
	std::fs::create_dir_all(folder).map_err(failed("create", folder))?;
	let write = || {
		use std::os::unix::fs::PermissionsExt;
		let mut file = tempfile::Builder::new().prefix(".pyroshine-").tempfile_in(folder)?;
		io::Write::write_all(&mut file, text.as_bytes())?;
		file.as_file().set_permissions(std::fs::Permissions::from_mode(0o644))?;
		file.persist(path).map_err(|error| error.error)?;
		Ok(())
	};
	write().map_err(failed("write", path))
}

fn remove(path: &Path) -> Result<(), SyncError> {
	match std::fs::remove_file(path) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed("delete", path)(error)),
		_ => Ok(()),
	}
}

/// One shared library while a sync changes what the console has of it.
struct LibrarySync<'a> {
	place: &'a Place,
	/// `None`: the library is not there now, which leaves everything as it is.
	shared: Option<Apps>,
	own: Apps,
	record: LibraryRecord,
	/// The shared files that the console has its own version of, by the game's folder.
	changes: BTreeMap<String, Changes>,
	/// The console did not have this library before, so its games are complete without it.
	first: bool,
}

impl LibrarySync<'_> {
	fn given(&self, id: u32) -> Option<&Version> {
		self.record.apps.get(&id.to_string())
	}

	/// Take back a game's files, but for the ones to `keep`, unless another game that the console
	/// has its own way is in the same folder.
	fn take_back(&self, id: u32, app: &App, keep: &Changes) -> Result<bool, SyncError> {
		let theirs = |other: &u32| self.shared.as_ref()?.get(other)?.as_ref();
		let shared_folder = self.own.iter().all(|(other, mine)| {
			let Some(mine) = mine.as_ref().filter(|mine| *other != id && mine.folder == app.folder) else {
				return true;
			};
			self.given(*other) == Some(&mine.version) || theirs(other).is_some_and(|app| app.version == mine.version)
		});
		if shared_folder {
			let (own, shared) = (self.place.common(), self.place.library.common());
			let (own, shared) = (own.join(&app.folder), shared.join(&app.folder));
			let taken = if app.tool {
				layer::take_back_tool(&own, &shared)
			} else {
				layer::take_back(&own, &shared, keep)
			};
			taken.map_err(SyncError::Layer)?;
		}
		Ok(shared_folder)
	}

	/// What the console has its own version of in a game's folder, as the last sync recorded it.
	fn changed(&self, app: &App) -> Changes {
		let folder = app.folder.to_str();
		folder
			.and_then(|folder| self.changes.get(folder))
			.cloned()
			.unwrap_or_default()
	}

	/// Record the files of a game that the console has its own version of, while both have the
	/// same installation of everything in its folder. Steam's own update of the game in the
	/// console, or one in the shared library that has begun, would look like the player's changes.
	fn record_changes(&mut self, app: &App) -> Result<(), SyncError> {
		let theirs = |id: &u32| self.shared.as_ref()?.get(id)?.as_ref();
		let same = self.own.iter().all(|(id, mine)| {
			mine.as_ref().is_none_or(|mine| mine.folder != app.folder)
				|| theirs(id)
					.zip(mine.as_ref())
					.is_some_and(|(theirs, mine)| theirs.version == mine.version && !theirs.updating)
		});
		let Some(folder) = app.folder.to_str().filter(|_| same && !app.tool) else {
			return Ok(());
		};
		let (own, shared) = (self.place.common(), self.place.library.common());
		let mut changes = layer::changes(&own.join(folder), &shared.join(folder)).map_err(SyncError::Layer)?;
		for (name, known) in self.changes.remove(folder).unwrap_or_default() {
			if let Some(original) = changes.get_mut(&name).filter(|original| original.file == known.file) {
				original.content = known.content;
			}
		}
		if !changes.is_empty() {
			self.changes.insert(folder.to_string(), changes);
		}
		Ok(())
	}

	/// Remove the games that the console was given and that are not shared, or not with it, any
	/// more. What the console installed itself is not among them. The player's version of a file
	/// stays with its record, and is on top again if the console gets the game again.
	fn withdraw(&mut self, games: &SharedGames) -> Result<(), SyncError> {
		let Some(shared) = &self.shared else {
			return Ok(());
		};
		let gone: Vec<u32> = self
			.record
			.apps
			.keys()
			.filter_map(|id| id.parse().ok())
			.filter(|id| match shared.get(id) {
				Some(Some(app)) => !chosen(games, *id, app),
				// Steam is writing the manifest. A game that is not shared any more goes anyway.
				Some(None) => !any_chosen(games),
				None => true,
			})
			.collect();
		for id in gone {
			let known = |apps: &Apps| apps.get(&id).cloned().flatten();
			let app = self.shared.as_ref().and_then(known).or_else(|| known(&self.own));
			if let Some(app) = app {
				self.take_back(id, &app, &self.changed(&app))?;
			}
			remove(&self.place.manifest(id))?;
			self.own.remove(&id);
			self.record.apps.remove(&id.to_string());
		}
		Ok(())
	}

	/// Give the console the chosen games, and the new installation of those that changed.
	fn give(&mut self, games: &SharedGames, installed: &mut BTreeSet<u32>) -> Result<(), SyncError> {
		let Some(shared) = self.shared.clone() else {
			return Ok(());
		};
		for (id, app) in shared {
			let Some(app) = app.filter(|app| app.ready) else {
				continue;
			};
			let chosen = chosen(games, id, &app);
			let mine = self.own.get(&id).cloned().flatten();
			// A game that the console installed itself also uses the shared files at its place.
			if !chosen && mine.is_none() {
				continue;
			}
			// In another of its libraries.
			if mine.is_none() && !self.own.contains_key(&id) && installed.contains(&id) {
				continue;
			}
			let given = self.given(id).cloned();
			match decide(&app.version, mine.as_ref().map(|mine| &mine.version), given.as_ref()) {
				Decision::Same => self.record_changes(&app)?,
				Decision::Leave => {
					if self.first
						&& let Some(mine) = &mine
					{
						let folder = self.place.common().join(&mine.folder);
						// Files that only the shared installation has would be in its way.
						if mine.size.is_some_and(|size| size > 0 && layer::size(&folder) >= size) {
							layer::keep_apart(&folder).map_err(SyncError::Layer)?;
						}
					}
					continue;
				},
				Decision::Take => {
					let manifest = self.place.library.steamapps().join(manifest_name(id));
					let Some(text) = std::fs::read_to_string(&manifest)
						.ok()
						.and_then(|text| steam_files::settled(&text))
					else {
						// Steam is writing it. The next sync finds another time or size.
						continue;
					};
					let alone = self.take_back(id, &app, &self.changed(&app))?;
					if let Some(mine) = mine.as_ref().filter(|mine| mine.folder != app.folder) {
						self.take_back(id, mine, &self.changed(mine))?;
					}
					// With files of another game's version in the folder, the console's Steam
					// updates this one.
					if alone || mine.is_none() {
						write(&self.place.manifest(id), &text)?;
						self.own.insert(id, Some(app.clone()));
						installed.insert(id);
					} else {
						continue;
					}
				},
			}
			if chosen {
				self.record.apps.insert(id.to_string(), app.version);
			}
		}
		Ok(())
	}
}
