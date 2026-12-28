//! Frame callbacks and presentation feedback for captured surfaces.

use smithay::desktop::Window;
use smithay::desktop::utils::{OutputPresentationFeedback, send_frames_surface_tree};
use smithay::input::pointer::CursorImageStatus;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::utils::{IsAlive, Monotonic};
use smithay::wayland::presentation::Refresh;
use std::time::Instant;

use super::MoonshineCompositor;
use crate::session::capture::CapturePacing;

/// Frame callbacks and presentation feedback of a composited capture whose
/// render is still running (see `MoonshineCompositor::defer_presentation`).
pub(super) struct DeferredPresentation {
	feedback: OutputPresentationFeedback,
	send_callbacks: bool,
	/// The fence source; `None` once it removed itself.
	token: Option<RegistrationToken>,
}

impl MoonshineCompositor {
	/// Send a tick's frame callbacks to `only`, or to every window. With
	/// `late_frame_callbacks` the focused game's may follow later in the slot.
	pub(super) fn let_clients_draw(&mut self, only: Option<&Window>) {
		let focus = self.focus.window.clone();
		let focused = |window: &Window| focus.as_ref() == Some(window);
		let held = only.is_none_or(focused) && self.hold_game_callbacks();
		match only {
			Some(window) if held && focused(window) => {},
			Some(window) => self.send_frame_callbacks(window),
			None => {
				for window in self.space.elements().filter(|window| !(held && focused(window))) {
					self.send_frame_callbacks(window);
				}
			},
		}
	}

	/// Hold back the focused game's callbacks if it can still finish its frame
	/// before the next capture. Returns whether they wait for the timer.
	fn hold_game_callbacks(&mut self) -> bool {
		if !self.pacing.callback_delay.enabled() {
			return false;
		}
		if self.pacing.held_callbacks.is_some() {
			return true;
		}
		self.pacing.callback_delay.follow(self.focus.window.as_ref());
		let now = Instant::now();
		let interval = self.refresh_interval();
		let next_capture = self.pacing.next_opportunity(now, interval);
		let delay = self.pacing.callback_delay.delay(now, next_capture, interval);
		if delay.is_zero() || !self.frame_tx.delivering() {
			self.pacing.callback_delay.sent(now);
			return false;
		}
		let timer = Timer::from_deadline(now + delay);
		match self.handle.insert_source(timer, |_, _, state: &mut Self| {
			// The timer removes itself.
			state.pacing.held_callbacks = None;
			state.send_game_callbacks();
			TimeoutAction::Drop
		}) {
			Ok(token) => {
				self.pacing.held_callbacks = Some(token);
				true
			},
			Err(error) => {
				tracing::warn!(%error, "Cannot hold back frame callbacks; sending them now");
				false
			},
		}
	}

	/// Send the focused game's callbacks if they are still held back.
	pub(super) fn send_held_callbacks(&mut self) {
		if let Some(token) = self.pacing.held_callbacks.take() {
			self.handle.remove(token);
			self.send_game_callbacks();
		}
	}

	fn send_game_callbacks(&mut self) {
		if let Some(window) = &self.focus.window {
			self.send_frame_callbacks(window);
		}
		self.pacing.callback_delay.sent(Instant::now());
		if let Err(error) = self.display_handle.flush_clients() {
			tracing::error!(%error, "Failed to flush held frame callbacks");
		}
	}

	/// Let the clients of `window` draw their next frame.
	fn send_frame_callbacks(&self, window: &Window) {
		window.send_frame(
			&self.output,
			self.clock.now(),
			Some(std::time::Duration::ZERO),
			|_, _| Some(self.output.clone()),
		);
	}

	/// Let the application draw its next pointer image. The pointer's surface
	/// belongs to no window, and XWayland keeps a new image to itself until the
	/// callback of the previous one.
	pub(super) fn send_cursor_callbacks(&self) {
		if let CursorImageStatus::Surface(surface) = &self.cursor.image
			&& surface.alive()
		{
			send_frames_surface_tree(
				surface,
				&self.output,
				self.clock.now(),
				Some(std::time::Duration::ZERO),
				|_, _| Some(self.output.clone()),
			);
		}
	}

	/// Send frame callbacks (on a refresh tick) and presentation feedback for
	/// the frame just composited, and flush them to clients.
	pub(super) fn present(&mut self, feedback: OutputPresentationFeedback, send_callbacks: bool) {
		if send_callbacks {
			self.let_clients_draw(None);
		}
		self.complete_presentation(feedback);
	}

	/// Report the frame in `feedback` as presented now, and flush every pending
	/// event to clients. Without the flush, the wl_callback.done events
	/// sit in the outgoing buffer until the next Wayland socket activity (e.g.
	/// mouse movement), starving the client's present loop.
	pub(super) fn complete_presentation(&mut self, mut feedback: OutputPresentationFeedback) {
		let frame_period = self
			.output
			.preferred_mode()
			.map(|m| std::time::Duration::from_nanos(1_000_000_000_000u64 / m.refresh.max(1) as u64))
			.unwrap_or(std::time::Duration::from_millis(11));
		feedback.presented::<smithay::utils::Time<Monotonic>, Monotonic>(
			self.clock.now(),
			presentation_refresh(self.pacing.mode, frame_period),
			0,
			wp_presentation_feedback::Kind::empty(),
		);
		if let Err(e) = self.display_handle.flush_clients() {
			tracing::error!("Failed to flush clients after a capture: {e}");
		}
	}

	/// [`Self::present`] once `fence` (the render's `sync_file`) signals,
	/// without blocking this thread; the next capture attempt presents it
	/// first if the render is still running then.
	pub(super) fn defer_presentation(
		&mut self,
		fence: std::os::fd::OwnedFd,
		feedback: OutputPresentationFeedback,
		send_callbacks: bool,
	) {
		self.finish_deferred_presentation();
		let source = smithay::reexports::calloop::generic::Generic::new(
			fence,
			smithay::reexports::calloop::Interest::READ,
			smithay::reexports::calloop::Mode::OneShot,
		);
		match self.handle.insert_source(source, |_, _, state: &mut Self| {
			// The source removes itself.
			if let Some(pending) = state.deferred_presentation.as_mut() {
				pending.token = None;
			}
			state.finish_deferred_presentation();
			Ok(smithay::reexports::calloop::PostAction::Remove)
		}) {
			Ok(token) => {
				self.deferred_presentation = Some(DeferredPresentation {
					feedback,
					send_callbacks,
					token: Some(token),
				});
			},
			Err(error) => {
				tracing::warn!(%error, "Cannot watch the render fence; presenting now");
				self.present(feedback, send_callbacks);
			},
		}
	}

	/// Present a deferred frame now (its fence signaled, or a newer capture
	/// is due).
	pub(super) fn finish_deferred_presentation(&mut self) {
		let Some(pending) = self.deferred_presentation.take() else {
			return;
		};
		if let Some(token) = pending.token {
			self.handle.remove(token);
		}
		self.present(pending.feedback, pending.send_callbacks);
	}
}

/// Refresh reported in presentation feedback: a fixed period, or under VRR
/// pacing the minimum period of a variable-refresh output.
fn presentation_refresh(pacing: CapturePacing, period: std::time::Duration) -> Refresh {
	match pacing {
		CapturePacing::Fixed => Refresh::Fixed(period),
		CapturePacing::Vrr => Refresh::Variable(period),
	}
}
