//! Codec-independent negotiated video format.
//!
//! Keep every property which affects pixels or the bitstream explicit.  In
//! particular, HDR is not used as a proxy for bit depth and codecs are not used
//! as proxies for chroma sampling.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoCodec {
	#[default]
	H264,
	Hevc,
	Av1,
	PyroWave,
}

/// `x-nv-vqos[0].bitStreamFormat` of PyroWave, as Nightjar and the other
/// record-framed clients send it. Upstream moonlight-common-c now uses 3 for
/// MPEG-2, which Pyroshine never offers (no `MPV` rtpmap in DESCRIBE), so a 3
/// reaching it is PyroWave.
pub const PYROWAVE_BITSTREAM_FORMAT: u32 = 3;

impl TryFrom<u32> for VideoCodec {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::H264),
			1 => Ok(Self::Hevc),
			2 => Ok(Self::Av1),
			// Pyroshine extension, only sent by a client which advertised it; it
			// never impersonates AV1/HEVC.
			PYROWAVE_BITSTREAM_FORMAT => Ok(Self::PyroWave),
			_ => Err(()),
		}
	}
}

impl fmt::Display for VideoCodec {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::H264 => "H.264",
			Self::Hevc => "HEVC",
			Self::Av1 => "AV1",
			Self::PyroWave => "PyroWave",
		})
	}
}

/// Compatibility alias retained for downstream users of the public module.
pub type VideoFormat = VideoCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChromaFormat {
	#[default]
	Yuv420,
	Yuv444,
}

impl TryFrom<u32> for ChromaFormat {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Yuv420),
			1 => Ok(Self::Yuv444),
			_ => Err(()),
		}
	}
}

impl fmt::Display for ChromaFormat {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Yuv420 => "4:2:0",
			Self::Yuv444 => "4:4:4",
		})
	}
}

/// Compatibility alias retained for the GameStream naming used previously.
pub type VideoChromaSampling = ChromaFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitDepth {
	#[default]
	Eight,
	Ten,
}

impl BitDepth {
	pub const fn bits(self) -> u8 {
		match self {
			Self::Eight => 8,
			Self::Ten => 10,
		}
	}
}

impl TryFrom<u32> for BitDepth {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			8 => Ok(Self::Eight),
			10 => Ok(Self::Ten),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransferFunction {
	/// IEC 61966-2-1 sRGB: SDR desktop and game framebuffers, converted to
	/// YCbCr without a transfer change and signaled as such (H.273 code 13).
	#[default]
	Srgb,
	/// BT.709 OETF used by Foundation PyroWave SDR.
	Bt709,
	Pq,
	Hlg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorPrimaries {
	#[default]
	Bt709,
	Bt2020,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatrixCoefficients {
	#[default]
	Bt709,
	/// Rec. ITU-R BT.601 (Kr 0.299, Kb 0.114). SDR only, for a client that
	/// asks for it; H.273 code 6.
	Bt601,
	Bt2020Ncl,
}

impl MatrixCoefficients {
	/// The name shown to the operator.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Bt709 => "BT.709",
			Self::Bt601 => "BT.601",
			Self::Bt2020Ncl => "BT.2020 NCL",
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorRange {
	#[default]
	Limited,
	Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoDynamicRange {
	#[default]
	Sdr,
	Hdr,
	Hlg,
}

impl TryFrom<u32> for VideoDynamicRange {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Sdr),
			1 => Ok(Self::Hdr),
			2 => Ok(Self::Hlg),
			_ => Err(()),
		}
	}
}

/// The complete, immutable format selected for a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NegotiatedVideoFormat {
	pub codec: VideoCodec,
	pub chroma: ChromaFormat,
	pub bit_depth: BitDepth,
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	/// The stream's matrix: of every frame of an SDR stream, and of the HDR
	/// frames of an HDR one.
	pub matrix: MatrixCoefficients,
	/// The matrix of SDR frames: [`Self::matrix`] in an SDR stream, and what
	/// an HDR stream of a conventional codec encodes SDR content with.
	pub sdr_matrix: MatrixCoefficients,
	pub range: ColorRange,
	pub hdr: bool,
}

impl NegotiatedVideoFormat {
	pub const fn sdr(codec: VideoCodec, chroma: ChromaFormat, bit_depth: BitDepth, range: ColorRange) -> Self {
		Self {
			codec,
			chroma,
			bit_depth,
			primaries: ColorPrimaries::Bt709,
			transfer: TransferFunction::Srgb,
			matrix: MatrixCoefficients::Bt709,
			sdr_matrix: MatrixCoefficients::Bt709,
			range,
			hdr: false,
		}
	}

	pub const fn hdr10(codec: VideoCodec, chroma: ChromaFormat, range: ColorRange) -> Self {
		Self {
			codec,
			chroma,
			bit_depth: BitDepth::Ten,
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Pq,
			matrix: MatrixCoefficients::Bt2020Ncl,
			sdr_matrix: MatrixCoefficients::Bt709,
			range,
			hdr: true,
		}
	}

	/// This format with its SDR frames in BT.601 instead of BT.709: the whole
	/// of an SDR stream, and the SDR content of an HDR one. HDR frames keep
	/// BT.2020.
	pub const fn with_bt601_sdr(mut self) -> Self {
		self.sdr_matrix = MatrixCoefficients::Bt601;
		if !self.hdr {
			self.matrix = MatrixCoefficients::Bt601;
		}
		self
	}

	pub const fn hlg(codec: VideoCodec, chroma: ChromaFormat, range: ColorRange) -> Self {
		Self {
			transfer: TransferFunction::Hlg,
			..Self::hdr10(codec, chroma, range)
		}
	}

	pub const fn dynamic_range(self) -> VideoDynamicRange {
		if matches!(self.transfer, TransferFunction::Hlg) {
			VideoDynamicRange::Hlg
		} else if self.hdr {
			VideoDynamicRange::Hdr
		} else {
			VideoDynamicRange::Sdr
		}
	}

	/// Reject internally contradictory formats before GPU initialization.
	pub fn validate(self) -> Result<(), &'static str> {
		if self.hdr
			&& (self.bit_depth != BitDepth::Ten
				|| self.primaries != ColorPrimaries::Bt2020
				|| !matches!(self.transfer, TransferFunction::Pq | TransferFunction::Hlg)
				|| self.matrix != MatrixCoefficients::Bt2020Ncl)
		{
			return Err("HDR requires 10-bit BT.2020 primaries, PQ or HLG transfer, and BT.2020 NCL matrix");
		}
		if !self.hdr && matches!(self.transfer, TransferFunction::Pq | TransferFunction::Hlg) {
			return Err("PQ and HLG transfers must be marked as HDR");
		}
		if self.transfer == TransferFunction::Hlg
			&& !matches!(self.codec, VideoCodec::Hevc | VideoCodec::Av1 | VideoCodec::PyroWave)
		{
			return Err("HLG requires 10-bit HEVC, AV1 or PyroWave");
		}
		if self.transfer == TransferFunction::Bt709
			&& (self.codec != VideoCodec::PyroWave
				|| self.bit_depth != BitDepth::Eight
				|| self.primaries != ColorPrimaries::Bt709
				|| self.matrix != MatrixCoefficients::Bt709)
		{
			return Err("BT.709 output requires Foundation PyroWave SDR8");
		}
		if self.sdr_matrix == MatrixCoefficients::Bt2020Ncl || (!self.hdr && self.matrix != self.sdr_matrix) {
			return Err("SDR frames need the stream's BT.709 or BT.601 matrix");
		}
		// The PyroWave sequence header has one bit for the matrix: BT.709 or BT.2020.
		if self.codec == VideoCodec::PyroWave && self.sdr_matrix != MatrixCoefficients::Bt709 {
			return Err("PyroWave encodes SDR with the BT.709 matrix only");
		}
		Ok(())
	}
}

impl Default for NegotiatedVideoFormat {
	fn default() -> Self {
		Self::sdr(
			VideoCodec::H264,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pyrowave_is_bitstream_format_3_and_nothing_else_is_offered() {
		assert_eq!(VideoCodec::try_from(3), Ok(VideoCodec::PyroWave));
		// H.263+ (Sunshine's 4), anything upstream may assign, and the values
		// formats other forks used (16, 100) are not PyroWave.
		for unassigned in (4..=101).chain([255]) {
			assert_eq!(VideoCodec::try_from(unassigned), Err(()), "{unassigned}");
		}
	}

	#[test]
	fn codec_and_format_are_independent() {
		for codec in [
			VideoCodec::H264,
			VideoCodec::Hevc,
			VideoCodec::Av1,
			VideoCodec::PyroWave,
		] {
			for chroma in [ChromaFormat::Yuv420, ChromaFormat::Yuv444] {
				assert!(
					NegotiatedVideoFormat::sdr(codec, chroma, BitDepth::Eight, ColorRange::Limited)
						.validate()
						.is_ok()
				);
				assert!(
					NegotiatedVideoFormat::hdr10(codec, chroma, ColorRange::Limited)
						.validate()
						.is_ok()
				);
			}
		}
	}

	#[test]
	fn contradictory_hdr_is_rejected() {
		let mut mode = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, ChromaFormat::Yuv444, ColorRange::Full);
		mode.bit_depth = BitDepth::Eight;
		assert!(mode.validate().is_err());
	}

	#[test]
	fn bt601_is_the_matrix_of_sdr_frames_only() {
		use MatrixCoefficients::{Bt601, Bt709, Bt2020Ncl};
		let sdr = NegotiatedVideoFormat::sdr(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten, ColorRange::Full);
		assert_eq!((sdr.matrix, sdr.sdr_matrix), (Bt709, Bt709));
		let sdr = sdr.with_bt601_sdr();
		assert_eq!((sdr.matrix, sdr.sdr_matrix), (Bt601, Bt601));
		assert_eq!(sdr.validate(), Ok(()));

		// An HDR stream keeps BT.2020 for its HDR frames.
		let hdr = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, ChromaFormat::Yuv420, ColorRange::Limited);
		assert_eq!((hdr.matrix, hdr.sdr_matrix), (Bt2020Ncl, Bt709));
		let hdr = hdr.with_bt601_sdr();
		assert_eq!((hdr.matrix, hdr.sdr_matrix), (Bt2020Ncl, Bt601));
		assert_eq!(hdr.validate(), Ok(()));

		let mut mixed = sdr;
		mixed.matrix = Bt709;
		assert!(mixed.validate().is_err(), "an SDR stream has one matrix");
		let wide = NegotiatedVideoFormat {
			matrix: Bt2020Ncl,
			..Default::default()
		};
		assert!(wide.validate().is_err(), "BT.2020 is not an SDR matrix here");
		for pyrowave in [
			NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Full,
			),
			NegotiatedVideoFormat::hdr10(VideoCodec::PyroWave, ChromaFormat::Yuv420, ColorRange::Full),
		] {
			assert_eq!(pyrowave.validate(), Ok(()));
			assert!(pyrowave.with_bt601_sdr().validate().is_err(), "PyroWave has no BT.601");
		}
	}
}
