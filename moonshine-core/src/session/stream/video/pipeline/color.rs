//! Color signalling of the conventional encoders and their source formats.

use super::convert::ChromaSiting;
use crate::session::stream::video::{
	ChromaFormat, ColorPrimaries, ColorRange, NegotiatedVideoFormat, TransferFunction, VideoCodec,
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

pub(super) fn color_description_for(format: NegotiatedVideoFormat) -> Result<ColorDescription, String> {
	let description = match (format.primaries, format.transfer) {
		// The client knows what a packed picture's samples are. A player that took the
		// coded picture for an HDR one would tone-map them.
		_ if format.packed_444 => ColorDescription::srgb(),
		(ColorPrimaries::Bt709, TransferFunction::Srgb) => ColorDescription::srgb(),
		(ColorPrimaries::Bt2020, TransferFunction::Pq) => ColorDescription::bt2020_pq(),
		(ColorPrimaries::Bt2020, TransferFunction::Hlg) => ColorDescription::bt2020_hlg(),
		_ => return Err(format!("Unsupported color description: {format:?}")),
	};
	Ok(signaled(description, format))
}

/// `description` with the stream's range and the converter's chroma
/// position, so every description the encoder signals (initial and per
/// frame) describes the samples the converter writes.
pub(super) fn signaled(description: ColorDescription, format: NegotiatedVideoFormat) -> ColorDescription {
	// The chroma plane of a packed picture is no subsampled chroma.
	let location = if format.chroma == ChromaFormat::Yuv420 && !format.packed_444 {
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
