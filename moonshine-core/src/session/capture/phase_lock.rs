//! Display phase lock: frames timed to reach the client just before its display latches.
//!
//! A host and a client on fixed refresh run on separate clocks. Without help,
//! the moment a frame becomes ready on the client drifts slowly against the
//! client's display refresh, so each frame waits anywhere from nothing to a
//! whole refresh to be shown, and a frame that lands right at the latch is
//! sometimes shown a refresh late or replaced before it is shown.
//!
//! Nightjar measures, for every frame it is ready to show, its *slack*: the
//! time from "ready" to the next display latch. About twice a second it sends a
//! [`Report`] on the control stream (message `0x5530`) with the early edge of
//! that distribution (its 10th percentile, the *lead*), its spread and the
//! client's refresh period. [`PhaseLock`] turns reports into the interval
//! between refresh ticks of the capture clock: it follows the client's refresh
//! period, and moves the phase so the lead settles at a small safety margin.
//!
//! Under presentation-driven (VRR) pacing there is no refresh tick: each
//! committed frame opens a flip. There the same intervals form a grid of flip
//! slots ([`PhaseLock::flip_slot`]): a frame committed before its slot waits
//! for it, one committed after goes out at once. This is the case of Nightjar's
//! split screen with VRR, where one side is shown at the other side's presents
//! and reports against those.
//!
//! The controller is proportional-integral. Each report replaces the phase
//! shift still to apply with a quarter of the measured error (the report
//! already shows part of the previous shift), capped per report and spread over the
//! next frames in small steps so motion never visibly jumps. A small integral
//! term absorbs the rate difference between the two clocks. Without reports
//! for [`PhaseLock::TIMEOUT`], or on a [`PhaseLockMessage::Release`], the capture clock
//! returns to the host's own nominal interval.

use std::time::{Duration, Instant};

/// Control-stream message type of a phase lock report (client to host).
pub(crate) const REPORT_MESSAGE_TYPE: u16 = 0x5530;
/// Encoded size of a report; longer payloads carry fields of later versions.
pub(crate) const REPORT_BYTES: usize = 16;
/// The wire version this host reads.
const REPORT_VERSION: u8 = 1;

/// Slack statistics of the frames a client showed during one report window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Report {
	/// Frames in the window.
	pub frames: u16,
	/// The client's display refresh period, in nanoseconds of the client's clock.
	pub period_ns: u32,
	/// Slack of the earliest tenth of frames before the latch they are shown
	/// at; negative when they arrived after the latch closest to them.
	pub lead_ns: i32,
	/// Spread of the slack between its 10th and 90th percentile.
	pub spread_ns: u32,
}

/// A decoded phase lock message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhaseLockMessage {
	Report(Report),
	/// The client asks the host to stop following it at once (for example,
	/// it switched to adaptive sync or turned phase lock off).
	Release,
}

impl PhaseLockMessage {
	/// Parses a report body. Little-endian layout: version (u8), reserved
	/// (u8), frames (u16), period (u32), lead (i32), spread (u32). A body of
	/// version 1 with every other byte zero is the release. `None` for an
	/// unknown version, a short body or implausible values (a refresh outside
	/// 24 to 500 Hz, or slack wider than one refresh).
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		if body.len() < REPORT_BYTES || body[0] != REPORT_VERSION {
			return None;
		}
		if body[1..REPORT_BYTES].iter().all(|&byte| byte == 0) {
			return Some(Self::Release);
		}
		let u32_at = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
		let report = Report {
			frames: u16::from_le_bytes([body[2], body[3]]),
			period_ns: u32_at(4),
			lead_ns: u32_at(8) as i32,
			spread_ns: u32_at(12),
		};
		let plausible = (2_000_000..=41_700_000).contains(&report.period_ns)
			&& report.frames > 0
			&& report.lead_ns.unsigned_abs() <= report.period_ns
			&& report.spread_ns <= report.period_ns;
		plausible.then_some(Self::Report(report))
	}
}

/// What the control stream forwards to the capture clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhaseLockUpdate {
	Report(Report),
	/// Release: the client asked for it, or it detached from the session.
	Release,
}

/// What one report did, for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportOutcome {
	/// The capture clock follows the client from now on.
	Engaged(Adjustment),
	/// A report of an established lock.
	Adjusted(Adjustment),
	/// Frames were scattered over the refresh (a busy host or network): the
	/// phase is held and the rate trim kept until frames gather again.
	Scattered,
	/// The client's refresh period is no whole fraction of the stream's frame
	/// interval (50 fps on 60 Hz, or a stream faster than the display), so
	/// there is no phase to hold.
	Incommensurate,
}

/// The controller's response to a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Adjustment {
	/// Measured lead past the target, wrapped into half a refresh; positive
	/// when frames reach the client too early.
	pub error_ns: i64,
	/// Phase shift now pending (later capture when positive).
	pub shift_ns: i64,
	/// Per-frame rate trim on top of the client's refresh period.
	pub trim_ns: i64,
	/// Interval between captures before the shift: client refreshes per frame
	/// times the client's period, plus the trim.
	pub interval_ns: i64,
}

/// An established lock to one client refresh.
#[derive(Clone, Copy, Debug)]
struct Lock {
	/// The host's nominal frame interval this lock was set up for.
	nominal_ns: i64,
	/// Client refresh period from its latest report.
	period_ns: i64,
	/// Client refreshes per captured frame (2 for 60 fps on 120 Hz).
	refreshes: i64,
	/// Per-frame correction for the rate difference between the clocks.
	trim_ns: i64,
	/// Phase shift still to apply, spread over the next frames.
	pending_ns: i64,
	last_report: Instant,
}

/// Host side of phase lock: turns reports into capture intervals.
#[derive(Clone, Debug)]
pub(crate) struct PhaseLock {
	/// Slack the early edge of the distribution keeps before the latch.
	margin_ns: i64,
	lock: Option<Lock>,
	/// Presentation-driven (VRR) pacing: when the next flip is due on the
	/// locked grid; `None` before the first flip of a lock.
	slot: Option<Instant>,
}

impl Default for PhaseLock {
	fn default() -> Self {
		Self::new(Self::DEFAULT_MARGIN_NS)
	}
}

impl PhaseLock {
	/// Room before the latch for decode and network jitter the 10th percentile
	/// does not show.
	pub(crate) const DEFAULT_MARGIN_NS: i64 = 1_500_000;
	/// Without a report for this long, the client is no longer following.
	pub(crate) const TIMEOUT: Duration = Duration::from_secs(3);
	/// Largest change of one frame interval, so motion never visibly stutters.
	const MAX_STEP_NS: i64 = 250_000;
	/// Largest phase move one report asks for: a single odd window cannot
	/// throw the stream far off its place.
	const MAX_REPORT_SHIFT_NS: i64 = 2_000_000;
	/// Share of the error one report corrects (1/4). A client's windows move
	/// together by a millisecond or more on a busy desktop; correcting half
	/// of each passed that noise on to the phase.
	const GAIN_DIVISOR: i64 = 4;
	/// Share of the per-frame error added to the rate trim per report (1/32),
	/// slow enough that window noise does not swing the rate.
	const TRIM_DIVISOR: i64 = 32;
	/// A client period this far from a whole fraction of the nominal interval
	/// (in parts of the nominal interval) is not followed.
	const COMMENSURATE_TOLERANCE: i64 = 50;

	pub(crate) fn new(margin_ns: i64) -> Self {
		Self {
			margin_ns,
			lock: None,
			slot: None,
		}
	}

	/// Whether the capture clock currently follows a client.
	pub(crate) fn locked(&self) -> bool {
		self.lock.is_some()
	}

	/// Returns to the host's own timing.
	pub(crate) fn release(&mut self) {
		self.lock = None;
		self.slot = None;
	}

	/// Whether a lock is held and its client still reports.
	fn active(&self, now: Instant) -> bool {
		self.lock
			.is_some_and(|lock| now.saturating_duration_since(lock.last_report) <= Self::TIMEOUT)
	}

	/// Presentation-driven pacing: the earliest a flip may go out on the
	/// locked grid, or `None` when no grid holds it (no lock, or no flip of
	/// this lock yet) and the rate limiter decides. A flip past its slot goes
	/// out at once, so a source slower than the stream never waits; a faster
	/// one waits for the slot, as the limiter would make it wait for credit.
	/// The grid replaces the limiter: its interval follows the client's
	/// refresh, up to 2 % off the stream's own.
	pub(crate) fn flip_slot(&self, now: Instant) -> Option<Instant> {
		self.slot.filter(|_| self.active(now))
	}

	/// Presentation-driven pacing: a flip (not a heartbeat) went out at `now`.
	/// Opens the grid from it on the first flip of a lock, and moves the next
	/// slot one locked interval on, or past `now` by whole intervals after a
	/// stall. Returns whether the lock just timed out.
	pub(crate) fn flip_delivered(&mut self, nominal: Duration, now: Instant) -> bool {
		if self.lock.is_none() {
			self.slot = None;
			return false;
		}
		let base = self.slot.unwrap_or(now);
		let (interval, timed_out) = self.next_interval(nominal, now);
		self.slot = self.lock.is_some().then(|| next_slot(base, now, interval));
		timed_out
	}

	/// The early edge's target before the latch: the margin, or a quarter of
	/// a wide spread, never more than a third of the refresh.
	fn target_ns(&self, spread_ns: i64, period_ns: i64) -> i64 {
		self.margin_ns.max(spread_ns / 4).min(period_ns / 3)
	}

	/// Applies one client report, for a host whose nominal frame interval is
	/// `nominal`.
	pub(crate) fn on_report(&mut self, report: &Report, nominal: Duration, now: Instant) -> ReportOutcome {
		let outcome = self.apply_report(report, nominal, now);
		if self.lock.is_none() {
			self.slot = None;
		}
		outcome
	}

	fn apply_report(&mut self, report: &Report, nominal: Duration, now: Instant) -> ReportOutcome {
		let period = i64::from(report.period_ns);
		let nominal_ns = duration_ns(nominal);
		let refreshes = (nominal_ns + period / 2) / period.max(1);
		if period <= 0
			|| refreshes == 0
			|| (nominal_ns - refreshes * period).abs() * Self::COMMENSURATE_TOLERANCE > nominal_ns
		{
			self.lock = None;
			return ReportOutcome::Incommensurate;
		}
		let engaged = match self.lock {
			Some(lock) if lock.period_ns == period && lock.nominal_ns == nominal_ns => false,
			_ => {
				// A new client refresh: no trim learned for it yet.
				self.lock = Some(Lock {
					nominal_ns,
					period_ns: period,
					refreshes,
					trim_ns: 0,
					pending_ns: 0,
					last_report: now,
				});
				true
			},
		};
		let margin_target = self.target_ns(i64::from(report.spread_ns), period);
		let lock = self.lock.as_mut().expect("set above");
		lock.last_report = now;
		let spread = i64::from(report.spread_ns);
		if spread > period / 2 {
			lock.pending_ns = 0;
			return ReportOutcome::Scattered;
		}
		let error = wrap_half(i64::from(report.lead_ns) - margin_target, period);
		// Replaced, not added: the report already shows the earlier shift in part.
		let cap = Self::MAX_REPORT_SHIFT_NS.min(period / 4);
		lock.pending_ns = (error / Self::GAIN_DIVISOR).clamp(-cap, cap);
		// The trim learns only near the target: far from it, the error is the
		// initial phase, not the rate difference, and would wind the trim up.
		if !engaged && error.abs() < period / 4 {
			let frames = i64::from(report.frames).max(1);
			let limit = (period * refreshes / 200).max(1);
			lock.trim_ns = (lock.trim_ns + error / frames / Self::TRIM_DIVISOR).clamp(-limit, limit);
		}
		let adjustment = Adjustment {
			error_ns: error,
			shift_ns: lock.pending_ns,
			trim_ns: lock.trim_ns,
			interval_ns: lock.refreshes * lock.period_ns + lock.trim_ns,
		};
		if engaged {
			ReportOutcome::Engaged(adjustment)
		} else {
			ReportOutcome::Adjusted(adjustment)
		}
	}

	/// The interval from this refresh tick to the next, and whether the lock
	/// just timed out. `nominal` is the host's own interval, returned while no
	/// client is followed.
	pub(crate) fn next_interval(&mut self, nominal: Duration, now: Instant) -> (Duration, bool) {
		let Some(lock) = self.lock.as_mut() else {
			return (nominal, false);
		};
		let nominal_ns = duration_ns(nominal);
		let timed_out = now.saturating_duration_since(lock.last_report) > Self::TIMEOUT;
		if timed_out || lock.nominal_ns != nominal_ns {
			// A new stream rate needs a new report before it is followed.
			self.lock = None;
			self.slot = None;
			return (nominal, timed_out);
		}
		let step = lock.pending_ns.clamp(-Self::MAX_STEP_NS, Self::MAX_STEP_NS);
		lock.pending_ns -= step;
		let interval = lock.refreshes * lock.period_ns + lock.trim_ns + step;
		// Bounded by construction (2% off nominal plus a step); the clamp keeps
		// the clock sane whatever a report says.
		let interval = interval.clamp(nominal_ns / 2, nominal_ns * 2);
		(Duration::from_nanos(interval as u64), false)
	}
}

/// The first slot after `previous` on a grid of `interval` that is later than
/// `now`: one interval on, or whole intervals past a stall, keeping the phase.
fn next_slot(previous: Instant, now: Instant, interval: Duration) -> Instant {
	let ideal = previous + interval;
	if ideal > now || interval.is_zero() {
		return ideal;
	}
	let behind = now.duration_since(previous).as_nanos() % interval.as_nanos();
	now + interval - Duration::from_nanos(behind as u64)
}

fn duration_ns(duration: Duration) -> i64 {
	i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

/// Wraps `value` into `(-period / 2, period / 2]`.
fn wrap_half(value: i64, period: i64) -> i64 {
	let wrapped = value.rem_euclid(period);
	if wrapped > period / 2 {
		wrapped - period
	} else {
		wrapped
	}
}

#[cfg(test)]
mod tests;
