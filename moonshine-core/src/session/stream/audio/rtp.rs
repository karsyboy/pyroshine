//! Audio RTP packets, and Moonlight's parity over each block of four.

use fec_rs::galois;

use crate::session::keys::RemoteInputKeyId;

const NR_DATA_SHARDS: usize = 4;
pub(super) const NR_PARITY_SHARDS: usize = 2;
// Moonlight's fixed OpenFEC rows from RtpAudioQueue.c, distinct from video FEC.
// https://github.com/moonlight-stream/moonlight-common-c/blob/5de4a5b85a28d8d639482a1a105c3a06eb67a2fd/src/RtpAudioQueue.c#L57
pub(super) const AUDIO_PARITY: [[u8; NR_DATA_SHARDS]; NR_PARITY_SHARDS] =
	[[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]];
// Moonlight AudioStream.c receives at most 1400 bytes, including RTP/FEC.
pub(super) const LEGACY_MAX_PACKET_SIZE: usize = 1400;
// Enhanced can receive up to 4096 bytes including the FEC header. Its largest
// supported frame is 5.1 PCM, plus a full CBC padding block or an AEAD tag.
const MAX_PACKET_SIZE: usize = super::pcm::MAX_FOUNDATION_PAYLOAD_BYTES + RTP_HEADER_SIZE + FEC_HEADER_SIZE + 16;
const RTP_HEADER_SIZE: usize = 12;
const FEC_HEADER_SIZE: usize = 12;
pub(super) const MAX_SHARD_SIZE: usize = MAX_PACKET_SIZE - FEC_HEADER_SIZE;
/// Leaves a full block for CBC padding, or as much for the tag of an authenticated packet.
pub(super) const MAX_OPUS_PAYLOAD_SIZE: usize = LEGACY_MAX_PACKET_SIZE - FEC_HEADER_SIZE - RTP_HEADER_SIZE - 16;

/// Moonlight's audio FEC reconstructs timestamps by adding the negotiated
/// packet duration (in milliseconds, or in sample frames for PCM in Nightjar's
/// frame format) for each successive RTP sequence number.
/// A wall-clock timestamp makes packets in one FEC block disagree on their base
/// timestamp, which defeats recovery (upstream moonshine 70ed9d3/e85815d).
#[derive(Debug)]
struct AudioRtpClock {
	next_timestamp: u32,
	step: u32,
}

impl AudioRtpClock {
	fn new(step: u32) -> Self {
		Self {
			next_timestamp: 0,
			step,
		}
	}

	fn next_timestamp(&mut self) -> u32 {
		let timestamp = self.next_timestamp;
		self.next_timestamp = timestamp.wrapping_add(self.step);
		timestamp
	}
}

/// Accumulate each data packet before handing it to the sender. The first
/// packet of a block overwrites both rows, including after a sequence wrap.
fn update_parity(parity: &mut [[u8; MAX_SHARD_SIZE]; NR_PARITY_SHARDS], column: usize, packet: &[u8]) {
	for (row, coefficients) in parity.iter_mut().zip(AUDIO_PARITY) {
		let output = &mut row[..packet.len()];
		if column == 0 {
			galois::mul_slice(coefficients[column], packet, output);
		} else {
			galois::mul_slice_xor(coefficients[column], packet, output);
		}
	}
}

/// GameStream audio AES-CBC IV: big-endian `rikeyid + RTP sequence number`,
/// zero-padded. The client computes this sum in wrapping 32-bit arithmetic, so
/// any accepted key ID (including those near `u32::MAX`) must wrap here too.
pub(super) fn audio_iv(key_id: RemoteInputKeyId, sequence_number: u16) -> [u8; 16] {
	let mut iv = [0u8; 16];
	iv[..4].copy_from_slice(&key_id.get().wrapping_add(u32::from(sequence_number)).to_be_bytes());
	iv
}

/// Builds a stream's audio packets in place: Opus writes into [`Self::payload`],
/// and the parity accumulates as packets are finished.
pub(super) struct RtpPacketizer {
	sequence_number: u16,
	clock: AudioRtpClock,
	/// Timestamp of the first packet of the current block.
	base_timestamp: u32,
	/// Zero, or the round of an authenticated packet's counter.
	ssrc: u32,
	parity: [[u8; MAX_SHARD_SIZE]; NR_PARITY_SHARDS],
	packet: [u8; MAX_SHARD_SIZE],
	packet_len: usize,
	repair: [u8; MAX_PACKET_SIZE],
}

impl RtpPacketizer {
	pub fn new(timestamp_step: u32) -> Self {
		Self {
			sequence_number: 0,
			clock: AudioRtpClock::new(timestamp_step),
			base_timestamp: 0,
			ssrc: 0,
			parity: [[0; MAX_SHARD_SIZE]; NR_PARITY_SHARDS],
			packet: [0; MAX_SHARD_SIZE],
			packet_len: 0,
			repair: [0; MAX_PACKET_SIZE],
		}
	}

	/// The sequence number of the packet being built.
	pub fn sequence_number(&self) -> u16 {
		self.sequence_number
	}

	/// Begin a round of the sequence number, which is at its first one.
	pub fn begin_round(&mut self, round: u32) {
		debug_assert_eq!(self.sequence_number, 0);
		self.ssrc = round;
	}

	/// What authenticates the packet being built: its header and counter. And where its payload goes.
	pub fn unsealed(&mut self) -> ([u8; RTP_HEADER_SIZE], u64, &mut [u8]) {
		let header = self.header(self.clock.next_timestamp);
		let counter = u64::from(self.ssrc) << 16 | u64::from(self.sequence_number);
		(header, counter, self.payload())
	}

	fn header(&self, timestamp: u32) -> [u8; RTP_HEADER_SIZE] {
		let mut header = [0; RTP_HEADER_SIZE];
		header[0] = 0x80;
		header[1] = 97;
		header[2..4].copy_from_slice(&self.sequence_number.to_be_bytes());
		header[4..8].copy_from_slice(&timestamp.to_be_bytes());
		header[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
		header
	}

	/// Where the next packet's payload goes.
	pub fn payload(&mut self) -> &mut [u8] {
		&mut self.packet[RTP_HEADER_SIZE..]
	}

	/// Complete the packet whose payload is the first `payload_len` bytes of
	/// [`Self::payload`]. Every packet advances the sequence, and the last of a frame advances the clock.
	pub fn finish(&mut self, payload_len: usize, ends_audio_frame: bool) -> &[u8] {
		let timestamp = if ends_audio_frame {
			self.clock.next_timestamp()
		} else {
			self.clock.next_timestamp
		};
		let column = usize::from(self.sequence_number) % NR_DATA_SHARDS;
		if column == 0 {
			self.base_timestamp = timestamp;
		}
		self.packet_len = RTP_HEADER_SIZE + payload_len;
		let header = self.header(timestamp);
		self.packet[..RTP_HEADER_SIZE].copy_from_slice(&header);
		// Protect exactly the transmitted bytes, including RTP.
		let packet = &self.packet[..self.packet_len];
		update_parity(&mut self.parity, column, packet);
		self.sequence_number = self.sequence_number.wrapping_add(1);
		packet
	}

	/// The `index`th repair packet, if the packet just finished completed a block.
	pub fn repair(&mut self, index: usize) -> Option<&[u8]> {
		if !usize::from(self.sequence_number).is_multiple_of(NR_DATA_SHARDS) {
			return None;
		}
		let base_sequence = self.sequence_number.wrapping_sub(NR_DATA_SHARDS as u16);
		let row = &self.parity[index][..self.packet_len];
		let len = RTP_HEADER_SIZE + FEC_HEADER_SIZE + (self.packet_len - RTP_HEADER_SIZE);
		let repair = &mut self.repair[..len];
		// Keep the parity-coded first RTP byte. The remaining fields
		// describe the repair packet and the block it protects.
		repair[0] = row[0];
		repair[1] = 127;
		repair[2..4].copy_from_slice(&self.sequence_number.wrapping_add(index as u16).to_be_bytes());
		repair[4..12].fill(0); // timestamp, SSRC
		repair[12] = index as u8;
		repair[13] = 97;
		repair[14..16].copy_from_slice(&base_sequence.to_be_bytes());
		repair[16..20].copy_from_slice(&self.base_timestamp.to_be_bytes());
		// A round is a whole number of blocks, so this is the round of all four.
		repair[20..24].copy_from_slice(&self.ssrc.to_be_bytes());
		repair[24..].copy_from_slice(&row[RTP_HEADER_SIZE..]);
		Some(repair)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn incremental_audio_parity_matches_moonlight_matrix_across_blocks() {
		let mut reference = fec_rs::ReedSolomon::new(4, 2).unwrap();
		reference
			.set_parity_matrix(&[0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c])
			.unwrap();
		let mut parity = [[0xbd; MAX_SHARD_SIZE]; NR_PARITY_SHARDS];
		for len in [MAX_SHARD_SIZE, 137, 92, MAX_SHARD_SIZE] {
			let mut block: Vec<Vec<u8>> = (0..6)
				.map(|index| (0..len).map(|i| (index * 37 + i * 5 + len) as u8).collect())
				.collect();
			for (column, data) in block.iter().take(4).enumerate() {
				update_parity(&mut parity, column, data);
			}
			reference.encode(&mut block).unwrap();
			for (row, expected) in parity.iter().zip(&block[4..]) {
				assert_eq!(&row[..len], expected);
			}
		}
	}

	#[test]
	fn timestamps_match_moonlight_audio_fec_block_layout() {
		for duration_ms in [5, 10] {
			let mut clock = AudioRtpClock::new(duration_ms);
			for block in 0..3u32 {
				let timestamps: [u32; NR_DATA_SHARDS] = std::array::from_fn(|_| clock.next_timestamp());
				let base = block * NR_DATA_SHARDS as u32 * duration_ms;
				for (index, timestamp) in timestamps.into_iter().enumerate() {
					assert_eq!(timestamp, base + index as u32 * duration_ms);
				}
			}
		}
	}

	#[test]
	fn timestamps_wrap_without_overflow() {
		let mut clock = AudioRtpClock {
			next_timestamp: u32::MAX - 4,
			step: 5,
		};
		assert_eq!(clock.next_timestamp(), u32::MAX - 4);
		assert_eq!(clock.next_timestamp(), 0);
		assert_eq!(clock.next_timestamp(), 5);
	}
}
