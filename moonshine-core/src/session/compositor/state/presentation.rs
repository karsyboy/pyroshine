//! Frame callbacks and presentation feedback for captured surfaces.

use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::reexports::calloop::RegistrationToken;
use smithay::utils::Monotonic;
use smithay::wayland::presentation::Refresh;

use super::MoonshineCompositor;

/// Frame callbacks and presentation feedback of a composited capture whose
/// render is still running (see `MoonshineCompositor::defer_presentation`).
pub(super) struct DeferredPresentation {
	feedback: OutputPresentationFeedback,
	send_callbacks: bool,
	/// The fence source; `None` once it removed itself.
	token: Option<RegistrationToken>,
}

impl MoonshineCompositor {
	/// Send frame callbacks (on a refresh tick) and presentation feedback for
	/// the frame just composited, and flush them to clients.
	pub(super) fn present(&mut self, mut feedback: OutputPresentationFeedback, send_callbacks: bool) {
		if send_callbacks {
			self.space.elements().for_each(|window| {
				window.send_frame(
					&self.output,
					self.clock.now(),
					Some(std::time::Duration::ZERO),
					|_, _| Some(self.output.clone()),
				);
			});
		}
		let frame_period = self
			.output
			.preferred_mode()
			.map(|m| std::time::Duration::from_nanos(1_000_000_000_000u64 / m.refresh.max(1) as u64))
			.unwrap_or(std::time::Duration::from_millis(11));
		feedback.presented::<smithay::utils::Time<Monotonic>, Monotonic>(
			self.clock.now(),
			presentation_refresh(self.capture_pacing, frame_period),
			0,
			smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty(
			),
		);
		// Flush the frame callbacks (and any other pending events) to
		// clients immediately. Without this, the wl_callback.done events
		// sit in the outgoing buffer until the next Wayland socket
		// activity (e.g. mouse movement), starving the client's present
		// loop.
		if let Err(e) = self.display_handle.flush_clients() {
			tracing::error!("Failed to flush clients after render: {e}");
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
pub(super) fn presentation_refresh(
	pacing: crate::session::capture::CapturePacing,
	period: std::time::Duration,
) -> Refresh {
	match pacing {
		crate::session::capture::CapturePacing::Fixed => Refresh::Fixed(period),
		crate::session::capture::CapturePacing::Vrr => Refresh::Variable(period),
	}
}
