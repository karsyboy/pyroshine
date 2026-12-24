//! Repeated audio packets for clients that take them as recovery
//! (`x-rl-audio.redundancy:1`).
//!
//! A repeat is the same datagram sent again: same sequence number, timestamp and
//! (encrypted) payload, so the client's audio queue drops whichever copy comes
//! second. It goes out a few milliseconds after the original, with a later
//! packet, so a short loss does not take both. The client gives up on a missing
//! packet about 10 ms after its FEC block began, and the delay stays inside that.
//! The audio FEC stays as it is.
//!
//! The client reports no audio loss. Audio and video share the path, so the
//! repeats run while its video reports show loss ([`Repeats::report`]). They stay
//! inside the client's bitrate: the video encoder's share shrinks meanwhile
//! (`EncoderBudget`), and a stream takes repeats at all only when they need at
//! most a tenth of that bitrate. Based on Moonshine's.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A report with at least this share of packets lost counts as loss.
const LOSS_THRESHOLD: f64 = 0.01;
/// How long the repeats go on after the last loss.
const HOLD: Duration = Duration::from_secs(5);
/// A repeat's delay after its original, about.
const REPEAT_DELAY_US: u32 = 5_000;
/// The repeats may need at most this share of the client's bitrate (1 / 10).
const REPEAT_SHARE: u64 = 10;
const RTP_HEADER_SIZE: u64 = 12;

/// Whether the running stream repeats its audio packets: the control stream
/// reports loss, and the audio and video encoders follow.
#[derive(Debug)]
pub(crate) struct Repeats {
	epoch: Instant,
	/// Milliseconds since `epoch` of the last loss, plus one; 0 for none.
	last_loss: AtomicU64,
	/// What the repeats need, in bit/s; 0 for a client that takes none.
	bitrate: AtomicU64,
}

impl Default for Repeats {
	fn default() -> Self {
		Self {
			epoch: Instant::now(),
			last_loss: AtomicU64::new(0),
			bitrate: AtomicU64::new(0),
		}
	}
}

impl Repeats {
	#[cfg(test)]
	pub(crate) fn for_test(bitrate: u64) -> Self {
		let repeats = Self::default();
		repeats.begin_epoch(Some(bitrate));
		repeats
	}

	/// A client's stream starts, whose repeats need `bitrate`, if it takes any.
	pub(super) fn begin_epoch(&self, bitrate: Option<u64>) {
		self.last_loss.store(0, Ordering::Relaxed);
		self.bitrate.store(bitrate.unwrap_or(0), Ordering::Relaxed);
	}

	/// `lost` is the share of the client's packets that did not arrive.
	pub(crate) fn report(&self, lost: f64, now: Instant) {
		if lost >= LOSS_THRESHOLD {
			self.last_loss.store(self.at(now) + 1, Ordering::Relaxed);
		}
	}

	fn at(&self, now: Instant) -> u64 {
		now.saturating_duration_since(self.epoch).as_millis() as u64
	}

	/// What the repeats need now, in bit/s; 0 while there are none.
	pub(crate) fn bitrate(&self, now: Instant) -> u64 {
		match self.last_loss.load(Ordering::Relaxed) {
			0 => 0,
			loss if self.at(now).saturating_sub(loss - 1) >= HOLD.as_millis() as u64 => 0,
			_ => self.bitrate.load(Ordering::Relaxed),
		}
	}
}

/// Bit/s that one copy of each audio data packet takes on the wire: the RTP
/// header and the payload, which AES-CBC pads to whole blocks.
pub(super) fn wire_bitrate(payload_bytes: usize, packet_us: u32, encrypted: bool) -> u64 {
	let payload = payload_bytes as u64;
	let payload = if encrypted { (payload / 16 + 1) * 16 } else { payload };
	(RTP_HEADER_SIZE + payload) * 8 * 1_000_000 / u64::from(packet_us.max(1))
}

/// Whether repeats of `repeat_bitrate` fit in the client's bitrate.
pub(super) fn repeats_fit(repeat_bitrate: u64, client_bitrate: usize) -> bool {
	repeat_bitrate * REPEAT_SHARE <= client_bitrate as u64
}

/// The last data packets, to send one of them again.
pub(super) struct Repeater {
	/// As many as lie between an original and its repeat.
	recent: Vec<Vec<u8>>,
	next: usize,
	due: Vec<u8>,
	repeating: bool,
}

impl Repeater {
	pub fn new(packet_us: u32) -> Self {
		let distance = REPEAT_DELAY_US.div_ceil(packet_us.max(1)).max(1);
		Self {
			recent: vec![Vec::new(); distance as usize],
			next: 0,
			due: Vec::new(),
			repeating: false,
		}
	}

	/// `packet` goes out. Returns the earlier one to send again with it.
	pub fn sent(&mut self, packet: &[u8], repeats: &Repeats) -> Option<&[u8]> {
		std::mem::swap(&mut self.due, &mut self.recent[self.next]);
		self.recent[self.next].clear();
		self.recent[self.next].extend_from_slice(packet);
		self.next = (self.next + 1) % self.recent.len();
		let repeating = repeats.bitrate(Instant::now()) > 0;
		if repeating != self.repeating {
			self.repeating = repeating;
			tracing::info!(repeating, "Audio packets are sent twice while the client loses packets");
		}
		(repeating && !self.due.is_empty()).then_some(&self.due)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn repeats_need_a_client_that_takes_them_and_recent_loss() {
		let start = Instant::now();
		let repeats = Repeats::default();
		repeats.report(0.05, start);
		assert_eq!(repeats.bitrate(start), 0, "the client takes none");
		repeats.begin_epoch(Some(700_000));
		assert_eq!(repeats.bitrate(start), 0, "the last client's loss is not this one's");
		repeats.report(0.005, start);
		assert_eq!(repeats.bitrate(start), 0, "hardly any loss");
		repeats.report(0.02, start);
		assert_eq!(repeats.bitrate(start), 700_000);
		assert_eq!(repeats.bitrate(start + HOLD / 2), 700_000);
		assert_eq!(repeats.bitrate(start + HOLD * 2), 0);
	}

	#[test]
	fn a_repeat_follows_its_original_about_5_ms_later() {
		for (packet_us, distance) in [(5_000, 1), (10_000, 1), (6_250, 1), (2_000, 3), (1_000, 5)] {
			let repeats = Repeats::default();
			repeats.begin_epoch(Some(1));
			repeats.report(1.0, Instant::now());
			let mut repeater = Repeater::new(packet_us);
			for n in 0..12u8 {
				let repeat = repeater.sent(&[n; 3], &repeats).map(<[u8]>::to_vec);
				assert_eq!(repeat, n.checked_sub(distance).map(|n| vec![n; 3]), "{packet_us} us");
			}
		}
	}

	#[test]
	fn nothing_is_repeated_without_loss() {
		let repeats = Repeats::default();
		repeats.begin_epoch(Some(1));
		let mut repeater = Repeater::new(5_000);
		assert!((0..10).all(|n| repeater.sent(&[n], &repeats).is_none()));
	}

	#[test]
	fn repeats_must_fit_the_bitrate() {
		// Stereo PCM, encrypted: 960 bytes, padded, and 12 of header each 5 ms.
		let pcm = wire_bitrate(960, 5_000, true);
		assert_eq!(pcm, 1_580_800);
		assert_eq!(wire_bitrate(960, 5_000, false), 1_555_200);
		assert!(!repeats_fit(pcm, 15_000_000));
		assert!(repeats_fit(pcm, 16_000_000));
	}
}
