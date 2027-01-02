//! Ends a Game Mode session whose client stayed away
//! (`[stream].close_after_disconnect_secs`). Desktop Mode has a deadline of its
//! own (`desktop`).

use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::SessionShutdownReason;
use super::backend::SessionBackend;
use super::session_core::SessionCore;
use crate::session::ids::{AuthorizationGeneration, SessionEpoch};
use crate::session::status::{ClientPresence, LifecycleStatus, ManagerStatus};

/// How long the client of the live session has been away.
#[derive(Default)]
pub(super) struct Away {
	epoch: Option<SessionEpoch>,
	/// A session nobody streamed yet is still starting.
	streamed: bool,
	generation: Option<AuthorizationGeneration>,
	/// The last departure that started the wait ([`ClientPresence::left_at`]).
	left_at: Option<Instant>,
	since: Option<Instant>,
}

impl Away {
	/// Since when nobody streams the session. A `/resume` starts the wait again,
	/// so a slow reconnect is not cut off, and one that fails does not end it.
	pub(super) fn observe(
		&mut self,
		now: Instant,
		status: &ManagerStatus,
		presence: &ClientPresence,
	) -> Option<Instant> {
		let LifecycleStatus::Live(live) = &status.lifecycle else {
			*self = Self::default();
			return None;
		};
		if self.epoch != Some(live.epoch) {
			*self = Self {
				epoch: Some(live.epoch),
				..Self::default()
			};
		}
		let presence = presence.of(live.generation);
		if presence.attached {
			self.streamed = true;
			self.since = None;
		} else if presence.left_at.is_some() && presence.left_at != self.left_at {
			// Its client may have come and gone since the last look.
			self.streamed = true;
			self.left_at = presence.left_at;
			self.since = presence.left_at;
		} else if self.streamed && (self.since.is_none() || self.generation != live.generation) {
			self.since = Some(now);
		}
		self.generation = live.generation;
		self.since
	}
}

pub(super) fn spawn_away_deadline<B: SessionBackend>(
	core: SessionCore<B>,
	mut presence: watch::Receiver<ClientPresence>,
	patience: Duration,
) {
	tokio::spawn(async move {
		let mut status = core.subscribe_status();
		let mut away = Away::default();
		loop {
			let since = away.observe(
				Instant::now(),
				&status.borrow_and_update(),
				&presence.borrow_and_update(),
			);
			let expired = async {
				match since {
					Some(since) => tokio::time::sleep_until((since + patience).into()).await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				_ = core.shutdown.wait_shutdown_triggered() => return,
				changed = status.changed() => if changed.is_err() { return },
				changed = presence.changed() => if changed.is_err() { return },
				() = expired => {
					let mut guard = core.lock().await;
					// A client may have come back while the lock was awaited.
					let since = away.observe(Instant::now(), &guard.status(), &presence.borrow());
					if since.is_some_and(|since| since.elapsed() >= patience) {
						if guard.live().is_some_and(|live| live.record.context.application.mode.is_game()) {
							tracing::info!(
								seconds = patience.as_secs(),
								"The client did not come back; ending the session"
							);
							core.begin_teardown(&mut guard, away.epoch, SessionShutdownReason::ClientStayedAway);
						}
						// Once for each session.
						away.streamed = false;
						away.since = None;
					}
				},
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::status::LiveStatus;

	#[test]
	fn the_wait_starts_when_a_streaming_client_leaves() {
		let start = Instant::now();
		let at = |seconds| start + Duration::from_secs(seconds);
		let status = |epoch, generation| ManagerStatus {
			lifecycle: LifecycleStatus::Live(LiveStatus {
				client_profile: None,
				epoch: SessionEpoch::new(epoch),
				transition: None,
				streams_committed: true,
				stopping: false,
				reconnect_pending: false,
				generation: Some(AuthorizationGeneration::new(generation)),
				first_generation: None,
				choosing: false,
				profile: None,
				awaiting_since: start,
			}),
			last_stop: None,
		};
		let presence = |generation, attached| ClientPresence {
			generation: AuthorizationGeneration::new(generation),
			attached,
			was_attached: true,
			..Default::default()
		};
		let mut away = Away::default();
		assert_eq!(
			away.observe(at(0), &status(1, 1), &presence(0, false)),
			None,
			"it starts"
		);
		assert_eq!(away.observe(at(1), &status(1, 1), &presence(1, true)), None);
		assert_eq!(away.observe(at(2), &status(1, 1), &presence(1, false)), Some(at(2)));
		assert_eq!(away.observe(at(5), &status(1, 1), &presence(1, false)), Some(at(2)));
		// A resume that gets no further.
		assert_eq!(away.observe(at(6), &status(1, 2), &presence(1, false)), Some(at(6)));
		assert_eq!(away.observe(at(7), &status(1, 2), &presence(2, false)), Some(at(6)));
		assert_eq!(away.observe(at(8), &status(1, 2), &presence(2, true)), None, "back");
		assert_eq!(away.observe(at(9), &status(1, 2), &presence(2, false)), Some(at(9)));
		// A visit that nobody saw, and one more, which starts the wait again.
		let left = |generation, seconds| ClientPresence {
			left_at: Some(at(seconds)),
			..presence(generation, false)
		};
		assert_eq!(away.observe(at(20), &status(1, 3), &left(2, 9)), Some(at(20)), "stale");
		assert_eq!(away.observe(at(25), &status(1, 3), &left(3, 22)), Some(at(22)));
		assert_eq!(away.observe(at(26), &status(1, 3), &left(3, 24)), Some(at(24)));
		// A resume starts it again, too.
		assert_eq!(away.observe(at(27), &status(1, 4), &left(3, 24)), Some(at(27)));
		assert_eq!(away.observe(at(28), &status(1, 4), &presence(4, false)), Some(at(27)));
		// Once it ended, the same departure does not start it again.
		assert_eq!(away.observe(at(30), &status(1, 4), &left(4, 29)), Some(at(29)));
		(away.streamed, away.since) = (false, None);
		assert_eq!(away.observe(at(31), &status(1, 4), &left(4, 29)), None);
		// The next session starts from nothing.
		assert_eq!(away.observe(at(40), &status(2, 5), &left(4, 29)), None);
		assert_eq!(away.observe(at(44), &status(2, 5), &left(5, 42)), Some(at(42)));
		assert_eq!(
			away.observe(at(45), &ManagerStatus::default(), &presence(5, false)),
			None
		);
	}
}
