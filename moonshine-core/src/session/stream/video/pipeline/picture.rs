//! What a GPU's encoders can carry in a stream beyond the stock formats.

use serde::{Deserialize, Serialize};

use crate::session::stream::video::picture_protocol::packed_444_size;

/// Found by the startup probe and kept with the [`EncoderTable`](super::EncoderTable);
/// empty when no probe ran, so that nothing is offered untested.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PictureModes {
	/// HDR can be HLG: a 10-bit encoder exists and the conversion to HLG passed
	/// its self-check.
	pub hlg: bool,
	/// The profiles whose 4:2:0 stream can hold a packed 4:4:4 picture.
	pub packed_444: Vec<PackedProfile>,
	/// The light of a picture is measured right, for HDR10+ and Dolby Vision.
	pub measures_light: bool,
	/// The 10-bit profiles (`healthcheck::CODEC_*` bits) that can be Dolby Vision: SDR
	/// pictures become HDR there, so that conversion passed too.
	pub dolby_vision: Vec<u32>,
}

impl PictureModes {
	/// Whether the encoder of a profile (a `healthcheck::CODEC_*` bit) codes a
	/// picture of `size` as packed 4:4:4.
	pub(crate) fn packs_444(&self, profile: u32, size: (u32, u32)) -> bool {
		self.packed_444
			.iter()
			.any(|packed| packed.bit == profile && packed.limit.fits(packed_444_size(size.0, size.1)))
	}
}

/// A profile that can hold packed 4:4:4. The packed picture is twice as high, which
/// can be more than the encoder codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedProfile {
	/// Its `healthcheck::CODEC_*` bit.
	pub bit: u32,
	pub limit: CodedLimit,
}

/// The largest picture an encoder codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodedLimit {
	pub width: u32,
	pub height: u32,
	/// Samples of the picture, rounded up to blocks of 128, where that is limited too.
	pub samples: Option<u64>,
}

impl CodedLimit {
	fn fits(self, (width, height): (u32, u32)) -> bool {
		let blocks = |side: u32| u64::from(side).next_multiple_of(128);
		width <= self.width
			&& height <= self.height
			&& self
				.samples
				.is_none_or(|samples| blocks(width) * blocks(height) <= samples)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_packed_picture_is_offered_where_its_double_height_fits() {
		let modes = |width, height, samples| PictureModes {
			packed_444: vec![PackedProfile {
				bit: 1,
				limit: CodedLimit { width, height, samples },
			}],
			..Default::default()
		};
		let amd = modes(8192, 4352, None);
		assert!(amd.packs_444(1, (3840, 2160)));
		assert!(!amd.packs_444(1, (3840, 2400)));
		assert!(!amd.packs_444(2, (1280, 720)), "another profile");
		// 1080 rows pad to 2160, 1081 to 2176.
		let level = modes(4096, 2160, None);
		assert!(level.packs_444(1, (1920, 1080)) && !level.packs_444(1, (1920, 1081)));
		// One AV1 tile.
		let tile = modes(4096, 8704, Some(4096 * 2304));
		assert!(tile.packs_444(1, (2560, 1440)) && !tile.packs_444(1, (3840, 2160)));
	}
}
