//! Transition tickets: who may change the session, and whether the result may
//! still be committed.

use crate::session::error::SessionError;
use crate::session::ids::SessionEpoch;
use crate::session::ids::TransitionId;
use crate::session::status::TransitionStatus;
use async_shutdown::{DelayShutdownToken, ShutdownManager};

use super::SessionShutdownReason;
use super::backend::SessionBackend;
use super::session_core::SessionCore;
use super::state::{LiveSession, SessionManagerInner, SessionState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransitionKind {
	Initialize,
	Launch,
	Start,
	Announce,
	Resume,
	/// The client changes the size or frame rate of its stream.
	ChangeMode,
}

impl From<TransitionKind> for TransitionStatus {
	fn from(kind: TransitionKind) -> Self {
		match kind {
			TransitionKind::Initialize => Self::Initialize,
			TransitionKind::Launch => Self::Launch,
			TransitionKind::Start => Self::Start,
			TransitionKind::Announce => Self::Announce,
			TransitionKind::Resume | TransitionKind::ChangeMode => Self::Resume,
		}
	}
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Transition {
	id: TransitionId,
	pub(super) kind: TransitionKind,
}

/// Ownership of one in-flight transition. It holds its session's completion
/// open: teardown cannot finish until the transition has handed back (or
/// dropped) everything it checked out.
pub(super) struct TransitionTicket {
	pub(super) epoch: SessionEpoch,
	id: TransitionId,
	pub(super) stop: ShutdownManager<SessionShutdownReason>,
	_completion: DelayShutdownToken<SessionShutdownReason>,
	pub(super) launch_stop: ShutdownManager<SessionShutdownReason>,
	_launch_completion: Option<DelayShutdownToken<SessionShutdownReason>>,
}

impl<B: SessionBackend> SessionManagerInner<B> {
	/// The live session if `ticket`'s transition may still commit into it.
	pub(super) fn committable(&mut self, ticket: &TransitionTicket) -> Option<&mut LiveSession<B>> {
		self.live().filter(|live| {
			live.record.epoch == ticket.epoch
				&& live.transition.is_some_and(|t| t.id == ticket.id)
				&& !live.record.stop.is_shutdown_triggered()
		})
	}

	/// Issue a ticket and mark `kind` in progress. Fails if the session is
	/// stopping or another transition owns it.
	pub(super) fn begin_transition(&mut self, kind: TransitionKind) -> Result<TransitionTicket, SessionError> {
		let id = self.next_transition;
		let Some(live) = self.live() else {
			tracing::warn!(?kind, "Rejecting session transition: no live session");
			return Err(SessionError::NoSession);
		};
		if let Some(current) = live.transition {
			tracing::warn!(?kind, in_progress = ?current.kind, "Rejecting session transition: another transition is in progress");
			return Err(SessionError::Busy);
		}
		if live.record.stop.is_shutdown_triggered() {
			tracing::warn!(?kind, "Rejecting session transition: session is stopping");
			return Err(SessionError::Stopping);
		}
		let completion = live
			.record
			.stop
			.delay_shutdown_token()
			.map_err(|_| SessionError::Stopping)?;
		let launch_completion = if kind == TransitionKind::Launch {
			Some(
				live.record
					.launch_stop
					.delay_shutdown_token()
					.map_err(|_| SessionError::Stopping)?,
			)
		} else {
			None
		};
		live.transition = Some(Transition { id, kind });
		let ticket = TransitionTicket {
			epoch: live.record.epoch,
			id,
			stop: live.record.stop.clone(),
			_completion: completion,
			launch_stop: live.record.launch_stop.clone(),
			_launch_completion: launch_completion,
		};
		self.next_transition.advance();
		Ok(ticket)
	}

	/// Release `ticket`'s claim without committing state.
	pub(super) fn end_transition(&mut self, ticket: &TransitionTicket) {
		if let Some(live) = self.live()
			&& live.record.epoch == ticket.epoch
			&& live.transition.is_some_and(|t| t.id == ticket.id)
		{
			live.transition = None;
		}
	}

	/// Hand state that can no longer be committed to its epoch's teardown.
	pub(super) fn orphan(&mut self, ticket: &TransitionTicket, state: SessionState<B>) {
		tracing::debug!(
			epoch = %ticket.epoch,
			state = state.name(),
			"Transition result superseded; handing it to session teardown"
		);
		self.orphans.push((ticket.epoch, state));
	}
}

impl<B: SessionBackend> SessionCore<B> {
	/// End a failed transition: the session cannot be left half-changed, so it
	/// is torn down deterministically. `state` is whatever the transition still
	/// owns; teardown stops its application before its workers.
	pub(super) fn fail_transition(
		&self,
		guard: &mut SessionManagerInner<B>,
		ticket: &TransitionTicket,
		state: Option<SessionState<B>>,
	) {
		match guard.committable(ticket) {
			Some(live) => {
				live.transition = None;
				live.state = state;
				tracing::error!(epoch = %ticket.epoch, "Session transition failed; stopping the session");
				self.begin_teardown(guard, Some(ticket.epoch), SessionShutdownReason::TransitionFailed);
			},
			None => {
				if let Some(state) = state {
					guard.orphan(ticket, state);
				}
				guard.end_transition(ticket);
			},
		}
	}
}
