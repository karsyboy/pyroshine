//! The bounded buffer between PipeWire's periods and the packet clock.

use std::collections::VecDeque;

use crate::session::stream::audio::AudioChannels;

/// Packets buffered before the oldest are dropped.
pub(super) const MAX_BUFFERED_PACKETS: usize = 3;

/// Interleaved samples between PipeWire and the packet clock.
#[derive(Debug)]
pub(super) struct PacketBuffer {
	samples: VecDeque<f32>,
	channels: usize,
	packet_frames: usize,
	pub dropped: u64,
	pub underruns: u64,
}

impl PacketBuffer {
	pub(super) fn new(channels: AudioChannels, packet_frames: usize) -> Self {
		Self {
			samples: VecDeque::new(),
			channels: channels as usize,
			packet_frames,
			dropped: 0,
			underruns: 0,
		}
	}

	fn packet_len(&self) -> usize {
		self.packet_frames * self.channels
	}

	/// Append captured samples, dropping the oldest whole frames beyond the bound.
	pub(super) fn push(&mut self, samples: impl IntoIterator<Item = f32>) {
		self.samples.extend(samples);
		let limit = self.packet_len() * MAX_BUFFERED_PACKETS;
		if self.samples.len() > limit {
			let excess = self.samples.len() - limit;
			let excess = excess.div_ceil(self.channels) * self.channels;
			self.samples.drain(..excess.min(self.samples.len()));
			self.dropped += 1;
		}
	}

	/// Fill `out` with one packet, silence where nothing was captured.
	pub(super) fn pop(&mut self, out: &mut Vec<f32>) {
		let len = self.packet_len();
		out.clear();
		let available = self.samples.len().min(len);
		out.extend(self.samples.drain(..available));
		if available < len {
			if available > 0 || self.underruns == 0 {
				self.underruns += 1;
			}
			out.resize(len, 0.0);
		}
	}

	pub(super) fn clear(&mut self) {
		self.samples.clear();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn packets_are_padded_with_silence_and_backlog_is_bounded() {
		let mut buffer = PacketBuffer::new(AudioChannels::Stereo, 240);
		let mut out = Vec::new();
		buffer.pop(&mut out);
		assert_eq!(out, vec![0.0; 480]);
		// Ten packets arrive at once (a stalled tick): only three remain.
		buffer.push(vec![0.5; 4800]);
		assert_eq!(buffer.samples.len(), 480 * MAX_BUFFERED_PACKETS);
		for _ in 0..MAX_BUFFERED_PACKETS {
			buffer.pop(&mut out);
			assert!(out.iter().all(|&s| s == 0.5));
		}
		buffer.pop(&mut out);
		assert!(out.iter().all(|&s| s == 0.0));
		// A partial period is kept at frame granularity and padded.
		buffer.push([0.25; 6]);
		buffer.pop(&mut out);
		assert_eq!(&out[..6], &[0.25; 6]);
		assert!(out[6..].iter().all(|&s| s == 0.0));
	}
}
