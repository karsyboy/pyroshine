//! The NVENC codec, profile and buffer format of a video format.

use super::sys::*;
use crate::session::stream::video::pipeline::convert::ConvertFormat;
use crate::session::stream::video::{BitDepth, ChromaFormat, VideoCodec};

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> GUID {
	GUID {
		Data1: data1,
		Data2: data2,
		Data3: data3,
		Data4: data4,
	}
}

// nvEncodeAPI.h 12.1.
const CODEC_H264: GUID = guid(
	0x6bc82762,
	0x4e63,
	0x4ca4,
	[0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);

const CODEC_HEVC: GUID = guid(
	0x790cdc88,
	0x4522,
	0x4d7b,
	[0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);

const CODEC_AV1: GUID = guid(
	0x0a352289,
	0x0aa7,
	0x4759,
	[0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
);

pub(super) const PRESET_P1: GUID = guid(
	0xfc0a8d3e,
	0x45f8,
	0x4cf8,
	[0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);

const H264_HIGH: GUID = guid(
	0xe7cbc309,
	0x4f7a,
	0x4b89,
	[0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);

const H264_HIGH_444: GUID = guid(
	0x7ac663cb,
	0xa598,
	0x4960,
	[0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
);

const HEVC_MAIN: GUID = guid(
	0xb514c39a,
	0xb55b,
	0x40fa,
	[0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);

const HEVC_MAIN10: GUID = guid(
	0xfa4d2b6c,
	0x3a5b,
	0x411a,
	[0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
);

const HEVC_FREXT: GUID = guid(
	0x51ec32b5,
	0x1b4c,
	0x453c,
	[0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);

const AV1_MAIN: GUID = guid(
	0x5f2a39f5,
	0xf14e,
	0x4f95,
	[0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
);

pub(super) fn same_guid(a: &GUID, b: &GUID) -> bool {
	(a.Data1, a.Data2, a.Data3, a.Data4) == (b.Data1, b.Data2, b.Data3, b.Data4)
}

/// What encodes one format: codec and profile GUIDs and the input format.
pub(super) struct Profile {
	pub(super) codec: GUID,
	pub(in crate::session::stream::video::pipeline) profile: GUID,
	pub(super) buffer_format: NV_ENC_BUFFER_FORMAT,
	pub(in crate::session::stream::video::pipeline) convert: ConvertFormat,
	pub(in crate::session::stream::video::pipeline) label: &'static str,
}

pub(super) fn profile(codec: VideoCodec, chroma: ChromaFormat, depth: BitDepth) -> Result<Profile, String> {
	let profile = |codec, profile, buffer_format, convert, label| Profile {
		codec,
		profile,
		buffer_format,
		convert,
		label,
	};
	use BitDepth::{Eight, Ten};
	use ChromaFormat::{Yuv420, Yuv444};
	Ok(match (codec, chroma, depth) {
		(VideoCodec::H264, Yuv420, Eight) => profile(
			CODEC_H264,
			H264_HIGH,
			NV_ENC_BUFFER_FORMAT_NV12,
			ConvertFormat::Nv12,
			"H.264 High",
		),
		(VideoCodec::H264, Yuv444, Eight) => profile(
			CODEC_H264,
			H264_HIGH_444,
			NV_ENC_BUFFER_FORMAT_AYUV,
			ConvertFormat::Xyuv,
			"H.264 High 4:4:4",
		),
		(VideoCodec::Hevc, Yuv420, Eight) => profile(
			CODEC_HEVC,
			HEVC_MAIN,
			NV_ENC_BUFFER_FORMAT_NV12,
			ConvertFormat::Nv12,
			"HEVC Main",
		),
		(VideoCodec::Hevc, Yuv420, Ten) => profile(
			CODEC_HEVC,
			HEVC_MAIN10,
			NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
			ConvertFormat::P010,
			"HEVC Main 10",
		),
		(VideoCodec::Hevc, Yuv444, Eight) => profile(
			CODEC_HEVC,
			HEVC_FREXT,
			NV_ENC_BUFFER_FORMAT_AYUV,
			ConvertFormat::Xyuv,
			"HEVC Main 4:4:4",
		),
		(VideoCodec::Hevc, Yuv444, Ten) => profile(
			CODEC_HEVC,
			HEVC_FREXT,
			NV_ENC_BUFFER_FORMAT_YUV444_10BIT,
			ConvertFormat::Yuv444Planar10,
			"HEVC Main 4:4:4 10",
		),
		(VideoCodec::Av1, Yuv420, Eight) => profile(
			CODEC_AV1,
			AV1_MAIN,
			NV_ENC_BUFFER_FORMAT_NV12,
			ConvertFormat::Nv12,
			"AV1 Main",
		),
		(VideoCodec::Av1, Yuv420, Ten) => profile(
			CODEC_AV1,
			AV1_MAIN,
			NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
			ConvertFormat::P010,
			"AV1 Main 10",
		),
		(VideoCodec::Av1, Yuv444, _) => return Err("NVENC encodes AV1 4:2:0 only".into()),
		(VideoCodec::H264, _, Ten) => return Err("H.264 is encoded at 8 bits".into()),
		(VideoCodec::PyroWave, ..) => return Err("PyroWave is not an NVENC codec".into()),
	})
}
