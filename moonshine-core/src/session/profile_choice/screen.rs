//! What the selection shows, and what an input does to it. Without a window or a clock of its own.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Action, Answer, Choice, Message, Names, PinReply, ProfileSelection};
use crate::profiles::pin::{DIGITS, Pin};

/// The selection ends when nobody touched anything for this long.
pub(crate) const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// For so long before that, the screen counts down.
const COUNTDOWN: Duration = Duration::from_secs(60);

/// What is on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum View {
	Choices,
	/// The player types the PIN of the chosen profile.
	Pin(PinEntry),
	/// The chosen profile starts the application.
	Starting,
	/// It did not, and what a player can do about it.
	Failed(&'static str),
}

/// A key of the number pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
	Digit(u8),
	Delete,
}

impl Key {
	/// The pad, as a telephone has it. The place beside the 0 is empty.
	pub(super) const ROWS: [[Option<Key>; 3]; 4] = [
		[Some(Key::Digit(1)), Some(Key::Digit(2)), Some(Key::Digit(3))],
		[Some(Key::Digit(4)), Some(Key::Digit(5)), Some(Key::Digit(6))],
		[Some(Key::Digit(7)), Some(Key::Digit(8)), Some(Key::Digit(9))],
		[Some(Key::Delete), Some(Key::Digit(0)), None],
	];

	/// Its row and column.
	pub(super) fn place(self) -> (usize, usize) {
		let places = (0..4).flat_map(|row| (0..3).map(move |column| (row, column)));
		let mut places = places.filter(|(row, column)| Self::ROWS[*row][*column] == Some(self));
		places.next().unwrap_or((3, 1))
	}

	/// The key that `action` leads to from this one, which is itself at the edges.
	fn toward(self, action: Action) -> Self {
		let (row, column) = self.place();
		let (row, column) = match action {
			Action::Up => (row.saturating_sub(1), column),
			Action::Down => ((row + 1).min(3), column),
			Action::Left => (row, column.saturating_sub(1)),
			Action::Right => (row, (column + 1).min(2)),
			_ => (row, column),
		};
		// Below the 9 is the empty place: the 0 is the nearest one.
		Self::ROWS[row][column].unwrap_or(if action == Action::Down { Key::Digit(0) } else { self })
	}
}

/// How far the player is with a PIN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PinState {
	Typing,
	/// The web server looks at the four digits.
	Checking,
	/// They were wrong.
	Wrong,
	/// After too many wrong tries, nobody can try until then.
	Waiting(Instant),
}

/// What the screen has of a PIN that is being typed.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct PinEntry {
	/// The digits so far. They are never drawn.
	pub digits: Vec<u8>,
	/// The key that the directions are at.
	pub key: Key,
	pub state: PinState,
}

/// Without the digits, like [`Pin`], and without the key, which is the last one that was pressed.
impl std::fmt::Debug for PinEntry {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "PinEntry({} digits, {:?})", self.digits.len(), self.state)
	}
}

impl PinEntry {
	fn new() -> Self {
		Self {
			digits: Vec::with_capacity(DIGITS),
			key: Key::Digit(5),
			state: PinState::Typing,
		}
	}

	/// The seconds until somebody can try again, at `now`.
	pub(super) fn wait(&self, now: Instant) -> Option<u64> {
		let PinState::Waiting(until) = self.state else {
			return None;
		};
		let left = until.saturating_duration_since(now);
		(!left.is_zero()).then(|| left.as_millis().div_ceil(1000) as u64)
	}
}

/// What can be pressed with a mouse or a finger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
	Choice(usize),
	Key(Key),
	/// Back from a failure to the choices.
	Again,
	/// Back from the PIN to the choices.
	Back,
	Leave,
}

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Area {
	pub x: f32,
	pub y: f32,
	pub width: f32,
	pub height: f32,
}

impl Area {
	pub(super) fn contains(&self, (x, y): (f32, f32)) -> bool {
		(self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
	}
}

/// Where everything is, for one size of the picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Layout {
	pub width: f32,
	pub height: f32,
	/// The size of everything: 1 on a picture whose shorter side has 720 pixels.
	pub unit: f32,
	/// The unit of the cards, which shrink before there is anything to scroll.
	pub card_unit: f32,
	pub columns: usize,
	/// The rows that fit.
	pub rows: usize,
}

impl Layout {
	const MARGIN: f32 = 48.0;
	pub(super) const CARD: (f32, f32) = (264.0, 264.0);
	pub(super) const GAP: f32 = 24.0;
	/// Above and below the cards.
	pub(super) const HEAD: f32 = 168.0;
	pub(super) const FOOT: f32 = 104.0;

	pub(super) fn new(width: u32, height: u32, choices: usize) -> Self {
		let (width, height) = (width.max(1) as f32, height.max(1) as f32);
		let unit = width.min(height) / 720.0;
		let fit = |space: f32, size: f32| (((space + Self::GAP) / (size + Self::GAP)) as usize).max(1);
		let mut layout = Self {
			width,
			height,
			unit,
			..Default::default()
		};
		// Smaller ones would be hard to read on a phone.
		for scale in [1.0, 0.88, 0.76] {
			layout.card_unit = unit * scale;
			layout.columns = fit((width - 2.0 * Self::MARGIN * unit) / layout.card_unit, Self::CARD.0);
			layout.rows = fit(
				(height - (Self::HEAD + Self::FOOT) * unit) / layout.card_unit,
				Self::CARD.1,
			);
			if layout.columns * layout.rows >= choices {
				break;
			}
		}
		layout.columns = layout.columns.min(choices.max(1));
		layout
	}

	/// The place of the card at `index` when `first` is the first row shown, if it is shown.
	pub(super) fn card(&self, index: usize, first: usize, choices: usize) -> Option<Area> {
		let (row, column) = (index / self.columns, index % self.columns);
		let row = row.checked_sub(first).filter(|row| *row < self.rows)?;
		let rows = choices.div_ceil(self.columns).min(self.rows);
		let (width, height) = (Self::CARD.0 * self.card_unit, Self::CARD.1 * self.card_unit);
		let gap = Self::GAP * self.card_unit;
		let block = |count: usize, size: f32| count as f32 * (size + gap) - gap;
		let space = self.height - (Self::HEAD + Self::FOOT) * self.unit;
		Some(Area {
			x: (self.width - block(self.columns, width)) / 2.0 + column as f32 * (width + gap),
			y: Self::HEAD * self.unit + ((space - block(rows, height)) / 2.0).max(0.0) + row as f32 * (height + gap),
			width,
			height,
		})
	}

	/// The top of what belongs to the number pad, in units: in the middle of a picture that is
	/// higher than wide.
	pub(super) fn pin_top(&self) -> f32 {
		((self.height / self.unit.max(f32::MIN_POSITIVE) - 720.0) / 2.0).max(0.0)
	}

	/// The key of the number pad in this row and column.
	pub(super) fn key(&self, row: usize, column: usize) -> Area {
		const SIZE: (f32, f32) = (132.0, 84.0);
		const GAP: f32 = 12.0;
		/// Below the title and the digits.
		const TOP: f32 = 212.0;
		let unit = self.unit;
		let width = 3.0 * SIZE.0 + 2.0 * GAP;
		Area {
			x: self.width / 2.0 + (column as f32 * (SIZE.0 + GAP) - width / 2.0) * unit,
			y: (self.pin_top() + TOP + row as f32 * (SIZE.1 + GAP)) * unit,
			width: SIZE.0 * unit,
			height: SIZE.1 * unit,
		}
	}

	/// The buttons below, `count` of them beside each other.
	pub(super) fn button(&self, index: usize, count: usize) -> Area {
		let (width, height, gap) = (340.0 * self.unit, 56.0 * self.unit, 24.0 * self.unit);
		let all = count as f32 * (width + gap) - gap;
		Area {
			x: (self.width - all) / 2.0 + index as f32 * (width + gap),
			y: self.height - 76.0 * self.unit,
			width,
			height,
		}
	}
}

pub(super) struct Screen {
	selection: Arc<ProfileSelection>,
	pub(super) view: View,
	pub(super) selected: usize,
	/// The first row shown.
	pub(super) first_row: usize,
	pub(super) layout: Layout,
	/// What was pressed and is not released yet.
	pressed: Option<Target>,
	touched_at: Instant,
	/// The countdown that is shown, in seconds.
	pub(super) countdown: Option<u64>,
	/// The seconds of the wait after wrong PINs that are shown.
	pub(super) pin_wait: Option<u64>,
	/// It has to be drawn again.
	pub(super) changed: bool,
}

impl Screen {
	pub(super) fn new(selection: Arc<ProfileSelection>, now: Instant) -> Self {
		let mut screen = Self {
			selection,
			view: View::Choices,
			selected: 0,
			first_row: 0,
			layout: Layout::default(),
			pressed: None,
			touched_at: now,
			countdown: None,
			pin_wait: None,
			changed: true,
		};
		screen.view = screen.first_view();
		screen
	}

	/// Where the player begins: with the choices, or with the PIN if there is one profile and it has one.
	fn first_view(&self) -> View {
		match self.choices() {
			[only] if only.locked => View::Pin(PinEntry::new()),
			_ => View::Choices,
		}
	}

	/// How the buttons of the controller are called.
	pub(super) fn names(&self) -> Names {
		self.selection.names()
	}

	pub(super) fn title(&self) -> &str {
		&self.selection.title
	}

	pub(super) fn choices(&self) -> &[Choice] {
		&self.selection.choices
	}

	pub(super) fn resize(&mut self, width: u32, height: u32) {
		self.layout = Layout::new(width, height, self.choices().len());
		self.pressed = None;
		self.select(self.selected);
		self.changed = true;
	}

	/// What was told from outside.
	pub(super) fn hear(&mut self, message: Message, now: Instant) -> Option<Answer> {
		match message {
			Message::Action(action) => return self.act(action, now),
			Message::Starting => self.show(View::Starting, now),
			Message::Failed(words) => self.show(View::Failed(words), now),
			Message::Pin(index, reply) => self.hear_of_pin(index, reply, now),
			Message::Names => self.changed = true,
		}
		None
	}

	/// What became of the PIN that was sent for the choice `index`. The player may have gone on to
	/// something else since, which this is not about: the pad of another profile, or digits typed
	/// after going back and coming again.
	fn hear_of_pin(&mut self, index: usize, reply: PinReply, now: Instant) {
		let state = match reply {
			// It was not known to have one when the player chose it.
			PinReply::Needed => {
				self.select(index.min(self.choices().len() - 1));
				return self.show(View::Pin(PinEntry::new()), now);
			},
			PinReply::Wrong => PinState::Wrong,
			PinReply::Wait(wait) => PinState::Waiting(now + wait),
		};
		let selected = self.selected;
		if let View::Pin(entry) = &mut self.view
			&& selected == index
			&& entry.state == PinState::Checking
		{
			// A press of A now is the answer to these words, not the last digit once more.
			*entry = PinEntry {
				state,
				..PinEntry::new()
			};
			self.pin_wait = entry.wait(now);
			self.changed = true;
		}
	}

	fn show(&mut self, view: View, now: Instant) {
		self.view = view;
		self.touch(now);
		self.pressed = None;
		self.changed = true;
	}

	fn touch(&mut self, now: Instant) {
		self.touched_at = now;
		self.changed |= self.countdown.take().is_some();
	}

	pub(super) fn act(&mut self, action: Action, now: Instant) -> Option<Answer> {
		self.touch(now);
		if let View::Pin(entry) = &mut self.view {
			let key = entry.key;
			return match action {
				Action::Digit(digit) => self.press_key(Key::Digit(digit), now),
				Action::Delete => self.press_key(Key::Delete, now),
				// Read and understood: the next press types.
				Action::Confirm if entry.state == PinState::Wrong => {
					entry.state = PinState::Typing;
					self.changed = true;
					None
				},
				Action::Confirm => self.press_key(key, now),
				// The last digit first.
				Action::Back if !entry.digits.is_empty() && entry.state != PinState::Checking => {
					self.press_key(Key::Delete, now)
				},
				Action::Back => self.leave_pin(now),
				_ => {
					entry.key = key.toward(action);
					if entry.key != key && entry.state == PinState::Wrong {
						entry.state = PinState::Typing;
					}
					self.changed |= entry.key != key;
					None
				},
			};
		}
		if action == Action::Back {
			return Some(Answer::Leave);
		}
		match self.view {
			View::Starting | View::Pin(_) => None,
			View::Failed(..) => {
				if action == Action::Confirm {
					let view = self.first_view();
					self.show(view, now);
				}
				None
			},
			View::Choices => {
				let (columns, last) = (self.layout.columns.max(1), self.choices().len() - 1);
				let selected = self.selected;
				let to = match action {
					Action::Confirm => return self.choose(now),
					Action::Left => selected.saturating_sub(1),
					Action::Right => selected + 1,
					Action::Up => selected.checked_sub(columns).unwrap_or(selected),
					// The last row may be shorter.
					Action::Down if selected / columns < last / columns => selected + columns,
					_ => selected,
				};
				self.select(to.min(last));
				None
			},
		}
	}

	/// The selected profile: its PIN first, if it has one. Until the application is started, or
	/// fails to, nothing else can be chosen.
	fn choose(&mut self, now: Instant) -> Option<Answer> {
		if self.choices()[self.selected].locked {
			self.show(View::Pin(PinEntry::new()), now);
			return None;
		}
		self.show(View::Starting, now);
		Some(Answer::Profile(self.selected, None))
	}

	/// A key of the number pad, however it was pressed. The fourth digit is the answer.
	fn press_key(&mut self, key: Key, now: Instant) -> Option<Answer> {
		let selected = self.selected;
		let View::Pin(entry) = &mut self.view else {
			return None;
		};
		if entry.state == PinState::Checking || entry.wait(now).is_some() {
			return None;
		}
		self.changed = true;
		entry.key = key;
		entry.state = PinState::Typing;
		match key {
			Key::Delete => {
				entry.digits.pop();
			},
			Key::Digit(digit) if entry.digits.len() < DIGITS => entry.digits.push(digit.min(9)),
			Key::Digit(_) => {},
		}
		let digits: [u8; DIGITS] = entry.digits.as_slice().try_into().ok()?;
		entry.state = PinState::Checking;
		Some(Answer::Profile(selected, Pin::from_digits(digits)))
	}

	/// Back from the PIN: to the choices, or out of a selection that has none. Not to the choices while
	/// the PIN is checked: if it is right, the application starts, and another choice would come too late.
	fn leave_pin(&mut self, now: Instant) -> Option<Answer> {
		if self.choices().len() < 2 {
			return Some(Answer::Leave);
		}
		if matches!(&self.view, View::Pin(entry) if entry.state == PinState::Checking) {
			return None;
		}
		self.show(View::Choices, now);
		None
	}

	fn select(&mut self, index: usize) {
		let (row, rows) = (index / self.layout.columns.max(1), self.layout.rows.max(1));
		let first = self.first_row.clamp((row + 1).saturating_sub(rows), row);
		self.changed |= (index, first) != (self.selected, self.first_row);
		(self.selected, self.first_row) = (index, first);
	}

	/// What the picture has at `point`.
	pub(super) fn target(&self, point: (f32, f32)) -> Option<Target> {
		let buttons = self.buttons();
		let mut places = buttons.iter().enumerate();
		if let Some((_, target)) = places.find(|(index, _)| self.layout.button(*index, buttons.len()).contains(point)) {
			return Some(*target);
		}
		if let View::Pin(_) = self.view {
			let places = (0..4).flat_map(|row| (0..3).map(move |column| (row, column)));
			let mut keys = places.filter(|(row, column)| self.layout.key(*row, *column).contains(point));
			return keys.find_map(|(row, column)| Key::ROWS[row][column]).map(Target::Key);
		}
		if self.view != View::Choices {
			return None;
		}
		let count = self.choices().len();
		(0..count)
			.find(|index| {
				let card = self.layout.card(*index, self.first_row, count);
				card.is_some_and(|card| card.contains(point))
			})
			.map(Target::Choice)
	}

	pub(super) fn buttons(&self) -> &'static [Target] {
		match self.view {
			View::Pin(_) if self.choices().len() > 1 => &[Target::Back],
			View::Choices | View::Starting | View::Pin(_) => &[Target::Leave],
			View::Failed(..) => &[Target::Again, Target::Leave],
		}
	}

	/// The pointer is at `point`, or a finger was put there.
	pub(super) fn hover(&mut self, point: (f32, f32), now: Instant) {
		self.touch(now);
		match self.target(point) {
			Some(Target::Choice(index)) => self.select(index),
			Some(Target::Key(key)) => {
				if let View::Pin(entry) = &mut self.view {
					self.changed |= entry.key != key;
					entry.key = key;
				}
			},
			_ => {},
		}
	}

	pub(super) fn press(&mut self, point: (f32, f32), now: Instant) {
		self.hover(point, now);
		self.pressed = self.target(point);
	}

	/// Only what was pressed and released at the same place counts.
	pub(super) fn release(&mut self, point: (f32, f32), now: Instant) -> Option<Answer> {
		self.touch(now);
		let pressed = self.pressed.take()?;
		if self.target(point) != Some(pressed) {
			return None;
		}
		match pressed {
			Target::Choice(index) => {
				self.select(index);
				self.choose(now)
			},
			Target::Key(key) => self.press_key(key, now),
			Target::Again => {
				let view = self.first_view();
				self.show(view, now);
				None
			},
			Target::Back => self.leave_pin(now),
			Target::Leave => Some(Answer::Leave),
		}
	}

	/// The time went on. While the application starts, nobody has to do anything.
	pub(super) fn tick(&mut self, now: Instant) -> Option<Answer> {
		if self.view == View::Starting {
			return None;
		}
		let left = PATIENCE.saturating_sub(now.saturating_duration_since(self.touched_at));
		if left.is_zero() {
			return Some(Answer::Nobody);
		}
		let countdown = (left <= COUNTDOWN).then(|| left.as_millis().div_ceil(1000) as u64);
		self.changed |= countdown != self.countdown;
		self.countdown = countdown;
		if let View::Pin(entry) = &mut self.view {
			let wait = entry.wait(now);
			if wait.is_none() && matches!(entry.state, PinState::Waiting(_)) {
				entry.state = PinState::Typing;
			}
			self.changed |= wait != self.pin_wait;
			self.pin_wait = wait;
		}
		None
	}

	/// When [`Self::tick`] has something to do.
	pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
		if self.view == View::Starting {
			return None;
		}
		let left = PATIENCE.saturating_sub(now.saturating_duration_since(self.touched_at));
		// To the next whole second.
		let second = |left: Duration| Duration::from_millis((left.as_millis() as u64).saturating_sub(1) % 1000 + 1);
		let patience = match left.checked_sub(COUNTDOWN) {
			Some(quiet) if !quiet.is_zero() => quiet,
			_ => second(left),
		};
		let wait = match &self.view {
			View::Pin(PinEntry {
				state: PinState::Waiting(until),
				..
			}) => Some(second(until.saturating_duration_since(now))),
			_ => None,
		};
		Some(wait.map_or(patience, |wait| wait.min(patience)))
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::{choice, locked_selection, selection};
	use super::*;

	fn screen(names: &[&str], size: (u32, u32)) -> (Screen, Instant) {
		let now = Instant::now();
		let mut screen = Screen::new(selection(names), now);
		screen.resize(size.0, size.1);
		(screen, now)
	}

	fn many(count: usize) -> Vec<String> {
		(1..=count).map(|number| format!("Player {number}")).collect()
	}

	fn many_screen(count: usize, size: (u32, u32)) -> (Screen, Instant) {
		let names = many(count);
		let names: Vec<_> = names.iter().map(String::as_str).collect();
		screen(&names, size)
	}

	fn middle(area: Area) -> (f32, f32) {
		(area.x + area.width / 2.0, area.y + area.height / 2.0)
	}

	/// Every stream size, with up to as many profiles as a client can have.
	#[test]
	fn everything_is_inside_the_picture_and_apart() {
		for size in [
			(1920, 1080),
			(3840, 2160),
			(1280, 800),
			(2400, 1080),
			(1080, 2400),
			(1024, 768),
			(3440, 1440),
			(640, 360),
			(320, 180),
			(200, 2000),
			(2000, 200),
		] {
			for count in [2, 3, 5, 9, 33] {
				let (mut screen, now) = many_screen(count, size);
				let picture = Area {
					width: size.0 as f32,
					height: size.1 as f32,
					..Default::default()
				};
				for index in 0..count {
					screen.select(index);
					let shown = |index| screen.layout.card(index, screen.first_row, count);
					let card = shown(index).unwrap_or_else(|| panic!("{index} of {count} at {size:?} is not shown"));
					let ends = (card.x + card.width - 1.0, card.y + card.height - 1.0);
					assert!(
						picture.contains((card.x, card.y)) && picture.contains(ends),
						"{size:?} {card:?}"
					);
					assert!(
						ends.1 <= screen.layout.button(0, 1).y,
						"{size:?}: {card:?} is over the button"
					);
					assert_eq!(screen.target(middle(card)), Some(Target::Choice(index)), "{size:?}");
				}
				let leave = screen.layout.button(1, 2);
				assert!(picture.contains(middle(leave)));
				assert_eq!(screen.act(Action::Left, now), None);
			}
		}
	}

	#[test]
	fn directions_move_through_the_cards_and_stop_at_the_ends() {
		let (mut screen, now) = many_screen(6, (1280, 720));
		let columns = screen.layout.columns;
		assert!((3..6).contains(&columns), "{columns}");
		let mut go = |action| {
			assert_eq!(screen.act(action, now), None);
			screen.selected
		};
		assert_eq!(go(Action::Left), 0);
		assert_eq!(go(Action::Up), 0);
		assert_eq!(go(Action::Right), 1);
		assert_eq!(go(Action::Down), (1 + columns).min(5));
		assert_eq!(go(Action::Down), (1 + columns).min(5));
		for _ in 0..9 {
			go(Action::Right);
		}
		assert_eq!(go(Action::Right), 5);
		assert_eq!(go(Action::Up), 5 - columns);
		assert_eq!(
			screen.act(Action::Confirm, now),
			Some(Answer::Profile(5 - columns, None))
		);
		assert_eq!(screen.act(Action::Confirm, now), None, "it starts already");
		assert_eq!(screen.act(Action::Back, now), Some(Answer::Leave));
	}

	#[test]
	fn a_click_or_tap_counts_where_it_began() {
		let (mut screen, now) = screen(&["Alex", "Sam", "Main profile"], (1920, 1080));
		let card = |screen: &Screen, index| middle(screen.layout.card(index, 0, 3).unwrap());
		let (alex, sam) = (card(&screen, 0), card(&screen, 1));
		screen.hover(sam, now);
		assert_eq!(screen.selected, 1);
		screen.press(sam, now);
		assert_eq!(screen.release(alex, now), None, "moved away");
		assert_eq!(screen.release(alex, now), None, "never pressed");
		screen.press((5.0, 5.0), now);
		assert_eq!(screen.release((5.0, 5.0), now), None);
		screen.press(sam, now);
		assert_eq!(screen.release(sam, now), Some(Answer::Profile(1, None)));
		let leave = middle(screen.layout.button(0, 1));
		screen.press(leave, now);
		assert_eq!(screen.release(leave, now), Some(Answer::Leave));
	}

	#[test]
	fn after_a_failure_the_player_chooses_again() {
		let (mut screen, now) = screen(&["Alex", "Sam"], (1280, 720));
		screen.act(Action::Right, now);
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Profile(1, None)));
		screen.hear(Message::Starting, now);
		assert_eq!(screen.view, View::Starting);
		screen.hear(Message::Failed("Steam runs already."), now);
		assert_eq!(screen.act(Action::Left, now), None);
		assert_eq!(screen.selected, 1, "there is nothing to move through");
		let again = middle(screen.layout.button(0, 2));
		screen.press(again, now);
		assert_eq!(screen.release(again, now), None);
		assert_eq!(screen.view, View::Choices);
		assert_eq!(screen.act(Action::Left, now), None);
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Profile(0, None)));
	}

	fn locked(names: &[&str], size: (u32, u32)) -> (Screen, Instant) {
		let now = Instant::now();
		let mut screen = Screen::new(locked_selection(names), now);
		screen.resize(size.0, size.1);
		(screen, now)
	}

	/// Every profile has a PIN.
	fn all_locked(names: &[&str], size: (u32, u32)) -> (Screen, Instant) {
		let now = Instant::now();
		let mut choices: Vec<_> = names.iter().map(|name| choice(name, None)).collect();
		choices.iter_mut().for_each(|choice| choice.locked = true);
		let selection = ProfileSelection::new("Lantern & Tide".into(), choices, Box::new(|_| None)).unwrap();
		let mut screen = Screen::new(selection, now);
		screen.resize(size.0, size.1);
		(screen, now)
	}

	fn entry(screen: &Screen) -> &PinEntry {
		match &screen.view {
			View::Pin(entry) => entry,
			other => panic!("{other:?}"),
		}
	}

	fn pin(digits: &str) -> Option<Pin> {
		Some(Pin::parse(digits).unwrap())
	}

	#[test]
	fn a_profile_with_a_pin_asks_for_it_and_the_fourth_digit_is_the_answer() {
		let (mut screen, now) = locked(&["Alex", "Sam"], (1280, 720));
		assert_eq!(screen.act(Action::Digit(1), now), None, "there is no number pad yet");
		assert_eq!(screen.act(Action::Confirm, now), None);
		assert!(entry(&screen).digits.is_empty(), "what was pressed before is no digit");
		assert_eq!(screen.buttons(), [Target::Back]);
		for digit in [1, 2, 3] {
			assert_eq!(screen.act(Action::Digit(digit), now), None);
		}
		assert_eq!(screen.act(Action::Delete, now), None);
		assert_eq!(screen.act(Action::Back, now), None, "B takes a digit back first");
		assert_eq!(entry(&screen).digits, [1]);
		for digit in [9, 0] {
			assert_eq!(screen.act(Action::Digit(digit), now), None);
		}
		assert_eq!(screen.act(Action::Digit(4), now), Some(Answer::Profile(0, pin("1904"))));
		assert_eq!(entry(&screen).state, PinState::Checking);
		// Until the answer is there, nothing more is typed.
		assert_eq!(screen.act(Action::Digit(4), now), None);
		assert_eq!(screen.act(Action::Delete, now), None);
		assert_eq!(entry(&screen).digits.len(), 4);

		screen.hear(Message::Pin(0, PinReply::Wrong), now);
		assert_eq!(
			(&entry(&screen).digits[..], entry(&screen).state),
			(&[][..], PinState::Wrong)
		);
		// A press of A in answer to "wrong" is not the last digit once more.
		assert_eq!(entry(&screen).key, Key::Digit(5));
		assert_eq!(screen.act(Action::Confirm, now), None);
		assert_eq!(
			(&entry(&screen).digits[..], entry(&screen).state),
			(&[][..], PinState::Typing)
		);
		assert_eq!(screen.act(Action::Confirm, now), None);
		assert_eq!(entry(&screen).digits, [5]);
		assert_eq!(screen.act(Action::Delete, now), None);
		assert_eq!(screen.act(Action::Digit(7), now), None);
		assert_eq!(entry(&screen).state, PinState::Typing);
		assert_eq!(screen.act(Action::Back, now), None);
		assert_eq!(screen.act(Action::Back, now), None, "back to the choices");
		assert_eq!(screen.view, View::Choices);
		// The other one has no PIN.
		screen.act(Action::Right, now);
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Profile(1, None)));
		// It got one in the meantime.
		screen.hear(Message::Pin(1, PinReply::Needed), now);
		assert!(entry(&screen).digits.is_empty());
		for digit in [5, 5, 5] {
			assert_eq!(screen.act(Action::Digit(digit), now), None);
		}
		assert_eq!(screen.act(Action::Digit(5), now), Some(Answer::Profile(1, pin("5555"))));
		screen.hear(Message::Starting, now);
		assert_eq!(screen.view, View::Starting);
	}

	#[test]
	fn the_directions_walk_over_the_number_pad() {
		let (mut screen, now) = locked(&["Alex", "Sam"], (1920, 1080));
		screen.act(Action::Confirm, now);
		let mut go = |action| {
			assert_eq!(screen.act(action, now), None);
			entry(&screen).key
		};
		assert_eq!(go(Action::Up), Key::Digit(2));
		assert_eq!(go(Action::Up), Key::Digit(2));
		assert_eq!(go(Action::Right), Key::Digit(3));
		assert_eq!(go(Action::Right), Key::Digit(3));
		assert_eq!(go(Action::Down), Key::Digit(6));
		assert_eq!(go(Action::Down), Key::Digit(9));
		assert_eq!(go(Action::Down), Key::Digit(0), "below the 9 is nothing");
		assert_eq!(go(Action::Right), Key::Digit(0));
		assert_eq!(go(Action::Down), Key::Digit(0));
		assert_eq!(go(Action::Left), Key::Delete);
		assert_eq!(go(Action::Left), Key::Delete);
		assert_eq!(go(Action::Up), Key::Digit(7));
		// A presses the key that they are at.
		assert_eq!(go(Action::Confirm), Key::Digit(7));
		assert_eq!(go(Action::Right), Key::Digit(8));
		assert_eq!(go(Action::Confirm), Key::Digit(8));
		assert_eq!(entry(&screen).digits, [7, 8]);
		screen.act(Action::Down, now);
		screen.act(Action::Left, now);
		screen.act(Action::Confirm, now);
		assert_eq!(entry(&screen).digits, [7]);
		// A digit from a button or the keyboard moves there.
		screen.act(Action::Digit(3), now);
		assert_eq!(entry(&screen).key, Key::Digit(3));
	}

	/// Every key is inside the picture, apart from the others and above the buttons, and a click
	/// or a tap types it.
	#[test]
	fn the_number_pad_fits_every_picture_and_is_typed_on_with_a_finger() {
		for size in [
			(1920, 1080),
			(3840, 2160),
			(1280, 800),
			(1080, 2400),
			(1024, 768),
			(640, 360),
			(320, 180),
			(200, 2000),
			(2000, 200),
		] {
			let (mut screen, now) = locked(&["Alex", "Sam"], size);
			screen.act(Action::Confirm, now);
			let picture = Area {
				width: size.0 as f32,
				height: size.1 as f32,
				..Default::default()
			};
			let back = screen.layout.button(0, 1);
			let mut seen = Vec::new();
			for (row, keys) in Key::ROWS.iter().enumerate() {
				for (column, key) in keys.iter().enumerate() {
					let area = screen.layout.key(row, column);
					let ends = (area.x + area.width - 1.0, area.y + area.height - 1.0);
					assert!(
						picture.contains((area.x, area.y)) && picture.contains(ends),
						"{size:?} {area:?}"
					);
					assert!(ends.1 <= back.y, "{size:?}: {area:?} is over the button");
					assert_eq!(screen.target(middle(area)), key.map(Target::Key), "{size:?}");
					assert_eq!(key.map(Key::place), key.map(|_| (row, column)));
					seen.extend(*key);
				}
			}
			assert_eq!(seen.len(), 11);
			let key = |key: Key| {
				let (row, column) = key.place();
				middle(screen.layout.key(row, column))
			};
			let (four, two, delete) = (key(Key::Digit(4)), key(Key::Digit(2)), key(Key::Delete));
			for point in [four, two, delete, two, two] {
				screen.hover(point, now);
				screen.press(point, now);
				assert_eq!(screen.release(point, now), None);
			}
			assert_eq!(entry(&screen).digits, [4, 2, 2]);
			screen.press(four, now);
			assert_eq!(screen.release(two, now), None, "moved away");
			screen.press(four, now);
			assert_eq!(screen.release(four, now), Some(Answer::Profile(0, pin("4224"))));
			screen.hear(Message::Pin(0, PinReply::Wrong), now);
			screen.press(middle(back), now);
			assert_eq!(screen.release(middle(back), now), None);
			assert_eq!(screen.view, View::Choices, "{size:?}");
		}
	}

	#[test]
	fn after_too_many_wrong_pins_nobody_types_until_the_wait_is_over() {
		let (mut screen, start) = locked(&["Alex", "Sam"], (1280, 720));
		let at = |millis| start + Duration::from_millis(millis);
		screen.act(Action::Confirm, start);
		for digit in [1, 1, 1, 1] {
			screen.act(Action::Digit(digit), start);
		}
		screen.hear(Message::Pin(0, PinReply::Wait(Duration::from_secs(60))), start);
		assert_eq!((entry(&screen).wait(start), screen.pin_wait), (Some(60), Some(60)));
		assert_eq!(screen.act(Action::Digit(1), at(500)), None);
		assert_eq!(screen.act(Action::Confirm, at(500)), None);
		assert!(entry(&screen).digits.is_empty());
		assert_eq!(screen.next_tick(at(500)), Some(Duration::from_millis(500)));
		screen.changed = false;
		assert_eq!(
			(screen.tick(at(1000)), screen.pin_wait, screen.changed),
			(None, Some(59), true)
		);
		assert_eq!((screen.tick(at(59_500)), screen.pin_wait), (None, Some(1)));
		assert_eq!((screen.tick(at(60_000)), screen.pin_wait), (None, None));
		assert_eq!(entry(&screen).state, PinState::Typing);
		assert_eq!(screen.act(Action::Digit(1), at(60_000)), None);
		assert_eq!(entry(&screen).digits, [1]);
		// The player can go to another profile while this one waits.
		for digit in [1, 1, 1] {
			screen.act(Action::Digit(digit), at(60_000));
		}
		screen.hear(Message::Pin(0, PinReply::Wait(Duration::from_secs(60))), at(61_000));
		assert_eq!(screen.act(Action::Back, at(61_000)), None);
		assert_eq!(screen.view, View::Choices);
		// What the web server says of a PIN later is of no view that is there.
		screen.hear(Message::Pin(0, PinReply::Wrong), at(61_000));
		assert_eq!(screen.view, View::Choices);
	}

	/// If the PIN is right, the application starts, and a second choice would only fail.
	#[test]
	fn nothing_else_is_chosen_while_a_pin_is_checked() {
		let (mut screen, now) = locked(&["Alex", "Sam"], (1280, 720));
		screen.act(Action::Confirm, now);
		for digit in [1, 2, 3, 4] {
			screen.act(Action::Digit(digit), now);
		}
		let back = middle(screen.layout.button(0, 1));
		assert_eq!(screen.act(Action::Back, now), None);
		screen.press(back, now);
		assert_eq!(screen.release(back, now), None);
		for action in [Action::Right, Action::Confirm] {
			assert_eq!(screen.act(action, now), None);
		}
		assert_eq!(entry(&screen).state, PinState::Checking);
		assert_eq!(screen.selected, 0);
		// If it was wrong, the way back is open again.
		screen.hear(Message::Pin(0, PinReply::Wrong), now);
		assert_eq!(screen.act(Action::Back, now), None);
		assert_eq!(screen.view, View::Choices);

		// With one profile, back means to leave, which ends the start too.
		let (mut screen, now) = locked(&["Alex"], (1280, 720));
		for digit in [1, 2, 3, 4] {
			screen.act(Action::Digit(digit), now);
		}
		assert_eq!(screen.act(Action::Back, now), Some(Answer::Leave));
	}

	/// The check takes a moment, and the player may be somewhere else when its answer comes.
	#[test]
	fn what_is_said_of_a_pin_is_only_for_the_pad_that_sent_it() {
		let (mut screen, now) = all_locked(&["Alex", "Sam"], (1280, 720));
		let wait = PinReply::Wait(Duration::from_secs(60));
		screen.act(Action::Confirm, now);
		for digit in [1, 2, 3, 4] {
			screen.act(Action::Digit(digit), now);
		}
		// On to Sam's pad after the answer, which then comes once more.
		screen.hear(Message::Pin(0, PinReply::Wrong), now);
		assert_eq!(screen.act(Action::Back, now), None);
		screen.act(Action::Right, now);
		screen.act(Action::Confirm, now);
		screen.act(Action::Digit(7), now);
		// The words do not show what was typed.
		assert_eq!(format!("{:?}", screen.view), "Pin(PinEntry(1 digits, Typing))");
		screen.hear(Message::Pin(0, wait), now);
		assert_eq!(
			(&entry(&screen).digits[..], entry(&screen).state),
			(&[7][..], PinState::Typing)
		);
		assert_eq!(screen.pin_wait, None);
		// Nor is it for digits that were typed after the ones that were sent.
		screen.hear(Message::Pin(1, PinReply::Wrong), now);
		assert_eq!(entry(&screen).digits, [7]);
		for digit in [7, 7] {
			screen.act(Action::Digit(digit), now);
		}
		assert_eq!(screen.act(Action::Digit(7), now), Some(Answer::Profile(1, pin("7777"))));
		screen.hear(Message::Pin(0, PinReply::Wrong), now);
		assert_eq!(entry(&screen).state, PinState::Checking);
		screen.hear(Message::Pin(1, wait), now);
		assert_eq!((entry(&screen).wait(now), screen.pin_wait), (Some(60), Some(60)));
	}

	/// A launch in one profile with a PIN: there is nothing to choose, only the PIN to type.
	#[test]
	fn a_single_profile_with_a_pin_begins_with_the_number_pad() {
		let (mut screen, now) = locked(&["Alex"], (1280, 720));
		assert!(entry(&screen).digits.is_empty());
		assert_eq!(screen.buttons(), [Target::Leave]);
		for digit in [1, 2, 3] {
			screen.act(Action::Digit(digit), now);
		}
		assert_eq!(screen.act(Action::Digit(4), now), Some(Answer::Profile(0, pin("1234"))));
		screen.hear(Message::Starting, now);
		screen.hear(Message::Failed("Steam runs already."), now);
		assert_eq!(screen.act(Action::Confirm, now), None);
		assert!(entry(&screen).digits.is_empty(), "again from the PIN");
		assert_eq!(screen.act(Action::Digit(1), now), None);
		assert_eq!(screen.act(Action::Back, now), None);
		assert_eq!(screen.act(Action::Back, now), Some(Answer::Leave));
		let leave = middle(screen.layout.button(0, 1));
		screen.press(leave, now);
		assert_eq!(screen.release(leave, now), Some(Answer::Leave));
	}

	#[test]
	fn a_selection_that_nobody_touches_ends() {
		let (mut screen, start) = screen(&["Alex", "Sam"], (1280, 720));
		let at = |seconds| start + Duration::from_secs(seconds);
		assert_eq!(screen.next_tick(start), Some(PATIENCE - COUNTDOWN));
		assert_eq!((screen.tick(at(239)), screen.countdown), (None, None));
		assert_eq!((screen.tick(at(240)), screen.countdown), (None, Some(60)));
		assert_eq!(screen.next_tick(at(240)), Some(Duration::from_secs(1)));
		assert_eq!((screen.tick(at(299)), screen.countdown), (None, Some(1)));
		// Any input is somebody.
		screen.hover((1.0, 1.0), at(299));
		assert_eq!((screen.tick(at(300)), screen.countdown), (None, None));
		assert_eq!(screen.tick(at(599)), Some(Answer::Nobody));

		screen.act(Action::Confirm, at(600));
		assert_eq!(screen.next_tick(at(600)), None);
		assert_eq!(screen.tick(at(6000)), None, "it starts, however long that takes");
	}
}
