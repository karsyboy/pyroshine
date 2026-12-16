//! Writes a frame's bytes straight into its data shards.

use super::plan::{FecBlock, FramePlan};
use super::wire::{NV_PACKET_OFFSET, PAYLOAD_OFFSET, RtpFlag, fec_info_base, write_nv_video_packet, write_rtp_header};
use crate::session::stream::video::pyrowave_protocol::FecBlockLayout;
use crate::session::stream::video::transport::shard_batch::ShardBuf;

/// Streams logical payload bytes (`[VideoFrameHeader ++ SequenceHeader ++ blocks...]`)
/// directly into the data shard slots of a pooled [`ShardBuf`] in one pass.
pub(super) struct ShardPayloadWriter<'a> {
	storage: &'a mut [u8],
	stride: usize,
	blocks: &'a [FecBlock],
	payload_size: usize,
	fec_layout: FecBlockLayout,
	last_block_index: usize,
	/// Prebuilt 32-byte RTP + padding + NvVideoPacket header template for the
	/// current FEC block stored as four native-endian `u64` words so each shard
	/// header emits four wide stores instead of nine byte/u16 writes.
	header_words: [u64; 4],
	block_fec_base: u32,
	block_data: usize,
	block_index: usize,
	block_shard_index: usize,
	current_sequence: u32,
	/// Byte offset in `storage` of the current shard's start (after prefix).
	shard_start: usize,
	/// Byte offset in `storage` where the next payload byte is written.
	pos: usize,
	/// Byte offset in `storage` at the end of the current shard's payload.
	/// Invariant: `pos <= end <= storage.len()`.
	/// When `pos == end`, the previous shard is full and the next write opens
	/// the next shard lazily (so an exact-fit frame never overruns `blocks`).
	end: usize,
}

impl<'a> ShardPayloadWriter<'a> {
	pub(super) fn new(shard_buf: &'a mut ShardBuf, plan: &'a FramePlan, first_sequence: u32) -> Self {
		let (storage, stride, prefix_size) = shard_buf.raw_parts_mut();
		let blocks = plan.blocks();
		let last_block_index = blocks.len() - 1;
		let mut template = [0u8; PAYLOAD_OFFSET];
		write_rtp_header(&mut template, 0, plan.frame.rtp_timestamp);
		write_nv_video_packet(
			&mut template[NV_PACKET_OFFSET..],
			0,
			plan.frame.frame_number,
			0,
			plan.fec_layout.encode(0, last_block_index),
			0,
		);
		let word = |at: usize| u64::from_le_bytes(template[at..at + 8].try_into().unwrap());
		let mut writer = Self {
			storage,
			stride,
			blocks,
			payload_size: plan.payload_size,
			fec_layout: plan.fec_layout,
			last_block_index,
			header_words: [word(0), word(8), word(16), word(24)],
			block_fec_base: fec_info_base(blocks[0]),
			block_data: blocks[0].data,
			block_index: 0,
			block_shard_index: 0,
			current_sequence: first_sequence,
			shard_start: prefix_size,
			pos: 0,
			end: 0,
		};
		writer.init_current_shard();
		writer
	}

	#[inline(always)]
	fn init_current_shard(&mut self) {
		let shard_start = self.shard_start;
		let pos = shard_start + PAYLOAD_OFFSET;
		let end = pos + self.payload_size;
		assert!(end <= self.storage.len(), "shard writer exceeded pooled buffer");
		let sequence = self.current_sequence;
		let mut flags = RtpFlag::ContainsPicData as u8;
		if self.block_shard_index == 0 {
			flags |= RtpFlag::StartOfFrame as u8;
		}
		if self.block_shard_index == self.block_data - 1 {
			flags |= RtpFlag::EndOfFrame as u8;
		}
		let seq_be = u64::from(u16::from_le_bytes((sequence as u16).to_be_bytes()));
		let w0 = self.header_words[0] | (seq_be << 16);
		let w1 = self.header_words[1];
		let w2 = self.header_words[2] | u64::from(sequence << 8);
		let fec_info = self.block_fec_base | ((self.block_shard_index as u32) << 12);
		let w3 = self.header_words[3] | u64::from(flags) | (u64::from(fec_info) << 32);
		let dst = &mut self.storage[shard_start..pos];
		dst[0..8].copy_from_slice(&w0.to_le_bytes());
		dst[8..16].copy_from_slice(&w1.to_le_bytes());
		dst[16..24].copy_from_slice(&w2.to_le_bytes());
		dst[24..32].copy_from_slice(&w3.to_le_bytes());
		self.pos = pos;
		self.end = end;
	}

	#[inline(always)]
	fn advance_and_init_shard(&mut self) {
		self.block_shard_index += 1;
		self.current_sequence = self.current_sequence.wrapping_add(1);
		self.shard_start += self.stride;
		if self.block_shard_index == self.block_data {
			let prev_parity = self.blocks[self.block_index].parity;
			self.current_sequence = self.current_sequence.wrapping_add(prev_parity as u32);
			self.shard_start += prev_parity * self.stride;
			self.block_index += 1;
			self.block_shard_index = 0;
			let next_block = self.blocks[self.block_index];
			self.block_data = next_block.data;
			self.block_fec_base = fec_info_base(next_block);
			let encoded = u64::from(self.fec_layout.encode(self.block_index, self.last_block_index));
			self.header_words[3] = (self.header_words[3] & !(0xffu64 << 24)) | (encoded << 24);
		}
		self.init_current_shard();
	}

	#[inline(always)]
	pub(super) fn at_shard_boundary(&self) -> bool {
		self.pos == self.end
	}

	#[inline(always)]
	pub(super) fn mark_current_shard_record_start(&mut self) {
		if self.pos == self.end {
			self.advance_and_init_shard();
		}
		debug_assert_eq!(self.pos, self.shard_start + PAYLOAD_OFFSET);
		self.storage[self.shard_start + NV_PACKET_OFFSET + 9] |= 0x80;
	}

	/// Fast path for blocks that fit within the current shard (the common case
	/// for PyroWave's ~16-128 B blocks). Always inlined so the per-block loop
	/// avoids an out-of-line call on every block, and copies blocks `<= 128`
	/// bytes via overlapping fixed-size moves instead of calling glibc `memcpy@PLT`.
	#[inline(always)]
	pub(super) fn write_slice(&mut self, src: &[u8]) {
		let avail = self.end - self.pos;
		let len = src.len();
		if len <= avail {
			// SAFETY: `init_current_shard` asserted `self.end <= self.storage.len()`,
			// so `self.pos + len <= self.end <= self.storage.len()`. `src` borrows
			// PyroWave's mapped bitstream (or a stack header), disjoint from `self.storage`.
			unsafe {
				let s = src.as_ptr();
				let d = self.storage.as_mut_ptr().add(self.pos);
				if len <= 16 {
					if len >= 8 {
						std::ptr::copy_nonoverlapping(s, d, 8);
						std::ptr::copy_nonoverlapping(s.add(len - 8), d.add(len - 8), 8);
					} else {
						std::ptr::copy_nonoverlapping(s, d, len);
					}
				} else if len <= 32 {
					std::ptr::copy_nonoverlapping(s, d, 16);
					std::ptr::copy_nonoverlapping(s.add(len - 16), d.add(len - 16), 16);
				} else if len <= 64 {
					std::ptr::copy_nonoverlapping(s, d, 32);
					std::ptr::copy_nonoverlapping(s.add(len - 32), d.add(len - 32), 32);
				} else if len <= 128 {
					std::ptr::copy_nonoverlapping(s, d, 64);
					std::ptr::copy_nonoverlapping(s.add(len - 64), d.add(len - 64), 64);
				} else {
					std::ptr::copy_nonoverlapping(s, d, len);
				}
			}
			self.pos += len;
			return;
		}
		self.write_slice_spanning(src);
	}

	/// Multi-shard / shard-boundary path kept out-of-line (at full `-O3`, not
	/// `#[cold]`) so `write_slice` stays tiny and inlines into the block loop.
	#[inline(never)]
	fn write_slice_spanning(&mut self, mut src: &[u8]) {
		let avail = self.end - self.pos;
		if avail > 0 {
			// SAFETY: `self.pos + avail == self.end <= self.storage.len()` and
			// `src.len() > avail`, disjoint from `self.storage`.
			unsafe {
				std::ptr::copy_nonoverlapping(src.as_ptr(), self.storage.as_mut_ptr().add(self.pos), avail);
			}
			self.pos = self.end;
			src = &src[avail..];
		}
		let payload_size = self.payload_size;
		while src.len() >= payload_size {
			self.advance_and_init_shard();
			// SAFETY: `self.pos + payload_size == self.end <= self.storage.len()`.
			unsafe {
				std::ptr::copy_nonoverlapping(src.as_ptr(), self.storage.as_mut_ptr().add(self.pos), payload_size);
			}
			self.pos = self.end;
			src = &src[payload_size..];
		}
		if !src.is_empty() {
			self.advance_and_init_shard();
			let len = src.len();
			// SAFETY: `len < payload_size`, so `self.pos + len < self.end <= self.storage.len()`.
			unsafe {
				std::ptr::copy_nonoverlapping(src.as_ptr(), self.storage.as_mut_ptr().add(self.pos), len);
			}
			self.pos += len;
		}
	}

	/// Zero the slack of an undersized last shard: the pooled buffer holds bytes
	/// of an earlier frame.
	pub(super) fn finish(&mut self) {
		if self.pos < self.end {
			self.storage[self.pos..self.end].fill(0);
		}
	}
}
