//! The picture of the selection.

use super::Choice;
use super::icons::Icons;
use super::screen::{Area, Layout, Screen, Target, View};
use super::text::{Style, Text};

const TOP: [u8; 3] = [0x18, 0x1e, 0x2a];
const BOTTOM: [u8; 3] = [0x0a, 0x0c, 0x12];
const CARD: [u8; 3] = [0x22, 0x29, 0x38];
const CARD_SELECTED: [u8; 3] = [0x33, 0x3d, 0x54];
const TEXT: [u8; 3] = [0xf4, 0xf6, 0xfa];
const TEXT_QUIET: [u8; 3] = [0xaa, 0xb3, 0xc4];
/// For a console without a color, also behind its built-in icon (`consoles::icons`).
const NO_COLOR: [u8; 3] = [0x7a, 0x7f, 0x8c];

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

	/// Put a color that is multiplied with its alpha over what is there.
	fn cover(&mut self, (x, y): (usize, usize), [red, green, blue, alpha]: [u8; 4]) {
		if x >= self.width || y >= self.height {
			return;
		}
		let at = (y * self.width + x) * 4;
		for (pixel, channel) in self.pixels[at..at + 3].iter_mut().zip([blue, green, red]) {
			let behind = (u16::from(*pixel) * u16::from(255 - alpha) + 127) / 255;
			*pixel = channel.saturating_add(behind as u8);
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

/// A console's color.
fn color_of(choice: &Choice) -> [u8; 3] {
	let set = choice.color.as_deref().and_then(|color| {
		let mut rgb = [0; 3];
		hex::decode_to_slice(color.strip_prefix('#')?, &mut rgb).ok()?;
		Some(rgb)
	});
	set.unwrap_or(NO_COLOR)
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

/// Whether the badge of a console leaves out the pixel at `(x, y)` of its `size`: its corners have two steps, as
/// those on the pages (`PIXEL_CORNERS` in `web/src/theme.ts`).
fn is_cut(x: u32, y: u32, size: u32) -> bool {
	let step = (size as f32 / 20.0).round().max(1.0) as u32;
	let from_edge = |at: u32| at.min(size - 1 - at) / step;
	from_edge(x) + from_edge(y) < 2
}

/// The badge of the console at `index`: its icon, or the first letter of its name on its color.
fn draw_badge(canvas: &mut Canvas, (text, icons): (&mut Text, &mut Icons), choice: &Choice, index: usize, area: Area) {
	// Whole pixels, so that the edges are sharp.
	let (left, top) = (area.x.round() as usize, area.y.round() as usize);
	let size = area.width.round().max(1.0) as u32;
	let color = color_of(choice);
	let icon = icons.scaled(index, size);
	for y in 0..size {
		for x in (0..size).filter(|x| !is_cut(*x, y, size)) {
			let at = (left + x as usize, top + y as usize);
			match icon {
				Some(icon) => canvas.cover(at, icon.get_pixel(x, y).0),
				None => canvas.blend(at.0, at.1, color, 1.0),
			}
		}
	}
	let letter = choice.name.chars().find(|c| c.is_alphanumeric());
	let Some(letter) = letter.filter(|_| icon.is_none()) else {
		return;
	};
	let unit = area.width / 100.0;
	let style = Style {
		size: 50.0 * unit,
		bold: true,
		color: text_on(color),
		lines: 1,
	};
	let line = Area {
		y: area.y + 18.0 * unit,
		height: 70.0 * unit,
		..area
	};
	let letter: String = letter.to_uppercase().collect();
	text.draw(canvas, line, &letter, style);
}

/// Everything on the screen, for the size of its layout.
pub(super) fn draw(screen: &Screen, text: &mut Text, icons: &mut Icons) -> Canvas {
	let layout = &screen.layout;
	let mut canvas = Canvas::new(layout.width as usize, layout.height as usize);
	match &screen.view {
		View::Choices => draw_choices(&mut canvas, text, icons, screen),
		View::Starting => draw_start(&mut canvas, text, icons, screen),
		View::Failed(words) => draw_failure(&mut canvas, text, screen, words),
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

fn draw_choices(canvas: &mut Canvas, text: &mut Text, icons: &mut Icons, screen: &Screen) {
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
		let badge = Area {
			x: card.x + (card.width - size) / 2.0,
			y: card.y + 28.0 * unit,
			width: size,
			height: size,
		};
		draw_badge(canvas, (text, icons), choice, index, badge);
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

fn draw_start(canvas: &mut Canvas, text: &mut Text, icons: &mut Icons, screen: &Screen) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let choice = &screen.choices()[screen.selected];
	let top = layout.height / unit / 2.0 - 200.0;
	let badge = Area {
		x: layout.width / 2.0 - 80.0 * unit,
		y: top * unit,
		width: 160.0 * unit,
		height: 160.0 * unit,
	};
	draw_badge(canvas, (text, icons), choice, screen.selected, badge);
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

fn draw_failure(canvas: &mut Canvas, text: &mut Text, screen: &Screen, words: &str) {
	let layout = &screen.layout;
	let unit = layout.unit;
	let choice = &screen.choices()[screen.selected];
	let title = format!("{} did not start in {}", screen.title(), choice.name);
	let mut area = line(layout, 64.0, 110.0);
	// Long lines are hard to read.
	let width = area.width.min(1000.0 * unit);
	(area.x, area.width) = ((layout.width - width) / 2.0, width);
	area.y += text.draw(canvas, area, &title, style(38.0 * unit, true, TEXT, 2)) + 28.0 * unit;
	// Up to the buttons.
	area.height = layout.button(0, 1).y - 12.0 * unit - area.y;
	let size = 30.0 * unit;
	let fitting = ((area.height / (size * 1.25)) as usize).clamp(1, 8);
	text.draw(canvas, area, words, style(size, false, TEXT_QUIET, fitting));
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
	use std::io::Cursor;
	use std::time::Instant;

	use image::{ImageFormat, Rgba, RgbaImage};

	use super::super::tests::{choice, selection};
	use super::super::{Action, ConsoleSelection, Message, registry_icons};
	use super::*;
	use crate::config::Config;
	use crate::consoles::Consoles;
	use crate::state::PersistentState;

	fn text_for(screen: &Screen) -> Text {
		Text::new(screen.choices().iter().map(|choice| choice.name.as_str()))
	}

	/// The picture without icons.
	fn drawn(screen: &Screen) -> Canvas {
		draw(screen, &mut text_for(screen), &mut Icons::default())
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
		let selection = ConsoleSelection::new("Lantern & Tide".into(), choices, Box::new(|_| None)).unwrap();
		let mut screen = Screen::new(selection, Instant::now());
		screen.resize(1280, 720);
		let card = |screen: &Screen, index| screen.layout.card(index, 0, 2).unwrap();
		let first = drawn(&screen);
		assert_eq!(first.pixels.len(), 1280 * 720 * 4);
		let alex = colors(&first, card(&screen, 0));
		assert!(alex[&[0x3f, 0x7f, 0xd0]] > 5000 && alex[&CARD_SELECTED] > 5000);
		let main = colors(&first, card(&screen, 1));
		assert!(main[&NO_COLOR] > 5000 && main[&CARD] > 5000 && !main.contains_key(&CARD_SELECTED));
		assert!(main[&TEXT] > 100, "its name");
		screen.act(Action::Right, Instant::now());
		let second = drawn(&screen);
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
				named.selected = 1;
				plain.selected = 1;
				let card = plain.layout.card(0, 0, 2).unwrap();
				let (plain, named) = (drawn(&plain), drawn(&named));
				for (index, (a, b)) in plain.pixels.chunks(4).zip(named.pixels.chunks(4)).enumerate() {
					let at = ((index % plain.width) as f32, (index / plain.width) as f32);
					assert!(a == b || grown(card, 1.0).contains(at), "{name:?} at {size:?}: {at:?}");
				}
			}
		}
	}

	#[test]
	fn every_view_is_drawn_at_every_size() {
		let long: &'static str = Box::leak("This is a long sentence about what to do now, ".repeat(20).into());
		for size in [(1920, 1080), (1080, 2400), (320, 180), (200, 2000), (2000, 200), (1, 1)] {
			let mut screen = screen(&["Alex", "Sam", "Robin"], size);
			let now = Instant::now();
			for view in [
				View::Choices,
				View::Starting,
				View::Failed("Short."),
				View::Failed(long),
			] {
				screen.view = view;
				let canvas = drawn(&screen);
				assert_eq!((canvas.width, canvas.height), (size.0 as usize, size.1 as usize));
			}
			screen.hear(Message::Starting, now);
			assert_eq!(screen.view, View::Starting);
		}
	}

	#[test]
	fn a_letter_can_be_read_on_every_color() {
		assert_eq!(color_of(&choice("Alex", Some("#3f7fd0"))), [0x3f, 0x7f, 0xd0]);
		assert_eq!(color_of(&choice("Alex", Some("blue"))), NO_COLOR);
		assert_eq!(text_on([0xff; 3]), [0; 3]);
		assert_eq!(text_on([0x20; 3]), [0xff; 3]);
	}

	/// The badges as the pages have them: what the operator chose, on a phone and on a TV, in both views.
	#[test]
	fn the_icons_of_the_registry_are_seen() {
		const COLOR: [u8; 3] = [0x3f, 0x7f, 0xd0];
		const RED: [u8; 4] = [200, 10, 10, 255];
		let folder = tempfile::tempdir().unwrap();
		let state = folder.path().join("state.toml");
		std::fs::write(&state, "unique_id = 'u'\n").unwrap();
		let state = PersistentState::load(state).unwrap();
		let consoles = Consoles::open(&state, &Config::default());
		let upload = |picture: RgbaImage| {
			let mut file = Cursor::new(Vec::new());
			picture.write_to(&mut file, ImageFormat::Png).unwrap();
			consoles.add_picture(file.get_ref()).unwrap()
		};
		// A disc with nothing around it, and white in the color of that nothing.
		let disc = upload(RgbaImage::from_fn(300, 300, |x, y| {
			let from_middle = (x as f32 - 149.5).hypot(y as f32 - 149.5);
			Rgba(if from_middle < 120.0 { RED } else { [255, 255, 255, 0] })
		}));
		let lost = upload(RgbaImage::from_pixel(9, 9, Rgba([1, 2, 3, 255])));
		let console = |name: &str, icon: Option<&str>| {
			let new = serde_json::json!({ "name": name, "color": "#3f7fd0", "icon": icon });
			let new = serde_json::from_value(new).unwrap();
			Choice {
				console: Some(consoles.create(new).unwrap().id),
				..choice(name, Some("#3f7fd0"))
			}
		};
		consoles.set_main_icon(Some("house".into())).unwrap();
		let choices = vec![
			console("Alex", Some("rocket")),
			console("Sam", Some(&disc)),
			console("Robin", Some(&lost)),
			console("Kim", None),
			choice("Main console", None),
		];
		let file = lost.replace("picture:", "console-icons/") + ".png";
		std::fs::remove_file(folder.path().join(file)).unwrap();

		let selection = ConsoleSelection::new("Lantern & Tide".into(), choices, registry_icons(consoles)).unwrap();
		let mut icons = Icons::read(&selection.choices, &selection.icons);
		for size in [(2400, 1080), (1080, 2400), (3840, 2160)] {
			let mut screen = Screen::new(selection.clone(), Instant::now());
			screen.resize(size.0, size.1);
			let mut text = text_for(&screen);
			let picture = draw(&screen, &mut text, &mut icons);
			let layout = &screen.layout;
			let badge = |index| {
				let card = layout.card(index, 0, 5).unwrap();
				let size = (120.0 * layout.card_unit).round();
				Area {
					x: (card.x + (card.width - 120.0 * layout.card_unit) / 2.0).round(),
					y: (card.y + 28.0 * layout.card_unit).round(),
					width: size,
					height: size,
				}
			};
			let count = |index, color: [u8; 3]| {
				let count = colors(&picture, badge(index)).get(&color).copied().unwrap_or_default();
				count as f32 / (badge(index).width * badge(index).height)
			};
			let near = |index, part: f32| {
				let badge = badge(index);
				let at = |from: f32| (from + badge.width * part) as usize;
				let at = (at(badge.y) * picture.width + at(badge.x)) * 4;
				[picture.pixels[at + 2], picture.pixels[at + 1], picture.pixels[at]]
			};
			let card = |index| if index == 0 { CARD_SELECTED } else { CARD };

			assert!(count(0, COLOR) > 0.4 && count(0, [0; 3]) > 0.05, "{size:?}: the rocket");
			assert!(
				count(4, NO_COLOR) > 0.4 && count(4, [0; 3]) > 0.05,
				"{size:?}: the house"
			);
			assert!((count(1, [200, 10, 10]) - 0.5).abs() < 0.03, "{size:?}: the disc");
			assert_eq!(near(1, 0.12), CARD, "{size:?}: nothing is around the disc");
			// Its edge is between both colors and never lighter.
			let edge = colors(&picture, badge(1));
			assert!(
				edge.keys()
					.all(|[_, green, blue]| *green <= CARD[1] && *blue <= CARD[2]),
				"{size:?}"
			);
			for letter in [2, 3] {
				assert!(
					count(letter, COLOR) > 0.6 && count(letter, [0; 3]) > 0.02,
					"{size:?}: a letter"
				);
			}
			for index in 0..5 {
				assert_eq!(near(index, 0.01), card(index), "{size:?}: the corner of {index}");
			}

			screen.view = View::Starting;
			let picture = draw(&screen, &mut text, &mut icons);
			let all = Area {
				width: picture.width as f32,
				height: picture.height as f32,
				..Default::default()
			};
			let side = 160.0 * screen.layout.unit;
			assert!(
				colors(&picture, all)[&COLOR] as f32 > 0.4 * side * side,
				"{size:?}: the large one"
			);
		}
	}
}
