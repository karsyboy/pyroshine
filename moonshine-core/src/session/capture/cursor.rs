//! The pointer of the captured scene, for a client that draws it itself.
//!
//! A [`CursorView`] is the pointer's whole state, so a consumer that falls
//! behind needs only the newest one. It exists only while a client asked for it
//! ([`CursorEndpoint::separate`]); the backend then leaves the pointer out of
//! its frames.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::watch;

/// A pointer image in straight (not premultiplied) RGBA, at the size it has in
/// the stream.
#[derive(Debug)]
pub(crate) struct CursorImage {
	/// Derived from the contents, never 0.
	pub id: u32,
	pub width: u32,
	pub height: u32,
	pub hotspot: (u32, u32),
	pub rgba: Box<[u8]>,
}

impl CursorImage {
	/// `None` for an empty image or one whose pixels do not match its size.
	pub(crate) fn new(width: u32, height: u32, hotspot: (u32, u32), rgba: Box<[u8]>) -> Option<Self> {
		use std::hash::{DefaultHasher, Hash, Hasher};
		let pixels = usize::try_from(u64::from(width) * u64::from(height)).ok()?;
		if pixels == 0 || rgba.len() != pixels * 4 {
			return None;
		}
		let mut hasher = DefaultHasher::new();
		(width, height, hotspot, &rgba).hash(&mut hasher);
		Some(Self {
			id: (hasher.finish() as u32).max(1),
			width,
			height,
			hotspot: (hotspot.0.min(width - 1), hotspot.1.min(height - 1)),
			rgba,
		})
	}
}

#[derive(Clone, Debug)]
pub(crate) enum CursorShape {
	/// The arrow of the client's own desktop: the application set no image, or
	/// one that cannot be sent.
	Default(Option<Arc<CursorImage>>),
	Image(Arc<CursorImage>),
}

impl PartialEq for CursorShape {
	fn eq(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Default(_), Self::Default(_)) => true,
			(Self::Image(a), Self::Image(b)) => a.id == b.id,
			_ => false,
		}
	}
}

/// Identifies one period of separation. Reports from the preceding peer may
/// still arrive while the compositor processes a new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeparationId(u64);

impl SeparationId {
	pub(crate) fn new() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(1);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// Positions are normalized to `0..=u16::MAX` across the stream's picture.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CursorView {
	pub separation: SeparationId,
	pub shape: CursorShape,
	pub visible: bool,
	/// The hotspot's place.
	pub position: (u16, u16),
	/// Left, top, right and bottom (inclusive) of the area an application
	/// confines a visible pointer to. One point is a pointer locked in place.
	pub clip: Option<[u16; 4]>,
	/// Counts how often an application put the pointer somewhere itself. A
	/// pointer put back on the same spot is news although nothing else changed.
	pub warps: u64,
}

/// The control stream's end of a backend that can separate its pointer.
pub(crate) struct CursorEndpoint {
	/// Start a new separation or return the pointer to video.
	pub separate: calloop::channel::Sender<Option<SeparationId>>,
	/// `None` until the backend separated the pointer.
	pub view: watch::Receiver<Option<CursorView>>,
}

/// A pixel with its color no longer multiplied by its alpha.
pub(crate) fn straight_alpha([red, green, blue, alpha]: [u8; 4]) -> [u8; 4] {
	let straight = |channel: u8| {
		(u16::from(channel) * 255)
			.checked_div(alpha.into())
			.map_or(0, |value| value.min(255) as u8)
	};
	[straight(red), straight(green), straight(blue), alpha]
}

/// Resize an image of four premultiplied channels by averaging the source area
/// of each pixel, which keeps transparent pixels from darkening an edge.
pub(crate) fn resize_premultiplied(pixels: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
	if from == to {
		return pixels.to_vec();
	}
	let area = |at: u32, from: u32, to: u32| {
		let edge = |at: u32| (u64::from(at) * u64::from(from) / u64::from(to)) as u32;
		let first = edge(at);
		first..edge(at + 1).max(first + 1)
	};
	let mut resized = Vec::with_capacity(to.0 as usize * to.1 as usize * 4);
	for row in 0..to.1 {
		for column in 0..to.0 {
			let (mut sum, mut count) = ([0u32; 4], 0);
			for y in area(row, from.1, to.1) {
				for x in area(column, from.0, to.0) {
					let at = (y as usize * from.0 as usize + x as usize) * 4;
					for (sum, channel) in sum.iter_mut().zip(&pixels[at..at + 4]) {
						*sum += u32::from(*channel);
					}
					count += 1;
				}
			}
			resized.extend(sum.map(|sum| ((sum + count / 2) / count) as u8));
		}
	}
	resized
}

/// Downsample a straight-alpha cursor without darkening its transparent edges.
pub(crate) fn shrink_cursor(image: &CursorImage, to: (u32, u32)) -> Vec<u8> {
	let mut pixels = image.rgba.to_vec();
	for [red, green, blue, alpha] in pixels.as_chunks_mut::<4>().0 {
		for channel in [red, green, blue] {
			*channel = ((u16::from(*channel) * u16::from(*alpha) + 127) / 255) as u8;
		}
	}
	let mut shrunk = resize_premultiplied(&pixels, (image.width, image.height), to);
	for pixel in shrunk.as_chunks_mut::<4>().0 {
		*pixel = straight_alpha(*pixel);
	}
	shrunk
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn resizing_averages_and_does_not_darken_edges() {
		// Opaque white beside a transparent pixel: white at half alpha.
		let pixels = [255, 255, 255, 255, 0, 0, 0, 0];
		let half = resize_premultiplied(&pixels, (2, 1), (1, 1));
		assert_eq!(half, [128, 128, 128, 128]);
		assert_eq!(straight_alpha([128; 4]), [255, 255, 255, 128]);
		assert_eq!(straight_alpha([9, 9, 9, 0]), [0; 4]);
		assert_eq!(resize_premultiplied(&pixels, (2, 1), (4, 1)).len(), 16);
		assert_eq!(resize_premultiplied(&pixels, (2, 1), (2, 1)), pixels);
	}

	#[test]
	fn an_image_is_identified_by_its_contents() {
		let image = |value: u8, hotspot| CursorImage::new(2, 1, hotspot, vec![value; 8].into()).unwrap();
		assert_eq!(image(1, (0, 0)).id, image(1, (0, 0)).id);
		assert_ne!(image(1, (0, 0)).id, image(2, (0, 0)).id);
		assert_ne!(image(1, (0, 0)).id, image(1, (1, 0)).id);
		assert_eq!(image(1, (9, 9)).hotspot, (1, 0), "a hotspot stays inside the image");
		assert!(CursorImage::new(0, 1, (0, 0), Box::new([])).is_none());
		assert!(CursorImage::new(2, 2, (0, 0), vec![0; 8].into()).is_none());
	}
}
