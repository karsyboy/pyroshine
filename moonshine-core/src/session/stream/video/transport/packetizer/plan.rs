//! How a frame is divided into shards and FEC blocks.

use std::time::{Duration, Instant};

use super::PacketizeError;
use super::wire::{FrameType, NV_VIDEO_PACKET_SIZE, VIDEO_FRAME_HEADER_SIZE, video_frame_header};
use crate::session::stream::video::pyrowave_protocol::FecBlockLayout;

/// Maximum allowed number of shards in the encoder (data + parity).
pub(crate) const MAX_SHARDS: usize = 255;
/// The GameStream FEC header allocates 10 bits to the data-shard count.
pub(super) const MAX_DATA_SHARDS_WITHOUT_FEC: usize = 1023;

/// One encoded frame as the transport sees it.
#[derive(Clone, Copy, Debug)]
pub struct FrameInfo {
	pub frame_type: FrameType,
	pub frame_number: u32,
	pub rtp_timestamp: u32,
	/// Capture-to-packetization latency in units of 100 µs.
	pub processing_latency: u16,
	/// The negotiated `packetSize`: NV header and payload of a shard.
	pub packet_size: usize,
	/// Parity requested for every block, in percent of its data shards.
	pub fec_percentage: u8,
	/// Parity shards the client needs at least in every block.
	pub minimum_fec_packets: u32,
}

/// The shards and blocks of one frame.
pub(super) struct FramePlan {
	pub(super) frame: FrameInfo,
	/// The video frame header, which precedes the encoded data.
	pub(super) header: [u8; VIDEO_FRAME_HEADER_SIZE],
	pub(super) encoded_bytes: usize,
	/// Payload bytes per shard.
	pub(super) payload_size: usize,
	pub(super) data_shards: usize,
	/// Data and parity shards.
	pub(super) shards: usize,
	/// The parity percentage the block layout left room for.
	pub(super) fec_percentage: u8,
	pub(super) fec_layout: FecBlockLayout,
	blocks: [FecBlock; FecBlockLayout::Extended.max_blocks()],
	block_count: usize,
}

impl FramePlan {
	/// `critical_bytes`, for a PyroWave record frame, is the length of its
	/// critical prefix after the video frame header: the sequence header and
	/// the coarse-band records, which decode without the detail after them.
	/// A frame too large for any protected uniform layout then keeps parity
	/// on that prefix (see [`critical_layout`]).
	pub(super) fn new(
		frame: FrameInfo,
		encoded_bytes: usize,
		fec_layout: FecBlockLayout,
		critical_bytes: Option<usize>,
		warnings: &mut FecWarnings,
	) -> Result<Self, PacketizeError> {
		let payload_size = frame
			.packet_size
			.checked_sub(NV_VIDEO_PACKET_SIZE)
			.filter(|size| *size != 0)
			.ok_or(PacketizeError::PacketSize(frame.packet_size))?;
		let bytes = VIDEO_FRAME_HEADER_SIZE + encoded_bytes;
		let data_shards = bytes.div_ceil(payload_size);
		let last_payload_len = bytes - (data_shards - 1) * payload_size;
		let minimum_parity = frame.minimum_fec_packets as usize;
		let layout = packet_layout(
			data_shards,
			frame.fec_percentage,
			minimum_parity,
			fec_layout.max_blocks(),
		)?;
		let critical = critical_bytes.filter(|_| layout.disable_fec).and_then(|critical| {
			let critical_shards = (VIDEO_FRAME_HEADER_SIZE + critical).div_ceil(payload_size);
			critical_layout(
				data_shards,
				critical_shards,
				frame.fec_percentage,
				minimum_parity,
				fec_layout.max_blocks(),
			)
		});
		warnings.check(&frame, data_shards, &layout, critical.as_ref(), fec_layout);

		if let Some(critical) = critical {
			return Ok(Self {
				frame,
				header: video_frame_header(frame.frame_type, frame.processing_latency, last_payload_len as u32),
				encoded_bytes,
				payload_size,
				data_shards,
				shards: critical.blocks[..critical.count]
					.iter()
					.map(|block| block.shard_count())
					.sum(),
				// The frame as a whole is not protected at the requested level.
				fec_percentage: 0,
				fec_layout,
				blocks: critical.blocks,
				block_count: critical.count,
			});
		}

		let mut blocks = [FecBlock::default(); FecBlockLayout::Extended.max_blocks()];
		let mut shards = 0;
		for (index, block) in blocks[..layout.blocks].iter_mut().enumerate() {
			let data = (data_shards - index * layout.data_shards_per_block).min(layout.data_shards_per_block);
			let (percentage, parity) = if layout.disable_fec {
				(0, 0)
			} else {
				// `packet_layout` only selects representable blocks.
				block_fec_parameters(data, layout.fec_percentage, minimum_parity).ok_or(
					PacketizeError::FrameTooLarge {
						data_shards,
						max_blocks: fec_layout.max_blocks(),
					},
				)?
			};
			*block = FecBlock {
				data,
				parity,
				percentage,
			};
			shards += block.shard_count();
		}
		Ok(Self {
			frame,
			header: video_frame_header(frame.frame_type, frame.processing_latency, last_payload_len as u32),
			encoded_bytes,
			payload_size,
			data_shards,
			shards,
			fec_percentage: layout.fec_percentage,
			fec_layout,
			blocks,
			block_count: layout.blocks,
		})
	}

	pub(super) fn blocks(&self) -> &[FecBlock] {
		&self.blocks[..self.block_count]
	}
}

/// Warns, at most every five seconds, about frames too large for the parity the
/// stream asked for.
#[derive(Default)]
pub(crate) struct FecWarnings {
	last: Option<Instant>,
}

impl FecWarnings {
	fn check(
		&mut self,
		frame: &FrameInfo,
		data_shards: usize,
		layout: &PacketLayout,
		critical: Option<&CriticalLayout>,
		blocks: FecBlockLayout,
	) {
		let reduced = layout.fec_percentage < frame.fec_percentage;
		let unprotected = layout.disable_fec && frame.minimum_fec_packets > 0;
		if !(reduced || unprotected) || self.last.is_some_and(|last| last.elapsed() < Duration::from_secs(5)) {
			return;
		}
		if let Some(critical) = critical {
			let block = critical.blocks[0];
			tracing::warn!(
				data_shards,
				critical_data_shards = block.data,
				critical_parity_shards = block.parity,
				critical_fec_percentage = block.percentage,
				requested_fec_percentage = frame.fec_percentage,
				blocks = critical.count,
				"No protected uniform video FEC layout is representable; protecting only the PyroWave critical prefix"
			);
		} else if layout.disable_fec {
			tracing::warn!(
				data_shards,
				requested_fec_percentage = frame.fec_percentage,
				minimum_fec_packets = frame.minimum_fec_packets,
				"No protected video FEC layout is representable; sending this frame without parity"
			);
		} else {
			tracing::warn!(
				data_shards,
				requested_fec_percentage = frame.fec_percentage,
				effective_fec_percentage = layout.fec_percentage,
				blocks = layout.blocks,
				max_blocks = blocks.max_blocks(),
				"Reduced video FEC to fit the negotiated FEC block limit"
			);
		}
		self.last = Some(Instant::now());
	}
}

#[derive(Clone, Copy, Default)]
pub(in crate::session::stream::video) struct FecBlock {
	pub(in crate::session::stream::video) data: usize,
	pub(in crate::session::stream::video) parity: usize,
	pub(super) percentage: u8,
}

impl FecBlock {
	pub(in crate::session::stream::video) fn shard_count(self) -> usize {
		self.data + self.parity
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PacketLayout {
	pub(super) blocks: usize,
	pub(super) data_shards_per_block: usize,
	pub(super) fec_percentage: u8,
	pub(super) disable_fec: bool,
}

/// The blocks of a record frame whose critical prefix alone is protected.
pub(super) struct CriticalLayout {
	pub(super) blocks: [FecBlock; FecBlockLayout::Extended.max_blocks()],
	pub(super) count: usize,
}

/// The layout Nonary-derived record clients expect for a frame no protected
/// uniform layout fits, as Vibepollo and Rubylight send it. The first block
/// holds exactly the critical prefix, its first `critical_shards` data shards,
/// with the highest parity at or below the requested percentage that still
/// fits one Reed-Solomon block. The detail after it travels in up to
/// `max_blocks - 1` blocks without parity. Those clients decode a frame whose
/// prefix arrived even when detail packets are lost, so losing detail costs
/// detail, not the frame.
///
/// When uniform protection fails, no detail parity can fit either: four
/// uniform blocks already failed at 1%, so three detail blocks cannot carry
/// the larger rest. `None` when the prefix cannot carry parity or the detail
/// needs more blocks than remain; the caller then keeps the unprotected
/// uniform layout.
pub(super) fn critical_layout(
	data_shards: usize,
	critical_shards: usize,
	requested_fec_percentage: u8,
	minimum_parity_shards: usize,
	max_blocks: usize,
) -> Option<CriticalLayout> {
	if critical_shards == 0 || critical_shards >= data_shards || max_blocks < 2 {
		return None;
	}
	let (percentage, parity) = (0..=requested_fec_percentage)
		.rev()
		.filter_map(|percentage| block_fec_parameters(critical_shards, percentage, minimum_parity_shards))
		.find(|(_, parity)| *parity > 0)?;
	let detail = data_shards - critical_shards;
	let detail_blocks = detail.div_ceil(MAX_DATA_SHARDS_WITHOUT_FEC);
	if 1 + detail_blocks > max_blocks {
		return None;
	}
	let per_block = detail.div_ceil(detail_blocks);
	let mut blocks = [FecBlock::default(); FecBlockLayout::Extended.max_blocks()];
	blocks[0] = FecBlock {
		data: critical_shards,
		parity,
		percentage,
	};
	for (index, block) in blocks[1..=detail_blocks].iter_mut().enumerate() {
		block.data = detail.saturating_sub(index * per_block).min(per_block);
	}
	Some(CriticalLayout {
		blocks,
		count: 1 + detail_blocks,
	})
}

/// Moonlight derives parity as `ceil(data * percentage / 100)`. Keeping this
/// as the single sender-side rule guarantees that the percentage written to
/// `fecInfo` describes exactly the number of emitted parity shards.
pub(super) fn receiver_parity_shards(nr_data_shards: usize, fec_percentage: u8) -> usize {
	(nr_data_shards * fec_percentage as usize).div_ceil(100)
}

/// Select the smallest wire percentage at or above `requested_percentage`
/// that also satisfies the client minimum. Some parity counts are not
/// representable by Moonlight's integer percentage formula, so parity is
/// always derived from the selected wire percentage rather than vice versa.
pub(super) fn block_fec_parameters(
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
pub(super) fn packet_layout(
	nr_data_shards: usize,
	requested_fec_percentage: u8,
	minimum_parity_shards: usize,
	max_blocks: usize,
) -> Result<PacketLayout, PacketizeError> {
	debug_assert!(nr_data_shards > 0);
	let too_large = PacketizeError::FrameTooLarge {
		data_shards: nr_data_shards,
		max_blocks,
	};
	if requested_fec_percentage == 0 && minimum_parity_shards == 0 {
		let blocks = nr_data_shards.div_ceil(MAX_DATA_SHARDS_WITHOUT_FEC);
		if blocks > max_blocks {
			return Err(too_large);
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
		return Err(too_large);
	}
	let data_shards_per_block = nr_data_shards.div_ceil(blocks);
	Ok(PacketLayout {
		blocks,
		data_shards_per_block,
		fec_percentage: 0,
		disable_fec: true,
	})
}
