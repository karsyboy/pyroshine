//! Tells a client how far the start of the application is (`0x5548`), so it can
//! keep its own screen, with the game's cover, over the stream until the game's
//! window is in front. Only for a client that asked in its launch or resume
//! (`rlLaunchCurtain=1`), and only while `[stream].launch_curtain` is on.
//!
//! The client draws the screen and always lets the player leave it. It lifts it
//! when the host says so or has said nothing for 10 s, so an unchanged state is
//! repeated. The native API shows the same state and lets the player lift the screen
//! there ([`SharedCurtain`]).
//!
//! Layout, little-endian: version u8, phase u8, flags u8, prompt u8, sequence
//! u32, milliseconds since the start u32, launcher length u8, title length u16,
//! reason length u16, and the three texts. After upstream Moonshine's
//! `launch_curtain.rs` (37a24abe).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Notify, watch};

use super::overlay::Message;
use crate::session::status::ForegroundApplication;
use crate::session::steam_game::{SteamGame, SteamGameState};

pub(crate) const MESSAGE_TYPE: u16 = 0x5548;
/// `LaunchCurtainVersion` in `/serverinfo`, and of the message.
pub(crate) const VERSION: u8 = 1;

const REPEAT: Duration = Duration::from_secs(2);
/// The host gives up. The client would by itself after 60 s.
const LIMIT: Duration = Duration::from_secs(45);
/// How long the game's window must be in front: longer than a window that only
/// flashes up.
const SETTLE: Duration = Duration::from_millis(500);
/// How long Steam may be in front without starting the game before it counts as
/// waiting for the player. In Game Mode all of Steam is one window, so nothing
/// else tells a sign-in or a question from Steam's own start, which mostly
/// takes 5 to 10 s.
const PATIENCE: Duration = Duration::from_secs(20);
const LIMIT_REASON: &str = "No window of the application came to the front within 45 seconds.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Phase {
	Starting = 1,
	AttentionNeeded = 4,
	Ready = 5,
	/// The player wants to see the PC's screen.
	Dismissed = 6,
	TimedOut = 7,
}

impl Phase {
	/// Its name in the native API.
	pub(crate) fn id(self) -> &'static str {
		match self {
			Self::Starting => "starting_app",
			Self::AttentionNeeded => "attention_needed",
			Self::Ready => "ready",
			Self::Dismissed => "dismissed",
			Self::TimedOut => "timed_out",
		}
	}

	pub(crate) fn reason(self) -> Option<&'static str> {
		(self == Self::TimedOut).then_some(LIMIT_REASON)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Prompt {
	None = 0,
	Update = 1,
	Other = 3,
}

impl Prompt {
	pub(crate) fn id(self) -> Option<&'static str> {
		match self {
			Self::None => None,
			Self::Update => Some("update"),
			Self::Other => Some("prompt"),
		}
	}
}

/// A session's screen as the native API shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShownCurtain {
	/// Grows with every change. The first is 1.
	pub revision: u64,
	/// It covers the client's stream.
	pub up: bool,
	pub phase: Phase,
	pub prompt: Prompt,
	/// Since when `prompt` is there.
	pub prompt_since: SystemTime,
	/// When the application was started, once a stream runs.
	pub started: Option<Instant>,
}

/// What the control stream and the native API share about the screen. One for
/// each session.
#[derive(Default)]
pub(crate) struct SharedCurtain {
	shown: Mutex<ShownCurtain>,
	dismissed: Notify,
}

impl Default for ShownCurtain {
	fn default() -> Self {
		Self {
			revision: 1,
			up: false,
			phase: Phase::Ready,
			prompt: Prompt::None,
			prompt_since: SystemTime::UNIX_EPOCH,
			started: None,
		}
	}
}

impl std::fmt::Debug for SharedCurtain {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.shown().fmt(f)
	}
}

impl SharedCurtain {
	pub(crate) fn shown(&self) -> ShownCurtain {
		*self.shown.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The player wants to see the PC's screen. Without one that is up, nothing
	/// happens.
	pub(crate) fn dismiss(&self) -> bool {
		let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
		if !shown.up {
			return false;
		}
		shown.show(false, Phase::Dismissed, Prompt::None);
		// The client hears of it from the control stream.
		self.dismissed.notify_one();
		true
	}
}

impl ShownCurtain {
	fn show(&mut self, up: bool, phase: Phase, prompt: Prompt) {
		if (self.up, self.phase, self.prompt) == (up, phase, prompt) {
			return;
		}
		if self.prompt != prompt {
			self.prompt_since = SystemTime::now();
		}
		(self.up, self.phase, self.prompt) = (up, phase, prompt);
		self.revision += 1;
	}
}

/// The application's window was seen.
const WINDOW_SEEN: u8 = 0x02;
/// The player may leave the screen.
const DISMISSIBLE: u8 = 0x08;

/// What a session knows about the start of its application.
#[derive(Clone, Debug)]
pub(crate) struct LaunchProgress {
	pub started: Instant,
	pub foreground: watch::Receiver<Option<ForegroundApplication>>,
	/// For a game that Steam starts; Steam's own windows are then not the game.
	pub steam_game: Option<watch::Receiver<Option<SteamGame>>>,
	pub shared: Arc<SharedCurtain>,
}

/// The window in front, as far as it matters here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
	Nothing,
	/// Steam, which is to start the game.
	Steam,
	Application,
}

/// One client's screen, until it lifts.
struct Curtain {
	front: Front,
	/// When `front` came to the front.
	since: Instant,
	sequence: u32,
	last: Option<(Instant, Phase, Prompt)>,
}

pub(super) struct LaunchCurtain {
	progress: LaunchProgress,
	curtain: Option<Curtain>,
}

impl LaunchCurtain {
	pub(super) fn new(progress: LaunchProgress) -> Self {
		Self {
			progress,
			curtain: None,
		}
	}

	/// Another client; `asked` for the messages or not.
	pub(super) fn begin(&mut self, asked: bool, now: Instant) {
		let front = self.front();
		let phase = if asked { Phase::Starting } else { Phase::Ready };
		self.publish(asked, phase, Prompt::None);
		self.curtain = asked.then(|| Curtain {
			// A game that ran before the client came needs no wait.
			since: match front {
				Front::Application => now.checked_sub(SETTLE).unwrap_or(now),
				_ => now,
			},
			front,
			sequence: 0,
			last: None,
		});
	}

	fn publish(&self, up: bool, phase: Phase, prompt: Prompt) {
		let mut shown = self
			.progress
			.shared
			.shown
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		shown.started = Some(self.progress.started);
		shown.show(up, phase, prompt);
	}

	/// The window in front or Steam's state changed, or the player lifts the screen. Never ends without a client
	/// that waits for it.
	pub(super) async fn changed(&mut self) {
		if self.curtain.is_none() {
			return std::future::pending().await;
		}
		let steam = async {
			if let Some(steam) = &mut self.progress.steam_game
				&& steam.changed().await.is_ok()
			{
				return;
			}
			std::future::pending().await
		};
		let foreground = async {
			if self.progress.foreground.changed().await.is_err() {
				std::future::pending::<()>().await;
			}
		};
		tokio::select! {
			() = steam => {},
			() = foreground => {},
			() = self.progress.shared.dismissed.notified() => {},
		}
	}

	/// When [`Self::poll`] has something to do next.
	pub(super) fn due_at(&self) -> Option<Instant> {
		let curtain = self.curtain.as_ref()?;
		let Some((sent, ..)) = curtain.last else {
			return Some(curtain.since);
		};
		let front = match curtain.front {
			Front::Nothing => None,
			Front::Steam => Some(curtain.since + PATIENCE),
			Front::Application => Some(curtain.since + SETTLE),
		};
		// What passed already was acted on.
		front
			.filter(|due| *due > sent)
			.into_iter()
			.chain([sent + REPEAT, self.progress.started + LIMIT])
			.min()
	}

	/// The message to send now, if any.
	pub(super) fn poll(&mut self, now: Instant) -> Option<Message> {
		let front = self.front();
		let curtain = self.curtain.as_mut()?;
		if curtain.front != front {
			curtain.front = front;
			curtain.since = now;
		}
		let elapsed = now.saturating_duration_since(self.progress.started);
		let dismissed = self.progress.shared.shown().phase == Phase::Dismissed;
		let (phase, prompt) = match dismissed {
			true => (Phase::Dismissed, Prompt::None),
			false => self.state(now, elapsed)?,
		};
		let curtain = self.curtain.as_mut()?;
		if curtain.last.is_some_and(|(sent, last_phase, last_prompt)| {
			(last_phase, last_prompt) == (phase, prompt) && now.saturating_duration_since(sent) < REPEAT
		}) {
			return None;
		}
		if curtain
			.last
			.is_none_or(|(_, last_phase, last_prompt)| (last_phase, last_prompt) != (phase, prompt))
		{
			tracing::debug!(
				?phase,
				?prompt,
				?elapsed,
				"Telling the client how far the application's start is"
			);
		}
		let launcher = if self.progress.steam_game.is_some() {
			"steam"
		} else {
			""
		};
		let body = encode(phase, prompt, curtain.sequence, elapsed, launcher);
		let up = matches!(phase, Phase::Starting | Phase::AttentionNeeded);
		if !up {
			self.curtain = None;
		} else {
			curtain.sequence = curtain.sequence.wrapping_add(1);
			curtain.last = Some((now, phase, prompt));
		}
		self.publish(up, phase, prompt);
		Some(Message {
			message_type: MESSAGE_TYPE,
			body,
		})
	}

	fn steam_state(&self) -> Option<SteamGameState> {
		self.progress
			.steam_game
			.as_ref()
			.and_then(|steam| steam.borrow().as_ref().map(|game| game.state))
	}

	fn front(&self) -> Front {
		let foreground = self.progress.foreground.borrow();
		match &*foreground {
			None => Front::Nothing,
			// Once the game ended, Steam is what there is to see.
			Some(window)
				if window.steam
					&& self.progress.steam_game.is_some()
					&& self.steam_state() != Some(SteamGameState::Exited) =>
			{
				Front::Steam
			},
			Some(_) => Front::Application,
		}
	}

	fn state(&self, now: Instant, elapsed: Duration) -> Option<(Phase, Prompt)> {
		let curtain = self.curtain.as_ref()?;
		let in_front = now.saturating_duration_since(curtain.since);
		let steam = self.steam_state();
		Some(match curtain.front {
			Front::Application if in_front >= SETTLE => (Phase::Ready, Prompt::None),
			_ if elapsed >= LIMIT => (Phase::TimedOut, Prompt::None),
			_ if steam == Some(SteamGameState::Updating) => (Phase::AttentionNeeded, Prompt::Update),
			Front::Steam if in_front >= PATIENCE && steam != Some(SteamGameState::Running) => {
				(Phase::AttentionNeeded, Prompt::Other)
			},
			_ => (Phase::Starting, Prompt::None),
		})
	}
}

fn encode(phase: Phase, prompt: Prompt, sequence: u32, elapsed: Duration, launcher: &str) -> Vec<u8> {
	let flags = match phase {
		Phase::Ready => WINDOW_SEEN,
		Phase::Dismissed | Phase::TimedOut => 0,
		Phase::Starting | Phase::AttentionNeeded => DISMISSIBLE,
	};
	let reason = phase.reason().unwrap_or_default();
	let mut body = vec![VERSION, phase as u8, flags, prompt as u8];
	body.extend(sequence.to_le_bytes());
	body.extend(u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX).to_le_bytes());
	body.push(launcher.len() as u8);
	// No title of the window that waits: all of Steam is one.
	body.extend(0_u16.to_le_bytes());
	body.extend((reason.len() as u16).to_le_bytes());
	body.extend(launcher.as_bytes());
	body.extend(reason.as_bytes());
	body
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Start {
		curtain: LaunchCurtain,
		foreground: watch::Sender<Option<ForegroundApplication>>,
		steam: watch::Sender<Option<SteamGame>>,
		at: Instant,
	}

	impl Start {
		fn new(steam_game: bool) -> Self {
			let (foreground, front) = watch::channel(None);
			let (steam, state) = watch::channel(None);
			let at = Instant::now();
			let mut curtain = LaunchCurtain::new(LaunchProgress {
				started: at,
				foreground: front,
				steam_game: steam_game.then_some(state),
				shared: Default::default(),
			});
			curtain.begin(true, at);
			Self {
				curtain,
				foreground,
				steam,
				at,
			}
		}

		fn show(&self, title: &str, steam: bool) {
			self.foreground.send_replace(Some(ForegroundApplication {
				title: title.into(),
				steam,
			}));
		}

		fn steam_says(&self, state: SteamGameState) {
			self.steam.send_replace(Some(SteamGame {
				app_id: 620,
				state,
				since: std::time::SystemTime::now(),
			}));
		}

		/// Phase and prompt of the message at `seconds`.
		fn poll(&mut self, seconds: f32) -> Option<(u8, u8)> {
			let body = self.curtain.poll(self.at + Duration::from_secs_f32(seconds))?.body;
			Some((body[1], body[3]))
		}
	}

	const STARTING: Option<(u8, u8)> = Some((1, 0));
	const READY: Option<(u8, u8)> = Some((5, 0));

	#[test]
	fn the_screen_lifts_once_the_window_stays_in_front() {
		let mut start = Start::new(false);
		assert_eq!(start.curtain.due_at(), Some(start.at));
		assert_eq!(start.poll(0.0), STARTING);
		assert_eq!(start.poll(1.0), None, "nothing changed");
		assert_eq!(start.curtain.due_at(), Some(start.at + REPEAT));
		assert_eq!(start.poll(2.0), STARTING, "repeated");
		start.show("Splash", false);
		assert_eq!(start.poll(3.0), None);
		assert_eq!(start.curtain.due_at(), Some(start.at + Duration::from_millis(3500)));
		start.foreground.send_replace(None);
		assert_eq!(start.poll(3.2), None, "it only flashed up");
		start.show("Game", false);
		assert_eq!(start.poll(3.4), None);
		assert_eq!(start.poll(3.95), READY);
		assert_eq!(start.poll(9.0), None, "for good");
		assert_eq!(start.curtain.due_at(), None);
	}

	#[test]
	fn a_game_that_runs_already_needs_no_screen() {
		let mut start = Start::new(false);
		start.show("Game", false);
		start.curtain.begin(true, start.at);
		assert_eq!(start.poll(0.0), READY);
		start.curtain.begin(false, start.at);
		assert_eq!(start.poll(0.0), None, "this client did not ask");
	}

	#[test]
	fn steam_is_not_the_game_it_starts() {
		let mut start = Start::new(true);
		start.steam_says(SteamGameState::Launching);
		assert_eq!(start.poll(0.0), STARTING);
		start.show("Steam Big Picture Mode", true);
		assert_eq!(start.poll(5.0), STARTING, "it is starting, too");
		assert_eq!(start.poll(24.9), STARTING);
		assert_eq!(start.curtain.due_at(), Some(start.at + Duration::from_secs(25)));
		assert_eq!(start.poll(25.0), Some((4, 3)), "a sign-in or a question");
		start.steam_says(SteamGameState::Updating);
		assert_eq!(start.poll(25.1), Some((4, 1)));
		start.steam_says(SteamGameState::Running);
		assert_eq!(start.poll(26.0), STARTING, "its window will come");
		start.show("Portal 2", false);
		assert_eq!(start.poll(26.1), None);
		assert_eq!(start.poll(26.6), READY);

		// The game ended before this client came: Steam is all there is.
		start.show("Steam Big Picture Mode", true);
		start.steam_says(SteamGameState::Exited);
		start.curtain.begin(true, start.at);
		assert_eq!(start.poll(0.0), READY);

		// Steam itself was launched.
		let mut start = Start::new(false);
		start.show("Steam Big Picture Mode", true);
		assert_eq!(start.poll(0.0), STARTING);
		assert_eq!(start.poll(0.5), READY);
	}

	#[test]
	fn the_host_gives_up_with_a_reason() {
		let mut start = Start::new(false);
		start.poll(0.0);
		let body = start.curtain.poll(start.at + LIMIT).unwrap().body;
		assert_eq!((body[1], body[2]), (7, 0));
		assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 45_000);
		assert_eq!(&body[17..], LIMIT_REASON.as_bytes());
		assert_eq!(start.poll(60.0), None);
	}

	/// The native API shows what the client is told, and the player lifts the
	/// screen from there.
	#[test]
	fn the_player_lifts_the_screen() {
		let mut start = Start::new(true);
		let shared = start.curtain.progress.shared.clone();
		assert!(shared.shown().up);
		start.steam_says(SteamGameState::Updating);
		start.poll(0.0);
		let shown = shared.shown();
		assert_eq!(
			(shown.up, shown.phase, shown.prompt),
			(true, Phase::AttentionNeeded, Prompt::Update)
		);
		assert_ne!(shown.prompt_since, SystemTime::UNIX_EPOCH);
		start.poll(2.0);
		assert_eq!(shared.shown().revision, shown.revision, "only repeated");

		assert!(shared.dismiss());
		assert_eq!((shared.shown().up, shared.shown().phase), (false, Phase::Dismissed));
		assert!(shared.shown().revision > shown.revision);
		assert_eq!(start.poll(2.1), Some((6, 0)), "the client hears of it at once");
		assert_eq!(start.poll(5.0), None);
		assert!(!shared.dismiss(), "there is none");

		// The next client starts with its own.
		start.curtain.begin(true, start.at);
		assert_eq!(start.poll(6.0), Some((4, 1)));
		start.curtain.begin(false, start.at);
		assert_eq!((shared.shown().up, shared.shown().phase), (false, Phase::Ready));
		assert!(!shared.dismiss());
	}

	#[tokio::test]
	async fn a_change_wakes_only_for_a_client_that_waits() {
		let mut start = Start::new(true);
		start.show("Game", false);
		start.curtain.changed().await;
		start.steam_says(SteamGameState::Running);
		start.curtain.changed().await;
		start.curtain.progress.shared.dismiss();
		start.curtain.changed().await;
		start.curtain.begin(false, start.at);
		start.show("Other", false);
		let wait = tokio::time::timeout(Duration::from_millis(30), start.curtain.changed());
		assert!(wait.await.is_err());
	}
}
