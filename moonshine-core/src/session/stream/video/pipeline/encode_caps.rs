//! Vulkan Video encode capabilities that bound the frame extents a
//! conventional stream may use.
//!
//! Pixelforge aligns the coded extent up to its codec block and the device's
//! picture access granularity and clamps it up to the device minimum, keeping
//! the requested frame size. H.264 and HEVC crop that frame out of the coded
//! picture, so any frame size works. AV1 frames below the minimum coded
//! extent are not supported: on RADV a
//! 3x5 AV1 frame times out the VCN ring. Stream setup checks frames against
//! the queried limits and reports a precise error instead.
//!
//! Conventional streams use constant-bitrate rate control, except where it
//! hangs the encoder ([`RateMode`]). A profile without the stream's rate
//! control is not usable (ANV's Gen12 encoder offers only disabled rate
//! control), and the encoder's target never exceeds the profile's maximum
//! bitrate (NVIDIA: 120 Mbps for H.264 and HEVC on an RTX 3080).

use ash::vk::VideoEncodeRateControlModeFlagsKHR;
use pixelforge::{Codec, EncoderCapabilities, RateControl};

/// The rate control of a conventional stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RateMode {
	Constant,
	/// Half the stream's bitrate as the target and all of it as the peak.
	Variable,
}

impl RateMode {
	/// The rate control to encode with. `amd` is the video engine of an AMD
	/// GPU ([`crate::gpu::amd_video_engine`]).
	///
	/// At a constant bitrate, AV1 hangs AMD's integrated VCN 4 (seen on the
	/// Radeon 780M, 4.0.2, through VA-API): the kernel resets the video engine
	/// (`ring vcn_unified_0 timeout`), which ends the stream. Large frames, a
	/// small rate buffer, such as a stream's one frame, and a still picture
	/// bring it on. A variable bitrate with twice the target as its peak does
	/// not hang. 4.0.5 and 4.0.6 are the same family. Discrete VCN 4 (4.0.0)
	/// and VCN 5 encode AV1 at a constant bitrate without trouble.
	pub(crate) fn select(av1: bool, amd: Option<(u32, u32, u32)>) -> Self {
		match amd {
			Some((4, 0, 2 | 5 | 6)) if av1 => Self::Variable,
			_ => Self::Constant,
		}
	}

	/// This rate control for a stream of `bitrate` bits per second.
	///
	/// The peak bounds a variable bitrate only loosely, so the target stays
	/// well below it: aiming at the peak itself, an RX 9070 XT sent 1.7 times
	/// as much on grainy motion.
	pub(crate) fn at(self, bitrate: u32) -> RateControl {
		match self {
			Self::Constant => RateControl::Cbr { bitrate },
			Self::Variable => RateControl::Vbr {
				target: bitrate.div_ceil(2),
				max: bitrate,
			},
		}
	}

	/// The target as a share of the stream's bitrate, as VA-API takes it.
	pub(crate) fn target_percentage(self) -> u32 {
		match self {
			Self::Constant => 100,
			Self::Variable => 50,
		}
	}

	fn flag(self) -> VideoEncodeRateControlModeFlagsKHR {
		match self {
			Self::Constant => VideoEncodeRateControlModeFlagsKHR::CBR,
			Self::Variable => VideoEncodeRateControlModeFlagsKHR::VBR,
		}
	}

	pub(crate) fn label(self) -> &'static str {
		match self {
			Self::Constant => "constant-bitrate",
			Self::Variable => "variable-bitrate",
		}
	}
}

/// Why VA-API must not encode AV1 on an AMD GPU, if so.
///
/// Mesa gives an encoder the session buffer of an earlier encoder of the same
/// process without clearing it, and the firmware of Strix Halo (4.0.6: Radeon
/// 8050S, 8060S) follows what it finds there. AV1 after H.264 and HEVC, the
/// startup probe's own order, resets the video engine and makes Mesa abort the
/// process. 4.0.5 (Strix Point) has no report either way. Vulkan Video, whose
/// session memory is Pyroshine's own, encodes AV1 there.
pub(crate) fn vaapi_av1_fault(amd: Option<(u32, u32, u32)>) -> Option<&'static str> {
	matches!(amd, Some((4, 0, 5 | 6)))
		.then_some("AV1 through VA-API can reset this GPU's video engine; Vulkan Video encodes it")
}

/// Whether a frame is within the coded extents this profile supports.
pub(crate) fn check_frame(caps: &EncoderCapabilities, codec: Codec, width: u32, height: u32) -> Result<(), String> {
	let min = caps.min_coded_extent;
	if codec == Codec::AV1 && (width < min.width || height < min.height) {
		return Err(format!(
			"{codec:?} on this GPU encodes frames of at least {}x{}; {width}x{height} is smaller",
			min.width, min.height
		));
	}
	caps.coded_extent(codec, width, height)
		.map(|_| ())
		.map_err(|error| error.to_string())
}

/// The encoder's bitrate for a stream that requested `requested` bps: the
/// request, limited to the profile's maximum.
///
/// The request is a ceiling the client can receive, so encoding below it is
/// always valid; the stream simply uses less of it. Fails when the profile
/// lacks the stream's rate control.
pub(crate) fn target_bitrate(
	caps: &EncoderCapabilities,
	codec: Codec,
	mode: RateMode,
	requested: u64,
) -> Result<u32, String> {
	if !caps.rate_control_modes.contains(mode.flag()) {
		return Err(format!(
			"{codec:?} on this GPU has no {} rate control (supported: {:?})",
			mode.label(),
			caps.rate_control_modes
		));
	}
	let target = requested.min(caps.max_bitrate);
	u32::try_from(target).map_err(|_| format!("Bitrate {target} bps exceeds the encoder API range"))
}

#[cfg(test)]
mod tests {
	use super::*;
	use ash::vk;

	fn caps(min: (u32, u32), granularity: (u32, u32)) -> EncoderCapabilities {
		EncoderCapabilities {
			min_coded_extent: vk::Extent2D {
				width: min.0,
				height: min.1,
			},
			max_coded_extent: vk::Extent2D {
				width: 8192,
				height: 8192,
			},
			picture_access_granularity: vk::Extent2D {
				width: granularity.0,
				height: granularity.1,
			},
			av1_coded_picture_alignment: None,
			rate_control_modes: vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
				| vk::VideoEncodeRateControlModeFlagsKHR::CBR,
			max_bitrate: 120_000_000,
		}
	}

	#[test]
	fn target_bitrates_stay_within_the_profile_limit() {
		let caps = caps((128, 128), (16, 16));
		let cbr_target = |caps: &_, codec, requested| target_bitrate(caps, codec, RateMode::Constant, requested);
		assert_eq!(cbr_target(&caps, Codec::H264, 50_000_000), Ok(50_000_000));
		assert_eq!(cbr_target(&caps, Codec::H264, 150_000_000), Ok(120_000_000));
		let unlimited = EncoderCapabilities {
			max_bitrate: u64::MAX,
			..caps
		};
		assert!(
			cbr_target(&unlimited, Codec::H265, 1 << 33)
				.unwrap_err()
				.contains("API range")
		);
		let disabled_only = EncoderCapabilities {
			rate_control_modes: vk::VideoEncodeRateControlModeFlagsKHR::DISABLED,
			..caps
		};
		assert!(
			cbr_target(&disabled_only, Codec::H264, 10_000_000)
				.unwrap_err()
				.contains("no constant-bitrate")
		);
		// The mode a stream uses has to be there, not just any.
		assert!(
			target_bitrate(&caps, Codec::AV1, RateMode::Variable, 10_000_000)
				.unwrap_err()
				.contains("no variable-bitrate")
		);
	}

	#[test]
	fn av1_avoids_a_constant_bitrate_only_where_it_hangs_the_video_engine() {
		for revision in [2, 5, 6] {
			let engine = Some((4, 0, revision));
			assert_eq!(RateMode::select(true, engine), RateMode::Variable, "{engine:?}");
			assert_eq!(RateMode::select(false, engine), RateMode::Constant, "{engine:?}");
		}
		// Discrete RDNA 3, RDNA 4, and another vendor or an unknown engine.
		for engine in [Some((4, 0, 0)), Some((4, 0, 4)), Some((5, 0, 0)), None] {
			assert_eq!(RateMode::select(true, engine), RateMode::Constant, "{engine:?}");
			assert_eq!(vaapi_av1_fault(engine), None, "{engine:?}");
		}
		assert_eq!(vaapi_av1_fault(Some((4, 0, 2))), None);
		assert!(vaapi_av1_fault(Some((4, 0, 6))).is_some());
	}

	#[test]
	fn a_variable_bitrate_peaks_at_the_streams_bitrate() {
		let at = |bitrate| RateMode::Variable.at(bitrate);
		assert_eq!(
			at(40_000_000),
			RateControl::Vbr {
				target: 20_000_000,
				max: 40_000_000
			}
		);
		// Never a target of zero, which encoders refuse.
		assert_eq!(at(1), RateControl::Vbr { target: 1, max: 1 });
		assert_eq!(RateMode::Constant.at(7), RateControl::Cbr { bitrate: 7 });
	}

	#[test]
	fn frames_outside_the_coded_extents_are_rejected() {
		let caps = caps((128, 128), (16, 16));
		assert!(
			check_frame(&caps, Codec::AV1, 3, 5)
				.unwrap_err()
				.contains("at least 128x128")
		);
		assert!(check_frame(&caps, Codec::AV1, 128, 128).is_ok());
		// H.264 and HEVC crop small frames out of a minimum-size coded picture.
		assert!(check_frame(&caps, Codec::H264, 2, 2).is_ok());
		assert!(check_frame(&caps, Codec::H265, 3, 5).is_ok());
		assert!(check_frame(&caps, Codec::H264, 1920, 1080).is_ok());
		assert!(check_frame(&caps, Codec::H264, 8192, 8192).is_ok());
		assert!(
			check_frame(&caps, Codec::H264, 8192, 8193)
				.unwrap_err()
				.contains("at most")
		);
	}
}
