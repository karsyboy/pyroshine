//! Keeps the profiles' shared games in step: before a launch in a profile, and in the
//! background while no session runs. During a session it only watches whether a game changes
//! in the shared library under the profile that uses it.
//!
//! It also empties the profiles that are to be empty after each use: once no session runs, or else
//! before the next launch in them.
//!
//! Whoever changes the files of a profile that is not on waits for its turn ([`Turns`]).
//! Everything slow in the background gives way.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use moonshine_management::dto::{ProfileSettings, ProfileView, SharedGames};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::copy::Copying;
use super::libraries::{self, SharedLibrary};
use super::sync::{Given, ProfileFolders, SyncError, Synced, any_chosen};
use super::{ProfileError, Profiles, ProfilesConfig};
use crate::ShutdownReason;
use crate::app_scanner::watch::{Filter, WatchTarget, Watcher};
use crate::config::Config;
use crate::sandbox::layers::LayerMount;
use crate::sandbox::view::{ExtraFolder, OwnFolder, View};
use crate::session::failure::{Problem, SessionFailure};
use crate::session::manager::SessionManager;
use crate::state::PersistentState;

/// Steam writes a manifest many times during a download.
const SETTLE: Duration = Duration::from_secs(10);
/// For changes that the kernel does not report, such as on a network file system.
const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How often to try again to read Steam's list of libraries, which takes Steam an instant to write.
const LIST_ATTEMPTS: usize = 3;

/// Whose turn it is to change the files of the profiles in one data folder. One at a time: there
/// is one session at a time, too.
#[derive(Default)]
pub(super) struct Turns {
	files: Arc<tokio::sync::Mutex<()>>,
	/// How many wait and must not wait long.
	waiting: AtomicUsize,
	/// The copy of a profile that runs. It takes long and only reads, so it does not have the turn, and
	/// whoever has it leaves the files of the profile alone.
	copy: Mutex<Option<Arc<Copying>>>,
}

/// Whoever has it may change files of profiles.
pub(crate) type Turn = tokio::sync::OwnedMutexGuard<()>;

/// Counts one who waits, also if that is given up.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
	fn new(count: &'a AtomicUsize) -> Self {
		count.fetch_add(1, Ordering::AcqRel);
		Self(count)
	}
}

impl Drop for Waiting<'_> {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::AcqRel);
	}
}

impl Turns {
	/// The same for everybody with this data folder.
	pub fn of(data: &Path) -> Arc<Self> {
		static ALL: Mutex<BTreeMap<PathBuf, Weak<Turns>>> = Mutex::new(BTreeMap::new());
		let mut all = ALL.lock().unwrap_or_else(PoisonError::into_inner);
		all.retain(|_, turns| turns.strong_count() > 0);
		if let Some(turns) = all.get(data).and_then(Weak::upgrade) {
			return turns;
		}
		let turns = Arc::new(Self::default());
		all.insert(data.to_path_buf(), Arc::downgrade(&turns));
		turns
	}

	/// Wait for the turn to change the files of a profile that is not on.
	pub async fn take(&self) -> Turn {
		let _waiting = Waiting::new(&self.waiting);
		self.files.clone().lock_owned().await
	}

	pub fn copy(&self) -> MutexGuard<'_, Option<Arc<Copying>>> {
		self.copy.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Stop a copy of the profile `id`, which is about to start.
	pub(super) async fn stop_copy(&self, id: &str) {
		let copy = self.copy().clone().filter(|copy| copy.reads(id));
		if let Some(copy) = copy {
			copy.give_way().await;
		}
	}
}

/// What an application in a profile sees of this PC's files. The default is what every
/// application outside of profiles sees.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchFolders {
	/// See [`ProfileRecord::is_kept_apart`].
	pub kept_apart: bool,
	pub view: View,
	pub folders: Vec<OwnFolder>,
	pub layers: Vec<LayerMount>,
	/// See [`LaunchSpec::own_roots`](crate::sandbox::LaunchSpec::own_roots).
	pub own_roots: Vec<PathBuf>,
	/// The folders that the kernel works in, where it would see them. It sees them empty.
	pub emptied: Vec<PathBuf>,
	/// What it does not see, wherever another folder would show it.
	pub covered: Vec<PathBuf>,
}

/// The session that runs in a profile with shared games.
#[derive(Debug)]
struct Running {
	profile: String,
	given: Given,
	/// The names of the games that changed in the shared library since.
	replaced: Vec<String>,
}

/// Why a profile could not be emptied, and what helps, in sentences for the operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotEmptied {
	pub reason: String,
	pub hint: String,
}

impl From<ProfileError> for NotEmptied {
	fn from(error: ProfileError) -> Self {
		let hint = match &error {
			// The error asks for that already, and deleting the profile refuses a link, too.
			ProfileError::Linked(_) => "Without the link, the profile gets a new folder with its next start.",
			_ => {
				"Start it again. If it still cannot be emptied, delete the profile on the Profiles page and create a \
				 new one."
			},
		};
		Self {
			reason: error.to_string(),
			hint: hint.into(),
		}
	}
}

impl From<tokio::task::JoinError> for NotEmptied {
	fn from(error: tokio::task::JoinError) -> Self {
		Self {
			reason: format!("The work was interrupted: {error}."),
			hint: "Start it again.".into(),
		}
	}
}

/// A profile that was emptied after its use, or was not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Emptied {
	pub profile: String,
	pub name: String,
	pub failure: Option<NotEmptied>,
}

#[derive(Default)]
struct Emptying {
	/// The profile whose files are being taken away now.
	now: Option<String>,
	/// What nobody asked for yet, at most the last failure and the last success of each profile.
	news: Vec<Emptied>,
	/// The profiles whose failure was told. It is tried again and again.
	failing: BTreeSet<String>,
}

/// Keeps the profiles' shared games in step with the shared libraries: before each launch in a
/// profile, and while no session runs. A clone is the same one.
#[derive(Clone)]
pub struct ProfileUpkeep(Arc<Inner>);

struct Inner {
	profiles: Profiles,
	config: ProfilesConfig,
	host_home: Option<PathBuf>,
	running: Mutex<Option<Running>>,
	/// A profile was added or changed.
	changed: Notify,
	emptying: Mutex<Emptying>,
	/// There are [`Emptying::news`].
	emptied: Notify,
}

impl std::fmt::Debug for ProfileUpkeep {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ProfileUpkeep").finish_non_exhaustive()
	}
}

/// Stops the work in the background when dropped.
pub struct UpkeepTask(JoinHandle<()>);

impl Drop for UpkeepTask {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// Why the loop in the background goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wake {
	Session,
	Files,
	Profiles,
	Timer,
}

impl ProfileUpkeep {
	/// To be called before anything works with the profiles: it completes copies that were interrupted.
	pub fn open(state: &PersistentState, config: &Config) -> Self {
		Self::with(state, config, dirs::home_dir())
	}

	fn with(state: &PersistentState, config: &Config, host_home: Option<PathBuf>) -> Self {
		let profiles = Profiles::with(state, config, host_home.clone());
		profiles.settle_copies();
		Self(Arc::new(Inner {
			profiles,
			config: config.profiles.clone(),
			host_home,
			running: Mutex::default(),
			changed: Notify::new(),
			emptying: Mutex::default(),
			emptied: Notify::new(),
		}))
	}

	/// What an application that is about to start in the profile `id` sees, after emptying the
	/// profile if that is due, and bringing its shared games in step. Nothing may run in the profile.
	pub(crate) async fn prepare(&self, id: &str) -> Result<LaunchFolders, SessionFailure> {
		*self.running() = None;
		self.0.profiles.turns.stop_copy(id).await;
		let profile = self.0.profiles.record_for_launch(id).map_err(|error| {
			tracing::error!(profile = id, %error, "Cannot read or save the profile's settings");
			SessionFailure::see_log(
				"profile_unavailable",
				"The profile's settings could not be read or saved.",
			)
		})?;
		let kept_apart = profile.is_kept_apart();
		let settings = profile.settings;
		let empties_itself = settings.empties_itself;
		// Also if that was turned off a moment ago, while its files were being taken away.
		if empties_itself || self.emptying().now.as_deref() == Some(id) {
			self.empty_before_launch(id, &settings.name).await?;
		}
		let folders = self.launch_folders(id, kept_apart, settings).await?;
		if empties_itself {
			let (profiles, id) = (self.0.profiles.clone(), id.to_string());
			let noted = tokio::task::spawn_blocking(move || profiles.note_use(&id)).await;
			noted
				.map_err(|error| error.to_string())
				.and_then(|noted| noted.map_err(|error| error.to_string()))
				.map_err(|error| {
					tracing::error!("Cannot note that the profile is to be emptied: {error}");
					SessionFailure::see_log(
						"profile_unavailable",
						"Pyroshine could not note that this profile is to be emptied after its use.",
					)
				})?;
		}
		Ok(folders)
	}

	async fn launch_folders(
		&self,
		id: &str,
		kept_apart: bool,
		settings: ProfileSettings,
	) -> Result<LaunchFolders, SessionFailure> {
		let view = match settings.view {
			ProfileView::Whole => View::Whole,
			ProfileView::Short => View::Short {
				extra: self.extra_folders(),
			},
		};
		let covered = self.hidden_from(&view);
		if !self.has_games(id, &settings.shared_games) {
			return Ok(LaunchFolders {
				kept_apart,
				view,
				covered,
				..Default::default()
			});
		}
		let started = std::time::Instant::now();
		let turn = self.0.profiles.turn().await;
		let synced = tokio::task::spawn_blocking({
			let (upkeep, id) = (self.clone(), id.to_string());
			move || {
				let _turn = turn;
				let synced = upkeep.sync(&id, &settings.shared_games)?;
				if let Some(folders) = upkeep.folders(&id)?.filter(|_| !synced.layers.is_empty()) {
					folders.begin()?;
				}
				Ok::<_, SyncError>(synced)
			}
		})
		.await
		.map_err(|error| error.to_string())
		.and_then(|synced| synced.map_err(|error| error.to_string()))
		.map_err(|error| {
			tracing::error!(profile = id, "Cannot prepare the shared games: {error}");
			SessionFailure::new(
				"profile_games_failed",
				format!(
					"Pyroshine could not prepare the shared games of the profile \"{}\": {error}.",
					settings.name
				),
			)
			.with_hint("Set the profile's shared games to none to start it without them.")
		})?;
		tracing::info!(
			profile = id,
			games = synced.given.len(),
			changed = synced.changed,
			elapsed_ms = started.elapsed().as_millis() as u64,
			"The profile's shared games are in step"
		);
		*self.running() = Some(Running {
			profile: id.to_string(),
			given: synced.given,
			replaced: Vec::new(),
		});
		let libraries = synced
			.libraries
			.into_iter()
			.map(|library| library_folder(library, &view));
		let mut folders = LaunchFolders {
			kept_apart,
			folders: libraries.collect(),
			view,
			layers: synced.layers,
			own_roots: vec![self.0.profiles.home(id), self.0.profiles.files.clone()],
			emptied: synced.emptied,
			covered,
		};
		self.cover_work_folders(&mut folders);
		Ok(folders)
	}

	/// Empty the profile `id` if it was used since it last was, for whoever uses it next. A launch
	/// that began while that happens waits for it here.
	async fn empty_before_launch(&self, id: &str, name: &str) -> Result<(), SessionFailure> {
		let turn = self.0.profiles.turn().await;
		let (upkeep, profile) = (self.clone(), id.to_string());
		let emptied = tokio::task::spawn_blocking(move || {
			let _turn = turn;
			upkeep.empty(&profile).map_err(NotEmptied::from)
		});
		let emptied = emptied.await.unwrap_or_else(|error| Err(error.into()));
		emptied.map_err(|NotEmptied { reason, hint }| {
			tracing::error!(profile = id, "Cannot empty the profile after its use: {reason}");
			SessionFailure::new(
				"profile_not_emptied",
				format!("Pyroshine could not empty the profile \"{name}\" after its last use: {reason}"),
			)
			.with_hint(hint)
		})
	}

	/// Empty the profile `id` if it empties itself and was used. Blocking. The caller has the turn,
	/// and nothing runs in the profile.
	fn empty(&self, id: &str) -> Result<(), ProfileError> {
		// Before its settings are read: see `prepare`.
		self.emptying().now = Some(id.to_string());
		let result = self.0.profiles.empty_after_use(id);
		let mut emptying = self.emptying();
		emptying.now = None;
		let Some(removed) = result? else {
			return Ok(());
		};
		emptying.failing.remove(id);
		drop(emptying);
		removed.delete_in_background();
		tracing::info!(profile = id, "The profile was emptied after its use");
		self.tell(id, None);
		Ok(())
	}

	fn tell(&self, id: &str, failure: Option<NotEmptied>) {
		let name = self.0.profiles.record(id);
		let news = Emptied {
			profile: id.to_string(),
			name: name.map_or_else(|_| id.to_string(), |profile| profile.settings.name),
			failure,
		};
		let mut emptying = self.emptying();
		// A failure stays until somebody read it: its files may still be there.
		emptying
			.news
			.retain(|old| old.profile != id || (old.failure.is_some() && news.failure.is_none()));
		emptying.news.push(news);
		self.0.emptied.notify_one();
	}

	fn emptying(&self) -> MutexGuard<'_, Emptying> {
		self.0.emptying.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Wait until profiles were emptied after their use, or could not be. For one caller.
	pub(crate) async fn emptied(&self) -> Vec<Emptied> {
		loop {
			let news = std::mem::take(&mut self.emptying().news);
			if !news.is_empty() {
				return news;
			}
			self.0.emptied.notified().await;
		}
	}

	/// What an application with the short view must not see even if an extra folder has it: the files of
	/// every profile. Who may write there could leave a program for another person, and who may
	/// read knows what they changed. The state is with the homes.
	fn hidden_from(&self, view: &View) -> Vec<PathBuf> {
		let View::Short { extra } = view else {
			return Vec::new();
		};
		let profiles = &self.0.profiles;
		let folders = [
			crate::durable::directory(&profiles.homes).to_path_buf(),
			profiles.files.clone(),
		];
		for folder in &folders {
			// Only what exists can be covered, and another profile may make it during the session.
			if extra.iter().any(|extra| folder.starts_with(&extra.path))
				&& let Err(error) = std::fs::create_dir_all(folder)
			{
				tracing::warn!(path = %folder.display(), %error, "Cannot make the folder of the profiles");
			}
		}
		folders.into()
	}

	/// Nothing may reach a folder that the kernel works in. Have each shown empty that an application
	/// with the whole view would see because the profiles' files are outside of the home folder.
	fn cover_work_folders(&self, folders: &mut LaunchFolders) {
		let seen = |work: &Path| {
			folders.view == View::Whole && !self.0.host_home.as_ref().is_some_and(|home| work.starts_with(home))
		};
		let covers: Vec<_> = folders
			.layers
			.iter()
			.filter(|layer| seen(&layer.work))
			.map(|layer| layer.work.clone())
			.collect();
		folders.emptied.extend(covers);
	}

	/// The names of the shared games that changed while `profile` was on.
	pub(crate) fn replaced_games(&self, profile: Option<&str>) -> Vec<String> {
		let running = self.running();
		running
			.as_ref()
			.filter(|running| Some(running.profile.as_str()) == profile)
			.map(|running| running.replaced.clone())
			.unwrap_or_default()
	}

	/// [`Profiles::has_pin`] of the profile `id`.
	pub(crate) fn has_pin(&self, id: &str) -> bool {
		self.0.profiles.has_pin(Some(id))
	}

	/// Look at the profiles again: one was added, changed or reset.
	pub(crate) fn profiles_changed(&self) {
		self.0.changed.notify_one();
	}

	/// Work in the background until the server stops.
	pub fn spawn(self, sessions: SessionManager, shutdown: ShutdownManager<ShutdownReason>) -> UpkeepTask {
		UpkeepTask(tokio::spawn(async move {
			let _ = shutdown.wrap_cancel(self.follow(&sessions, &shutdown)).await;
		}))
	}

	fn running(&self) -> MutexGuard<'_, Option<Running>> {
		self.0.running.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn extra_folders(&self) -> Vec<ExtraFolder> {
		let folders = self.0.config.extra_folders().unwrap_or_default();
		let folders = folders.into_iter().map(|folder| ExtraFolder {
			path: folder.path,
			writable: folder.writable,
		});
		folders.collect()
	}

	/// Whether the profile `id` has shared games, or had some that it must give back.
	fn has_games(&self, id: &str, games: &SharedGames) -> bool {
		any_chosen(games) || self.0.profiles.sync_record(id).exists()
	}

	/// `None` without a home folder of the host.
	fn folders(&self, id: &str) -> Result<Option<ProfileFolders>, SyncError> {
		let Some(host_home) = self.0.host_home.clone() else {
			return Ok(None);
		};
		let folders = self.0.profiles.folders_with(id, host_home);
		folders.map(Some).map_err(SyncError::Linked)
	}

	/// `None` while Steam's list of them cannot be read.
	fn libraries(&self) -> Option<Vec<SharedLibrary>> {
		let home = self.0.host_home.as_ref()?;
		for attempt in 1..=LIST_ATTEMPTS {
			match libraries::shared(&self.0.config, home) {
				Ok(libraries) => return Some(libraries),
				Err(error) if attempt == LIST_ATTEMPTS => {
					tracing::warn!(%error, "Cannot read Steam's list of libraries; using the last known ones");
				},
				Err(_) => std::thread::sleep(Duration::from_millis(100)),
			}
		}
		None
	}

	/// Blocking. The caller has the turn, and nothing runs in the profile.
	fn sync(&self, id: &str, games: &SharedGames) -> Result<Synced, SyncError> {
		let Some(folders) = self.folders(id)? else {
			return Ok(Synced::default());
		};
		folders.sync(self.libraries(), games)
	}

	/// The recorded profiles with shared games. Others cannot have any.
	fn profiles_with_games(&self) -> Vec<String> {
		super::recorded(&self.0.profiles.state)
			.unwrap_or_default()
			.into_iter()
			.filter(|(id, profile)| self.has_games(id, &profile.settings.shared_games))
			.map(|(id, _)| id)
			.collect()
	}

	async fn follow(&self, sessions: &SessionManager, shutdown: &ShutdownManager<ShutdownReason>) {
		let mut status = sessions.subscribe_status();
		let mut watcher = Watcher::new().and_then(|watcher| {
			// SAFETY: the watcher owns its descriptor and never replaces or closes it.
			unsafe { AsyncFd::register_with_interest(watcher, Interest::READABLE) }.ok()
		});
		// Profiles whose layers may hold copies of shared files, or whose records may not be
		// complete. After a start nobody knows.
		let mut used: BTreeSet<_> = self.profiles_with_games().into_iter().collect();
		let mut wake = Wake::Profiles;
		let mut in_session = false;
		loop {
			status.borrow_and_update();
			let watching = if sessions.is_idle() {
				in_session = false;
				if let Some(running) = self.running().take() {
					used.insert(running.profile);
				}
				self.at_rest(sessions, shutdown, &mut used).await
			} else {
				self.running().is_some()
			};
			if let Some(watcher) = &mut watcher {
				let targets = if watching { self.watch_targets() } else { Vec::new() };
				watcher.get_mut().arm(0, &targets);
			}
			if watching && !sessions.is_idle() {
				// The first time, for what changed before the watches were there.
				if !in_session || matches!(wake, Wake::Files | Wake::Timer) {
					self.report_replaced(sessions).await;
				}
				in_session = true;
			}
			wake = tokio::select! {
				changed = status.changed() => {
					if changed.is_err() {
						return;
					}
					Wake::Session
				},
				() = self.0.changed.notified() => Wake::Profiles,
				() = files_changed(watcher.as_mut()), if watching => Wake::Files,
				() = tokio::time::sleep(CHECK_INTERVAL), if watching => Wake::Timer,
			};
		}
	}

	fn watch_targets(&self) -> Vec<WatchTarget> {
		let libraries = self.libraries().unwrap_or_default().into_iter();
		libraries
			.map(|library| WatchTarget::directory(library.steamapps(), Filter::Suffix(".acf")))
			.collect()
	}

	/// While no session runs, empty the profiles that are to be empty after their use: of the session
	/// that just ended, or of one that the server did not see the end of.
	async fn empty_used(&self, sessions: &SessionManager, shutdown: &ShutdownManager<ShutdownReason>) {
		let due = self.0.profiles.to_empty().unwrap_or_else(|error| {
			tracing::warn!(%error, "Cannot read which profiles are to be emptied");
			Vec::new()
		});
		for id in due {
			let turn = self.0.profiles.turn().await;
			// A stop of the server waits until it is done.
			let Ok(unfinished) = shutdown.delay_shutdown_token() else {
				return;
			};
			// Only now: whoever launches in the profile from here on waits for the turn. One that
			// began before empties the profile itself.
			if !sessions.is_idle() || shutdown.is_shutdown_triggered() {
				return;
			}
			// The end of the copy wakes the upkeep again.
			if self.0.profiles.is_copied(&id) {
				continue;
			}
			let (upkeep, profile) = (self.clone(), id.clone());
			let emptied = tokio::task::spawn_blocking(move || {
				let _held = (turn, unfinished);
				upkeep.empty(&profile).map_err(NotEmptied::from)
			});
			if let Err(failure) = emptied.await.unwrap_or_else(|error| Err(error.into()))
				&& self.emptying().failing.insert(id.clone())
			{
				tracing::error!(
					profile = id,
					"Cannot empty the profile after its use: {}",
					failure.reason
				);
				self.tell(&id, Some(failure));
			}
		}
	}

	/// While no session runs, empty the profiles for which that is due, bring every profile in step,
	/// so that its games are known before it starts, and give back the space of needless copies.
	/// Returns whether there is any profile with shared games.
	async fn at_rest(
		&self,
		sessions: &SessionManager,
		shutdown: &ShutdownManager<ShutdownReason>,
		used: &mut BTreeSet<String>,
	) -> bool {
		self.empty_used(sessions, shutdown).await;
		let mut profiles = self.profiles_with_games();
		let any = !profiles.is_empty();
		// One that has just given its games back may still have copies.
		let recorded = super::recorded(&self.0.profiles.state).unwrap_or_default();
		used.retain(|id| recorded.contains_key(id));
		profiles.extend(
			used.iter()
				.filter(|id| !profiles.contains(id))
				.cloned()
				.collect::<Vec<_>>(),
		);
		for id in profiles {
			let (upkeep, sessions, shutdown) = (self.clone(), sessions.clone(), shutdown.clone());
			let (profile, was_used) = (id.clone(), used.contains(&id));
			let finished = tokio::task::spawn_blocking(move || {
				let turns = &upkeep.0.profiles.turns;
				let _turn = turns.files.clone().try_lock_owned().ok()?;
				// Only now: a launch that began before waits for its turn, or had it.
				let busy = || {
					turns.waiting.load(Ordering::Acquire) > 0 || !sessions.is_idle() || shutdown.is_shutdown_triggered()
				};
				if busy() || upkeep.0.profiles.is_copied(&profile) {
					return None;
				}
				upkeep.tidy(&profile, was_used, &busy)
			})
			.await;
			match finished {
				Ok(Some(())) => {
					used.remove(&id);
				},
				// Another time, when the session that got in the way is over.
				Ok(None) => {
					used.insert(id);
				},
				Err(error) => tracing::warn!(profile = id, %error, "The upkeep of a profile was interrupted"),
			}
		}
		any
	}

	/// `None` when `busy` interrupted it.
	fn tidy(&self, id: &str, used: bool, busy: &dyn Fn() -> bool) -> Option<()> {
		// It may have been deleted meanwhile.
		let profile = self.0.profiles.state.profile(id).ok().flatten()?;
		let games = super::read(id, Some(&profile)).settings.shared_games;
		let failed = |error: SyncError| tracing::warn!(profile = id, "Cannot bring the shared games in step: {error}");
		match self
			.folders(id)
			.and_then(|folders| folders.map_or(Ok(true), |folders| folders.compare_changes(busy)))
		{
			Ok(true) => {},
			Ok(false) => return None,
			Err(error) => {
				failed(error);
				return Some(());
			},
		}
		let synced = match self.sync(id, &games) {
			Ok(synced) => synced,
			Err(error) => {
				failed(error);
				return Some(());
			},
		};
		if !(used || synced.changed) {
			return Some(());
		}
		let folders = self.folders(id).unwrap_or_else(|error| {
			failed(error);
			None
		})?;
		let libraries = self.libraries().unwrap_or_default();
		match folders.drop_copies(libraries, &games, busy) {
			Ok(Some(0)) => {},
			Ok(Some(bytes)) => tracing::info!(profile = id, bytes, "Freed the space of copies of shared games"),
			Ok(None) => return None,
			Err(error) => failed(error),
		}
		Some(())
	}

	/// Tell the operator about shared games that changed under the running profile.
	async fn report_replaced(&self, sessions: &SessionManager) {
		let Some((profile, given)) = self
			.running()
			.as_ref()
			.map(|running| (running.profile.clone(), running.given.clone()))
		else {
			return;
		};
		let replaced = tokio::task::spawn_blocking({
			let (upkeep, profile) = (self.clone(), profile.clone());
			move || {
				let libraries = upkeep.libraries().unwrap_or_default();
				let folders = upkeep.folders(&profile);
				Some(folders.ok()??.replaced(libraries, &given))
			}
		})
		.await;
		let Ok(Some(replaced)) = replaced else {
			return;
		};
		let new: Vec<String> = {
			let mut running = self.running();
			let Some(running) = running.as_mut().filter(|running| running.profile == profile) else {
				return;
			};
			let names = replaced.into_values();
			let new: Vec<_> = names.filter(|name| !running.replaced.contains(name)).collect();
			running.replaced.extend(new.iter().cloned());
			new
		};
		if new.is_empty() {
			return;
		}
		let name = self
			.0
			.profiles
			.record(&profile)
			.map_or(profile, |profile| profile.settings.name);
		sessions.report_problem(Problem::new(
			"shared_game_changed",
			format!(
				"{} changed on this PC while the profile \"{name}\" is on. Until it starts again, the profile sees some \
				 old and some new files.",
				new.join(", ")
			),
			Some("End the session and start the game again.".into()),
		));
	}
}

/// What of the profile's own library folder takes the place of the shared one: all of it if
/// nothing else of the folder is in sight, as Steam and Proton want to write beside `steamapps`,
/// and otherwise `steamapps`.
fn library_folder(library: OwnFolder, view: &View) -> OwnFolder {
	let alone = match view {
		View::Whole => false,
		View::Short { extra } => !extra
			.iter()
			.any(|folder| folder.path.starts_with(&library.at) || library.at.starts_with(&folder.path)),
	};
	if alone {
		return library;
	}
	OwnFolder {
		own: library.own.join("steamapps"),
		at: library.at.join("steamapps"),
	}
}

/// Wait until a watched file changed and the changes that belong to it are over.
async fn files_changed(watcher: Option<&mut AsyncFd<Watcher>>) {
	let Some(watcher) = watcher else {
		return std::future::pending().await;
	};
	loop {
		let Ok(mut ready) = watcher.readable_mut().await else {
			return std::future::pending().await;
		};
		let changes = ready.get_inner_mut().read();
		ready.clear_ready();
		if changes.overflow || !changes.sources.is_empty() {
			break;
		}
	}
	tokio::time::sleep(SETTLE).await;
	watcher.get_mut().read();
}

#[cfg(test)]
impl ProfileUpkeep {
	/// As if the session in `profile` had begun with other versions of `games`.
	pub(crate) fn replaced_for_test(&self, profile: &str, games: &[&str]) {
		*self.running() = Some(Running {
			profile: profile.into(),
			given: Given::default(),
			replaced: games.iter().map(|game| game.to_string()).collect(),
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::app_scanner::steam::tests::{install, steam_root};
	use crate::session::manager::SessionManagerConfig;

	/// A PC whose host has Steam with a game, and the profiles in `state`.
	fn pc(state: &str) -> (ProfileUpkeep, tempfile::TempDir, PathBuf) {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path().canonicalize().unwrap();
		std::fs::write(root.join("state.toml"), format!("unique_id = 'u'\n{state}")).unwrap();
		let state = PersistentState::load(root.join("state.toml")).unwrap();
		let steam = root.join("host/.local/share/Steam");
		steam_root(&steam, &[&steam]);
		std::fs::create_dir_all(steam.join("steamapps/common/Meadow Racer")).unwrap();
		install(&steam, 10, "Meadow Racer");
		let config = toml::from_str("[profiles]\nextra_folders = ['/srv/music']").unwrap();
		(
			ProfileUpkeep::with(&state, &config, Some(root.join("host"))),
			folder,
			root,
		)
	}

	fn everything(root: &Path) -> Vec<PathBuf> {
		let entries = walkdir::WalkDir::new(root).into_iter().filter(|_| root.exists());
		let mut paths: Vec<_> = entries.map(|entry| entry.unwrap().path().to_path_buf()).collect();
		paths.sort();
		paths
	}

	fn sessions(upkeep: &ProfileUpkeep) -> SessionManager {
		let config = SessionManagerConfig {
			profiles: Some(upkeep.clone()),
			..Default::default()
		};
		SessionManager::new(config, ShutdownManager::new()).unwrap()
	}

	#[test]
	fn a_librarys_folder_is_the_profiles_unless_something_else_is_seen_in_it() {
		let library = || OwnFolder {
			own: "/layers/games".into(),
			at: "/mnt/games".into(),
		};
		let short = |extra: &[&str]| View::Short {
			extra: extra
				.iter()
				.map(|path| ExtraFolder {
					path: path.into(),
					writable: false,
				})
				.collect(),
		};
		assert_eq!(library_folder(library(), &short(&["/mnt/music"])), library());
		for view in [View::Whole, short(&["/mnt/games/mods"]), short(&["/mnt"])] {
			let folder = library_folder(library(), &view);
			assert_eq!(
				(folder.own, folder.at),
				("/layers/games/steamapps".into(), "/mnt/games/steamapps".into())
			);
		}
	}

	/// A sandbox profile from before 0.27, and one with a record that says the same.
	#[tokio::test]
	async fn an_old_profile_starts_as_it_always_did() {
		let (upkeep, _folder, root) = pc("[profiles.sam]\nname = 'Sam'\nview = 'whole'\nshared_games = 'none'\n");
		std::fs::create_dir_all(root.join("profiles/alex")).unwrap();
		let before = everything(&root);
		for id in ["alex", "sam"] {
			let folders = upkeep.prepare(id).await.unwrap();
			assert_eq!(folders, LaunchFolders::default(), "{id}");
			assert_eq!((folders.view, folders.layers), (View::Whole, Vec::new()));
			assert!(upkeep.running().is_none());
		}
		let sessions = sessions(&upkeep);
		let watching = upkeep
			.at_rest(&sessions, &ShutdownManager::new(), &mut BTreeSet::new())
			.await;
		assert!(!watching, "nothing to look after");
		assert_eq!(everything(&root), before);
	}

	/// An id that the configuration or a client names for the first time.
	#[tokio::test]
	async fn a_new_id_is_a_profile_from_its_first_launch_on() {
		let (upkeep, _folder, root) = pc("");
		for launch in ["first", "second"] {
			let folders = upkeep.prepare("kids").await.unwrap();
			assert!(folders.kept_apart, "{launch}");
			assert_eq!((folders.view, folders.layers), (View::Whole, Vec::new()));
			std::fs::create_dir_all(root.join("profiles/kids")).unwrap();
		}
		let created_at = upkeep.0.profiles.record("kids").unwrap().created_at;
		assert!(created_at.is_some());
	}

	/// The disk with the profiles is away: the folder of all homes is a link that leads nowhere.
	/// A profile of an earlier version may be behind it, so nothing is recorded.
	#[tokio::test]
	async fn an_id_is_not_new_while_the_homes_cannot_be_seen() {
		let (upkeep, _folder, root) = pc("");
		std::fs::remove_dir_all(root.join("profiles")).ok();
		std::os::unix::fs::symlink(root.join("away"), root.join("profiles")).unwrap();
		let _ = upkeep.prepare("kids").await;
		assert!(upkeep.0.profiles.record("kids").unwrap().created_at.is_none());

		std::fs::create_dir_all(root.join("away/kids")).unwrap();
		let folders = upkeep.prepare("kids").await.unwrap();
		assert!(!folders.kept_apart, "the profile is one of an earlier version");
		assert!(upkeep.0.profiles.record("kids").unwrap().created_at.is_none());
	}

	#[tokio::test]
	async fn a_profile_starts_with_its_view_and_games() {
		let (upkeep, _folder, root) = pc(
			"[profiles.alex]\nview = 'short'\nshared_games = 'all'\n[profiles.sam]\nview = 'short'\nshared_games = 'none'\n",
		);
		let short = View::Short {
			extra: vec![ExtraFolder {
				path: "/srv/music".into(),
				writable: false,
			}],
		};
		let sam = upkeep.prepare("sam").await.unwrap();
		assert_eq!((&sam.view, sam.layers.len()), (&short, 0));
		let alex = upkeep.prepare("alex").await.unwrap();
		assert_eq!((&alex.view, alex.layers.len()), (&short, 1));
		assert!(
			alex.layers[0]
				.own
				.starts_with(root.join("profiles/alex/.local/share/Steam"))
		);
		assert!(root.join("profile-layers/alex/shared.toml").exists());

		// The kernel's folders are out of sight, wherever the profiles' files are.
		assert!(alex.emptied.is_empty(), "the short view does not show them");
		let work = alex.layers[0].work.clone();
		let mut whole = LaunchFolders {
			view: View::Whole,
			..alex
		};
		upkeep.cover_work_folders(&mut whole);
		assert_eq!(whole.emptied, [work]);

		// Without shared games from now on, it gives them back once, and then nothing is left.
		let state = &upkeep.0.profiles;
		let mut settings = state.record("alex").unwrap().settings;
		settings.shared_games = SharedGames::None;
		state.change("alex", settings).unwrap();
		assert_eq!(upkeep.prepare("alex").await.unwrap().layers, []);
		assert!(!root.join("profile-layers/alex/shared.toml").exists());
		assert!(
			!root
				.join("profiles/alex/.local/share/Steam/steamapps/appmanifest_10.acf")
				.exists()
		);
	}

	/// The files of all profiles are out of sight in the short view, also for one without shared games.
	#[tokio::test]
	async fn no_profile_with_the_short_view_sees_the_files_of_another() {
		let folder = tempfile::tempdir().unwrap();
		let disk = folder.path().join("disk");
		std::fs::create_dir(&disk).unwrap();
		std::fs::write(
			folder.path().join("state.toml"),
			"unique_id = 'u'\n[profiles.alex]\nview = 'short'\nshared_games = 'none'\n[profiles.sam]\nview = 'whole'\n",
		)
		.unwrap();
		let state = PersistentState::load(folder.path().join("state.toml")).unwrap();
		let config = format!(
			"[profiles]\nextra_folders = ['{0}:rw']\nlayers_dir = '{0}/profile-layers'\n",
			disk.display()
		);
		let upkeep = ProfileUpkeep::with(&state, &toml::from_str(&config).unwrap(), None);
		let covered = upkeep.prepare("alex").await.unwrap().covered;
		assert_eq!(covered, [folder.path().to_path_buf(), disk.join("profile-layers")]);
		assert!(disk.join("profile-layers").is_dir(), "so that it can be covered");
		assert_eq!(upkeep.prepare("sam").await.unwrap(), LaunchFolders::default());
	}

	#[tokio::test]
	async fn a_profile_whose_games_cannot_be_prepared_does_not_start_without_them() {
		let (upkeep, _folder, root) = pc("[profiles.alex]\nname = 'Alex'\nshared_games = 'all'\n");
		let steamapps = root.join("profiles/alex/.local/share/Steam/steamapps");
		std::fs::create_dir_all(&steamapps).unwrap();
		std::os::unix::fs::symlink(root.join("host"), steamapps.join("common")).unwrap();
		let failure = upkeep.prepare("alex").await.unwrap_err();
		assert_eq!(failure.code, "profile_games_failed");
		assert!(failure.message.contains("\"Alex\"") && failure.message.contains("is a link"));
		assert!(failure.hint.unwrap().contains("shared games to none"));
	}

	/// The games of a profile are known before it starts for the first time.
	#[tokio::test]
	async fn profiles_are_brought_in_step_while_nothing_runs() {
		let (upkeep, _folder, root) = pc("[profiles.alex]\nshared_games = 'all'\n");
		let sessions = sessions(&upkeep);
		let steamapps = root.join("profiles/alex/.local/share/Steam/steamapps");
		let mut used = BTreeSet::from(["gone".to_string()]);
		assert!(upkeep.at_rest(&sessions, &ShutdownManager::new(), &mut used).await);
		assert!(steamapps.join("appmanifest_10.acf").exists());
		assert!(used.is_empty());

		// Whoever waits for the files comes first; the copies go another time.
		std::fs::remove_file(steamapps.join("appmanifest_10.acf")).unwrap();
		upkeep.0.profiles.turns.waiting.fetch_add(1, Ordering::AcqRel);
		assert!(upkeep.at_rest(&sessions, &ShutdownManager::new(), &mut used).await);
		assert!(!steamapps.join("appmanifest_10.acf").exists());
		assert_eq!(used, BTreeSet::from(["alex".to_string()]));
	}

	const GUEST: &str = "[profiles.guest]\nname = 'Guest'\nview = 'short'\nempties_itself = true\n";

	/// What a visitor leaves: a sign-in, a save, and a game that they installed.
	fn play(root: &Path) -> [PathBuf; 3] {
		let steam = root.join("profiles/guest/.local/share/Steam");
		let files = [
			steam.join("config/loginusers.vdf"),
			root.join("profiles/guest/.config/save"),
			steam.join("steamapps/common/Harbor/game"),
		];
		for file in &files {
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(file, "the visitor's").unwrap();
		}
		std::fs::write(steam.join("steamapps/appmanifest_30.acf"), "").unwrap();
		files
	}

	fn exist(files: &[PathBuf; 3]) -> [bool; 3] {
		[0, 1, 2].map(|index| files[index].exists())
	}

	const EMPTIED: [bool; 3] = [false; 3];

	async fn soon<T>(what: impl Future<Output = T>) -> T {
		tokio::time::timeout(Duration::from_secs(20), what)
			.await
			.expect("in time")
	}

	async fn until(done: impl Fn() -> bool) {
		soon(async {
			while !done() {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		})
		.await;
	}

	async fn rest(upkeep: &ProfileUpkeep, sessions: &SessionManager) {
		upkeep
			.at_rest(sessions, &ShutdownManager::new(), &mut BTreeSet::new())
			.await;
	}

	fn session_in(profile: &str) -> crate::session::SessionContext {
		use crate::session::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		crate::session::SessionContext {
			output_luminance: None,
			application: crate::session::application::ApplicationConfig {
				title: "Steam".into(),
				profile: Some(profile.into()),
				..Default::default()
			},
			application_id: 42,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			audio_channels: crate::session::stream::audio::AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: "127.0.0.1".parse().unwrap(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: crate::session::SessionKeys::Keys(SessionKeyData::new(
				RemoteInputKey::from_bytes([7; 16]),
				RemoteInputKeyId::new(1),
			)),
		}
	}

	/// The session is what counts: not a client that comes, goes or changes to another profile.
	#[tokio::test]
	async fn a_profile_is_emptied_when_its_session_has_ended_and_not_before() {
		let (upkeep, _folder, root) = pc(&format!(
			"paired_certs = ['phone', 'tv']\n{GUEST}[profiles.sam]\nname = 'Sam'\n"
		));
		let sessions = sessions(&upkeep);
		let _task = upkeep.clone().spawn(sessions.clone(), ShutdownManager::new());
		let _foreground = sessions.reporting_session_for_test(session_in("guest")).await;
		upkeep.prepare("guest").await.unwrap();
		let files = play(&root);
		let state = upkeep.0.profiles.state.clone();
		for client in ["phone", "tv"] {
			// As one that resumes the session.
			sessions.authorize_client_for_test("192.0.2.1".parse().unwrap()).await;
			let settings = moonshine_management::dto::ClientSettings {
				profile: Some("sam".into()),
				..Default::default()
			};
			state.set_client_settings(client, &settings).unwrap();
			upkeep.profiles_changed();
			tokio::time::sleep(Duration::from_millis(50)).await;
			assert_eq!(exist(&files), [true; 3], "{client}");
		}
		sessions.stop_session().await.unwrap();
		until(|| exist(&files) == EMPTIED).await;
		let news = soon(upkeep.emptied()).await;
		let expected = Emptied {
			profile: "guest".into(),
			name: "Guest".into(),
			failure: None,
		};
		assert_eq!(news, [expected]);
		until(|| std::fs::read_dir(root.join("profiles")).unwrap().count() == 1).await;
	}

	/// Whether the server was stopped, crashed or lost its power: the next one knows.
	#[tokio::test]
	async fn a_profile_whose_session_nobody_saw_the_end_of_is_emptied_later() {
		for launch_first in [false, true] {
			let (upkeep, _folder, root) = pc(GUEST);
			upkeep.prepare("guest").await.unwrap();
			let files = play(&root);
			drop(upkeep);
			let state = PersistentState::load(root.join("state.toml")).unwrap();
			let upkeep = ProfileUpkeep::with(&state, &Config::default(), Some(root.join("host")));
			if launch_first {
				upkeep.prepare("guest").await.unwrap();
			} else {
				rest(&upkeep, &sessions(&upkeep)).await;
			}
			assert_eq!(exist(&files), EMPTIED, "{launch_first}");
			// Only what a launch began needs that again.
			let due = upkeep.0.profiles.to_empty().unwrap();
			assert_eq!(due.len(), usize::from(launch_first));
		}
	}

	/// The PC stopped after the record of a copy was written and before its home got its place. At the
	/// next start the sync comes before the clean-up.
	#[tokio::test]
	async fn an_interrupted_copy_is_complete_before_the_upkeep_works() {
		let (upkeep, _folder, root) = pc("[profiles.sam]\nname = 'Sam'\nshared_games = 'all'\n");
		drop(upkeep);
		let copied = root.join("profiles/.pyroshine-copied-sam");
		std::fs::create_dir_all(copied.join(".config")).unwrap();
		std::fs::write(copied.join(".config/save"), "gold: 7").unwrap();
		let open = || {
			let state = PersistentState::load(root.join("state.toml")).unwrap();
			ProfileUpkeep::with(&state, &Config::default(), Some(root.join("host")))
		};
		let clean = |upkeep: &ProfileUpkeep| {
			let left = upkeep.0.profiles.leftovers();
			left.into_iter().for_each(super::super::Removed::delete);
		};
		let upkeep = open();
		rest(&upkeep, &sessions(&upkeep)).await;
		clean(&upkeep);
		let home = root.join("profiles/sam");
		assert_eq!(std::fs::read_to_string(home.join(".config/save")).unwrap(), "gold: 7");
		assert!(home.join(".local/share/Steam/steamapps/appmanifest_10.acf").exists());
		assert!(!copied.exists());

		// Whatever took its place anyway: its files are not deleted.
		std::fs::create_dir(&copied).unwrap();
		std::fs::write(copied.join("save"), "gold: 8").unwrap();
		clean(&open());
		assert!(copied.join("save").exists() && home.join(".config/save").exists());
	}

	/// Whatever set the mark while a copy reads the profile.
	#[tokio::test]
	async fn a_profile_is_not_emptied_while_it_is_copied() {
		let (upkeep, _folder, root) = pc(GUEST);
		let sessions = sessions(&upkeep);
		let files = play(&root);
		let profiles = &upkeep.0.profiles;
		let new = |name: &str| serde_json::from_value(serde_json::json!({ "name": name })).unwrap();
		let copy = profiles.begin_copy("guest", new("Sam")).unwrap();
		profiles.note_use("guest").unwrap();
		soon(rest(&upkeep, &sessions)).await;
		assert_eq!(exist(&files), [true; 3]);
		assert_eq!(profiles.to_empty().unwrap(), ["guest"]);
		drop(copy);
		assert!(matches!(
			profiles.begin_copy("guest", new("Sam")),
			Err(ProfileError::ToBeEmptied)
		));
		rest(&upkeep, &sessions).await;
		assert_eq!(exist(&files), EMPTIED);
		profiles.begin_copy("guest", new("Sam")).unwrap();
	}

	/// What was in the profile when this was turned on is there for its first session, and a launch that
	/// did not come so far that something ran keeps it.
	#[tokio::test]
	async fn a_profile_is_emptied_only_after_a_use() {
		let (upkeep, _folder, root) = pc(&format!("{GUEST}shared_games = 'all'\n"));
		let sessions = sessions(&upkeep);
		let files = play(&root);
		rest(&upkeep, &sessions).await;
		let common = root.join("profiles/guest/.local/share/Steam/steamapps/common");
		let aside = common.with_file_name("aside");
		std::fs::rename(&common, &aside).unwrap();
		std::os::unix::fs::symlink(root.join("host"), &common).unwrap();
		let failure = upkeep.prepare("guest").await.unwrap_err();
		assert_eq!(failure.code, "profile_games_failed");
		std::fs::remove_file(&common).unwrap();
		std::fs::rename(&aside, &common).unwrap();
		rest(&upkeep, &sessions).await;
		assert_eq!(exist(&files), [true; 3]);

		upkeep.prepare("guest").await.unwrap();
		assert_eq!(exist(&files), [true; 3], "for the session");
		rest(&upkeep, &sessions).await;
		assert_eq!(exist(&files), EMPTIED);
		let manifest = common.with_file_name("appmanifest_10.acf");
		assert!(manifest.exists(), "and the shared games are in it for the next one");
	}

	#[tokio::test]
	async fn a_launch_waits_while_its_profile_is_being_emptied() {
		let (upkeep, _folder, root) = pc(&format!("{GUEST}[profiles.sam]\nname = 'Sam'\n"));
		for turned_off in [false, true] {
			upkeep.prepare("guest").await.unwrap();
			let files = play(&root);
			// As in `empty`, for longer.
			let turn = upkeep.0.profiles.turn().await;
			upkeep.emptying().now = Some("guest".into());
			let mut settings = upkeep.0.profiles.record("guest").unwrap().settings;
			settings.empties_itself = !turned_off;
			upkeep.0.profiles.change("guest", settings.clone()).unwrap();
			let launch = tokio::spawn({
				let upkeep = upkeep.clone();
				async move { upkeep.prepare("guest").await }
			});
			tokio::time::sleep(Duration::from_millis(50)).await;
			assert!(!launch.is_finished(), "turned off: {turned_off}");
			soon(upkeep.prepare("sam")).await.unwrap();
			upkeep.emptying().now = None;
			drop(turn);
			soon(launch).await.unwrap().unwrap();
			let expected = if turned_off { [true; 3] } else { EMPTIED };
			assert_eq!(exist(&files), expected);
			settings.empties_itself = true;
			upkeep.0.profiles.change("guest", settings).unwrap();
		}
	}

	/// A program in the profile can neither keep its files there nor lead Pyroshine out of it.
	#[tokio::test]
	async fn a_program_cannot_keep_its_profile_from_being_emptied() {
		use std::os::unix::fs::{PermissionsExt, symlink};
		let (upkeep, _folder, root) = pc(&format!("{GUEST}shared_games = 'all'\n[profiles.sam]\nname = 'Sam'\n"));
		let sam = root.join("profiles/sam/save");
		std::fs::create_dir_all(sam.parent().unwrap()).unwrap();
		std::fs::write(&sam, "Sam's").unwrap();
		upkeep.prepare("guest").await.unwrap();
		let files = play(&root);
		let home = root.join("profiles/guest");
		let steam = home.join(".local/share/Steam");
		let outside = || (everything(&root.join("host")), std::fs::read_to_string(&sam).unwrap());
		let before = outside();
		symlink(root.join("profiles/sam"), home.join("sam")).unwrap();
		symlink(root.join("host"), steam.join("steamapps/common/link")).unwrap();
		symlink(root.join("state.toml"), home.join("state.toml")).unwrap();
		let mut deep = home.join("deep");
		for _ in 0..200 {
			deep.push("a");
		}
		std::fs::create_dir_all(&deep).unwrap();
		std::fs::write(root.join("profile-layers/guest/layers/note"), "the visitor's").unwrap();
		for locked in [
			steam.join("steamapps/common"),
			steam.join("config"),
			home.join(".config"),
			home.join(".local"),
			home.clone(),
		] {
			std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o000)).unwrap();
		}
		// It still runs, in a folder that it has open.
		let open = std::fs::File::open(root.join("profiles")).unwrap();
		rest(&upkeep, &sessions(&upkeep)).await;
		drop(open);
		assert_eq!(soon(upkeep.emptied()).await[0].failure, None);
		let mode = std::fs::metadata(&home).unwrap().permissions().mode();
		assert_eq!(mode & 0o700, 0o700, "for the next visitor");
		assert!(!files[0].exists() && !files[1].exists());
		assert!(!home.join("sam").exists() && !root.join("profile-layers/guest/layers/note").exists());
		until(|| std::fs::read_dir(root.join("profiles")).unwrap().count() == 2).await;
		assert_eq!(outside(), before);
		assert!(upkeep.0.profiles.record("guest").unwrap().settings.empties_itself);
	}

	/// Nobody gets the profile with the files of the one before.
	#[tokio::test]
	async fn a_profile_that_cannot_be_emptied_does_not_start() {
		let (upkeep, _folder, root) = pc(GUEST);
		let sessions = sessions(&upkeep);
		upkeep.prepare("guest").await.unwrap();
		let files = play(&root);
		let layers = root.join("profile-layers/guest");
		std::fs::create_dir_all(layers.parent().unwrap()).unwrap();
		std::os::unix::fs::symlink(root.join("host"), &layers).unwrap();
		rest(&upkeep, &sessions).await;
		rest(&upkeep, &sessions).await;
		let news = soon(upkeep.emptied()).await;
		assert_eq!(news.len(), 1, "told once: {news:?}");
		upkeep.tell("guest", news[0].failure.clone());
		let told = news[0].failure.as_ref().unwrap();
		assert!(
			told.reason.contains("is a link") && told.hint.contains("Without the link"),
			"{news:?}"
		);
		let failure = upkeep.prepare("guest").await.unwrap_err();
		assert_eq!(failure.code, "profile_not_emptied");
		assert!(failure.message.contains("\"Guest\"") && failure.message.contains("is a link"));
		assert_eq!(exist(&files), [true; 3]);

		std::fs::remove_file(&layers).unwrap();
		upkeep.prepare("guest").await.unwrap();
		assert_eq!(exist(&files), EMPTIED);
		let failures: Vec<_> = soon(upkeep.emptied())
			.await
			.into_iter()
			.map(|news| news.failure)
			.collect();
		assert!(
			matches!(&failures[..], [Some(_), None]),
			"nobody had read the first: {failures:?}"
		);
	}

	/// On layers as a session mounts them: the visitor's changes to a shared game go, also when they say
	/// that the game is the profile's own, and so does a game that they installed. The shared library is as
	/// before, and the next visitor has its game as it is there.
	#[tokio::test]
	#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
	async fn a_visitors_changes_to_shared_games_go_with_them() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some(),
			"set MOONSHINE_TEST_SANDBOX=1"
		);
		let (upkeep, _folder, root) = pc(&format!("{GUEST}shared_games = 'all'\n"));
		let shared = root.join("host/.local/share/Steam/steamapps/common");
		std::fs::write(shared.join("Meadow Racer/game"), "v1").unwrap();
		let sessions = sessions(&upkeep);
		for _ in 0..2 {
			let folders = upkeep.prepare("guest").await.unwrap();
			let files = play(&root);
			let script = "cat 'Meadow Racer/game' && ls 'Meadow Racer' && echo mine > 'Meadow Racer/save' && \
			              echo mine > 'Meadow Racer/game' && mkdir Quarry && echo v1 > Quarry/game";
			let output = crate::sandbox::layers::run_in(&folders.layers[0], script).unwrap();
			assert!(output.status.success(), "{output:?}");
			assert_eq!(
				String::from_utf8(output.stdout).unwrap(),
				"v1game\n",
				"as if nobody had been here"
			);
			let own = root.join("profiles/guest/.local/share/Steam/steamapps");
			let manifest = std::fs::read_to_string(own.join("appmanifest_10.acf")).unwrap();
			let newer = manifest.replace("\"installdir\"", "\"buildid\" \"999\" \"installdir\"");
			assert_ne!(newer, manifest);
			std::fs::write(own.join("appmanifest_10.acf"), &newer).unwrap();
			std::fs::write(own.join("appmanifest_999.acf"), newer.replace("10", "999")).unwrap();
			rest(&upkeep, &sessions).await;
			assert_eq!(exist(&files), EMPTIED);
			let left = everything(&own.join("common")).len();
			assert!(left <= 1, "nothing of its own is in the folder of the games");
			assert_eq!(
				std::fs::read_to_string(own.join("appmanifest_10.acf")).unwrap(),
				manifest
			);
			assert!(!own.join("appmanifest_999.acf").exists());
			assert_eq!(std::fs::read_to_string(shared.join("Meadow Racer/game")).unwrap(), "v1");
			assert!(!shared.join("Quarry").exists());
		}
		// The kernel leaves a folder that the temporary folder's own clean-up cannot delete.
		upkeep.0.profiles.reset("guest", true).unwrap().delete();
	}

	#[tokio::test]
	async fn a_game_that_changes_under_a_profile_is_reported_once() {
		let (upkeep, _folder, root) = pc("[profiles.alex]\nname = 'Alex'\nshared_games = 'all'\n");
		let sessions = sessions(&upkeep);
		let mut problems = sessions.subscribe_problems();
		upkeep.prepare("alex").await.unwrap();
		upkeep.report_replaced(&sessions).await;
		assert!(problems.try_recv().is_err());
		assert_eq!(upkeep.replaced_games(Some("alex")), Vec::<String>::new());

		std::fs::remove_file(root.join("host/.local/share/Steam/steamapps/appmanifest_10.acf")).unwrap();
		upkeep.report_replaced(&sessions).await;
		upkeep.report_replaced(&sessions).await;
		let problem = problems.try_recv().unwrap();
		assert_eq!(problem.code, "shared_game_changed");
		assert!(
			problem
				.message
				.starts_with("Meadow Racer changed on this PC while the profile \"Alex\" is on.")
		);
		assert!(problems.try_recv().is_err(), "only once");
		assert_eq!(upkeep.replaced_games(Some("alex")), ["Meadow Racer"]);
		assert_eq!(upkeep.replaced_games(None), Vec::<String>::new());
	}
}
