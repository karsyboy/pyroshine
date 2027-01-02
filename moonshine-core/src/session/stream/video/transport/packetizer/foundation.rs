//! Writes one Foundation PYRF packet per GameStream RTP datagram.

use super::PacketizeError;
use super::plan::{FrameInfo, MAX_DATA_SHARDS_WITHOUT_FEC};
use super::wire::{
	ENC_PREFIX_SIZE, MAX_FEC_BLOCKS, NV_PACKET_OFFSET, NV_VIDEO_PACKET_SIZE, PAYLOAD_OFFSET, RtpFlag, multi_fec_blocks,
	write_nv_video_packet, write_rtp_header,
};
use crate::session::stream::video::pyrowave::PYROWAVE_MAX_FRAME_BYTES;
use crate::session::stream::video::pyrowave_protocol::foundation::{
	DATA_PER_GROUP, HEADER_BYTES, MAX_INNER_PACKET, VERSION,
};
use crate::session::stream::video::transport::shard_batch::{ShardBuf, ShardBufferPool};

pub(crate) const XOR_PERCENT: u8 = 7; // ceil(100 / 16)

const MAX_OUTER_SHARDS: usize = MAX_DATA_SHARDS_WITHOUT_FEC * MAX_FEC_BLOCKS;
const START: u8 = 0x01;
const END: u8 = 0x02;
const CRITICAL: u8 = 0x04;
const PARITY: u8 = 0x08;
const METADATA: u8 = 0x10;
const LATENCY_FLAGS: u16 = 0x0007;
pub(in crate::session::stream::video) const LATENCY_TLV_BYTES: usize = 10;

/// Decoder-side packet limit excludes the outer NV header.
pub(crate) fn limit_packet_size(packet_size: usize, inner_max: usize) -> usize {
	packet_size.min(inner_max + NV_VIDEO_PACKET_SIZE)
}

pub(in crate::session::stream::video) fn body_size(packet_size: usize) -> Option<usize> {
	packet_size
		.checked_sub(NV_VIDEO_PACKET_SIZE + HEADER_BYTES)
		.filter(|size| (HEADER_BYTES + 1..=MAX_INNER_PACKET - HEADER_BYTES).contains(size))
}

/// Reserve a frame header, one XOR shard per group and the optional latency
/// TLV within the outer GameStream shard limit.
pub(crate) fn max_codec_bytes(packet_size: usize) -> Option<usize> {
	let usable = MAX_OUTER_SHARDS - 1;
	let data = usable * DATA_PER_GROUP / (DATA_PER_GROUP + 1);
	Some(((body_size(packet_size)? * data).saturating_sub(LATENCY_TLV_BYTES) & !3).min(PYROWAVE_MAX_FRAME_BYTES))
}

pub(crate) struct PreparedFoundation {
	pub(super) shards: ShardBuf,
	pub(super) frame_number: u32,
	pub(super) codec_bytes: usize,
	pub(super) data: usize,
	pub(super) parity: usize,
	pub(super) encrypt: bool,
}

impl PreparedFoundation {
	pub(super) fn write<'a>(
		frame: FrameInfo,
		encrypt: bool,
		codec_bytes: usize,
		codec: impl Iterator<Item = &'a [u8]>,
		pool: &ShardBufferPool,
		sequence: &mut u32,
	) -> Result<Self, PacketizeError> {
		let body = body_size(frame.packet_size).ok_or(PacketizeError::PacketSize(frame.packet_size))?;
		let latency = frame.processing_latency.to_be_bytes();
		let latency_tlv = [1, 0, 0, LATENCY_FLAGS as u8, 0, 0, 0, 2, latency[0], latency[1]];
		let metadata: &[u8] = if frame.processing_latency == 0 {
			&[]
		} else {
			&latency_tlv
		};
		if frame.frame_number == 0
			|| codec_bytes == 0
			|| codec_bytes > max_codec_bytes(frame.packet_size).unwrap_or_default()
		{
			return Err(PacketizeError::FoundationFrameSize(codec_bytes));
		}
		let protected = codec_bytes + metadata.len();
		let data = protected.div_ceil(body);
		let parity = if frame.fec_percentage == 0 {
			0
		} else {
			data.div_ceil(DATA_PER_GROUP)
		};
		let count = 1 + data + parity;
		let outer_blocks = count.div_ceil(MAX_DATA_SHARDS_WITHOUT_FEC);
		let outer_block_size = count.div_ceil(outer_blocks);
		let prefix = if encrypt { ENC_PREFIX_SIZE } else { 0 };
		let mut shards = ShardBuf::from_pool_unzeroed(count, PAYLOAD_OFFSET + HEADER_BYTES + body, prefix, pool);
		let mut header = [0; HEADER_BYTES];
		header[..4].copy_from_slice(b"PYRF");
		header[4] = VERSION;
		put16(&mut header, 8, HEADER_BYTES);
		if !metadata.is_empty() {
			put16(&mut header, 10, LATENCY_FLAGS as usize);
		}
		put32(&mut header, 12, frame.frame_number);
		put32(&mut header, 16, frame.rtp_timestamp);
		put32(&mut header, 20, codec_bytes as u32);
		put32(&mut header, 24, protected as u32);
		put16(&mut header, 28, metadata.len());
		header[30] = u8::from(parity != 0); // 1 = XOR
		put16(&mut header, 32, data);
		put16(&mut header, 34, parity);
		put16(&mut header, 36, body);
		put16(&mut header, 42, data + parity);
		put16(&mut header, 50, body);
		let metadata_flag = if metadata.is_empty() { 0 } else { METADATA };
		let mut chunks = codec.filter(|chunk| !chunk.is_empty());
		let mut chunk = if metadata.is_empty() {
			chunks.next().unwrap_or_default()
		} else {
			metadata
		};
		for packet in 0..count {
			let outer_block = packet / outer_block_size;
			let outer_index = packet % outer_block_size;
			let outer_data = outer_block_size.min(count - outer_block * outer_block_size);
			let wire_sequence = sequence.wrapping_add(packet as u32);
			let mut flags = RtpFlag::ContainsPicData as u8;
			if outer_index == 0 {
				flags |= RtpFlag::StartOfFrame as u8;
			}
			if outer_index + 1 == outer_data {
				flags |= RtpFlag::EndOfFrame as u8;
			}

			let slot = shards.shard_mut(packet);
			write_rtp_header(slot, wire_sequence as u16, frame.rtp_timestamp);
			slot[12..NV_PACKET_OFFSET].fill(0);
			write_nv_video_packet(
				&mut slot[NV_PACKET_OFFSET..PAYLOAD_OFFSET],
				wire_sequence << 8,
				frame.frame_number,
				flags,
				0,
				multi_fec_blocks(outer_block, outer_blocks - 1),
				((outer_data as u32) << 22) | ((outer_index as u32) << 12),
			);
			let (inner, mut dest) = slot[PAYLOAD_OFFSET..].split_at_mut(HEADER_BYTES);
			inner.copy_from_slice(&header);
			if packet == 0 {
				inner[6] = metadata_flag | START | CRITICAL;
				let len = dest.len().min(metadata.len());
				dest[..len].copy_from_slice(&metadata[..len]);
				dest[len..].fill(0);
				continue;
			}
			let index = packet - 1;
			let is_parity = index >= data;
			let group = if is_parity {
				index - data
			} else {
				index / DATA_PER_GROUP
			};
			let group_data = (data - group * DATA_PER_GROUP).min(DATA_PER_GROUP);
			inner[5] = if is_parity { 2 } else { 1 };
			inner[6] = metadata_flag
				| if is_parity {
					PARITY
				} else {
					(if index == 0 { START } else { 0 }) | (if index + 1 == data { END } else { 0 })
				};
			put16(inner, 40, index);
			if parity != 0 {
				put16(inner, 44, group);
				inner[46] = group_data as u8;
				inner[47] = 1;
				inner[48] = if is_parity { group_data } else { index % DATA_PER_GROUP } as u8;
			}
			if !is_parity {
				while !dest.is_empty() && !chunk.is_empty() {
					let n = dest.len().min(chunk.len());
					dest[..n].copy_from_slice(&chunk[..n]);
					dest = &mut dest[n..];
					chunk = &chunk[n..];
					if chunk.is_empty() {
						chunk = chunks.next().unwrap_or_default();
					}
				}
			}
			dest.fill(0);
		}
		debug_assert!(chunk.is_empty());
		*sequence = sequence.wrapping_add(count as u32);
		Ok(Self {
			shards,
			frame_number: frame.frame_number,
			codec_bytes,
			data,
			parity,
			encrypt,
		})
	}

	/// Protect only the PYRF bodies, before the ordinary per-datagram encryption.
	pub(super) fn write_parity(&mut self) {
		if self.parity == 0 {
			return;
		}
		let (storage, stride, prefix) = self.shards.raw_parts_mut();
		let (data, parity) = storage.split_at_mut((1 + self.data) * stride);
		let bodies = data[stride..]
			.chunks_exact(stride)
			.map(|shard| &shard[prefix + PAYLOAD_OFFSET + HEADER_BYTES..]);
		for (index, source) in bodies.enumerate() {
			let group = index / DATA_PER_GROUP;
			let start = group * stride + prefix + PAYLOAD_OFFSET + HEADER_BYTES;
			let target = &mut parity[start..(group + 1) * stride];
			for (target, source) in target.iter_mut().zip(source) {
				*target ^= source;
			}
		}
	}
}

fn put16(header: &mut [u8], offset: usize, value: usize) {
	header[offset..offset + 2].copy_from_slice(&(value as u16).to_be_bytes());
}

fn put32(header: &mut [u8], offset: usize, value: u32) {
	header[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::transport::packetizer::FrameType;

	fn frame(packet_size: usize, fec_percentage: u8) -> FrameInfo {
		FrameInfo {
			frame_type: FrameType::Key,
			frame_number: 61,
			rtp_timestamp: 900,
			processing_latency: 42,
			capture_time: None,
			packet_size,
			fec_percentage,
			minimum_fec_packets: 0,
			asks_acknowledgement: false,
		}
	}

	#[test]
	fn envelope_covers_codec_and_metadata_with_one_parity_per_group() {
		let codec: Vec<_> = (0..4097).map(|byte| (byte * 17) as u8).collect();
		let mut sequence = 65_535;
		let mut prepared = PreparedFoundation::write(
			frame(192, XOR_PERCENT),
			false,
			codec.len(),
			codec.chunks(91),
			&Default::default(),
			&mut sequence,
		)
		.unwrap();
		prepared.write_parity();
		assert_eq!((prepared.data, prepared.parity, sequence), (37, 3, 65_576));
		let (packets, stride, _) = prepared.shards.raw_parts_mut();
		let packets: Vec<_> = packets.chunks_exact(stride).collect();
		assert_eq!(&packets[1][0..8], &[0x90, 0, 0, 0, 0, 0, 3, 132]);
		let inner = |index: usize| &packets[index][PAYLOAD_OFFSET..];
		let body = |index: usize| &inner(index)[HEADER_BYTES..];

		assert_eq!(&inner(0)[0..12], b"PYRF\x02\x00\x15\x00\x00\x40\x00\x07");
		assert_eq!(
			&inner(0)[20..38],
			&[0, 0, 16, 1, 0, 0, 16, 11, 0, 10, 1, 0, 0, 37, 0, 3, 0, 112]
		);
		assert_eq!(&body(0)[..10], &[1, 0, 0, 7, 0, 0, 0, 2, 0, 42]);
		assert_eq!(&inner(37)[40..49], &[0, 36, 0, 40, 0, 2, 5, 1, 4]);
		assert_eq!(&inner(40)[40..49], &[0, 39, 0, 40, 0, 2, 5, 1, 5]);
		let mut protected = Vec::new();
		for group in 0..prepared.parity {
			let start = group * DATA_PER_GROUP;
			let end = (start + DATA_PER_GROUP).min(prepared.data);
			// Lose the first data shard in each group, including the metadata.
			let mut recovered = body(1 + prepared.data + group).to_vec();
			for index in start + 1..end {
				for (byte, other) in recovered.iter_mut().zip(body(index + 1)) {
					*byte ^= other;
				}
			}
			protected.extend(recovered);
			for index in start + 1..end {
				protected.extend_from_slice(body(index + 1));
			}
		}
		assert_eq!(&protected[..10], &body(0)[..10]);
		assert_eq!(&protected[10..10 + codec.len()], &codec);
		assert!(protected[10 + codec.len()..].iter().all(|byte| *byte == 0));
	}

	#[test]
	fn envelope_rejects_unrepresentable_frames_and_supports_fec_off() {
		let mut sequence = 7;
		let frame_info = frame(80, 0);
		let pool = Default::default();
		assert!(matches!(
			PreparedFoundation::write(frame_info, false, 1, std::iter::once(&[0][..]), &pool, &mut sequence),
			Err(PacketizeError::PacketSize(80)),
		));
		let frame_info = frame(192, 0);
		assert!(matches!(
			PreparedFoundation::write(
				frame_info,
				false,
				max_codec_bytes(192).unwrap() + 1,
				std::iter::empty(),
				&pool,
				&mut sequence
			),
			Err(PacketizeError::FoundationFrameSize(_)),
		));
		assert_eq!(sequence, 7);
		let mut prepared =
			PreparedFoundation::write(frame_info, false, 1, std::iter::once(&[99][..]), &pool, &mut sequence).unwrap();
		prepared.write_parity();
		assert_eq!((sequence, prepared.data, prepared.parity), (9, 1, 0));
		let packet = prepared.shards.shard_mut(1);
		let inner = &packet[PAYLOAD_OFFSET..];
		assert_eq!(inner[5..7], [1, METADATA | START | END]);
		assert_eq!(inner[30], 0);
		assert_eq!(&inner[44..49], &[0; 5]);
		assert_eq!(inner[HEADER_BYTES + LATENCY_TLV_BYTES], 99);
	}
}
