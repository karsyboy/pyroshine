//! Converter output formats, colors, and the plane layout of one converted frame.

use ash::vk;
use pixelforge::Codec;

use super::reference;
use crate::session::auto_hdr::AutoHdrParameters;

/// Pixels per shader invocation in the buffer shader (one 4x2 block).
const BLOCK_WIDTH: u32 = 4;

const BLOCK_HEIGHT: u32 = 2;

/// Output sample layout of a conversion.
///
/// The 2-plane layouts match Vulkan Video's input formats; the packed 4:4:4
/// layouts are what VA-API (and NVENC for 8-bit) encode 4:4:4 from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConvertFormat {
	/// 8-bit luma plane, then interleaved CbCr at half width and height (NV12).
	Nv12,
	/// NV12 with 16-bit samples holding 10 bits in the high bits (P010).
	P010,
	/// 8-bit luma plane, then interleaved CbCr at full resolution
	/// (`G8_B8R8_2PLANE_444_UNORM`).
	Yuv444,
	/// [`Self::Yuv444`] with P010-style 16-bit samples.
	Yuv444P10,
	/// Three full-resolution Y, Cb and Cr planes with equally pitched
	/// rows of 16-bit samples (10 bits in the high bits), for NVENC.
	Yuv444Planar10,
	/// One little-endian 32-bit word per pixel: Cr, Cb, Y and 0xFF from the
	/// lowest byte. VA-API `XYUV`, DRM `XYUV8888` and NVENC `AYUV` share it.
	Xyuv,
	/// One little-endian 32-bit word per pixel: Cb in bits 0-9, Y in 10-19,
	/// Cr in 20-29 and alpha 3 in 30-31 (VA-API and DRM `Y410`).
	Y410,
}

impl ConvertFormat {
	/// Bits per sample.
	pub(crate) fn bit_depth(self) -> u32 {
		match self {
			Self::Nv12 | Self::Yuv444 | Self::Xyuv => 8,
			Self::P010 | Self::Yuv444P10 | Self::Yuv444Planar10 | Self::Y410 => 10,
		}
	}

	/// Whether chroma has half the luma width and height.
	pub(crate) fn subsampled(self) -> bool {
		matches!(self, Self::Nv12 | Self::P010)
	}
}

/// Per-format sample sizes for planar, semiplanar and packed layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FormatInfo {
	/// Shader format code.
	pub(super) code: u32,
	/// Bytes per luma sample, or per pixel of a packed format.
	pub(super) luma_bytes: u32,
	/// Bytes per chroma texel (both components for interleaved chroma).
	/// Zero for packed formats.
	pub(super) chroma_bytes: u32,
	/// 4:2:0 (chroma at half width and height) rather than 4:4:4.
	pub(super) subsampled: bool,
}

impl FormatInfo {
	pub(super) fn packed(&self) -> bool {
		self.chroma_bytes == 0
	}
}

pub(super) fn format_info(format: ConvertFormat) -> FormatInfo {
	let info = |code, luma_bytes, chroma_bytes, subsampled| FormatInfo {
		code,
		luma_bytes,
		chroma_bytes,
		subsampled,
	};
	match format {
		ConvertFormat::Nv12 => info(0, 1, 2, true),
		ConvertFormat::Yuv444 => info(2, 1, 2, false),
		ConvertFormat::P010 => info(3, 2, 4, true),
		ConvertFormat::Yuv444P10 => info(4, 2, 4, false),
		ConvertFormat::Xyuv => info(5, 4, 0, false),
		ConvertFormat::Y410 => info(6, 4, 0, false),
		ConvertFormat::Yuv444Planar10 => info(7, 2, 2, false),
	}
}

/// Operator name of a converter output format and its stream profile.
pub(crate) fn format_label(format: ConvertFormat) -> &'static str {
	match format {
		ConvertFormat::Nv12 => "4:2:0 8-bit (NV12)",
		ConvertFormat::P010 => "4:2:0 10-bit (P010)",
		ConvertFormat::Yuv444 => "4:4:4 8-bit",
		ConvertFormat::Yuv444P10 => "4:4:4 10-bit",
		ConvertFormat::Yuv444Planar10 => "4:4:4 10-bit (three planes)",
		ConvertFormat::Xyuv => "4:4:4 8-bit (packed XYUV)",
		ConvertFormat::Y410 => "4:4:4 10-bit (packed Y410)",
	}
}

/// Color conversion the shader applies, selecting the RGB to YCbCr matrix and,
/// for HDR streams, the transfer from the captured buffer's color space.
///
/// Pixelforge's converter replaced its equivalent mode list with separate
/// source and target color specifications; the shader here keeps one mode per
/// supported capture-to-stream pairing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ColorSpace {
	/// BT.709 SDR: the captured sRGB buffer is converted without transfer changes.
	#[default]
	Bt709,
	/// BT.2020: the captured buffer is already wide gamut and PQ encoded (HDR10).
	Bt2020,
	/// sRGB input to BT.2020 + PQ: SDR content in an HDR stream. Applies the
	/// inverse sRGB EOTF, BT.709 to BT.2020 gamut mapping and the PQ OETF.
	SrgbToBt2020Pq,
	/// scRGB input (linear BT.709, FP16) to BT.2020 + PQ, for
	/// `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT` content. The input is already
	/// linear, so only gamut mapping and the PQ OETF apply.
	Bt709LinearToBt2020Pq,
	/// Gamma 2.2 input (BT.709 primaries) re-encoded with the sRGB transfer:
	/// the stream signals sRGB, and a gamma 2.2 buffer passed through would
	/// be decoded with the wrong curve (most visibly near black). This is the
	/// conversion the compositor applies when it composes such a surface.
	Gamma22ToSrgb,
	/// BT.709/BT.601 video-transfer input (BT.709 primaries), decoded per
	/// BT.1886 (gamma 2.4) and re-encoded with the sRGB transfer.
	Bt1886ToSrgb,
	/// [`Self::Bt709`] with the BT.601 matrix (Kr 0.299, Kb 0.114), for a
	/// client that asked for SDR in Rec.601. Only the matrix differs: the
	/// samples keep BT.709 primaries and the sRGB transfer.
	Bt601,
	/// [`Self::Gamma22ToSrgb`] with the BT.601 matrix.
	Gamma22ToSrgbBt601,
	/// [`Self::Bt1886ToSrgb`] with the BT.601 matrix.
	Bt1886ToSrgbBt601,
	/// Inverse tone mapping of a captured SDR base to BT.2020 PQ.
	AutoHdr(AutoHdrParameters),
	/// Inverse tone mapping of an SDR base in display light before HLG encoding.
	AutoHdrHlg(AutoHdrParameters, crate::session::capture::frame::FrameColorSpace),
	/// Convert the capture transfer to the fixed BT.2100 HLG output.
	Hlg(crate::session::capture::frame::FrameColorSpace),
}

impl ColorSpace {
	/// This conversion with the BT.601 matrix in place of BT.709's. The
	/// BT.2020 conversions have no such variant and stay as they are, so an
	/// HDR frame is never encoded with BT.601.
	pub(crate) fn with_bt601_matrix(self) -> Self {
		match self {
			Self::Bt709 | Self::Bt601 => Self::Bt601,
			Self::Gamma22ToSrgb | Self::Gamma22ToSrgbBt601 => Self::Gamma22ToSrgbBt601,
			Self::Bt1886ToSrgb | Self::Bt1886ToSrgbBt601 => Self::Bt1886ToSrgbBt601,
			Self::Bt2020
			| Self::SrgbToBt2020Pq
			| Self::Bt709LinearToBt2020Pq
			| Self::AutoHdr(_)
			| Self::AutoHdrHlg(..)
			| Self::Hlg(_) => self,
		}
	}
}

/// Bit of the shader's color code that selects the BT.601 matrix.
const BT601_MATRIX: u32 = 16;

pub(super) fn color_space_code(color_space: ColorSpace) -> u32 {
	match color_space {
		ColorSpace::Bt709 => 0,
		ColorSpace::Bt2020 => 1,
		ColorSpace::SrgbToBt2020Pq => 2,
		ColorSpace::Bt709LinearToBt2020Pq => 3,
		ColorSpace::Gamma22ToSrgb => 4,
		ColorSpace::Bt1886ToSrgb => 5,
		ColorSpace::Bt601 => BT601_MATRIX,
		ColorSpace::Gamma22ToSrgbBt601 => 4 | BT601_MATRIX,
		ColorSpace::Bt1886ToSrgbBt601 => 5 | BT601_MATRIX,
		ColorSpace::AutoHdr(_) => 6,
		ColorSpace::AutoHdrHlg(_, source) => {
			use crate::session::capture::frame::FrameColorSpace::*;
			match source {
				Srgb => 13,
				Gamma22 => 14,
				Bt1886 => 15,
				Bt2020Pq | ScrgbLinear => unreachable!("HLG ITM requires an SDR source"),
			}
		},
		ColorSpace::Hlg(source) => {
			use crate::session::capture::frame::FrameColorSpace::*;
			match source {
				Srgb => 8,
				Bt2020Pq => 9,
				ScrgbLinear => 10,
				Gamma22 => 11,
				Bt1886 => 12,
			}
		},
	}
}

/// Where 4:2:0 chroma samples sit relative to the luma grid. The encoder
/// signals the same position (see [`ChromaSiting::location`]); decoders that
/// assume another one shift chroma by half a luma pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChromaSiting {
	/// Centered in each 2x2 block: the mean of its four pixels. H.264 and
	/// HEVC signal it as chroma_sample_loc_type 1.
	#[default]
	Center,
	/// Horizontally co-sited with the even column and vertically centered:
	/// a [1 2 1]/4 filter across the column and its neighbors, averaged over
	/// both rows. AV1 cannot signal centered chroma, so it uses this
	/// position (CSP_VERTICAL), which is also what decoders assume.
	Left,
}

impl ChromaSiting {
	pub(super) fn code(self) -> u32 {
		match self {
			Self::Center => 0,
			Self::Left => 1,
		}
	}

	/// The position the encoder signals for this siting.
	pub(crate) fn location(self) -> pixelforge::ChromaLocation {
		match self {
			Self::Center => pixelforge::ChromaLocation::Center,
			Self::Left => pixelforge::ChromaLocation::Left,
		}
	}
}

/// Extent the converter writes into a Pixelforge encoder input image for a
/// `width` x `height` frame: rounded up to the codec's block size (macroblock,
/// CTB or superblock).
///
/// Pixelforge sizes its input images to the coded extent, which it aligns to
/// a multiple of this block size (and of the device's picture access
/// granularity) and never below the device minimum, so this extent always
/// fits the image. The blocks past the frame are cropped by the codec headers
/// Pixelforge writes; filling them with replicated edge pixels keeps them
/// cheap to encode. Any further granularity padding keeps the zeros Pixelforge
/// cleared the image with.
pub(crate) fn conversion_extent(codec: Codec, width: u32, height: u32) -> Result<(u32, u32), String> {
	let unit = pixelforge::codec_block_size(codec);
	match (
		width.checked_next_multiple_of(unit),
		height.checked_next_multiple_of(unit),
	) {
		(Some(w), Some(h)) if width != 0 && height != 0 => Ok((w, h)),
		_ => Err(format!("{width}x{height} has no {codec:?} conversion extent")),
	}
}

/// Plane layout of the conversion buffer and of its copy into the encoder
/// input.
///
/// Both planes start on a 32-bit word and every row is a whole number of
/// words, so each word lies in one row and belongs to exactly one 4x2 block:
/// luma rows hold `4 * blocks_x` samples, chroma rows hold the CbCr pairs of
/// the same blocks (`2 * blocks_x` for 4:2:0, `4 * blocks_x` for 4:4:4).
/// Packed 4:4:4 formats have one plane of one word per pixel. The
/// copy regions address the conversion extent through `bufferRowLength`, so
/// the samples past it are never copied. Word-aligned offsets also satisfy
/// `VkBufferImageCopy::bufferOffset` (a multiple of each plane's element
/// size, at most four bytes) on any queue family.
///
/// [`Self::aligned`] pads rows to a byte alignment for a [`Target::Buffer`](super::Target::Buffer)
/// read in place: there every plane shares the luma row pitch in bytes
/// (4:2:0) and the chroma plane starts right after the last luma row, which is
/// how NVENC addresses a registered pitched buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
	pub format: ConvertFormat,
	pub(super) info: FormatInfo,
	/// Conversion extent copied into the target image.
	pub extent: (u32, u32),
	/// Invocation grid: 4x2 pixel blocks covering `extent`.
	pub blocks: (u32, u32),
	/// Luma row pitch in 32-bit words.
	pub luma_pitch: u32,
	/// Start of the chroma plane in 32-bit words.
	pub chroma_offset: u32,
	/// Chroma row pitch in 32-bit words.
	pub chroma_pitch: u32,
	/// Buffer size in bytes.
	pub size: u64,
}

impl Layout {
	#[cfg(test)]
	pub(crate) fn new(format: ConvertFormat, extent: (u32, u32)) -> Result<Self, String> {
		Self::aligned(format, extent, 4)
	}

	/// A layout whose row pitches are multiples of `row_alignment` bytes (a
	/// multiple of four).
	pub(crate) fn aligned(
		format: ConvertFormat,
		(width, height): (u32, u32),
		row_alignment: u32,
	) -> Result<Self, String> {
		let info = format_info(format);
		if row_alignment == 0 || !row_alignment.is_multiple_of(4) {
			return Err(format!("row alignment {row_alignment} is not a multiple of four bytes"));
		}
		if width == 0 || height == 0 {
			return Err(format!("empty conversion extent {width}x{height}"));
		}
		if info.subsampled && (!width.is_multiple_of(2) || !height.is_multiple_of(2)) {
			return Err(format!(
				"4:2:0 conversion extent {width}x{height} must be even (chroma covers 2x2 pixels)"
			));
		}
		let blocks_x = u64::from(width.div_ceil(BLOCK_WIDTH));
		let blocks_y = u64::from(height.div_ceil(BLOCK_HEIGHT));
		let alignment_words = u64::from(row_alignment / 4);
		// Words per row before alignment, then the chroma rows' share of it:
		// equal for 4:2:0 (half as many pairs of twice the size), twice the
		// luma width for 2-plane 4:4:4, none for packed formats.
		let luma_words = blocks_x * u64::from(info.luma_bytes);
		let luma_pitch = luma_words.next_multiple_of(alignment_words);
		let (chroma_pitch, chroma_rows) = if info.packed() {
			(0, 0)
		} else if info.subsampled {
			(
				luma_pitch * 2 * u64::from(info.chroma_bytes) / 4 / u64::from(info.luma_bytes),
				blocks_y,
			)
		} else {
			(
				luma_pitch * u64::from(info.chroma_bytes) / u64::from(info.luma_bytes),
				blocks_y * 2,
			)
		};
		let chroma_offset = luma_pitch * blocks_y * 2;
		let chroma_planes = if format == ConvertFormat::Yuv444Planar10 { 2 } else { 1 };
		let words = chroma_offset + chroma_pitch * chroma_rows * chroma_planes;
		// The shader indexes words with 32-bit integers.
		let word = |value: u64| {
			u32::try_from(value).map_err(|_| format!("{format:?} {width}x{height} exceeds 32-bit buffer addressing"))
		};
		word(words)?;
		Ok(Self {
			format,
			info,
			extent: (width, height),
			blocks: (word(blocks_x)?, word(blocks_y)?),
			luma_pitch: word(luma_pitch)?,
			chroma_offset: word(chroma_offset)?,
			chroma_pitch: word(chroma_pitch)?,
			size: words * 4,
		})
	}

	/// Chroma plane extent of the conversion.
	pub(crate) fn chroma_extent(&self) -> (u32, u32) {
		if self.info.subsampled {
			(self.extent.0 / 2, self.extent.1 / 2)
		} else {
			self.extent
		}
	}

	/// Number of output planes.
	pub(crate) fn plane_count(&self) -> usize {
		if self.format == ConvertFormat::Yuv444Planar10 {
			3
		} else if self.info.packed() {
			1
		} else {
			2
		}
	}

	/// Start of the separate Cr plane in words, after equally sized Y and Cb
	/// planes. Interleaved chroma has no separate Cr plane.
	pub(crate) fn cr_offset(&self) -> Option<u32> {
		(self.format == ConvertFormat::Yuv444Planar10).then(|| 2 * self.chroma_offset)
	}

	/// Row pitch of the luma (or packed) plane in bytes.
	pub(crate) fn row_pitch_bytes(&self) -> u32 {
		self.luma_pitch * 4
	}

	/// Rows of the luma plane in the buffer: the conversion height rounded up
	/// to the 4x2 block grid. The chroma plane follows them.
	pub(crate) fn luma_rows(&self) -> u32 {
		self.blocks.1 * BLOCK_HEIGHT
	}

	/// Plane regions for a multi-planar target ([`Target::Image`](super::Target::Image)); only the
	/// first [`Self::plane_count`] are used.
	pub(crate) fn copy_regions(&self) -> [vk::BufferImageCopy; 2] {
		self.plane_regions([vk::ImageAspectFlags::PLANE_0, vk::ImageAspectFlags::PLANE_1])
	}

	/// The same regions for per-plane images ([`Target::ExternalPlanes`](super::Target::ExternalPlanes)).
	pub(crate) fn plane_image_regions(&self) -> [vk::BufferImageCopy; 2] {
		self.plane_regions([vk::ImageAspectFlags::COLOR; 2])
	}

	fn plane_regions(&self, aspects: [vk::ImageAspectFlags; 2]) -> [vk::BufferImageCopy; 2] {
		assert!(
			self.plane_count() <= aspects.len(),
			"three-plane output requires a buffer target"
		);
		let region = |offset, row_length, aspect, (width, height)| vk::BufferImageCopy {
			buffer_offset: offset,
			buffer_row_length: row_length,
			buffer_image_height: 0,
			image_subresource: vk::ImageSubresourceLayers {
				aspect_mask: aspect,
				mip_level: 0,
				base_array_layer: 0,
				layer_count: 1,
			},
			image_offset: vk::Offset3D::default(),
			image_extent: vk::Extent3D {
				width,
				height,
				depth: 1,
			},
		};
		let chroma = if self.info.packed() {
			// Unused: packed formats have one plane.
			region(0, 0, aspects[1], (0, 0))
		} else {
			region(
				u64::from(self.chroma_offset) * 4,
				self.chroma_pitch * 4 / self.info.chroma_bytes,
				aspects[1],
				self.chroma_extent(),
			)
		};
		[
			region(0, self.luma_pitch * 4 / self.info.luma_bytes, aspects[0], self.extent),
			chroma,
		]
	}

	/// Decode the conversion extent of a buffer with this layout into code
	/// values (10-bit samples shifted down from their P010 position).
	pub(crate) fn read_planes(&self, bytes: &[u8]) -> Result<reference::Planes, String> {
		if (bytes.len() as u64) < self.size {
			return Err(format!("buffer holds {} of {} bytes", bytes.len(), self.size));
		}
		if self.info.packed() {
			return self.read_packed(bytes);
		}
		let ten_bit = self.info.luma_bytes == 2;
		let sample = |offset: usize| -> Result<u16, String> {
			if !ten_bit {
				return Ok(u16::from(bytes[offset]));
			}
			let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
			if raw & 0x3f != 0 {
				return Err(format!("10-bit sample 0x{raw:04x} at byte {offset} has low bits set"));
			}
			Ok(raw >> 6)
		};
		let (width, height) = self.extent;
		let (chroma_width, chroma_height) = self.chroma_extent();
		let luma_bytes = self.info.luma_bytes as usize;
		let mut planes = reference::Planes::new(self.extent, (chroma_width, chroma_height));
		for y in 0..height as usize {
			for x in 0..width as usize {
				planes.luma[y * width as usize + x] = sample(y * self.luma_pitch as usize * 4 + x * luma_bytes)?;
			}
		}
		let (chroma_stride, cr_delta) = match self.cr_offset() {
			Some(cr) => (luma_bytes, (cr - self.chroma_offset) as usize * 4),
			None => (2 * luma_bytes, luma_bytes),
		};
		for y in 0..chroma_height as usize {
			let row = (self.chroma_offset as usize + y * self.chroma_pitch as usize) * 4;
			for x in 0..chroma_width as usize {
				let cb = row + x * chroma_stride;
				planes.chroma[y * chroma_width as usize + x] = [sample(cb)?, sample(cb + cr_delta)?];
			}
		}
		Ok(planes)
	}

	/// [`Self::read_planes`] for the packed 4:4:4 formats.
	fn read_packed(&self, bytes: &[u8]) -> Result<reference::Planes, String> {
		let (width, height) = self.extent;
		let mut planes = reference::Planes::new(self.extent, self.extent);
		for y in 0..height as usize {
			for x in 0..width as usize {
				let offset = y * self.luma_pitch as usize * 4 + x * 4;
				let word = u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]]);
				let index = y * width as usize + x;
				let (luma, cb, cr) = match self.format {
					ConvertFormat::Xyuv => {
						if word >> 24 != 0xff {
							return Err(format!(
								"XYUV word 0x{word:08x} at byte {offset} has alpha other than 0xff"
							));
						}
						((word >> 16) & 0xff, (word >> 8) & 0xff, word & 0xff)
					},
					_ => {
						if word >> 30 != 3 {
							return Err(format!(
								"Y410 word 0x{word:08x} at byte {offset} has alpha other than 3"
							));
						}
						((word >> 10) & 0x3ff, word & 0x3ff, (word >> 20) & 0x3ff)
					},
				};
				planes.luma[index] = luma as u16;
				planes.chroma[index] = [cb as u16, cr as u16];
			}
		}
		Ok(planes)
	}
}
