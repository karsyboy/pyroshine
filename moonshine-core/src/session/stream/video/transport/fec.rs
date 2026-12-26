use serde::{Deserialize, Serialize};

use crate::session::stream::audio::Repeats;

/// Server policy for video Reed-Solomon protection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FecMode {
	/// Never emit parity, even when the client requests a minimum.
	Off,
	/// Keep the configured percentage (subject to wire representability).
	#[default]
	Fixed,
	/// Adjust protection from Moonlight's per-block FEC status reports.
	Auto,
}

/// The parity a stream sends: the host's settings, or what its client chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FecPolicy {
	pub mode: FecMode,
	/// The fixed parity, or where automatic parity starts.
	pub percentage: u8,
	pub min: u8,
	pub max: u8,
}

impl FecPolicy {
	pub(crate) fn controller(self, pyrowave: bool) -> FecController {
		FecController::new(self.mode, self.percentage, self.min, self.max, pyrowave)
	}

	/// The parity to take off a stream's bitrate before it starts. Automatic
	/// parity comes off as it changes ([`EncoderBudget`]), so nothing here.
	pub(crate) fn reserved(self) -> u8 {
		match self.mode {
			FecMode::Fixed => self.percentage,
			FecMode::Off | FecMode::Auto => 0,
		}
	}

	/// The same for a client that reports no losses: automatic parity has
	/// nothing to follow, so it stays at the share it starts with.
	pub(crate) fn without_reports(self) -> Self {
		match self.mode {
			FecMode::Auto => Self {
				mode: FecMode::Fixed,
				percentage: self.controller(false).percentage(),
				..self
			},
			FecMode::Off | FecMode::Fixed => self,
		}
	}

	/// The parity a stream cannot go below.
	pub(crate) fn least(self) -> u8 {
		match self.mode {
			FecMode::Off => 0,
			FecMode::Fixed => self.percentage,
			FecMode::Auto => self.min,
		}
	}
}

/// The parity a client asks for (`rlFecPercentage`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FecChoice {
	/// The host's settings.
	#[default]
	Host,
	/// Follow the losses the client reports.
	Auto,
	/// A fixed share, in percent of the data.
	Fixed(u8),
	/// The host's settings for a browser, which reports no losses
	/// ([`FecPolicy::without_reports`]). No client sends this.
	Unreported,
}

impl FecChoice {
	/// The most parity a client gets.
	const MAX: u8 = 50;
	/// The least automatic parity. A client asks for it because its link loses
	/// packets, and the first loss of a clean stretch should cost no frame.
	const AUTO_MIN: u8 = 10;

	/// `host`, `auto` or 0 to 255; `None` for anything else.
	pub(crate) fn parse(value: &str) -> Option<Self> {
		match value {
			"host" => Some(Self::Host),
			"auto" => Some(Self::Auto),
			_ if value.bytes().all(|byte| byte.is_ascii_digit()) => value.parse().ok().map(Self::Fixed),
			_ => None,
		}
	}

	pub(crate) fn policy(self, host: FecPolicy) -> FecPolicy {
		match self {
			Self::Host => host,
			Self::Unreported => host.without_reports(),
			Self::Auto => FecPolicy {
				mode: FecMode::Auto,
				percentage: host.percentage,
				min: Self::AUTO_MIN,
				max: Self::MAX,
			},
			Self::Fixed(share) => FecPolicy {
				mode: FecMode::Fixed,
				percentage: share.min(Self::MAX),
				..host
			},
		}
	}
}

/// What a client's link lost in about a second (control message `0x5539`). It
/// also counts blocks of which nothing arrived, which no [`FrameFecStatus`]
/// reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LossReport {
	pub data_shards: u32,
	pub parity_shards: u32,
	pub missing_shards: u32,
	pub unrecovered_blocks: u16,
}

impl LossReport {
	pub(crate) const MESSAGE_TYPE: u16 = 0x5539;
	/// `FecControlVersion` in `/serverinfo`.
	pub(crate) const VERSION: u32 = 1;

	/// `None` for a report that contradicts itself.
	pub(crate) fn decode(body: &[u8]) -> Option<Self> {
		let body: &[u8; 24] = body.first_chunk()?;
		let word = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
		let report = Self {
			data_shards: word(8),
			parity_shards: word(12),
			missing_shards: word(16),
			unrecovered_blocks: u16::from_le_bytes([body[20], body[21]]),
		};
		let interval_ms = u16::from_le_bytes([body[22], body[23]]);
		(body[0] != 0 && u64::from(report.missing_shards) <= report.shards() && (250..=5000).contains(&interval_ms))
			.then_some(report)
	}

	/// The share that did not arrive.
	pub(crate) fn lost(&self) -> f64 {
		f64::from(self.missing_shards) / self.shards().max(1) as f64
	}

	pub(crate) fn shards(&self) -> u64 {
		u64::from(self.data_shards) + u64::from(self.parity_shards)
	}
}

/// One decoded Sunshine `SS_FRAME_FEC_STATUS` report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameFecStatus {
	pub serial: u64,
	pub frame_index: u32,
	pub highest_received_sequence_number: u16,
	pub next_contiguous_sequence_number: u16,
	pub missing_packets_before_highest: u16,
	pub total_data_packets: u16,
	pub total_parity_packets: u16,
	pub received_data_packets: u16,
	pub received_parity_packets: u16,
	pub fec_percentage: u8,
	pub block_index: u8,
	pub block_count: u8,
}

/// Keeps automatic parity inside the stream's bitrate. The encoder's budget
/// shrinks by the parity's share, so video plus parity stay at the bitrate
/// the client asked for instead of adding to it: parity on a link that is
/// already full would cause the loss it is meant to repair.
///
/// The budget follows a parity raise at once, holds for [`Self::HOLD`] after
/// the last raise, then recovers [`Self::STEP`] points per [`Self::STEP_INTERVAL`].
/// Loss tends to come back in bursts, so the picture stays at one quality
/// through a lossy stretch instead of pumping with each parity change. A
/// clean link keeps automatic parity at zero and the encoder at the full
/// bitrate.
#[derive(Debug)]
pub(crate) struct ParityBudget {
	percent: u8,
	raised_at: Option<std::time::Instant>,
	stepped_at: Option<std::time::Instant>,
}

impl ParityBudget {
	const HOLD: std::time::Duration = std::time::Duration::from_secs(10);
	const STEP: u8 = 2;
	const STEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

	pub(crate) fn new() -> Self {
		Self {
			percent: 0,
			raised_at: None,
			stepped_at: None,
		}
	}

	/// The parity share the encoder budgets for.
	pub(crate) fn percent(&self) -> u8 {
		self.percent
	}

	/// Follow the controller's current `parity`; returns the new budget
	/// percentage when it changed.
	pub(crate) fn update(&mut self, parity: u8, now: std::time::Instant) -> Option<u8> {
		if parity > self.percent {
			self.percent = parity;
			self.raised_at = Some(now);
			self.stepped_at = Some(now);
			return Some(parity);
		}
		let held = self
			.raised_at
			.is_none_or(|raised| now.saturating_duration_since(raised) >= Self::HOLD);
		let due = self
			.stepped_at
			.is_none_or(|stepped| now.saturating_duration_since(stepped) >= Self::STEP_INTERVAL);
		if parity < self.percent && held && due {
			self.percent = self.percent.saturating_sub(Self::STEP).max(parity);
			self.stepped_at = Some(now);
			return Some(self.percent);
		}
		None
	}

	/// Start over for a resumed client, whose controller starts over too.
	pub(crate) fn reset(&mut self) {
		*self = Self::new();
	}

	/// The encoder's share of `bitrate` when `percent` parity rides on top.
	pub(crate) fn video_bitrate(bitrate: usize, percent: u8) -> usize {
		let video = bitrate as u128 * 100 / (100 + u128::from(percent));
		usize::try_from(video).unwrap_or(usize::MAX)
	}
}

/// The encoder's side of [`ParityBudget`]: follows the parity level the
/// packet consumer's [`FecController`] publishes ([`Self::level`]) and the
/// stream's bitrate, and says when the encoder's own bitrate should change.
/// Only automatic FEC is budgeted; with fixed or no FEC the encoder keeps the
/// stream's bitrate. Repeated audio packets are budgeted either way.
#[derive(Debug)]
pub(crate) struct EncoderBudget {
	budget: Option<ParityBudget>,
	level: std::sync::Arc<std::sync::atomic::AtomicU8>,
	cap: u64,
	stale: bool,
	/// Repeated audio packets take their bitrate from the video.
	repeats: std::sync::Arc<Repeats>,
	/// What they took at the last poll.
	repeat_bitrate: u64,
}

impl EncoderBudget {
	/// `initial_parity` is where the consumer's controller starts, so the
	/// first frames are already budgeted for it.
	pub(crate) fn new(mode: FecMode, initial_parity: u8, cap: u64, repeats: std::sync::Arc<Repeats>) -> Self {
		repeats.fit_into(cap);
		Self {
			repeats,
			repeat_bitrate: 0,
			budget: (mode == FecMode::Auto).then(ParityBudget::new),
			level: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(initial_parity)),
			cap,
			stale: true,
		}
	}

	/// Where the packet consumer publishes its controller's parity, once per
	/// frame.
	pub(crate) fn level(&self) -> std::sync::Arc<std::sync::atomic::AtomicU8> {
		self.level.clone()
	}

	pub(crate) fn enabled(&self) -> bool {
		self.budget.is_some()
	}

	/// The stream's bitrate changed (a live request, a resume, a rollback);
	/// the encoder was given `cap` and needs its budget again.
	pub(crate) fn set_cap(&mut self, cap: u64) {
		self.repeats.fit_into(cap);
		self.cap = cap;
		self.stale = true;
	}

	/// A resumed client's controller starts over; so does the budget.
	pub(crate) fn restart(&mut self, cap: u64) {
		if let Some(budget) = self.budget.as_mut() {
			budget.reset();
		}
		self.set_cap(cap);
	}

	/// The bitrate to give the encoder now, when it should change.
	pub(crate) fn poll(&mut self, now: std::time::Instant) -> Option<u64> {
		let repeat_bitrate = self.repeats.bitrate(now);
		let mut changed = repeat_bitrate != self.repeat_bitrate;
		self.repeat_bitrate = repeat_bitrate;
		match self.budget.as_mut() {
			Some(budget) => {
				let level = self.level.load(std::sync::atomic::Ordering::Relaxed);
				changed |= self.stale | budget.update(level, now).is_some();
			},
			// The encoder has the whole bitrate already.
			None => changed |= self.stale && repeat_bitrate > 0,
		}
		self.stale = false;
		if !changed {
			return None;
		}
		let cap = usize::try_from(self.cap.saturating_sub(repeat_bitrate)).unwrap_or(usize::MAX);
		Some(ParityBudget::video_bitrate(cap, self.percent()) as u64)
	}

	pub(crate) fn percent(&self) -> u8 {
		self.budget.as_ref().map_or(0, ParityBudget::percent)
	}

	pub(crate) fn cap(&self) -> u64 {
		self.cap
	}
}

/// Parity controller that raises fast and lowers slowly.
///
/// A block the client could not recover raises protection at once, to the
/// share of the block that was lost plus half again, so a stream may start
/// with little or no parity. Recovered loss raises it in small steps at the
/// end of a sample window. Any loss holds the level for [`Self::hold`] before
/// clean windows lower it again. The packetizer reads the level at the next
/// frame boundary.
pub(crate) struct FecController {
	mode: FecMode,
	current: u8,
	/// Where protection starts, and restarts for a resumed client.
	initial: u8,
	min: u8,
	max: u8,
	/// The configured upper bound; [`Self::limit_max`] lowers `max` below it.
	configured_max: u8,
	window_reports: u32,
	window_missing_data: u32,
	window_recovered_blocks: u32,
	window_unrecoverable_blocks: u32,
	clean_windows: u8,
	/// When the current sample window began. Moonlight reports only frames
	/// that lost packets, so on a clean link no report ever arrives: a window
	/// also ends after [`Self::WINDOW_DURATION`], and one without reports is
	/// the clean window that lets protection decay.
	window_started: std::time::Instant,
	last_serial: u64,
	pyrowave: bool,
	last_max_warning: Option<std::time::Instant>,
	/// Protection is not lowered before this instant: the client lost
	/// packets recently.
	hold_until: Option<std::time::Instant>,
	/// A lost block raised protection since the last [`LossReport`], which
	/// counts that block again.
	raised_since_report: bool,
	/// The protection the last [`LossReport`] asks for. A client that sends
	/// them says what its link loses, so repaired loss no longer raises
	/// protection step by step, and it falls only this far.
	needed: Option<u8>,
}

impl FecController {
	const REPORTS_PER_WINDOW: u32 = 120;
	const WINDOW_DURATION: std::time::Duration = std::time::Duration::from_secs(1);

	/// How long protection stays put after the client reported loss. Loss
	/// comes in bursts; lowering parity between two bursts of one congested
	/// period would leave the second unprotected.
	fn hold(&self) -> std::time::Duration {
		// A frame PyroWave loses is one frame; a predictive codec's loss
		// corrupts every frame up to the next keyframe, so it holds longer.
		std::time::Duration::from_secs(if self.pyrowave { 5 } else { 10 })
	}

	pub(crate) fn new(mode: FecMode, configured: u8, min: u8, max: u8, pyrowave: bool) -> Self {
		let max = max.max(min);
		let current = match mode {
			FecMode::Off => 0,
			FecMode::Fixed => configured,
			FecMode::Auto => configured.clamp(min, max),
		};
		Self {
			mode,
			current,
			initial: current,
			min,
			max,
			configured_max: max,
			window_reports: 0,
			window_missing_data: 0,
			window_recovered_blocks: 0,
			window_unrecoverable_blocks: 0,
			clean_windows: 0,
			window_started: std::time::Instant::now(),
			last_serial: 0,
			pyrowave,
			last_max_warning: None,
			hold_until: None,
			raised_since_report: false,
			needed: None,
		}
	}

	pub(crate) fn percentage(&self) -> u8 {
		self.current
	}

	/// Bound automatic parity by `ceiling` (never below the configured minimum
	/// nor above the configured maximum), e.g. the headroom the host's link
	/// leaves beside the video bitrate. Parity the link cannot carry is
	/// dropped in front of the NIC together with the data it protects. A later
	/// call with a higher ceiling restores the range up to the configured
	/// maximum. Fixed and disabled FEC are left alone.
	pub(crate) fn limit_max(&mut self, ceiling: u8) {
		if self.mode != FecMode::Auto {
			return;
		}
		self.max = self.configured_max.min(ceiling).max(self.min);
		self.current = self.current.min(self.max);
	}

	pub(crate) fn minimum_packets(&self, requested: u32) -> u32 {
		if self.mode == FecMode::Off { 0 } else { requested }
	}

	pub(crate) fn observe(&mut self, report: FrameFecStatus) {
		self.observe_at(report, std::time::Instant::now());
	}

	fn observe_at(&mut self, report: FrameFecStatus, now: std::time::Instant) {
		if self.mode != FecMode::Auto || report.serial == 0 || report.serial == self.last_serial {
			return;
		}
		self.last_serial = report.serial;
		let missing_data = report.total_data_packets.saturating_sub(report.received_data_packets) as u32;
		let usable_parity = report.received_parity_packets as u32;
		self.window_reports += 1;
		self.window_missing_data += missing_data;
		if missing_data > 0 {
			let recovered = missing_data <= usable_parity;
			if !recovered || self.needed.is_none() {
				self.hold_until = Some(now + self.hold());
			}
			if recovered {
				self.window_recovered_blocks += 1;
			} else {
				self.window_unrecoverable_blocks += 1;
				self.raise_for_lost_block(&report, missing_data);
			}
		}
		if self.window_reports >= Self::REPORTS_PER_WINDOW {
			self.finish_window_at(now);
		}
	}

	/// Raise protection at once for a block the client could not recover: to
	/// the share of its data that was lost plus half again, and by a further
	/// step when the frame already carried the current level. Frames sent
	/// before an earlier raise still report the older level and do not
	/// escalate again.
	fn raise_for_lost_block(&mut self, report: &FrameFecStatus, missing_data: u32) {
		let total_data = u32::from(report.total_data_packets).max(1);
		let lost = (missing_data * 100).div_ceil(total_data);
		let target = lost.saturating_add(lost.div_ceil(2)).min(u32::from(u8::MAX)) as u8;
		let previous = self.current;
		let mut raised = self.current.max(target);
		if report.fec_percentage >= self.current {
			raised = raised.max(self.current.saturating_add(if self.pyrowave { 5 } else { 4 }));
		}
		self.current = raised.clamp(self.min, self.max);
		self.clean_windows = 0;
		if self.current != previous {
			self.raised_since_report = true;
			tracing::info!(
				previous_fec_percentage = previous,
				effective_fec_percentage = self.current,
				missing_data_packets = missing_data,
				total_data_packets = report.total_data_packets,
				frame_fec_percentage = report.fec_percentage,
				"Raised automatic video FEC after an unrecoverable block"
			);
		}
	}

	/// Follow the loss of a whole interval: three times its share, because
	/// losses come in bursts, and two points. A lost block no other report
	/// mentioned adds a step. Lowering stays with the clean windows.
	pub(crate) fn observe_interval(&mut self, report: LossReport, now: std::time::Instant) {
		let raised = std::mem::take(&mut self.raised_since_report);
		if self.mode != FecMode::Auto {
			return;
		}
		if report.missing_shards == 0 {
			self.needed = Some(self.min);
			return;
		}
		let previous = self.current;
		let needed = (u64::from(report.missing_shards) * 300).div_ceil(report.shards().max(1)) + 2;
		let needed = u8::try_from(needed).unwrap_or(u8::MAX).clamp(self.min, self.max);
		self.needed = Some(needed);
		if needed >= self.current || report.unrecovered_blocks > 0 {
			self.hold_until = Some(now + self.hold());
			self.clean_windows = 0;
		}
		self.current = self.current.max(needed);
		if report.unrecovered_blocks > 0 && !raised {
			self.current = self.current.max(previous.saturating_add(4));
		}
		self.current = self.current.clamp(self.min, self.max);
		if self.current != previous {
			tracing::info!(
				previous_fec_percentage = previous,
				effective_fec_percentage = self.current,
				missing_packets = report.missing_shards,
				packets = report.shards(),
				unrecovered_blocks = report.unrecovered_blocks,
				"Raised automatic video FEC to the loss the client reported"
			);
		}
	}

	/// End the sample window once [`Self::WINDOW_DURATION`] passed, whether or
	/// not the client reported anything. Called once per frame.
	pub(crate) fn tick(&mut self, now: std::time::Instant) {
		if self.mode == FecMode::Auto && now.saturating_duration_since(self.window_started) >= Self::WINDOW_DURATION {
			self.finish_window_at(now);
		}
	}

	/// Return to the starting protection for a resumed client: the link may
	/// differ, and the frames encoded while no client was attached drew no
	/// reports, which must not have counted as a clean link.
	pub(crate) fn restart(&mut self, now: std::time::Instant) {
		if self.mode == FecMode::Auto {
			self.current = self.initial.clamp(self.min, self.max);
		}
		self.clean_windows = 0;
		self.hold_until = None;
		self.raised_since_report = false;
		self.needed = None;
		self.restart_window(now);
	}

	/// Start a fresh window, discarding partial samples.
	pub(crate) fn restart_window(&mut self, now: std::time::Instant) {
		self.window_reports = 0;
		self.window_missing_data = 0;
		self.window_recovered_blocks = 0;
		self.window_unrecoverable_blocks = 0;
		self.window_started = now;
	}

	fn finish_window_at(&mut self, now: std::time::Instant) {
		let previous = self.current;
		tracing::debug!(
			effective_fec_percentage = self.current,
			reports = self.window_reports,
			missing_data_packets = self.window_missing_data,
			recovered_blocks = self.window_recovered_blocks,
			unrecoverable_blocks = self.window_unrecoverable_blocks,
			"Video FEC feedback window"
		);
		if self.window_unrecoverable_blocks > 0 {
			// Already raised when the report arrived.
			self.clean_windows = 0;
		} else if self.needed.is_none() && (self.window_recovered_blocks >= 3 || self.window_missing_data >= 6) {
			self.current = self.current.saturating_add(2);
			self.clean_windows = 0;
		} else if self.needed.is_none() && (self.window_recovered_blocks > 0 || self.window_missing_data > 0) {
			self.current = self.current.saturating_add(1);
			self.clean_windows = 0;
		} else if self.hold_until.is_some_and(|until| now < until) {
			self.clean_windows = 0;
		} else {
			self.clean_windows = self.clean_windows.saturating_add(1);
			// Intra-only PyroWave tolerates an isolated dropped frame: after the
			// hold it sheds a quarter of its protection above the minimum every
			// clean window (20% reaches 0% in about ten seconds). Predictive
			// codecs keep lowering one point per five clean windows.
			let (clean_windows_before_decay, step) = if self.pyrowave {
				(1, (self.current.saturating_sub(self.min) / 4).max(1))
			} else {
				(5, 1)
			};
			if self.clean_windows >= clean_windows_before_decay {
				let floor = self.needed.unwrap_or(0).min(self.current);
				self.current = self.current.saturating_sub(step).max(floor);
				self.clean_windows = 0;
			}
		}
		self.current = self.current.clamp(self.min, self.max);
		if self.current != previous {
			tracing::info!(
				previous_fec_percentage = previous,
				effective_fec_percentage = self.current,
				missing_data_packets = self.window_missing_data,
				recovered_blocks = self.window_recovered_blocks,
				unrecoverable_blocks = self.window_unrecoverable_blocks,
				"Adjusted automatic video FEC at a frame boundary"
			);
		}
		if self.current == self.max
			&& self.window_unrecoverable_blocks > 0
			&& self
				.last_max_warning
				.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(30))
		{
			tracing::warn!(
				effective_fec_percentage = self.current,
				"Video FEC is at its configured maximum while blocks remain unrecoverable"
			);
			self.last_max_warning = Some(std::time::Instant::now());
		}
		self.restart_window(now);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::{Duration, Instant};

	const SECOND: Duration = FecController::WINDOW_DURATION;

	/// One block of 100 data packets that lost `missing` of them, with
	/// `parity` parity packets received, from a frame sent at `fec` percent.
	fn report(serial: u64, missing: u16, parity: u16, fec: u8) -> FrameFecStatus {
		FrameFecStatus {
			serial,
			total_data_packets: 100,
			received_data_packets: 100 - missing,
			received_parity_packets: parity,
			fec_percentage: fec,
			..Default::default()
		}
	}

	fn auto(initial: u8, min: u8, max: u8, pyrowave: bool, start: Instant) -> FecController {
		let mut controller = FecController::new(FecMode::Auto, initial, min, max, pyrowave);
		controller.restart_window(start);
		controller
	}

	/// Clean one-second windows from `from` through `to` seconds after `start`.
	fn clean_windows(controller: &mut FecController, start: Instant, from: u32, to: u32) {
		for n in from..=to {
			controller.tick(start + SECOND * n);
		}
	}

	#[test]
	fn a_client_chooses_within_bounds() {
		let host = FecPolicy {
			mode: FecMode::Off,
			percentage: 20,
			min: 0,
			max: 25,
		};
		let policy = |value: &str| FecChoice::parse(value).map(|choice| choice.policy(host));
		assert_eq!(policy("host"), Some(host));
		let auto = policy("auto").unwrap();
		assert_eq!((auto.mode, auto.min, auto.max), (FecMode::Auto, 10, 50));
		assert_eq!((auto.reserved(), auto.least()), (0, 10));
		let fixed = policy("30").unwrap();
		assert_eq!((fixed.mode, fixed.reserved(), fixed.least()), (FecMode::Fixed, 30, 30));
		assert_eq!(policy("255").unwrap().percentage, 50);
		for refused in ["", "256", "-1", "+5", "Auto", "20%"] {
			assert_eq!(policy(refused), None, "{refused}");
		}
	}

	fn loss(missing: u32, unrecovered_blocks: u16) -> LossReport {
		LossReport {
			data_shards: 900,
			parity_shards: 100,
			missing_shards: missing,
			unrecovered_blocks,
		}
	}

	#[test]
	fn loss_reports_are_checked() {
		let encode = |version: u8, missing: u32, interval: u16| {
			let mut body = vec![version, 0, 0, 0, 7, 0, 0, 0];
			for word in [900, 100, missing] {
				body.extend_from_slice(&u32::to_le_bytes(word));
			}
			body.extend_from_slice(&2u16.to_le_bytes());
			body.extend_from_slice(&interval.to_le_bytes());
			body
		};
		assert_eq!(LossReport::decode(&encode(1, 30, 1000)), Some(loss(30, 2)));
		assert_eq!(LossReport::decode(&encode(0, 30, 1000)), None);
		assert_eq!(
			LossReport::decode(&encode(1, 1001, 1000)),
			None,
			"more missing than sent"
		);
		assert_eq!(LossReport::decode(&encode(1, 30, 100)), None);
		assert_eq!(LossReport::decode(&encode(1, 30, 1000)[..23]), None);
	}

	#[test]
	fn reported_loss_raises_protection_and_holds_it() {
		let start = Instant::now();
		let mut controller = auto(10, 10, 50, false, start);
		controller.observe_interval(loss(0, 0), start);
		assert_eq!(controller.percentage(), 10);
		// 5% lost: three times that and two points.
		controller.observe_interval(loss(50, 0), start);
		assert_eq!(controller.percentage(), 17);
		// The same loss does not add up, but a block lost to it adds a step.
		controller.observe_interval(loss(50, 0), start);
		assert_eq!(controller.percentage(), 17);
		controller.observe_interval(loss(50, 1), start);
		assert_eq!(controller.percentage(), 21);
		clean_windows(&mut controller, start, 1, 9);
		assert_eq!(controller.percentage(), 21, "held");
		controller.observe_interval(loss(0, 0), start);
		clean_windows(&mut controller, start, 10, 600);
		assert_eq!(controller.percentage(), 10);
		controller.observe_interval(loss(900, 9), start);
		assert_eq!(controller.percentage(), 50);
	}

	/// Steady loss that parity repairs neither adds up nor keeps the level a
	/// burst needed.
	#[test]
	fn repaired_loss_settles_at_what_the_client_needs() {
		let start = Instant::now();
		let mut controller = auto(20, 10, 50, false, start);
		controller.observe_at(report(1, 30, 20, 20), start);
		assert_eq!(controller.percentage(), 45);
		for n in 1..=200u32 {
			let now = start + SECOND * n;
			controller.observe_at(report(u64::from(n) + 1, 4, 20, 45), now);
			controller.observe_interval(loss(40, 0), now);
			controller.tick(now);
		}
		// 4%: three times that and two points.
		assert_eq!(controller.percentage(), 14);
	}

	/// The client reports a lost block at once and counts it again in its
	/// interval.
	#[test]
	fn a_lost_block_raises_protection_once() {
		let start = Instant::now();
		let mut controller = auto(10, 10, 50, false, start);
		controller.observe_at(report(1, 14, 10, 10), start);
		let raised = controller.percentage();
		assert_eq!(raised, 21);
		controller.observe_interval(loss(24, 1), start);
		assert_eq!(controller.percentage(), raised);
		let mut fixed = FecController::new(FecMode::Fixed, 20, 0, 25, false);
		fixed.observe_interval(loss(500, 9), start);
		assert_eq!(fixed.percentage(), 20);
	}

	/// Parity stays inside the bitrate: the encoder's share drops at once
	/// when parity rises, holds through a lossy stretch, then recovers in
	/// small steps.
	#[test]
	fn the_parity_budget_drops_at_once_and_recovers_slowly() {
		assert_eq!(ParityBudget::video_bitrate(700_000_000, 0), 700_000_000);
		assert_eq!(ParityBudget::video_bitrate(700_000_000, 20), 583_333_333);
		assert_eq!(ParityBudget::video_bitrate(1_200_000_000, 20), 1_000_000_000);

		let start = Instant::now();
		let mut budget = ParityBudget::new();
		assert_eq!(budget.update(0, start), None, "a clean link keeps the full bitrate");
		assert_eq!(budget.update(15, start), Some(15));
		assert_eq!(
			budget.update(20, start + SECOND),
			Some(20),
			"a further raise applies at once"
		);

		// The controller already lowered parity; the budget holds for ten
		// seconds after the last raise.
		for second in 2..=10 {
			assert_eq!(budget.update(5, start + SECOND * second), None);
		}
		assert_eq!(budget.update(5, start + SECOND * 11), Some(18));
		assert_eq!(
			budget.update(5, start + SECOND * 11 + SECOND / 2),
			None,
			"one step per second"
		);
		assert_eq!(budget.update(5, start + SECOND * 12), Some(16));
		// Never below the parity still in use.
		for second in 13..=30 {
			budget.update(5, start + SECOND * second);
		}
		assert_eq!(budget.percent(), 5);
		// A raise during the recovery holds again.
		assert_eq!(budget.update(12, start + SECOND * 31), Some(12));
		assert_eq!(budget.update(0, start + SECOND * 35), None);

		budget.reset();
		assert_eq!(budget.percent(), 0);
	}

	/// Every encoder follows the published parity through one helper: only
	/// automatic FEC is budgeted, the first frames are budgeted for the
	/// starting parity, and a new bitrate or a resume applies the budget
	/// again.
	#[test]
	fn the_encoder_budget_follows_the_published_parity_and_bitrate() {
		use std::sync::atomic::Ordering::Relaxed;
		let start = Instant::now();
		let mut fixed = EncoderBudget::new(FecMode::Fixed, 20, 100_000_000, Default::default());
		assert!(!fixed.enabled());
		assert_eq!(fixed.poll(start), None, "fixed parity rides on top, as before");

		let mut budget = EncoderBudget::new(FecMode::Auto, 0, 100_000_000, Default::default());
		assert_eq!(
			budget.poll(start),
			Some(100_000_000),
			"the first frames get the full bitrate"
		);
		assert_eq!(budget.poll(start), None);
		budget.level().store(25, Relaxed);
		assert_eq!(budget.poll(start + SECOND), Some(80_000_000));
		assert_eq!(budget.percent(), 25);

		// A live bitrate change: the encoder was given the new bitrate and
		// needs its budget again.
		budget.set_cap(60_000_000);
		assert_eq!(budget.poll(start + SECOND * 2), Some(48_000_000));
		assert_eq!(budget.cap(), 60_000_000);

		// A resumed client starts over from the controller's level.
		budget.level().store(0, Relaxed);
		budget.restart(60_000_000);
		assert_eq!(budget.poll(start + SECOND * 3), Some(60_000_000));
		assert_eq!(budget.percent(), 0);

		let mut started_high = EncoderBudget::new(FecMode::Auto, 20, 120_000_000, Default::default());
		assert_eq!(
			started_high.poll(start),
			Some(100_000_000),
			"budgeted from the first frame"
		);
	}

	/// Repeated audio packets stay inside the client's bitrate, whatever the FEC.
	#[test]
	fn the_encoder_makes_room_for_repeated_audio() {
		let start = Instant::now();
		for (mode, without) in [(FecMode::Fixed, None), (FecMode::Auto, Some(100_000_000))] {
			let repeats = std::sync::Arc::new(Repeats::for_test(2_000_000));
			let mut budget = EncoderBudget::new(mode, 0, 100_000_000, repeats.clone());
			assert_eq!(budget.poll(start), without);
			repeats.report(0.05, start);
			assert_eq!(budget.poll(start), Some(98_000_000));
			assert_eq!(budget.poll(start), None);
			budget.set_cap(50_000_000);
			assert_eq!(budget.poll(start), Some(48_000_000));
			budget.set_cap(15_000_000);
			assert_eq!(budget.poll(start), Some(15_000_000), "the repeats no longer fit");
			budget.set_cap(100_000_000);
			assert_eq!(budget.poll(start), Some(98_000_000));
			assert_eq!(budget.poll(start + SECOND * 10), Some(100_000_000), "no loss any more");
		}
	}

	#[test]
	fn off_overrides_client_minimum() {
		let controller = FecController::new(FecMode::Off, 20, 0, 25, true);
		assert_eq!(controller.percentage(), 0);
		assert_eq!(controller.minimum_packets(2), 0);
	}

	/// Starting without parity is safe because the first unrecoverable block
	/// raises protection before the next frame, not at the end of a window.
	#[test]
	fn an_unrecoverable_block_raises_protection_at_once() {
		let start = Instant::now();
		let mut fec = auto(0, 0, 20, true, start);
		assert_eq!(fec.percentage(), 0);

		// 3% of the block lost without parity: 3% plus half again.
		fec.observe_at(report(1, 3, 0, 0), start);
		assert_eq!(fec.percentage(), 5);

		// Frames already sent at 0% keep reporting the same loss; they do not
		// raise protection again.
		fec.observe_at(report(2, 3, 0, 0), start);
		fec.observe_at(report(3, 4, 0, 0), start);
		assert_eq!(fec.percentage(), 6, "only the larger loss counts");

		// A frame that carried the current level and still lost a block adds a
		// step on top of what that loss needs.
		fec.observe_at(report(4, 7, 6, 6), start);
		assert_eq!(fec.percentage(), 11);

		// A burst larger than the maximum can repair clamps to the maximum.
		fec.observe_at(report(5, 60, 11, 11), start);
		assert_eq!(fec.percentage(), 20);

		// The window that saw the loss does not raise it a second time.
		fec.tick(start + SECOND);
		assert_eq!(fec.percentage(), 20);
	}

	#[test]
	fn recovered_loss_raises_in_steps_at_the_end_of_a_window() {
		let start = Instant::now();
		let mut fec = auto(5, 0, 25, true, start);
		fec.observe_at(report(1, 1, 2, 5), start);
		assert_eq!(fec.percentage(), 5, "recovered loss waits for the window");
		fec.tick(start + SECOND);
		assert_eq!(fec.percentage(), 6);

		for serial in 2..=4 {
			fec.observe_at(report(serial, 1, 2, 6), start + SECOND);
		}
		fec.tick(start + SECOND * 2);
		assert_eq!(fec.percentage(), 8, "three recovered blocks add two points");
	}

	/// Moonlight sends FEC status only for frames that lost packets, so a
	/// clean link never sends a report: windows also end after one second.
	#[test]
	fn pyrowave_holds_after_loss_then_sheds_protection_quickly() {
		let start = Instant::now();
		let mut fec = auto(0, 0, 20, true, start);
		fec.observe_at(report(1, 10, 0, 0), start);
		assert_eq!(fec.percentage(), 15);

		// Held for five seconds after the loss.
		clean_windows(&mut fec, start, 1, 4);
		assert_eq!(fec.percentage(), 15);

		// Then a quarter of the protection above the minimum per clean window:
		// 15, 12, 9, 7, 6, ... reaches 0% ten windows after the hold.
		clean_windows(&mut fec, start, 5, 5);
		assert_eq!(fec.percentage(), 12);
		clean_windows(&mut fec, start, 6, 7);
		assert_eq!(fec.percentage(), 7);
		clean_windows(&mut fec, start, 8, 14);
		assert_eq!(fec.percentage(), 0);

		// Loss during the decay restarts the hold.
		let mut fec = auto(0, 0, 20, true, start);
		fec.observe_at(report(1, 10, 0, 0), start);
		clean_windows(&mut fec, start, 1, 5);
		assert_eq!(fec.percentage(), 12);
		fec.observe_at(report(2, 1, 2, 12), start + SECOND * 5 + SECOND / 2);
		clean_windows(&mut fec, start, 6, 10);
		assert_eq!(fec.percentage(), 13, "the recovered loss added a point and held it");
		clean_windows(&mut fec, start, 11, 11);
		assert_eq!(fec.percentage(), 10);

		// The decay stops at the configured minimum.
		let mut floored = auto(20, 4, 20, true, start);
		clean_windows(&mut floored, start, 1, 30);
		assert_eq!(floored.percentage(), 4);
	}

	#[test]
	fn conventional_codecs_hold_longer_and_decay_slowly() {
		let start = Instant::now();
		let mut fec = auto(0, 0, 25, false, start);
		fec.observe_at(report(1, 10, 0, 0), start);
		assert_eq!(fec.percentage(), 15);
		clean_windows(&mut fec, start, 1, 10);
		assert_eq!(fec.percentage(), 15, "held for ten seconds");
		clean_windows(&mut fec, start, 11, 15);
		assert_eq!(fec.percentage(), 14, "one point per five clean windows");

		// An unrecoverable block at the current level steps by four.
		fec.observe_at(report(2, 5, 0, 14), start + SECOND * 16);
		assert_eq!(fec.percentage(), 18);
	}

	#[test]
	fn fixed_fec_never_moves_and_resume_restarts_from_the_configured_level() {
		let start = Instant::now();
		let mut fixed = FecController::new(FecMode::Fixed, 20, 0, 25, true);
		fixed.observe_at(report(1, 50, 0, 20), start);
		fixed.tick(start + SECOND * 100);
		assert_eq!(fixed.percentage(), 20);

		// A resumed client starts from the configured protection again, within
		// the link's ceiling, and without the previous client's hold.
		let mut fec = auto(20, 0, 25, true, start);
		fec.observe_at(report(1, 1, 0, 20), start);
		assert_eq!(fec.percentage(), 25);
		fec.restart(start);
		assert_eq!(fec.percentage(), 20);
		fec.tick(start + SECOND);
		assert_eq!(fec.percentage(), 15, "no hold after a restart");
		fec.limit_max(12);
		fec.restart(start);
		assert_eq!(fec.percentage(), 12);
	}

	#[test]
	fn limit_max_bounds_automatic_parity_within_the_configured_range() {
		let start = Instant::now();
		let mut fec = auto(20, 2, 25, true, start);
		fec.limit_max(5);
		assert_eq!(fec.percentage(), 5);
		fec.observe_at(report(1, 10, 0, 5), start);
		assert_eq!(fec.percentage(), 5, "loss cannot raise parity past the link's headroom");
		fec.limit_max(0);
		assert_eq!(fec.percentage(), 2, "the configured minimum still holds");
		fec.limit_max(u8::MAX);
		fec.observe_at(report(2, 10, 0, 2), start);
		assert_eq!(fec.percentage(), 15, "a higher ceiling restores the configured range");

		let mut fixed = FecController::new(FecMode::Fixed, 20, 0, 25, true);
		fixed.limit_max(0);
		assert_eq!(fixed.percentage(), 20);
	}
}
