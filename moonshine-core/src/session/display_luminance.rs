//! How bright the client's HDR display is, so that games map their highlights for the screen that
//! shows them.
//!
//! A client that knows says so at launch and resume ([`DisplayLuminance::from_params`]), and again
//! when its picture moves to another display (control message 0x5531,
//! [`DisplayLuminance::from_message`]). From upstream Moonshine (06155a00, 131b642d).

use std::collections::HashMap;

use crate::session::capture::frame::{HdrMetadata, MasteringDisplay};

/// `HdrCalibrationVersion` in `/serverinfo`.
pub(crate) const VERSION: u8 = 1;
/// The control message of a client whose picture moved to another display.
pub(crate) const MESSAGE_TYPE: u16 = 0x5531;

/// The luminance range of a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayLuminance {
	/// The darkest level, in 0.0001 cd/m² (at most 0.5 cd/m²).
	pub min: u32,
	/// The brightest level in a small window, in cd/m² (200 to 4000).
	pub peak: u32,
	/// The brightest level over the whole picture, in cd/m² (100 to 2000, at most the peak).
	pub full_frame: u32,
}

impl DisplayLuminance {
	/// The largest number a client may send, in cd/m² and in 0.001 cd/m².
	const MAX_SENT: u32 = 10_000;
	/// The length of a message; bytes after these are for later versions.
	const MESSAGE_LENGTH: usize = 16;

	/// Take `rlHdrPeakNits`, `rlHdrMaxFallNits` and `rlHdrMinMillinits` out of a launch or resume
	/// request. `None` without a peak, or when one of them is no plausible number.
	pub(crate) fn from_params(params: &mut HashMap<String, String>) -> Option<Self> {
		let mut take = |name| params.remove(name);
		let (peak, full_frame, min) = (
			take("rlHdrPeakNits"),
			take("rlHdrMaxFallNits"),
			take("rlHdrMinMillinits"),
		);
		let number = |value: String| {
			let value = value.trim();
			value
				.bytes()
				.all(|byte| byte.is_ascii_digit())
				.then(|| value.parse().ok())
				.flatten()
		};
		let optional = |value: Option<String>| match value {
			Some(value) => number(value).map(Some),
			None => Some(None),
		};
		Self::new(number(peak?)?, optional(full_frame)?, optional(min)?)
	}

	/// The display of a 0x5531 message. Little-endian: version u8, flags u8 (bit 0: the display
	/// shows HDR now), reserved u16, peak and full-frame level u32 in 0.01 cd/m² (0: not known),
	/// black level u32 in 0.0001 cd/m². `None` when it says nothing about an HDR display.
	pub(crate) fn from_message(body: &[u8]) -> Option<Self> {
		let body = body.get(..Self::MESSAGE_LENGTH)?;
		let word = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
		let (peak, full_frame, min) = (word(4), word(8), word(12));
		if body[0] != VERSION || body[1] & 1 == 0 || peak < 100 || full_frame > peak || min >= 10_000 {
			return None;
		}
		let full_frame = (full_frame != 0).then(|| full_frame.div_ceil(100));
		Self::new(peak.div_ceil(100), full_frame, Some(min / 10))
	}

	/// The metadata of a picture that was drawn for this display.
	pub(crate) fn hdr_metadata(self) -> HdrMetadata {
		HdrMetadata {
			mastering: Some(MasteringDisplay {
				max_luminance: self.peak * 10_000,
				min_luminance: self.min,
				..MasteringDisplay::HDR10_FALLBACK
			}),
			max_cll: u16::try_from(self.peak).ok(),
			max_fall: u16::try_from(self.full_frame).ok(),
			assumed: true,
		}
	}

	/// From a peak and full-frame level in cd/m² and a black level in 0.001 cd/m², clamped to what
	/// displays have. A missing full-frame level is two fifths of the peak, a missing black level
	/// 0.05 cd/m².
	fn new(peak: u32, full_frame: Option<u32>, min: Option<u32>) -> Option<Self> {
		let sent = 1..=Self::MAX_SENT;
		let min = min.unwrap_or(50);
		if !sent.contains(&peak) || full_frame.is_some_and(|level| !sent.contains(&level)) || min > Self::MAX_SENT {
			return None;
		}
		let peak = peak.clamp(200, 4000);
		Some(Self {
			min: min.min(500) * 10,
			peak,
			full_frame: full_frame.unwrap_or(peak * 2 / 5).clamp(100, peak.min(2000)),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn params(pairs: &[(&str, &str)]) -> Option<DisplayLuminance> {
		let mut params = pairs
			.iter()
			.map(|(name, value)| (name.to_string(), value.to_string()))
			.collect();
		let luminance = DisplayLuminance::from_params(&mut params);
		assert!(params.is_empty(), "taken also when the set is dropped");
		luminance
	}

	fn display(min: u32, peak: u32, full_frame: u32) -> Option<DisplayLuminance> {
		Some(DisplayLuminance { min, peak, full_frame })
	}

	#[test]
	fn a_launch_describes_the_display() {
		let all = [
			("rlHdrPeakNits", "800"),
			("rlHdrMaxFallNits", "300"),
			("rlHdrMinMillinits", "5"),
		];
		assert_eq!(params(&all), display(50, 800, 300));
		assert_eq!(params(&all[..1]), display(500, 800, 320));
		assert_eq!(params(&all[1..]), None);
		// Clamped to what displays have.
		assert_eq!(params(&[("rlHdrPeakNits", "10000")]), display(500, 4000, 1600));
		assert_eq!(params(&[("rlHdrPeakNits", "80")]), display(500, 200, 100));
		for bad in ["", "0", "10001", "-1", "+5", "8e2", "99999999999"] {
			assert_eq!(params(&[("rlHdrPeakNits", bad)]), None, "{bad}");
			assert_eq!(
				params(&[("rlHdrPeakNits", "800"), ("rlHdrMaxFallNits", bad)]),
				None,
				"{bad}"
			);
		}
	}

	#[test]
	fn a_message_describes_the_next_display() {
		let message = |version: u8, flags: u8, values: [u32; 3]| {
			let mut body = vec![version, flags, 0, 0];
			body.extend(values.into_iter().flat_map(u32::to_le_bytes));
			DisplayLuminance::from_message(&body)
		};
		assert_eq!(message(1, 1, [80_000, 32_000, 500]), display(500, 800, 320));
		assert_eq!(message(1, 1, [80_000, 0, 0]), display(0, 800, 320));
		// Another version, no HDR now, nothing known, and values no display has.
		assert_eq!(message(2, 1, [80_000, 32_000, 500]), None);
		assert_eq!(message(1, 0, [80_000, 32_000, 500]), None);
		assert_eq!(message(1, 1, [0, 0, 0]), None);
		assert_eq!(message(1, 1, [99, 0, 0]), None);
		assert_eq!(message(1, 1, [30_000, 32_000, 500]), None);
		assert_eq!(message(1, 1, [80_000, 32_000, 10_000]), None);
		assert_eq!(message(1, 1, [u32::MAX, 0, 0]), None);
		assert_eq!(DisplayLuminance::from_message(&[1, 1, 0, 0, 1]), None);
	}
}
