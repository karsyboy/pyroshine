//! Frame rates of the pipeline's stages, for a client's statistics overlay
//! (Nightjar's control message `0x553D`, both ways; its
//! `rubylight-protocol::pipeline_rates` is the reference).
//!
//! Ported from Moonshine's `nightjar` branch (37a24abe).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Control message type of the request and the report.
pub(crate) const MESSAGE_TYPE: u16 = 0x553D;
/// `PipelineRatesVersion` in `/serverinfo`, and the version of a report.
pub(crate) const VERSION: u8 = 1;
pub(crate) const REPORT_BYTES: usize = 28;

/// The report intervals a client may ask for.
const INTERVALS_MS: std::ops::RangeInclusive<u16> = 500..=10_000;

/// Frame counts of one stream, from its start. Each is a relaxed add where the
/// event already happens.
#[derive(Debug, Default)]
pub(crate) struct PipelineCounters {
	/// Frames the application or desktop presented, counted by the capture
	/// backend (`CaptureSender::note_source_frame`).
	source: Arc<AtomicU64>,
	captured: AtomicU64,
	submitted: AtomicU64,
	sent: AtomicU64,
	repeated: AtomicU64,
}

impl PipelineCounters {
	pub(crate) fn new(source: Arc<AtomicU64>) -> Self {
		Self {
			source,
			..Self::default()
		}
	}

	/// The pipeline received a captured frame.
	pub(crate) fn captured(&self) {
		self.captured.fetch_add(1, Relaxed);
	}

	/// The encoder took a frame with new content.
	pub(crate) fn submitted(&self) {
		self.submitted.fetch_add(1, Relaxed);
	}

	/// The encoder took the last frame again.
	pub(crate) fn repeated(&self) {
		self.repeated.fetch_add(1, Relaxed);
	}

	/// All of an encoded frame's packets went to the socket.
	pub(crate) fn sent(&self) {
		self.sent.fetch_add(1, Relaxed);
	}

	/// In the order of a report's rates.
	pub(crate) fn counts(&self) -> [u64; 5] {
		[
			&*self.source,
			&self.captured,
			&self.submitted,
			&self.sent,
			&self.repeated,
		]
		.map(|count| count.load(Relaxed))
	}
}

/// What a client asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RatesRequest {
	Every(Duration),
	Stop,
}

impl RatesRequest {
	/// Little-endian: version u8, enabled u8 (0 or 1), interval u16 in ms.
	/// `None` for a request this host does not read.
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		let [version, enabled, low, high, ..] = *body else {
			return None;
		};
		let interval = u16::from_le_bytes([low, high]);
		match (version, enabled) {
			(0, _) => None,
			(_, 0) => Some(Self::Stop),
			(_, 1) if INTERVALS_MS.contains(&interval) => Some(Self::Every(Duration::from_millis(interval.into()))),
			_ => None,
		}
	}
}

/// The reports to one client.
pub(crate) struct RateReports {
	interval: Duration,
	/// The current window's start and the counts then.
	since: (Instant, [u64; 5]),
}

impl RateReports {
	pub(crate) fn new(interval: Duration, counters: &PipelineCounters, now: Instant) -> Self {
		Self {
			interval,
			since: (now, counters.counts()),
		}
	}

	pub(crate) fn due_at(&self) -> Instant {
		self.since.0 + self.interval
	}

	/// The report of the window that ended, if one did.
	pub(crate) fn poll(&mut self, counters: &PipelineCounters, now: Instant) -> Option<[u8; REPORT_BYTES]> {
		if now < self.due_at() {
			return None;
		}
		let counts = counters.counts();
		let (started, before) = std::mem::replace(&mut self.since, (now, counts));
		Some(encode_report(now.duration_since(started), &before, &counts))
	}
}

/// Frames per second of each stage in millihertz, in the order of a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rates(pub [u32; 5]);

impl Rates {
	/// From the [`PipelineCounters::counts`] at both ends of `window`.
	pub(crate) fn between(window: Duration, before: &[u64; 5], after: &[u64; 5]) -> Self {
		let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX).max(1);
		Self(std::array::from_fn(|stage| {
			let millihertz = after[stage].saturating_sub(before[stage]).saturating_mul(1_000_000) / window_ms;
			// u32::MAX would mean that the host cannot count the stage.
			u32::try_from(millihertz).unwrap_or(u32::MAX).min(u32::MAX - 1)
		}))
	}
}

/// Little-endian: version u8, flags u8 (bit 0: shorter than the interval, never
/// so here), reserved u16, window u32 in ms, then the five rates as u32 in mHz.
fn encode_report(window: Duration, before: &[u64; 5], after: &[u64; 5]) -> [u8; REPORT_BYTES] {
	let window_ms = u32::try_from(window.as_millis()).unwrap_or(u32::MAX).max(1);
	let mut report = [0; REPORT_BYTES];
	report[0] = VERSION;
	report[4..8].copy_from_slice(&window_ms.to_le_bytes());
	let Rates(rates) = Rates::between(window, before, after);
	for (rate, field) in rates.iter().zip(report[8..].as_chunks_mut::<4>().0) {
		*field = rate.to_le_bytes();
	}
	report
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn requests_parse_as_nightjar_encodes_them() {
		assert_eq!(
			RatesRequest::decode(&[1, 1, 0xE8, 0x03]),
			Some(RatesRequest::Every(Duration::from_secs(1)))
		);
		assert_eq!(RatesRequest::decode(&[1, 0, 0, 0]), Some(RatesRequest::Stop));
		for unreadable in [
			&[1, 1, 100, 0][..],
			&[0, 1, 0xE8, 0x03],
			&[1, 2, 0xE8, 0x03],
			&[1, 1, 0xE8],
		] {
			assert_eq!(RatesRequest::decode(unreadable), None, "{unreadable:?}");
		}
	}

	#[test]
	fn reports_carry_each_stages_rate_over_the_window() {
		let source = Arc::new(AtomicU64::new(1000));
		let counters = PipelineCounters::new(source.clone());
		let start = Instant::now();
		let mut reports = RateReports::new(Duration::from_secs(1), &counters, start);
		assert_eq!(reports.poll(&counters, start + Duration::from_millis(999)), None);
		source.fetch_add(120, Relaxed);
		for _ in 0..60 {
			counters.captured();
			counters.submitted();
			counters.sent();
		}
		counters.repeated();
		counters.sent();
		let report = reports.poll(&counters, start + Duration::from_secs(1)).unwrap();
		let field = |at: usize| u32::from_le_bytes(report[at..at + 4].try_into().unwrap());
		assert_eq!(report[..4], [1, 0, 0, 0]);
		assert_eq!(field(4), 1000);
		assert_eq!([8, 12, 16, 20, 24].map(field), [120_000, 60_000, 60_000, 61_000, 1000]);

		// The next window counts from this report.
		assert_eq!(reports.poll(&counters, start + Duration::from_millis(1500)), None);
		let idle = reports.poll(&counters, start + Duration::from_secs(3)).unwrap();
		assert_eq!(idle[4..8], 2000u32.to_le_bytes());
		assert!(idle[8..].iter().all(|byte| *byte == 0));
	}
}
