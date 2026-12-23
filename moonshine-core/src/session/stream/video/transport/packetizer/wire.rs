//! The wire format of one video shard: RTP, the GameStream NV packet header and
//! the video frame header.

use super::plan::FecBlock;

pub(super) const NV_VIDEO_PACKET_SIZE: usize = 16;
pub(super) const RTP_HEADER_SIZE: usize = 12;
pub(super) const PADDING_SIZE: usize = 4;
/// Byte offset where the NvVideoPacket starts within a shard.
pub(super) const NV_PACKET_OFFSET: usize = RTP_HEADER_SIZE + PADDING_SIZE;
/// Byte offset where the payload starts within a shard.
pub(super) const PAYLOAD_OFFSET: usize = NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE;

/// Size of the per-shard encryption prefix: iv(12) + frameNumber(4) + tag(16).
pub(in crate::session::stream::video) const ENC_PREFIX_SIZE: usize = 12 + 4 + 16;

#[repr(u8)]
pub(super) enum RtpFlag {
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

/// Bytes of the header before a frame's encoded data.
pub(super) const VIDEO_FRAME_HEADER_SIZE: usize = 8;

/// Bytes of the capture time after the video frame header, for a client that
/// negotiated `captureTiming`.
pub(super) const CAPTURE_TIME_SIZE: usize = 8;

/// Smallest negotiable `packetSize`: the NV packet header plus the video
/// frame header, so a frame's first shard carries its complete frame header.
pub(crate) const MIN_VIDEO_PACKET_SIZE: usize = NV_VIDEO_PACKET_SIZE + VIDEO_FRAME_HEADER_SIZE;

/// [`MIN_VIDEO_PACKET_SIZE`] with a capture time in the first shard.
pub(crate) const MIN_TIMED_VIDEO_PACKET_SIZE: usize = MIN_VIDEO_PACKET_SIZE + CAPTURE_TIME_SIZE;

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

/// What precedes a frame's encoded data: the video frame header and, when
/// negotiated, the capture time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameHeader {
	bytes: [u8; VIDEO_FRAME_HEADER_SIZE + CAPTURE_TIME_SIZE],
	len: usize,
}

impl FrameHeader {
	/// Bytes of a header with or without a capture time.
	pub(super) const fn size(capture_time: Option<u64>) -> usize {
		match capture_time {
			Some(_) => VIDEO_FRAME_HEADER_SIZE + CAPTURE_TIME_SIZE,
			None => VIDEO_FRAME_HEADER_SIZE,
		}
	}

	/// `last_payload_len` is the payload of the last data shard, and the
	/// latency is in units of 100 µs.
	pub(super) fn new(
		frame_type: FrameType,
		processing_latency: u16,
		capture_time: Option<u64>,
		last_payload_len: u32,
	) -> Self {
		let mut bytes = [0; VIDEO_FRAME_HEADER_SIZE + CAPTURE_TIME_SIZE];
		bytes[0] = 0x01;
		bytes[1..3].copy_from_slice(&processing_latency.to_le_bytes());
		bytes[3] = frame_type as u8;
		bytes[4..8].copy_from_slice(&last_payload_len.to_le_bytes());
		bytes[8..].copy_from_slice(&capture_time.unwrap_or(0).to_le_bytes());
		Self {
			bytes,
			len: Self::size(capture_time),
		}
	}

	pub(super) fn as_bytes(&self) -> &[u8] {
		&self.bytes[..self.len]
	}
}

/// GameStream has two bits each for the current (bits 4–5) and last (bits 6–7)
/// FEC block index of `NV_VIDEO_PACKET::multiFecBlocks`, so a frame spans at
/// most four Reed-Solomon blocks of 255 shards.
pub(crate) const MAX_FEC_BLOCKS: usize = 4;

/// The `multiFecBlocks` byte of a shard in block `block` of `last + 1`.
pub(super) const fn multi_fec_blocks(block: usize, last: usize) -> u8 {
	debug_assert!(block <= last && last < MAX_FEC_BLOCKS);
	(((block & 3) << 4) | ((last & 3) << 6)) as u8
}

/// The data-shard count and parity percentage of a `fecInfo` word; the shard's
/// index within its block belongs at bit 12.
pub(super) fn fec_info_base(block: FecBlock) -> u32 {
	((block.data << 22) | (usize::from(block.percentage) << 4)) as u32
}

/// Write an RTP header directly into a byte slice at offset 0.
pub(super) fn write_rtp_header(buf: &mut [u8], sequence_number: u16, timestamp: u32) {
	buf[0] = 0x90;
	buf[1] = 0; // packet_type
	buf[2..4].copy_from_slice(&sequence_number.to_be_bytes());
	buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
	buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // ssrc
}

/// In `extra_flags`: the client confirms the frame once it decoded it (Sunshine's
/// long-term reference flag; control message `0x0350`).
pub(super) const EXTRA_FLAG_ACKNOWLEDGE: u8 = 1;

/// Write an NvVideoPacket directly into a byte slice.
pub(super) fn write_nv_video_packet(
	buf: &mut [u8],
	stream_packet_index: u32,
	frame_index: u32,
	flags: u8,
	extra_flags: u8,
	multi_fec_blocks: u8,
	fec_info: u32,
) {
	buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
	buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
	buf[8] = flags;
	buf[9] = extra_flags;
	buf[10] = 0x10; // multi_fec_flags
	buf[11] = multi_fec_blocks;
	buf[12..16].copy_from_slice(&fec_info.to_le_bytes());
}
