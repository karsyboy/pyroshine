//! Packetizes a PyroWave frame straight from the encoder's mapped bitstream.

use super::plan::{FecWarnings, FrameInfo, FramePlan};
use super::wire::{PAYLOAD_OFFSET, VIDEO_FRAME_HEADER_SIZE};
use super::{PacketizeError, PreparedFrame};
use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};
use crate::session::stream::video::pyrowave_protocol::{FecBlockLayout, PyroWaveDialect};
use crate::session::stream::video::transport::shard_batch::ShardBufferPool;

/// What a client negotiated for the shards of its PyroWave frames.
#[derive(Clone, Copy)]
pub(crate) struct PyroWaveFraming {
	pub(crate) dialect: Option<PyroWaveDialect>,
	pub(crate) fec_layout: FecBlockLayout,
	pub(crate) encrypt: bool,
}

/// Populate data shards from PyroWave's persistently mapped raw bitstream,
/// copying each byte once.
pub(crate) fn prepare_pyrowave_mapped(
	mapped: &MappedPyroWaveFrame<'_>,
	framing: PyroWaveFraming,
	frame: FrameInfo,
	shard_pool: &ShardBufferPool,
	sequence_number: &mut u32,
	warnings: &mut FecWarnings,
) -> Result<PreparedFrame, PacketizeError> {
	let plan = FramePlan::new(frame, mapped.total_bytes(), framing.fec_layout, warnings)?;
	if framing.dialect == Some(PyroWaveDialect::RecordFramed) {
		return prepare_records(mapped, plan, framing.encrypt, shard_pool, sequence_number);
	}
	let contiguous = mapped
		.contiguous_payload()
		.filter(|_| framing.dialect == Some(PyroWaveDialect::NativeWireV1));
	PreparedFrame::write(plan, framing.encrypt, shard_pool, sequence_number, |plan, writer| {
		writer.write_slice(&plan.header);
		writer.write_slice(mapped.header());
		match contiguous {
			// PyroWave's GPU packer (`block_packing.comp`) allocates disjoint
			// word slices from offset 0 via `atomicAdd`. When `max_end == total`,
			// the bitstream prefix already holds every non-zero block back-to-back
			// with no gaps. `PyroWave::Decoder::push_packet` indexes blocks by
			// `BitstreamHeader::block_index` and is order-independent, so
			// `NativeWireV1` copies sequentially into shards without per-block
			// random gathers across cold `CachedHost` memory.
			Some(contiguous) => writer.write_slice(contiguous),
			None => active_blocks(mapped).for_each(|block| writer.write_slice(block)),
		}
		Ok(())
	})
}

/// Frames for Nonary's and Nightjar's record dialect: shards that start at a
/// record are flagged, and the first shard says how many the coarse bands need.
fn prepare_records(
	mapped: &MappedPyroWaveFrame<'_>,
	plan: FramePlan,
	encrypt: bool,
	shard_pool: &ShardBufferPool,
	sequence_number: &mut u32,
) -> Result<PreparedFrame, PacketizeError> {
	if mapped.total_bytes() < 8 || plan.payload_size < 16 {
		return Err(PacketizeError::Records);
	}
	let coarse = coarse_blocks(mapped.header())?;
	let mut critical_end = 8;
	let mut prepared = PreparedFrame::write(plan, encrypt, shard_pool, sequence_number, |plan, writer| {
		writer.mark_current_shard_record_start();
		writer.write_slice(&plan.header);
		writer.write_slice(mapped.header());
		let mut offset = 8;
		let mut detail_seen = false;
		for block in active_blocks(mapped) {
			let Some(header) = block.first_chunk() else {
				return Err(PacketizeError::Records);
			};
			let header = u64::from_le_bytes(*header);
			let (w0, w1) = (header as u32, (header >> 32) as u32);
			let record_bytes = ((w0 >> 16) & 0xfff) as usize * 4;
			if w0 >> 31 != 0 || record_bytes < 8 || record_bytes != block.len() {
				return Err(PacketizeError::Records);
			}
			offset += record_bytes;
			if (w1 >> 8) as usize >= coarse {
				detail_seen = true;
			} else if detail_seen {
				return Err(PacketizeError::Records);
			} else {
				critical_end = offset;
			}
			if writer.at_shard_boundary() {
				writer.mark_current_shard_record_start();
			}
			writer.write_slice(block);
		}
		Ok(())
	})?;
	let critical_packets = (VIDEO_FRAME_HEADER_SIZE + critical_end).div_ceil(prepared.plan.payload_size);
	let critical_packets = u16::try_from(critical_packets).map_err(|_| PacketizeError::Records)?;
	prepared.first_shard()[PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].copy_from_slice(&critical_packets.to_le_bytes());
	Ok(prepared)
}

/// Blocks of the coarse bands, which decode without the detail after them, from
/// the extent in the sequence header.
fn coarse_blocks(header: &[u8]) -> Result<usize, PacketizeError> {
	let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
	let (extent, format) = (word(0), word(4));
	if extent >> 31 == 0 || (format >> 24) & 3 != 0 {
		return Err(PacketizeError::Records);
	}
	let blocks = |extent: usize| ((extent.div_ceil(32) * 32).max(128) >> 5).div_ceil(32);
	let (width, height) = ((extent & 0x3fff) as usize + 1, ((extent >> 14) & 0x3fff) as usize + 1);
	Ok(blocks(width) * blocks(height) * 12)
}

/// The encoded blocks in bitstream order, each prefetched ahead of its use.
///
/// PyroWave's GPU packer allocates bitstream offsets via `atomicAdd`, so
/// blocks in `meta` order jump non-sequentially across cold GPU-DMA'd
/// `CachedHost` memory, and ~70% of 4K `meta` entries have `num_words == 0`.
/// A sliding cursor keeps [`PREFETCH_ACTIVE`] non-zero blocks ahead so every
/// active block overlaps its cold cache-line fetches instead of probing a
/// fixed sparse offset that usually lands on an empty entry.
#[inline(always)]
fn active_blocks<'a>(mapped: &'a MappedPyroWaveFrame<'_>) -> impl Iterator<Item = &'a [u8]> {
	let bitstream = mapped.bitstream();
	let active = |packet: &&RawBitstreamPacket| packet.num_words != 0;
	let mut ahead = mapped.meta().iter().filter(active);
	for packet in ahead.by_ref().take(PREFETCH_ACTIVE) {
		prefetch(bitstream, packet);
	}
	mapped.meta().iter().filter(active).map(move |packet| {
		if let Some(next) = ahead.next() {
			prefetch(bitstream, next);
		}
		let start = packet.offset_u32 as usize * 4;
		&bitstream[start..start + packet.num_words as usize * 4]
	})
}

const PREFETCH_ACTIVE: usize = 16;

/// Fetch up to the first three cache lines of a block.
#[inline(always)]
fn prefetch(bitstream: &[u8], packet: &RawBitstreamPacket) {
	#[cfg(target_arch = "x86_64")]
	// SAFETY: `MappedPyroWaveFrame` validated every non-zero entry's
	// `[offset*4 .. (offset+num_words)*4]` lies inside `bitstream`.
	unsafe {
		use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
		let block = bitstream.as_ptr().add(packet.offset_u32 as usize * 4);
		_mm_prefetch::<_MM_HINT_T0>(block.cast());
		if packet.num_words > 16 {
			_mm_prefetch::<_MM_HINT_T0>(block.add(64).cast());
		}
		if packet.num_words > 32 {
			_mm_prefetch::<_MM_HINT_T0>(block.add(128).cast());
		}
	}
	#[cfg(not(target_arch = "x86_64"))]
	let _ = (bitstream, packet);
}
