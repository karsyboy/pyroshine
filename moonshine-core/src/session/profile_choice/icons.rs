//! The profiles' icons for the selection.
//!
//! The registry's PNG is what the pages show, too (`profiles::icons`). The window's thread reads and decodes all
//! of them once, when the selection opens: it can wait for a file, and the stream does not wait for it. A profile
//! without an icon, or with a file that is not one, shows its letter.

use std::io::Cursor;

use image::imageops::{FilterType, resize};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use moonshine_management::dto::HOST_PROFILE;

use super::Choice;
use crate::profiles::{ICON_SIZE, Profiles};

/// Where the PNG of a profile's icon comes from. It may block.
pub(crate) type IconSource = Box<dyn Fn(&Choice) -> Option<Vec<u8>> + Send + Sync>;

/// The icons as the operator set them.
pub(crate) fn from_registry(profiles: Profiles) -> IconSource {
	Box::new(move |choice| profiles.icon(choice.profile.as_deref().unwrap_or(HOST_PROFILE)))
}

/// The icons of the choices, at the same places.
#[derive(Default)]
pub(super) struct Icons(Vec<Option<Icon>>);

/// Every color is multiplied with its alpha, so that scaling mixes nothing in that nobody sees.
struct Icon {
	picture: RgbaImage,
	/// For the size at which it was drawn last.
	scaled: RgbaImage,
}

impl Icons {
	pub(super) fn read(choices: &[Choice], source: &IconSource) -> Self {
		let read = |choice| {
			let picture = decode(&source(choice)?)?;
			Some(Icon {
				picture,
				scaled: RgbaImage::default(),
			})
		};
		Self(choices.iter().map(read).collect())
	}

	/// The icon of the choice at `index`, `size` pixels wide and high.
	pub(super) fn scaled(&mut self, index: usize, size: u32) -> Option<&RgbaImage> {
		let icon = self.0.get_mut(index)?.as_mut()?;
		if icon.scaled.width() != size {
			// It averages when it makes a picture smaller, and leaves no halos around the hard edges of the
			// built-in icons.
			icon.scaled = resize(&icon.picture, size, size, FilterType::Triangle);
		}
		Some(&icon.scaled)
	}
}

/// An icon as the registry makes them, and nothing else.
fn decode(png: &[u8]) -> Option<RgbaImage> {
	let read = || {
		let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
		let mut limits = Limits::default();
		limits.max_image_width = Some(ICON_SIZE);
		limits.max_image_height = Some(ICON_SIZE);
		// Four times what it takes.
		limits.max_alloc = Some(16 * u64::from(ICON_SIZE * ICON_SIZE));
		reader.limits(limits);
		let decoder = reader.into_decoder()?;
		if decoder.dimensions() != (ICON_SIZE, ICON_SIZE) {
			return Ok(None);
		}
		DynamicImage::from_decoder(decoder).map(Some)
	};
	let mut picture = read()
		.inspect_err(|error: &image::ImageError| tracing::warn!(%error, "Cannot decode the icon of a profile"))
		.ok()??
		.into_rgba8();
	for pixel in picture.pixels_mut() {
		let alpha = u16::from(pixel.0[3]);
		for part in &mut pixel.0[..3] {
			*part = ((u16::from(*part) * alpha + 127) / 255) as u8;
		}
	}
	Some(picture)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn png(width: u32, height: u32) -> Vec<u8> {
		let mut file = Cursor::new(Vec::new());
		let picture = RgbaImage::from_pixel(width, height, image::Rgba([200, 100, 0, 128]));
		picture.write_to(&mut file, ImageFormat::Png).unwrap();
		file.into_inner()
	}

	#[test]
	fn only_an_icon_is_decoded() {
		let icon = png(ICON_SIZE, ICON_SIZE);
		assert_eq!(decode(&icon).unwrap().get_pixel(0, 0).0, [100, 50, 0, 128]);
		assert!(decode(&icon[..icon.len() / 2]).is_none(), "cut off");
		assert!(decode(b"no picture").is_none());
		assert!(decode(&[]).is_none());
		// The huge ones are thin: a square of 6000 pixels takes seconds to encode here, and decodes no further.
		let edge = ICON_SIZE + 1;
		for (width, height) in [(1, 1), (ICON_SIZE, 1), (edge, edge), (6000, 2), (2, 6000)] {
			assert!(decode(&png(width, height)).is_none(), "{width} x {height}");
		}
	}
}
