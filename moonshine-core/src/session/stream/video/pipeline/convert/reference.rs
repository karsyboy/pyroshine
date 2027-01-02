//! Independent CPU definition of the conversion, used by the creation-time
//! self-check and the tests.
//!
//! The equations follow the standards rather than the shader: luma weights
//! Kr/Kb of Rec. ITU-R BT.709 / BT.601 / BT.2020 (non-constant luminance), Cb and Cr as
//! scaled B-Y and R-Y differences, SMPTE ST 2084 (PQ), the IEC 61966-2-1 sRGB
//! decoding function, the Rec. ITU-R BT.2087 primaries conversion, and the
//! Rec. ITU-R BT.2100 / ITU-T H.273 quantization with round-to-nearest. 4:2:0
//! chroma is the mean of the 2x2 co-sited pixels ([`ChromaSiting::Center`])
//! or, left-sited, the [1 2 1]/4 horizontal filter around the even column
//! averaged over both rows; pixels past the frame (also left of it)
//! replicate its nearest edge pixel. Arithmetic is in f64, so the GPU (f32)
//! may differ by one code where a value lies on a rounding boundary.

use super::{ChromaSiting, ColorSpace, ConvertFormat};
use crate::session::auto_hdr::{AutoHdrParameters, HLG_REFERENCE_PEAK_NITS};
use crate::session::capture::frame::FrameColorSpace;

/// Color conversion parameters of one frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Color {
	pub space: ColorSpace,
	pub full_range: bool,
	/// Nits of the SDR/scRGB reference white in the PQ conversions.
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

pub(super) fn pq_decode_nits(code: f64) -> f64 {
	let root = code.clamp(0.0, 1.0).powf(1.0 / 78.84375);
	10_000.0 * ((root - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * root)).powf(1.0 / 0.1593017578125)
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

/// ITM on linear BT.2020 RGB. Reconstruct the chroma around the mapped
/// luminance, shrinking its excursion only as much as the RGB cube requires.
pub(super) fn inverse_tone_map(rgb: [f64; 3], itm: AutoHdrParameters) -> [f64; 3] {
	let [r, g, b] = rgb.map(|c| c.clamp(0.0, 1.0));
	let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
	let white = f64::from(itm.sdr_white_nits);
	let peak = f64::from(itm.peak_nits);
	let gray = f64::from(itm.middle_gray_nits);
	let intensity = f64::from(itm.intensity_percent) / 100.0;
	if intensity == 0.0 || y == 0.0 {
		return [r * white, g * white, b * white];
	}
	let contrast = f64::from(itm.contrast_percent) / 100.0;
	let (x0, x1, y0, y1) = if y <= 0.18 {
		(0.0, 0.18, 0.0, gray)
	} else if y <= 0.75 {
		(0.18, 0.75, gray, white)
	} else {
		(0.75, 1.0, white, peak)
	};
	let expanded = y0 + (y1 - y0) * ((y - x0) / (x1 - x0)).clamp(0.0, 1.0).powf(contrast);
	let mapped = (1.0 - intensity) * y * white + intensity * expanded;
	let limit = white + intensity * (peak - white);
	let saturation = 1.0 + intensity * (f64::from(itm.saturation_percent) / 100.0 - 1.0);
	let chroma = [r, g, b].map(|channel| (channel / y - 1.0) * mapped);
	let amount = chroma.iter().fold(saturation, |gain, &delta| {
		if delta > 0.0 {
			gain.min((limit - mapped) / delta)
		} else if delta < 0.0 {
			gain.min(-mapped / delta)
		} else {
			gain
		}
	});
	chroma.map(|delta| (mapped + amount * delta).clamp(0.0, limit))
}

pub(super) fn auto_hdr_signal(rgb: [f64; 3], itm: AutoHdrParameters) -> [f64; 3] {
	inverse_tone_map(bt709_to_bt2020(rgb.map(srgb_to_linear)), itm).map(|nits| pq(nits / 10_000.0))
}

fn sdr_linear(rgb: [f64; 3], source: FrameColorSpace) -> [f64; 3] {
	use FrameColorSpace::*;
	bt709_to_bt2020(match source {
		Srgb => rgb.map(srgb_to_linear),
		Gamma22 => rgb.map(|c| c.clamp(0.0, 1.0).powf(2.2)),
		Bt1886 => rgb.map(|c| c.clamp(0.0, 1.0).powf(2.4)),
		Bt2020Pq | ScrgbLinear => unreachable!("expected SDR source"),
	})
}

pub(super) fn hlg_itm_display(rgb: [f64; 3], mut itm: AutoHdrParameters, source: FrameColorSpace) -> [f64; 3] {
	itm.peak_nits = itm.peak_nits.min(HLG_REFERENCE_PEAK_NITS);
	inverse_tone_map(sdr_linear(rgb, source), itm)
}

pub(super) fn hlg_source_display(rgb: [f64; 3], source: FrameColorSpace, white: f64) -> [f64; 3] {
	use FrameColorSpace::*;
	match source {
		Bt2020Pq => rgb.map(|code| {
			let p = code.clamp(0.0, 1.0).powf(1.0 / 78.84375);
			10_000.0 * ((p - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * p)).powf(1.0 / 0.1593017578125)
		}),
		ScrgbLinear => bt709_to_bt2020(rgb).map(|c| c * 80.0),
		Srgb | Gamma22 | Bt1886 => sdr_linear(rgb, source).map(|c| c * white),
	}
}

// CPU reference in absolute display light, then inverse BT.2100 OOTF and OETF.
pub(super) fn display_to_hlg(nits: [f64; 3]) -> [f64; 3] {
	let nits = nits.map(|c| c.max(0.0));
	let y = 0.2627 * nits[0] + 0.6780 * nits[1] + 0.0593 * nits[2];
	if y == 0.0 {
		return [0.0; 3];
	}
	nits.map(|n| {
		let scene = ((n / y) * (y / 1000.0).powf(1.0 / 1.2)).min(1.0);
		if scene <= 1.0 / 12.0 {
			(3.0 * scene).sqrt()
		} else {
			const A: f64 = 0.17883277;
			let b = 1.0 - 4.0 * A;
			let c = 0.5 - A * (4.0 * A).ln();
			A * (12.0 * scene - b).ln() + c
		}
	})
}

#[cfg(test)]
pub(super) fn hlg_signal(rgb: [f64; 3], source: FrameColorSpace) -> [f64; 3] {
	display_to_hlg(hlg_source_display(rgb, source, 203.0))
}

#[test]
fn hlg_itm_respects_white_peak_and_coding_limits() {
	use crate::session::auto_hdr::AutoHdrConfig;

	let params = AutoHdrParameters {
		sdr_white_nits: 160,
		peak_nits: 4000,
		..AutoHdrConfig::default().parameters()
	};
	let signal = |rgb, source| display_to_hlg(hlg_itm_display(rgb, params, source));
	assert_eq!(signal([0.0; 3], FrameColorSpace::Srgb), [0.0; 3]);
	assert!((signal([1.0; 3], FrameColorSpace::Bt1886)[0] - 1.0).abs() < 1e-7);
	let white = signal([0.75_f64.powf(1.0 / 2.2); 3], FrameColorSpace::Gamma22);
	assert!(
		white
			.into_iter()
			.zip(display_to_hlg([160.0; 3]))
			.all(|(a, b)| (a - b).abs() < 1e-8)
	);
	let saturated = signal([0.0, 0.0, 1.0], FrameColorSpace::Srgb);
	assert!(saturated.into_iter().all(|c| (0.0..=1.0000001).contains(&c)));

	let fixed = AutoHdrParameters {
		intensity_percent: 0,
		..params
	};
	let rgb = [0.9, 0.2, 0.4];
	assert_eq!(
		hlg_itm_display(rgb, fixed, FrameColorSpace::Srgb),
		hlg_source_display(rgb, FrameColorSpace::Srgb, 160.0),
	);
}

#[test]
fn hlg_reference_preserves_display_light() {
	use crate::session::capture::frame::FrameColorSpace::*;
	let gray = |code, source| hlg_signal([code; 3], source)[0];
	assert_eq!(gray(0.0, Bt2020Pq), 0.0);
	assert!((gray(1.0, Srgb) - 0.75).abs() < 0.001);
	for nits in [1.0, 50.0, 203.0, 500.0, 1000.0] {
		let hlg = gray(pq(nits / 10_000.0), Bt2020Pq);
		assert!((hlg - gray(nits / 80.0, ScrgbLinear)).abs() < 1e-8);
		let scene = if hlg <= 0.5 {
			hlg * hlg / 3.0
		} else {
			(((hlg - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.0
		};
		assert!((scene.powf(1.2) * 1000.0 - nits).abs() < 0.001);
	}
	assert!((gray(1.0, Bt2020Pq) - 1.0).abs() < 1e-7);
	// The inverse OOTF uses BT.2020 luminance for saturated colors too.
	let red = hlg_signal([pq(0.05), 0.0, 0.0], Bt2020Pq);
	assert!((red[0] - 0.93468).abs() < 0.0001, "{red:?}");
	assert_eq!(&red[1..], &[0.0, 0.0]);
}

/// Normalized (Y, Cb + 1/2, Cr + 1/2), each clamped to [0, 1], of an RGB
/// sample in the source's signal encoding.
pub(crate) fn ycbcr(rgb: [f32; 3], color: Color) -> [f64; 3] {
	let rgb = rgb.map(f64::from);
	let scale = f64::from(color.sdr_white_nits) / 10_000.0;
	let signal = match color.space {
		ColorSpace::Bt709 | ColorSpace::Bt601 | ColorSpace::Bt2020 => rgb,
		ColorSpace::AutoHdr(itm) => auto_hdr_signal(rgb, itm),
		ColorSpace::Hlg(source) => display_to_hlg(hlg_source_display(rgb, source, f64::from(color.sdr_white_nits))),
		ColorSpace::AutoHdrHlg(itm, source) => display_to_hlg(hlg_itm_display(rgb, itm, source)),
		ColorSpace::SrgbToBt2020Pq => bt709_to_bt2020(rgb.map(srgb_to_linear)).map(|c| pq(c * scale)),
		ColorSpace::Bt709LinearToBt2020Pq => bt709_to_bt2020(rgb).map(|c| pq(c * scale)),
		ColorSpace::Gamma22ToSrgb | ColorSpace::Gamma22ToSrgbBt601 => {
			rgb.map(|c| linear_to_srgb(c.clamp(0.0, 1.0).powf(2.2)))
		},
		ColorSpace::Bt1886ToSrgb | ColorSpace::Bt1886ToSrgbBt601 => {
			rgb.map(|c| linear_to_srgb(c.clamp(0.0, 1.0).powf(2.4)))
		},
	};
	let (kr, kb) = match color.space {
		ColorSpace::Bt709 | ColorSpace::Gamma22ToSrgb | ColorSpace::Bt1886ToSrgb => (0.2126, 0.0722),
		ColorSpace::Bt601 | ColorSpace::Gamma22ToSrgbBt601 | ColorSpace::Bt1886ToSrgbBt601 => (0.299, 0.114),
		ColorSpace::Bt2020
		| ColorSpace::SrgbToBt2020Pq
		| ColorSpace::Bt709LinearToBt2020Pq
		| ColorSpace::AutoHdr(_)
		| ColorSpace::AutoHdrHlg(..)
		| ColorSpace::Hlg(_) => (0.2627, 0.0593),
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
	if a <= 0.0 {
		return [r, g, b, a];
	}
	let white = f64::from(color.sdr_white_nits);
	let rgb = [r / a, g / a, b / a];
	let [r, g, b] = match color.space {
		ColorSpace::Bt2020 | ColorSpace::AutoHdr(_) => {
			sdr_linear(rgb, FrameColorSpace::Srgb).map(|c| pq(c * (white / 10_000.0)) * a)
		},
		ColorSpace::Hlg(_) | ColorSpace::AutoHdrHlg(..) => {
			hlg_source_display(rgb, FrameColorSpace::Srgb, white).map(|c| c * a)
		},
		_ => return [r, g, b, a],
	};
	[r, g, b, a]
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
