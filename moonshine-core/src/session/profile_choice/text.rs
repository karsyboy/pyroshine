//! Text for the selection, in any script.

use std::sync::Arc;

use cosmic_text::{
	Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics, Shaping, SwashCache,
	Weight, Wrap, fontdb,
};

use super::picture::Canvas;
use super::screen::Area;

/// Latin, Greek and Cyrillic, so that a PC without any fonts can show them.
const FONTS: [&[u8]; 2] = [
	include_bytes!("../../../assets/fonts/NotoSans-Regular.ttf"),
	include_bytes!("../../../assets/fonts/NotoSans-Bold.ttf"),
];
const FAMILY: Family<'static> = Family::Name("Noto Sans");
const LINE_HEIGHT: f32 = 1.25;

/// How a text looks.
#[derive(Clone, Copy, Debug)]
pub(super) struct Style {
	/// The height of the letters' line, in pixels.
	pub size: f32,
	pub bold: bool,
	pub color: [u8; 3],
	/// What does not fit in so many lines ends with an ellipsis.
	pub lines: usize,
}

pub(super) struct Text {
	fonts: FontSystem,
	glyphs: SwashCache,
}

/// Whether one of the built-in fonts has `c`. The ranges are those that they were cut to.
fn is_built_in(c: char) -> bool {
	matches!(c,
		' '..='~' | '\u{a0}'..='\u{24f}' | '\u{300}'..='\u{36f}' | '\u{370}'..='\u{3ff}' | '\u{400}'..='\u{4ff}'
		| '\u{1e00}'..='\u{1eff}' | '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{203a}' | '€' | '№' | '™')
}

impl Text {
	/// The fonts for `texts`. Reading the ones of this PC takes some 100 ms, so that is only done if
	/// the built-in ones are not enough.
	pub(super) fn new<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
		let mut fonts = fontdb::Database::new();
		for font in FONTS {
			fonts.load_font_source(fontdb::Source::Binary(Arc::new(font)));
		}
		if !texts.into_iter().flat_map(str::chars).all(is_built_in) {
			fonts.load_system_fonts();
		}
		let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
			.iter()
			.find_map(|name| std::env::var(name).ok());
		let locale = locale.and_then(|locale| Some(locale.split(['.', '@']).next()?.replace('_', "-")));
		Self {
			fonts: FontSystem::new_with_locale_and_db(locale.unwrap_or_else(|| "en-US".into()), fonts),
			glyphs: SwashCache::new(),
		}
	}

	/// Draw `text` in the middle of the width of `area`, from its top, and never outside of it.
	/// Returns the height that it takes.
	pub(super) fn draw(&mut self, canvas: &mut Canvas, area: Area, text: &str, style: Style) -> f32 {
		let line = style.size * LINE_HEIGHT;
		let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(style.size, line));
		buffer.set_wrap(Wrap::WordOrGlyph);
		buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(style.lines)));
		buffer.set_size(Some(area.width), None);
		let weight = if style.bold { Weight::BOLD } else { Weight::NORMAL };
		let attributes = Attrs::new().family(FAMILY).weight(weight);
		// One paragraph, whatever is in it.
		let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
		buffer.set_text(&text, &attributes, Shaping::Advanced, Some(Align::Center));
		buffer.shape_until_scroll(&mut self.fonts, false);
		let height = buffer.layout_runs().take(style.lines).count() as f32 * line;
		// Letters can pile up marks without an end.
		let clip = Area {
			height: area.height.min(height),
			..area
		};
		let [red, green, blue] = style.color;
		let color = Color::rgb(red, green, blue);
		buffer.draw(
			&mut self.fonts,
			&mut self.glyphs,
			color,
			|x, y, width, height, color| {
				let (red, green, blue, alpha) = color.as_rgba_tuple();
				for (x, y) in (y..y + height as i32).flat_map(|y| (x..x + width as i32).map(move |x| (x, y))) {
					let point = (area.x + x as f32, area.y + y as f32);
					if clip.contains(point) {
						canvas.blend(
							point.0 as usize,
							point.1 as usize,
							[red, green, blue],
							f32::from(alpha) / 255.0,
						);
					}
				}
			},
		);
		height
	}
}
