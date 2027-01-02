//! One encoded frame in the encoder's mapped output.

use crate::session::stream::video::format::{ChromaFormat, TransferFunction};
use std::time::Duration;

use super::PYROWAVE_MAX_FRAME_BYTES;

/// Matches `PyroWave::BitstreamPacket` in `vendor/pyrowave/pyrowave_bitstream.hpp`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawBitstreamPacket {
	pub(crate) offset_u32: u32,
	pub(crate) num_words: u32,
}

/// What a frame's sequence header says about its planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameShape {
	pub(crate) width: u32,
	pub(crate) height: u32,
	pub(crate) chroma: ChromaFormat,
	pub(crate) transfer: TransferFunction,
	pub(crate) narrow_range: bool,
}

/// Where the host's time for one encode went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EncodeTimes {
	pub(crate) import: Duration,
	pub(crate) submit: Duration,
	/// From the submission until the GPU finished.
	pub(crate) wait: Duration,
}

/// Construct the 8-byte little-endian `BitstreamSequenceHeader` matching
/// `vendor/pyrowave/pyrowave_encoder.cpp` and `vendor/pyrowave/pyrowave_c.cpp`.
pub(crate) fn build_sequence_header(
	shape: FrameShape,
	sequence: u32,
	total_blocks: usize,
) -> Result<[u8; 8], &'static str> {
	let FrameShape {
		width,
		height,
		chroma,
		transfer,
		narrow_range,
	} = shape;
	if width == 0 || width > (1 << 14) || height == 0 || height > (1 << 14) {
		return Err("PyroWave dimensions exceed 14-bit sequence header range");
	}
	if total_blocks >= (1 << 24) {
		return Err("PyroWave block count exceeds 24-bit sequence header range");
	}
	let word0: u32 = ((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14) | ((sequence & 0x7) << 28) | (1u32 << 31);
	let hdr_bit = u32::from(matches!(transfer, TransferFunction::Pq | TransferFunction::Hlg));
	let narrow_bit = u32::from(narrow_range);
	let chroma_bit = u32::from(chroma == ChromaFormat::Yuv444);
	// Foundation uses sequence code 1 for HLG. The ordinary SDR/PQ header is code 0.
	let word1: u32 = (total_blocks as u32 & 0x00ff_ffff)
		| (u32::from(transfer == TransferFunction::Hlg) << 24)
		| (chroma_bit << 26)
		| (hdr_bit << 27)
		| (u32::from(transfer == TransferFunction::Pq) << 28)
		| (hdr_bit << 29)
		| (narrow_bit << 30);
	let mut bytes = [0u8; 8];
	bytes[..4].copy_from_slice(&word0.to_le_bytes());
	bytes[4..8].copy_from_slice(&word1.to_le_bytes());
	Ok(bytes)
}

/// Persistently mapped raw PyroWave encoder output for the most recently
/// completed frame. Borrows the encoder so no new submission can overwrite the
/// mapped host readback buffers while shards are copied out.
pub(crate) struct MappedPyroWaveFrame<'a> {
	header: [u8; 8],
	meta: &'a [RawBitstreamPacket],
	bitstream: &'a [u8],
	/// Total frame size in bytes (8-byte sequence header + all non-zero blocks).
	total_bytes: usize,
	pub(crate) times: EncodeTimes,
}

impl<'a> MappedPyroWaveFrame<'a> {
	/// A frame from PyroWave's packer output: `meta` indexed by block number,
	/// each non-zero block's words at its offset in `bitstream`.
	pub(crate) fn from_raw(
		shape: FrameShape,
		meta: &'a [RawBitstreamPacket],
		bitstream: &'a [u8],
		times: EncodeTimes,
	) -> Result<Self, &'static str> {
		let first = meta.first().ok_or("PyroWave mapped metadata is empty")?;
		let seq_offset = (first.offset_u32 as usize)
			.checked_mul(4)
			.ok_or("PyroWave block 0 offset overflow")?;
		let seq_word = bitstream
			.get(seq_offset..seq_offset.checked_add(4).ok_or("PyroWave block 0 offset overflow")?)
			.ok_or("PyroWave block 0 header lies outside mapped bitstream")?;
		let sequence = (u32::from_le_bytes(seq_word.try_into().unwrap()) >> 28) & 0x7;

		if meta.len() > (1 << 30) {
			return Err("PyroWave mapped metadata exceeds frame block limit");
		}
		let max_bitstream_words = (bitstream.len() / 4) as u64;
		let (total_words, non_zero_blocks, max_end_words, has_too_short) = scan_meta_packets(meta);
		if has_too_short {
			return Err("PyroWave block shorter than 8-byte header");
		}
		if max_end_words > max_bitstream_words {
			return Err("PyroWave block lies outside mapped bitstream");
		}
		let total_bytes = total_words
			.checked_mul(4)
			.and_then(|bytes| bytes.checked_add(8))
			.and_then(|bytes| usize::try_from(bytes).ok())
			.ok_or("PyroWave total frame size overflow")?;
		if total_bytes > PYROWAVE_MAX_FRAME_BYTES {
			return Err("PyroWave frame exceeds the 3 MiB limit");
		}
		let header = build_sequence_header(shape, sequence, non_zero_blocks)?;
		Ok(Self {
			header,
			meta,
			bitstream,
			total_bytes,
			times,
		})
	}

	pub(crate) fn header(&self) -> &[u8; 8] {
		&self.header
	}

	pub(crate) fn total_bytes(&self) -> usize {
		self.total_bytes
	}

	pub(crate) fn meta(&self) -> &'a [RawBitstreamPacket] {
		self.meta
	}

	pub(crate) fn bitstream(&self) -> &'a [u8] {
		self.bitstream
	}

	pub(crate) fn blocks(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
		self.meta.iter().filter(|pkt| pkt.num_words != 0).map(|pkt| {
			let start = pkt.offset_u32 as usize * 4;
			let len = pkt.num_words as usize * 4;
			&self.bitstream[start..start + len]
		})
	}

	/// Materialize the contiguous frame (for browser WebTransport clients and tests).
	pub(crate) fn to_vec(&self) -> Vec<u8> {
		let mut out = Vec::with_capacity(self.total_bytes);
		out.extend_from_slice(&self.header);
		for block in self.blocks() {
			out.extend_from_slice(block);
		}
		out
	}
}

/// Branchless reduction over PyroWave's mapped `RawBitstreamPacket` table:
/// returns `(total_words, non_zero_blocks, max_end_words, has_too_short)`
/// where `has_too_short` is true iff any block has `num_words == 1`.
pub(super) fn scan_meta_packets(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	#[cfg(target_arch = "x86_64")]
	if meta.len() >= 4 && is_x86_feature_detected!("avx2") {
		// SAFETY: runtime AVX2 detection succeeded above.
		return unsafe { scan_meta_packets_avx2(meta) };
	}
	scan_meta_packets_scalar(meta)
}

pub(super) fn scan_meta_packets_scalar(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	let mut total_words: u64 = 0;
	let mut non_zero_blocks: usize = 0;
	let mut max_end_words: u64 = 0;
	let mut has_too_short = false;
	for pkt in meta {
		let nw = u64::from(pkt.num_words);
		let nz = u64::from(nw != 0);
		let nz_mask = 0u64.wrapping_sub(nz);
		let end_words = (u64::from(pkt.offset_u32) + nw) & nz_mask;
		max_end_words = max_end_words.max(end_words);
		has_too_short |= nw == 1;
		total_words += nw;
		non_zero_blocks += nz as usize;
	}
	(total_words, non_zero_blocks, max_end_words, has_too_short)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_meta_packets_avx2(meta: &[RawBitstreamPacket]) -> (u64, usize, u64, bool) {
	use std::arch::x86_64::*;

	let zero = _mm256_setzero_si256();
	let low32_mask = _mm256_set1_epi64x(0xffff_ffff);
	let ones_64 = _mm256_set1_epi64x(1);

	let mut total_acc = zero;
	let mut nz_acc = zero;
	let mut max_end_acc = zero;
	let mut has_one_acc = zero;

	let (chunks, remainder) = meta.as_chunks::<4>();
	for chunk in chunks {
		// SAFETY: `[RawBitstreamPacket; 4]` is 32 contiguous bytes (`#[repr(C)]`,
		// two `u32` fields per packet) and `_mm256_loadu_si256` permits any alignment.
		let v = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast::<__m256i>()) };
		let offs = _mm256_and_si256(v, low32_mask);
		let nws = _mm256_srli_epi64::<32>(v);

		let is_zero = _mm256_cmpeq_epi64(nws, zero);
		let is_one = _mm256_cmpeq_epi64(nws, ones_64);
		has_one_acc = _mm256_or_si256(has_one_acc, is_one);

		total_acc = _mm256_add_epi64(total_acc, nws);
		nz_acc = _mm256_add_epi64(nz_acc, _mm256_andnot_si256(is_zero, ones_64));

		// `offs + nws <= 2 * u32::MAX < i64::MAX`, so signed `cmpgt_epi64` is
		// exact for unsigned maximum comparison.
		let end = _mm256_andnot_si256(is_zero, _mm256_add_epi64(offs, nws));
		let gt = _mm256_cmpgt_epi64(end, max_end_acc);
		max_end_acc = _mm256_blendv_epi8(max_end_acc, end, gt);
	}

	let mut totals = [0u64; 4];
	let mut nzs = [0u64; 4];
	let mut ends = [0u64; 4];
	// SAFETY: stack arrays are 32 bytes each and unaligned stores require no alignment.
	unsafe {
		_mm256_storeu_si256(totals.as_mut_ptr().cast::<__m256i>(), total_acc);
		_mm256_storeu_si256(nzs.as_mut_ptr().cast::<__m256i>(), nz_acc);
		_mm256_storeu_si256(ends.as_mut_ptr().cast::<__m256i>(), max_end_acc);
	}

	let (tail_words, tail_nz, tail_max_end, tail_too_short) = scan_meta_packets_scalar(remainder);
	let total_words = totals.iter().sum::<u64>() + tail_words;
	let non_zero_blocks = nzs.iter().sum::<u64>() as usize + tail_nz;
	let max_end_words = ends.into_iter().fold(tail_max_end, u64::max);
	let has_too_short = (_mm256_movemask_epi8(has_one_acc) != 0) || tail_too_short;
	(total_words, non_zero_blocks, max_end_words, has_too_short)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hlg_sequence_uses_the_foundation_extension_without_setting_pq() {
		let shape = FrameShape {
			width: 1920,
			height: 1080,
			chroma: ChromaFormat::Yuv420,
			transfer: TransferFunction::Hlg,
			narrow_range: false,
		};
		let header = build_sequence_header(shape, 3, 42).unwrap();
		let color = u32::from_le_bytes(header[4..8].try_into().unwrap());
		assert_eq!(color, 42 | (1 << 24) | (1 << 27) | (1 << 29));
	}

	#[test]
	fn mapped_frame_builds_exact_sequence_header_and_validates_block_bounds() {
		// Two non-zero blocks interleaved with an empty block.
		let mut bitstream = vec![0u8; 64];
		// Block 0 at word offset 2 (byte 8), 3 words (12 bytes), sequence = 5.
		let blk0_w0: u32 = 0x1234 | (3u32 << 16) | (5u32 << 28);
		let blk0_w1: u32 = 0x42;
		bitstream[8..12].copy_from_slice(&blk0_w0.to_le_bytes());
		bitstream[12..16].copy_from_slice(&blk0_w1.to_le_bytes());
		bitstream[16..20].copy_from_slice(&0xdead_beefu32.to_le_bytes());
		// Block 2 at word offset 7 (byte 28), 2 words (8 bytes).
		let blk2_w0: u32 = 0x5678 | (2u32 << 16) | (5u32 << 28);
		let blk2_w1: u32 = 0x11 | (2u32 << 8);
		bitstream[28..32].copy_from_slice(&blk2_w0.to_le_bytes());
		bitstream[32..36].copy_from_slice(&blk2_w1.to_le_bytes());

		let meta = [
			RawBitstreamPacket {
				offset_u32: 2,
				num_words: 3,
			},
			RawBitstreamPacket {
				offset_u32: 5,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 7,
				num_words: 2,
			},
		];
		let mapped = MappedPyroWaveFrame::from_raw(
			FrameShape {
				width: 3840,
				height: 2160,
				chroma: ChromaFormat::Yuv444,
				transfer: TransferFunction::Pq,
				narrow_range: true,
			},
			&meta,
			&bitstream,
			EncodeTimes::default(),
		)
		.unwrap();
		assert_eq!(mapped.total_bytes(), 8 + 12 + 8);
		let w0 = u32::from_le_bytes(mapped.header()[0..4].try_into().unwrap());
		let w1 = u32::from_le_bytes(mapped.header()[4..8].try_into().unwrap());
		assert_eq!(w0 & 0x3fff, 3839);
		assert_eq!((w0 >> 14) & 0x3fff, 2159);
		assert_eq!((w0 >> 28) & 0x7, 5);
		assert_eq!(w0 >> 31, 1);
		assert_eq!(w1 & 0x00ff_ffff, 2);
		assert_eq!((w1 >> 24) & 0x3, 0);
		assert_eq!((w1 >> 26) & 1, 1); // 4:4:4
		assert_eq!((w1 >> 27) & 1, 1); // BT.2020 primaries
		assert_eq!((w1 >> 28) & 1, 1); // PQ transfer
		assert_eq!((w1 >> 29) & 1, 1); // BT.2020 matrix
		assert_eq!((w1 >> 30) & 1, 1); // narrow range
		assert_eq!((w1 >> 31) & 1, 0); // center siting
		let flat = mapped.to_vec();
		assert_eq!(flat.len(), 28);
		assert_eq!(&flat[..8], mapped.header());
		assert_eq!(&flat[8..20], &bitstream[8..20]);
		assert_eq!(&flat[20..28], &bitstream[28..36]);

		// Out-of-bounds block must be rejected.
		let bad_meta = [RawBitstreamPacket {
			offset_u32: 15,
			num_words: 3,
		}];
		assert!(
			MappedPyroWaveFrame::from_raw(
				FrameShape {
					width: 3840,
					height: 2160,
					chroma: ChromaFormat::Yuv420,
					transfer: TransferFunction::Srgb,
					narrow_range: false
				},
				&bad_meta,
				&bitstream,
				EncodeTimes::default()
			)
			.is_err()
		);
	}

	#[test]
	fn scan_meta_packets_matches_scalar_across_lengths_and_edges() {
		let patterns: Vec<Vec<RawBitstreamPacket>> = vec![
			vec![],
			vec![RawBitstreamPacket {
				offset_u32: 0,
				num_words: 0,
			}],
			vec![RawBitstreamPacket {
				offset_u32: 10,
				num_words: 1,
			}],
			vec![RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: u32::MAX,
			}],
			(0..19u32)
				.map(|i| RawBitstreamPacket {
					offset_u32: i * 100,
					num_words: if i % 3 == 0 { 0 } else { 2 + (i % 7) },
				})
				.collect(),
			(0..37u32)
				.map(|i| RawBitstreamPacket {
					offset_u32: if i == 17 { u32::MAX - 5 } else { i * 17 },
					num_words: if i == 23 {
						1
					} else if i % 2 == 0 {
						0
					} else {
						8
					},
				})
				.collect(),
		];
		for meta in &patterns {
			assert_eq!(scan_meta_packets(meta), scan_meta_packets_scalar(meta));
		}
		// Ensure zero-length entries with huge offsets never poison max_end_words.
		let zero_with_huge_offset = [
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 4,
				num_words: 6,
			},
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
			RawBitstreamPacket {
				offset_u32: 12,
				num_words: 8,
			},
			RawBitstreamPacket {
				offset_u32: u32::MAX,
				num_words: 0,
			},
		];
		assert_eq!(scan_meta_packets(&zero_with_huge_offset), (14, 2, 20, false));
	}
}
