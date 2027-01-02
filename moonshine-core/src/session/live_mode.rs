//! A client's request for another size or frame rate during its stream (control message `0x5532`).
//!
//! The control stream reads it and the session manager, which owns the output and the encoder,
//! carries it out ([`super::manager`]).

use std::{fmt, sync::Arc};
use tokio::sync::{mpsc, oneshot, watch};

use super::ids::AuthorizationGeneration;

pub(crate) const DYNAMIC_PARAMETER: u16 = 0x5506;
pub(crate) const RESOLUTION_CHANGED: u16 = 0x5507;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DynamicParameter {
	Resolution(u32, u32),
	FrameRate(u32),
	Bitrate(u32),
}

impl DynamicParameter {
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		let (words, tail) = body.as_chunks::<4>();
		if !tail.is_empty() {
			return None;
		}
		match words {
			[[0, 0, 0, 0], width, height] => {
				let (width, height) = (u32::from_le_bytes(*width), u32::from_le_bytes(*height));
				[width, height]
					.into_iter()
					.all(|side| (256..=8192).contains(&side) && side.is_multiple_of(2))
					.then_some(Self::Resolution(width, height))
			},
			[[1, 0, 0, 0], value] => {
				let fps = f32::from_le_bytes(*value);
				(10.0..=500.0)
					.contains(&fps)
					.then(|| Self::FrameRate(fps.round() as u32))
			},
			[[2, 0, 0, 0], value] => {
				let kbps = u32::from_le_bytes(*value);
				(1..=800_000).contains(&kbps).then(|| Self::Bitrate(kbps * 1000))
			},
			_ => None,
		}
	}
}

/// The receiver belongs to one started ENet peer and is dropped on detach.
#[derive(Clone)]
pub(crate) struct FoundationMode {
	pub size: Option<(u32, u32)>,
	pub fps: Option<u32>,
	pub notices: mpsc::Sender<ResolutionNotice>,
}

impl fmt::Debug for FoundationMode {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("FoundationMode")
			.field("size", &self.size)
			.field("fps", &self.fps)
			.finish_non_exhaustive()
	}
}

impl PartialEq for FoundationMode {
	fn eq(&self, other: &Self) -> bool {
		self.size == other.size && self.fps == other.fps && self.notices.same_channel(&other.notices)
	}
}

#[derive(Debug)]
pub(crate) struct ResolutionNotice {
	pub size: (u32, u32),
	pub sent: Option<oneshot::Sender<()>>,
}

impl ResolutionNotice {
	pub(crate) fn packet(&self) -> [u8; 12] {
		let mut packet = [0; 12];
		packet[..2].copy_from_slice(&RESOLUTION_CHANGED.to_le_bytes());
		packet[2..4].copy_from_slice(&8u16.to_le_bytes());
		packet[4..8].copy_from_slice(&self.size.0.to_le_bytes());
		packet[8..].copy_from_slice(&self.size.1.to_le_bytes());
		packet
	}
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModeChange {
	Full(ModeRequest),
	Foundation(FoundationMode),
}

pub(crate) type ModeRequests = Arc<watch::Sender<NewestRequest>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModeRequest {
	pub width: u32,
	pub height: u32,
	pub fps: u32,
}

impl ModeRequest {
	pub(crate) const MESSAGE_TYPE: u16 = 0x5532;

	/// `None` for a request outside the protocol's limits.
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		let body: &[u8; 12] = body.first_chunk()?;
		let side = |at: usize| {
			let side = u32::from(u16::from_le_bytes([body[at], body[at + 1]]));
			((256..=8192).contains(&side) && side.is_multiple_of(2)).then_some(side)
		};
		let fps_millihz = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
		(body[0] == 1 && (10_000..=500_000).contains(&fps_millihz)).then_some(())?;
		Some(Self {
			width: side(2)?,
			height: side(4)?,
			// Outputs and encoders run at whole rates.
			fps: (fps_millihz + 500) / 1000,
		})
	}
}

/// The newest request of a session's client, with its authorization.
pub(crate) type NewestRequest = Option<(AuthorizationGeneration, ModeChange)>;

#[cfg(test)]
mod tests {
	use super::*;

	fn request(version: u8, width: u16, height: u16, fps_millihz: u32) -> Vec<u8> {
		let mut body = vec![version, 0];
		body.extend(width.to_le_bytes());
		body.extend(height.to_le_bytes());
		body.extend([0, 0]);
		body.extend(fps_millihz.to_le_bytes());
		body
	}

	#[test]
	fn dynamic_parameters_require_exact_little_endian_words() {
		let decode = |words: &[u32]| {
			let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
			DynamicParameter::decode(&bytes)
		};
		assert_eq!(decode(&[0, 1920, 1080]), Some(DynamicParameter::Resolution(1920, 1080)));
		assert_eq!(decode(&[1, 59.94f32.to_bits()]), Some(DynamicParameter::FrameRate(60)));
		assert_eq!(decode(&[2, 800_000]), Some(DynamicParameter::Bitrate(800_000_000)));
		for words in [
			vec![],
			vec![0, 1920],
			vec![0, 1920, 1080, 0],
			vec![0, 1921, 1080],
			vec![0, 1920, 8194],
			vec![1, f32::NAN.to_bits()],
			vec![1, f32::INFINITY.to_bits()],
			vec![1, f32::NEG_INFINITY.to_bits()],
			vec![1, 9.99f32.to_bits()],
			vec![1, 500.1f32.to_bits()],
			vec![1, 60f32.to_bits(), 0],
			vec![2, 0],
			vec![2, (-1i32) as u32],
			vec![2, 800_001],
			vec![9, 203f32.to_bits()],
			vec![3, 0],
		] {
			assert_eq!(decode(&words), None, "{words:?}");
		}
		assert_eq!(DynamicParameter::decode(&[0; 11]), None);
		assert_eq!(DynamicParameter::decode(&[0; 13]), None);
	}

	#[test]
	fn requests_are_checked() {
		let mode = |width, height, fps| Some(ModeRequest { width, height, fps });
		assert_eq!(
			ModeRequest::decode(&request(1, 1920, 1080, 59_940)),
			mode(1920, 1080, 60)
		);
		assert_eq!(
			ModeRequest::decode(&request(1, 256, 8192, 500_000)),
			mode(256, 8192, 500)
		);
		for (version, width, height, fps) in [
			(2, 1920, 1080, 60_000),
			(1, 1921, 1080, 60_000),
			(1, 1920, 254, 60_000),
			(1, 8194, 1080, 60_000),
			(1, 1920, 1080, 9_999),
		] {
			assert_eq!(ModeRequest::decode(&request(version, width, height, fps)), None);
		}
		assert_eq!(ModeRequest::decode(&request(1, 1920, 1080, 60_000)[..11]), None);
	}
}
