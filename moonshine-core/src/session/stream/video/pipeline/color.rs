//! Color signalling of the conventional encoders and their source formats.

use super::convert::{ChromaSiting, ColorSpace};
use crate::session::capture::frame::FrameColorSpace;
use crate::session::stream::video::{
	ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat, TransferFunction, VideoCodec,
};
use ash::vk;
use pixelforge::ColorDescription;

/// scRGB reference white: linear value 1.0 maps to 80 cd/m² (IEC 61966-2-2).
pub(super) const SCRGB_REFERENCE_WHITE_NITS: f32 = 80.0;

/// SDR reference white for HDR transport, per ITU-R BT.2408 (203 cd/m²).
pub(super) const BT2408_SDR_REFERENCE_NITS: f32 = 203.0;

/// Vulkan format of a source DMA-BUF (see [`crate::gpu::sampled_vk_format`]).
///
/// vkd3d-proton's swapchain typically allocates XBGR2101010 (XB30) for HDR
/// and NVIDIA's WSI XBGR16161616F (XB4H) for scRGB; sampling either as 8-bit
/// BGRA would garble every pixel, so an unknown code is an error rather than
/// a guess.
pub(super) fn drm_fourcc_to_vk(fourcc: u32) -> Result<vk::Format, String> {
	crate::gpu::sampled_vk_format(fourcc)
		.ok_or_else(|| format!("unsupported DRM fourcc 0x{fourcc:08x} for the conventional encoders"))
}

pub(crate) fn color_description_for(format: NegotiatedVideoFormat) -> Result<ColorDescription, String> {
	let description = match (format.primaries, format.transfer) {
		(ColorPrimaries::Bt709, TransferFunction::Srgb) => sdr_description(format),
		(ColorPrimaries::Bt2020, TransferFunction::Pq) => ColorDescription::bt2020_pq(),
		(ColorPrimaries::Bt2020, TransferFunction::Hlg) => ColorDescription::bt2020_hlg(),
		_ => return Err(format!("Unsupported color description: {format:?}")),
	};
	Ok(signaled(description, format))
}

/// What the stream says about its SDR frames: sRGB, with the matrix the
/// client asked for.
///
/// A Rec.601 request changes the matrix alone. The converter leaves the
/// primaries and the transfer of the captured sRGB as they are, so the stream
/// keeps saying BT.709 primaries and the sRGB transfer; SMPTE 170M primaries
/// and transfer (what [`ColorDescription::bt601`] says) would make a
/// color-managed player convert from primaries the samples never had.
fn sdr_description(format: NegotiatedVideoFormat) -> ColorDescription {
	match format.sdr_matrix {
		MatrixCoefficients::Bt601 => ColorDescription {
			matrix_coefficients: ColorDescription::bt601().matrix_coefficients,
			..ColorDescription::srgb()
		},
		MatrixCoefficients::Bt709 | MatrixCoefficients::Bt2020Ncl => ColorDescription::srgb(),
	}
}

/// How a frame of `frame` colors is converted in a `format` stream, what the
/// stream says about it, and the SDR reference white of the conversion in nits.
///
/// An SDR stream has one description. In an HDR stream it follows the frame:
/// SDR frames are encoded as sRGB and HDR frames as BT.2020+PQ. Gamma 2.2 and
/// BT.1886 frames are re-encoded as the sRGB the stream signals, in SDR and
/// HDR streams alike. SDR frames take the matrix the client asked for
/// ([`NegotiatedVideoFormat::sdr_matrix`]); HDR frames are always BT.2020.
pub(super) fn frame_color(
	format: NegotiatedVideoFormat,
	frame: FrameColorSpace,
) -> (ColorSpace, ColorDescription, f32) {
	let (space, hdr, white_nits) = match frame {
		FrameColorSpace::Gamma22 => (ColorSpace::Gamma22ToSrgb, false, BT2408_SDR_REFERENCE_NITS),
		FrameColorSpace::Bt1886 => (ColorSpace::Bt1886ToSrgb, false, BT2408_SDR_REFERENCE_NITS),
		FrameColorSpace::Bt2020Pq if format.hdr => (ColorSpace::Bt2020, true, BT2408_SDR_REFERENCE_NITS),
		// The reference white only matters here: per IEC 61966-2-2, scRGB
		// 1.0 == 80 cd/m². The other conversions ignore it.
		FrameColorSpace::ScrgbLinear if format.hdr => {
			(ColorSpace::Bt709LinearToBt2020Pq, true, SCRGB_REFERENCE_WHITE_NITS)
		},
		// SDR streams keep the sRGB description; the compositor composes
		// HDR-declared surfaces before they reach one.
		FrameColorSpace::Srgb | FrameColorSpace::Bt2020Pq | FrameColorSpace::ScrgbLinear => {
			(ColorSpace::Bt709, false, BT2408_SDR_REFERENCE_NITS)
		},
	};
	if hdr {
		return (space, signaled(ColorDescription::bt2020_pq(), format), white_nits);
	}
	let space = match format.sdr_matrix {
		MatrixCoefficients::Bt601 => space.with_bt601_matrix(),
		MatrixCoefficients::Bt709 | MatrixCoefficients::Bt2020Ncl => space,
	};
	(space, signaled(sdr_description(format), format), white_nits)
}

/// `description` with the stream's range and the converter's chroma
/// position, so every description the encoder signals (initial and per
/// frame) describes the samples the converter writes.
pub(super) fn signaled(description: ColorDescription, format: NegotiatedVideoFormat) -> ColorDescription {
	let location = if format.chroma == ChromaFormat::Yuv420 {
		chroma_siting_for(format).location()
	} else {
		pixelforge::ChromaLocation::Unspecified
	};
	description
		.with_full_range(format.range == ColorRange::Full)
		.with_chroma_location(location)
}

/// Where the converter places 4:2:0 chroma: centered (the 2x2 mean) where the
/// codec can signal it, left-sited for AV1, whose sequence header has no
/// code for centered chroma.
pub(super) fn chroma_siting_for(format: NegotiatedVideoFormat) -> ChromaSiting {
	match format.codec {
		VideoCodec::Av1 => ChromaSiting::Left,
		_ => ChromaSiting::Center,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::BitDepth;

	const SDR_FRAMES: [FrameColorSpace; 3] = [FrameColorSpace::Srgb, FrameColorSpace::Gamma22, FrameColorSpace::Bt1886];
	const HDR_FRAMES: [FrameColorSpace; 2] = [FrameColorSpace::Bt2020Pq, FrameColorSpace::ScrgbLinear];
	const CODECS: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];

	/// H.273 (primaries, transfer, matrix) of a description.
	fn codes(description: ColorDescription) -> (u8, u8, u8) {
		(
			description.color_primaries,
			description.transfer_characteristics,
			description.matrix_coefficients,
		)
	}

	const SRGB_BT709: (u8, u8, u8) = (1, 13, 1);
	/// BT.709 primaries and the sRGB transfer with the SMPTE 170M (BT.601) matrix.
	const SRGB_BT601: (u8, u8, u8) = (1, 13, 6);
	const HDR10: (u8, u8, u8) = (9, 16, 9);

	fn sdr(codec: VideoCodec, range: ColorRange) -> NegotiatedVideoFormat {
		NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, BitDepth::Eight, range)
	}

	#[test]
	fn an_sdr_stream_converts_with_and_signals_the_requested_matrix() {
		for codec in CODECS {
			for range in [ColorRange::Limited, ColorRange::Full] {
				let full_range = range == ColorRange::Full;
				let bt709 = sdr(codec, range);
				let bt601 = bt709.with_bt601_sdr();
				assert_eq!(codes(color_description_for(bt709).unwrap()), SRGB_BT709);
				let description = color_description_for(bt601).unwrap();
				assert_eq!(codes(description), SRGB_BT601);
				// Only the matrix differs from the BT.709 stream's description.
				assert_eq!(description.full_range, full_range);
				assert_eq!(
					description.chroma_location,
					color_description_for(bt709).unwrap().chroma_location
				);
				for (frame, with_bt709, with_bt601) in [
					(FrameColorSpace::Srgb, ColorSpace::Bt709, ColorSpace::Bt601),
					(
						FrameColorSpace::Gamma22,
						ColorSpace::Gamma22ToSrgb,
						ColorSpace::Gamma22ToSrgbBt601,
					),
					(
						FrameColorSpace::Bt1886,
						ColorSpace::Bt1886ToSrgb,
						ColorSpace::Bt1886ToSrgbBt601,
					),
					// Never reaches an SDR stream; converted as sRGB if it does.
					(FrameColorSpace::Bt2020Pq, ColorSpace::Bt709, ColorSpace::Bt601),
					(FrameColorSpace::ScrgbLinear, ColorSpace::Bt709, ColorSpace::Bt601),
				] {
					let (space, signaled, _) = frame_color(bt709, frame);
					assert_eq!(
						(space, codes(signaled)),
						(with_bt709, SRGB_BT709),
						"{codec:?} {frame:?}"
					);
					let (space, signaled, _) = frame_color(bt601, frame);
					assert_eq!(
						(space, codes(signaled)),
						(with_bt601, SRGB_BT601),
						"{codec:?} {frame:?}"
					);
					// Every frame of an SDR stream has the description the encoder was created with.
					assert_eq!(signaled, description, "{codec:?} {frame:?}");
				}
			}
		}
	}

	#[test]
	fn an_hdr_stream_uses_the_requested_matrix_for_its_sdr_frames_only() {
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			let bt709 = NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, ColorRange::Limited);
			let bt601 = bt709.with_bt601_sdr();
			// The stream starts as HDR10, whatever its SDR frames use.
			assert_eq!(codes(color_description_for(bt709).unwrap()), HDR10);
			assert_eq!(codes(color_description_for(bt601).unwrap()), HDR10);
			for frame in SDR_FRAMES {
				let (space, signaled, _) = frame_color(bt709, frame);
				assert_eq!(codes(signaled), SRGB_BT709, "{codec:?} {frame:?}");
				let (with_bt601, signaled, _) = frame_color(bt601, frame);
				assert_eq!(codes(signaled), SRGB_BT601, "{codec:?} {frame:?}");
				assert_eq!(with_bt601, space.with_bt601_matrix());
				assert_ne!(with_bt601, space);
			}
			for frame in HDR_FRAMES {
				let expected = frame_color(bt709, frame);
				assert_eq!(codes(expected.1), HDR10);
				assert!(matches!(
					expected.0,
					ColorSpace::Bt2020 | ColorSpace::Bt709LinearToBt2020Pq
				));
				assert_eq!(frame_color(bt601, frame), expected, "{codec:?} {frame:?}");
			}
		}
	}

	#[test]
	fn the_bt2020_conversions_have_no_bt601_variant() {
		for space in [
			ColorSpace::Bt2020,
			ColorSpace::SrgbToBt2020Pq,
			ColorSpace::Bt709LinearToBt2020Pq,
		] {
			assert_eq!(space.with_bt601_matrix(), space);
		}
		for (space, bt601) in [
			(ColorSpace::Bt709, ColorSpace::Bt601),
			(ColorSpace::Gamma22ToSrgb, ColorSpace::Gamma22ToSrgbBt601),
			(ColorSpace::Bt1886ToSrgb, ColorSpace::Bt1886ToSrgbBt601),
		] {
			assert_eq!(space.with_bt601_matrix(), bt601);
			assert_eq!(bt601.with_bt601_matrix(), bt601);
		}
	}
}
