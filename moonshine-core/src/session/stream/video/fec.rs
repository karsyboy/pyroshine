use serde::{Deserialize, Serialize};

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

/// Deliberately small step controller. Decisions are made only after a complete
/// sample window and are consumed by the packetizer at the next frame boundary.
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
}

impl FecController {
	const REPORTS_PER_WINDOW: u32 = 120;
	const WINDOW_DURATION: std::time::Duration = std::time::Duration::from_secs(1);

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
		if self.mode != FecMode::Auto || report.serial == 0 || report.serial == self.last_serial {
			return;
		}
		self.last_serial = report.serial;
		let missing_data = report.total_data_packets.saturating_sub(report.received_data_packets) as u32;
		let usable_parity = report.received_parity_packets as u32;
		self.window_reports += 1;
		self.window_missing_data += missing_data;
		if missing_data > 0 {
			if missing_data <= usable_parity {
				self.window_recovered_blocks += 1;
			} else {
				self.window_unrecoverable_blocks += 1;
			}
		}
		if self.window_reports >= Self::REPORTS_PER_WINDOW {
			self.finish_window();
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

	fn finish_window(&mut self) {
		self.finish_window_at(std::time::Instant::now());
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
			self.current = self.current.saturating_add(if self.pyrowave { 5 } else { 4 });
			self.clean_windows = 0;
		} else if self.window_recovered_blocks >= 3 || self.window_missing_data >= 6 {
			self.current = self.current.saturating_add(2);
			self.clean_windows = 0;
		} else if self.window_recovered_blocks > 0 || self.window_missing_data > 0 {
			self.current = self.current.saturating_add(1);
			self.clean_windows = 0;
		} else {
			self.clean_windows = self.clean_windows.saturating_add(1);
			// Intra-only PyroWave can tolerate an isolated dropped frame, so its
			// clean-link overhead decays sooner than predictive codecs.
			let clean_windows_before_decay = if self.pyrowave { 2 } else { 5 };
			if self.clean_windows >= clean_windows_before_decay {
				self.current = self.current.saturating_sub(1);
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

	#[test]
	fn limit_max_bounds_automatic_parity_within_the_configured_range() {
		let mut fec = FecController::new(FecMode::Auto, 20, 2, 25, true);
		fec.limit_max(5);
		assert_eq!(fec.percentage(), 5);
		for serial in 1..=FecController::REPORTS_PER_WINDOW as u64 {
			fec.observe(report(serial, 10, 0));
		}
		assert_eq!(fec.percentage(), 5, "loss cannot raise parity past the link's headroom");
		fec.limit_max(0);
		assert_eq!(fec.percentage(), 2, "the configured minimum still holds");
		fec.limit_max(u8::MAX);
		for serial in 200..200 + FecController::REPORTS_PER_WINDOW as u64 {
			fec.observe(report(serial, 10, 0));
		}
		assert_eq!(fec.percentage(), 7, "a higher ceiling restores the configured range");

		let mut fixed = FecController::new(FecMode::Fixed, 20, 0, 25, true);
		fixed.limit_max(0);
		assert_eq!(fixed.percentage(), 20);
	}

	fn report(serial: u64, missing: u16, parity: u16) -> FrameFecStatus {
		FrameFecStatus {
			serial,
			total_data_packets: 100,
			received_data_packets: 100 - missing,
			received_parity_packets: parity,
			..Default::default()
		}
	}

	#[test]
	fn off_overrides_client_minimum() {
		let controller = FecController::new(FecMode::Off, 20, 0, 25, true);
		assert_eq!(controller.percentage(), 0);
		assert_eq!(controller.minimum_packets(2), 0);
	}

	#[test]
	fn automatic_fec_reacts_and_decays_with_hysteresis() {
		let mut controller = FecController::new(FecMode::Auto, 5, 0, 25, true);
		for serial in 1..=120 {
			controller.observe(report(serial, 3, 1));
		}
		assert_eq!(controller.percentage(), 10);
		for serial in 121..=240 {
			controller.observe(report(serial, 0, 0));
		}
		assert_eq!(controller.percentage(), 10);
		for serial in 241..=360 {
			controller.observe(report(serial, 0, 0));
		}
		assert_eq!(controller.percentage(), 9);
	}

	/// Moonlight sends FEC status only for frames that lost packets. Windows
	/// used to end only after 120 reports, so a clean link never completed one
	/// and parity stayed at its starting 20% for the whole stream.
	#[test]
	fn automatic_fec_decays_on_a_link_that_reports_nothing() {
		let start = std::time::Instant::now();
		let mut controller = FecController::new(FecMode::Auto, 20, 0, 25, true);
		controller.restart_window(start);
		let second = FecController::WINDOW_DURATION;
		// Within a window nothing changes.
		controller.tick(start + second / 2);
		assert_eq!(controller.percentage(), 20);
		// PyroWave sheds 1% per two clean windows.
		for n in 1..=4 {
			controller.tick(start + second * n);
		}
		assert_eq!(controller.percentage(), 18);
		for n in 5..=60 {
			controller.tick(start + second * n);
		}
		assert_eq!(controller.percentage(), 0);

		// A window with an unrecoverable block still raises protection when
		// it ends by time, before 120 reports arrive.
		controller.observe(report(1, 10, 0));
		controller.tick(start + second * 61);
		assert_eq!(controller.percentage(), 5);

		// Conventional codecs decay over five clean windows; fixed FEC never moves.
		let mut conventional = FecController::new(FecMode::Auto, 10, 0, 25, false);
		conventional.restart_window(start);
		for n in 1..=5 {
			conventional.tick(start + second * n);
		}
		assert_eq!(conventional.percentage(), 9);
		let mut fixed = FecController::new(FecMode::Fixed, 20, 0, 25, true);
		fixed.tick(start + second * 100);
		assert_eq!(fixed.percentage(), 20);

		// A resumed client starts from the configured protection again, within
		// the link's ceiling.
		controller.restart(start);
		assert_eq!(controller.percentage(), 20);
		controller.limit_max(12);
		controller.restart(start);
		assert_eq!(controller.percentage(), 12);
	}

	#[test]
	fn automatic_fec_is_clamped() {
		let mut controller = FecController::new(FecMode::Auto, 24, 5, 25, true);
		for serial in 1..=240 {
			controller.observe(report(serial, 10, 0));
		}
		assert_eq!(controller.percentage(), 25);
	}
}
