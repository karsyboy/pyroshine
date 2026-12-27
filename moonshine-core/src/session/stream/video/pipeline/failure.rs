//! Failure contract at the encoder boundary (ARCH-001).
//!
//! Every frame-level failure says three things the pipeline owner needs:
//! which stage failed, how the stream recovers, and whether GPU work can still
//! read the frame's source buffer. The last answer decides whether the
//! compositor may reuse that buffer's content (`consumed`); the frame's
//! [`SourceLease`](crate::session::capture::frame::SourceLease) keeps the
//! descriptors valid either way.
//!
//! [`FailurePolicy`] applies the recovery, bounds diagnostics and escalates a
//! failure that keeps repeating without any successful frame, so a backend
//! that has stopped working ends the stream instead of looping forever. A
//! conventional encoder that produces nothing is replaced first, for a bounded
//! time ([`Replacements`]).

use std::time::{Duration, Instant};

/// Pipeline stage that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodeStage {
	/// Importing the source DMA-BUF.
	Import,
	/// Converting/scaling the source into the encoder's input.
	Convert,
	/// Submitting encoder work.
	Submit,
	/// Waiting for submitted GPU work.
	Wait,
	/// Reading back the bitstream.
	Readback,
	/// Building transport packets.
	Packetize,
}

/// How the stream continues after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
	/// Drop this frame. The encoder's reference chain is unaffected.
	DropFrame,
	/// Drop this frame and force an IDR: the encoder may have used it as a
	/// reference that the client will never receive.
	RequestIdr,
	/// Drop this frame and the encoder: it has produced nothing for
	/// [`REPLACE_AFTER`], but the device still works, so a new one may.
	/// Only [`FailurePolicy::replacing_encoder`] decides this.
	ReplaceEncoder,
	/// The backend or device cannot produce further frames: stop the stream.
	Terminal,
}

/// Whether GPU work can still read the failed frame's source buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceAccess {
	/// No GPU work reading the source was submitted.
	NotSubmitted,
	/// Submitted reads are known to have completed (a fence/queue wait returned).
	Completed,
	/// Completion cannot be established (e.g. device loss during a wait).
	/// The source's content must not be released for reuse.
	Unknown,
}

#[derive(Clone, Debug)]
pub(crate) struct EncodeFailure {
	pub stage: EncodeStage,
	pub recovery: Recovery,
	pub source: SourceAccess,
	pub message: String,
	/// The GPU device is gone or stopped making progress, so no encoder on it
	/// can continue. Kept apart from `message`, whose wording is the driver's.
	pub device_lost: bool,
}

impl EncodeFailure {
	pub(crate) fn new(
		stage: EncodeStage,
		recovery: Recovery,
		source: SourceAccess,
		message: impl Into<String>,
	) -> Self {
		Self {
			stage,
			recovery,
			source,
			message: message.into(),
			device_lost: false,
		}
	}

	/// Record whether the failure was the loss of the GPU device.
	pub(crate) fn with_device_lost(mut self, device_lost: bool) -> Self {
		self.device_lost = device_lost;
		self
	}

	/// Whether the compositor may reuse the source buffer's content.
	pub(crate) fn releases_source(&self) -> bool {
		self.source != SourceAccess::Unknown
	}
}

impl std::fmt::Display for EncodeFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{:?} failed: {}", self.stage, self.message)
	}
}

/// A failure streak this long, with no successful frame, is treated as a
/// backend failure even if each failure looked recoverable.
const ESCALATE_AFTER_FAILURES: u32 = 300;
const ESCALATE_AFTER: Duration = Duration::from_secs(5);
/// An encoder without a frame for this long, over this many of its own
/// failures, is replaced. A video engine that was reset can take a second to
/// refuse each frame, so the count alone would take minutes.
const REPLACE_AFTER: Duration = Duration::from_secs(2);
const REPLACE_AFTER_FAILURES: u32 = 3;
/// Pauses before each new encoder; the last one repeats. What broke the video
/// engine may go on for a while and break the next encoder, too.
const REPLACEMENT_PAUSES: [Duration; 4] = [
	Duration::ZERO,
	Duration::from_secs(1),
	Duration::from_secs(2),
	Duration::from_secs(4),
];
/// How long new encoders may go on failing before the stream ends.
const GIVE_UP_AFTER: Duration = Duration::from_secs(25);
/// A new encoder that lasts this long and sends this many frames has worked:
/// a later failure starts over.
const PROVEN_AFTER: Duration = Duration::from_secs(10);
const PROVEN_FRAMES: u32 = 10;
/// Repeated failures are summarized at most this often.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Recovery policy and bounded diagnostics for one pipeline loop.
#[derive(Debug, Default)]
pub(crate) struct FailurePolicy {
	consecutive: u32,
	streak_started: Option<Instant>,
	last_log: Option<Instant>,
	suppressed: u64,
	/// Whether the encoder can be replaced instead of ending the stream.
	replaceable: bool,
	/// The encoder's own failures in this streak, and the first one.
	encoder_failures: u32,
	encoder_failing_since: Option<Instant>,
}

impl FailurePolicy {
	/// The policy of an encoder that can be replaced.
	pub(crate) fn replacing_encoder() -> Self {
		Self {
			replaceable: true,
			..Self::default()
		}
	}

	/// Count a failure of the encoder itself; whether it should be replaced.
	/// An import or a conversion that fails says nothing about the encoder.
	fn encoder_is_done(&mut self, failure: &EncodeFailure, now: Instant) -> bool {
		if !self.replaceable
			|| failure.recovery == Recovery::Terminal
			|| !matches!(failure.stage, EncodeStage::Submit | EncodeStage::Readback)
		{
			return false;
		}
		self.encoder_failures = self.encoder_failures.saturating_add(1);
		let since = *self.encoder_failing_since.get_or_insert(now);
		self.encoder_failures >= REPLACE_AFTER_FAILURES && now.saturating_duration_since(since) >= REPLACE_AFTER
	}

	/// Record a failure and return the recovery to apply. Logs the first
	/// failure of a streak, then at most one summary per interval.
	pub(crate) fn record(&mut self, failure: &EncodeFailure, now: Instant) -> Recovery {
		self.consecutive = self.consecutive.saturating_add(1);
		let started = *self.streak_started.get_or_insert(now);
		let recovery = if self.encoder_is_done(failure, now) {
			Recovery::ReplaceEncoder
		} else if failure.recovery != Recovery::Terminal
			&& self.consecutive >= ESCALATE_AFTER_FAILURES
			&& now.saturating_duration_since(started) >= ESCALATE_AFTER
		{
			Recovery::Terminal
		} else {
			failure.recovery
		};
		if recovery == Recovery::Terminal {
			tracing::error!(
				stage = ?failure.stage,
				error = %failure.message,
				consecutive_failures = self.consecutive,
				escalated = failure.recovery != Recovery::Terminal,
				"Video encoder failed permanently; stopping the stream"
			);
		} else if self
			.last_log
			.is_none_or(|last| now.saturating_duration_since(last) >= LOG_INTERVAL)
		{
			tracing::warn!(
				stage = ?failure.stage,
				error = %failure.message,
				recovery = ?recovery,
				consecutive_failures = self.consecutive,
				suppressed_since_last_report = self.suppressed,
				"Video frame failed"
			);
			self.last_log = Some(now);
			self.suppressed = 0;
		} else {
			self.suppressed += 1;
		}
		recovery
	}

	/// A frame completed: end the failure streak.
	pub(crate) fn record_success(&mut self) {
		if self.consecutive != 0 {
			tracing::info!(
				failed_frames = self.consecutive,
				"Video encoding recovered after failed frames"
			);
			self.consecutive = 0;
			self.streak_started = None;
			self.suppressed = 0;
			self.encoder_failures = 0;
			self.encoder_failing_since = None;
		}
	}
}

/// The new encoders of a stream since one last worked.
#[derive(Debug, Default)]
pub(super) struct Replacements {
	/// The first replacement of this run, and the latest.
	run: Option<(Instant, Instant)>,
	in_a_row: usize,
	/// The client's frame count at the latest one.
	frames: u32,
}

impl Replacements {
	/// The encoder stopped working after the client's frame `frames`: how long
	/// to wait before the next one, or `None` to give up.
	pub(super) fn next(&mut self, frames: u32, now: Instant) -> Option<Duration> {
		// A client that reconnected counts from 1 again.
		let sent = frames.checked_sub(self.frames).unwrap_or(frames);
		self.frames = frames;
		let (started, latest) = self.run.unwrap_or((now, now));
		if now.saturating_duration_since(latest) >= PROVEN_AFTER && sent >= PROVEN_FRAMES {
			self.run = None;
			self.in_a_row = 0;
		} else if now.saturating_duration_since(started) >= GIVE_UP_AFTER {
			return None;
		}
		let pause = REPLACEMENT_PAUSES[self.in_a_row.min(REPLACEMENT_PAUSES.len() - 1)];
		self.in_a_row += 1;
		let started = self.run.map_or(now, |(started, _)| started);
		self.run = Some((started, now + pause));
		Some(pause)
	}

	/// Whether the last replacement was too recent to have proven itself.
	pub(super) fn recent(&self, now: Instant) -> bool {
		self.run
			.is_some_and(|(_, latest)| now.saturating_duration_since(latest) < PROVEN_AFTER)
	}

	pub(super) fn in_a_row(&self) -> usize {
		self.in_a_row
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn failure(recovery: Recovery) -> EncodeFailure {
		EncodeFailure::new(EncodeStage::Import, recovery, SourceAccess::NotSubmitted, "test")
	}

	#[test]
	fn terminal_failures_stop_immediately() {
		let mut policy = FailurePolicy::default();
		assert_eq!(
			policy.record(&failure(Recovery::Terminal), Instant::now()),
			Recovery::Terminal
		);
	}

	#[test]
	fn recoverable_failures_keep_their_recovery_until_the_streak_is_futile() {
		let mut policy = FailurePolicy::default();
		let start = Instant::now();
		// Many failures in a short burst stay recoverable (e.g. a format switch).
		for i in 0..ESCALATE_AFTER_FAILURES * 2 {
			let now = start + Duration::from_millis(u64::from(i));
			assert_eq!(policy.record(&failure(Recovery::RequestIdr), now), Recovery::RequestIdr);
		}
		// A long streak with few frames stays recoverable too.
		let mut sparse = FailurePolicy::default();
		for i in 0..10 {
			let now = start + Duration::from_secs(i * 10);
			assert_eq!(sparse.record(&failure(Recovery::DropFrame), now), Recovery::DropFrame);
		}
		// Both thresholds together escalate.
		let late = start + ESCALATE_AFTER;
		assert_eq!(policy.record(&failure(Recovery::DropFrame), late), Recovery::Terminal);
	}

	#[test]
	fn a_successful_frame_resets_the_streak() {
		let mut policy = FailurePolicy::default();
		let start = Instant::now();
		for i in 0..ESCALATE_AFTER_FAILURES {
			policy.record(
				&failure(Recovery::DropFrame),
				start + Duration::from_millis(u64::from(i)),
			);
		}
		policy.record_success();
		assert_eq!(
			policy.record(&failure(Recovery::DropFrame), start + ESCALATE_AFTER * 2),
			Recovery::DropFrame
		);
	}

	fn encoder_failure(stage: EncodeStage) -> EncodeFailure {
		EncodeFailure::new(stage, Recovery::RequestIdr, SourceAccess::Completed, "test")
	}

	/// After a reset of the video engine every frame takes a second to fail.
	#[test]
	fn an_encoder_that_fails_once_a_second_is_replaced_within_seconds() {
		for stage in [EncodeStage::Submit, EncodeStage::Readback] {
			let mut policy = FailurePolicy::replacing_encoder();
			let start = Instant::now();
			let replaced = (0..300)
				.map(Duration::from_secs)
				.find(|&at| policy.record(&encoder_failure(stage), start + at) != Recovery::RequestIdr);
			assert_eq!(replaced, Some(REPLACE_AFTER), "{stage:?}");
		}
	}

	#[test]
	fn a_short_or_foreign_streak_keeps_the_encoder() {
		let start = Instant::now();
		let mut policy = FailurePolicy::replacing_encoder();
		for i in 0..100 {
			let now = start + Duration::from_millis(i * 19);
			assert_eq!(
				policy.record(&encoder_failure(EncodeStage::Submit), now),
				Recovery::RequestIdr
			);
		}
		policy.record_success();
		assert_eq!(
			policy.record(&encoder_failure(EncodeStage::Submit), start + REPLACE_AFTER),
			Recovery::RequestIdr
		);
		// Two failures far apart are no streak of an encoder that is done.
		assert_eq!(
			policy.record(&encoder_failure(EncodeStage::Submit), start + REPLACE_AFTER * 10),
			Recovery::RequestIdr
		);
		// Imports that fail end the stream as before, with the same encoder.
		let mut policy = FailurePolicy::replacing_encoder();
		let recoveries: Vec<_> = (0..ESCALATE_AFTER_FAILURES)
			.map(|i| policy.record(&failure(Recovery::DropFrame), start + ESCALATE_AFTER * i))
			.collect();
		assert_eq!(recoveries.iter().filter(|r| **r != Recovery::DropFrame).count(), 1);
		assert_eq!(recoveries.last(), Some(&Recovery::Terminal));
	}

	#[test]
	fn a_lost_device_is_never_answered_with_a_new_encoder() {
		let mut policy = FailurePolicy::replacing_encoder();
		let start = Instant::now();
		for i in 0..10 {
			let lost = EncodeFailure::new(EncodeStage::Submit, Recovery::Terminal, SourceAccess::Completed, "lost");
			assert_eq!(policy.record(&lost, start + Duration::from_secs(i)), Recovery::Terminal);
		}
	}

	/// The seconds at which encoders are created when each fails `lasts` seconds
	/// after its creation, having sent `frames` frames; and when that ends.
	fn replaced(lasts: u64, frames: u32) -> (Vec<u64>, Option<u64>) {
		let mut replacements = Replacements::default();
		let start = Instant::now();
		let (mut now, mut sent, mut created) = (0, 0, Vec::new());
		while now < 1000 {
			match replacements.next(sent, start + Duration::from_secs(now)) {
				Some(pause) => now += pause.as_secs(),
				None => return (created, Some(now)),
			}
			created.push(now);
			now += lasts;
			sent += frames;
		}
		(created, None)
	}

	#[test]
	fn new_encoders_are_tried_ever_more_slowly_and_not_without_end() {
		assert_eq!(replaced(2, 0), (vec![0, 3, 7, 13, 19, 25], Some(27)));
		// Each sends a few frames before it breaks.
		assert_eq!(replaced(5, 100).1, Some(27));
		// Slow failures are no success, however long they take.
		assert_eq!(replaced(15, 0).1, Some(31));
	}

	#[test]
	fn a_new_encoder_that_lasted_starts_over() {
		let (created, ended) = replaced(60, 3600);
		assert_eq!(ended, None);
		assert!(created.windows(2).all(|pair| pair[1] - pair[0] == 60), "no pause");
		// The client that reconnected meanwhile counts from 1 again.
		let mut replacements = Replacements::default();
		let start = Instant::now();
		assert_eq!(replacements.next(5000, start), Some(Duration::ZERO));
		assert_eq!(replacements.next(600, start + GIVE_UP_AFTER), Some(Duration::ZERO));
	}

	#[test]
	fn only_unknown_completion_retains_the_source() {
		for (source, releases) in [
			(SourceAccess::NotSubmitted, true),
			(SourceAccess::Completed, true),
			(SourceAccess::Unknown, false),
		] {
			let failure = EncodeFailure::new(EncodeStage::Wait, Recovery::Terminal, source, "test");
			assert_eq!(failure.releases_source(), releases);
		}
	}

	#[test]
	fn diagnostics_are_rate_limited() {
		let mut policy = FailurePolicy::default();
		let start = Instant::now();
		for i in 0..100 {
			policy.record(&failure(Recovery::DropFrame), start + Duration::from_millis(i));
		}
		assert_eq!(policy.suppressed, 99, "one report per interval");
		policy.record(&failure(Recovery::DropFrame), start + LOG_INTERVAL);
		assert_eq!(policy.suppressed, 0);
	}
}
