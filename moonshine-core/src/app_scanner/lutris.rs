use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use super::watch::{Filter, WatchTarget};
use super::{ArtworkOrigin, Discovered, MOST_IN_PROFILE, SourceScan, Unit, UnitError, expand_path_for};
use crate::session::application::{ApplicationConfig, PrepCommand};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LutrisApplicationScannerConfig {
	/// Path to the Lutris database (ie. `~/.local/share/lutris/pga.db`).
	#[serde(default = "default_pga_db")]
	pub pga_db: PathBuf,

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
	#[serde(skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// systemd StandardError value for launched applications.
	#[serde(skip_serializing_if = "Option::is_none")]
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
	/// The profile of the scanned applications (see `ApplicationConfig::profile`). The scanner
	/// reads the launcher's data in the profile's home folder: a path in the home folder means
	/// the same path there.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
}

fn default_pga_db() -> PathBuf {
	dirs::data_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("lutris")
		.join("pga.db")
}

fn is_valid_slug(slug: &str) -> bool {
	slug.chars()
		.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Scan the Lutris database as one unit.
///
/// A missing database means Lutris is not installed (no games). A database
/// that cannot be opened or queried, typically while Lutris writes to it, is
/// an error of the unit, so its games are kept until a retry succeeds.
pub(crate) fn scan(config: &LutrisApplicationScannerConfig) -> SourceScan {
	let Some(db_path) = expand_path_for(&config.pga_db, config.profile.as_deref()) else {
		return SourceScan::failed(UnitError::Unavailable(format!(
			"Cannot expand the Lutris database path {}",
			config.pga_db.display()
		)));
	};
	let key = db_path.display().to_string();

	match std::fs::metadata(&db_path) {
		Ok(_) => {},
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			tracing::debug!(
				"Lutris database not found at {:?}, no Lutris games will be scanned.",
				db_path
			);
			return SourceScan {
				units: vec![Unit::ok(key, Vec::new())],
				failure: None,
			};
		},
		Err(error) => {
			return SourceScan {
				units: vec![Unit::failed(key, UnitError::io(db_path.display(), &error))],
				failure: None,
			};
		},
	}

	let games = match read_games(&db_path, config.profile.is_some()) {
		Ok(games) => games,
		Err(error) => {
			tracing::warn!("Failed to read the Lutris database at {:?}: {error}", db_path);
			return SourceScan {
				units: vec![Unit::failed(
					key,
					UnitError::Corrupt(format!("Cannot read the Lutris database: {error}")),
				)],
				failure: None,
			};
		},
	};

	let art = ArtLocations::new(&db_path);
	let game_configs = game_config_dir(config.profile.as_deref());
	let mut applications = Vec::new();
	let mut slugs = HashSet::new();
	let mut skipped = 0;

	for (id, name, slug, wine_config) in games {
		if !is_valid_slug(&slug) {
			tracing::debug!("Skipping game '{}' with invalid slug '{}'.", name, slug);
			skipped += 1;
			continue;
		}

		let auto_hdr_game_executable = game_configs
			.as_deref()
			.zip(wine_config.as_deref())
			.and_then(|(directory, config_name)| game_executable(directory, config_name, &name));
		let application = ApplicationConfig {
			title: name,
			mode: crate::session::application::SessionMode::Game,
			pre_command: config.pre_command.clone(),
			post_command: config.post_command.clone(),
			prep_command: config.prep_command.clone(),
			command: config.command.iter().map(|cmd| cmd.replace("{slug}", &slug)).collect(),
			output_scale: None,
			working_directory: None,
			boxart: None,
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			launch_timeout_secs: config.launch_timeout_secs,
			frame_limit: config.frame_limit.clone(),
			gamepad: Default::default(),
			auto_hdr: Default::default(),
			auto_hdr_game_executable,
			env: config.env.clone(),
			profile: config.profile.clone(),
			host_gamepads: false,
		};
		// The same game can be installed twice (different runners).
		let native_id = if slugs.insert(slug.clone()) {
			slug.clone()
		} else {
			format!("{slug}#{id}")
		};
		let mut discovered =
			Discovered::new(native_id, application).with_artwork(art.find(&slug), ArtworkOrigin::Launcher);
		discovered.aliases.push(format!("lutris:id:{id}"));
		applications.push(discovered);
	}

	tracing::debug!("Scanned {} Lutris games ({} skipped).", applications.len(), skipped);

	SourceScan {
		units: vec![Unit::ok(key, applications)],
		failure: None,
	}
}

/// Where Lutris keeps the YAML file of each game.
fn game_config_dir(profile: Option<&str>) -> Option<PathBuf> {
	let config = super::path_for(dirs::config_dir()?.join("lutris"), profile)?;
	let data = dirs::data_dir().and_then(|data| super::path_for(data.join("lutris"), profile));
	Some(lutris_dir(config, data).join("games"))
}

/// Lutris uses `~/.config/lutris` only where that folder exists. A new
/// installation has none and keeps its configuration in its data folder.
fn lutris_dir(config: PathBuf, data: Option<PathBuf>) -> PathBuf {
	match data {
		Some(data) if !config.is_dir() => data,
		_ => config,
	}
}

fn game_executable(directory: &Path, config_name: &str, title: &str) -> Option<String> {
	if config_name.is_empty() || !is_valid_slug(config_name) {
		return None;
	}

	#[derive(Deserialize)]
	struct Config {
		game: Game,
	}
	#[derive(Deserialize)]
	struct Game {
		exe: String,
	}

	let path = directory.join(format!("{config_name}.yml"));
	let contents = crate::untrusted::read_file(&path, 256 << 10).ok()?;
	let config: Config = yaml_serde::from_slice(&contents).ok()?;
	let executable = crate::session::auto_hdr::windows_basename(&config.game.exe);
	let (stem, extension) = executable.rsplit_once('.')?;
	if !extension.eq_ignore_ascii_case("exe") {
		return None;
	}

	// A Lutris entry may start a launcher. Require positive evidence that
	// its configured executable is named for the game before matching it.
	let normalize = |name: &str| {
		name.bytes()
			.filter(u8::is_ascii_alphanumeric)
			.map(|byte| byte.to_ascii_lowercase())
			.collect::<Vec<_>>()
	};
	let stem = normalize(stem);
	(!stem.is_empty() && stem == normalize(title)).then(|| executable.to_owned())
}

/// Open Lutris's database to read it. `patience` is how long Lutris may keep it locked.
///
/// `in_profile`: a program in a profile may have written it.
pub(super) fn open(database: &Path, in_profile: bool, patience: Duration) -> rusqlite::Result<Connection> {
	if in_profile {
		return open_copy(database);
	}
	// SQLite would wait for the other end of a pipe.
	for suffix in ["", "-journal", "-wal", "-shm"] {
		let mut path = database.as_os_str().to_owned();
		path.push(suffix);
		let path = PathBuf::from(path);
		if path.exists() && crate::untrusted::open_regular(&path).is_err() {
			return Err(rusqlite::Error::InvalidPath(path));
		}
	}
	// Read-only: never take a write lock or create files beside Lutris's database.
	let connection = Connection::open_with_flags(
		database,
		OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	connection.busy_timeout(patience)?;
	Ok(connection)
}

/// Open a copy of the database in memory. SQLite then looks at no file of the profile, neither the
/// database nor a journal, which can name further files. What Lutris is just writing is missing
/// until it is done. A query ends soon, whatever the database makes of it.
fn open_copy(database: &Path) -> rusqlite::Result<Connection> {
	/// Longer than any title.
	const LONGEST: i32 = 16 << 10;
	const TIME: Duration = Duration::from_secs(2);
	let mut content = crate::untrusted::read_file(database, crate::untrusted::LAUNCHER_FILE)
		.map_err(|_| rusqlite::Error::InvalidPath(database.to_path_buf()))?;
	// The versions for reading and writing: 2 stands for a write-ahead log, which a database in
	// memory cannot have.
	if let Some(versions @ [2, 2]) = content.get_mut(18..20) {
		versions.fill(1);
	}
	let mut connection = Connection::open_in_memory()?;
	if !content.is_empty() {
		connection.deserialize_read_exact(rusqlite::MAIN_DB, content.as_slice(), content.len(), true)?;
	}
	connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
	connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
	connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, LONGEST)?;
	let started = Instant::now();
	connection.progress_handler(10_000, Some(move || started.elapsed() > TIME))?;
	Ok(connection)
}

/// What to select the games from. In a profile it can be a view that makes up any number of them.
pub(super) fn games_table(in_profile: bool) -> String {
	if in_profile {
		format!("(SELECT * FROM games WHERE installed = 1 LIMIT {MOST_IN_PROFILE})")
	} else {
		"games".into()
	}
}

type LutrisGame = (i64, String, String, Option<String>);

fn read_games(db_path: &Path, in_profile: bool) -> rusqlite::Result<Vec<LutrisGame>> {
	let conn = open(db_path, in_profile, Duration::from_secs(5))?;
	let games = games_table(in_profile);
	let mut stmt = conn.prepare(&format!("SELECT * FROM {games} WHERE installed = 1 ORDER BY name, id"))?;
	// Older databases may have no runner or config path column.
	let wine_config = stmt
		.column_index("runner")
		.ok()
		.zip(stmt.column_index("configpath").ok());
	let games = stmt
		.query_map([], |row| {
			let config = wine_config
				.filter(|&(runner, _)| row.get_ref(runner).ok().and_then(|value| value.as_str().ok()) == Some("wine"))
				.and_then(|(_, config)| row.get::<_, Option<String>>(config).ok().flatten());
			Ok((row.get("id")?, row.get("name")?, row.get("slug")?, config))
		})?
		.collect::<rusqlite::Result<Vec<_>>>()?;
	Ok(games)
}

/// The database's directory, filtered to the database and its journals.
pub(crate) fn watch_targets(config: &LutrisApplicationScannerConfig) -> Vec<WatchTarget> {
	let Some(db_path) = expand_path_for(&config.pga_db, config.profile.as_deref()) else {
		return Vec::new();
	};
	let mut targets = vec![WatchTarget::directory(
		crate::durable::directory(&db_path).to_path_buf(),
		Filter::Prefix("pga.db"),
	)];
	if let Some(directory) = game_config_dir(config.profile.as_deref()) {
		targets.push(WatchTarget::directory(directory, Filter::Suffix(".yml")));
	}
	targets.extend(
		ArtLocations::new(&db_path)
			.directories
			.into_iter()
			.map(WatchTarget::probe),
	);
	targets
}

/// Where Lutris keeps game art: cover art (portrait), then banners and icons.
/// Lutris has moved these between its data and cache directories across
/// releases, so both are checked, next to the configured database first.
struct ArtLocations {
	directories: Vec<PathBuf>,
	icons: Option<PathBuf>,
}

impl ArtLocations {
	fn new(db_path: &Path) -> Self {
		let mut roots = vec![crate::durable::directory(db_path).to_path_buf()];
		for root in [
			dirs::data_dir().map(|dir| dir.join("lutris")),
			dirs::cache_dir().map(|dir| dir.join("lutris")),
		]
		.into_iter()
		.flatten()
		{
			if !roots.contains(&root) {
				roots.push(root);
			}
		}
		let mut directories: Vec<PathBuf> = roots.iter().map(|root| root.join("coverart")).collect();
		directories.extend(roots.iter().map(|root| root.join("banners")));
		Self {
			directories,
			icons: super::icons::xdg_data_home().map(|home| home.join("icons/hicolor/128x128/apps")),
		}
	}

	fn find(&self, slug: &str) -> Vec<PathBuf> {
		let mut candidates: Vec<PathBuf> = self
			.directories
			.iter()
			.flat_map(|directory| ["jpg", "png"].map(|extension| directory.join(format!("{slug}.{extension}"))))
			.filter(|path| path.is_file())
			.collect();
		if let Some(icon) = self
			.icons
			.as_ref()
			.map(|icons| icons.join(format!("lutris_{slug}.png")))
			.filter(|path| path.is_file())
		{
			candidates.push(icon);
		}
		candidates
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_pipe_is_no_database() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("pga.db");
		let mode = rustix::fs::Mode::from_raw_mode(0o600);
		rustix::fs::mknodat(rustix::fs::CWD, &path, rustix::fs::FileType::Fifo, mode, 0).unwrap();
		assert!(matches!(read_games(&path, false), Err(rusqlite::Error::InvalidPath(_))));
	}

	/// The result of `read`, which must not wait for anything.
	fn at_once<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> T {
		let (sender, receiver) = std::sync::mpsc::channel();
		std::thread::spawn(move || sender.send(read()));
		let answer = receiver.recv_timeout(std::time::Duration::from_secs(20));
		answer.expect("the database was read")
	}

	fn titles(config: &LutrisApplicationScannerConfig) -> Result<Vec<String>, UnitError> {
		let config = config.clone();
		let scan = at_once(move || scan(&config));
		let unit = scan.units.into_iter().next().unwrap();
		unit.result
			.map(|games| games.into_iter().map(|game| game.application.title).collect())
	}

	/// The scanner of a profile. The folder is outside the home folder, so it is read where it is.
	fn in_profile(pga_db: PathBuf) -> LutrisApplicationScannerConfig {
		LutrisApplicationScannerConfig {
			profile: Some("alex".into()),
			..config(pga_db)
		}
	}

	#[test]
	fn a_pipe_beside_the_database_holds_nothing_up() {
		let directory = super::super::tests::outside_home();
		let db = directory.path().join("pga.db");
		database(&db, &[(1, "Lantern", "lantern", true)]);
		for suffix in ["-journal", "-wal", "-shm"] {
			let pipe = directory.path().join(format!("pga.db{suffix}"));
			let mode = rustix::fs::Mode::from_raw_mode(0o600);
			rustix::fs::mknodat(rustix::fs::CWD, &pipe, rustix::fs::FileType::Fifo, mode, 0).unwrap();
			assert_eq!(titles(&in_profile(db.clone())).unwrap(), ["Lantern"], "{suffix}");
			assert!(
				titles(&config(db.clone())).is_err(),
				"{suffix}: refused, not waited for"
			);
			std::fs::remove_file(pipe).unwrap();
		}
		assert_eq!(titles(&config(db)).unwrap(), ["Lantern"]);
	}

	#[test]
	fn a_profiles_database_is_read_without_its_journals() {
		let directory = super::super::tests::outside_home();
		let db = directory.path().join("pga.db");
		let writer = Connection::open(&db).unwrap();
		writer.pragma_update(None, "journal_mode", "wal").unwrap();
		database(&db, &[(1, "Lantern", "lantern", true)]);
		writer
			.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
			.unwrap();
		assert_eq!(
			titles(&in_profile(db.clone())).unwrap(),
			["Lantern"],
			"a database with a log"
		);
		assert_eq!(titles(&config(db)).unwrap(), ["Lantern"]);

		let empty = directory.path().join("empty.db");
		std::fs::write(&empty, "").unwrap();
		assert!(matches!(titles(&in_profile(empty)), Err(UnitError::Corrupt(_))));
		let corrupt = directory.path().join("corrupt.db");
		std::fs::write(&corrupt, "this is not a database, just a partial write").unwrap();
		assert!(matches!(titles(&in_profile(corrupt)), Err(UnitError::Corrupt(_))));
	}

	#[test]
	fn a_database_that_never_ends_is_given_up() {
		let directory = super::super::tests::outside_home();
		// The view gives a game for every number that `which` lets through.
		let view = |name: &str, which: &str| {
			let db = directory.path().join(name);
			let sql = format!(
				"CREATE VIEW games AS WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n)
				 SELECT id, 'Lantern ' || id AS name, 'lantern-' || id AS slug, 1 AS installed FROM n WHERE {which}",
			);
			Connection::open(&db).unwrap().execute_batch(&sql).unwrap();
			in_profile(db)
		};
		assert_eq!(titles(&view("many.db", "1")).unwrap().len(), MOST_IN_PROFILE);
		assert!(matches!(titles(&view("none.db", "id < 0")), Err(UnitError::Corrupt(_))));
	}

	fn database(path: &Path, games: &[(i64, &str, &str, bool)]) {
		let conn = Connection::open(path).unwrap();
		conn.execute_batch(
			"CREATE TABLE IF NOT EXISTS games (id INTEGER PRIMARY KEY, name TEXT, slug TEXT, directory TEXT, installed INTEGER)",
		)
		.unwrap();
		conn.execute("DELETE FROM games", []).unwrap();
		for (id, name, slug, installed) in games {
			conn.execute(
				"INSERT INTO games (id, name, slug, installed) VALUES (?1, ?2, ?3, ?4)",
				rusqlite::params![id, name, slug, *installed as i64],
			)
			.unwrap();
		}
	}

	fn config(pga_db: PathBuf) -> LutrisApplicationScannerConfig {
		LutrisApplicationScannerConfig {
			pga_db,
			command: vec!["lutris".into(), "lutris:rungame/{slug}".into()],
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

	#[test]
	fn scans_installed_games_with_cover_art_next_to_the_database() {
		let directory = tempfile::tempdir().unwrap();
		let db = directory.path().join("pga.db");
		database(
			&db,
			&[
				(1, "Quake", "quake", true),
				(2, "Doom", "doom", false),
				(3, "Bad", "../x", true),
			],
		);
		std::fs::create_dir_all(directory.path().join("coverart")).unwrap();
		let cover = directory.path().join("coverart/quake.jpg");
		std::fs::write(&cover, "jpg").unwrap();

		let mut config = config(db);
		config.prep_command = vec![PrepCommand {
			do_command: vec!["prepare".into(), "{slug}".into()],
			undo: vec!["restore".into()],
		}];
		let result = scan(&config);
		let entries = result.units[0].result.as_ref().unwrap();
		assert_eq!(entries[0].application.prep_command, config.prep_command);
		assert_eq!(entries.len(), 1);
		assert_eq!(entries[0].native_id, "quake");
		assert_eq!(entries[0].aliases, vec!["lutris:id:1".to_string()]);
		assert_eq!(entries[0].application.command, vec!["lutris", "lutris:rungame/quake"]);
		assert_eq!(entries[0].application.boxart, Some(cover));
	}

	#[test]
	fn identifies_direct_wine_game_from_its_lutris_entry() {
		let directory = tempfile::tempdir().unwrap();
		let db = directory.path().join("pga.db");
		database(
			&db,
			&[
				(1, "Genshin Impact", "genshin-impact", true),
				(2, "Genshin Impact (HoYoPlay)", "genshin-impact-hoyoplay", true),
			],
		);
		let conn = Connection::open(&db).unwrap();
		conn.execute_batch(
			"ALTER TABLE games ADD COLUMN runner TEXT;
			ALTER TABLE games ADD COLUMN configpath TEXT;
			UPDATE games SET runner = 'wine', configpath = slug;",
		)
		.unwrap();
		std::fs::write(
			directory.path().join("genshin-impact.yml"),
			"game:\n  exe: /prefix/drive_c/Program Files/HoYoPlay/games/Genshin\n    Impact game/GenshinImpact.exe\n",
		)
		.unwrap();
		std::fs::write(
			directory.path().join("genshin-impact-hoyoplay.yml"),
			"game:\n  exe: /prefix/drive_c/Program Files/HoYoPlay/launcher.exe\n",
		)
		.unwrap();
		let hints = read_games(&db, false)
			.unwrap()
			.into_iter()
			.map(|(_, name, _, config)| game_executable(directory.path(), &config.unwrap(), &name))
			.collect::<Vec<_>>();
		assert_eq!(hints, vec![Some("GenshinImpact.exe".into()), None]);
		assert_eq!(
			game_executable(directory.path(), "../genshin-impact", "Genshin Impact"),
			None
		);
	}

	/// A new Lutris installation has no `~/.config/lutris` and keeps the games' files in its data folder.
	#[test]
	fn game_files_are_looked_for_where_lutris_keeps_them() {
		let home = tempfile::tempdir().unwrap();
		let (config, data) = (
			home.path().join(".config/lutris"),
			home.path().join(".local/share/lutris"),
		);
		assert_eq!(lutris_dir(config.clone(), Some(data.clone())), data);
		assert_eq!(lutris_dir(config.clone(), None), config);
		std::fs::create_dir_all(&data).unwrap();
		assert_eq!(lutris_dir(config.clone(), Some(data.clone())), data);
		std::fs::create_dir_all(&config).unwrap();
		assert_eq!(lutris_dir(config.clone(), Some(data)), config);
	}

	#[test]
	fn a_missing_database_is_empty_and_a_corrupt_one_is_an_error() {
		let directory = tempfile::tempdir().unwrap();
		let result = scan(&config(directory.path().join("pga.db")));
		assert_eq!(result.units[0].result.as_ref().unwrap().len(), 0);

		let corrupt = directory.path().join("corrupt.db");
		std::fs::write(&corrupt, "this is not a database, just a partial write").unwrap();
		let result = scan(&config(corrupt));
		assert!(matches!(result.units[0].result, Err(UnitError::Corrupt(_))));
	}
}
