//! The live session as one paired client may see and act on it.

use std::sync::Arc;
use std::time::SystemTime;

use super::backend::SessionBackend;
use super::session_core::SessionCore;
use crate::session::error::SessionError;
use crate::session::pause::GamePause;

/// Whose session it is, from a client's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionOwner {
	You,
	OtherDevice,
	/// The web interface or a local tool.
	NoDevice,
}

#[derive(Clone)]
pub(crate) struct ClientSession {
	pub owner: SessionOwner,
	pub application_id: i32,
	pub title: String,
	pub started_at: SystemTime,
	/// It streams the desktop, whose applications are not the session's.
	pub desktop: bool,
	/// Pauses the application; `None` when none was launched or it cannot be.
	pub pause: Option<Arc<GamePause>>,
}

impl<B: SessionBackend> SessionCore<B> {
	pub(crate) async fn client_session(&self, client: &str) -> Option<ClientSession> {
		let mut guard = self.lock().await;
		let record = &guard.live()?.record;
		Some(ClientSession {
			owner: match record.owner.as_deref() {
				Some(owner) if owner == client => SessionOwner::You,
				Some(_) => SessionOwner::OtherDevice,
				None => SessionOwner::NoDevice,
			},
			application_id: record.context.application_id,
			title: record.context.application.title.clone(),
			started_at: record.started_at,
			desktop: !record.context.application.mode.is_game(),
			pause: record
				.pause
				.clone()
				.filter(|_| record.application_unit.is_some_and(crate::sandbox::pausable)),
		})
	}

	/// End the stream of `client`, which owns the session, and keep the session.
	pub(crate) async fn dismiss_client(&self, client: &str) -> Result<(), SessionError> {
		let mut guard = self.lock().await;
		let Some(live) = guard.live() else {
			return Err(SessionError::NoSession);
		};
		if live.record.owner.as_deref() != Some(client) {
			return Err(SessionError::OtherOwner);
		}
		if let Some(tx) = &guard.authorization_tx {
			tx.send_if_modified(crate::session::authorization::StreamAuthorization::dismiss);
		}
		Ok(())
	}
}
