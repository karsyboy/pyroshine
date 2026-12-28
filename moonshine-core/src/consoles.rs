//! Consoles: a small machine of its own for a person, inside this PC.
//!
//! A console is a home folder that takes the place of the host's in the application sandbox (a
//! sandbox profile), with a record in the state file: its name, how much of this PC it sees and
//! which shared games it has. A home folder without a record is a console too, with the
//! behavior that profiles always had. An id that only a client or the configuration names is a new
//! console: its first launch records it and makes the folder. Without any of these nothing here has an effect.
//!
//! `Consoles` reads and changes the records and the files. It does not know the running
//! session: whoever resets or removes a console checks that none runs in it, and keeps new ones
//! from starting meanwhile (see `management/consoles.rs`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use moonshine_management::dto::{ClientSettings, ConsoleSettings, ConsoleView, NewConsole, SharedGame, SharedGames};
use serde::de::DeserializeOwned;

use crate::config::Config;
use crate::sandbox::layers::{Obstacle, Unsupported};
use crate::state::{PersistentState, StateError};

pub(crate) mod config;
mod files;
mod layer;
mod libraries;
mod moment;
pub(crate) mod steam_files;
mod sync;
#[cfg(test)]
mod sync_tests;
mod upkeep;

pub use self::config::{ConsolesConfig, ExtraFolder, SharedLibraries};
pub(crate) use self::files::Removed;
use self::files::{Fate, Fates};
pub(crate) use self::libraries::STEAM_FOLDERS;
pub(crate) use self::sync::{linked_layers, own_library};
pub use self::upkeep::{ConsoleUpkeep, UpkeepTask};
pub(crate) use self::upkeep::{LaunchFolders, Turn};

/// The longest name of a console, in characters.
const MAX_NAME: usize = 40;
/// The longest id made from a name, which leaves room for a number behind it.
const MAX_NEW_ID: usize = 32;
/// The most games in a console's list.
const MAX_GAMES: usize = 10_000;
/// Beside the state file: the consoles' home folders, by id. The sandbox's profiles
/// ([`crate::sandbox::profiles::profiles_dir`]) are the same folder.
const HOMES: &str = "profiles";
/// Beside the state file: the consoles' other files, by id.
const FILES: &str = "consoles";
/// In a console's other files: what it changed in shared libraries.
const LAYERS: &str = "layers";
/// In a console's other files: what the last sync with the shared libraries did.
const SYNC_RECORD: &str = "shared.toml";

/// Check a console's id. It names the console's folder, so the rules are the ones of a sandbox
/// profile. The error is a sentence.
pub(crate) fn validate_id(id: &str) -> Result<(), String> {
	crate::sandbox::profiles::validate_name(id).map_err(|error| error.replacen("profile name", "console ID", 1))
}

/// Why a console cannot be read or changed. Each is a sentence for the operator.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConsoleError {
	#[error("{0}")]
	Invalid(String),
	#[error("There is no console with the ID {0:?}.")]
	Unknown(String),
	#[error("Another console is called {0:?}.")]
	NameTaken(String),
	/// Clients, by name, use the console or may switch to it.
	#[error("{} still use{} this console.", .0.join(", "), if .0.len() == 1 { "s" } else { "" })]
	UsedByClients(Vec<String>),
	#[error("The configuration runs {0} in this console. Change that first.")]
	UsedByConfiguration(String),
	#[error("{} is a link. Pyroshine deletes only what it made; remove the link yourself.", .0.display())]
	Linked(PathBuf),
	#[error("Cannot {action} {}: {source}.", path.display())]
	Files {
		action: &'static str,
		path: PathBuf,
		source: std::io::Error,
	},
	/// The former files are in `old`, which stays.
	#[error(
		"Cannot keep {}: {source}. The console's former files are still in {}; delete that folder when you do not need them.",
		path.display(),
		old.display()
	)]
	NotKept {
		path: PathBuf,
		old: PathBuf,
		source: std::io::Error,
	},
	#[error("The consoles are unavailable: {0}.")]
	State(#[from] StateError),
}

/// A console as this PC knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConsoleRecord {
	pub id: String,
	pub settings: ConsoleSettings,
	/// In seconds since 1970. `None` for a home folder from before there were consoles.
	pub created_at: Option<u64>,
}

/// In seconds since 1970.
fn now() -> Option<u64> {
	let now = SystemTime::now().duration_since(UNIX_EPOCH);
	now.map(|time| time.as_secs()).ok()
}

impl ConsoleRecord {
	/// Whether it was made as a console, not as a sandbox profile of an earlier version, which keeps
	/// what it always had. There was no short view then.
	pub(crate) fn is_console(&self) -> bool {
		self.created_at.is_some() || self.settings.view == ConsoleView::Short
	}
}

/// An application or a scanner that always runs in one console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pinned {
	pub console: String,
	/// What the operator knows it by.
	pub application: String,
}

/// The consoles of this PC. A clone is the same registry.
#[derive(Clone)]
pub(crate) struct Consoles {
	state: PersistentState,
	homes: PathBuf,
	files: PathBuf,
	pinned: Arc<[Pinned]>,
	/// Held while a name or id is checked and then taken.
	changes: Arc<Mutex<()>>,
	/// To change files of a console.
	turns: Arc<upkeep::Turns>,
}

impl Consoles {
	/// The consoles in `state`, with the checked configuration that the server runs with.
	pub(crate) fn open(state: &PersistentState, config: &Config) -> Self {
		let data = crate::durable::directory(state.path());
		let files = config.consoles.layers_dir().ok().flatten();
		Self {
			state: state.clone(),
			homes: data.join(HOMES),
			files: files.unwrap_or_else(|| data.join(FILES)),
			pinned: pinned(config).into(),
			changes: Default::default(),
			turns: upkeep::Turns::of(data),
		}
	}

	/// The home folder of a console, which may not exist yet. The id must be valid.
	pub(crate) fn home(&self, id: &str) -> PathBuf {
		self.homes.join(id)
	}

	/// Where a console keeps its changes to the shared libraries outside the home folder. Reset
	/// with the games, and deleted with the console, are this folder and [`Self::sync_record`]
	/// only: `[consoles] layers_dir` may hold other files beside them.
	pub(crate) fn layers(&self, id: &str) -> PathBuf {
		self.files.join(id).join(LAYERS)
	}

	/// The record of the last sync with the shared libraries.
	pub(crate) fn sync_record(&self, id: &str) -> PathBuf {
		self.files.join(id).join(SYNC_RECORD)
	}

	/// The folders of the console `id`, for whatever is done with its files. An error when a link is
	/// in the place of one that Pyroshine makes: it could lead to anybody's files.
	fn folders(&self, id: &str) -> Result<sync::ConsoleFolders, ConsoleError> {
		// Without a home folder of the host, nothing in the console is known by its path.
		let host_home = dirs::home_dir().unwrap_or_else(|| "/nonexistent".into());
		self.folders_with(id, host_home).map_err(ConsoleError::Linked)
	}

	/// The error is the link.
	fn folders_with(&self, id: &str, host_home: PathBuf) -> Result<sync::ConsoleFolders, PathBuf> {
		let layers = self.layers(id);
		match sync::linked_layers(&layers) {
			Some(link) => Err(link),
			None => Ok(sync::ConsoleFolders {
				home: self.home(id),
				layers,
				record: self.sync_record(id),
				host_home,
			}),
		}
	}

	/// The turn to change files of consoles, for as long as the result lives. To be taken before
	/// the authorization gate, and never waited for with it: a sync may take a while.
	pub(crate) async fn turn(&self) -> Turn {
		self.turns.take().await
	}

	/// The console `id` with its settings, or if nothing is recorded of it the ones of a
	/// profile, whether it exists or not.
	pub(crate) fn record(&self, id: &str) -> Result<ConsoleRecord, StateError> {
		Ok(read(id, self.state.console(id)?.as_ref()))
	}

	/// [`Self::record`] for a launch in the console, whose home folder is made after this. A new id
	/// is recorded first: with the folder alone, the next launch would take it for a profile.
	pub(crate) fn record_for_launch(&self, id: &str) -> Result<ConsoleRecord, ConsoleError> {
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let mut console = self.record(id)?;
		if self.is_new(id)? {
			console.created_at = now();
			self.write(id, &console.settings, console.created_at)?;
		}
		Ok(console)
	}

	/// Whether this PC has nothing of `id` yet, though the configuration or a client may name it. It
	/// is no profile of an earlier version then: that has a home folder.
	///
	/// Only a folder that is plainly not there counts. One that cannot be looked at, or whose
	/// place is a link that leads nowhere (the disk with the profiles is away), may be a profile
	/// of an earlier version, and recording that as a console would take its rights for good.
	fn is_new(&self, id: &str) -> Result<bool, StateError> {
		if self.state.console(id)?.is_some() {
			return Ok(false);
		}
		let missing = |error: std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
		let no_home = self.home(id).symlink_metadata().map_or_else(missing, |_| false);
		// A link in place of the folder of all homes, and nothing behind it.
		let homes_away = self.homes.symlink_metadata().is_ok() && self.homes.metadata().is_err();
		Ok(no_home && !homes_away)
	}

	/// The console `id`, if this PC has it.
	pub(crate) fn get(&self, id: &str) -> Result<Option<ConsoleRecord>, StateError> {
		let record = self.state.console(id)?;
		if record.is_none() && !self.known()?.contains(id) {
			return Ok(None);
		}
		Ok(Some(read(id, record.as_ref())))
	}

	/// Every console, by name.
	pub(crate) fn list(&self) -> Result<Vec<ConsoleRecord>, StateError> {
		let records = self.state.consoles()?;
		let mut consoles: Vec<_> = self.known()?.iter().map(|id| read(id, records.get(id))).collect();
		consoles.sort_by_cached_key(|console| (console.settings.name.to_lowercase(), console.id.clone()));
		Ok(consoles)
	}

	/// What the configuration runs in a console.
	pub(crate) fn pinned(&self) -> &[Pinned] {
		&self.pinned
	}

	/// The ids of all consoles: the recorded ones, the home folders, and the ones that a
	/// client uses or the configuration names.
	fn known(&self) -> Result<BTreeSet<String>, StateError> {
		let (clients, _) = self.state.paired_credentials()?;
		let used = clients.into_iter().filter_map(|client| client.settings.console);
		let mut known: BTreeSet<_> = self.state.consoles()?.into_keys().chain(used).collect();
		known.extend(folders(&self.homes));
		known.extend(self.pinned.iter().map(|pinned| pinned.console.clone()));
		known.retain(|id| validate_id(id).is_ok());
		Ok(known)
	}

	/// Whether a client may get `new` settings instead of its `current` ones: every console
	/// that they name anew must exist.
	pub(crate) fn check_client_settings(
		&self,
		new: &ClientSettings,
		current: &ClientSettings,
	) -> Result<(), ConsoleError> {
		let named = new.console.iter().chain(&new.console_choices);
		let mut added = named
			.filter(|id| *id != moonshine_management::dto::HOST_CONSOLE)
			.filter(|id| !crate::clients::settings::names_console(current, id))
			.peekable();
		if added.peek().is_none() {
			return Ok(());
		}
		let known = self.known()?;
		match added.find(|id| !known.contains(*id)) {
			Some(id) => Err(ConsoleError::Unknown(id.clone())),
			None => Ok(()),
		}
	}

	/// Add a console. Its folder follows with its first launch.
	pub(crate) fn create(&self, new: NewConsole) -> Result<ConsoleRecord, ConsoleError> {
		let settings = checked(new.into()).map_err(ConsoleError::Invalid)?;
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		self.refuse_taken_name(&settings.name, None)?;
		let id = self.new_id(&settings.name)?;
		let created_at = now();
		self.write(&id, &settings, created_at)?;
		Ok(ConsoleRecord {
			id,
			settings,
			created_at,
		})
	}

	/// Set what the operator decides about the console `id`. A running session keeps what it
	/// started with.
	pub(crate) fn change(&self, id: &str, settings: ConsoleSettings) -> Result<ConsoleRecord, ConsoleError> {
		let settings = checked(settings).map_err(ConsoleError::Invalid)?;
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let console = self.existing(id)?;
		self.refuse_taken_name(&settings.name, Some(id))?;
		let created_at = if self.is_new(id)? { now() } else { console.created_at };
		self.write(id, &settings, created_at)?;
		Ok(ConsoleRecord {
			settings,
			created_at,
			..console
		})
	}

	/// Record the console `id` as a backup has it, whether this PC knows it or not. Its name
	/// may then be another console's too.
	pub(crate) fn restore(
		&self,
		id: &str,
		settings: &ConsoleSettings,
		created_at: Option<u64>,
	) -> Result<(), ConsoleError> {
		validate_id(id).map_err(ConsoleError::Invalid)?;
		let settings = checked(settings.clone()).map_err(ConsoleError::Invalid)?;
		self.write(id, &settings, created_at)
	}

	/// Empty the console: settings, sign-ins and saves, also those that it has of shared games
	/// outside the home folder or among a shared game's files. The games that it installed or
	/// updated itself stay, unless `remove_games`.
	///
	/// No session may run in the console, and the caller has the [`Self::turn`]. The old files are out of the way when this returns;
	/// [`Removed::delete`] deletes them.
	pub(crate) fn reset(&self, id: &str, remove_games: bool) -> Result<Removed, ConsoleError> {
		self.existing(id)?;
		let home = self.home(id);
		files::refuse_link(&home)?;
		let folders = self.folders(id)?;
		let mut removed = Removed::default();
		if remove_games {
			files::empty(&home, &Fates::new(), &mut removed)?;
			self.set_layers_aside(id, &mut removed)?;
		} else {
			let games = folders.games();
			let emptied = files::empty(&home, &games.home, &mut removed);
			files::empty(&self.layers(id), &games.layers, &mut removed)?;
			emptied?;
		}
		Ok(removed)
	}

	/// Delete the console with its files. While clients name it, that needs `clear_clients`,
	/// which takes it out of their settings. One limited to its console stays limited and is
	/// offered nothing until it gets another.
	///
	/// No session may run in the console, and the caller has the [`Self::turn`]. The files are out
	/// of the way when this returns;
	/// [`Removed::delete`] deletes them.
	pub(crate) fn remove(&self, id: &str, clear_clients: bool) -> Result<Removed, ConsoleError> {
		self.existing(id)?;
		if let Some(pinned) = self.pinned.iter().find(|pinned| pinned.console == id) {
			return Err(ConsoleError::UsedByConfiguration(pinned.application.clone()));
		}
		if !clear_clients {
			let (clients, _) = self.state.paired_credentials()?;
			let users: Vec<_> = clients
				.into_iter()
				.filter(|client| crate::clients::settings::names_console(&client.settings, id))
				.map(|client| client.label.unwrap_or_else(|| "A device without a name".into()))
				.collect();
			if !users.is_empty() {
				return Err(ConsoleError::UsedByClients(users));
			}
		}
		let home = self.home(id);
		files::refuse_link(&home)?;
		let mut removed = Removed::default();
		removed.set_aside(&home)?;
		self.remove_linked_layers(id)?;
		self.set_layers_aside(id, &mut removed)?;
		self.state.remove_console(id)?;
		Ok(removed)
	}

	/// A program that saw the console's folder for its layers may have replaced it. A link there goes
	/// with the console, and what it leads to stays.
	fn remove_linked_layers(&self, id: &str) -> Result<(), ConsoleError> {
		let folder = self.files.join(id);
		match std::fs::symlink_metadata(&folder) {
			Ok(found) if !found.is_dir() => {},
			_ => return Ok(()),
		}
		tracing::warn!(path = %folder.display(), "Removing what is in the place of a console's folder");
		std::fs::remove_file(&folder).map_err(|source| ConsoleError::Files {
			action: "delete",
			path: folder,
			source,
		})
	}

	/// The caller has made sure that no link leads to them.
	fn set_layers_aside(&self, id: &str, removed: &mut Removed) -> Result<(), ConsoleError> {
		removed.set_aside(&self.layers(id))?;
		removed.set_aside(&self.sync_record(id))?;
		removed.also_if_empty(self.files.join(id));
		Ok(())
	}

	/// The files that an earlier run could not finish deleting.
	pub(crate) fn leftovers(&self) -> Vec<Removed> {
		let others = std::fs::read_dir(&self.files).into_iter().flatten().flatten();
		std::iter::once(self.homes.clone())
			// Not what a link leads to.
			.chain(
				others
					.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
					.map(|entry| entry.path()),
			)
			.map(|folder| Removed::left_in(&folder))
			.filter(|left| !left.is_empty())
			.collect()
	}

	/// The space that a reset frees and the space of the games that it keeps, in bytes. `None`
	/// once `cancelled`. Blocking, and slow for many files.
	pub(crate) fn measure(&self, id: &str, cancelled: &dyn Fn() -> bool) -> Option<(u64, u64)> {
		// A home that is a link counts as what it leads to.
		let home = self.home(id);
		let home = std::fs::canonicalize(&home).unwrap_or(home);
		let Ok(folders) = self.folders(id) else {
			// Its layers are not its own.
			return Some((files::disk_usage(&[home], &HashSet::new(), cancelled)?, 0));
		};
		let games = folders.games();
		let layers = folders.layers;
		// Each part of the files without the parts in it that have the other fate.
		let (mut stays, mut goes) = (Vec::new(), vec![home.clone(), layers.clone()]);
		for (folder, fates) in [(home, games.home), (layers, games.layers)] {
			for (path, fate) in fates {
				let part = match fate {
					Fate::Stays => &mut stays,
					Fate::Goes => &mut goes,
				};
				part.push(folder.join(path));
			}
		}
		let without = |parts: &[PathBuf]| parts.iter().cloned().collect();
		Some((
			files::disk_usage(&goes, &without(&stays), cancelled)?,
			files::disk_usage(&stays, &without(&goes), cancelled)?,
		))
	}

	/// Whether consoles can have shared games on this PC, and when they cannot, the reason for the
	/// administrator. The log has the details. Tries it where the consoles' files are. Blocking.
	pub(crate) fn try_layers(&self) -> Result<(), String> {
		try_layers(crate::durable::directory(&self.homes), &self.files)
	}

	fn existing(&self, id: &str) -> Result<ConsoleRecord, ConsoleError> {
		self.get(id)?.ok_or_else(|| ConsoleError::Unknown(id.to_string()))
	}

	fn write(&self, id: &str, settings: &ConsoleSettings, created_at: Option<u64>) -> Result<(), ConsoleError> {
		self.state.change_console(id, |record| {
			record.remove("color");
			record.extend(toml::Table::try_from(settings)?);
			if let Some(created_at) = created_at {
				record.insert("created_at".into(), toml::Value::Integer(created_at as i64));
			}
			Ok(())
		})?;
		Ok(())
	}

	fn refuse_taken_name(&self, name: &str, own: Option<&str>) -> Result<(), ConsoleError> {
		let wanted = name.to_lowercase();
		let taken = self
			.list()?
			.iter()
			.any(|console| Some(console.id.as_str()) != own && console.settings.name.to_lowercase() == wanted);
		if taken {
			return Err(ConsoleError::NameTaken(name.to_string()));
		}
		Ok(())
	}

	/// An id from `name` that nothing on this PC has, whatever its capital letters.
	fn new_id(&self, name: &str) -> Result<String, ConsoleError> {
		let mut base = String::new();
		for c in name.to_lowercase().chars() {
			if c.is_ascii_alphanumeric() {
				base.push(c);
			} else if !base.is_empty() && !base.ends_with('-') {
				base.push('-');
			}
		}
		base.truncate(MAX_NEW_ID);
		let base = match base.trim_end_matches('-') {
			"" => "console",
			base => base,
		};
		let known: HashSet<_> = self.known()?.iter().map(|id| id.to_lowercase()).collect();
		let free = |id: &String| !known.contains(id) && !exists(&self.home(id)) && !exists(&self.files.join(id));
		Ok(std::iter::once(base.to_string())
			.chain((2..).map(|number| format!("{base}-{number}")))
			.find(free)
			.expect("there is always another number"))
	}
}

fn exists(path: &Path) -> bool {
	std::fs::symlink_metadata(path).is_ok()
}

/// The folders in `parent` whose names are valid ids. A link to a folder is one too.
fn folders(parent: &Path) -> Vec<String> {
	std::fs::read_dir(parent)
		.into_iter()
		.flatten()
		.flatten()
		.filter(|entry| entry.path().is_dir())
		.filter_map(|entry| entry.file_name().into_string().ok())
		.filter(|name| validate_id(name).is_ok())
		.collect()
}

/// The ids of the consoles that have a home folder, for the state file at `state`.
pub(crate) fn folders_beside(state: &Path) -> Vec<String> {
	folders(&crate::durable::directory(state).join(HOMES))
}

fn pinned(config: &Config) -> Vec<Pinned> {
	let applications = config.applications.iter().filter_map(|application| {
		Some(Pinned {
			console: application.profile.clone()?,
			application: format!("“{}”", application.title),
		})
	});
	let scanners = config.application_scanners.iter().filter_map(|scanner| {
		Some(Pinned {
			console: scanner.profile()?.to_string(),
			application: format!("the games of the {} scanner", scanner.kind().label()),
		})
	});
	let overrides = config.application_overrides.iter().filter_map(|entry| {
		Some(Pinned {
			console: entry.profile.clone()?,
			application: entry
				.title
				.as_ref()
				.map_or_else(|| entry.key.clone(), |title| format!("“{title}”")),
		})
	});
	applications.chain(scanners).chain(overrides).collect()
}

/// The console `id` from its record. What the record lacks, or has in a form that this version
/// cannot read, is as for a home folder from before there were consoles.
fn read(id: &str, record: Option<&toml::Table>) -> ConsoleRecord {
	fn field<T: DeserializeOwned>(id: &str, record: Option<&toml::Table>, name: &str) -> Option<T> {
		let value = record?.get(name)?.clone();
		value
			.try_into()
			.map_err(|error| tracing::warn!(console = id, name, %error, "Ignoring an unreadable setting of a console"))
			.ok()
	}
	ConsoleRecord {
		id: id.to_string(),
		settings: ConsoleSettings {
			name: field(id, record, "name").unwrap_or_else(|| id.to_string()),
			color: field(id, record, "color"),
			view: field(id, record, "view").unwrap_or(ConsoleView::Whole),
			shared_games: field(id, record, "shared_games").unwrap_or(SharedGames::None),
		},
		created_at: field(id, record, "created_at"),
	}
}

/// `settings` as they are stored, if they are valid.
pub(crate) fn checked(settings: ConsoleSettings) -> Result<ConsoleSettings, String> {
	let name = settings.name.trim();
	if name.is_empty() {
		return Err("A console needs a name.".into());
	}
	if name.chars().count() > MAX_NAME {
		return Err(format!("A console's name is limited to {MAX_NAME} characters."));
	}
	if name.chars().any(char::is_control) {
		return Err("A console's name cannot contain control characters.".into());
	}
	let is_color = |color: &String| {
		let digits = color.strip_prefix('#').unwrap_or_default();
		digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
	};
	let color = settings.color.map(|color| color.to_ascii_lowercase());
	if color.as_ref().is_some_and(|color| !is_color(color)) {
		return Err("A console's color must be like #3f7fd0.".into());
	}
	let shared_games = match settings.shared_games {
		SharedGames::Only(mut games) => {
			games.sort_unstable();
			games.dedup();
			if games.len() > MAX_GAMES {
				return Err(format!("A console's list is limited to {MAX_GAMES} games."));
			}
			SharedGames::Only(games)
		},
		all_or_none => all_or_none,
	};
	Ok(ConsoleSettings {
		name: name.to_string(),
		color,
		view: settings.view,
		shared_games,
	})
}

fn try_layers(data: &Path, files: &Path) -> Result<(), String> {
	let try_in = |folder: &Path, own: bool| {
		let tried = std::fs::create_dir_all(folder)
			.map_err(|error| Unsupported {
				obstacle: Obstacle::Folder,
				detail: format!("Cannot create {}: {error}", folder.display()),
			})
			.and_then(|()| crate::sandbox::layers::supported_in(folder));
		tried.map_err(|error| {
			tracing::warn!(folder = %folder.display(), "Consoles cannot have shared games: {error}");
			explain(error.obstacle, folder, own)
		})
	};
	if files != data.join(FILES) {
		try_in(files, false)?;
	}
	try_in(data, true)
}

/// Why consoles cannot have shared games, for a person who does not know Linux. `own`: `folder`
/// is the one with all of Pyroshine's data, and not the one of the setting.
fn explain(obstacle: Obstacle, folder: &Path, own: bool) -> String {
	const WHAT: &str = "Consoles cannot use the games that are installed on this PC";
	let folder = folder.display();
	let (name, other) = if own {
		(
			"Pyroshine's own folder",
			"Move it to one that has, such as the disk of the system.",
		)
	} else {
		(
			"the folder for changed games",
			"Choose a folder on another disk in the settings, under \"Folder for changed games\".",
		)
	};
	match obstacle {
		Obstacle::Folder => format!(
			"{WHAT}, because Pyroshine cannot write to {name} ({folder}). Check that it exists and belongs to the \
			 account that runs Pyroshine, and that its disk is not full."
		),
		Obstacle::FileSystem => format!(
			"{WHAT}, because the disk with {name} ({folder}) does not have a Linux file system such as ext4, XFS or \
			 btrfs. {other}"
		),
		Obstacle::Permission => format!(
			"{WHAT}, because the security settings of this PC do not allow it. Install Pyroshine from its package, which \
			 brings the permission, and restart the PC."
		),
		Obstacle::Kernel => format!(
			"{WHAT}, because the Linux on this PC is too old or lacks a part that this needs. Update the system and \
			 restart the PC."
		),
		Obstacle::Other => format!("{WHAT}. The log of Pyroshine says why; the health check may help, too."),
	}
}

/// A console as the files on the disk have it.
pub(crate) struct ConsoleOnDisk {
	pub settings: ConsoleSettings,
	pub home: PathBuf,
	pub layers: PathBuf,
}

/// The console `id` of the state file at `state`, with the settings of a profile if there is
/// no record of it.
pub(crate) fn on_disk(state: &Path, config: &ConsolesConfig, id: &str) -> ConsoleOnDisk {
	let records = crate::state::consoles_in(state);
	let data = crate::durable::directory(state);
	let files = config.layers_dir().ok().flatten();
	ConsoleOnDisk {
		settings: read(id, records.get(id)).settings,
		home: data.join(HOMES).join(id),
		layers: files.unwrap_or_else(|| data.join(FILES)).join(id).join(LAYERS),
	}
}

/// [`Consoles::try_layers`] for the health check, which runs without the server's state. `None`
/// when no console in the state file at `state` has shared games.
pub(crate) fn check_layers(state: &Path, config: &ConsolesConfig) -> Option<Result<(), String>> {
	let records = crate::state::consoles_in(state);
	records
		.iter()
		.any(|(id, record)| has_shared_games(&read(id, Some(record)).settings))
		.then(|| {
			let data = crate::durable::directory(state);
			let files = config.layers_dir()?;
			try_layers(data, &files.unwrap_or_else(|| data.join(FILES)))
		})
}

/// Whether a console with these settings has shared games.
pub(crate) fn has_shared_games(settings: &ConsoleSettings) -> bool {
	sync::any_chosen(&settings.shared_games)
}

/// The games that consoles can share, by title: the ones installed in the shared libraries.
/// Blocking.
pub(crate) fn shared_games(config: &ConsolesConfig) -> Vec<SharedGame> {
	dirs::home_dir().map_or_else(Vec::new, |home| shared_games_of(config, &home))
}

fn shared_games_of(config: &ConsolesConfig, home: &Path) -> Vec<SharedGame> {
	let libraries = libraries::shared(config, home).unwrap_or_else(|error| {
		tracing::warn!(%error, "Cannot read Steam's list of libraries");
		Vec::new()
	});
	let mut games = BTreeMap::new();
	for (id, app) in libraries.iter().filter_map(|library| library.apps()).flatten() {
		if let Some(app) = app.filter(|app| !app.tool && app.ready) {
			games.entry(id).or_insert(SharedGame {
				app_id: id,
				title: app.title,
				size_bytes: app.size,
			});
		}
	}
	let mut games: Vec<_> = games.into_values().collect();
	games.sort_by_cached_key(|game| game.title.to_lowercase());
	games
}

/// What is recorded of the consoles, for a backup. Home folders without a record are left out.
pub(crate) fn recorded(state: &PersistentState) -> Result<BTreeMap<String, ConsoleRecord>, StateError> {
	let records = state.consoles()?;
	Ok(records
		.iter()
		.filter(|(id, _)| validate_id(id).is_ok())
		.map(|(id, record)| (id.clone(), read(id, Some(record))))
		.collect())
}

#[cfg(test)]
mod tests;
