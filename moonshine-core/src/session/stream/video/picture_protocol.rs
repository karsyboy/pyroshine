//! How a client asks for another kind of picture than the stock ones, with
//! Rubylight's names and values (`rubylight_protocol::hdr`).

use super::format::{NegotiatedVideoFormat, TransferFunction, VideoCodec};
use super::pipeline::PictureModes;

/// The one HDR format a client picked among the offered ones.
pub(crate) const HDR_FORMAT_ATTRIBUTE: &str = "x-rl-video[0].hdrFormat";

/// HDR10, which every HDR stream is unless the client picks another format.
const PQ: u8 = 1;
const HLG: u8 = 2;

/// What one session's streams can carry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PictureOffers {
	/// The HDR formats, as bits; 0 when there is only stock HDR.
	///
	/// The flag that offers HLG for PyroWave (`0x80`) is never set: PyroWave's
	/// scaler and sequence header know sRGB and PQ only.
	pub hdr_formats: u8,
}

impl PictureOffers {
	/// `hdr`: the session's applications can show HDR at all.
	pub fn new(modes: &PictureModes, hdr: bool) -> Self {
		Self {
			hdr_formats: if hdr && modes.hlg { PQ | HLG } else { 0 },
		}
	}

	/// The lines of a DESCRIBE answer, each ending in CRLF.
	pub fn describe_lines(self) -> String {
		let mut lines = String::new();
		if self.hdr_formats != 0 {
			lines += &format!("a=x-rl-video.hdrFormats:{}\r\n", self.hdr_formats);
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange};

	fn hdr10(codec: VideoCodec) -> NegotiatedVideoFormat {
		NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, ColorRange::Limited)
	}

	#[test]
	fn a_host_without_hlg_says_nothing_new() {
		for offers in [
			PictureOffers::new(&PictureModes::default(), true),
			PictureOffers::new(&PictureModes { hlg: true }, false),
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
		let offers = PictureOffers::new(&PictureModes { hlg: true }, true);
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
}
