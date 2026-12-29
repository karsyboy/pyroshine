//! Consoles over the management interface: the document for `GetConsoles` and the operations,
//! which keep out of a running session's way.
//!
//! Resetting and deleting hold the authorization gate, so that no launch, by a client or in the
//! browser, falls between the check for a session and the moment the console's files are out of
//! the way. The files
//! themselves are deleted afterwards, by a thread that nobody waits for: what a restart
//! interrupts goes at the next start.
//!
//! Sizes are measured by [`follow_consoles`], only on request and only while no session runs.
//!
//! A copy takes long, so it holds neither: it only reads the console, and gives way to whoever
//! needs it (see `consoles/copy.rs`). [`follow_copies`] runs it and tells how it goes.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use moonshine_management::ManagementError;
use moonshine_management::dto::{
	BuiltinIcon, Console, ConsoleClient, ConsoleCopy, ConsoleCopyState, ConsoleSettings, ConsoleSizes,
	ConsolesSnapshot, MainConsole, NewConsole, NewConsoleCopy, PlayTimesSnapshot, ServerEvent, SharedGamesSnapshot,
};
use tokio::sync::{Mutex as TaskMutex, Notify, OwnedRwLockWriteGuard, watch};

use super::Management;
use super::hub::EventKind;
use super::observers::json;
use super::telemetry::unix_millis;
use crate::consoles::{
	self, ConsoleError, ConsoleRecord, Consoles, Copied, Copy, Copying, Emptied, IconError, LeftOut, NotCopied,
};
use crate::state::{PairedCredential, StateError};

/// Older sizes are measured again when somebody asks for the consoles.
const SIZES_AGE: Duration = Duration::from_secs(10 * 60);

/// How soon an attempt to share games that failed is repeated when somebody asks for the consoles.
const SHARING_AGE: Duration = Duration::from_secs(30);

/// Whether this PC can give consoles the shared games, as it was last tried.
#[derive(Default)]
struct Sharing {
	tried_at: Option<Instant>,
	unavailable: Option<String>,
}

impl Sharing {
	/// Never tried, or it failed a while ago: the operator may have solved it.
	fn is_due(&self, now: Instant) -> bool {
		self.tried_at
			.is_none_or(|tried_at| self.unavailable.is_some() && now.saturating_duration_since(tried_at) >= SHARING_AGE)
	}
}

/// How long a reset or delete waits for a sync of a console, which gives way where it can.
const TURN_PATIENCE: Duration = Duration::from_secs(20);
/// How long it then waits for the requests of clients. They wait, too, meanwhile.
const GATE_PATIENCE: Duration = Duration::from_secs(2);

/// How often followers hear how a copy goes.
const COPY_STEP: Duration = Duration::from_secs(1);

/// What is known about copies of consoles.
#[derive(Default)]
struct Copies {
	/// For [`follow_copies`].
	next: Option<Copy>,
	running: Option<Arc<Copying>>,
	/// How the last one ended.
	last: Option<ConsoleCopy>,
}

impl Copies {
	fn current(&self) -> Option<ConsoleCopy> {
		let Some(copy) = &self.running else {
			return self.last.clone();
		};
		let state = if copy.waits() {
			ConsoleCopyState::Waiting
		} else {
			ConsoleCopyState::Copying
		};
		Some(document(copy, state))
	}

	/// `copy` is over. The next one may have begun already.
	fn end(&mut self, copy: &Arc<Copying>, result: Result<Copied, NotCopied>) {
		if !self.running.as_ref().is_some_and(|running| Arc::ptr_eq(running, copy)) {
			return;
		}
		self.running = None;
		self.last = match result {
			Ok(Copied {
				id,
				left_out: LeftOut { entries, games },
			}) => Some(ConsoleCopy {
				id: Some(id),
				left_out: entries,
				games_left_out: games,
				..document(copy, ConsoleCopyState::Finished)
			}),
			Err(NotCopied::Cancelled) => None,
			Err(error) => Some(ConsoleCopy {
				error: Some(error.to_string()),
				..document(copy, ConsoleCopyState::Failed)
			}),
		};
	}
}

/// `client` in the list of the console `id`, or without one in the list of the Main console.
fn console_client(client: &PairedCredential, id: Option<&str>) -> ConsoleClient {
	ConsoleClient {
		fingerprint: client.fingerprint.clone(),
		label: client.label.clone(),
		current: client.settings.console.as_deref() == id,
		by_default: client.settings.console_choices.is_empty(),
	}
}

fn document(copy: &Copying, state: ConsoleCopyState) -> ConsoleCopy {
	let (done_bytes, total_bytes) = copy.progress();
	ConsoleCopy {
		source: copy.source.clone(),
		name: copy.name.clone(),
		state,
		done_bytes,
		total_bytes,
		id: None,
		left_out: 0,
		games_left_out: false,
		error: None,
	}
}

/// While it exists, nothing starts in a console and nothing changes its files.
struct AtRest {
	_gate: OwnedRwLockWriteGuard<()>,
	_turn: crate::consoles::Turn,
}

/// The consoles and what the management interface remembers about them.
pub(super) struct ConsoleManagement {
	pub(super) registry: Consoles,
	sizes: Mutex<HashMap<String, ConsoleSizes>>,
	/// Whether this PC can give consoles the shared games.
	sharing: Mutex<Sharing>,
	/// Wakes [`follow_consoles`].
	measure: Notify,
	copies: Mutex<Copies>,
	/// Wakes [`follow_copies`].
	copy: Notify,
	/// Held while an uploaded picture is decoded, which takes memory: one at a time.
	decoding: TaskMutex<()>,
	/// What was last published.
	published: watch::Sender<ConsolesSnapshot>,
}

impl ConsoleManagement {
	pub(super) fn new(registry: Consoles) -> Self {
		Self {
			registry,
			sizes: Default::default(),
			sharing: Default::default(),
			measure: Notify::new(),
			copies: Default::default(),
			copy: Notify::new(),
			decoding: Default::default(),
			published: watch::channel(Default::default()).0,
		}
	}

	fn sizes(&self, id: &str) -> Option<ConsoleSizes> {
		self.sizes.lock().unwrap().get(id).copied()
	}

	fn needs_measuring(&self, id: &str, now: SystemTime) -> bool {
		self.sizes(id).is_none_or(|sizes| {
			let age = unix_millis(now).saturating_sub(sizes.measured_at_ms);
			u128::from(age) > SIZES_AGE.as_millis()
		})
	}
}

impl From<ConsoleError> for ManagementError {
	fn from(error: ConsoleError) -> Self {
		let message = error.to_string();
		match error {
			ConsoleError::Invalid(_) => Self::Invalid(message),
			ConsoleError::Unknown(_) => Self::NotFound(message),
			ConsoleError::NameTaken(_)
			| ConsoleError::UsedByClients(_)
			| ConsoleError::UsedByConfiguration(_)
			| ConsoleError::Linked(_)
			| ConsoleError::CopiedLink(_)
			| ConsoleError::BeingCopied
			| ConsoleError::ToBeEmptied
			| ConsoleError::CopyRuns => Self::Conflict(message),
			ConsoleError::Files { .. }
			| ConsoleError::NotKept { .. }
			| ConsoleError::NoSpace { .. }
			| ConsoleError::TooManyFiles
			| ConsoleError::Interrupted(_)
			| ConsoleError::State(_) => Self::Failed(message),
		}
	}
}

/// Delete the files that earlier runs could not finish deleting. The start of the server does not wait
/// for that: how many files there are is up to the consoles.
pub(super) async fn delete_leftovers(management: &Management) {
	let registry = management.consoles.registry.clone();
	let turn = registry.turn().await;
	let leftovers = tokio::task::spawn_blocking(move || {
		let _turn = turn;
		registry.leftovers()
	});
	for mut removed in leftovers.await.unwrap_or_default() {
		for left in removed.delete_inside() {
			management.tell_left(left);
		}
		removed.delete_in_background();
	}
	// What did not get its turn meanwhile tries again.
	management.look_at_consoles();
}

impl Management {
	pub(super) fn consoles_snapshot(&self) -> Result<ConsolesSnapshot, StateError> {
		let registry = &self.consoles.registry;
		let consoles = registry.list()?;
		if consoles.is_empty() {
			return Ok(ConsolesSnapshot::default());
		}
		let (clients, _) = self.clients.persistent_state().paired_credentials()?;
		let running = {
			let snapshot = self.session.borrow();
			// While its player chooses, a session is in no console, unless one is being started.
			let session = snapshot.session.as_ref();
			let session = session.filter(|session| !session.choosing_console || session.console.is_some());
			session.map(|session| session.console.clone())
		};
		let main_console = MainConsole {
			clients: clients
				.iter()
				.filter(|client| client.settings.has_main_console())
				.map(|client| console_client(client, None))
				.collect(),
			in_session: running.as_ref().is_some_and(Option::is_none),
			icon: self.clients.persistent_state().main_console_icon()?,
		};
		let session = running.flatten();
		let consoles = consoles
			.into_iter()
			.map(
				|ConsoleRecord {
				     id,
				     settings,
				     created_at,
				 }| Console {
					settings,
					created_at_ms: created_at.map(|seconds| seconds.saturating_mul(1000)),
					home: registry.home(&id).display().to_string(),
					sizes: self.consoles.sizes(&id),
					clients: clients
						.iter()
						.filter(|client| client.settings.is_assigned_to(&id))
						.map(|client| console_client(client, Some(&id)))
						.collect(),
					applications: registry
						.pinned()
						.iter()
						.filter(|pinned| pinned.console == id)
						.map(|pinned| pinned.application.clone())
						.collect(),
					in_session: session.as_ref().is_some_and(|session| session.id == id),
					id,
				},
			)
			.collect();
		Ok(ConsolesSnapshot {
			consoles,
			main_console: Some(main_console),
			shared_games_unavailable: self.consoles.sharing.lock().unwrap().unavailable.clone(),
			copy: self.consoles.copies.lock().unwrap().current(),
		})
	}

	/// Tell followers about the consoles if anything about them changed.
	pub(super) fn publish_consoles(&self) {
		let snapshot = match self.consoles_snapshot() {
			Ok(snapshot) => snapshot,
			Err(error) => {
				tracing::warn!(%error, "Cannot read the consoles");
				return;
			},
		};
		self.consoles.published.send_if_modified(|published| {
			let changed = *published != snapshot;
			if changed {
				self.hub.publish(EventKind::Consoles, json(&snapshot));
				// How a copy goes is nothing to look at the consoles for.
				let only_the_copy = published.consoles == snapshot.consoles
					&& published.main_console == snapshot.main_console
					&& published.shared_games_unavailable == snapshot.shared_games_unavailable;
				*published = snapshot;
				if !only_the_copy {
					self.look_at_consoles();
				}
			}
			changed
		});
	}

	/// Have the shared games of the consoles brought in step.
	fn look_at_consoles(&self) {
		if let Some(consoles) = self.sessions.consoles() {
			consoles.consoles_changed();
		}
	}

	/// The consoles. Sizes that are missing or old follow with a `consoles` event.
	pub(crate) fn op_consoles(&self) -> Result<ConsolesSnapshot, ManagementError> {
		let snapshot = self.consoles_snapshot().map_err(ConsoleError::from)?;
		let now = SystemTime::now();
		if snapshot
			.consoles
			.iter()
			.any(|console| self.consoles.needs_measuring(&console.id, now))
			|| self.consoles.sharing.lock().unwrap().is_due(Instant::now())
				&& snapshot
					.consoles
					.iter()
					.any(|console| consoles::has_shared_games(&console.settings))
		{
			self.consoles.measure.notify_one();
		}
		Ok(snapshot)
	}

	fn console(&self, id: &str) -> Result<Console, ManagementError> {
		let snapshot = self.consoles_snapshot().map_err(ConsoleError::from)?;
		let console = snapshot.consoles.into_iter().find(|console| console.id == id);
		console.ok_or_else(|| ConsoleError::Unknown(id.to_string()).into())
	}

	pub(crate) fn op_create_console(&self, new: NewConsole, actor: &str) -> Result<Console, ManagementError> {
		let created = self.consoles.registry.create(new)?;
		tracing::info!(actor, console = created.id, "Console created");
		self.publish_consoles();
		self.console(&created.id)
	}

	pub(crate) fn op_change_console(
		&self,
		id: &str,
		settings: ConsoleSettings,
		actor: &str,
	) -> Result<Console, ManagementError> {
		self.consoles.registry.change(id, settings)?;
		tracing::info!(actor, console = id, "Console changed");
		self.publish_consoles();
		self.console(id)
	}

	/// Assign the paired clients in `clients` to the console `id`, or with `@host` to the Main
	/// console, and take it from all others, from their next request on. One that has no console left
	/// has the Main console again.
	pub(crate) fn op_set_console_clients(
		&self,
		id: &str,
		clients: &[String],
		actor: &str,
	) -> Result<(), ManagementError> {
		let clients = clients
			.iter()
			.map(|client| super::ops::fingerprint(client))
			.collect::<Result<HashSet<_>, _>>()?;
		let changed = self
			.consoles
			.registry
			.set_clients(id, &clients)
			.map_err(|error| match error {
				ConsoleError::State(StateError::UnknownClient) => {
					ManagementError::NotFound("One of these clients is not paired.".into())
				},
				ConsoleError::State(StateError::Settings(error)) => ManagementError::Invalid(format!("{error}.")),
				error => error.into(),
			})?;
		tracing::info!(actor, console = id, ?clients, "Clients assigned to a console");
		if changed {
			// Which also tells about the consoles.
			self.clients.announce_settings();
		}
		Ok(())
	}

	pub(crate) fn op_builtin_icons(&self) -> Vec<BuiltinIcon> {
		consoles::builtin_icons()
	}

	/// The PNG of a console with this icon and color.
	pub(crate) async fn op_console_icon(
		&self,
		icon: String,
		color: Option<String>,
	) -> Result<Vec<u8>, ManagementError> {
		let registry = self.consoles.registry.clone();
		let picture = tokio::task::spawn_blocking(move || registry.picture_of(&icon, color.as_deref())).await;
		let missing = || ManagementError::NotFound("There is no such icon.".into());
		picture.ok().flatten().ok_or_else(missing)
	}

	/// Make an icon of the uploaded picture. Returns what [`ConsoleSettings::icon`] names it by. It is
	/// deleted after a while if no console gets it.
	pub(crate) async fn op_add_console_icon(
		&self,
		upload: impl AsRef<[u8]> + Send + 'static,
		actor: &str,
	) -> Result<String, ManagementError> {
		let _one_at_a_time = self.consoles.decoding.lock().await;
		let registry = self.consoles.registry.clone();
		let icon = tokio::task::spawn_blocking(move || registry.add_picture(upload.as_ref()))
			.await
			.map_err(|error| ManagementError::Failed(format!("The picture could not be read: {error}.")))?
			.map_err(|error| match error {
				IconError::Storage(_) => ManagementError::Failed(error.to_string()),
				error => {
					tracing::debug!(?error, "Refusing an uploaded picture");
					ManagementError::Invalid(error.to_string())
				},
			})?;
		tracing::info!(actor, icon, "Icon for a console uploaded");
		Ok(icon)
	}

	/// Set the icon of the Main console, which has no other settings.
	pub(crate) fn op_set_main_console_icon(&self, icon: Option<String>, actor: &str) -> Result<(), ManagementError> {
		if self.consoles.registry.set_main_icon(icon)? {
			tracing::info!(actor, "Icon of the Main console changed");
			self.publish_consoles();
		}
		Ok(())
	}

	/// Keep launches and everything else that changes a console's files out until the result is
	/// gone, if no session runs in the console.
	///
	/// The turn comes first: whoever has it may take a while, and nobody may wait for it with the
	/// authorization gate, which every request of a client needs. A launch does it the other way
	/// round, so the gate is asked for only for a moment.
	async fn console_at_rest(&self, id: &str) -> Result<AtRest, ManagementError> {
		let in_session = || ManagementError::Conflict("A session runs in this console. End it first.".into());
		let runs_here = async || {
			let session = self.sessions.get_session_context().await;
			session.map(|session| session.application.profile.as_deref() == Some(id))
		};
		if runs_here().await == Some(true) {
			return Err(in_session());
		}
		let turn = tokio::time::timeout(TURN_PATIENCE, self.consoles.registry.turn())
			.await
			.map_err(|_| {
				ManagementError::Conflict("The games of a console are being prepared. Try again in a moment.".into())
			})?;
		let gate = tokio::time::timeout(GATE_PATIENCE, self.clients.authorization_gate.clone().write_owned())
			.await
			.map_err(|_| {
				ManagementError::Conflict("A session is starting or stopping. Try again in a moment.".into())
			})?;
		if self.consoles.registry.is_copied(id) {
			return Err(ConsoleError::BeingCopied.into());
		}
		match runs_here().await {
			Some(true) => Err(in_session()),
			// Its application may still be writing.
			None if !self.sessions.is_idle() => Err(ManagementError::Conflict(
				"A session is still stopping. Try again in a moment.".into(),
			)),
			_ => Ok(AtRest {
				_gate: gate,
				_turn: turn,
			}),
		}
	}

	/// Empty a console's home folder, and with `remove_games` also what it installed and
	/// changed in shared games.
	pub(crate) async fn op_reset_console(
		&self,
		id: &str,
		remove_games: bool,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.console_at_rest(id).await?;
		let registry = self.consoles.registry.clone();
		let work = move |id: &str| registry.reset(id, remove_games);
		let left = self.remove_files(id, at_rest, work).await?;
		tracing::info!(actor, console = id, remove_games, "Console reset");
		self.answer(left)
	}

	/// Delete a console with its files. `clear_clients` also takes it from the clients that are assigned
	/// to it, and one without another then has the Main console; without, they are a conflict.
	pub(crate) async fn op_delete_console(
		&self,
		id: &str,
		clear_clients: bool,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.console_at_rest(id).await?;
		let registry = self.consoles.registry.clone();
		let forget_play = self.history.forgetting();
		let work = move |id: &str| {
			let removed = registry.remove(id, clear_clients)?;
			forget_play(id);
			Ok(removed)
		};
		let left = self.remove_files(id, at_rest, work).await?;
		tracing::info!(actor, console = id, "Console deleted");
		self.clients.announce_settings();
		self.answer(left)
	}

	/// Run `work`, and delete what it moved out of the way. Both finish also if nobody waits for
	/// the answer any more. Nobody else waits for what has to be deleted before it. Returns what is
	/// left, in sentences.
	async fn remove_files(
		&self,
		id: &str,
		at_rest: AtRest,
		work: impl FnOnce(&str) -> Result<crate::consoles::Removed, ConsoleError> + Send + 'static,
	) -> Result<Vec<String>, ManagementError> {
		let console = id.to_string();
		let left = tokio::task::spawn_blocking(move || {
			let mut removed = work(&console)?;
			drop(at_rest);
			let left = removed.delete_inside();
			removed.delete_in_background();
			Ok::<_, ConsoleError>(left)
		})
		.await
		.map_err(|error| ManagementError::Failed(format!("The operation was interrupted: {error}.")))??;
		self.consoles.sizes.lock().unwrap().remove(id);
		self.publish_consoles();
		// A console that was reset has no shared games until the next sync.
		self.look_at_consoles();
		Ok(left)
	}

	/// The answer to an operation that is done, with what is `left`. That is an error, so that whoever
	/// asked reads it.
	fn answer(&self, left: Vec<String>) -> Result<(), ManagementError> {
		if left.is_empty() {
			return Ok(());
		}
		let message = format!("This is done, but: {}", left.join(" "));
		left.into_iter().for_each(|left| self.tell_left(left));
		Err(ManagementError::Failed(message))
	}

	/// Tell about files of a console that should be gone.
	fn tell_left(&self, message: String) {
		tracing::warn!("{message}");
		self.publish_event(ServerEvent {
			level: "warning".into(),
			code: "console_files_left".into(),
			message,
			at_ms: unix_millis(SystemTime::now()),
			hint: None,
		});
	}

	/// Begin to copy a console as `new` says. [`ConsolesSnapshot::copy`] tells how it goes.
	pub(crate) async fn op_copy_console(
		&self,
		id: &str,
		new: NewConsoleCopy,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.console_at_rest(id).await?;
		let reset = new.reset;
		let copy = self.consoles.registry.begin_copy(id, new)?;
		drop(at_rest);
		tracing::info!(actor, console = id, reset, "Copying a console");
		*self.consoles.copies.lock().unwrap() = Copies {
			running: Some(copy.state()),
			next: Some(copy),
			last: None,
		};
		self.consoles.copy.notify_one();
		self.publish_consoles();
		Ok(())
	}

	/// Stop the copy that runs. Without one, forget how the last one ended.
	pub(crate) fn op_cancel_console_copy(&self, actor: &str) {
		{
			let mut copies = self.consoles.copies.lock().unwrap();
			match &copies.running {
				Some(copy) => {
					tracing::info!(actor, console = copy.source, "Stopping the copy of a console");
					copy.cancel();
				},
				None => copies.last = None,
			}
		}
		self.publish_consoles();
	}

	/// How long the consoles were played, from the session history.
	pub(crate) async fn op_play_times(&self) -> Result<PlayTimesSnapshot, ManagementError> {
		let consoles = self.consoles.registry.list().map_err(ConsoleError::from)?;
		let created_at_ms = |seconds: Option<u64>| seconds.map_or(0, |seconds| seconds.saturating_mul(1000));
		self.history
			.play_times(
				consoles
					.into_iter()
					.map(|console| (console.id, created_at_ms(console.created_at))),
			)
			.await
	}

	/// The games that consoles can share: the ones installed in the shared Steam libraries.
	pub(crate) async fn op_shared_games(&self) -> SharedGamesSnapshot {
		let config = self.running_config.consoles.clone();
		let games = tokio::task::spawn_blocking(move || consoles::shared_games(&config)).await;
		SharedGamesSnapshot {
			games: games.unwrap_or_default(),
		}
	}
}

/// Measure the consoles when asked to, one at a time and only while no session runs: reading
/// the attributes of all files of a home would disturb a game.
pub(super) async fn follow_consoles(management: &Management) {
	loop {
		management.consoles.measure.notified().await;
		let Ok(consoles) = management.consoles.registry.list() else {
			continue;
		};
		let is_due = management.consoles.sharing.lock().unwrap().is_due(Instant::now());
		if is_due
			&& consoles
				.iter()
				.any(|console| consoles::has_shared_games(&console.settings))
		{
			let registry = management.consoles.registry.clone();
			let tried = tokio::task::spawn_blocking(move || registry.try_layers()).await;
			if let Ok(tried) = tried {
				*management.consoles.sharing.lock().unwrap() = Sharing {
					tried_at: Some(Instant::now()),
					unavailable: tried.err(),
				};
			}
		}
		for ConsoleRecord { id, .. } in consoles {
			if !management.consoles.needs_measuring(&id, SystemTime::now()) {
				continue;
			}
			let measured = tokio::task::spawn_blocking({
				let (registry, sessions) = (management.consoles.registry.clone(), management.sessions.clone());
				let (shutdown, id) = (management.shutdown.clone(), id.clone());
				move || {
					let cancelled = || !sessions.is_idle() || shutdown.is_shutdown_triggered();
					registry
						.measure(&id, &cancelled)
						.zip(registry.copy_space(&id, &cancelled))
				}
			})
			.await;
			let Ok(Some(((home_bytes, games_bytes), copy_bytes))) = measured else {
				break;
			};
			let sizes = ConsoleSizes {
				home_bytes,
				games_bytes,
				copy_bytes,
				measured_at_ms: unix_millis(SystemTime::now()),
			};
			management.consoles.sizes.lock().unwrap().insert(id, sizes);
			management.publish_consoles();
		}
		management.publish_consoles();
	}
}

/// Run the copies that [`Management::op_copy_console`] began, one at a time.
pub(super) async fn follow_copies(management: &Management) {
	loop {
		management.consoles.copy.notified().await;
		let Some(copy) = management.consoles.copies.lock().unwrap().next.take() else {
			continue;
		};
		let state = copy.state();
		let mut running = tokio::task::spawn_blocking({
			let (sessions, shutdown, state) = (management.sessions.clone(), management.shutdown.clone(), state.clone());
			move || {
				copy.run(&|| {
					if shutdown.is_shutdown_triggered() {
						state.cancel();
					}
					!sessions.is_idle()
				})
			}
		});
		let ended = loop {
			tokio::select! {
				ended = &mut running => break ended,
				() = tokio::time::sleep(COPY_STEP) => management.publish_consoles(),
			}
		};
		let result = match ended {
			Ok((result, removed)) => {
				removed.delete_in_background();
				result
			},
			Err(error) => Err(NotCopied::Failed(ConsoleError::Interrupted(error.to_string()))),
		};
		match &result {
			Ok(copied) => tracing::info!(
				console = state.source,
				copy = copied.id,
				left_out = copied.left_out.entries,
				games_left_out = copied.left_out.games,
				"Console copied"
			),
			Err(error) => tracing::warn!(console = state.source, "No copy of the console: {error}"),
		}
		management.consoles.copies.lock().unwrap().end(&state, result);
		management.publish_consoles();
		// Nobody kept its games in step meanwhile.
		management.look_at_consoles();
	}
}

/// Tell about the consoles that were emptied after their use.
pub(super) async fn follow_emptied(management: &Management) {
	let Some(consoles) = management.sessions.consoles() else {
		return;
	};
	loop {
		for Emptied { console, name, failure } in consoles.emptied().await {
			management.consoles.sizes.lock().unwrap().remove(&console);
			let (level, code, message) = match &failure {
				None => (
					"info",
					"console_emptied",
					format!("The console \"{name}\" was emptied after its use."),
				),
				Some(failure) => (
					"error",
					"console_not_emptied",
					format!(
						"The console \"{name}\" could not be emptied after its use: {}",
						failure.reason
					),
				),
			};
			management.publish_event(ServerEvent {
				level: level.into(),
				code: code.into(),
				message,
				at_ms: unix_millis(SystemTime::now()),
				hint: failure.map(|failure| failure.hint),
			});
		}
		management.publish_consoles();
	}
}

#[cfg(test)]
impl Management {
	pub(super) async fn turn_of_consoles(&self) -> crate::consoles::Turn {
		self.consoles.registry.turn().await
	}

	/// As if the last attempt to share games were long ago.
	pub(super) fn sharing_was_tried_long_ago(&self) {
		self.consoles.sharing.lock().unwrap().tried_at = Some(Instant::now() - SHARING_AGE);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sharing_is_tried_again_only_after_a_failure_and_a_while() {
		let now = Instant::now();
		let mut sharing = Sharing::default();
		assert!(sharing.is_due(now));
		sharing.tried_at = Some(now);
		assert!(!sharing.is_due(now + 100 * SHARING_AGE), "it worked");
		sharing.unavailable = Some("no".into());
		assert!(!sharing.is_due(now + SHARING_AGE / 2));
		assert!(sharing.is_due(now + SHARING_AGE));
	}
	use moonshine_management::dto::{ConsoleView, SharedGames};

	/// The web interface's tests read these documents from a file, which must be what the
	/// server sends.
	#[test]
	fn the_ui_fixture_is_a_valid_document() {
		let text = include_str!("../../../web/src/api/consoles.fixture.json");
		let snapshot: ConsolesSnapshot = serde_json::from_str(text).unwrap();
		let value: serde_json::Value = serde_json::from_str(text).unwrap();
		assert_eq!(
			serde_json::to_value(&snapshot).unwrap(),
			value,
			"names every field, and no other"
		);
		let settings: Vec<_> = snapshot.consoles.iter().map(|console| &console.settings).collect();
		assert_eq!(
			(settings[0].view, &settings[0].shared_games),
			(ConsoleView::Short, &SharedGames::All)
		);
		assert!(
			settings
				.iter()
				.any(|settings| matches!(settings.shared_games, SharedGames::Only(_)))
		);
		for settings in settings {
			assert_eq!(crate::consoles::checked(settings.clone()).as_ref(), Ok(settings));
		}
	}
}
