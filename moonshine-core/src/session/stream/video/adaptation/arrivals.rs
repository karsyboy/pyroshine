//! The client's packet arrival reports (control message `0x5547`).
//!
//! Every video datagram has an id that the client reads without decrypting it: the low 16 bits
//! of the IV counter for encrypted video, the RTP sequence number otherwise. The packet sender
//! notes when it sent each id, its size and its frame ([`SendLog`]). The client reports, for a
//! run of ids, whether and when each arrived ([`ArrivalReport`]).

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

/// Control message type of an arrival report.
pub(crate) const MESSAGE_TYPE: u16 = 0x5547;

/// The unit of a report's arrival offsets, in µs.
pub(crate) const TICK_US: u32 = 4;

/// An entry for a packet that did not arrive.
pub(crate) const NOT_RECEIVED: u16 = 0xFFFF;

/// The largest offset an entry holds (about 262 ms). The client puts it on a packet that arrived
/// later than that after the report's first one, so it gives no arrival time.
pub(crate) const MAX_OFFSET: u16 = 0xFFFE;

/// The most entries a report has.
pub(crate) const MAX_ENTRIES: usize = 480;

/// Flag of a report that does not start where the previous one ended: ids were skipped.
pub(crate) const FLAG_SKIPPED: u8 = 1;

/// A skip of fewer than this many reports' worth of ids counts as loss; a longer one is a stall
/// or a new numbering.
pub(crate) const MAX_GAP_REPORTS: usize = 4;

/// The datagram that an id was last used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
	/// In µs since the log started, low 32 bits.
	pub at: u32,
	/// In bytes.
	pub size: u16,
	/// Numbers the frames as they are sent.
	pub frame: u16,
}

/// The last datagram of each id. The packet sender writes while the control stream reads; a
/// report comes long before an id is used again.
pub(crate) struct SendLog {
	start: Instant,
	times: Box<[AtomicU32]>,
	/// The size in the low half, the frame in the high one.
	datagrams: Box<[AtomicU32]>,
}

impl SendLog {
	/// A log whose clock starts at `start`.
	pub fn starting_at(start: Instant) -> Self {
		Self {
			start,
			times: (0..=u16::MAX).map(|_| AtomicU32::new(0)).collect(),
			datagrams: (0..=u16::MAX).map(|_| AtomicU32::new(0)).collect(),
		}
	}

	/// The id of a datagram, before any decryption.
	pub fn packet_id(datagram: &[u8], encrypted: bool) -> Option<u16> {
		if encrypted {
			Some(u16::from_le_bytes([*datagram.first()?, *datagram.get(1)?]))
		} else {
			Some(u16::from_be_bytes([*datagram.get(2)?, *datagram.get(3)?]))
		}
	}

	/// The datagram `id` of `size` bytes, a part of `frame`, was sent `now`.
	pub fn record(&self, id: u16, size: usize, frame: u16, now: Instant) {
		let at = now.saturating_duration_since(self.start).as_micros() as u32;
		let size = u16::try_from(size).unwrap_or(u16::MAX);
		self.times[usize::from(id)].store(at, Ordering::Relaxed);
		self.datagrams[usize::from(id)].store(u32::from(frame) << 16 | u32::from(size), Ordering::Relaxed);
	}

	pub fn sent(&self, id: u16) -> Sent {
		let datagram = self.datagrams[usize::from(id)].load(Ordering::Relaxed);
		Sent {
			at: self.times[usize::from(id)].load(Ordering::Relaxed),
			size: datagram as u16,
			frame: (datagram >> 16) as u16,
		}
	}
}

/// What a report says about one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
	/// It did not arrive.
	Lost,
	/// It arrived at this time on the client's clock (µs).
	At(u32),
	/// It arrived, too long after the report's first packet for its offset to say when.
	Late,
}

/// One arrival report: a run of ids, every `stride`-th from `base`, and when each arrived.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArrivalReport {
	/// Bit 0 ([`FLAG_SKIPPED`]): the report does not start where the previous one ended.
	pub flags: u8,
	pub base: u16,
	pub stride: u16,
	/// 0 for the stream's first report, then one more for each.
	pub sequence: u32,
	/// The client's clock, in µs (low 32 bits), that the offsets count from.
	pub base_arrival: u32,
	/// Packets that arrived after the report that covered them was sent.
	pub late: u16,
	/// Per entry: the arrival offset in [`TICK_US`] units, [`NOT_RECEIVED`] or [`MAX_OFFSET`].
	pub offsets: Vec<u16>,
}

impl ArrivalReport {
	/// Parses a report: version u8 (1), flags u8, count u16, base u16, stride u16, sequence u32,
	/// base arrival u32, late u16, reserved u16, then `count` offsets (u16), little-endian.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 20 || body[0] == 0 {
			return None;
		}
		let u16_at = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
		let u32_at = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().expect("four bytes"));
		let count = usize::from(u16_at(2));
		let stride = u16_at(6);
		if count == 0 || count > MAX_ENTRIES || stride == 0 || body.len() < 20 + 2 * count {
			return None;
		}
		Some(Self {
			flags: body[1],
			base: u16_at(4),
			stride,
			sequence: u32_at(8),
			base_arrival: u32_at(12),
			late: u16_at(16),
			offsets: (0..count).map(|i| u16_at(20 + 2 * i)).collect(),
		})
	}

	/// The id of each entry, and whether and when it arrived.
	pub(crate) fn entries(&self) -> impl Iterator<Item = (u16, Arrival)> + '_ {
		self.offsets.iter().enumerate().map(|(index, &offset)| {
			let id = self.base.wrapping_add((index as u16).wrapping_mul(self.stride));
			let arrival = match offset {
				NOT_RECEIVED => Arrival::Lost,
				MAX_OFFSET => Arrival::Late,
				offset => Arrival::At(self.base_arrival.wrapping_add(u32::from(offset) * TICK_US)),
			};
			(id, arrival)
		})
	}

	/// The id after the last entry, where the next report starts unless it skips ahead.
	pub(crate) fn next_id(&self) -> u16 {
		self.base
			.wrapping_add((self.offsets.len() as u16).wrapping_mul(self.stride))
	}

	/// Encodes the report, for tests.
	#[cfg(test)]
	pub(crate) fn encode(&self) -> Vec<u8> {
		let mut body = vec![1, self.flags];
		body.extend((self.offsets.len() as u16).to_le_bytes());
		body.extend(self.base.to_le_bytes());
		body.extend(self.stride.to_le_bytes());
		body.extend(self.sequence.to_le_bytes());
		body.extend(self.base_arrival.to_le_bytes());
		body.extend(self.late.to_le_bytes());
		body.extend([0, 0]);
		for offset in &self.offsets {
			body.extend(offset.to_le_bytes());
		}
		body
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_report_parses() {
		let report = ArrivalReport {
			flags: FLAG_SKIPPED,
			base: 65535,
			stride: 1,
			sequence: 9,
			base_arrival: 1000,
			late: 2,
			offsets: vec![0, NOT_RECEIVED, 25, MAX_OFFSET],
		};
		let parsed = ArrivalReport::parse(&report.encode()).unwrap();
		assert_eq!(parsed, report);
		let entries: Vec<_> = parsed.entries().collect();
		assert_eq!(
			entries,
			[
				(65535, Arrival::At(1000)),
				(0, Arrival::Lost),
				(1, Arrival::At(1100)),
				(2, Arrival::Late)
			]
		);
		assert_eq!(parsed.next_id(), 3);
		let mut empty = report.clone();
		empty.offsets.clear();
		assert_eq!(ArrivalReport::parse(&empty.encode()), None);
		assert_eq!(ArrivalReport::parse(&report.encode()[..21]), None);
	}

	#[test]
	fn the_id_comes_from_the_iv_or_the_rtp_sequence() {
		assert_eq!(SendLog::packet_id(&[0x34, 0x12, 0, 0], true), Some(0x1234));
		assert_eq!(SendLog::packet_id(&[0x80, 0x60, 0x12, 0x34], false), Some(0x1234));
		assert_eq!(SendLog::packet_id(&[0], true), None);
	}

	#[test]
	fn the_log_keeps_the_last_datagram_of_an_id() {
		let start = Instant::now();
		let log = SendLog::starting_at(start);
		log.record(7, 1400, 65535, start + std::time::Duration::from_millis(3));
		let sent = Sent {
			at: 3000,
			size: 1400,
			frame: 65535,
		};
		assert_eq!(log.sent(7), sent);
		assert_eq!(log.sent(8).size, 0);
	}
}
