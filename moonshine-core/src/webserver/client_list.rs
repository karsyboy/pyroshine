//! What a client is offered. `/applist`, box art, the native library and `/launch` all go by the
//! same list, so that a client can start exactly what it was shown.
//!
//! A client that is assigned to no profile gets the catalog of this PC as it is. One with profiles
//! gets the games of all of them, each once, and what the Main profile has only if that is one of
//! them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use moonshine_management::dto::{ClientSettings, HOST_PROFILE, NO_PROFILE};

use super::Webserver;
use super::responses::Rejection;
use super::session::{other_owner, unknown_application};
use crate::app_scanner::identity::title_key;
use crate::app_scanner::play_data::{PlayDataReader, PlayRecords};
use crate::app_scanner::profile::ProfileFolders;
use crate::app_scanner::updates::GameUpdates;
use crate::app_scanner::{CatalogEntry, CatalogSnapshot, launcher_target};
use crate::config::Config;
use crate::profiles::{MAIN_PROFILE, Profiles, ProfilesConfig};
use crate::session::application::ApplicationConfig;
use crate::session::manager::SessionOwner;
use crate::session::steam_instance::runs_steam;
use crate::session::{SessionContext, SessionScope};
use crate::state::PersistentState;

/// The profiles that clients use, and what the configuration says about all of them.
#[derive(Clone)]
pub(super) struct ClientProfiles {
	pub(super) registry: Profiles,
	config: Arc<ProfilesConfig>,
}

/// How current a list has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Read {
	/// As the profiles' files are now.
	Now,
	/// As a client was last told.
	Last,
}

/// What one profile has for its clients.
struct Shelf {
	/// The profile, or `None` for the Main profile.
	profile: Option<String>,
	catalog: Arc<CatalogSnapshot>,
	updates: Arc<GameUpdates>,
	/// Reads the play times and collections of the games.
	play_data: Arc<PlayDataReader>,
}

/// What one client is offered.
pub(super) struct ClientList {
	/// Every application that it may start, once.
	pub(super) catalog: Arc<CatalogSnapshot>,
	/// The client's profiles, the one that it used last first.
	shelves: Vec<Shelf>,
	/// It has the Main profile.
	main_profile: bool,
	desktop_mode: bool,
}

/// An application of a client's list in one of the profiles where the client may start it.
pub(super) struct Place<'a> {
	/// `None` is the Main profile.
	pub(super) profile: Option<String>,
	/// As that profile has it.
	pub(super) entry: &'a CatalogEntry,
}

impl ClientProfiles {
	pub(super) fn new(state: &PersistentState, config: &Config) -> Self {
		Self {
			registry: Profiles::open(state, config),
			config: Arc::new(config.profiles.clone()),
		}
	}

	/// Where the profile `id` has its games. `None` without a home folder to put it in.
	fn folders(&self, id: &str) -> Option<ProfileFolders> {
		let settings = self
			.registry
			.record(id)
			.inspect_err(|error| tracing::error!(%error, "Cannot read the profiles"))
			.ok()?
			.settings;
		let (home, layers) = (self.registry.home(id), self.registry.layers(id));
		ProfileFolders::new(id, &settings, home, layers, &self.config)
	}

	/// What people call the profile, or the Main profile.
	pub(super) fn name(&self, profile: Option<&str>) -> String {
		let Some(id) = profile else {
			return MAIN_PROFILE.into();
		};
		self.registry
			.record(id)
			.map_or_else(|_| id.to_owned(), |record| record.settings.name)
	}

	/// `#rrggbb`, if the profile has a color.
	pub(super) fn color(&self, id: &str) -> Option<String> {
		self.registry.record(id).ok()?.settings.color
	}
}

/// Whether `application` runs in the profile of the client that starts it: Steam and its games do,
/// unless the configuration names a profile for them.
pub(super) fn follows_client(application: &ApplicationConfig) -> bool {
	application.profile.is_none() && application.mode.is_game() && runs_steam(&application.command)
}

/// The profile in which `application` runs when it is started in the profile `profile`: its own, and
/// for Steam and its games that one.
fn profile_of(application: &ApplicationConfig, profile: Option<&str>) -> Option<String> {
	match follows_client(application) {
		true => profile.map(str::to_owned),
		false => application.profile.clone(),
	}
}

/// The profiles in `settings`, the one used last first. `None` is the Main profile.
fn profiles_of(settings: &ClientSettings) -> Vec<Option<String>> {
	if settings.profile_choices.is_empty() {
		return vec![None];
	}
	let assigned = settings
		.profile_choices
		.iter()
		.filter(|choice| *choice != NO_PROFILE)
		.map(|choice| (choice != HOST_PROFILE).then(|| choice.clone()));
	let (mut profiles, others): (Vec<_>, Vec<_>) = assigned.partition(|profile| *profile == settings.profile);
	profiles.extend(others);
	profiles
}

impl ClientList {
	/// Whether the client is offered `entry`, which `shelf` has.
	fn offers(&self, shelf: &Shelf, entry: &CatalogEntry) -> bool {
		let application = &entry.application;
		if self.main_profile {
			return application.mode.is_game() || self.desktop_mode;
		}
		application.mode.is_game()
			&& shelf.profile.is_some()
			&& profile_of(application, shelf.profile.as_deref()) == shelf.profile
	}

	/// Where the client may start the application with the Moonlight ID `id`: Steam in each of its
	/// profiles, a game of Steam in those that have it, the one that it used last first, and anything
	/// else in one place. Empty if it may not.
	pub(super) fn places(&self, id: i32) -> Vec<Place<'_>> {
		let mut places = Vec::new();
		let mut elsewhere = None;
		for shelf in &self.shelves {
			let Some(entry) = shelf.catalog.find(id).filter(|entry| self.offers(shelf, entry)) else {
				continue;
			};
			let place = Place {
				profile: profile_of(&entry.application, shelf.profile.as_deref()),
				entry,
			};
			if follows_client(&entry.application) {
				places.push((shelf, place));
			} else {
				elsewhere.get_or_insert(place);
			}
		}
		// A configured application starts its game wherever it is told to.
		let game = places
			.first()
			.and_then(|(_, place)| launcher_target(&place.entry.application.command));
		if let Some(game) = game {
			let has_game = |shelf: &Shelf| shelf.catalog.find_key(&game).is_some();
			if places.iter().any(|(shelf, _)| has_game(shelf)) {
				places.retain(|(shelf, _)| has_game(shelf));
			}
		}
		// A game that the client's own profiles have is theirs, also if the configuration runs it in
		// another one.
		if places.is_empty() {
			return elsewhere.into_iter().collect();
		}
		places.into_iter().map(|(_, place)| place).collect()
	}

	/// Whether the client may start the application with the Moonlight ID `id` in `profile`.
	fn starts_in(&self, id: i32, profile: &Option<String>) -> bool {
		self.places(id).iter().any(|place| place.profile == *profile)
	}

	/// The updates that the games wait for, of which only a running Steam downloads any.
	/// `steam_runs` says whether that of a profile does.
	pub(super) fn updates(&self, steam_runs: impl Fn(Option<&str>) -> bool) -> GameUpdates {
		let mut updates = GameUpdates::new();
		for shelf in self.shelves.iter().rev() {
			let runs = std::cell::LazyCell::new(|| steam_runs(shelf.profile.as_deref()));
			updates.extend(super::native_api::updates_now(&shelf.updates, || *runs));
		}
		updates
	}

	/// The play times and collections of the games, as the profile used last has them. Reads files.
	pub(super) fn play_records(&self) -> PlayRecords {
		let mut records = PlayRecords::new();
		for shelf in self.shelves.iter().rev() {
			records.extend(
				shelf
					.play_data
					.read()
					.iter()
					.map(|(key, played)| (key.clone(), played.clone())),
			);
		}
		records
	}
}

impl Webserver {
	/// What `client` is offered. Callers without a certificate get the catalog of this PC.
	pub(super) async fn client_list(&self, client: Option<&str>, read: Read) -> ClientList {
		let settings = client.map_or_else(ClientSettings::default, |client| self.client_manager.settings(client));
		let mut shelves = Vec::new();
		for profile in profiles_of(&settings) {
			shelves.push(self.shelf(profile, read).await);
		}
		let mut list = ClientList {
			catalog: Default::default(),
			shelves,
			main_profile: settings.has_main_profile(),
			desktop_mode: settings.desktop_mode,
		};
		list.catalog = match &list.shelves[..] {
			// The same snapshot, not a copy.
			[shelf] if list.main_profile && list.desktop_mode => shelf.catalog.clone(),
			_ => Arc::new(self.merge(&list)),
		};
		list
	}

	/// One catalog of what `list` offers of all its profiles. An application has the same ID in each.
	fn merge(&self, list: &ClientList) -> CatalogSnapshot {
		// What it looks like, and what else there is, is as in the Main profile, if it has that.
		let (main, others): (Vec<_>, Vec<_>) = list.shelves.iter().partition(|shelf| shelf.profile.is_none());
		let mut listed = HashSet::new();
		let mut entries: Vec<(&Shelf, CatalogEntry)> = Vec::new();
		for shelf in main.into_iter().chain(others) {
			let offered = shelf.catalog.offered().filter(|entry| list.offers(shelf, entry));
			let new = offered.filter(|entry| listed.insert(entry.id));
			entries.extend(new.map(|entry| (shelf, entry.clone())));
		}
		if list.shelves.len() > 1 {
			// Configured ones first, as in every list, then the games by title, whoever has them.
			entries.sort_by_cached_key(|(_, entry)| (!entry.is_manual()).then(|| title_key(&entry.application.title)));
			// Two people may give two things in their Steam one name, and a client shows only that.
			let mut titles: HashMap<String, usize> = HashMap::new();
			for (_, entry) in &entries {
				*titles.entry(title_key(&entry.application.title)).or_default() += 1;
			}
			for (shelf, entry) in &mut entries {
				let title = &mut entry.application.title;
				if titles[&title_key(title)] > 1
					&& matches!(&list.places(entry.id)[..], [place] if place.profile == shelf.profile)
				{
					*title = format!("{title} ({})", self.profiles.name(shelf.profile.as_deref()));
				}
			}
		}
		let generation = list.shelves.first().map_or(0, |shelf| shelf.catalog.generation);
		CatalogSnapshot::new(generation, entries.into_iter().map(|(_, entry)| entry).collect())
	}

	/// What `profile` has, or without one the Main profile.
	async fn shelf(&self, profile: Option<String>, read: Read) -> Shelf {
		let library = &self.library;
		if let Some(id) = &profile {
			let last = match read {
				Read::Now => None,
				Read::Last => library.last_of_profile(id),
			};
			let found = match (last, self.profiles.folders(id)) {
				(Some(last), _) => Some(last),
				(None, Some(folders)) => Some(library.profile(folders).await),
				(None, None) => None,
			};
			if let Some(found) = found {
				return Shelf {
					catalog: found.catalog,
					updates: found.updates,
					play_data: found.play_data,
					profile,
				};
			}
		}
		let view = library.view();
		Shelf {
			catalog: view.catalog.clone(),
			updates: view.updates.clone(),
			play_data: library.play_data(),
			profile,
		}
	}

	/// The sessions that `client` may resume, take over, pause or see. For one without the Main profile, or without
	/// Desktop Mode, that is besides its permissions only a session of an application that it could
	/// start in that profile. The same game in another profile is not that application. Its own
	/// session in one of its profiles needs no entry: its game may have been uninstalled or hidden
	/// meanwhile. While its player still chooses the profile, a session is only for the client that started
	/// it. A session in a profile with a PIN is only for the clients that are assigned to the profile, and
	/// for the one that started it, whose player typed the PIN: the Main profile is not enough.
	/// The error is the refusal; the client may then still end a session of its own.
	pub(super) async fn sessions_of(&self, client: &str) -> Result<SessionScope, Rejection> {
		self.sessions_for(client, false).await
	}

	/// The sessions that `client` may end: those of [`Self::sessions_of`], and for a client with the
	/// Main profile also one behind a PIN. Otherwise a session that somebody left would keep the
	/// owner of this PC from playing.
	pub(super) async fn sessions_to_end(&self, client: &str) -> Result<SessionScope, Rejection> {
		self.sessions_for(client, true).await
	}

	async fn sessions_for(&self, client: &str, only_to_end: bool) -> Result<SessionScope, Rejection> {
		let scope = self.session_scope(Some(client));
		let settings = self.client_manager.settings(client);
		let session = self.session_manager.session_view().await;
		if session.as_ref().is_some_and(|session| session.choosing) {
			// Its profiles are those of the client that started it, and nothing runs that another one
			// could go on with.
			let own = SessionScope::OwnedBy(client.to_owned());
			return match self.session_manager.admits_scope(&own).await {
				true => Ok(own),
				false => Err(other_owner()),
			};
		}
		let Some(session) = session else {
			return Ok(scope);
		};
		let behind_pin = session
			.profile
			.as_deref()
			.is_some_and(|profile| !settings.is_assigned_to(profile) && self.profiles.registry.has_pin(Some(profile)));
		if behind_pin && !only_to_end && session.started_by.as_deref() != Some(client) {
			return Err(unknown_application(session.application_id));
		}
		// Not one that takes its place meanwhile, which may be behind a PIN.
		let scope = match scope {
			SessionScope::Any if !only_to_end => SessionScope::Session(session.epoch),
			scope => scope,
		};
		if settings.has_main_profile() && settings.desktop_mode {
			return Ok(scope);
		}
		let (_, running) = self.session_manager.client_session(client).await;
		let desktop = running.as_ref().is_some_and(|running| running.desktop);
		if settings.has_main_profile() && !desktop {
			return Ok(scope);
		}
		let allowed = match scope {
			SessionScope::Any => SessionScope::Session(session.epoch),
			scope => scope,
		};
		let own = running.is_some_and(|running| running.owner == SessionOwner::You);
		let in_its_profile = session
			.profile
			.as_ref()
			.is_some_and(|profile| settings.is_assigned_to(profile));
		if own && !desktop && in_its_profile {
			return Ok(allowed);
		}
		let list = self.client_list(Some(client), Read::Now).await;
		match list.starts_in(session.application_id, &session.profile) {
			true => Ok(allowed),
			false => Err(unknown_application(session.application_id)),
		}
	}

	/// Whether the application of `session` would run in another profile if a client had started
	/// it. `list` is what that client is offered.
	pub(super) fn starts_elsewhere(&self, list: &ClientList, session: &SessionContext) -> bool {
		let (id, running) = (session.application_id, &session.application.profile);
		if list.catalog.find(id).is_some() {
			return !list.starts_in(id, running);
		}
		// Another client started it from a list of its own.
		let theirs = running
			.as_deref()
			.and_then(|profile| self.library.last_of_profile(profile));
		let host = self.library.catalog();
		let entry = host.find(id).or_else(|| theirs.as_ref()?.catalog.find(id));
		let runs_there = |entry: &CatalogEntry| {
			let mut profiles = list.shelves.iter().map(|shelf| shelf.profile.as_deref());
			profiles.any(|profile| profile_of(&entry.application, profile) == *running)
		};
		entry.is_some_and(|entry| !runs_there(entry))
	}
}
