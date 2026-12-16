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
/// These are internal flags. Their values are the `ServerCodecModeSupport`
/// bits PyroWave used from 2026-11 to 2026-12, which Pyrolight up to 6.2.15
/// still reads; [`advertised_pyrowave_modes`] relies on that to keep those
/// clients working. `/serverinfo` sends [upstream's bits](WIRE_SCM_PYROWAVE)
/// and the [legacy bits](legacy_pyrowave_modes) instead.
pub const CODEC_PYROWAVE: u32 = 0x10000000;

pub const CODEC_PYROWAVE_444: u32 = 0x20000000;

pub const CODEC_PYROWAVE_HDR: u32 = 0x40000000;

pub const CODEC_PYROWAVE_MASK: u32 = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;

/// PyroWave's `ServerCodecModeSupport` bits as upstream moonlight-common-c
/// reserves them (7a4d01a): four discrete modes in bits 27–30. Bit 31 stays
/// clear because clients parse the value into a signed `int`.
pub const WIRE_SCM_PYROWAVE: u32 = 0x08000000;

pub const WIRE_SCM_PYROWAVE_444: u32 = 0x10000000;

pub const WIRE_SCM_PYROWAVE_HDR10: u32 = 0x20000000;

pub const WIRE_SCM_PYROWAVE_HDR10_444: u32 = 0x40000000;

pub const WIRE_SCM_PYROWAVE_MASK: u32 =
	WIRE_SCM_PYROWAVE | WIRE_SCM_PYROWAVE_444 | WIRE_SCM_PYROWAVE_HDR10 | WIRE_SCM_PYROWAVE_HDR10_444;

/// The PyroWave bits before 2026-11, which Nightjar, Nonary-derived clients
/// and older Pyrolight/PyroDeck read. Clients only take them as PyroWave when
/// DESCRIBE also carries PyroWave's attributes, so they never offer MPEG-2 or
/// H.263+ (which also needs an `MPV`/`H263` rtpmap Pyroshine never sends).
pub const LEGACY_CODEC_PYROWAVE: u32 = 0x00800000;

pub const LEGACY_CODEC_PYROWAVE_444: u32 = 0x01000000;

pub const LEGACY_CODEC_PYROWAVE_HDR: u32 = 0x02000000;

/// Record clients' HDR 4:4:4 alias, advertised with native HDR 4:4:4.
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

/// Upstream's discrete PyroWave bits for the profiles in `capabilities`.
pub fn upstream_pyrowave_modes(capabilities: u32) -> u32 {
	let hdr = capabilities & CODEC_PYROWAVE_HDR != 0;
	let mut modes = 0;
	if capabilities & CODEC_PYROWAVE != 0 {
		modes |= WIRE_SCM_PYROWAVE | if hdr { WIRE_SCM_PYROWAVE_HDR10 } else { 0 };
	}
	if capabilities & CODEC_PYROWAVE_444 != 0 {
		modes |= WIRE_SCM_PYROWAVE_444 | if hdr { WIRE_SCM_PYROWAVE_HDR10_444 } else { 0 };
	}
	modes
}

/// The PyroWave bits `/serverinfo` advertises: upstream's and the legacy ones.
///
/// Pyrolight up to 6.2.15 reads bits 28–30 as 4:2:0, 4:4:4 and an HDR
/// modifier, which upstream assigns to 4:4:4, HDR10 4:2:0 and HDR10 4:4:4.
/// Upstream's bits are therefore sent only when such a client reads them as
/// nothing (4:2:0 alone: bit 27 only, so it uses the legacy bits) or as
/// exactly the probed profiles (all of them). For any other set only the
/// legacy bits are sent, which every PyroWave client understands once
/// DESCRIBE shows PyroWave's rtpmap and bitstream.
pub fn advertised_pyrowave_modes(capabilities: u32) -> u32 {
	let upstream = upstream_pyrowave_modes(capabilities);
	let fork_reading = upstream & CODEC_PYROWAVE_MASK;
	let fork_safe = fork_reading == 0 || fork_reading == capabilities & CODEC_PYROWAVE_MASK;
	(if fork_safe { upstream } else { 0 }) | legacy_pyrowave_modes(capabilities)
}

/// The `ServerCodecModeSupport` value for `capabilities`: the conventional
/// codec bits plus [`advertised_pyrowave_modes`].
pub fn server_codec_mode_support(capabilities: u32) -> u32 {
	(capabilities & !CODEC_PYROWAVE_MASK) | advertised_pyrowave_modes(capabilities)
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
	fn upstream_pyrowave_bits_are_discrete_and_disjoint() {
		assert_eq!(
			[
				WIRE_SCM_PYROWAVE,
				WIRE_SCM_PYROWAVE_444,
				WIRE_SCM_PYROWAVE_HDR10,
				WIRE_SCM_PYROWAVE_HDR10_444
			],
			[0x08000000, 0x10000000, 0x20000000, 0x40000000]
		);
		assert_eq!(upstream_pyrowave_modes(CODEC_H264 | CODEC_HEVC), 0);
		assert_eq!(upstream_pyrowave_modes(CODEC_PYROWAVE), WIRE_SCM_PYROWAVE);
		assert_eq!(
			upstream_pyrowave_modes(CODEC_PYROWAVE | CODEC_PYROWAVE_HDR),
			WIRE_SCM_PYROWAVE | WIRE_SCM_PYROWAVE_HDR10
		);
		assert_eq!(
			upstream_pyrowave_modes(CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR),
			WIRE_SCM_PYROWAVE_444 | WIRE_SCM_PYROWAVE_HDR10_444
		);
		assert_eq!(upstream_pyrowave_modes(CODEC_PYROWAVE_MASK), WIRE_SCM_PYROWAVE_MASK);
		// Upstream's bits overlap no conventional codec bit (Sunshine's, or
		// common-c's MPEG-2 0x00800000 and H.263+ 0x02000000) nor the legacy
		// PyroWave bits, and bit 31 stays clear for clients' signed parse.
		let conventional = CODEC_PROFILES
			.iter()
			.map(|(bit, ..)| *bit)
			.filter(|bit| bit & CODEC_PYROWAVE_MASK == 0)
			.fold(0x00800000 | 0x02000000, |all, bit| all | bit);
		assert_eq!(conventional & WIRE_SCM_PYROWAVE_MASK, 0);
		assert_eq!(legacy_pyrowave_modes(CODEC_PYROWAVE_MASK) & WIRE_SCM_PYROWAVE_MASK, 0);
		assert_eq!(WIRE_SCM_PYROWAVE_MASK & 0x80000000, 0);
	}

	/// Pyrolight up to 6.2.15 (common-c 13755e1 `LiNegotiatePyroWave`, native
	/// dialect, Pyroshine's DESCRIBE profiles) reads `/serverinfo` this way:
	/// bits 28–30 as 4:2:0, 4:4:4 and an HDR modifier, or the legacy bits when
	/// none of those is set.
	fn pyrolight_6_2_15_accepts(scm: u32, capabilities: u32, chroma444: bool, hdr: bool) -> bool {
		let legacy = scm & 0x70000000 == 0;
		let (m420, m444, m_hdr) = if legacy {
			(0x00800000, 0x01000000, 0x02000000)
		} else {
			(0x10000000, 0x20000000, 0x40000000)
		};
		let profile = format!(
			"{}-{}",
			if chroma444 { "444" } else { "420" },
			if hdr { "hdr10" } else { "sdr8" }
		);
		let profiles = crate::rtsp::pyrowave_profiles(capabilities);
		scm & if chroma444 { m444 } else { m420 } != 0
			&& (!hdr || scm & m_hdr != 0)
			&& profiles.split(' ').any(|token| token == profile)
	}

	#[test]
	fn advertised_pyrowave_bits_keep_pyrolight_6_2_15_working() {
		for set in 0..8u32 {
			let capabilities = CODEC_H264
				| if set & 1 != 0 { CODEC_PYROWAVE } else { 0 }
				| if set & 2 != 0 { CODEC_PYROWAVE_444 } else { 0 }
				| if set & 4 != 0 { CODEC_PYROWAVE_HDR } else { 0 };
			let scm = server_codec_mode_support(capabilities);
			assert_eq!(scm & 0x80000000, 0);
			assert_eq!(scm & CODEC_H264, CODEC_H264);
			for chroma444 in [false, true] {
				for hdr in [false, true] {
					let format = if hdr {
						NegotiatedVideoFormat::hdr10(
							VideoCodec::PyroWave,
							if chroma444 {
								ChromaFormat::Yuv444
							} else {
								ChromaFormat::Yuv420
							},
							ColorRange::Full,
						)
					} else {
						NegotiatedVideoFormat::sdr(
							VideoCodec::PyroWave,
							if chroma444 {
								ChromaFormat::Yuv444
							} else {
								ChromaFormat::Yuv420
							},
							BitDepth::Eight,
							ColorRange::Full,
						)
					};
					assert_eq!(
						pyrolight_6_2_15_accepts(scm, capabilities, chroma444, hdr),
						supports_video_format(capabilities, format),
						"capabilities {capabilities:#010x}, scm {scm:#010x}, 4:4:4 {chroma444}, HDR {hdr}"
					);
				}
			}
		}
		// Every profile probed (the common case): upstream's bits, which such
		// a client reads correctly, plus the legacy ones.
		assert_eq!(
			server_codec_mode_support(CODEC_H264 | CODEC_PYROWAVE_MASK),
			CODEC_H264 | WIRE_SCM_PYROWAVE_MASK | 0x07800000
		);
		// 4:2:0 alone: bit 27 only, invisible to such a client.
		assert_eq!(
			advertised_pyrowave_modes(CODEC_PYROWAVE),
			WIRE_SCM_PYROWAVE | LEGACY_CODEC_PYROWAVE
		);
		// Any other set: legacy bits only.
		assert_eq!(
			advertised_pyrowave_modes(CODEC_PYROWAVE | CODEC_PYROWAVE_HDR),
			LEGACY_CODEC_PYROWAVE | LEGACY_CODEC_PYROWAVE_HDR
		);
		assert_eq!(advertised_pyrowave_modes(CODEC_H264), 0);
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
