//! Nightjar's version 1 full-chroma layout carried in a 4:2:0 picture.

use super::{BitDepth, ChromaFormat, NegotiatedVideoFormat, VideoCodec, VideoStreamContext};

pub(crate) const VERSION: &str = "1";
pub(crate) const VERSION_ATTRIBUTE: &str = "x-rl-video.packed444Version";
pub(crate) const MODES_ATTRIBUTE: &str = "x-rl-video.packed444Modes";
pub(crate) const REQUEST_ATTRIBUTE: &str = "x-rl-video[0].chromaPacking";

pub(crate) const HDR10_PLUS_DESCRIBE_ATTRIBUTE: &str = "x-rl-video.packed444Hdr10Plus";
pub(crate) const HDR10_PLUS_ANNOUNCE_ATTRIBUTE: &str = "x-rl-video[0].packed444Hdr10Plus";

pub(crate) fn hdr10_plus_base(format: NegotiatedVideoFormat) -> bool {
	format.codec == VideoCodec::Hevc
		&& format.chroma == ChromaFormat::Yuv420
		&& VideoStreamContext::hdr10_plus_base(format)
}

/// Standard 4:2:0 carrier profiles and their bit positions in Nightjar's mask.
pub(crate) const PROFILES: [(VideoCodec, BitDepth, u32); 4] = [
	(VideoCodec::Hevc, BitDepth::Eight, crate::healthcheck::CODEC_HEVC),
	(VideoCodec::Hevc, BitDepth::Ten, crate::healthcheck::CODEC_HEVC_MAIN10),
	(VideoCodec::Av1, BitDepth::Eight, crate::healthcheck::CODEC_AV1_MAIN8),
	(VideoCodec::Av1, BitDepth::Ten, crate::healthcheck::CODEC_AV1_MAIN10),
];

pub(crate) fn mode_index(codec: VideoCodec, depth: BitDepth) -> Option<usize> {
	PROFILES.iter().position(|&(c, d, _)| (c, d) == (codec, depth))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodedLimits {
	pub min: (u32, u32),
	pub max: (u32, u32),
}

/// Coded dimensions reported by NVENC after the carrier and GPU packing
/// probes have passed. An absent entry never gets advertised.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProbedModes(pub(crate) [Option<CodedLimits>; PROFILES.len()]);

impl ProbedModes {
	pub(crate) fn offers_hevc_main10(self, codecs: u32) -> bool {
		codecs & crate::healthcheck::CODEC_HEVC_MAIN10 != 0
			&& mode_index(VideoCodec::Hevc, BitDepth::Ten).is_some_and(|i| self.0[i].is_some())
	}

	pub(crate) fn mask(self, codecs: u32) -> u8 {
		PROFILES
			.iter()
			.zip(self.0)
			.enumerate()
			.fold(0, |mask, (i, ((_, _, profile), limit))| {
				if limit.is_some() && codecs & profile != 0 {
					mask | (1 << i)
				} else {
					mask
				}
			})
	}

	pub(crate) fn permits(self, codec: VideoCodec, depth: BitDepth, width: u32, height: u32) -> bool {
		mode_index(codec, depth)
			.and_then(|i| self.0[i])
			.zip(coded_extent(width, height))
			.is_some_and(|(limits, (w, h))| {
				(limits.min.0..=limits.max.0).contains(&w) && (limits.min.1..=limits.max.1).contains(&h)
			})
	}
}

/// The transport pads the displayed picture before doubling its height.
pub(crate) fn coded_extent(width: u32, height: u32) -> Option<(u32, u32)> {
	if !(1..=16_384).contains(&width) || !(1..=8_192).contains(&height) {
		return None;
	}
	Some((width.next_multiple_of(64), height.next_multiple_of(8) * 2))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn packed_extent_uses_protocol_padding() {
		assert_eq!(coded_extent(1920, 1080), Some((1920, 2160)));
		assert_eq!(coded_extent(1281, 721), Some((1344, 1456)));
		assert_eq!(coded_extent(16_384, 8_192), Some((16_384, 16_384)));
		assert_eq!(coded_extent(0, 720), None);
		assert_eq!(coded_extent(1920, 8_193), None);
	}
}
