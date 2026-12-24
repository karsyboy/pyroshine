//! Independent CPU definition of the conversion, used by the creation-time
//! self-check and the tests.
//!
//! The equations follow the standards rather than the shader: luma weights
//! Kr/Kb of Rec. ITU-R BT.709 / BT.2020 (non-constant luminance), Cb and Cr as
//! scaled B-Y and R-Y differences, SMPTE ST 2084 (PQ), the IEC 61966-2-1 sRGB
//! decoding function, the HLG OETF and OOTF of Rec. ITU-R BT.2100 (1000 nits,
//! system gamma 1.2), the Rec. ITU-R BT.2087 primaries conversion, and the
//! Rec. ITU-R BT.2100 / ITU-T H.273 quantization with round-to-nearest. 4:2:0
//! chroma is the mean of the 2x2 co-sited pixels ([`ChromaSiting::Center`])
//! or, left-sited, the [1 2 1]/4 horizontal filter around the even column
//! averaged over both rows; pixels past the frame (also left of it)
//! replicate its nearest edge pixel. Arithmetic is in f64, so the GPU (f32)
//! may differ by one code where a value lies on a rounding boundary.

use super::{ChromaSiting, ColorSpace, ConvertFormat};
use crate::session::capture::frame::FrameColorSpace;
use crate::session::stream::video::picture_protocol::packed_444_size;

/// Color conversion parameters of one frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Color {
	pub space: ColorSpace,
	pub full_range: bool,
	/// Nits of the SDR/scRGB reference white in the HDR conversions.
	pub sdr_white_nits: f32,
	/// 4:2:0 chroma position; ignored for 4:4:4.
	pub siting: ChromaSiting,
}

/// Code values of both planes over an extent. 10-bit samples are stored
/// as 0..=1023.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Planes {
	pub extent: (u32, u32),
	pub chroma_extent: (u32, u32),
	pub luma: Vec<u16>,
	/// (Cb, Cr) per chroma sample.
	pub chroma: Vec<[u16; 2]>,
}

impl Planes {
	pub(crate) fn new(extent: (u32, u32), chroma_extent: (u32, u32)) -> Self {
		Self {
			extent,
			chroma_extent,
			luma: vec![0; extent.0 as usize * extent.1 as usize],
			chroma: vec![[0; 2]; chroma_extent.0 as usize * chroma_extent.1 as usize],
		}
	}
}

fn pq(linear: f64) -> f64 {
	const M1: f64 = 2610.0 / 16384.0;
	const M2: f64 = 2523.0 / 4096.0 * 128.0;
	const C1: f64 = 3424.0 / 4096.0;
	const C2: f64 = 2413.0 / 4096.0 * 32.0;
	const C3: f64 = 2392.0 / 4096.0 * 32.0;
	let lm1 = linear.max(0.0).powf(M1);
	((C1 + C2 * lm1) / (1.0 + C3 * lm1)).powf(M2)
}

fn pq_to_nits(signal: f64) -> f64 {
	const M1: f64 = 2610.0 / 16384.0;
	const M2: f64 = 2523.0 / 4096.0 * 128.0;
	const C1: f64 = 3424.0 / 4096.0;
	const C2: f64 = 2413.0 / 4096.0 * 32.0;
	const C3: f64 = 2392.0 / 4096.0 * 32.0;
	let power = signal.clamp(0.0, 1.0).powf(1.0 / M2);
	10_000.0 * ((power - C1).max(0.0) / (C2 - C3 * power)).powf(1.0 / M1)
}

/// The HLG signal that a 1000 nit display with system gamma 1.2 shows as `nits`.
fn hlg(nits: [f64; 3]) -> [f64; 3] {
	const A: f64 = 0.178_832_77;
	const B: f64 = 1.0 - 4.0 * A;
	// 0.5 - A * ln(4 * A).
	const C: f64 = 0.559_910_73;
	const GAMMA: f64 = 1.2;
	let display = nits.map(|c| (c / 1000.0).clamp(0.0, 1.0));
	let luminance = 0.2627 * display[0] + 0.6780 * display[1] + 0.0593 * display[2];
	display.map(|c| {
		// Display light is scene light times the scene luminance to (gamma - 1).
		let scene = if luminance > 0.0 {
			(c / luminance.powf((GAMMA - 1.0) / GAMMA)).min(1.0)
		} else {
			0.0
		};
		if scene <= 1.0 / 12.0 {
			(3.0 * scene).sqrt()
		} else {
			A * (12.0 * scene - B).ln() + C
		}
	})
}

fn srgb_to_linear(value: f64) -> f64 {
	let value = value.clamp(0.0, 1.0);
	if value <= 0.04045 {
		value / 12.92
	} else {
		((value + 0.055) / 1.055).powf(2.4)
	}
}

fn linear_to_srgb(value: f64) -> f64 {
	let value = value.clamp(0.0, 1.0);
	if value <= 0.003_130_8 {
		value * 12.92
	} else {
		1.055 * value.powf(1.0 / 2.4) - 0.055
	}
}

fn bt709_to_bt2020([r, g, b]: [f64; 3]) -> [f64; 3] {
	[
		0.6274 * r + 0.3293 * g + 0.0433 * b,
		0.0691 * r + 0.9195 * g + 0.0114 * b,
		0.0164 * r + 0.0880 * g + 0.8956 * b,
	]
}

/// Normalized (Y, Cb + 1/2, Cr + 1/2), each clamped to [0, 1], of an RGB
/// sample in the source's signal encoding.
pub(crate) fn ycbcr(rgb: [f32; 3], color: Color) -> [f64; 3] {
	let rgb = rgb.map(f64::from);
	let white = f64::from(color.sdr_white_nits);
	let scale = white / 10_000.0;
	let signal = match color.space {
		ColorSpace::Bt709 | ColorSpace::Bt2020 => rgb,
		ColorSpace::SrgbToBt2020Pq => bt709_to_bt2020(rgb.map(srgb_to_linear)).map(|c| pq(c * scale)),
		ColorSpace::Bt709LinearToBt2020Pq => bt709_to_bt2020(rgb).map(|c| pq(c * scale)),
		ColorSpace::Gamma22ToSrgb => rgb.map(|c| linear_to_srgb(c.clamp(0.0, 1.0).powf(2.2))),
		ColorSpace::Bt1886ToSrgb => rgb.map(|c| linear_to_srgb(c.clamp(0.0, 1.0).powf(2.4))),
		ColorSpace::Bt2020PqToHlg => hlg(rgb.map(pq_to_nits)),
		ColorSpace::Bt709LinearToHlg => hlg(bt709_to_bt2020(rgb).map(|c| c * white)),
		ColorSpace::Gamma22ToBt2020Pq | ColorSpace::Bt1886ToBt2020Pq => {
			let gamma = if color.space == ColorSpace::Gamma22ToBt2020Pq {
				2.2
			} else {
				2.4
			};
			bt709_to_bt2020(rgb.map(|c| c.clamp(0.0, 1.0).powf(gamma))).map(|c| pq(c * scale))
		},
		ColorSpace::SrgbToHlg => hlg(bt709_to_bt2020(rgb.map(srgb_to_linear)).map(|c| c * white)),
	};
	let (kr, kb) = match color.space {
		ColorSpace::Bt709 | ColorSpace::Gamma22ToSrgb | ColorSpace::Bt1886ToSrgb => (0.2126, 0.0722),
		_ => (0.2627, 0.0593),
	};
	let [r, g, b] = signal;
	let y = kr * r + (1.0 - kr - kb) * g + kb * b;
	let cb = (b - y) / (2.0 * (1.0 - kb));
	let cr = (r - y) / (2.0 * (1.0 - kr));
	[
		y.clamp(0.0, 1.0),
		(cb + 0.5).clamp(0.0, 1.0),
		(cr + 0.5).clamp(0.0, 1.0),
	]
}

/// A premultiplied sRGB late layer texel in the source's signal encoding.
/// Over a BT.2020/PQ source it is blended in PQ, as GLES composition
/// draws an sRGB element into a PQ frame: unpremultiplied, converted at
/// the SDR reference white and premultiplied again.
#[cfg(test)]
pub(crate) fn layer_signal([r, g, b, a]: [f64; 4], color: Color) -> [f64; 4] {
	if !matches!(color.space, ColorSpace::Bt2020 | ColorSpace::Bt2020PqToHlg) || a <= 0.0 {
		return [r, g, b, a];
	}
	let scale = f64::from(color.sdr_white_nits) / 10_000.0;
	let [r, g, b] = bt709_to_bt2020([r / a, g / a, b / a].map(srgb_to_linear)).map(|c| pq(c * scale) * a);
	[r, g, b, a]
}

/// The BT.2020 PQ signal of a captured pixel, for the picture's light.
/// `white_nits`: the luminance of 1.0, for a source that is not PQ.
pub(super) fn pq_signal(rgb: [f32; 3], space: FrameColorSpace, white_nits: f32) -> [f64; 3] {
	let rgb = rgb.map(f64::from);
	let gamma = |gamma: f64| rgb.map(|c| c.clamp(0.0, 1.0).powf(gamma));
	let linear = match space {
		FrameColorSpace::Bt2020Pq => return rgb.map(|c| c.clamp(0.0, 1.0)),
		FrameColorSpace::ScrgbLinear => rgb,
		FrameColorSpace::Srgb => rgb.map(srgb_to_linear),
		FrameColorSpace::Gamma22 => gamma(2.2),
		FrameColorSpace::Bt1886 => gamma(2.4),
	};
	bt709_to_bt2020(linear).map(|c| pq(c * f64::from(white_nits) / 10_000.0).min(1.0))
}

fn round_clamped(value: f64, bits: u32) -> u16 {
	(value + 0.5).floor().clamp(0.0, f64::from((1u32 << bits) - 1)) as u16
}

/// Luma code of a normalized Y.
pub(crate) fn luma_code(y: f64, bits: u32, full_range: bool) -> u16 {
	let value = if full_range {
		y * f64::from((1u32 << bits) - 1)
	} else {
		(219.0 * y + 16.0) * f64::from(1u32 << (bits - 8))
	};
	round_clamped(value, bits)
}

/// Chroma code of a normalized Cb or Cr (offset by 1/2).
pub(crate) fn chroma_code(c: f64, bits: u32, full_range: bool) -> u16 {
	let e = c - 0.5;
	let value = if full_range {
		e * f64::from((1u32 << bits) - 1) + f64::from(1u32 << (bits - 1))
	} else {
		(224.0 * e + 128.0) * f64::from(1u32 << (bits - 8))
	};
	round_clamped(value, bits)
}

/// Expected planes of `format` over `extent` for a `frame`-sized source
/// whose (composited) RGB is `rgb(x, y)`. Rows for which `row` is false
/// are left zero (and skipped by [`compare`]); chroma rows follow their
/// first luma row.
pub(crate) fn convert(
	format: ConvertFormat,
	color: Color,
	frame: (u32, u32),
	extent: (u32, u32),
	rgb: &dyn Fn(u32, u32) -> [f32; 3],
	row: &dyn Fn(u32) -> bool,
) -> Planes {
	let (bits, subsampled) = (format.bit_depth(), format.subsampled());
	let chroma_extent = if subsampled {
		(extent.0.div_ceil(2), extent.1.div_ceil(2))
	} else {
		extent
	};
	let mut planes = Planes::new(extent, chroma_extent);
	let at = |x: u32, y: u32| ycbcr(rgb(x.min(frame.0 - 1), y.min(frame.1 - 1)), color);
	let width = extent.0 as usize;
	for y in 0..extent.1 {
		let include = if subsampled { row(y & !1) } else { row(y) };
		if !include {
			continue;
		}
		for x in 0..extent.0 {
			let [luma, cb, cr] = at(x, y);
			planes.luma[y as usize * width + x as usize] = luma_code(luma, bits, color.full_range);
			if !subsampled {
				planes.chroma[y as usize * width + x as usize] = [
					chroma_code(cb, bits, color.full_range),
					chroma_code(cr, bits, color.full_range),
				];
			} else if y % 2 == 0 && x % 2 == 0 {
				// (column, weight) taps on both rows, and the weight sum.
				let (taps, total): (&[(u32, f64)], f64) = match color.siting {
					ChromaSiting::Center => (&[(x, 1.0), (x + 1, 1.0)], 4.0),
					ChromaSiting::Left => (&[(x.saturating_sub(1), 1.0), (x, 2.0), (x + 1, 1.0)], 8.0),
				};
				let mut sum = [0.0; 2];
				for dy in 0..2 {
					for &(tx, weight) in taps {
						let [_, cb, cr] = at(tx, y + dy);
						sum[0] += weight * cb;
						sum[1] += weight * cr;
					}
				}
				let index = (y / 2) as usize * chroma_extent.0 as usize + (x / 2) as usize;
				planes.chroma[index] = sum.map(|s| chroma_code(s / total, bits, color.full_range));
			}
		}
	}
	planes
}

/// Where a packed 4:4:4 picture of `coded` size keeps the chroma of picture pixel
/// (x, y): an index into [`Planes::chroma`], or the two into [`Planes::luma`].
enum PackedChroma {
	Pair(usize),
	Luma([usize; 2]),
}

fn packed_chroma((width, height): (u32, u32), x: u32, y: u32) -> PackedChroma {
	let (width, half) = (width as usize, height as usize / 2);
	let (x, y) = (x as usize, y as usize);
	if x.is_multiple_of(2) {
		PackedChroma::Pair(y * (width / 2) + x / 2)
	} else {
		let cb = (half + y) * width + x / 2;
		PackedChroma::Luma([cb, cb + width / 2])
	}
}

/// The 4:4:4 format with the samples of a 4:2:0 one.
fn unpacked(format: ConvertFormat) -> ConvertFormat {
	match format.bit_depth() {
		10 => ConvertFormat::Yuv444P10,
		_ => ConvertFormat::Yuv444,
	}
}

/// Expected planes of `frame` as packed 4:4:4 in `format`, in an encoder input of
/// `extent`. The rows below the packed picture repeat its last ones.
pub(crate) fn pack_444(
	format: ConvertFormat,
	color: Color,
	frame: (u32, u32),
	extent: (u32, u32),
	rgb: &dyn Fn(u32, u32) -> [f32; 3],
) -> Planes {
	let coded = packed_444_size(frame.0, frame.1);
	assert!(extent.0 == coded.0 && extent.1 >= coded.1);
	let padded = (coded.0, coded.1 / 2);
	let picture = convert(unpacked(format), color, frame, padded, rgb, &|_| true);
	let mut planes = Planes::new(extent, (extent.0 / 2, extent.1 / 2));
	for y in 0..padded.1 {
		for x in 0..padded.0 {
			let index = (y * padded.0 + x) as usize;
			planes.luma[index] = picture.luma[index];
			let [cb, cr] = picture.chroma[index];
			match packed_chroma(coded, x, y) {
				PackedChroma::Pair(index) => planes.chroma[index] = [cb, cr],
				PackedChroma::Luma(indices) => {
					planes.luma[indices[0]] = cb;
					planes.luma[indices[1]] = cr;
				},
			}
		}
	}
	let width = extent.0 as usize;
	for y in coded.1 as usize..extent.1 as usize {
		let last = (coded.1 as usize - 1) * width;
		planes.luma.copy_within(last..last + width, y * width);
	}
	for y in coded.1 as usize / 2..extent.1 as usize / 2 {
		let last = (coded.1 as usize / 2 - 1) * (width / 2);
		planes.chroma.copy_within(last..last + width / 2, y * (width / 2));
	}
	planes
}

/// The 4:4:4 picture of `frame` size in a decoded packed picture.
#[cfg(test)]
pub(crate) fn unpack_444(packed: &Planes, frame: (u32, u32)) -> Planes {
	let coded = packed_444_size(frame.0, frame.1);
	assert_eq!(packed.extent, coded);
	let mut picture = Planes::new(frame, frame);
	for y in 0..frame.1 {
		for x in 0..frame.0 {
			let index = (y * frame.0 + x) as usize;
			picture.luma[index] = packed.luma[(y * coded.0 + x) as usize];
			picture.chroma[index] = match packed_chroma(coded, x, y) {
				PackedChroma::Pair(index) => packed.chroma[index],
				PackedChroma::Luma(indices) => indices.map(|index| packed.luma[index]),
			};
		}
	}
	picture
}

/// Outcome of a plane comparison within the tolerance.
#[derive(Debug, Default)]
pub(crate) struct Agreement {
	/// Samples (luma or chroma components) that differ at all.
	pub differing: u64,
	pub compared: u64,
	pub max_difference: u16,
}

/// Compare `actual` with `expected` over the rows `row` selects. Fails
/// with a description that locates the differences by plane and by sample
/// position within the shader's 4x2 blocks, which identifies layout or
/// per-block defects (e.g. a lost second chroma sample of every block).
pub(crate) fn compare(
	expected: &Planes,
	actual: &Planes,
	tolerance: u16,
	row: &dyn Fn(u32) -> bool,
) -> Result<Agreement, String> {
	if expected.extent != actual.extent || expected.chroma_extent != actual.chroma_extent {
		return Err(format!(
			"plane extents differ: expected {:?}/{:?}, got {:?}/{:?}",
			expected.extent, expected.chroma_extent, actual.extent, actual.chroma_extent
		));
	}
	let mut agreement = Agreement::default();
	// Out-of-tolerance samples by plane (0 luma, 1 Cb, 2 Cr) and by column
	// within a block (4 luma columns; 2 or 4 chroma columns).
	let mut failures = [[0u64; 4]; 3];
	let mut first: Option<String> = None;
	let subsampled = expected.chroma_extent != expected.extent;
	let chroma_per_block = if subsampled { 2 } else { 4 };
	let mut check = |plane: usize, x: u32, y: u32, want: u16, got: u16| {
		agreement.compared += 1;
		let difference = want.abs_diff(got);
		if difference == 0 {
			return;
		}
		agreement.differing += 1;
		agreement.max_difference = agreement.max_difference.max(difference);
		if difference > tolerance {
			let per_block = if plane == 0 { 4 } else { chroma_per_block };
			failures[plane][(x % per_block) as usize] += 1;
			first.get_or_insert_with(|| format!("{} ({x}, {y}): expected {want}, got {got}", ["Y", "Cb", "Cr"][plane]));
		}
	};
	let (width, height) = expected.extent;
	for y in (0..height).filter(|&y| row(y)) {
		for x in 0..width {
			let index = (y * width + x) as usize;
			check(0, x, y, expected.luma[index], actual.luma[index]);
		}
	}
	let (chroma_width, chroma_height) = expected.chroma_extent;
	for y in 0..chroma_height {
		if !row(if subsampled { y * 2 } else { y }) {
			continue;
		}
		for x in 0..chroma_width {
			let index = (y * chroma_width + x) as usize;
			for component in 0..2 {
				check(
					1 + component,
					x,
					y,
					expected.chroma[index][component],
					actual.chroma[index][component],
				);
			}
		}
	}
	let total: u64 = failures.iter().flatten().sum();
	if total == 0 {
		return Ok(agreement);
	}
	let by_column = |plane: usize, columns: usize| {
		failures[plane][..columns]
			.iter()
			.map(u64::to_string)
			.collect::<Vec<_>>()
			.join("/")
	};
	Err(format!(
		"{total} samples differ by more than {tolerance} (max {}); first at {}; \
		 by column within a 4x2 block: Y {}, Cb {}, Cr {}",
		agreement.max_difference,
		first.unwrap_or_default(),
		by_column(0, 4),
		by_column(1, chroma_per_block as usize),
		by_column(2, chroma_per_block as usize),
	))
}
