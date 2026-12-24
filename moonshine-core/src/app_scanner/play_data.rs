//! When and how long games were played, the user's collections and waiting
//! updates, from the games' launchers.
//!
//! Launchers write these files all the time, Steam while a game runs even every
//! few minutes and while it downloads every few seconds. They are therefore no part of the catalog and not watched: a
//! client's request reads them, and only again once a file changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ApplicationScannerConfig, expand_path_for};

/// Larger files are not what is expected here.
const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Steam's value for a game whose last start it does not know is a day after 1970.
const EARLIEST_START: u64 = 1_000_000_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlayData {
	/// Seconds since 1970.
	pub last_played: Option<u64>,
	pub minutes: Option<u64>,
	/// Names, sorted.
	pub collections: Vec<String>,
	pub update: Option<GameUpdate>,
}

/// What the launcher still has to download for an installed game.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GameUpdate {
	state: UpdateState,
	/// The size of the download, once the launcher knows it.
	#[serde(skip_serializing_if = "Option::is_none")]
	bytes_total: Option<u64>,
	/// How much of it is there; only with the size.
	#[serde(skip_serializing_if = "Option::is_none")]
	bytes_done: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum UpdateState {
	Waiting,
	Updating,
	Paused,
}

/// By the identity in the catalog, such as `steam:620`.
pub(crate) type PlayRecords = HashMap<String, PlayData>;

/// A file and what tells that it changed.
type Stamp = (PathBuf, Option<(u64, Option<SystemTime>)>);

#[derive(Default)]
pub(crate) struct PlayDataReader {
	scanners: Vec<ApplicationScannerConfig>,
	last: Mutex<(Vec<Stamp>, Arc<PlayRecords>)>,
}

impl PlayDataReader {
	pub(crate) fn new(scanners: &[ApplicationScannerConfig]) -> Self {
		Self {
			scanners: scanners.to_vec(),
			last: Default::default(),
		}
	}

	/// The current records. Reads files. One that cannot be read counts as empty:
	/// clients then show nothing about its games.
	pub(crate) fn read(&self) -> Arc<PlayRecords> {
		let sources: Vec<Source> = self.scanners.iter().flat_map(Source::of).collect();
		let stamps: Vec<Stamp> = sources.iter().flat_map(Source::files).map(stamp).collect();
		let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
		if last.0 != stamps {
			let mut records = PlayRecords::new();
			for source in &sources {
				source.read(&mut records);
			}
			*last = (stamps, Arc::new(records));
		}
		last.1.clone()
	}
}

fn stamp(path: PathBuf) -> Stamp {
	let file = std::fs::metadata(&path)
		.ok()
		.map(|file| (file.len(), file.modified().ok()));
	(path, file)
}

enum Source {
	Steam {
		/// `localconfig.vdf` of the account that Steam ran with last.
		played: PathBuf,
		collections: PathBuf,
	},
	/// `appmanifest_<id>.acf` of Steam's installed games.
	SteamGames(Vec<PathBuf>),
	Lutris(PathBuf),
	Heroic(PathBuf),
}

impl Source {
	fn of(scanner: &ApplicationScannerConfig) -> Vec<Self> {
		let expand = |path: &Path, profile: &Option<String>| expand_path_for(path, profile.as_deref());
		match scanner {
			ApplicationScannerConfig::Steam(config) => {
				let Some(root) = expand(&config.library, &config.profile) else {
					return Vec::new();
				};
				let account = last_used_account(&root).map(|config| Self::Steam {
					played: config.join("localconfig.vdf"),
					collections: config.join("cloudstorage/cloud-storage-namespace-1.json"),
				});
				account
					.into_iter()
					.chain([Self::SteamGames(steam_manifests(&root))])
					.collect()
			},
			ApplicationScannerConfig::Lutris(config) => {
				let database = expand(&config.pga_db, &config.profile);
				database.map(Self::Lutris).into_iter().collect()
			},
			ApplicationScannerConfig::Heroic(config) => {
				let directory = expand(&config.config_dir, &config.profile);
				let times = directory.map(|directory| directory.join("store/timestamp.json"));
				times.map(Self::Heroic).into_iter().collect()
			},
			_ => Vec::new(),
		}
	}

	fn files(&self) -> Vec<PathBuf> {
		match self {
			Self::Steam { played, collections } => vec![played.clone(), collections.clone()],
			Self::SteamGames(manifests) => manifests.clone(),
			Self::Heroic(times) => vec![times.clone()],
			Self::Lutris(database) => {
				let mut journal = database.clone().into_os_string();
				journal.push("-wal");
				vec![database.clone(), journal.into()]
			},
		}
	}

	fn read(&self, records: &mut PlayRecords) {
		match self {
			Self::Steam { played, collections } => {
				if let Some(text) = read_text(played) {
					steam_play_times(&text, records);
				}
				if let Some(text) = read_text(collections) {
					steam_collections(&text, records);
				}
			},
			Self::SteamGames(manifests) => {
				for manifest in manifests {
					let app_id = manifest.file_stem().and_then(|name| name.to_str());
					let app_id = app_id.and_then(|name| name.strip_prefix("appmanifest_"));
					let update = read_text(manifest).and_then(|text| steam_update(&text));
					if let (Some(identity), Some(update)) = (app_id.and_then(steam_identity), update) {
						records.entry(identity).or_default().update = Some(update);
					}
				}
			},
			Self::Heroic(times) => {
				if let Some(text) = read_text(times) {
					heroic_play_times(&text, records);
				}
			},
			Self::Lutris(database) => {
				if database.exists()
					&& let Err(error) = lutris_play_times(database, records)
				{
					tracing::debug!(%error, "Cannot read play times from Lutris");
				}
			},
		}
	}
}

fn read_text(path: &Path) -> Option<String> {
	let size = std::fs::metadata(path).ok()?.len();
	if size > MAX_FILE {
		return None;
	}
	std::fs::read(path)
		.ok()
		.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The `config` directory of the account whose settings changed last.
fn last_used_account(steam: &Path) -> Option<PathBuf> {
	std::fs::read_dir(steam.join("userdata"))
		.ok()?
		.flatten()
		.map(|account| account.path().join("config"))
		.filter_map(|config| {
			let changed = std::fs::metadata(config.join("localconfig.vdf")).ok()?.modified();
			Some((changed.unwrap_or(UNIX_EPOCH), config))
		})
		.max()
		.map(|(_, config)| config)
}

/// A Steam app ID as the catalog writes it. Shortcuts have the upper bit set, and
/// Steam writes theirs as negative numbers.
fn steam_identity(app_id: &str) -> Option<String> {
	let app_id = app_id.parse::<i64>().ok()?;
	let app_id = i32::try_from(app_id)
		.map(|id| id as u32)
		.or_else(|_| u32::try_from(app_id))
		.ok()?;
	Some(match app_id {
		0x8000_0000.. => format!("steam:{}", super::steam::shortcut_game_id(app_id)),
		_ => format!("steam:{app_id}"),
	})
}

/// `apps/<id>/LastPlayed` (seconds) and `Playtime` (minutes) in Steam's settings
/// of an account.
fn steam_play_times(text: &str, records: &mut PlayRecords) {
	const APPS: [&str; 5] = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"];
	let mut path: Vec<String> = Vec::new();
	let mut key = None;
	for token in vdf_tokens(text) {
		match token {
			Token::Open => path.push(key.take().unwrap_or_default()),
			Token::Close => {
				path.pop();
				key = None;
			},
			Token::Text(value) => {
				let Some(name) = key.take() else {
					key = Some(value);
					continue;
				};
				let [parents @ .., app] = path.as_slice() else {
					continue;
				};
				if parents.len() != APPS.len() || !parents.iter().zip(APPS).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
					continue;
				}
				let (Some(identity), Ok(number)) = (steam_identity(app), value.parse::<u64>()) else {
					continue;
				};
				if name.eq_ignore_ascii_case("LastPlayed") {
					if number >= EARLIEST_START {
						let record = records.entry(identity).or_default();
						record.last_played = record.last_played.max(Some(number));
					}
				} else if name.eq_ignore_ascii_case("Playtime") {
					let record = records.entry(identity).or_default();
					record.minutes = record.minutes.max(Some(number));
				}
			},
		}
	}
}

/// The manifests in all of Steam's library folders, sorted.
fn steam_manifests(root: &Path) -> Vec<PathBuf> {
	let libraries = steamlocate::SteamDir::from_dir(root).and_then(|steam| steam.library_paths());
	let mut manifests: Vec<PathBuf> = libraries
		.unwrap_or_default()
		.iter()
		.filter_map(|library| std::fs::read_dir(library.join("steamapps")).ok())
		.flat_map(|files| files.flatten().map(|file| file.path()))
		.filter(|file| file.extension().is_some_and(|extension| extension == "acf"))
		.collect();
	manifests.sort();
	manifests
}

/// The update in the manifest of an installed game. `None` also for a file that
/// Steam has not written to its end.
fn steam_update(manifest: &str) -> Option<GameUpdate> {
	// Steam's `EAppState`.
	const UPDATE_REQUIRED: u64 = 1 << 1;
	const FULLY_INSTALLED: u64 = 1 << 2;
	const UPDATE_RUNNING: u64 = 1 << 8;
	const UPDATE_PAUSED: u64 = 1 << 9;
	const UPDATE_STARTED: u64 = 1 << 10;
	/// It prepares, downloads, unpacks or moves the files.
	const WORKING: u64 = 1 << 19 | 1 << 20 | 1 << 21 | 1 << 22;

	let mut depth = 0;
	let mut key = None;
	let mut values = HashMap::new();
	let mut complete = false;
	for token in vdf_tokens(manifest) {
		match token {
			Token::Open => {
				depth += 1;
				key = None;
			},
			Token::Close => {
				depth -= 1;
				key = None;
				complete = depth == 0;
			},
			Token::Text(value) => match key.take() {
				None => key = Some(value.to_ascii_lowercase()),
				Some(name) => {
					if depth == 1
						&& let Ok(value) = value.parse::<u64>()
					{
						values.insert(name, value);
					}
				},
			},
		}
	}
	let flags = *values.get("stateflags").filter(|_| complete)?;
	if flags & FULLY_INSTALLED == 0 {
		return None;
	}
	let state = if flags & UPDATE_PAUSED != 0 {
		UpdateState::Paused
	} else if flags & (UPDATE_RUNNING | WORKING) != 0 {
		UpdateState::Updating
	} else if flags & UPDATE_STARTED != 0 {
		// Started before, and nothing runs now.
		UpdateState::Paused
	} else if flags & UPDATE_REQUIRED != 0 {
		UpdateState::Waiting
	} else {
		return None;
	};
	let bytes_total = values.get("bytestodownload").copied().filter(|bytes| *bytes > 0);
	let downloaded = values.get("bytesdownloaded").copied().unwrap_or(0);
	Some(GameUpdate {
		state,
		bytes_total,
		bytes_done: bytes_total.map(|total| downloaded.min(total)),
	})
}

/// Heroic's times of each game that was played, by its `app_name`: when last
/// (ISO 8601, UTC) and how many minutes.
fn heroic_play_times(text: &str, records: &mut PlayRecords) {
	#[derive(Deserialize)]
	#[serde(rename_all = "camelCase", default)]
	#[derive(Default)]
	struct Times {
		last_played: String,
		total_played: f64,
	}
	/// Heroic's stores and the games added by hand. The file does not say which
	/// one a game is of.
	const RUNNERS: [&str; 5] = ["legendary", "gog", "nile", "zoom", "sideload"];
	let Ok(games) = serde_json::from_str::<HashMap<String, Value>>(text) else {
		return;
	};
	for (name, times) in games {
		let Ok(times) = serde_json::from_value::<Times>(times) else {
			continue;
		};
		for runner in RUNNERS {
			let record = records.entry(format!("heroic:{runner}/{name}")).or_default();
			record.last_played = unix_seconds(&times.last_played).filter(|time| *time >= EARLIEST_START);
			record.minutes = Some(times.total_played.max(0.0) as u64);
		}
	}
}

/// The seconds since 1970 of a time as JavaScript writes it, such as
/// `2024-05-01T12:34:56.789Z`.
fn unix_seconds(text: &str) -> Option<u64> {
	fn numbers(text: &str, separator: char) -> Option<Vec<u64>> {
		text.split(separator).map(|part| part.parse().ok()).collect()
	}
	let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
	let [year @ 1970..=9999, month @ 1..=12, day @ 1..=31] = numbers(date, '-')?[..] else {
		return None;
	};
	let [hour @ 0..=23, minute @ 0..=59, second @ 0..=60] = numbers(time.split('.').next()?, ':')?[..] else {
		return None;
	};
	// Years that start in March have their leap day at the end.
	let (year, month) = if month > 2 {
		(year, month - 3)
	} else {
		(year - 1, month + 9)
	};
	let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1;
	Some((days - 719_468) * 86_400 + hour * 3600 + minute * 60 + second)
}

enum Token {
	Text(String),
	Open,
	Close,
}

/// The quoted texts and braces of Valve's text format.
fn vdf_tokens(text: &str) -> impl Iterator<Item = Token> + '_ {
	let mut chars = text.chars();
	std::iter::from_fn(move || {
		loop {
			match chars.next()? {
				'{' => return Some(Token::Open),
				'}' => return Some(Token::Close),
				'"' => {
					let mut value = String::new();
					loop {
						match chars.next()? {
							'"' => return Some(Token::Text(value)),
							'\\' => value.extend(chars.next()),
							other => value.push(other),
						}
					}
				},
				_ => {},
			}
		}
	})
}

/// The collections that list their games. Steam fills dynamic ones by rules it
/// alone can apply. What the user hides in Steam is nobody's business.
fn steam_collections(text: &str, records: &mut PlayRecords) {
	let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(text) else {
		return;
	};
	for entry in &entries {
		let entry = &entry[1];
		if !entry["key"]
			.as_str()
			.is_some_and(|key| key.starts_with("user-collections."))
		{
			continue;
		}
		let collection = entry["value"].as_str().map(serde_json::from_str::<Value>);
		let Some(Ok(collection)) = collection else {
			continue;
		};
		let (Some(name), Some(games)) = (collection["name"].as_str(), collection["added"].as_array()) else {
			continue;
		};
		if collection["id"] == "hidden" || name.trim().is_empty() {
			continue;
		}
		let removed = collection["removed"].as_array();
		for game in games
			.iter()
			.filter(|game| !removed.is_some_and(|removed| removed.contains(game)))
		{
			if let Some(identity) = steam_identity(&game.to_string()) {
				let names = &mut records.entry(identity).or_default().collections;
				if let Err(place) = names.binary_search_by(|known| known.as_str().cmp(name)) {
					names.insert(place, name.to_owned());
				}
			}
		}
	}
}

/// `lastplayed` (seconds) and `playtime` (hours) in Lutris' database.
fn lutris_play_times(database: &Path, records: &mut PlayRecords) -> rusqlite::Result<()> {
	let connection = Connection::open_with_flags(
		database,
		OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	connection.busy_timeout(std::time::Duration::from_secs(1))?;
	let mut statement = connection
		.prepare("SELECT slug, MAX(lastplayed), SUM(playtime) FROM games WHERE installed = 1 GROUP BY slug")?;
	let games = statement.query_map([], |row| {
		Ok((
			row.get::<_, String>(0)?,
			row.get::<_, Option<f64>>(1)?,
			row.get::<_, Option<f64>>(2)?,
		))
	})?;
	for game in games {
		let (slug, last_played, hours) = game?;
		records.insert(
			format!("lutris:{slug}"),
			PlayData {
				last_played: last_played
					.map(|time| time as u64)
					.filter(|time| *time >= EARLIEST_START),
				minutes: hours.map(|hours| (hours * 60.0).round() as u64),
				collections: Vec::new(),
				update: None,
			},
		);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::app_scanner::steam::tests::{config, steam_root};

	const LOCAL_CONFIG: &str = r#"
"UserLocalConfigStore"
{
	"friends" { "PersonaName" "a \"quoted\" { name" "620" { "Playtime" "9999" } }
	"Software" { "Valve" { "Steam" {
		"Apps"
		{
			"620" { "LastPlayed" "1788025796" "Playtime2wks" "3" "Playtime" "5412" "cloud" { "Playtime" "7" } }
			"730" { "LastPlayed" "86400" "Playtime" "0" }
			"-298552135" { "Playtime" "61" }
			"nonsense" { "Playtime" "1" }
		}
	} } }
}"#;

	fn collection(id: &str, body: &Value) -> Value {
		serde_json::json!([
			format!("user-collections.{id}"),
			{ "key": format!("user-collections.{id}"), "timestamp": 1, "value": body.to_string() }
		])
	}

	#[test]
	fn steams_play_times_are_read_per_game() {
		let mut records = PlayRecords::new();
		steam_play_times(LOCAL_CONFIG, &mut records);
		let play = |last_played, minutes| PlayData {
			last_played,
			minutes: Some(minutes),
			collections: Vec::new(),
			update: None,
		};
		assert_eq!(records["steam:620"], play(Some(1_788_025_796), 5412));
		assert_eq!(records["steam:730"], play(None, 0), "a day after 1970 is no start");
		let shortcut = (u64::from(-298_552_135_i32 as u32) << 32) | 0x0200_0000;
		assert_eq!(records[&format!("steam:{shortcut}")], play(None, 61));
		assert_eq!(records.len(), 3);
		// A file that Steam is writing just now.
		for end in (0..LOCAL_CONFIG.len()).step_by(7) {
			steam_play_times(&LOCAL_CONFIG[..end], &mut PlayRecords::new());
		}
	}

	#[test]
	fn collections_name_their_games_but_not_the_hidden_ones() {
		let text = Value::Array(vec![
			serde_json::json!(["showcases.1", { "key": "showcases.1", "value": "{}" }]),
			collection(
				"uc-1",
				&serde_json::json!({ "id": "uc-1", "name": "Racing", "added": [620, 730], "removed": [730] }),
			),
			collection(
				"favorite",
				&serde_json::json!({ "id": "favorite", "name": "Favorites", "added": [620], "removed": [] }),
			),
			collection(
				"hidden",
				&serde_json::json!({ "id": "hidden", "name": "Hidden", "added": [620], "removed": [] }),
			),
			serde_json::json!(["user-collections.uc-2", { "key": "user-collections.uc-2", "is_deleted": true }]),
		]);
		let mut records = PlayRecords::new();
		steam_collections(&text.to_string(), &mut records);
		assert_eq!(records["steam:620"].collections, ["Favorites", "Racing"]);
		assert_eq!(records.len(), 1);
		steam_collections("[[1, 2], 3", &mut records);
		steam_collections("[[1, 2], 3, null]", &mut records);
		assert_eq!(records.len(), 1);
	}

	#[test]
	fn the_account_used_last_counts_and_changes_are_noticed() {
		let directory = tempfile::tempdir().unwrap();
		let root = directory.path();
		steam_root(root, &[root]);
		let write = |account: &str, minutes: &str, age: u64| {
			let config = root.join("userdata").join(account).join("config");
			std::fs::create_dir_all(&config).unwrap();
			let file = config.join("localconfig.vdf");
			std::fs::write(&file, LOCAL_CONFIG.replace("5412", minutes)).unwrap();
			let time = SystemTime::now() - std::time::Duration::from_secs(age);
			std::fs::File::options()
				.write(true)
				.open(file)
				.unwrap()
				.set_modified(time)
				.unwrap();
		};
		let reader = PlayDataReader::new(&[ApplicationScannerConfig::Steam(config(root))]);
		assert!(reader.read().is_empty(), "nobody signed in yet");
		write("1", "100", 500);
		write("2", "200", 900);
		let first = reader.read();
		assert_eq!(first["steam:620"].minutes, Some(100));
		assert!(Arc::ptr_eq(&first, &reader.read()), "nothing changed");
		write("2", "300", 10);
		assert_eq!(reader.read()["steam:620"].minutes, Some(300));
	}

	#[test]
	fn a_manifest_says_what_is_left_of_an_update() {
		let text = |flags: u32, total: u64, done: u64| {
			format!(
				"\"AppState\"\n{{\n\t\"appid\"\t\t\"400\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"BytesToDownload\"\t\t\"{total}\"\n\t\
				 \"BytesDownloaded\"\t\t\"{done}\"\n\t\"InstalledDepots\"\n\t{{\n\t\t\"1\" {{ \"StateFlags\" \"6\" }}\n\t}}\n}}\n"
			)
		};
		let update = |state, bytes_total, bytes_done| {
			Some(GameUpdate {
				state,
				bytes_total,
				bytes_done,
			})
		};
		for (flags, total, done, expected) in [
			// Steam leaves the sizes of the last download there.
			(4, 100, 100, None),
			// Its first download is no update.
			(1026, 100, 10, None),
			(6, 0, 0, update(UpdateState::Waiting, None, None)),
			(6, 100, 0, update(UpdateState::Waiting, Some(100), Some(0))),
			(
				4 | 2 | 256 | 1024 | 1 << 20,
				100,
				40,
				update(UpdateState::Updating, Some(100), Some(40)),
			),
			(
				4 | 2 | 512 | 1024,
				100,
				140,
				update(UpdateState::Paused, Some(100), Some(100)),
			),
			(1030, 100, 40, update(UpdateState::Paused, Some(100), Some(40))),
		] {
			assert_eq!(steam_update(&text(flags, total, done)), expected, "{flags}");
		}
		let whole = text(6, 100, 0);
		for end in 0..whole.trim_end().len() {
			assert_eq!(steam_update(&whole[..end]), None, "{}", &whole[..end]);
		}
	}

	#[test]
	fn updates_are_followed_in_every_library_folder() {
		let directory = tempfile::tempdir().unwrap();
		let (root, other) = (directory.path().join("steam"), directory.path().join("other"));
		steam_root(&root, &[&root, &other]);
		let reader = PlayDataReader::new(&[ApplicationScannerConfig::Steam(config(&root))]);
		assert!(reader.read().is_empty());
		let write = |flags: &str| {
			let manifest = other.join("steamapps/appmanifest_620.acf");
			std::fs::write(manifest, format!("\"AppState\" {{ \"StateFlags\" \"{flags}\" }}")).unwrap();
		};
		write("6");
		assert_eq!(
			reader.read()["steam:620"].update.map(|update| update.state),
			Some(UpdateState::Waiting)
		);
		write("1540");
		assert_eq!(
			reader.read()["steam:620"].update.map(|update| update.state),
			Some(UpdateState::Paused)
		);
		write("4");
		assert!(reader.read().get("steam:620").is_none());
	}

	#[test]
	fn heroic_writes_times_like_javascript() {
		assert_eq!(unix_seconds("1970-01-01T00:00:00.000Z"), Some(0));
		assert_eq!(unix_seconds("2024-02-29T12:34:56.789Z"), Some(1_709_210_096));
		assert_eq!(unix_seconds("2000-03-01T00:00:00Z"), Some(951_868_800));
		for wrong in [
			"",
			"yesterday",
			"2024-13-01T00:00:00Z",
			"2024-01-01 00:00:00",
			"1969-01-01T00:00:00Z",
			"2024-01-01T99999999999999999:00:00Z",
		] {
			assert_eq!(unix_seconds(wrong), None, "{wrong}");
		}
		let mut records = PlayRecords::new();
		let text = r#"{"Fig":{"firstPlayed":"2024-01-01T00:00:00.000Z","lastPlayed":"2024-02-29T12:34:56.789Z","totalPlayed":61.5},
			"New":{"totalPlayed":0},"Odd":7}"#;
		heroic_play_times(text, &mut records);
		let fig = &records["heroic:legendary/Fig"];
		assert_eq!((fig.last_played, fig.minutes), (Some(1_709_210_096), Some(61)));
		assert_eq!(records["heroic:gog/New"].last_played, None);
		assert!(!records.contains_key("heroic:gog/Odd"));
		heroic_play_times("{\"Fig\":", &mut records);
	}

	#[test]
	fn lutris_counts_hours() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("pga.db");
		let database = Connection::open(&path).unwrap();
		database
			.execute_batch(
				"CREATE TABLE games (slug TEXT, lastplayed INTEGER, playtime REAL, installed INTEGER);
				 INSERT INTO games VALUES ('doom', 1788025796, 1.5, 1), ('doom', NULL, 0.5, 1), ('quake', NULL, NULL, 1),
				 ('gone', 1788025796, 9, 0);",
			)
			.unwrap();
		let mut records = PlayRecords::new();
		lutris_play_times(&path, &mut records).unwrap();
		assert_eq!(
			(records["lutris:doom"].last_played, records["lutris:doom"].minutes),
			(Some(1_788_025_796), Some(120))
		);
		assert_eq!(records["lutris:quake"], PlayData::default());
		assert_eq!(records.len(), 2);
	}
}
