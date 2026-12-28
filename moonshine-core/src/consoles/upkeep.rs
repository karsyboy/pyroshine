//! Keeps the consoles' shared games in step: before a launch in a console, and in the
//! background while no session runs. During a session it only watches whether a game changes
//! in the shared library under the console that uses it.
//!
//! Whoever changes the files of a console that is not on waits for its turn ([`Turns`]).
//! Everything slow in the background gives way.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use moonshine_management::dto::{ConsoleView, SharedGames};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::libraries::{self, SharedLibrary};
use super::sync::{ConsoleFolders, Given, SyncError, Synced, any_chosen};
use super::{Consoles, ConsolesConfig};
use crate::ShutdownReason;
use crate::app_scanner::watch::{Filter, WatchTarget, Watcher};
use crate::config::Config;
use crate::sandbox::layers::LayerMount;
use crate::sandbox::view::{ExtraFolder, OwnFolder, View};
use crate::session::failure::{Problem, SessionFailure};
use crate::session::manager::SessionManager;
use crate::state::PersistentState;

/// In a console's layers: a folder with nothing in it.
pub(super) const EMPTY: &str = "empty";
/// Steam writes a manifest many times during a download.
const SETTLE: Duration = Duration::from_secs(10);
/// For changes that the kernel does not report, such as on a network file system.
const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How often to try again to read Steam's list of libraries, which takes Steam an instant to write.
const LIST_ATTEMPTS: usize = 3;

/// Whose turn it is to change the files of the consoles in one data folder. One at a time: there
/// is one session at a time, too.
#[derive(Default)]
pub(super) struct Turns {
	files: Arc<tokio::sync::Mutex<()>>,
	/// How many wait and must not wait long.
	waiting: AtomicUsize,
}

/// Whoever has it may change files of consoles.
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

	/// Wait for the turn to change the files of a console that is not on.
	pub async fn take(&self) -> Turn {
		let _waiting = Waiting::new(&self.waiting);
		self.files.clone().lock_owned().await
	}
}

/// What an application in a console sees of this PC's files. The default is what every
/// application outside of consoles sees.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchFolders {
	/// See [`ConsoleRecord::is_console`].
	pub console: bool,
	pub view: View,
	pub folders: Vec<OwnFolder>,
	pub layers: Vec<LayerMount>,
}

/// The session that runs in a console with shared games.
#[derive(Debug)]
struct Running {
	console: String,
	given: Given,
	/// The names of the games that changed in the shared library since.
	replaced: Vec<String>,
}

/// Keeps the consoles' shared games in step with the shared libraries: before each launch in a
/// console, and while no session runs. A clone is the same one.
#[derive(Clone)]
pub struct ConsoleUpkeep(Arc<Inner>);

struct Inner {
	consoles: Consoles,
	config: ConsolesConfig,
	host_home: Option<PathBuf>,
	running: Mutex<Option<Running>>,
	/// A console was added or changed.
	changed: Notify,
}

impl std::fmt::Debug for ConsoleUpkeep {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ConsoleUpkeep").finish_non_exhaustive()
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
	Consoles,
	Timer,
}

impl ConsoleUpkeep {
	pub fn open(state: &PersistentState, config: &Config) -> Self {
		Self::with(state, config, dirs::home_dir())
	}

	fn with(state: &PersistentState, config: &Config, host_home: Option<PathBuf>) -> Self {
		Self(Arc::new(Inner {
			consoles: Consoles::open(state, config),
			config: config.consoles.clone(),
			host_home,
			running: Mutex::default(),
			changed: Notify::new(),
		}))
	}

	/// What an application that is about to start in the console `id` sees, after bringing the
	/// console's shared games in step. Nothing may run in the console.
	pub(crate) async fn prepare(&self, id: &str) -> Result<LaunchFolders, SessionFailure> {
		*self.running() = None;
		let console = self.0.consoles.record_for_launch(id).map_err(|error| {
			tracing::error!(console = id, %error, "Cannot read or save the console's settings");
			SessionFailure::see_log(
				"console_unavailable",
				"The console's settings could not be read or saved.",
			)
		})?;
		let is_console = console.is_console();
		let settings = console.settings;
		let view = match settings.view {
			ConsoleView::Whole => View::Whole,
			ConsoleView::Short => View::Short {
				extra: self.extra_folders(),
			},
		};
		if !self.has_games(id, &settings.shared_games) {
			return Ok(LaunchFolders {
				console: is_console,
				view,
				..Default::default()
			});
		}
		let started = std::time::Instant::now();
		let turn = self.0.consoles.turn().await;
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
			tracing::error!(console = id, "Cannot prepare the shared games: {error}");
			SessionFailure::new(
				"console_games_failed",
				format!(
					"Pyroshine could not prepare the shared games of the console \"{}\": {error}.",
					settings.name
				),
			)
			.with_hint("Set the console's shared games to none to start it without them.")
		})?;
		tracing::info!(
			console = id,
			games = synced.given.len(),
			changed = synced.changed,
			elapsed_ms = started.elapsed().as_millis() as u64,
			"The console's shared games are in step"
		);
		*self.running() = Some(Running {
			console: id.to_string(),
			given: synced.given,
			replaced: Vec::new(),
		});
		let libraries = synced
			.libraries
			.into_iter()
			.map(|library| library_folder(library, &view));
		let mut folders = LaunchFolders {
			console: is_console,
			folders: libraries.chain(synced.folders).collect(),
			view,
			layers: synced.layers,
		};
		self.cover_work_folders(id, &mut folders);
		Ok(folders)
	}

	/// Show an empty folder in the place of each folder that the kernel works in, where the
	/// application would see it because the consoles' files are outside of the home folder.
	fn cover_work_folders(&self, id: &str, folders: &mut LaunchFolders) {
		let seen = |work: &Path| match &folders.view {
			View::Whole => !self.0.host_home.as_ref().is_some_and(|home| work.starts_with(home)),
			View::Short { extra } => extra.iter().any(|folder| work.starts_with(&folder.path)),
		};
		let covers: Vec<_> = folders
			.layers
			.iter()
			.filter(|layer| seen(&layer.work))
			.map(|layer| OwnFolder {
				own: self.0.consoles.layers(id).join(EMPTY),
				at: layer.work.clone(),
			})
			.collect();
		folders.folders.extend(covers);
	}

	/// The names of the shared games that changed while `console` was on.
	pub(crate) fn replaced_games(&self, console: Option<&str>) -> Vec<String> {
		let running = self.running();
		running
			.as_ref()
			.filter(|running| Some(running.console.as_str()) == console)
			.map(|running| running.replaced.clone())
			.unwrap_or_default()
	}

	/// Look at the consoles again: one was added, changed or reset.
	pub(crate) fn consoles_changed(&self) {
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

	/// Whether the console `id` has shared games, or had some that it must give back.
	fn has_games(&self, id: &str, games: &SharedGames) -> bool {
		any_chosen(games) || self.0.consoles.sync_record(id).exists()
	}

	/// `None` without a home folder of the host.
	fn folders(&self, id: &str) -> Result<Option<ConsoleFolders>, SyncError> {
		let Some(host_home) = self.0.host_home.clone() else {
			return Ok(None);
		};
		let folders = self.0.consoles.folders_with(id, host_home);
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

	/// Blocking. The caller has the turn, and nothing runs in the console.
	fn sync(&self, id: &str, games: &SharedGames) -> Result<Synced, SyncError> {
		let Some(folders) = self.folders(id)? else {
			return Ok(Synced::default());
		};
		folders.sync(self.libraries(), games)
	}

	/// The recorded consoles with shared games. Others cannot have any.
	fn consoles_with_games(&self) -> Vec<String> {
		super::recorded(&self.0.consoles.state)
			.unwrap_or_default()
			.into_iter()
			.filter(|(id, console)| self.has_games(id, &console.settings.shared_games))
			.map(|(id, _)| id)
			.collect()
	}

	async fn follow(&self, sessions: &SessionManager, shutdown: &ShutdownManager<ShutdownReason>) {
		let mut status = sessions.subscribe_status();
		let mut watcher = Watcher::new().and_then(|watcher| {
			// SAFETY: the watcher owns its descriptor and never replaces or closes it.
			unsafe { AsyncFd::register_with_interest(watcher, Interest::READABLE) }.ok()
		});
		// Consoles whose layers may hold copies of shared files, or whose records may not be
		// complete. After a start nobody knows.
		let mut used: BTreeSet<_> = self.consoles_with_games().into_iter().collect();
		let mut wake = Wake::Consoles;
		let mut in_session = false;
		loop {
			status.borrow_and_update();
			let watching = if sessions.is_idle() {
				in_session = false;
				if let Some(running) = self.running().take() {
					used.insert(running.console);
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
				() = self.0.changed.notified() => Wake::Consoles,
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

	/// While no session runs, bring every console in step, so that its games are known before it
	/// starts, and give back the space of needless copies. Returns whether there is any console
	/// with shared games.
	async fn at_rest(
		&self,
		sessions: &SessionManager,
		shutdown: &ShutdownManager<ShutdownReason>,
		used: &mut BTreeSet<String>,
	) -> bool {
		let mut consoles = self.consoles_with_games();
		let any = !consoles.is_empty();
		// One that has just given its games back may still have copies.
		let recorded = super::recorded(&self.0.consoles.state).unwrap_or_default();
		used.retain(|id| recorded.contains_key(id));
		consoles.extend(
			used.iter()
				.filter(|id| !consoles.contains(id))
				.cloned()
				.collect::<Vec<_>>(),
		);
		for id in consoles {
			let (upkeep, sessions, shutdown) = (self.clone(), sessions.clone(), shutdown.clone());
			let (console, was_used) = (id.clone(), used.contains(&id));
			let finished = tokio::task::spawn_blocking(move || {
				let turns = &upkeep.0.consoles.turns;
				let _turn = turns.files.clone().try_lock_owned().ok()?;
				// Only now: a launch that began before waits for its turn, or had it.
				let busy = || {
					turns.waiting.load(Ordering::Acquire) > 0 || !sessions.is_idle() || shutdown.is_shutdown_triggered()
				};
				if busy() {
					return None;
				}
				upkeep.tidy(&console, was_used, &busy)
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
				Err(error) => tracing::warn!(console = id, %error, "The upkeep of a console was interrupted"),
			}
		}
		any
	}

	/// `None` when `busy` interrupted it.
	fn tidy(&self, id: &str, used: bool, busy: &dyn Fn() -> bool) -> Option<()> {
		// It may have been deleted meanwhile.
		let console = self.0.consoles.state.console(id).ok().flatten()?;
		let games = super::read(id, Some(&console)).settings.shared_games;
		let failed = |error: SyncError| tracing::warn!(console = id, "Cannot bring the shared games in step: {error}");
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
			Ok(Some(bytes)) => tracing::info!(console = id, bytes, "Freed the space of copies of shared games"),
			Ok(None) => return None,
			Err(error) => failed(error),
		}
		Some(())
	}

	/// Tell the operator about shared games that changed under the running console.
	async fn report_replaced(&self, sessions: &SessionManager) {
		let Some((console, given)) = self
			.running()
			.as_ref()
			.map(|running| (running.console.clone(), running.given.clone()))
		else {
			return;
		};
		let replaced = tokio::task::spawn_blocking({
			let (upkeep, console) = (self.clone(), console.clone());
			move || {
				let libraries = upkeep.libraries().unwrap_or_default();
				let folders = upkeep.folders(&console);
				Some(folders.ok()??.replaced(libraries, &given))
			}
		})
		.await;
		let Ok(Some(replaced)) = replaced else {
			return;
		};
		let new: Vec<String> = {
			let mut running = self.running();
			let Some(running) = running.as_mut().filter(|running| running.console == console) else {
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
			.consoles
			.record(&console)
			.map_or(console, |console| console.settings.name);
		sessions.report_problem(Problem::new(
			"shared_game_changed",
			format!(
				"{} changed on this PC while the console \"{name}\" is on. Until it starts again, the console sees some \
				 old and some new files.",
				new.join(", ")
			),
			Some("End the session and start the game again.".into()),
		));
	}
}

/// What of the console's own library folder takes the place of the shared one: all of it if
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
impl ConsoleUpkeep {
	/// As if the session in `console` had begun with other versions of `games`.
	pub(crate) fn replaced_for_test(&self, console: &str, games: &[&str]) {
		*self.running() = Some(Running {
			console: console.into(),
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

	/// A PC whose host has Steam with a game, and the consoles in `state`.
	fn pc(state: &str) -> (ConsoleUpkeep, tempfile::TempDir, PathBuf) {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path().canonicalize().unwrap();
		std::fs::write(root.join("state.toml"), format!("unique_id = 'u'\n{state}")).unwrap();
		let state = PersistentState::load(root.join("state.toml")).unwrap();
		let steam = root.join("host/.local/share/Steam");
		steam_root(&steam, &[&steam]);
		std::fs::create_dir_all(steam.join("steamapps/common/Meadow Racer")).unwrap();
		install(&steam, 10, "Meadow Racer");
		let config = toml::from_str("[consoles]\nextra_folders = ['/srv/music']").unwrap();
		(
			ConsoleUpkeep::with(&state, &config, Some(root.join("host"))),
			folder,
			root,
		)
	}

	fn everything(root: &Path) -> Vec<PathBuf> {
		let entries = walkdir::WalkDir::new(root).into_iter();
		let mut paths: Vec<_> = entries.map(|entry| entry.unwrap().path().to_path_buf()).collect();
		paths.sort();
		paths
	}

	fn sessions(upkeep: &ConsoleUpkeep) -> SessionManager {
		let config = SessionManagerConfig {
			consoles: Some(upkeep.clone()),
			..Default::default()
		};
		SessionManager::new(config, ShutdownManager::new()).unwrap()
	}

	#[test]
	fn a_librarys_folder_is_the_consoles_unless_something_else_is_seen_in_it() {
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

	/// A profile from before there were consoles, and one with a record that says the same.
	#[tokio::test]
	async fn an_old_profile_starts_as_it_always_did() {
		let (upkeep, _folder, root) = pc("[consoles.sam]\nname = 'Sam'\nview = 'whole'\nshared_games = 'none'\n");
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
	async fn a_new_id_is_a_console_from_its_first_launch_on() {
		let (upkeep, _folder, root) = pc("");
		for launch in ["first", "second"] {
			let folders = upkeep.prepare("kids").await.unwrap();
			assert!(folders.console, "{launch}");
			assert_eq!((folders.view, folders.layers), (View::Whole, Vec::new()));
			std::fs::create_dir_all(root.join("profiles/kids")).unwrap();
		}
		let created_at = upkeep.0.consoles.record("kids").unwrap().created_at;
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
		assert!(upkeep.0.consoles.record("kids").unwrap().created_at.is_none());

		std::fs::create_dir_all(root.join("away/kids")).unwrap();
		let folders = upkeep.prepare("kids").await.unwrap();
		assert!(!folders.console, "the profile is one of an earlier version");
		assert!(upkeep.0.consoles.record("kids").unwrap().created_at.is_none());
	}

	#[tokio::test]
	async fn a_console_starts_with_its_view_and_games() {
		let (upkeep, _folder, root) = pc(
			"[consoles.alex]\nview = 'short'\nshared_games = 'all'\n[consoles.sam]\nview = 'short'\nshared_games = 'none'\n",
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
		assert!(root.join("consoles/alex/shared.toml").exists());

		// The kernel's folders are out of sight, wherever the consoles' files are.
		assert!(alex.folders.is_empty(), "the short view does not show them");
		let work = alex.layers[0].work.clone();
		let mut whole = LaunchFolders {
			view: View::Whole,
			..alex
		};
		upkeep.cover_work_folders("alex", &mut whole);
		assert_eq!(
			whole.folders.iter().map(|folder| &folder.at).collect::<Vec<_>>(),
			[&work]
		);

		// Without shared games from now on, it gives them back once, and then nothing is left.
		let state = &upkeep.0.consoles;
		let mut settings = state.record("alex").unwrap().settings;
		settings.shared_games = SharedGames::None;
		state.change("alex", settings).unwrap();
		assert_eq!(upkeep.prepare("alex").await.unwrap().layers, []);
		assert!(!root.join("consoles/alex/shared.toml").exists());
		assert!(
			!root
				.join("profiles/alex/.local/share/Steam/steamapps/appmanifest_10.acf")
				.exists()
		);
	}

	#[tokio::test]
	async fn a_console_whose_games_cannot_be_prepared_does_not_start_without_them() {
		let (upkeep, _folder, root) = pc("[consoles.alex]\nname = 'Alex'\nshared_games = 'all'\n");
		let steamapps = root.join("profiles/alex/.local/share/Steam/steamapps");
		std::fs::create_dir_all(&steamapps).unwrap();
		std::os::unix::fs::symlink(root.join("host"), steamapps.join("common")).unwrap();
		let failure = upkeep.prepare("alex").await.unwrap_err();
		assert_eq!(failure.code, "console_games_failed");
		assert!(failure.message.contains("\"Alex\"") && failure.message.contains("is a link"));
		assert!(failure.hint.unwrap().contains("shared games to none"));
	}

	/// The games of a console are known before it starts for the first time.
	#[tokio::test]
	async fn consoles_are_brought_in_step_while_nothing_runs() {
		let (upkeep, _folder, root) = pc("[consoles.alex]\nshared_games = 'all'\n");
		let sessions = sessions(&upkeep);
		let steamapps = root.join("profiles/alex/.local/share/Steam/steamapps");
		let mut used = BTreeSet::from(["gone".to_string()]);
		assert!(upkeep.at_rest(&sessions, &ShutdownManager::new(), &mut used).await);
		assert!(steamapps.join("appmanifest_10.acf").exists());
		assert!(used.is_empty());

		// Whoever waits for the files comes first; the copies go another time.
		std::fs::remove_file(steamapps.join("appmanifest_10.acf")).unwrap();
		upkeep.0.consoles.turns.waiting.fetch_add(1, Ordering::AcqRel);
		assert!(upkeep.at_rest(&sessions, &ShutdownManager::new(), &mut used).await);
		assert!(!steamapps.join("appmanifest_10.acf").exists());
		assert_eq!(used, BTreeSet::from(["alex".to_string()]));
	}

	#[tokio::test]
	async fn a_game_that_changes_under_a_console_is_reported_once() {
		let (upkeep, _folder, root) = pc("[consoles.alex]\nname = 'Alex'\nshared_games = 'all'\n");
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
				.starts_with("Meadow Racer changed on this PC while the console \"Alex\" is on.")
		);
		assert!(problems.try_recv().is_err(), "only once");
		assert_eq!(upkeep.replaced_games(Some("alex")), ["Meadow Racer"]);
		assert_eq!(upkeep.replaced_games(None), Vec::<String>::new());
	}
}
