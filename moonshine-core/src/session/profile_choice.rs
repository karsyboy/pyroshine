//! The selection of a profile in the stream, when a client starts something that several of its
//! profiles have.
//!
//! The session exists by then, with its streams, but runs no application. A window of Pyroshine's
//! own in the session's compositor (`window.rs`) shows the profiles, and the player chooses with a
//! controller, keyboard, mouse or finger. The web server waits for the [`Answer`] and has the
//! session manager start the application in that profile (`SessionManager::launch_chosen`); the
//! window then says so until the application's first window is there, or why it did not start.
//!
//! [`ProfileSelection`] is what they share. `screen.rs` decides what an input does, `picture.rs`
//! draws it, with the profiles' `icons.rs`.

use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::{mpsc, watch};

use crate::session::failure::SessionFailure;
use crate::session::stream::control::input::gamepad::GamepadUpdate;

mod icons;
mod picture;
mod screen;
mod text;
mod window;

pub(crate) use self::icons::{IconSource, from_registry as registry_icons};
pub(crate) use self::window::{APP_ID, open};

/// A profile that the player can choose.
#[derive(Clone, Debug)]
pub(crate) struct Choice {
	/// Its id, or `None` for the Main profile.
	pub profile: Option<String>,
	pub name: String,
	/// `#rrggbb`.
	pub color: Option<String>,
}

/// What the player wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	/// The application in this one of the [`ProfileSelection::choices`].
	Profile(usize),
	/// Nothing.
	Leave,
	/// Nobody was there for [`screen::PATIENCE`].
	Nobody,
}

/// How far a selection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
	/// The player has the choice.
	Choosing,
	/// The application is started, since then.
	Starting(Instant),
}

/// What one press on any controller does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	Left,
	Right,
	Up,
	Down,
	Confirm,
	Back,
}

/// What the window is told.
#[derive(Debug)]
enum Message {
	Action(Action),
	/// The chosen profile starts the application.
	Starting,
	/// It did not start: a sentence for the player.
	Failed(&'static str),
}

/// One selection, from the launch until the application runs or the session ends.
pub(crate) struct ProfileSelection {
	/// What is to be started.
	pub title: String,
	/// At least two, the one to begin with first.
	pub choices: Vec<Choice>,
	icons: IconSource,
	stage: watch::Sender<Stage>,
	/// For the window, as long as there is one: `None` once it is gone. The control stream has
	/// the selection, and gives it every controller's presses, until the session ends.
	messages: Mutex<Option<Vec<Message>>>,
	/// Readable while there are messages.
	wake: OwnedFd,
	pads: Mutex<HashMap<u16, Held>>,
	answers: (
		mpsc::UnboundedSender<Answer>,
		tokio::sync::Mutex<mpsc::UnboundedReceiver<Answer>>,
	),
}

impl std::fmt::Debug for ProfileSelection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let profiles = self.choices.iter().map(|choice| &choice.profile);
		f.debug_list().entries(profiles).finish()
	}
}

impl PartialEq for ProfileSelection {
	/// Each selection is only itself.
	fn eq(&self, other: &Self) -> bool {
		std::ptr::eq(self, other)
	}
}

impl Eq for ProfileSelection {}

impl ProfileSelection {
	pub(crate) fn new(title: String, choices: Vec<Choice>, icons: IconSource) -> std::io::Result<Arc<Self>> {
		use rustix::event::{EventfdFlags, eventfd};
		let (sender, answers) = mpsc::unbounded_channel();
		Ok(Arc::new(Self {
			title,
			choices,
			icons,
			stage: watch::Sender::new(Stage::Choosing),
			messages: Mutex::new(Some(Vec::new())),
			wake: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
			pads: Default::default(),
			answers: (sender, tokio::sync::Mutex::new(answers)),
		}))
	}

	pub(crate) fn stage(&self) -> watch::Receiver<Stage> {
		self.stage.subscribe()
	}

	/// The next thing that the player wants.
	pub(crate) async fn answer(&self) -> Answer {
		let mut answers = self.answers.1.lock().await;
		answers.recv().await.unwrap_or(Answer::Leave)
	}

	fn reply(&self, answer: Answer) {
		let _ = self.answers.0.send(answer);
	}

	/// The application is started in the chosen profile.
	pub(crate) fn starting(&self) {
		self.stage.send_replace(Stage::Starting(Instant::now()));
		self.tell(Message::Starting);
	}

	/// It did not start. The player can choose again, and is told what a player can do about it.
	/// The caller reports `failure` itself to the operator.
	pub(crate) fn failed(&self, failure: &SessionFailure) {
		self.stage.send_replace(Stage::Choosing);
		self.tell(Message::Failed(for_player(failure.code)));
	}

	/// What a controller does, from the client. Its virtual pad gets the same.
	pub(crate) fn controller(&self, update: &GamepadUpdate) {
		let now = Held::by(update.button_flags(), update.left_stick());
		let mut pads = self.pads.lock().unwrap_or_else(PoisonError::into_inner);
		// What is held when the controller is first seen was pressed for something else, such as
		// the start of this stream.
		let before = pads.insert(update.index, now).unwrap_or(now);
		drop(pads);
		for action in now.pressed_since(before) {
			self.tell(Message::Action(action));
		}
	}

	/// Another client: whatever its controllers hold is not for the selection.
	pub(crate) fn forget_controllers(&self) {
		self.pads.lock().unwrap_or_else(PoisonError::into_inner).clear();
	}

	fn tell(&self, message: Message) {
		let mut messages = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(messages) = messages.as_mut() else {
			return;
		};
		messages.push(message);
		let _ = rustix::io::write(&self.wake, &1_u64.to_ne_bytes());
	}

	fn messages(&self) -> Vec<Message> {
		let _ = rustix::io::read(&self.wake, &mut [0_u8; 8]);
		let mut messages = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
		messages.as_mut().map(std::mem::take).unwrap_or_default()
	}

	/// The window is gone, so nobody takes a message any more: none is kept from now on.
	fn window_closed(&self) {
		*self.messages.lock().unwrap_or_else(PoisonError::into_inner) = None;
	}

	fn wake(&self) -> BorrowedFd<'_> {
		self.wake.as_fd()
	}
}

/// What the screen says about a failure with this code. Its message is for the operator: it may name
/// files, users and commands of the PC, or have the output of the application. A child or a visitor
/// may be who reads the screen, so nothing of a failure but a fixed sentence gets there.
fn for_player(code: &str) -> &'static str {
	match code {
		"steam_already_running" => "Steam is open on the PC itself. Close it there, or choose another profile.",
		"profile_not_offered" => "This device may not use this profile any more. Choose another one.",
		"session_busy" | "previous_application_running" => "The PC is still busy. Try again in a moment.",
		"application_exited" => {
			"It closed right after its start. Try again, or ask the owner of this PC: Pyroshine's log says more."
		},
		_ => "The owner of this PC can see why in Pyroshine's log.",
	}
}

/// The buttons and directions of one controller that the selection knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Held(u8);

impl Held {
	const ACTIONS: [(u32, Action); 6] = [
		(0x0001, Action::Up),
		(0x0002, Action::Down),
		(0x0004, Action::Left),
		(0x0008, Action::Right),
		(0x1000, Action::Confirm),
		(0x2000, Action::Back),
	];
	/// How far a stick has to go to count as a direction.
	const DEFLECTION: i16 = 18_000;

	/// `stick` is to the right and up.
	fn by(buttons: u32, stick: (i16, i16)) -> Self {
		let (x, y) = stick;
		let leans = |action| match action {
			Action::Up => y > Self::DEFLECTION && y.unsigned_abs() >= x.unsigned_abs(),
			Action::Down => y < -Self::DEFLECTION && y.unsigned_abs() >= x.unsigned_abs(),
			Action::Left => x < -Self::DEFLECTION && x.unsigned_abs() > y.unsigned_abs(),
			Action::Right => x > Self::DEFLECTION && x.unsigned_abs() > y.unsigned_abs(),
			Action::Confirm | Action::Back => false,
		};
		let held = Self::ACTIONS.iter().enumerate();
		let held = held.filter(|(_, (flag, action))| buttons & flag != 0 || leans(*action));
		Self(held.fold(0, |held, (index, _)| held | 1 << index))
	}

	fn pressed_since(self, before: Self) -> impl Iterator<Item = Action> {
		let new = self.0 & !before.0;
		let actions = Self::ACTIONS.into_iter().enumerate();
		actions.filter_map(move |(index, (_, action))| (new & 1 << index != 0).then_some(action))
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	pub(crate) fn choice(name: &str, color: Option<&str>) -> Choice {
		Choice {
			profile: (name != "Main profile").then(|| name.to_lowercase()),
			name: name.into(),
			color: color.map(Into::into),
		}
	}

	pub(crate) fn selection(names: &[&str]) -> Arc<ProfileSelection> {
		let choices = names.iter().map(|name| choice(name, None)).collect();
		ProfileSelection::new("Lantern & Tide".into(), choices, Box::new(|_| None)).unwrap()
	}

	fn pad(index: u16, buttons: u32, stick: (i16, i16)) -> GamepadUpdate {
		GamepadUpdate::for_test(index, buttons, stick)
	}

	fn actions(selection: &ProfileSelection) -> Vec<Action> {
		let messages = selection.messages().into_iter();
		messages
			.map(|message| match message {
				Message::Action(action) => action,
				other => panic!("{other:?}"),
			})
			.collect()
	}

	#[test]
	fn a_controller_acts_once_for_each_press() {
		let selection = selection(&["Alex", "Sam"]);
		// A was held when the stream began.
		selection.controller(&pad(0, 0x1000, (0, 0)));
		selection.controller(&pad(0, 0x1000, (0, 0)));
		assert_eq!(actions(&selection), []);
		selection.controller(&pad(0, 0, (0, 0)));
		selection.controller(&pad(0, 0x1008, (0, 0)));
		selection.controller(&pad(0, 0x1008, (0, 0)));
		assert_eq!(actions(&selection), [Action::Right, Action::Confirm]);

		selection.controller(&pad(0, 0, (30_000, 1000)));
		selection.controller(&pad(0, 0, (31_000, 5000)));
		selection.controller(&pad(0, 0, (0, -30_000)));
		selection.controller(&pad(0, 0, (0, -5000)));
		assert_eq!(actions(&selection), [Action::Down], "right went on from the button");
		selection.controller(&pad(1, 0, (0, 0)));
		selection.controller(&pad(1, 0x2000, (-30_000, 0)));
		assert_eq!(actions(&selection), [Action::Left, Action::Back], "another controller");

		selection.forget_controllers();
		selection.controller(&pad(1, 0x1000, (0, 0)));
		assert_eq!(actions(&selection), []);
	}

	/// The application runs for hours after the selection, with the same controllers.
	#[test]
	fn nothing_is_kept_for_a_window_that_is_gone() {
		let selection = selection(&["Alex", "Sam"]);
		selection.controller(&pad(0, 0, (0, 0)));
		selection.controller(&pad(0, 0x1000, (0, 0)));
		selection.window_closed();
		for _ in 0..100 {
			selection.controller(&pad(0, 0, (0, 0)));
			selection.controller(&pad(0, 0x2008, (0, 0)));
		}
		selection.starting();
		assert!(selection.messages.lock().unwrap().is_none());
		assert_eq!(actions(&selection), []);
	}

	#[tokio::test]
	async fn the_stage_and_the_answers_are_told() {
		let selection = selection(&["Alex", "Sam"]);
		let stage = selection.stage();
		assert_eq!(*stage.borrow(), Stage::Choosing);
		selection.reply(Answer::Profile(1));
		selection.reply(Answer::Leave);
		assert_eq!(selection.answer().await, Answer::Profile(1));
		assert_eq!(selection.answer().await, Answer::Leave);
		selection.starting();
		assert!(matches!(*stage.borrow(), Stage::Starting(_)));
		selection.failed(&SessionFailure::new("test", "It is busy.").with_hint("Wait."));
		assert_eq!(*stage.borrow(), Stage::Choosing);
		assert!(matches!(
			&selection.messages()[..],
			[Message::Starting, Message::Failed(_)]
		));
	}

	/// The device may be a child's or a visitor's.
	#[test]
	fn nothing_of_a_failure_but_a_fixed_sentence_is_shown() {
		let secrets = ["/home/", "robin", "TOKEN", "journalctl", "status 3"];
		let message = "Cannot run /home/robin/games/start --key TOKEN=abc: exited with status 3.";
		let hint = "Its output is in /home/robin/log. See journalctl -u pyroshine@robin.";
		for code in [
			"steam_already_running",
			"profile_not_offered",
			"profile_not_emptied",
			"profile_unavailable",
			"profile_games_failed",
			"session_busy",
			"previous_application_running",
			"application_exited",
			"application_layers_failed",
			"application_working_directory_invalid",
			"a_code_of_later",
		] {
			let selection = selection(&["Alex", "Sam"]);
			selection.failed(&SessionFailure::new(code, message).with_hint(hint));
			let [Message::Failed(shown)] = selection.messages()[..] else {
				panic!("{code}")
			};
			assert!(
				shown.ends_with('.') && !secrets.iter().any(|secret| shown.contains(secret)),
				"{code}: {shown}"
			);
		}
	}
}
