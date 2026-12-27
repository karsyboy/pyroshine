//! The generated box art of the entries that open a console: a symbol on the console's color.
//! Clients show the title with it.

use std::io::Cursor;

use image::{ImageFormat, Rgb, RgbImage};
use sha2::{Digest, Sha256};

use super::artwork::{BOXART_HEIGHT, BOXART_WIDTH};

/// For the account that runs Pyroshine.
const HOST_COLOR: [u8; 3] = [0x55, 0x60, 0x6e];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cover {
	/// A console, in this color.
	Console([u8; 3]),
	/// The account that runs Pyroshine.
	Host,
}

impl Cover {
	/// Of the console `id`, whose color is `#rrggbb` if it has one.
	pub(crate) fn of_console(id: &str, color: Option<&str>) -> Self {
		let color = color.and_then(|color| {
			let mut rgb = [0; 3];
			hex::decode_to_slice(color.strip_prefix('#')?, &mut rgb).ok()?;
			Some(rgb)
		});
		Self::Console(color.unwrap_or_else(|| color_of(id)))
	}

	/// The PNG in the size of the other box art. Takes some milliseconds.
	pub(crate) fn render(self) -> Result<Vec<u8>, String> {
		let (color, symbol): (_, fn(f32, f32) -> f32) = match self {
			Self::Console(color) => (color, person),
			Self::Host => (HOST_COLOR, monitor),
		};
		let picture = RgbImage::from_fn(BOXART_WIDTH, BOXART_HEIGHT, |x, y| {
			// Darker towards the bottom.
			let shade = 1.0 - 0.45 * y as f32 / BOXART_HEIGHT as f32;
			let (x, y) = (
				x as f32 - BOXART_WIDTH as f32 / 2.0,
				y as f32 - BOXART_HEIGHT as f32 / 2.0,
			);
			let symbol = (0.5 - symbol(x, y)).clamp(0.0, 1.0) * 0.92;
			Rgb(color.map(|channel| {
				let background = f32::from(channel) * shade;
				(background + (255.0 - background) * symbol).round() as u8
			}))
		});
		let mut png = Cursor::new(Vec::new());
		picture
			.write_to(&mut png, ImageFormat::Png)
			.map_err(|error| error.to_string())?;
		Ok(png.into_inner())
	}
}

/// For a console without a color: always the same, in a hue made from its id.
fn color_of(id: &str) -> [u8; 3] {
	const SATURATION: f32 = 0.55;
	const LIGHTNESS: f32 = 0.5;
	let digest = Sha256::digest(id.as_bytes());
	let hue = f32::from(u16::from_le_bytes([digest[0], digest[1]])) / 65536.0 * 12.0;
	[0.0, 8.0, 4.0].map(|offset| {
		let place = (offset + hue) % 12.0;
		let channel = LIGHTNESS - SATURATION * LIGHTNESS * (place - 3.0).min(9.0 - place).clamp(-1.0, 1.0);
		(channel * 255.0).round() as u8
	})
}

/// The distance to a rectangle around `(0, center)` with round corners; negative inside.
fn rectangle(x: f32, y: f32, center: f32, (width, height): (f32, f32), radius: f32) -> f32 {
	let dx = x.abs() - (width / 2.0 - radius);
	let dy = (y - center).abs() - (height / 2.0 - radius);
	dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
}

/// A head above shoulders, around the middle. Distances in pixels, negative inside.
fn person(x: f32, y: f32) -> f32 {
	let head = x.hypot(y + 85.0) - 72.0;
	let shoulders = (x.hypot(y - 145.0) - 130.0).max(y - 145.0);
	head.min(shoulders)
}

/// A screen on a stand, around the middle.
fn monitor(x: f32, y: f32) -> f32 {
	let frame = rectangle(x, y, -30.0, (330.0, 220.0), 22.0);
	let screen = rectangle(x, y, -30.0, (290.0, 180.0), 8.0);
	let stand = rectangle(x, y, 105.0, (44.0, 60.0), 0.0);
	let foot = rectangle(x, y, 140.0, (160.0, 20.0), 10.0);
	frame.max(-screen).min(stand).min(foot)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_cover_shows_the_consoles_color() {
		let render = |cover: Cover| image::load_from_memory(&cover.render().unwrap()).unwrap().to_rgb8();
		let cover = render(Cover::of_console("alex", Some("#3f7fd0")));
		assert_eq!(cover.dimensions(), (BOXART_WIDTH, BOXART_HEIGHT));
		assert_eq!(cover.get_pixel(0, 0).0, [0x3f, 0x7f, 0xd0]);
		let head = cover.get_pixel(BOXART_WIDTH / 2, BOXART_HEIGHT / 2 - 85).0;
		assert!(head.iter().all(|channel| *channel > 230), "{head:?}");
		assert_eq!(render(Cover::Host).get_pixel(0, 0).0, HOST_COLOR);

		let without = Cover::of_console("alex", None);
		assert_eq!(without, Cover::of_console("alex", Some("blue")), "always the same");
		assert_ne!(without, Cover::of_console("sam", None));
	}
}
