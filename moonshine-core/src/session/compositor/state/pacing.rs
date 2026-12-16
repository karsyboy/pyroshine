//! When to capture, and when clients may draw their next frame.

use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::Mode;

use super::MoonshineCompositor;

/// Whether throttled frame callbacks are due `elapsed` after the last ones, at
/// `rate` per second on a refresh grid of `refresh`. Ticks land on the grid,
/// so half an interval of early arrival is allowed; otherwise a rate dividing
/// the stream rate would skip an extra tick.
fn detached_callbacks_due(elapsed: std::time::Duration, rate: u32, refresh: std::time::Duration) -> bool {
	elapsed >= std::time::Duration::from_secs_f64(1.0 / f64::from(rate.max(1))).saturating_sub(refresh / 2)
}

impl MoonshineCompositor {
	/// One refresh interval of the virtual output.
	pub(super) fn refresh_interval(&self) -> std::time::Duration {
		refresh_interval_for(self.output.current_mode())
	}

	/// Service producer lifecycle on a refresh tick that publishes no capture.
	/// Frame callbacks allow the game to commit its newest buffer. Presentation
	/// feedback for skipped commits is discarded, never reported as displayed.
	pub(super) fn service_uncaptured_frame(&mut self) {
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		for window in self.space.elements() {
			window.send_frame(
				&self.output,
				self.clock.now(),
				Some(std::time::Duration::ZERO),
				|_, _| Some(self.output.clone()),
			);
			window.take_presentation_feedback(
				&mut feedback,
				|_, _| Some(self.output.clone()),
				|_, _| {
					smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty()
				},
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
	pub fn refresh_tick(&mut self, deadline: std::time::Instant) {
		if self.capture_schedule.begin_tick() && self.log_stats {
			self.cadence.expired_slots += 1;
		}
		self.capture_deadline = deadline;
		self.capture_trigger = crate::session::compositor::capture::CaptureTrigger::Refresh;
		self.render_and_export(true);
	}

	/// Switch capture pacing for the next client epoch. Deferred slots, pending
	/// flips and limiter phase belong to the previous pacing and are dropped.
	pub(crate) fn set_capture_pacing(&mut self, pacing: crate::session::capture::CapturePacing) {
		if pacing == self.capture_pacing {
			return;
		}
		self.capture_pacing = pacing;
		self.capture_schedule.begin_tick();
		self.flip_limiter.set_interval(self.refresh_interval());
		self.last_flip_at = None;
		self.flip_requested_at = None;
		self.vrr_capture_pending = false;
		if let Some(timer) = self.flip_timer.take() {
			self.handle.remove(timer);
		}
		// Whatever is on screen now is the first content of the new pacing.
		self.screen_dirty = true;
		tracing::info!(capture_pacing = pacing.as_str(), "Capture pacing changed");
	}

	/// Content changed at `at` (a latched commit). Under VRR pacing this asks
	/// for a flip as soon as the limiter allows; fixed pacing waits for the tick.
	pub(in crate::session::compositor) fn note_content_change(&mut self, at: std::time::Instant) {
		self.content_changed_at = Some(self.content_changed_at.map_or(at, |previous| previous.max(at)));
		if self.capture_pacing != crate::session::capture::CapturePacing::Vrr {
			return;
		}
		self.flip_requested_at.get_or_insert(at);
		if self.flip_scheduled || self.flip_timer.is_some() {
			// Coalesced into the flip already scheduled.
			return;
		}
		self.flip_scheduled = true;
		// Run after the current dispatch, so every commit of this batch of
		// client requests is latched before the scene is captured.
		self.handle.insert_idle(|state| {
			state.flip_scheduled = false;
			state.vrr_flip(crate::session::compositor::capture::CaptureTrigger::Presentation);
		});
	}

	/// VRR pacing: a flip is one capture opportunity followed by frame
	/// callbacks, like a variable-refresh panel showing a new frame. The
	/// limiter keeps the average at or below the negotiated rate.
	fn vrr_flip(&mut self, trigger: crate::session::compositor::capture::CaptureTrigger) {
		if self.capture_pacing != crate::session::capture::CapturePacing::Vrr {
			self.flip_requested_at = None;
			return;
		}
		let now = std::time::Instant::now();
		// The heartbeat runs only after a quiet interval, so it never needs the
		// limiter; counting it would hold back the source's next real frame.
		let due = if trigger == crate::session::compositor::capture::CaptureTrigger::Heartbeat {
			now
		} else {
			self.flip_limiter.next_delivery(now)
		};
		if due > now {
			if self.flip_timer.is_none() {
				if self.log_stats {
					self.cadence.limited_flips += 1;
				}
				let timer = smithay::reexports::calloop::timer::Timer::from_deadline(due);
				match self.handle.insert_source(timer, move |_, _, state: &mut Self| {
					state.flip_timer = None;
					// The source outpaces the rate: its content is sampled at
					// this flip, so the flip, not the latch, is the content time.
					state.content_changed_at = None;
					state.vrr_flip(trigger);
					smithay::reexports::calloop::timer::TimeoutAction::Drop
				}) {
					Ok(token) => self.flip_timer = Some(token),
					Err(error) => {
						// The idle heartbeat still services the output.
						tracing::warn!(%error, "Failed to arm the VRR flip timer");
					},
				}
			}
			return;
		}
		if trigger != crate::session::compositor::capture::CaptureTrigger::Heartbeat {
			self.flip_limiter.delivered(now);
		}
		self.last_flip_at = Some(now);
		self.capture_deadline = self.flip_requested_at.take().unwrap_or(now);
		self.capture_trigger = trigger;
		self.render_and_export(true);
	}

	/// VRR pacing heartbeat from the refresh timer. Returns the next deadline.
	/// It flips only after a full refresh interval without one, servicing
	/// cursor movement, keepalive captures and idle frame callbacks without
	/// forming a second capture grid next to the source's own cadence.
	pub fn vrr_heartbeat(&mut self, now: std::time::Instant) -> std::time::Instant {
		let interval = self.refresh_interval();
		if self.flip_limiter.interval() != interval {
			self.flip_limiter.set_interval(interval);
		}
		if let Some(last) = self.last_flip_at
			&& last + interval > now
		{
			self.next_refresh_at = last + interval;
			return self.next_refresh_at;
		}
		if self.flip_timer.is_none() && !self.flip_scheduled {
			self.flip_requested_at.get_or_insert(now);
			self.vrr_flip(crate::session::compositor::capture::CaptureTrigger::Heartbeat);
		}
		self.next_refresh_at = self.last_flip_at.map_or(now, |last| last.max(now)) + interval;
		self.next_refresh_at
	}

	/// Consumer demand: complete this refresh slot's deferred capture, if the
	/// scene still holds the content of the slot's deadline. Demand never
	/// opens a slot, sends frame callbacks or resolves presentation feedback.
	///
	/// Under VRR pacing, demand completes a flip that found no credit with the
	/// newest scene: the content is source-timed, so a later capture moves
	/// only its transmit time, never its timestamp.
	pub fn complete_deferred_capture(&mut self) {
		if self.capture_pacing == crate::session::capture::CapturePacing::Vrr {
			if self.vrr_capture_pending {
				self.capture_trigger = crate::session::compositor::capture::CaptureTrigger::Pending;
				self.capture_deadline = std::time::Instant::now();
				self.render_and_export(false);
			}
			return;
		}
		match self.capture_schedule.demand(self.commit_generation) {
			crate::session::compositor::capture::DemandOpportunity::None => {},
			crate::session::compositor::capture::DemandOpportunity::Superseded => {
				if self.log_stats {
					self.cadence.superseded_slots += 1;
				}
			},
			crate::session::compositor::capture::DemandOpportunity::Capture(slot) => {
				self.capture_deadline = slot.deadline;
				self.capture_trigger = crate::session::compositor::capture::CaptureTrigger::DeferredSlot;
				self.render_and_export(false);
			},
		}
	}

	/// Diagnostics for a commit of the focused application surface.
	pub(in crate::session::compositor) fn note_source_commit(&mut self) {
		self.source_commit_generation = self.source_commit_generation.wrapping_add(1);
		if !self.log_stats {
			return;
		}
		let interval = std::time::Duration::from_nanos(
			1_000_000_000_000 / self.output.current_mode().map_or(60_000, |mode| mode.refresh.max(1)) as u64,
		);
		let now = std::time::Instant::now();
		// `next_refresh_at` is the upcoming tick unless that tick is overdue.
		let last_deadline = if self.next_refresh_at > now {
			self.next_refresh_at.checked_sub(interval).unwrap_or(now)
		} else {
			self.next_refresh_at
		};
		self.cadence
			.record_source_commit(now.saturating_duration_since(last_deadline));
	}

	/// Bookkeeping for a frame accepted by the consumer.
	pub(super) fn capture_published(&mut self, now: std::time::Instant, source_time: std::time::Instant) {
		self.screen_dirty = false;
		self.last_frame_sent_at = now;
		self.capture_schedule.captured();
		self.vrr_capture_pending = false;
		self.content_changed_at = None;
		let trigger = self.capture_trigger;
		self.cadence.record(
			now,
			self.capture_deadline,
			source_time,
			trigger,
			self.commit_generation,
			self.source_commit_generation,
		);
		tracing::trace!(
			?trigger,
			lateness_us = now.saturating_duration_since(self.capture_deadline).as_micros() as u64,
			commit_generation = self.commit_generation,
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
		let throttled = self.detached_frame_rate != 0 && !self.frame_tx.delivering();
		if throttled != self.callbacks_throttled {
			self.callbacks_throttled = throttled;
			if throttled {
				tracing::info!(
					frame_rate = self.detached_frame_rate,
					"No client receives the stream; slowing frame callbacks"
				);
			} else {
				tracing::info!("A client receives the stream again; frame callbacks at the stream rate");
			}
		}
		if !requested || !throttled {
			return requested;
		}
		let now = std::time::Instant::now();
		if !detached_callbacks_due(
			now.duration_since(self.last_detached_callbacks),
			self.detached_frame_rate,
			self.refresh_interval(),
		) {
			return false;
		}
		self.last_detached_callbacks = now;
		true
	}
}

/// Content time of a capture, carried to the RTP timeline. Fixed pacing
/// samples the scene as of its refresh deadline; VRR pacing uses the latch
/// time of the newest captured content (or `now` for a cursor or keepalive
/// capture), never later than the capture itself.
pub(super) fn capture_source_time(
	pacing: crate::session::capture::CapturePacing,
	deadline: std::time::Instant,
	content_changed_at: Option<std::time::Instant>,
	now: std::time::Instant,
) -> std::time::Instant {
	match pacing {
		crate::session::capture::CapturePacing::Fixed => deadline,
		crate::session::capture::CapturePacing::Vrr => content_changed_at.map_or(now, |at| at.min(now)),
	}
}

/// One refresh interval of an output mode (millihertz), 60 Hz when unset.
pub(super) fn refresh_interval_for(mode: Option<Mode>) -> std::time::Duration {
	std::time::Duration::from_nanos(1_000_000_000_000 / mode.map_or(60_000, |mode| mode.refresh.max(1)) as u64)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detached_callbacks_follow_the_configured_rate_on_the_refresh_grid() {
		use std::time::Duration;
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
