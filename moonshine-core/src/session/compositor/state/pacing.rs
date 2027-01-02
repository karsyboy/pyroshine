//! When to capture, and when clients may draw their next frame.

use crate::session::compositor::capture::PublishedCapture;
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::Mode;
use smithay::reexports::calloop::{Idle, RegistrationToken, timer};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use std::time::{Duration, Instant};

use super::MoonshineCompositor;
use super::callback_delay::CallbackDelay;
use crate::session::capture::CapturePacing;
use crate::session::capture::phase_lock::{PhaseLock, PhaseLockUpdate, ReportOutcome};
use crate::session::compositor::capture::{
	CaptureCadence, CaptureSchedule, CaptureTrigger, DemandOpportunity, PresentationLimiter,
};

/// Whether throttled frame callbacks are due `elapsed` after the last ones, at
/// `rate` per second on a refresh grid of `refresh`. Ticks land on the grid,
/// so half an interval of early arrival is allowed; otherwise a rate dividing
/// the stream rate would skip an extra tick.
fn detached_callbacks_due(elapsed: Duration, rate: u32, refresh: Duration) -> bool {
	elapsed >= Duration::from_secs_f64(1.0 / f64::from(rate.max(1))).saturating_sub(refresh / 2)
}

/// Whether the next frame of an application that presented at `last`,
/// `between` after the frame before, is due too soon after `now` for another
/// capture in between: within three quarters of a stream `interval`. A frame
/// that is a quarter late is no longer waited for.
fn frame_imminent(last: Instant, between: Option<Duration>, interval: Duration, now: Instant) -> bool {
	between.is_some_and(|between| {
		let next = last + between;
		now + interval * 3 / 4 > next && now < next + interval / 4
	})
}

/// When captures happen: on fixed refresh slots, or with the application's own
/// presentation for a client that requested VRR.
pub(crate) struct CapturePacer {
	/// Fixed refresh-slot capture, or presentation-driven capture for a client
	/// that requested VRR presentation (see [`CapturePacing`]).
	pub(in crate::session::compositor) mode: CapturePacing,
	/// Deadline of the refresh slot being serviced. The refresh timer is the
	/// only capture clock: callbacks and capture opportunities share it.
	pub(in crate::session::compositor) next_refresh_at: Instant,
	/// Refresh deadline sampled by the capture currently being attempted.
	pub(super) deadline: Instant,
	/// The trigger of the capture currently being attempted.
	pub(super) trigger: CaptureTrigger,
	pub(super) schedule: CaptureSchedule,
	pub(super) cadence: CaptureCadence,
	/// Incremented by every client surface commit. A deferred slot may only be
	/// completed while it is unchanged, i.e. before any client answers the
	/// slot's frame callbacks with newer content.
	pub(in crate::session::compositor) commit_generation: u64,
	/// Commits of the focused application surface, for cadence diagnostics only.
	source_commit_generation: u64,
	/// Latch time of the newest content change not yet captured. VRR captures
	/// are stamped with it, so the RTP timeline follows the source cadence.
	pub(super) content_changed_at: Option<Instant>,
	/// Latch time of the application's newest frame not yet captured, for
	/// diagnostics only. Unlike `content_changed_at`, a held flip keeps it.
	game_latched_at: Option<Instant>,
	/// The application's last frame, captured or not, and the time between its
	/// last two.
	last_game_frame: Option<(Instant, Option<Duration>)>,

	/// VRR: limits flips (capture opportunity plus frame callbacks) to the
	/// negotiated rate.
	pub(super) limiter: PresentationLimiter,
	/// VRR: last flip, the reference for the idle heartbeat.
	last_flip_at: Option<Instant>,
	/// VRR: an idle callback will run the requested flip.
	flip_idle: Option<Idle<'static>>,
	/// VRR: a flip postponed by the limiter is waiting on this timer.
	flip_timer: Option<RegistrationToken>,
	/// VRR: when the oldest unserved flip was requested.
	flip_requested_at: Option<Instant>,
	/// VRR: a flip had no consumer credit; demand captures the newest scene.
	pub(super) flip_pending: bool,

	/// `[compositor] detached_frame_rate`; `0` disables the throttle.
	detached_frame_rate: u32,
	/// When frame callbacks last went out while throttled.
	last_detached_callbacks: Instant,
	/// Frame callbacks are currently throttled (logged on change).
	callbacks_throttled: bool,

	/// `[compositor] late_frame_callbacks`: when the focused game may draw.
	pub(super) callback_delay: CallbackDelay,
	/// The focused game's callbacks wait for this timer.
	pub(super) held_callbacks: Option<RegistrationToken>,
	/// VRR: the flip being run was held by the rate limit or the locked grid.
	flip_held: bool,

	/// The client's display phase lock: it steers the refresh timer under
	/// fixed pacing, and holds flips to its grid under VRR pacing.
	phase_lock: PhaseLock,
}

impl CapturePacer {
	pub(super) fn new(
		refresh: Duration,
		detached_frame_rate: u32,
		late_frame_callbacks: bool,
		log_stats: bool,
	) -> Self {
		let now = Instant::now();
		Self {
			mode: CapturePacing::Fixed,
			next_refresh_at: now,
			deadline: now,
			trigger: CaptureTrigger::Refresh,
			schedule: Default::default(),
			cadence: CaptureCadence::new(log_stats),
			commit_generation: 0,
			source_commit_generation: 0,
			content_changed_at: None,
			game_latched_at: None,
			last_game_frame: None,
			limiter: PresentationLimiter::new(refresh),
			last_flip_at: None,
			flip_idle: None,
			flip_timer: None,
			flip_requested_at: None,
			flip_pending: false,
			detached_frame_rate,
			last_detached_callbacks: now,
			callbacks_throttled: false,
			callback_delay: CallbackDelay::new(late_frame_callbacks),
			held_callbacks: None,
			flip_held: false,
			phase_lock: PhaseLock::default(),
		}
	}

	pub(super) fn is_vrr(&self) -> bool {
		self.mode == CapturePacing::Vrr
	}

	/// A refresh tick or flip wanted a capture the consumer has no credit for.
	pub(super) fn defer_capture(&mut self) {
		if self.is_vrr() {
			// Demand captures the newest scene once the consumer is
			// ready; the flip's frame callbacks are not withheld.
			self.flip_pending = true;
			self.cadence.pending_flips += 1;
		} else {
			// The consumer may still accept this slot's content before
			// any client commits again; it never gets a second slot.
			self.schedule.defer(self.deadline, self.commit_generation);
			self.cadence.deferred_slots += 1;
		}
	}

	/// The application's next frame is ready to be captured.
	pub(in crate::session::compositor) fn game_latched(&mut self, now: Instant) {
		self.game_latched_at = Some(now);
		self.callback_delay.latched(now);
		let interval = self
			.last_game_frame
			.map(|(last, _)| now.saturating_duration_since(last));
		self.last_game_frame = Some((now, interval));
	}

	/// A capture opportunity that lets clients draw again: tell the callback
	/// delay whether the game's frame was there in time.
	pub(super) fn judge_game_frame(&mut self) {
		let held = match self.trigger {
			CaptureTrigger::Refresh => true,
			CaptureTrigger::Presentation => self.flip_held,
			CaptureTrigger::Heartbeat => false,
			CaptureTrigger::DeferredSlot | CaptureTrigger::Pending => return,
		};
		self.callback_delay.capture_opportunity(held);
	}

	/// When the next capture may happen at the earliest, seen from `now`.
	pub(super) fn next_opportunity(&self, now: Instant, interval: Duration) -> Instant {
		if self.is_vrr() {
			let slot = self.phase_lock.flip_slot(now);
			slot.unwrap_or_else(|| self.limiter.next_delivery(now))
		} else if self.next_refresh_at > now {
			self.next_refresh_at
		} else {
			// During a tick, before the timer moved on.
			self.next_refresh_at + interval
		}
	}

	/// Whether the idle heartbeat at `now` leaves the capture to the
	/// application's next frame. A drawn cursor that moves makes every
	/// heartbeat a capture; for a game a little slower than the stream it came
	/// just before the game's own frame, which then waited behind it, and the
	/// stream went above its rate.
	pub(super) fn game_frame_imminent(&self, now: Instant) -> bool {
		self.trigger == CaptureTrigger::Heartbeat
			&& self
				.last_game_frame
				.is_some_and(|(last, interval)| frame_imminent(last, interval, self.limiter.interval(), now))
	}

	/// How long the application's newest frame has waited for a capture at `now`.
	pub(super) fn latch_to_capture(&self, now: Instant) -> Option<Duration> {
		self.game_latched_at.map(|at| now.saturating_duration_since(at))
	}

	/// Content time of the capture being attempted, carried to the RTP timeline.
	/// Fixed pacing samples the scene as of its refresh deadline; VRR pacing uses
	/// the latch time of the newest captured content (or now for a cursor or
	/// keepalive capture), never later than the capture itself.
	pub(super) fn source_time(&self) -> Instant {
		match self.mode {
			CapturePacing::Fixed => self.deadline,
			CapturePacing::Vrr => {
				let now = Instant::now();
				self.content_changed_at.map_or(now, |at| at.min(now))
			},
		}
	}
}

impl MoonshineCompositor {
	/// One refresh interval of the virtual output.
	pub(super) fn refresh_interval(&self) -> Duration {
		refresh_interval_for(self.output.current_mode())
	}

	/// Service producer lifecycle on a refresh tick that publishes no capture.
	/// Frame callbacks allow the game to commit its newest buffer. Presentation
	/// feedback for skipped commits is discarded, never reported as displayed.
	pub(super) fn service_uncaptured_frame(&mut self) {
		self.let_clients_draw(None);
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		for window in self.space.elements() {
			window.take_presentation_feedback(
				&mut feedback,
				|_, _| Some(self.output.clone()),
				|_, _| wp_presentation_feedback::Kind::empty(),
			);
		}
		// Dropping feedback sends wp_presentation_feedback.discarded.
		drop(feedback);
		if let Err(error) = self.display_handle.flush_clients() {
			tracing::error!(%error, "Failed to flush uncaptured frame callbacks");
		}
	}

	/// Refresh tick for `deadline`: the only capture clock and the only source
	/// of frame callbacks. A capture, when admitted, precedes the callbacks.
	pub fn refresh_tick(&mut self, deadline: Instant) {
		if self.pacing.schedule.begin_tick() && self.stats.enabled {
			self.pacing.cadence.expired_slots += 1;
		}
		self.pacing.deadline = deadline;
		self.pacing.trigger = CaptureTrigger::Refresh;
		self.render_and_export(true);
	}

	/// Apply the output's pacing. Even a resume with identical VRR settings
	/// needs a fresh limiter and cannot inherit an old pending flip.
	pub(crate) fn set_capture_pacing(&mut self, pacing: CapturePacing) {
		let changed = pacing != self.pacing.mode;
		if !changed && pacing == CapturePacing::Fixed {
			return;
		}
		self.pacing.mode = pacing;
		self.pacing.callback_delay.reset();
		self.pacing.schedule.begin_tick();
		// A lock belongs to the client epoch and pacing it was learned under.
		self.release_phase_lock("capture pacing changed");
		self.pacing.limiter.set_interval(self.refresh_interval());
		self.pacing.last_flip_at = None;
		self.pacing.content_changed_at = None;
		self.pacing.flip_requested_at = None;
		self.pacing.flip_pending = false;
		if let Some(idle) = self.pacing.flip_idle.take() {
			idle.cancel();
		}
		if let Some(timer) = self.pacing.flip_timer.take() {
			self.handle.remove(timer);
		}
		// Whatever is on screen now is the first content of the new pacing.
		self.screen_dirty = true;
		if changed {
			tracing::info!(capture_pacing = pacing.as_str(), "Capture pacing changed");
		}
	}

	/// Applies a display phase lock update from the control stream.
	/// `nominal` is the refresh timer's own interval.
	pub(in crate::session::compositor) fn follow_phase_lock(
		&mut self,
		update: PhaseLockUpdate,
		nominal: Duration,
		now: Instant,
	) {
		let report = match update {
			PhaseLockUpdate::Release => {
				self.release_phase_lock("client released it");
				return;
			},
			PhaseLockUpdate::Report(report) => report,
		};
		let us = |ns: i64| ns as f64 / 1000.0;
		match self.pacing.phase_lock.on_report(&report, nominal, now) {
			ReportOutcome::Engaged(adjustment) => tracing::info!(
				client_period_us = us(report.period_ns.into()),
				interval_us = us(adjustment.interval_ns),
				lead_us = us(report.lead_ns.into()),
				shift_us = us(adjustment.shift_ns),
				"Display phase lock engaged: capture follows the client's refresh"
			),
			ReportOutcome::Adjusted(adjustment) => tracing::debug!(
				lead_us = us(report.lead_ns.into()),
				spread_us = us(report.spread_ns.into()),
				error_us = us(adjustment.error_ns),
				shift_us = us(adjustment.shift_ns),
				trim_ns = adjustment.trim_ns,
				interval_us = us(adjustment.interval_ns),
				"Display phase lock report"
			),
			ReportOutcome::Scattered => tracing::debug!(
				spread_us = us(report.spread_ns.into()),
				"Display phase lock report too scattered; holding phase"
			),
			ReportOutcome::Incommensurate => tracing::debug!(
				client_period_us = us(report.period_ns.into()),
				nominal_us = us(nominal.as_nanos() as i64),
				"Display phase lock not applicable: the client's refresh does not divide the stream rate"
			),
		}
	}

	fn release_phase_lock(&mut self, reason: &'static str) {
		if self.pacing.phase_lock.locked() {
			self.pacing.phase_lock.release();
			tracing::info!(
				reason,
				"Display phase lock released: capture back on the host's own timing"
			);
		}
	}

	/// The refresh timer's next interval: `nominal`, or the phase-locked one.
	pub(in crate::session::compositor) fn phase_locked_interval(
		&mut self,
		nominal: Duration,
		now: Instant,
	) -> Duration {
		let (interval, timed_out) = self.pacing.phase_lock.next_interval(nominal, now);
		if timed_out {
			tracing::info!("Display phase lock released: no client report within 3 s");
		}
		interval
	}

	/// Content changed at `at` (a latched commit). Under VRR pacing this asks
	/// for a flip as soon as the limiter allows; fixed pacing waits for the tick.
	pub(in crate::session::compositor) fn note_content_change(&mut self, at: Instant) {
		self.pacing.content_changed_at = Some(self.pacing.content_changed_at.map_or(at, |previous| previous.max(at)));
		if !self.pacing.is_vrr() {
			return;
		}
		self.pacing.flip_requested_at.get_or_insert(at);
		if self.pacing.flip_idle.is_some() || self.pacing.flip_timer.is_some() {
			// Coalesced into the flip already scheduled.
			return;
		}
		// Run after the current dispatch, so every commit of this batch of
		// client requests is latched before the scene is captured.
		self.pacing.flip_idle = Some(self.handle.insert_idle(|state| {
			state.pacing.flip_idle = None;
			state.vrr_flip(CaptureTrigger::Presentation);
		}));
	}

	/// VRR pacing: a flip is one capture opportunity followed by frame
	/// callbacks, like a variable-refresh panel showing a new frame. The
	/// limiter keeps the average at or below the negotiated rate.
	fn vrr_flip(&mut self, trigger: CaptureTrigger) {
		if !self.pacing.is_vrr() {
			self.pacing.flip_requested_at = None;
			return;
		}
		let now = Instant::now();
		// The heartbeat runs only after a quiet interval, so it never needs the
		// limiter; counting it would hold back the source's next real frame.
		// Under display phase lock, the locked grid takes the limiter's place.
		let due = if trigger == CaptureTrigger::Heartbeat {
			now
		} else if let Some(slot) = self.pacing.phase_lock.flip_slot(now) {
			slot
		} else {
			self.pacing.limiter.next_delivery(now)
		};
		if due > now {
			if self.pacing.flip_timer.is_none() {
				self.pacing.cadence.limited_flips += 1;
				let timer = timer::Timer::from_deadline(due);
				match self.handle.insert_source(timer, move |_, _, state: &mut Self| {
					state.pacing.flip_timer = None;
					// The source outpaces the rate: its content is sampled at
					// this flip, so the flip, not the latch, is the content time.
					state.pacing.content_changed_at = None;
					state.pacing.flip_held = true;
					state.vrr_flip(trigger);
					state.pacing.flip_held = false;
					timer::TimeoutAction::Drop
				}) {
					Ok(token) => self.pacing.flip_timer = Some(token),
					Err(error) => {
						// The idle heartbeat still services the output.
						tracing::warn!(%error, "Failed to arm the VRR flip timer");
					},
				}
			}
			return;
		}
		if trigger != CaptureTrigger::Heartbeat {
			self.pacing.limiter.delivered(now);
			if self.pacing.phase_lock.flip_delivered(self.refresh_interval(), now) {
				tracing::info!("Display phase lock released: no client report within 3 s");
			}
		}
		self.pacing.last_flip_at = Some(now);
		self.pacing.deadline = self.pacing.flip_requested_at.take().unwrap_or(now);
		self.pacing.trigger = trigger;
		self.render_and_export(true);
	}

	/// VRR pacing heartbeat from the refresh timer. Returns the next deadline.
	/// It flips only after a full refresh interval without one, servicing
	/// cursor movement, keepalive captures and idle frame callbacks without
	/// forming a second capture grid next to the source's own cadence.
	pub fn vrr_heartbeat(&mut self, now: Instant) -> Instant {
		let interval = self.refresh_interval();
		if self.pacing.limiter.interval() != interval {
			self.pacing.limiter.set_interval(interval);
		}
		// Quiet means a full interval without a flip, and under display phase
		// lock also the grid's slot passed: a heartbeat's frame callbacks then
		// keep a game paced by them on the grid.
		let quiet_from = self.pacing.last_flip_at.map(|last| {
			let after_interval = last + interval;
			self.pacing
				.phase_lock
				.flip_slot(now)
				.map_or(after_interval, |slot| slot.max(after_interval))
		});
		if let Some(quiet_from) = quiet_from
			&& quiet_from > now
		{
			self.pacing.next_refresh_at = quiet_from;
			return self.pacing.next_refresh_at;
		}
		if self.pacing.flip_timer.is_none() && self.pacing.flip_idle.is_none() {
			self.pacing.flip_requested_at.get_or_insert(now);
			self.vrr_flip(CaptureTrigger::Heartbeat);
		}
		self.pacing.next_refresh_at = self.pacing.last_flip_at.map_or(now, |last| last.max(now)) + interval;
		self.pacing.next_refresh_at
	}

	/// Consumer demand: complete this refresh slot's deferred capture, if the
	/// scene still holds the content of the slot's deadline. Demand never
	/// opens a slot, sends frame callbacks or resolves presentation feedback.
	///
	/// Under VRR pacing, demand completes a flip that found no credit with the
	/// newest scene: the content is source-timed, so a later capture moves
	/// only its transmit time, never its timestamp.
	pub fn complete_deferred_capture(&mut self) {
		if self.pacing.is_vrr() {
			if self.pacing.flip_pending {
				self.pacing.trigger = CaptureTrigger::Pending;
				self.pacing.deadline = Instant::now();
				self.render_and_export(false);
			}
			return;
		}
		match self.pacing.schedule.demand(self.pacing.commit_generation) {
			DemandOpportunity::None => {},
			DemandOpportunity::Superseded => {
				self.pacing.cadence.superseded_slots += 1;
			},
			DemandOpportunity::Capture(slot) => {
				self.pacing.deadline = slot.deadline;
				self.pacing.trigger = CaptureTrigger::DeferredSlot;
				self.render_and_export(false);
			},
		}
	}

	/// Diagnostics for a commit of the focused application surface.
	pub(in crate::session::compositor) fn note_source_commit(&mut self) {
		self.pacing.source_commit_generation = self.pacing.source_commit_generation.wrapping_add(1);
		if !self.stats.enabled {
			return;
		}
		let interval = Duration::from_nanos(
			1_000_000_000_000 / self.output.current_mode().map_or(60_000, |mode| mode.refresh.max(1)) as u64,
		);
		let now = Instant::now();
		// `next_refresh_at` is the upcoming tick unless that tick is overdue.
		let last_deadline = if self.pacing.next_refresh_at > now {
			self.pacing.next_refresh_at.checked_sub(interval).unwrap_or(now)
		} else {
			self.pacing.next_refresh_at
		};
		self.pacing
			.cadence
			.record_source_commit(now.saturating_duration_since(last_deadline));
	}

	/// Bookkeeping for a frame accepted by the consumer.
	pub(super) fn capture_published(&mut self, now: Instant, source_time: Instant) {
		self.screen_dirty = false;
		self.last_frame_sent_at = now;
		self.pacing.schedule.captured();
		self.pacing.flip_pending = false;
		self.pacing.content_changed_at = None;
		if let Some(age) = self.pacing.latch_to_capture(now) {
			self.pacing.cadence.record_latch_to_capture(age);
		}
		self.pacing.game_latched_at = None;
		let trigger = self.pacing.trigger;
		self.pacing.cadence.record(PublishedCapture {
			now,
			deadline: self.pacing.deadline,
			content: source_time,
			trigger,
			commit_generation: self.pacing.commit_generation,
			source_generation: self.pacing.source_commit_generation,
		});
		tracing::trace!(
			?trigger,
			lateness_us = now.saturating_duration_since(self.pacing.deadline).as_micros() as u64,
			commit_generation = self.pacing.commit_generation,
			"Capture published"
		);
	}

	/// Whether this capture opportunity sends frame callbacks. With
	/// `detached_frame_rate` set and no client receiving the stream, they go
	/// out at that rate instead, so a game paced by them (most, through FIFO
	/// presentation) renders less while nobody watches; buffer releases, input
	/// and the capture grid are unaffected, so a returning client gets the
	/// stream rate on the next tick.
	pub(super) fn callbacks_due(&mut self, requested: bool) -> bool {
		let throttled = self.pacing.detached_frame_rate != 0 && !self.frame_tx.delivering();
		if throttled != self.pacing.callbacks_throttled {
			self.pacing.callbacks_throttled = throttled;
			if throttled {
				tracing::info!(
					frame_rate = self.pacing.detached_frame_rate,
					"No client receives the stream; slowing frame callbacks"
				);
			} else {
				tracing::info!("A client receives the stream again; frame callbacks at the stream rate");
			}
		}
		if !requested || !throttled {
			return requested;
		}
		let now = Instant::now();
		if !detached_callbacks_due(
			now.duration_since(self.pacing.last_detached_callbacks),
			self.pacing.detached_frame_rate,
			self.refresh_interval(),
		) {
			return false;
		}
		self.pacing.last_detached_callbacks = now;
		true
	}
}

/// One refresh interval of an output mode (millihertz), 60 Hz when unset.
pub(super) fn refresh_interval_for(mode: Option<Mode>) -> Duration {
	Duration::from_nanos(1_000_000_000_000 / mode.map_or(60_000, |mode| mode.refresh.max(1)) as u64)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// On a 120 FPS stream the heartbeat comes 8.3 ms after a flip. It leaves a
	/// frame of a 100 or 80 FPS game alone, and still captures the cursor
	/// between the frames of a slow game, or when the game stops.
	#[test]
	fn heartbeat_captures_keep_clear_of_the_next_game_frame() {
		let start = Instant::now();
		let stream = Duration::from_micros(8_333);
		let imminent = |game_us, now_us| {
			frame_imminent(
				start,
				Some(Duration::from_micros(game_us)),
				stream,
				start + Duration::from_micros(now_us),
			)
		};
		assert!(imminent(10_000, 8_333));
		assert!(imminent(12_500, 8_333));
		assert!(!imminent(10_000, 16_666), "the game stopped");
		assert!(!imminent(16_667, 8_333), "60 FPS leaves room for one capture");
		assert!(!imminent(33_333, 8_333));
		assert!(!imminent(33_333, 16_666));
		assert!(!frame_imminent(start, None, stream, start + stream));
	}

	/// A pacer for a 60 FPS stream with late callbacks, under VRR pacing.
	fn vrr_pacer() -> CapturePacer {
		let mut pacer = CapturePacer::new(INTERVAL, 0, true, false);
		pacer.mode = CapturePacing::Vrr;
		pacer
	}

	const INTERVAL: Duration = Duration::from_micros(16_667);

	/// `flips` flips of a game whose frame waits for the limiter, judged as
	/// `render_and_export` does. Returns the time after the last one.
	fn held_flips(pacer: &mut CapturePacer, mut now: Instant, flips: u32) -> Instant {
		for _ in 0..flips {
			pacer.callback_delay.sent(now);
			pacer.game_latched(now + Duration::from_millis(1));
			now += INTERVAL;
			pacer.trigger = CaptureTrigger::Presentation;
			pacer.flip_held = true;
			pacer.judge_game_frame();
			pacer.flip_held = false;
		}
		now
	}

	/// Under VRR only a frame of the game itself that the limiter held was in
	/// time: not a held flip of an overlay, a flip of a frame that came after
	/// its due time, or the heartbeat.
	#[test]
	fn vrr_judges_the_games_own_frame_and_the_hold() {
		let start = Instant::now();
		type Opportunity = fn(&mut CapturePacer, Instant);
		let missed: [(&str, Opportunity); 3] = [
			("an overlay's held flip", |pacer, _| {
				pacer.trigger = CaptureTrigger::Presentation;
				pacer.flip_held = true;
			}),
			("a late frame's own flip", |pacer, now| {
				pacer.game_latched(now);
				pacer.trigger = CaptureTrigger::Presentation;
			}),
			("the heartbeat", |pacer, _| pacer.trigger = CaptureTrigger::Heartbeat),
		];
		for (what, opportunity) in missed {
			let mut pacer = vrr_pacer();
			let now = held_flips(&mut pacer, start, 200);
			assert!(pacer.callback_delay.delaying());
			// Demand completing a flip that found no credit decides nothing.
			for trigger in [CaptureTrigger::Pending, CaptureTrigger::DeferredSlot] {
				pacer.trigger = trigger;
				pacer.judge_game_frame();
				assert!(pacer.callback_delay.delaying());
			}
			// A frame an earlier flip had no credit for is not this one's.
			assert!(pacer.latch_to_capture(now).is_some());
			pacer.callback_delay.sent(now);
			opportunity(&mut pacer, now + INTERVAL);
			pacer.judge_game_frame();
			assert!(!pacer.callback_delay.delaying(), "{what}");
		}
	}

	/// The callbacks are timed for the next refresh tick, the rate limiter's
	/// next flip or the phase-locked grid's next slot.
	#[test]
	fn the_next_opportunity_follows_the_pacing() {
		let now = Instant::now();
		let mut fixed = CapturePacer::new(INTERVAL, 0, true, false);
		fixed.next_refresh_at = now;
		assert_eq!(fixed.next_opportunity(now, INTERVAL), now + INTERVAL, "during the tick");
		fixed.next_refresh_at = now + INTERVAL;
		assert_eq!(
			fixed.next_opportunity(now + INTERVAL / 3, INTERVAL),
			now + INTERVAL,
			"after a composited render"
		);

		let mut vrr = vrr_pacer();
		vrr.limiter.delivered(now - INTERVAL);
		vrr.limiter.delivered(now - INTERVAL);
		vrr.limiter.delivered(now);
		assert_eq!(vrr.next_opportunity(now, INTERVAL), vrr.limiter.next_delivery(now));
		assert!(vrr.next_opportunity(now, INTERVAL) > now);

		// Nothing went out yet, so the limiter alone would allow a flip at once.
		let mut locked = vrr_pacer();
		assert_eq!(locked.next_opportunity(now, INTERVAL), now);
		let report = crate::session::capture::phase_lock::Report {
			frames: 30,
			period_ns: INTERVAL.as_nanos() as u32,
			lead_ns: PhaseLock::DEFAULT_MARGIN_NS as i32,
			spread_ns: 0,
		};
		assert!(matches!(
			locked.phase_lock.on_report(&report, INTERVAL, now),
			ReportOutcome::Engaged(_)
		));
		locked.phase_lock.flip_delivered(INTERVAL, now);
		let slot = locked.phase_lock.flip_slot(now).expect("a locked grid");
		assert_eq!(locked.next_opportunity(now, INTERVAL), slot);
		assert!(slot > now + INTERVAL * 9 / 10);
	}

	#[test]
	fn detached_callbacks_follow_the_configured_rate_on_the_refresh_grid() {
		let ms = |v: f64| Duration::from_secs_f64(v / 1000.0);
		let tick = ms(1000.0 / 60.0);
		// 30 FPS on a 60 Hz grid: every second tick, even if it lands early.
		assert!(!detached_callbacks_due(tick, 30, tick));
		assert!(detached_callbacks_due(ms(33.2), 30, tick));
		// 10 FPS on a 120 Hz grid: every twelfth tick.
		let tick = ms(1000.0 / 120.0);
		assert!(!detached_callbacks_due(tick * 11, 10, tick));
		assert!(detached_callbacks_due(tick * 12, 10, tick));
		// A rate at or above the stream rate never withholds a tick.
		assert!(detached_callbacks_due(tick, 240, tick));
	}
}
