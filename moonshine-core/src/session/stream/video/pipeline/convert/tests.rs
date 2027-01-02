//! Converter contracts: plane layout, the CPU reference, defect detection and
//! (on a Vulkan Video GPU, `MOONSHINE_TEST_GPU=1`) the shader, copy regions,
//! late composition and encode/decode round trips against the reference.

use pixelforge::Codec;

use super::layout::format_info;
use super::output::external_buffer_handoff;
use super::pipeline::CONVERT_SPIRV;
use super::reference::{self, Color, Planes};
use super::self_check::{SELF_CHECK_FRAME, self_check_pixel};
use super::*;
use crate::session::stream::video::pipeline::EncoderBackend;

/// The 4x2 block that wrote each 32-bit word of a layout, following the
/// shader's indexing. Returns per-word owners (`None`: never written) or the
/// first word written twice or out of bounds.
fn word_owners(layout: &Layout) -> Result<Vec<Option<(u32, u32)>>, String> {
	let words = (layout.size / 4) as usize;
	let mut owners = vec![None; words];
	let (blocks_x, blocks_y) = layout.blocks;
	for by in 0..blocks_y {
		for bx in 0..blocks_x {
			let (y0, lp, co, cp) = (by * 2, layout.luma_pitch, layout.chroma_offset, layout.chroma_pitch);
			let row_a = y0 * lp;
			let row_b = row_a + lp;
			let written: Vec<u32> = match layout.info.code {
				0 => vec![row_a + bx, row_b + bx, co + by * cp + bx],
				3 => {
					let c = co + by * cp + 2 * bx;
					vec![
						row_a + 2 * bx,
						row_a + 2 * bx + 1,
						row_b + 2 * bx,
						row_b + 2 * bx + 1,
						c,
						c + 1,
					]
				},
				2 => {
					let ca = co + y0 * cp + 2 * bx;
					vec![row_a + bx, row_b + bx, ca, ca + 1, ca + cp, ca + cp + 1]
				},
				4 => {
					let ca = co + y0 * cp + 4 * bx;
					let mut w = vec![row_a + 2 * bx, row_a + 2 * bx + 1, row_b + 2 * bx, row_b + 2 * bx + 1];
					w.extend((0..4).flat_map(|i| [ca + i, ca + cp + i]));
					w
				},
				code => return Err(format!("format code {code}")),
			};
			for word in written {
				let owner = owners
					.get_mut(word as usize)
					.ok_or_else(|| format!("block ({bx}, {by}) writes word {word} past {words}"))?;
				if let Some(previous) = owner.replace((bx, by)) {
					return Err(format!("word {word} written by {previous:?} and ({bx}, {by})"));
				}
			}
		}
	}
	Ok(owners)
}

/// Byte ranges the copy regions read, per `VkBufferImageCopy` addressing.
fn copied_bytes(layout: &Layout) -> Vec<std::ops::Range<u64>> {
	let mut ranges = Vec::new();
	for (region, texel) in layout
		.copy_regions()
		.iter()
		.zip([layout.info.luma_bytes, layout.info.chroma_bytes])
	{
		let pitch = u64::from(region.buffer_row_length) * u64::from(texel);
		for row in 0..u64::from(region.image_extent.height) {
			let start = region.buffer_offset + row * pitch;
			ranges.push(start..start + u64::from(region.image_extent.width) * u64::from(texel));
		}
	}
	ranges
}

const FORMATS: [ConvertFormat; 5] = [
	ConvertFormat::Nv12,
	ConvertFormat::P010,
	ConvertFormat::Yuv444,
	ConvertFormat::Yuv444P10,
	ConvertFormat::Yuv444Planar10,
];

/// The multi-planar Vulkan image format of a 2-plane conversion format.
fn vulkan_format(format: ConvertFormat) -> vk::Format {
	match format {
		ConvertFormat::Nv12 => vk::Format::G8_B8R8_2PLANE_420_UNORM,
		ConvertFormat::P010 => vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
		ConvertFormat::Yuv444 => vk::Format::G8_B8R8_2PLANE_444_UNORM,
		ConvertFormat::Yuv444P10 => vk::Format::G10X6_B10X6R10X6_2PLANE_444_UNORM_3PACK16,
		ConvertFormat::Xyuv | ConvertFormat::Y410 | ConvertFormat::Yuv444Planar10 => vk::Format::UNDEFINED,
	}
}

fn subsampled(format: ConvertFormat) -> bool {
	format_info(format).subsampled
}

/// The smallest valid conversion extent covering a frame.
fn tight_extent(format: ConvertFormat, (w, h): (u32, u32)) -> (u32, u32) {
	if subsampled(format) {
		(w.next_multiple_of(2), h.next_multiple_of(2))
	} else {
		(w, h)
	}
}

#[test]
fn captured_dmabufs_are_acquired_from_a_foreign_producer_when_supported() {
	assert_eq!(dmabuf_producer_family(true), vk::QUEUE_FAMILY_FOREIGN_EXT);
	assert_eq!(dmabuf_producer_family(false), vk::QUEUE_FAMILY_EXTERNAL);
}

#[test]
fn external_buffers_are_handed_over_through_queue_family_ownership() {
	use ash::vk::Handle as _;
	let buffer = vk::Buffer::from_raw(0x1234);
	let write = vk::AccessFlags::SHADER_WRITE;
	let [acquire, release] = external_buffer_handoff(buffer, 2, write);
	// Acquired from the external reader for the write, released back after it.
	assert_eq!(
		(acquire.src_queue_family_index, acquire.dst_queue_family_index),
		(vk::QUEUE_FAMILY_EXTERNAL, 2)
	);
	assert_eq!(acquire.dst_access_mask, write);
	assert_eq!(
		(release.src_queue_family_index, release.dst_queue_family_index),
		(2, vk::QUEUE_FAMILY_EXTERNAL)
	);
	assert_eq!(release.src_access_mask, write);
	for barrier in [acquire, release] {
		assert_eq!(
			(barrier.buffer, barrier.offset, barrier.size),
			(buffer, 0, vk::WHOLE_SIZE)
		);
	}
}

#[test]
fn layout_matches_hand_computed_planes() {
	// 1080p NV12 is the tightly packed classic layout.
	let l = Layout::new(ConvertFormat::Nv12, (1920, 1080)).unwrap();
	assert_eq!((l.luma_pitch, l.chroma_offset, l.chroma_pitch), (480, 480 * 1080, 480));
	assert_eq!(l.size, 1920 * 1080 * 3 / 2);
	let [y, c] = l.copy_regions();
	assert_eq!(
		(y.buffer_offset, y.buffer_row_length, y.image_extent.width),
		(0, 1920, 1920)
	);
	assert_eq!(
		(
			c.buffer_offset,
			c.buffer_row_length,
			c.image_extent.width,
			c.image_extent.height
		),
		(1920 * 1080, 960, 960, 540)
	);

	// 1366 is not a multiple of four: rows are padded to 1368 bytes.
	let l = Layout::new(ConvertFormat::Nv12, (1366, 768)).unwrap();
	assert_eq!((l.luma_pitch, l.chroma_offset, l.chroma_pitch), (342, 342 * 768, 342));
	let [y, c] = l.copy_regions();
	assert_eq!((y.buffer_row_length, y.image_extent.width), (1368, 1366));
	assert_eq!((c.buffer_offset, c.buffer_row_length), (1368 * 768, 684));
	assert_eq!((c.image_extent.width, c.image_extent.height), (683, 384));
	assert_eq!(l.size, 1368 * 768 + 1368 * 384);

	// P010: 16-bit luma, 32-bit CbCr texels.
	let l = Layout::new(ConvertFormat::P010, (1366, 768)).unwrap();
	let [y, c] = l.copy_regions();
	assert_eq!((l.luma_pitch, y.buffer_row_length), (684, 1368));
	assert_eq!(
		(c.buffer_offset, c.buffer_row_length, c.image_extent.width),
		(2736 * 768, 684, 683)
	);

	// 4:4:4 at an odd extent: rows padded to whole blocks (1368 x 768).
	let l = Layout::new(ConvertFormat::Yuv444, (1365, 767)).unwrap();
	let [y, c] = l.copy_regions();
	assert_eq!((l.luma_pitch, l.chroma_offset, l.chroma_pitch), (342, 342 * 768, 684));
	assert_eq!(
		(y.image_extent.width, y.image_extent.height, y.buffer_row_length),
		(1365, 767, 1368)
	);
	assert_eq!(
		(c.image_extent.width, c.image_extent.height, c.buffer_row_length),
		(1365, 767, 1368)
	);

	// One pixel still occupies a whole 4x2 block.
	let l = Layout::new(ConvertFormat::Yuv444P10, (1, 1)).unwrap();
	assert_eq!(
		(l.blocks, l.luma_pitch, l.chroma_offset, l.chroma_pitch, l.size),
		((1, 1), 2, 4, 4, 48)
	);
}

#[test]
fn layout_rejects_unrepresentable_extents() {
	assert!(Layout::new(ConvertFormat::Nv12, (0, 2)).is_err());
	assert!(
		Layout::new(ConvertFormat::Nv12, (1365, 768)).is_err(),
		"odd 4:2:0 width"
	);
	assert!(
		Layout::new(ConvertFormat::P010, (1366, 767)).is_err(),
		"odd 4:2:0 height"
	);
	assert!(Layout::new(ConvertFormat::Yuv444, (1365, 767)).is_ok());
	// Word indices must fit the shader's 32-bit arithmetic.
	assert!(Layout::new(ConvertFormat::Yuv444P10, (1 << 20, 1 << 20)).is_err());
	assert!(Layout::new(ConvertFormat::Nv12, (u32::MAX - 1, u32::MAX - 1)).is_err());
	assert!(Layout::new(ConvertFormat::Yuv444P10, (16_384, 16_384)).is_ok());
}

/// Every word a copy region reads is written by exactly one block, no block
/// writes outside the buffer, and the planes do not overlap, across extents
/// around block, chroma and row-alignment boundaries.
#[test]
fn every_copied_byte_has_exactly_one_writer() {
	let mut extents: Vec<(u32, u32)> = vec![(1, 1), (2, 2), (3, 5), (5, 7), (4, 2), (6, 4), (8, 2)];
	for w in [1366, 1365, 1920, 1921, 3440, 2880, 7680, 31, 32, 33, 63, 64, 65] {
		for h in [1, 2, 3, 767, 768, 1080, 1081, 4320] {
			extents.push((w, h));
		}
	}
	let mut seed = 0x1234_5678_u64;
	for _ in 0..64 {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		extents.push((1 + (seed >> 33) as u32 % 700, 1 + (seed >> 13) as u32 % 300));
	}
	for format in FORMATS
		.into_iter()
		.filter(|&format| vulkan_format(format) != vk::Format::UNDEFINED)
	{
		for &frame in &extents {
			let extent = tight_extent(format, frame);
			let layout = Layout::new(format, extent).unwrap();
			let owners = word_owners(&layout).unwrap_or_else(|e| panic!("{format:?} {extent:?}: {e}"));
			let ranges = copied_bytes(&layout);
			for range in &ranges {
				assert!(
					range.end <= layout.size,
					"{format:?} {extent:?}: copy reads past the buffer"
				);
				for word in range.start / 4..range.end.div_ceil(4) {
					assert!(
						owners[word as usize].is_some(),
						"{format:?} {extent:?}: copied word {word} is never written"
					);
				}
			}
			let [y, c] = layout.copy_regions();
			let luma_end = u64::from(y.buffer_row_length) * u64::from(layout.info.luma_bytes) * u64::from(extent.1);
			assert!(luma_end <= c.buffer_offset, "{format:?} {extent:?}: planes overlap");
			assert_eq!(c.buffer_offset % 4, 0);
			assert!(y.buffer_row_length >= y.image_extent.width && c.buffer_row_length >= c.image_extent.width);
		}
	}
}

#[test]
fn nvenc_planar_444_layout_preserves_pitch_plane_order_and_odd_edges() {
	let layout = Layout::aligned(ConvertFormat::Yuv444Planar10, (5, 3), 256).unwrap();
	assert_eq!(layout.plane_count(), 3);
	assert_eq!(layout.row_pitch_bytes(), 256);
	assert_eq!(layout.luma_rows(), 4);
	assert_eq!(layout.chroma_pitch, layout.luma_pitch);
	assert_eq!(layout.chroma_offset * 4, 1024);
	assert_eq!(layout.cr_offset().unwrap() * 4, 2048);
	assert_eq!(layout.size, 3072);

	let mut bytes = vec![0xff; layout.size as usize];
	for (plane, level) in [120u16, 343, 781].into_iter().enumerate() {
		for y in 0..3 {
			for x in 0..5 {
				let offset = plane * 1024 + y * 256 + x * 2;
				let code = level + (y * 5 + x) as u16;
				bytes[offset..offset + 2].copy_from_slice(&(code << 6).to_le_bytes());
			}
		}
	}
	let planes = layout.read_planes(&bytes).unwrap();
	assert_eq!(planes.luma, (120..135).collect::<Vec<_>>());
	assert_eq!(
		planes.chroma,
		(0..15).map(|offset| [343 + offset, 781 + offset]).collect::<Vec<_>>()
	);
}

#[test]
fn conversion_extent_rounds_to_codec_blocks() {
	assert_eq!(conversion_extent(Codec::H264, 1920, 1080), Ok((1920, 1088)));
	assert_eq!(conversion_extent(Codec::H264, 1366, 768), Ok((1376, 768)));
	assert_eq!(conversion_extent(Codec::H265, 1920, 1080), Ok((1920, 1088)));
	assert_eq!(conversion_extent(Codec::H265, 3440, 1440), Ok((3456, 1440)));
	assert_eq!(conversion_extent(Codec::AV1, 1365, 767), Ok((1408, 768)));
	assert_eq!(conversion_extent(Codec::AV1, 1, 1), Ok((64, 64)));
	assert!(conversion_extent(Codec::H264, 0, 1080).is_err());
	assert!(conversion_extent(Codec::AV1, u32::MAX, 2).is_err());
	// Always a valid 4:2:0 extent.
	for codec in [Codec::H264, Codec::H265, Codec::AV1] {
		let (w, h) = conversion_extent(codec, 1365, 767).unwrap();
		assert!(Layout::new(ConvertFormat::Nv12, (w, h)).is_ok());
	}
}

const BT709_LIMITED: Color = Color {
	space: ColorSpace::Bt709,
	full_range: false,
	sdr_white_nits: 203.0,
	siting: ChromaSiting::Center,
};

#[test]
fn reference_matches_published_code_values() {
	let code = |rgb: [f32; 3], color: Color, bits| {
		let [y, cb, cr] = reference::ycbcr(rgb, color);
		[
			reference::luma_code(y, bits, color.full_range),
			reference::chroma_code(cb, bits, color.full_range),
			reference::chroma_code(cr, bits, color.full_range),
		]
	};
	// Rec. BT.709 limited range: black, white and the 100% color bars.
	assert_eq!(code([0.0; 3], BT709_LIMITED, 8), [16, 128, 128]);
	assert_eq!(code([1.0; 3], BT709_LIMITED, 8), [235, 128, 128]);
	assert_eq!(code([1.0, 0.0, 0.0], BT709_LIMITED, 8), [63, 102, 240]);
	assert_eq!(code([0.0, 1.0, 0.0], BT709_LIMITED, 8), [173, 42, 26]);
	assert_eq!(code([0.0, 0.0, 1.0], BT709_LIMITED, 8), [32, 240, 118]);
	assert_eq!(code([1.0; 3], BT709_LIMITED, 10), [940, 512, 512]);
	assert_eq!(code([0.0; 3], BT709_LIMITED, 10), [64, 512, 512]);
	// Full range keeps neutral chroma at 2^(bits-1).
	let full = Color {
		full_range: true,
		..BT709_LIMITED
	};
	assert_eq!(code([0.5; 3], full, 8), [128, 128, 128]);
	assert_eq!(code([1.0; 3], full, 10), [1023, 512, 512]);
	// BT.2100 HDR reference white (203 cd/m2) is about 58% PQ.
	let pq = Color {
		space: ColorSpace::SrgbToBt2020Pq,
		..BT709_LIMITED
	};
	let [y, cb, cr] = code([1.0; 3], pq, 10);
	assert!((570..=580).contains(&y), "PQ reference white {y}");
	assert_eq!((cb, cr), (512, 512));
}

/// Rec. BT.601 (Kr 0.299, Kb 0.114): the 100% color bars in limited range
/// (the SMPTE 170M studio codes) and in full range (the JFIF codes).
#[test]
fn reference_matches_published_bt601_code_values() {
	let code = |rgb: [f32; 3], color: Color, bits| {
		let [y, cb, cr] = reference::ycbcr(rgb, color);
		[
			reference::luma_code(y, bits, color.full_range),
			reference::chroma_code(cb, bits, color.full_range),
			reference::chroma_code(cr, bits, color.full_range),
		]
	};
	let limited = Color {
		space: ColorSpace::Bt601,
		..BT709_LIMITED
	};
	let full = Color {
		full_range: true,
		..limited
	};
	const BLACK: [f32; 3] = [0.0; 3];
	const WHITE: [f32; 3] = [1.0; 3];
	const RED: [f32; 3] = [1.0, 0.0, 0.0];
	const GREEN: [f32; 3] = [0.0, 1.0, 0.0];
	const BLUE: [f32; 3] = [0.0, 0.0, 1.0];
	for (rgb, limited_8, full_8) in [
		(BLACK, [16, 128, 128], [0, 128, 128]),
		(WHITE, [235, 128, 128], [255, 128, 128]),
		(RED, [81, 90, 240], [76, 85, 255]),
		(GREEN, [145, 54, 34], [150, 44, 21]),
		(BLUE, [41, 240, 110], [29, 255, 107]),
	] {
		assert_eq!(code(rgb, limited, 8), limited_8, "{rgb:?} limited");
		assert_eq!(code(rgb, full, 8), full_8, "{rgb:?} full");
	}
	// Yellow, cyan and magenta. (Their full-range chroma lies on a rounding
	// boundary, half a code from the end of the range.)
	assert_eq!(code([1.0, 1.0, 0.0], limited, 8), [210, 16, 146]);
	assert_eq!(code([0.0, 1.0, 1.0], limited, 8), [170, 166, 16]);
	assert_eq!(code([1.0, 0.0, 1.0], limited, 8), [106, 202, 222]);
	assert_eq!(code(WHITE, limited, 10), [940, 512, 512]);
	assert_eq!(code(RED, limited, 10), [326, 361, 960]);
	assert_eq!(code(BLUE, full, 10), [117, 1023, 429]);
	// Not the BT.709 codes: a decoder with the other matrix shows other colors.
	assert_ne!(code(GREEN, limited, 8), code(GREEN, BT709_LIMITED, 8));

	// The gamma 2.2 and BT.1886 sources are re-encoded as sRGB first, then
	// take the same matrix: neutral stays neutral, and a color has the
	// BT.601 codes of its re-encoded signal.
	for (space, bt601, gamma) in [
		(ColorSpace::Gamma22ToSrgb, ColorSpace::Gamma22ToSrgbBt601, 2.2f64),
		(ColorSpace::Bt1886ToSrgb, ColorSpace::Bt1886ToSrgbBt601, 2.4),
	] {
		let color = Color {
			space: bt601,
			..limited
		};
		let [y, cb, cr] = reference::ycbcr([0.5; 3], color);
		let [y709, ..] = reference::ycbcr([0.5; 3], Color { space, ..limited });
		assert!((y - y709).abs() < 1e-12 && (cb - 0.5).abs() < 1e-12 && (cr - 0.5).abs() < 1e-12);
		assert_eq!(
			code(RED, color, 8),
			code(RED, limited, 8),
			"{space:?}: primaries are fixed points"
		);
		let signal = [0.25f32, 0.5, 0.75];
		let reencoded = signal.map(|c| {
			let linear = f64::from(c).powf(gamma);
			(if linear <= 0.003_130_8 {
				linear * 12.92
			} else {
				1.055 * linear.powf(1.0 / 2.4) - 0.055
			}) as f32
		});
		let want = reference::ycbcr(reencoded, limited);
		let got = reference::ycbcr(signal, color);
		for (want, got) in want.into_iter().zip(got) {
			assert!((want - got).abs() < 1e-6, "{space:?}: {want} vs {got}");
		}
	}
}

/// The shader's color code keeps the conversion in its low bits and adds the
/// BT.601 matrix as bit 3, so a BT.2020 mode can never carry it.
#[test]
fn bt601_is_a_bit_of_the_sdr_color_codes() {
	use super::layout::color_space_code;
	for (space, bt601) in [
		(ColorSpace::Bt709, ColorSpace::Bt601),
		(ColorSpace::Gamma22ToSrgb, ColorSpace::Gamma22ToSrgbBt601),
		(ColorSpace::Bt1886ToSrgb, ColorSpace::Bt1886ToSrgbBt601),
	] {
		assert!(color_space_code(space) < 16);
		assert_eq!(color_space_code(bt601), color_space_code(space) | 16);
	}
	for space in [
		ColorSpace::Bt2020,
		ColorSpace::SrgbToBt2020Pq,
		ColorSpace::Bt709LinearToBt2020Pq,
	] {
		assert!((1..=3).contains(&color_space_code(space)));
	}
	for source in [
		FrameColorSpace::Srgb,
		FrameColorSpace::Bt2020Pq,
		FrameColorSpace::ScrgbLinear,
		FrameColorSpace::Gamma22,
		FrameColorSpace::Bt1886,
	] {
		assert!((8..=12).contains(&color_space_code(ColorSpace::Hlg(source))));
	}
}

/// Over a PQ source an sRGB cursor lands where GLES composition puts it:
/// white at the SDR reference white (about 58% PQ), not at the 10,000 cd/m2
/// that blending its sRGB code values unchanged would mean. Translucent texels
/// stay premultiplied; SDR sources keep the layer as is.
#[test]
fn late_layers_over_pq_sources_are_encoded_at_reference_white() {
	let hdr = Color {
		space: ColorSpace::Bt2020,
		..BT709_LIMITED
	};
	let white = reference::layer_signal([1.0, 1.0, 1.0, 1.0], hdr);
	assert!((0.57..0.59).contains(&white[0]), "PQ white {white:?}");
	assert_eq!(white[3], 1.0);
	let half = reference::layer_signal([0.5, 0.5, 0.5, 0.5], hdr);
	assert!((half[0] - white[0] / 2.0).abs() < 1e-12, "{half:?}");
	assert_eq!(reference::layer_signal([0.0; 4], hdr), [0.0; 4]);
	assert_eq!(
		reference::layer_signal([0.25, 0.5, 0.75, 1.0], BT709_LIMITED),
		[0.25, 0.5, 0.75, 1.0]
	);
}

/// A gamma 2.2 source is re-encoded with the sRGB transfer the stream
/// signals: mid-grey and near-black land where the compositor's gamma 2.2
/// decode puts them, not where a pass-through would.
#[test]
fn gamma22_sources_are_reencoded_as_srgb() {
	let gamma22 = Color {
		space: ColorSpace::Gamma22ToSrgb,
		..BT709_LIMITED
	};
	let srgb_encode = |linear: f64| {
		if linear <= 0.003_130_8 {
			linear * 12.92
		} else {
			1.055 * linear.powf(1.0 / 2.4) - 0.055
		}
	};
	for signal in [0.02f32, 0.1, 0.5, 0.9] {
		let [y, cb, cr] = reference::ycbcr([signal; 3], gamma22);
		let expected = srgb_encode(f64::from(signal).powf(2.2));
		assert!((y - expected).abs() < 1e-9, "signal {signal}: {y} vs {expected}");
		assert!((cb - 0.5).abs() < 1e-9 && (cr - 0.5).abs() < 1e-9);
	}
	// Near black differs strongly from a pass-through: gamma 2.2 0.02 is
	// 0.000183 linear, which sRGB encodes as about 0.0024, not 0.02.
	let [y, _, _] = reference::ycbcr([0.02; 3], gamma22);
	assert!(y < 0.003, "{y}");
	// Black and white are fixed points.
	assert_eq!(reference::ycbcr([0.0; 3], gamma22)[0], 0.0);
	assert!((reference::ycbcr([1.0; 3], gamma22)[0] - 1.0).abs() < 1e-12);
	// BT.1886 (gamma 2.4) video transfer, likewise.
	let bt1886 = Color {
		space: ColorSpace::Bt1886ToSrgb,
		..BT709_LIMITED
	};
	let [y, _, _] = reference::ycbcr([0.5; 3], bt1886);
	assert!((y - srgb_encode(0.5f64.powf(2.4))).abs() < 1e-9, "{y}");
}

/// Centered chroma is the 2x2 mean; left-sited chroma is centered on the even
/// column. A one-pixel vertical line in an odd column shows where each puts
/// its weight.
#[test]
fn chroma_siting_places_samples_where_signaled() {
	let frame = (16, 4);
	let rgb = |x: u32, _y: u32| if x == 7 { [1.0, 0.0, 0.0] } else { [0.0, 0.0, 0.0] };
	let neutral = reference::chroma_code(0.5, 8, false);
	let cr = |siting| {
		let color = Color {
			siting,
			..BT709_LIMITED
		};
		let planes = reference::convert(ConvertFormat::Nv12, color, frame, frame, &rgb, &|_| true);
		(0..frame.0 / 2)
			.map(|cx| i32::from(planes.chroma[cx as usize][1]) - i32::from(neutral))
			.collect::<Vec<_>>()
	};
	// Centered: only the block holding the line (columns 6-7).
	let center = cr(ChromaSiting::Center);
	assert!(
		center[3] > 0 && center.iter().enumerate().all(|(i, &v)| i == 3 || v == 0),
		"{center:?}"
	);
	// Left: the samples at columns 6 and 8 each take a quarter of the line,
	// so the reconstructed centroid stays on column 7.
	let left = cr(ChromaSiting::Left);
	assert!(left[3] > 0 && (left[3] - left[4]).abs() <= 1, "{left:?}");
	assert!(
		left.iter().enumerate().all(|(i, &v)| i == 3 || i == 4 || v == 0),
		"{left:?}"
	);
	// The first left-sited sample replicates the frame's left edge: a frame
	// whose first column is the only colored one weighs it 3/4.
	let edge = |x: u32, _y: u32| if x == 0 { [1.0, 0.0, 0.0] } else { [0.0, 0.0, 0.0] };
	let color = Color {
		siting: ChromaSiting::Left,
		..BT709_LIMITED
	};
	let planes = reference::convert(ConvertFormat::Nv12, color, frame, frame, &edge, &|_| true);
	let [_, red_cb, red_cr] = reference::ycbcr([1.0, 0.0, 0.0], BT709_LIMITED);
	let expected = [red_cb, red_cr].map(|c| reference::chroma_code(0.5 + (c - 0.5) * 0.75, 8, false));
	assert_eq!(planes.chroma[0], expected);
}

/// The comparison must flag the exact corruption the NVIDIA report showed:
/// intact luma, and the second chroma sample of every 4x2 block wrong.
#[test]
fn comparison_detects_lost_second_chroma_sample() {
	let frame = (64, 16);
	let rgb = |x: u32, y: u32| [(x % 7) as f32 / 7.0, (y % 5) as f32 / 5.0, ((x + y) % 3) as f32 / 3.0];
	for format in [ConvertFormat::Nv12, ConvertFormat::P010] {
		let expected = reference::convert(format, BT709_LIMITED, frame, frame, &rgb, &|_| true);
		assert!(reference::compare(&expected, &expected, 0, &|_| true).is_ok());
		let mut corrupted = expected.clone();
		for (index, sample) in corrupted.chroma.iter_mut().enumerate() {
			if index % 2 == 1 {
				*sample = [64, 64];
			}
		}
		let error = reference::compare(&expected, &corrupted, 1, &|_| true).unwrap_err();
		assert!(error.contains("Y 0/0/0/0"), "{error}");
		assert!(error.contains("Cb 0/"), "{error}");
		// A chroma plane shifted by one row (wrong plane offset) also fails.
		let mut shifted = expected.clone();
		shifted.chroma.rotate_left(expected.chroma_extent.0 as usize);
		assert!(reference::compare(&expected, &shifted, 1, &|_| true).is_err());
	}
}

#[test]
fn reference_replicates_edges_into_padding() {
	let rgb = |x: u32, y: u32| [x as f32 / 4.0, y as f32 / 4.0, 0.5];
	let planes = reference::convert(ConvertFormat::Yuv444, BT709_LIMITED, (3, 2), (8, 4), &rgb, &|_| true);
	for y in 0..4 {
		for x in 0..8 {
			let edge = (x.min(2) + 8 * y.min(1)) as usize;
			assert_eq!(planes.luma[(y * 8 + x) as usize], planes.luma[edge]);
			assert_eq!(planes.chroma[(y * 8 + x) as usize], planes.chroma[edge]);
		}
	}
}

#[test]
fn self_check_pattern_has_no_neutral_or_repeated_chroma() {
	let (w, h) = SELF_CHECK_FRAME;
	let rgb = |x: u32, y: u32| {
		let [r, g, b, _] = self_check_pixel(x, y);
		[r, g, b].map(|c| f32::from(c) / 255.0)
	};
	for format in FORMATS {
		let extent = tight_extent(format, (w, h));
		let planes = reference::convert(format, BT709_LIMITED, (w, h), extent, &rgb, &|_| true);
		let neutral = if format_info(format).luma_bytes == 2 { 512 } else { 128 };
		let mut chroma = planes.chroma.clone();
		assert!(chroma.iter().all(|c| *c != [neutral, neutral]), "{format:?}");
		// Neighbouring chroma samples differ, so a lost or duplicated sample is
		// visible.
		for pair in chroma.windows(2) {
			assert_ne!(pair[0], pair[1], "{format:?}");
		}
		chroma.dedup();
	}
}

#[test]
fn push_constants_match_the_shader_viewport_and_overlay_layout() {
	// std430 offsets in shaders/convert.comp. The viewport follows both
	// overlays; checking its offset also catches omitted alignment padding.
	assert_eq!(std::mem::size_of::<PushConstants>(), 128);
	assert_eq!(std::mem::offset_of!(PushConstants, layer_rect), 64);
	assert_eq!(std::mem::offset_of!(PushConstants, layer_opacity), 96);
	assert_eq!(std::mem::offset_of!(PushConstants, layer_opaque), 104);
	assert_eq!(std::mem::offset_of!(PushConstants, viewport), 112);
}

#[test]
fn embedded_shader_is_spirv() {
	let words = ash::util::read_spv(&mut std::io::Cursor::new(CONVERT_SPIRV)).unwrap();
	assert_eq!(words[0], 0x0723_0203);
}

/// Every layout, reference and layer check on a real GPU: the dimension
/// matrix (including 1x1, odd and 8K extents) for all formats, input formats,
/// color conversions and ranges, edge padding, late composition at the frame
/// edges and the copy into planar images.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core converter_matches_reference -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn converter_matches_reference_on_gpu() {
	gpu::require();
	gpu::reference_matrix();
}

#[test]
fn auto_hdr_reference_preserves_anchors_and_bounds() {
	use crate::session::auto_hdr::{AutoHdrConfig, AutoHdrParameters};

	let normal = AutoHdrConfig::default().parameters();
	assert_eq!(reference::inverse_tone_map([0.0; 3], normal), [0.0; 3]);
	for (input, nits) in [(0.18, 36.0), (0.75, 203.0), (1.0, 1000.0)] {
		assert!(
			reference::inverse_tone_map([input; 3], normal)
				.iter()
				.all(|v| (v - nits).abs() < 1e-8)
		);
	}
	let fixed = AutoHdrParameters {
		intensity_percent: 0,
		..normal
	};
	assert_eq!(reference::inverse_tone_map([1.0; 3], fixed), [203.0; 3]);
	assert_eq!(
		reference::inverse_tone_map([0.0, 0.25, 1.0], fixed),
		[0.0, 50.75, 203.0]
	);
	assert_eq!(fixed.mastering().mastering.unwrap().max_luminance, 2_030_000);
	assert!(normal.mastering().max_cll.is_none());
	assert!(normal.mastering().max_fall.is_none());

	for contrast_percent in [50, 100, 200] {
		for saturation_percent in [0, 100, 200] {
			let extreme = AutoHdrParameters {
				peak_nits: 10_000,
				sdr_white_nits: 500,
				middle_gray_nits: 1,
				contrast_percent,
				saturation_percent,
				..normal
			};
			let mut last = 0.0;
			for i in 0..=4096 {
				let x = f64::from(i) / 4096.0;
				let [y, ..] = reference::inverse_tone_map([x; 3], extreme);
				assert!(y.is_finite() && y >= last && y <= 10_000.0, "{x}: {y} after {last}");
				last = y;
				for rgb in [[x, 1.0, 0.0], [0.0, x, 1.0], [1.0, 0.0, x]] {
					assert!(
						reference::inverse_tone_map(rgb, extreme)
							.iter()
							.all(|v| (0.0..=10_000.0).contains(v))
					);
				}
			}
		}
	}
}

#[test]
#[ignore = "needs a Vulkan HEVC GPU: MOONSHINE_TEST_GPU=1"]
fn hdr_luminance_matches_reference_on_gpu() {
	gpu::require();
	gpu::hdr_luminance();
}

#[test]
#[ignore = "needs a HEVC Main10 Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn auto_hdr_converter_and_hevc_on_gpu() {
	gpu::require();
	gpu::auto_hdr();
}

#[test]
#[ignore = "needs NVIDIA TrueHDR, Vulkan Video HEVC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn true_hdr_converter_and_hevc_across_epochs_on_gpu() {
	gpu::require();
	gpu::true_hdr();
}

/// TrueHDR fails in the middle of a stream: the frame is converted with ITM and
/// the stream goes on. The NVIDIA runtime and CUDA are stand-ins, the Vulkan
/// side is real.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core true_hdr_failure -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan HEVC Main10 GPU: MOONSHINE_TEST_GPU=1"]
fn true_hdr_failure_continues_with_itm_on_gpu() {
	gpu::require();
	gpu::true_hdr_failure();
}

#[test]
fn a_stream_checks_every_conversion_it_can_need() {
	use crate::session::auto_hdr::{AutoHdrConfig, SdrToHdr};
	use crate::session::capture::frame::FrameColorSpace;
	use crate::session::stream::video::TransferFunction;

	let itm = AutoHdrConfig::default().parameters();
	let hlg = ColorSpace::Hlg(FrameColorSpace::Srgb);
	for (initial, colors, expansions) in [
		(
			ColorSpace::Bt2020,
			vec![ColorSpace::Bt2020, ColorSpace::Bt709],
			vec![ColorSpace::AutoHdr(itm)],
		),
		(hlg, vec![hlg], vec![ColorSpace::AutoHdrHlg(itm, FrameColorSpace::Srgb)]),
		(ColorSpace::Bt709, vec![ColorSpace::Bt709], vec![]),
		(ColorSpace::Bt601, vec![ColorSpace::Bt601], vec![]),
	] {
		assert_eq!(super::self_check::stream_colors(initial), (colors, expansions));
	}

	// Without a correct ITM, its frames stay SDR and the others keep their path.
	let itm_frame = Some(SdrToHdr::VulkanItm(itm));
	let reference_white = Some(SdrToHdr::ReferenceWhite(203));
	assert_eq!(super::usable_expansion(itm_frame, true), itm_frame);
	assert_eq!(super::usable_expansion(itm_frame, false), None);
	assert_eq!(super::usable_expansion(reference_white, false), reference_white);

	// What a frame that TrueHDR fails on is converted with.
	let source = FrameColorSpace::Gamma22;
	assert_eq!(
		super::itm_color(itm, TransferFunction::Pq, source),
		ColorSpace::AutoHdr(itm)
	);
	assert_eq!(
		super::itm_color(itm, TransferFunction::Hlg, source),
		ColorSpace::AutoHdrHlg(itm, source)
	);
}

/// End to end through the encoders: convert, encode, decode with `ffmpeg`
/// and compare with the reference for every codec, chroma format and bit
/// depth the GPU encodes, at aligned and unaligned extents.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core encode_decode_matches -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn encode_decode_matches_reference_on_gpu() {
	gpu::require();
	gpu::encode_decode_matrix(false);
}

/// The stream's low-latency CBR configuration must also produce decodable
/// reference frames; CQP-only checks do not exercise its rate-control path.
#[test]
#[ignore = "needs a Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn stream_encode_decode_matches_reference_on_gpu() {
	gpu::require();
	gpu::encode_decode_matrix(true);
}

/// The rate control AV1 gets where a constant bitrate hangs the video engine.
/// Runs on any GPU, and is the check to run on an affected one
/// (`MOONSHINE_TEST_GPU=1 ... av1_variable_bitrate -- --ignored --nocapture`).
#[test]
#[ignore = "needs a Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn av1_variable_bitrate_stays_within_the_streams_on_gpu() {
	gpu::require();
	gpu::av1_variable_bitrate();
}

/// The VA-API backend end to end: convert into the imported VA surfaces,
/// encode with the stream's CBR configuration (with an IDR request and a
/// reference invalidation mid-stream), decode with `ffmpeg` and compare with
/// the reference for every profile its startup probe accepts.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core vaapi_encode_decode -- --ignored --nocapture`
#[test]
#[ignore = "needs a VA-API encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn vaapi_encode_decode_matches_reference_on_gpu() {
	gpu::require();
	gpu::native_encode_decode_matrix(EncoderBackend::Vaapi, false);
}

/// [`vaapi_encode_decode_matches_reference_on_gpu`] for the NVENC backend
/// (CUDA-imported input buffers, reference invalidation through NVENC).
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core nvenc_encode_decode -- --ignored --nocapture`
#[test]
#[ignore = "needs an NVIDIA GPU with NVENC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn nvenc_encode_decode_matches_reference_on_gpu() {
	gpu::require();
	gpu::native_encode_decode_matrix(EncoderBackend::Nvenc, false);
}

/// A stream for a client that asked for Rec.601 (`encoderCscMode` 0 or 1),
/// set up as the stream setup does: H.264, HEVC and AV1 in limited and full
/// range through Vulkan Video. The decoded planes match the BT.601 reference,
/// the stream says BT.601 for its matrix, and `ffmpeg`, which converts with
/// the matrix a stream names, shows the source's colors again.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core bt601_stream -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn bt601_stream_decodes_to_its_source_on_gpu() {
	gpu::require();
	gpu::bt601_streams(EncoderBackend::Vulkan);
}

/// [`bt601_stream_decodes_to_its_source_on_gpu`] for the VA-API backend.
#[test]
#[ignore = "needs a VA-API encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn vaapi_bt601_stream_decodes_to_its_source_on_gpu() {
	gpu::require();
	gpu::bt601_streams(EncoderBackend::Vaapi);
}

/// [`bt601_stream_decodes_to_its_source_on_gpu`] for the NVENC backend.
#[test]
#[ignore = "needs an NVIDIA GPU with NVENC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn nvenc_bt601_stream_decodes_to_its_source_on_gpu() {
	gpu::require();
	gpu::bt601_streams(EncoderBackend::Nvenc);
}

#[test]
#[ignore = "needs an NVIDIA GPU with NVENC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn packed_chroma_encode_decode_on_gpu() {
	gpu::require();
	gpu::packed_chroma_encode_decode();
}

/// Drop three distinct moving pictures, including the first recovery AU.
/// A later recovery must use a decoder-retained safe parent or an IDR.
#[test]
#[ignore = "needs a VA-API encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn vaapi_loss_recovery_decodes_on_gpu() {
	gpu::require();
	gpu::native_encode_decode_matrix(EncoderBackend::Vaapi, true);
}

#[test]
#[ignore = "needs an NVIDIA GPU with NVENC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn nvenc_loss_recovery_decodes_on_gpu() {
	gpu::require();
	gpu::native_encode_decode_matrix(EncoderBackend::Nvenc, true);
}

/// A still picture through a native encoder: the recovery frame has to show the
/// latest scene, which only the previous input surface or buffer still holds.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core vaapi_static_recovery -- --ignored --nocapture`
#[test]
#[ignore = "needs a VA-API encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn vaapi_static_recovery_decodes_to_the_latest_frame_on_gpu() {
	gpu::require();
	gpu::native_static_recovery_decode(EncoderBackend::Vaapi);
}

/// The same when the surfaces cannot be imported for the shader: frames are
/// copied into them, and replayed from the converter's buffer.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core vaapi_copies -- --ignored --nocapture`
#[test]
#[ignore = "needs a VA-API encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn vaapi_copies_where_the_shader_cannot_write_on_gpu() {
	use crate::session::stream::video::pipeline::vaapi::REFUSE_SHADER;
	gpu::require();
	REFUSE_SHADER.set(true);
	gpu::native_static_recovery_decode(EncoderBackend::Vaapi);
	REFUSE_SHADER.set(false);
}

#[test]
#[ignore = "needs an NVIDIA GPU with NVENC and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn nvenc_static_recovery_decodes_to_the_latest_frame_on_gpu() {
	gpu::require();
	gpu::native_static_recovery_decode(EncoderBackend::Nvenc);
}

/// Pins the Pixelforge input-slot contract modelled by `FakeSlots` in the
/// pipeline tests: two slots, `encode` advances to the next one. A change in
/// the pinned encoder must fail here rather than silently change recovery.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core encoder_input_slots -- --ignored`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn encoder_input_slots_rotate_on_gpu() {
	gpu::require();
	gpu::slot_rotation();
}

/// Review 2026-10-05 BUG-002 on real hardware: encode one, two or five
/// distinct solid scenes, then a static-scene recovery keyframe through the
/// production `encode_static_recovery`, decode the stream with `ffmpeg` and
/// compare the recovered picture with the latest scene.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core static_recovery_decodes -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn static_recovery_decodes_to_the_latest_frame_on_gpu() {
	gpu::require();
	gpu::static_recovery_decode();
}

/// Each codec's 8-bit 4:2:0 profile on this GPU: an encoder is created at
/// exactly the profile's maximum bitrate, one above it is rejected before the
/// driver sees it, and a profile without constant-bitrate rate control
/// cannot create the stream's CBR encoder (Pixelforge patch 0008).
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core encoder_rate_control_limits -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn encoder_rate_control_limits_on_gpu() {
	gpu::require();
	gpu::rate_control_limits();
}

/// The first read of an imported game image keeps its pixels, with every
/// modifier the driver offers, compressed ones included
/// (`MOONSHINE_TEST_GPU=1 ... first_read_keeps -- --ignored --nocapture`).
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn first_read_keeps_imported_pixels_on_gpu() {
	gpu::require();
	gpu::first_reads();
}

/// Informational: GPU and wall time per conversion for aligned and
/// unaligned extents (`MOONSHINE_TEST_GPU=1 ... converter_timing -- --ignored --nocapture`).
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn converter_timing_on_gpu() {
	gpu::require();
	gpu::timing();
}

mod gpu {
	use crate::session::capture::frame::OverlayFormat;
	use crate::session::stream::video::pipeline::dmabuf::{DmaBufImporter, DmaBufPlane};
	use pixelforge::{
		BitDepth as EncodeBitDepth, ChromaFormat as PixelFormat, EncodeConfig, Encoder, RateControl, StreamColor,
	};

	use crate::session::stream::video::pipeline::backend::{ConventionalEncoder, EncoderInput, VulkanEncoder};

	use super::super::gpu::find_memory_type;
	use super::*;
	use crate::session::stream::video::pipeline::encode_caps::{Av1Fault, RateMode, check_frame};
	use pixelforge::EncoderCapabilities;

	pub(super) fn require() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_GPU").is_some(),
			"set MOONSHINE_TEST_GPU=1"
		);
	}

	struct Rng(u64);
	impl Rng {
		fn next(&mut self) -> u32 {
			self.0 = self
				.0
				.wrapping_mul(6364136223846793005)
				.wrapping_add(1442695040888963407);
			(self.0 >> 33) as u32
		}
	}

	pub(super) fn rate_control_limits() {
		use crate::session::stream::video::pipeline::encode_caps::target_bitrate;
		let cbr_target =
			|caps: &EncoderCapabilities, codec, requested| target_bitrate(caps, codec, RateMode::Constant, requested);
		let context = context();
		let mut checked = 0;
		for codec in [Codec::H264, Codec::H265, Codec::AV1] {
			if !context.supports_encode(codec) {
				continue;
			}
			let base = match codec {
				Codec::H264 => EncodeConfig::h264(1920, 1080),
				Codec::H265 => EncodeConfig::h265(1920, 1080),
				Codec::AV1 => EncodeConfig::av1(1920, 1080),
			};
			let cbr_at = |bitrate| base.clone().with_rate_control(RateControl::Cbr { bitrate });
			let caps = EncoderCapabilities::query(&context, &base).unwrap();
			let cbr = caps
				.rate_control_modes
				.contains(vk::VideoEncodeRateControlModeFlagsKHR::CBR);
			eprintln!(
				"{codec:?}: rate control {:?}, max {} bps",
				caps.rate_control_modes, caps.max_bitrate
			);
			if !cbr {
				assert!(cbr_target(&caps, codec, 10_000_000).is_err());
				assert!(Encoder::new(context.clone(), cbr_at(10_000_000)).is_err());
				checked += 1;
				continue;
			}
			let max = cbr_target(&caps, codec, u64::MAX).unwrap();
			assert_eq!(u64::from(max), caps.max_bitrate.min(u64::from(u32::MAX)));
			drop(Encoder::new(context.clone(), cbr_at(max)).expect("maximum bitrate"));
			if let Some(above) = max.checked_add(1).filter(|_| caps.max_bitrate < u64::from(u32::MAX)) {
				let error = Encoder::new(context.clone(), cbr_at(above))
					.err()
					.expect("a bitrate above the maximum must be rejected");
				assert!(error.to_string().contains("at most"), "{error}");
			}
			checked += 1;
		}
		assert!(checked > 0, "no Vulkan Video codec on this GPU");
	}

	/// Use the opened capture GPU, exactly as production setup does.
	fn context() -> VideoContext {
		let path = std::env::var("MOONSHINE_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
		let file = std::fs::File::open(path).expect("open capture render node");
		crate::gpu::capture_context(&file).expect("a verified capture/encode GPU")
	}

	fn device_name(context: &VideoContext) -> String {
		// SAFETY: `device_name` is NUL-terminated by the implementation.
		unsafe { std::ffi::CStr::from_ptr(context.device_properties().device_name.as_ptr()) }
			.to_string_lossy()
			.into_owned()
	}

	fn host_buffer(
		context: &VideoContext,
		size: u64,
		usage: vk::BufferUsageFlags,
	) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
		let device = context.device();
		// SAFETY: test-owned objects on a live device.
		unsafe {
			let buffer = device
				.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)
				.unwrap();
			let req = device.get_buffer_memory_requirements(buffer);
			let ty = find_memory_type(
				context,
				req.memory_type_bits,
				vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
			)
			.unwrap();
			let memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(req.size)
						.memory_type_index(ty),
					None,
				)
				.unwrap();
			device.bind_buffer_memory(buffer, memory, 0).unwrap();
			let ptr = device
				.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.unwrap()
				.cast();
			(buffer, memory, ptr)
		}
	}

	fn free_buffer(context: &VideoContext, (buffer, memory, _): (vk::Buffer, vk::DeviceMemory, *mut u8)) {
		// SAFETY: every submission using it completed.
		unsafe {
			context.device().destroy_buffer(buffer, None);
			context.device().free_memory(memory, None);
		}
	}

	/// One-shot command buffer on the compute queue.
	fn submit(context: &VideoContext, record: impl FnOnce(vk::CommandBuffer)) {
		submit_to(
			context,
			(context.compute_queue_family(), context.compute_queue()),
			record,
		);
	}

	/// [`submit`] on a chosen queue.
	fn submit_to(context: &VideoContext, (family, queue): (u32, vk::Queue), record: impl FnOnce(vk::CommandBuffer)) {
		let device = context.device();
		// SAFETY: test-owned objects; waits for completion before returning.
		unsafe {
			let pool = device
				.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(family), None)
				.unwrap();
			let cmd = device
				.allocate_command_buffers(
					&vk::CommandBufferAllocateInfo::default()
						.command_pool(pool)
						.command_buffer_count(1),
				)
				.unwrap()[0];
			device
				.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
				.unwrap();
			record(cmd);
			device.end_command_buffer(cmd).unwrap();
			let cmds = [cmd];
			device
				.queue_submit(
					queue,
					&[vk::SubmitInfo::default().command_buffers(&cmds)],
					vk::Fence::null(),
				)
				.unwrap();
			device.queue_wait_idle(queue).unwrap();
			device.destroy_command_pool(pool, None);
		}
	}

	fn image_barrier(
		image: vk::Image,
		old: vk::ImageLayout,
		new: vk::ImageLayout,
		aspect: vk::ImageAspectFlags,
	) -> vk::ImageMemoryBarrier<'static> {
		vk::ImageMemoryBarrier::default()
			.old_layout(old)
			.new_layout(new)
			.src_access_mask(vk::AccessFlags::MEMORY_WRITE)
			.dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.image(image)
			.subresource_range(vk::ImageSubresourceRange {
				aspect_mask: aspect,
				..color_range()
			})
	}

	fn barrier(context: &VideoContext, cmd: vk::CommandBuffer, barriers: &[vk::ImageMemoryBarrier<'_>]) {
		// SAFETY: recording command buffer of this device.
		unsafe {
			context.device().cmd_pipeline_barrier(
				cmd,
				vk::PipelineStageFlags::ALL_COMMANDS,
				vk::PipelineStageFlags::ALL_COMMANDS,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				barriers,
			);
		}
	}

	/// A sampled source image in GENERAL layout holding `bytes`.
	fn source_image(context: &VideoContext, (w, h): (u32, u32), format: vk::Format, bytes: &[u8]) -> DmaBufImport {
		let device = context.device();
		// SAFETY: test-owned objects on a live device.
		let (image, memory) = unsafe {
			let image = device
				.create_image(
					&vk::ImageCreateInfo::default()
						.image_type(vk::ImageType::TYPE_2D)
						.format(format)
						.extent(vk::Extent3D {
							width: w,
							height: h,
							depth: 1,
						})
						.mip_levels(1)
						.array_layers(1)
						.samples(vk::SampleCountFlags::TYPE_1)
						.tiling(vk::ImageTiling::OPTIMAL)
						.usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
						.initial_layout(vk::ImageLayout::UNDEFINED),
					None,
				)
				.unwrap();
			let req = device.get_image_memory_requirements(image);
			let ty = find_memory_type(context, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL).unwrap();
			let memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(req.size)
						.memory_type_index(ty),
					None,
				)
				.unwrap();
			device.bind_image_memory(image, memory, 0).unwrap();
			(image, memory)
		};
		let staging = host_buffer(context, bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC);
		// SAFETY: the mapping holds bytes.len() bytes.
		unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), staging.2, bytes.len()) };
		submit(context, |cmd| unsafe {
			barrier(
				context,
				cmd,
				&[image_barrier(
					image,
					vk::ImageLayout::UNDEFINED,
					vk::ImageLayout::TRANSFER_DST_OPTIMAL,
					vk::ImageAspectFlags::COLOR,
				)],
			);
			device.cmd_copy_buffer_to_image(
				cmd,
				staging.0,
				image,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				&[vk::BufferImageCopy {
					image_subresource: vk::ImageSubresourceLayers {
						aspect_mask: vk::ImageAspectFlags::COLOR,
						mip_level: 0,
						base_array_layer: 0,
						layer_count: 1,
					},
					image_extent: vk::Extent3D {
						width: w,
						height: h,
						depth: 1,
					},
					..Default::default()
				}],
			);
			barrier(
				context,
				cmd,
				&[image_barrier(
					image,
					vk::ImageLayout::TRANSFER_DST_OPTIMAL,
					vk::ImageLayout::GENERAL,
					vk::ImageAspectFlags::COLOR,
				)],
			);
		});
		free_buffer(context, staging);
		DmaBufImport::for_test(context.clone(), image, memory, w, h)
	}

	fn half_to_f32(bits: u16) -> f32 {
		let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
		let exponent = i32::from((bits >> 10) & 0x1f);
		let mantissa = f32::from(bits & 0x3ff);
		sign * match exponent {
			0 => mantissa * 2f32.powi(-24),
			31 => f32::INFINITY,
			e => (1.0 + mantissa / 1024.0) * 2f32.powi(e - 15),
		}
	}

	fn f32_to_half(v: f32) -> u16 {
		// Exact for the fixture's values (multiples of 1/1024 below 4).
		let bits = v.to_bits();
		let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
		if v == 0.0 || exponent <= 0 {
			return 0;
		}
		(((exponent as u32) << 10) | ((bits >> 13) & 0x3ff)) as u16
	}

	/// The source formats the compositor exports, with their texel decoders.
	const SOURCE_FORMATS: [vk::Format; 5] = [
		vk::Format::R8G8B8A8_UNORM,
		vk::Format::B8G8R8A8_UNORM,
		vk::Format::A2B10G10R10_UNORM_PACK32,
		vk::Format::A2R10G10B10_UNORM_PACK32,
		vk::Format::R16G16B16A16_SFLOAT,
	];

	fn texel_bytes(format: vk::Format) -> usize {
		if format == vk::Format::R16G16B16A16_SFLOAT {
			8
		} else {
			4
		}
	}

	/// RGB of one texel as the GPU samples it.
	fn decode_texel(format: vk::Format, t: &[u8]) -> [f32; 3] {
		let word = |i: usize| u32::from_le_bytes([t[i], t[i + 1], t[i + 2], t[i + 3]]);
		let ten = |shift: u32| ((word(0) >> shift) & 0x3ff) as f32 / 1023.0;
		match format {
			vk::Format::R8G8B8A8_UNORM => [t[0], t[1], t[2]].map(|c| f32::from(c) / 255.0),
			vk::Format::B8G8R8A8_UNORM => [t[2], t[1], t[0]].map(|c| f32::from(c) / 255.0),
			vk::Format::A2B10G10R10_UNORM_PACK32 => [ten(0), ten(10), ten(20)],
			vk::Format::A2R10G10B10_UNORM_PACK32 => [ten(20), ten(10), ten(0)],
			vk::Format::R16G16B16A16_SFLOAT => [0, 2, 4].map(|i| half_to_f32(u16::from_le_bytes([t[i], t[i + 1]]))),
			_ => unreachable!(),
		}
	}

	/// Deterministic test picture: random texels mixed with structure that
	/// exposes layout defects (checkerboards, row/column ramps, saturated bars
	/// with sharp chroma transitions on odd columns).
	fn pattern(rng: &mut Rng, format: vk::Format, (w, h): (u32, u32)) -> Vec<u8> {
		let mut bytes = Vec::with_capacity(w as usize * h as usize * texel_bytes(format));
		for y in 0..h {
			for x in 0..w {
				let rgb: [f32; 3] = match (x / 3 + y / 2) % 4 {
					0 => [
						(rng.next() % 1024) as f32 / 1023.0,
						(rng.next() % 1024) as f32 / 1023.0,
						(rng.next() % 1024) as f32 / 1023.0,
					],
					1 => {
						// Magenta/green checkerboard. Pure green lands 1e-4 above a
						// rounding boundary in full-range 8-bit PQ, where f32 and
						// f64 legitimately round apart; this green does not.
						if (x + y) % 2 == 0 {
							[1.0, 0.0, 1.0]
						} else {
							[0.0, 0.94, 0.06]
						}
					},
					2 => [
						(x % 256) as f32 / 255.0,
						(y % 256) as f32 / 255.0,
						((x + y) % 256) as f32 / 255.0,
					],
					_ => [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0, 0.0], [0.2, 0.2, 0.2]][(x % 4) as usize],
				};
				match format {
					vk::Format::R8G8B8A8_UNORM => {
						bytes.extend(rgb.map(|c| (c * 255.0).round() as u8).into_iter().chain([255]))
					},
					vk::Format::B8G8R8A8_UNORM => {
						let [r, g, b] = rgb.map(|c| (c * 255.0).round() as u8);
						bytes.extend([b, g, r, (rng.next() & 0xff) as u8]);
					},
					vk::Format::A2B10G10R10_UNORM_PACK32 | vk::Format::A2R10G10B10_UNORM_PACK32 => {
						let [r, g, b] = rgb.map(|c| (c * 1023.0).round() as u32);
						let (low, high) = if format == vk::Format::A2B10G10R10_UNORM_PACK32 {
							(r, b)
						} else {
							(b, r)
						};
						bytes.extend((low | (g << 10) | (high << 20) | ((rng.next() & 3) << 30)).to_le_bytes());
					},
					_ => {
						// scRGB-like values, including highlights above 1.0.
						let scale = 1.0 + (rng.next() % 3) as f32;
						for c in rgb
							.map(|c| ((c * scale * 1024.0).round() / 1024.0).min(3.99))
							.into_iter()
							.chain([1.0])
						{
							bytes.extend(f32_to_half(c).to_le_bytes());
						}
					},
				}
			}
		}
		bytes
	}

	/// A CPU-texel or imported layer with its reference sampler.
	struct TestLayer {
		x: i32,
		y: i32,
		width: u32,
		height: u32,
		opacity: f32,
		opaque: bool,
		/// Premultiplied RGBA per texel, as the GPU samples it.
		texel: Box<dyn Fn(u32, u32) -> [f32; 4]>,
	}

	/// Late composition in the source encoding, as GLES blends it.
	fn composite(rgb: [f32; 3], (x, y): (u32, u32), layers: &[TestLayer], color: Color) -> [f32; 3] {
		let mut dst = match color.space {
			ColorSpace::AutoHdr(itm) => reference::auto_hdr_signal(rgb.map(f64::from), itm),
			ColorSpace::AutoHdrHlg(itm, source) => reference::hlg_itm_display(rgb.map(f64::from), itm, source),
			ColorSpace::Hlg(source) => {
				reference::hlg_source_display(rgb.map(f64::from), source, f64::from(color.sdr_white_nits))
			},
			_ => rgb.map(f64::from),
		};
		for layer in layers {
			let (rx, ry) = (x as i32 - layer.x, y as i32 - layer.y);
			if rx < 0 || ry < 0 || rx >= layer.width as i32 || ry >= layer.height as i32 {
				continue;
			}
			let mut o = layer.texel(rx as u32, ry as u32).map(f64::from);
			if layer.opaque {
				o[3] = 1.0;
			}
			let o = reference::layer_signal(o, color).map(|c| c * f64::from(layer.opacity));
			for c in 0..3 {
				dst[c] = o[c] + dst[c] * (1.0 - o[3]);
			}
		}
		if matches!(color.space, ColorSpace::AutoHdrHlg(..) | ColorSpace::Hlg(_)) {
			dst = reference::display_to_hlg(dst);
		}
		dst.map(|c| c as f32)
	}

	impl TestLayer {
		fn texel(&self, x: u32, y: u32) -> [f32; 4] {
			(self.texel)(x, y)
		}
	}

	/// One converter run compared with the reference.
	struct Case {
		format: ConvertFormat,
		frame: (u32, u32),
		extent: (u32, u32),
		color: Color,
		source_format: vk::Format,
		source_extent: (u32, u32),
	}

	/// Rows compared for a frame: all of them up to ~4 MP, else a sample
	/// including every edge and padding row. Both rows of a 4:2:0 pair are
	/// selected together.
	fn rows(extent: (u32, u32)) -> impl Fn(u32) -> bool {
		let all = u64::from(extent.0) * u64::from(extent.1) <= 4_000_000;
		let height = extent.1;
		move |y| {
			let pair = y & !1;
			all || pair < 4 || pair + 8 >= height || pair % 98 == 0
		}
	}

	/// Convert into a buffer primed with a sentinel so unwritten samples fail.
	fn converted_planes(
		context: &VideoContext,
		case: &Case,
		source: &DmaBufImport,
		layers: &Layers<'_>,
		first_use: bool,
	) -> Result<reference::Planes, String> {
		let mut converter = InputConverter::create(
			context.clone(),
			ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame: case.frame,
				extent: case.extent,
				format: case.format,
				row_alignment: 4,
				color_space: case.color.space,
				full_range: case.color.full_range,
			},
			true,
		)?;
		converter.set_color(case.color.space, case.color.full_range, case.color.sdr_white_nits);
		converter.set_chroma_siting(case.color.siting);
		// SAFETY: host-coherent mapping of the whole buffer; no GPU work uses it.
		unsafe { std::ptr::write_bytes(converter.readback.cast_mut(), 0xa5, converter.layout.size as usize) };
		let view = converter.source_view(source, case.source_format)?;
		converter
			.convert_to_host(
				&SourceBinding {
					image: source.image(),
					view,
					extent: case.source_extent,
					scaled: false,
					first_use,
				},
				layers,
			)
			.map_err(|e| format!("dispatch: {e}"))?;
		converter.layout.read_planes(converter.readback())
	}

	fn check(
		context: &VideoContext,
		case: &Case,
		source: &DmaBufImport,
		bytes: &[u8],
		layers: (&Layers<'_>, &[TestLayer]),
	) -> Result<reference::Agreement, String> {
		check_use(context, case, source, bytes, layers, false)
	}

	fn check_use(
		context: &VideoContext,
		case: &Case,
		source: &DmaBufImport,
		bytes: &[u8],
		layers: (&Layers<'_>, &[TestLayer]),
		first_use: bool,
	) -> Result<reference::Agreement, String> {
		let actual = converted_planes(context, case, source, layers.0, first_use)?;
		let texel_size = texel_bytes(case.source_format);
		let (sw, sh) = case.source_extent;
		let rgb = |x: u32, y: u32| {
			let (sx, sy) = (x.min(sw - 1), y.min(sh - 1));
			let offset = (sy as usize * sw as usize + sx as usize) * texel_size;
			composite(
				decode_texel(case.source_format, &bytes[offset..offset + texel_size]),
				(x, y),
				layers.1,
				case.color,
			)
		};
		let row = rows(case.extent);
		let comparison = if matches!(
			case.color.space,
			ColorSpace::AutoHdr(_) | ColorSpace::AutoHdrHlg(..) | ColorSpace::Hlg(_)
		) {
			Color {
				space: ColorSpace::Bt2020,
				..case.color
			}
		} else {
			case.color
		};
		let expected = reference::convert(case.format, comparison, case.frame, case.extent, &rgb, &row);
		reference::compare(&expected, &actual, 1, &row)
	}

	/// A modifier of `format` with its plane count, for images that a game
	/// renders to and the converter samples.
	fn modifiers(context: &VideoContext, format: vk::Format) -> Vec<(u64, u32)> {
		let query = |list: &mut vk::DrmFormatModifierPropertiesListEXT<'_>| {
			let mut props = vk::FormatProperties2::default().push(list);
			// SAFETY: a plain query with a live output chain.
			unsafe {
				context.instance().get_physical_device_format_properties2(
					context.physical_device(),
					format,
					&mut props,
				);
			}
		};
		let mut count = vk::DrmFormatModifierPropertiesListEXT::default();
		query(&mut count);
		let mut found = vec![vk::DrmFormatModifierPropertiesEXT::default(); count.drm_format_modifier_count as usize];
		query(&mut vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut found));
		let needed = vk::FormatFeatureFlags::SAMPLED_IMAGE
			| vk::FormatFeatureFlags::TRANSFER_DST
			| vk::FormatFeatureFlags::COLOR_ATTACHMENT;
		found
			.iter()
			.filter(|m| m.drm_format_modifier_tiling_features.contains(needed))
			.map(|m| (m.drm_format_modifier, m.drm_format_modifier_plane_count))
			.collect()
	}

	/// Render a picture as a game does, release it to a foreign reader and
	/// export it: a clear over the whole image, which compression stores as
	/// metadata only, then `bytes` over its lower half if given.
	fn foreign_picture(
		context: &VideoContext,
		(w, h): (u32, u32),
		format: vk::Format,
		(modifier, plane_count): (u64, u32),
		clear: [f32; 4],
		lower_half: Option<&[u8]>,
	) -> Result<(DmaBufImport, Vec<DmaBufPlane>, std::os::fd::OwnedFd), String> {
		let device = context.device();
		let modifiers = [modifier];
		let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
		let mut external =
			vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(format)
			.extent(vk::Extent3D {
				width: w,
				height: h,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
			.usage(
				vk::ImageUsageFlags::SAMPLED
					| vk::ImageUsageFlags::TRANSFER_DST
					| vk::ImageUsageFlags::COLOR_ATTACHMENT,
			)
			.push(&mut list)
			.push(&mut external);
		// SAFETY: test-owned objects on a live device; `submit_to` waits for
		// the GPU before anything is freed.
		let (image, memory, fd, planes) = unsafe {
			let image = device.create_image(&info, None).map_err(|e| format!("image: {e}"))?;
			let req = device.get_image_memory_requirements(image);
			let ty = find_memory_type(context, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
				.map_err(|e| format!("memory type: {e:?}"))?;
			let mut export =
				vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
			let memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(req.size)
						.memory_type_index(ty)
						.push(&mut export)
						.push(&mut dedicated),
					None,
				)
				.map_err(|e| format!("memory: {e}"))?;
			device
				.bind_image_memory(image, memory, 0)
				.map_err(|e| format!("bind: {e}"))?;
			let fd = ash::khr::external_memory_fd::Device::load(context.instance(), device)
				.get_memory_fd(
					&vk::MemoryGetFdInfoKHR::default()
						.memory(memory)
						.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
				)
				.map_err(|e| format!("export: {e}"))?;
			let planes: Vec<DmaBufPlane> = (0..plane_count)
				.map(|plane| {
					let aspect = [
						vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
						vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
						vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
						vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
					][plane as usize];
					let layout =
						device.get_image_subresource_layout(image, vk::ImageSubresource::default().aspect_mask(aspect));
					DmaBufPlane {
						fd,
						offset: layout.offset as u32,
						stride: layout.row_pitch as u32,
						modifier,
					}
				})
				.collect();
			(
				image,
				memory,
				<std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd),
				planes,
			)
		};
		let staging = lower_half.map(|bytes| {
			let staging = host_buffer(context, bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC);
			// SAFETY: the mapping holds bytes.len() bytes.
			unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), staging.2, bytes.len()) };
			staging
		});
		let (family, queue) = (context.graphics_queue_family(), context.graphics_queue());
		let color = vk::ImageAspectFlags::COLOR;
		submit_to(context, (family, queue), |cmd| unsafe {
			let start = image_barrier(
				image,
				vk::ImageLayout::UNDEFINED,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				color,
			);
			barrier(context, cmd, &[start]);
			device.cmd_clear_color_image(
				cmd,
				image,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				&vk::ClearColorValue { float32: clear },
				&[color_range()],
			);
			if let Some(staging) = &staging {
				let written = image_barrier(
					image,
					vk::ImageLayout::TRANSFER_DST_OPTIMAL,
					vk::ImageLayout::TRANSFER_DST_OPTIMAL,
					color,
				);
				barrier(context, cmd, &[written]);
				device.cmd_copy_buffer_to_image(
					cmd,
					staging.0,
					image,
					vk::ImageLayout::TRANSFER_DST_OPTIMAL,
					&[vk::BufferImageCopy {
						image_subresource: vk::ImageSubresourceLayers {
							aspect_mask: color,
							mip_level: 0,
							base_array_layer: 0,
							layer_count: 1,
						},
						image_offset: vk::Offset3D {
							x: 0,
							y: (h / 2) as i32,
							z: 0,
						},
						image_extent: vk::Extent3D {
							width: w,
							height: h - h / 2,
							depth: 1,
						},
						..Default::default()
					}],
				);
			}
			let release = image_barrier(
				image,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				vk::ImageLayout::GENERAL,
				color,
			)
			.src_queue_family_index(family)
			.dst_queue_family_index(dmabuf_producer_family(context.has_queue_family_foreign()));
			barrier(context, cmd, &[release]);
		});
		if let Some(staging) = staging {
			free_buffer(context, staging);
		}
		Ok((DmaBufImport::for_test(context.clone(), image, memory, w, h), planes, fd))
	}

	pub(super) fn first_reads() {
		let context = context();
		eprintln!("device: {}", device_name(&context));
		let importer = DmaBufImporter::new(context.clone());
		let (mut failures, mut rng, mut read) = (Vec::new(), Rng(0xf1), 0);
		let format = vk::Format::B8G8R8A8_UNORM;
		let (w, h) = (1280u32, 720u32);
		let upper = (w * (h / 2) * 4) as usize;
		for modifier in modifiers(&context, format) {
			for lower_half in [false, true] {
				// BGRA code values 51, 102, 204: exact in 8 bits.
				let mut bytes = [51u8, 102, 204, 255].repeat((w * h) as usize);
				if lower_half {
					let detail = pattern(&mut rng, format, (w, h));
					bytes[upper..].copy_from_slice(&detail[upper..]);
				}
				let label = format!(
					"modifier {:#018x}, {} planes, {}",
					modifier.0,
					modifier.1,
					if lower_half { "half detailed" } else { "one color" }
				);
				let picture = foreign_picture(
					&context,
					(w, h),
					format,
					modifier,
					[0.8, 0.4, 0.2, 1.0],
					lower_half.then(|| &bytes[upper..]),
				);
				let (_owner, planes, _fd) = match picture {
					Ok(picture) => picture,
					Err(e) => {
						eprintln!("{label}: skipped, {e}");
						continue;
					},
				};
				let case = Case {
					frame: (w, h),
					extent: tight_extent(ConvertFormat::Nv12, (w, h)),
					format: ConvertFormat::Nv12,
					source_format: format,
					source_extent: (w, h),
					color: BT709_LIMITED,
				};
				// Production imports a buffer again for every frame.
				for frame in 1..=2 {
					let result = importer
						.import(w, h, format, &planes)
						.and_then(|import| check_use(&context, &case, &import, &bytes, (&[None, None], &[]), true));
					assert_agreement(&format!("{label}, frame {frame}"), result, &mut failures);
				}
				read += 1;
			}
		}
		assert!(read > 0, "no modifier could be exported and read");
		assert!(failures.is_empty(), "{}", failures.join("\n"));
	}

	/// At most this share of samples may sit on the other side of a rounding
	/// boundary (f32 GPU vs f64 reference); anything systematic fails.
	fn assert_agreement(label: &str, result: Result<reference::Agreement, String>, failures: &mut Vec<String>) {
		match result {
			Ok(agreement) => {
				eprintln!(
					"{label}: {} of {} samples differ by one",
					agreement.differing, agreement.compared
				);
				if agreement.differing * 200 > agreement.compared.max(1) {
					failures.push(format!("{label}: {} one-code differences", agreement.differing));
				}
			},
			Err(e) => {
				eprintln!("{label}: FAILED {e}");
				failures.push(format!("{label}: {e}"));
			},
		}
	}

	pub(super) fn reference_matrix() {
		let context = context();
		eprintln!("device: {}", device_name(&context));
		let mut failures = Vec::new();
		let mut rng = Rng(0x5eed);

		// Self-check of every format through the production constructor.
		for format in FORMATS {
			let extent = tight_extent(format, (1365, 767));
			let started = std::time::Instant::now();
			let created = InputConverter::create(
				context.clone(),
				ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame: (1365, 767),
					extent,
					format,
					row_alignment: 4,
					color_space: ColorSpace::Bt709,
					full_range: false,
				},
				false,
			);
			let create = started.elapsed();
			drop(created);
			let started = std::time::Instant::now();
			let checked = self_check(
				&context,
				ConversionQueueMode::Auto,
				format,
				&[(ColorSpace::Bt709, false)],
			);
			eprintln!(
				"{format:?}: converter creation {:.2} ms, self-check {:.2} ms",
				create.as_secs_f64() * 1e3,
				started.elapsed().as_secs_f64() * 1e3
			);
			if let Err(e) = checked {
				failures.push(format!("{format:?} self-check: {e}"));
			}
			if format.bit_depth() == 10 {
				// What a stream adds for SDR content and Auto HDR, next to its
				// own conversion.
				let config = ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame: (1365, 767),
					extent,
					format,
					row_alignment: 4,
					color_space: ColorSpace::Bt2020,
					full_range: false,
				};
				let started = std::time::Instant::now();
				let base = self_check(&context, config.queue, format, &[(config.color_space, false)]);
				let base_time = started.elapsed();
				let started = std::time::Instant::now();
				let stream = super::super::self_check::check_stream(&context, config, false);
				eprintln!(
					"{format:?}: HDR10 self-check {:.2} ms, with SDR and Auto HDR {:.2} ms",
					base_time.as_secs_f64() * 1e3,
					started.elapsed().as_secs_f64() * 1e3
				);
				if base.is_err() || !matches!(stream, Ok(Ok(()))) {
					failures.push(format!("{format:?} HDR10 self-check: {base:?} {stream:?}"));
				}
			}
			if let Err(e) = InputConverter::new(
				context.clone(),
				ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame: (1365, 767),
					extent,
					format,
					row_alignment: 4,
					color_space: ColorSpace::Bt709,
					full_range: false,
				},
			) {
				failures.push(format!("{format:?} self-check: {e}"));
			}
		}

		// Dimension matrix, BT.709 limited, RGBA8 source.
		let mut frames = vec![
			(1, 1),
			(2, 2),
			(3, 5),
			(5, 7),
			(4, 2),
			(7, 3),
			(33, 17),
			(1366, 768),
			(1920, 1081),
			(1365, 767),
			(1920, 1080),
			(2560, 1440),
			(3440, 1440),
			(2880, 1920),
			(3840, 2160),
			(7680, 4320),
		];
		for _ in 0..10 {
			// Around workgroup (32x16 px), chroma and row-alignment boundaries.
			let near = |rng: &mut Rng, unit: u32, max: u32| (1 + rng.next() % (max / unit)) * unit + rng.next() % 3 - 1;
			frames.push((near(&mut rng, 32, 2048).max(1), near(&mut rng, 16, 1200).max(1)));
		}
		for &frame in &frames {
			let source = pattern(&mut rng, vk::Format::R8G8B8A8_UNORM, frame);
			let image = source_image(&context, frame, vk::Format::R8G8B8A8_UNORM, &source);
			for format in FORMATS {
				// Tight extent, and a codec-padded one (edge replication).
				let mut extents = vec![tight_extent(format, frame)];
				let padded = conversion_extent(Codec::AV1, frame.0, frame.1).unwrap();
				if padded != extents[0] && u64::from(padded.0) * u64::from(padded.1) <= 40_000_000 {
					extents.push(padded);
				}
				for extent in extents {
					let case = Case {
						format,
						frame,
						extent,
						color: BT709_LIMITED,
						source_format: vk::Format::R8G8B8A8_UNORM,
						source_extent: frame,
					};
					let label = format!("{format:?} {}x{} -> {}x{}", frame.0, frame.1, extent.0, extent.1);
					match check(&context, &case, &image, &source, (&[None, None], &[])) {
						Err(e) if e.contains("storage buffer") || e.contains("workgroups") => {
							eprintln!("{label}: skipped, beyond this GPU's limits: {e}");
						},
						result => assert_agreement(&label, result, &mut failures),
					}
				}
			}
		}

		// Every source format x color conversion x range, at an odd extent.
		let frame = (257, 131);
		for source_format in SOURCE_FORMATS {
			let source = pattern(&mut rng, source_format, frame);
			let image = source_image(&context, frame, source_format, &source);
			for format in FORMATS {
				for space in [
					ColorSpace::Bt709,
					ColorSpace::Bt2020,
					ColorSpace::SrgbToBt2020Pq,
					ColorSpace::Bt709LinearToBt2020Pq,
					ColorSpace::Gamma22ToSrgb,
					ColorSpace::Bt1886ToSrgb,
					ColorSpace::Bt601,
					ColorSpace::Gamma22ToSrgbBt601,
					ColorSpace::Bt1886ToSrgbBt601,
				] {
					for full_range in [false, true] {
						for siting in [ChromaSiting::Center, ChromaSiting::Left] {
							if siting == ChromaSiting::Left && !format.subsampled() {
								continue;
							}
							let case = Case {
								format,
								frame,
								extent: tight_extent(format, frame),
								color: Color {
									space,
									full_range,
									sdr_white_nits: if space == ColorSpace::Bt709LinearToBt2020Pq {
										80.0
									} else {
										203.0
									},
									siting,
								},
								source_format,
								source_extent: frame,
							};
							let label =
								format!("{format:?} {source_format:?} {space:?} full={full_range} {siting:?} chroma");
							assert_agreement(
								&label,
								check(&context, &case, &image, &source, (&[None, None], &[])),
								&mut failures,
							);
						}
					}
				}
			}
		}

		// A source smaller than the frame (capture raced an extent change).
		let source = pattern(&mut rng, vk::Format::B8G8R8A8_UNORM, (100, 50));
		let image = source_image(&context, (100, 50), vk::Format::B8G8R8A8_UNORM, &source);
		for format in FORMATS {
			let case = Case {
				format,
				frame: (121, 61),
				extent: tight_extent(format, (121, 61)),
				color: BT709_LIMITED,
				source_format: vk::Format::B8G8R8A8_UNORM,
				source_extent: (100, 50),
			};
			assert_agreement(
				&format!("{format:?} 100x50 source in 121x61 frame"),
				check(&context, &case, &image, &source, (&[None, None], &[])),
				&mut failures,
			);
		}

		use crate::session::capture::frame::FrameColorSpace::*;
		for (transfer, source_format) in [
			(Srgb, vk::Format::R8G8B8A8_UNORM),
			(Gamma22, vk::Format::R8G8B8A8_UNORM),
			(Bt1886, vk::Format::R8G8B8A8_UNORM),
			(Bt2020Pq, vk::Format::A2B10G10R10_UNORM_PACK32),
			(ScrgbLinear, vk::Format::R16G16B16A16_SFLOAT),
		] {
			let source = pattern(&mut rng, source_format, frame);
			let image = source_image(&context, frame, source_format, &source);
			for full_range in [false, true] {
				let case = Case {
					format: ConvertFormat::P010,
					frame,
					extent: tight_extent(ConvertFormat::P010, frame),
					color: Color {
						space: ColorSpace::Hlg(transfer),
						full_range,
						..BT709_LIMITED
					},
					source_format,
					source_extent: frame,
				};
				assert_agreement(
					&format!("HLG from {transfer:?} full={full_range}"),
					check(&context, &case, &image, &source, (&[None, None], &[])),
					&mut failures,
				);
			}
		}

		layers_at_frame_edges(&context, &mut rng, &mut failures);
		copy_into_planar_images(&context, &mut rng, &mut failures);
		write_external_planes(&context, &mut rng, &mut failures);
		scaled_sources(&context, &mut rng, &mut failures);
		assert!(failures.is_empty(), "converter mismatches: {failures:#?}");
	}

	/// The scaled path (`ExportedFrame::scale_to_stream`): at an
	/// exact 2:1 downscale the four bilinear taps fall on texel centers, so
	/// every output pixel is the box average of its 2x2 source texels, for
	/// odd frames and every output format; a source of another aspect ratio
	/// keeps it, centered between black bars.
	fn scaled_sources(context: &VideoContext, rng: &mut Rng, failures: &mut Vec<String>) {
		// Same aspect ratio (fills the frame), then a 4:1 source letterboxed
		// into 16:9 (black bars above and below the 320x80 viewport).
		for (frame, source_extent) in [((321, 181), (642, 362)), ((320, 180), (640, 160))] {
			let viewport = crate::session::capture::frame::fit_viewport(source_extent, frame);
			let source_format = vk::Format::B8G8R8A8_UNORM;
			let bytes = pattern(rng, source_format, source_extent);
			let image = source_image(context, source_extent, source_format, &bytes);
			let texel_size = texel_bytes(source_format);
			let texel = |x: u32, y: u32| {
				let offset = (y as usize * source_extent.0 as usize + x as usize) * texel_size;
				decode_texel(source_format, &bytes[offset..offset + texel_size])
			};
			for format in FORMATS {
				let extent = tight_extent(format, frame);
				let label = format!(
					"{format:?} scaled {}x{} -> {}x{} (viewport {viewport:?})",
					source_extent.0, source_extent.1, frame.0, frame.1
				);
				let result = (|| -> Result<reference::Agreement, String> {
					let mut converter = InputConverter::create(
						context.clone(),
						ConverterConfig {
							queue: ConversionQueueMode::Auto,
							frame,
							extent,
							format,
							row_alignment: 4,
							color_space: BT709_LIMITED.space,
							full_range: BT709_LIMITED.full_range,
						},
						true,
					)?;
					let view = converter.source_view(&image, source_format)?;
					converter
						.convert_to_host(
							&SourceBinding {
								image: image.image(),
								view,
								extent: source_extent,
								scaled: true,
								first_use: false,
							},
							&[None, None],
						)
						.map_err(|e| format!("dispatch: {e}"))?;
					let actual = converter.layout.read_planes(converter.readback())?;
					let (vx, vy, vw, vh) = viewport;
					let rgb = |x: u32, y: u32| {
						// Padding replicates the frame's edge pixel.
						let (x, y) = (x.min(frame.0 - 1), y.min(frame.1 - 1));
						if x < vx || y < vy || x >= vx + vw || y >= vy + vh {
							return [0.0; 3];
						}
						let (x, y) = (x - vx, y - vy);
						let taps = [
							texel(2 * x, 2 * y),
							texel(2 * x + 1, 2 * y),
							texel(2 * x, 2 * y + 1),
							texel(2 * x + 1, 2 * y + 1),
						];
						std::array::from_fn(|c| taps.iter().map(|t| t[c]).sum::<f32>() / 4.0)
					};
					let row = rows(extent);
					let expected = reference::convert(format, BT709_LIMITED, frame, extent, &rgb, &row);
					reference::compare(&expected, &actual, 1, &row)
				})();
				assert_agreement(&label, result, failures);
			}
		}
	}

	/// A notification (imported BGRX, alpha ignored, 75% window opacity)
	/// clipped by the right edge and a cursor with every alpha level clipped by
	/// the bottom-left corner of an odd-sized frame, so both reach the
	/// replicated padding.
	fn layers_at_frame_edges(context: &VideoContext, rng: &mut Rng, failures: &mut Vec<String>) {
		let frame = (1365u32, 767u32);
		let source = pattern(rng, vk::Format::R8G8B8A8_UNORM, frame);
		let image = source_image(context, frame, vk::Format::R8G8B8A8_UNORM, &source);
		let (cw, ch) = (32u32, 24u32);
		let mut cursor = vec![0u8; (cw * ch * 4) as usize];
		for (i, texel) in cursor.as_chunks_mut::<4>().0.iter_mut().enumerate() {
			let a = ((i * 7) % 256) as u8;
			for channel in &mut texel[..3] {
				*channel = (rng.next() % (u32::from(a) + 1)) as u8;
			}
			texel[3] = a;
		}
		let (nw, nh) = (120u32, 60u32);
		let notification: Vec<u8> = (0..nw * nh * 4).map(|_| rng.next() as u8).collect();
		let notification_image = source_image(context, (nw, nh), vk::Format::B8G8R8A8_UNORM, &notification);
		let cursor_image = OverlayImage {
			generation: 1,
			width: cw,
			height: ch,
			format: OverlayFormat::Rgba8,
			pixels: cursor.clone().into_boxed_slice(),
		};
		let (nx, ny, cx, cy) = (frame.0 as i32 - 70, 30, -5, frame.1 as i32 - 10);
		let reference_layers = [
			TestLayer {
				x: nx,
				y: ny,
				width: nw,
				height: nh,
				opacity: 0.75,
				opaque: true,
				texel: Box::new(move |x, y| {
					let t = &notification[((y * nw + x) * 4) as usize..][..4];
					[t[2], t[1], t[0], t[3]].map(|c| f32::from(c) / 255.0)
				}),
			},
			TestLayer {
				x: cx,
				y: cy,
				width: cw,
				height: ch,
				opacity: 1.0,
				opaque: false,
				texel: Box::new(move |x, y| {
					let t = &cursor[((y * cw + x) * 4) as usize..][..4];
					[t[0], t[1], t[2], t[3]].map(|c| f32::from(c) / 255.0)
				}),
			},
		];
		let layers: Layers<'_> = [
			Some(Layer {
				input: LayerInput::Imported {
					import: &notification_image,
					format: vk::Format::B8G8R8A8_UNORM,
					first_use: false,
					opaque: true,
				},
				x: nx,
				y: ny,
				width: nw,
				height: nh,
				opacity: 0.75,
			}),
			Some(Layer {
				input: LayerInput::Pixels(&cursor_image),
				x: cx,
				y: cy,
				width: cw,
				height: ch,
				opacity: 1.0,
			}),
		];
		let pq = Color {
			space: ColorSpace::Bt2020,
			full_range: true,
			..BT709_LIMITED
		};
		for format in FORMATS {
			for (color, label) in [(BT709_LIMITED, "SDR"), (pq, "PQ")] {
				let case = Case {
					format,
					frame,
					extent: conversion_extent(Codec::H264, frame.0, frame.1).unwrap(),
					color,
					source_format: vk::Format::R8G8B8A8_UNORM,
					source_extent: frame,
				};
				assert_agreement(
					&format!("{format:?} notification + cursor at the edges of 1365x767 over {label}"),
					check(context, &case, &image, &source, (&layers, &reference_layers)),
					failures,
				);
			}
		}
	}

	/// A planar image with the usage of an encoder input plus readback, and
	/// optional per-plane `STORAGE` views for direct compute conversion.
	struct PlanarImage {
		image: vk::Image,
		memory: vk::DeviceMemory,
		storage_views: Option<[vk::ImageView; 2]>,
		context: VideoContext,
	}
	impl Drop for PlanarImage {
		fn drop(&mut self) {
			// SAFETY: every submission using it completed.
			unsafe {
				if let Some(views) = self.storage_views.take() {
					for view in views {
						self.context.device().destroy_image_view(view, None);
					}
				}
				self.context.device().destroy_image(self.image, None);
				self.context.device().free_memory(self.memory, None);
			}
		}
	}

	fn planar_image(
		context: &VideoContext,
		(w, h): (u32, u32),
		format: vk::Format,
		with_storage: bool,
	) -> Option<PlanarImage> {
		use ash::vk::TaggedStructure;
		let device = context.device();
		let plane_formats = match format {
			vk::Format::G8_B8R8_2PLANE_420_UNORM | vk::Format::G8_B8R8_2PLANE_444_UNORM => {
				[vk::Format::R8_UINT, vk::Format::R8G8_UINT]
			},
			vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
			| vk::Format::G10X6_B10X6R10X6_2PLANE_444_UNORM_3PACK16 => [vk::Format::R16_UINT, vk::Format::R16G16_UINT],
			_ => return None,
		};
		let mut usage = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC;
		let mut flags = vk::ImageCreateFlags::empty();
		if with_storage {
			for fmt in plane_formats {
				let props = unsafe {
					context
						.instance()
						.get_physical_device_format_properties(context.physical_device(), fmt)
				};
				if !props
					.optimal_tiling_features
					.contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
				{
					return None;
				}
			}
			usage |= vk::ImageUsageFlags::STORAGE;
			flags |= vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE;
		}
		// SAFETY: plain physical-device query; creating an unsupported format
		// is invalid usage (and crashes some drivers).
		let _ = unsafe {
			context.instance().get_physical_device_image_format_properties(
				context.physical_device(),
				format,
				vk::ImageType::TYPE_2D,
				vk::ImageTiling::OPTIMAL,
				usage,
				flags,
			)
		}
		.ok()?;
		let view_formats = [format, plane_formats[0], plane_formats[1]];
		let mut format_list = vk::ImageFormatListCreateInfo::default().view_formats(&view_formats);
		// SAFETY: test-owned objects.
		unsafe {
			let mut create_info = vk::ImageCreateInfo::default()
				.flags(flags)
				.image_type(vk::ImageType::TYPE_2D)
				.format(format)
				.extent(vk::Extent3D {
					width: w,
					height: h,
					depth: 1,
				})
				.mip_levels(1)
				.array_layers(1)
				.samples(vk::SampleCountFlags::TYPE_1)
				.tiling(vk::ImageTiling::OPTIMAL)
				.usage(usage)
				.initial_layout(vk::ImageLayout::UNDEFINED);
			if with_storage {
				create_info = create_info.push(&mut format_list);
			}
			let image = device.create_image(&create_info, None).ok()?;
			let req = device.get_image_memory_requirements(image);
			let ty = find_memory_type(context, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL).ok()?;
			let memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(req.size)
						.memory_type_index(ty),
					None,
				)
				.ok()?;
			device.bind_image_memory(image, memory, 0).ok()?;
			let mut planar = PlanarImage {
				image,
				memory,
				storage_views: None,
				context: context.clone(),
			};
			if with_storage {
				let make_view = |fmt, aspect| {
					let mut u = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
					device.create_image_view(
						&vk::ImageViewCreateInfo::default()
							.push(&mut u)
							.image(image)
							.view_type(vk::ImageViewType::TYPE_2D)
							.format(fmt)
							.subresource_range(vk::ImageSubresourceRange {
								aspect_mask: aspect,
								base_mip_level: 0,
								level_count: 1,
								base_array_layer: 0,
								layer_count: 1,
							}),
						None,
					)
				};
				let v0 = make_view(plane_formats[0], vk::ImageAspectFlags::PLANE_0).ok()?;
				let v1 = match make_view(plane_formats[1], vk::ImageAspectFlags::PLANE_1) {
					Ok(v) => v,
					Err(_) => {
						device.destroy_image_view(v0, None);
						return None;
					},
				};
				planar.storage_views = Some([v0, v1]);
			}
			Some(planar)
		}
	}

	/// The production copy regions and direct-storage writes touch exactly the
	/// conversion extent of a (larger, coded-size) planar image: read both
	/// planes back and compare them with the reference, and the untouched
	/// padding with its sentinel.
	fn copy_into_planar_images(context: &VideoContext, rng: &mut Rng, failures: &mut Vec<String>) {
		for with_storage in [false, true] {
			let mode = if with_storage { "direct-storage" } else { "copied" };
			// `Bt2020`: a cursor over a PQ source, the HDR game case.
			for (format, frame, image_extent, space) in [
				(ConvertFormat::Nv12, (1366, 768), (1376, 768), ColorSpace::Bt709),
				(ConvertFormat::Nv12, (1920, 1080), (1920, 1088), ColorSpace::Bt709),
				(ConvertFormat::P010, (1365, 767), (1408, 768), ColorSpace::Bt709),
				(ConvertFormat::P010, (1365, 767), (1408, 768), ColorSpace::Bt2020),
				(ConvertFormat::P010, (3, 5), (64, 64), ColorSpace::Bt709),
				(ConvertFormat::Yuv444, (1365, 767), (1376, 768), ColorSpace::Bt709),
				(ConvertFormat::Yuv444P10, (5, 7), (16, 16), ColorSpace::Bt709),
				// A client that asked for Rec.601.
				(ConvertFormat::Nv12, (1366, 768), (1376, 768), ColorSpace::Bt601),
				(
					ConvertFormat::P010,
					(1365, 767),
					(1408, 768),
					ColorSpace::Gamma22ToSrgbBt601,
				),
				(
					ConvertFormat::Yuv444,
					(1365, 767),
					(1376, 768),
					ColorSpace::Bt1886ToSrgbBt601,
				),
			] {
				let pq_cursor = space == ColorSpace::Bt2020;
				let label = format!(
					"{format:?} {}x{} {mode} into {}x{}{}",
					frame.0,
					frame.1,
					image_extent.0,
					image_extent.1,
					match space {
						ColorSpace::Bt709 => String::new(),
						ColorSpace::Bt2020 => " with a cursor over PQ".to_string(),
						space => format!(" as {space:?}"),
					}
				);
				let Some(target) = planar_image(context, image_extent, vulkan_format(format), with_storage) else {
					eprintln!("{label}: skipped, {:?} images unsupported", vulkan_format(format));
					continue;
				};
				let source_bytes = pattern(rng, vk::Format::R8G8B8A8_UNORM, frame);
				let source = source_image(context, frame, vk::Format::R8G8B8A8_UNORM, &source_bytes);
				let extent = tight_extent(format, frame);
				let image_layout = Layout::new(format, image_extent).unwrap();
				// Fill the whole image with a sentinel through the layout's own
				// regions over the image extent.
				let sentinel = host_buffer(context, image_layout.size, vk::BufferUsageFlags::TRANSFER_SRC);
				// SAFETY: host-coherent mapping of `size` bytes.
				unsafe { std::ptr::write_bytes(sentinel.2, 0x5a, image_layout.size as usize) };
				submit(context, |cmd| unsafe {
					let all = vk::ImageAspectFlags::COLOR;
					barrier(
						context,
						cmd,
						&[image_barrier(
							target.image,
							vk::ImageLayout::UNDEFINED,
							vk::ImageLayout::TRANSFER_DST_OPTIMAL,
							all,
						)],
					);
					context.device().cmd_copy_buffer_to_image(
						cmd,
						sentinel.0,
						target.image,
						vk::ImageLayout::TRANSFER_DST_OPTIMAL,
						&image_layout.copy_regions(),
					);
					barrier(
						context,
						cmd,
						&[image_barrier(
							target.image,
							vk::ImageLayout::TRANSFER_DST_OPTIMAL,
							vk::ImageLayout::GENERAL,
							all,
						)],
					);
				});
				free_buffer(context, sentinel);

				let color = Color {
					space,
					full_range: pq_cursor,
					..BT709_LIMITED
				};
				let mut converter = InputConverter::new(
					context.clone(),
					ConverterConfig {
						queue: ConversionQueueMode::Auto,
						frame,
						extent,
						format,
						row_alignment: 4,
						color_space: color.space,
						full_range: color.full_range,
					},
				)
				.unwrap();
				converter.set_color(color.space, color.full_range, color.sdr_white_nits);
				// A 32x24 cursor with every alpha, straddling the right edge.
				let (cw, ch, cx, cy) = (32u32, 24u32, frame.0 as i32 - 20, 40i32);
				let cursor: Vec<u8> = (0..cw * ch)
					.flat_map(|i| {
						let a = ((i * 11) % 256) as u8;
						let c = (rng.next() % (u32::from(a) + 1)) as u8;
						[c, a / 2, a, a]
					})
					.collect();
				let cursor_image = OverlayImage {
					generation: 1,
					width: cw,
					height: ch,
					format: OverlayFormat::Rgba8,
					pixels: cursor.clone().into_boxed_slice(),
				};
				let layers: Layers<'_> = if pq_cursor {
					[
						None,
						Some(Layer {
							input: LayerInput::Pixels(&cursor_image),
							x: cx,
							y: cy,
							width: cw,
							height: ch,
							opacity: 1.0,
						}),
					]
				} else {
					[None, None]
				};
				let reference_layers: Vec<TestLayer> = if pq_cursor {
					vec![TestLayer {
						x: cx,
						y: cy,
						width: cw,
						height: ch,
						opacity: 1.0,
						opaque: false,
						texel: Box::new(move |x, y| {
							let t = &cursor[((y * cw + x) * 4) as usize..][..4];
							[t[0], t[1], t[2], t[3]].map(|c| f32::from(c) / 255.0)
						}),
					}]
				} else {
					Vec::new()
				};
				converter
					.convert(
						&source,
						vk::Format::R8G8B8A8_UNORM,
						false,
						false,
						&layers,
						Target::Image {
							image: target.image,
							layout: vk::ImageLayout::GENERAL,
							storage_views: target.storage_views,
						},
					)
					.unwrap();
				// Read the whole image back with the image-extent layout.
				let readback = host_buffer(context, image_layout.size, vk::BufferUsageFlags::TRANSFER_DST);
				submit(context, |cmd| unsafe {
					let regions = image_layout.copy_regions();
					context.device().cmd_copy_image_to_buffer(
						cmd,
						target.image,
						vk::ImageLayout::GENERAL,
						readback.0,
						&regions,
					);
				});
				// SAFETY: the copy completed; the mapping holds `size` bytes.
				let bytes = unsafe { std::slice::from_raw_parts(readback.2, image_layout.size as usize) }.to_vec();
				free_buffer(context, readback);
				// `read_planes` rejects the 10-bit sentinel's low bits, so decode the
				// image-extent planes without that check: compare raw samples.
				let actual = decode_lenient(&image_layout, &bytes);
				let rgb = |x: u32, y: u32| {
					let offset = (y as usize * frame.0 as usize + x as usize) * 4;
					composite(
						decode_texel(vk::Format::R8G8B8A8_UNORM, &source_bytes[offset..offset + 4]),
						(x, y),
						&reference_layers,
						color,
					)
				};
				let expected = reference::convert(format, color, frame, extent, &rgb, &|_| true);
				let sentinel_sample: u16 = if image_layout.info.luma_bytes == 2 {
					0x5a5a
				} else {
					0x5a
				};
				let mut mismatches = 0u64;
				let mut sentinel_overwritten = 0u64;
				let (cw, ch) = image_layout.chroma_extent();
				let (ecw, ech) = expected.chroma_extent;
				let shift = if sentinel_sample > 0xff { 6 } else { 0 };
				for y in 0..image_extent.1 {
					for x in 0..image_extent.0 {
						let got = actual.luma[(y * image_extent.0 + x) as usize];
						if x < extent.0 && y < extent.1 {
							let want = expected.luma[(y * extent.0 + x) as usize];
							mismatches += u64::from(want.abs_diff(got >> shift) > 1 || (shift != 0 && got & 0x3f != 0));
						} else {
							sentinel_overwritten += u64::from(got != sentinel_sample);
						}
					}
				}
				for y in 0..ch {
					for x in 0..cw {
						let got = actual.chroma[(y * cw + x) as usize];
						if x < ecw && y < ech {
							let want = expected.chroma[(y * ecw + x) as usize];
							mismatches += u64::from(
								want[0].abs_diff(got[0] >> shift) > 1
									|| want[1].abs_diff(got[1] >> shift) > 1
									|| (shift != 0 && ((got[0] | got[1]) & 0x3f != 0)),
							);
						} else {
							sentinel_overwritten += u64::from(got != [sentinel_sample; 2]);
						}
					}
				}
				eprintln!("{label}: {mismatches} wrong samples, {sentinel_overwritten} padding samples overwritten");
				if mismatches != 0 || sentinel_overwritten != 0 {
					failures.push(format!(
						"{label}: {mismatches} wrong samples, {sentinel_overwritten} padding samples overwritten"
					));
				}
			}
		}
	}

	/// The shader writes the planes of a VA-API surface as the reference has
	/// them, and a replay copies them into the next surface unchanged. Ordinary
	/// images stand in for the surfaces.
	fn write_external_planes(context: &VideoContext, rng: &mut Rng, failures: &mut Vec<String>) {
		if !context.has_queue_family_foreign() {
			eprintln!("external planes: skipped, no foreign queue family");
			return;
		}
		let device = context.device();
		let frame = (1366, 767);
		let extent = (1376, 768);
		for (format, planes) in [
			(ConvertFormat::Nv12, [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM]),
			(ConvertFormat::P010, [vk::Format::R16_UNORM, vk::Format::R16G16_UNORM]),
		] {
			let layout = Layout::new(format, extent).unwrap();
			let usage =
				vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
			// SAFETY: plain physical-device query.
			let supported = planes.iter().all(|&plane| unsafe {
				context
					.instance()
					.get_physical_device_image_format_properties(
						context.physical_device(),
						plane,
						vk::ImageType::TYPE_2D,
						vk::ImageTiling::OPTIMAL,
						usage,
						vk::ImageCreateFlags::empty(),
					)
					.is_ok()
			});
			if !supported {
				eprintln!("{format:?} external planes: skipped, no storage images");
				continue;
			}
			let plane = |format: vk::Format, (width, height): (u32, u32)| {
				let info = vk::ImageCreateInfo::default()
					.image_type(vk::ImageType::TYPE_2D)
					.format(format)
					.extent(vk::Extent3D {
						width,
						height,
						depth: 1,
					})
					.mip_levels(1)
					.array_layers(1)
					.samples(vk::SampleCountFlags::TYPE_1)
					.usage(usage);
				// SAFETY: test-owned objects, destroyed below.
				unsafe {
					let image = device.create_image(&info, None).unwrap();
					let requirements = device.get_image_memory_requirements(image);
					let memory_type = find_memory_type(
						context,
						requirements.memory_type_bits,
						vk::MemoryPropertyFlags::DEVICE_LOCAL,
					)
					.unwrap();
					let allocate = vk::MemoryAllocateInfo::default()
						.allocation_size(requirements.size)
						.memory_type_index(memory_type);
					let memory = device.allocate_memory(&allocate, None).unwrap();
					device.bind_image_memory(image, memory, 0).unwrap();
					let view = vk::ImageViewCreateInfo::default()
						.image(image)
						.view_type(vk::ImageViewType::TYPE_2D)
						.format(format)
						.subresource_range(color_range());
					(image, memory, device.create_image_view(&view, None).unwrap())
				}
			};
			let surfaces = [(); 2].map(|()| [plane(planes[0], extent), plane(planes[1], layout.chroma_extent())]);
			let target = |surface: &[(vk::Image, vk::DeviceMemory, vk::ImageView); 2]| Target::ExternalPlanes {
				images: [surface[0].0, surface[1].0],
				count: 2,
				storage_views: Some([surface[0].2, surface[1].2]),
			};
			let bytes = pattern(rng, vk::Format::R8G8B8A8_UNORM, frame);
			let source = source_image(context, frame, vk::Format::R8G8B8A8_UNORM, &bytes);
			let mut converter = InputConverter::new(
				context.clone(),
				ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame,
					extent,
					format,
					row_alignment: 4,
					color_space: ColorSpace::Bt709,
					full_range: false,
				},
			)
			.unwrap();
			converter.write_external_planes(ConversionQueueMode::Auto);
			assert!(
				converter.external.is_some(),
				"{format:?}: the shader passes its self-check"
			);
			converter
				.convert(
					&source,
					vk::Format::R8G8B8A8_UNORM,
					false,
					false,
					&[None, None],
					target(&surfaces[0]),
				)
				.unwrap();
			assert!(converter.copy_last_output(target(&surfaces[1])).unwrap());
			assert_eq!(
				converter.output_buffer,
				vk::Buffer::null(),
				"nothing was copied from a buffer"
			);
			let rgb = |x: u32, y: u32| {
				let offset = (y as usize * frame.0 as usize + x as usize) * 4;
				decode_texel(vk::Format::R8G8B8A8_UNORM, &bytes[offset..offset + 4])
			};
			let expected = reference::convert(format, BT709_LIMITED, frame, extent, &rgb, &|_| true);
			// Taking an image over repeats the layouts it was given back with.
			let general = vk::ImageLayout::GENERAL;
			let given_back = [
				("written", general),
				("replayed", vk::ImageLayout::TRANSFER_DST_OPTIMAL),
			];
			for ((name, layout_before), surface) in given_back.into_iter().zip(&surfaces) {
				let readback = host_buffer(context, layout.size, vk::BufferUsageFlags::TRANSFER_DST);
				submit(context, |cmd| unsafe {
					let acquire = [surface[0].0, surface[1].0].map(|image| {
						super::super::output::acquire_foreign(
							image,
							context.compute_queue_family(),
							(layout_before, general),
							vk::AccessFlags::TRANSFER_READ,
						)
					});
					barrier(context, cmd, &acquire);
					for (plane, region) in surface.iter().zip(layout.plane_image_regions()) {
						device.cmd_copy_image_to_buffer(cmd, plane.0, general, readback.0, &[region]);
					}
				});
				// SAFETY: the copy completed; the mapping holds `size` bytes.
				let bytes = unsafe { std::slice::from_raw_parts(readback.2, layout.size as usize) }.to_vec();
				free_buffer(context, readback);
				let compared = layout
					.read_planes(&bytes)
					.and_then(|actual| reference::compare(&expected, &actual, 1, &|_| true));
				eprintln!("{format:?} external planes, {name}: {compared:?}");
				if let Err(error) = compared {
					failures.push(format!("{format:?} external planes, {name}: {error}"));
				}
			}
			drop(converter);
			for (image, memory, view) in surfaces.into_iter().flatten() {
				// SAFETY: every submission that used them completed.
				unsafe {
					device.destroy_image_view(view, None);
					device.destroy_image(image, None);
					device.free_memory(memory, None);
				}
			}
		}
	}

	/// Raw sample values (no 10-bit shift) of a layout's extent.
	fn decode_lenient(layout: &Layout, bytes: &[u8]) -> Planes {
		let component = layout.info.luma_bytes as usize;
		let sample = |offset: usize| {
			if component == 1 {
				u16::from(bytes[offset])
			} else {
				u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
			}
		};
		let (w, h) = layout.extent;
		let (cw, ch) = layout.chroma_extent();
		let mut planes = Planes::new((w, h), (cw, ch));
		for y in 0..h as usize {
			for x in 0..w as usize {
				planes.luma[y * w as usize + x] = sample(y * layout.luma_pitch as usize * 4 + x * component);
			}
		}
		for y in 0..ch as usize {
			let row = (layout.chroma_offset as usize + y * layout.chroma_pitch as usize) * 4;
			for x in 0..cw as usize {
				let pair = row + x * 2 * component;
				planes.chroma[y * cw as usize + x] = [sample(pair), sample(pair + component)];
			}
		}
		planes
	}

	fn block_on<F: std::future::Future>(future: F) -> F::Output {
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(future)
	}

	/// One conventional encoder configuration.
	#[derive(Clone, Copy, Debug)]
	struct CodecCase {
		codec: Codec,
		depth: EncodeBitDepth,
		pixel_format: PixelFormat,
		output: ConvertFormat,
		demuxer: &'static str,
		/// ffmpeg raw pixel format of the decoded planes.
		pix_fmt: &'static str,
	}

	const CODEC_CASES: [CodecCase; 9] = [
		CodecCase {
			codec: Codec::H264,
			depth: EncodeBitDepth::Eight,
			pixel_format: PixelFormat::Yuv420,
			output: ConvertFormat::Nv12,
			demuxer: "h264",
			pix_fmt: "yuv420p",
		},
		CodecCase {
			codec: Codec::H264,
			depth: EncodeBitDepth::Eight,
			pixel_format: PixelFormat::Yuv444,
			output: ConvertFormat::Yuv444,
			demuxer: "h264",
			pix_fmt: "yuv444p",
		},
		CodecCase {
			codec: Codec::H265,
			depth: EncodeBitDepth::Eight,
			pixel_format: PixelFormat::Yuv420,
			output: ConvertFormat::Nv12,
			demuxer: "hevc",
			pix_fmt: "yuv420p",
		},
		CodecCase {
			codec: Codec::H265,
			depth: EncodeBitDepth::Ten,
			pixel_format: PixelFormat::Yuv420,
			output: ConvertFormat::P010,
			demuxer: "hevc",
			pix_fmt: "yuv420p10le",
		},
		CodecCase {
			codec: Codec::H265,
			depth: EncodeBitDepth::Eight,
			pixel_format: PixelFormat::Yuv444,
			output: ConvertFormat::Yuv444,
			demuxer: "hevc",
			pix_fmt: "yuv444p",
		},
		CodecCase {
			codec: Codec::H265,
			depth: EncodeBitDepth::Ten,
			pixel_format: PixelFormat::Yuv444,
			output: ConvertFormat::Yuv444P10,
			demuxer: "hevc",
			pix_fmt: "yuv444p10le",
		},
		CodecCase {
			codec: Codec::AV1,
			depth: EncodeBitDepth::Eight,
			pixel_format: PixelFormat::Yuv420,
			output: ConvertFormat::Nv12,
			demuxer: "obu",
			pix_fmt: "yuv420p",
		},
		CodecCase {
			codec: Codec::AV1,
			depth: EncodeBitDepth::Ten,
			pixel_format: PixelFormat::Yuv420,
			output: ConvertFormat::P010,
			demuxer: "obu",
			pix_fmt: "yuv420p10le",
		},
		CodecCase {
			codec: Codec::AV1,
			depth: EncodeBitDepth::Ten,
			pixel_format: PixelFormat::Yuv444,
			output: ConvertFormat::Yuv444P10,
			demuxer: "obu",
			pix_fmt: "yuv444p10le",
		},
	];

	/// The rate control a stream uses on the test GPU: a constant bitrate would
	/// hang some with AV1, in a test as in a stream.
	fn stream_rate_mode(codec: Codec) -> RateMode {
		static FAULT: std::sync::OnceLock<Option<Av1Fault>> = std::sync::OnceLock::new();
		let fault = *FAULT.get_or_init(|| Av1Fault::of(&context()));
		RateMode::select(codec == Codec::AV1, fault)
	}

	const STREAM_BITRATE: u32 = 100_000_000;

	fn codec_context(codec: Codec) -> Option<VideoContext> {
		let context = context();
		context.supports_encode(codec).then_some(context)
	}

	fn encoder(case: CodecCase, (w, h): (u32, u32)) -> Option<(VideoContext, Encoder)> {
		encoder_on(codec_context(case.codec)?, case, (w, h), false)
	}

	/// An encoder on `context`, if the GPU encodes this case at this extent.
	fn encoder_on(
		context: VideoContext,
		case: CodecCase,
		(w, h): (u32, u32),
		stream: bool,
	) -> Option<(VideoContext, Encoder)> {
		let config = encoder_config(case, (w, h), stream);
		let caps = EncoderCapabilities::query(&context, &config).ok()?;
		check_frame(&caps, case.codec, w, h).ok()?;
		let encoder = Encoder::new(context.clone(), config)
			.map_err(|error| {
				eprintln!(
					"{:?} {:?} {:?} {w}x{h}: encoder creation failed: {error}",
					case.codec, case.pixel_format, case.depth
				);
			})
			.ok()?;
		assert_eq!(
			encoder.input_image_extent(),
			caps.input_image_extent(case.codec, w, h).unwrap()
		);
		assert_eq!(encoder.coded_extent(), caps.coded_extent(case.codec, w, h).unwrap());
		let conversion = conversion_extent(case.codec, w, h).unwrap();
		let input = encoder.input_image_extent();
		assert!(conversion.0 <= input.width && conversion.1 <= input.height);

		Some((context, encoder))
	}

	fn encoder_config(case: CodecCase, (w, h): (u32, u32), stream: bool) -> EncodeConfig {
		let config = match case.codec {
			Codec::H264 => EncodeConfig::h264(w, h),
			Codec::H265 => EncodeConfig::h265(w, h),
			Codec::AV1 => EncodeConfig::av1(w, h),
		}
		.with_chroma_format(case.pixel_format)
		.with_bit_depth(case.depth)
		.with_color(StreamColor::Other(
			pixelforge::ColorDescription::bt709().with_full_range(stream),
		))
		.with_rate_control(RateControl::Cqp { qp: 12 })
		.with_gop_size(0);
		if stream {
			config
				.with_encoder_tuning_mode(pixelforge::EncoderTuningMode::LowLatency)
				// RTX 3080 H.264 caps maxBitrate at 120 Mbps.
				.with_rate_control(stream_rate_mode(case.codec).at(STREAM_BITRATE))
				.with_frame_rate(116, 1)
				.with_max_reference_frames(1)
				.with_virtual_buffer_size_ms(1000 / 116)
				.with_initial_virtual_buffer_size_ms(0)
		} else {
			config
		}
	}

	fn video_format(codec: Codec) -> crate::session::stream::video::VideoFormat {
		use crate::session::stream::video::VideoFormat;
		match codec {
			Codec::H264 => VideoFormat::H264,
			Codec::H265 => VideoFormat::Hevc,
			Codec::AV1 => VideoFormat::Av1,
		}
	}

	/// Planar Y, Cb and Cr samples of one decoded frame.
	type DecodedFrame = [Vec<u16>; 3];

	/// Decode a raw elementary stream; returns (width, height, frames).
	fn decode(stream: &[u8], case: CodecCase) -> Result<(u32, u32, Vec<DecodedFrame>), String> {
		// Unique per call: tests run in parallel within one process.
		static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
		let path = std::env::temp_dir().join(format!(
			"pyroshine-convert-{}-{}.{}",
			std::process::id(),
			NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
			case.demuxer
		));
		std::fs::write(&path, stream).unwrap();
		let probe = std::process::Command::new("ffprobe")
			.args(["-v", "error", "-f", case.demuxer, "-select_streams", "v:0"])
			.args(["-show_entries", "stream=width,height", "-of", "csv=p=0"])
			.arg(&path)
			.output()
			.map_err(|e| format!("ffprobe: {e}"))?;
		let dims = String::from_utf8_lossy(&probe.stdout);
		let mut dims = dims.trim().split(',').map(|v| v.parse::<u32>());
		let (Some(Ok(w)), Some(Ok(h))) = (dims.next(), dims.next()) else {
			return Err(format!("ffprobe: {}", String::from_utf8_lossy(&probe.stderr)));
		};
		let output = std::process::Command::new("ffmpeg")
			.args(["-hide_banner", "-loglevel", "error", "-f", case.demuxer, "-i"])
			.arg(&path)
			.args([
				"-fps_mode",
				"passthrough",
				"-f",
				"rawvideo",
				"-pix_fmt",
				case.pix_fmt,
				"-",
			])
			.output();
		let _ = std::fs::remove_file(&path);
		let output = output.map_err(|e| format!("ffmpeg: {e}"))?;
		if !output.status.success() {
			return Err(format!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr)));
		}
		let ten = case.pix_fmt.ends_with("10le");
		let samples: Vec<u16> = if ten {
			output
				.stdout
				.as_chunks::<2>()
				.0
				.iter()
				.map(|c| u16::from_le_bytes(*c))
				.collect()
		} else {
			output.stdout.iter().map(|&b| u16::from(b)).collect()
		};
		let (cw, ch) = if case.pix_fmt.starts_with("yuv420") {
			(w.div_ceil(2), h.div_ceil(2))
		} else {
			(w, h)
		};
		let luma = (w * h) as usize;
		let chroma = (cw * ch) as usize;
		let frames = samples
			.chunks_exact(luma + 2 * chroma)
			.map(|f| {
				[
					f[..luma].to_vec(),
					f[luma..luma + chroma].to_vec(),
					f[luma + chroma..].to_vec(),
				]
			})
			.collect();
		Ok((w, h, frames))
	}

	/// Smooth, encodable picture with strong colors: gradients plus color
	/// bars whose edges fall on odd columns.
	fn smooth(frame: (u32, u32)) -> impl Fn(u32, u32) -> [f32; 3] {
		move |x, y| {
			let (u, v) = (x as f32 / frame.0 as f32, y as f32 / frame.1 as f32);
			match (x * 7 / frame.0.max(1)) % 4 {
				0 => [u, v, 1.0 - u],
				1 => [0.9, 0.2 + 0.6 * v, 0.1],
				2 => [0.1, 0.8, 0.3 * u],
				_ => [0.5 * v, 0.1, 0.9],
			}
		}
	}

	/// Compare the measured signal before YCbCr packing to an f64 CPU
	/// reference. Alternating sources with one reused readback slot make
	/// previous-frame contamination visible.
	pub(super) fn hdr_luminance() {
		let context = pixelforge::VideoContextBuilder::new()
			.require_encode(Codec::H265)
			.build()
			.expect("a Vulkan HEVC encoder");
		eprintln!("HDR luminance on {}", device_name(&context));
		let rgba = vk::Format::R8G8B8A8_UNORM;
		let pq = Color {
			space: ColorSpace::Bt2020,
			..BT709_LIMITED
		};
		let itm = crate::session::auto_hdr::AutoHdrConfig::default().parameters();
		let auto_hdr = Color {
			space: ColorSpace::AutoHdr(itm),
			..pq
		};
		let mut histogram_cases = 0;
		let mut direct_cases = 0;
		for (frame, format, full_range, packed) in [
			((67u32, 33u32), ConvertFormat::P010, false, false),
			((59, 27), ConvertFormat::P010, false, false),
			((67, 33), ConvertFormat::Yuv444Planar10, false, false),
			((59, 27), ConvertFormat::Yuv444Planar10, true, false),
			((67, 33), ConvertFormat::P010, false, true),
			((59, 27), ConvertFormat::P010, true, true),
		] {
			let pq = Color { full_range, ..pq };
			let auto_hdr = Color { full_range, ..auto_hdr };
			let extent = if packed {
				crate::session::stream::video::packed_chroma::coded_extent(frame.0, frame.1).unwrap()
			} else {
				(frame.0.next_multiple_of(16), frame.1.next_multiple_of(16))
			};
			let config = ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame,
				extent,
				format,
				row_alignment: 4,
				color_space: pq.space,
				full_range: pq.full_range,
			};
			let make_converter = || InputConverter::create_inner(context.clone(), config, true, packed, false).unwrap();
			let mut reference = make_converter();
			let mut analysis = make_converter();
			analysis.enable_luminance().unwrap();
			let direct_target = if format == ConvertFormat::P010 && !packed {
				luminance_target(&context, extent, true)
			} else {
				None
			};
			let mut direct = direct_target.as_ref().map(|_| {
				let mut converter = InputConverter::create(context.clone(), config, false).unwrap();
				converter.enable_luminance().unwrap();
				converter
			});
			for site in [ChromaSiting::Center, ChromaSiting::Left] {
				reference.set_chroma_siting(site);
				analysis.set_chroma_siting(site);
				if let Some(direct) = &mut direct {
					direct.set_chroma_siting(site);
				}
				use crate::session::capture::frame::FrameColorSpace;
				let hlg = |source| Color {
					space: ColorSpace::Hlg(source),
					..pq
				};
				for (index, color, overlay) in [
					(0, pq, false),
					(1, pq, false),
					(0, pq, false),
					(2, pq, true),
					(3, auto_hdr, true),
					(4, BT709_LIMITED, false),
					(5, pq, false),
					(0, hlg(FrameColorSpace::Bt2020Pq), false),
					(8, hlg(FrameColorSpace::Bt2020Pq), false),
					(7, hlg(FrameColorSpace::Srgb), false),
					(
						6,
						Color {
							space: ColorSpace::AutoHdrHlg(itm, FrameColorSpace::Srgb),
							..pq
						},
						true,
					),
				] {
					let rgb = |x, y| {
						if index == 0 || (x != frame.0 - 1 && y < frame.1 / 2) {
							[0, 0, 0]
						} else {
							[96 + 18 * index, 87 + 9 * index, 112 + index]
						}
					};
					let bytes = (0..frame.1)
						.flat_map(|y| (0..frame.0).flat_map(move |x| rgb(x, y).into_iter().chain([255])))
						.collect::<Vec<_>>();
					let source = source_image(&context, frame, rgba, &bytes);
					let cursor = OverlayImage {
						generation: 1,
						width: 5,
						height: 3,
						format: OverlayFormat::Rgba8,
						pixels: [96, 128, 77, 128].repeat(15).into_boxed_slice(),
					};
					let layers = [
						None,
						overlay.then_some(Layer {
							input: LayerInput::Pixels(&cursor),
							x: 2,
							y: 1,
							width: 5,
							height: 3,
							opacity: 0.75,
						}),
					];
					let cpu_layers = overlay.then(|| TestLayer {
						x: 2,
						y: 1,
						width: 5,
						height: 3,
						opacity: 0.75,
						opaque: false,
						texel: Box::new(|_, _| [96.0 / 255.0, 128.0 / 255.0, 77.0 / 255.0, 128.0 / 255.0]),
					});
					for converter in [&mut reference, &mut analysis] {
						converter.set_color(color.space, color.full_range, color.sdr_white_nits);
						luminance_to_host(converter, &source, rgba, &layers);
					}
					assert_eq!(
						analysis.readback(),
						reference.readback(),
						"case {index} changed encoder input"
					);
					let measured = std::mem::take(&mut analysis.pending_luminance);
					let actual = analysis.completed_luminance(measured);
					if let (Some(direct), Some(target)) = (&mut direct, &direct_target) {
						direct.set_color(color.space, color.full_range, color.sdr_white_nits);
						let measured = direct
							.convert(&source, rgba, false, false, &layers, luminance_image(target))
							.unwrap()
							.luminance;
						assert_eq!(measured, actual, "direct-storage measurement differs");
						let readback = host_buffer(&context, direct.layout.size, vk::BufferUsageFlags::TRANSFER_DST);
						submit(&context, |cmd| unsafe {
							context.device().cmd_copy_image_to_buffer(
								cmd,
								target.image,
								vk::ImageLayout::GENERAL,
								readback.0,
								&direct.layout.copy_regions(),
							);
						});
						// SAFETY: the copy completed and the mapping covers the converter layout.
						let bytes = unsafe { std::slice::from_raw_parts(readback.2, direct.layout.size as usize) };
						let actual_planes = direct.layout.read_planes(bytes).unwrap();
						let expected_planes = reference.layout.read_planes(reference.readback()).unwrap();
						assert_eq!(actual_planes.luma, expected_planes.luma);
						assert_eq!(actual_planes.chroma, expected_planes.chroma);
						free_buffer(&context, readback);
						direct_cases += 1;
					}
					if index == 4 {
						assert!(actual.is_none(), "SDR inherited an HDR sample");
						continue;
					}
					let actual = actual.expect("complete HDR histogram");
					let mut expected = [0; 128];
					let mut peak = 0.0_f64;
					let mut channel_peaks = [0.0_f64; 3];
					let mut maxrgb_sum = 0.0;
					let mut maxrgb_sorted = Vec::new();
					let mut sorted = Vec::new();
					for y in 0..frame.1 {
						for x in 0..frame.0 {
							let signal = composite(
								rgb(x, y).map(|c| f32::from(c) / 255.0),
								(x, y),
								cpu_layers.as_slice(),
								color,
							);
							let [r, g, b] = if matches!(color.space, ColorSpace::Hlg(_) | ColorSpace::AutoHdrHlg(..)) {
								let scene = signal.map(f64::from).map(|v| {
									if v <= 0.5 {
										v * v / 3.0
									} else {
										(((v - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.0
									}
								});
								let y = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
								scene.map(|v| v * 1000.0 * y.powf(0.2))
							} else {
								signal.map(|v| reference::pq_decode_nits(f64::from(v)))
							};
							let nits = 0.2627 * r + 0.6780 * g + 0.0593 * b;
							peak = peak.max(nits);
							for (peak, component) in channel_peaks.iter_mut().zip([r, g, b]) {
								*peak = peak.max(component);
							}
							let maxrgb = r.max(g).max(b);
							maxrgb_sum += maxrgb;
							maxrgb_sorted.push(maxrgb);
							let bin = if nits < 0.25 {
								0
							} else {
								1 + ((nits * 4.0).log2() * 8.0) as usize
							};
							expected[bin] += 1;
							sorted.push(nits);
						}
					}
					assert_eq!(actual.histogram(), &expected, "HDR histogram case {index} at {frame:?}");
					for (measured, expected) in actual
						.channel_peaks
						.into_iter()
						.zip(channel_peaks)
						.chain([(actual.peak_nits, peak)])
					{
						assert!(
							(f64::from(measured) - expected).abs() <= 0.02 + expected * 0.001,
							"peak case {index}: {measured} vs {expected}"
						);
					}
					let mean = maxrgb_sum / maxrgb_sorted.len() as f64;
					assert!((f64::from(actual.average_maxrgb_nits) - mean).abs() <= 0.05 + mean * 0.001);
					maxrgb_sorted.sort_unstable_by(f64::total_cmp);
					for percentile in [1, 25, 50, 75, 90, 95, 99] {
						let rank = (maxrgb_sorted.len() * percentile as usize).div_ceil(100);
						let nits = maxrgb_sorted[rank - 1];
						let estimate = f64::from(actual.maxrgb_percentile_nits(percentile));
						assert!((estimate - nits).abs() <= 0.125_f64.max(nits * 0.045));
					}
					sorted.sort_unstable_by(f64::total_cmp);
					for percentile in [50, 95, 99] {
						let rank = (sorted.len() * percentile as usize).div_ceil(100);
						let nits = sorted[rank - 1];
						let estimate = f64::from(actual.percentile_nits(percentile));
						assert!((estimate - nits).abs() <= 0.125_f64.max(nits * 0.045));
					}
					histogram_cases += 1;
				}
			}
		}
		eprintln!("{histogram_cases} exact CPU/GPU histograms with matched peaks and percentiles");
		eprintln!("{direct_cases} matching direct-storage cases (zero means unsupported)");
		for frame in [(1920, 1080), (3840, 2160)] {
			let config = ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame,
				extent: frame,
				format: ConvertFormat::P010,
				row_alignment: 4,
				color_space: pq.space,
				full_range: pq.full_range,
			};
			let target = luminance_target(&context, frame, false).expect("P010 conversion target");
			for (label, bytes) in [
				("black", [0, 0, 0, 255].repeat((frame.0 * frame.1) as usize)),
				("mixed", pattern(&mut Rng(0x51a7), rgba, frame)),
			] {
				let source = source_image(&context, frame, rgba, &bytes);
				for enabled in [false, true, true, false] {
					let mut converter = InputConverter::create(context.clone(), config, false).unwrap();
					if enabled {
						converter.enable_luminance().unwrap();
					}
					let mut ns = Vec::new();
					for i in 0..96 {
						converter.conversions = 0;
						let outcome = converter
							.convert(&source, rgba, false, false, &[None, None], luminance_image(&target))
							.unwrap();
						if let Some(sample) = outcome.luminance {
							std::hint::black_box(sample);
						}
						if i >= 16 {
							ns.push(outcome.gpu_ns.expect("GPU timestamps"));
						}
					}
					ns.sort_unstable();
					let quantile = |percentile: usize| ns[(ns.len() * percentile).div_ceil(100) - 1] / 1000;
					eprintln!(
						"{frame:?} {label} analysis={enabled}: {} samples p50/p95/p99={}/{}/{} us",
						ns.len(),
						quantile(50),
						quantile(95),
						quantile(99)
					);
				}
			}
		}
	}

	fn luminance_target(context: &VideoContext, extent: (u32, u32), storage: bool) -> Option<PlanarImage> {
		let target = planar_image(context, extent, vulkan_format(ConvertFormat::P010), storage)?;
		submit(context, |cmd| {
			barrier(
				context,
				cmd,
				&[image_barrier(
					target.image,
					vk::ImageLayout::UNDEFINED,
					vk::ImageLayout::GENERAL,
					vk::ImageAspectFlags::COLOR,
				)],
			);
		});
		Some(target)
	}

	fn luminance_image(target: &PlanarImage) -> Target {
		Target::Image {
			image: target.image,
			layout: vk::ImageLayout::GENERAL,
			storage_views: target.storage_views,
		}
	}

	fn luminance_to_host(
		converter: &mut InputConverter,
		source: &DmaBufImport,
		format: vk::Format,
		layers: &Layers<'_>,
	) {
		let view = converter.source_view(source, format).unwrap();
		converter
			.convert_to_host(
				&SourceBinding {
					image: source.image(),
					view,
					extent: source.extent(),
					scaled: false,
					first_use: false,
				},
				layers,
			)
			.unwrap();
	}

	pub(super) fn auto_hdr() {
		use crate::session::auto_hdr::AutoHdrConfig;
		use crate::session::capture::frame::Hdr10Metadata;
		use crate::session::stream::video::pipeline::hdr_sei;

		// This fixture owns its Vulkan source images and needs no DRM capture node.
		let context = pixelforge::VideoContextBuilder::new()
			.require_encode(Codec::H265)
			.build()
			.expect("a Vulkan HEVC encoder");
		eprintln!("Auto HDR on {}", device_name(&context));
		let case = CODEC_CASES[3];
		let frame = (1920, 1080);
		let extent = conversion_extent(case.codec, frame.0, frame.1).unwrap();
		let sample = |x: u32, y: u32| -> [u8; 3] {
			if y < frame.1 / 2 {
				[(x * 255 / (frame.0 - 1)) as u8; 3]
			} else {
				[
					[255, 0, 0],
					[255, 255, 0],
					[0, 255, 0],
					[0, 255, 255],
					[0, 0, 255],
					[255, 0, 255],
				][(x / (frame.0 / 6)) as usize]
			}
		};
		let bytes = (0..frame.1)
			.flat_map(|y| (0..frame.0).flat_map(move |x| sample(x, y).into_iter().chain([255])))
			.collect::<Vec<_>>();
		let rgba = vk::Format::R8G8B8A8_UNORM;
		let source = source_image(&context, frame, rgba, &bytes);
		let standard = AutoHdrConfig::default().parameters();
		let lower_peak = crate::session::auto_hdr::AutoHdrParameters {
			peak_nits: 600,
			..standard
		};
		let cases = [
			(
				"fixed",
				crate::session::auto_hdr::AutoHdrParameters {
					intensity_percent: 0,
					..standard
				},
			),
			("600", lower_peak),
			("1000", standard),
			(
				"extreme",
				crate::session::auto_hdr::AutoHdrParameters {
					peak_nits: 10_000,
					middle_gray_nits: 1,
					sdr_white_nits: 80,
					contrast_percent: 50,
					saturation_percent: 200,
					..standard
				},
			),
		];
		let cursor = OverlayImage {
			generation: 1,
			width: 64,
			height: 32,
			format: OverlayFormat::Rgba8,
			pixels: [128, 128, 128, 128].repeat(64 * 32).into_boxed_slice(),
		};
		// Put a premultiplied notification under the cursor. The overlap
		// checks order as well as texture alpha and window opacity.
		let notification = source_image(&context, (32, 32), rgba, &[64, 0, 0, 96].repeat(32 * 32));
		let layers = [
			Some(Layer {
				input: LayerInput::Imported {
					import: &notification,
					format: rgba,
					first_use: false,
					opaque: false,
				},
				x: 1800,
				y: 80,
				width: 32,
				height: 32,
				opacity: 0.75,
			}),
			Some(Layer {
				input: LayerInput::Pixels(&cursor),
				x: 1800,
				y: 80,
				width: 64,
				height: 32,
				opacity: 1.0,
			}),
		];
		let cpu_layers = [
			TestLayer {
				x: 1800,
				y: 80,
				width: 32,
				height: 32,
				opacity: 0.75,
				opaque: false,
				texel: Box::new(|_, _| [64.0 / 255.0, 0.0, 0.0, 96.0 / 255.0]),
			},
			TestLayer {
				x: 1800,
				y: 80,
				width: 64,
				height: 32,
				opacity: 1.0,
				opaque: false,
				texel: Box::new(|_, _| [128.0 / 255.0; 4]),
			},
		];
		for (label, itm) in cases {
			let color = Color {
				space: ColorSpace::AutoHdr(itm),
				sdr_white_nits: f32::from(itm.sdr_white_nits),
				..BT709_LIMITED
			};
			let agreement = check(
				&context,
				&Case {
					format: case.output,
					frame,
					extent,
					color,
					source_format: rgba,
					source_extent: frame,
				},
				&source,
				&bytes,
				(&layers, &cpu_layers),
			)
			.unwrap();
			eprintln!(
				"Auto HDR {label}: {} of {} samples differ by one",
				agreement.differing, agreement.compared
			);
			assert!(agreement.differing * 200 <= agreement.compared, "{label}");
		}
		use crate::session::capture::frame::FrameColorSpace;
		for output in [ConvertFormat::P010, ConvertFormat::Yuv444P10] {
			for full_range in [false, true] {
				for (source_transfer, itm) in [
					(FrameColorSpace::Srgb, standard),
					(FrameColorSpace::Gamma22, lower_peak),
					(FrameColorSpace::Bt1886, cases[3].1),
				] {
					let color = Color {
						space: ColorSpace::AutoHdrHlg(itm, source_transfer),
						sdr_white_nits: f32::from(itm.sdr_white_nits),
						full_range,
						..BT709_LIMITED
					};
					let agreement = check(
						&context,
						&Case {
							format: output,
							frame,
							extent: tight_extent(output, frame),
							color,
							source_format: rgba,
							source_extent: frame,
						},
						&source,
						&bytes,
						(&layers, &cpu_layers),
					)
					.unwrap();
					eprintln!("HLG ITM {output:?} full={full_range} {source_transfer:?}: {agreement:?}");
				}
			}
		}
		for full_range in [false, true] {
			for output in [ConvertFormat::Yuv444P10, ConvertFormat::Yuv444Planar10] {
				let color = Color {
					space: ColorSpace::AutoHdr(standard),
					sdr_white_nits: f32::from(standard.sdr_white_nits),
					full_range,
					..BT709_LIMITED
				};
				let agreement = check(
					&context,
					&Case {
						format: output,
						frame,
						extent: tight_extent(output, frame),
						color,
						source_format: rgba,
						source_extent: frame,
					},
					&source,
					&bytes,
					(&layers, &cpu_layers),
				)
				.unwrap();
				eprintln!("PQ ITM {output:?} full={full_range}: {agreement:?}");
				assert!(agreement.differing * 200 <= agreement.compared);
			}
		}

		// The compositor's HDR capture target can be RGB10 instead of the
		// game's RGB8. Compare the same pattern with that intermediate rounding.
		let packed = vk::Format::A2B10G10R10_UNORM_PACK32;
		let packed_bytes: Vec<u8> = bytes
			.as_chunks::<4>()
			.0
			.iter()
			.flat_map(|t| {
				let code = |i: usize| (u32::from(t[i]) * 1023 + 127) / 255;
				(code(0) | (code(1) << 10) | (code(2) << 20) | (3 << 30)).to_le_bytes()
			})
			.collect();
		let packed_source = source_image(&context, frame, packed, &packed_bytes);
		let mut parity = Case {
			format: case.output,
			frame,
			extent,
			color: Color {
				space: ColorSpace::AutoHdr(standard),
				sdr_white_nits: f32::from(standard.sdr_white_nits),
				..BT709_LIMITED
			},
			source_format: rgba,
			source_extent: frame,
		};
		let clean = converted_planes(&context, &parity, &source, &[None, None], false).unwrap();
		let late = converted_planes(&context, &parity, &source, &layers, false).unwrap();
		let outside_overlay = |y| !(80..112).contains(&y);
		let unchanged = reference::compare(&clean, &late, 0, &outside_overlay).unwrap();
		eprintln!(
			"Auto HDR late layers: {} unchanged samples outside their rows",
			unchanged.compared
		);
		assert!(unchanged.compared > 0);
		parity.source_format = packed;
		let composed = converted_planes(&context, &parity, &packed_source, &layers, false).unwrap();
		let agreement = reference::compare(&late, &composed, 1, &|_| true).unwrap();
		eprintln!(
			"Auto HDR RGB8/RGB10 parity: {} of {} samples differ by one",
			agreement.differing, agreement.compared
		);
		let description =
			pixelforge::ColorDescription::bt2020_pq().with_chroma_location(pixelforge::ChromaLocation::Center);
		let encoder = Encoder::new(
			context.clone(),
			encoder_config(case, frame, false).with_color(StreamColor::Other(description)),
		)
		.unwrap();
		let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
		let mut converter = InputConverter::new(
			context,
			ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame,
				extent,
				format: case.output,
				row_alignment: 4,
				color_space: ColorSpace::SrgbToBt2020Pq,
				full_range: false,
			},
		)
		.unwrap();
		for (label, space) in [
			("reference-white", ColorSpace::SrgbToBt2020Pq),
			("600", ColorSpace::AutoHdr(lower_peak)),
			("1000", ColorSpace::AutoHdr(standard)),
		] {
			converter.set_color(space, false, 203.0);
			let mut timings = Vec::new();
			let target = encoder.input_target().unwrap();
			// Compare the same input and encoder slot on the same queue.
			for i in 0..816 {
				let outcome = converter
					.convert(&source, rgba, false, false, &[None, None], target)
					.unwrap();
				if i >= 16 {
					timings.extend(outcome.gpu_ns);
				}
			}
			encoder.request_idr();
			let packet = block_on(encoder.encode(target).unwrap()).unwrap();
			assert!(packet.is_key_frame);
			let metadata = match space {
				ColorSpace::AutoHdr(itm) => Hdr10Metadata::for_stream(Some(&itm.mastering())),
				_ => Hdr10Metadata::for_stream(None),
			};
			let stream = hdr_sei::inject_hdr_metadata(&packet.data, &metadata, video_format(case.codec));
			timings.sort_unstable();
			assert!(!timings.is_empty(), "conversion queue has no timestamps");
			eprintln!(
				"{label} compute+copy ns, n={}: p50={} p95={} p99={}",
				timings.len(),
				timings[timings.len() / 2],
				timings[(timings.len() - 1) * 95 / 100],
				timings[(timings.len() - 1) * 99 / 100]
			);
			if let Some(dir) = std::env::var_os("MOONSHINE_TEST_E2E_SAVE_DIR") {
				std::fs::write(
					std::path::Path::new(&dir).join(format!("auto-hdr-{label}.hevc")),
					&stream,
				)
				.unwrap();
			}
			let (w, h, decoded) = decode(&stream, case).unwrap();
			assert_eq!((w, h, decoded.len()), (frame.0, frame.1, 1));
			let cpu = |x, y| sample(x, y).map(|c| f32::from(c) / 255.0);
			let expected = reference::convert(
				case.output,
				Color { space, ..BT709_LIMITED },
				frame,
				frame,
				&cpu,
				&|_| true,
			);
			let mut failures = Vec::new();
			compare_decoded(label, &expected, &decoded, frame, true, &mut failures);
			assert!(failures.is_empty(), "{failures:?}");
		}
	}

	pub(super) fn true_hdr() {
		use crate::session::auto_hdr::AutoHdrConfig;
		use crate::session::capture::frame::{FrameColorSpace, Hdr10Metadata};
		use crate::session::stream::video::pipeline::hdr_sei;
		use std::time::Instant;

		let context = pixelforge::VideoContextBuilder::new()
			.require_encode(Codec::H265)
			.build()
			.expect("a Vulkan HEVC encoder");
		let params = AutoHdrConfig::default().parameters();
		let rgba = vk::Format::R8G8B8A8_UNORM;
		let levels = [0, 16, 48, 96, 144, 192, 224, 255];
		let mut first = None;
		let count_eventfds = || {
			std::fs::read_dir("/proc/self/fd")
				.unwrap()
				.filter_map(Result::ok)
				.filter(|entry| {
					std::fs::read_link(entry.path())
						.is_ok_and(|path| path == std::path::Path::new("anon_inode:[eventfd]"))
				})
				.count()
		};
		let mut previous_fds = None;
		for (frame, case, full_range) in [
			((1920, 1080), CODEC_CASES[3], false),
			((960, 540), CODEC_CASES[3], false),
			((1920, 1080), CODEC_CASES[5], false),
			((1920, 1080), CODEC_CASES[5], true),
			((1920, 1080), CODEC_CASES[3], false),
		] {
			let encode_config = encoder_config(case, frame, false);
			if case.pixel_format == PixelFormat::Yuv444 && EncoderCapabilities::query(&context, &encode_config).is_err()
			{
				eprintln!("HEVC 4:4:4 10-bit unavailable on this Vulkan device");
				continue;
			}
			let extent = conversion_extent(case.codec, frame.0, frame.1).unwrap();
			let bytes = (0..frame.1)
				.flat_map(|_| (0..frame.0).flat_map(|x| [levels[(x * 8 / frame.0) as usize]; 4]))
				.collect::<Vec<_>>();
			let source = source_image(&context, frame, rgba, &bytes);
			let description = pixelforge::ColorDescription::bt2020_pq()
				.with_full_range(full_range)
				.with_chroma_location(pixelforge::ChromaLocation::Center);
			let encoder = Encoder::new(
				context.clone(),
				encode_config.with_color(StreamColor::Other(description)),
			)
			.unwrap();
			let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
			let mut converter = InputConverter::new(
				context.clone(),
				ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame,
					extent,
					format: case.output,
					row_alignment: 4,
					color_space: ColorSpace::Bt2020,
					full_range,
				},
			)
			.unwrap();
			let target = encoder.input_target().unwrap();
			for backend in ["Vulkan ITM", "NVIDIA TrueHDR"] {
				if backend == "Vulkan ITM" {
					converter.set_color(ColorSpace::AutoHdr(params), full_range, 203.0);
				} else {
					converter.enable_true_hdr(params, FrameColorSpace::Gamma22).unwrap();
					converter.set_color(ColorSpace::Bt2020, full_range, 203.0);
				}
				let mut times = Vec::new();
				for index in 0..66 {
					let before = Instant::now();
					converter
						.convert(&source, rgba, false, false, &[None, None], target)
						.unwrap();
					if index >= 16 {
						times.push(before.elapsed().as_micros());
					}
				}
				times.sort_unstable();
				eprintln!(
					"{backend} {frame:?} {:?} full={full_range} wall-us p50={} p95={} p99={}",
					case.pixel_format, times[25], times[47], times[49]
				);
			}
			encoder.request_idr();
			let packet = block_on(encoder.encode(target).unwrap()).unwrap();
			assert!(packet.is_key_frame);
			let metadata = Hdr10Metadata::for_stream(Some(&params.mastering()));
			let stream = hdr_sei::inject_hdr_metadata(&packet.data, &metadata, video_format(case.codec));
			let (w, h, decoded) = decode(&stream, case).unwrap();
			assert_eq!((w, h, decoded.len()), (frame.0, frame.1, 1));
			let luma = &decoded[0][0];
			let samples =
				std::array::from_fn::<_, 8, _>(|i| luma[(w * (h / 2) + (2 * i as u32 + 1) * w / 16) as usize]);
			eprintln!(
				"TrueHDR {frame:?} {:?} full={full_range} decoded Y {samples:?}",
				case.pixel_format
			);
			let (black, peak, reference_white) = if full_range { (0, 769, 594) } else { (64, 722, 573) };
			assert!(samples[0].abs_diff(black) <= 4 && samples[7].abs_diff(peak) <= 8);
			for plane in &decoded[0][1..] {
				assert!(plane.iter().all(|sample| sample.abs_diff(512) <= 4));
			}
			assert!(samples.windows(2).all(|pair| pair[0] <= pair[1]));
			if frame == (1920, 1080) && case.pixel_format == PixelFormat::Yuv420 {
				if let Some(previous) = first {
					assert_eq!(samples, previous);
				}
				first = Some(samples);
			}
			let white = OverlayImage {
				generation: 1,
				width: 64,
				height: 64,
				format: OverlayFormat::Rgba8,
				pixels: vec![255; 64 * 64 * 4].into_boxed_slice(),
			};
			let overlay = Some(Layer {
				input: LayerInput::Pixels(&white),
				x: 16,
				y: 16,
				width: 64,
				height: 64,
				opacity: 1.0,
			});
			let target = encoder.input_target().unwrap();
			converter
				.convert(&source, rgba, false, false, &[overlay, None], target)
				.unwrap();
			encoder.request_idr();
			let packet = block_on(encoder.encode(target).unwrap()).unwrap();
			let (w, _, decorated) = decode(&packet.data, case).unwrap();
			let y = &decorated[0][0];
			let overlay_y = y[(w * 48 + 48) as usize];
			eprintln!("Overlay reference white code {overlay_y}");
			assert!(
				overlay_y.abs_diff(reference_white) <= 13,
				"overlay white should be about 203 nit: {overlay_y}"
			);
			assert!(y[(w * 96 + 48) as usize].abs_diff(black) <= 8);
			drop(converter);
			drop(encoder);
			drop(source);
			let eventfds = count_eventfds();
			eprintln!("TrueHDR after epoch teardown: {eventfds} eventfds");
			if let Some(previous) = previous_fds {
				assert_eq!(eventfds, previous, "TrueHDR reloaded across epochs");
			}
			previous_fds = Some(eventfds);
		}
	}

	pub(super) fn true_hdr_failure() {
		use crate::session::auto_hdr::{AutoHdrConfig, SdrToHdr};
		use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
		use crate::session::stream::video::pipeline::stall_tests::{Stream, read, until};
		use crate::session::stream::video::pipeline::{EncoderPreference, nvenc::sys::*};
		use crate::session::stream::video::{ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};
		use moonshine_management::dto::AutoHdrStatus;
		use std::sync::atomic::Ordering::SeqCst;
		use std::time::Duration;
		use true_hdr::fake;

		let parameters = AutoHdrConfig::default().parameters();
		let true_hdr = |fallback| Some(SdrToHdr::TrueHdr { parameters, fallback });
		let context = context();
		let itm = ColorSpace::AutoHdr(parameters);

		// The frame the effect fails on has the pixels of one that ITM converted.
		let mut rng = Rng(0x7d4);
		let (frame, rgba) = ((640, 360), vk::Format::R8G8B8A8_UNORM);
		let source = source_image(&context, frame, rgba, &pattern(&mut rng, rgba, frame));
		let planes = |fail: bool| {
			fake::install(&context);
			fake::RUN.store(-1, SeqCst);
			let config = ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame,
				extent: frame,
				format: ConvertFormat::P010,
				row_alignment: 4,
				color_space: itm,
				full_range: false,
			};
			let mut converter = InputConverter::create(context.clone(), config, true).unwrap();
			if fail {
				converter.enable_true_hdr(parameters, FrameColorSpace::Srgb).unwrap();
				converter.true_hdr_fallback = Some(itm);
				converter.set_color(ColorSpace::Bt2020, false, 203.0);
			}
			let view = converter.source_view(&source, rgba).unwrap();
			let binding = SourceBinding {
				image: source.image(),
				view,
				extent: frame,
				scaled: false,
				first_use: false,
			};
			converter.convert_to_host(&binding, &[None, None]).unwrap();
			assert_eq!(converter.true_hdr_error.is_some(), fail);
			converter.layout.read_planes(converter.readback()).unwrap()
		};
		assert!(planes(false) == planes(true), "the redone frame differs from ITM");

		let runtime = tokio::runtime::Runtime::new().unwrap();
		let _runtime = runtime.enter();
		let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
		// The effect refuses the frame, or CUDA stops with work in flight. Only
		// the first leaves an effect that another stream may use.
		for (run, query, returned) in [(-1, CUDA_SUCCESS, true), (0, CUDA_ERROR_UNKNOWN, false)] {
			fake::install(&context);
			fake::RUN.store(run, SeqCst);
			fake::QUERY.store(query, SeqCst);
			fake::RUNS.store(0, SeqCst);
			let mut stream = Stream::start_format(&context, EncoderPreference::Vulkan, format, || ());
			for index in 0..3 {
				let expand = |frame: &mut ExportedFrame| frame.sdr_to_hdr = true_hdr(true);
				assert!(read(&stream.send_changed(expand)), "frame {index} is converted");
				let stats = until(Duration::from_secs(5), || stream.stats.try_recv().ok());
				let status = stats.unwrap_or_else(|| panic!("frame {index} is sent")).auto_hdr;
				assert_eq!(status, Some(AutoHdrStatus::VulkanItm), "frame {index}");
			}
			assert_eq!(fake::RUNS.load(SeqCst), 1, "the effect is not tried on every frame");
			assert!(stream.ended.try_recv().is_err(), "the stream goes on");
			let _ = stream
				.stop
				.trigger_shutdown(crate::session::manager::SessionShutdownReason::VideoEncoderStopped);
			let ended = stream.ended.recv_timeout(Duration::from_secs(5)).expect("a clean end");
			assert!(ended.cause.is_none());
			assert_eq!(fake::returned(&context), returned);
		}

		// An explicitly requested backend has no fallback, and names the reason.
		fake::install(&context);
		fake::RUN.store(-1, SeqCst);
		fake::QUERY.store(CUDA_SUCCESS, SeqCst);
		let stream = Stream::start_format(&context, EncoderPreference::Vulkan, format, || ());
		for _ in 0..2 {
			stream.send_changed(|frame| frame.sdr_to_hdr = true_hdr(false));
		}
		let ended = stream
			.ended
			.recv_timeout(Duration::from_secs(5))
			.expect("the stream ends");
		let cause = ended.cause.expect("the stream names its cause").detail;
		assert!(cause.contains("Requested TrueHDR is unavailable: NvVFX_Run"), "{cause}");
	}

	pub(super) fn encode_decode_matrix(stream_config: bool) {
		let mut failures = Vec::new();
		let mut checked = 0;
		// Production shares one capture device across codecs and stream epochs.
		// Avoid repeated instance/device creation masking encoder coverage.
		let capture_context = context();
		let frame_count = if stream_config { 12 } else { 3 };
		let color = Color {
			full_range: stream_config,
			..BT709_LIMITED
		};
		// `MOONSHINE_TEST_E2E_FRAMES="1344x768,1408x768"` replaces the extents.
		let frames: Vec<(u32, u32)> = match std::env::var("MOONSHINE_TEST_E2E_FRAMES") {
			Ok(list) => list
				.split(',')
				.filter_map(|f| f.split_once('x'))
				.map(|(w, h)| (w.trim().parse().unwrap(), h.trim().parse().unwrap()))
				.collect(),
			// 1440 and 2400 (width % 64 == 32) caught NVIDIA reading 8-bit 4:4:4
			// chroma with the wrong pitch (vendor/pixelforge-patches/0001).
			Err(_) => vec![
				(1920, 1080),
				(1360, 768),
				(1440, 768),
				(2400, 1080),
				(1366, 768),
				(1280, 720),
				(2880, 1920),
				(3, 5),
				(1365, 767),
				(2, 2),
				(64, 48),
			],
		};
		for case in CODEC_CASES {
			for &frame in &frames {
				let odd = frame.0 % 2 != 0 || frame.1 % 2 != 0;
				let label = format!(
					"{:?} {:?} {:?} {}x{}",
					case.codec, case.pixel_format, case.depth, frame.0, frame.1
				);
				if frame == (1920, 1080)
					&& let Some(caps) =
						EncoderCapabilities::query(&capture_context, &encoder_config(case, frame, stream_config)).ok()
				{
					eprintln!(
						"{:?} {:?} {:?} capabilities: {caps:?}",
						case.codec, case.pixel_format, case.depth
					);
				}
				// `MOONSHINE_TEST_E2E_FILTER="AV1 Yuv420 Eight 1366x768"` reproduces one case.
				if std::env::var("MOONSHINE_TEST_E2E_FILTER").is_ok_and(|filter| !label.contains(&filter)) {
					continue;
				}
				if odd && case.pixel_format == PixelFormat::Yuv420 && case.codec != Codec::AV1 {
					// Not representable: H.264/HEVC crop 4:2:0 in 2-sample units
					// (the stream negotiation rejects these).
					continue;
				}
				if !capture_context.supports_encode(case.codec) {
					eprintln!("{label}: not encoded by this GPU; skipped");
					continue;
				};
				let context = capture_context.clone();
				let Ok(caps) = EncoderCapabilities::query(&context, &encoder_config(case, frame, stream_config)) else {
					eprintln!("{label}: not encoded by this GPU; skipped");
					continue;
				};
				// The stream setup's capability check: frames below the minimum
				// coded extent get a precise error (encoding them can hang the GPU).
				if let Err(e) = check_frame(&caps, case.codec, frame.0, frame.1) {
					eprintln!("{label}: rejected as the stream setup does: {e}");
					continue;
				}
				let Some((context, encoder)) = encoder_on(context, case, frame, stream_config) else {
					eprintln!("{label}: not encoded by this GPU; skipped");
					continue;
				};
				// Through the production encoder interface, as the loop uses it.
				let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
				checked += 1;
				let rgb = smooth(frame);
				let bytes: Vec<u8> = (0..frame.1)
					.flat_map(|y| (0..frame.0).map(move |x| (x, y)))
					.flat_map(|(x, y)| rgb(x, y).map(|c| (c * 255.0).round() as u8).into_iter().chain([255]))
					.collect();
				let decoded_rgb = |x: u32, y: u32| {
					let offset = (y as usize * frame.0 as usize + x as usize) * 4;
					decode_texel(vk::Format::R8G8B8A8_UNORM, &bytes[offset..offset + 4])
				};
				let source = source_image(&context, frame, vk::Format::R8G8B8A8_UNORM, &bytes);
				let extent = conversion_extent(case.codec, frame.0, frame.1).unwrap();
				let mut converter = InputConverter::new(
					context.clone(),
					ConverterConfig {
						queue: ConversionQueueMode::Auto,
						frame,
						extent,
						format: case.output,
						row_alignment: 4,
						color_space: ColorSpace::Bt709,
						full_range: color.full_range,
					},
				)
				.unwrap();
				let mut stream = Vec::new();
				let mut padding_bytes = 0;
				for index in 0..frame_count {
					if stream_config {
						let ceiling = STREAM_BITRATE;
						let requested = match index {
							2 => Some(ceiling / 2),
							5 => Some(ceiling),
							7 => Some(u32::MAX),
							_ => None,
						};
						if let Some(rate) = requested {
							assert_eq!(encoder.set_bitrate(rate).unwrap(), rate.min(ceiling));
						}
					}
					let target = encoder.input_target().unwrap();
					converter
						.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
						.unwrap();
					let packet = block_on(encoder.encode(target).unwrap()).unwrap();
					if stream_config {
						assert_eq!(
							packet.is_key_frame,
							index == 0,
							"rate change must preserve references ({label}, frame {index})"
						);
					}
					let mut data = packet.data;
					// Decode what production transmits.
					padding_bytes +=
						crate::session::stream::video::pipeline::padding::strip(&mut data, video_format(case.codec));
					stream.extend(data);
				}
				if padding_bytes > 0 {
					eprintln!("{label}: removed {padding_bytes} bytes of rate-control padding");
				}
				if let Some(directory) = std::env::var_os("MOONSHINE_TEST_E2E_SAVE_DIR") {
					std::fs::create_dir_all(&directory).unwrap();
					let path =
						std::path::Path::new(&directory).join(format!("{}.{}", label.replace(' ', "-"), case.demuxer));
					std::fs::write(path, &stream).unwrap();
				}
				let (w, h, frames) = match decode(&stream, case) {
					Ok(decoded) => decoded,
					Err(e) => {
						failures.push(format!("{label}: {e}"));
						continue;
					},
				};
				// H.264/HEVC crop to the frame exactly. AV1 frames are coded on
				// the implementation's picture grid (render_size carries the
				// requested size); the extra columns/rows hold replicated edges.
				let coded = match case.codec {
					Codec::AV1 => {
						let extent = caps.av1_frame_extent(frame.0, frame.1).unwrap();
						(extent.width, extent.height)
					},
					_ => frame,
				};
				if (w, h) != coded || frames.len() != frame_count {
					failures.push(format!(
						"{label}: decoded {} frames of {w}x{h}, expected {coded:?}",
						frames.len()
					));
					continue;
				}
				let expected = reference::convert(case.output, color, frame, coded, &decoded_rgb, &|_| true);
				compare_decoded(
					&label,
					&expected,
					&frames,
					coded,
					case.depth == EncodeBitDepth::Ten,
					&mut failures,
				);
			}
		}
		assert!(checked > 0, "no conventional codec could be checked");
		assert!(failures.is_empty(), "encode/decode mismatches: {failures:#?}");
	}

	/// AV1 with the rate control for GPUs that a constant bitrate hangs, at a
	/// bitrate that did hang one: a still picture, then a grainy one that pans.
	pub(super) fn av1_variable_bitrate() {
		use crate::session::stream::video::pipeline::backend::{ConventionalEncoder, VulkanEncoder};
		const FPS: u32 = 60;
		const BITRATE: u32 = 40_000_000;
		const PART: usize = 60;
		let context = context();
		let engine = crate::gpu::amd_video_engine(&context);
		eprintln!("{}, AMD video engine {engine:?}", device_name(&context));
		if !context.supports_encode(Codec::AV1) {
			eprintln!("no AV1 encoder on this GPU; skipped");
			return;
		}
		let frame = (1920u32, 1080u32);
		let case = *CODEC_CASES.iter().find(|case| case.codec == Codec::AV1).unwrap();
		let picture = |shift: u32| {
			let mut noise = Rng(u64::from(shift));
			let mut bytes = Vec::with_capacity((frame.0 * frame.1 * 4) as usize);
			for y in 0..frame.1 {
				for x in shift * 6..shift * 6 + frame.0 {
					let grain = if shift > 0 { noise.next() % 7 } else { 3 };
					let texture = |c: u32| (((x * 3 / 7) ^ (y * (5 + c) / 9)) & 63) + (((x / 37 + y / 23) * 29) & 127);
					bytes.extend([0, 1, 2].map(|c| (texture(c) + grain) as u8));
					bytes.push(255);
				}
			}
			source_image(&context, frame, vk::Format::R8G8B8A8_UNORM, &bytes)
		};
		let pictures: Vec<_> = (0..PART as u32).map(picture).collect();
		let config = EncodeConfig::av1(frame.0, frame.1)
			.with_encoder_tuning_mode(pixelforge::EncoderTuningMode::LowLatency)
			.with_rate_control(RateMode::Variable.at(BITRATE))
			.with_frame_rate(FPS, 1)
			.with_gop_size(0)
			.with_virtual_buffer_size_ms(1000 / FPS)
			.with_initial_virtual_buffer_size_ms(0);
		let encoder = Encoder::new(context.clone(), config).unwrap();
		let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
		let mut converter = InputConverter::new(
			context.clone(),
			ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame,
				extent: conversion_extent(Codec::AV1, frame.0, frame.1).unwrap(),
				format: case.output,
				row_alignment: 4,
				color_space: ColorSpace::Bt709,
				full_range: false,
			},
		)
		.unwrap();
		let mut stream = Vec::new();
		// Still, moving, and moving at half the bitrate.
		for (part, bitrate) in [("still", BITRATE), ("moving", BITRATE), ("moving", BITRATE / 2)] {
			assert_eq!(encoder.set_bitrate(bitrate).unwrap(), bitrate);
			let mut sizes = Vec::new();
			for index in 0..PART {
				let source = &pictures[if part == "still" { 0 } else { index }];
				let first = stream.is_empty();
				let target = encoder.input_target().unwrap();
				converter
					.convert(source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
					.unwrap();
				let mut packet = block_on(encoder.encode(target).unwrap()).unwrap();
				assert_eq!(packet.is_key_frame, first, "{part} frame {index}");
				let padding =
					crate::session::stream::video::pipeline::padding::strip(&mut packet.data, video_format(Codec::AV1));
				assert_eq!(padding, 0, "{part} frame {index}: a variable bitrate must not pad");
				sizes.push(packet.data.len());
				stream.extend(packet.data);
			}
			let share = (bitrate / 8 / FPS) as usize;
			let mean = sizes.iter().sum::<usize>() / PART;
			let max = sizes.iter().max().unwrap();
			eprintln!("{part} at {bitrate} bps: mean {mean}, max {max} bytes a frame of {share}");
			// Grain may exceed the target of half the bitrate, but the stream as
			// a whole has to stay near what the client's link was told.
			assert!(mean <= share * 5 / 4, "{part}: far over the stream's bitrate");
		}
		let (w, h, frames) = decode(&stream, case).unwrap();
		assert!(w >= frame.0 && h >= frame.1, "decoded {w}x{h}");
		assert_eq!(frames.len(), 3 * PART);
	}

	pub(super) fn packed_chroma_encode_decode() {
		use crate::session::stream::video::pipeline::backend::NativeFormat;
		use crate::session::stream::video::{
			BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec, nvenc, packed_chroma,
		};

		let context = context();
		let frame = (1920, 1080);
		let coded = packed_chroma::coded_extent(frame.0, frame.1).unwrap();
		let rgb = smooth(frame);
		let bytes: Vec<u8> = (0..frame.1)
			.flat_map(|y| (0..frame.0).map(move |x| (x, y)))
			.flat_map(|(x, y)| rgb(x, y).map(|c| (c * 255.0).round() as u8).into_iter().chain([255]))
			.collect();
		let source = source_image(&context, frame, vk::Format::R8G8B8A8_UNORM, &bytes);
		let rgb = |x, y| {
			let offset = (y as usize * frame.0 as usize + x as usize) * 4;
			decode_texel(vk::Format::R8G8B8A8_UNORM, &bytes[offset..offset + 4])
		};
		let mut failures = Vec::new();
		for (codec, depth, _) in packed_chroma::PROFILES {
			let base = NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, depth, ColorRange::Limited);
			if let Err(error) = nvenc::probe_packed(&context, base) {
				assert_eq!(codec, VideoCodec::Av1, "{codec} {depth:?}: {error}");
				eprintln!("{codec} {depth:?}: {error}");
				continue;
			}
			let output = EncoderBackend::Nvenc
				.convert_format(ChromaFormat::Yuv420, depth)
				.unwrap();
			super::check_packed_chroma(&context, ConversionQueueMode::Auto, output).unwrap();
			if codec == VideoCodec::Hevc && depth == BitDepth::Ten {
				super::check_packed_luminance(&context, ConversionQueueMode::Auto).unwrap();
			}
			let case = CODEC_CASES
				.into_iter()
				.find(|case| {
					video_format(case.codec) == codec
						&& case.pixel_format == PixelFormat::Yuv420
						&& case.output == output
				})
				.unwrap();
			for range in [ColorRange::Limited, ColorRange::Full] {
				let sdr = NegotiatedVideoFormat { range, ..base };
				let pq = NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, range);
				for (format, hdr10_plus) in [
					Some((sdr, false)),
					(depth == BitDepth::Ten).then_some((pq, false)),
					(depth == BitDepth::Ten && codec == VideoCodec::Hevc).then_some((pq, true)),
				]
				.into_iter()
				.flatten()
				{
					let mut native = NativeFormat::for_probe(format).unwrap();
					(native.width, native.height) = coded;
					native.bitrate = 50_000_000;
					let mut encoder = nvenc::NvencEncoder::new(&context, native).unwrap();
					let (_, extent, row_alignment) = encoder.conversion();
					let space = if format.hdr {
						ColorSpace::Bt2020
					} else {
						ColorSpace::Bt709
					};
					let full_range = range == ColorRange::Full;
					let mut converter = InputConverter::new_with_packing(
						context.clone(),
						ConverterConfig {
							queue: ConversionQueueMode::Auto,
							frame,
							extent,
							format: output,
							row_alignment,
							color_space: space,
							full_range,
						},
						true,
					)
					.unwrap();
					if hdr10_plus {
						converter.enable_luminance().unwrap();
					}
					let target = encoder.input_target().unwrap();
					let outcome = converter
						.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
						.unwrap();
					let mut packet = block_on(encoder.encode(target).unwrap()).unwrap();
					assert_eq!(outcome.luminance.is_some(), hdr10_plus);
					if let Some(sample) = outcome.luminance {
						assert!(crate::session::stream::video::pipeline::hdr_sei::inject_hdr10_plus(
							&mut packet.data,
							&sample
						));
						assert!(!crate::session::stream::video::pipeline::hdr_sei::inject_hdr10_plus(
							&mut packet.data,
							&sample
						));
					}
					assert!(packet.is_key_frame);
					let (width, height, decoded) = decode(&packet.data, case).unwrap();
					assert_eq!((width, height), coded);
					assert_eq!(decoded.len(), 1);
					let full_chroma = if depth == BitDepth::Ten {
						ConvertFormat::Yuv444P10
					} else {
						ConvertFormat::Yuv444
					};
					let color = Color {
						space,
						full_range,
						..BT709_LIMITED
					};
					let expected = reference::convert(full_chroma, color, frame, (width, height / 2), &rgb, &|_| true);
					let expected = super::super::self_check::pack_reference(expected);
					let label = format!("{codec} {depth:?} {range:?} {:?} HDR10+={hdr10_plus}", format.transfer);
					compare_decoded(
						&label,
						&expected,
						&decoded,
						coded,
						depth == BitDepth::Ten,
						&mut failures,
					);
				}
			}
		}
		assert!(failures.is_empty(), "{}", failures.join("\n"));
	}

	/// Native (VA-API or NVENC) counterpart of [`encode_decode_matrix`] with
	/// the stream configuration: CBR, full range, one IDR request at frame 4
	/// and a reference invalidation at frame 8.
	pub(super) fn native_encode_decode_matrix(backend: EncoderBackend, loss_injection: bool) {
		use crate::session::stream::video::pipeline::backend::{ConventionalEncoder, EncoderInput, NativeFormat};
		use crate::session::stream::video::pipeline::{nvenc, vaapi};
		use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};

		let frame_count = std::env::var("MOONSHINE_TEST_RFI_FRAMES")
			.ok()
			.map(|v| v.parse::<usize>().unwrap())
			.unwrap_or(12);
		assert!((12..=300).contains(&frame_count));
		let loss_start = if frame_count > 264 { 260 } else { 6 };
		let lost = |index: usize| loss_injection && (loss_start..=loss_start + 2).contains(&index);
		let mut failures = Vec::new();
		let mut checked = 0;
		let capture_context = context();
		eprintln!("{} on {}", backend.label(), device_name(&capture_context));
		let color = Color {
			full_range: true,
			..BT709_LIMITED
		};
		let frames: Vec<(u32, u32)> = match std::env::var("MOONSHINE_TEST_E2E_FRAMES") {
			Ok(list) => list
				.split(',')
				.filter_map(|f| f.split_once('x'))
				.map(|(w, h)| (w.trim().parse().unwrap(), h.trim().parse().unwrap()))
				.collect(),
			Err(_) => vec![
				(1920, 1080),
				(1366, 768),
				(1440, 768),
				(1280, 720),
				(2880, 1920),
				(256, 144),
			],
		};
		let profiles = [
			(VideoCodec::H264, ChromaFormat::Yuv420, BitDepth::Eight),
			(VideoCodec::H264, ChromaFormat::Yuv444, BitDepth::Eight),
			(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Eight),
			(VideoCodec::Hevc, ChromaFormat::Yuv420, BitDepth::Ten),
			(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Eight),
			(VideoCodec::Hevc, ChromaFormat::Yuv444, BitDepth::Ten),
			(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Eight),
			(VideoCodec::Av1, ChromaFormat::Yuv420, BitDepth::Ten),
		];
		for (codec, chroma, depth) in profiles {
			let format = NegotiatedVideoFormat::sdr(codec, chroma, depth, ColorRange::Full);
			let probe = match backend {
				EncoderBackend::Vaapi => vaapi::probe(&capture_context, format),
				EncoderBackend::Nvenc => nvenc::probe(&capture_context, format),
				EncoderBackend::Vulkan => unreachable!("covered by encode_decode_matrix"),
			};
			let profile = format!("{} {codec:?} {chroma:?} {depth:?}", backend.label());
			if let Err(error) = probe {
				eprintln!("{profile}: not encoded ({error}); skipped");
				continue;
			}
			let case = CODEC_CASES
				.into_iter()
				.find(|case| {
					let pixel_format = match chroma {
						ChromaFormat::Yuv420 => PixelFormat::Yuv420,
						ChromaFormat::Yuv444 => PixelFormat::Yuv444,
					};
					let bits = match depth {
						BitDepth::Eight => EncodeBitDepth::Eight,
						BitDepth::Ten => EncodeBitDepth::Ten,
					};
					let case_codec = match case.codec {
						Codec::H264 => VideoCodec::H264,
						Codec::H265 => VideoCodec::Hevc,
						Codec::AV1 => VideoCodec::Av1,
					};
					case_codec == codec && case.pixel_format == pixel_format && case.depth == bits
				})
				.expect("a decoder case for every native profile");
			for &frame in &frames {
				let label = format!("{profile} {}x{}", frame.0, frame.1);
				if std::env::var("MOONSHINE_TEST_E2E_FILTER").is_ok_and(|filter| !label.contains(&filter)) {
					continue;
				}
				let format = NativeFormat {
					codec,
					chroma,
					bit_depth: depth,
					width: frame.0,
					height: frame.1,
					fps: 60,
					// Abrupt moving-picture color changes need enough bits for
					// the strict reference tolerance, before any loss is injected.
					bitrate: if loss_injection { 100_000_000 } else { 50_000_000 },
					color: pixelforge::ColorDescription::bt709().with_full_range(true),
				};
				let created = match backend {
					EncoderBackend::Vaapi => vaapi::VaapiEncoder::new(&capture_context, format).map(|encoder| {
						let (format, extent) = encoder.conversion();
						(ConventionalEncoder::Vaapi(encoder), format, extent, 4)
					}),
					_ => nvenc::NvencEncoder::new(&capture_context, format).map(|encoder| {
						let (format, extent, alignment) = encoder.conversion();
						(ConventionalEncoder::Nvenc(encoder), format, extent, alignment)
					}),
				};
				let (mut encoder, output, extent, alignment) = match created {
					Ok(created) => created,
					// The probe accepted the profile: a stream-sized encoder must work.
					Err(error) if frame == (1920, 1080) => {
						failures.push(format!("{label}: encoder creation failed: {error}"));
						continue;
					},
					Err(error) => {
						eprintln!("{label}: encoder creation failed ({error}); skipped");
						continue;
					},
				};
				let retained = match &encoder {
					ConventionalEncoder::Vaapi(e) => e.reference_capacity(),
					_ => 0,
				};
				eprintln!("{label}: decoder-retained reference capacity {retained}");
				checked += 1;
				let rgb = smooth(frame);
				let moving = |index: usize, x, y| {
					let mut pixel = rgb(x, y);
					if loss_injection {
						pixel[index % 3] = 0.15 + 0.7 * ((index % 4) as f32 / 3.0);
					}
					pixel.map(|c| (c * 255.0).round() / 255.0)
				};
				let bytes: Vec<u8> = (0..frame.1)
					.flat_map(|y| (0..frame.0).map(move |x| (x, y)))
					.flat_map(|(x, y)| rgb(x, y).map(|c| (c * 255.0).round() as u8).into_iter().chain([255]))
					.collect();
				let decoded_rgb = |x: u32, y: u32| {
					let offset = (y as usize * frame.0 as usize + x as usize) * 4;
					decode_texel(vk::Format::R8G8B8A8_UNORM, &bytes[offset..offset + 4])
				};
				let source = source_image(&capture_context, frame, vk::Format::R8G8B8A8_UNORM, &bytes);
				let mut converter = InputConverter::new(
					capture_context.clone(),
					ConverterConfig {
						queue: ConversionQueueMode::Auto,
						frame,
						extent,
						format: output,
						row_alignment: alignment,
						color_space: ColorSpace::Bt709,
						full_range: color.full_range,
					},
				)
				.unwrap();
				encoder.prepare_converter(&mut converter, ConversionQueueMode::Auto);
				let mut stream = Vec::new();
				let mut keys = Vec::new();
				let mut error = None;
				for index in 0..frame_count {
					match index {
						2 => {
							assert_eq!(encoder.set_bitrate(format.bitrate / 2).unwrap(), format.bitrate / 2);
						},
						5 => {
							assert_eq!(encoder.set_bitrate(format.bitrate).unwrap(), format.bitrate);
						},
						7 => {
							assert_eq!(encoder.set_bitrate(u32::MAX).unwrap(), format.bitrate);
						},
						4 => encoder.request_idr(),
						8 => {
							encoder.invalidate_reference_frames(6);
						},
						_ => {},
					}
					if loss_injection && index == loss_start + 2 {
						encoder.invalidate_reference_frames(loss_start as u64);
					}
					if loss_injection && index == loss_start + 3 {
						encoder.invalidate_reference_frames(loss_start as u64 + 2);
					}
					let moving_source = loss_injection.then(|| {
						let bytes: Vec<u8> = (0..frame.1)
							.flat_map(|y| (0..frame.0).map(move |x| (x, y)))
							.flat_map(|(x, y)| {
								moving(index, x, y)
									.map(|c| (c * 255.0).round() as u8)
									.into_iter()
									.chain([255])
							})
							.collect();
						source_image(&capture_context, frame, vk::Format::R8G8B8A8_UNORM, &bytes)
					});
					let packet = encoder.input_target().map_err(|e| e.to_string()).and_then(|target| {
						converter
							.convert(
								moving_source.as_ref().unwrap_or(&source),
								vk::Format::R8G8B8A8_UNORM,
								false,
								false,
								&[None, None],
								target,
							)
							.map_err(|e| format!("convert: {e:?}"))?;
						let future = encoder.encode(target).map_err(|e| e.to_string())?;
						block_on(future).map_err(|e| e.to_string())
					});
					match packet {
						Ok(mut packet) => {
							crate::session::stream::video::pipeline::padding::strip(
								&mut packet.data,
								video_format(case.codec),
							);
							keys.push(packet.is_key_frame);
							if !(lost(index)) {
								stream.extend(packet.data);
							}
						},
						Err(e) => {
							error = Some(format!("{label} frame {index}: {e}"));
							break;
						},
					}
				}
				drop(converter);
				drop(encoder);
				if let Some(error) = error {
					failures.push(error);
					continue;
				}
				if !keys[0] || !keys[4] || keys[1..4].iter().chain(&keys[5..8]).any(|&key| key) {
					failures.push(format!("{label}: key frames {keys:?}, expected frames 0 and 4"));
				}
				if retained > 1 && (keys[8] || loss_injection && (keys[loss_start + 2] || keys[loss_start + 3])) {
					failures.push(format!("{label}: retained safe parent should avoid IDR: {keys:?}"));
				}
				let key_frames: Vec<usize> = (0..keys.len()).filter(|&i| keys[i]).collect();
				eprintln!("{label}: {} bytes, key frames {key_frames:?}", stream.len());
				if let Some(directory) = std::env::var_os("MOONSHINE_TEST_E2E_SAVE_DIR") {
					std::fs::create_dir_all(&directory).unwrap();
					let path =
						std::path::Path::new(&directory).join(format!("{}.{}", label.replace(' ', "-"), case.demuxer));
					std::fs::write(path, &stream).unwrap();
				}
				let (w, h, decoded) = match decode(&stream, case) {
					Ok(decoded) => decoded,
					Err(e) => {
						failures.push(format!("{label}: {e}"));
						continue;
					},
				};
				let expected_count = if loss_injection { frame_count - 3 } else { frame_count };
				if (w, h) != frame || decoded.len() != expected_count {
					failures.push(format!(
						"{label}: decoded {} frames of {w}x{h}, expected {expected_count} of {frame:?}",
						decoded.len()
					));
					continue;
				}
				if loss_injection {
					for (index, decoded) in (0..frame_count).filter(|i| !lost(*i)).zip(&decoded) {
						let expected =
							reference::convert(output, color, frame, frame, &|x, y| moving(index, x, y), &|_| true);
						compare_decoded(
							&format!("{label} surviving AU {index}"),
							&expected,
							std::slice::from_ref(decoded),
							frame,
							depth == BitDepth::Ten,
							&mut failures,
						);
					}
				} else {
					let expected = reference::convert(output, color, frame, frame, &decoded_rgb, &|_| true);
					compare_decoded(
						&label,
						&expected,
						&decoded,
						frame,
						depth == BitDepth::Ten,
						&mut failures,
					);
				}
			}
		}
		assert!(checked > 0, "{} encoded no profile on this GPU", backend.label());
		assert!(failures.is_empty(), "encode/decode mismatches: {failures:#?}");
	}

	/// Run `ffmpeg` or `ffprobe` (`program`, with `arguments` before and
	/// `output` after the input) on a raw elementary stream.
	fn run_on_stream(
		program: &str,
		stream: &[u8],
		case: CodecCase,
		arguments: &[&str],
		output: &[&str],
	) -> Result<Vec<u8>, String> {
		static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
		let path = std::env::temp_dir().join(format!(
			"pyroshine-bt601-{}-{}.{}",
			std::process::id(),
			NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
			case.demuxer
		));
		std::fs::write(&path, stream).unwrap();
		let result = std::process::Command::new(program)
			.args(["-v", "error", "-f", case.demuxer])
			.args(arguments)
			.arg(&path)
			.args(output)
			.output();
		let _ = std::fs::remove_file(&path);
		let result = result.map_err(|e| format!("{program}: {e}"))?;
		if !result.status.success() {
			return Err(format!("{program}: {}", String::from_utf8_lossy(&result.stderr)));
		}
		Ok(result.stdout)
	}

	/// What a stream says about its colors, in `ffprobe`'s names: primaries,
	/// transfer, matrix and range.
	fn stream_colors(stream: &[u8], case: CodecCase) -> Result<[String; 4], String> {
		let output = run_on_stream(
			"ffprobe",
			stream,
			case,
			&["-select_streams", "v:0"],
			&[
				"-show_entries",
				"stream=color_primaries,color_transfer,color_space,color_range",
				"-of",
				"default=noprint_wrappers=1",
			],
		)?;
		let output = String::from_utf8_lossy(&output);
		let value = |name: &str| {
			output
				.lines()
				.find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
				.unwrap_or("missing")
				.to_string()
		};
		Ok(["color_primaries", "color_transfer", "color_space", "color_range"].map(value))
	}

	/// The first picture of a stream as full-range 8-bit RGB, converted by
	/// `ffmpeg` with the matrix the stream names (`auto`) or a forced one.
	fn decode_rgb(stream: &[u8], case: CodecCase, matrix: &str) -> Result<Vec<u8>, String> {
		let filter = format!("scale=in_color_matrix={matrix}:flags=accurate_rnd+full_chroma_int,format=rgb24");
		run_on_stream(
			"ffmpeg",
			stream,
			case,
			&["-i"],
			&["-frames:v", "1", "-vf", &filter, "-f", "rawvideo", "-"],
		)
	}

	/// Mean absolute difference per sample of two RGB pictures, in 8-bit codes.
	fn rgb_error(decoded: &[u8], (w, h): (u32, u32), rgb: &dyn Fn(u32, u32) -> [f32; 3]) -> Result<f64, String> {
		let samples = (w * h * 3) as usize;
		if decoded.len() != samples {
			return Err(format!("decoded {} RGB bytes, expected {samples}", decoded.len()));
		}
		let mut sum = 0.0;
		for y in 0..h {
			for x in 0..w {
				let offset = ((y * w + x) * 3) as usize;
				for (channel, want) in rgb(x, y).into_iter().enumerate() {
					sum += (f64::from(decoded[offset + channel]) - f64::from(want) * 255.0).abs();
				}
			}
		}
		Ok(sum / samples as f64)
	}

	/// Rec.601 streams of `backend`, created from the negotiated format as
	/// the stream setup creates them.
	pub(super) fn bt601_streams(backend: EncoderBackend) {
		use crate::session::capture::frame::FrameColorSpace;
		use crate::session::stream::video::pipeline::backend::NativeFormat;
		use crate::session::stream::video::pipeline::color::{chroma_siting_for, color_description_for, frame_color};
		use crate::session::stream::video::pipeline::{nvenc, vaapi};
		use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};

		const FRAME: (u32, u32) = (1280, 720);
		const FRAMES: usize = 3;
		let capture_context = context();
		eprintln!("{} on {}", backend.label(), device_name(&capture_context));
		let rgb = smooth(FRAME);
		let bytes: Vec<u8> = (0..FRAME.1)
			.flat_map(|y| (0..FRAME.0).map(move |x| (x, y)))
			.flat_map(|(x, y)| rgb(x, y).map(|c| (c * 255.0).round() as u8).into_iter().chain([255]))
			.collect();
		let source_rgb = |x: u32, y: u32| {
			let offset = (y as usize * FRAME.0 as usize + x as usize) * 4;
			decode_texel(vk::Format::R8G8B8A8_UNORM, &bytes[offset..offset + 4])
		};
		let source = source_image(&capture_context, FRAME, vk::Format::R8G8B8A8_UNORM, &bytes);
		let mut failures = Vec::new();
		let mut checked = 0;
		for (codec, encode_codec) in [
			(VideoCodec::H264, Codec::H264),
			(VideoCodec::Hevc, Codec::H265),
			(VideoCodec::Av1, Codec::AV1),
		] {
			let case = CODEC_CASES
				.into_iter()
				.find(|case| {
					case.codec == encode_codec
						&& case.pixel_format == PixelFormat::Yuv420
						&& case.depth == EncodeBitDepth::Eight
				})
				.expect("an 8-bit 4:2:0 case for every codec");
			for range in [ColorRange::Limited, ColorRange::Full] {
				let full_range = range == ColorRange::Full;
				let label = format!("{} {codec:?} BT.601 {range:?}", backend.label());
				let format =
					NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, BitDepth::Eight, range).with_bt601_sdr();
				let description = color_description_for(format).unwrap();
				let (space, signaled, white_nits) = frame_color(format, FrameColorSpace::Srgb);
				assert_eq!((space, signaled), (ColorSpace::Bt601, description));
				let created = match backend {
					EncoderBackend::Vulkan => {
						let config = encoder_config(case, FRAME, true).with_color(StreamColor::Other(description));
						EncoderCapabilities::query(&capture_context, &config)
							.map_err(|e| e.to_string())
							.and_then(|caps| check_frame(&caps, encode_codec, FRAME.0, FRAME.1))
							.and_then(|()| Encoder::new(capture_context.clone(), config).map_err(|e| e.to_string()))
							.map(|encoder| {
								let extent = conversion_extent(encode_codec, FRAME.0, FRAME.1).unwrap();
								let encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
								(encoder, case.output, extent, 4)
							})
					},
					EncoderBackend::Vaapi | EncoderBackend::Nvenc => {
						let native = NativeFormat {
							codec,
							chroma: ChromaFormat::Yuv420,
							bit_depth: BitDepth::Eight,
							width: FRAME.0,
							height: FRAME.1,
							fps: 60,
							bitrate: 50_000_000,
							color: description,
						};
						if backend == EncoderBackend::Vaapi {
							vaapi::probe(&capture_context, format)
								.and_then(|()| vaapi::VaapiEncoder::new(&capture_context, native))
								.map(|encoder| {
									let (format, extent) = encoder.conversion();
									(ConventionalEncoder::Vaapi(encoder), format, extent, 4)
								})
						} else {
							nvenc::probe(&capture_context, format)
								.and_then(|()| nvenc::NvencEncoder::new(&capture_context, native))
								.map(|encoder| {
									let (format, extent, alignment) = encoder.conversion();
									(ConventionalEncoder::Nvenc(encoder), format, extent, alignment)
								})
						}
					},
				};
				let (mut encoder, output, extent, row_alignment) = match created {
					Ok(created) => created,
					Err(error) => {
						eprintln!("{label}: not encoded ({error}); skipped");
						continue;
					},
				};
				checked += 1;
				let mut converter = InputConverter::new(
					capture_context.clone(),
					ConverterConfig {
						queue: ConversionQueueMode::Auto,
						frame: FRAME,
						extent,
						format: output,
						row_alignment,
						color_space: space,
						full_range,
					},
				)
				.unwrap();
				converter.set_chroma_siting(chroma_siting_for(format));
				encoder.prepare_converter(&mut converter, ConversionQueueMode::Auto);
				converter.set_color(space, full_range, white_nits);
				let mut stream = Vec::new();
				for _ in 0..FRAMES {
					let target = encoder.input_target().unwrap();
					converter
						.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
						.unwrap();
					let mut packet = block_on(encoder.encode(target).unwrap()).unwrap();
					crate::session::stream::video::pipeline::padding::strip(
						&mut packet.data,
						video_format(encode_codec),
					);
					stream.extend(packet.data);
				}
				drop(converter);
				drop(encoder);
				if let Some(directory) = std::env::var_os("MOONSHINE_TEST_E2E_SAVE_DIR") {
					std::fs::create_dir_all(&directory).unwrap();
					let path =
						std::path::Path::new(&directory).join(format!("{}.{}", label.replace(' ', "-"), case.demuxer));
					std::fs::write(path, &stream).unwrap();
				}

				// The planes are the BT.601 reference's.
				let (w, h, decoded) = match decode(&stream, case) {
					Ok(decoded) => decoded,
					Err(error) => {
						failures.push(format!("{label}: {error}"));
						continue;
					},
				};
				if w < FRAME.0 || h < FRAME.1 || decoded.len() != FRAMES {
					failures.push(format!("{label}: decoded {} frames of {w}x{h}", decoded.len()));
					continue;
				}
				let color = Color {
					space: ColorSpace::Bt601,
					full_range,
					sdr_white_nits: 203.0,
					siting: chroma_siting_for(format),
				};
				// AV1 pictures may be coded larger than the frame; the columns
				// and rows past it replicate its edge, as the reference does.
				let expected = reference::convert(case.output, color, FRAME, (w, h), &source_rgb, &|_| true);
				compare_decoded(&label, &expected, &decoded, (w, h), false, &mut failures);
				// The stream says what it holds: sRGB samples with the BT.601 matrix.
				let range_name = if full_range { "pc" } else { "tv" };
				match stream_colors(&stream, case) {
					Ok(colors) if colors == ["bt709", "iec61966-2-1", "smpte170m", range_name] => {},
					Ok(colors) => failures.push(format!("{label}: the stream signals {colors:?}")),
					Err(error) => failures.push(format!("{label}: {error}")),
				}

				// A decoder that follows the stream shows the source's colors;
				// one that assumes BT.709 does not.
				let error = |matrix: &str| {
					decode_rgb(&stream, case, matrix).and_then(|decoded| {
						// Compare the frame itself: `ffmpeg` crops H.264 and HEVC
						// to it, and this AV1 extent is on the picture grid.
						rgb_error(&decoded, FRAME, &source_rgb)
					})
				};
				match (error("auto"), error("bt709")) {
					(Ok(followed), Ok(assumed)) => {
						eprintln!("{label}: RGB error {followed:.2} codes as signaled, {assumed:.2} decoded as BT.709");
						if followed > 2.0 || assumed < 3.0 * followed.max(1.0) {
							failures.push(format!(
								"{label}: RGB error {followed:.2} codes as signaled, {assumed:.2} decoded as BT.709"
							));
						}
					},
					(Err(error), _) | (_, Err(error)) => failures.push(format!("{label}: {error}")),
				}
			}
		}
		assert!(checked > 0, "{} encoded no Rec.601 stream on this GPU", backend.label());
		assert!(failures.is_empty(), "Rec.601 stream mismatches: {failures:#?}");
	}

	/// Compare decoded frames with the reference planes: lossy coding error
	/// only (see the thresholds below), per plane and frame.
	fn compare_decoded(
		label: &str,
		expected: &Planes,
		frames: &[DecodedFrame],
		coded: (u32, u32),
		ten: bool,
		failures: &mut Vec<String>,
	) {
		let expected_planes = [
			expected.luma.clone(),
			expected.chroma.iter().map(|c| c[0]).collect::<Vec<_>>(),
			expected.chroma.iter().map(|c| c[1]).collect::<Vec<_>>(),
		];
		let scale = if ten { 4.0 } else { 1.0 };
		for (index, decoded) in frames.iter().enumerate() {
			let mut line = format!("{label} frame {index}:");
			let mut failed = false;
			for plane in 0..3 {
				let (want, got) = (&expected_planes[plane], &decoded[plane]);
				if want.len() != got.len() {
					failures.push(format!(
						"{label}: plane {plane} has {} samples, expected {}",
						got.len(),
						want.len()
					));
					continue;
				}
				let n = want.len() as f64;
				let mean = |v: &[u16]| v.iter().map(|&s| f64::from(s)).sum::<f64>() / n;
				let errors = || want.iter().zip(got).map(|(&a, &b)| f64::from(a.abs_diff(b)));
				let mae = errors().sum::<f64>() / n;
				let (worst, max) = errors()
					.enumerate()
					.fold((0, 0.0), |best, (i, e)| if e > best.1 { (i, e) } else { best });
				let width = if want.len() == expected_planes[0].len() {
					coded.0
				} else {
					coded.0.div_ceil(2)
				} as usize;
				let bias = mean(got) - mean(want);
				line += &format!(
					" {} mae {:.2} max {:.0} at {:?} bias {:+.2};",
					["Y", "Cb", "Cr"][plane],
					mae / scale,
					max / scale,
					(worst % width, worst / width),
					bias / scale
				);
				// Lossy coding error only: a green tint shifts mean chroma
				// by tens of codes, a layout defect raises the MAE, and a
				// corrupted block or an unencoded padding row is off by
				// ~200 codes in a few samples (lossy coding stays within
				// ~32 codes at color-bar edges). The mean is only
				// meaningful over enough samples: below one 8x8 transform
				// block (a 2x2 4:2:0 frame has one chroma sample) it is a
				// single DC quantization error, up to 8 codes at the rate
				// controller's starting QP of 24 (AMD H.264).
				let wrong =
					max / scale > 64.0 || (n >= 64.0 && mae / scale > 2.5) || (n >= 4096.0 && bias.abs() / scale > 1.0);
				if wrong {
					failed = true;
					if plane > 0 && index == 0 {
						let dims = if want.len() == expected_planes[0].len() {
							coded
						} else {
							(coded.0.div_ceil(2), coded.1.div_ceil(2))
						};
						eprintln!("{label}: {}", diagnose(want, got, &expected_planes[0], dims));
					}
				}
			}
			if failed {
				failures.push(line.clone());
			}
			eprintln!("{line}");
		}
	}

	/// Locate a wrong decoded plane: the best integer shift against the
	/// expected plane, and its error against the luma plane.
	fn diagnose(want: &[u16], got: &[u16], luma: &[u16], (w, h): (u32, u32)) -> String {
		let (w, h) = (w as i64, h as i64);
		let mae = |dx: i64, dy: i64, reference: &[u16]| {
			let (mut sum, mut n) = (0u64, 0u64);
			for y in (h / 8..h - h / 8).step_by(3) {
				for x in (w / 8..w - w / 8).step_by(3) {
					let (sx, sy) = (x + dx, y + dy);
					if sx < 0 || sy < 0 || sx >= w || sy >= h {
						continue;
					}
					sum += u64::from(reference[(sy * w + sx) as usize].abs_diff(got[(y * w + x) as usize]));
					n += 1;
				}
			}
			if n == 0 { f64::INFINITY } else { sum as f64 / n as f64 }
		};
		let mut best = (f64::MAX, 0, 0);
		for dy in -4..=4 {
			for dx in -24..=24 {
				let error = mae(dx, dy, want);
				if error < best.0 {
					best = (error, dx, dy);
				}
			}
		}
		let row_samples = 8.min(w - w / 2) as usize;
		let rows: Vec<String> = (0..4.min(h - h / 2))
			.map(|y| {
				let y = (h / 2 + y) * w + w / 2;
				format!(
					"{:?} vs {:?}",
					&got[y as usize..y as usize + row_samples],
					&want[y as usize..y as usize + row_samples]
				)
			})
			.collect();
		let versus_luma = if luma.len() == want.len() {
			format!("{:.2}", mae(0, 0, luma))
		} else {
			"-".to_string()
		};
		format!(
			"best shift ({}, {}) mae {:.2}; mae vs luma {versus_luma}; centre rows got vs want: {}",
			best.1,
			best.2,
			best.0,
			rows.join(" | ")
		)
	}

	/// Encoder for the slot/recovery fixtures, or `None` when the GPU does
	/// not encode this configuration.
	fn recovery_encoder(case: CodecCase) -> Option<(VideoContext, Encoder, (u32, u32))> {
		let size = (256u32, 128u32);
		let (context, encoder) = encoder(case, size)?;
		Some((context, encoder, size))
	}

	pub(super) fn slot_rotation() {
		let (_context, encoder, _) = recovery_encoder(CODEC_CASES[2]).expect("HEVC encoder");
		let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
		let image = |target: Target| match target {
			Target::Image { image, .. } => image,
			_ => unreachable!("Vulkan Video encodes from its own input images"),
		};
		let mut inputs = vec![image(encoder.input_target().unwrap())];
		for _ in 0..4 {
			let target = encoder.input_target().unwrap();
			block_on(encoder.encode(target).unwrap()).unwrap();
			inputs.push(image(encoder.input_target().unwrap()));
		}
		assert_ne!(inputs[0], inputs[1], "encode advances the input slot");
		assert_eq!(inputs[0], inputs[2], "the pinned encoder has two input slots");
		assert_eq!(inputs[1], inputs[3]);
		assert_eq!(inputs[2], inputs[4]);
	}

	fn mean(plane: &[u16]) -> f64 {
		plane.iter().map(|&v| f64::from(v)).sum::<f64>() / plane.len() as f64
	}

	pub(super) fn static_recovery_decode() {
		// Distinct grey levels; each run's last level differs from every slot
		// a stale recovery could read.
		const LEVELS: [u8; 5] = [200, 40, 120, 160, 80];
		let mut failures = Vec::new();
		let mut checked = 0;
		for (case, preceding) in [CODEC_CASES[0], CODEC_CASES[2], CODEC_CASES[3], CODEC_CASES[6]]
			.into_iter()
			.flat_map(|case| [1usize, 2, 5].map(|preceding| (case, preceding)))
		{
			let Some((context, encoder, (w, h))) = recovery_encoder(case) else {
				eprintln!("{case:?}: not encoded by this GPU; skipped");
				continue;
			};
			// Through the production encoder interface, as the loop uses it.
			let mut encoder = ConventionalEncoder::Vulkan(VulkanEncoder::new(encoder));
			checked += 1;
			let extent = conversion_extent(case.codec, w, h).unwrap();
			let mut converter = InputConverter::new(
				context.clone(),
				ConverterConfig {
					queue: ConversionQueueMode::Auto,
					frame: (w, h),
					extent,
					format: case.output,
					row_alignment: 4,
					color_space: ColorSpace::Bt709,
					full_range: true,
				},
			)
			.unwrap();
			let mut stream = Vec::new();
			for &level in &LEVELS[..preceding] {
				let pixels: Vec<u8> = (0..w * h).flat_map(|_| [level, level, level, 255]).collect();
				let source = source_image(&context, (w, h), vk::Format::R8G8B8A8_UNORM, &pixels);
				// The conventional loop's per-frame step (timeline-chained GPU handoff).
				let target = encoder.input_target().unwrap();
				let done = converter
					.submit_convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
					.unwrap();
				let future = encoder.encode_after(target, &[done]).unwrap();
				converter.finish_convert().unwrap();
				assert!(converter.transient_views.is_empty());
				assert!(
					converter.transient_views.capacity() > 0,
					"the next frame reuses the list of views"
				);
				stream.extend(block_on(future).unwrap().data);
			}
			// Static scene: two recovery keyframes in a row, no new conversion.
			for _ in 0..2 {
				encoder.request_idr();
				let restore = |_: &mut _, target| match converter.copy_last_output(target) {
					Ok(true) => Ok(()),
					Ok(false) => panic!("a conversion completed"),
					Err(e) => Err(super::super::super::backend::EncodeError::Vulkan(
						pixelforge::PixelForgeError::Vulkan {
							call: "copy the last conversion",
							result: e,
						},
					)),
				};
				let recovery =
					block_on(super::super::super::conventional::encode_static_recovery(&mut encoder, restore).unwrap())
						.unwrap();
				assert!(recovery.is_key_frame, "the recovery frame is an IDR");
				stream.extend(recovery.data);
			}
			let (_, _, frames) = decode(&stream, case).unwrap();
			assert_eq!(frames.len(), preceding + 2, "decoded frame count");
			let latest = mean(&frames[preceding - 1][0]);
			for recovered in [mean(&frames[preceding][0]), mean(&frames[preceding + 1][0])] {
				let line = format!(
					"{:?} {:?}: after {preceding} frame(s): latest scene luma {latest:.1}, recovery luma {recovered:.1}",
					case.codec, case.depth
				);
				eprintln!("{line}");
				let scale = if case.depth == EncodeBitDepth::Ten { 4.0 } else { 1.0 };
				if (latest - recovered).abs() > 4.0 * scale {
					failures.push(line);
				}
			}
		}
		assert!(checked > 0, "no conventional codec could be checked");
		assert!(
			failures.is_empty(),
			"review 2026-10-05 BUG-002: static recovery did not decode to the latest scene: {failures:#?}"
		);
	}

	/// [`static_recovery_decode`] through a native encoder. The recovery follows
	/// the last frame at once, so its encode may still read the input that is
	/// replayed.
	pub(super) fn native_static_recovery_decode(backend: EncoderBackend) {
		use crate::session::stream::video::pipeline::{backend::NativeFormat, conventional, nvenc, vaapi};
		use crate::session::stream::video::{BitDepth, ChromaFormat, VideoCodec};
		const LEVELS: [u8; 5] = [200, 40, 120, 160, 80];
		let context = context();
		let (w, h) = (1280u32, 720u32);
		let mut failures = Vec::new();
		let mut checked = 0;
		// NV12, P010 and packed 4:4:4 take different ways into the input.
		for (case, chroma, depth) in [
			(CODEC_CASES[0], ChromaFormat::Yuv420, BitDepth::Eight),
			(CODEC_CASES[2], ChromaFormat::Yuv420, BitDepth::Eight),
			(CODEC_CASES[3], ChromaFormat::Yuv420, BitDepth::Ten),
			(CODEC_CASES[4], ChromaFormat::Yuv444, BitDepth::Eight),
		] {
			let format = NativeFormat {
				codec: if case.codec == Codec::H264 {
					VideoCodec::H264
				} else {
					VideoCodec::Hevc
				},
				chroma,
				bit_depth: depth,
				width: w,
				height: h,
				fps: 60,
				bitrate: 20_000_000,
				color: pixelforge::ColorDescription::bt709().with_full_range(true),
			};
			for preceding in [1usize, 2, 5] {
				let label = format!("{} {chroma:?} {depth:?} {:?}", backend.label(), case.codec);
				let created = match backend {
					EncoderBackend::Vaapi => vaapi::VaapiEncoder::new(&context, format).map(|encoder| {
						let (output, extent) = encoder.conversion();
						(ConventionalEncoder::Vaapi(encoder), output, extent, 4)
					}),
					_ => nvenc::NvencEncoder::new(&context, format).map(|encoder| {
						let (output, extent, alignment) = encoder.conversion();
						(ConventionalEncoder::Nvenc(encoder), output, extent, alignment)
					}),
				};
				let (mut encoder, output, extent, row_alignment) = match created {
					Ok(created) => created,
					Err(error) => {
						eprintln!("{label}: skipped ({error})");
						continue;
					},
				};
				checked += 1;
				let mut converter = InputConverter::new(
					context.clone(),
					ConverterConfig {
						queue: ConversionQueueMode::Auto,
						frame: (w, h),
						extent,
						format: output,
						row_alignment,
						color_space: ColorSpace::Bt709,
						full_range: true,
					},
				)
				.unwrap();
				encoder.prepare_converter(&mut converter, ConversionQueueMode::Auto);
				if backend == EncoderBackend::Vaapi {
					let refused = crate::session::stream::video::pipeline::vaapi::REFUSE_SHADER.get();
					let written = converter.external.is_some();
					assert!(!(refused && written), "{label}: a refused import");
					eprintln!("{label}: surfaces written by the shader: {written}");
				}
				let mut packets = Vec::new();
				for &level in &LEVELS[..preceding] {
					let pixels: Vec<u8> = (0..w * h).flat_map(|_| [level, level, level, 255]).collect();
					let source = source_image(&context, (w, h), vk::Format::R8G8B8A8_UNORM, &pixels);
					let target = encoder.input_target().unwrap();
					converter
						.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
						.unwrap();
					packets.push(encoder.encode(target).unwrap());
				}
				for _ in 0..3 {
					encoder.request_idr();
					let restore = |_: &mut _, target| {
						assert!(converter.copy_last_output(target).unwrap(), "a conversion completed");
						Ok(())
					};
					packets.push(conventional::encode_static_recovery(&mut encoder, restore).unwrap());
				}
				let mut stream = Vec::new();
				for packet in packets {
					stream.extend(block_on(packet).unwrap().data);
				}
				let (_, _, frames) = decode(&stream, case).unwrap();
				assert_eq!(frames.len(), preceding + 3, "{label}: decoded frame count");
				let levels: Vec<f64> = frames.iter().map(|frame| mean(&frame[0])).collect();
				let scale = if depth == BitDepth::Ten { 4.0 } else { 1.0 };
				eprintln!("{label}: luma {levels:.1?} after {preceding} scene(s)");
				if levels[preceding..]
					.iter()
					.any(|level| (level - levels[preceding - 1]).abs() > 4.0 * scale)
				{
					failures.push(format!("{label}: {levels:.1?} after {preceding} scene(s)"));
				}
			}
		}
		assert!(checked > 0, "{} encoded no profile on this GPU", backend.label());
		assert!(failures.is_empty(), "an older scene was replayed: {failures:#?}");
	}

	/// Production-shaped timing: conversion into a real encoder input slot.
	/// The same frames and formats are measured by the pre-change converter
	/// for before/after comparisons (aligned extents only).
	pub(super) fn timing() {
		let mut rng = Rng(7);
		for (frame, codec) in [
			((1920u32, 1080u32), Codec::H265),
			((2560, 1440), Codec::H265),
			((3840, 2160), Codec::H265),
			((3440, 1440), Codec::H265),
			((1366, 768), Codec::H265),
			((1365, 767), Codec::AV1),
		] {
			for (format, depth) in [
				(ConvertFormat::Nv12, EncodeBitDepth::Eight),
				(ConvertFormat::P010, EncodeBitDepth::Ten),
			] {
				let case = CodecCase {
					codec,
					depth,
					pixel_format: PixelFormat::Yuv420,
					output: format,
					demuxer: "",
					pix_fmt: "",
				};
				let Some((context, encoder)) = encoder(case, frame) else {
					eprintln!(
						"{format:?} {codec:?} {}x{}: not encoded by this GPU; skipped",
						frame.0, frame.1
					);
					continue;
				};
				let bytes = pattern(&mut rng, vk::Format::R8G8B8A8_UNORM, frame);
				let source = source_image(&context, frame, vk::Format::R8G8B8A8_UNORM, &bytes);
				let extent = conversion_extent(codec, frame.0, frame.1).unwrap();
				// Conversions only: the slot is never submitted.
				let slot = encoder.input_slot().unwrap();
				let target = Target::encoder_input_slot(&slot);
				for mode in [ConversionQueueMode::Graphics, ConversionQueueMode::Auto] {
					let mut converter = InputConverter::new(
						context.clone(),
						ConverterConfig {
							queue: mode,
							frame,
							extent,
							format,
							row_alignment: 4,
							color_space: ColorSpace::Bt709,
							full_range: false,
						},
					)
					.unwrap();
					for _ in 0..20 {
						converter
							.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
							.unwrap();
					}
					const N: u32 = 300;
					let (mut wall_ns, mut gpu_ns, mut gpu_samples) = (0u128, 0u64, 0u32);
					for _ in 0..N {
						let t = std::time::Instant::now();
						if let Some(ns) = converter
							.convert(&source, vk::Format::R8G8B8A8_UNORM, false, false, &[None, None], target)
							.unwrap()
							.gpu_ns
						{
							gpu_ns += ns;
							gpu_samples += 1;
						}
						wall_ns += t.elapsed().as_nanos();
					}
					let gpu_us = if gpu_samples > 0 {
						gpu_ns as f64 / f64::from(gpu_samples) / 1e3
					} else {
						0.0
					};
					eprintln!(
						"TIMING {} {format:?} {}x{} (conversion {}x{}) {mode:?} async={}: {:.1} us GPU, {:.1} us wall",
						device_name(&context),
						frame.0,
						frame.1,
						extent.0,
						extent.1,
						converter.async_compute,
						gpu_us,
						wall_ns as f64 / f64::from(N) / 1e3
					);
				}
			}
		}
	}
}
