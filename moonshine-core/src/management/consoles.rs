//! Consoles over the management interface: the document for `GetConsoles` and the operations,
//! which keep out of a running session's way.
//!
//! Resetting and deleting hold the authorization gate, so that no client's launch falls between
//! the check for a session and the moment the console's files are out of the way. The files
//! themselves are deleted afterwards, by a thread that nobody waits for: what a restart
//! interrupts goes at the next start.
//!
//! Sizes are measured by [`follow_consoles`], only on request and only while no session runs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use moonshine_management::ManagementError;
use moonshine_management::dto::{
	Console, ConsoleClient, ConsoleSettings, ConsoleSizes, ConsolesSnapshot, NewConsole, SharedGame,
	SharedGamesSnapshot,
};
use tokio::sync::{Notify, OwnedRwLockWriteGuard, watch};

use super::Management;
use super::hub::EventKind;
use super::observers::json;
use super::telemetry::unix_millis;
use crate::app_scanner::Origin;
use crate::consoles::{ConsoleError, ConsoleRecord, Consoles};
use crate::state::StateError;

/// Older sizes are measured again when somebody asks for the consoles.
const SIZES_AGE: Duration = Duration::from_secs(10 * 60);

/// The consoles and what the management interface remembers about them.
pub(super) struct ConsoleManagement {
	pub(super) registry: Consoles,
	sizes: Mutex<HashMap<String, ConsoleSizes>>,
	/// Wakes [`follow_consoles`].
	measure: Notify,
	/// What was last published.
	published: watch::Sender<ConsolesSnapshot>,
}

impl ConsoleManagement {
	pub(super) fn new(registry: Consoles) -> Self {
		Self {
			registry,
			sizes: Default::default(),
			measure: Notify::new(),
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
			| ConsoleError::Linked(_) => Self::Conflict(message),
			ConsoleError::Files { .. } | ConsoleError::State(_) => Self::Failed(message),
		}
	}
}

/// Delete the files that earlier runs could not finish deleting.
pub(super) fn delete_leftovers(consoles: &Consoles) {
	for removed in consoles.leftovers() {
		delete(removed);
	}
}

fn delete(removed: crate::consoles::Removed) {
	// Not a Tokio worker: the server's exit would wait for it.
	std::thread::spawn(move || removed.delete());
}

impl Management {
	pub(super) fn consoles_snapshot(&self) -> Result<ConsolesSnapshot, StateError> {
		let registry = &self.consoles.registry;
		let consoles = registry.list()?;
		if consoles.is_empty() {
			return Ok(ConsolesSnapshot::default());
		}
		let (clients, _) = self.clients.persistent_state().paired_credentials()?;
		let session = self
			.session
			.borrow()
			.session
			.as_ref()
			.and_then(|session| session.console.clone());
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
						.filter(|client| crate::clients::settings::names_console(&client.settings, &id))
						.map(|client| ConsoleClient {
							fingerprint: client.fingerprint.clone(),
							label: client.label.clone(),
							current: client.settings.console.as_ref() == Some(&id),
						})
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
			shared_games_unavailable: None,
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
				*published = snapshot;
				if let Some(consoles) = self.sessions.consoles() {
					consoles.consoles_changed();
				}
			}
			changed
		});
	}

	/// The consoles. Sizes that are missing or old follow with a `consoles` event.
	pub(crate) fn op_consoles(&self) -> Result<ConsolesSnapshot, ManagementError> {
		let snapshot = self.consoles_snapshot().map_err(ConsoleError::from)?;
		let now = SystemTime::now();
		if snapshot
			.consoles
			.iter()
			.any(|console| self.consoles.needs_measuring(&console.id, now))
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

	/// Keep launches out until the guard is gone, if no session runs in the console.
	async fn console_at_rest(&self, id: &str) -> Result<OwnedRwLockWriteGuard<()>, ManagementError> {
		let gate = self.clients.authorization_gate.clone().write_owned().await;
		match self.sessions.get_session_context().await {
			Some(session) if session.application.profile.as_deref() == Some(id) => Err(ManagementError::Conflict(
				"A session runs in this console. End it first.".into(),
			)),
			// Its application may still be writing.
			None if !self.sessions.is_idle() => Err(ManagementError::Conflict(
				"A session is still stopping. Try again in a moment.".into(),
			)),
			_ => Ok(gate),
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
		self.remove_files(id, at_rest, move |id| registry.reset(id, remove_games))
			.await?;
		tracing::info!(actor, console = id, remove_games, "Console reset");
		Ok(())
	}

	/// Delete a console with its files. `clear_clients` also takes it out of the settings of
	/// the clients that name it; without, they are a conflict.
	pub(crate) async fn op_delete_console(
		&self,
		id: &str,
		clear_clients: bool,
		actor: &str,
	) -> Result<(), ManagementError> {
		let at_rest = self.console_at_rest(id).await?;
		let registry = self.consoles.registry.clone();
		self.remove_files(id, at_rest, move |id| registry.remove(id, clear_clients))
			.await?;
		tracing::info!(actor, console = id, "Console deleted");
		self.clients.announce_settings();
		Ok(())
	}

	/// Run `work`, and delete what it moved out of the way. Both finish also if nobody waits for
	/// the answer any more.
	async fn remove_files(
		&self,
		id: &str,
		at_rest: OwnedRwLockWriteGuard<()>,
		work: impl FnOnce(&str) -> Result<crate::consoles::Removed, ConsoleError> + Send + 'static,
	) -> Result<(), ManagementError> {
		let console = id.to_string();
		tokio::task::spawn_blocking(move || {
			let removed = work(&console)?;
			drop(at_rest);
			delete(removed);
			Ok::<_, ConsoleError>(())
		})
		.await
		.map_err(|error| ManagementError::Failed(format!("The operation was interrupted: {error}.")))??;
		self.consoles.sizes.lock().unwrap().remove(id);
		self.publish_consoles();
		// A console that was reset has no shared games until the next sync.
		if let Some(consoles) = self.sessions.consoles() {
			consoles.consoles_changed();
		}
		Ok(())
	}

	/// The games that consoles can share: the ones that the application scanners found in the
	/// shared Steam libraries.
	pub(crate) fn op_shared_games(&self) -> SharedGamesSnapshot {
		let config = &self.running_config;
		let folders = config.consoles.library_folders().ok().flatten();
		let catalog = self.library.catalog();
		let mut games: Vec<_> = catalog
			.entries()
			.iter()
			.filter_map(|entry| {
				let Origin::Discovered {
					scanner,
					kind: crate::app_scanner::ScannerKind::Steam,
					native_id,
					unit,
				} = &entry.origin
				else {
					return None;
				};
				let of_a_console = config.application_scanners.get(*scanner)?.profile().is_some();
				let shared = folders.as_ref().is_none_or(|folders| {
					folders
						.iter()
						.any(|folder| folder.as_path() == std::path::Path::new(unit))
				});
				if of_a_console || !shared {
					return None;
				}
				Some(SharedGame {
					// Shortcuts have longer ones; their programs are not in a library.
					app_id: native_id.parse().ok()?,
					title: entry.application.title.clone(),
					size_bytes: None,
				})
			})
			.collect();
		games.sort_by_cached_key(|game| (game.app_id, game.title.clone()));
		games.dedup_by_key(|game| game.app_id);
		games.sort_by_cached_key(|game| game.title.to_lowercase());
		SharedGamesSnapshot { games }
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
		for ConsoleRecord { id, .. } in consoles {
			if !management.consoles.needs_measuring(&id, SystemTime::now()) {
				continue;
			}
			let measured = tokio::task::spawn_blocking({
				let (registry, sessions) = (management.consoles.registry.clone(), management.sessions.clone());
				let (shutdown, id) = (management.shutdown.clone(), id.clone());
				move || registry.measure(&id, &|| !sessions.is_idle() || shutdown.is_shutdown_triggered())
			})
			.await;
			let Ok(Some((home_bytes, games_bytes))) = measured else {
				break;
			};
			let sizes = ConsoleSizes {
				home_bytes,
				games_bytes,
				measured_at_ms: unix_millis(SystemTime::now()),
			};
			management.consoles.sizes.lock().unwrap().insert(id, sizes);
			management.publish_consoles();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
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
