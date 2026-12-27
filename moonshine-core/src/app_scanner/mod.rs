//! Application discovery and the managed application catalog.
//!
//! Scanners (`steam`, `lutris`, `heroic`, `epic`, `bottles`, `faugus`, `desktop`) read
//! launcher metadata and report what they found per *unit*: a Steam library
//! folder, a Heroic library file, a desktop-entry directory, the Lutris database,
//! the Epic Games Launcher's `installations.jsonl`, the Bottles Library, the
//! Faugus `games.json`. A unit that
//! cannot be read reports an error instead of an empty list, so the catalog
//! keeps its last known-good entries rather than dropping a library that is
//! briefly unavailable or half-written.
//!
//! [`service::Library`] owns the catalog: it runs scanners on a background
//! thread, watches their metadata for changes (`watch`), reconciles results
//! with the manual `[[application]]` entries and recorded identities
//! ([`catalog`], `identity`) and publishes immutable snapshots that the
//! GameStream endpoints and the management interface read.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use bottles::BottlesApplicationScannerConfig;
use desktop::DesktopApplicationScannerConfig;
use epic::EpicApplicationScannerConfig;
use faugus::FaugusApplicationScannerConfig;
use heroic::HeroicApplicationScannerConfig;
use lutris::LutrisApplicationScannerConfig;
use steam::SteamApplicationScannerConfig;

pub(crate) mod artwork;
pub mod bottles;
pub mod catalog;
pub(crate) mod console;
mod console_pictures;
pub mod cover;
pub mod desktop;
pub mod epic;
pub mod faugus;
pub mod heroic;
pub(crate) mod icons;
pub(crate) mod identity;
pub mod lutris;
pub mod overrides;
pub(crate) mod play_data;
pub mod service;
pub mod steam;
pub(crate) mod updates;
pub(crate) mod watch;

use crate::session::application::ApplicationConfig;
use updates::GameUpdates;

pub use self::artwork::ArtworkOrigin;
pub use self::catalog::{CatalogEntry, CatalogSnapshot, EntryState, Origin};
pub use self::cover::Cover;
pub(crate) use self::identity::app_uuid;
pub use self::identity::{HiddenApplication, legacy_id};
pub use self::service::{Library, LibraryConfig, LibraryView, SourceHealth, SourceStatus};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum ApplicationScannerConfig {
	/// Scans installed games and user non-Steam shortcuts in a Steam installation.
	Steam(SteamApplicationScannerConfig),

	/// Scans directories containing freedesktop .desktop launchers.
	Desktop(DesktopApplicationScannerConfig),

	/// Scans the Lutris game database.
	Lutris(LutrisApplicationScannerConfig),

	/// Scans the Heroic Games Launcher library caches.
	Heroic(HeroicApplicationScannerConfig),

	/// Scans the games installed by the Epic Games Launcher.
	Epic(EpicApplicationScannerConfig),

	/// Scans the Bottles Library.
	Bottles(BottlesApplicationScannerConfig),

	/// Scans the Faugus Launcher library.
	Faugus(FaugusApplicationScannerConfig),
}

impl ApplicationScannerConfig {
	/// The profile of the scanned applications (see `ApplicationConfig::profile`).
	pub fn profile(&self) -> Option<&str> {
		match self {
			Self::Steam(config) => config.profile.as_deref(),
			Self::Desktop(config) => config.profile.as_deref(),
			Self::Lutris(config) => config.profile.as_deref(),
			Self::Heroic(config) => config.profile.as_deref(),
			Self::Epic(config) => config.profile.as_deref(),
			Self::Bottles(config) => config.profile.as_deref(),
			Self::Faugus(config) => config.profile.as_deref(),
		}
	}
}

/// Launcher a scanner reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScannerKind {
	Steam,
	Desktop,
	Lutris,
	Heroic,
	Epic,
	Bottles,
	Faugus,
}

impl ScannerKind {
	/// Prefix of the identities of this launcher's entries (`steam:620`).
	pub fn id(self) -> &'static str {
		match self {
			Self::Steam => "steam",
			Self::Desktop => "desktop",
			Self::Lutris => "lutris",
			Self::Heroic => "heroic",
			Self::Epic => "epic",
			Self::Bottles => "bottles",
			Self::Faugus => "faugus",
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Steam => "Steam",
			Self::Desktop => "Desktop entries",
			Self::Lutris => "Lutris",
			Self::Heroic => "Heroic",
			Self::Epic => "Epic Games Launcher",
			Self::Bottles => "Bottles",
			Self::Faugus => "Faugus Launcher",
		}
	}

	/// Short name used to tell apart equal titles from different launchers.
	pub fn short_label(self) -> &'static str {
		match self {
			Self::Desktop => "Desktop",
			Self::Epic => "Epic",
			Self::Faugus => "Faugus",
			other => other.label(),
		}
	}
}

impl ApplicationScannerConfig {
	pub fn kind(&self) -> ScannerKind {
		match self {
			Self::Steam(_) => ScannerKind::Steam,
			Self::Desktop(_) => ScannerKind::Desktop,
			Self::Lutris(_) => ScannerKind::Lutris,
			Self::Heroic(_) => ScannerKind::Heroic,
			Self::Epic(_) => ScannerKind::Epic,
			Self::Bottles(_) => ScannerKind::Bottles,
			Self::Faugus(_) => ScannerKind::Faugus,
		}
	}

	/// Frame limit overrides applied to every discovered application.
	pub fn frame_limit(&self) -> &crate::session::frame_limit::FrameLimitOverride {
		match self {
			Self::Steam(config) => &config.frame_limit,
			Self::Desktop(config) => &config.frame_limit,
			Self::Lutris(config) => &config.frame_limit,
			Self::Heroic(config) => &config.frame_limit,
			Self::Epic(config) => &config.frame_limit,
			Self::Bottles(config) => &config.frame_limit,
			Self::Faugus(config) => &config.frame_limit,
		}
	}

	/// Paired preparation commands applied to every discovered application.
	pub fn prep_commands(&self) -> &[crate::session::application::PrepCommand] {
		match self {
			Self::Steam(config) => &config.prep_command,
			Self::Desktop(config) => &config.prep_command,
			Self::Lutris(config) => &config.prep_command,
			Self::Heroic(config) => &config.prep_command,
			Self::Epic(config) => &config.prep_command,
			Self::Bottles(config) => &config.prep_command,
			Self::Faugus(config) => &config.prep_command,
		}
	}

	/// Extra environment variables applied to every discovered application.
	pub fn env(&self) -> &std::collections::BTreeMap<String, String> {
		match self {
			Self::Steam(config) => &config.env,
			Self::Desktop(config) => &config.env,
			Self::Lutris(config) => &config.env,
			Self::Heroic(config) => &config.env,
			Self::Epic(config) => &config.env,
			Self::Bottles(config) => &config.env,
			Self::Faugus(config) => &config.env,
		}
	}

	/// The location this scanner reads, for display.
	pub fn root(&self) -> String {
		match self {
			Self::Steam(config) => config.library.display().to_string(),
			Self::Lutris(config) => config.pga_db.display().to_string(),
			Self::Heroic(config) => config.config_dir.display().to_string(),
			Self::Epic(config) => config.data_dir.display().to_string(),
			Self::Bottles(config) => config.data_dir.display().to_string(),
			Self::Faugus(config) => config.data_dir.display().to_string(),
			Self::Desktop(config) => config
				.directories
				.iter()
				.map(|directory| directory.display().to_string())
				.collect::<Vec<_>>()
				.join(", "),
		}
	}

	/// The folders in which the launcher keeps what this scanner reads, as they are on the disk.
	pub(crate) fn folders(&self) -> Vec<PathBuf> {
		let folders: Vec<&std::path::Path> = match self {
			Self::Steam(config) => vec![&config.library],
			Self::Desktop(config) => config.directories.iter().map(PathBuf::as_path).collect(),
			Self::Lutris(config) => vec![crate::durable::directory(&config.pga_db)],
			Self::Heroic(config) => vec![&config.config_dir],
			Self::Epic(config) => std::iter::once(config.data_dir.as_path())
				.chain(config.cache_dir.as_deref())
				.collect(),
			Self::Bottles(config) => vec![&config.data_dir],
			Self::Faugus(config) => vec![&config.data_dir],
		};
		let folders = folders.into_iter();
		folders
			.filter_map(|folder| expand_path_for(folder, self.profile()))
			.collect()
	}

	/// Run the scanner. Blocking: call it from the library worker only.
	pub(crate) fn scan(&self, icons: &mut icons::IconIndex) -> SourceScan {
		match self {
			Self::Steam(config) => steam::scan(config),
			Self::Desktop(config) => desktop::scan(config, icons),
			Self::Lutris(config) => lutris::scan(config),
			Self::Heroic(config) => heroic::scan(config),
			Self::Epic(config) => epic::scan(config),
			Self::Bottles(config) => bottles::scan(config),
			Self::Faugus(config) => faugus::scan(config),
		}
	}

	/// Files and directories whose changes can change this scanner's result.
	pub(crate) fn watch_targets(&self) -> Vec<watch::WatchTarget> {
		match self {
			Self::Steam(config) => steam::watch_targets(config),
			Self::Desktop(config) => desktop::watch_targets(config),
			Self::Lutris(config) => lutris::watch_targets(config),
			Self::Heroic(config) => heroic::watch_targets(config),
			Self::Epic(config) => epic::watch_targets(config),
			Self::Bottles(config) => bottles::watch_targets(config),
			Self::Faugus(config) => faugus::watch_targets(config),
		}
	}

	/// Digest of this scanner's configuration. Results retained across a
	/// restart are reused only under the configuration that produced them,
	/// so an edited command template never resurrects stale commands.
	pub(crate) fn digest(&self) -> String {
		use sha2::{Digest, Sha256};
		let text = serde_json::to_string(self).unwrap_or_default();
		hex::encode(&Sha256::digest(text.as_bytes())[..16])
	}
}

/// One application found by a scanner.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Discovered {
	/// Launcher-native identity, unique per launcher: Steam app ID, Lutris
	/// slug, Heroic `runner/app_name`, Epic `namespace:item`, Bottles program ID, Faugus game ID,
	/// desktop file ID.
	pub native_id: String,
	pub application: ApplicationConfig,
	/// Further images to try, in order, when `application.boxart` is missing
	/// or cannot be decoded.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub artwork_fallbacks: Vec<PathBuf>,
	/// Which of these are icons of installed programs that a launcher in a console named. They are
	/// here by their paths without links, and no other file counts for them.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub icons_in_place: Vec<PathBuf>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub artwork_origin: Option<ArtworkOrigin>,
	/// Other identities of the same application (`lutris:id:42`), which
	/// launcher shortcuts may refer to.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub aliases: Vec<String>,
	/// Identity of the application a shortcut starts through its launcher
	/// (a desktop entry running `steam://rungameid/620` is `steam:620`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub launches: Option<String>,
}

impl Discovered {
	pub(crate) fn new(native_id: impl Into<String>, application: ApplicationConfig) -> Self {
		Self {
			native_id: native_id.into(),
			application,
			artwork_fallbacks: Vec::new(),
			icons_in_place: Vec::new(),
			artwork_origin: None,
			aliases: Vec::new(),
			launches: None,
		}
	}

	/// Set the box art from ordered candidates that exist on disk.
	pub(crate) fn with_artwork(mut self, mut candidates: Vec<PathBuf>, origin: ArtworkOrigin) -> Self {
		if candidates.is_empty() {
			return self;
		}
		self.application.boxart = Some(candidates.remove(0));
		self.artwork_fallbacks = candidates;
		self.artwork_origin = Some(origin);
		self
	}
}

/// Why a unit could not be read. Either way its previous entries are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnitError {
	/// The location is missing or not accessible (unmounted drive,
	/// permissions, I/O error). Retried by the periodic check.
	Unavailable(String),
	/// The metadata exists but cannot be parsed, typically because the
	/// launcher is rewriting it. Retried shortly.
	Corrupt(String),
}

impl UnitError {
	pub(crate) fn message(&self) -> &str {
		match self {
			Self::Unavailable(message) | Self::Corrupt(message) => message,
		}
	}

	/// Classify an I/O error: a missing file is unavailable; data that
	/// reads but does not parse is corrupt.
	pub(crate) fn io(context: impl std::fmt::Display, error: &std::io::Error) -> Self {
		Self::Unavailable(format!("{context}: {error}"))
	}
}

/// Result of one unit.
#[derive(Debug)]
pub(crate) struct Unit {
	/// Stable name of the unit within its scanner (a path).
	pub key: String,
	pub result: Result<Vec<Discovered>, UnitError>,
	/// Native IDs whose metadata could not be read this time; their previous
	/// entries are kept (a single half-written Steam manifest must not drop
	/// that game).
	pub retain: Vec<String>,
	/// What the launcher still has to download, by native ID.
	pub updates: GameUpdates,
}

impl Unit {
	pub(crate) fn ok(key: impl Into<String>, entries: Vec<Discovered>) -> Self {
		Self {
			key: key.into(),
			result: Ok(entries),
			retain: Vec::new(),
			updates: GameUpdates::new(),
		}
	}

	pub(crate) fn failed(key: impl Into<String>, error: UnitError) -> Self {
		Self {
			key: key.into(),
			result: Err(error),
			retain: Vec::new(),
			updates: GameUpdates::new(),
		}
	}
}

/// Result of one scanner run.
#[derive(Debug, Default)]
pub(crate) struct SourceScan {
	/// Every unit the launcher currently lists. Units missing here were
	/// removed (for example a Steam library folder deleted in Steam), and
	/// their entries go with them.
	pub units: Vec<Unit>,
	/// The scanner could not even list its units (Steam root unreadable,
	/// `libraryfolders.vdf` half-written): every unit is kept as it was.
	pub failure: Option<UnitError>,
}

impl SourceScan {
	pub(crate) fn failed(error: UnitError) -> Self {
		Self {
			units: Vec::new(),
			failure: Some(error),
		}
	}

	/// Every application found, in unit order (tests).
	#[cfg(test)]
	pub(crate) fn applications(&self) -> Vec<ApplicationConfig> {
		self.units
			.iter()
			.filter_map(|unit| unit.result.as_ref().ok())
			.flatten()
			.map(|discovered| discovered.application.clone())
			.collect()
	}
}

/// The most games of one launcher in a console, whose files can name any number.
pub(crate) const MOST_IN_CONSOLE: usize = 5_000;
/// The most files of one kind that are read of a launcher in a console.
const MOST_FILES_IN_CONSOLE: usize = 64;

/// Whether a scanner with this `profile` has found enough.
fn is_full(profile: &Option<String>, found: usize) -> bool {
	profile.is_some() && found >= MOST_IN_CONSOLE
}

/// Keep what is found in a console within limits, because it goes to clients and stays in memory.
pub(crate) fn limit_console(scan: &mut SourceScan) {
	/// In bytes; no launcher has longer ones.
	const LONGEST_NAME: usize = 1 << 10;
	const LONGEST_COMMAND: usize = 32 << 10;
	let mut left = MOST_IN_CONSOLE;
	let mut dropped = 0;
	for entries in scan.units.iter_mut().filter_map(|unit| unit.result.as_mut().ok()) {
		let found = entries.len();
		entries.retain(|entry| {
			let names = [&entry.native_id, &entry.application.title].into_iter();
			let mut names = names.chain(&entry.aliases).chain(&entry.launches);
			let command: usize = entry.application.command.iter().map(String::len).sum();
			names.all(|name| name.len() <= LONGEST_NAME) && command <= LONGEST_COMMAND
		});
		entries.truncate(left);
		left -= entries.len();
		dropped += found - entries.len();
	}
	if dropped > 0 {
		tracing::warn!(
			dropped,
			"Ignoring games of a console with too many of them or too long names"
		);
	}
}

/// Expand `~` and environment variables in a configured path.
pub(crate) fn expand_path(path: &std::path::Path) -> Option<PathBuf> {
	let path = path.to_string_lossy();
	let path = shellexpand::full(&path).ok()?;
	Some(PathBuf::from(path.as_ref()))
}

/// A path that a scanner reads, with `~` and variables expanded. With a profile, a path in the
/// home folder moves into the profile's folder: the sandbox mounts the profile over the home
/// folder, so the launcher keeps its files there. A path outside the home folder stays.
pub(crate) fn expand_path_for(path: &std::path::Path, profile: Option<&str>) -> Option<PathBuf> {
	path_for(expand_path(path)?, profile)
}

/// [`expand_path_for`] for a path that needs no expansion.
pub(crate) fn path_for(path: PathBuf, profile: Option<&str>) -> Option<PathBuf> {
	let Some(profile) = profile else {
		return Some(path);
	};
	let profile_home = crate::sandbox::profiles::profile_dir(profile)
		.map_err(|e| tracing::warn!("{e}"))
		.ok()?;
	let home = dirs::home_dir()?;
	Some(in_profile(path, &home, &profile_home))
}

/// `path` with the home folder replaced by `profile_home`. A path in the profiles folder (the
/// profile's own folder, typed out) stays.
fn in_profile(path: PathBuf, home: &std::path::Path, profile_home: &std::path::Path) -> PathBuf {
	if profile_home.parent().is_some_and(|profiles| path.starts_with(profiles)) {
		return path;
	}
	match path.strip_prefix(home) {
		Ok(relative) if relative.as_os_str().is_empty() => profile_home.to_path_buf(),
		Ok(relative) => profile_home.join(relative),
		Err(_) => path,
	}
}

/// Identity a launcher command starts, when it is a shortcut to an
/// application another scanner owns: `steam://rungameid/<id>`,
/// `lutris:rungameid/<id>`, `lutris:rungame/<slug>`,
/// `heroic://launch/<runner>/<app>`, `heroic://launch?appName=..&runner=..`,
/// `bottles-cli run -b <bottle> -p <program>`, `faugus-launcher --game <id>` or
/// `com.epicgames.launcher://apps/<namespace>:<item>:<app>`.
pub(crate) fn launcher_target(command: &[String]) -> Option<String> {
	if let Some(target) = bottles_shortcut_target(command)
		.or_else(|| faugus::shortcut_target(command))
		.or_else(|| epic::shortcut_target(command))
	{
		return Some(target);
	}
	for argument in command {
		let argument = argument.trim();
		if let Some(rest) = argument.split("steam://rungameid/").nth(1) {
			let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
			if !id.is_empty() {
				return Some(format!("steam:{id}"));
			}
		}
		if let Some(rest) = argument.strip_prefix("lutris:rungameid/") {
			let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
			if !id.is_empty() {
				return Some(format!("lutris:id:{id}"));
			}
		}
		if let Some(rest) = argument.strip_prefix("lutris:rungame/") {
			let slug = rest.trim_end_matches('/');
			if !slug.is_empty() {
				return Some(format!("lutris:{slug}"));
			}
		}
		if let Some(rest) = argument.strip_prefix("heroic://launch") {
			if let Some(query) = rest.strip_prefix('?') {
				let params: std::collections::HashMap<String, String> =
					url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
				if let (Some(app), Some(runner)) = (params.get("appName"), params.get("runner")) {
					return Some(format!("heroic:{runner}/{app}"));
				}
			} else if let Some(path) = rest.strip_prefix('/') {
				let mut parts = path.splitn(2, '/');
				if let (Some(runner), Some(app)) = (parts.next(), parts.next())
					&& !runner.is_empty()
					&& !app.is_empty()
				{
					return Some(format!("heroic:{runner}/{}", app.trim_end_matches('/')));
				}
			}
		}
	}
	None
}

/// The program a Bottles desktop shortcut runs. Bottles writes them as
/// `bottles-cli run -p <program> -b <bottle>`, through `flatpak run
/// --command=bottles-cli com.usebottles.bottles` for the Flatpak.
fn bottles_shortcut_target(command: &[String]) -> Option<String> {
	let cli = command
		.iter()
		.position(|argument| argument.ends_with("bottles-cli") || argument == "--command=bottles-cli")?;
	let mut arguments = command[cli + 1..].iter().map(String::as_str);
	arguments.find(|argument| *argument == "run")?;
	let (mut bottle, mut program) = (None, None);
	while let Some(argument) = arguments.next() {
		match argument {
			"-b" | "--bottle" => bottle = arguments.next(),
			"-p" | "--program" => program = arguments.next(),
			"--" => break,
			_ => {},
		}
	}
	Some(bottles::program_alias(bottle?, program?))
}

#[cfg(test)]
pub(crate) mod tests {
	/// A temporary folder that is not in the home folder, where a path would mean the console's.
	pub(crate) fn outside_home() -> tempfile::TempDir {
		let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
		[std::env::temp_dir(), "/var/tmp".into(), "/dev/shm".into()]
			.into_iter()
			.filter_map(|folder| folder.canonicalize().ok())
			.filter(|folder| home.as_ref().is_none_or(|home| !folder.starts_with(home)))
			.find_map(|folder| tempfile::tempdir_in(folder).ok())
			.expect("a folder for temporary files outside the home folder")
	}

	#[test]
	fn paths_in_the_home_folder_move_into_the_profile() {
		use std::path::{Path, PathBuf};
		let home = Path::new("/home/alice");
		let profile = Path::new("/home/alice/.local/share/moonshine/profiles/bob");
		let moved = |path: &str| super::in_profile(PathBuf::from(path), home, profile);
		assert_eq!(moved("/home/alice/.config/heroic"), profile.join(".config/heroic"));
		assert_eq!(moved("/home/alice"), profile);
		// Outside the home folder, and in the profiles folder: no change.
		assert_eq!(moved("/mnt/games/Steam"), PathBuf::from("/mnt/games/Steam"));
		assert_eq!(moved("/home/alice2/x"), PathBuf::from("/home/alice2/x"));
		assert_eq!(
			moved("/home/alice/.local/share/moonshine/profiles/bob/.config/heroic"),
			profile.join(".config/heroic")
		);
		// Without a profile, only the expansion.
		assert_eq!(
			super::expand_path_for(Path::new("/mnt/x"), None),
			Some(PathBuf::from("/mnt/x"))
		);
		assert_eq!(super::expand_path_for(Path::new("~/x"), Some("../evil")), None);
	}

	use super::*;

	/// A program in a console can write any launcher's files.
	#[test]
	fn a_launcher_in_a_console_has_a_limited_number_of_games() {
		let directory = outside_home();
		let root = directory.path();
		let games = MOST_IN_CONSOLE + 100;
		let heroic: Vec<_> = (0..games)
			.map(|index| serde_json::json!({ "app_name": format!("g{index}"), "title": "G", "runner": "legendary", "is_installed": true }))
			.collect();
		std::fs::create_dir_all(root.join("store_cache")).unwrap();
		for store in ["legendary", "nile"] {
			std::fs::write(
				root.join(format!("store_cache/{store}_library.json")),
				serde_json::json!({ "library": heroic }).to_string(),
			)
			.unwrap();
		}
		let faugus: Vec<_> = (0..games)
			.map(|index| serde_json::json!({ "gameid": format!("g{index}"), "title": "G" }))
			.collect();
		std::fs::write(root.join("games.json"), serde_json::Value::from(faugus).to_string()).unwrap();
		for (kind, folder) in [("heroic", "config_dir"), ("faugus", "data_dir")] {
			let found = |console: &str| {
				let text = format!("type = '{kind}'\n{folder} = {root:?}\ncommand = ['x']\n{console}");
				let scanner: ApplicationScannerConfig = toml::from_str(&text).unwrap();
				let mut scan = scanner.scan(&mut icons::IconIndex::with_roots(Vec::new()));
				if scanner.profile().is_some() {
					limit_console(&mut scan);
				}
				scan.applications().len()
			};
			assert_eq!(found("console = 'alex'"), MOST_IN_CONSOLE, "{kind}");
			assert!(found("") >= games, "{kind}: no limit for this PC's own");
		}

		let game = |title: String| {
			Discovered::new(
				"g",
				ApplicationConfig {
					title,
					..Default::default()
				},
			)
		};
		let mut scan = SourceScan {
			units: vec![Unit::ok("unit", vec![game("G".repeat(2_000)), game("G".into())])],
			failure: None,
		};
		limit_console(&mut scan);
		assert_eq!(scan.applications().len(), 1);
	}

	#[test]
	fn recognizes_launcher_shortcuts() {
		let target = |command: &[&str]| launcher_target(&command.iter().map(|s| s.to_string()).collect::<Vec<_>>());
		assert_eq!(
			target(&["/usr/bin/steam", "steam://rungameid/620"]),
			Some("steam:620".into())
		);
		assert_eq!(
			target(&["env", "steam", "-silent", "steam://rungameid/1091500/"]),
			Some("steam:1091500".into())
		);
		assert_eq!(target(&["lutris", "lutris:rungameid/42"]), Some("lutris:id:42".into()));
		assert_eq!(target(&["lutris", "lutris:rungame/quake"]), Some("lutris:quake".into()));
		assert_eq!(
			target(&["xdg-open", "heroic://launch/legendary/Fortnite"]),
			Some("heroic:legendary/Fortnite".into())
		);
		assert_eq!(
			target(&["heroic", "heroic://launch?appName=abc&runner=gog"]),
			Some("heroic:gog/abc".into())
		);
		assert_eq!(
			target(&["bottles-cli", "run", "-p", "Hades", "-b", "Gaming", "--", "%u"]),
			Some("bottles:program:Gaming/Hades".into())
		);
		assert_eq!(
			target(&[
				"flatpak",
				"run",
				"--command=bottles-cli",
				"com.usebottles.bottles",
				"run",
				"-b",
				"Gaming",
				"-p",
				"Hades"
			]),
			Some("bottles:program:Gaming/Hades".into())
		);
		assert_eq!(target(&["bottles-cli", "run", "-b", "Gaming"]), None);
		assert_eq!(target(&["/usr/bin/firefox", "%u"]), None);
		assert_eq!(target(&["steam", "steam://open/bigpicture"]), None);
	}
}
