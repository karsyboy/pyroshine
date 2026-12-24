//! The live session as one paired client may see and act on it.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::backend::SessionBackend;
use super::session_core::SessionCore;
use super::state::{SessionManagerInner, SessionState};
use super::transition::TransitionKind;
use crate::session::error::SessionError;
use crate::session::pause::GamePause;
use crate::session::status::ClientPresence;
use crate::session::stream::control::{CurtainPhase, ShownCurtain};

/// Whose session it is, from a client's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionOwner {
	You,
	OtherDevice,
	/// The web interface or a local tool.
	NoDevice,
}

impl SessionOwner {
	fn of(owner: Option<&str>, client: &str) -> Self {
		match owner {
			Some(owner) if owner == client => Self::You,
			Some(_) => Self::OtherDevice,
			None => Self::NoDevice,
		}
	}
}

/// How long a client whose stream went to another one is told so.
const MOVED_FOR: Duration = Duration::from_secs(120);
/// How long before the other one has come. If it never does, the session is still
/// the first client's.
const ON_ITS_WAY_FOR: Duration = Duration::from_secs(20);

/// The stream went from one client to another within the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamMove {
	from: String,
	/// `None`: the web interface.
	pub to: Option<String>,
	pub since: SystemTime,
}

impl StreamMove {
	/// The move that makes `to` the owner after `from`, if it is one.
	pub(super) fn between(from: Option<String>, to: Option<String>) -> Option<Self> {
		(from != to).then_some(())?;
		Some(Self {
			from: from?,
			to,
			since: SystemTime::now(),
		})
	}

	/// The last move once `owner` has the session: this one if it led there.
	pub(super) fn after(last: Option<Self>, previous: Option<String>, owner: Option<String>) -> Option<Self> {
		match last {
			Some(last) if last.to == owner => Some(last),
			_ => Self::between(previous, owner),
		}
	}

	/// Whether `client` lost its stream to `to` and has not got it back.
	fn concerns(&self, client: &str, owner: Option<&str>, now: SystemTime) -> bool {
		let age = now.duration_since(self.since).unwrap_or_default();
		self.from == client
			&& if owner == Some(client) {
				age < ON_ITS_WAY_FOR
			} else {
				owner == self.to.as_deref() && age < MOVED_FOR
			}
	}
}

#[derive(Clone)]
pub(crate) struct ClientSession {
	pub owner: SessionOwner,
	/// The owner's certificate; `None` for the web interface or a local tool.
	pub owner_client: Option<String>,
	/// Where this client's stream went.
	pub moved: Option<StreamMove>,
	pub application_id: i32,
	pub title: String,
	pub started_at: SystemTime,
	/// It streams the desktop, whose applications are not the session's.
	pub desktop: bool,
	/// Pauses the application; `None` when none was launched or it cannot be.
	pub pause: Option<Arc<GamePause>>,
}

/// The launch curtain (`control::launch_curtain`), for one client.
pub(crate) struct ClientCurtain {
	pub owner: SessionOwner,
	pub shown: ShownCurtain,
	/// Grows when `shown` changes.
	pub revision: u64,
	/// When the application was launched.
	pub started_at: SystemTime,
}

impl<B: SessionBackend> SessionManagerInner<B> {
	/// The session's launch curtain. A client that asked for one shows it from its
	/// launch or resume on, before its stream can tell it anything.
	fn curtain(&mut self, presence: &ClientPresence) -> Option<ShownCurtain> {
		let granted = self.authorization_tx.as_ref().map(|tx| {
			let authorization = tx.borrow();
			(authorization.generation(), authorization.options().launch_curtain)
		});
		let live = self.live()?;
		let context = &live.record.context;
		let (generation, asked) = match granted {
			Some((generation, asked)) => (Some(generation), asked),
			None => (None, context.options.launch_curtain),
		};
		let presence = Some(presence).filter(|presence| Some(presence.generation) == generation);
		if !asked || !context.application.mode.is_game() {
			return Some(ShownCurtain::new(CurtainPhase::Ready));
		}
		let shown = match presence {
			Some(ClientPresence {
				curtain: Some(shown), ..
			}) => *shown,
			// It left.
			Some(presence) if presence.was_attached && !presence.attached => ShownCurtain::new(CurtainPhase::Ready),
			_ => {
				let preparing = matches!(live.state, Some(SessionState::Initialized(_)))
					|| live
						.transition
						.is_some_and(|transition| matches!(transition.kind, TransitionKind::Initialize));
				ShownCurtain::new(if preparing {
					CurtainPhase::Preparing
				} else {
					CurtainPhase::Starting
				})
			},
		};
		Some(if live.record.curtain_lifted && shown.phase.covers() {
			// The control stream tells the client next.
			ShownCurtain::new(CurtainPhase::Dismissed)
		} else {
			shown
		})
	}
}

impl<B: SessionBackend> SessionCore<B> {
	pub(crate) async fn client_curtain(&self, client: &str, presence: &ClientPresence) -> Option<ClientCurtain> {
		let mut guard = self.lock().await;
		let shown = guard.curtain(presence);
		if guard.seen_curtain.0 != shown {
			guard.seen_curtain = (shown, guard.seen_curtain.1 + 1);
		}
		let revision = guard.seen_curtain.1;
		let record = &guard.live()?.record;
		Some(ClientCurtain {
			owner: SessionOwner::of(record.owner.as_deref(), client),
			shown: shown?,
			revision,
			started_at: record.started_at,
		})
	}

	/// Lift the launch curtain of `client`, which owns the session, if there is one.
	pub(crate) async fn lift_curtain(&self, client: &str, presence: &ClientPresence) -> Result<(), SessionError> {
		let mut guard = self.lock().await;
		let live = guard.live().ok_or(SessionError::NoSession)?;
		if live.record.owner.as_deref() != Some(client) {
			return Err(SessionError::OtherOwner);
		}
		if !guard.curtain(presence).is_some_and(|shown| shown.phase.covers()) {
			return Ok(());
		}
		tracing::info!("The player lifted the launch curtain");
		if let Some(live) = guard.live() {
			live.record.curtain_lifted = true;
		}
		if let Some(tx) = &guard.authorization_tx {
			tx.send_if_modified(|authorization| authorization.set_curtain_lifted(true));
		}
		Ok(())
	}

	pub(crate) async fn client_session(&self, client: &str) -> Option<ClientSession> {
		let mut guard = self.lock().await;
		let record = &guard.live()?.record;
		Some(ClientSession {
			owner: SessionOwner::of(record.owner.as_deref(), client),
			owner_client: record.owner.clone(),
			moved: record
				.moved
				.clone()
				.filter(|moved| moved.concerns(client, record.owner.as_deref(), SystemTime::now())),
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

	/// Make way for `client`, which resumes the session next: another client's
	/// stream ends. The session stays that client's until then. Returns whether
	/// there was one to end.
	pub(crate) async fn make_way(&self, client: Option<&str>) -> Result<bool, SessionError> {
		let mut guard = self.lock().await;
		let live = guard.live().ok_or(SessionError::NoSession)?;
		let Some(moved) = StreamMove::between(live.record.owner.clone(), client.map(str::to_owned)) else {
			return Ok(false);
		};
		// It asked before, and is still on its way.
		if live.record.moved.as_ref().is_none_or(|last| last.to != moved.to) {
			live.record.moved = Some(moved);
		}
		// A client that is still setting its stream up keeps doing so: the resume
		// is refused until that is done.
		let streams = live.record.streams.is_some();
		if let Some(tx) = guard.authorization_tx.as_ref().filter(|_| streams) {
			tx.send_if_modified(crate::session::authorization::StreamAuthorization::dismiss);
		}
		Ok(streams)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_client_is_told_of_its_move_until_it_is_over() {
		let some = |client: &str| Some(client.to_string());
		let moved = StreamMove::between(some("tv"), some("phone")).unwrap();
		let after = |seconds| moved.since + Duration::from_secs(seconds);
		assert!(moved.concerns("tv", Some("phone"), after(119)));
		assert!(!moved.concerns("tv", Some("phone"), after(120)));
		assert!(!moved.concerns("phone", Some("phone"), after(1)));
		assert!(!moved.concerns("tv", Some("tablet"), after(1)), "it went on");
		// The phone has not come yet.
		assert!(moved.concerns("tv", Some("tv"), after(19)));
		assert!(!moved.concerns("tv", Some("tv"), after(20)));

		assert_eq!(StreamMove::between(some("tv"), some("tv")), None);
		assert_eq!(StreamMove::between(None, some("tv")), None, "nobody to tell");
		let last = Some(moved.clone());
		assert_eq!(StreamMove::after(last.clone(), some("tv"), some("phone")), last);
		assert_eq!(
			StreamMove::after(last.clone(), some("phone"), some("phone")),
			last,
			"it reconnects"
		);
		let back = StreamMove::after(last, some("phone"), some("tv")).unwrap();
		assert_eq!((back.from.as_str(), back.to.as_deref()), ("phone", Some("tv")));
	}
}
