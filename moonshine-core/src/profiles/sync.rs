//! Brings what a profile has of the shared libraries in step with them, while nothing runs in it.
//!
//! The shared libraries are only read. In the profile's own files this changes the manifests of
//! shared games, which make them installed for the profile's Steam, the list of its library
//! folders, and its layers over the games. Prefixes, saves in them, shader caches and downloads
//! are never touched. What to do with a game is decided by [`decide`].
//!
//! Games could write anything into the profile's folders, its records included, so these are
//! read and changed only through [`Folder`]s opened from the profile's home or layers.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Component, Path, PathBuf};

use moonshine_management::dto::SharedGames;
use serde::{Deserialize, Serialize};

use super::compat_tools;
use super::files::{Fate, Fates, is_set_aside};
use super::layer::{self, Changes};
use super::libraries::{self, App, Apps, SharedLibrary, TOOLS, Version, digest};
use super::moment::Moment;
use super::steam_files;
use crate::app_scanner::watch::{Filter, WatchTarget, fingerprint};
use crate::sandbox::layers::LayerMount;
use crate::sandbox::view::OwnFolder;
use crate::untrusted::{Folder, is_inside, read_text};

/// Counts up when a sync does something else than before, so that it runs once more.
const RECORD_VERSION: u32 = 2;
const LIBRARY_LIST: &str = "libraryfolders.vdf";
const STEAMAPPS: &str = "steamapps";
const COMMON: &str = "steamapps/common";
/// The longest record that is read, in bytes. One with every file of a large game is shorter.
const LONGEST_RECORD: u64 = 64 << 20;
/// In a profile's layers: the shared files that the profile has its own version of.
const CHANGES: &str = "changes.toml";
/// In a profile's layers while its games may have changed files since the last sync: [`Played`].
const PLAYED: &str = "played";
/// In a profile's layers, for the kernel's use.
pub(super) const WORK: &str = "work";
/// The same in its home folder, when its layers are on another file system.
pub(super) const WORK_IN_HOME: &str = ".pyroshine-work";

#[derive(Debug, thiserror::Error)]
pub(super) enum SyncError {
	#[error("{} is a link. A profile can use shared games only in folders of its own", .0.display())]
	Linked(PathBuf),
	#[error("{} is not a folder of the profile", .0.display())]
	LeadsOut(PathBuf),
	#[error("the shared library {} and the profile's folder {} are inside one another", shared.display(), own.display())]
	Nested { shared: PathBuf, own: PathBuf },
	#[error("cannot {action} {}: {source}", path.display())]
	Files {
		action: &'static str,
		path: PathBuf,
		source: io::Error,
	},
	/// The source names the file.
	#[error("cannot change the profile's files: {0}")]
	Layer(#[from] io::Error),
}

fn failed<'a>(action: &'static str, path: &'a Path) -> impl Fn(io::Error) -> SyncError + 'a {
	move |source| SyncError::Files {
		action,
		path: path.to_path_buf(),
		source,
	}
}

/// The folders of one profile.
#[derive(Clone, Debug)]
pub(super) struct ProfileFolders {
	pub home: PathBuf,
	pub layers: PathBuf,
	pub record: PathBuf,
	/// The home of the account that runs Pyroshine, whose path the profile's has in the sandbox.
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
	/// By library. Also of games and libraries that the profile does not have any more, while
	/// something of a person's is in their folders.
	#[serde(default)]
	folders: BTreeMap<String, KnownFolders>,
	/// The choices of a Proton version that the profile's Steam was given.
	#[serde(default, skip_serializing_if = "compat_tools::Given::is_empty")]
	compat_tools: compat_tools::Given,
}

/// Whose the folders in a library's `common` are, by their path in it. A manifest that is damaged
/// or gone does not tell.
type KnownFolders = BTreeMap<String, KnownFolder>;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct KnownFolder {
	app: u32,
	/// The profile's files in it are only what was changed over the shared game. Otherwise it
	/// installed or updated the game itself.
	shared: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LibraryRecord {
	path: PathBuf,
	configured: PathBuf,
	/// The shared games that the profile has, by app ID, and which installation it got.
	#[serde(default)]
	apps: BTreeMap<String, Version>,
	/// The same for custom Proton versions, by the names of their folders.
	#[serde(default)]
	tools: BTreeMap<String, String>,
}

/// Shared games by app ID, with the identity of each one's folder.
type Settled = BTreeMap<String, String>;

/// What was known when the profile started, for the sync after the session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Played {
	#[serde(default)]
	since: Option<Moment>,
	/// By library, the shared games that the profile had and that Steam had not begun to update.
	/// Whatever an update did to their files was after that.
	#[serde(default)]
	settled: BTreeMap<String, Settled>,
}

/// The files that the profile changed, by library. Those of a game that the profile does not have
/// any more stay, for when it gets it again.
type AllChanges = BTreeMap<String, Changes>;

/// A shared library in a profile.
#[derive(Clone, Debug)]
struct Place {
	library: SharedLibrary,
	/// The profile's home or layers, which its programs cannot replace.
	base: PathBuf,
	/// The profile's own folder for the library, below `base`, with a `steamapps`.
	inside: PathBuf,
	/// The library's path in the profile.
	at: PathBuf,
	/// Names the library in the profile's layers.
	key: String,
	in_home: bool,
}

impl Place {
	fn own(&self) -> PathBuf {
		self.base.join(&self.inside)
	}

	fn common(&self) -> PathBuf {
		self.own().join(COMMON)
	}

	/// The folder at `path` in the profile's own one. `None` when it is not there, or not the
	/// profile's.
	fn open(&self, path: &str) -> io::Result<Option<Folder>> {
		match Folder::open(&self.base) {
			Ok(base) => base.walk(&self.inside.join(path)),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error),
		}
	}

	/// What the profile has installed in the library.
	fn apps(&self) -> Apps {
		let steamapps = self.open(STEAMAPPS).ok().flatten();
		steamapps
			.and_then(|steamapps| libraries::own_apps(&steamapps))
			.unwrap_or_default()
	}

	/// The games of the shared library. `None` when they are not there.
	fn shared_games(&self) -> Option<Folder> {
		Folder::open(&self.library.common()).ok()
	}
}

/// Whether Steam has not begun to change the files of `app` in the library with this `steamapps`.
/// On any doubt it has.
fn is_settled(steamapps: &Folder, id: &str, app: &App) -> bool {
	// It gets the new files there first.
	let update = || match steamapps.folder(OsStr::new("downloading"))? {
		Some(downloading) => downloading.find(OsStr::new(id)),
		None => Ok(None),
	};
	app.settled && matches!(update(), Ok(None))
}

fn manifest_name(app: u32) -> String {
	format!("appmanifest_{app}.acf")
}

/// What a profile got of a shared library: the shared installation of each game that it has.
pub(super) type Given = BTreeMap<(PathBuf, u32), Version>;

/// What a reset keeps, relative to the profile's home and layers.
#[derive(Debug, Default)]
pub(super) struct Games {
	pub home: Fates,
	pub layers: Fates,
	/// What could not be read, and why. There may be games that are not in the others then, so nobody may
	/// delete by them.
	pub unread: Unread,
}

type Unread = Vec<(PathBuf, io::Error)>;

/// What was `found` at `path`. When nobody can say, that is `unread`.
fn look<T>(found: io::Result<Option<T>>, path: impl FnOnce() -> PathBuf, unread: &mut Unread) -> Option<T> {
	match found {
		Ok(found) => found,
		Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => None,
		Err(error) => {
			unread.push((path(), error));
			None
		},
	}
}

/// The first `most` names in `folder`.
fn names_in(folder: &Folder, most: usize) -> io::Result<Option<Vec<OsString>>> {
	folder.names()?.take(most).collect::<io::Result<_>>().map(Some)
}

/// How to get to a folder below another one: [`Folder::walk`] or [`Folder::walk_unlocked`].
type Walk = fn(&Folder, &Path) -> io::Result<Option<Folder>>;

/// Whether something that stays by `fates` is in `base`, also if nobody can say.
fn holds(base: &Folder, fates: &Fates) -> bool {
	let holds = |path: &Path| -> io::Result<bool> {
		let Some((parent, name)) = base.parent_of(path)? else {
			return Ok(false);
		};
		if parent.find(name)?.is_none() {
			return Ok(false);
		}
		// The folder of all games may have only shared ones.
		match parent.folder(name)? {
			Some(common) if path.ends_with(COMMON) => {
				for name in common.names()? {
					if fates.get(&path.join(name?)) != Some(&Fate::Goes) {
						return Ok(true);
					}
				}
				Ok(false)
			},
			_ => Ok(true),
		}
	};
	let mut stays = fates.iter().filter(|(_, fate)| **fate == Fate::Stays);
	stays.any(|(path, _)| holds(path).unwrap_or(true))
}

/// Add what stays of the library at `inside` in `base`, the folder at `at`: all of its games, whether a
/// manifest names them or not, but for the folders that hold only changes to shared games. `given` says which
/// apps the profile has as they were given.
fn keep_games(
	(base, at): (&Folder, &Path),
	inside: &Path,
	given: &BTreeMap<String, Version>,
	known: &KnownFolders,
	walk: Walk,
	fates: &mut Fates,
	unread: &mut Unread,
) {
	let inside = inside.join(STEAMAPPS);
	let here = || at.join(&inside);
	let Some(steamapps) = look(walk(base, &inside), here, unread) else {
		return;
	};
	// Each manifest is moved by itself.
	let manifests = || -> io::Result<Option<Vec<OsString>>> {
		let mut manifests = Vec::new();
		for name in steamapps.names()? {
			let name = name?;
			if name.to_str().is_some_and(|name| steam_files::app_of(name).is_some())
				&& steamapps.find(&name)?.is_some_and(|found| found.is_file())
			{
				manifests.push(name);
				if manifests.len() == steam_files::MOST_APPS {
					break;
				}
			}
		}
		Ok(Some(manifests))
	};
	let manifests = look(manifests(), here, unread).unwrap_or_default();
	fates.extend(manifests.into_iter().map(|name| (inside.join(name), Fate::Stays)));
	let common = walk(&steamapps, Path::new("common"));
	let Some(common) = look(common, || here().join("common"), unread) else {
		return;
	};
	let inside = inside.join("common");
	fates.insert(inside.clone(), Fate::Stays);
	// What an earlier reset could not delete.
	if let Ok(names) = common.names() {
		let aside = names.flatten().filter(|name| is_set_aside(name));
		fates.extend(
			aside
				.take(steam_files::MOST_APPS)
				.map(|name| (inside.join(name), Fate::Goes)),
		);
	}

	let apps = libraries::own_apps(&steamapps).unwrap_or_default();
	let mut shared: BTreeMap<PathBuf, bool> = BTreeMap::new();
	for (folder, known) in known {
		// The profile may have installed a game itself that it had been given.
		let own_since = matches!(apps.get(&known.app), Some(None)) && !given.contains_key(&known.app.to_string());
		shared.insert(folder.into(), known.shared && !own_since);
	}
	let as_given = |id: &u32, app: &App| given.get(&id.to_string()) == Some(&app.version);
	let readable = || apps.iter().filter_map(|(id, app)| Some((id, app.as_ref()?)));
	// The profile's own last, as two apps may have one folder.
	shared.extend(
		readable()
			.filter(|(id, app)| as_given(id, app))
			.map(|(_, app)| (app.folder.clone(), true)),
	);
	shared.extend(
		readable()
			.filter(|(id, app)| !as_given(id, app))
			.map(|(_, app)| (app.folder.clone(), false)),
	);

	for (folder, is_shared) in &shared {
		let above = |is_shared| {
			folder
				.ancestors()
				.skip(1)
				.any(|above| shared.get(above) == Some(&is_shared))
		};
		let fate = match is_shared {
			// All that is in a game of the profile's own stays with it.
			_ if above(false) => continue,
			true if !above(true) => Fate::Goes,
			false if above(true) => Fate::Stays,
			_ => continue,
		};
		let find = || {
			let (Some(parent), Some(name)) = (folder.parent(), folder.file_name()) else {
				return Ok(None);
			};
			walk(&common, parent)?.map_or(Ok(None), |parent| parent.find(name))
		};
		let found = match fate {
			Fate::Stays => look(find(), || at.join(&inside).join(folder), unread),
			// It stays with the others then.
			Fate::Goes => find().ok().flatten(),
		};
		if found.is_some() {
			fates.insert(inside.join(folder), fate);
		}
	}
}

/// How a profile uses the shared games from now on.
#[derive(Clone, Debug, Default)]
pub(super) struct Synced {
	/// The profile's own folders for the libraries outside of the home, each at the library's
	/// path. Of these at least `steamapps` belongs at its place.
	pub libraries: Vec<OwnFolder>,
	/// Paths where the profile sees an empty folder.
	pub emptied: Vec<PathBuf>,
	pub layers: Vec<LayerMount>,
	pub given: Given,
	/// It did something, so that the layers may hold copies now.
	pub changed: bool,
}

/// What to do with a shared game in a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
	/// The shared installation wins: its manifest and its files.
	Take,
	/// The profile has the shared installation.
	Same,
	/// The profile's own Steam is ahead, or installed the game its own way.
	Leave,
}

/// `mine` is the installation that the profile has, and `given` the one that the last sync gave
/// it: while they are the same, the profile did not change the game.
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

/// Whether a profile with this choice has shared games at all.
pub(super) fn any_chosen(games: &SharedGames) -> bool {
	match games {
		SharedGames::All => true,
		SharedGames::None => false,
		SharedGames::Only(list) => !list.is_empty(),
	}
}

/// What a profile's layers call the library at `path`, which has no links in it.
fn key_of(path: &Path) -> String {
	let name = path.file_name().unwrap_or_default().to_string_lossy();
	let name: String = name
		.chars()
		.map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
		.take(32)
		.collect();
	format!("{name}-{}", digest(&path.to_string_lossy()))
}

/// The link in the place of the folder `layers` of a profile, or of the one that holds it. All
/// above these is the administrator's.
pub(crate) fn linked_layers(layers: &Path) -> Option<PathBuf> {
	let profile = layers.parent()?;
	[profile, layers]
		.into_iter()
		.find(|path| path.is_symlink())
		.map(Path::to_path_buf)
}

/// Where a profile with these `layers` keeps its own files for the shared library at `path`.
pub(crate) fn own_library(layers: &Path, path: &Path) -> PathBuf {
	layers.join(key_of(path))
}

impl ProfileFolders {
	fn place(&self, library: SharedLibrary) -> Place {
		let host_home = self.host_home.canonicalize().unwrap_or_else(|_| self.host_home.clone());
		let key = key_of(&library.path);
		match library.path.strip_prefix(&host_home) {
			Ok(inside) => Place {
				base: self.home.clone(),
				inside: inside.to_path_buf(),
				at: self.host_home.join(inside),
				in_home: true,
				key,
				library,
			},
			Err(_) => Place {
				base: self.layers.clone(),
				inside: key.clone().into(),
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

	/// Steam's folder in the profile, or what is at `path` below it.
	fn open_steam(&self, path: &str) -> io::Result<Option<Folder>> {
		match Folder::open(&self.home) {
			Ok(home) => home.walk(&self.steam().join(path)),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error),
		}
	}

	/// The file `path`, one of the profile's records.
	fn read<T: Default + serde::de::DeserializeOwned>(&self, path: &Path) -> T {
		let read = || -> io::Result<Option<T>> {
			let Some(name) = path.file_name() else {
				return Ok(None);
			};
			let folder = match Folder::open(crate::durable::directory(path)) {
				Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
				folder => folder?,
			};
			let Some(content) = folder.read(name, LONGEST_RECORD)? else {
				return Ok(None);
			};
			toml::from_slice(&content).map(Some).map_err(io::Error::other)
		};
		read().map(Option::unwrap_or_default).unwrap_or_else(|error| {
			tracing::warn!(path = %path.display(), %error, "Ignoring an unreadable record of a profile's shared games");
			T::default()
		})
	}

	fn read_changes(&self) -> AllChanges {
		let mut changes: AllChanges = self.read(&self.layers.join(CHANGES));
		for files in changes.values_mut() {
			files.retain(|path, _| is_inside(Path::new(path)));
		}
		changes
	}

	fn read_record(&self) -> Record {
		let mut record: Record = self.read(&self.record);
		for folders in record.folders.values_mut() {
			folders.retain(|folder, _| is_inside(Path::new(folder)));
		}
		record
	}

	fn write_record(&self, record: &Record) -> Result<(), SyncError> {
		let text = toml::to_string(record).map_err(|error| failed("write", &self.record)(io::Error::other(error)))?;
		crate::durable::replace(&self.record, text.as_bytes()).map_err(failed("write", &self.record))
	}

	fn write_changes(&self, changes: &AllChanges) -> Result<(), SyncError> {
		let path = self.layers.join(CHANGES);
		let write = || {
			let layers = Folder::open(&self.layers)?;
			if changes.is_empty() {
				return layers.remove_file(OsStr::new(CHANGES));
			}
			let text = toml::to_string(changes).map_err(io::Error::other)?;
			layers.write(OsStr::new(CHANGES), text.as_bytes(), 0o600, true)
		};
		match write() {
			// Without layers there is nothing in them to record.
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
			result => result.map_err(failed("write", &path)),
		}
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

	/// Take the files out of the record that the profile does not have its own version of any more.
	fn forget_missing(&self, changes: &mut AllChanges) -> Result<(), SyncError> {
		for (library, files) in changes.iter_mut() {
			let Ok(place) = self.place_of(library) else {
				// Not the profile's files any more.
				files.clear();
				continue;
			};
			let own = place.open(COMMON)?;
			files.retain(|path, _| {
				own.as_ref()
					.is_some_and(|own| layer::stamp(own, Path::new(path)).is_some())
			});
		}
		changes.retain(|_, files| !files.is_empty());
		Ok(())
	}

	/// Forget the folders that are not there, unless the profile has the game.
	fn forget_folders(
		&self,
		folders: &mut BTreeMap<String, KnownFolders>,
		libraries: &[LibraryRecord],
	) -> Result<(), SyncError> {
		for (library, known) in folders.iter_mut() {
			let Ok(place) = self.place_of(library) else {
				// Not the profile's files any more.
				known.clear();
				continue;
			};
			let given = libraries.iter().find(|known| known.path == place.library.path);
			let own = place.open(COMMON)?;
			known.retain(|folder, known| {
				given.is_some_and(|given| given.apps.contains_key(&known.app.to_string()))
					|| own
						.as_ref()
						.is_some_and(|own| matches!(own.walk(Path::new(folder)), Ok(Some(_))))
			});
		}
		folders.retain(|_, known| !known.is_empty());
		Ok(())
	}

	/// Refuse folders for the profile's layers that are a link. Every operation on them starts with
	/// this: where they are not in the home folder, a program that sees the whole disk can put a
	/// link there.
	pub fn check(&self) -> Result<(), SyncError> {
		linked_layers(&self.layers).map_or(Ok(()), |link| Err(SyncError::Linked(link)))
	}

	/// Its games are about to run, and may change files. To be called right after a sync.
	pub fn begin(&self) -> Result<(), SyncError> {
		self.check()?;
		// Before the look at the games: what begins in between is not among them.
		let since = Moment::now()
			.inspect_err(|error| tracing::warn!(%error, "Cannot tell when the session began"))
			.ok();
		let mut settled = BTreeMap::new();
		for known in self.read_record().library {
			let library = SharedLibrary {
				configured: known.configured,
				path: known.path,
			};
			let (Some(apps), Ok(steamapps)) = (library.apps(), Folder::open(&library.steamapps())) else {
				continue;
			};
			let is_settled = |(id, app): (u32, Option<App>)| {
				let id = id.to_string();
				let given = known.apps.get(&id)?;
				let app = app.filter(|app| app.version == *given && !app.tool && is_settled(&steamapps, &id, app))?;
				let folder = steamapps.walk(&Path::new("common").join(app.folder)).ok()??;
				Some((id, folder.identity().ok()?))
			};
			settled.insert(library.name(), apps.into_iter().filter_map(is_settled).collect());
		}
		let played = Played { since, settled };
		let path = self.layers.join(PLAYED);
		let text = toml::to_string(&played).map_err(|error| failed("write", &path)(io::Error::other(error)))?;
		let layers = Folder::open(&self.layers).map_err(failed("open", &self.layers))?;
		let written = layers.write(OsStr::new(PLAYED), text.as_bytes(), 0o600, false);
		written.map_err(failed("write", &path))
	}

	/// What a reset of the profile keeps: every game in its libraries, with the manifests, whatever
	/// these say. For a shared game that it has as it was given, or had, its own files are only what
	/// was changed over the shared ones, a person's saves among them, and so they go.
	pub fn games(&self) -> Games {
		self.games_through(Folder::walk, self.open_layers())
	}

	/// The same to change the profile's files by: a program may have locked the folders on the way,
	/// so that what is in them seems not to be there. `layers` is the opened folder of the layers.
	pub fn games_unlocked(&self, layers: io::Result<Option<Folder>>) -> Games {
		let home = Folder::open(&self.home);
		for steam in &libraries::STEAM_FOLDERS[..2] {
			let _ = home.as_ref().map(|home| home.walk_unlocked(Path::new(steam)));
		}
		self.games_through(Folder::walk_unlocked, layers)
	}

	/// The folder of the layers. `None` when a link is in its place, or in that of the one that it is in.
	fn open_layers(&self) -> io::Result<Option<Folder>> {
		let all = crate::durable::directory(crate::durable::directory(&self.layers));
		match (Folder::open(all), self.layers.strip_prefix(all)) {
			(Ok(all), Ok(inside)) => all.walk(inside),
			(Err(error), _) if error.kind() != io::ErrorKind::NotFound => Err(error),
			_ => Ok(None),
		}
	}

	/// Whether a game that a reset keeps is in the home, or may be.
	pub fn has_games_in_home(&self) -> bool {
		let games = self.games_unlocked(self.open_layers());
		games.unread.iter().any(|(path, _)| path.starts_with(&self.home))
			|| Folder::open(&self.home).is_ok_and(|home| holds(&home, &games.home))
	}

	/// The same for the layers.
	pub fn has_games_in_layers(&self) -> bool {
		let games = self.games_unlocked(self.open_layers());
		games.unread.iter().any(|(path, _)| path.starts_with(&self.layers))
			|| matches!(self.open_layers(), Ok(Some(layers)) if holds(&layers, &games.layers))
	}

	fn games_through(&self, walk: Walk, layers: io::Result<Option<Folder>>) -> Games {
		let record = self.read_record();
		let steam = self.steam();
		let mut games = Games::default();
		let unread = &mut games.unread;
		let home = look(Folder::open(&self.home).map(Some), || self.home.clone(), unread);
		// With what the record knows them by.
		let mut in_home: BTreeMap<PathBuf, Option<&String>> = BTreeMap::from([(steam.to_path_buf(), None)]);
		let listed = || -> io::Result<Option<Vec<PathBuf>>> {
			let steamapps = home.as_ref().map(|home| walk(home, &steam.join(STEAMAPPS)));
			let Some(steamapps) = steamapps.transpose()?.flatten() else {
				return Ok(None);
			};
			let Some(list) = steamapps.read(OsStr::new(LIBRARY_LIST), steam_files::LONGEST_LIST)? else {
				return Ok(None);
			};
			let paths = std::str::from_utf8(&list).ok().and_then(steam_files::library_paths);
			let damaged = || io::Error::new(io::ErrorKind::InvalidData, "Steam's list of libraries is damaged");
			paths.map(Some).ok_or_else(damaged)
		};
		let list = || self.home.join(steam).join(STEAMAPPS).join(LIBRARY_LIST);
		let listed = look(listed(), list, unread);
		for path in listed.unwrap_or_default() {
			if let Ok(inside) = path.strip_prefix(&self.host_home) {
				in_home.insert(inside.to_path_buf(), None);
			}
		}
		let mut in_layers: BTreeMap<PathBuf, Option<&String>> = BTreeMap::new();
		let layers = look(layers, || self.layers.clone(), unread);
		if let Some(layers) = &layers {
			let names = walk(layers, Path::new("")).and_then(|_| names_in(layers, steam_files::MOST_APPS));
			let names = look(names, || self.layers.clone(), unread).unwrap_or_default();
			in_layers.extend(names.into_iter().map(|name| (name.into(), None)));
		}
		let given: BTreeMap<String, &BTreeMap<String, Version>> = record
			.library
			.iter()
			.map(|known| (known.path.to_string_lossy().into_owned(), &known.apps))
			.collect();
		for name in given.keys().chain(record.folders.keys()) {
			let place = self.place(SharedLibrary {
				configured: name.into(),
				path: name.into(),
			});
			let libraries = if place.in_home { &mut in_home } else { &mut in_layers };
			libraries.insert(place.inside, Some(name));
		}
		let (nothing, unknown) = (BTreeMap::new(), KnownFolders::new());
		let mut keep = |base, libraries: BTreeMap<PathBuf, Option<&String>>, fates: &mut Fates| {
			for (inside, name) in libraries {
				let given = name.and_then(|name| given.get(name)).copied().unwrap_or(&nothing);
				let known = name.and_then(|name| record.folders.get(name)).unwrap_or(&unknown);
				keep_games(base, &inside, given, known, walk, fates, unread);
			}
		};
		if let Some(home) = &home {
			keep((home, &self.home), in_home, &mut games.home);
		}
		if let Some(layers) = &layers {
			keep((layers, &self.layers), in_layers, &mut games.layers);
		}
		// The Proton versions that Steam did not install.
		let tools_at = || self.home.join(steam).join(TOOLS);
		let tools = home.as_ref().map(|home| walk(home, &steam.join(TOOLS)));
		if let Some(tools) = look(tools.transpose().map(Option::flatten), tools_at, unread) {
			let given = |name: &OsStr| {
				let mut libraries = record.library.iter();
				libraries.any(|library| name.to_str().is_some_and(|name| library.tools.contains_key(name)))
			};
			let names = look(names_in(&tools, usize::MAX), tools_at, unread).unwrap_or_default();
			let own = names
				.into_iter()
				.filter(|name| !given(name))
				.take(steam_files::MOST_APPS);
			games
				.home
				.extend(own.map(|name| (steam.join(TOOLS).join(name), Fate::Stays)));
		}
		games
	}

	/// Refuse to change the profile's folder for `place` when a link in it leads elsewhere, or when
	/// it holds the shared one or is in it: the files would not be the profile's.
	fn check_place(&self, place: &Place) -> Result<(), SyncError> {
		let leads_out = |path: &Path| path.components().any(|part| !matches!(part, Component::Normal(_)));
		if leads_out(&place.inside) {
			return Err(SyncError::LeadsOut(place.inside.clone()));
		}
		refuse_links(&place.base, &place.common())?;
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
			(place.own(), &place.at, place.library.common().is_dir()).hash(&mut hasher);
		}
		fingerprint(&targets).hash(&mut hasher);
		hasher.finish()
	}

	/// The same for the profile.
	fn own_state(&self, places: &[Place]) -> u64 {
		let steam = self.home.join(self.steam());
		let mut targets = vec![
			WatchTarget::directory(steam.join("steamapps"), Filter::Names(&[LIBRARY_LIST])),
			WatchTarget::directory(steam.join("config"), Filter::Names(&[LIBRARY_LIST])),
		];
		targets.extend(
			places
				.iter()
				.map(|place| WatchTarget::directory(place.own().join(STEAMAPPS), Filter::Suffix(".acf"))),
		);
		fingerprint(&targets)
	}

	/// The shared files that the profile has its own version of, as they are now. The host's own
	/// play can change them without an update.
	fn changed_state(&self, places: &[Place], changes: &AllChanges) -> u64 {
		let mut hasher = DefaultHasher::new();
		for (library, files) in changes {
			let Some(place) = places.iter().find(|place| place.library.name() == *library) else {
				continue;
			};
			let shared = place.shared_games();
			for (path, original) in files {
				let stamp = shared.as_ref().and_then(|shared| layer::stamp(shared, Path::new(path)));
				let is_open = stamp.is_some_and(|stamp| original.is_open(stamp));
				(path, stamp, is_open).hash(&mut hasher);
			}
		}
		hasher.finish()
	}

	/// Bring the profile in step with `shared`, the libraries of the configuration. Blocking. No
	/// session may run in the profile.
	///
	/// Without the list of `shared` libraries, because Steam is writing it, they are the ones of
	/// the last sync.
	pub fn sync(&self, shared: Option<Vec<SharedLibrary>>, games: &SharedGames) -> Result<Synced, SyncError> {
		self.check()?;
		let mut record = self.read_record();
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
		let layers = Folder::open(&self.layers).ok();
		let played = layers
			.as_ref()
			.is_some_and(|layers| !matches!(layers.find(OsStr::new(PLAYED)), Ok(None)));
		if record.version == RECORD_VERSION && !played && record.state == state(&known) {
			let compat_tools = self.carry_compat_tools(&places, &record.library, &record.compat_tools);
			if compat_tools != record.compat_tools {
				record.compat_tools = compat_tools;
				self.write_record(&record)?;
			}
			let given = given(&record);
			return self.mounts(&places, given, false);
		}

		let played = if played {
			self.read(&self.layers.join(PLAYED))
		} else {
			Played::default()
		};
		let mut changes = known.clone();
		let mut folders = record.folders;
		let library = self.apply(&places, &record.library, &played, &mut changes, &mut folders, games)?;
		self.forget_missing(&mut changes)?;
		self.forget_folders(&mut folders, &library)?;
		if changes != known {
			self.write_changes(&changes)?;
		}
		// Before the state, which knows whether the folder of the settings is there.
		let compat_tools = self.carry_compat_tools(&places, &library, &record.compat_tools);
		let new = Record {
			version: RECORD_VERSION,
			state: state(&changes),
			compat_tools,
			library,
			folders,
		};
		if new.library.is_empty() && new.folders.is_empty() && !any_chosen(games) {
			remove(&self.record)?;
		} else {
			self.write_record(&new)?;
		}
		if let Some(layers) = layers {
			layers
				.remove_file(OsStr::new(PLAYED))
				.map_err(failed("delete", &self.layers.join(PLAYED)))?;
		}
		self.mounts(&places, given(&new), true)
	}

	fn apply(
		&self,
		places: &[Place],
		recorded: &[LibraryRecord],
		played: &Played,
		changes: &mut AllChanges,
		folders: &mut BTreeMap<String, KnownFolders>,
		games: &SharedGames,
	) -> Result<Vec<LibraryRecord>, SyncError> {
		let now = Moment::now().ok();
		let before = played
			.since
			.as_ref()
			.zip(now)
			.and_then(|(since, now)| since.before(&now));
		let settled = |library: &SharedLibrary| before.zip(played.settled.get(&library.name()));
		let mut libraries = Vec::new();
		for place in places {
			let known = recorded.iter().find(|known| known.path == place.library.path);
			libraries.push(LibrarySync {
				shared: place.library.apps(),
				own: place.apps(),
				record: known.cloned().unwrap_or_else(|| LibraryRecord {
					path: place.library.path.clone(),
					configured: place.library.configured.clone(),
					apps: BTreeMap::new(),
					tools: BTreeMap::new(),
				}),
				changes: changes.remove(&place.library.name()).unwrap_or_default(),
				folders: folders.remove(&place.library.name()).unwrap_or_default(),
				settled: settled(&place.library),
				first: known.is_none(),
				place,
			});
		}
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
				own: place.apps(),
				record: known.clone(),
				changes: changes.get(&place.library.name()).cloned().unwrap_or_default(),
				folders: folders.remove(&place.library.name()).unwrap_or_default(),
				settled: settled(&place.library),
				first: false,
				place: &place,
			};
			library.record_changes()?;
			library.withdraw(&SharedGames::None)?;
			library.know_folders();
			changes.insert(place.library.name(), library.changes);
			folders.insert(place.library.name(), library.folders);
			self.sync_tools(&place, &known.tools, BTreeMap::new())?;
			unlisted.push(place.at.to_string_lossy().into_owned());
		}
		// What leaves one library may come from another now.
		for library in &mut libraries {
			library.record_changes()?;
			library.withdraw(games)?;
		}
		let steam = self.open_steam(STEAMAPPS)?;
		let steam = steam.and_then(|steam| libraries::own_apps(&steam)).unwrap_or_default();
		let mut installed: BTreeSet<u32> = steam.into_keys().collect();
		installed.extend(libraries.iter().flat_map(|library| library.own.keys().copied()));
		for library in &mut libraries {
			library.give(games, &mut installed)?;
		}
		self.give_tools(&mut libraries)?;
		self.list_libraries(places, &unlisted)?;
		let mut records = Vec::new();
		for mut library in libraries {
			library.know_folders();
			folders.insert(library.place.library.name(), library.folders);
			if !library.changes.is_empty() {
				changes.insert(library.place.library.name(), library.changes);
			}
			records.push(library.record);
		}
		Ok(records)
	}

	/// Custom Proton versions: the ones of the first library that has any.
	fn give_tools(&self, libraries: &mut [LibrarySync]) -> Result<(), SyncError> {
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
				library.record.tools = self.sync_tools(library.place, &library.record.tools, tools)?;
			}
		}
		Ok(())
	}

	/// Bring the custom Proton versions in step with `shared`, those in the library of `place`,
	/// and return which ones the profile got. A profile changes nothing in them that is worth
	/// keeping.
	fn sync_tools(
		&self,
		place: &Place,
		given: &BTreeMap<String, String>,
		mut shared: BTreeMap<String, String>,
	) -> Result<BTreeMap<String, String>, SyncError> {
		let names: BTreeSet<String> = given.keys().chain(shared.keys()).cloned().collect();
		if names.is_empty() {
			return Ok(shared);
		}
		let (own, below) = (self.home.join(self.steam()).join(TOOLS), place.library.path.join(TOOLS));
		refuse_links(&self.home, &own)?;
		refuse_nested(&own, &below)?;
		let Some(own) = self.open_steam(TOOLS)? else {
			return Ok(shared);
		};
		let below = Folder::open(&below).ok();
		for name in names {
			let version = shared.get(&name);
			if version.is_some() && version == given.get(&name) {
				continue;
			}
			let mine = libraries::own_tool(&own, &name);
			if !given.contains_key(&name) && mine.is_some() && mine.as_ref() != version {
				// Another tool of the person's own with the same name.
				layer::keep_apart(&own, Path::new(&name))?;
				shared.remove(&name);
			} else {
				layer::take_back_tool(&own, below.as_ref(), Path::new(&name))?;
			}
		}
		Ok(shared)
	}

	/// Tell the profile's Steam where the shared libraries are, and where none is any more.
	fn list_libraries(&self, places: &[Place], unlisted: &[String]) -> Result<(), SyncError> {
		let steam = self.steam();
		let own = self.host_home.join(steam);
		let add: Vec<_> = places
			.iter()
			.filter(|place| place.at != own && place.library.common().is_dir())
			.map(|place| place.at.to_string_lossy().into_owned())
			.collect();
		// Steam reads the first one and keeps both.
		for (folder, needed) in [(STEAMAPPS, !places.is_empty()), ("config", false)] {
			let inside = steam.join(folder);
			let path = self.home.join(&inside).join(LIBRARY_LIST);
			refuse_links(&self.home, &path)?;
			let folder = if needed {
				std::fs::create_dir_all(&self.home).map_err(failed("create", &self.home))?;
				let home = Folder::open(&self.home).map_err(failed("open", &self.home))?;
				home.make(&inside).map_err(failed("create", &path))?
			} else if let Some(folder) = self.open_steam(folder)? {
				folder
			} else {
				continue;
			};
			let name = OsStr::new(LIBRARY_LIST);
			let unreadable = |error: &dyn std::fmt::Display| {
				tracing::warn!(path = %path.display(), %error, "Cannot read the profile's list of Steam libraries; leaving it as it is");
			};
			let text = match folder.read(name, steam_files::LONGEST_LIST) {
				Ok(Some(content)) => match String::from_utf8(content) {
					Ok(text) => Some(text),
					Err(error) => {
						unreadable(&error);
						continue;
					},
				},
				Ok(None) if !needed => continue,
				Ok(None) => None,
				Err(error) => {
					unreadable(&error);
					continue;
				},
			};
			let current = text
				.clone()
				.unwrap_or_else(|| steam_files::new_library_list(&own.to_string_lossy()));
			let Some(changed) = steam_files::change_library_list(&current, &add, unlisted) else {
				unreadable(&"it is not complete");
				continue;
			};
			if text.as_ref() != Some(&changed) {
				let written = folder.write(name, changed.as_bytes(), 0o644, false);
				written.map_err(failed("write", &path))?;
			}
		}
		Ok(())
	}

	/// Bring the choices of a Proton version in step with the PC's. In every sync, as no manifest
	/// tells that one changed.
	fn carry_compat_tools(
		&self,
		places: &[Place],
		libraries: &[LibraryRecord],
		known: &compat_tools::Given,
	) -> compat_tools::Given {
		let has_as_given = |app: &str| {
			libraries.iter().any(|library| {
				let place = places.iter().find(|place| place.library.path == library.path);
				let mine = || place?.apps().remove(&app.parse().ok()?)?;
				let given = library.apps.get(app);
				given.is_some_and(|given| mine().is_some_and(|mine| mine.version == *given))
			})
		};
		let profile = compat_tools::Profile {
			home: &self.home,
			host_home: &self.host_home,
			steam: self.steam(),
			tools: tools_place(places).map(|place| place.library.path.join(TOOLS)),
			games: libraries
				.iter()
				.flat_map(|library| library.apps.keys().cloned())
				.collect(),
			has_as_given: &has_as_given,
		};
		profile.carry(known)
	}

	/// The folders and layers of a launch. Makes the folders, but for what is in them.
	fn mounts(&self, places: &[Place], given: Given, changed: bool) -> Result<Synced, SyncError> {
		let mut synced = Synced {
			given,
			changed,
			..Default::default()
		};
		for place in places.iter().filter(|place| place.library.common().is_dir()) {
			if !place.in_home {
				synced.libraries.push(OwnFolder {
					own: place.own(),
					at: place.at.clone(),
				});
			}
			synced.layers.push(LayerMount {
				shared: place.library.common(),
				work: self.work(&place.base, &place.inside.join(COMMON), &place.key)?,
				own: place.common(),
				at: place.at.join("steamapps/common"),
			});
		}
		if let Some(place) = tools_place(places) {
			let tools = self.steam().join(TOOLS);
			let own = self.home.join(&tools);
			synced.layers.push(LayerMount {
				shared: place.library.path.join(TOOLS),
				work: self.work(&self.home, &tools, TOOLS)?,
				own,
				at: self.host_home.join(tools),
			});
		}
		// Nothing may reach the kernel's folder while it is in use.
		let in_home = self.home.join(WORK_IN_HOME);
		if synced.layers.iter().any(|layer| layer.work.starts_with(&in_home)) {
			synced.emptied.push(self.host_home.join(WORK_IN_HOME));
		}
		Ok(synced)
	}

	/// The kernel's folder for the layer in the folder `own` below `base`: beside the profile's
	/// layers, or if that is another file system, in the home. Makes both folders, and neither
	/// through a link: the kernel empties its one.
	fn work(&self, base: &Path, own: &Path, key: &str) -> Result<PathBuf, SyncError> {
		let make = |base: &Path, path: &Path| {
			std::fs::create_dir_all(base).map_err(failed("create", base))?;
			let folder = Folder::open(base).map_err(failed("open", base))?;
			folder.make(path).map_err(|error| {
				let path = base.join(path);
				match refuse_links(base, &path) {
					Err(linked) => linked,
					Ok(()) => failed("create", &path)(error),
				}
			})
		};
		let own = make(base, own)?;
		let inside = Path::new(WORK).join(key);
		let work = make(&self.layers, &inside)?;
		if mount_of(&own)? == mount_of(&work)? || base != self.home {
			return Ok(self.layers.join(inside));
		}
		let inside = Path::new(WORK_IN_HOME).join(key);
		make(&self.home, &inside)?;
		Ok(self.home.join(inside))
	}

	/// Give back the space of files in the layers that are the same as the shared ones, and
	/// complete the record of the others. Blocking,
	/// and slow after a game was installed twice. No session may run in the profile. Returns the
	/// bytes, or `None` once `cancelled`.
	pub fn drop_copies(
		&self,
		shared: Vec<SharedLibrary>,
		games: &SharedGames,
		cancelled: &dyn Fn() -> bool,
	) -> Result<Option<u64>, SyncError> {
		self.check()?;
		let mut freed = 0;
		for library in shared.into_iter().filter(|_| any_chosen(games)) {
			let place = self.place(library);
			self.check_place(&place)?;
			let Some(apps) = place.library.apps() else {
				continue;
			};
			let own = place.apps();
			let (Some(mine), Some(theirs)) = (place.open(COMMON)?, place.shared_games()) else {
				continue;
			};
			let same = |id: &u32| {
				let (theirs, mine) = (apps.get(id)?.as_ref()?, own[id].as_ref()?);
				(theirs.ready && theirs.version == mine.version && theirs.folder == mine.folder).then_some(theirs)
			};
			for app in own.keys().filter_map(same) {
				let others = own.iter().filter(|(_, mine)| {
					let mine = mine.as_ref();
					mine.is_some_and(|mine| mine.shares_folder_with(app))
				});
				// Steam's runtime links its files into a copy of itself at each start, which copies
				// them into the layer. Without them it would only copy them again.
				if app.tool || !others.into_iter().all(|(id, _)| same(id).is_some()) {
					continue;
				}
				match layer::drop_copies(&mine, &theirs, &app.folder, cancelled)? {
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

	/// Find out which files of the record are the same in the shared library although they are new
	/// there, before a sync asks. Blocking, and slow for long files, but it goes on where it was
	/// `cancelled`. No session may run in the profile. Returns whether it is done.
	pub fn compare_changes(&self, cancelled: &dyn Fn() -> bool) -> Result<bool, SyncError> {
		self.check()?;
		let known = self.read_changes();
		let mut changes = known.clone();
		let done = changes.iter_mut().all(|(library, files)| {
			let Some(shared) = self.place_of(library).ok().and_then(|place| place.shared_games()) else {
				return true;
			};
			files
				.iter_mut()
				.all(|(path, original)| original.compare(&shared, Path::new(path), cancelled))
		});
		if changes != known {
			self.write_changes(&changes)?;
		}
		Ok(done)
	}

	/// Look into the files of the record: drop those that are copies, of games that the profile
	/// does not have any more, and read what the shared ones of the others are.
	fn complete_changes(
		&self,
		changes: &mut AllChanges,
		cancelled: &dyn Fn() -> bool,
	) -> Result<Option<u64>, SyncError> {
		let mut freed = 0;
		for (library, files) in changes {
			let Ok(place) = self.place_of(library) else {
				continue;
			};
			let (Some(own), Some(shared)) = (place.open(COMMON)?, place.shared_games()) else {
				continue;
			};
			let apps = place.apps();
			let folders: BTreeSet<_> = apps.values().flatten().map(|app| app.folder.as_path()).collect();
			for (path, original) in files {
				if cancelled() {
					return Ok(None);
				}
				let path = Path::new(path);
				if !path.ancestors().any(|folder| folders.contains(folder)) {
					match layer::drop_copy(&own, &shared, path, cancelled)? {
						Some(0) => {},
						Some(bytes) => {
							freed += bytes;
							continue;
						},
						None => return Ok(None),
					}
				}
				if layer::stamp(&own, path).is_some() && !original.read(&shared, path, cancelled) {
					return Ok(None);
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
					// The profile has the manifest still.
					None => place.apps().get(id).and_then(|app| Some(app.as_ref()?.title.clone())),
				};
				replaced.extend(name.map(|name| (*id, name)));
			}
		}
		replaced
	}
}

/// The library whose custom Proton versions a profile sees.
fn tools_place(places: &[Place]) -> Option<&Place> {
	places
		.iter()
		.find(|place| place.library.common().is_dir() && libraries::has_tools(&place.library.path))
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

/// `path` without links, as far as it exists.
pub(super) fn real(path: &Path) -> PathBuf {
	path.ancestors()
		.find_map(|known| Some(known.canonicalize().ok()?.join(path.strip_prefix(known).ok()?)))
		.unwrap_or_else(|| path.to_path_buf())
}

fn refuse_nested(own: &Path, shared: &Path) -> Result<(), SyncError> {
	let (own, shared) = (real(own), real(shared));
	if own.starts_with(&shared) || shared.starts_with(&own) {
		return Err(SyncError::Nested { shared, own });
	}
	Ok(())
}

/// The mount and file system that a folder is on.
fn mount_of(folder: &Folder) -> io::Result<(u32, u32, u64)> {
	use rustix::fs::{AtFlags, StatxFlags};
	let wanted = StatxFlags::BASIC_STATS | StatxFlags::MNT_ID;
	let found = rustix::fs::statx(folder, "", AtFlags::EMPTY_PATH, wanted)?;
	Ok((found.stx_dev_major, found.stx_dev_minor, found.stx_mnt_id))
}

fn remove(path: &Path) -> Result<(), SyncError> {
	match std::fs::remove_file(path) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed("delete", path)(error)),
		_ => Ok(()),
	}
}

/// One shared library while a sync changes what the profile has of it.
struct LibrarySync<'a> {
	place: &'a Place,
	/// `None`: the library is not there now, which leaves everything as it is.
	shared: Option<Apps>,
	own: Apps,
	record: LibraryRecord,
	/// The shared files that the profile has its own version of.
	changes: Changes,
	folders: KnownFolders,
	/// The games that were settled when the profile started, and that time for
	/// [`layer::changes`]. `None` when nothing is known about it.
	settled: Option<(i64, &'a Settled)>,
	/// The profile did not have this library before, so its games are complete without it.
	first: bool,
}

impl LibrarySync<'_> {
	fn given(&self, id: u32) -> Option<&Version> {
		self.record.apps.get(&id.to_string())
	}

	/// Take back a game's files, unless another game that the profile has its own way is in the same
	/// folder. The files that the player changed stay (see [`layer::take_back`]), also those of
	/// other games in the folder.
	fn take_back(&self, id: u32, app: &App) -> Result<bool, SyncError> {
		let theirs = |other: &u32| self.shared.as_ref()?.get(other)?.as_ref();
		let shared_folder = self.own.iter().all(|(other, mine)| {
			let Some(mine) = mine
				.as_ref()
				.filter(|mine| *other != id && mine.shares_folder_with(app))
			else {
				return true;
			};
			self.given(*other) == Some(&mine.version) || theirs(other).is_some_and(|app| app.version == mine.version)
		});
		if shared_folder && let Some(own) = self.place.open(COMMON)? {
			let shared = self.place.shared_games();
			// Nothing is recorded of a tool, but a game may be in its folder.
			let of_a_person = self.changes.keys().any(|path| Path::new(path).starts_with(&app.folder));
			if app.tool && !of_a_person {
				layer::take_back_tool(&own, shared.as_ref(), &app.folder)?;
			} else {
				layer::take_back(&own, shared.as_ref(), &app.folder, &self.changes)?;
			}
		}
		Ok(shared_folder)
	}

	/// Record the files that the profile has its own version of, of each game that it has as the
	/// shared library does, together with every other game in its folder. Steam's own update of a game in
	/// the profile, or one in the shared library that has begun, would look like the player's
	/// changes. This comes before anything is taken back.
	///
	/// Of a game that Steam updated on the PC during the session, or is updating, this records the
	/// files whose shared ones are still from before it: the update did not change these. All that is not in
	/// the record is from the session, as the sync before it recorded the rest.
	fn record_changes(&mut self) -> Result<(), SyncError> {
		let Some(shared) = &self.shared else {
			return Ok(());
		};
		let (Some(own), Some(below)) = (self.place.open(COMMON)?, self.place.shared_games()) else {
			return Ok(());
		};
		let Some(steamapps) = self.place.open(STEAMAPPS)? else {
			return Ok(());
		};
		// Files that the profile's own Steam has begun to change are not the player's.
		let is_same = |id: &u32, mine: &App| {
			let theirs = shared.get(id).and_then(Option::as_ref);
			theirs.is_some_and(|theirs| {
				theirs.ready && !theirs.updating && theirs.version == mine.version && theirs.folder == mine.folder
			})
		};
		let mut others: Vec<&App> = Vec::new();
		let mut same: Vec<&App> = Vec::new();
		for (id, app) in &self.own {
			let Some(app) = app else {
				continue;
			};
			let is_players = is_same(id, app) && is_settled(&steamapps, &id.to_string(), app);
			if is_players { &mut same } else { &mut others }.push(app);
		}
		let shares_with_others = |app: &App| others.iter().any(|other| other.shares_folder_with(app));
		for app in &same {
			if app.tool || shares_with_others(app) {
				continue;
			}
			let mut found = layer::changes(&own, &below, &app.folder, None)?;
			let known = self
				.changes
				.extract_if(.., |path, _| Path::new(path).starts_with(&app.folder));
			for (path, known) in known {
				if let Some(original) = found.get_mut(&path).filter(|original| original.file == known.file) {
					*original = known;
				}
			}
			self.changes.append(&mut found);
		}
		let Some((before, settled)) = self.settled else {
			return Ok(());
		};
		// The profile's own Steam did not change these, and nobody put another folder in the place of
		// the shared one, where files may be new that did not change.
		let as_given = |id: &u32, mine: &App| {
			let id = id.to_string();
			let folder = || below.walk(&mine.folder).ok()??.identity().ok();
			!mine.tool
				&& self.record.apps.get(&id) == Some(&mine.version)
				&& settled.get(&id).is_some_and(|known| folder().as_ref() == Some(known))
				&& is_settled(&steamapps, &id, mine)
		};
		let mut found = Changes::new();
		for (id, app) in &self.own {
			let Some(app) = app.as_ref().filter(|app| as_given(id, app)) else {
				continue;
			};
			let mut others = self.own.iter().filter_map(|(id, other)| Some((id, other.as_ref()?)));
			let alone = others.all(|(id, other)| !other.shares_folder_with(app) || as_given(id, other));
			if alone && !(is_same(id, app) && !shares_with_others(app)) {
				found.append(&mut layer::changes(&own, &below, &app.folder, Some(before))?);
			}
		}
		for (path, original) in found {
			self.changes.entry(path).or_insert(original);
		}
		Ok(())
	}

	/// The files of the record of which only the content can tell whether they are another one now.
	fn open_changes(&self) -> BTreeSet<String> {
		let Some(shared) = self.place.shared_games() else {
			return BTreeSet::new();
		};
		let is_open = |(path, original): &(&String, &layer::Original)| {
			layer::stamp(&shared, Path::new(path)).is_some_and(|now| original.is_open(now))
		};
		self.changes
			.iter()
			.filter(is_open)
			.map(|(path, _)| path.clone())
			.collect()
	}

	/// Find out what the game's files in `open` are, before it is taken back. Only the background reads
	/// long ones. Without a game that the profile `has` already, that can be waited for;
	/// otherwise the shared ones win. Returns whether the game can be given now.
	fn decide_files(&mut self, app: &App, has: bool, open: &BTreeSet<String>) -> bool {
		let Some(shared) = self.place.shared_games() else {
			return true;
		};
		let mut decided = true;
		for path in open.iter().map(Path::new).filter(|path| path.starts_with(&app.folder)) {
			let Some(original) = path.to_str().and_then(|path| self.changes.get_mut(path)) else {
				continue;
			};
			if !original.is_long() {
				original.compare(&shared, path, &|| false);
			}
			if let Some(now) = layer::stamp(&shared, path).filter(|now| original.is_open(*now)) {
				if has && original.is_long() {
					original.give_up(now);
				} else {
					decided = false;
				}
			}
		}
		decided
	}

	fn know_folder(&mut self, app: u32, installed: &App, shared: bool) {
		// The record is text.
		if let Some(folder) = installed.folder.to_str() {
			self.folders.insert(folder.to_string(), KnownFolder { app, shared });
		}
	}

	/// Record whose the folders of the profile's games are, for a reset.
	fn know_folders(&mut self) {
		let own: Vec<_> = self
			.own
			.iter()
			.filter_map(|(id, app)| Some((*id, app.clone()?)))
			.collect();
		let (given, others): (Vec<_>, Vec<_>) = own
			.into_iter()
			.partition(|(id, app)| self.given(*id) == Some(&app.version));
		// The profile's own last, as two apps may have one folder.
		for (apps, shared) in [(given, true), (others, false)] {
			for (id, app) in apps {
				self.know_folder(id, &app, shared);
			}
		}
	}

	/// Remove the games that the profile was given and that are not shared, or not with it, any
	/// more. What the profile installed itself is not among them. The player's version of a file
	/// stays with its record, and is on top again if the profile gets the game again.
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
				self.take_back(id, &app)?;
				// What stays in it is the player's.
				self.know_folder(id, &app, true);
			}
			if let Some(steamapps) = self.place.open(STEAMAPPS)? {
				steamapps.remove_file(OsStr::new(&manifest_name(id)))?;
			}
			self.own.remove(&id);
			self.record.apps.remove(&id.to_string());
		}
		Ok(())
	}

	/// Give the profile the chosen games, and the new installation of those that changed.
	fn give(&mut self, games: &SharedGames, installed: &mut BTreeSet<u32>) -> Result<(), SyncError> {
		let Some(shared) = self.shared.clone() else {
			return Ok(());
		};
		let all: Vec<App> = shared.values().flatten().cloned().collect();
		let open = self.open_changes();
		for (id, app) in shared {
			let Some(app) = app.filter(|app| app.ready) else {
				continue;
			};
			let chosen = chosen(games, id, &app);
			let mine = self.own.get(&id).cloned().flatten();
			// A game that the profile installed itself also uses the shared files at its place.
			if !chosen && mine.is_none() {
				continue;
			}
			// In another of its libraries.
			if mine.is_none() && !self.own.contains_key(&id) && installed.contains(&id) {
				continue;
			}
			let given = self.given(id).cloned();
			match decide(&app.version, mine.as_ref().map(|mine| &mine.version), given.as_ref()) {
				Decision::Same => {},
				Decision::Leave => {
					// Another game in the folder may need the shared files.
					let alone = all.iter().filter(|other| other.shares_folder_with(&app)).count() == 1;
					if self.first
						&& alone
						&& let Some(mine) = &mine
					{
						// Files that only the shared installation has would be in its way.
						if let (Some(own), Some(size)) = (self.place.open(COMMON)?, mine.size)
							&& size > 0
							&& layer::size(&own, &mine.folder)? >= size
						{
							layer::keep_apart(&own, &mine.folder)?;
						}
					}
					continue;
				},
				Decision::Take => {
					if !self.decide_files(&app, mine.is_some(), &open) {
						tracing::info!(
							game = app.title,
							"A game waits until the player's files in it are compared with it"
						);
						continue;
					}
					let manifest = self.place.library.steamapps().join(manifest_name(id));
					let Some(text) = read_text(&manifest, steam_files::LONGEST_MANIFEST)
						.ok()
						.and_then(|text| steam_files::settled(&text))
					else {
						// Steam is writing it. The next sync finds another time or size.
						continue;
					};
					let alone = self.take_back(id, &app)?;
					if let Some(mine) = mine.as_ref().filter(|mine| mine.folder != app.folder) {
						self.take_back(id, mine)?;
					}
					// With files of another game's version in the folder, the profile's Steam
					// updates this one.
					if alone || mine.is_none() {
						std::fs::create_dir_all(&self.place.base).map_err(failed("create", &self.place.base))?;
						let steamapps = Folder::open(&self.place.base)?.make(&self.place.inside.join(STEAMAPPS))?;
						// A crash may leave an unreadable one, which counts as none.
						steamapps.write(OsStr::new(&manifest_name(id)), text.as_bytes(), 0o644, false)?;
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
