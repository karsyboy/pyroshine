use crate::session::stream::video::pyrowave_protocol::{FecBlockLayout, PyroWaveDialect, record_boundaries};
use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce as AwsNonce, UnboundKey};
use rayon::prelude::*;
use std::sync::Arc;
use std::time::Instant;

use crate::session::SessionKeysReceiver;
use crate::session::keys::KeyNonces;

use crate::session::stream::video::transport::shard_batch::{ShardBatch, ShardBuf, ShardBufferPool};

/// Maximum allowed number of shards in the encoder (data + parity).
pub(crate) const MAX_SHARDS: usize = 255;
/// The GameStream FEC header allocates 10 bits to the data-shard count.
const MAX_DATA_SHARDS_WITHOUT_FEC: usize = 1023;

/// Most FEC threads the automatic setting uses. At PyroWave 4:4:4 4K120
/// (1.5 Gb/s) on a 16-thread CPU four kept packetization at 120 µs per frame,
/// as fast as eight or sixteen, at half the process CPU time; two took 160 µs
/// and one 254 µs.
const MAX_AUTO_FEC_THREADS: usize = 4;

/// Threads computing FEC parity for `configured` (`[stream.video] fec_threads`)
/// on a host with `host_threads` hardware threads: `0` selects a quarter of
/// them (at least one, at most [`MAX_AUTO_FEC_THREADS`]); an explicit count is
/// kept within the host's threads.
pub(crate) fn fec_threads_for(configured: usize, host_threads: usize) -> usize {
	let host_threads = host_threads.max(1);
	match configured {
		0 => (host_threads / 4).clamp(1, MAX_AUTO_FEC_THREADS),
		threads => threads.min(host_threads),
	}
}

/// The FEC thread pool of one video stream.
///
/// The packetizer splits parity work across blocks or rows. Rayon's global
/// pool woke every CPU for each block, about 19,000 wakeups/s at 4K120
/// on a 16-thread CPU. Those threads competed with the game and lived for the whole process.
/// A small named pool keeps the parallel speedup without that fan-out, and its
/// threads end with the stream. `None` (the pool could not start) computes on
/// the global pool.
pub(crate) fn fec_thread_pool(configured: usize) -> Option<Arc<rayon::ThreadPool>> {
	// Honors CPU affinity and cgroup quotas, unlike a raw core count.
	let host_threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
	let threads = fec_threads_for(configured, host_threads);
	tracing::debug!(threads, host_threads, configured, "Starting the video FEC thread pool");
	rayon::ThreadPoolBuilder::new()
		.num_threads(threads)
		.thread_name(|index| format!("video-fec-{index}"))
		.build()
		.inspect_err(|error| tracing::warn!(%error, "Could not start the FEC thread pool"))
		.ok()
		.map(Arc::new)
}

const NV_VIDEO_PACKET_SIZE: usize = 16;
const RTP_HEADER_SIZE: usize = 12;
const PADDING_SIZE: usize = 4;
/// Byte offset where the NvVideoPacket starts within a shard.
const NV_PACKET_OFFSET: usize = RTP_HEADER_SIZE + PADDING_SIZE;
/// Byte offset where the payload starts within a shard.
const PAYLOAD_OFFSET: usize = NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE;

/// Size of the per-shard encryption prefix: iv(12) + frameNumber(4) + tag(16).
pub(in crate::session::stream::video) const ENC_PREFIX_SIZE: usize = 12 + 4 + 16;

#[repr(u8)]
enum RtpFlag {
	ContainsPicData = 0x1,
	EndOfFrame = 0x2,
	StartOfFrame = 0x4,
}

/// The frame types of the video frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
	Predicted = 1,
	Key = 2,
	/// The first frame after a reference frame invalidation: the client drops
	/// frames until it receives one (moonlight-common-c's
	/// `waitingForRefInvalFrame`).
	Recovery = 5,
}

#[derive(Debug)]
#[repr(C)]
struct VideoFrameHeader {
	header_type: u8,
	frame_processing_latency: u16,
	frame_type: u8,
	last_payload_len: u32,
}

const VIDEO_FRAME_HEADER_SIZE: usize = 8;

/// Smallest negotiable `packetSize`: the NV packet header plus the video
/// frame header, so a frame's first shard carries its complete frame header.
pub(crate) const MIN_VIDEO_PACKET_SIZE: usize = NV_VIDEO_PACKET_SIZE + VIDEO_FRAME_HEADER_SIZE;

/// UDP payload bytes of one shard for a negotiated `packetSize`.
///
/// The client's `packetSize` covers the NV header and payload; the packetizer
/// adds the RTP header and padding, and the encryption prefix when encrypting
/// (Moonlight already subtracts that prefix from an encrypted stream's size).
pub(crate) fn wire_shard_size(packet_size: usize, encrypted: bool) -> Option<usize> {
	let prefix = if encrypted { ENC_PREFIX_SIZE } else { 0 };
	packet_size
		.checked_add(RTP_HEADER_SIZE + PADDING_SIZE)?
		.checked_add(prefix)
}

impl VideoFrameHeader {
	fn serialize(&self, buffer: &mut [u8]) {
		buffer[0] = self.header_type;
		buffer[1..3].copy_from_slice(&self.frame_processing_latency.to_le_bytes());
		buffer[3] = self.frame_type;
		buffer[4..8].copy_from_slice(&self.last_payload_len.to_le_bytes());
	}
}

/// Write an RTP header directly into a byte slice at offset 0.
fn write_rtp_header(buf: &mut [u8], sequence_number: u16, timestamp: u32) {
	buf[0] = 0x90;
	buf[1] = 0; // packet_type
	buf[2..4].copy_from_slice(&sequence_number.to_be_bytes());
	buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
	buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // ssrc
}

/// Write an NvVideoPacket directly into a byte slice.
fn write_nv_video_packet(
	buf: &mut [u8],
	stream_packet_index: u32,
	frame_index: u32,
	flags: u8,
	multi_fec_blocks: u8,
	fec_info: u32,
) {
	buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
	buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
	buf[8] = flags;
	buf[9] = 0; // reserved
	buf[10] = 0x10; // multi_fec_flags
	buf[11] = multi_fec_blocks;
	buf[12..16].copy_from_slice(&fec_info.to_le_bytes());
}

/// Copy bytes from the logical [header ++ encoded_data] stream into a
/// destination slice, without materializing the concatenation.
fn copy_header_and_data(
	dst: &mut [u8],
	header: &[u8; VIDEO_FRAME_HEADER_SIZE],
	encoded_data: &[u8],
	offset: usize,
	len: usize,
) {
	let total = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
	let end = (offset + len).min(total);
	let mut written = 0;

	if offset < VIDEO_FRAME_HEADER_SIZE {
		let header_end = VIDEO_FRAME_HEADER_SIZE.min(end);
		let n = header_end - offset;
		dst[written..written + n].copy_from_slice(&header[offset..header_end]);
		written += n;
		if end > VIDEO_FRAME_HEADER_SIZE {
			let n = end - VIDEO_FRAME_HEADER_SIZE;
			dst[written..written + n].copy_from_slice(&encoded_data[..n]);
		}
	} else {
		let data_start = offset - VIDEO_FRAME_HEADER_SIZE;
		let data_end = end - VIDEO_FRAME_HEADER_SIZE;
		let n = data_end - data_start;
		dst[written..written + n].copy_from_slice(&encoded_data[data_start..data_end]);
	}
}

/// Minimum shards in a frame to parallelize AES-128-GCM across `fec_pool`.
/// Below this (~88 KiB), serial AWS-LC VAES/AES-NI finishes faster than a
/// thread-pool wakeup.
const PARALLEL_ENCRYPT_MIN_SHARDS: usize = 64;
/// Shards per Rayon encryption task (~44 KiB at 1392-byte packets).
const PARALLEL_ENCRYPT_CHUNK_SHARDS: usize = 32;

/// Video encryption for one packetizer epoch.
///
/// `Disabled` is only ever the negotiated plaintext mode. An epoch that
/// negotiated encryption is `Enabled` or `Unavailable`, and an `Unavailable`
/// epoch emits no shards at all; it never degrades to plaintext.
enum VideoEncryption {
	Disabled,
	Enabled {
		/// Boxed: the expanded AES-GCM key schedule dwarfs the other variants.
		cipher: Box<LessSafeKey>,
		/// Server-owned generation of the published key (not the client key ID).
		generation: u64,
		/// Nonces belong to the key, not to this packetizer: a recreated or
		/// concurrently draining packetizer for the same key shares them.
		nonces: Arc<KeyNonces>,
	},
	/// The key's nonce space is exhausted; nothing more may be encrypted with it.
	Unavailable {
		generation: u64,
	},
}

#[inline]
fn encrypt_shard_slot(cipher: &LessSafeKey, counter: u64, frame_number_le: [u8; 4], slot: &mut [u8]) -> Result<(), ()> {
	// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
	let mut iv = [0u8; 12];
	iv[..8].copy_from_slice(&counter.to_le_bytes());
	iv[11] = b'V';

	let (prefix, shard_data) = slot.split_at_mut(ENC_PREFIX_SIZE);
	let tag = cipher
		.seal_in_place_separate_tag(AwsNonce::assume_unique_for_key(iv), Aad::empty(), shard_data)
		.map_err(|e| tracing::warn!("Failed to encrypt video shard: {e}"))?;

	// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
	prefix[..12].copy_from_slice(&iv);
	prefix[12..16].copy_from_slice(&frame_number_le);
	prefix[16..32].copy_from_slice(tag.as_ref());
	Ok(())
}

pub(crate) struct Packetizer {
	pyrowave_dialect: Option<PyroWaveDialect>,
	record_starts: Vec<bool>,
	/// How many FEC blocks a frame may span (see [`FecBlockLayout`]).
	fec_layout: FecBlockLayout,
	/// Watch channel for encryption keys — read eagerly per `packetize()` call.
	keys_rx: SessionKeysReceiver,
	encryption: VideoEncryption,
	/// Rate limit recurring layout warnings for consistently large frames.
	last_fec_warning: Option<Instant>,
	/// The stream's FEC thread pool (see [`fec_thread_pool`]).
	fec_pool: Option<Arc<rayon::ThreadPool>>,
	/// Recycled backing allocations shared with emitted [`ShardBatch`]es.
	shard_pool: ShardBufferPool,
}

/// Data shards populated directly from a mapped PyroWave frame, ready for FEC
/// parity computation and optional AES-GCM encryption via [`Packetizer::finish_prepared`].
pub(crate) struct PreparedFrame {
	shard_buf: ShardBuf,
	blocks: [FecBlock; FecBlockLayout::Extended.max_blocks()],
	nr_blocks: usize,
	nr_data_shards: usize,
	total_parity_shards: usize,
	frame_number: u32,
	first_sequence: u32,
	encoded_bytes: usize,
	requested_fec_percentage: u8,
	fec_percentage: u8,
	fec_layout: FecBlockLayout,
	encrypt: bool,
}

/// Streams logical payload bytes (`[VideoFrameHeader ++ SequenceHeader ++ blocks...]`)
/// directly into the data shard slots of a pooled [`ShardBuf`] in one pass.
struct ShardPayloadWriter<'a> {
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
	#[allow(clippy::too_many_arguments)]
	fn new(
		shard_buf: &'a mut ShardBuf,
		blocks: &'a [FecBlock],
		payload_size: usize,
		fec_layout: FecBlockLayout,
		first_sequence: u32,
		frame_number: u32,
		rtp_timestamp: u32,
	) -> Self {
		let (storage, stride, prefix_size) = shard_buf.raw_parts_mut();
		let last_block_index = blocks.len() - 1;
		let mut template = [0u8; PAYLOAD_OFFSET];
		write_rtp_header(&mut template, 0, rtp_timestamp);
		write_nv_video_packet(
			&mut template[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
			0,
			frame_number,
			0,
			fec_layout.encode(0, last_block_index),
			0,
		);
		let header_words = [
			u64::from_le_bytes(template[0..8].try_into().unwrap()),
			u64::from_le_bytes(template[8..16].try_into().unwrap()),
			u64::from_le_bytes(template[16..24].try_into().unwrap()),
			u64::from_le_bytes(template[24..32].try_into().unwrap()),
		];
		let first_block = blocks[0];
		let mut writer = Self {
			storage,
			stride,
			blocks,
			payload_size,
			fec_layout,
			last_block_index,
			header_words,
			block_fec_base: ((first_block.data << 22) | (usize::from(first_block.percentage) << 4)) as u32,
			block_data: first_block.data,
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
			self.block_fec_base = ((next_block.data << 22) | (usize::from(next_block.percentage) << 4)) as u32;
			let encoded = u64::from(self.fec_layout.encode(self.block_index, self.last_block_index));
			self.header_words[3] = (self.header_words[3] & !(0xffu64 << 24)) | (encoded << 24);
		}
		self.init_current_shard();
	}

	#[inline(always)]
	fn at_shard_boundary(&self) -> bool {
		self.pos == self.end
	}

	#[inline(always)]
	fn mark_current_shard_record_start(&mut self) {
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
	fn write_slice(&mut self, src: &[u8]) {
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

	fn finish(&mut self) {
		if self.pos < self.end {
			self.storage[self.pos..self.end].fill(0);
		}
	}
}

/// Populate data shards from PyroWave's persistently mapped raw bitstream,
/// copying each byte once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_pyrowave_mapped(
	mapped: &crate::session::stream::video::pyrowave::MappedPyroWaveFrame<'_>,
	shard_pool: &ShardBufferPool,
	pyrowave_dialect: Option<PyroWaveDialect>,
	fec_layout: FecBlockLayout,
	encrypt: bool,
	frame_type: FrameType,
	requested_packet_size: usize,
	minimum_fec_packets: u32,
	fec_percentage: u8,
	frame_number: u32,
	sequence_number: &mut u32,
	rtp_timestamp: u32,
	frame_processing_latency: u16,
	last_fec_warning: &mut Option<Instant>,
) -> Result<PreparedFrame, ()> {
	let requested_shard_payload_size = requested_packet_size.checked_sub(NV_VIDEO_PACKET_SIZE).ok_or_else(|| {
		tracing::warn!(
			requested_packet_size,
			"Video packet size is smaller than the transport header"
		)
	})?;
	if requested_shard_payload_size == 0 {
		tracing::warn!(requested_packet_size, "Video packet size leaves no room for a payload");
		return Err(());
	}
	let encoded_bytes = mapped.total_bytes();
	let packet_data_len = VIDEO_FRAME_HEADER_SIZE + encoded_bytes;
	let last_shard_size = packet_data_len % requested_shard_payload_size;
	let last_shard_size = if last_shard_size == 0 {
		requested_shard_payload_size
	} else {
		last_shard_size
	};

	let video_frame_header = VideoFrameHeader {
		header_type: 0x01,
		frame_processing_latency,
		frame_type: frame_type as u8,
		last_payload_len: last_shard_size as u32,
	};
	let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
	video_frame_header.serialize(&mut header_bytes);
	let record_mode = pyrowave_dialect == Some(PyroWaveDialect::RecordFramed);

	let coarse = if record_mode {
		if encoded_bytes < 8 || requested_shard_payload_size < 16 {
			return Err(());
		}
		let seq_a = u32::from_le_bytes(mapped.header()[0..4].try_into().unwrap());
		let seq_b = u32::from_le_bytes(mapped.header()[4..8].try_into().unwrap());
		if seq_a >> 31 == 0 || (seq_b >> 24) & 3 != 0 {
			return Err(());
		}
		let blocks_dim = |extent: usize| ((extent.div_ceil(32) * 32).max(128) >> 5).div_ceil(32);
		blocks_dim((seq_a & 0x3fff) as usize + 1) * blocks_dim(((seq_a >> 14) & 0x3fff) as usize + 1) * 12
	} else {
		0
	};

	let requested_shard_size = PAYLOAD_OFFSET + requested_shard_payload_size;
	let prefix_size = if encrypt { ENC_PREFIX_SIZE } else { 0 };
	let nr_data_shards = packet_data_len.div_ceil(requested_shard_payload_size);
	assert!(nr_data_shards != 0);

	let layout = packet_layout(
		nr_data_shards,
		fec_percentage,
		minimum_fec_packets as usize,
		fec_layout.max_blocks(),
	)?;
	if (layout.fec_percentage < fec_percentage || (layout.disable_fec && minimum_fec_packets > 0))
		&& last_fec_warning.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
	{
		if layout.disable_fec {
			tracing::warn!(
				nr_data_shards,
				requested_fec_percentage = fec_percentage,
				minimum_fec_packets,
				"No protected video FEC layout is representable; sending this frame without parity"
			);
		} else {
			tracing::warn!(
				nr_data_shards,
				requested_fec_percentage = fec_percentage,
				effective_fec_percentage = layout.fec_percentage,
				blocks = layout.blocks,
				max_blocks = fec_layout.max_blocks(),
				"Reduced video FEC to fit the negotiated FEC block limit"
			);
		}
		*last_fec_warning = Some(Instant::now());
	}

	let nr_blocks = layout.blocks;
	let nr_data_shards_per_block = layout.data_shards_per_block;
	let requested_fec_percentage = fec_percentage;
	let fec_percentage = layout.fec_percentage;
	let disable_fec = layout.disable_fec;

	let mut plans = [FecBlock::default(); FecBlockLayout::Extended.max_blocks()];
	let blocks = &mut plans[..nr_blocks];
	let mut frame_shards = 0;
	for (index, block) in blocks.iter_mut().enumerate() {
		let data = (nr_data_shards - index * nr_data_shards_per_block).min(nr_data_shards_per_block);
		let (percentage, parity) = if disable_fec {
			(0, 0)
		} else {
			block_fec_parameters(data, fec_percentage, minimum_fec_packets as usize).ok_or(())?
		};
		*block = FecBlock {
			data,
			parity,
			percentage,
		};
		frame_shards += data + parity;
	}

	let mut shard_buf = ShardBuf::from_pool_unzeroed(frame_shards, requested_shard_size, prefix_size, shard_pool);
	let first_sequence = *sequence_number;
	let mut critical_end = 8usize;
	let mut detail_seen = false;
	{
		let mut writer = ShardPayloadWriter::new(
			&mut shard_buf,
			blocks,
			requested_shard_payload_size,
			fec_layout,
			first_sequence,
			frame_number,
			rtp_timestamp,
		);
		if record_mode {
			writer.mark_current_shard_record_start();
		}
		writer.write_slice(&header_bytes);
		writer.write_slice(mapped.header());

		let bitstream = mapped.bitstream();
		let meta = mapped.meta();
		// PyroWave's GPU packer allocates bitstream offsets via `atomicAdd`, so
		// blocks in `meta` order jump non-sequentially across cold GPU-DMA'd
		// `CachedHost` memory, and ~70% of 4K `meta` entries have `num_words == 0`.
		// Keep a sliding cursor `PREFETCH_ACTIVE` non-zero blocks ahead so every
		// active block overlaps its cold cache-line fetches instead of probing a
		// fixed sparse offset that usually lands on an empty entry.
		#[cfg(target_arch = "x86_64")]
		const PREFETCH_ACTIVE: usize = 16;
		#[cfg(target_arch = "x86_64")]
		#[inline(always)]
		fn prefetch_next_active(
			meta: &[crate::session::stream::video::pyrowave::RawBitstreamPacket],
			bitstream: &[u8],
			pf_idx: &mut usize,
		) {
			while *pf_idx < meta.len() {
				let ahead = meta[*pf_idx];
				*pf_idx += 1;
				if ahead.num_words != 0 {
					let ahead_off = ahead.offset_u32 as usize * 4;
					// SAFETY: `MappedPyroWaveFrame` validated every non-zero entry's
					// `[offset*4 .. (offset+num_words)*4]` lies inside `bitstream`.
					unsafe {
						let ptr = bitstream.as_ptr().add(ahead_off);
						std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(ptr.cast());
						if ahead.num_words > 16 {
							std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(ptr.add(64).cast());
						}
						if ahead.num_words > 32 {
							std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(ptr.add(128).cast());
						}
					}
					break;
				}
			}
		}
		if record_mode {
			let mut frame_offset = 8usize;
			#[cfg(target_arch = "x86_64")]
			let mut pf_idx = 0usize;
			#[cfg(target_arch = "x86_64")]
			for _ in 0..PREFETCH_ACTIVE {
				prefetch_next_active(meta, bitstream, &mut pf_idx);
			}
			for pkt in meta {
				if pkt.num_words == 0 {
					continue;
				}
				#[cfg(target_arch = "x86_64")]
				prefetch_next_active(meta, bitstream, &mut pf_idx);
				let start = pkt.offset_u32 as usize * 4;
				let len = pkt.num_words as usize * 4;
				debug_assert!(len >= 8 && start + len <= bitstream.len());
				let block = &bitstream[start..start + len];
				let header_u64 = u64::from_le_bytes(block[0..8].try_into().unwrap());
				let w0 = header_u64 as u32;
				let w1 = (header_u64 >> 32) as u32;
				let rec_bytes = ((w0 >> 16) & 0xfff) as usize * 4;
				if w0 >> 31 != 0 || rec_bytes < 8 || rec_bytes != len {
					return Err(());
				}
				if (w1 >> 8) as usize >= coarse {
					detail_seen = true;
				} else if detail_seen {
					return Err(());
				} else {
					critical_end = frame_offset + rec_bytes;
				}
				if writer.at_shard_boundary() {
					writer.mark_current_shard_record_start();
				}
				writer.write_slice(block);
				frame_offset += len;
			}
		} else if pyrowave_dialect == Some(PyroWaveDialect::NativeWireV1)
			&& let Some(contiguous) = mapped.contiguous_payload()
		{
			// PyroWave's GPU packer (`block_packing.comp`) allocates disjoint
			// word slices from offset 0 via `atomicAdd`. When `max_end == total`,
			// the bitstream prefix already holds every non-zero block back-to-back
			// with no gaps. `PyroWave::Decoder::push_packet` indexes blocks by
			// `BitstreamHeader::block_index` and is order-independent, so
			// `NativeWireV1` copies sequentially into shards without per-block
			// random gathers across cold `CachedHost` memory.
			writer.write_slice(contiguous);
		} else {
			#[cfg(target_arch = "x86_64")]
			let mut pf_idx = 0usize;
			#[cfg(target_arch = "x86_64")]
			for _ in 0..PREFETCH_ACTIVE {
				prefetch_next_active(meta, bitstream, &mut pf_idx);
			}
			for pkt in meta {
				if pkt.num_words == 0 {
					continue;
				}
				#[cfg(target_arch = "x86_64")]
				prefetch_next_active(meta, bitstream, &mut pf_idx);
				let start = pkt.offset_u32 as usize * 4;
				let len = pkt.num_words as usize * 4;
				writer.write_slice(&bitstream[start..start + len]);
			}
		}
		writer.finish();
	}

	if record_mode {
		let critical_packets =
			u16::try_from((VIDEO_FRAME_HEADER_SIZE + critical_end).div_ceil(requested_shard_payload_size))
				.map_err(|_| ())?;
		shard_buf.select_block(0, blocks[0].shard_count());
		shard_buf.shard_mut(0)[PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].copy_from_slice(&critical_packets.to_le_bytes());
	}

	*sequence_number = first_sequence.wrapping_add(frame_shards as u32);
	let total_parity_shards = frame_shards - nr_data_shards;
	Ok(PreparedFrame {
		shard_buf,
		blocks: plans,
		nr_blocks,
		nr_data_shards,
		total_parity_shards,
		frame_number,
		first_sequence,
		encoded_bytes,
		requested_fec_percentage,
		fec_percentage,
		fec_layout,
		encrypt,
	})
}

impl Packetizer {
	pub fn new(encrypt: bool, keys_rx: SessionKeysReceiver) -> Self {
		let mut packetizer = Self {
			pyrowave_dialect: None,
			record_starts: Vec::new(),
			fec_layout: FecBlockLayout::GameStream,
			keys_rx,
			encryption: VideoEncryption::Disabled,
			last_fec_warning: None,
			fec_pool: None,
			shard_pool: Arc::default(),
		};
		if encrypt {
			packetizer.encryption = packetizer.current_encryption();
		}
		packetizer
	}

	/// Compute large FEC blocks on `pool` (see [`fec_thread_pool`]).
	pub(crate) fn with_fec_pool(mut self, pool: Option<Arc<rayon::ThreadPool>>) -> Self {
		self.fec_pool = pool;
		self
	}

	pub fn set_pyrowave_dialect(&mut self, dialect: Option<PyroWaveDialect>) {
		self.pyrowave_dialect = dialect;
	}

	/// Use the block layout the client negotiated. Only PyroWave clients that
	/// echoed the extended layout may receive more than four blocks.
	pub fn set_fec_layout(&mut self, layout: FecBlockLayout) {
		self.fec_layout = layout;
	}

	/// Shared backing buffer pool for preparing shards directly on the encoder thread.
	pub(crate) fn shard_pool(&self) -> ShardBufferPool {
		self.shard_pool.clone()
	}

	/// Complete FEC parity calculation, parity headers, and optional AES-GCM
	/// encryption on a frame prepared by [`prepare_pyrowave_mapped`].
	pub(crate) fn finish_prepared(&mut self, prepared: PreparedFrame) -> Result<ShardBatch, ()> {
		self.maybe_update_cipher();
		if let VideoEncryption::Unavailable { .. } = self.encryption {
			return Err(());
		}
		let expected_encrypt = !matches!(self.encryption, VideoEncryption::Disabled);
		if prepared.encrypt != expected_encrypt {
			return Err(());
		}
		self.finish_shard_buf(
			prepared.shard_buf,
			&prepared.blocks[..prepared.nr_blocks],
			prepared.nr_data_shards,
			prepared.total_parity_shards,
			prepared.frame_number,
			prepared.first_sequence,
			prepared.encoded_bytes,
			prepared.requested_fec_percentage,
			prepared.fec_percentage,
			prepared.fec_layout,
		)
	}

	#[allow(clippy::too_many_arguments)]
	fn finish_shard_buf(
		&mut self,
		mut shard_buf: ShardBuf,
		blocks: &[FecBlock],
		nr_data_shards: usize,
		total_parity_shards: usize,
		frame_number: u32,
		first_sequence: u32,
		encoded_bytes: usize,
		requested_fec_percentage: u8,
		fec_percentage: u8,
		fec_layout: FecBlockLayout,
	) -> Result<ShardBatch, ()> {
		let nr_blocks = blocks.len();
		let last_block_index = nr_blocks - 1;
		let trace_timing = tracing::enabled!(tracing::Level::TRACE);
		let t_fec_compute = trace_timing.then(Instant::now);
		if total_parity_shards > 0 {
			shard_buf.encode_frame_parity(blocks, self.fec_pool.as_deref());
		}
		let total_fec_compute_us = t_fec_compute.map_or(0, |t| t.elapsed().as_micros());

		let mut total_fec_headers_us = 0u128;
		let mut block_start = 0;
		for (block_index, block) in blocks.iter().enumerate() {
			let nr_data_shards = block.data;
			let nr_parity_shards = block.parity;
			let fec_percentage = block.percentage;
			let total_shards = block.shard_count();
			if nr_parity_shards > 0 {
				shard_buf.select_block(block_start, total_shards);
				let t_fec_headers = trace_timing.then(Instant::now);

				// Write headers for parity shards. FEC overwrites the entire shard
				// content, so we patch the fields Moonlight needs afterward.
				for block_shard_index in 0..nr_parity_shards {
					let shard = shard_buf.shard_mut(nr_data_shards + block_shard_index);

					// RTP header.
					shard[0] = 0x90;
					shard[1] = 0; // packet_type
					let index = block_start + nr_data_shards + block_shard_index;
					let sequence = first_sequence.wrapping_add(index as u32);
					shard[2..4].copy_from_slice(&(sequence as u16).to_be_bytes());

					// NvVideoPacket fields that Moonlight needs.
					let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
					nv[4..8].copy_from_slice(&frame_number.to_le_bytes()); // frame_index
					nv[11] = fec_layout.encode(block_index, last_block_index); // multi_fec_blocks
					let fec_info = ((nr_data_shards + block_shard_index) << 12
						| nr_data_shards << 22
						| usize::from(fec_percentage) << 4) as u32;
					nv[12..16].copy_from_slice(&fec_info.to_le_bytes()); // fec_info
				}

				if let Some(t) = t_fec_headers {
					total_fec_headers_us += t.elapsed().as_micros();
				}
			}

			block_start += total_shards;
		}

		// Encrypt every shard in the frame if video encryption is enabled.
		if let VideoEncryption::Enabled {
			cipher,
			nonces,
			generation,
		} = &self.encryption
		{
			let frame_shards = block_start;
			// Reserve counters for the whole frame up front so exhaustion is
			// detected before any IV could repeat or partial work is done.
			let Ok(first_counter) = nonces.video.reserve(frame_shards as u64) else {
				tracing::error!("Video encryption nonce space exhausted; refusing to send further video");
				self.encryption = VideoEncryption::Unavailable {
					generation: *generation,
				};
				return Err(());
			};
			let frame_number_le = frame_number.to_le_bytes();
			let (storage, stride, prefix_size) = shard_buf.raw_parts_mut();
			debug_assert_eq!(prefix_size, ENC_PREFIX_SIZE);
			debug_assert_eq!(storage.len(), frame_shards * stride);
			if frame_shards >= PARALLEL_ENCRYPT_MIN_SHARDS
				&& let Some(pool) = self.fec_pool.as_deref()
				&& pool.current_num_threads() > 1
			{
				let chunk_bytes = PARALLEL_ENCRYPT_CHUNK_SHARDS * stride;
				pool.install(|| {
					storage
						.par_chunks_mut(chunk_bytes)
						.enumerate()
						.try_for_each(|(chunk_idx, chunk)| {
							let base_counter = first_counter + (chunk_idx * PARALLEL_ENCRYPT_CHUNK_SHARDS) as u64;
							for (i, slot) in chunk.chunks_exact_mut(stride).enumerate() {
								encrypt_shard_slot(cipher, base_counter + i as u64, frame_number_le, slot)?;
							}
							Ok::<(), ()>(())
						})
				})?;
			} else {
				for (i, slot) in storage.chunks_exact_mut(stride).enumerate() {
					encrypt_shard_slot(cipher, first_counter + i as u64, frame_number_le, slot)?;
				}
			}
		}

		if trace_timing {
			tracing::trace!(
				"Finished sending frame {frame_number}. Packetize finish breakdown: fec_compute_us={total_fec_compute_us} fec_headers_us={total_fec_headers_us}",
			);
		}

		let mut all_shards = shard_buf.into_batch();
		all_shards.set_buffer_pool(self.shard_pool.clone());
		all_shards.set_frame_metadata(
			frame_number,
			encoded_bytes,
			nr_data_shards,
			total_parity_shards,
			nr_blocks,
		);
		all_shards.set_fec_percentages(requested_fec_percentage, fec_percentage);
		Ok(all_shards)
	}

	fn current_encryption(&self) -> VideoEncryption {
		let keys = self.keys_rx.borrow();
		let material = keys.material();
		// Key bytes were validated at the HTTP boundary; the type guarantees a
		// 16-byte AES-128 key, so cipher construction cannot fail here.
		let unbound = UnboundKey::new(&AES_128_GCM, material.key().as_bytes()).expect("16-byte AES-128 key");
		VideoEncryption::Enabled {
			cipher: Box::new(LessSafeKey::new(unbound)),
			generation: material.generation(),
			nonces: material.nonces().clone(),
		}
	}

	/// Switch to a newly published key. Called eagerly by every `packetize()`.
	fn maybe_update_cipher(&mut self) {
		let current = match &self.encryption {
			VideoEncryption::Disabled => return,
			VideoEncryption::Enabled { generation, .. } | VideoEncryption::Unavailable { generation } => *generation,
		};
		if self.keys_rx.borrow().material().generation() != current {
			self.encryption = self.current_encryption();
			tracing::debug!("Video encryption key updated");
		}
	}

	/// Packetize an encoded frame into a batch of network-ready shards.
	///
	/// Returns a `ShardBatch` containing all data + parity shards packed
	/// contiguously in a single pooled allocation per frame.
	#[allow(clippy::too_many_arguments)]
	pub fn packetize(
		&mut self,
		encoded_data: &[u8],
		frame_type: FrameType,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
	) -> Result<ShardBatch, ()> {
		let fec_layout = self.fec_layout;
		// Eagerly read current encryption key and update cipher if rotated.
		self.maybe_update_cipher();
		if let VideoEncryption::Unavailable { .. } = self.encryption {
			return Err(());
		}

		tracing::trace!(
			"Packetizing frame {}, size={}, type={:?}",
			frame_number,
			encoded_data.len(),
			frame_type
		);

		let requested_shard_payload_size =
			requested_packet_size.checked_sub(NV_VIDEO_PACKET_SIZE).ok_or_else(|| {
				tracing::warn!(
					requested_packet_size,
					"Video packet size is smaller than the transport header"
				)
			})?;
		if requested_shard_payload_size == 0 {
			tracing::warn!(requested_packet_size, "Video packet size leaves no room for a payload");
			return Err(());
		}
		let packet_data_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let last_shard_size = packet_data_len % requested_shard_payload_size;
		let last_shard_size = if last_shard_size == 0 {
			requested_shard_payload_size
		} else {
			last_shard_size
		};

		let video_frame_header = VideoFrameHeader {
			header_type: 0x01,
			frame_processing_latency,
			frame_type: frame_type as u8,
			last_payload_len: last_shard_size as u32,
		};

		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		video_frame_header.serialize(&mut header_bytes);
		let record_mode = self.pyrowave_dialect == Some(PyroWaveDialect::RecordFramed);

		// The total size of a shard (RTP + padding + NvVideoPacket + payload).
		let requested_shard_size = PAYLOAD_OFFSET + requested_shard_payload_size;

		// When encryption is enabled, reserve space for the per-shard prefix.
		let prefix_size = match self.encryption {
			VideoEncryption::Disabled => 0,
			_ => ENC_PREFIX_SIZE,
		};

		let nr_data_shards = packet_data_len.div_ceil(requested_shard_payload_size);
		assert!(nr_data_shards != 0);

		let layout = packet_layout(
			nr_data_shards,
			fec_percentage,
			minimum_fec_packets as usize,
			fec_layout.max_blocks(),
		)?;
		if record_mode {
			self.record_starts.resize(nr_data_shards, false);
			let critical_packets =
				record_boundaries(encoded_data, requested_shard_payload_size, &mut self.record_starts)?;
			header_bytes[6..8].copy_from_slice(&critical_packets.to_le_bytes());
		}
		if (layout.fec_percentage < fec_percentage || (layout.disable_fec && minimum_fec_packets > 0))
			&& self
				.last_fec_warning
				.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
		{
			if layout.disable_fec {
				tracing::warn!(
					nr_data_shards,
					requested_fec_percentage = fec_percentage,
					minimum_fec_packets,
					"No protected video FEC layout is representable; sending this frame without parity"
				);
			} else {
				tracing::warn!(
					nr_data_shards,
					requested_fec_percentage = fec_percentage,
					effective_fec_percentage = layout.fec_percentage,
					blocks = layout.blocks,
					max_blocks = fec_layout.max_blocks(),
					"Reduced video FEC to fit the negotiated FEC block limit"
				);
			}
			self.last_fec_warning = Some(Instant::now());
		}
		let nr_blocks = layout.blocks;
		let nr_data_shards_per_block = layout.data_shards_per_block;
		let requested_fec_percentage = fec_percentage;
		let fec_percentage = layout.fec_percentage;
		let disable_fec = layout.disable_fec;
		let last_block_index = nr_blocks - 1;

		tracing::trace!(
			nr_data_shards_per_block,
			fec_percentage,
			"Selected video FEC block layout"
		);
		tracing::trace!("Sending {nr_blocks} blocks of video data.");

		// Plan all block capacities before allocating; FEC and encryption operate
		// on disjoint views of this single pooled, sender-owned frame buffer.
		let mut plans = [FecBlock::default(); FecBlockLayout::Extended.max_blocks()];
		let blocks = &mut plans[..nr_blocks];
		let mut frame_shards = 0;
		for (index, block) in blocks.iter_mut().enumerate() {
			let data = (nr_data_shards - index * nr_data_shards_per_block).min(nr_data_shards_per_block);
			let (percentage, parity) = if disable_fec {
				(0, 0)
			} else {
				block_fec_parameters(data, fec_percentage, minimum_fec_packets as usize).ok_or(())?
			};
			*block = FecBlock {
				data,
				parity,
				percentage,
			};
			frame_shards += data + parity;
		}
		let trace_timing = tracing::enabled!(tracing::Level::TRACE);
		let allocated = trace_timing.then(Instant::now);
		let mut shard_buf =
			ShardBuf::from_pool_unzeroed(frame_shards, requested_shard_size, prefix_size, &self.shard_pool);
		let mut block_start = 0;

		let total_alloc_us = allocated.map_or(0, |t| t.elapsed().as_micros());
		let t_data_write = trace_timing.then(Instant::now);
		let first_sequence = *sequence_number;
		for (block_index, block) in blocks.iter().enumerate() {
			let start = block_index * nr_data_shards_per_block;
			let nr_data_shards = block.data;
			let end = start + nr_data_shards;
			let fec_percentage = block.percentage;
			shard_buf.select_block(block_start, block.shard_count());

			// Write data shards directly into the flat buffer.
			for (block_shard_index, data_shard_index) in (start..end).enumerate() {
				let payload_start = data_shard_index * requested_shard_payload_size;
				let payload_len = requested_shard_payload_size.min(packet_data_len - payload_start);

				let shard = shard_buf.shard_mut(block_shard_index);
				let sequence = first_sequence.wrapping_add((block_start + block_shard_index) as u32);

				// Write RTP header.
				write_rtp_header(shard, sequence as u16, rtp_timestamp);

				// Zero the 4-byte padding between RTP header and NvVideoPacket.
				shard[RTP_HEADER_SIZE..NV_PACKET_OFFSET].fill(0);

				// Write NvVideoPacket header.
				let mut flags = RtpFlag::ContainsPicData as u8;
				if block_shard_index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if block_shard_index == nr_data_shards - 1 {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					sequence << 8,
					frame_number,
					flags,
					fec_layout.encode(block_index, last_block_index),
					(block_shard_index << 12 | nr_data_shards << 22 | usize::from(fec_percentage) << 4) as u32,
				);

				// This exact record-start metadata is included in plaintext FEC
				// and encryption. Native and conventional shard bytes stay intact.
				if record_mode && self.record_starts[data_shard_index] {
					shard[NV_PACKET_OFFSET + 9] |= 0x80;
				}
				// Copy payload from [header ++ encoded_data].
				copy_header_and_data(
					&mut shard[PAYLOAD_OFFSET..],
					&header_bytes,
					encoded_data,
					payload_start,
					payload_len,
				);

				// Zero trailing slack on undersized final data shard.
				shard[PAYLOAD_OFFSET + payload_len..].fill(0);
			}
			block_start += block.shard_count();
		}
		// Sequence numbers follow wire positions, including the parity slots.
		// Encryption uses a separate, non-wrapping nonce reservation.
		*sequence_number = first_sequence.wrapping_add(frame_shards as u32);
		let total_parity_shards = frame_shards - nr_data_shards;
		if let Some(t) = t_data_write {
			let total_data_write_us = t.elapsed().as_micros();
			tracing::trace!(
				"Packetize prepare breakdown: alloc_us={total_alloc_us} data_write_us={total_data_write_us}",
			);
		}
		self.finish_shard_buf(
			shard_buf,
			blocks,
			nr_data_shards,
			total_parity_shards,
			frame_number,
			first_sequence,
			encoded_data.len(),
			requested_fec_percentage,
			fec_percentage,
			fec_layout,
		)
	}
}

#[derive(Clone, Copy, Default)]
pub(in crate::session::stream::video) struct FecBlock {
	pub(in crate::session::stream::video) data: usize,
	pub(in crate::session::stream::video) parity: usize,
	percentage: u8,
}

impl FecBlock {
	pub(in crate::session::stream::video) fn shard_count(self) -> usize {
		self.data + self.parity
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PacketLayout {
	blocks: usize,
	data_shards_per_block: usize,
	fec_percentage: u8,
	disable_fec: bool,
}

/// Moonlight derives parity as `ceil(data * percentage / 100)`. Keeping this
/// as the single sender-side rule guarantees that the percentage written to
/// `fecInfo` describes exactly the number of emitted parity shards.
fn receiver_parity_shards(nr_data_shards: usize, fec_percentage: u8) -> usize {
	(nr_data_shards * fec_percentage as usize).div_ceil(100)
}

/// Select the smallest wire percentage at or above `requested_percentage`
/// that also satisfies the client minimum. Some parity counts are not
/// representable by Moonlight's integer percentage formula, so parity is
/// always derived from the selected wire percentage rather than vice versa.
fn block_fec_parameters(
	nr_data_shards: usize,
	requested_percentage: u8,
	minimum_parity_shards: usize,
) -> Option<(u8, usize)> {
	let capacity = MAX_SHARDS.checked_sub(nr_data_shards)?;
	if minimum_parity_shards > capacity {
		return None;
	}
	let requested = receiver_parity_shards(nr_data_shards, requested_percentage);
	if requested >= minimum_parity_shards {
		return (requested <= capacity).then_some((requested_percentage, requested));
	}
	// ceil(data * p / 100) >= minimum exactly when data * p > 100 * (minimum - 1).
	// Only divide when the client minimum actually raises the percentage.
	let percentage = u8::try_from(((minimum_parity_shards - 1) * 100).checked_div(nr_data_shards)? + 1).ok()?;
	let parity = receiver_parity_shards(nr_data_shards, percentage);
	(parity <= capacity).then_some((percentage, parity))
}

/// Select a transport layout compatible with the negotiated block limit
/// (GameStream's four, see [`FecBlockLayout`]) and Reed-Solomon's 255-shard
/// limit. If the requested percentage does not fit, protection is reduced one
/// representable percentage point at a time. Only when no protected layout
/// exists is FEC disabled for the frame.
fn packet_layout(
	nr_data_shards: usize,
	requested_fec_percentage: u8,
	minimum_parity_shards: usize,
	max_blocks: usize,
) -> Result<PacketLayout, ()> {
	debug_assert!(nr_data_shards > 0);
	if requested_fec_percentage == 0 && minimum_parity_shards == 0 {
		let blocks = nr_data_shards.div_ceil(MAX_DATA_SHARDS_WITHOUT_FEC);
		if blocks > max_blocks {
			return Err(());
		}
		return Ok(PacketLayout {
			blocks,
			data_shards_per_block: nr_data_shards.div_ceil(blocks),
			fec_percentage: 0,
			disable_fec: true,
		});
	}

	for fec_percentage in (0..=requested_fec_percentage).rev() {
		for blocks in 1..=max_blocks {
			let data_shards_per_block = nr_data_shards.div_ceil(blocks);
			if data_shards_per_block > MAX_SHARDS {
				continue;
			}
			let valid = (0..blocks).all(|block_index| {
				let start = block_index * data_shards_per_block;
				let data = nr_data_shards.saturating_sub(start).min(data_shards_per_block);
				data > 0 && block_fec_parameters(data, fec_percentage, minimum_parity_shards).is_some()
			});
			if valid {
				return Ok(PacketLayout {
					blocks,
					data_shards_per_block,
					fec_percentage,
					disable_fec: fec_percentage == 0 && minimum_parity_shards == 0,
				});
			}
		}
	}

	let blocks = nr_data_shards.div_ceil(MAX_DATA_SHARDS_WITHOUT_FEC);
	if blocks > max_blocks {
		tracing::error!(
			nr_data_shards,
			max_blocks,
			"Encoded frame exceeds the 10-bit shard count of the negotiated FEC blocks"
		);
		return Err(());
	}
	let data_shards_per_block = nr_data_shards.div_ceil(blocks);
	Ok(PacketLayout {
		blocks,
		data_shards_per_block,
		fec_percentage: 0,
		disable_fec: true,
	})
}

#[cfg(test)]
mod tests {
	use aes_gcm::{
		Aes128Gcm, Key,
		aead::{AeadInOut, KeyInit, Nonce},
	};

	#[test]
	fn fec_threads_scale_with_the_host_and_respect_an_explicit_count() {
		use super::fec_threads_for;
		// Automatic: a quarter of the hardware threads, between one and four.
		assert_eq!(fec_threads_for(0, 1), 1);
		assert_eq!(fec_threads_for(0, 4), 1);
		assert_eq!(fec_threads_for(0, 8), 2);
		assert_eq!(fec_threads_for(0, 12), 3);
		assert_eq!(fec_threads_for(0, 16), 4);
		assert_eq!(fec_threads_for(0, 64), 4);
		// Explicit: as configured, but never more than the host has.
		assert_eq!(fec_threads_for(6, 16), 6);
		assert_eq!(fec_threads_for(32, 16), 16);
		assert_eq!(fec_threads_for(2, 0), 1);
	}

	use super::*;
	use crate::session::keys::ActiveKeys;
	use fec_rs::ReedSolomon;

	#[test]
	fn native_wire_v1_uses_the_ordinary_packetizer_byte_for_byte() {
		// Opaque bytes deliberately lack a codec header: the native packetizer
		// must not inspect them, add record metadata, or choose another framing.
		for encrypt in [false, true] {
			for fec in [0, 20] {
				let data: Vec<u8> = (0..32768).map(|i| (i * 131) as u8).collect();
				let mut ordinary = packetizer_with(encrypt);
				let mut native = packetizer_with(encrypt);
				native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
				let a = ordinary
					.packetize(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
					.unwrap();
				let b = native
					.packetize(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
					.unwrap();
				assert_eq!(a.as_bytes(), b.as_bytes());
				let mut records = packetizer();
				records.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
				assert!(
					records
						.packetize(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
						.is_err()
				);
			}
		}
	}

	#[test]
	fn record_flags_follow_packet_boundaries_across_frames() {
		let mut p = packetizer();
		p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
		// The first record starts after both eight-byte headers. Vary the
		// record sizes so some span several packets, including across blocks.
		for words in [4, 13, 8, 5] {
			let mut frame = 0x80000000u32.to_le_bytes().to_vec();
			frame.extend_from_slice(&0u32.to_le_bytes());
			for _ in 0..1100 {
				frame.extend_from_slice(&((words as u32) << 16).to_le_bytes());
				frame.resize(frame.len() + words * 4 - 4, 0);
			}
			let batch = p.packetize(&frame, FrameType::Key, 32, 0, 0, 1, &mut 0, 0, 0).unwrap();
			for (i, shard) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
				let expected = i == 0 || ((i - 1) * 16).is_multiple_of(words * 4);
				assert_eq!(
					shard[NV_PACKET_OFFSET + 9] & 0x80 != 0,
					expected,
					"packet {i}, {words} words"
				);
			}
		}
	}

	#[test]
	fn record_metadata_survives_encryption_and_fec_loss() {
		let mut frame = Vec::new();
		frame.extend_from_slice(&(0x80000000u32 | 127 | (127 << 14)).to_le_bytes());
		frame.extend_from_slice(&32u32.to_le_bytes());
		for block in 0..32u32 {
			frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
			frame.extend_from_slice(&(block << 8).to_le_bytes());
		}
		for encrypt in [false, true] {
			let mut p = packetizer_with(encrypt);
			p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
			let batch = p.packetize(&frame, FrameType::Key, 80, 0, 20, 1, &mut 0, 0, 0).unwrap();
			let prefix = if encrypt { ENC_PREFIX_SIZE } else { 0 };
			let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from([0; 16]));
			let mut plain: Vec<Vec<u8>> = batch
				.as_bytes()
				.chunks_exact(batch.shard_size())
				.map(|shard| {
					let mut data = shard[prefix..].to_vec();
					if encrypt {
						cipher
							.decrypt_inout_detached(
								shard[..12].try_into().unwrap(),
								b"",
								data.as_mut_slice().into(),
								shard[16..32].try_into().unwrap(),
							)
							.unwrap();
					}
					data
				})
				.collect();
			assert_eq!(
				u16::from_le_bytes(plain[0][PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].try_into().unwrap()),
				2
			);
			for data in &plain[..batch.data_shards()] {
				assert_ne!(data[NV_PACKET_OFFSET + 9] & 0x80, 0);
			}
			// Parity headers are patched on wire; reconstruct only the payload
			// region so header patching cannot invalidate the RS equation.
			let original: Vec<Vec<u8>> = plain.iter().map(|s| s[PAYLOAD_OFFSET..].to_vec()).collect();
			let mut missing: Vec<Option<Vec<u8>>> =
				plain.drain(..).map(|s| Some(s[PAYLOAD_OFFSET..].to_vec())).collect();
			missing[0] = None;
			ReedSolomon::new(batch.data_shards(), batch.parity_shards())
				.unwrap()
				.reconstruct(&mut missing)
				.unwrap();
			assert_eq!(missing[0].as_ref().unwrap(), &original[0]);
			let rebuilt: Vec<u8> = missing[..batch.data_shards()]
				.iter()
				.flat_map(|s| s.as_ref().unwrap().iter().copied())
				.collect();
			assert_eq!(&rebuilt[8..8 + frame.len()], &frame);
		}
	}

	#[test]
	fn packets_match_pre_remediation_full_batch_fingerprints() {
		use sha2::{Digest, Sha256};
		for (size, fec, encrypted, expected) in [
			(
				16000,
				0,
				false,
				"24fca8220828eae880c558db63b96e043463b08ce92cd7db43dd3270c0a95efe",
			),
			(
				16000,
				0,
				true,
				"0f31da56ab9b73cbe302117e43787c3599ffd5834af0dfcd9c54110aff2369ce",
			),
			(
				128000,
				20,
				false,
				"d7720a61045e59aab7f95622ab6e00f9a046962d1b18d493e8966d946703a18b",
			),
			(
				128000,
				20,
				true,
				"a1b5e9efc41a2b2021aa45966487c761b7fdd6270cce6ad30b4deac741a17d71",
			),
			(
				512000,
				20,
				false,
				"cb8794f145bc0d74d42037abb7bdf35600bdbc1d9e1cd8b6de05a3e0b68f6a79",
			),
			(
				512000,
				20,
				true,
				"3f3beafce8394363690b2137490156224495c15fe177bbf6180163aded0279c5",
			),
			(
				2000000,
				0,
				false,
				"03d4f811e149c6cd8d6fb89edf00c56dba2ad7c81413d7d05e65bae52c9cb62e",
			),
			(
				2000000,
				0,
				true,
				"42de8946c2120735baf3d3c6abb92cc0fbc77109da77b724e84e53c654844d6b",
			),
		] {
			let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 97) as u8).collect();
			let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
			let mut packetizer = Packetizer::new(encrypted, rx);
			let first = packetizer
				.packetize(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
				.unwrap();
			if encrypted {
				// The recorded baseline fixture is sample 20, after twenty nonce
				// reservations. Skip only counters, never re-encrypt with a reused IV.
				packetizer
					.keys_rx
					.borrow()
					.material()
					.nonces()
					.video
					.reserve(19 * first.shard_count() as u64)
					.unwrap();
			}
			let batch = packetizer
				.packetize(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
				.unwrap();
			assert_eq!(hex::encode(Sha256::digest(batch.as_bytes())), expected);
		}
	}

	/// CPU-only, fixed-content transport baseline. Run alone with --ignored --nocapture.
	#[test]
	#[ignore]
	fn transport_packetizer_measurements() {
		use sha2::{Digest, Sha256};
		for size in [16_000, 128_000, 512_000, 2_000_000] {
			for fec in [0, 20] {
				for encrypted in [false, true] {
					let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 97) as u8).collect();
					let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
					let mut packetizer = Packetizer::new(encrypted, rx);
					for sample in 0..120 {
						measurement_allocator::reset();
						let started = Instant::now();
						let batch = packetizer
							.packetize(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
							.unwrap();
						let ns = started.elapsed().as_nanos();
						let counts = measurement_allocator::counts();
						if sample >= 20 {
							println!(
								"packetizer,{size},{fec},{encrypted},{sample},{ns},{},{},{},{},{},{},{}",
								batch.as_bytes().len(),
								batch.fec_blocks(),
								hex::encode(Sha256::digest(batch.as_bytes())),
								counts[0],
								counts[1],
								counts[2],
								counts[3]
							);
						}
					}
				}
			}
		}
	}

	/// CPU-only cost of packetizing full-budget PyroWave 4K120 frames with
	/// GameStream's and the extended FEC layout, on the stream's FEC pool.
	/// Run alone with `--release --ignored --nocapture`.
	#[test]
	#[ignore]
	fn pyrowave_high_bitrate_packetizer_measurements() {
		let pool = fec_thread_pool(0);
		println!("layout,mbps,encrypted,data_shards,parity_shards,blocks,fec_percent,p50_us,p99_us,max_us,allocations");
		for layout in [FecBlockLayout::GameStream, FecBlockLayout::Extended] {
			for mbps in [500usize, 800, 1000, 1150, 1300, 1500] {
				for encrypted in [false, true] {
					let bytes = mbps * 1_000_000 / (120 * 8);
					let data: Vec<u8> = (0..bytes).map(|i| (i * 31 + i / 97) as u8).collect();
					let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
					let mut packetizer = Packetizer::new(encrypted, rx).with_fec_pool(pool.clone());
					packetizer.set_fec_layout(layout);
					let mut times = Vec::new();
					let mut last = None;
					let mut allocations = 0;
					for sample in 0..140 {
						measurement_allocator::reset();
						let started = Instant::now();
						let batch = packetizer
							.packetize(&data, FrameType::Key, 1392, 0, 20, sample, &mut 0, 0, 0)
							.unwrap();
						let elapsed = started.elapsed().as_micros() as u64;
						if sample >= 20 {
							times.push(elapsed);
							allocations = measurement_allocator::counts()[0];
						}
						last = Some(batch);
					}
					times.sort_unstable();
					let batch = last.unwrap();
					println!(
						"{layout:?},{mbps},{encrypted},{},{},{},{},{},{},{},{allocations}",
						batch.data_shards(),
						batch.parity_shards(),
						batch.fec_blocks(),
						batch.fec_percentage(),
						times[times.len() / 2],
						times[times.len() * 99 / 100],
						times[times.len() - 1],
					);
				}
			}
		}
	}

	/// `(iv, plaintext)` of one decrypted shard.
	type DecryptedShard = ([u8; 12], Vec<u8>);

	/// Decrypt every shard of `batch` with `key`.
	fn decrypt_shards(batch: &ShardBatch, key: &[u8; 16]) -> Result<Vec<DecryptedShard>, ()> {
		let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(*key));
		batch
			.as_bytes()
			.chunks_exact(batch.shard_size())
			.map(|shard| {
				let iv: [u8; 12] = shard[..12].try_into().unwrap();
				let mut data = shard[ENC_PREFIX_SIZE..].to_vec();
				cipher
					.decrypt_inout_detached(
						&Nonce::<Aes128Gcm>::from(iv),
						b"",
						data.as_mut_slice().into(),
						<&aes_gcm::Tag>::try_from(&shard[16..32]).unwrap(),
					)
					.map_err(|_| ())?;
				Ok((iv, data))
			})
			.collect()
	}

	fn frame(byte: u8, len: usize) -> Vec<u8> {
		vec![byte; len]
	}

	#[test]
	fn encrypted_epochs_never_emit_plaintext() {
		let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
		let mut encrypted = Packetizer::new(true, rx.clone());
		let mut plain = Packetizer::new(false, rx);
		let data = frame(0xab, 5000);
		let batch = encrypted
			.packetize(&data, FrameType::Key, 1024, 0, 20, 1, &mut 0, 0, 0)
			.unwrap();
		let reference = plain
			.packetize(&data, FrameType::Key, 1024, 0, 20, 1, &mut 0, 0, 0)
			.unwrap();
		assert_eq!(batch.shard_size(), reference.shard_size() + ENC_PREFIX_SIZE);
		assert_eq!(batch.shard_count(), reference.shard_count());
		assert!(
			!batch.as_bytes().windows(32).any(|window| window == [0xab; 32]),
			"plaintext payload visible in an encrypted epoch"
		);
		let decrypted = decrypt_shards(&batch, &[0x11; 16]).unwrap();
		for ((iv, data), original) in decrypted
			.iter()
			.zip(reference.as_bytes().chunks_exact(reference.shard_size()))
		{
			assert_eq!(data.as_slice(), original);
			assert_eq!(iv[8..], [0, 0, 0, b'V'], "client-compatible IV format");
		}
		assert!(decrypt_shards(&batch, &[0x12; 16]).is_err());
	}

	/// Every IV emitted under a key across packetizer recreation, unchanged
	/// resume, key-ID-only updates, interleaved packetizers and later reuse of
	/// the key is unique, and every shard decrypts with the epoch's key.
	#[test]
	fn key_nonces_are_unique_across_packetizer_lifetimes_and_key_updates() {
		use crate::session::keys::{KeyLedger, RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		use std::collections::HashSet;

		let first = [0x33; 16];
		let second = [0x44; 16];
		let mut ledger = KeyLedger::default();
		let mut publish = |key: [u8; 16], id: u32| {
			ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes(key),
				RemoteInputKeyId::new(id),
			))
		};
		let (tx, rx) = tokio::sync::watch::channel(publish(first, 1));
		let mut seen = HashSet::new();
		let mut record = |batch: ShardBatch, key: [u8; 16]| {
			for (iv, _) in decrypt_shards(&batch, &key).expect("shard encrypted under the epoch key") {
				assert!(seen.insert((key, iv)), "reused (key, nonce)");
			}
		};
		let mut frame_number = 0;
		let mut pack = |packetizer: &mut Packetizer| {
			frame_number += 1;
			packetizer
				.packetize(
					&frame(frame_number as u8, 3000),
					FrameType::Key,
					512,
					1,
					20,
					frame_number,
					&mut 0,
					0,
					0,
				)
				.unwrap()
		};

		// A draining epoch and its replacement interleave under one key.
		let mut retired = Packetizer::new(true, rx.clone());
		let mut current = Packetizer::new(true, rx.clone());
		for _ in 0..3 {
			record(pack(&mut retired), first);
			record(pack(&mut current), first);
		}
		// Unchanged resume republishes the same key.
		tx.send_replace(publish(first, 1));
		record(pack(&mut current), first);
		// Mode/codec change recreates the packetizer.
		let mut recreated = Packetizer::new(true, rx.clone());
		record(pack(&mut recreated), first);
		record(pack(&mut retired), first);
		// Only the client key ID changes.
		tx.send_replace(publish(first, i32::MIN as u32));
		record(pack(&mut recreated), first);
		// Same key ID, different key: the cipher must switch.
		tx.send_replace(publish(second, i32::MIN as u32));
		let batch = pack(&mut recreated);
		assert!(
			decrypt_shards(&batch, &first).is_err(),
			"stale key after same-ID update"
		);
		record(batch, second);
		record(pack(&mut current), second);
		// A later epoch (or session) reusing the first key continues its nonces.
		tx.send_replace(publish(first, 1));
		let mut reused = Packetizer::new(true, rx);
		record(pack(&mut reused), first);
		record(pack(&mut current), first);
		assert!(seen.len() > 100);
	}

	#[test]
	fn nonce_exhaustion_fails_before_reuse_without_emitting_shards() {
		use crate::session::keys::{KeyNonces, VIDEO_NONCE_END};

		let nonces = KeyNonces::for_test(VIDEO_NONCE_END - 10, 0);
		let (tx, rx) = tokio::sync::watch::channel(ActiveKeys::with_nonces([0x66; 16], 1, nonces.clone()));
		let mut packetizer = Packetizer::new(true, rx.clone());
		let batch = packetizer
			.packetize(&frame(1, 16), FrameType::Key, 1024, 0, 0, 1, &mut 0, 0, 0)
			.unwrap();
		let (iv, _) = decrypt_shards(&batch, &[0x66; 16]).unwrap()[0];
		assert_eq!(u64::from_le_bytes(iv[..8].try_into().unwrap()), VIDEO_NONCE_END - 10);

		// Needs more counters than remain: nothing is emitted, nothing wraps.
		let mut sequence = 0;
		assert!(
			packetizer
				.packetize(&frame(2, 20 * 1008), FrameType::Key, 1024, 0, 0, 2, &mut sequence, 0, 0)
				.is_err()
		);
		assert_eq!(nonces.video.high_water(), VIDEO_NONCE_END - 9);
		// The key is retired for this epoch, even for frames that would fit.
		assert!(
			packetizer
				.packetize(&frame(3, 16), FrameType::Key, 1024, 0, 0, 3, &mut 0, 0, 0)
				.is_err()
		);
		// Another packetizer may use the remaining counters, but never past the end.
		let mut other = Packetizer::new(true, rx);
		let batch = other
			.packetize(&frame(4, 8 * 1008), FrameType::Key, 1024, 0, 0, 4, &mut 0, 0, 0)
			.unwrap();
		assert_eq!(batch.shard_count(), 9);
		assert!(
			other
				.packetize(&frame(5, 16), FrameType::Key, 1024, 0, 0, 5, &mut 0, 0, 0)
				.is_err()
		);
		assert_eq!(nonces.video.high_water(), VIDEO_NONCE_END);

		// A newly published key restores service.
		tx.send_replace(ActiveKeys::for_test([0x77; 16], 1));
		let batch = packetizer
			.packetize(&frame(6, 16), FrameType::Key, 1024, 0, 0, 6, &mut 0, 0, 0)
			.unwrap();
		assert!(decrypt_shards(&batch, &[0x77; 16]).is_ok());
	}

	#[test]
	fn ordinary_frames_keep_fec() {
		let layout = packet_layout(400, 20, 0, 4).unwrap();
		assert_eq!(layout.fec_percentage, 20);
		assert!(!layout.disable_fec);
		assert_eq!(layout.blocks, 2);
		assert_eq!(layout.data_shards_per_block, 200);
	}

	#[test]
	fn oversized_frames_reduce_fec_instead_of_disabling_it() {
		let layout = packet_layout(934, 20, 0, 4).unwrap();
		assert_eq!(
			layout,
			PacketLayout {
				blocks: 4,
				data_shards_per_block: 234,
				fec_percentage: 8,
				disable_fec: false,
			}
		);
	}

	#[test]
	fn frames_beyond_the_header_limit_are_rejected() {
		assert!(packet_layout(MAX_DATA_SHARDS_WITHOUT_FEC * 4 + 1, 20, 0, 4).is_err());
	}

	#[test]
	fn extended_layout_keeps_the_requested_fec_beyond_four_blocks() {
		// 1392-byte packets at 120 FPS: data shards per frame at 1.15, 1.3,
		// 1.5 and 2 Gb/s; GameStream's four blocks protect at most 848 at 20%.
		for data_shards in [871, 985, 1136, 1515] {
			let gamestream = packet_layout(data_shards, 20, 0, 4).unwrap();
			assert!(gamestream.fec_percentage < 20 || gamestream.disable_fec);
			let extended = packet_layout(data_shards, 20, 0, FecBlockLayout::Extended.max_blocks()).unwrap();
			assert_eq!(extended.fec_percentage, 20);
			assert!(!extended.disable_fec);
			assert!(extended.blocks > 4 && extended.blocks <= 16);
			assert!(
				extended.data_shards_per_block + receiver_parity_shards(extended.data_shards_per_block, 20)
					<= MAX_SHARDS
			);
		}
		// The largest protected frame: 16 full blocks.
		assert_eq!(packet_layout(16 * 212, 20, 0, 16).unwrap().fec_percentage, 20);
		assert!(packet_layout(16 * 212 + 1, 20, 0, 16).unwrap().fec_percentage < 20);
		// Below five blocks the extended layout is byte-identical to GameStream's.
		for encrypt in [false, true] {
			let data: Vec<u8> = (0..800 * 1376).map(|i| (i * 7 + i / 13) as u8).collect();
			let mut gamestream = packetizer_with(encrypt);
			let mut extended = packetizer_with(encrypt);
			extended.set_fec_layout(FecBlockLayout::Extended);
			// Each test packetizer has its own key, so nonces match too.
			let a = gamestream
				.packetize(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 7, 1)
				.unwrap();
			let b = extended
				.packetize(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 7, 1)
				.unwrap();
			assert_eq!(a.fec_blocks(), 4);
			assert_eq!(a.as_bytes(), b.as_bytes());
		}
	}

	/// Data shards of every block of `batch`, recovered from the wire with
	/// up to `lose` data shards missing per block, reassembled to the frame.
	fn recover_extended_frame(batch: &ShardBatch, lose: impl Fn(usize, usize) -> bool) -> Result<Vec<u8>, ()> {
		let shards: Vec<&[u8]> = batch.as_bytes().chunks_exact(batch.shard_size()).collect();
		let mut frame = Vec::new();
		let mut index = 0;
		let mut block = 0;
		while index < shards.len() {
			let nv = &shards[index][NV_PACKET_OFFSET..];
			let fec_info = u32::from_le_bytes(nv[12..16].try_into().unwrap());
			let data = ((fec_info >> 22) & 0x3ff) as usize;
			let parity = receiver_parity_shards(data, ((fec_info >> 4) & 0xff) as u8);
			let byte = nv[11] as usize;
			assert_eq!((byte >> 4) & 3 | (byte & 3) << 2, block, "block index");
			assert_eq!(
				(byte >> 6) & 3 | ((byte >> 2) & 3) << 2,
				batch.fec_blocks() - 1,
				"last block"
			);
			let mut received: Vec<Option<Vec<u8>>> = shards[index..index + data + parity]
				.iter()
				.enumerate()
				.map(|(i, s)| (!lose(block, i)).then(|| s[PAYLOAD_OFFSET..].to_vec()))
				.collect();
			if parity > 0 {
				ReedSolomon::new(data, parity)
					.unwrap()
					.reconstruct(&mut received)
					.map_err(|_| ())?;
			}
			for shard in &received[..data] {
				frame.extend_from_slice(shard.as_ref().ok_or(())?);
			}
			index += data + parity;
			block += 1;
		}
		assert_eq!(block, batch.fec_blocks());
		Ok(frame)
	}

	#[test]
	fn extended_blocks_recover_random_and_burst_loss_up_to_their_parity() {
		// 1.3 Gb/s at 120 FPS: 985 data shards in five blocks of 197 + 40.
		let data: Vec<u8> = (0..985 * 1376 - 8).map(|i| (i * 131 + i / 7) as u8).collect();
		let mut p = packetizer();
		p.set_fec_layout(FecBlockLayout::Extended);
		let batch = p
			.packetize(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 0, 0)
			.unwrap();
		assert_eq!((batch.fec_blocks(), batch.fec_percentage()), (5, 20));
		assert_eq!(batch.data_shards(), 985);
		assert_eq!(batch.parity_shards(), 5 * 40);
		let check = |frame: Vec<u8>| assert_eq!(&frame[8..8 + data.len()], &data[..]);
		check(recover_extended_frame(&batch, |_, _| false).unwrap());
		// A burst of exactly the parity count in every block.
		check(recover_extended_frame(&batch, |_, i| (50..90).contains(&i)).unwrap());
		// Scattered loss, data and parity alike, up to the parity count.
		check(recover_extended_frame(&batch, |block, i| (i * 7 + block) % 6 == 0 && i < 6 * 40).unwrap());
		// One more than the parity in a single block is unrecoverable.
		assert!(recover_extended_frame(&batch, |block, i| block == 3 && i < 41).is_err());
	}

	/// The client's reassembly test (`tests/pyrowave_extended_fec.c` in
	/// Pyrolight's moonlight-common-c) feeds this exact frame through its
	/// queue, Reed-Solomon recovery and depacketizer. Rewrite the fixture with
	/// `MOONSHINE_UPDATE_FEC_FIXTURE=1` and copy it to the client.
	#[test]
	fn extended_fec_frame_matches_the_client_fixture() {
		// 24-byte packets keep the fixture small: 849 data shards, one more
		// than four 20%-protected blocks hold, so the frame needs five.
		let data: Vec<u8> = (0..849 * 8 - 8).map(|i| (i * 131 + i / 7) as u8).collect();
		let mut p = packetizer();
		p.set_fec_layout(FecBlockLayout::Extended);
		let batch = p
			.packetize(&data, FrameType::Key, 24, 0, 20, 1, &mut 0, 9000, 3)
			.unwrap();
		assert_eq!((batch.fec_blocks(), batch.fec_percentage()), (5, 20));
		let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol/pyrowave-extended-fec.bin");
		if std::env::var_os("MOONSHINE_UPDATE_FEC_FIXTURE").is_some() {
			std::fs::write(&path, batch.as_bytes()).unwrap();
		}
		assert_eq!(std::fs::read(&path).unwrap(), batch.as_bytes());
		assert_eq!(
			&recover_extended_frame(&batch, |_, i| i % 7 == 1).unwrap()[8..8 + data.len()],
			&data[..]
		);
	}

	#[test]
	fn zero_percentage_and_zero_minimum_disable_fec() {
		let layout = packet_layout(100, 0, 0, 4).unwrap();
		assert!(layout.disable_fec);
		assert_eq!(layout.fec_percentage, 0);
	}

	fn packetizer() -> Packetizer {
		packetizer_with(false)
	}

	fn packetizer_with(encrypt: bool) -> Packetizer {
		let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0; 16], 0));
		Packetizer::new(encrypt, rx)
	}

	#[test]
	fn packet_sequence_wraps_on_both_data_and_parity() {
		for start in [u32::MAX, u32::MAX - 1] {
			let mut sequence = start;
			let batch = packetizer()
				.packetize(&[0x55; 16], FrameType::Key, 1392, 0, 20, 1, &mut sequence, 0, 0)
				.unwrap();
			assert_eq!((batch.data_shards(), batch.parity_shards()), (1, 1));
			assert_eq!(sequence, start.wrapping_add(2));
			for (i, shard) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
				assert_eq!(
					u16::from_be_bytes([shard[2], shard[3]]),
					start.wrapping_add(i as u32) as u16
				);
			}
		}
	}

	#[test]
	fn emitted_metadata_reconstructs_the_actual_parity_count() {
		for percentage in [5, 10, 20, 25] {
			let mut packetizer = packetizer();
			let mut sequence = 0;
			let batch = packetizer
				.packetize(
					&vec![0x55; 992],
					FrameType::Key,
					116,
					0,
					percentage,
					1,
					&mut sequence,
					0,
					0,
				)
				.unwrap();
			let first = &batch.as_bytes()[..batch.shard_size()];
			let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
			let data = ((fec_info >> 22) & 0x3ff) as usize;
			let wire_percentage = ((fec_info >> 4) & 0xff) as u8;
			let parity = batch.shard_count() - data;
			assert_eq!(batch.frame_number(), 1);
			assert_eq!(batch.encoded_size(), 992);
			assert_eq!(batch.data_shards(), data);
			assert_eq!(batch.parity_shards(), parity);
			assert_eq!(batch.fec_blocks(), 1);
			assert_eq!(wire_percentage, percentage);
			assert_eq!(parity, receiver_parity_shards(data, wire_percentage));
		}
	}

	#[test]
	fn minimum_parity_metadata_is_receiver_symmetric_for_a_tiny_frame() {
		let mut packetizer = packetizer();
		let mut sequence = 0;
		let batch = packetizer
			.packetize(&[0x55; 16], FrameType::Key, 116, 2, 20, 1, &mut sequence, 0, 0)
			.unwrap();
		let first = &batch.as_bytes()[..batch.shard_size()];
		let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
		let data = ((fec_info >> 22) & 0x3ff) as usize;
		let wire_percentage = ((fec_info >> 4) & 0xff) as u8;
		assert_eq!(data, 1);
		assert_eq!(batch.shard_count(), 3);
		assert_eq!(receiver_parity_shards(data, wire_percentage), 2);
	}

	#[test]
	fn no_fec_packetization_is_continuous_across_gso_chunk_boundaries() {
		for data_shards in [46 * 6, 46 * 7, 46 * 7 + 1, 46 * 8 - 7, 46 * 8] {
			let encoded_size = data_shards * 1376 - VIDEO_FRAME_HEADER_SIZE;
			let mut packetizer = packetizer();
			let mut sequence = 0;
			let batch = packetizer
				.packetize(
					&vec![0x55; encoded_size],
					FrameType::Key,
					1392,
					0,
					0,
					1,
					&mut sequence,
					0,
					0,
				)
				.unwrap();
			assert_eq!(batch.shard_size(), 1408);
			assert_eq!(batch.data_shards(), data_shards);
			assert_eq!(batch.parity_shards(), 0);
			assert_eq!(batch.shard_count(), data_shards);
		}
	}

	#[test]
	fn reed_solomon_recovers_up_to_parity_count_including_bursts() {
		let data_shards = 50;
		let parity_shards = receiver_parity_shards(data_shards, 20);
		let encoder = ReedSolomon::new(data_shards, parity_shards).unwrap();
		let mut shards: Vec<Vec<u8>> = (0..data_shards + parity_shards)
			.map(|index| {
				if index < data_shards {
					(0..128).map(|byte| (index ^ byte) as u8).collect()
				} else {
					vec![0; 128]
				}
			})
			.collect();
		encoder.encode(&mut shards).unwrap();
		let original = shards.clone();

		let mut recoverable: Vec<Option<Vec<u8>>> = shards.iter().cloned().map(Some).collect();
		for shard in &mut recoverable[7..7 + parity_shards] {
			*shard = None;
		}
		encoder.reconstruct(&mut recoverable).unwrap();
		for index in 0..data_shards {
			assert_eq!(recoverable[index].as_ref().unwrap(), &original[index]);
		}

		let mut unrecoverable: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
		for shard in &mut unrecoverable[7..7 + parity_shards + 1] {
			*shard = None;
		}
		assert!(encoder.reconstruct(&mut unrecoverable).is_err());
	}

	#[test]
	fn client_minimum_uses_a_receiver_representable_percentage() {
		for data in 1..=255 {
			for requested in [0, 1, 5, 10, 20, 25, 100, 254, 255] {
				for minimum in [0, 1, 2, 3, 10, 100, MAX_SHARDS - data, usize::MAX] {
					let expected = (requested..=u8::MAX)
						.map(|p| (p, receiver_parity_shards(data, p)))
						.find(|&(_, parity)| parity >= minimum && data + parity <= MAX_SHARDS);
					assert_eq!(
						block_fec_parameters(data, requested, minimum),
						expected,
						"data={data}, requested={requested}, minimum={minimum}"
					);
				}
			}
		}
	}

	#[test]
	fn four_block_boundary_degrades_smoothly() {
		let before = packet_layout(848, 20, 0, 4).unwrap();
		let after = packet_layout(849, 20, 0, 4).unwrap();
		assert_eq!(before.blocks, 4);
		assert_eq!(before.fec_percentage, 20);
		assert_eq!(after.blocks, 4);
		assert!(after.fec_percentage > 0);
		assert!(after.fec_percentage <= 20);
	}

	#[test]
	fn small_protected_frames_reuse_storage_without_allocating() {
		let mut packetizer = packetizer_with(false).with_fec_pool(fec_thread_pool(2));
		let data = vec![0x3a; 16_000];
		drop(
			packetizer
				.packetize(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 9, 1)
				.unwrap(),
		);
		measurement_allocator::reset();
		let batch = packetizer
			.packetize(&data, FrameType::Key, 1392, 0, 20, 2, &mut 0, 9, 1)
			.unwrap();
		let allocations = measurement_allocator::counts()[0];
		assert!(batch.parity_shards() > 0);
		assert_eq!(allocations, 0);
	}

	#[test]
	fn unzeroed_pooled_buffers_match_fresh_zeroed_output() {
		let data: Vec<u8> = (0..220_000).map(|i| ((i * 13) ^ (i >> 5)) as u8).collect();
		for encrypt in [false, true] {
			for fec_percent in [0u8, 20u8] {
				let mut fresh = packetizer_with(encrypt);
				let mut dirty = packetizer_with(encrypt);
				// Pre-seed the reused pool with non-zero bytes larger than the frame.
				dirty.shard_pool.lock().unwrap().push(vec![0xaa; 512 * 1024]);

				let mut seq_fresh = 100;
				let mut seq_dirty = 100;
				let expected = fresh
					.packetize(
						&data,
						if fec_percent > 0 {
							FrameType::Key
						} else {
							FrameType::Predicted
						},
						1392,
						0,
						fec_percent,
						42,
						&mut seq_fresh,
						90,
						1,
					)
					.unwrap();
				let actual = dirty
					.packetize(
						&data,
						if fec_percent > 0 {
							FrameType::Key
						} else {
							FrameType::Predicted
						},
						1392,
						0,
						fec_percent,
						42,
						&mut seq_dirty,
						90,
						1,
					)
					.unwrap();
				assert_eq!(seq_fresh, seq_dirty);
				if !encrypt {
					assert_eq!(actual.as_bytes(), expected.as_bytes());
				} else {
					// Every shard decrypts, and to the bytes a zeroed buffer gives:
					// no stale pool byte reaches the wire under encryption either.
					let fresh_plain = decrypt_shards(&expected, &[0; 16]).unwrap();
					let dirty_plain = decrypt_shards(&actual, &[0; 16]).unwrap();
					assert_eq!(fresh_plain.len(), dirty_plain.len());
					for ((_, fresh), (_, dirty)) in fresh_plain.iter().zip(&dirty_plain) {
						assert_eq!(fresh, dirty);
					}
				}
			}
		}
	}

	#[test]
	fn unzeroed_pooled_buffers_match_fresh_output_for_records() {
		// A record frame (Nightjar's dialect) with undersized final shards.
		let mut frame = Vec::new();
		frame.extend_from_slice(&(0x80000000u32 | 127 | (127 << 14)).to_le_bytes());
		frame.extend_from_slice(&32u32.to_le_bytes());
		for block in 0..32u32 {
			frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
			frame.extend_from_slice(&(block << 8).to_le_bytes());
		}
		for encrypt in [false, true] {
			for fec in [0u8, 20] {
				let mut fresh = packetizer_with(encrypt);
				let mut dirty = packetizer_with(encrypt);
				for p in [&mut fresh, &mut dirty] {
					p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
				}
				dirty.shard_pool.lock().unwrap().push(vec![0xaa; 64 * 1024]);
				let expected = fresh
					.packetize(&frame, FrameType::Key, 80, 0, fec, 1, &mut 0, 0, 0)
					.unwrap();
				let actual = dirty
					.packetize(&frame, FrameType::Key, 80, 0, fec, 1, &mut 0, 0, 0)
					.unwrap();
				if encrypt {
					let fresh_plain = decrypt_shards(&expected, &[0; 16]).unwrap();
					let dirty_plain = decrypt_shards(&actual, &[0; 16]).unwrap();
					assert_eq!(
						fresh_plain.iter().map(|(_, plain)| plain).collect::<Vec<_>>(),
						dirty_plain.iter().map(|(_, plain)| plain).collect::<Vec<_>>()
					);
				} else {
					assert_eq!(actual.as_bytes(), expected.as_bytes());
				}
			}
		}
	}

	#[test]
	fn prepare_pyrowave_mapped_matches_packetize_byte_for_byte() {
		use crate::session::stream::video::format::ChromaFormat;
		use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};
		use std::time::Duration;

		// Build a realistic scattered raw bitstream with varying block sizes and empty holes.
		let mut bitstream = Vec::new();
		let mut meta = Vec::new();
		let mut word_cursor = 4u32; // non-zero starting offset
		bitstream.resize(word_cursor as usize * 4, 0xaa);
		let block_word_counts = [
			0u32, 4, 17, 0, 9, 64, 3, 250, 0, 12, 81, 45, 0, 33, 199, 7, 16, 400, 2, 111,
		];
		for (i, &words) in block_word_counts.iter().enumerate() {
			if words == 0 {
				meta.push(RawBitstreamPacket {
					offset_u32: word_cursor,
					num_words: 0,
				});
				continue;
			}
			// Add a gap between blocks in the mapped buffer to ensure non-contiguous reads work.
			let gap_words = (i as u32 % 5) + 1;
			word_cursor += gap_words;
			bitstream.resize(word_cursor as usize * 4, 0x55);
			let offset_u32 = word_cursor;
			let w0: u32 = ((i as u32 * 0x1337) & 0xffff) | ((words & 0xfff) << 16) | (3u32 << 28);
			let w1: u32 = ((i as u32) & 0xff) | ((i as u32) << 8);
			bitstream.extend_from_slice(&w0.to_le_bytes());
			bitstream.extend_from_slice(&w1.to_le_bytes());
			for w in 2..words {
				let val = (i as u32).wrapping_mul(2654435761).wrapping_add(w);
				bitstream.extend_from_slice(&val.to_le_bytes());
			}
			word_cursor += words;
			meta.push(RawBitstreamPacket {
				offset_u32,
				num_words: words,
			});
		}

		let mapped = MappedPyroWaveFrame::from_raw(
			3840,
			2160,
			ChromaFormat::Yuv420,
			true,
			false,
			&meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		let flat = mapped.to_vec();

		for dialect in [
			None,
			Some(PyroWaveDialect::NativeWireV1),
			Some(PyroWaveDialect::RecordFramed),
		] {
			for encrypt in [false, true] {
				for (packet_size, fec, layout) in [
					(32, 0, FecBlockLayout::GameStream),
					(80, 20, FecBlockLayout::GameStream),
					(1392, 1, FecBlockLayout::GameStream),
					(1392, 20, FecBlockLayout::Extended),
				] {
					let mut ref_p = packetizer_with(encrypt);
					ref_p.set_pyrowave_dialect(dialect);
					ref_p.set_fec_layout(layout);
					let mut ref_seq = u32::MAX - 5;
					let expected = ref_p
						.packetize(&flat, FrameType::Key, packet_size, 0, fec, 77, &mut ref_seq, 9000, 12)
						.unwrap();

					let mut mapped_p = packetizer_with(encrypt);
					mapped_p.set_pyrowave_dialect(dialect);
					mapped_p.set_fec_layout(layout);
					let pool = mapped_p.shard_pool();
					let mut mapped_seq = u32::MAX - 5;
					let mut warn = None;
					let prepared = prepare_pyrowave_mapped(
						&mapped,
						&pool,
						dialect,
						layout,
						encrypt,
						FrameType::Key,
						packet_size,
						0,
						fec,
						77,
						&mut mapped_seq,
						9000,
						12,
						&mut warn,
					)
					.unwrap();
					let actual = mapped_p.finish_prepared(prepared).unwrap();

					assert_eq!(
						mapped_seq, ref_seq,
						"{dialect:?} encrypt={encrypt} pkt={packet_size} fec={fec}"
					);
					assert_eq!(
						actual.as_bytes(),
						expected.as_bytes(),
						"{dialect:?} encrypt={encrypt} pkt={packet_size} fec={fec}"
					);
					assert_eq!(actual.shard_size(), expected.shard_size());
					assert_eq!(actual.data_shards(), expected.data_shards());
					assert_eq!(actual.parity_shards(), expected.parity_shards());
					assert_eq!(actual.fec_blocks(), expected.fec_blocks());
					assert_eq!(actual.fec_percentage(), expected.fec_percentage());
				}
			}
		}

		// Also verify a blank frame (0 non-zero blocks) and an exact-multiple payload boundary.
		let blank_meta = [RawBitstreamPacket {
			offset_u32: 0,
			num_words: 0,
		}];
		let blank_mapped = MappedPyroWaveFrame::from_raw(
			1920,
			1080,
			ChromaFormat::Yuv420,
			false,
			false,
			&blank_meta,
			&[0u8; 8],
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		let blank_flat = blank_mapped.to_vec();
		for dialect in [Some(PyroWaveDialect::NativeWireV1), Some(PyroWaveDialect::RecordFramed)] {
			let mut ref_p = packetizer_with(false);
			ref_p.set_pyrowave_dialect(dialect);
			let mut ref_seq = 0;
			let expected = ref_p
				.packetize(&blank_flat, FrameType::Key, 32, 0, 20, 1, &mut ref_seq, 0, 0)
				.unwrap();

			let mut mapped_p = packetizer_with(false);
			mapped_p.set_pyrowave_dialect(dialect);
			let pool = mapped_p.shard_pool();
			let mut mapped_seq = 0;
			let mut warn = None;
			let prepared = prepare_pyrowave_mapped(
				&blank_mapped,
				&pool,
				dialect,
				FecBlockLayout::GameStream,
				false,
				FrameType::Key,
				32,
				0,
				20,
				1,
				&mut mapped_seq,
				0,
				0,
				&mut warn,
			)
			.unwrap();
			let actual = mapped_p.finish_prepared(prepared).unwrap();
			assert_eq!(mapped_seq, ref_seq);
			assert_eq!(actual.as_bytes(), expected.as_bytes());
		}
	}

	#[test]
	fn prepare_pyrowave_mapped_native_wire_v1_uses_contiguous_gpu_payload() {
		use crate::session::stream::video::format::ChromaFormat;
		use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};
		use std::time::Duration;

		// Lay out non-zero blocks back-to-back from offset 0 in shuffled GPU
		// allocation order (so `bitstream[..total]` != `mapped.to_vec()`), plus
		// trailing unused buffer capacity.
		let block_word_counts = [
			4u32, 0, 17, 9, 0, 64, 3, 250, 12, 81, 0, 45, 33, 199, 7, 16, 400, 2, 111,
		];
		let alloc_order: Vec<usize> = (0..block_word_counts.len())
			.filter(|&i| block_word_counts[i] != 0)
			.rev()
			.collect();
		let mut offsets = vec![0u32; block_word_counts.len()];
		let mut bitstream = Vec::new();
		let mut word_cursor = 0u32;
		for block_idx in alloc_order {
			let words = block_word_counts[block_idx];
			offsets[block_idx] = word_cursor;
			let w0: u32 = ((block_idx as u32 * 0x1337) & 0xffff) | ((words & 0xfff) << 16) | (4u32 << 28);
			let w1: u32 = ((block_idx as u32) & 0xff) | ((block_idx as u32) << 8);
			bitstream.extend_from_slice(&w0.to_le_bytes());
			bitstream.extend_from_slice(&w1.to_le_bytes());
			for w in 2..words {
				let val = (block_idx as u32).wrapping_mul(2654435761).wrapping_add(w);
				bitstream.extend_from_slice(&val.to_le_bytes());
			}
			word_cursor += words;
		}
		let payload_bytes = word_cursor as usize * 4;
		bitstream.resize(payload_bytes + 512, 0xcc);

		let meta: Vec<RawBitstreamPacket> = block_word_counts
			.iter()
			.enumerate()
			.map(|(i, &words)| RawBitstreamPacket {
				offset_u32: offsets[i],
				num_words: words,
			})
			.collect();

		let mapped = MappedPyroWaveFrame::from_gpu_raw(
			3840,
			2160,
			ChromaFormat::Yuv420,
			true,
			false,
			&meta,
			&bitstream,
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(mapped.contiguous_payload(), Some(&bitstream[..payload_bytes]));

		let mut contiguous_frame = Vec::with_capacity(8 + payload_bytes);
		contiguous_frame.extend_from_slice(mapped.header());
		contiguous_frame.extend_from_slice(&bitstream[..payload_bytes]);
		let meta_ordered_frame = mapped.to_vec();
		assert_ne!(contiguous_frame, meta_ordered_frame);

		for encrypt in [false, true] {
			for (packet_size, fec, layout) in [
				(32, 0, FecBlockLayout::GameStream),
				(80, 20, FecBlockLayout::GameStream),
				(1392, 1, FecBlockLayout::GameStream),
				(1392, 20, FecBlockLayout::Extended),
			] {
				// NativeWireV1 copies the contiguous GPU payload directly.
				let mut ref_native = packetizer_with(encrypt);
				ref_native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
				ref_native.set_fec_layout(layout);
				let mut ref_seq = 100;
				let expected_native = ref_native
					.packetize(
						&contiguous_frame,
						FrameType::Key,
						packet_size,
						0,
						fec,
						42,
						&mut ref_seq,
						9000,
						7,
					)
					.unwrap();

				let mut mapped_native = packetizer_with(encrypt);
				mapped_native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
				mapped_native.set_fec_layout(layout);
				let pool = mapped_native.shard_pool();
				let mut mapped_seq = 100;
				let mut warn = None;
				let prepared = prepare_pyrowave_mapped(
					&mapped,
					&pool,
					Some(PyroWaveDialect::NativeWireV1),
					layout,
					encrypt,
					FrameType::Key,
					packet_size,
					0,
					fec,
					42,
					&mut mapped_seq,
					9000,
					7,
					&mut warn,
				)
				.unwrap();
				let actual_native = mapped_native.finish_prepared(prepared).unwrap();
				assert_eq!(mapped_seq, ref_seq);
				assert_eq!(actual_native.as_bytes(), expected_native.as_bytes());

				// RecordFramed keeps meta order and record-start flags even on contiguous GPU frames.
				let mut ref_record = packetizer_with(encrypt);
				ref_record.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
				ref_record.set_fec_layout(layout);
				let mut ref_rec_seq = 100;
				let expected_record = ref_record
					.packetize(
						&meta_ordered_frame,
						FrameType::Key,
						packet_size,
						0,
						fec,
						42,
						&mut ref_rec_seq,
						9000,
						7,
					)
					.unwrap();

				let mut mapped_record = packetizer_with(encrypt);
				mapped_record.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
				mapped_record.set_fec_layout(layout);
				let rec_pool = mapped_record.shard_pool();
				let mut mapped_rec_seq = 100;
				let mut rec_warn = None;
				let rec_prepared = prepare_pyrowave_mapped(
					&mapped,
					&rec_pool,
					Some(PyroWaveDialect::RecordFramed),
					layout,
					encrypt,
					FrameType::Key,
					packet_size,
					0,
					fec,
					42,
					&mut mapped_rec_seq,
					9000,
					7,
					&mut rec_warn,
				)
				.unwrap();
				let actual_record = mapped_record.finish_prepared(rec_prepared).unwrap();
				assert_eq!(mapped_rec_seq, ref_rec_seq);
				assert_eq!(actual_record.as_bytes(), expected_record.as_bytes());
			}
		}

		// Verify blank GPU frame with exact shard-multiple payload size (16 + 8 = 24 bytes).
		let blank_meta = [RawBitstreamPacket {
			offset_u32: 0,
			num_words: 0,
		}];
		let blank_mapped = MappedPyroWaveFrame::from_gpu_raw(
			1920,
			1080,
			ChromaFormat::Yuv420,
			false,
			false,
			&blank_meta,
			&[0u8; 8],
			Duration::ZERO,
			Duration::ZERO,
			Duration::ZERO,
		)
		.unwrap();
		assert_eq!(blank_mapped.contiguous_payload(), Some(&[][..]));
		let blank_flat = blank_mapped.to_vec();
		for packet_size in [32usize, 40, 1392] {
			let mut ref_p = packetizer_with(false);
			ref_p.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
			let mut ref_seq = 0;
			let expected = ref_p
				.packetize(&blank_flat, FrameType::Key, packet_size, 0, 20, 1, &mut ref_seq, 0, 0)
				.unwrap();
			let mut mapped_p = packetizer_with(false);
			mapped_p.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
			let pool = mapped_p.shard_pool();
			let mut mapped_seq = 0;
			let mut warn = None;
			let prepared = prepare_pyrowave_mapped(
				&blank_mapped,
				&pool,
				Some(PyroWaveDialect::NativeWireV1),
				FecBlockLayout::GameStream,
				false,
				FrameType::Key,
				packet_size,
				0,
				20,
				1,
				&mut mapped_seq,
				0,
				0,
				&mut warn,
			)
			.unwrap();
			let actual = mapped_p.finish_prepared(prepared).unwrap();
			assert_eq!(mapped_seq, ref_seq);
			assert_eq!(actual.as_bytes(), expected.as_bytes());
		}
	}
}

#[cfg(test)]
mod measurement_allocator {
	use std::alloc::{GlobalAlloc, Layout, System};
	use std::cell::Cell;
	thread_local! {
		static COUNTS: Cell<[usize; 4]> = const { Cell::new([0; 4]) };
	}
	pub struct MeasuredAllocator;
	fn record(index: usize, bytes: usize) {
		COUNTS.with(|counts| {
			let mut c = counts.get();
			c[index] += bytes;
			counts.set(c);
		});
	}
	// Delegates unchanged to System; thread-local counters require no allocation.
	unsafe impl GlobalAlloc for MeasuredAllocator {
		unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
			record(0, 1);
			record(1, layout.size());
			unsafe { System.alloc(layout) }
		}
		unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
			record(0, 1);
			record(1, layout.size());
			unsafe { System.alloc_zeroed(layout) }
		}
		unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
			unsafe { System.dealloc(ptr, layout) }
		}
		unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
			record(0, 1);
			record(1, size);
			record(2, layout.size());
			unsafe { System.realloc(ptr, layout, size) }
		}
	}
	#[global_allocator]
	static ALLOCATOR: MeasuredAllocator = MeasuredAllocator;
	pub fn reset() {
		COUNTS.with(|c| c.set([0; 4]));
	}
	pub fn counts() -> [usize; 4] {
		COUNTS.with(Cell::get)
	}
}
