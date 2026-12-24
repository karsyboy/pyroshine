//! Changing the size or frame rate of a running stream.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::backend::{ModePlan, SessionBackend};
use super::reconnect::record_negotiated_mode;
use super::session_core::SessionCore;
use super::state::SessionState;
use super::transition::TransitionKind;
use crate::session::capture::CapturePacing;
use crate::session::error::SessionError;
use crate::session::ids::AuthorizationGeneration;
use crate::session::live_mode::{ModeRequest, NewestRequest};
use crate::session::stream::video::VideoCodec;

/// A window that is being resized asks many times; only where it stops counts.
const SETTLE: Duration = Duration::from_millis(200);
/// The least time between two changes: each makes a new encoder.
const SPACING: Duration = Duration::from_secs(1);

impl<B: SessionBackend> SessionCore<B> {
	/// Carry out the client's requests until its control stream ends.
	pub(super) async fn follow_mode_requests(self, mut requests: watch::Receiver<NewestRequest>) {
		let mut free_at = Instant::now();
		while requests.changed().await.is_ok() {
			let mut newest = *requests.borrow_and_update();
			let mut due = free_at.max(Instant::now() + SETTLE);
			while let Ok(changed) = tokio::time::timeout_at(due, requests.changed()).await {
				if changed.is_err() {
					return;
				}
				let next = *requests.borrow_and_update();
				// Asking the same again does not make it wait longer.
				if next != newest {
					newest = next;
					due = free_at.max(Instant::now() + SETTLE);
				}
			}
			let Some((generation, request)) = newest else {
				continue;
			};
			let started = Instant::now();
			match self.change_mode(generation, request).await {
				Ok(true) => {
					tracing::info!(
						?request,
						took_ms = started.elapsed().as_millis() as u64,
						"Changed the stream's mode"
					);
				},
				Ok(false) => continue,
				Err(error) => tracing::warn!(?request, %error, "Cannot change the stream's mode"),
			}
			free_at = Instant::now() + SPACING;
		}
	}

	/// Run the stream of `generation` in the requested mode from now on. False
	/// if it already does, or if it keeps the old mode.
	pub(super) async fn change_mode(
		&self,
		generation: AuthorizationGeneration,
		request: ModeRequest,
	) -> Result<bool, SessionError> {
		let (ticket, mut active, plan, audio) = {
			let mut guard = self.lock().await;
			let options = guard.authorization_tx.as_ref().and_then(|authorization| {
				let authorization = authorization.borrow();
				(authorization.generation() == generation).then(|| authorization.options().vrr_requested)
			});
			let vrr = options.ok_or(SessionError::Replaced)?;
			let live = guard.live().ok_or(SessionError::NoSession)?;
			let Some((video, audio)) = &live.record.streams else {
				return Err(SessionError::NotLaunched);
			};
			if !live.record.context.application.mode.is_game() {
				tracing::debug!("A desktop keeps its mode during a stream");
				return Ok(false);
			}
			// A PyroWave client sizes its receiver when the stream starts.
			if video.format.codec == VideoCodec::PyroWave {
				tracing::debug!("PyroWave keeps its mode during a stream");
				return Ok(false);
			}
			let fps = video.limits.fps(request.fps);
			if (video.width, video.height, video.fps) == (request.width, request.height, fps) {
				return Ok(false);
			}
			let mut video = video.clone();
			(video.width, video.height, video.fps) = (request.width, request.height, fps);
			video.validate().map_err(SessionError::InvalidStream)?;
			let audio = audio.clone();
			let ticket = guard.begin_transition(TransitionKind::ChangeMode)?;
			let live = guard.live().expect("checked above");
			let active = match live.state.take() {
				Some(SessionState::Active(active)) => active,
				state => {
					live.state = state;
					guard.end_transition(&ticket);
					return Err(SessionError::NotLaunched);
				},
			};
			let plan = ModePlan {
				video,
				capture_pacing: if vrr { CapturePacing::Vrr } else { CapturePacing::Fixed },
				generation,
			};
			(ticket, active, plan, audio)
		};

		let video = plan.video.clone();
		let outcome = ticket
			.stop
			.wrap_cancel(self.backend.change_mode(&mut active, plan))
			.await;
		let mut guard = self.lock().await;
		let state = SessionState::Active(active);
		match outcome {
			Ok(Ok(changed)) => {
				let Some(live) = guard.committable(&ticket) else {
					guard.orphan(&ticket, state);
					return Err(SessionError::Stopping);
				};
				if changed {
					record_negotiated_mode(&mut live.record.context, &video, &audio);
					live.record.streams = Some((video, audio));
				}
				live.state = Some(state);
				live.transition = None;
				Ok(changed)
			},
			Ok(Err(error)) => {
				self.fail_transition(&mut guard, &ticket, Some(state));
				Err(error.into())
			},
			Err(_) => {
				guard.orphan(&ticket, state);
				Err(SessionError::Stopping)
			},
		}
	}
}
