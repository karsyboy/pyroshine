//! The picture of the selection.

use sha2::{Digest, Sha256};

use super::Choice;
use super::screen::{Area, Layout, Screen, Target, View};
use super::text::{Style, Text};

const TOP: [u8; 3] = [0x18, 0x1e, 0x2a];
const BOTTOM: [u8; 3] = [0x0a, 0x0c, 0x12];
const CARD: [u8; 3] = [0x22, 0x29, 0x38];
const CARD_SELECTED: [u8; 3] = [0x33, 0x3d, 0x54];
const TEXT: [u8; 3] = [0xf4, 0xf6, 0xfa];
const TEXT_QUIET: [u8; 3] = [0xaa, 0xb3, 0xc4];
/// For the Main console.
const MAIN_COLOR: [u8; 3] = [0x55, 0x60, 0x6e];

/// Pixels as `wl_shm`'s `Xrgb8888` has them.
pub(super) struct Canvas {
	pub(super) width: usize,
	pub(super) height: usize,
	pub(super) pixels: Vec<u8>,
}

impl Canvas {
	fn new(width: usize, height: usize) -> Self {
		let mut pixels = Vec::with_capacity(width * height * 4);
		for y in 0..height {
			let part = y as f32 / height as f32;
			let [red, green, blue] = std::array::from_fn(|channel| mix(TOP[channel], BOTTOM[channel], part));
			pixels.extend([blue, green, red, 0xff].repeat(width));
		}
		Self { width, height, pixels }
	}

	pub(super) fn blend(&mut self, x: usize, y: usize, color: [u8; 3], alpha: f32) {
		if x >= self.width || y >= self.height {
			return;
		}
		let at = (y * self.width + x) * 4;
		for (pixel, channel) in self.pixels[at..at + 3].iter_mut().zip([color[2], color[1], color[0]]) {
			*pixel = mix(*pixel, channel, alpha);
		}
	}

	/// Fill what is inside of a shape in `area`. `distance` is how far a point is outside of it, in pixels.
	fn fill(&mut self, area: Area, color: [u8; 3], distance: impl Fn(f32, f32) -> f32) {
		let range = |from: f32, size: f32, end: usize| {
			let from = (from.floor() - 1.0).max(0.0) as usize;
			from..(from + size.ceil() as usize + 3).min(end)
		};
		for y in range(area.y, area.height, self.height) {
			for x in range(area.x, area.width, self.width) {
				let alpha = (0.5 - distance(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
				if alpha > 0.0 {
					self.blend(x, y, color, alpha);
				}
			}
		}
	}

	fn round(&mut self, area: Area, radius: f32, color: [u8; 3]) {
		self.fill(area, color, |x, y| rounded(area, radius, x, y));
	}

	fn outline(&mut self, area: Area, radius: f32, thickness: f32, color: [u8; 3]) {
		let around = grown(area, thickness);
		self.fill(around, color, |x, y| {
			let outside = rounded(around, radius + thickness, x, y);
			outside.max(-rounded(area, radius, x, y))
		});
	}
}

fn mix(from: u8, to: u8, part: f32) -> u8 {
	(f32::from(from) + (f32::from(to) - f32::from(from)) * part).round() as u8
}

fn grown(area: Area, by: f32) -> Area {
	Area {
		x: area.x - by,
		y: area.y - by,
		width: area.width + 2.0 * by,
		height: area.height + 2.0 * by,
	}
}

/// How far a point is outside of a rectangle with round corners.
fn rounded(area: Area, radius: f32, x: f32, y: f32) -> f32 {
	let part = |at: f32, from: f32, size: f32| (at - from - size / 2.0).abs() - size / 2.0 + radius;
	let (x, y) = (part(x, area.x, area.width), part(y, area.y, area.height));
	x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius
}

/// A console's color. One without gets always the same, in a hue made from its id.
fn color_of(choice: &Choice) -> [u8; 3] {
	let set = choice.color.as_deref().and_then(|color| {
		let mut rgb = [0; 3];
		hex::decode_to_slice(color.strip_prefix('#')?, &mut rgb).ok()?;
		Some(rgb)
	});
	set.unwrap_or_else(|| {
		let Some(id) = &choice.console else {
			return MAIN_COLOR;
		};
		let hue = f32::from(Sha256::digest(id.as_bytes())[0]) / 256.0 * 6.0;
		[5.0, 3.0, 1.0].map(|offset| {
			let k = (offset + hue) % 6.0;
			let channel = 0.75 - 0.75 * 0.55 * k.min(4.0 - k).clamp(0.0, 1.0);
			(channel * 255.0).round() as u8
		})
	})
}

/// Black or white, whichever is easier to read on `color`.
fn text_on(color: [u8; 3]) -> [u8; 3] {
	let [red, green, blue] = color.map(|channel| {
		let part = f32::from(channel) / 255.0;
		if part <= 0.04045 {
			part / 12.92
		} else {
			((part + 0.055) / 1.055).powf(2.4)
		}
	});
	if 0.2126 * red + 0.7152 * green + 0.0722 * blue > 0.179 {
		[0; 3]
	} else {
		[0xff; 3]
	}
}

/// The console's sign: a disc in its color with the first letter of its name, or a screen for the Main console.
fn draw_sign(canvas: &mut Canvas, text: &mut Text, choice: &Choice, area: Area) {
	let color = color_of(choice);
	canvas.round(area, area.width / 2.0, color);
	let on = text_on(color);
	let unit = area.width / 100.0;
	let part = |x: f32, y: f32, width: f32, height: f32| Area {
		x: area.x + x * unit,
		y: area.y + y * unit,
		width: width * unit,
		height: height * unit,
	};
	if choice.console.is_none() {
		canvas.outline(part(27.0, 30.0, 46.0, 28.0), 2.0 * unit, 4.0 * unit, on);
		canvas.round(part(46.0, 62.0, 8.0, 8.0), 0.0, on);
		canvas.round(part(36.0, 70.0, 28.0, 4.0), 2.0 * unit, on);
		return;
	}
	let Some(letter) = choice.name.chars().find(|c| c.is_alphanumeric()) else {
		return;
	};
	let style = Style {
		size: 50.0 * unit,
		bold: true,
		color: on,
		lines: 1,
	};
	let letter: String = letter.to_uppercase().collect();
	text.draw(canvas, part(0.0, 18.0, 100.0, 70.0), &letter, style);
}

/// Everything on the screen, for the size of its layout.
pub(super) fn draw(screen: &Screen, text: &mut Text) -> Canvas {
	let layout = &screen.layout;
	let mut canvas = Canvas::new(layout.width as usize, layout.height as usize);
	match &screen.view {
		View::Choices => draw_choices(&mut canvas, text, screen),
		View::Starting => draw_start(&mut canvas, text, screen),
		View::Failed(reason, hint) => {
			let lines = [Some(reason.as_str()), hint.as_deref()];
			draw_failure(&mut canvas, text, screen, lines);
		},
	}
	draw_buttons(&mut canvas, text, screen);
	canvas
}

/// A line over the whole width, but for a margin.
fn line(layout: &Layout, y: f32, height: f32) -> Area {
	let margin = 32.0 * layout.unit;
	Area {
		x: margin,
		y: y * layout.unit,
		width: layout.width - 2.0 * margin,
		height: height * layout.unit,
	}
}

fn style(size: f32, bold: bool, color: [u8; 3], lines: usize) -> Style {
	Style {
		size,
		bold,
		color,
		lines,
	}
}

fn draw_choices(canvas: &mut Canvas, text: &mut Text, screen: &Screen) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let title = style(44.0 * unit, true, TEXT, 1);
	text.draw(canvas, line(layout, 32.0, 60.0), "Choose a console", title);
	let quiet = style(27.0 * unit, false, TEXT_QUIET, 1);
	let below = match screen.countdown {
		Some(seconds) => format!("This ends in {seconds} s if nobody chooses."),
		None => screen.title().to_owned(),
	};
	text.draw(canvas, line(layout, 92.0, 40.0), &below, quiet);

	let count = screen.choices().len();
	for (index, choice) in screen.choices().iter().enumerate() {
		let Some(card) = layout.card(index, screen.first_row, count) else {
			continue;
		};
		let unit = layout.card_unit;
		let selected = index == screen.selected;
		canvas.round(card, 18.0 * unit, if selected { CARD_SELECTED } else { CARD });
		if selected {
			canvas.outline(card, 18.0 * unit, 5.0 * unit, TEXT);
		}
		let size = 120.0 * unit;
		let sign = Area {
			x: card.x + (card.width - size) / 2.0,
			y: card.y + 28.0 * unit,
			width: size,
			height: size,
		};
		draw_sign(canvas, text, choice, sign);
		let name = Area {
			x: card.x + 12.0 * unit,
			y: card.y + 164.0 * unit,
			width: card.width - 24.0 * unit,
			height: 92.0 * unit,
		};
		text.draw(canvas, name, &choice.name, style(33.0 * unit, true, TEXT, 2));
	}
	draw_more(canvas, screen);
}

/// Arrows where there are more rows of cards.
fn draw_more(canvas: &mut Canvas, screen: &Screen) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let rows = screen.choices().len().div_ceil(layout.columns);
	let (middle, half) = (layout.width / 2.0, 14.0 * unit);
	let mut arrow = |top: f32, down: bool| {
		let area = Area {
			x: middle - half,
			y: top,
			width: 2.0 * half,
			height: half,
		};
		canvas.fill(area, TEXT_QUIET, |x, y| {
			let from_tip = if down { area.y + half - y } else { y - area.y };
			((x - middle).abs() - from_tip).max(from_tip - half)
		});
	};
	if screen.first_row > 0 {
		arrow((Layout::HEAD - 28.0) * unit, false);
	}
	if screen.first_row + layout.rows < rows {
		arrow(layout.height - (Layout::FOOT - 8.0) * unit, true);
	}
}

fn draw_start(canvas: &mut Canvas, text: &mut Text, screen: &Screen) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let choice = &screen.choices()[screen.selected];
	let top = layout.height / unit / 2.0 - 200.0;
	let sign = Area {
		x: layout.width / 2.0 - 80.0 * unit,
		y: top * unit,
		width: 160.0 * unit,
		height: 160.0 * unit,
	};
	draw_sign(canvas, text, choice, sign);
	let starting = format!("Starting {}…", screen.title());
	text.draw(
		canvas,
		line(layout, top + 190.0, 60.0),
		&starting,
		style(40.0 * unit, true, TEXT, 1),
	);
	let quiet = style(30.0 * unit, false, TEXT_QUIET, 1);
	text.draw(canvas, line(layout, top + 248.0, 40.0), &choice.name, quiet);
}

fn draw_failure(canvas: &mut Canvas, text: &mut Text, screen: &Screen, lines: [Option<&str>; 2]) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let choice = &screen.choices()[screen.selected];
	let title = format!("{} did not start in {}", screen.title(), choice.name);
	let mut area = line(layout, 64.0, 110.0);
	// Long lines are hard to read.
	let width = area.width.min(1000.0 * unit);
	(area.x, area.width) = ((layout.width - width) / 2.0, width);
	area.y += text.draw(canvas, area, &title, style(38.0 * unit, true, TEXT, 2)) + 28.0 * unit;
	for (words, color) in lines.into_iter().zip([TEXT, TEXT_QUIET]) {
		let Some(words) = words else {
			continue;
		};
		// Up to the buttons.
		area.height = layout.button(0, 1).y - 12.0 * unit - area.y;
		let size = 27.0 * unit;
		let fitting = ((area.height / (size * 1.25)) as usize).clamp(1, 6);
		area.y += text.draw(canvas, area, words, style(size, false, color, fitting)) + 20.0 * unit;
	}
}

fn draw_buttons(canvas: &mut Canvas, text: &mut Text, screen: &Screen) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let buttons = screen.buttons();
	for (index, target) in buttons.iter().enumerate() {
		let area = layout.button(index, buttons.len());
		canvas.round(area, area.height / 2.0, CARD);
		let label = match target {
			Target::Leave => "B / Esc   Leave",
			Target::Again | Target::Choice(_) => "A / Enter   Choose again",
		};
		let words = Area {
			y: area.y + 9.0 * unit,
			height: area.height - 9.0 * unit,
			..area
		};
		text.draw(canvas, words, label, style(28.0 * unit, false, TEXT, 1));
	}
}

#[cfg(test)]
mod tests {
	use std::time::Instant;

	use super::super::tests::{choice, selection};
	use super::super::{Action, ConsoleSelection, Message};
	use super::*;

	fn text_for(screen: &Screen) -> Text {
		Text::new(screen.choices().iter().map(|choice| choice.name.as_str()))
	}

	fn screen(names: &[&str], size: (u32, u32)) -> Screen {
		let mut screen = Screen::new(selection(names), Instant::now());
		screen.resize(size.0, size.1);
		screen
	}

	/// The colors in `area`, by how many pixels have them.
	fn colors(canvas: &Canvas, area: Area) -> std::collections::HashMap<[u8; 3], usize> {
		let mut colors = std::collections::HashMap::new();
		for y in area.y as usize..(area.y + area.height) as usize {
			for x in area.x as usize..(area.x + area.width) as usize {
				let at = (y * canvas.width + x) * 4;
				let pixel = &canvas.pixels[at..];
				*colors.entry([pixel[2], pixel[1], pixel[0]]).or_default() += 1;
			}
		}
		colors
	}

	#[test]
	fn the_selected_card_and_the_consoles_colors_are_seen() {
		let choices = vec![choice("Alex", Some("#3f7fd0")), choice("Main console", None)];
		let selection = ConsoleSelection::new("Lantern & Tide".into(), choices).unwrap();
		let mut screen = Screen::new(selection, Instant::now());
		screen.resize(1280, 720);
		let mut text = text_for(&screen);
		let card = |screen: &Screen, index| screen.layout.card(index, 0, 2).unwrap();
		let first = draw(&screen, &mut text);
		assert_eq!(first.pixels.len(), 1280 * 720 * 4);
		let alex = colors(&first, card(&screen, 0));
		assert!(alex[&[0x3f, 0x7f, 0xd0]] > 5000 && alex[&CARD_SELECTED] > 5000);
		let main = colors(&first, card(&screen, 1));
		assert!(main[&MAIN_COLOR] > 5000 && main[&CARD] > 5000 && !main.contains_key(&CARD_SELECTED));
		assert!(main[&TEXT] > 100, "its name");
		screen.act(Action::Right, Instant::now());
		let second = draw(&screen, &mut text);
		assert!(!colors(&second, card(&screen, 0)).contains_key(&CARD_SELECTED));
	}

	/// Whatever somebody calls a console, it stays in its card.
	#[test]
	fn a_name_never_leaves_its_card() {
		let piled = format!("Z{}", "\u{0301}".repeat(39));
		let names = [
			"W".repeat(40),
			"i".repeat(40),
			"Alexandra Maximiliana Montgomery-Smythe".into(),
			piled,
			"\u{202e}abc \u{2067}def".into(),
			"\u{200b}".repeat(40),
			"أليكس سام روبن كريم أليكس سام روبن كريم".into(),
			"アレックスのゲーム機アレックスのゲーム機".into(),
			"👨‍👩‍👧‍👦🎮".into(),
			"𒀱𒀱𒀱𒀱𒀱𒀱".into(),
		];
		for size in [(1280, 720), (720, 1280), (320, 180)] {
			for name in &names {
				let mut plain = screen(&["-", "Sam"], size);
				let mut named = screen(&[name, "Sam"], size);
				// Its own color comes from its name, so its card is not compared.
				named.selected = 1;
				plain.selected = 1;
				let card = plain.layout.card(0, 0, 2).unwrap();
				let (plain, named) = (draw(&plain, &mut text_for(&plain)), draw(&named, &mut text_for(&named)));
				for (index, (a, b)) in plain.pixels.chunks(4).zip(named.pixels.chunks(4)).enumerate() {
					let at = ((index % plain.width) as f32, (index / plain.width) as f32);
					assert!(a == b || grown(card, 1.0).contains(at), "{name:?} at {size:?}: {at:?}");
				}
			}
		}
	}

	#[test]
	fn every_view_is_drawn_at_every_size() {
		let long = "This is a long sentence about what went wrong and why, ".repeat(20);
		for size in [(1920, 1080), (1080, 2400), (320, 180), (200, 2000), (2000, 200), (1, 1)] {
			let mut screen = screen(&["Alex", "Sam", "Robin"], size);
			let mut text = text_for(&screen);
			let now = Instant::now();
			for view in [
				View::Choices,
				View::Starting,
				View::Failed("Short.".into(), None),
				View::Failed(long.clone(), Some(long.clone())),
			] {
				screen.view = view;
				let canvas = draw(&screen, &mut text);
				assert_eq!((canvas.width, canvas.height), (size.0 as usize, size.1 as usize));
			}
			screen.hear(Message::Starting, now);
			assert_eq!(screen.view, View::Starting);
		}
	}

	#[test]
	fn a_console_without_a_color_always_has_the_same() {
		let (alex, sam) = (choice("Alex", None), choice("Sam", None));
		assert_eq!(color_of(&alex), color_of(&choice("Alex", Some("blue"))));
		assert_ne!(color_of(&alex), color_of(&sam));
		assert_eq!(text_on([0xff; 3]), [0; 3]);
		assert_eq!(text_on([0x20; 3]), [0xff; 3]);
	}
}
