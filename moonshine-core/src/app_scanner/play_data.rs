//! When and how long games were played, and the user's collections, from their
//! launchers.
//!
//! Launchers write these files all the time, Steam while a game runs even every
//! few minutes. They are therefore no part of the catalog and not watched: a
//! client's request reads them, and only again once a file changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use super::console::{ConsoleFolders, Scanner, steam_scanners};
use super::steam::SteamApplicationScannerConfig;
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
}

/// By [`record_key`].
pub(crate) type PlayRecords = HashMap<String, PlayData>;

/// Where the records keep the game with this identity in the catalog, such as
/// `steam:620`. Heroic does not say which store a game is of (`heroic:gog/123`).
pub(crate) fn record_key(identity: &str) -> String {
	match identity.strip_prefix("heroic:").and_then(|game| game.split_once('/')) {
		Some((_, app_name)) => format!("heroic:{app_name}"),
		None => identity.to_owned(),
	}
}

/// A file and what tells that it changed.
type Stamp = (PathBuf, Option<(u64, Option<SystemTime>)>);

#[derive(Default)]
pub(crate) struct PlayDataReader {
	scanners: Vec<ApplicationScannerConfig>,
	/// The console whose Steam is read instead of the host's.
	console: Option<ConsoleFolders>,
	last: Mutex<(Vec<Stamp>, Arc<PlayRecords>)>,
}

impl PlayDataReader {
	pub(crate) fn new(scanners: &[ApplicationScannerConfig]) -> Self {
		Self {
			scanners: scanners.to_vec(),
			..Default::default()
		}
	}

	/// The records of a console: those of its Steam, and of the other launchers here.
	pub(crate) fn in_console(&self, console: ConsoleFolders) -> Self {
		Self {
			scanners: self.scanners.clone(),
			console: Some(console),
			last: Default::default(),
		}
	}

	/// The current records. Reads files. One that cannot be read counts as empty:
	/// clients then show nothing about its games.
	pub(crate) fn read(&self) -> Arc<PlayRecords> {
		let beside = steam_scanners(self.scanners.iter(), None);
		let sources: Vec<Source> = self
			.scanners
			.iter()
			.filter_map(|scanner| Source::of(scanner, self.console.as_ref(), &beside))
			.collect();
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
		/// Its non-Steam games: only this file says when one was started last.
		shortcuts: PathBuf,
		/// Whose files they are, unless they are the host's.
		console: Option<ConsoleFolders>,
	},
	Lutris {
		database: PathBuf,
		in_console: bool,
	},
	Heroic(PathBuf),
}

impl Source {
	fn of(
		scanner: &ApplicationScannerConfig,
		console: Option<&ConsoleFolders>,
		beside: &[&SteamApplicationScannerConfig],
	) -> Option<Self> {
		match scanner {
			ApplicationScannerConfig::Steam(config) => {
				let console = console.filter(|_| config.profile.is_none());
				let root = match console {
					Some(console) => console.steam(Scanner { config, beside }),
					None => expand_path_for(&config.library, config.profile.as_deref())?,
				};
				let config = last_used_account(&root)?;
				Some(Self::Steam {
					played: config.join("localconfig.vdf"),
					collections: config.join("cloudstorage/cloud-storage-namespace-1.json"),
					shortcuts: config.join("shortcuts.vdf"),
					console: console.cloned(),
				})
			},
			ApplicationScannerConfig::Lutris(config) => Some(Self::Lutris {
				database: expand_path_for(&config.pga_db, config.profile.as_deref())?,
				in_console: config.profile.is_some(),
			}),
			ApplicationScannerConfig::Heroic(config) => {
				let directory = expand_path_for(&config.config_dir, config.profile.as_deref())?;
				Some(Self::Heroic(directory.join("store/timestamp.json")))
			},
			_ => None,
		}
	}

	fn files(&self) -> Vec<PathBuf> {
		match self {
			Self::Steam {
				played,
				collections,
				shortcuts,
				..
			} => vec![played.clone(), collections.clone(), shortcuts.clone()],
			Self::Lutris { database, .. } => {
				let mut journal = database.clone().into_os_string();
				journal.push("-wal");
				vec![database.clone(), journal.into()]
			},
			Self::Heroic(times) => vec![times.clone()],
		}
	}

	fn read(&self, records: &mut PlayRecords) {
		match self {
			Self::Steam {
				played,
				collections,
				shortcuts,
				console,
			} => {
				let read = |path: &Path| match console {
					Some(console) => console.read(path, MAX_FILE),
					None => read_bytes(path),
				};
				let text = |path: &Path| read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
				if let Some(text) = text(played) {
					steam_play_times(&text, records);
				}
				if let Some(bytes) = read(shortcuts) {
					steam_shortcut_starts(&bytes, records);
				}
				if let Some(text) = text(collections) {
					steam_collections(&text, records);
				}
			},
			Self::Lutris { database, in_console } => {
				if database.exists()
					&& let Err(error) = lutris_play_times(database, *in_console, records)
				{
					tracing::debug!(%error, "Cannot read play times from Lutris");
				}
			},
			Self::Heroic(times) => {
				if let Some(Value::Object(games)) = read_text(times).and_then(|text| serde_json::from_str(&text).ok()) {
					heroic_play_times("heroic:", &games, records);
				}
			},
		}
	}
}

fn read_text(path: &Path) -> Option<String> {
	read_bytes(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn read_bytes(path: &Path) -> Option<Vec<u8>> {
	crate::untrusted::read_file(path, MAX_FILE).ok()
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

/// `LastPlayTime` (seconds) of the non-Steam games in an account's
/// `shortcuts.vdf`. Steam's settings hold only how long these were played.
fn steam_shortcut_starts(data: &[u8], records: &mut PlayRecords) {
	for (app_id, started) in shortcut_starts(data).unwrap_or_default() {
		// The catalog lists only shortcuts with an ID of this range.
		if app_id >= 0x8000_0000 && started >= EARLIEST_START {
			let identity = format!("steam:{}", super::steam::shortcut_game_id(app_id));
			let record = records.entry(identity).or_default();
			record.last_played = record.last_played.max(Some(started));
		}
	}
}

/// The app ID and `LastPlayTime` of each game in a `shortcuts.vdf`, which is in
/// Valve's binary format. `None` for a file that is cut short, as while Steam
/// writes it, or not in this format.
fn shortcut_starts(mut data: &[u8]) -> Option<Vec<(u32, u64)>> {
	const BLOCK: u8 = 0;
	const STRING: u8 = 1;
	const INT32: u8 = 2;
	const END: u8 = 8;
	/// The depth of a game's fields: the file's block, then the game's.
	const GAME: usize = 2;

	fn skip_text(data: &mut &[u8]) -> Option<()> {
		let end = data.iter().position(|byte| *byte == 0)?;
		*data = &data[end + 1..];
		Some(())
	}

	let mut games = Vec::new();
	let (mut app_id, mut started) = (None, 0);
	let mut depth = 0;
	loop {
		let kind = *data.split_off_first()?;
		if kind == END {
			if depth == GAME {
				let started = std::mem::take(&mut started);
				if let Some(app_id) = app_id.take() {
					games.push((app_id, started));
				}
			}
			depth = usize::checked_sub(depth, 1)?;
			if depth == 0 {
				return Some(games);
			}
			continue;
		}
		let end = data.iter().position(|byte| *byte == 0)?;
		let (key, rest) = data.split_at(end);
		data = &rest[1..];
		match kind {
			BLOCK => depth += 1,
			STRING => skip_text(&mut data)?,
			INT32 => {
				let (value, rest) = data.split_first_chunk()?;
				data = rest;
				let value = u32::from_le_bytes(*value);
				if depth == GAME && key.eq_ignore_ascii_case(b"appid") {
					app_id = Some(value);
				} else if depth == GAME && key.eq_ignore_ascii_case(b"LastPlayTime") {
					started = u64::from(value);
				}
			},
			_ => return None,
		}
	}
}

/// `lastPlayed` (ISO 8601, UTC) and `totalPlayed` (minutes) by `app_name`. Heroic
/// writes an Amazon game's, which has dots in it, as nested objects.
fn heroic_play_times(parent: &str, games: &Map<String, Value>, records: &mut PlayRecords) {
	for (name, game) in games {
		let Value::Object(game) = game else {
			continue;
		};
		let name = format!("{parent}{name}");
		let last_played = game.get("lastPlayed").and_then(Value::as_str);
		let minutes = game.get("totalPlayed").and_then(Value::as_f64);
		if last_played.is_none() && minutes.is_none() {
			heroic_play_times(&format!("{name}."), game, records);
			continue;
		}
		let record = records.entry(name).or_default();
		record.last_played = last_played
			.and_then(unix_seconds)
			.filter(|time| *time >= EARLIEST_START);
		record.minutes = minutes.map(|minutes| minutes as u64);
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
fn lutris_play_times(database: &Path, in_console: bool, records: &mut PlayRecords) -> rusqlite::Result<()> {
	let connection = super::lutris::open(database, in_console, std::time::Duration::from_secs(1))?;
	let mut statement = connection.prepare(&format!(
		"SELECT slug, MAX(lastplayed), SUM(playtime) FROM {} WHERE installed = 1 GROUP BY slug",
		super::lutris::games_table(in_console)
	))?;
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
			},
		);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use rusqlite::Connection;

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

	/// A `shortcuts.vdf` with these games: app ID and when it was started last.
	fn shortcuts_file(games: &[(u32, u32)]) -> Vec<u8> {
		let mut file = b"\0shortcuts\0".to_vec();
		for (index, (app_id, started)) in games.iter().enumerate() {
			file.extend(format!("\0{index}\0\x02appid\0").bytes());
			file.extend(app_id.to_le_bytes());
			file.extend(b"\x01AppName\0Made-up Racer\0\x01Exe\0\"/games/run\"\0\x02IsHidden\0\0\0\0\0");
			file.extend(b"\x02LastPlayTime\0");
			file.extend(started.to_le_bytes());
			file.extend(b"\0tags\0\x010\0Racing\0\x08\x08");
		}
		file.extend(b"\x08\x08");
		file
	}

	#[test]
	fn non_steam_games_get_their_last_start_from_the_shortcuts() {
		let app_id = -298_552_135_i32 as u32;
		let file = shortcuts_file(&[(app_id, 1_788_025_796), (0x9000_0001, 0), (7, 1_788_025_796)]);
		let mut records = PlayRecords::new();
		steam_play_times(LOCAL_CONFIG, &mut records);
		steam_shortcut_starts(&file, &mut records);
		let shortcut = (u64::from(app_id) << 32) | 0x0200_0000;
		assert_eq!(
			records[&format!("steam:{shortcut}")],
			PlayData {
				last_played: Some(1_788_025_796),
				minutes: Some(61),
				collections: Vec::new(),
			}
		);
		assert_eq!(
			records.len(),
			3,
			"a game never started, or with an old ID, adds no record"
		);

		// A file that Steam is writing just now: the last byte closes it.
		for end in 0..file.len() - 1 {
			assert_eq!(shortcut_starts(&file[..end]), None, "{end}");
		}
		assert_eq!(
			shortcut_starts(b"\0shortcuts\0\x07big\0"),
			None,
			"a type Steam does not write here"
		);
		assert_eq!(shortcut_starts(b"\0shortcuts\0\x08\x08"), Some(Vec::new()));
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
	fn a_link_in_a_console_tells_nothing_of_another_account() {
		let directory = tempfile::tempdir().unwrap();
		let root = directory.path();
		let folders = ConsoleFolders {
			id: "alex".into(),
			host_home: root.join("home"),
			home: root.join("alex"),
			layers: None,
			shared: None,
			visible: None,
		};
		let steam = |home: &str| root.join(home).join(".local/share/Steam/userdata/1/config");
		for home in ["home", "alex"] {
			std::fs::create_dir_all(steam(home)).unwrap();
			std::fs::write(steam(home).join("localconfig.vdf"), LOCAL_CONFIG).unwrap();
		}
		let scanner = ApplicationScannerConfig::Steam(config(&root.join("home/.local/share/Steam")));
		let reader = || PlayDataReader::new(std::slice::from_ref(&scanner)).in_console(folders.clone());
		assert_eq!(reader().read()["steam:620"].minutes, Some(5412));
		std::fs::remove_file(steam("alex").join("localconfig.vdf")).unwrap();
		std::os::unix::fs::symlink(
			steam("home").join("localconfig.vdf"),
			steam("alex").join("localconfig.vdf"),
		)
		.unwrap();
		assert!(reader().read().is_empty());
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

		// That account's non-Steam games, once Steam wrote them.
		let app_id = -298_552_135_i32 as u32;
		let shortcut = format!("steam:{}", (u64::from(app_id) << 32) | 0x0200_0000);
		assert_eq!(reader.read()[&shortcut].last_played, None);
		let file = root.join("userdata/2/config/shortcuts.vdf");
		std::fs::write(file, shortcuts_file(&[(app_id, 1_788_025_796)])).unwrap();
		assert_eq!(reader.read()[&shortcut].last_played, Some(1_788_025_796));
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
	}

	#[test]
	fn heroic_games_have_their_times_whatever_their_store() {
		let directory = tempfile::tempdir().unwrap();
		let config = serde_json::json!({ "config_dir": directory.path(), "command": ["heroic"] });
		let reader = PlayDataReader::new(&[ApplicationScannerConfig::Heroic(
			serde_json::from_value(config).unwrap(),
		)]);
		assert!(reader.read().is_empty());
		let file = directory.path().join("store/timestamp.json");
		std::fs::create_dir(file.parent().unwrap()).unwrap();
		let text = r#"{"Fig":{"firstPlayed":"2024-01-01T00:00:00.000Z","lastPlayed":"2024-02-29T12:34:56.789Z","totalPlayed":61},
			"amzn1":{"adg":{"product":{"a-b":{"lastPlayed":"2024-02-29T12:34:56.789Z","totalPlayed":7}}}},
			"New":{"firstPlayed":"2024-01-01T00:00:00.000Z"},"Broken":{"lastPlayed":3,"totalPlayed":-5},"Odd":7}"#;
		std::fs::write(&file, text).unwrap();
		let records = reader.read();
		let times = |identity: &str| {
			let record = records.get(&record_key(identity))?;
			Some((record.last_played, record.minutes))
		};
		assert_eq!(times("heroic:legendary/Fig"), Some((Some(1_709_210_096), Some(61))));
		assert_eq!(
			times("heroic:nile/amzn1.adg.product.a-b"),
			Some((Some(1_709_210_096), Some(7)))
		);
		assert_eq!(times("heroic:gog/New"), None, "it is played for the first time");
		assert_eq!(times("heroic:gog/Broken"), Some((None, Some(0))));
		assert_eq!(times("heroic:gog/Odd"), None);
		// Half written, and nothing that could be read to its end.
		std::fs::write(&file, &text[..80]).unwrap();
		assert!(reader.read().is_empty());
		std::fs::remove_file(&file).unwrap();
		std::os::unix::fs::symlink("/dev/zero", &file).unwrap();
		assert!(reader.read().is_empty());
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
		lutris_play_times(&path, false, &mut records).unwrap();
		let mut in_console = PlayRecords::new();
		lutris_play_times(&path, true, &mut in_console).unwrap();
		assert_eq!(in_console, records);
		assert_eq!(
			(records["lutris:doom"].last_played, records["lutris:doom"].minutes),
			(Some(1_788_025_796), Some(120))
		);
		assert_eq!(records["lutris:quake"], PlayData::default());
		assert_eq!(records.len(), 2);
	}
}
