//! Profiles: a small machine of its own for a person, inside this PC.
//!
//! A profile is a home folder that takes the place of the host's in the application sandbox (a
//! sandbox profile), with a record in the state file: its name, how much of this PC it sees and
//! which shared games it has. A home folder without a record is a profile too, with the
//! behavior that profiles always had. An id that only a client or the configuration names is a new
//! profile: its first launch records it and makes the folder. Without any of these nothing here has an effect.
//!
//! `Profiles` reads and changes the records and the files. It does not know the running
//! session: whoever resets or removes a profile checks that none runs in it, and keeps new ones
//! from starting meanwhile (see `management/profiles.rs`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use moonshine_management::dto::{
	ClientSettings, HOST_PROFILE, NO_PROFILE, NewProfile, ProfileSettings, ProfileView, SharedGame, SharedGames,
};
use serde::de::DeserializeOwned;

use crate::config::Config;
use crate::sandbox::layers::{Obstacle, Unsupported};
use crate::state::{PersistentState, StateError};
use crate::untrusted::Folder;

mod compat_tools;
pub(crate) mod config;
mod copy;
mod files;
mod icons;
mod layer;
mod libraries;
mod moment;
pub(crate) mod pin;
pub(crate) mod steam_files;
mod sync;
#[cfg(test)]
mod sync_tests;
mod upkeep;

pub use self::config::ProfilesConfig;
#[cfg(test)]
pub(crate) use self::config::SharedLibraries;
pub(crate) use self::copy::{Copied, Copy, Copying, LeftOut, NotCopied};
pub(crate) use self::files::Removed;
use self::files::{Fate, Fates, Spot};
pub(crate) use self::icons::{IconError, MAX_UPLOAD, SIZE as ICON_SIZE, builtin as builtin_icons, is_icon};
pub(crate) use self::libraries::STEAM_FOLDERS;
pub(crate) use self::sync::{linked_layers, own_library};
pub(crate) use self::upkeep::Emptied;
pub(crate) use self::upkeep::{LaunchFolders, Turn};
pub use self::upkeep::{ProfileUpkeep, UpkeepTask};

/// What people call the account that runs Pyroshine, among the profiles.
pub(crate) const MAIN_PROFILE: &str = "Main profile";
/// The longest name of a profile, in characters.
const MAX_NAME: usize = 40;
/// The longest id made from a name, which leaves room for a number behind it.
const MAX_NEW_ID: usize = 32;
/// Why `icon` cannot be one.
const NO_ICON: &str = "This is not the name of an icon.";
/// The most games in a profile's list.
const MAX_GAMES: usize = 10_000;
/// Beside the state file: the profiles' home folders, by id. The sandbox's profiles
/// ([`crate::sandbox::profiles::profiles_dir`]) are the same folder.
const HOMES: &str = "profiles";
/// Beside the state file: the profiles' other files, by id.
const FILES: &str = "profile-layers";
/// In a profile's other files: what it changed in shared libraries.
const LAYERS: &str = "layers";
/// In a profile's other files: what the last sync with the shared libraries did.
const SYNC_RECORD: &str = "shared.toml";
/// In a profile's record: what is stored of its PIN ([`pin::stored`]). No setting of
/// [`ProfileSettings`], so that nothing that shows or changes those ever has it.
const PIN: &str = "pin";
/// In the record of a profile that empties itself: something ran in it since it was emptied. No
/// program in a profile sees the state file.
const TO_EMPTY: &str = "to_empty";

/// Check a profile's id. It names the profile's folder, so the rules are the ones of a sandbox
/// profile. The error is a sentence.
pub(crate) fn validate_id(id: &str) -> Result<(), String> {
	crate::sandbox::profiles::validate_name(id).map_err(|error| error.replacen("profile name", "profile ID", 1))
}

/// Why a profile cannot be read or changed. Each is a sentence for the operator.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProfileError {
	#[error("{0}")]
	Invalid(String),
	#[error("There is no profile with the ID {0:?}.")]
	Unknown(String),
	#[error("Another profile is called {0:?}.")]
	NameTaken(String),
	/// These clients, by name, are assigned to the profile.
	#[error("{} still use{} this profile.", .0.join(", "), if .0.len() == 1 { "s" } else { "" })]
	UsedByClients(Vec<String>),
	#[error("The configuration runs {0} in this profile. Change that first.")]
	UsedByConfiguration(String),
	#[error("{} is a link. Pyroshine deletes only what it made; remove the link yourself.", .0.display())]
	Linked(PathBuf),
	#[error("{} is a link, so this profile cannot be copied.", .0.display())]
	CopiedLink(PathBuf),
	#[error("This profile still has the files of its last use. It can be copied once it has been emptied.")]
	ToBeEmptied,
	#[error("This profile is being copied. Stop the copy first, or wait until it is done.")]
	BeingCopied,
	#[error("Another profile is being copied. Try again when that is done.")]
	CopyRuns,
	/// In bytes. The reserve is to stay free.
	#[error(
		"The disk has too little space for the copy: it needs up to {} more, {} are free, and {} of that are kept free.",
		gigabytes(*needed),
		gigabytes(*free),
		gigabytes(*reserve)
	)]
	NoSpace { needed: u64, free: u64, reserve: u64 },
	#[error("The disk cannot hold as many more files as the copy needs.")]
	TooManyFiles,
	#[error("Cannot {action} {}: {source}.", path.display())]
	Files {
		action: &'static str,
		path: PathBuf,
		source: std::io::Error,
	},
	/// The former files are in `old`, which stays.
	#[error(
		"Cannot keep {}: {source}. The profile's former files are still in {}; a reset together with the games deletes them.",
		path.display(),
		old.display()
	)]
	NotKept {
		path: PathBuf,
		old: PathBuf,
		source: std::io::Error,
	},
	#[error(
		"Cannot tell which games to keep, because {} cannot be read: {source}. Nothing was deleted. Reset the profile \
		 together with the games, or repair that first.",
		path.display()
	)]
	GamesUnknown { path: PathBuf, source: std::io::Error },
	#[error("The operation was interrupted: {0}.")]
	Interrupted(String),
	#[error("The profiles are unavailable: {0}.")]
	State(#[from] StateError),
}

fn gigabytes(bytes: u64) -> String {
	format!("{:.1} GiB", bytes as f64 / f64::from(1 << 30))
}

/// A profile as this PC knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileRecord {
	pub id: String,
	pub settings: ProfileSettings,
	/// In seconds since 1970. `None` for a home folder from before 0.27.
	pub created_at: Option<u64>,
}

/// In seconds since 1970.
fn now() -> Option<u64> {
	let now = SystemTime::now().duration_since(UNIX_EPOCH);
	now.map(|time| time.as_secs()).ok()
}

impl ProfileRecord {
	/// Whether it is kept from the services of the PC: every profile but a sandbox profile of a version
	/// before 0.27, which keeps what it always had. There was no short view then.
	pub(crate) fn is_kept_apart(&self) -> bool {
		self.created_at.is_some() || self.settings.view == ProfileView::Short
	}
}

/// An application or a scanner that always runs in one profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pinned {
	pub profile: String,
	/// What the operator knows it by.
	pub application: String,
}

/// The profiles of this PC. A clone is the same registry.
#[derive(Clone)]
pub(crate) struct Profiles {
	state: PersistentState,
	homes: PathBuf,
	files: PathBuf,
	host_home: Option<PathBuf>,
	pinned: Arc<[Pinned]>,
	/// Held while a name or id is checked and then taken.
	changes: Arc<Mutex<()>>,
	/// To change files of a profile.
	turns: Arc<upkeep::Turns>,
	/// The wrong tries for the PINs.
	attempts: Arc<pin::Attempts>,
}

impl Profiles {
	/// The profiles in `state`, with the checked configuration that the server runs with.
	pub(crate) fn open(state: &PersistentState, config: &Config) -> Self {
		Self::with(state, config, dirs::home_dir())
	}

	fn with(state: &PersistentState, config: &Config, host_home: Option<PathBuf>) -> Self {
		let data = crate::durable::directory(state.path());
		let files = config.profiles.layers_dir().ok().flatten();
		Self {
			state: state.clone(),
			homes: data.join(HOMES),
			files: files.unwrap_or_else(|| data.join(FILES)),
			host_home,
			pinned: pinned(config).into(),
			changes: Default::default(),
			turns: upkeep::Turns::of(data),
			attempts: Default::default(),
		}
	}

	/// The home folder of a profile, which may not exist yet. The id must be valid.
	pub(crate) fn home(&self, id: &str) -> PathBuf {
		self.homes.join(id)
	}

	/// Where a profile keeps its changes to the shared libraries outside the home folder. Reset
	/// with the games, and deleted with the profile, are this folder and [`Self::sync_record`]
	/// only: `[profiles] layers_dir` may hold other files beside them.
	pub(crate) fn layers(&self, id: &str) -> PathBuf {
		self.files.join(id).join(LAYERS)
	}

	/// The record of the last sync with the shared libraries.
	pub(crate) fn sync_record(&self, id: &str) -> PathBuf {
		self.files.join(id).join(SYNC_RECORD)
	}

	/// The folders of the profile `id`, for whatever is done with its files. An error when a link is
	/// in the place of one that Pyroshine makes: it could lead to anybody's files.
	fn folders(&self, id: &str) -> Result<sync::ProfileFolders, ProfileError> {
		// Without a home folder of the host, nothing in the profile is known by its path.
		let host_home = self.host_home.clone().unwrap_or_else(|| "/nonexistent".into());
		self.folders_with(id, host_home).map_err(ProfileError::Linked)
	}

	/// The error is the link.
	fn folders_with(&self, id: &str, host_home: PathBuf) -> Result<sync::ProfileFolders, PathBuf> {
		let layers = self.layers(id);
		match sync::linked_layers(&layers) {
			Some(link) => Err(link),
			None => Ok(sync::ProfileFolders {
				home: self.home(id),
				layers,
				record: self.sync_record(id),
				host_home,
			}),
		}
	}

	/// The turn to change files of profiles, for as long as the result lives. To be taken before
	/// the authorization gate, and never waited for with it: a sync may take a while.
	pub(crate) async fn turn(&self) -> Turn {
		self.turns.take().await
	}

	/// The profile `id` with its settings, or if nothing is recorded of it the ones of a sandbox
	/// profile from before 0.27, whether it exists or not.
	pub(crate) fn record(&self, id: &str) -> Result<ProfileRecord, StateError> {
		Ok(read(id, self.state.profile(id)?.as_ref()))
	}

	/// [`Self::record`] for a launch in the profile, whose home folder is made after this. A new id
	/// is recorded first: with the folder alone, the next launch would take it for a sandbox profile
	/// from before 0.27.
	pub(crate) fn record_for_launch(&self, id: &str) -> Result<ProfileRecord, ProfileError> {
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let mut profile = self.record(id)?;
		if self.is_new(id)? {
			profile.created_at = now();
			self.write(id, &profile.settings, profile.created_at)?;
		}
		Ok(profile)
	}

	/// Whether this PC has nothing of `id` yet, though the configuration or a client may name it. It
	/// is no sandbox profile of an earlier version then: that has a home folder.
	///
	/// Only a folder that is plainly not there counts. One that cannot be looked at, or whose
	/// place is a link that leads nowhere (the disk with the profiles is away), may be a sandbox
	/// profile of an earlier version, and recording that as one of today's would take its rights
	/// for good.
	fn is_new(&self, id: &str) -> Result<bool, StateError> {
		if self.state.profile(id)?.is_some() {
			return Ok(false);
		}
		let missing = |error: std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
		let no_home = self.home(id).symlink_metadata().map_or_else(missing, |_| false);
		// A link in place of the folder of all homes, and nothing behind it.
		let homes_away = self.homes.symlink_metadata().is_ok() && self.homes.metadata().is_err();
		Ok(no_home && !homes_away)
	}

	/// The profile `id`, if this PC has it.
	pub(crate) fn get(&self, id: &str) -> Result<Option<ProfileRecord>, StateError> {
		let record = self.state.profile(id)?;
		if record.is_none() && !self.known()?.contains(id) {
			return Ok(None);
		}
		Ok(Some(read(id, record.as_ref())))
	}

	/// Every profile, by name.
	pub(crate) fn list(&self) -> Result<Vec<ProfileRecord>, StateError> {
		let records = self.state.profiles()?;
		let mut profiles: Vec<_> = self.known()?.iter().map(|id| read(id, records.get(id))).collect();
		profiles.sort_by_cached_key(|profile| (profile.settings.name.to_lowercase(), profile.id.clone()));
		Ok(profiles)
	}

	/// What the configuration runs in a profile.
	pub(crate) fn pinned(&self) -> &[Pinned] {
		&self.pinned
	}

	/// The ids of all profiles: the recorded ones, the home folders, and the ones that a
	/// client is assigned to or the configuration names.
	fn known(&self) -> Result<BTreeSet<String>, StateError> {
		let (clients, _) = self.state.paired_credentials()?;
		let used = clients.into_iter().flat_map(|client| client.settings.profile_choices);
		let mut known: BTreeSet<_> = self.state.profiles()?.into_keys().chain(used).collect();
		known.extend(folders(&self.homes));
		known.extend(self.pinned.iter().map(|pinned| pinned.profile.clone()));
		known.retain(|id| validate_id(id).is_ok());
		Ok(known)
	}

	/// Whether a client may get `new` settings instead of its `current` ones: every profile
	/// that they name anew must exist.
	pub(crate) fn check_client_settings(
		&self,
		new: &ClientSettings,
		current: &ClientSettings,
	) -> Result<(), ProfileError> {
		let mut added = new
			.profile_choices
			.iter()
			.filter(|id| *id != HOST_PROFILE && *id != NO_PROFILE)
			.filter(|id| !current.is_assigned_to(id))
			.peekable();
		if added.peek().is_none() {
			return Ok(());
		}
		let known = self.known()?;
		match added.find(|id| !known.contains(*id)) {
			Some(id) => Err(ProfileError::Unknown(id.clone())),
			None => Ok(()),
		}
	}

	/// Assign the paired clients in `clients` to the profile `id`, or with [`HOST_PROFILE`] to the Main
	/// profile, and take it from all others.
	pub(crate) fn set_clients(&self, id: &str, clients: &HashSet<String>) -> Result<bool, ProfileError> {
		if id != HOST_PROFILE {
			self.existing(id)?;
		}
		Ok(self.state.set_profile_clients(id, clients)?)
	}

	/// What is stored of the PIN of the profile `profile`, or of the Main profile with `None`, if it
	/// has one. The Main profile's only counts while there are other profiles: without them nothing
	/// shows that there are profiles at all, and nothing could take the PIN away.
	///
	/// One that cannot be read is still a PIN, which nothing matches: the profile stays closed until
	/// the operator sets the PIN again.
	fn stored_pin(&self, profile: Option<&str>) -> Result<Option<String>, StateError> {
		Ok(match profile {
			Some(id) => {
				let record = self.state.profile(id)?;
				let stored = record.as_ref().and_then(|record| record.get(PIN));
				stored.map(|stored| stored.as_str().unwrap_or_default().to_owned())
			},
			None => self
				.state
				.main_profile_pin()?
				.filter(|_| !self.known().is_ok_and(|known| known.is_empty())),
		})
	}

	/// Whether the player has to type a PIN before something starts in `profile`. Yes too if that
	/// cannot be read.
	pub(crate) fn has_pin(&self, profile: Option<&str>) -> bool {
		self.stored_pin(profile).map_or(true, |stored| stored.is_some())
	}

	/// Try `pin` for `profile`. Takes a moment, as [`pin::matches`]: not for an async worker.
	pub(crate) fn try_pin(&self, profile: Option<&str>, pin: Option<pin::Pin>) -> Result<pin::Tried, StateError> {
		let Some(stored) = self.stored_pin(profile)? else {
			return Ok(pin::Tried::Open);
		};
		Ok(match pin {
			Some(pin) => self.attempts.try_pin(profile, &stored, pin, std::time::Instant::now()),
			None => pin::Tried::Needed,
		})
	}

	/// Give `profile` the PIN that `stored` was made from ([`pin::stored`]), or none. Returns whether
	/// that changed anything. A session that runs is not asked again.
	pub(crate) fn set_pin(&self, profile: Option<&str>, stored: Option<String>) -> Result<bool, ProfileError> {
		if stored.as_deref().is_some_and(|stored| !pin::is_stored(stored)) {
			return Err(ProfileError::Invalid(
				"This is not a PIN as Pyroshine stores it.".into(),
			));
		}
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let Some(id) = profile else {
			if stored.is_some() && self.known()?.is_empty() {
				return Err(ProfileError::Invalid(
					"The Main profile can have a PIN once there is another profile.".into(),
				));
			}
			return Ok(self.state.set_main_profile_pin(stored)?);
		};
		self.existing(id)?;
		// As for any change: an id that only a client or the configuration names is recorded as new.
		let created_at = if self.is_new(id)? { now() } else { None };
		Ok(self.state.change_profile(id, |record| {
			match stored {
				Some(stored) => record.insert(PIN.into(), stored.into()),
				None => record.remove(PIN),
			};
			if let Some(created_at) = created_at {
				record.insert("created_at".into(), toml::Value::Integer(created_at as i64));
			}
			Ok(())
		})?)
	}

	/// Add a profile. Its folder follows with its first launch.
	pub(crate) fn create(&self, new: NewProfile) -> Result<ProfileRecord, ProfileError> {
		let settings = checked(new.into()).map_err(ProfileError::Invalid)?;
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		self.refuse_taken_name(&settings.name, None)?;
		self.check_picture(settings.icon.as_deref())?;
		let id = self.new_id(&settings.name)?;
		let created_at = now();
		self.write(&id, &settings, created_at)?;
		Ok(ProfileRecord {
			id,
			settings,
			created_at,
		})
	}

	/// Set what the operator decides about the profile `id`. A running session keeps what it
	/// started with.
	pub(crate) fn change(&self, id: &str, settings: ProfileSettings) -> Result<ProfileRecord, ProfileError> {
		let settings = checked(settings).map_err(ProfileError::Invalid)?;
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let profile = self.existing(id)?;
		self.refuse_taken_name(&settings.name, Some(id))?;
		let created_at = if self.is_new(id)? { now() } else { profile.created_at };
		let former = (profile.settings.icon != settings.icon).then_some(profile.settings.icon.as_deref());
		if former.is_some() {
			self.check_picture(settings.icon.as_deref())?;
		}
		self.write(id, &settings, created_at)?;
		if let Some(former) = former {
			self.drop_pictures(former);
		}
		Ok(ProfileRecord {
			settings,
			created_at,
			..profile
		})
	}

	/// Record the profile `id` as a backup has it, whether this PC knows it or not. Its name
	/// may then be another profile's too, and its picture is not in the backup: without it on this PC, the
	/// profile shows its letter.
	pub(crate) fn restore(
		&self,
		id: &str,
		settings: &ProfileSettings,
		created_at: Option<u64>,
	) -> Result<(), ProfileError> {
		validate_id(id).map_err(ProfileError::Invalid)?;
		let settings = checked(settings.clone()).map_err(ProfileError::Invalid)?;
		self.write(id, &settings, created_at)
	}

	/// Empty the profile: settings, sign-ins and saves, also those that it has of shared games
	/// outside the home folder or among a shared game's files. The games that it installed or
	/// updated itself stay, unless `remove_games`.
	///
	/// No session may run in the profile, and the caller has the [`Self::turn`]. The old files are out of the way when this returns;
	/// [`Removed::delete`] deletes them.
	pub(crate) fn reset(&self, id: &str, remove_games: bool) -> Result<Removed, ProfileError> {
		self.existing(id)?;
		let home = self.home(id);
		files::refuse_link(&home)?;
		let own = self.own_files(id)?;
		let folders = self.folders(id)?;
		#[cfg(test)]
		files::tests::meanwhile();
		let mut removed = Removed::default();
		let home = Spot::at(&home)?;
		if remove_games {
			if let Some(home) = &home {
				files::empty(home, &Fates::new(), &mut removed)?;
			}
			self.set_layers_aside(id, own.as_ref(), &mut removed)?;
		} else {
			let layers = own.as_ref().map(|own| own.folder(OsStr::new(LAYERS)));
			let mut games = folders.games_unlocked(layers.transpose().map(Option::flatten));
			if let Some((path, source)) = games.unread.pop() {
				return Err(ProfileError::GamesUnknown { path, source });
			}
			let emptied = home.map_or(Ok(()), |home| files::empty(&home, &games.home, &mut removed));
			if let Some(own) = &own {
				let layers = Spot::new(own, self.layers(id));
				files::empty(&layers, &games.layers, &mut removed)?;
			}
			emptied?;
		}
		self.take_leftovers(id, remove_games, &mut removed);
		removed.sync()?;
		Ok(removed)
	}

	/// The folder with the profile's other files, if it is there. A program that saw it may have locked it, and
	/// may put a link in its place at any time. So whoever takes files away opens it once, and goes on from there.
	fn own_files(&self, id: &str) -> Result<Option<Arc<Folder>>, ProfileError> {
		let path = self.files.join(id);
		let failed = |source| ProfileError::Files {
			action: "open",
			path: path.clone(),
			source,
		};
		let Some(files) = opened(&self.files).map_err(failed)? else {
			return Ok(None);
		};
		if let Some(own) = files.folder(OsStr::new(id)).map_err(failed)? {
			let _ = own.make_writable();
			return Ok(Some(Arc::new(own)));
		}
		match files.find(OsStr::new(id)).map_err(failed)? {
			None => Ok(None),
			Some(found) if found.is_link() => Err(ProfileError::Linked(path)),
			Some(_) => Err(failed(std::io::ErrorKind::NotADirectory.into())),
		}
	}

	/// Add to `removed` what earlier attempts left of the files of the profile `id`. What a reset should
	/// have kept and could not stays, unless `with_games`.
	fn take_leftovers(&self, id: &str, with_games: bool, removed: &mut Removed) {
		let folders = || self.folders(id).ok();
		let is_needless_home = |old: &Path| {
			let old = folders().map(|folders| sync::ProfileFolders {
				home: old.into(),
				..folders
			});
			with_games || old.is_some_and(|old| !old.has_games_in_home())
		};
		let are_needless_layers = |old: &Path| {
			let old = folders().map(|folders| sync::ProfileFolders {
				layers: old.into(),
				..folders
			});
			with_games || old.is_some_and(|old| !old.has_games_in_layers())
		};
		let known = self.get(id).is_ok_and(|profile| profile.is_some());
		if let Ok(Some(home)) = Spot::at(&self.home(id)) {
			removed.take_leftovers(&home, known, &is_needless_home);
		}
		// Not what a link leads to.
		if let Ok(Some(own)) = self.own_files(id)
			&& sync::linked_layers(&self.layers(id)).is_none()
		{
			let (layers, record) = (self.layers(id), self.sync_record(id));
			removed.take_leftovers(&Spot::new(&own, layers), known, &are_needless_layers);
			removed.take_leftovers(&Spot::new(&own, record), known, &|_| true);
		}
	}

	/// Note that something is about to run in the profile `id`, which empties itself. It lasts until
	/// [`Self::empty_after_use`], also if the server or the PC stops before.
	fn note_use(&self, id: &str) -> Result<(), StateError> {
		self.state.note_in_profile(id, |record| {
			record.insert(TO_EMPTY.into(), true.into());
		})?;
		Ok(())
	}

	/// The profiles that empty themselves and were used since.
	fn to_empty(&self) -> Result<Vec<String>, StateError> {
		let records = self.state.profiles()?.into_iter();
		let due = records.filter(|(id, record)| validate_id(id).is_ok() && is_to_empty(id, record));
		Ok(due.map(|(id, _)| id).collect())
	}

	/// Reset the profile `id` with its games, if it empties itself and was used since: in a game that
	/// stays, a visitor could leave a program for the next one. `None` if not. The same rules as for
	/// [`Self::reset`] apply. After an error it is still to be emptied.
	fn empty_after_use(&self, id: &str) -> Result<Option<Removed>, ProfileError> {
		if !self.state.profile(id)?.is_some_and(|record| is_to_empty(id, &record)) {
			return Ok(None);
		}
		let removed = self.reset(id, true)?;
		// Not before: after an interruption, a profile that is empty is emptied again.
		self.state.note_in_profile(id, |record| {
			record.remove(TO_EMPTY);
		})?;
		Ok(Some(removed))
	}

	/// Delete the profile with its files. While clients are assigned to it, that needs
	/// `clear_clients`, which takes it from them. One that had no other then has the Main profile,
	/// as whenever its last profile is taken from a client: whoever asks says so to the operator first.
	///
	/// No session may run in the profile, and the caller has the [`Self::turn`]. The files are out
	/// of the way when this returns;
	/// [`Removed::delete`] deletes them.
	pub(crate) fn remove(&self, id: &str, clear_clients: bool) -> Result<Removed, ProfileError> {
		let profile = self.existing(id)?;
		if let Some(pinned) = self.pinned.iter().find(|pinned| pinned.profile == id) {
			return Err(ProfileError::UsedByConfiguration(pinned.application.clone()));
		}
		if !clear_clients {
			let (clients, _) = self.state.paired_credentials()?;
			let users: Vec<_> = clients
				.into_iter()
				.filter(|client| client.settings.is_assigned_to(id))
				.map(|client| client.label.unwrap_or_else(|| "A device without a name".into()))
				.collect();
			if !users.is_empty() {
				return Err(ProfileError::UsedByClients(users));
			}
		}
		let home = self.home(id);
		files::refuse_link(&home)?;
		self.remove_linked_layers(id)?;
		let own = self.own_files(id)?;
		let mut removed = Removed::default();
		if let Some(home) = Spot::at(&home)? {
			removed.set_aside(&home)?;
		}
		self.set_layers_aside(id, own.as_ref(), &mut removed)?;
		self.take_leftovers(id, true, &mut removed);
		removed.sync()?;
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let last = self.known()?.iter().all(|known| known == id);
		self.state.remove_profile(id, last)?;
		self.drop_pictures(profile.settings.icon.as_deref());
		Ok(removed)
	}

	/// A program that saw the profile's folder for its layers may have replaced it. A link there goes
	/// with the profile, and what it leads to stays.
	fn remove_linked_layers(&self, id: &str) -> Result<(), ProfileError> {
		let path = self.files.join(id);
		let remove = || {
			let name = OsStr::new(id);
			let Some(files) = opened(&self.files)? else {
				return Ok(());
			};
			match files.find(name)? {
				Some(found) if !found.is_folder() => {
					tracing::warn!(path = %path.display(), "Removing what is in the place of a profile's folder");
					files.remove_file(name)
				},
				_ => Ok(()),
			}
		};
		remove().map_err(|source| ProfileError::Files {
			action: "delete",
			path: path.clone(),
			source,
		})
	}

	/// `own` is the folder that they are in, from [`Self::own_files`].
	fn set_layers_aside(&self, id: &str, own: Option<&Arc<Folder>>, removed: &mut Removed) -> Result<(), ProfileError> {
		if let Some(own) = own {
			removed.set_aside(&Spot::new(own, self.layers(id)))?;
			removed.set_aside(&Spot::new(own, self.sync_record(id)))?;
		}
		self.remove_if_empty(id, removed);
		Ok(())
	}

	/// The folder with the profile's other files goes with `removed`, unless something else is in it.
	fn remove_if_empty(&self, id: &str, removed: &mut Removed) {
		if let Ok(Some(folder)) = Spot::at(&self.files.join(id)) {
			removed.also_if_empty(folder);
		}
	}

	/// The files that an earlier run could not finish deleting. Blocking, and to be called with the
	/// [`Self::turn`]: it looks for games in them.
	pub(crate) fn leftovers(&self) -> Vec<Removed> {
		self.drop_pictures(None);
		let others = std::fs::read_dir(&self.files).into_iter().flatten().flatten();
		let mut ids = files::names_left_in(&self.homes);
		ids.extend(others.filter_map(|entry| entry.file_name().into_string().ok()));
		ids.retain(|id| validate_id(id).is_ok());
		let left_of = |id: String| {
			// Also of one that nothing names: a power cut in the middle of a reset leaves a profile
			// without a record like that. Deleting one leaves only what goes anyway.
			let profile = self.get(&id).ok().flatten();
			let with_games = profile.is_some_and(|profile| profile.settings.empties_itself);
			let mut removed = Removed::default();
			self.take_leftovers(&id, with_games, &mut removed);
			self.remove_if_empty(&id, &mut removed);
			removed
		};
		let profiles = ids.into_iter().map(left_of);
		profiles
			.chain(self.unfinished_copies())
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

	/// Whether profiles can have shared games on this PC, and when they cannot, the reason for the
	/// administrator. The log has the details. Tries it where the profiles' files are. Blocking.
	pub(crate) fn try_layers(&self) -> Result<(), String> {
		try_layers(crate::durable::directory(&self.homes), &self.files)
	}

	fn existing(&self, id: &str) -> Result<ProfileRecord, ProfileError> {
		self.get(id)?.ok_or_else(|| ProfileError::Unknown(id.to_string()))
	}

	fn write(&self, id: &str, settings: &ProfileSettings, created_at: Option<u64>) -> Result<(), ProfileError> {
		self.state.change_profile(id, |record| {
			record.remove("color");
			record.remove("icon");
			record.remove("empties_itself");
			record.extend(toml::Table::try_from(settings)?);
			// What is in it now stays, whenever it is to empty itself again.
			if !settings.empties_itself {
				record.remove(TO_EMPTY);
			}
			if let Some(created_at) = created_at {
				record.insert("created_at".into(), toml::Value::Integer(created_at as i64));
			}
			Ok(())
		})?;
		Ok(())
	}

	fn refuse_taken_name(&self, name: &str, own: Option<&str>) -> Result<(), ProfileError> {
		let wanted = name.to_lowercase();
		let taken = self
			.list()?
			.iter()
			.any(|profile| Some(profile.id.as_str()) != own && profile.settings.name.to_lowercase() == wanted)
			|| wanted == MAIN_PROFILE.to_lowercase();
		let copy = self.turns.copy();
		if taken || copy.as_ref().is_some_and(|copy| copy.name.to_lowercase() == wanted) {
			return Err(ProfileError::NameTaken(name.to_string()));
		}
		Ok(())
	}

	/// An id from `name` that nothing on this PC has, whatever its capital letters.
	fn new_id(&self, name: &str) -> Result<String, ProfileError> {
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
			"" => "profile",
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

/// The folder at `path`, which no program can replace, if it is there.
fn opened(path: &Path) -> std::io::Result<Option<Folder>> {
	match Folder::open(path) {
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
		folder => folder.map(Some),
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

/// The ids of the profiles that have a home folder, for the state file at `state`.
pub(crate) fn folders_beside(state: &Path) -> Vec<String> {
	folders(&crate::durable::directory(state).join(HOMES))
}

fn pinned(config: &Config) -> Vec<Pinned> {
	let applications = config.applications.iter().filter_map(|application| {
		Some(Pinned {
			profile: application.profile.clone()?,
			application: format!("“{}”", application.title),
		})
	});
	let scanners = config.application_scanners.iter().filter_map(|scanner| {
		Some(Pinned {
			profile: scanner.profile()?.to_string(),
			application: format!("the games of the {} scanner", scanner.kind().label()),
		})
	});
	let overrides = config.application_overrides.iter().filter_map(|entry| {
		Some(Pinned {
			profile: entry.profile.clone()?,
			application: entry
				.title
				.as_ref()
				.map_or_else(|| entry.key.clone(), |title| format!("“{title}”")),
		})
	});
	applications.chain(scanners).chain(overrides).collect()
}

/// The profile `id` from its record. What the record lacks, or has in a form that this version
/// cannot read, is as for a home folder from before 0.27.
fn read(id: &str, record: Option<&toml::Table>) -> ProfileRecord {
	fn field<T: DeserializeOwned>(id: &str, record: Option<&toml::Table>, name: &str) -> Option<T> {
		let value = record?.get(name)?.clone();
		value
			.try_into()
			.map_err(|error| tracing::warn!(profile = id, name, %error, "Ignoring an unreadable setting of a profile"))
			.ok()
	}
	let empties_itself = field(id, record, "empties_itself").unwrap_or(false);
	ProfileRecord {
		id: id.to_string(),
		settings: ProfileSettings {
			name: field(id, record, "name").unwrap_or_else(|| id.to_string()),
			color: field(id, record, "color"),
			icon: field(id, record, "icon").filter(|icon: &String| is_icon(icon)),
			// Whoever wrote the record: elsewhere on the PC, nobody empties anything.
			view: match empties_itself {
				true => ProfileView::Short,
				false => field(id, record, "view").unwrap_or(ProfileView::Whole),
			},
			shared_games: field(id, record, "shared_games").unwrap_or(SharedGames::None),
			empties_itself,
		},
		created_at: field(id, record, "created_at"),
	}
}

/// Whether the profile `id` with this record empties itself and was used since.
fn is_to_empty(id: &str, record: &toml::Table) -> bool {
	record.contains_key(TO_EMPTY) && read(id, Some(record)).settings.empties_itself
}

/// Whether `color` is like `#3f7fd0`.
fn is_color(color: &str) -> bool {
	let digits = color.strip_prefix('#').unwrap_or_default();
	digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
}

/// `settings` as they are stored, if they are valid.
pub(crate) fn checked(settings: ProfileSettings) -> Result<ProfileSettings, String> {
	let name = settings.name.trim();
	if name.is_empty() {
		return Err("A profile needs a name.".into());
	}
	if name.chars().count() > MAX_NAME {
		return Err(format!("A profile's name is limited to {MAX_NAME} characters."));
	}
	if name.chars().any(char::is_control) {
		return Err("A profile's name cannot contain control characters.".into());
	}
	if settings.empties_itself && settings.view == ProfileView::Whole {
		return Err(
			"A profile that empties itself after each use can see only its own files: what a visitor leaves elsewhere on \
			 this PC would stay."
				.into(),
		);
	}
	let color = settings.color.map(|color| color.to_ascii_lowercase());
	if color.as_ref().is_some_and(|color| !is_color(color)) {
		return Err("A profile's color must be like #3f7fd0.".into());
	}
	if settings.icon.as_deref().is_some_and(|icon| !is_icon(icon)) {
		return Err(NO_ICON.into());
	}
	let shared_games = match settings.shared_games {
		SharedGames::Only(mut games) => {
			games.sort_unstable();
			games.dedup();
			if games.len() > MAX_GAMES {
				return Err(format!("A profile's list is limited to {MAX_GAMES} games."));
			}
			SharedGames::Only(games)
		},
		all_or_none => all_or_none,
	};
	Ok(ProfileSettings {
		name: name.to_string(),
		color,
		icon: settings.icon,
		view: settings.view,
		shared_games,
		empties_itself: settings.empties_itself,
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
			tracing::warn!(folder = %folder.display(), "Profiles cannot have shared games: {error}");
			explain(error.obstacle, folder, own)
		})
	};
	if files != data.join(FILES) {
		try_in(files, false)?;
	}
	try_in(data, true)
}

/// Why profiles cannot have shared games, for a person who does not know Linux. `own`: `folder`
/// is the one with all of Pyroshine's data, and not the one of the setting.
fn explain(obstacle: Obstacle, folder: &Path, own: bool) -> String {
	const WHAT: &str = "Profiles cannot use the games that are installed on this PC";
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

/// A profile as the files on the disk have it.
pub(crate) struct ProfileOnDisk {
	pub settings: ProfileSettings,
	pub home: PathBuf,
	pub layers: PathBuf,
}

/// The profile `id` of the state file at `state`, with the settings of a profile if there is
/// no record of it.
pub(crate) fn on_disk(state: &Path, config: &ProfilesConfig, id: &str) -> ProfileOnDisk {
	let records = crate::state::profiles_in(state);
	let data = crate::durable::directory(state);
	let files = config.layers_dir().ok().flatten();
	ProfileOnDisk {
		settings: read(id, records.get(id)).settings,
		home: data.join(HOMES).join(id),
		layers: files.unwrap_or_else(|| data.join(FILES)).join(id).join(LAYERS),
	}
}

/// [`Profiles::try_layers`] for the health check, which runs without the server's state. `None`
/// when no profile in the state file at `state` has shared games.
pub(crate) fn check_layers(state: &Path, config: &ProfilesConfig) -> Option<Result<(), String>> {
	let records = crate::state::profiles_in(state);
	records
		.iter()
		.any(|(id, record)| has_shared_games(&read(id, Some(record)).settings))
		.then(|| {
			let data = crate::durable::directory(state);
			let files = config.layers_dir()?;
			try_layers(data, &files.unwrap_or_else(|| data.join(FILES)))
		})
}

/// Whether a profile with these settings has shared games.
pub(crate) fn has_shared_games(settings: &ProfileSettings) -> bool {
	sync::any_chosen(&settings.shared_games)
}

/// The games that profiles can share, by title: the ones installed in the shared libraries.
/// Blocking.
pub(crate) fn shared_games(config: &ProfilesConfig) -> Vec<SharedGame> {
	dirs::home_dir().map_or_else(Vec::new, |home| shared_games_of(config, &home))
}

fn shared_games_of(config: &ProfilesConfig, home: &Path) -> Vec<SharedGame> {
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

/// What is recorded of the profiles, for a backup. Home folders without a record are left out.
pub(crate) fn recorded(state: &PersistentState) -> Result<BTreeMap<String, ProfileRecord>, StateError> {
	let records = state.profiles()?;
	Ok(records
		.iter()
		.filter(|(id, _)| validate_id(id).is_ok())
		.map(|(id, record)| (id.clone(), read(id, Some(record))))
		.collect())
}

#[cfg(test)]
mod tests;
