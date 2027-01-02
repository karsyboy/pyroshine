//! Changing the size or frame rate of a running stream.

use std::sync::Weak;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::backend::{ModePlan, SessionBackend};
use super::reconnect::record_negotiated_mode;
use super::session_core::SessionCore;
use super::state::SessionState;
use super::transition::TransitionKind;
use crate::session::error::SessionError;
use crate::session::ids::AuthorizationGeneration;
use crate::session::live_mode::{ModeChange, NewestRequest, ResolutionNotice};
use crate::session::stream::video::VideoCodec;

/// A window that is being resized asks many times; only where it stops counts.
const SETTLE: Duration = Duration::from_millis(200);
/// The least time between two changes: each makes a new encoder.
const SPACING: Duration = Duration::from_secs(1);

impl<B: SessionBackend> SessionCore<B> {
	/// Carry out the client's requests until its control stream ends.
	pub(super) async fn follow_mode_requests(
		self,
		sender: Weak<watch::Sender<NewestRequest>>,
		mut requests: watch::Receiver<NewestRequest>,
	) {
		let mut free_at = Instant::now();
		while requests.changed().await.is_ok() {
			let mut newest = requests.borrow_and_update().clone();
			let mut due = free_at.max(Instant::now() + SETTLE);
			while let Ok(changed) = tokio::time::timeout_at(due, requests.changed()).await {
				if changed.is_err() {
					return;
				}
				let next = requests.borrow_and_update().clone();
				// Asking the same again does not make it wait longer.
				if next != newest {
					newest = next;
					due = free_at.max(Instant::now() + SETTLE);
				}
			}
			let Some(sender) = sender.upgrade() else {
				return;
			};
			let mut settled = None;
			sender.send_if_modified(|pending| {
				if *pending == newest {
					settled = pending.take();
				}
				// Consuming the edits doesn't advertise a new request.
				false
			});
			drop(sender);
			let Some((generation, request)) = settled else {
				continue;
			};
			let started = Instant::now();
			match self.apply_mode_change(generation, request.clone()).await {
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

	#[cfg(test)]
	pub(super) async fn change_mode(
		&self,
		generation: AuthorizationGeneration,
		request: crate::session::live_mode::ModeRequest,
	) -> Result<bool, SessionError> {
		self.apply_mode_change(generation, ModeChange::Full(request)).await
	}

	/// False when the mode already matches or the encoder refuses the change.
	async fn apply_mode_change(
		&self,
		generation: AuthorizationGeneration,
		request: ModeChange,
	) -> Result<bool, SessionError> {
		let (ticket, mut active, plan, audio) = {
			let mut guard = self.lock().await;
			let capture_pacing = guard.authorization_tx.as_ref().and_then(|authorization| {
				let authorization = authorization.borrow();
				let current = authorization.generation() == generation;
				let dismissed = matches!(request, ModeChange::Foundation(_)) && authorization.dismissed();
				(current && !dismissed).then(|| authorization.capture_pacing())
			});
			let capture_pacing = capture_pacing.ok_or(SessionError::Replaced)?;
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
			let (size, fps, foundation) = match request {
				ModeChange::Full(mode) => (Some((mode.width, mode.height)), Some(mode.fps), None),
				ModeChange::Foundation(mode) if !mode.notices.is_closed() => (mode.size, mode.fps, Some(mode)),
				ModeChange::Foundation(_) => return Ok(false),
			};
			let (width, height) = size.unwrap_or((video.width, video.height));
			let fps = fps.unwrap_or(video.fps);
			if (video.width, video.height, video.fps) == (width, height, fps) {
				if let Some((foundation, size)) = foundation.zip(size) {
					let _ = foundation.notices.try_send(ResolutionNotice { size, sent: None });
				}
				return Ok(false);
			}
			let mut video = video.clone();
			(video.width, video.height, video.fps) = (width, height, fps);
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
				foundation,
				video,
				capture_pacing,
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
