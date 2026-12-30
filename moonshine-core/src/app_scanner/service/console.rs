//! What a client with a console is offered instead of the host's catalog.
//!
//! A console's files are read when a client asks, not followed: a stat-only fingerprint tells
//! whether anything changed since the last time. Without a console in use none of this runs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::super::catalog::{CatalogSnapshot, Origin, SourceInput, UnitInput, reconcile_in_console};
use super::super::console::{ConsoleFolders, Scanner, steam_scanners};
use super::super::console_pictures::{Owner, entries, keep_own};
use super::super::play_data::PlayDataReader;
use super::super::updates::GameUpdates;
use super::super::watch::fingerprint;
use super::super::{ApplicationScannerConfig, CatalogEntry, Discovered, ScannerKind, limit_console};
use super::{Library, Request, UnitState, Worker, differs, merge, unix_millis, updates};
use crate::session::application::ApplicationConfig;

/// How long a client waits for a console to be read, which a scan of a slow disk can hold up.
/// It then gets what was found the last time.
const PATIENCE: Duration = Duration::from_secs(5);

/// What the clients of a console are offered: the games of its Steam in place of the host's,
/// and everything else as in the host's catalog.
#[derive(Clone)]
pub(crate) struct ConsoleLibrary {
	pub catalog: Arc<CatalogSnapshot>,
	pub updates: Arc<GameUpdates>,
	pub play_data: Arc<PlayDataReader>,
}

pub(super) struct ConsoleState {
	folders: ConsoleFolders,
	/// By scanner: what its Steam has, and the fingerprint of what was read.
	steam: HashMap<usize, (Vec<UnitState>, Option<u64>)>,
	/// The build of the host's catalog that `library` goes with.
	built: u64,
	library: Option<ConsoleLibrary>,
}

impl Library {
	/// What starts Steam's Big Picture in a console.
	pub(crate) fn big_picture(&self) -> &ApplicationConfig {
		&self.big_picture
	}

	/// What the console has now.
	pub(crate) async fn console(&self, folders: ConsoleFolders) -> ConsoleLibrary {
		let id = folders.id.clone();
		let asked = self.ask(|reply| Request::Console {
			folders: folders.clone(),
			reply,
		});
		match tokio::time::timeout(PATIENCE, asked).await {
			Ok(Ok(library)) => {
				self.consoles.lock().unwrap().insert(id, library.clone());
				library
			},
			failed => {
				if failed.is_err() {
					tracing::warn!(console = id, "Reading the games of a console takes too long");
				}
				self.last_of_console(&id).unwrap_or_else(|| ConsoleLibrary {
					catalog: Arc::new(without_steam(&self.catalog())),
					updates: Default::default(),
					play_data: Arc::new(self.play_data.in_console(folders)),
				})
			},
		}
	}

	/// What the console had when a client last asked.
	pub(crate) fn last_of_console(&self, id: &str) -> Option<ConsoleLibrary> {
		self.consoles.lock().unwrap().get(id).cloned()
	}
}

/// Whether the scanner's games run in the client's console, and not in one of their own.
fn follows_client(config: &ApplicationScannerConfig) -> bool {
	config.kind() == ScannerKind::Steam && config.profile().is_none()
}

/// The host's catalog but for the games of its Steam.
fn without_steam(catalog: &CatalogSnapshot) -> CatalogSnapshot {
	let of_steam = |entry: &CatalogEntry| {
		let kind = match &entry.origin {
			Origin::Discovered { kind, .. } => Some(*kind),
			_ => None,
		};
		kind == Some(ScannerKind::Steam) && entry.application.profile.is_none()
	};
	let entries = catalog.entries().iter().filter(|entry| !of_steam(entry));
	CatalogSnapshot::new(catalog.generation, entries.cloned().collect())
}

impl Worker {
	/// Bring the console in step with its files, and reconcile what it has with the rest.
	pub(super) fn console(&mut self, folders: ConsoleFolders) -> ConsoleLibrary {
		let now_ms = unix_millis();
		let known = self.consoles.remove(&folders.id);
		let mut state = known
			.filter(|state| state.folders == folders)
			.unwrap_or_else(|| ConsoleState {
				steam: HashMap::new(),
				built: 0,
				library: None,
				folders,
			});
		let mut changed = state.built != self.builds;
		let host_libraries: Vec<PathBuf> = self
			.sources
			.iter()
			.filter(|source| follows_client(&source.config))
			.flat_map(|source| source.units.iter().map(|unit| PathBuf::from(&unit.key)))
			.collect();
		let beside = steam_scanners(self.sources.iter().map(|source| &source.config), None);
		for (index, source) in self.sources.iter().enumerate() {
			let ApplicationScannerConfig::Steam(config) = &source.config else {
				continue;
			};
			if !follows_client(&source.config) {
				continue;
			}
			let scanner = Scanner {
				config,
				beside: &beside,
			};
			let (units, read) = state.steam.entry(index).or_default();
			let current = fingerprint(&state.folders.watch_targets(scanner, &host_libraries));
			if *read == Some(current) {
				continue;
			}
			let mut result = state.folders.scan(scanner, &host_libraries);
			let owner = Owner {
				host_home: Some(state.folders.host_home.clone()),
				home: state.folders.home.clone(),
				layers: state.folders.layers.clone(),
				visible: state.folders.visible.clone(),
				data: Vec::new(),
			};
			limit_console(&mut result);
			keep_own(entries(&mut result), &owner);
			if let Some(error) = &result.failure {
				tracing::warn!(console = state.folders.id, "{}", error.message());
			}
			let (scanned, retry) = merge(units, result, now_ms);
			changed |= differs(&scanned, units) || scanned.iter().zip(&*units).any(|(a, b)| a.updates != b.updates);
			// A drive that comes back, or stays away for too long, changes no file.
			let settled = !retry && scanned.iter().all(|unit| unit.stale_since.is_none());
			*units = scanned;
			*read = settled.then_some(current);
		}
		let library = match state.library.take() {
			Some(library) if !changed => library,
			previous => {
				let play_data = previous.map(|library| library.play_data);
				self.build_console(&state, play_data, now_ms)
			},
		};
		state.built = self.builds;
		state.library = Some(library.clone());
		self.consoles.insert(state.folders.id.clone(), state);
		library
	}

	fn build_console(
		&mut self,
		state: &ConsoleState,
		play_data: Option<Arc<PlayDataReader>>,
		now_ms: u64,
	) -> ConsoleLibrary {
		let host = self.publish.borrow().catalog.clone();
		let offered: HashSet<&str> = host.offered().map(|entry| entry.key.as_str()).collect();
		// Applications that an override runs in a console of their own.
		let pinned: HashSet<&str> = self
			.overrides
			.iter()
			.filter(|entry| entry.profile.is_some())
			.map(|entry| entry.key.as_str())
			.collect();
		let mut covers: HashMap<&str, &Discovered> = HashMap::new();
		let steam = self.sources.iter().filter(|source| follows_client(&source.config));
		for entry in steam.flat_map(|source| &source.units).flat_map(|unit| &unit.entries) {
			covers.entry(&entry.native_id).or_insert(entry);
		}

		let own_games: HashSet<&str> = state
			.steam
			.values()
			.flat_map(|(units, _)| units)
			.flat_map(|unit| &unit.entries)
			.map(|entry| entry.native_id.as_str())
			.collect();

		let sources: Vec<(ScannerKind, Vec<UnitState>)> = self
			.sources
			.iter()
			.enumerate()
			.map(|(index, source)| {
				let kind = source.config.kind();
				let is_pinned = |entry: &Discovered| {
					entry.application.profile.is_some()
						|| pinned.contains(format!("{}:{}", kind.id(), entry.native_id).as_str())
				};
				let keep = |entry: &Discovered| {
					// The client's console comes before another one whose games are listed for everybody.
					if kind == ScannerKind::Steam && own_games.contains(entry.native_id.as_str()) {
						return false;
					}
					let own_console =
						|| is_pinned(entry) && offered.contains(format!("{}:{}", kind.id(), entry.native_id).as_str());
					let of_steam = follows_client(&source.config)
						// A shortcut to a game of the host's Steam.
						|| entry.launches.as_ref().is_some_and(|target| target.starts_with("steam:"));
					!of_steam || own_console()
				};
				let mut units = Vec::new();
				if let Some((of_console, _)) = state.steam.get(&index) {
					units.extend(of_console.iter().cloned());
					for entry in units.iter_mut().flat_map(|unit| &mut unit.entries) {
						// Steam downloads art once it shows a game.
						if let Some(host) = covers.get(entry.native_id.as_str()) {
							add_artwork(entry, host);
						}
					}
				}
				units.extend(source.units.iter().map(|unit| {
					let mut unit = unit.clone();
					unit.entries.retain(keep);
					unit
				}));
				(kind, units)
			})
			.collect();
		let inputs: Vec<SourceInput> = sources
			.iter()
			.enumerate()
			.map(|(scanner, (kind, units))| SourceInput {
				scanner,
				kind: *kind,
				units: units
					.iter()
					.map(|unit| UnitInput {
						key: &unit.key,
						entries: &unit.entries,
						stale_since: unit.stale_since,
					})
					.collect(),
			})
			.collect();
		let icons = &self.icons;
		let entries = reconcile_in_console(
			&self.manual,
			&inputs,
			&self.overrides,
			&mut self.identity,
			&|title| icons.get(&title.to_ascii_lowercase()),
			now_ms,
		);
		if let Err(error) = self.identity.save() {
			tracing::warn!("{error}");
		}
		let units = sources
			.iter()
			.flat_map(|(kind, units)| units.iter().map(|unit| (*kind, unit)));
		ConsoleLibrary {
			catalog: Arc::new(CatalogSnapshot::new(host.generation, entries)),
			updates: Arc::new(updates(units)),
			play_data: play_data.unwrap_or_else(|| {
				let scanners: Vec<_> = self.sources.iter().map(|source| source.config.clone()).collect();
				Arc::new(PlayDataReader::new(&scanners).in_console(state.folders.clone()))
			}),
		}
	}
}

/// The art of the same game here, for as long as the console has none.
fn add_artwork(entry: &mut Discovered, host: &Discovered) {
	let mut art = host.application.boxart.iter().chain(&host.artwork_fallbacks).cloned();
	if entry.application.boxart.is_some() {
		entry.artwork_fallbacks.extend(art);
	} else {
		entry.application.boxart = art.next();
		entry.artwork_fallbacks = art.collect();
		entry.artwork_origin = host.artwork_origin;
	}
}
