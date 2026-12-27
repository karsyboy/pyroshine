//! What a client is offered. `/applist`, box art, the native library and `/launch` all go by the
//! same list, so that a client can start exactly what it was shown.
//!
//! A client without settings for consoles gets the catalog of this PC as it is. One with a
//! console gets the games of that console's Steam instead of this PC's; one with choices also
//! gets an entry for each of them, which opens that console and makes it the client's.

use std::sync::Arc;

use moonshine_management::dto::{ClientSettings, HOST_CONSOLE};

use super::Webserver;
use super::responses::Rejection;
use super::session::unknown_application;
use crate::app_scanner::catalog::console_entry_id;
use crate::app_scanner::console::ConsoleFolders;
use crate::app_scanner::play_data::PlayDataReader;
use crate::app_scanner::updates::GameUpdates;
use crate::app_scanner::{CatalogEntry, CatalogSnapshot, Cover, EntryState, Library, Origin};
use crate::config::Config;
use crate::consoles::{ConsoleRecord, Consoles, ConsolesConfig};
use crate::session::application::ApplicationConfig;
use crate::session::manager::SessionOwner;
use crate::session::steam_instance::runs_steam;
use crate::session::{SessionContext, SessionScope};
use crate::state::PersistentState;

/// The title of the entry for the account that runs Pyroshine.
const HOST_TITLE: &str = "This PC";
/// What the keys of the entries that open a console start with.
const CONSOLE_KEY: &str = "console:";

/// The consoles that clients use, and what the configuration says about all of them.
#[derive(Clone)]
pub(super) struct ClientConsoles {
	pub(super) registry: Consoles,
	config: Arc<ConsolesConfig>,
}

/// How current a list has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Read {
	/// As the console's files are now.
	Now,
	/// As a client was last told.
	Last,
}

/// What one client is offered.
pub(super) struct ClientList {
	pub(super) catalog: Arc<CatalogSnapshot>,
	pub(super) updates: Arc<GameUpdates>,
	/// Reads the play times and collections of the games.
	pub(super) play_data: Arc<PlayDataReader>,
	/// The client's console.
	pub(super) console: Option<String>,
}

impl ClientConsoles {
	pub(super) fn new(state: &PersistentState, config: &Config) -> Self {
		Self {
			registry: Consoles::open(state, config),
			config: Arc::new(config.consoles.clone()),
		}
	}

	/// Where the console `id` has its games. `None` without a home folder to put it in.
	fn folders(&self, id: &str) -> Option<ConsoleFolders> {
		let settings = self
			.registry
			.record(id)
			.inspect_err(|error| tracing::error!(%error, "Cannot read the consoles"))
			.ok()?
			.settings;
		let (home, layers) = (self.registry.home(id), self.registry.layers(id));
		ConsoleFolders::new(id, &settings, home, layers, &self.config)
	}

	/// The entries that open the consoles in `choices`, with IDs that nothing in `catalog` has.
	/// A console that is gone has none: opening it would make a new, empty one.
	fn entries(
		&self,
		choices: &[String],
		catalog: &CatalogSnapshot,
		big_picture: &ApplicationConfig,
	) -> Vec<CatalogEntry> {
		let known: Vec<(&String, Option<ConsoleRecord>)> = choices
			.iter()
			.filter_map(|choice| {
				if choice == HOST_CONSOLE {
					return Some((choice, None));
				}
				let console = self
					.registry
					.get(choice)
					.inspect_err(|error| tracing::error!(%error, "Cannot read the consoles"));
				Some((choice, Some(console.ok()??)))
			})
			.collect();
		let title = |console: &Option<ConsoleRecord>| match console {
			Some(console) => console.settings.name.clone(),
			None => HOST_TITLE.to_owned(),
		};
		let titles: Vec<_> = known.iter().map(|(_, console)| title(console).to_lowercase()).collect();
		known
			.iter()
			.map(|(choice, console)| {
				let mut title = title(console);
				let same = titles.iter().filter(|other| **other == title.to_lowercase()).count();
				if let Some(console) = console
					&& same > 1
				{
					title = format!("{title} ({})", console.id);
				}
				let id = console.as_ref().map(|console| console.id.clone());
				let key = format!("{CONSOLE_KEY}{choice}");
				CatalogEntry {
					id: console_entry_id(&key, catalog),
					key,
					application: ApplicationConfig {
						title,
						boxart: None,
						profile: id.clone(),
						..big_picture.clone()
					},
					origin: Origin::Console {
						id,
						cover: match console {
							Some(console) => Cover::of_console(&console.id, console.settings.color.as_deref()),
							None => Cover::Host,
						},
					},
					artwork: Vec::new(),
					icons_in_place: Vec::new(),
					artwork_origin: None,
					state: EntryState::Available,
				}
			})
			.collect()
	}
}

/// The console in which `application` runs for a client whose console is `console`: its own, and
/// for Steam and its games the client's.
fn console_of(application: &ApplicationConfig, console: Option<&str>) -> Option<String> {
	let own = application.profile.clone();
	own.or_else(|| {
		console
			.filter(|_| application.mode.is_game() && runs_steam(&application.command))
			.map(str::to_owned)
	})
}

impl ClientList {
	/// The console in which `entry` runs when the client starts it.
	pub(super) fn console_of(&self, entry: &CatalogEntry) -> Option<String> {
		match &entry.origin {
			Origin::Console { id, .. } => id.clone(),
			_ => console_of(&entry.application, self.console.as_deref()),
		}
	}
}

impl Webserver {
	/// What `client` is offered. Callers without a certificate get the catalog of this PC.
	pub(super) async fn client_list(&self, client: Option<&str>, read: Read) -> ClientList {
		let settings = client.map_or_else(ClientSettings::default, |client| self.client_manager.settings(client));
		self.list_for(settings, read).await
	}

	/// What a client with these `settings` is offered.
	async fn list_for(&self, settings: ClientSettings, read: Read) -> ClientList {
		let ClientSettings {
			console,
			console_choices: choices,
			console_only: only,
			..
		} = settings;
		let mut list = self.console_list(console, read).await;
		if choices.is_empty() && !only {
			return list;
		}
		let mut entries = self
			.consoles
			.entries(&choices, &list.catalog, self.library.big_picture());
		let in_console = |entry: &&CatalogEntry| {
			entry.application.mode.is_game() && list.console.is_some() && list.console_of(entry) == list.console
		};
		entries.extend(
			list.catalog
				.offered()
				.filter(|entry| !only || in_console(entry))
				.cloned(),
		);
		list.catalog = Arc::new(CatalogSnapshot::new(list.catalog.generation, entries));
		list
	}

	/// What a client of `console` is offered, without choices.
	async fn console_list(&self, console: Option<String>, read: Read) -> ClientList {
		let library: &Library = &self.library;
		if let Some(id) = &console {
			let last = match read {
				Read::Now => None,
				Read::Last => library.last_of_console(id),
			};
			let found = match (last, self.consoles.folders(id)) {
				(Some(last), _) => Some(last),
				(None, Some(folders)) => Some(library.console(folders).await),
				(None, None) => None,
			};
			if let Some(found) = found {
				return ClientList {
					catalog: found.catalog,
					updates: found.updates,
					play_data: found.play_data,
					console,
				};
			}
		}
		let view = library.view();
		ClientList {
			catalog: view.catalog.clone(),
			updates: view.updates.clone(),
			play_data: library.play_data(),
			console,
		}
	}

	/// The sessions that `client` may resume or end. For one that is limited to its consoles, that
	/// is besides its permissions only a session of an application that it could start: as its list
	/// is now, or as it is in another of the consoles that it may open. The same game in another
	/// console is not that application. Its own session in one of these consoles needs no entry:
	/// its game may have been uninstalled or hidden meanwhile. The error is the refusal; the client
	/// may then still end a session of its own.
	pub(super) async fn sessions_of(&self, client: &str) -> Result<SessionScope, Rejection> {
		let scope = self.session_scope(Some(client));
		let settings = self.client_manager.settings(client);
		if !settings.console_only {
			return Ok(scope);
		}
		let Some(session) = self.session_manager.session_view().await else {
			return Ok(scope);
		};
		let allowed = match scope {
			SessionScope::Any => SessionScope::Session(session.epoch),
			scope => scope,
		};
		let may_open = match &session.console {
			Some(console) => crate::clients::settings::names_console(&settings, console),
			None => settings.console_choices.iter().any(|choice| choice == HOST_CONSOLE),
		};
		if may_open {
			let (_, running) = self.session_manager.client_session(client).await;
			if running.is_some_and(|running| running.owner == SessionOwner::You && !running.desktop) {
				return Ok(allowed);
			}
		}
		let choices = settings
			.console_choices
			.iter()
			.map(|choice| (choice != HOST_CONSOLE).then(|| choice.clone()));
		let consoles = std::iter::once(settings.console.clone())
			.chain(choices.filter(|console| *console == session.console && *console != settings.console));
		for console in consoles {
			let settings = ClientSettings {
				console,
				..settings.clone()
			};
			let list = self.list_for(settings, Read::Now).await;
			let entry = list.catalog.find(session.application_id);
			if entry.is_some_and(|entry| list.console_of(entry) == session.console) {
				return Ok(allowed);
			}
		}
		Err(unknown_application(session.application_id))
	}

	/// Whether the application of `session` would run in another console if a client had started
	/// it. `list` is what that client is offered.
	pub(super) fn starts_elsewhere(&self, list: &ClientList, session: &SessionContext) -> bool {
		let (id, running) = (session.application_id, &session.application.profile);
		if let Some(entry) = list.catalog.find(id) {
			return list.console_of(entry) != *running;
		}
		// Another client started it from a list of its own.
		if session.launch_metadata.application_key.starts_with(CONSOLE_KEY) {
			return list.console != *running;
		}
		let theirs = running
			.as_deref()
			.and_then(|console| self.library.last_of_console(console));
		let host = self.library.catalog();
		let entry = host.find(id).or_else(|| theirs.as_ref()?.catalog.find(id));
		entry.is_some_and(|entry| list.console_of(entry) != *running)
	}
}
