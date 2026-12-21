//! Codec capability bits, and how they are advertised to clients.

use crate::session::stream::video::{BitDepth, ChromaFormat, NegotiatedVideoFormat, VideoCodec};

// Codec mode support bitmask values — single source of truth, also used by the
// webserver to build the advertised `ServerCodecModeSupport` bitmask from the
// probed `report.supported_codecs`.
pub const CODEC_H264: u32 = 0x00000001;

pub const CODEC_HEVC: u32 = 0x00000100;

pub const CODEC_HEVC_MAIN10: u32 = 0x00000200;

pub const CODEC_AV1_MAIN8: u32 = 0x00010000;

pub const CODEC_AV1_MAIN10: u32 = 0x00020000;

pub const CODEC_H264_HIGH_8444: u32 = 0x00040000;

pub const CODEC_HEVC_REXT_8444: u32 = 0x00080000;

pub const CODEC_HEVC_REXT_10444: u32 = 0x00100000;

pub const CODEC_AV1_HIGH_8444: u32 = 0x00200000;

pub const CODEC_AV1_HIGH_10444: u32 = 0x00400000;

/// PyroWave capability flags of the probe report. Chroma and HDR are
/// orthogonal: SDR uses the 8-bit intermediate and HDR10 the 10-bit one, and
/// HDR is set only when every advertised chroma mode passed its 10-bit probe.
///
/// These are internal flags: `/serverinfo` sends the
/// [client bits](legacy_pyrowave_modes) instead.
pub const CODEC_PYROWAVE: u32 = 0x10000000;

pub const CODEC_PYROWAVE_444: u32 = 0x20000000;

pub const CODEC_PYROWAVE_HDR: u32 = 0x40000000;

pub const CODEC_PYROWAVE_MASK: u32 = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;

/// PyroWave's `ServerCodecModeSupport` bits as Nightjar and the other
/// record-framed clients read them. Clients only take them as PyroWave when
/// DESCRIBE also carries PyroWave's attributes, so they never offer MPEG-2 or
/// H.263+ (which also needs an `MPV`/`H263` rtpmap Pyroshine never sends).
pub const LEGACY_CODEC_PYROWAVE: u32 = 0x00800000;

pub const LEGACY_CODEC_PYROWAVE_444: u32 = 0x01000000;

pub const LEGACY_CODEC_PYROWAVE_HDR: u32 = 0x02000000;

/// Record clients' HDR 4:4:4 bit, advertised with HDR and 4:4:4.
pub const LEGACY_CODEC_PYROWAVE_RECORD_HDR444: u32 = 0x04000000;

/// Test a negotiated mode against the exact combinations successfully probed
/// at startup.  This intentionally has no codec-name-only shortcut.
/// Codec profiles in advertisement order: capability bit, stable id, label.
pub const CODEC_PROFILES: &[(u32, &str, &str)] = &[
	(CODEC_H264, "h264", "H.264"),
	(CODEC_H264_HIGH_8444, "h264_444", "H.264 4:4:4"),
	(CODEC_HEVC, "hevc", "HEVC"),
	(CODEC_HEVC_MAIN10, "hevc_main10", "HEVC Main10"),
	(CODEC_HEVC_REXT_8444, "hevc_444", "HEVC 4:4:4"),
	(CODEC_HEVC_REXT_10444, "hevc_444_10", "HEVC 4:4:4 10-bit"),
	(CODEC_AV1_MAIN8, "av1", "AV1"),
	(CODEC_AV1_MAIN10, "av1_main10", "AV1 10-bit"),
	(CODEC_AV1_HIGH_8444, "av1_444", "AV1 4:4:4"),
	(CODEC_AV1_HIGH_10444, "av1_444_10", "AV1 4:4:4 10-bit"),
	(CODEC_PYROWAVE, "pyrowave", "PyroWave"),
	(CODEC_PYROWAVE_444, "pyrowave_444", "PyroWave 4:4:4"),
	(CODEC_PYROWAVE_HDR, "pyrowave_hdr", "PyroWave HDR10"),
];

/// The legacy PyroWave bits matching the PyroWave profiles in `capabilities`.
pub fn legacy_pyrowave_modes(capabilities: u32) -> u32 {
	let mut legacy = 0;
	for (current, old) in [
		(CODEC_PYROWAVE, LEGACY_CODEC_PYROWAVE),
		(CODEC_PYROWAVE_444, LEGACY_CODEC_PYROWAVE_444),
		(CODEC_PYROWAVE_HDR, LEGACY_CODEC_PYROWAVE_HDR),
	] {
		if capabilities & current != 0 {
			legacy |= old;
		}
	}
	if capabilities & (CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR) == CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR {
		legacy |= LEGACY_CODEC_PYROWAVE_RECORD_HDR444;
	}
	legacy
}

/// The `ServerCodecModeSupport` value for `capabilities`: the conventional
/// codec bits plus [`legacy_pyrowave_modes`].
pub fn server_codec_mode_support(capabilities: u32) -> u32 {
	(capabilities & !CODEC_PYROWAVE_MASK) | legacy_pyrowave_modes(capabilities)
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
		return chroma_supported && dynamic_range_supported;
	}

	profile_bit(format).is_some_and(|bit| capabilities & bit != 0)
}

/// The [`CODEC_PROFILES`] bit of a conventional format, or `None` for
/// PyroWave and unsupported combinations (H.264 10-bit).
pub fn profile_bit(format: NegotiatedVideoFormat) -> Option<u32> {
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
	fn legacy_pyrowave_bits_mirror_the_current_ones() {
		assert_eq!(legacy_pyrowave_modes(CODEC_H264 | CODEC_AV1_MAIN8), 0);
		assert_eq!(legacy_pyrowave_modes(CODEC_PYROWAVE), LEGACY_CODEC_PYROWAVE);
		assert_eq!(
			legacy_pyrowave_modes(CODEC_PYROWAVE | CODEC_PYROWAVE_HDR),
			LEGACY_CODEC_PYROWAVE | LEGACY_CODEC_PYROWAVE_HDR
		);
		assert_eq!(
			legacy_pyrowave_modes(CODEC_PYROWAVE_MASK),
			LEGACY_CODEC_PYROWAVE
				| LEGACY_CODEC_PYROWAVE_444
				| LEGACY_CODEC_PYROWAVE_HDR
				| LEGACY_CODEC_PYROWAVE_RECORD_HDR444
		);
		// The current bits overlap no Sunshine codec bit, the legacy ones no
		// current PyroWave bit.
		let sunshine = CODEC_PROFILES
			.iter()
			.map(|(bit, ..)| *bit)
			.filter(|bit| bit & CODEC_PYROWAVE_MASK == 0)
			.fold(0, |all, bit| all | bit);
		assert_eq!(sunshine & CODEC_PYROWAVE_MASK, 0);
		assert_eq!(legacy_pyrowave_modes(CODEC_PYROWAVE_MASK) & CODEC_PYROWAVE_MASK, 0);
	}

	#[test]
	fn serverinfo_carries_the_client_pyrowave_bits() {
		assert_eq!(
			server_codec_mode_support(CODEC_H264 | CODEC_PYROWAVE_MASK),
			CODEC_H264 | 0x07800000
		);
		assert_eq!(
			server_codec_mode_support(CODEC_H264 | CODEC_PYROWAVE),
			CODEC_H264 | LEGACY_CODEC_PYROWAVE
		);
		assert_eq!(server_codec_mode_support(CODEC_H264), CODEC_H264);
		// The client bits overlap no conventional codec bit, and bit 31 stays
		// clear for clients' signed parse.
		let conventional = CODEC_PROFILES
			.iter()
			.map(|(bit, ..)| *bit)
			.filter(|bit| bit & CODEC_PYROWAVE_MASK == 0)
			.fold(0, |all, bit| all | bit);
		assert_eq!(conventional & legacy_pyrowave_modes(CODEC_PYROWAVE_MASK), 0);
		assert_eq!(legacy_pyrowave_modes(CODEC_PYROWAVE_MASK) & 0x80000000, 0);
	}

	#[test]
	fn pyrowave_profiles_require_chroma_and_hdr_bits_in_either_range() {
		assert_eq!(CODEC_PYROWAVE, 0x10000000);
		assert_eq!(CODEC_PYROWAVE_444, 0x20000000);
		assert_eq!(CODEC_PYROWAVE_HDR, 0x40000000);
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
