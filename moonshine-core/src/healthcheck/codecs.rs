//! Codec capability bits, and how they are advertised to clients.

use crate::session::stream::video::{BitDepth, ChromaFormat, NegotiatedVideoFormat, TransferFunction, VideoCodec};

// Codec mode support bitmask values — single source of truth, also used by the
// webserver to build the advertised `ServerCodecModeSupport` bitmask from the
// probed `report.supported_codecs`.
pub const CODEC_H264: u32 = 0x00000001;

pub const CODEC_HEVC: u32 = 0x00000100;

pub const CODEC_HEVC_MAIN10: u32 = 0x00000200;

/// Internal capabilities for separate HLG probes.
pub(crate) const CODEC_HEVC_MAIN10_HLG: u32 = 0x08000000;
pub(crate) const CODEC_HEVC_REXT_10444_HLG: u32 = 0x80000000;
pub(crate) const CODEC_AV1_MAIN10_HLG: u32 = 0x00000004;
pub(crate) const CODEC_AV1_HIGH_10444_HLG: u32 = 0x00000008;
pub(super) const HLG_PROFILES: [(u32, u32); 4] = [
	(CODEC_HEVC_MAIN10_HLG, CODEC_HEVC_MAIN10),
	(CODEC_HEVC_REXT_10444_HLG, CODEC_HEVC_REXT_10444),
	(CODEC_AV1_MAIN10_HLG, CODEC_AV1_MAIN10),
	(CODEC_AV1_HIGH_10444_HLG, CODEC_AV1_HIGH_10444),
];
const CODEC_HLG_MASK: u32 =
	CODEC_HEVC_MAIN10_HLG | CODEC_HEVC_REXT_10444_HLG | CODEC_AV1_MAIN10_HLG | CODEC_AV1_HIGH_10444_HLG;

/// The advertised profile needed along with a successful HLG probe.
pub(super) fn hlg_base_bit(bit: u32) -> Option<u32> {
	HLG_PROFILES
		.iter()
		.find_map(|&(hlg, base)| (hlg == bit).then_some(base))
}

pub const CODEC_AV1_MAIN8: u32 = 0x00010000;

pub const CODEC_AV1_MAIN10: u32 = 0x00020000;

pub const CODEC_H264_HIGH_8444: u32 = 0x00040000;

pub const CODEC_HEVC_REXT_8444: u32 = 0x00080000;

pub const CODEC_HEVC_REXT_10444: u32 = 0x00100000;

pub const CODEC_AV1_HIGH_8444: u32 = 0x00200000;

pub const CODEC_AV1_HIGH_10444: u32 = 0x00400000;

/// PyroWave's `ServerCodecModeSupport` bits as Nightjar and the other
/// record-framed clients read them. Chroma and HDR are orthogonal: SDR uses the
/// 8-bit intermediate and HDR10 the 10-bit one, and HDR is set only when every
/// advertised chroma mode passed its 10-bit probe.
///
/// Clients only take the bits as PyroWave when DESCRIBE also carries PyroWave's
/// attributes, so they never offer MPEG-2 or H.263+ (which also needs an
/// `MPV`/`H263` rtpmap Pyroshine never sends).
pub const CODEC_PYROWAVE: u32 = 0x00800000;
/// Internal support for the BT.709 and HLG outputs added by PyroWave 1.1.1.
pub(crate) const CODEC_PYROWAVE_EXTENDED_COLOR: u32 = 0x00000002;

pub const CODEC_PYROWAVE_444: u32 = 0x01000000;

pub const CODEC_PYROWAVE_HDR: u32 = 0x02000000;

pub const CODEC_PYROWAVE_MASK: u32 = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;

/// HDR 4:4:4, which clients read as a bit of its own. Not a probed profile:
/// [`server_codec_mode_support`] adds it to HDR and 4:4:4.
const CODEC_PYROWAVE_HDR_444: u32 = 0x04000000;

/// Test a negotiated mode against the exact combinations successfully probed
/// at startup.  This intentionally has no codec-name-only shortcut.
/// Codec profiles in advertisement order: capability bit, stable id, label.
pub const CODEC_PROFILES: &[(u32, &str, &str)] = &[
	(CODEC_H264, "h264", "H.264"),
	(CODEC_H264_HIGH_8444, "h264_444", "H.264 4:4:4"),
	(CODEC_HEVC, "hevc", "HEVC"),
	(CODEC_HEVC_MAIN10, "hevc_main10", "HEVC Main10"),
	(CODEC_HEVC_MAIN10_HLG, "hevc_main10_hlg", "HEVC Main10 HLG"),
	(CODEC_HEVC_REXT_8444, "hevc_444", "HEVC 4:4:4"),
	(CODEC_HEVC_REXT_10444, "hevc_444_10", "HEVC 4:4:4 10-bit"),
	(CODEC_HEVC_REXT_10444_HLG, "hevc_444_10_hlg", "HEVC 4:4:4 10-bit HLG"),
	(CODEC_AV1_MAIN8, "av1", "AV1"),
	(CODEC_AV1_MAIN10, "av1_main10", "AV1 10-bit"),
	(CODEC_AV1_MAIN10_HLG, "av1_main10_hlg", "AV1 Main10 HLG"),
	(CODEC_AV1_HIGH_8444, "av1_444", "AV1 4:4:4"),
	(CODEC_AV1_HIGH_10444, "av1_444_10", "AV1 4:4:4 10-bit"),
	(CODEC_AV1_HIGH_10444_HLG, "av1_444_10_hlg", "AV1 4:4:4 10-bit HLG"),
	(CODEC_PYROWAVE, "pyrowave", "PyroWave"),
	(CODEC_PYROWAVE_444, "pyrowave_444", "PyroWave 4:4:4"),
	(CODEC_PYROWAVE_HDR, "pyrowave_hdr", "PyroWave HDR10"),
];

/// The `ServerCodecModeSupport` value for `capabilities`.
pub fn server_codec_mode_support(capabilities: u32) -> u32 {
	let capabilities = capabilities & !(CODEC_HLG_MASK | CODEC_PYROWAVE_EXTENDED_COLOR);
	const HDR_AND_444: u32 = CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
	if capabilities & HDR_AND_444 == HDR_AND_444 {
		capabilities | CODEC_PYROWAVE_HDR_444
	} else {
		capabilities
	}
}

/// Labels of the profiles in `capabilities`, in advertisement order.
pub fn codec_profile_labels(capabilities: u32) -> Vec<&'static str> {
	CODEC_PROFILES
		.iter()
		.filter(|(bit, _, _)| capabilities & bit != 0)
		.map(|(_, _, label)| *label)
		.collect()
}

pub fn supports_video_format(capabilities: u32, format: NegotiatedVideoFormat) -> bool {
	if format.transfer == TransferFunction::Hlg && format.codec != VideoCodec::PyroWave {
		return profile_bit(format).is_some_and(|bit| {
			let required = bit | hlg_base_bit(bit).expect("HLG profile has an advertised base");
			capabilities & required == required
		});
	}
	if format.codec == VideoCodec::PyroWave {
		// Range is a scaler setting of the same encoder, so it needs no probe.
		let chroma_supported = match format.chroma {
			ChromaFormat::Yuv420 => capabilities & CODEC_PYROWAVE != 0,
			ChromaFormat::Yuv444 => capabilities & CODEC_PYROWAVE_444 != 0,
		};
		let dynamic_range_supported = match (format.bit_depth, format.hdr) {
			(BitDepth::Eight, false) => true,
			(BitDepth::Ten, true) => capabilities & CODEC_PYROWAVE_HDR != 0,
			_ => false,
		};
		let transfer_supported = !matches!(format.transfer, TransferFunction::Bt709 | TransferFunction::Hlg)
			|| (capabilities & CODEC_PYROWAVE_EXTENDED_COLOR != 0 && format.validate().is_ok());
		return chroma_supported && dynamic_range_supported && transfer_supported;
	}

	profile_bit(format).is_some_and(|bit| capabilities & bit != 0)
}

/// The [`CODEC_PROFILES`] bit of a conventional format, or `None` for
/// PyroWave and unsupported combinations (H.264 10-bit).
pub fn profile_bit(format: NegotiatedVideoFormat) -> Option<u32> {
	if format.transfer == TransferFunction::Hlg {
		format.validate().ok()?;
		return match (format.codec, format.chroma) {
			(VideoCodec::Hevc, ChromaFormat::Yuv420) => Some(CODEC_HEVC_MAIN10_HLG),
			(VideoCodec::Hevc, ChromaFormat::Yuv444) => Some(CODEC_HEVC_REXT_10444_HLG),
			(VideoCodec::Av1, ChromaFormat::Yuv420) => Some(CODEC_AV1_MAIN10_HLG),
			(VideoCodec::Av1, ChromaFormat::Yuv444) => Some(CODEC_AV1_HIGH_10444_HLG),
			_ => None,
		};
	}
	Some(match (format.codec, format.chroma, format.bit_depth) {
		(VideoCodec::H264, ChromaFormat::Yuv420, BitDepth::Eight) => CODEC_H264,
		(VideoCodec::H264, ChromaFormat::Yuv444, BitDepth::Eight) => CODEC_H264_HIGH_8444,
		(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Eight) => CODEC_HEVC,
		(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten) => CODEC_HEVC_MAIN10,
		(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Eight) => CODEC_HEVC_REXT_8444,
		(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Ten) => CODEC_HEVC_REXT_10444,
		(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Eight) => CODEC_AV1_MAIN8,
		(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Ten) => CODEC_AV1_MAIN10,
		(VideoCodec::Av1, ChromaFormat::Yuv444, BitDepth::Eight) => CODEC_AV1_HIGH_8444,
		(VideoCodec::Av1, ChromaFormat::Yuv444, BitDepth::Ten) => CODEC_AV1_HIGH_10444,
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	use crate::healthcheck::encoders::CODEC_CONVENTIONAL_MASK;
	use crate::session::stream::video::BitDepth;
	use crate::session::stream::video::ChromaFormat;
	use crate::session::stream::video::ColorRange;

	use crate::session::stream::video::NegotiatedVideoFormat;
	use crate::session::stream::video::VideoCodec;

	#[test]
	fn profile_capabilities_are_not_codec_wide() {
		let caps = CODEC_HEVC | CODEC_HEVC_REXT_10444;
		assert!(supports_video_format(
			caps,
			NegotiatedVideoFormat::sdr(
				VideoCodec::Hevc,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Limited,
			)
		));
		assert!(supports_video_format(
			caps,
			NegotiatedVideoFormat::sdr(
				VideoCodec::Hevc,
				ChromaFormat::Yuv444,
				BitDepth::Ten,
				ColorRange::Limited,
			)
		));
		assert!(!supports_video_format(
			caps,
			NegotiatedVideoFormat::sdr(
				VideoCodec::Hevc,
				ChromaFormat::Yuv444,
				BitDepth::Eight,
				ColorRange::Limited,
			)
		));
	}

	#[test]
	fn serverinfo_carries_the_client_pyrowave_bits() {
		for (capabilities, sent) in [
			(0, 0),
			(CODEC_PYROWAVE, 0x00800000),
			(CODEC_PYROWAVE_444, 0x01000000),
			(CODEC_PYROWAVE | CODEC_PYROWAVE_444, 0x01800000),
			(CODEC_PYROWAVE | CODEC_PYROWAVE_HDR, 0x02800000),
			(CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR, 0x07000000),
			(CODEC_PYROWAVE_MASK, 0x07800000),
		] {
			assert_eq!(server_codec_mode_support(CODEC_H264 | capabilities), CODEC_H264 | sent);
		}
		// The client bits overlap no conventional codec bit, and bit 31 stays
		// clear for clients' signed parse.
		let pyrowave = server_codec_mode_support(CODEC_PYROWAVE_MASK);
		assert_eq!(pyrowave & CODEC_CONVENTIONAL_MASK, 0);
		assert_eq!(pyrowave & 0x80000000, 0);
	}

	#[test]
	fn pyrowave_profiles_require_chroma_and_hdr_bits_in_either_range() {
		let caps = CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
		for range in [ColorRange::Full, ColorRange::Limited] {
			assert!(supports_video_format(
				caps,
				NegotiatedVideoFormat::hdr10(VideoCodec::PyroWave, ChromaFormat::Yuv444, range)
			));
		}
		assert!(!supports_video_format(
			CODEC_PYROWAVE_444,
			NegotiatedVideoFormat::hdr10(VideoCodec::PyroWave, ChromaFormat::Yuv444, ColorRange::Full)
		));
		assert!(supports_video_format(
			CODEC_PYROWAVE,
			NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Full,
			)
		));
		assert!(!supports_video_format(
			CODEC_PYROWAVE | CODEC_PYROWAVE_HDR,
			NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv420,
				BitDepth::Ten,
				ColorRange::Full,
			)
		));
	}
}
