//! What a client asks about the host for its statistics overlay: the media
//! clock, where each picture's time went, and the pipeline's frame rates.
//!
//! Nightjar's `rubylight-protocol` (`control.rs`, `capture_latency.rs`,
//! `pipeline_rates.rs`) defines the messages. All of them are little-endian and
//! answered unreliably: a late report is worth nothing. A client that asks for
//! nothing costs nothing, because the frame statistics are read only while a
//! client wants [`HostTiming`].

use std::time::{Duration, Instant};

use tokio::sync::broadcast::{self, error::TryRecvError};

use crate::session::stream::video::pipeline_rates::{self, RateReports, RatesRequest};
use crate::session::stream::video::{ClientTelemetry, FrameStats, VideoStreamHandle};

/// Clock probe of a client that negotiated `captureTiming` (Vibepollo's
/// extension), and its answer. Foundation Sunshine's 12-byte FEC summary has the
/// probe's type; the length tells them apart.
pub(crate) const CAPTURE_CLOCK_REQUEST: u16 = 0x5510;
pub(crate) const CAPTURE_CLOCK_REPLY: u16 = 0x5511;
/// Rubylight's host timing and clock sync, both ways.
pub(crate) const HOST_TIMING: u16 = 0x5536;
pub(crate) const CLOCK_SYNC: u16 = 0x5537;

const CLOCK_SYNC_VERSION: u8 = 1;
const HOST_TIMING_VERSION: u8 = 1;

/// A client's question for the time on the host's [`MediaClock`].
///
/// [`MediaClock`]: crate::session::stream::video::transport::rtp_clock::MediaClock
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClockProbe {
	/// `client_us`, the client's own time.
	Capture { client_us: u64 },
	/// Version, three reserved bytes, the sequence and the client's time.
	Sync { sequence: u32, client_us: u64 },
}

impl ClockProbe {
	pub(super) fn decode_capture(body: &[u8]) -> Option<Self> {
		let client_us = u64::from_le_bytes(body.try_into().ok()?);
		// Clients drop an answer to time zero.
		(client_us != 0).then_some(Self::Capture { client_us })
	}

	pub(super) fn decode_sync(body: &[u8]) -> Option<Self> {
		let (version, rest) = body.split_first()?;
		if *version != CLOCK_SYNC_VERSION {
			return None;
		}
		Some(Self::Sync {
			sequence: u32::from_le_bytes(rest.get(3..7)?.try_into().ok()?),
			client_us: u64::from_le_bytes(rest.get(7..15)?.try_into().ok()?),
		})
	}

	/// The answer to a probe that arrived at `received`: the client's time, then
	/// when the host got the probe and when it answers. `None` before the video
	/// stream runs, when there is no clock to read.
	pub(super) fn answer(self, telemetry: &ClientTelemetry, received: Instant) -> Option<Message> {
		let received_us = telemetry.clock.micros(received)?;
		let (message_type, mut body, client_us) = match self {
			Self::Capture { client_us } => (CAPTURE_CLOCK_REPLY, Vec::with_capacity(24), client_us),
			Self::Sync { sequence, client_us } => {
				let mut body = Vec::with_capacity(32);
				body.extend([CLOCK_SYNC_VERSION, 0, 0, 0]);
				body.extend(sequence.to_le_bytes());
				(CLOCK_SYNC, body, client_us)
			},
		};
		let sent_us = telemetry.clock.micros(Instant::now())?;
		for time in [client_us, received_us, sent_us.max(received_us)] {
			body.extend(time.to_le_bytes());
		}
		Some(Message { message_type, body })
	}
}

/// A message for the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Message {
	pub(super) message_type: u16,
	pub(super) body: Vec<u8>,
}

impl Message {
	/// Type, length and body, as every control message.
	pub(super) fn as_packet(&self) -> Vec<u8> {
		let mut packet = Vec::with_capacity(4 + self.body.len());
		packet.extend(self.message_type.to_le_bytes());
		packet.extend((self.body.len() as u16).to_le_bytes());
		packet.extend(&self.body);
		packet
	}
}

/// A client turns a kind of report on or off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReportRequest {
	HostTiming(bool),
	Rates(RatesRequest),
}

impl ReportRequest {
	/// Version, flags (bit 0: on), what the client needs of slower games, which
	/// this host does not act on, and a reserved byte.
	pub(super) fn decode_host_timing(body: &[u8]) -> Option<Self> {
		match *body {
			[HOST_TIMING_VERSION, flags, _, _, ..] => Some(Self::HostTiming(flags & 1 != 0)),
			_ => None,
		}
	}

	pub(super) fn decode_rates(body: &[u8]) -> Option<Self> {
		RatesRequest::decode(body).map(Self::Rates)
	}
}

/// Where one picture's time went, in microseconds from its content becoming
/// current ([`FrameStats::content_time`]) to its last packet in the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostTiming {
	frame: u32,
	total: u32,
	/// Until the encoder took the picture.
	queue: u32,
	encode: u32,
	/// First packet to last.
	send: u32,
	content_us: u64,
	/// The parts of `queue`: until the capture, and the color conversion.
	capture: u32,
	convert: u32,
}

impl HostTiming {
	/// `None` for a replay, a frame that was not sent whole, and content older
	/// than the client's epoch.
	fn of(stats: &FrameStats, telemetry: &ClientTelemetry) -> Option<Self> {
		if stats.failed_packet_count + stats.discarded_packet_count != 0 || stats.packet_count == 0 {
			return None;
		}
		let content_us = telemetry.clock.micros(stats.content_time?)?;
		// A client rejects a whole report over one record whose stages exceed
		// its total, so each stage takes at most what the others left.
		let mut left = stats.content_age + stats.total;
		let total = micros(left)?;
		let mut stage = |time: Duration| {
			let time = time.min(left);
			left -= time;
			time
		};
		let capture = stage(stats.content_age);
		let wait = stage(stats.channel_wait + stats.import);
		let convert = stage(stats.convert);
		let encode = stage(stats.submit + stats.encode_wait);
		let send = stage(stats.send);
		Some(Self {
			frame: stats.frame_number,
			total,
			queue: micros(capture + wait + convert)?,
			encode: micros(encode)?,
			send: micros(send)?,
			content_us,
			capture: micros(capture)?,
			convert: micros(convert)?,
		})
	}
}

fn micros(duration: Duration) -> Option<u32> {
	u32::try_from(duration.as_micros()).ok()
}

/// [`HostTiming`] reports to one client.
struct HostTimingReports {
	frames: broadcast::Receiver<FrameStats>,
	due_at: Instant,
}

impl HostTimingReports {
	/// Several pictures share a report. Clients match them to frames they
	/// decoded a moment ago.
	const INTERVAL: Duration = Duration::from_millis(50);
	/// Bytes per record in the trailing block with the absolute time.
	const EXTRA_BYTES: u8 = 16;
	/// Older Nightjar builds drop a message over 644 bytes; this many extended
	/// records take 616.
	const MAX_RECORDS: usize = 17;

	fn new(video: &VideoStreamHandle, now: Instant) -> Self {
		Self {
			frames: video.frame_stats(),
			due_at: now + Self::INTERVAL,
		}
	}

	fn poll(&mut self, telemetry: &ClientTelemetry, now: Instant, messages: &mut Vec<Message>) {
		if now < self.due_at {
			return;
		}
		self.due_at = now + Self::INTERVAL;
		let mut records = Vec::with_capacity(Self::MAX_RECORDS);
		loop {
			match self.frames.try_recv() {
				Ok(stats) => records.extend(HostTiming::of(&stats, telemetry)),
				// The client misses those samples, nothing else.
				Err(TryRecvError::Lagged(_)) => {},
				Err(TryRecvError::Empty | TryRecvError::Closed) => break,
			}
		}
		messages.extend(records.chunks(Self::MAX_RECORDS).map(Self::encode));
	}

	/// Version, count, bytes per trailing entry, reserved; then a record of five
	/// words per picture, then an entry per picture in the same order.
	fn encode(records: &[HostTiming]) -> Message {
		let mut body = Vec::with_capacity(4 + records.len() * (20 + usize::from(Self::EXTRA_BYTES)));
		body.extend([HOST_TIMING_VERSION, records.len() as u8, Self::EXTRA_BYTES, 0]);
		for record in records {
			for word in [record.frame, record.total, record.queue, record.encode, record.send] {
				body.extend(word.to_le_bytes());
			}
		}
		for record in records {
			body.extend(record.content_us.to_le_bytes());
			body.extend(record.capture.to_le_bytes());
			body.extend(record.convert.to_le_bytes());
		}
		Message {
			message_type: HOST_TIMING,
			body,
		}
	}
}

/// The reports the current client asked for. The next client starts without any.
#[derive(Default)]
pub(super) struct ClientReports {
	timing: Option<HostTimingReports>,
	rates: Option<RateReports>,
}

impl ClientReports {
	pub(super) fn request(&mut self, request: ReportRequest, video: &VideoStreamHandle, now: Instant) {
		match request {
			// Nightjar repeats its request when its needs change; keep what waits.
			ReportRequest::HostTiming(true) => {
				self.timing.get_or_insert_with(|| HostTimingReports::new(video, now));
			},
			ReportRequest::HostTiming(false) => self.timing = None,
			ReportRequest::Rates(RatesRequest::Every(interval)) => {
				self.rates = Some(RateReports::new(interval, &video.telemetry().rates, now));
			},
			ReportRequest::Rates(RatesRequest::Stop) => self.rates = None,
		}
	}

	/// When [`Self::due`] has something to do next.
	pub(super) fn due_at(&self) -> Option<Instant> {
		let timing = self.timing.as_ref().map(|timing| timing.due_at);
		let rates = self.rates.as_ref().map(RateReports::due_at);
		timing.into_iter().chain(rates).min()
	}

	/// The reports to send now.
	pub(super) fn due(&mut self, telemetry: &ClientTelemetry, now: Instant) -> Vec<Message> {
		let mut messages = Vec::new();
		if let Some(timing) = &mut self.timing {
			timing.poll(telemetry, now, &mut messages);
		}
		if let Some(report) = self.rates.as_mut().and_then(|rates| rates.poll(&telemetry.rates, now)) {
			messages.push(Message {
				message_type: pipeline_rates::MESSAGE_TYPE,
				body: report.to_vec(),
			});
		}
		messages
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use super::*;
	use crate::session::stream::video::transport::rtp_clock::RtpClock;

	fn word(body: &[u8], at: usize) -> u32 {
		u32::from_le_bytes(body[at..at + 4].try_into().unwrap())
	}

	fn long(body: &[u8], at: usize) -> u64 {
		u64::from_le_bytes(body[at..at + 8].try_into().unwrap())
	}

	fn running() -> (Arc<ClientTelemetry>, Instant) {
		let telemetry = Arc::new(ClientTelemetry::default());
		let start = Instant::now();
		RtpClock::new(telemetry.clock.clone()).reset(start);
		(telemetry, start)
	}

	/// Both probes read the clock the frames' times are on.
	#[test]
	fn clock_probes_are_answered_on_the_media_clock() {
		let (telemetry, start) = running();
		let received = start + Duration::from_micros(500);
		std::thread::sleep(Duration::from_millis(1));

		let probe = ClockProbe::decode_capture(&77u64.to_le_bytes()).unwrap();
		let answer = probe.answer(&telemetry, received).unwrap();
		assert_eq!((answer.message_type, answer.body.len()), (0x5511, 24));
		assert_eq!((long(&answer.body, 0), long(&answer.body, 8)), (77, 500));
		assert!(long(&answer.body, 16) >= 1000);

		let mut sync = vec![1, 0, 0, 0];
		sync.extend(9u32.to_le_bytes());
		sync.extend(88u64.to_le_bytes());
		let probe = ClockProbe::decode_sync(&sync).unwrap();
		let answer = probe.answer(&telemetry, received).unwrap();
		assert_eq!((answer.message_type, answer.body.len()), (0x5537, 32));
		assert_eq!((answer.body[0], word(&answer.body, 4)), (1, 9));
		assert_eq!((long(&answer.body, 8), long(&answer.body, 16)), (88, 500));
		assert!(long(&answer.body, 24) >= 1000);
	}

	#[test]
	fn clock_probes_wait_for_the_video_stream() {
		let telemetry = ClientTelemetry::default();
		let probe = ClockProbe::Capture { client_us: 1 };
		assert_eq!(probe.answer(&telemetry, Instant::now()), None);
	}

	#[test]
	fn unreadable_requests_are_refused() {
		// Foundation Sunshine's FEC summary has the capture probe's type.
		for body in [&[1; 12][..], &[1; 7], &[0; 8], &[]] {
			assert_eq!(ClockProbe::decode_capture(body), None, "{body:?}");
		}
		assert_eq!(ClockProbe::decode_sync(&[1; 15]), None);
		assert_eq!(ClockProbe::decode_sync(&[2; 16]), None);
		assert_eq!(ReportRequest::decode_host_timing(&[1, 1, 0]), None);
		assert_eq!(ReportRequest::decode_host_timing(&[2, 1, 0, 0]), None);
		assert_eq!(
			ReportRequest::decode_host_timing(&[1, 1, 2, 0]),
			Some(ReportRequest::HostTiming(true))
		);
		assert_eq!(
			ReportRequest::decode_host_timing(&[1, 0, 0, 0]),
			Some(ReportRequest::HostTiming(false))
		);
	}

	fn sent(frame_number: u32, content_time: Instant) -> FrameStats {
		let ms = Duration::from_millis;
		FrameStats {
			frame_number,
			content_time: Some(content_time),
			content_age: ms(1),
			channel_wait: ms(2),
			import: ms(1),
			convert: ms(3),
			submit: ms(1),
			encode_wait: ms(4),
			send: ms(5),
			total: ms(20),
			packet_count: 10,
			..FrameStats::default()
		}
	}

	#[test]
	fn host_timing_splits_a_pictures_time_into_stages() {
		let (telemetry, start) = running();
		let timing = HostTiming::of(&sent(7, start + Duration::from_millis(30)), &telemetry).unwrap();
		assert_eq!(
			timing,
			HostTiming {
				frame: 7,
				total: 21_000,
				queue: 7_000,
				encode: 5_000,
				send: 5_000,
				content_us: 30_000,
				capture: 1_000,
				convert: 3_000,
			}
		);
	}

	/// Overlapping measurements must not make a client drop the whole report.
	#[test]
	fn stages_never_exceed_the_total() {
		let (telemetry, start) = running();
		let mut stats = sent(1, start);
		stats.total = Duration::from_millis(6);
		let timing = HostTiming::of(&stats, &telemetry).unwrap();
		assert!(timing.queue + timing.encode + timing.send <= timing.total);
		assert!(timing.capture + timing.convert <= timing.queue);
	}

	#[test]
	fn replays_and_partly_sent_frames_have_no_timing() {
		let (telemetry, start) = running();
		let whole = sent(1, start);
		let replay = FrameStats {
			content_time: None,
			..whole.clone()
		};
		let failed = FrameStats {
			failed_packet_count: 1,
			..whole.clone()
		};
		let discarded = FrameStats {
			packet_count: 0,
			discarded_packet_count: 10,
			..whole.clone()
		};
		for stats in [replay, failed, discarded] {
			assert_eq!(HostTiming::of(&stats, &telemetry), None);
		}
		telemetry.clock.stop();
		assert_eq!(HostTiming::of(&whole, &telemetry), None, "no epoch");
	}

	#[test]
	fn reports_are_batched_within_the_size_every_client_takes() {
		let (telemetry, start) = running();
		let (frames_tx, frames) = broadcast::channel(256);
		let mut reports = ClientReports {
			timing: Some(HostTimingReports { frames, due_at: start }),
			rates: None,
		};
		for frame in 1..=20 {
			frames_tx.send(sent(frame, start)).unwrap();
		}
		let messages = reports.due(&telemetry, start);
		assert_eq!(messages.len(), 2);
		let first = &messages[0].body;
		assert_eq!((first.len(), &first[..4]), (616, &[1, 17, 16, 0][..]));
		assert_eq!(word(first, 4), 1);
		assert_eq!(word(first, 4 + 17 * 20 + 8), 1000, "the first picture's capture stage");
		assert_eq!(messages[1].body[1], 3);

		assert_eq!(reports.due_at(), Some(start + HostTimingReports::INTERVAL));
		assert!(reports.due(&telemetry, start).is_empty(), "not due yet");
		let later = start + HostTimingReports::INTERVAL;
		assert!(reports.due(&telemetry, later).is_empty(), "no pictures, no report");
	}

	#[test]
	fn a_client_turns_reports_on_and_off() {
		let (video, _probe) = VideoStreamHandle::for_test();
		let now = Instant::now();
		let mut reports = ClientReports::default();
		assert_eq!(reports.due_at(), None);
		reports.request(
			ReportRequest::Rates(RatesRequest::Every(Duration::from_secs(1))),
			&video,
			now,
		);
		assert_eq!(reports.due_at(), Some(now + Duration::from_secs(1)));
		reports.request(ReportRequest::HostTiming(true), &video, now);
		assert_eq!(reports.due_at(), Some(now + HostTimingReports::INTERVAL));
		let messages = reports.due(video.telemetry(), now + Duration::from_secs(1));
		assert_eq!(messages.len(), 1);
		assert_eq!(messages[0].as_packet()[..4], [0x3D, 0x55, 28, 0]);
		reports.request(ReportRequest::HostTiming(false), &video, now);
		reports.request(ReportRequest::Rates(RatesRequest::Stop), &video, now);
		assert_eq!(reports.due_at(), None);
	}
}
