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
	Pq,
	/// ARIB STD-B67, for a client that asks for it instead of PQ.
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
	Bt2020Ncl,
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
}

impl TryFrom<u32> for VideoDynamicRange {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Sdr),
			1 => Ok(Self::Hdr),
			_ => Err(()),
		}
	}
}

/// What an HDR10 stream tells the client's screen about each picture. The picture itself
/// stays HDR10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DynamicHdr {
	/// SMPTE ST 2094-40.
	Hdr10Plus,
	/// Profile 8.1 in HEVC and 10.1 in AV1, both in limited range.
	DolbyVision,
}

/// The complete, immutable format selected for a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NegotiatedVideoFormat {
	pub codec: VideoCodec,
	pub chroma: ChromaFormat,
	pub bit_depth: BitDepth,
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub matrix: MatrixCoefficients,
	pub range: ColorRange,
	pub hdr: bool,
	/// The 4:2:0 stream carries a 4:4:4 picture as its samples
	/// (`picture_protocol::packed_444_size`).
	pub packed_444: bool,
	/// Measured and sent with every HDR picture; `None` measures nothing.
	pub dynamic_hdr: Option<DynamicHdr>,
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
			range,
			hdr: false,
			packed_444: false,
			dynamic_hdr: None,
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
			range,
			hdr: true,
			packed_444: false,
			dynamic_hdr: None,
		}
	}

	/// HDR with the HLG transfer, which carries no HDR10 metadata.
	pub const fn hlg(codec: VideoCodec, chroma: ChromaFormat, range: ColorRange) -> Self {
		Self {
			transfer: TransferFunction::Hlg,
			..Self::hdr10(codec, chroma, range)
		}
	}

	pub const fn dynamic_range(self) -> VideoDynamicRange {
		if self.hdr {
			VideoDynamicRange::Hdr
		} else {
			VideoDynamicRange::Sdr
		}
	}

	/// Whether SDR pictures of an HDR stream become HDR too. A packed stream does
	/// not say what its samples are, so they cannot change with the picture, and a
	/// Dolby Vision decoder needs its data with every one.
	pub const fn stays_hdr(self) -> bool {
		self.hdr && (self.packed_444 || matches!(self.dynamic_hdr, Some(DynamicHdr::DolbyVision)))
	}

	/// The chroma that the client shows.
	pub fn chroma_label(self) -> String {
		if self.packed_444 {
			"4:4:4 (packed)".into()
		} else {
			self.chroma.to_string()
		}
	}

	/// Reject internally contradictory formats before GPU initialization.
	pub fn validate(self) -> Result<(), &'static str> {
		if self.hdr
			&& (self.bit_depth != BitDepth::Ten
				|| self.primaries != ColorPrimaries::Bt2020
				|| self.transfer == TransferFunction::Srgb
				|| self.matrix != MatrixCoefficients::Bt2020Ncl)
		{
			return Err("HDR requires 10-bit BT.2020 primaries, PQ or HLG transfer, and BT.2020 NCL matrix");
		}
		if !self.hdr && self.transfer != TransferFunction::Srgb {
			return Err("PQ and HLG transfer must be marked as HDR");
		}
		// The color fields of PyroWave's sequence header know sRGB and PQ only.
		if self.codec == VideoCodec::PyroWave && self.transfer == TransferFunction::Hlg {
			return Err("PyroWave cannot signal HLG");
		}
		if self.packed_444
			&& (self.chroma != ChromaFormat::Yuv420
				|| !matches!(self.codec, VideoCodec::Hevc | VideoCodec::Av1)
				|| self.transfer == TransferFunction::Hlg)
		{
			return Err("packed 4:4:4 needs a 4:2:0 HEVC or AV1 stream, SDR or PQ");
		}
		if self.dynamic_hdr.is_some()
			&& (self.transfer != TransferFunction::Pq || !matches!(self.codec, VideoCodec::Hevc | VideoCodec::Av1))
		{
			return Err("HDR10+ and Dolby Vision need an HDR10 stream in HEVC or AV1");
		}
		if self.dynamic_hdr == Some(DynamicHdr::DolbyVision)
			&& (self.chroma != ChromaFormat::Yuv420 || self.range != ColorRange::Limited || self.packed_444)
		{
			return Err("Dolby Vision needs a 4:2:0 stream in limited range");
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
	fn hlg_is_hdr_of_the_video_codecs() {
		let mode = |codec| NegotiatedVideoFormat::hlg(codec, ChromaFormat::Yuv420, ColorRange::Limited);
		assert_eq!(mode(VideoCodec::Hevc).validate(), Ok(()));
		assert_eq!(mode(VideoCodec::Av1).validate(), Ok(()));
		assert!(mode(VideoCodec::PyroWave).validate().is_err());
		let sdr = NegotiatedVideoFormat {
			hdr: false,
			..mode(VideoCodec::Hevc)
		};
		assert!(sdr.validate().is_err());
	}

	#[test]
	fn packed_444_is_a_420_stream_of_hevc_or_av1() {
		let packed = |format| NegotiatedVideoFormat {
			packed_444: true,
			..format
		};
		let sdr = |codec, chroma| NegotiatedVideoFormat::sdr(codec, chroma, BitDepth::Eight, ColorRange::Full);
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			let sdr = packed(sdr(codec, ChromaFormat::Yuv420));
			let hdr = packed(NegotiatedVideoFormat::hdr10(
				codec,
				ChromaFormat::Yuv420,
				ColorRange::Full,
			));
			assert_eq!((sdr.validate(), sdr.stays_hdr()), (Ok(()), false));
			assert_eq!((hdr.validate(), hdr.stays_hdr()), (Ok(()), true));
		}
		for refused in [
			sdr(VideoCodec::H264, ChromaFormat::Yuv420),
			sdr(VideoCodec::PyroWave, ChromaFormat::Yuv420),
			sdr(VideoCodec::Hevc, ChromaFormat::Yuv444),
			NegotiatedVideoFormat::hlg(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Full),
		] {
			assert!(packed(refused).validate().is_err(), "{refused:?}");
		}
	}

	#[test]
	fn dynamic_metadata_belongs_to_hdr10() {
		let with = |kind, format| NegotiatedVideoFormat {
			dynamic_hdr: Some(kind),
			..format
		};
		let hdr10 = |codec, range| NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, range);
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			let plus = with(DynamicHdr::Hdr10Plus, hdr10(codec, ColorRange::Full));
			let vision = with(DynamicHdr::DolbyVision, hdr10(codec, ColorRange::Limited));
			assert_eq!((plus.validate(), plus.stays_hdr()), (Ok(()), false));
			assert_eq!((vision.validate(), vision.stays_hdr()), (Ok(()), true));
		}
		let limited = ColorRange::Limited;
		for refused in [
			with(DynamicHdr::DolbyVision, hdr10(VideoCodec::Hevc, ColorRange::Full)),
			with(DynamicHdr::Hdr10Plus, hdr10(VideoCodec::PyroWave, limited)),
			with(
				DynamicHdr::Hdr10Plus,
				NegotiatedVideoFormat::hlg(VideoCodec::Hevc, ChromaFormat::Yuv420, limited),
			),
			with(
				DynamicHdr::Hdr10Plus,
				NegotiatedVideoFormat::sdr(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten, limited),
			),
		] {
			assert!(refused.validate().is_err(), "{refused:?}");
		}
	}

	#[test]
	fn contradictory_hdr_is_rejected() {
		let mut mode = NegotiatedVideoFormat::hdr10(VideoCodec::Av1, ChromaFormat::Yuv444, ColorRange::Full);
		mode.bit_depth = BitDepth::Eight;
		assert!(mode.validate().is_err());
	}
}
