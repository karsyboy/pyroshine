//! How a client asks for another kind of picture than the stock ones, with
//! Rubylight's names and values (`rubylight_protocol::hdr` and `packed444`).

use super::format::{NegotiatedVideoFormat, TransferFunction, VideoCodec};
use super::pipeline::PictureModes;
use crate::healthcheck::{CODEC_AV1_MAIN8, CODEC_AV1_MAIN10, CODEC_HEVC, CODEC_HEVC_MAIN10, profile_bit};

/// The one HDR format a client picked among the offered ones.
pub(crate) const HDR_FORMAT_ATTRIBUTE: &str = "x-rl-video[0].hdrFormat";

/// HDR10, which every HDR stream is unless the client picks another format.
const PQ: u8 = 1;
const HLG: u8 = 2;

/// Version 1 asks for packed 4:4:4.
pub(crate) const PACKED_444_ATTRIBUTE: &str = "x-rl-video[0].chromaPacking";
const PACKED_444_VERSION: u8 = 1;

/// Rubylight's bit for each profile that can hold packed 4:4:4.
const PACKED_444_MODES: [(u32, u8); 4] = [
	(CODEC_HEVC, 1),
	(CODEC_HEVC_MAIN10, 2),
	(CODEC_AV1_MAIN8, 4),
	(CODEC_AV1_MAIN10, 8),
];

/// Size of the 4:2:0 picture whose samples are a 4:4:4 picture of `width` x `height`:
/// full-resolution color for a client that has no 4:4:4 decoder.
///
/// The luma of its upper half is the picture's. Its chroma plane holds the chroma of
/// the even columns, and the luma of its lower half that of the odd columns: Cb on the
/// left, Cr on the right. The picture is padded with its edges.
pub(crate) fn packed_444_size(width: u32, height: u32) -> (u32, u32) {
	(width.next_multiple_of(64), height.next_multiple_of(8).saturating_mul(2))
}

/// What one session's streams can carry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PictureOffers {
	/// The HDR formats, as bits; 0 when there is only stock HDR.
	///
	/// The flag that offers HLG for PyroWave (`0x80`) is never set: PyroWave's
	/// scaler and sequence header know sRGB and PQ only.
	pub hdr_formats: u8,
	/// The profiles that can hold packed 4:4:4, as bits of [`PACKED_444_MODES`].
	packed_444_modes: u8,
}

impl PictureOffers {
	/// `size`: of the streams, where known; without it packed 4:4:4 is not offered.
	/// `hdr`: the session's applications can show HDR at all.
	pub fn new(modes: &PictureModes, size: Option<(u32, u32)>, hdr: bool) -> Self {
		Self {
			hdr_formats: if hdr && modes.hlg { PQ | HLG } else { 0 },
			packed_444_modes: PACKED_444_MODES
				.into_iter()
				.filter(|&(profile, _)| size.is_some_and(|size| modes.packs_444(profile, size)))
				.fold(0, |modes, (_, mode)| modes | mode),
		}
	}

	/// The lines of a DESCRIBE answer, each ending in CRLF.
	pub fn describe_lines(self) -> String {
		let mut lines = String::new();
		if self.hdr_formats != 0 {
			lines += &format!("a=x-rl-video.hdrFormats:{}\r\n", self.hdr_formats);
		}
		if self.packed_444_modes != 0 {
			lines += &format!(
				"a=x-rl-video.packed444Version:{PACKED_444_VERSION}\r\na=x-rl-video.packed444Modes:{}\r\n",
				self.packed_444_modes
			);
		}
		lines
	}

	/// The elements of `/serverinfo`.
	pub fn serverinfo_fields(self) -> String {
		let mut fields = String::new();
		if self.hdr_formats != 0 {
			fields += &format!("<HdrFormats>{}</HdrFormats>", self.hdr_formats);
		}
		fields
	}

	/// `format` with the HDR format a client asked for. One that is not offered
	/// for this stream leaves it as it is, as a host without the extension does.
	pub fn with_hdr_format(self, format: NegotiatedVideoFormat, requested: Option<u8>) -> NegotiatedVideoFormat {
		let requested = requested.unwrap_or(0);
		if !format.hdr || matches!(requested, 0 | PQ) {
			return format;
		}
		if requested == HLG && self.hdr_formats & HLG != 0 && format.codec != VideoCodec::PyroWave {
			return NegotiatedVideoFormat {
				transfer: TransferFunction::Hlg,
				..format
			};
		}
		tracing::warn!(
			requested,
			codec = %format.codec,
			"The client asked for an HDR format that is not offered; streaming HDR10"
		);
		format
	}
}

/// `format` as the client asked for it with [`PACKED_444_ATTRIBUTE`], for a stream of
/// `size`. The client unpacks what it gets, so a request that cannot be met is refused:
/// the client says so and connects without it. It knows such a refusal by the name of
/// the format in its reason.
pub(crate) fn with_packed_444(
	modes: &PictureModes,
	format: NegotiatedVideoFormat,
	size: (u32, u32),
	requested: Option<&str>,
) -> Result<NegotiatedVideoFormat, &'static str> {
	match requested.map(str::parse) {
		None | Some(Ok(0)) => return Ok(format),
		Some(Ok(PACKED_444_VERSION)) => {},
		Some(_) => return Err("this version of packed 4:4:4 is not offered"),
	}
	let packed = NegotiatedVideoFormat {
		packed_444: true,
		..format
	};
	let profile = profile_bit(format).filter(|bit| modes.packed_444.iter().any(|packed| packed.bit == *bit));
	match profile {
		Some(profile) if packed.validate().is_ok() => {
			if modes.packs_444(profile, size) {
				Ok(packed)
			} else {
				Err("packed 4:4:4 is too large for this GPU at this resolution")
			}
		},
		_ => Err("packed 4:4:4 is not offered for this stream"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::{BitDepth, ChromaFormat, CodedLimit, ColorRange, PackedProfile};

	const SIZE: (u32, u32) = (1920, 1080);

	fn hlg_modes() -> PictureModes {
		PictureModes {
			hlg: true,
			..Default::default()
		}
	}

	fn hdr10(codec: VideoCodec) -> NegotiatedVideoFormat {
		NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, ColorRange::Limited)
	}

	#[test]
	fn a_host_without_hlg_says_nothing_new() {
		for offers in [
			PictureOffers::new(&PictureModes::default(), Some(SIZE), true),
			PictureOffers::new(&hlg_modes(), None, false),
		] {
			assert_eq!(offers.describe_lines(), "");
			assert_eq!(offers.serverinfo_fields(), "");
			assert_eq!(
				offers.with_hdr_format(hdr10(VideoCodec::Hevc), Some(2)),
				hdr10(VideoCodec::Hevc)
			);
		}
	}

	#[test]
	fn hlg_is_offered_and_taken_for_hdr_video_codecs() {
		let offers = PictureOffers::new(&hlg_modes(), None, true);
		assert_eq!(offers.describe_lines(), "a=x-rl-video.hdrFormats:3\r\n");
		assert_eq!(offers.serverinfo_fields(), "<HdrFormats>3</HdrFormats>");
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			let hlg = NegotiatedVideoFormat::hlg(codec, ChromaFormat::Yuv420, ColorRange::Limited);
			assert_eq!(offers.with_hdr_format(hdr10(codec), Some(2)), hlg);
			// Stock HDR, and what is not offered: Dolby Vision, two formats, an offer flag.
			for other in [None, Some(0), Some(1), Some(3), Some(4), Some(8), Some(16), Some(0x80)] {
				assert_eq!(offers.with_hdr_format(hdr10(codec), other), hdr10(codec), "{other:?}");
			}
		}
		let pyrowave = hdr10(VideoCodec::PyroWave);
		assert_eq!(offers.with_hdr_format(pyrowave, Some(2)), pyrowave);
		let sdr = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Ten,
			ColorRange::Limited,
		);
		assert_eq!(offers.with_hdr_format(sdr, Some(2)), sdr);
	}

	/// The layout as Nightjar unpacks it (`packed444::Geometry`).
	#[test]
	fn packed_pictures_are_padded_and_twice_as_high() {
		for (size, packed) in [
			((2560, 1440), (2560, 2880)),
			((1920, 1080), (1920, 2160)),
			((66, 66), (128, 144)),
			((1, 1), (64, 16)),
		] {
			assert_eq!(packed_444_size(size.0, size.1), packed);
		}
	}

	#[test]
	fn packed_444_is_offered_and_taken_where_the_encoder_is_large_enough() {
		let limit = |height| CodedLimit {
			width: 4096,
			height,
			samples: None,
		};
		let modes = PictureModes {
			packed_444: vec![
				PackedProfile {
					bit: CODEC_HEVC,
					limit: limit(4352),
				},
				PackedProfile {
					bit: CODEC_AV1_MAIN10,
					limit: limit(2304),
				},
			],
			..Default::default()
		};
		let lines = |size| PictureOffers::new(&modes, Some(size), true).describe_lines();
		assert_eq!(
			lines(SIZE),
			"a=x-rl-video.packed444Version:1\r\na=x-rl-video.packed444Modes:9\r\n"
		);
		assert!(lines((3840, 2160)).ends_with("packed444Modes:1\r\n"));
		assert_eq!(lines((3840, 2400)), "");

		let hevc = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Full,
		);
		let ask = |format, size, version| with_packed_444(&modes, format, size, version);
		let packed = |format| NegotiatedVideoFormat {
			packed_444: true,
			..format
		};
		assert_eq!(ask(hevc, SIZE, Some("1")), Ok(packed(hevc)));
		assert_eq!(
			ask(hdr10(VideoCodec::Av1), SIZE, Some("1")),
			Ok(packed(hdr10(VideoCodec::Av1)))
		);
		// Clients that do not ask get what they always got.
		assert_eq!(ask(hevc, SIZE, None), Ok(hevc));
		assert_eq!(ask(hevc, SIZE, Some("0")), Ok(hevc));
		let yuv444 = NegotiatedVideoFormat {
			chroma: ChromaFormat::Yuv444,
			..hevc
		};
		for (format, size, version) in [
			(hevc, (3840, 2400), "1"),
			(hevc, SIZE, "2"),
			(hevc, SIZE, "x"),
			(yuv444, SIZE, "1"),
			// No 10-bit HEVC in this table, and what cannot be packed.
			(hdr10(VideoCodec::Hevc), SIZE, "1"),
			(
				NegotiatedVideoFormat::hlg(VideoCodec::Av1, ChromaFormat::Yuv420, ColorRange::Full),
				SIZE,
				"1",
			),
			(hdr10(VideoCodec::PyroWave), SIZE, "1"),
		] {
			let refused = ask(format, size, Some(version)).unwrap_err();
			assert!(refused.contains("packed"), "{refused}");
		}
	}
}
