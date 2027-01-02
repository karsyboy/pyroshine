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
//! (`EncoderBudget`), and there are none while they would need more than an eighth
//! of it, also after the bitrate changed during the stream. Based on Moonshine's.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::rtp::MAX_SHARD_SIZE;

/// A report with at least this share of packets lost counts as loss.
const LOSS_THRESHOLD: f64 = 0.01;
/// How long the repeats go on after the last loss.
const HOLD: Duration = Duration::from_secs(5);
/// A repeat's delay after its original, about.
const REPEAT_DELAY_US: u32 = 5_000;
/// The repeats may need at most this share of the video's bitrate (1 / 8), which
/// is about a tenth of the client's: that also pays for parity and the audio itself.
const REPEAT_SHARE: u64 = 8;
const RTP_HEADER_SIZE: u64 = 12;

/// Whether the running stream repeats its audio packets: the control stream
/// reports loss, and the audio and video encoders follow.
#[derive(Debug)]
pub(crate) struct Repeats {
	started: Instant,
	/// Milliseconds since `started` of the last loss, plus one; 0 for none.
	last_loss: AtomicU64,
	/// What the repeats need, in bit/s; 0 for a client that takes none.
	needed: AtomicU64,
	/// The video's bitrate, which they must fit into, in bit/s.
	video: AtomicU64,
}

impl Default for Repeats {
	fn default() -> Self {
		Self {
			started: Instant::now(),
			last_loss: AtomicU64::new(0),
			needed: AtomicU64::new(0),
			video: AtomicU64::new(0),
		}
	}
}

impl Repeats {
	/// The repeats of a client that takes them, which need `needed` bit/s.
	#[cfg(test)]
	pub(crate) fn for_test(needed: u64) -> Self {
		let repeats = Self::default();
		repeats.begin_epoch(Some(needed));
		repeats
	}

	/// A client's audio starts, whose repeats need `needed` bit/s, if it takes any.
	pub(super) fn begin_epoch(&self, needed: Option<u64>) {
		self.last_loss.store(0, Ordering::Relaxed);
		self.needed.store(needed.unwrap_or(0), Ordering::Relaxed);
	}

	/// The video's bitrate without repeats is `bitrate` bit/s from now on.
	pub(crate) fn fit_into(&self, bitrate: u64) {
		self.video.store(bitrate, Ordering::Relaxed);
	}

	/// `lost` is the share of the client's packets that did not arrive.
	pub(crate) fn report(&self, lost: f64, now: Instant) {
		if lost >= LOSS_THRESHOLD {
			self.last_loss.store(self.at(now) + 1, Ordering::Relaxed);
		}
	}

	fn at(&self, now: Instant) -> u64 {
		now.saturating_duration_since(self.started).as_millis() as u64
	}

	/// What the repeats need now, in bit/s; 0 while there are none.
	pub(crate) fn bitrate(&self, now: Instant) -> u64 {
		let last_loss = self.last_loss.load(Ordering::Relaxed);
		if last_loss == 0 || self.at(now).saturating_sub(last_loss - 1) >= HOLD.as_millis() as u64 {
			return 0;
		}
		let needed = self.needed.load(Ordering::Relaxed);
		let fits = needed.saturating_mul(REPEAT_SHARE) <= self.video.load(Ordering::Relaxed);
		if fits { needed } else { 0 }
	}
}

/// Bit/s that one copy of each audio data packet takes on the wire: the RTP
/// header and the payload as it is sent.
pub(super) fn wire_bitrate(payload_bytes: usize, packet_us: u32) -> u64 {
	(RTP_HEADER_SIZE + payload_bytes as u64) * 8 * 1_000_000 / u64::from(packet_us.max(1))
}

/// The last data packets, to send one of them again.
pub(super) struct Repeater {
	/// As many as lie between an original and its repeat, each with room for any packet.
	recent: Vec<Vec<u8>>,
	/// The oldest of them.
	next: usize,
	due: Vec<u8>,
	repeating: bool,
}

impl Repeater {
	#[cfg(test)]
	pub fn new(packet_us: u32) -> Self {
		Self::with_minimum_distance(packet_us, 1)
	}

	pub fn with_minimum_distance(packet_us: u32, minimum: usize) -> Self {
		let distance = (REPEAT_DELAY_US.div_ceil(packet_us.max(1)) as usize).max(minimum);
		let room = || Vec::with_capacity(MAX_SHARD_SIZE);
		Self {
			recent: (0..distance).map(|_| room()).collect(),
			next: 0,
			due: room(),
			repeating: false,
		}
	}

	/// Keeps `packet`, which is about to go out, and returns the earlier one to
	/// send again now.
	pub fn replace(&mut self, packet: &[u8], repeats: &Repeats) -> Option<&[u8]> {
		std::mem::swap(&mut self.due, &mut self.recent[self.next]);
		self.recent[self.next].clear();
		self.recent[self.next].extend_from_slice(packet);
		self.next = (self.next + 1) % self.recent.len();
		let repeating = repeats.bitrate(Instant::now()) > 0;
		if repeating != self.repeating {
			self.repeating = repeating;
			tracing::debug!(repeating, "Audio packets are sent twice while the client loses packets");
		}
		(repeating && !self.due.is_empty()).then_some(&self.due)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn repeats_need_a_client_that_takes_them_and_recent_loss() {
		let repeats = Repeats::default();
		let start = Instant::now();
		repeats.fit_into(7_000_000);
		repeats.report(0.05, start);
		assert_eq!(repeats.bitrate(start), 0, "the client takes none");
		repeats.begin_epoch(Some(700_000));
		assert_eq!(repeats.bitrate(start), 0, "the last client's loss is not this one's");
		repeats.report(0.005, start);
		assert_eq!(repeats.bitrate(start), 0, "hardly any loss");
		repeats.report(0.02, start);
		assert_eq!(repeats.bitrate(start), 700_000);
		assert_eq!(repeats.bitrate(start + HOLD / 2), 700_000);
		assert_eq!(repeats.bitrate(start + HOLD), 0);
	}

	#[test]
	fn a_repeat_follows_its_original_about_5_ms_later() {
		for (packet_us, distance) in [(5_000, 1), (10_000, 1), (6_250, 1), (2_000, 3), (1_000, 5)] {
			let repeats = Repeats::for_test(1);
			repeats.fit_into(10);
			repeats.report(1.0, Instant::now());
			let mut repeater = Repeater::new(packet_us);
			for n in 0..12u8 {
				let repeat = repeater.replace(&[n; 3], &repeats).map(<[u8]>::to_vec);
				assert_eq!(repeat, n.checked_sub(distance).map(|n| vec![n; 3]), "{packet_us} us");
			}
		}
	}

	#[test]
	fn nothing_is_repeated_without_loss() {
		let repeats = Repeats::for_test(1);
		repeats.fit_into(10);
		let mut repeater = Repeater::new(5_000);
		assert!((0..10).all(|n| repeater.replace(&[n], &repeats).is_none()));
	}

	#[test]
	fn repeats_must_fit_the_bitrate() {
		// Stereo PCM, encrypted: 960 bytes, padded, and 12 of header each 5 ms.
		let pcm = wire_bitrate(960 + 16, 5_000);
		assert_eq!(pcm, 1_580_800);
		assert_eq!(wire_bitrate(960, 5_000), 1_555_200);
		let now = Instant::now();
		let repeats = Repeats::for_test(pcm);
		repeats.report(0.05, now);
		// The bitrate may change while the client loses packets.
		for (bitrate, expected) in [(0, 0), (12_000_000, 0), (13_000_000, pcm), (12_000_000, 0)] {
			repeats.fit_into(bitrate);
			assert_eq!(repeats.bitrate(now), expected, "{bitrate}");
		}
	}
}
