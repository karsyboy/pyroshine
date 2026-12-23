//! The pointer for a client that draws it itself: Nightjar's cursor shape
//! extension, version 3 (its `docs/protocol/cursor-shape.md` is the reference).
//!
//! A client asks with `0x5540`. While it does, frames carry no pointer and the
//! host sends its look (`0x5541`, reliable) and, when asked, its place
//! (`0x5542`): either the bare position (version 1), or the whole state with
//! visibility and confinement (version 2), by which Nightjar's automatic mouse
//! mode switches between absolute and relative input. Images go once; the
//! client keeps the last 32.
//!
//! Based on Moonshine's `nightjar` branch (c51a0ed4, 2630fb03).

use std::collections::VecDeque;

use super::overlay::Message;
use crate::session::capture::cursor::{CursorImage, CursorShape, CursorView, resize_premultiplied, straight_alpha};

pub(crate) const REQUEST: u16 = 0x5540;
pub(crate) const SHAPE: u16 = 0x5541;
pub(crate) const POSITION: u16 = 0x5542;
/// `CursorShapeVersion` in `/serverinfo`.
pub(crate) const VERSION: u8 = 3;

/// The largest image edge any client takes, and the largest a client of the
/// extension's first version does.
const MAX_EDGE: u16 = 127;
const VERSION_1_EDGE: u16 = 96;
/// The largest original extent an image message may name.
const MAX_ORIGINAL_EDGE: u32 = 1024;
/// Images the client keeps.
const CACHED: usize = 32;

const HIDE: u8 = 0;
const DEFAULT: u8 = 1;
const SHOW: u8 = 2;
const IMAGE: u8 = 3;

const VISIBLE: u8 = 1;
const CLIPPED: u8 = 2;

/// What the client wants to know about the pointer's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
	Untold,
	Position,
	State,
}

/// `0x5540`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorRequest {
	Draw { max_edge: u16, place: Place },
	Stop,
}

impl CursorRequest {
	/// Version (1 or 2), enabled (0 or 1), the largest image edge (u16) and,
	/// from version 2, flags: bit 0 for positions, with bit 1 for the state.
	pub(super) fn decode(body: &[u8]) -> Option<Self> {
		let [version, enabled, low, high, ref rest @ ..] = *body else {
			return None;
		};
		let flags = match version {
			1 => 0,
			2 => *rest.first()?,
			_ => return None,
		};
		let max_edge = u16::from_le_bytes([low, high]);
		match enabled {
			0 => Some(Self::Stop),
			1 if (1..=MAX_EDGE).contains(&max_edge) => Some(Self::Draw {
				max_edge,
				place: match flags & 3 {
					1 => Place::Position,
					3 => Place::State,
					_ => Place::Untold,
				},
			}),
			_ => None,
		}
	}
}

/// How a message must reach the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Delivery {
	Reliable,
	/// A newer one follows, so a lost one is not missed.
	Unreliable,
}

/// The pointer as one client has it, from its request on.
pub(super) struct ClientPointer {
	max_edge: u16,
	place: Place,
	/// Ids of the images the client has, the most recently shown last.
	cached: VecDeque<u32>,
	/// What the client shows now: `None` for a hidden pointer.
	shown: Option<Option<CursorShape>>,
	last: Option<LastPlace>,
}

/// The place last sent.
#[derive(Clone, Copy, PartialEq)]
struct LastPlace {
	position: (u16, u16),
	visible: bool,
	clip: Option<[u16; 4]>,
	warps: u64,
}

impl ClientPointer {
	pub(super) fn new(max_edge: u16, place: Place) -> Self {
		Self {
			max_edge,
			place,
			cached: VecDeque::with_capacity(CACHED),
			shown: None,
			last: None,
		}
	}

	/// The messages that bring the client up to `view`. `sequence` counts every
	/// `0x5542` of the stream, across requests.
	pub(super) fn update(&mut self, view: &CursorView, sequence: &mut u32) -> Vec<(Message, Delivery)> {
		let mut messages = Vec::new();
		let shown = view.visible.then(|| view.shape.clone());
		if self.shown.as_ref() != Some(&shown) {
			messages.push((self.shape(shown.as_ref()), Delivery::Reliable));
			self.shown = Some(shown);
		}
		self.place(view, sequence, &mut messages);
		messages
	}

	fn shape(&mut self, shape: Option<&CursorShape>) -> Message {
		let bare = |kind, id| Message {
			message_type: SHAPE,
			body: shape_header(1, kind, id).to_vec(),
		};
		let image = match shape {
			None => return bare(HIDE, 0),
			Some(CursorShape::Default) => return bare(DEFAULT, 0),
			Some(CursorShape::Image(image)) => image,
		};
		let known = self.cached.iter().position(|id| *id == image.id);
		if let Some(at) = known {
			self.cached.remove(at);
		} else if self.cached.len() == CACHED {
			self.cached.pop_front();
		}
		self.cached.push_back(image.id);
		match known {
			Some(_) => bare(SHOW, image.id),
			None => Message {
				message_type: SHAPE,
				body: encode_image(image, self.max_edge),
			},
		}
	}

	fn place(&mut self, view: &CursorView, sequence: &mut u32, messages: &mut Vec<(Message, Delivery)>) {
		let place = LastPlace {
			position: view.position,
			visible: view.visible,
			clip: view.clip,
			warps: view.warps,
		};
		if self.place == Place::Untold || self.last == Some(place) {
			return;
		}
		// A client that misses this would take the mouse wrongly, so it also
		// goes reliably. The unreliable copy does not wait behind an image.
		let decisive = self
			.last
			.is_none_or(|last| (last.visible, last.clip) != (place.visible, place.clip));
		self.last = Some(place);
		*sequence = sequence.wrapping_add(1);
		let state = self.place == Place::State;
		let mut body = Vec::with_capacity(20);
		let mut flags = if place.visible { VISIBLE } else { 0 };
		if state && place.clip.is_some() {
			flags |= CLIPPED;
		}
		body.extend([if state { 2 } else { 1 }, flags]);
		body.extend(place.position.0.to_le_bytes());
		body.extend(place.position.1.to_le_bytes());
		body.extend([0, 0]);
		body.extend(sequence.to_le_bytes());
		if state {
			body.extend(place.clip.unwrap_or_default().into_iter().flat_map(u16::to_le_bytes));
		}
		let message = |body| Message {
			message_type: POSITION,
			body,
		};
		if state && decisive {
			messages.push((message(body.clone()), Delivery::Unreliable));
			messages.push((message(body), Delivery::Reliable));
		} else {
			messages.push((message(body), Delivery::Unreliable));
		}
	}
}

/// Version, kind, two reserved bytes and the id.
fn shape_header(version: u8, kind: u8, id: u32) -> [u8; 8] {
	let id = id.to_le_bytes();
	[version, kind, 0, 0, id[0], id[1], id[2], id[3]]
}

/// An image, shrunk to `max_edge` when it is larger. Version 2 tells a client
/// that takes the larger edge how large the image really is.
fn encode_image(image: &CursorImage, max_edge: u16) -> Vec<u8> {
	let longest = image.width.max(image.height);
	let edge = u32::from(max_edge);
	let shrunk = longest > edge;
	let fit = |length: u32| {
		if shrunk {
			(length * edge / longest).max(1)
		} else {
			length
		}
	};
	let (width, height) = (fit(image.width), fit(image.height));
	let hotspot = (
		(image.hotspot.0 * width / image.width).min(width - 1),
		(image.hotspot.1 * height / image.height).min(height - 1),
	);
	let original = shrunk && max_edge > VERSION_1_EDGE && longest <= MAX_ORIGINAL_EDGE;

	let mut body = Vec::with_capacity(24 + (width * height * 4) as usize);
	body.extend(shape_header(if original { 2 } else { 1 }, IMAGE, image.id));
	for value in [width, height, hotspot.0, hotspot.1] {
		body.extend((value as u16).to_le_bytes());
	}
	// RGBA8888, a reserved byte, and the display scale: the image already has
	// the size it has in the picture.
	body.extend([1, 0]);
	body.extend(100u16.to_le_bytes());
	if original {
		body.extend((image.width as u16).to_le_bytes());
		body.extend((image.height as u16).to_le_bytes());
	}
	if shrunk {
		body.extend(shrink(image, (width, height)));
	} else {
		body.extend(&image.rgba);
	}
	body
}

fn shrink(image: &CursorImage, to: (u32, u32)) -> Vec<u8> {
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
	use std::sync::Arc;

	use super::*;

	fn image(side: u32, value: u8) -> CursorShape {
		let rgba = vec![value; (side * side * 4) as usize].into();
		CursorShape::Image(Arc::new(
			CursorImage::new(side, side, (side / 2, side / 2), rgba).unwrap(),
		))
	}

	fn view(shape: CursorShape) -> CursorView {
		CursorView {
			shape,
			visible: true,
			position: (100, 200),
			clip: None,
			warps: 0,
		}
	}

	fn pointer(max_edge: u16, flags: u8) -> ClientPointer {
		let edge = max_edge.to_le_bytes();
		match CursorRequest::decode(&[2, 1, edge[0], edge[1], flags]) {
			Some(CursorRequest::Draw { max_edge, place }) => ClientPointer::new(max_edge, place),
			other => panic!("{other:?}"),
		}
	}

	/// The body of the only message.
	fn only(messages: Vec<(Message, Delivery)>) -> Vec<u8> {
		assert_eq!(messages.len(), 1, "{messages:?}");
		messages.into_iter().next().unwrap().0.body
	}

	fn half(body: &[u8], at: usize) -> u16 {
		u16::from_le_bytes([body[at], body[at + 1]])
	}

	#[test]
	fn requests_parse_as_nightjar_encodes_them() {
		let place = |body: &[u8]| match CursorRequest::decode(body) {
			Some(CursorRequest::Draw { place, .. }) => Some(place),
			_ => None,
		};
		assert_eq!(place(&[1, 1, 96, 0]), Some(Place::Untold));
		assert_eq!(place(&[2, 1, 127, 0, 1]), Some(Place::Position));
		assert_eq!(place(&[2, 1, 127, 0, 3]), Some(Place::State));
		assert_eq!(CursorRequest::decode(&[2, 0, 0, 0, 0]), Some(CursorRequest::Stop));
		for unreadable in [
			&[1, 1, 96][..],
			&[2, 1, 96, 0],
			&[3, 1, 96, 0, 0],
			&[1, 2, 96, 0],
			&[2, 1, 128, 0, 0],
			&[1, 1, 0, 0],
		] {
			assert_eq!(CursorRequest::decode(unreadable), None, "{unreadable:?}");
		}
	}

	#[test]
	fn an_image_goes_once_while_the_client_keeps_it() {
		let (mut pointer, mut sequence) = (pointer(96, 0), 0);
		let mut show = |shape| only(pointer.update(&view(shape), &mut sequence));
		let first = show(image(24, 200));
		assert_eq!((first[0], first[1], first.len()), (1, IMAGE, 20 + 24 * 24 * 4));
		assert_eq!([8, 10, 12, 14].map(|at| half(&first, at)), [24, 24, 12, 12]);
		assert_eq!((first[16], half(&first, 18)), (1, 100));
		assert_eq!(show(CursorShape::Default)[1], DEFAULT);
		let again = show(image(24, 200));
		assert_eq!((again[1], again.len(), &again[4..8]), (SHOW, 8, &first[4..8]));
		for value in 0..CACHED as u8 {
			show(image(4, value));
		}
		assert_eq!(show(image(24, 200))[1], IMAGE, "32 newer ones pushed it out");
	}

	#[test]
	fn a_hidden_pointer_is_hidden_and_comes_back() {
		let (mut pointer, mut sequence) = (pointer(96, 0), 0);
		let shown = view(image(8, 9));
		let hidden = CursorView {
			visible: false,
			..shown.clone()
		};
		assert_eq!(only(pointer.update(&hidden, &mut sequence))[1], HIDE);
		assert!(pointer.update(&hidden, &mut sequence).is_empty());
		assert_eq!(only(pointer.update(&shown, &mut sequence))[1], IMAGE);
		assert_eq!(only(pointer.update(&hidden, &mut sequence))[1], HIDE);
		assert_eq!(only(pointer.update(&shown, &mut sequence))[1], SHOW);
	}

	#[test]
	fn large_images_shrink_to_what_the_client_takes() {
		let mut sequence = 0;
		let small = only(pointer(96, 0).update(&view(image(192, 255)), &mut sequence));
		assert_eq!((small[0], half(&small, 8), half(&small, 12)), (1, 96, 48));
		assert_eq!(small.len(), 20 + 96 * 96 * 4);
		assert!(small[20..].iter().all(|byte| *byte == 255));
		let large = only(pointer(127, 0).update(&view(image(192, 255)), &mut sequence));
		assert_eq!((large[0], half(&large, 8), half(&large, 20)), (2, 127, 192));
		assert_eq!(large.len(), 24 + 127 * 127 * 4);
	}

	#[test]
	fn positions_carry_visibility_only() {
		let (mut pointer, mut sequence) = (pointer(96, 1), 6);
		let mut at = view(CursorShape::Default);
		at.clip = Some([0, 0, 9, 9]);
		let messages = pointer.update(&at, &mut sequence);
		assert_eq!(messages.len(), 2, "the shape, then the position");
		assert_eq!(messages[1].1, Delivery::Unreliable);
		assert_eq!(messages[1].0.body, [1, 1, 100, 0, 200, 0, 0, 0, 7, 0, 0, 0]);
	}

	#[test]
	fn a_state_is_reliable_when_the_client_acts_on_it() {
		let (mut pointer, mut sequence) = (pointer(127, 3), 0);
		let deliveries = |messages: &[(Message, Delivery)]| messages.iter().map(|(_, how)| *how).collect::<Vec<_>>();
		let mut at = view(CursorShape::Default);
		let first = pointer.update(&at, &mut sequence);
		assert_eq!(
			deliveries(&first),
			[Delivery::Reliable, Delivery::Unreliable, Delivery::Reliable]
		);
		assert_eq!(first[1].0, first[2].0, "one state, one sequence number");
		assert_eq!((first[1].0.body.len(), &first[1].0.body[..2]), (20, &[2, VISIBLE][..]));

		at.position = (101, 200);
		let moved = pointer.update(&at, &mut sequence);
		assert_eq!(deliveries(&moved), [Delivery::Unreliable]);
		assert_eq!(moved[0].0.body[8], 2);
		assert!(pointer.update(&at, &mut sequence).is_empty(), "nothing changed");

		// Put back where it already was: the client counts these.
		at.warps += 1;
		assert_eq!(deliveries(&pointer.update(&at, &mut sequence)), [Delivery::Unreliable]);

		at.clip = Some([1, 2, 3, 4]);
		let clipped = pointer.update(&at, &mut sequence);
		assert_eq!(deliveries(&clipped), [Delivery::Unreliable, Delivery::Reliable]);
		assert_eq!(clipped[0].0.body[1], VISIBLE | CLIPPED);
		assert_eq!(clipped[0].0.body[12..], [1, 0, 2, 0, 3, 0, 4, 0]);

		at.visible = false;
		at.clip = None;
		let hidden = pointer.update(&at, &mut sequence);
		assert_eq!(hidden.len(), 3, "HIDE and the state twice");
		assert_eq!(hidden[1].0.body[1], 0);
	}
}
