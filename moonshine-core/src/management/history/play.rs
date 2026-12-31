//! How long each profile was played, and which games.
//!
//! An entry of the history tells when a session began and ended, which includes the time that its
//! client was away or the game was paused, and the last window that was in front, which may be
//! Steam's own. So the session of a profile also records its [`Play`]: the streaming time without
//! pauses, by hour and by game. It is stored like the timeline, in a column of its own that no
//! page of the history reads.
//!
//! The titles of windows come from programs in the profile. They are only ever text to show, and
//! [`Play`] bounds their length and number.

use std::collections::{HashMap, VecDeque};

use moonshine_management::dto::{PlayedGame, ProfilePlayTime};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::session::manager::SessionView;
use crate::session::status::ForegroundApplication;
use crate::session::steam_game::{SteamGame, SteamGameState};

const HOUR_MS: u64 = 3_600_000;
/// The two periods that play times are given for, in days.
const RECENT_DAYS: u32 = 7;
const DAYS: u32 = 30;
/// The hours of [`DAYS`], and the one that has begun.
const HOURS: u64 = DAYS as u64 * 24 + 1;

/// Games that one session names. Time in others counts only for the profile.
const MOST_GAMES: usize = 32;
/// Characters of a title.
const LONGEST_TITLE: usize = 100;
/// Parts of one session: a month without an end has 721 hours. The oldest go first.
const MOST_PARTS: usize = 2_000;
/// Sessions that are added up, newest first: one every two minutes for a month.
const MOST_SESSIONS: u32 = 20_000;
/// Games that are listed for a profile.
const LISTED_GAMES: usize = 3;
/// Less is not worth a line.
const SHORTEST_MS: u64 = 60_000;

/// A game as a session shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Game {
	/// Steam's number for it, or 0. Titles of windows change while a game runs; this does not.
	app_id: u32,
	title: String,
}

impl Game {
	fn new(app_id: u32, title: &str) -> Option<Self> {
		let title: String = title
			.trim()
			.chars()
			.filter(|character| !character.is_control())
			.take(LONGEST_TITLE)
			.collect();
		(!title.is_empty()).then_some(Self { app_id, title })
	}

	/// What is played in a session now. `None` while Steam itself is in front.
	pub(crate) fn of(session: &SessionView) -> Option<Self> {
		Self::shown(
			&session.application_title,
			session.starts_steam,
			session.steam_game.as_ref(),
			session.foreground_application.as_ref(),
		)
	}

	fn shown(
		launched: &str,
		starts_steam: bool,
		steam_game: Option<&SteamGame>,
		window: Option<&ForegroundApplication>,
	) -> Option<Self> {
		if let Some(game) = steam_game
			&& game.state == SteamGameState::Running
		{
			return Self::new(game.app_id, launched);
		}
		if !starts_steam {
			return Self::new(0, launched);
		}
		// Windows of Steam outside of Big Picture, such as the sign-in, have no number.
		let window = window?;
		(window.app_id != 0 && !window.steam)
			.then(|| Self::new(window.app_id, &window.title))
			.flatten()
	}

	fn is(&self, other: &Self) -> bool {
		self.app_id == other.app_id && (self.app_id != 0 || self.title == other.title)
	}
}

/// Time played in one hour since 1970, with the game's place in [`Play::games`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Part(u64, Option<usize>, u64);

/// What was played in one session of a profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Play {
	/// `console`: its name in what a prerelease of 0.27 stored.
	#[serde(alias = "console")]
	profile: String,
	games: Vec<Game>,
	/// By hour.
	parts: VecDeque<Part>,
	#[serde(skip)]
	now: Option<usize>,
}

impl Play {
	pub(super) fn new(profile: &str) -> Self {
		Self {
			profile: profile.into(),
			games: Vec::new(),
			parts: VecDeque::new(),
			now: None,
		}
	}

	pub(super) fn is_in(&self, profile: &str) -> bool {
		self.profile == profile
	}

	/// What is played from now on.
	pub(super) fn set_game(&mut self, game: Option<Game>) {
		self.now = game.and_then(|game| match self.games.iter().position(|known| known.is(&game)) {
			Some(known) => {
				self.games[known] = game;
				Some(known)
			},
			None if self.games.len() < MOST_GAMES => {
				self.games.push(game);
				Some(self.games.len() - 1)
			},
			None => None,
		});
	}

	/// Add `played_ms` that ended at `at_ms`.
	pub(super) fn add(&mut self, at_ms: u64, played_ms: u64) {
		let hour = at_ms / HOUR_MS;
		let mut this_hour = self.parts.iter_mut().rev().take_while(|part| part.0 == hour);
		if let Some(part) = this_hour.find(|part| part.1 == self.now) {
			part.2 += played_ms;
			return;
		}
		self.parts.push_back(Part(hour, self.now, played_ms));
		while self.parts.len() > MOST_PARTS || self.parts.front().is_some_and(|part| part.0 + HOURS < hour) {
			self.parts.pop_front();
		}
	}
}

/// The two periods, which end now. The history may keep less than they ask for.
#[derive(Clone, Copy, Debug)]
pub(super) struct Periods {
	pub recent_days: u32,
	pub days: u32,
	now_ms: u64,
}

impl Periods {
	pub(super) fn new(retention_days: u32, now_ms: u64) -> Self {
		let days = DAYS.min(retention_days);
		Self {
			recent_days: RECENT_DAYS.min(days),
			days,
			now_ms,
		}
	}

	fn begin(&self, days: u32) -> u64 {
		self.now_ms.saturating_sub(u64::from(days) * 24 * HOUR_MS)
	}
}

/// The play of all sessions of one profile.
#[derive(Default)]
pub(super) struct Total {
	recent_ms: u64,
	played_ms: u64,
	/// By Steam's number, or by title without one; with the title to show.
	games: HashMap<(u32, Option<String>), (String, u64)>,
}

impl Total {
	fn add(&mut self, play: Play, periods: Periods) {
		// The hour in which a period begins counts as far as it can be in it.
		let within = |part: &Part, begin: u64| part.2.min(((part.0 + 1) * HOUR_MS).saturating_sub(begin));
		let (recent, begin) = (periods.begin(periods.recent_days), periods.begin(periods.days));
		let mut games = vec![0; play.games.len()];
		for part in &play.parts {
			let played = within(part, begin);
			self.recent_ms += within(part, recent);
			self.played_ms += played;
			if let Some(game) = part.1.and_then(|game| games.get_mut(game)) {
				*game += played;
			}
		}
		for (Game { app_id, title }, played) in play.games.into_iter().zip(games).filter(|(_, played)| *played > 0) {
			let key = (app_id, (app_id == 0).then(|| title.clone()));
			self.games.entry(key).or_insert((title, 0)).1 += played;
		}
	}

	/// `None`: not worth mentioning.
	fn play_time(self, id: String) -> Option<ProfilePlayTime> {
		let mut games: Vec<_> = self
			.games
			.into_values()
			.filter(|(_, played_ms)| *played_ms >= SHORTEST_MS)
			.map(|(title, played_ms)| PlayedGame { title, played_ms })
			.collect();
		games.sort_by(|a, b| b.played_ms.cmp(&a.played_ms).then_with(|| a.title.cmp(&b.title)));
		games.truncate(LISTED_GAMES);
		(self.played_ms >= SHORTEST_MS).then_some(ProfilePlayTime {
			id,
			recent_ms: self.recent_ms,
			played_ms: self.played_ms,
			games,
		})
	}
}

/// The profiles to add up, by id.
pub(super) struct Totals {
	/// With the time at which each was created: an earlier session was in another profile with
	/// the same id.
	profiles: HashMap<String, (u64, Total)>,
	periods: Periods,
}

impl Totals {
	pub(super) fn new(profiles: impl IntoIterator<Item = (String, u64)>, periods: Periods) -> Self {
		Self {
			profiles: profiles
				.into_iter()
				.map(|(id, created_at_ms)| (id, (created_at_ms, Total::default())))
				.collect(),
			periods,
		}
	}

	/// Add a session.
	pub(super) fn add(&mut self, started_at_ms: u64, play: Play) {
		if let Some((created_at_ms, total)) = self.profiles.get_mut(&play.profile)
			&& started_at_ms >= *created_at_ms
		{
			total.add(play, self.periods);
		}
	}

	/// By id. Profiles that were not played are left out.
	pub(super) fn play_times(self) -> Vec<ProfilePlayTime> {
		let mut profiles: Vec<_> = self
			.profiles
			.into_iter()
			.filter_map(|(id, (_, total))| total.play_time(id))
			.collect();
		profiles.sort_by(|a, b| a.id.cmp(&b.id));
		profiles
	}
}

/// Whether a session in a profile was ever recorded. Until then the database has nothing of this.
fn is_kept(connection: &Connection) -> rusqlite::Result<bool> {
	connection
		.prepare("SELECT 1 FROM sqlite_schema WHERE name = 'sessions_played'")?
		.exists([])
}

/// Store the play of the session `key`. Like the timeline, the column keeps `user_version`. The
/// index holds all that [`read`] needs, so that it does not go through the records and timelines.
pub(super) fn write(connection: &Connection, key: &str, play: &Play) -> rusqlite::Result<()> {
	if !is_kept(connection)? {
		let transaction = connection.unchecked_transaction()?;
		transaction.execute_batch(
			"ALTER TABLE sessions ADD COLUMN play TEXT;
			 CREATE INDEX sessions_played ON sessions(ended_at_ms, started_at_ms, play) WHERE play IS NOT NULL;",
		)?;
		transaction.commit()?;
	}
	let play = serde_json::to_string(play).expect("play times serialize");
	connection.execute(
		"UPDATE sessions SET play = ?2 WHERE session_key = ?1",
		params![key, play],
	)?;
	Ok(())
}

pub(super) const FINISHED: &str = "SELECT started_at_ms, play FROM sessions
	WHERE play IS NOT NULL AND ended_at_ms >= ?1 ORDER BY ended_at_ms DESC LIMIT ?2";

/// Add the finished sessions to `totals`.
pub(super) fn read(connection: &Connection, totals: &mut Totals) -> rusqlite::Result<()> {
	if !is_kept(connection)? {
		return Ok(());
	}
	let begin = totals.periods.begin(totals.periods.days);
	let mut statement = connection.prepare(FINISHED)?;
	let mut rows = statement.query(params![begin as i64, MOST_SESSIONS])?;
	while let Some(row) = rows.next()? {
		let started_at_ms: i64 = row.get(0)?;
		// Like an entry that cannot be read, it is left out.
		if let Ok(play) = serde_json::from_str(row.get_ref(1)?.as_str()?) {
			totals.add(started_at_ms.max(0) as u64, play);
		}
	}
	Ok(())
}

/// Forget what was played in `profile`. The sessions stay in the history. What cannot be read is
/// passed over: without the check, one such row would fail them all.
pub(super) fn forget(connection: &Connection, profile: &str) -> rusqlite::Result<()> {
	if is_kept(connection)? {
		connection.execute(
			"UPDATE sessions SET play = NULL WHERE play IS NOT NULL
			 AND CASE WHEN json_valid(play)
			     THEN coalesce(json_extract(play, '$.profile'), json_extract(play, '$.console')) END = ?1",
			params![profile],
		)?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	const DAY_MS: u64 = 24 * HOUR_MS;
	const NOW: u64 = 1_800_000_000_000;
	const MINUTE_MS: u64 = 60_000;

	fn game(app_id: u32, title: &str) -> Option<Game> {
		Game::new(app_id, title)
	}

	/// A session in `profile` that played `games`, each `(ended at, minutes, game)`.
	fn play(profile: &str, games: &[(u64, u64, Option<Game>)]) -> Play {
		let mut play = Play::new(profile);
		for (at_ms, minutes, game) in games {
			play.set_game(game.clone());
			play.add(*at_ms, minutes * MINUTE_MS);
		}
		play
	}

	fn totals() -> Totals {
		Totals::new([("alex".to_string(), 0)], Periods::new(90, NOW))
	}

	fn listed(time: &ProfilePlayTime) -> Vec<(&str, u64)> {
		let minutes = |game: &PlayedGame| game.played_ms / MINUTE_MS;
		time.games
			.iter()
			.map(|game| (game.title.as_str(), minutes(game)))
			.collect()
	}

	#[test]
	fn a_game_is_what_was_launched_or_what_steam_started() {
		let of = |starts_steam: bool, state: Option<SteamGameState>, window: Option<(u32, bool)>| {
			let steam_game = state.map(|state| SteamGame {
				app_id: 100,
				state,
				since: std::time::SystemTime::now(),
			});
			let window = window.map(|(app_id, steam)| ForegroundApplication {
				title: "Window".into(),
				steam,
				app_id,
			});
			Game::shown("Launched", starts_steam, steam_game.as_ref(), window.as_ref())
		};
		use SteamGameState::{Exited, Launching, Running};
		assert_eq!(of(true, Some(Running), Some((100, false))), game(100, "Launched"));
		assert_eq!(of(true, Some(Launching), Some((769, true))), None);
		assert_eq!(
			of(true, Some(Exited), Some((200, false))),
			game(200, "Window"),
			"another one"
		);
		assert_eq!(
			of(true, None, Some((200, false))),
			game(200, "Window"),
			"from Big Picture"
		);
		assert_eq!(of(true, None, Some((0, false))), None, "Steam's sign-in");
		assert_eq!(of(true, None, None), None);
		assert_eq!(of(false, None, Some((0, false))), game(0, "Launched"));
	}

	#[test]
	fn time_counts_in_the_periods_in_which_it_was_played() {
		let mut totals = totals();
		// One session that was left open for forty days.
		let harbor = game(100, "Harbor Lights");
		totals.add(
			NOW - 40 * DAY_MS,
			play(
				"alex",
				&[
					(NOW - 35 * DAY_MS, 50, harbor.clone()),
					(NOW - 20 * DAY_MS, 40, harbor.clone()),
					(NOW - 2 * DAY_MS, 30, harbor.clone()),
				],
			),
		);
		totals.add(NOW - HOUR_MS, play("alex", &[(NOW, 20, None)]));
		let times = totals.play_times();
		assert_eq!(times.len(), 1);
		assert_eq!(
			(times[0].recent_ms, times[0].played_ms),
			(50 * MINUTE_MS, 90 * MINUTE_MS)
		);
		assert_eq!(
			listed(&times[0]),
			[("Harbor Lights", 70)],
			"time in Steam itself has no game"
		);
	}

	#[test]
	fn the_hour_in_which_a_period_begins_counts_only_as_far_as_it_is_in_it() {
		let begin = NOW - 7 * DAY_MS;
		let within = HOUR_MS - begin % HOUR_MS;
		let mut totals = totals();
		totals.add(0, play("alex", &[(begin, 60, None)]));
		assert_eq!(totals.play_times()[0].recent_ms, within.min(HOUR_MS));
	}

	#[test]
	fn a_history_that_keeps_less_gives_shorter_periods() {
		let days = |retention| {
			let periods = Periods::new(retention, NOW);
			(periods.recent_days, periods.days)
		};
		assert_eq!((days(90), days(14), days(3)), ((7, 30), (7, 14), (3, 3)));
	}

	#[test]
	fn a_game_is_one_whatever_its_window_is_called() {
		let mut totals = totals();
		totals.add(
			0,
			play(
				"alex",
				&[
					(NOW, 5, game(100, "Harbor Lights - 60 FPS")),
					(NOW, 5, game(100, "Harbor Lights - 59 FPS")),
					(NOW, 7, game(0, "Moss & Iron")),
				],
			),
		);
		totals.add(0, play("alex", &[(NOW, 5, game(100, "Harbor Lights"))]));
		totals.add(
			0,
			play(
				"alex",
				&[
					(NOW, 7, game(0, "Moss & Iron")),
					(NOW, 3, game(300, "Tin Lantern")),
					(NOW, 2, game(400, "Quiet Orbit")),
				],
			),
		);
		let times = totals.play_times();
		assert_eq!(
			listed(&times[0]),
			[("Harbor Lights - 59 FPS", 15), ("Moss & Iron", 14), ("Tin Lantern", 3)]
		);
	}

	#[test]
	fn another_profile_with_the_same_id_starts_at_nothing() {
		let mut totals = Totals::new(
			[("alex".to_string(), NOW - DAY_MS), ("sam".to_string(), 0)],
			Periods::new(90, NOW),
		);
		totals.add(NOW - 2 * DAY_MS, play("alex", &[(NOW - 2 * DAY_MS, 30, None)]));
		totals.add(NOW - HOUR_MS, play("gone", &[(NOW, 30, None)]));
		totals.add(NOW - HOUR_MS, play("sam", &[(NOW, 30, None)]));
		let times = totals.play_times();
		assert_eq!(times.iter().map(|time| time.id.as_str()).collect::<Vec<_>>(), ["sam"]);
	}

	#[test]
	fn less_than_a_minute_is_not_mentioned() {
		let mut totals = totals();
		let mut short = play("alex", &[]);
		short.add(NOW, SHORTEST_MS - 1);
		totals.add(0, short);
		assert_eq!(totals.play_times(), []);
	}

	/// A program can give its windows any title, and any Steam number, as often as it likes.
	#[test]
	fn what_windows_say_is_bounded() {
		let long = Game::new(1, &format!("\u{1b}[2J{}\n", "x".repeat(1 << 20))).unwrap();
		assert_eq!(long.title.len(), LONGEST_TITLE);
		assert!(!long.title.contains('\u{1b}'));
		assert_eq!(Game::new(1, " \n\t"), None);

		let mut play = Play::new("alex");
		// Two games an hour for forty days, five minutes at a time: only the hour of a part counts.
		const LAST_HOUR: u32 = 40 * 24 * 3600 - 3600;
		for second in (0..LAST_HOUR).step_by(300) {
			play.set_game(game(second / 1800 % 2 + 1, &"é".repeat(200)));
			play.add(NOW + u64::from(second) * 1000, 300_000);
		}
		// Another game every second in the last hour.
		for second in LAST_HOUR..LAST_HOUR + 3600 {
			play.set_game(game(second + 1, &"é".repeat(200)));
			play.add(NOW + u64::from(second) * 1000, 1000);
		}
		assert_eq!(play.games.len(), MOST_GAMES);
		assert!(play.parts.len() <= MOST_PARTS && play.parts.len() >= 2 * 24 * DAYS as usize);
		assert!(serde_json::to_string(&play).unwrap().len() < 64 << 10);
		let mut totals = Totals::new([("alex".to_string(), 0)], Periods::new(90, NOW + 40 * DAY_MS));
		totals.add(NOW, play);
		let times = totals.play_times();
		assert_eq!(times[0].games.len(), 2, "the others were played for a second each");
		let month = u64::from(DAYS) * DAY_MS;
		assert!(
			(month - HOUR_MS..=month).contains(&times[0].played_ms),
			"time in games without a name counts, too"
		);
	}
}
