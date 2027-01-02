//! Profiles over the management interface: the `ProfilesSnapshot` document and the operations,
//! which keep out of a running session's way.
//!
//! Resetting and deleting hold the authorization gate, so that no launch, by a client or in the
//! browser, falls between the check for a session and the moment the profile's files are out of
//! the way. The files
//! themselves are deleted afterwards, by a thread that nobody waits for: what a restart
//! interrupts goes at the next start.
//!
//! Sizes are measured by [`follow_profiles`], only on request and only while no session runs.
//!
//! A copy takes long, so it holds neither: it only reads the profile, and gives way to whoever
//! needs it (see `profiles/copy.rs`). [`follow_copies`] runs it and tells how it goes.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use moonshine_management::ManagementError;
use moonshine_management::dto::{
	BuiltinIcon, MainProfile, NewProfile, NewProfileCopy, PlayTimesSnapshot, Profile, ProfileClient, ProfileCopy,
	ProfileCopyState, ProfileSettings, ProfileSizes, ProfilesSnapshot, ServerEvent, SharedGamesSnapshot,
};
use tokio::sync::{Mutex as TaskMutex, Notify, OwnedRwLockWriteGuard, watch};

use super::Management;
use super::hub::EventKind;
use super::observers::json;
use super::telemetry::unix_millis;
use crate::profiles::{
	self, Copied, Copy, Copying, Emptied, IconError, LeftOut, NotCopied, ProfileError, ProfileRecord, Profiles,
};
use crate::state::{PairedCredential, StateError};

/// Older sizes are measured again when somebody asks for the profiles.
const SIZES_AGE: Duration = Duration::from_secs(10 * 60);

/// How soon an attempt to share games that failed is repeated when somebody asks for the profiles.
const SHARING_AGE: Duration = Duration::from_secs(30);

/// Whether this PC can give profiles the shared games, as it was last tried.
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

/// How long a reset or delete waits for a sync of a profile, which gives way where it can.
const TURN_PATIENCE: Duration = Duration::from_secs(20);
/// How long it then waits for the requests of clients. They wait, too, meanwhile.
pub(super) const GATE_PATIENCE: Duration = Duration::from_secs(2);

/// How often followers hear how a copy goes.
const COPY_STEP: Duration = Duration::from_secs(1);

/// What is known about copies of profiles.
#[derive(Default)]
struct Copies {
	/// For [`follow_copies`].
	next: Option<Copy>,
	running: Option<Arc<Copying>>,
	/// How the last one ended.
	last: Option<ProfileCopy>,
}

impl Copies {
	fn current(&self) -> Option<ProfileCopy> {
		let Some(copy) = &self.running else {
			return self.last.clone();
		};
		let state = if copy.waits() {
			ProfileCopyState::Waiting
		} else {
			ProfileCopyState::Copying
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
			}) => Some(ProfileCopy {
				id: Some(id),
				left_out: entries,
				games_left_out: games,
				..document(copy, ProfileCopyState::Finished)
			}),
			Err(NotCopied::Cancelled) => None,
			Err(error) => Some(ProfileCopy {
				error: Some(error.to_string()),
				..document(copy, ProfileCopyState::Failed)
			}),
		};
	}
}

/// `client` in the list of the profile `id`, or without one in the list of the Main profile.
fn profile_client(client: &PairedCredential, id: Option<&str>) -> ProfileClient {
	ProfileClient {
		fingerprint: client.fingerprint.clone(),
		label: client.label.clone(),
		current: client.settings.profile.as_deref() == id,
		by_default: client.settings.profile_choices.is_empty(),
	}
}

fn document(copy: &Copying, state: ProfileCopyState) -> ProfileCopy {
	let (done_bytes, total_bytes) = copy.progress();
	ProfileCopy {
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

/// While it exists, nothing starts in a profile and nothing changes its files.
struct AtRest {
	_gate: OwnedRwLockWriteGuard<()>,
	_turn: crate::profiles::Turn,
}

/// The profiles and what the management interface remembers about them.
pub(super) struct ProfileManagement {
	pub(super) registry: Profiles,
	sizes: Mutex<HashMap<String, ProfileSizes>>,
	/// Whether this PC can give profiles the shared games.
	sharing: Mutex<Sharing>,
	/// Wakes [`follow_profiles`].
	measure: Notify,
	copies: Mutex<Copies>,
	/// Wakes [`follow_copies`].
	copy: Notify,
	/// Held while an uploaded picture is decoded, which takes memory: one at a time.
	decoding: TaskMutex<()>,
	/// What was last published.
	published: watch::Sender<ProfilesSnapshot>,
}

impl ProfileManagement {
	pub(super) fn new(registry: Profiles) -> Self {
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

	/// Whether something is in the profile, or nobody has looked yet.
	pub(super) fn may_have_files(&self, id: &str) -> bool {
		self.sizes(id)
			.is_none_or(|sizes| sizes.home_bytes > 0 || sizes.games_bytes > 0)
	}

	fn sizes(&self, id: &str) -> Option<ProfileSizes> {
		self.sizes.lock().unwrap().get(id).copied()
	}

	fn needs_measuring(&self, id: &str, now: SystemTime) -> bool {
		self.sizes(id).is_none_or(|sizes| {
			let age = unix_millis(now).saturating_sub(sizes.measured_at_ms);
			u128::from(age) > SIZES_AGE.as_millis()
		})
	}
}

impl From<ProfileError> for ManagementError {
	fn from(error: ProfileError) -> Self {
		let message = error.to_string();
		match error {
			ProfileError::Invalid(_) => Self::Invalid(message),
			ProfileError::Unknown(_) => Self::NotFound(message),
			ProfileError::NameTaken(_)
			| ProfileError::UsedByClients(_)
			| ProfileError::UsedByConfiguration(_)
			| ProfileError::Linked(_)
			| ProfileError::CopiedLink(_)
			| ProfileError::GamesUnknown { .. }
			| ProfileError::BeingCopied
			| ProfileError::ToBeEmptied
			| ProfileError::CopyRuns => Self::Conflict(message),
			ProfileError::Files { .. }
			| ProfileError::NotKept { .. }
			| ProfileError::NoSpace { .. }
			| ProfileError::TooManyFiles
			| ProfileError::Interrupted(_)
			| ProfileError::State(_) => Self::Failed(message),
		}
	}
}

/// Delete the files that earlier runs could not finish deleting. The start of the server does not wait
/// for that: how many files there are is up to the profiles.
pub(super) async fn delete_leftovers(management: &Management) {
	let registry = management.profiles.registry.clone();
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
	management.look_at_profiles();
}

impl Management {
	pub(super) fn profiles_snapshot(&self) -> Result<ProfilesSnapshot, StateError> {
		let registry = &self.profiles.registry;
		let profiles = registry.list()?;
		if profiles.is_empty() {
			return Ok(ProfilesSnapshot::default());
		}
		let (clients, _) = self.clients.persistent_state().paired_credentials()?;
		let running = {
			let snapshot = self.session.borrow();
			// While its player chooses, a session is in no profile, unless one is being started.
			let session = snapshot.session.as_ref();
			let session = session.filter(|session| !session.choosing_profile || session.profile.is_some());
			session.map(|session| session.profile.clone())
		};
		let main_profile = MainProfile {
			clients: clients
				.iter()
				.filter(|client| client.settings.has_main_profile())
				.map(|client| profile_client(client, None))
				.collect(),
			in_session: running.as_ref().is_some_and(Option::is_none),
			icon: self.clients.persistent_state().main_profile_icon()?,
			has_pin: registry.has_pin(None),
		};
		let session = running.flatten();
		let profiles = profiles
			.into_iter()
			.map(
				|ProfileRecord {
				     id,
				     settings,
				     created_at,
				 }| Profile {
					settings,
					created_at_ms: created_at.map(|seconds| seconds.saturating_mul(1000)),
					home: registry.home(&id).display().to_string(),
					sizes: self.profiles.sizes(&id),
					clients: clients
						.iter()
						.filter(|client| client.settings.is_assigned_to(&id))
						.map(|client| profile_client(client, Some(&id)))
						.collect(),
					applications: registry
						.pinned()
						.iter()
						.filter(|pinned| pinned.profile == id)
						.map(|pinned| pinned.application.clone())
						.collect(),
					in_session: session.as_ref().is_some_and(|session| session.id == id),
					has_pin: registry.has_pin(Some(&id)),
					id,
				},
			)
			.collect();
		Ok(ProfilesSnapshot {
			profiles,
			main_profile: Some(main_profile),
			shared_games_unavailable: self.profiles.sharing.lock().unwrap().unavailable.clone(),
			copy: self.profiles.copies.lock().unwrap().current(),
		})
	}

	/// Tell followers about the profiles if anything about them changed.
	pub(super) fn publish_profiles(&self) {
		let snapshot = match self.profiles_snapshot() {
			Ok(snapshot) => snapshot,
			Err(error) => {
				tracing::warn!(%error, "Cannot read the profiles");
				return;
			},
		};
		self.profiles.published.send_if_modified(|published| {
			let changed = *published != snapshot;
			if changed {
				self.hub.publish(EventKind::Profiles, json(&snapshot));
				// How a copy goes is nothing to look at the profiles for.
				let only_the_copy = published.profiles == snapshot.profiles
					&& published.main_profile == snapshot.main_profile
					&& published.shared_games_unavailable == snapshot.shared_games_unavailable;
				*published = snapshot;
				if !only_the_copy {
					self.look_at_profiles();
				}
			}
			changed
		});
	}

	/// Have the shared games of the profiles brought in step.
	fn look_at_profiles(&self) {
		if let Some(profiles) = self.sessions.profiles() {
			profiles.profiles_changed();
		}
	}

	/// The profiles. Sizes that are missing or old follow with a `profiles` event.
	pub(crate) fn op_profiles(&self) -> Result<ProfilesSnapshot, ManagementError> {
		let snapshot = self.profiles_snapshot().map_err(ProfileError::from)?;
		let now = SystemTime::now();
		if snapshot
			.profiles
			.iter()
			.any(|profile| self.profiles.needs_measuring(&profile.id, now))
			|| self.profiles.sharing.lock().unwrap().is_due(Instant::now())
				&& snapshot
					.profiles
					.iter()
					.any(|profile| profiles::has_shared_games(&profile.settings))
		{
			self.profiles.measure.notify_one();
		}
		Ok(snapshot)
	}

	fn profile(&self, id: &str) -> Result<Profile, ManagementError> {
		let snapshot = self.profiles_snapshot().map_err(ProfileError::from)?;
		let profile = snapshot.profiles.into_iter().find(|profile| profile.id == id);
		profile.ok_or_else(|| ProfileError::Unknown(id.to_string()).into())
	}

	pub(crate) fn op_create_profile(&self, new: NewProfile, actor: &str) -> Result<Profile, ManagementError> {
		let created = self.profiles.registry.create(new)?;
		tracing::info!(actor, profile = created.id, "Profile created");
		self.publish_profiles();
		self.profile(&created.id)
	}

	pub(crate) fn op_change_profile(
		&self,
		id: &str,
		settings: ProfileSettings,
		actor: &str,
	) -> Result<Profile, ManagementError> {
		self.profiles.registry.change(id, settings)?;
		tracing::info!(actor, profile = id, "Profile changed");
		self.publish_profiles();
		self.profile(id)
	}

	/// Assign the paired clients in `clients` to the profile `id`, or with `@host` to the Main
	/// profile, and take it from all others, from their next request on. One that has no profile left
	/// has the Main profile again.
	pub(crate) fn op_set_profile_clients(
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
			.profiles
			.registry
			.set_clients(id, &clients)
			.map_err(|error| match error {
				ProfileError::State(StateError::UnknownClient) => {
					ManagementError::NotFound("One of these clients is not paired.".into())
				},
				ProfileError::State(StateError::Settings(error)) => ManagementError::Invalid(format!("{error}.")),
				error => error.into(),
			})?;
		tracing::info!(actor, profile = id, ?clients, "Clients assigned to a profile");
		if changed {
			// Which also tells about the profiles.
			self.clients.announce_settings();
		}
		Ok(())
	}

	pub(crate) fn op_builtin_icons(&self) -> Vec<BuiltinIcon> {
		profiles::builtin_icons()
	}

	/// The PNG of a profile with this icon and color.
	pub(crate) async fn op_profile_icon(
		&self,
		icon: String,
		color: Option<String>,
	) -> Result<Vec<u8>, ManagementError> {
		let registry = self.profiles.registry.clone();
		let picture = tokio::task::spawn_blocking(move || registry.picture_of(&icon, color.as_deref())).await;
		let missing = || ManagementError::NotFound("There is no such icon.".into());
		picture.ok().flatten().ok_or_else(missing)
	}

	/// Make an icon of the uploaded picture. Returns what [`ProfileSettings::icon`] names it by. It is
	/// deleted after a while if no profile gets it.
	pub(crate) async fn op_add_profile_icon(
		&self,
		upload: impl AsRef<[u8]> + Send + 'static,
		actor: &str,
	) -> Result<String, ManagementError> {
		let _one_at_a_time = self.profiles.decoding.lock().await;
		let registry = self.profiles.registry.clone();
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
		tracing::info!(actor, icon, "Icon for a profile uploaded");
		Ok(icon)
	}

	/// Set the icon of the Main profile, which has no other settings.
	pub(crate) fn op_set_main_profile_icon(&self, icon: Option<String>, actor: &str) -> Result<(), ManagementError> {
		if self.profiles.registry.set_main_icon(icon)? {
			tracing::info!(actor, "Icon of the Main profile changed");
			self.publish_profiles();
		}
		Ok(())
	}

	/// Give the profile `id`, or the Main profile with [`HOST_PROFILE`], the PIN `pin` of four digits,
	/// or none. The player types it in the stream before something starts there. A session that runs
	/// is not asked again.
	pub(crate) async fn op_set_profile_pin(
		&self,
		id: &str,
		pin: Option<&str>,
		actor: &str,
	) -> Result<(), ManagementError> {
		let pin = match pin {
			Some(text) => {
				let wrong = || ManagementError::Invalid("A PIN is four digits, 0 to 9.".into());
				Some(profiles::pin::Pin::parse(text).ok_or_else(wrong)?)
			},
			None => None,
		};
		let stored = match pin {
			// It takes a moment on purpose.
			Some(pin) => Some(
				tokio::task::spawn_blocking(move || profiles::pin::stored(pin))
					.await
					.map_err(|error| ManagementError::Failed(format!("Storing the PIN failed: {error}")))?
					.map_err(|error| ManagementError::Failed(error.to_string()))?,
			),
			None => None,
		};
		let (set, profile) = (
			stored.is_some(),
			(id != moonshine_management::dto::HOST_PROFILE).then_some(id),
		);
		if self.profiles.registry.set_pin(profile, stored)? || set {
			tracing::info!(actor, profile = id, set, "PIN of a profile changed");
			self.publish_profiles();
		}
		Ok(())
	}

	/// Keep launches and everything else that changes a profile's files out until the result is
	/// gone, if no session runs in the profile.
	///
	/// The turn comes first: whoever has it may take a while, and nobody may wait for it with the
	/// authorization gate, which every request of a client needs. A launch does it the other way
	/// round, so the gate is asked for only for a moment.
	async fn profile_at_rest(&self, id: &str) -> Result<AtRest, ManagementError> {
		let in_session = || ManagementError::Conflict("A session runs in this profile. End it first.".into());
		let runs_here = async || {
			let session = self.sessions.get_session_context().await;
			session.map(|session| session.application.profile.as_deref() == Some(id))
		};
		if runs_here().await == Some(true) {
			return Err(in_session());
		}
		let turn = tokio::time::timeout(TURN_PATIENCE, self.profiles.registry.turn())
			.await
			.map_err(|_| {
				ManagementError::Conflict("The games of a profile are being prepared. Try again in a moment.".into())
			})?;
		let gate = tokio::time::timeout(GATE_PATIENCE, self.clients.authorization_gate.clone().write_owned())
			.await
			.map_err(|_| {
				ManagementError::Conflict("A session is starting or stopping. Try again in a moment.".into())
			})?;
		if self.profiles.registry.is_copied(id) {
			return Err(ProfileError::BeingCopied.into());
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

	/// Empty a profile's home folder, and with `remove_games` also what it installed and
	/// changed in shared games.
	pub(crate) async fn op_reset_profile(
		&self,
		id: &str,
		remove_games: bool,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.profile_at_rest(id).await?;
		let registry = self.profiles.registry.clone();
		let work = move |id: &str| registry.reset(id, remove_games);
		let left = self.remove_files(id, at_rest, work).await?;
		tracing::info!(actor, profile = id, remove_games, "Profile reset");
		self.answer(left)
	}

	/// Delete a profile with its files. `clear_clients` also takes it from the clients that are assigned
	/// to it, and one without another then has the Main profile; without, they are a conflict.
	pub(crate) async fn op_delete_profile(
		&self,
		id: &str,
		clear_clients: bool,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.profile_at_rest(id).await?;
		let registry = self.profiles.registry.clone();
		let forget_play = self.history.forgetting();
		let work = move |id: &str| {
			let removed = registry.remove(id, clear_clients)?;
			forget_play(id);
			Ok(removed)
		};
		let left = self.remove_files(id, at_rest, work).await?;
		tracing::info!(actor, profile = id, "Profile deleted");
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
		work: impl FnOnce(&str) -> Result<crate::profiles::Removed, ProfileError> + Send + 'static,
	) -> Result<Vec<String>, ManagementError> {
		let profile = id.to_string();
		let left = tokio::task::spawn_blocking(move || {
			let mut removed = work(&profile)?;
			drop(at_rest);
			let left = removed.delete_inside();
			removed.delete_in_background();
			Ok::<_, ProfileError>(left)
		})
		.await
		.map_err(|error| ManagementError::Failed(format!("The operation was interrupted: {error}.")))??;
		self.profiles.sizes.lock().unwrap().remove(id);
		self.publish_profiles();
		// A profile that was reset has no shared games until the next sync.
		self.look_at_profiles();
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

	/// Tell about files of a profile that should be gone.
	fn tell_left(&self, message: String) {
		tracing::warn!("{message}");
		self.publish_event(ServerEvent {
			level: "warning".into(),
			code: "profile_files_left".into(),
			message,
			at_ms: unix_millis(SystemTime::now()),
			hint: None,
		});
	}

	/// Begin to copy a profile as `new` says. [`ProfilesSnapshot::copy`] tells how it goes.
	pub(crate) async fn op_copy_profile(
		&self,
		id: &str,
		new: NewProfileCopy,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.profile_at_rest(id).await?;
		let reset = new.reset;
		let copy = self.profiles.registry.begin_copy(id, new)?;
		drop(at_rest);
		tracing::info!(actor, profile = id, reset, "Copying a profile");
		*self.profiles.copies.lock().unwrap() = Copies {
			running: Some(copy.state()),
			next: Some(copy),
			last: None,
		};
		self.profiles.copy.notify_one();
		self.publish_profiles();
		Ok(())
	}

	/// Stop the copy that runs. Without one, forget how the last one ended.
	pub(crate) fn op_cancel_profile_copy(&self, actor: &str) {
		{
			let mut copies = self.profiles.copies.lock().unwrap();
			match &copies.running {
				Some(copy) => {
					tracing::info!(actor, profile = copy.source, "Stopping the copy of a profile");
					copy.cancel();
				},
				None => copies.last = None,
			}
		}
		self.publish_profiles();
	}

	/// How long the profiles were played, from the session history.
	pub(crate) async fn op_play_times(&self) -> Result<PlayTimesSnapshot, ManagementError> {
		let profiles = self.profiles.registry.list().map_err(ProfileError::from)?;
		let created_at_ms = |seconds: Option<u64>| seconds.map_or(0, |seconds| seconds.saturating_mul(1000));
		self.history
			.play_times(
				profiles
					.into_iter()
					.map(|profile| (profile.id, created_at_ms(profile.created_at))),
			)
			.await
	}

	/// The games that profiles can share: the ones installed in the shared Steam libraries.
	pub(crate) async fn op_shared_games(&self) -> SharedGamesSnapshot {
		let config = self.running_config.profiles.clone();
		let games = tokio::task::spawn_blocking(move || profiles::shared_games(&config)).await;
		SharedGamesSnapshot {
			games: games.unwrap_or_default(),
		}
	}
}

/// Measure the profiles when asked to, one at a time and only while no session runs: reading
/// the attributes of all files of a home would disturb a game.
pub(super) async fn follow_profiles(management: &Management) {
	loop {
		management.profiles.measure.notified().await;
		let Ok(profiles) = management.profiles.registry.list() else {
			continue;
		};
		let is_due = management.profiles.sharing.lock().unwrap().is_due(Instant::now());
		if is_due
			&& profiles
				.iter()
				.any(|profile| profiles::has_shared_games(&profile.settings))
		{
			let registry = management.profiles.registry.clone();
			let tried = tokio::task::spawn_blocking(move || registry.try_layers()).await;
			if let Ok(tried) = tried {
				*management.profiles.sharing.lock().unwrap() = Sharing {
					tried_at: Some(Instant::now()),
					unavailable: tried.err(),
				};
			}
		}
		for ProfileRecord { id, .. } in profiles {
			if !management.profiles.needs_measuring(&id, SystemTime::now()) {
				continue;
			}
			let measured = tokio::task::spawn_blocking({
				let (registry, sessions) = (management.profiles.registry.clone(), management.sessions.clone());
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
			let sizes = ProfileSizes {
				home_bytes,
				games_bytes,
				copy_bytes,
				measured_at_ms: unix_millis(SystemTime::now()),
			};
			management.profiles.sizes.lock().unwrap().insert(id, sizes);
			management.publish_profiles();
		}
		management.publish_profiles();
	}
}

/// Run the copies that [`Management::op_copy_profile`] began, one at a time.
pub(super) async fn follow_copies(management: &Management) {
	loop {
		management.profiles.copy.notified().await;
		let Some(copy) = management.profiles.copies.lock().unwrap().next.take() else {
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
				() = tokio::time::sleep(COPY_STEP) => management.publish_profiles(),
			}
		};
		let result = match ended {
			Ok((result, removed)) => {
				removed.delete_in_background();
				result
			},
			Err(error) => Err(NotCopied::Failed(ProfileError::Interrupted(error.to_string()))),
		};
		match &result {
			Ok(copied) => tracing::info!(
				profile = state.source,
				copy = copied.id,
				left_out = copied.left_out.entries,
				games_left_out = copied.left_out.games,
				"Profile copied"
			),
			Err(error) => tracing::warn!(profile = state.source, "No copy of the profile: {error}"),
		}
		management.profiles.copies.lock().unwrap().end(&state, result);
		management.publish_profiles();
		// Nobody kept its games in step meanwhile.
		management.look_at_profiles();
	}
}

/// Tell about the profiles that were emptied after their use.
pub(super) async fn follow_emptied(management: &Management) {
	let Some(profiles) = management.sessions.profiles() else {
		return;
	};
	loop {
		for Emptied { profile, name, failure } in profiles.emptied().await {
			management.profiles.sizes.lock().unwrap().remove(&profile);
			let (level, code, message) = match &failure {
				None => (
					"info",
					"profile_emptied",
					format!("The profile \"{name}\" was emptied after its use."),
				),
				Some(failure) => (
					"error",
					"profile_not_emptied",
					format!(
						"The profile \"{name}\" could not be emptied after its use: {}",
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
		management.publish_profiles();
	}
}

#[cfg(test)]
impl Management {
	pub(super) async fn turn_of_profiles(&self) -> crate::profiles::Turn {
		self.profiles.registry.turn().await
	}

	/// As if the last attempt to share games were long ago.
	pub(super) fn sharing_was_tried_long_ago(&self) {
		self.profiles.sharing.lock().unwrap().tried_at = Some(Instant::now() - SHARING_AGE);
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
	use moonshine_management::dto::{ProfileView, SharedGames};

	/// The web interface's tests read these documents from a file, which must be what the
	/// server sends.
	#[test]
	fn the_ui_fixture_is_a_valid_document() {
		let text = include_str!("../../../web/src/api/profiles.fixture.json");
		let snapshot: ProfilesSnapshot = serde_json::from_str(text).unwrap();
		let value: serde_json::Value = serde_json::from_str(text).unwrap();
		assert_eq!(
			serde_json::to_value(&snapshot).unwrap(),
			value,
			"names every field, and no other"
		);
		let settings: Vec<_> = snapshot.profiles.iter().map(|profile| &profile.settings).collect();
		assert_eq!(
			(settings[0].view, &settings[0].shared_games),
			(ProfileView::Short, &SharedGames::All)
		);
		assert!(
			settings
				.iter()
				.any(|settings| matches!(settings.shared_games, SharedGames::Only(_)))
		);
		for settings in settings {
			assert_eq!(crate::profiles::checked(settings.clone()).as_ref(), Ok(settings));
		}
	}
}
