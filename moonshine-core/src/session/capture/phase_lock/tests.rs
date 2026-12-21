use super::*;

fn encode(version: u8, frames: u16, period_ns: u32, lead_ns: i32, spread_ns: u32) -> Vec<u8> {
	let mut body = vec![version, 0];
	body.extend(frames.to_le_bytes());
	body.extend(period_ns.to_le_bytes());
	body.extend(lead_ns.to_le_bytes());
	body.extend(spread_ns.to_le_bytes());
	body
}

const P60: u32 = 16_666_667;

#[test]
fn decodes_a_report() {
	assert_eq!(
		PhaseLockMessage::decode(&encode(1, 30, P60, -1_200_000, 400_000)),
		Some(PhaseLockMessage::Report(Report {
			frames: 30,
			period_ns: P60,
			lead_ns: -1_200_000,
			spread_ns: 400_000,
		}))
	);
	// Fields of a later version follow; this host reads its own.
	let mut longer = encode(1, 30, P60, 1_500_000, 0);
	longer.extend([9; 8]);
	assert!(matches!(
		PhaseLockMessage::decode(&longer),
		Some(PhaseLockMessage::Report(Report { lead_ns: 1_500_000, .. }))
	));
}

#[test]
fn decodes_the_release() {
	assert_eq!(
		PhaseLockMessage::decode(&encode(1, 0, 0, 0, 0)),
		Some(PhaseLockMessage::Release)
	);
}

#[test]
fn rejects_malformed_and_implausible_reports() {
	let cases = [
		// Short body, unknown version.
		encode(1, 30, P60, 0, 0)[..15].to_vec(),
		encode(2, 30, P60, 0, 0),
		// Refresh outside 24..=500 Hz.
		encode(1, 30, 1_999_999, 0, 0),
		encode(1, 30, 41_700_001, 0, 0),
		// No frames, or slack wider than one refresh.
		encode(1, 0, P60, 0, 0),
		encode(1, 30, P60, P60 as i32 + 1, 0),
		encode(1, 30, P60, -(P60 as i32) - 1, 0),
		encode(1, 30, P60, 0, P60 + 1),
		// Release with a stray reserved byte is not a release.
		{
			let mut body = encode(1, 0, 0, 0, 0);
			body[1] = 1;
			body
		},
	];
	for body in cases {
		assert_eq!(PhaseLockMessage::decode(&body), None, "{body:?}");
	}
}

fn report(period_ns: u32, lead_ns: i32, spread_ns: u32) -> Report {
	Report {
		frames: 30,
		period_ns,
		lead_ns,
		spread_ns,
	}
}

const NOMINAL_60: Duration = Duration::from_nanos(16_666_666);

#[test]
fn follows_nominal_timing_until_a_report() {
	let mut lock = PhaseLock::default();
	assert_eq!(lock.next_interval(NOMINAL_60, Instant::now()), (NOMINAL_60, false));
}

#[test]
fn early_frames_move_capture_later_in_bounded_steps() {
	let now = Instant::now();
	let mut lock = PhaseLock::default();
	// Frames arrive 9.8 ms before the latch; the target is 1.5 ms.
	let outcome = lock.on_report(&report(P60, 9_800_000, 200_000), NOMINAL_60, now);
	let ReportOutcome::Engaged(adjustment) = outcome else {
		panic!("{outcome:?}");
	};
	assert_eq!(adjustment.error_ns, 8_300_000);
	// A quarter of the error, capped per report.
	assert_eq!(adjustment.shift_ns, PhaseLock::MAX_REPORT_SHIFT_NS);
	let mut moved = 0;
	for _ in 0..20 {
		let (interval, _) = lock.next_interval(NOMINAL_60, now);
		let extra = duration_ns(interval) - i64::from(P60);
		assert!((0..=PhaseLock::MAX_STEP_NS).contains(&extra), "{extra}");
		moved += extra;
	}
	assert_eq!(moved, PhaseLock::MAX_REPORT_SHIFT_NS);
	// Then back to the client's period.
	assert_eq!(
		lock.next_interval(NOMINAL_60, now).0,
		Duration::from_nanos(u64::from(P60))
	);
}

#[test]
fn late_frames_move_capture_earlier() {
	let now = Instant::now();
	let mut lock = PhaseLock::default();
	// Just after the latch: frames miss it and wait a whole refresh.
	let ReportOutcome::Engaged(adjustment) = lock.on_report(&report(P60, -500_000, 200_000), NOMINAL_60, now) else {
		panic!();
	};
	assert_eq!(adjustment.error_ns, -2_000_000);
	assert_eq!(adjustment.shift_ns, -500_000);
	assert!(lock.next_interval(NOMINAL_60, now).0 < Duration::from_nanos(u64::from(P60)));
}

#[test]
fn scattered_frames_hold_the_phase() {
	let now = Instant::now();
	let mut lock = PhaseLock::default();
	lock.on_report(&report(P60, 6_000_000, 200_000), NOMINAL_60, now);
	assert_eq!(
		lock.on_report(&report(P60, 6_000_000, P60 / 2 + 1), NOMINAL_60, now),
		ReportOutcome::Scattered
	);
	assert_eq!(
		lock.next_interval(NOMINAL_60, now).0,
		Duration::from_nanos(u64::from(P60))
	);
}

#[test]
fn locks_to_whole_fractions_of_the_frame_interval_only() {
	let now = Instant::now();
	// 60 fps on 120 Hz: two refreshes a frame.
	let mut lock = PhaseLock::default();
	let p120 = 8_333_333;
	assert!(matches!(
		lock.on_report(&report(p120, 1_500_000, 0), NOMINAL_60, now),
		ReportOutcome::Engaged(Adjustment {
			interval_ns: 16_666_666,
			..
		})
	));
	// 59.94 Hz against 60 fps is followed: the client's rate wins.
	let p5994 = 16_683_350;
	assert!(matches!(
		lock.on_report(&report(p5994, 1_500_000, 0), NOMINAL_60, now),
		ReportOutcome::Engaged(Adjustment {
			interval_ns: 16_683_350,
			..
		})
	));
	// 50 Hz and 30 Hz against 60 fps are not.
	for period in [20_000_000, 33_333_333] {
		assert_eq!(
			lock.on_report(&report(period, 1_500_000, 0), NOMINAL_60, now),
			ReportOutcome::Incommensurate
		);
		assert!(!lock.locked());
		assert_eq!(lock.next_interval(NOMINAL_60, now).0, NOMINAL_60);
	}
}

#[test]
fn release_timeout_and_rate_change_return_to_own_timing() {
	let start = Instant::now();
	let mut lock = PhaseLock::default();
	lock.on_report(&report(16_683_350, 6_000_000, 0), NOMINAL_60, start);
	lock.release();
	assert_eq!(lock.next_interval(NOMINAL_60, start), (NOMINAL_60, false));

	lock.on_report(&report(16_683_350, 6_000_000, 0), NOMINAL_60, start);
	assert_ne!(lock.next_interval(NOMINAL_60, start + PhaseLock::TIMEOUT).0, NOMINAL_60);
	let late = start + PhaseLock::TIMEOUT + Duration::from_millis(1);
	assert_eq!(lock.next_interval(NOMINAL_60, late), (NOMINAL_60, true));
	assert!(!lock.locked());

	lock.on_report(&report(16_683_350, 6_000_000, 0), NOMINAL_60, start);
	let nominal_120 = Duration::from_nanos(8_333_333);
	assert_eq!(lock.next_interval(nominal_120, start), (nominal_120, false));
	assert!(!lock.locked());
}

/// A closed loop: host ticks on its own (drifting) clock, frames reach the
/// client after a jittery delay, the client reports the slack of each window
/// of 30 frames like Nightjar, and reports reach the host a few milliseconds
/// later.
struct Simulation {
	/// Client refresh period (the client clock is the reference).
	period: f64,
	/// Host clock error: a host nanosecond lasts `1 + ppm / 1e6` true ones.
	host_ppm: f64,
	/// Fixed capture-to-ready latency, and the jitter on top (uniform).
	latency: f64,
	jitter: f64,
	/// Initial offset of the client's latch grid.
	latch_phase: f64,
	/// A delay common to a whole report window (uniform, up to this much),
	/// like a busy client or network moving a window's frames together.
	window_noise: f64,
}

/// Reports in send order, and the controller's rate trim after each frame.
struct Trace {
	reports: Vec<Report>,
	trims: Vec<i64>,
	/// Each frame's slack without the per-frame jitter: where the controller
	/// put it.
	phases: Vec<f64>,
}

impl Simulation {
	fn run(&self, nominal: Duration, seconds: f64) -> Trace {
		let start = Instant::now();
		let mut lock = PhaseLock::default();
		let mut rng = 0x2545_f491_u64;
		let mut uniform = move || {
			rng ^= rng << 13;
			rng ^= rng >> 7;
			rng ^= rng << 17;
			(rng >> 11) as f64 / (1u64 << 53) as f64
		};
		let mut capture = 0.0f64;
		let mut window = Vec::new();
		let mut in_flight: std::collections::VecDeque<(f64, Report)> = Default::default();
		let mut reports = Vec::new();
		let mut trims = Vec::new();
		let mut phases = Vec::new();
		let mut window_delay = 0.0;
		while capture < seconds * 1e9 {
			while let Some(&(due, report)) = in_flight.front()
				&& due <= capture
			{
				in_flight.pop_front();
				lock.on_report(&report, nominal, start + Duration::from_nanos(capture as u64));
			}
			if window.is_empty() {
				window_delay = self.window_noise * uniform();
			}
			phases.push((self.latch_phase - capture - self.latency).rem_euclid(self.period));
			let ready = capture + self.latency + window_delay + self.jitter * uniform();
			window.push((self.latch_phase - ready).rem_euclid(self.period));
			if window.len() == 30 {
				let report = summarize(&mut window, self.period);
				in_flight.push_back((ready + 3e6, report));
				reports.push(report);
			}
			let (interval, _) = lock.next_interval(nominal, start + Duration::from_nanos(capture as u64));
			trims.push(lock.lock.map_or(0, |lock| lock.trim_ns));
			capture += interval.as_nanos() as f64 * (1.0 + self.host_ppm / 1e6);
		}
		Trace { reports, trims, phases }
	}
}

/// A client's window summary: slack samples in [0, period) are centred on
/// their cluster (the largest gap between neighbours marks its edge) before
/// the 10th and 90th percentiles are taken, so a cluster straddling the latch
/// reads as slightly late instead of splitting.
fn summarize(window: &mut Vec<f64>, period: f64) -> Report {
	window.sort_by(f64::total_cmp);
	let count = window.len();
	let (mut start, mut widest) = (0, window[0] + period - window[count - 1]);
	for i in 1..count {
		if window[i] - window[i - 1] > widest {
			widest = window[i] - window[i - 1];
			start = i;
		}
	}
	let origin = window[start];
	let mut unwrapped: Vec<f64> = window.iter().map(|&s| (s - origin).rem_euclid(period)).collect();
	unwrapped.sort_by(f64::total_cmp);
	let low = unwrapped[(count - 1) * 10 / 100];
	let high = unwrapped[(count - 1) * 90 / 100];
	let mut lead = (origin + low).rem_euclid(period);
	if lead > period / 2.0 {
		lead -= period;
	}
	window.clear();
	Report {
		frames: count as u16,
		period_ns: period.round() as u32,
		lead_ns: lead.round() as i32,
		spread_ns: (high - low).round() as u32,
	}
}

/// After `settle` reports, every report's early edge stays near the margin.
fn assert_settles(trace: &Trace, settle: usize, tolerance_ns: i32) {
	assert!(trace.reports.len() > settle + 20, "{} reports", trace.reports.len());
	let target = PhaseLock::DEFAULT_MARGIN_NS as i32;
	for (index, report) in trace.reports.iter().enumerate().skip(settle) {
		assert!(
			(report.lead_ns - target).abs() <= tolerance_ns,
			"report {index}: lead {} µs, target {} µs",
			report.lead_ns / 1000,
			target / 1000
		);
	}
}

#[test]
fn converges_from_frames_missing_the_latch_with_drifting_clocks() {
	// Frames start 0.3 ms after the latch on a host clock 300 ppm slow.
	let simulation = Simulation {
		period: 16_666_667.0,
		host_ppm: 300.0,
		latency: 5_000_000.0,
		jitter: 600_000.0,
		window_noise: 0.0,
		latch_phase: 4_700_000.0,
	};
	let trace = simulation.run(NOMINAL_60, 60.0);
	assert!(trace.reports[0].lead_ns < 0, "{:?}", trace.reports[0]);
	// Settled within 10 s, then within 0.4 ms of the margin for 50 s.
	assert_settles(&trace, 20, 400_000);
}

#[test]
fn converges_from_the_far_side_of_the_refresh() {
	// Frames ready half a refresh before the latch, host clock 500 ppm fast.
	let simulation = Simulation {
		period: 16_666_667.0,
		host_ppm: -500.0,
		latency: 7_000_000.0,
		jitter: 1_000_000.0,
		window_noise: 0.0,
		latch_phase: 15_300_000.0,
	};
	let trace = simulation.run(NOMINAL_60, 60.0);
	assert_settles(&trace, 20, 500_000);
}

#[test]
fn converges_on_a_fractional_client_rate() {
	// 60 fps on a 59.94 Hz display drifts a whole refresh every 17 s unlocked.
	let simulation = Simulation {
		period: 16_683_350.0,
		host_ppm: 50.0,
		latency: 4_000_000.0,
		jitter: 400_000.0,
		window_noise: 0.0,
		latch_phase: 0.0,
	};
	let trace = simulation.run(NOMINAL_60, 60.0);
	assert_settles(&trace, 20, 400_000);
}

#[test]
fn converges_at_two_refreshes_per_frame() {
	// 60 fps on 120 Hz: any latch will do.
	let simulation = Simulation {
		period: 8_333_333.0,
		host_ppm: 200.0,
		latency: 6_000_000.0,
		jitter: 500_000.0,
		window_noise: 0.0,
		latch_phase: 3_000_000.0,
	};
	let trace = simulation.run(NOMINAL_60, 60.0);
	assert_settles(&trace, 20, 400_000);
}

#[test]
fn unlocked_frames_drift_through_the_refresh() {
	// The control experiment: the same 59.94 Hz client without phase lock
	// sees its early edge wander across the whole refresh.
	let period = 16_683_350.0;
	let mut leads = Vec::new();
	let mut window = Vec::new();
	let mut capture = 0.0f64;
	while capture < 60e9 {
		window.push((0.0 - (capture + 4e6)).rem_euclid(period));
		if window.len() == 30 {
			leads.push(summarize(&mut window, period).lead_ns);
		}
		capture += duration_ns(NOMINAL_60) as f64;
	}
	let (min, max) = (leads.iter().min().unwrap(), leads.iter().max().unwrap());
	assert!(max - min > 14_000_000, "{min}..{max}");
}

/// A busy client: each report window's frames move together by up to
/// 2.5 ms, on top of 3 ms of per-frame jitter (a 2 to 4 ms spread, as a
/// headless desktop shows). The phase stays put rather than chasing that
/// noise, and the rate trim still learns the clocks' 300 ppm.
#[test]
fn a_noisy_client_does_not_swing_the_phase() {
	let simulation = Simulation {
		period: 16_666_667.0,
		host_ppm: 300.0,
		latency: 6_000_000.0,
		jitter: 3_000_000.0,
		window_noise: 2_500_000.0,
		latch_phase: 3_000_000.0,
	};
	let trace = simulation.run(NOMINAL_60, 120.0);
	// After 20 s.
	let settled = &trace.phases[1200..];
	let mean = settled.iter().sum::<f64>() / settled.len() as f64;
	let deviation = (settled.iter().map(|p| (p - mean).powi(2)).sum::<f64>() / settled.len() as f64).sqrt();
	assert!(deviation < 350_000.0, "phase deviation {deviation:.0} ns");
	let leads = &trace.reports[40..];
	let lead = leads.iter().map(|r| f64::from(r.lead_ns)).sum::<f64>() / leads.len() as f64;
	assert!(
		(lead - PhaseLock::DEFAULT_MARGIN_NS as f64).abs() < 100_000.0,
		"mean lead {lead:.0} ns"
	);
	// A host nanosecond lasting 1.0003 true ones takes 5 µs off each frame.
	let expected = -16_666_666.0 * 300e-6;
	for &trim in &trace.trims[1200..] {
		assert!((trim as f64 - expected).abs() < 4_000.0, "trim {trim} ns");
	}
}

const MS: Duration = Duration::from_millis(1);

#[test]
fn vrr_flips_open_the_grid_and_wait_for_its_slots() {
	let start = Instant::now();
	let mut lock = PhaseLock::default();
	// Without a lock the rate limiter decides.
	assert_eq!(lock.flip_slot(start), None);
	assert!(!lock.flip_delivered(NOMINAL_60, start));
	assert_eq!(lock.flip_slot(start), None);

	lock.on_report(&report(P60, 1_500_000, 0), NOMINAL_60, start);
	// The first flip of the lock opens the grid from itself.
	assert_eq!(lock.flip_slot(start), None);
	let first = start + 2 * MS;
	lock.flip_delivered(NOMINAL_60, first);
	let slot = first + Duration::from_nanos(u64::from(P60));
	assert_eq!(lock.flip_slot(first), Some(slot));
	// A source that commits early waits for the slot, and the grid moves on
	// one interval from the slot, not from the commit.
	lock.flip_delivered(NOMINAL_60, slot);
	assert_eq!(lock.flip_slot(slot), Some(slot + Duration::from_nanos(u64::from(P60))));
}

#[test]
fn vrr_grid_keeps_its_phase_through_a_stall_and_ends_with_the_lock() {
	let start = Instant::now();
	let period = Duration::from_nanos(u64::from(P60));
	let mut lock = PhaseLock::default();
	lock.on_report(&report(P60, 1_500_000, 0), NOMINAL_60, start);
	lock.flip_delivered(NOMINAL_60, start);
	// The source stalls for 3.5 refreshes: the next slot is the grid's next.
	let resumed = start + period * 7 / 2;
	lock.flip_delivered(NOMINAL_60, resumed);
	assert_eq!(lock.flip_slot(resumed), Some(start + period * 4));

	lock.release();
	assert_eq!(lock.flip_slot(resumed), None);

	// Without reports the grid holds no flip, and the next one ends the lock.
	lock.on_report(&report(P60, 1_500_000, 0), NOMINAL_60, start);
	lock.flip_delivered(NOMINAL_60, start);
	let silent = start + PhaseLock::TIMEOUT + MS;
	assert_eq!(lock.flip_slot(silent), None);
	assert!(lock.flip_delivered(NOMINAL_60, silent));
	assert!(!lock.locked());
	assert_eq!(lock.flip_slot(silent), None);
}

/// Presentation-driven pacing in a closed loop: a game paced by frame
/// callbacks commits `render` after each flip, and the flip goes out at its
/// slot (or at once when the commit is past it). Reports come from a client
/// whose latches are another stream's presents, at 60 Hz.
fn run_vrr(render: f64, seconds: f64) -> (Trace, Vec<f64>) {
	let period = 16_666_667.0;
	let start = Instant::now();
	let at = |ns: f64| start + Duration::from_nanos(ns as u64);
	let mut lock = PhaseLock::default();
	let mut flip = 0.0f64;
	let mut window = Vec::new();
	let mut in_flight: std::collections::VecDeque<(f64, Report)> = Default::default();
	let (mut reports, mut trims, mut phases, mut waits) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
	while flip < seconds * 1e9 {
		lock.flip_delivered(NOMINAL_60, at(flip));
		let ready = flip + 6e6;
		phases.push((5e6 - ready).rem_euclid(period));
		window.push((5e6 - ready).rem_euclid(period));
		if window.len() == 30 {
			let report = summarize(&mut window, period);
			in_flight.push_back((ready + 3e6, report));
			reports.push(report);
		}
		trims.push(lock.lock.map_or(0, |lock| lock.trim_ns));
		let commit = flip + render;
		while let Some(&(due, report)) = in_flight.front()
			&& due <= commit
		{
			in_flight.pop_front();
			lock.on_report(&report, NOMINAL_60, at(due));
		}
		// Before the first lock, the stream rate limits the flips.
		let slot = lock
			.flip_slot(at(commit))
			.map_or(flip + duration_ns(NOMINAL_60) as f64, |slot| {
				slot.duration_since(start).as_nanos() as f64
			});
		waits.push((slot - commit).max(0.0));
		flip = commit.max(slot);
	}
	(Trace { reports, trims, phases }, waits)
}

#[test]
fn vrr_flips_of_a_fast_source_converge_on_the_grid() {
	let (trace, waits) = run_vrr(4e6, 60.0);
	assert_settles(&trace, 20, 400_000);
	// The game waits for its slot, as it waited for the limiter.
	assert!(
		waits[1200..].iter().all(|&wait| wait > 10e6),
		"{:?}",
		&waits[1200..1210]
	);
}

#[test]
fn vrr_flips_of_a_slow_source_never_wait() {
	// 22 ms a frame (45 fps) on a 60 FPS stream: every commit is past its slot.
	let (_, waits) = run_vrr(22e6, 30.0);
	assert!(waits.iter().all(|&wait| wait == 0.0));
}
