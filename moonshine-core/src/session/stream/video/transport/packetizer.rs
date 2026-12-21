//! Turns encoded frames into network-ready shards: framing, Reed-Solomon parity
//! and encryption.

mod encryption;
#[cfg(test)]
mod measurement_allocator;
mod plan;
mod pyrowave;
#[cfg(test)]
mod tests;
mod wire;
mod writer;

use std::sync::Arc;
use std::time::Instant;

use self::encryption::VideoEncryption;
pub(in crate::session::stream::video) use self::plan::FecBlock;
use self::plan::FramePlan;
pub(crate) use self::plan::{FecWarnings, FrameInfo, MAX_SHARDS};
pub(crate) use self::pyrowave::{PyroWaveFraming, prepare_pyrowave_mapped};
pub(in crate::session::stream::video) use self::wire::ENC_PREFIX_SIZE;
pub(crate) use self::wire::{FrameType, MIN_VIDEO_PACKET_SIZE, wire_shard_size};
use self::wire::{NV_PACKET_OFFSET, NV_VIDEO_PACKET_SIZE, PAYLOAD_OFFSET, fec_info_base};
use self::writer::ShardPayloadWriter;
use crate::session::SessionKeysReceiver;
use crate::session::stream::video::pyrowave_protocol::FecBlockLayout;
use crate::session::stream::video::transport::shard_batch::{ShardBatch, ShardBuf, ShardBufferPool};

/// Why a frame could not be packetized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PacketizeError {
	#[error("a packet size of {0} bytes leaves no room for a payload")]
	PacketSize(usize),
	#[error("{data_shards} data shards exceed the {max_blocks} negotiated FEC blocks")]
	FrameTooLarge { data_shards: usize, max_blocks: usize },
	#[error("the PyroWave bitstream does not consist of complete records")]
	Records,
	/// Nothing more may be encrypted with the session's key.
	#[error("the encryption key's nonces are exhausted")]
	NoncesExhausted,
	#[error("encryption failed")]
	Encryption,
	/// The frame was prepared for the other encryption mode.
	#[error("the frame was prepared for another encryption mode")]
	EncryptionMode,
}

pub(crate) struct Packetizer {
	/// How many FEC blocks a frame may span (see [`FecBlockLayout`]).
	fec_layout: FecBlockLayout,
	encryption: VideoEncryption,
	warnings: FecWarnings,
	/// The stream's FEC thread pool (see `fec_pool::fec_thread_pool`).
	fec_pool: Option<Arc<rayon::ThreadPool>>,
	/// Recycled backing allocations shared with emitted [`ShardBatch`]es.
	shard_pool: ShardBufferPool,
}

/// A frame whose data shards are written; parity and encryption follow in
/// [`Packetizer::finish_prepared`], possibly on another thread.
pub(crate) struct PreparedFrame {
	plan: FramePlan,
	shards: ShardBuf,
	first_sequence: u32,
	encrypt: bool,
}

impl PreparedFrame {
	/// Let `write` fill the data shards of `plan`, and advance the sequence past
	/// the frame. Sequence numbers follow wire positions, including the parity
	/// slots; encryption uses a separate, non-wrapping nonce reservation.
	#[inline(always)]
	fn write(
		plan: FramePlan,
		encrypt: bool,
		shard_pool: &ShardBufferPool,
		sequence_number: &mut u32,
		write: impl FnOnce(&FramePlan, &mut ShardPayloadWriter<'_>) -> Result<(), PacketizeError>,
	) -> Result<Self, PacketizeError> {
		let prefix = if encrypt { ENC_PREFIX_SIZE } else { 0 };
		// One pooled, sender-owned buffer holds the whole frame; FEC and
		// encryption operate on disjoint views of it.
		let mut shards =
			ShardBuf::from_pool_unzeroed(plan.shards, PAYLOAD_OFFSET + plan.payload_size, prefix, shard_pool);
		let first_sequence = *sequence_number;
		let mut writer = ShardPayloadWriter::new(&mut shards, &plan, first_sequence);
		write(&plan, &mut writer)?;
		writer.finish();
		*sequence_number = first_sequence.wrapping_add(plan.shards as u32);
		Ok(Self {
			plan,
			shards,
			first_sequence,
			encrypt,
		})
	}

	/// The frame's first data shard, without its encryption prefix.
	fn first_shard(&mut self) -> &mut [u8] {
		self.shards.select_block(0, self.plan.blocks()[0].shard_count());
		self.shards.shard_mut(0)
	}
}

impl Packetizer {
	pub fn new(encrypt: bool, keys_rx: SessionKeysReceiver) -> Self {
		Self {
			fec_layout: FecBlockLayout::GameStream,
			encryption: VideoEncryption::new(encrypt, keys_rx),
			warnings: FecWarnings::default(),
			fec_pool: None,
			shard_pool: Arc::default(),
		}
	}

	/// Compute large FEC blocks on `pool` (see `fec_pool::fec_thread_pool`).
	pub(crate) fn with_fec_pool(mut self, pool: Option<Arc<rayon::ThreadPool>>) -> Self {
		self.fec_pool = pool;
		self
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

	/// Packetize an encoded frame into a batch of network-ready shards: all data
	/// and parity shards, contiguous in a single pooled allocation.
	pub(crate) fn packetize(
		&mut self,
		encoded_data: &[u8],
		frame: FrameInfo,
		sequence_number: &mut u32,
	) -> Result<ShardBatch, PacketizeError> {
		// Before any work, and before the frame's sequence numbers are used.
		self.encryption.refresh()?;
		let plan = FramePlan::new(frame, encoded_data.len(), self.fec_layout, None, &mut self.warnings)?;
		let encrypt = self.encryption.is_enabled();
		let prepared = PreparedFrame::write(plan, encrypt, &self.shard_pool, sequence_number, |plan, writer| {
			writer.write_slice(&plan.header);
			writer.write_slice(encoded_data);
			Ok(())
		})?;
		self.finish_prepared(prepared)
	}

	/// Complete FEC parity calculation, parity headers, and optional AES-GCM
	/// encryption on a frame whose data shards are written.
	pub(crate) fn finish_prepared(&mut self, prepared: PreparedFrame) -> Result<ShardBatch, PacketizeError> {
		self.encryption.refresh()?;
		if prepared.encrypt != self.encryption.is_enabled() {
			return Err(PacketizeError::EncryptionMode);
		}
		let PreparedFrame {
			plan,
			mut shards,
			first_sequence,
			..
		} = prepared;
		let frame_number = plan.frame.frame_number;
		let started = Instant::now();
		if plan.shards > plan.data_shards {
			shards.encode_frame_parity(plan.blocks(), self.fec_pool.as_deref());
			write_parity_headers(&mut shards, &plan, first_sequence);
		}
		let parity_at = Instant::now();
		self.encryption
			.seal(&mut shards, plan.shards, frame_number, self.fec_pool.as_deref())?;
		tracing::trace!(
			frame_number,
			parity_us = parity_at.duration_since(started).as_micros() as u64,
			encryption_us = parity_at.elapsed().as_micros() as u64,
			"Packetized a frame"
		);

		let mut batch = shards.into_batch();
		batch.set_buffer_pool(self.shard_pool.clone());
		batch.set_frame_metadata(
			frame_number,
			plan.encoded_bytes,
			plan.data_shards,
			plan.shards - plan.data_shards,
			plan.blocks().len(),
		);
		batch.set_fec_percentages(plan.frame.fec_percentage, plan.fec_percentage);
		Ok(batch)
	}
}

/// Write the headers of every parity shard. FEC overwrites the entire shard
/// content, so the fields Moonlight needs are patched afterward.
fn write_parity_headers(shards: &mut ShardBuf, plan: &FramePlan, first_sequence: u32) {
	let blocks = plan.blocks();
	let mut block_start = 0;
	for (block_index, block) in blocks.iter().enumerate() {
		let multi_fec_blocks = plan.fec_layout.encode(block_index, blocks.len() - 1);
		shards.select_block(block_start, block.shard_count());
		for index in block.data..block.shard_count() {
			let shard = shards.shard_mut(index);
			let sequence = first_sequence.wrapping_add((block_start + index) as u32) as u16;
			shard[0] = 0x90;
			shard[1] = 0; // packet_type
			shard[2..4].copy_from_slice(&sequence.to_be_bytes());
			let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
			nv[4..8].copy_from_slice(&plan.frame.frame_number.to_le_bytes());
			nv[11] = multi_fec_blocks;
			nv[12..16].copy_from_slice(&(fec_info_base(*block) | (index as u32) << 12).to_le_bytes());
		}
		block_start += block.shard_count();
	}
}
