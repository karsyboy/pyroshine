//! Running totals of stream events, for management telemetry.
//!
//! Each count is recorded where its event already happens: the client's FEC
//! reports, keyframe and reference-invalidation requests and pings on the
//! control stream, socket waits and host queue drops in the video sender,
//! audio underruns in the Pulse server. Recording is a relaxed atomic add,
//! once per event (at most once per frame), never per packet. The telemetry
//! aggregator reads the counters once per statistics window and reports the
//! difference; the maxima reset on each reading, which only that one reader
//! takes. One set lives for the server's lifetime, beside its frame
//! statistics channel.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use super::video::transport::fec::{FrameFecStatus, LossReport};

#[derive(Debug, Default)]
pub(crate) struct StreamCounters {
	/// Packets that the client's loss reports say arrived.
	arrived_packets: AtomicU64,
	fec_reports: AtomicU64,
	fec_missing_data_packets: AtomicU64,
	fec_recovered_blocks: AtomicU64,
	fec_unrecoverable_blocks: AtomicU64,
	/// Data packets of the reported blocks, for their average size.
	fec_block_data_packets: AtomicU64,
	/// Largest share of a reported block's data that was missing, in tenths
	/// of a percent, since the last reading.
	fec_worst_block_loss_permille: AtomicU64,
	socket_waits: AtomicU64,
	socket_wait_us: AtomicU64,
	host_queue_drops: AtomicU64,
	idr_requests: AtomicU64,
	reference_invalidations: AtomicU64,
	audio_underruns: AtomicU64,
	rtt_samples: AtomicU64,
	rtt_sum_ms: AtomicU64,
	/// Highest round-trip time since the last reading.
	rtt_max_ms: AtomicU64,
}

/// A reading of [`StreamCounters`]. Subtract an earlier reading with
/// [`Self::since`] for a window's counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamTotals {
	pub fec_reports: u64,
	pub fec_missing_data_packets: u64,
	pub fec_recovered_blocks: u64,
	pub fec_unrecoverable_blocks: u64,
	pub fec_block_data_packets: u64,
	pub fec_worst_block_loss_permille: u64,
	pub socket_waits: u64,
	pub socket_wait_us: u64,
	pub host_queue_drops: u64,
	pub idr_requests: u64,
	pub reference_invalidations: u64,
	pub audio_underruns: u64,
	pub rtt_samples: u64,
	pub rtt_sum_ms: u64,
	pub rtt_max_ms: u64,
}

impl StreamCounters {
	/// One FEC status report: a block of a frame that lost packets.
	pub(crate) fn record_fec_status(&self, status: &FrameFecStatus) {
		let missing = status.total_data_packets.saturating_sub(status.received_data_packets);
		self.fec_reports.fetch_add(1, Relaxed);
		self.fec_missing_data_packets.fetch_add(u64::from(missing), Relaxed);
		self.fec_block_data_packets
			.fetch_add(u64::from(status.total_data_packets), Relaxed);
		if missing > 0 {
			if missing <= status.received_parity_packets {
				self.fec_recovered_blocks.fetch_add(1, Relaxed);
			} else {
				self.fec_unrecoverable_blocks.fetch_add(1, Relaxed);
			}
			if status.total_data_packets > 0 {
				let permille = u64::from(missing) * 1000 / u64::from(status.total_data_packets);
				self.fec_worst_block_loss_permille.fetch_max(permille, Relaxed);
			}
		}
	}

	/// What arrived of the blocks that a client finished lately.
	pub(crate) fn record_loss_report(&self, report: &LossReport) {
		let arrived = report.shards().saturating_sub(report.missing_shards.into());
		self.arrived_packets.fetch_add(arrived, Relaxed);
	}

	pub(crate) fn arrived_packets(&self) -> u64 {
		self.arrived_packets.load(Relaxed)
	}

	/// Waits for the socket buffer during one frame's send.
	pub(crate) fn record_socket_waits(&self, waits: u32, waited: Duration) {
		if waits > 0 {
			self.socket_waits.fetch_add(u64::from(waits), Relaxed);
			self.socket_wait_us
				.fetch_add(waited.as_micros().min(u128::from(u64::MAX)) as u64, Relaxed);
		}
	}

	/// Packets the host's network queue dropped (all traffic on the interface).
	pub(crate) fn record_host_queue_drops(&self, dropped: u64) {
		self.host_queue_drops.fetch_add(dropped, Relaxed);
	}

	pub(crate) fn record_idr_request(&self) {
		self.idr_requests.fetch_add(1, Relaxed);
	}

	pub(crate) fn record_reference_invalidation(&self) {
		self.reference_invalidations.fetch_add(1, Relaxed);
	}

	/// What the client asked for so far after it missed frames.
	pub(crate) fn recovery_requests(&self) -> u64 {
		self.idr_requests.load(Relaxed) + self.reference_invalidations.load(Relaxed)
	}

	pub(crate) fn record_audio_underrun(&self) {
		self.audio_underruns.fetch_add(1, Relaxed);
	}

	/// The control channel's smoothed round-trip time to the client.
	pub(crate) fn record_rtt(&self, rtt_ms: u32) {
		self.rtt_samples.fetch_add(1, Relaxed);
		self.rtt_sum_ms.fetch_add(u64::from(rtt_ms), Relaxed);
		self.rtt_max_ms.fetch_max(u64::from(rtt_ms), Relaxed);
	}

	/// Totals so far, with the maxima since the previous reading. Only the
	/// telemetry aggregator reads, so the maxima reset once per window.
	pub(crate) fn take(&self) -> StreamTotals {
		StreamTotals {
			fec_reports: self.fec_reports.load(Relaxed),
			fec_missing_data_packets: self.fec_missing_data_packets.load(Relaxed),
			fec_recovered_blocks: self.fec_recovered_blocks.load(Relaxed),
			fec_unrecoverable_blocks: self.fec_unrecoverable_blocks.load(Relaxed),
			fec_block_data_packets: self.fec_block_data_packets.load(Relaxed),
			fec_worst_block_loss_permille: self.fec_worst_block_loss_permille.swap(0, Relaxed),
			socket_waits: self.socket_waits.load(Relaxed),
			socket_wait_us: self.socket_wait_us.load(Relaxed),
			host_queue_drops: self.host_queue_drops.load(Relaxed),
			idr_requests: self.idr_requests.load(Relaxed),
			reference_invalidations: self.reference_invalidations.load(Relaxed),
			audio_underruns: self.audio_underruns.load(Relaxed),
			rtt_samples: self.rtt_samples.load(Relaxed),
			rtt_sum_ms: self.rtt_sum_ms.load(Relaxed),
			rtt_max_ms: self.rtt_max_ms.swap(0, Relaxed),
		}
	}
}

impl StreamTotals {
	/// Counts since `earlier`; the maxima are this reading's.
	pub(crate) fn since(&self, earlier: &Self) -> Self {
		Self {
			fec_reports: self.fec_reports.saturating_sub(earlier.fec_reports),
			fec_missing_data_packets: self
				.fec_missing_data_packets
				.saturating_sub(earlier.fec_missing_data_packets),
			fec_recovered_blocks: self.fec_recovered_blocks.saturating_sub(earlier.fec_recovered_blocks),
			fec_unrecoverable_blocks: self
				.fec_unrecoverable_blocks
				.saturating_sub(earlier.fec_unrecoverable_blocks),
			fec_block_data_packets: self
				.fec_block_data_packets
				.saturating_sub(earlier.fec_block_data_packets),
			fec_worst_block_loss_permille: self.fec_worst_block_loss_permille,
			socket_waits: self.socket_waits.saturating_sub(earlier.socket_waits),
			socket_wait_us: self.socket_wait_us.saturating_sub(earlier.socket_wait_us),
			host_queue_drops: self.host_queue_drops.saturating_sub(earlier.host_queue_drops),
			idr_requests: self.idr_requests.saturating_sub(earlier.idr_requests),
			reference_invalidations: self
				.reference_invalidations
				.saturating_sub(earlier.reference_invalidations),
			audio_underruns: self.audio_underruns.saturating_sub(earlier.audio_underruns),
			rtt_samples: self.rtt_samples.saturating_sub(earlier.rtt_samples),
			rtt_sum_ms: self.rtt_sum_ms.saturating_sub(earlier.rtt_sum_ms),
			rtt_max_ms: self.rtt_max_ms,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn block(received_data: u16, received_parity: u16) -> FrameFecStatus {
		FrameFecStatus {
			total_data_packets: 200,
			received_data_packets: received_data,
			received_parity_packets: received_parity,
			..Default::default()
		}
	}

	#[test]
	fn a_window_reports_counts_and_resets_its_maxima() {
		let counters = StreamCounters::default();
		let start = counters.take();
		counters.record_fec_status(&block(190, 40)); // 5 % lost, repaired
		counters.record_fec_status(&block(130, 40)); // 35 % lost for good
		counters.record_socket_waits(3, Duration::from_micros(1500));
		counters.record_socket_waits(0, Duration::from_secs(1)); // no wait, not counted
		counters.record_host_queue_drops(16);
		counters.record_idr_request();
		counters.record_reference_invalidation();
		counters.record_audio_underrun();
		counters.record_rtt(3);
		counters.record_rtt(25);
		let window = counters.take().since(&start);
		assert_eq!(
			(
				window.fec_reports,
				window.fec_missing_data_packets,
				window.fec_recovered_blocks,
				window.fec_unrecoverable_blocks
			),
			(2, 80, 1, 1)
		);
		assert_eq!(window.fec_block_data_packets, 400);
		assert_eq!(window.fec_worst_block_loss_permille, 350);
		assert_eq!((window.socket_waits, window.socket_wait_us), (3, 1500));
		assert_eq!(window.host_queue_drops, 16);
		assert_eq!(
			(
				window.idr_requests,
				window.reference_invalidations,
				window.audio_underruns
			),
			(1, 1, 1)
		);
		assert_eq!((window.rtt_samples, window.rtt_sum_ms, window.rtt_max_ms), (2, 28, 25));

		// The next window starts its maxima over; totals keep counting.
		let before = counters.take();
		assert_eq!(before.fec_worst_block_loss_permille, 0);
		assert_eq!(before.rtt_max_ms, 0);
		assert_eq!(before.fec_reports, 2);
		counters.record_rtt(4);
		let next = counters.take().since(&before);
		assert_eq!((next.rtt_samples, next.rtt_max_ms, next.fec_reports), (1, 4, 0));
	}
}
