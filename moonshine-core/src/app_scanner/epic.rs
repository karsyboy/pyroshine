//! Epic Games Launcher (EGL v2, the Linux launcher): the games it installed.
//!
//! Ported from upstream Moonshine's Epic scanner (moonshine#292, by Antonio
//! Mancini) onto the fork's unit/catalog model.
//!
//! The launcher appends a line to `installations.jsonl` on every install, update
//! and uninstall, and keeps a catalog cache per environment with titles, release
//! app names and the md5 of each catalog image, the cached images named by that
//! md5. Games start through the launcher's deep link, so it keeps handling login,
//! updates and cloud saves.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::watch::{Filter, WatchTarget};
use super::{ArtworkOrigin, Discovered, MOST_FILES_IN_CONSOLE, SourceScan, Unit, UnitError, expand_path_for, is_full};
use crate::session::application::{ApplicationConfig, PrepCommand};
use crate::untrusted::{LAUNCHER_FILE, read_text};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpicApplicationScannerConfig {
	/// Path to the Epic Games Launcher data directory (ie. `~/.local/share/com.epicgames.eglv2`).
	#[serde(default = "default_data_dir")]
	pub data_dir: PathBuf,

	/// Path to the launcher's cache directory, which holds its image cache (ie.
	/// `~/.cache/com.epicgames.eglv2`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_dir: Option<PathBuf>,

	/// The command to run.
	pub command: Vec<String>,

	/// Commands to run before launching each scanned application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,

	/// Commands to run after each scanned application's session ends.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,

	/// Paired host preparation and rollback for each discovered application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub prep_command: Vec<PrepCommand>,

	/// systemd StandardOutput value for launched applications.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// systemd StandardError value for launched applications.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds to wait for each scanned application to reach an active state after launch.
	#[serde(default = "crate::session::application::default_launch_timeout")]
	pub launch_timeout_secs: u64,

	/// Overrides of `[frame_limit]` for each discovered application.
	#[serde(flatten)]
	pub frame_limit: crate::session::frame_limit::FrameLimitOverride,

	/// Extra environment variables for each discovered application. They
	/// override the variables Pyroshine sets, such as `DISPLAY`.
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub env: std::collections::BTreeMap<String, String>,

	/// The console of the scanned applications (see `ApplicationConfig::profile`). The scanner
	/// reads the launcher's data and cache in the console's home folder: a path in the home
	/// folder means the same path there.
	#[serde(rename = "console", alias = "profile")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
}

/// The log of installed games, one JSON object per line.
const INSTALLATIONS_FILE: &str = "installations.jsonl";

/// The directory, inside the data directory, holding a directory per launcher environment.
const CATALOG_DIR: &str = "cache";

/// The file name of the catalog cache the launcher keeps for each environment.
const CATALOG_FILE: &str = "catalog-cache.json";

/// The directory, inside the cache directory, of the images the launcher's UI has shown.
const IMAGES_DIR: &str = "images";

/// The deep link prefix; the rest is the URL-encoded `namespace:item:app` and a query.
const DEEP_LINK: &str = "com.epicgames.launcher://apps/";

/// Image types that make good box art, most suitable first.
const BOXART_TYPES: [&str; 5] = [
	"DieselGameBoxTall",
	"DieselGameBox",
	"OfferImageTall",
	"OfferImageWide",
	"Thumbnail",
];

/// Image formats the launcher caches box art in.
const BOXART_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "ico"];

fn default_data_dir() -> PathBuf {
	dirs::data_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("com.epicgames.eglv2")
}

fn default_cache_dir() -> PathBuf {
	dirs::cache_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("com.epicgames.eglv2")
}

/// A line of `installations.jsonl`.
///
/// The last line for an installation wins; an uninstall leaves a tombstone.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Installation {
	#[serde(default)]
	installation_id: Option<String>,

	#[serde(default)]
	complete: bool,

	#[serde(default)]
	deleted: bool,

	#[serde(default)]
	namespace: Option<String>,

	#[serde(default)]
	item_id: Option<String>,

	#[serde(default)]
	artifact_id: Option<String>,

	#[serde(default)]
	platform: Option<String>,

	/// Set on add-ons (DLC), which the launcher launches through their base game.
	#[serde(default)]
	parent_installation_id: Option<String>,

	/// Set on Fab content, which is not a launchable game.
	#[serde(default)]
	is_fab: bool,

	/// The time the launcher wrote this line, used to pick the newest install.
	#[serde(default)]
	written_at: Option<String>,

	#[serde(default)]
	dir: Option<String>,
}

/// The parts of `catalog-cache.json` Pyroshine needs.
#[derive(Debug, Deserialize)]
struct CatalogCache {
	#[serde(default)]
	items: HashMap<String, CatalogEntry>,
}

#[derive(Debug, Deserialize)]
struct CatalogEntry {
	#[serde(default)]
	item: Option<CatalogItem>,
}

#[derive(Debug, Deserialize)]
struct CatalogItem {
	#[serde(default)]
	title: Option<String>,

	#[serde(default, rename = "keyImages")]
	key_images: Vec<KeyImage>,

	/// The launcher names an installed game by its release `appId`, which is not the artifact id.
	#[serde(default, rename = "releaseInfo")]
	release_info: Vec<ReleaseInfo>,

	/// Set on add-ons (DLC) to the item they belong to.
	#[serde(default, rename = "mainGameItem")]
	main_game_item: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ReleaseInfo {
	#[serde(default, rename = "appId")]
	app_id: Option<String>,

	#[serde(default)]
	platform: Vec<String>,
}

/// A catalog image. The launcher caches the ones its UI has shown, keyed by their md5.
#[derive(Debug, Deserialize)]
struct KeyImage {
	#[serde(default, rename = "type")]
	kind: String,

	#[serde(default)]
	md5: Option<String>,
}

/// Scan the installations log as one unit.
///
/// A missing log means the launcher is not installed or has installed nothing (no
/// games). A log that cannot be read is an error of the unit, so its games are kept
/// until a retry succeeds. Lines that do not parse are skipped: the first line is a
/// header, and a torn write leaves a partial line behind.
///
/// The catalog caches and the image cache only add titles, deep-link names and art.
/// One that cannot be read leaves the games listed under their install folder name.
pub(crate) fn scan(config: &EpicApplicationScannerConfig) -> SourceScan {
	let Some(data_dir) = expand_path_for(&config.data_dir, config.profile.as_deref()) else {
		return SourceScan::failed(UnitError::Unavailable(format!(
			"Cannot expand the Epic Games Launcher data directory {}",
			config.data_dir.display()
		)));
	};
	let installations_path = data_dir.join(INSTALLATIONS_FILE);
	let key = installations_path.display().to_string();

	let contents = match read_text(&installations_path, LAUNCHER_FILE) {
		Ok(contents) => contents,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			tracing::debug!(
				"Epic Games Launcher installations not found at {:?}, no Epic games will be scanned.",
				installations_path
			);
			return SourceScan {
				units: vec![Unit::ok(key, Vec::new())],
				failure: None,
			};
		},
		Err(error) => {
			return SourceScan {
				units: vec![Unit::failed(key, UnitError::io(installations_path.display(), &error))],
				failure: None,
			};
		},
	};

	let mut catalogs = catalog_paths(&data_dir);
	if config.profile.is_some() {
		catalogs.truncate(MOST_FILES_IN_CONSOLE);
	}
	let catalog = read_catalogs(&catalogs);
	let images = cache_images_dir(config)
		.map(|directory| index_images(&directory))
		.unwrap_or_default();

	// Read the log in a stable order, newest first, so the install that wins a
	// duplicate is the same on every scan.
	let mut installations: Vec<Installation> = parse_installations(&contents, &installations_path)
		.into_values()
		.collect();
	installations.sort_by(|left, right| {
		right
			.written_at
			.cmp(&left.written_at)
			.then_with(|| left.installation_id.cmp(&right.installation_id))
	});

	let mut applications = Vec::new();
	let mut releases = HashSet::new();
	let mut ids = HashSet::new();
	for installation in &installations {
		if is_full(&config.profile, applications.len()) {
			break;
		}
		let Some(game) = Game::of(installation, &catalog) else {
			continue;
		};
		// The same game can be recorded under more than one installation id
		// (for example after a move), so keep the newest one only.
		let item = format!("{}:{}", game.namespace, game.item_id);
		let release = format!("{item}:{}", game.app_name);
		if !releases.insert(release.clone()) {
			continue;
		}
		// The item is the game, whatever release name the catalog gives it later.
		// A second release of the same item (another platform) keeps its own entry.
		let native_id = if ids.insert(item.clone()) { item } else { release };
		let boxart = game
			.catalog_item
			.map(|item| find_boxart(&images, item))
			.unwrap_or_default();
		applications
			.push(Discovered::new(native_id, game.application(config)).with_artwork(boxart, ArtworkOrigin::Launcher));
	}

	tracing::debug!("Scanned {} installed Epic games.", applications.len());

	SourceScan {
		units: vec![Unit::ok(key, applications)],
		failure: None,
	}
}

/// An installed game, as the launcher's deep links name it.
struct Game<'a> {
	namespace: &'a str,
	item_id: &'a str,
	artifact_id: &'a str,
	app_name: String,
	install_dir: &'a str,
	catalog_item: Option<&'a CatalogItem>,
}

impl<'a> Game<'a> {
	/// `None` for what is no game of its own: unfinished installations, add-ons
	/// and Fab assets.
	fn of(installation: &'a Installation, catalog: &'a HashMap<String, CatalogItem>) -> Option<Self> {
		if !installation.complete || installation.parent_installation_id.is_some() || installation.is_fab {
			return None;
		}
		let namespace = installation.namespace.as_deref()?;
		let item_id = installation.item_id.as_deref()?;
		let artifact_id = installation.artifact_id.as_deref()?;
		let catalog_item = catalog.get(item_id);
		// A catalog add-on is launched through its base game as well.
		if catalog_item.is_some_and(|item| !item.main_game_item.is_null()) {
			return None;
		}
		// The launcher names a release by its own app id (the `releaseInfo`
		// entry for the installed platform), which is not the artifact id.
		let app_name = release_app_name(catalog_item, installation.platform.as_deref()).unwrap_or_else(|| {
			// The artifact id is a last resort: it is not the launcher's name for
			// the release, so the deep link may not start the game. The catalog
			// caches are watched, so the next scan after the launcher refreshes
			// one corrects the link.
			tracing::warn!(
				"The Epic catalog cache has no app name for {namespace}:{item_id}; its deep link uses the artifact id \
				 {artifact_id:?}, which may not start the game."
			);
			artifact_id.to_string()
		});
		Some(Self {
			namespace,
			item_id,
			artifact_id,
			app_name,
			install_dir: installation.dir.as_deref().unwrap_or_default(),
			catalog_item,
		})
	}

	/// The catalog's title, or the name of the install folder.
	fn title(&self) -> String {
		let catalog_title = self.catalog_item.and_then(|item| item.title.as_deref()).map(str::trim);
		let folder = || Path::new(self.install_dir).file_name().and_then(|name| name.to_str());
		catalog_title
			.filter(|title| !title.is_empty())
			.or_else(folder)
			.unwrap_or("Epic game")
			.to_string()
	}

	fn application(&self, config: &EpicApplicationScannerConfig) -> ApplicationConfig {
		let title = self.title();
		let app_id = format!(
			"{}%3A{}%3A{}",
			encode_component(self.namespace),
			encode_component(self.item_id),
			encode_component(&self.app_name)
		);
		let command = config
			.command
			.iter()
			.map(|arg| {
				arg.replace("{app_id}", &app_id)
					.replace("{namespace}", self.namespace)
					.replace("{item_id}", self.item_id)
					.replace("{artifact_id}", self.artifact_id)
					.replace("{app_name}", &self.app_name)
					.replace("{install_dir}", self.install_dir)
					.replace("{name}", &title)
			})
			.collect();
		ApplicationConfig {
			title,
			pre_command: config.pre_command.clone(),
			post_command: config.post_command.clone(),
			prep_command: config.prep_command.clone(),
			command,
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			launch_timeout_secs: config.launch_timeout_secs,
			frame_limit: config.frame_limit.clone(),
			gamepad: Default::default(),
			env: config.env.clone(),
			profile: config.profile.clone(),
			host_gamepads: false,
			..Default::default()
		}
	}
}

/// The installations log, the catalog cache of each environment and the image cache.
pub(crate) fn watch_targets(config: &EpicApplicationScannerConfig) -> Vec<WatchTarget> {
	let Some(data_dir) = expand_path_for(&config.data_dir, config.profile.as_deref()) else {
		return Vec::new();
	};
	let catalogs = data_dir.join(CATALOG_DIR);
	// A new environment appears as a directory in the catalog directory.
	let mut targets = vec![
		WatchTarget::directory(data_dir.clone(), Filter::Names(&[INSTALLATIONS_FILE])),
		WatchTarget::directory(catalogs.clone(), Filter::Names(&[])).with_subdirectories(),
	];
	let mut environments: Vec<PathBuf> = std::fs::read_dir(&catalogs)
		.map(|entries| {
			entries
				.flatten()
				.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
				.map(|entry| entry.path())
				.collect()
		})
		.unwrap_or_default();
	environments.sort();
	targets.extend(
		environments
			.into_iter()
			.map(|environment| WatchTarget::directory(environment, Filter::Names(&[CATALOG_FILE]))),
	);
	// The launcher downloads box art after the game is installed; art matters
	// rarely and changes often, so only the directory itself is compared.
	if let Some(images) = cache_images_dir(config) {
		targets.push(WatchTarget::probe(images));
	}
	targets
}

/// Identity of the Epic game a launcher deep link starts
/// (`com.epicgames.launcher://apps/<namespace>%3A<item>%3A<app>?action=launch`).
pub(crate) fn shortcut_target(command: &[String]) -> Option<String> {
	command.iter().find_map(|argument| {
		let rest = argument.trim().split(DEEP_LINK).nth(1)?;
		let app_id = rest.split(['?', '#']).next()?;
		let decoded: String = url::form_urlencoded::parse(format!("x={app_id}").as_bytes())
			.next()
			.map(|(_, value)| value.into_owned())?;
		let mut parts = decoded.split(':');
		let (namespace, item) = (parts.next()?, parts.next()?);
		(!namespace.is_empty() && !item.is_empty()).then(|| format!("epic:{namespace}:{item}"))
	})
}

/// Parse the installations log, keeping the last line for each installation.
fn parse_installations(contents: &str, path: &Path) -> HashMap<String, Installation> {
	let mut installations: HashMap<String, Installation> = HashMap::new();

	for (index, line) in contents.lines().enumerate() {
		let line = line.trim();
		if line.is_empty() {
			continue;
		}

		let installation: Installation = match serde_json::from_str(line) {
			Ok(installation) => installation,
			Err(e) => {
				tracing::debug!(
					"Skipping line {} of the Epic installations log {:?}: {e}",
					index + 1,
					path
				);
				continue;
			},
		};

		let Some(installation_id) = &installation.installation_id else {
			continue;
		};

		if installation.deleted {
			installations.remove(installation_id);
		} else {
			installations.insert(installation_id.clone(), installation);
		}
	}

	installations
}

/// Find the catalog cache of each launcher environment.
fn catalog_paths(data_dir: &Path) -> Vec<PathBuf> {
	let mut paths: Vec<PathBuf> = std::fs::read_dir(data_dir.join(CATALOG_DIR))
		.map(|entries| {
			entries
				.flatten()
				.map(|entry| entry.path().join(CATALOG_FILE))
				.filter(|path| path.is_file())
				.collect()
		})
		.unwrap_or_default();

	// Directory order is arbitrary, so sort for a stable catalog.
	paths.sort();
	paths
}

/// Read the catalog entries that have a title or art to offer.
///
/// An item in more than one environment's catalog takes the entry of the last
/// one, unless that entry has no releases and an earlier one has: the releases
/// give the deep link its app name.
fn read_catalogs(paths: &[PathBuf]) -> HashMap<String, CatalogItem> {
	let mut items: HashMap<String, CatalogItem> = HashMap::new();

	for path in paths {
		let contents = match read_text(path, LAUNCHER_FILE) {
			Ok(contents) => contents,
			Err(e) => {
				tracing::warn!("Failed to read Epic catalog cache {:?}: {e}", path);
				continue;
			},
		};

		let cache: CatalogCache = match serde_json::from_str(&contents) {
			Ok(cache) => cache,
			Err(e) => {
				tracing::warn!("Failed to parse Epic catalog cache {:?}: {e}", path);
				continue;
			},
		};

		for (item_id, entry) in cache.items {
			let Some(item) = entry.item else {
				continue;
			};
			let useful =
				item.title.as_deref().is_some_and(|title| !title.trim().is_empty()) || !item.key_images.is_empty();
			let loses_releases = item.release_info.is_empty()
				&& items
					.get(&item_id)
					.is_some_and(|earlier| !earlier.release_info.is_empty());
			if useful && !loses_releases {
				items.insert(item_id, item);
			}
		}
	}

	items
}

/// The launcher's own name for an installed release, or `None` when the catalog
/// has none.
///
/// This is the `appId` of the matching `releaseInfo` entry, not the artifact id
/// from the installations log. The deep link needs the former: Fortnite, for
/// example, is `fn:4fe75bbc…:Fortnite`, while its artifact id is a hash. When no
/// release lists the installed platform, the first release with an app id is
/// the best guess.
fn release_app_name(item: Option<&CatalogItem>, platform: Option<&str>) -> Option<String> {
	let item = item?;

	let matching = platform.and_then(|platform| {
		item.release_info.iter().find(|release| {
			release
				.platform
				.iter()
				.any(|release| release.eq_ignore_ascii_case(platform))
		})
	});
	if matching.is_none() && !item.release_info.is_empty() {
		tracing::debug!(
			"No Epic release of {:?} lists the installed platform {platform:?}; using the first release with an app id.",
			item.title
		);
	}

	matching
		.into_iter()
		.chain(item.release_info.iter())
		.filter_map(|release| release.app_id.as_deref())
		.find(|app_name| !app_name.is_empty())
		.map(str::to_string)
}

/// Percent-encode one component of a deep link.
fn encode_component(value: &str) -> String {
	let mut encoded = String::with_capacity(value.len());

	for byte in value.bytes() {
		match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => encoded.push(byte as char),
			_ => encoded.push_str(&format!("%{byte:02X}")),
		}
	}

	encoded
}

/// The directory in which the launcher caches the images its UI has shown. With a
/// profile, the launcher keeps its cache in the profile's home too.
fn cache_images_dir(config: &EpicApplicationScannerConfig) -> Option<PathBuf> {
	let cache = config.cache_dir.clone().unwrap_or_else(default_cache_dir);
	expand_path_for(&cache, config.profile.as_deref()).map(|cache| cache.join(IMAGES_DIR))
}

/// Whether a path is an image the launcher caches box art in.
fn is_boxart(path: &Path) -> bool {
	path.extension()
		.and_then(|extension| extension.to_str())
		.is_some_and(|extension| {
			BOXART_EXTENSIONS
				.iter()
				.any(|supported| supported.eq_ignore_ascii_case(extension))
		})
}

/// Index the cached images by their file name, which is the md5 from the catalog.
fn index_images(directory: &Path) -> HashMap<String, PathBuf> {
	let mut images = HashMap::new();

	let Ok(entries) = std::fs::read_dir(directory) else {
		return images;
	};

	for entry in entries.flatten() {
		let path = entry.path();
		if !is_boxart(&path) {
			continue;
		}
		let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
			continue;
		};
		images.insert(stem.to_ascii_lowercase(), path);
	}

	images
}

/// The images the launcher has already cached for an item, most box-art-like first.
///
/// Portrait art fits a client's box art area best, so it is preferred; an image
/// type this list does not know about is still better than none. The launcher
/// only caches what its UI has shown, so a miss is normal: the catalog then makes
/// art for the title.
fn find_boxart(images: &HashMap<String, PathBuf>, item: &CatalogItem) -> Vec<PathBuf> {
	let rank = |image: &KeyImage| {
		BOXART_TYPES
			.iter()
			.position(|kind| *kind == image.kind)
			.unwrap_or(BOXART_TYPES.len())
	};
	let mut ranked: Vec<&KeyImage> = item.key_images.iter().collect();
	// A stable sort keeps the catalog's order among images of the same type.
	ranked.sort_by_key(|image| rank(image));

	let mut candidates = Vec::new();
	for path in ranked.into_iter().filter_map(|image| cached_image(images, image)) {
		if !candidates.contains(&path) {
			candidates.push(path);
		}
	}
	candidates
}

fn cached_image(images: &HashMap<String, PathBuf>, image: &KeyImage) -> Option<PathBuf> {
	let md5 = image.md5.as_deref()?;
	images.get(&md5.to_ascii_lowercase()).cloned()
}

#[cfg(test)]
mod tests {
	use std::fs;

	use tempfile::tempdir;

	use super::*;
	use crate::app_scanner::{ApplicationScannerConfig, launcher_target, watch};

	/// A scanner for `data_dir`, with its image cache next to it, so no test
	/// reads the real cache.
	fn scanner_config(data_dir: PathBuf) -> EpicApplicationScannerConfig {
		EpicApplicationScannerConfig {
			cache_dir: Some(data_dir.join("launcher-cache")),
			data_dir,
			command: vec![
				"epic-games-launcher".to_string(),
				"com.epicgames.launcher://apps/{app_id}?action=launch&silent=true".to_string(),
			],
			pre_command: vec![],
			post_command: vec![],
			prep_command: vec![],
			stdout: None,
			stderr: None,
			launch_timeout_secs: 2,
			frame_limit: Default::default(),
			env: Default::default(),
			profile: None,
		}
	}

	fn write_installations(data_dir: &Path, lines: &[&str]) {
		let path = data_dir.join(INSTALLATIONS_FILE);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, lines.join("\n")).unwrap();
	}

	fn write_catalog(data_dir: &Path, environment: &str, contents: &str) {
		let path = data_dir.join(CATALOG_DIR).join(environment).join(CATALOG_FILE);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, contents).unwrap();
	}

	fn entries(config: &EpicApplicationScannerConfig) -> Vec<Discovered> {
		let result = scan(config);
		assert!(result.failure.is_none());
		result.units[0].result.clone().unwrap()
	}

	fn titles(entries: &[Discovered]) -> Vec<&str> {
		entries.iter().map(|entry| entry.application.title.as_str()).collect()
	}

	#[test]
	fn scans_complete_installations_with_their_title() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"version":1,"writtenAt":"2026-01-01T00:00:00Z","entries":2}"#,
				r#"{"installationId":"a","complete":true,"dir":"/games/NobodyWantsToDie","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
				r#"{"installationId":"b","complete":false,"dir":"/games/Downloading","platform":"Windows","namespace":"ns2","itemId":"item2","artifactId":"art2"}"#,
			],
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{"item":{"item":{"id":"item","title":"Nobody Wants to Die"}}}}"#,
		);

		let entries = entries(&scanner_config(data_dir.to_path_buf()));

		assert_eq!(titles(&entries), ["Nobody Wants to Die"]);
		assert_eq!(entries[0].native_id, "ns:item");
		assert_eq!(
			entries[0].application.command,
			[
				"epic-games-launcher",
				"com.epicgames.launcher://apps/ns%3Aitem%3Aart?action=launch&silent=true",
			]
		);
		assert!(!entries[0].application.host_gamepads);
	}

	#[test]
	fn the_installed_release_names_the_deep_link() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Linux","namespace":"ns","itemId":"item","artifactId":"artifact-hash"}"#,
			],
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{"item":{"item":{"title":"Game","releaseInfo":[{"appId":"WindowsApp","platform":["Windows"]},{"appId":"My App/2","platform":["Linux"]}]}}}}"#,
		);

		let entries = entries(&scanner_config(data_dir.to_path_buf()));

		// The Linux release, with every reserved character of the app id encoded.
		assert_eq!(
			entries[0].application.command[1],
			"com.epicgames.launcher://apps/ns%3Aitem%3AMy%20App%2F2?action=launch&silent=true"
		);
		assert_eq!(entries[0].native_id, "ns:item");
	}

	#[test]
	fn a_missing_or_blank_title_falls_back_to_the_install_folder() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/NobodyWantsToDie","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
				r#"{"installationId":"b","complete":true,"dir":"/games/Uncatalogued","platform":"Windows","namespace":"ns","itemId":"other","artifactId":"art"}"#,
			],
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{"item":{"item":{"title":"   ","keyImages":[{"type":"DieselGameBoxTall","md5":"missing"}]}}}}"#,
		);

		let mut titles: Vec<String> = entries(&scanner_config(data_dir.to_path_buf()))
			.into_iter()
			.map(|entry| entry.application.title)
			.collect();
		titles.sort();
		assert_eq!(titles, ["NobodyWantsToDie", "Uncatalogued"]);
	}

	#[test]
	fn skips_add_ons_fab_content_and_uninstalled_games() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"base","complete":true,"dir":"/games/Base","platform":"Windows","namespace":"ns","itemId":"base-item","artifactId":"base-art"}"#,
				r#"{"installationId":"dlc","complete":true,"parentInstallationId":"base","dir":"/games/Base/DLC","platform":"Windows","namespace":"ns","itemId":"dlc-item","artifactId":"dlc-art"}"#,
				r#"{"installationId":"fab","complete":true,"isFab":true,"dir":"/games/Fab","platform":"Windows","namespace":"ns","itemId":"fab-item","artifactId":"fab-art"}"#,
				r#"{"installationId":"catalog-dlc","complete":true,"dir":"/games/CatalogDlc","platform":"Windows","namespace":"ns","itemId":"catalog-dlc-item","artifactId":"catalog-dlc-art"}"#,
				r#"{"installationId":"gone","complete":true,"dir":"/games/Gone","platform":"Windows","namespace":"ns","itemId":"gone-item","artifactId":"gone-art"}"#,
				r#"{"installationId":"gone","deleted":true,"dir":"/games/Gone","platform":"Windows","namespace":"ns","itemId":"gone-item","artifactId":"gone-art"}"#,
				r#"{"installationId":"torn","complete":tr"#,
			],
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{
				"base-item":{"item":{"title":"Base Game"}},
				"dlc-item":{"item":{"title":"Add-on"}},
				"fab-item":{"item":{"title":"Fab Asset"}},
				"catalog-dlc-item":{"item":{"title":"Other Add-on","mainGameItem":{"id":"base-item"}}}
			}}"#,
		);

		assert_eq!(titles(&entries(&scanner_config(data_dir.to_path_buf()))), ["Base Game"]);
	}

	#[test]
	fn the_newest_installation_of_a_game_wins() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"old","complete":true,"dir":"/games/Old","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art","writtenAt":"2026-01-01T00:00:00Z"}"#,
				r#"{"installationId":"new","complete":true,"dir":"/games/Newest","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art","writtenAt":"2026-02-01T00:00:00Z"}"#,
			],
		);

		assert_eq!(titles(&entries(&scanner_config(data_dir.to_path_buf()))), ["Newest"]);
	}

	#[test]
	fn a_later_catalog_does_not_drop_the_releases_of_an_earlier_one() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"artifact-hash"}"#,
			],
		);
		// `dev` sorts before `prod`, so the `prod` entry comes last.
		write_catalog(
			data_dir,
			"dev",
			r#"{"items":{"item":{"item":{"title":"Game","releaseInfo":[{"appId":"GameApp","platform":["Windows"]}]}}}}"#,
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{"item":{"item":{"title":"Game (renamed)"}}}}"#,
		);

		let entries = entries(&scanner_config(data_dir.to_path_buf()));

		assert_eq!(titles(&entries), ["Game"]);
		assert_eq!(
			entries[0].application.command[1],
			"com.epicgames.launcher://apps/ns%3Aitem%3AGameApp?action=launch&silent=true"
		);
	}

	#[test]
	fn cached_box_art_is_ranked_by_image_type() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);
		write_catalog(
			data_dir,
			"prod",
			r#"{"items":{"item":{"item":{"title":"Game","keyImages":[
				{"type":"Unknown","md5":"FFEEDD"},
				{"type":"DieselGameBox","md5":"missing"},
				{"type":"Thumbnail","md5":"112233"},
				{"type":"DieselGameBoxTall","md5":"AABBCC"}
			]}}}}"#,
		);
		let config = scanner_config(data_dir.to_path_buf());
		let images = config.cache_dir.clone().unwrap().join(IMAGES_DIR);
		fs::create_dir_all(&images).unwrap();
		for name in ["aabbcc.png", "112233.jpg", "ffeedd.webp", "aabbcc.txt"] {
			fs::write(images.join(name), b"image").unwrap();
		}

		let entries = entries(&config);

		assert_eq!(entries[0].application.boxart, Some(images.join("aabbcc.png")));
		assert_eq!(
			entries[0].artwork_fallbacks,
			[images.join("112233.jpg"), images.join("ffeedd.webp")]
		);
		assert_eq!(entries[0].artwork_origin, Some(ArtworkOrigin::Launcher));
	}

	#[test]
	fn a_missing_log_lists_nothing_and_an_unreadable_one_keeps_the_games() {
		let tempdir = tempdir().unwrap();

		let missing = scan(&scanner_config(tempdir.path().join("missing")));
		assert!(missing.units[0].result.as_ref().unwrap().is_empty());

		// A directory where the log should be cannot be read as one.
		let data_dir = tempdir.path().join("broken");
		fs::create_dir_all(data_dir.join(INSTALLATIONS_FILE)).unwrap();
		let broken = scan(&scanner_config(data_dir));
		assert!(broken.failure.is_none());
		assert!(matches!(broken.units[0].result, Err(UnitError::Unavailable(_))));
	}

	#[test]
	fn the_log_the_catalogs_and_the_art_are_watched() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path().join("data");
		let config = scanner_config(data_dir.clone());
		write_installations(
			&data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);
		let targets = || watch_targets(&config);
		let mut before = watch::fingerprint(&targets());

		let mut changed = |change: &dyn Fn()| {
			std::thread::sleep(std::time::Duration::from_millis(10));
			change();
			let after = watch::fingerprint(&targets());
			assert_ne!(after, before);
			before = after;
		};
		changed(&|| write_catalog(&data_dir, "prod", "{}"));
		changed(&|| write_catalog(&data_dir, "prod", r#"{"items":{}}"#));
		changed(&|| {
			let images = config.cache_dir.clone().unwrap().join(IMAGES_DIR);
			fs::create_dir_all(&images).unwrap();
			fs::write(images.join("aabbcc.jpg"), b"jpeg").unwrap();
		});
		changed(&|| {
			write_installations(
				&data_dir,
				&[
					r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
					r#"{"installationId":"a","deleted":true}"#,
				],
			)
		});
	}

	#[test]
	fn deep_links_name_the_game_they_start() {
		let target = |command: &[&str]| launcher_target(&command.iter().map(|s| s.to_string()).collect::<Vec<_>>());
		assert_eq!(
			target(&[
				"epic-games-launcher",
				"com.epicgames.launcher://apps/fn%3A4fe75bbc%3AFortnite?action=launch&silent=true"
			]),
			Some("epic:fn:4fe75bbc".into())
		);
		assert_eq!(
			target(&["xdg-open", "com.epicgames.launcher://apps/ns:item:App"]),
			Some("epic:ns:item".into())
		);
		assert_eq!(target(&["xdg-open", "com.epicgames.launcher://apps/ns"]), None);
		assert_eq!(target(&["xdg-open", "com.epicgames.launcher://store"]), None);
	}

	#[test]
	fn the_scanner_configuration_round_trips() {
		let config: ApplicationScannerConfig = toml::from_str(
			r#"
			type = "epic"
			command = ["epic-games-launcher", "com.epicgames.launcher://apps/{app_id}?action=launch&silent=true"]
			cache_dir = "/tmp/egl-cache"
			"#,
		)
		.unwrap();
		let ApplicationScannerConfig::Epic(epic) = &config else {
			panic!("an Epic scanner");
		};
		assert_eq!(epic.cache_dir, Some(PathBuf::from("/tmp/egl-cache")));
		assert!(epic.data_dir.ends_with("com.epicgames.eglv2"));
		assert_eq!(config.kind().id(), "epic");
		let round_trip: ApplicationScannerConfig =
			serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
		assert_eq!(round_trip.digest(), config.digest());
	}
}
