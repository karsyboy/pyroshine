//! The selection of a profile in the stream, when a client starts something that several of its
//! profiles have.
//!
//! The session exists by then, with its streams, but runs no application. A window of Pyroshine's
//! own in the session's compositor (`window.rs`) shows the profiles, and the player chooses with a
//! controller, keyboard, mouse or finger. The web server waits for the [`Answer`] and has the
//! session manager start the application in that profile (`SessionManager::launch_chosen`); the
//! window then says so until the application's first window is there, or why it did not start.
//!
//! A profile with a PIN asks for it first, on a number pad whose keys are also buttons of the
//! controller ([`Held::ACTIONS`]). The window only collects the digits: the web server checks them
//! (`Webserver::follow_selection`) and tells the window what became of them ([`PinReply`]). A launch
//! in a single profile with a PIN is a selection too, with that one choice.
//!
//! [`ProfileSelection`] is what they share. `screen.rs` decides what an input does, `picture.rs`
//! draws it, with the profiles' `icons.rs`.

use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::profiles::pin::{Pin, Tried};
use crate::session::failure::SessionFailure;
use crate::session::stream::control::input::gamepad::{GamepadKind, GamepadUpdate};
use crate::session::stream::control::input::virtual_pad::buttons;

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
	/// It has a PIN, as far as was known when the selection was made. Whether it has one is
	/// decided when the player has chosen.
	pub locked: bool,
}

/// What the player wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	/// The application in this one of the [`ProfileSelection::choices`], with the PIN that the
	/// player typed for it, if any.
	Profile(usize, Option<Pin>),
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

/// What became of the PIN that the player typed, or did not type, for the profile of the last answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinReply {
	/// The profile has a PIN that the player was not asked for yet.
	Needed,
	Wrong,
	/// Nobody can try for so long, after too many wrong tries.
	Wait(Duration),
}

/// What one press on any controller or keyboard does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	Left,
	Right,
	Up,
	Down,
	Confirm,
	Back,
	/// A digit of a PIN, 0 to 9.
	Digit(u8),
	/// Take the last digit back.
	Delete,
}

/// How the buttons of the controllers are called on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Names {
	Xbox,
	PlayStation,
}

impl Names {
	/// What the button that goes back, and takes a digit back, is called.
	pub(super) fn back(self) -> &'static str {
		match self {
			Self::Xbox => "B",
			Self::PlayStation => "Circle",
		}
	}

	/// What the button for `digit` is called ([`Held::ACTIONS`]).
	pub(super) fn of_digit(self, digit: u8) -> &'static str {
		const XBOX: [&str; 10] = ["Menu", "X", "Y", "LB", "RB", "LT", "RT", "LS", "RS", "View"];
		const PLAYSTATION: [&str; 10] = [
			"Options", "Square", "Triangle", "L1", "R1", "L2", "R2", "L3", "R3", "Create",
		];
		let names = match self {
			Self::Xbox => XBOX,
			Self::PlayStation => PLAYSTATION,
		};
		names[usize::from(digit) % 10]
	}
}

/// What the window is told.
#[derive(Debug)]
enum Message {
	Action(Action),
	/// The chosen profile starts the application.
	Starting,
	/// It did not start: a sentence for the player.
	Failed(&'static str),
	/// For the choice with this index.
	Pin(usize, PinReply),
	/// The buttons have other names now.
	Names,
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
	/// A [`GamepadKind`]: that of the controller that arrived last.
	pad_kind: AtomicU8,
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
			pad_kind: AtomicU8::new(GamepadKind::Unknown as u8),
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

	/// What became of the PIN of an answer for the choice `index`, which let nobody in.
	pub(crate) fn pin_tried(&self, index: usize, tried: Tried) {
		let reply = match tried {
			Tried::Open | Tried::Right => return,
			Tried::Needed => PinReply::Needed,
			Tried::Wrong(None) => PinReply::Wrong,
			Tried::Wrong(Some(wait)) | Tried::Wait(wait) => PinReply::Wait(wait),
		};
		self.tell(Message::Pin(index, reply));
	}

	/// A controller of this kind was connected, or told again what it is.
	pub(crate) fn controller_arrived(&self, kind: GamepadKind) {
		let before = self.names();
		self.pad_kind.store(kind as u8, Ordering::Relaxed);
		if self.names() != before {
			self.tell(Message::Names);
		}
	}

	fn names(&self) -> Names {
		match self.pad_kind.load(Ordering::Relaxed) {
			kind if kind == GamepadKind::PlayStation as u8 => Names::PlayStation,
			_ => Names::Xbox,
		}
	}

	/// What a controller does, from the client. Its virtual pad gets the same.
	pub(crate) fn controller(&self, update: &GamepadUpdate) {
		let mut pads = self.pads.lock().unwrap_or_else(PoisonError::into_inner);
		let before = pads.get(&update.index).copied();
		let now = Held::by(update, before.unwrap_or_default());
		pads.insert(update.index, now);
		drop(pads);
		// What is held when the controller is first seen was pressed for something else, such as
		// the start of this stream.
		let before = before.unwrap_or(now);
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

	/// What the window sends when the player has answered.
	#[cfg(test)]
	pub(crate) fn answer_for_test(&self, answer: Answer) {
		self.reply(answer);
	}

	/// What the window was told since the last call: of a PIN, or something else.
	#[cfg(test)]
	pub(crate) fn pin_replies(&self) -> Vec<Option<PinReply>> {
		let messages = self.messages().into_iter();
		messages
			.map(|message| match message {
				Message::Pin(_, reply) => Some(reply),
				_ => None,
			})
			.collect()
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

/// What of a controller does something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
	Button(u32),
	LeftTrigger,
	RightTrigger,
}

/// The buttons and directions of one controller that the selection knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Held(u16);

impl Held {
	/// The directions and A choose and B goes back, on the left stick too. The other buttons that
	/// every controller has are the digits of a PIN, so that nobody has to walk over the number
	/// pad: [`Names::of_digit`] says which, and the pad shows it. Guide is left out, because clients
	/// keep it for themselves, and so are paddles, the touchpad and the like.
	const ACTIONS: [(Control, Action); 16] = [
		(Control::Button(buttons::UP), Action::Up),
		(Control::Button(buttons::DOWN), Action::Down),
		(Control::Button(buttons::LEFT), Action::Left),
		(Control::Button(buttons::RIGHT), Action::Right),
		(Control::Button(buttons::A), Action::Confirm),
		(Control::Button(buttons::B), Action::Back),
		(Control::Button(buttons::X), Action::Digit(1)),
		(Control::Button(buttons::Y), Action::Digit(2)),
		(Control::Button(buttons::LEFT_SHOULDER), Action::Digit(3)),
		(Control::Button(buttons::RIGHT_SHOULDER), Action::Digit(4)),
		(Control::LeftTrigger, Action::Digit(5)),
		(Control::RightTrigger, Action::Digit(6)),
		(Control::Button(buttons::LEFT_STICK), Action::Digit(7)),
		(Control::Button(buttons::RIGHT_STICK), Action::Digit(8)),
		(Control::Button(buttons::BACK), Action::Digit(9)),
		(Control::Button(buttons::START), Action::Digit(0)),
	];
	/// How far a stick has to go to count as a direction.
	const DEFLECTION: i16 = 18_000;
	/// How far a trigger has to be pulled to count as pressed, and below what it is released: one
	/// that rests in between is not pressed again and again.
	const PULLED: u8 = 160;
	const RELEASED: u8 = 96;

	/// What `update` holds, after `before`.
	fn by(update: &GamepadUpdate, before: Self) -> Self {
		let (buttons, (x, y), triggers) = (update.button_flags(), update.left_stick(), update.triggers());
		let leans = |action| match action {
			Action::Up => y > Self::DEFLECTION && y.unsigned_abs() >= x.unsigned_abs(),
			Action::Down => y < -Self::DEFLECTION && y.unsigned_abs() >= x.unsigned_abs(),
			Action::Left => x < -Self::DEFLECTION && x.unsigned_abs() > y.unsigned_abs(),
			Action::Right => x > Self::DEFLECTION && x.unsigned_abs() > y.unsigned_abs(),
			_ => false,
		};
		let pulled = |trigger: u8, was: bool| trigger >= if was { Self::RELEASED } else { Self::PULLED };
		let held = Self::ACTIONS.iter().enumerate();
		let held = held.filter(|(index, (control, action))| {
			let was = before.0 & 1 << index != 0;
			leans(*action)
				|| match *control {
					Control::Button(flag) => buttons & flag != 0,
					Control::LeftTrigger => pulled(triggers.0, was),
					Control::RightTrigger => pulled(triggers.1, was),
				}
		});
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
			locked: false,
		}
	}

	/// The first of them has a PIN.
	pub(crate) fn locked_selection(names: &[&str]) -> Arc<ProfileSelection> {
		let mut choices: Vec<_> = names.iter().map(|name| choice(name, None)).collect();
		choices[0].locked = true;
		ProfileSelection::new("Lantern & Tide".into(), choices, Box::new(|_| None)).unwrap()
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

	/// Ten buttons that neither move, choose nor go back type a digit, once for each press.
	#[test]
	fn the_other_buttons_of_a_controller_are_the_digits_of_a_pin() {
		let selection = selection(&["Alex", "Sam"]);
		selection.controller(&pad(0, 0, (0, 0)));
		let digits = [
			(buttons::X, 1),
			(buttons::Y, 2),
			(buttons::LEFT_SHOULDER, 3),
			(buttons::RIGHT_SHOULDER, 4),
			(buttons::LEFT_STICK, 7),
			(buttons::RIGHT_STICK, 8),
			(buttons::BACK, 9),
			(buttons::START, 0),
		];
		for (button, digit) in digits {
			selection.controller(&pad(0, button, (0, 0)));
			selection.controller(&pad(0, button, (0, 0)));
			selection.controller(&pad(0, 0, (0, 0)));
			assert_eq!(actions(&selection), [Action::Digit(digit)], "{button:#x}");
		}
		// The triggers: pulled far enough once, however much they tremble on the way back.
		let pulled = |left, right| selection.controller(&pad(0, 0, (0, 0)).with_triggers(left, right));
		for (left, right) in [(100, 0), (200, 0), (120, 0), (159, 0), (255, 0), (97, 0)] {
			pulled(left, right);
		}
		assert_eq!(actions(&selection), [Action::Digit(5)]);
		for (left, right) in [(90, 0), (0, 160), (0, 0), (170, 170)] {
			pulled(left, right);
		}
		assert_eq!(
			actions(&selection),
			[Action::Digit(6), Action::Digit(5), Action::Digit(6)]
		);
		// Every digit has a button, and each a name of its own on both kinds of controller.
		for names in [Names::Xbox, Names::PlayStation] {
			let mut all: Vec<_> = (0..10).map(|digit| names.of_digit(digit)).collect();
			all.sort_unstable();
			all.dedup();
			assert_eq!(all.len(), 10, "{names:?}");
		}
		let typed = Held::ACTIONS.iter().filter_map(|(_, action)| match action {
			Action::Digit(digit) => Some(*digit),
			_ => None,
		});
		assert_eq!(typed.collect::<std::collections::BTreeSet<_>>().len(), 10);
	}

	#[test]
	fn the_window_hears_of_pins_and_of_the_kind_of_controller() {
		let selection = locked_selection(&["Alex", "Sam"]);
		assert!(selection.choices[0].locked && !selection.choices[1].locked);
		assert_eq!(selection.names(), Names::Xbox);
		selection.controller_arrived(GamepadKind::Xbox);
		assert!(selection.messages().is_empty(), "the names are the same");
		selection.controller_arrived(GamepadKind::PlayStation);
		selection.controller_arrived(GamepadKind::PlayStation);
		assert!(matches!(selection.messages()[..], [Message::Names]));
		assert_eq!(selection.names(), Names::PlayStation);

		let wait = Duration::from_secs(60);
		for tried in [
			Tried::Open,
			Tried::Right,
			Tried::Needed,
			Tried::Wrong(None),
			Tried::Wrong(Some(wait)),
			Tried::Wait(wait),
		] {
			selection.pin_tried(0, tried);
		}
		let replies = [
			PinReply::Needed,
			PinReply::Wrong,
			PinReply::Wait(wait),
			PinReply::Wait(wait),
		];
		assert_eq!(selection.pin_replies(), replies.map(Some));
	}

	#[tokio::test]
	async fn the_stage_and_the_answers_are_told() {
		let selection = selection(&["Alex", "Sam"]);
		let stage = selection.stage();
		assert_eq!(*stage.borrow(), Stage::Choosing);
		selection.reply(Answer::Profile(1, None));
		selection.reply(Answer::Leave);
		assert_eq!(selection.answer().await, Answer::Profile(1, None));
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
