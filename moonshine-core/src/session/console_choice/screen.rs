//! What the selection shows, and what an input does to it. Without a window or a clock of its own.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Action, Answer, Choice, ConsoleSelection, Message};

/// The selection ends when nobody touched anything for this long.
pub(crate) const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// For so long before that, the screen counts down.
const COUNTDOWN: Duration = Duration::from_secs(60);

/// What is on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum View {
	Choices,
	/// The chosen console starts the application.
	Starting,
	/// Why it did not, and what may help.
	Failed(String, Option<String>),
}

/// What can be pressed with a mouse or a finger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
	Choice(usize),
	/// Back from a failure to the choices.
	Again,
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
	selection: Arc<ConsoleSelection>,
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
	/// It has to be drawn again.
	pub(super) changed: bool,
}

impl Screen {
	pub(super) fn new(selection: Arc<ConsoleSelection>, now: Instant) -> Self {
		Self {
			selection,
			view: View::Choices,
			selected: 0,
			first_row: 0,
			layout: Layout::default(),
			pressed: None,
			touched_at: now,
			countdown: None,
			changed: true,
		}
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
			Message::Failed(reason, hint) => self.show(View::Failed(reason, hint), now),
		}
		None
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
		if action == Action::Back {
			return Some(Answer::Leave);
		}
		match self.view {
			View::Starting => None,
			View::Failed(..) => {
				if action == Action::Confirm {
					self.show(View::Choices, now);
				}
				None
			},
			View::Choices => {
				let (columns, last) = (self.layout.columns.max(1), self.choices().len() - 1);
				let selected = self.selected;
				let to = match action {
					Action::Confirm => return Some(self.choose(now)),
					Action::Left => selected.saturating_sub(1),
					Action::Right => selected + 1,
					Action::Up => selected.checked_sub(columns).unwrap_or(selected),
					// The last row may be shorter.
					Action::Down if selected / columns < last / columns => selected + columns,
					Action::Down | Action::Back => selected,
				};
				self.select(to.min(last));
				None
			},
		}
	}

	/// Until the application is started, or fails to, nothing else can be chosen.
	fn choose(&mut self, now: Instant) -> Answer {
		self.show(View::Starting, now);
		Answer::Console(self.selected)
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
			View::Choices | View::Starting => &[Target::Leave],
			View::Failed(..) => &[Target::Again, Target::Leave],
		}
	}

	/// The pointer is at `point`, or a finger was put there.
	pub(super) fn hover(&mut self, point: (f32, f32), now: Instant) {
		self.touch(now);
		if let Some(Target::Choice(index)) = self.target(point) {
			self.select(index);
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
				Some(self.choose(now))
			},
			Target::Again => {
				self.show(View::Choices, now);
				None
			},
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
		None
	}

	/// When [`Self::tick`] has something to do.
	pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
		if self.view == View::Starting {
			return None;
		}
		let left = PATIENCE.saturating_sub(now.saturating_duration_since(self.touched_at));
		Some(match left.checked_sub(COUNTDOWN) {
			Some(quiet) if !quiet.is_zero() => quiet,
			// To the next whole second.
			_ => Duration::from_millis((left.as_millis() as u64).saturating_sub(1) % 1000 + 1),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::selection;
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

	/// Every stream size, with up to as many consoles as a client can have.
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
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Console(5 - columns)));
		assert_eq!(screen.act(Action::Confirm, now), None, "it starts already");
		assert_eq!(screen.act(Action::Back, now), Some(Answer::Leave));
	}

	#[test]
	fn a_click_or_tap_counts_where_it_began() {
		let (mut screen, now) = screen(&["Alex", "Sam", "Main console"], (1920, 1080));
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
		assert_eq!(screen.release(sam, now), Some(Answer::Console(1)));
		let leave = middle(screen.layout.button(0, 1));
		screen.press(leave, now);
		assert_eq!(screen.release(leave, now), Some(Answer::Leave));
	}

	#[test]
	fn after_a_failure_the_player_chooses_again() {
		let (mut screen, now) = screen(&["Alex", "Sam"], (1280, 720));
		screen.act(Action::Right, now);
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Console(1)));
		screen.hear(Message::Starting, now);
		assert_eq!(screen.view, View::Starting);
		screen.hear(Message::Failed("Steam runs already.".into(), None), now);
		assert_eq!(screen.act(Action::Left, now), None);
		assert_eq!(screen.selected, 1, "there is nothing to move through");
		let again = middle(screen.layout.button(0, 2));
		screen.press(again, now);
		assert_eq!(screen.release(again, now), None);
		assert_eq!(screen.view, View::Choices);
		assert_eq!(screen.act(Action::Left, now), None);
		assert_eq!(screen.act(Action::Confirm, now), Some(Answer::Console(0)));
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
