//! Moonlight Qt V+ cursor mode and image updates (Sunshine feature 0x40).

use super::overlay::Message;
use crate::session::capture::cursor::{CursorImage, CursorShape, CursorView, shrink_cursor};

pub(crate) const FEATURE: u8 = 0x40;
pub(super) const MESSAGE_TYPE: u16 = 0x5509;
const VERSION: u8 = 1;
const HEADER: u16 = 28;
const SHAPE: u8 = 1;
const VISIBLE: u8 = 2;
const MAX_EDGE: u32 = 256;
// Keep each chunk inside both 16-bit control lengths, including encryption overhead.
const CHUNK: usize = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
	Video,
	Local,
}

impl Mode {
	pub(super) fn decode(body: &[u8]) -> Option<Self> {
		match body {
			[VERSION, 0, 0, 0] => Some(Self::Video),
			[VERSION, 1, 0, 0] => Some(Self::Local),
			_ => None,
		}
	}
}

/// Qt installs only one image. Hiding keeps that image, but replacing it
/// evicts it, so an A → B → A sequence must send A's pixels twice.
#[derive(Default)]
pub(super) struct Pointer {
	installed: Option<u32>,
	visible: Option<bool>,
}

impl Pointer {
	pub(super) fn update(&mut self, view: &CursorView) -> Vec<Message> {
		let image = match &view.shape {
			CursorShape::Image(image) => Some(image),
			CursorShape::Default(image) => image.as_ref(),
		};
		let visible = view.visible && image.is_some();
		if let Some(image) = image.filter(|image| visible && self.installed != Some(image.id)) {
			self.installed = Some(image.id);
			self.visible = Some(true);
			return image_messages(image);
		}
		if self.visible.replace(visible) != Some(visible) {
			return vec![visibility(self.installed.unwrap_or_default(), visible)];
		}
		Vec::new()
	}
}

pub(super) fn hidden() -> Message {
	visibility(0, false)
}

fn visibility(id: u32, visible: bool) -> Message {
	message(id, visible, None)
}

struct Chunk<'a> {
	size: [u16; 2],
	hotspot: [u16; 2],
	total: u32,
	offset: u32,
	pixels: &'a [u8],
}

fn message(id: u32, visible: bool, chunk: Option<Chunk<'_>>) -> Message {
	let flags = if visible { VISIBLE } else { 0 } | if chunk.is_some() { SHAPE } else { 0 };
	let chunk = chunk.unwrap_or(Chunk {
		size: [0; 2],
		hotspot: [0; 2],
		total: 0,
		offset: 0,
		pixels: &[],
	});
	let mut body = Vec::with_capacity(usize::from(HEADER) + chunk.pixels.len());
	body.extend([VERSION, flags]);
	body.extend(HEADER.to_le_bytes());
	body.extend(id.to_le_bytes());
	for value in chunk.size.into_iter().chain(chunk.hotspot) {
		body.extend(value.to_le_bytes());
	}
	body.extend(chunk.total.to_le_bytes());
	body.extend(chunk.offset.to_le_bytes());
	body.extend((chunk.pixels.len() as u16).to_le_bytes());
	body.extend([0; 2]);
	// SDL uses straight-alpha BGRA8888.
	for &[red, green, blue, alpha] in chunk.pixels.as_chunks::<4>().0 {
		body.extend([blue, green, red, alpha]);
	}
	Message {
		message_type: MESSAGE_TYPE,
		body,
	}
}

fn image_messages(image: &CursorImage) -> Vec<Message> {
	let edge = image.width.max(image.height);
	let fit = |length| ((u64::from(length) * u64::from(edge.min(MAX_EDGE))) / u64::from(edge)).max(1) as u32;
	let (width, height) = (fit(image.width), fit(image.height));
	let scaled;
	let pixels = if (width, height) == (image.width, image.height) {
		&image.rgba
	} else {
		scaled = shrink_cursor(image, (width, height));
		&scaled[..]
	};
	let hotspot = |at, original, size| (u64::from(at) * u64::from(size) / u64::from(original)) as u16;
	pixels
		.chunks(CHUNK)
		.enumerate()
		.map(|(index, chunk)| {
			message(
				image.id,
				true,
				Some(Chunk {
					size: [width as u16, height as u16],
					hotspot: [
						hotspot(image.hotspot.0, image.width, width),
						hotspot(image.hotspot.1, image.height, height),
					],
					total: pixels.len() as u32,
					offset: (index * CHUNK) as u32,
					pixels: chunk,
				}),
			)
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	#[test]
	fn mode_requests_accept_only_the_versioned_four_byte_layout() {
		assert_eq!(Mode::decode(&[1, 0, 0, 0]), Some(Mode::Video));
		assert_eq!(Mode::decode(&[1, 1, 0, 0]), Some(Mode::Local));
		for invalid in [
			&[2, 1, 0, 0][..],
			&[1, 2, 0, 0],
			&[1, 1],
			&[1, 1, 1, 0],
			&[1, 1, 0, 0, 0],
		] {
			assert_eq!(Mode::decode(invalid), None);
		}
	}

	#[test]
	fn shape_chunks_preserve_bgra_and_rescale_the_hotspot() {
		let image = CursorImage::new(512, 400, (171, 399), [200, 80, 20, 128].repeat(512 * 400).into()).unwrap();
		let packets = image_messages(&image);
		assert_eq!(packets.len(), 4);
		let total = 256 * 200 * 4;
		let mut reassembled = Vec::new();
		for packet in packets {
			let body = &packet.body;
			assert_eq!(packet.message_type, 0x5509);
			assert_eq!(&body[..4], &[1, 3, 28, 0]);
			assert_eq!(body[4..8], image.id.to_le_bytes());
			assert_eq!(&body[8..16], &[0, 1, 200, 0, 85, 0, 199, 0]);
			assert_eq!(body[16..20], (total as u32).to_le_bytes());
			assert_eq!(body[20..24], (reassembled.len() as u32).to_le_bytes());
			assert_eq!(body[24..26], ((body.len() - 28) as u16).to_le_bytes());
			reassembled.extend_from_slice(&body[28..]);
		}
		assert_eq!(reassembled.len(), total);
		assert!(
			reassembled
				.as_chunks::<4>()
				.0
				.iter()
				.all(|pixel| *pixel == [19, 79, 199, 128])
		);
	}

	#[test]
	fn the_installed_shape_survives_hide_but_is_evicted_on_replacement() {
		let image = |value| Arc::new(CursorImage::new(1, 1, (0, 0), vec![value, 0, 0, 255].into()).unwrap());
		let original = CursorShape::Image(image(1));
		let mut view = CursorView {
			separation: crate::session::capture::cursor::SeparationId::new(),
			shape: original.clone(),
			visible: true,
			position: (0, 0),
			clip: None,
			warps: 0,
		};
		let mut pointer = Pointer::default();
		let original_packets = pointer.update(&view);
		assert_eq!(original_packets[0].body[1], 3);
		view.position = (20, 40);
		assert!(pointer.update(&view).is_empty());
		view.visible = false;
		assert_eq!(pointer.update(&view)[0].body[1], 0);
		view.visible = true;
		assert_eq!(pointer.update(&view)[0].body[1], 2);
		view.shape = CursorShape::Default(Some(image(2)));
		assert_eq!(pointer.update(&view)[0].body[1], 3);
		view.shape = original;
		assert_eq!(pointer.update(&view), original_packets);
		assert_eq!(Pointer::default().update(&view), original_packets);
	}
}
