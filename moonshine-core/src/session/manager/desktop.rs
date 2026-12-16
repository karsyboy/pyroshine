//! Attachment and reconnect deadlines of a Desktop Mode session.

use crate::session::SystemSession;
use crate::session::status::ClientPresence;
use std::time::{Duration, Instant};
use tokio::sync::watch;

use super::SessionShutdownReason;
use super::session_core::SessionCore;
use super::state::Lifecycle;

/// The desktop lease survives video generations. Observe authenticated control
/// ownership directly, never the management UI or raw protocol traffic.
pub(super) fn spawn_desktop_deadlines(
	core: SessionCore<SystemSession>,
	mut presence: watch::Receiver<ClientPresence>,
	attach: Duration,
	grace: Duration,
) {
	tokio::spawn(async move {
		let mut status = core.subscribe_status();
		let mut clock: Option<crate::desktop::grace::Grace> = None;
		let mut published = None;
		let mut grace_revision = 0u64;
		loop {
			if core.shutdown.is_shutdown_triggered() {
				return;
			}
			let current_presence = *presence.borrow_and_update();
			let info = {
				let inner = core.lock().await;
				match &inner.lifecycle {
					Lifecycle::Live(live)
						if live.record.context.application.mode
							== crate::session::application::SessionMode::Desktop =>
					{
						live.record.desktop_lease.as_ref().map(|lease| {
							(
								live.record.epoch,
								lease.clone(),
								inner.authorization_tx.as_ref().map(|tx| tx.borrow().generation())
									== Some(current_presence.generation)
									&& current_presence.attached,
							)
						})
					},
					_ => None,
				}
			};
			let now = Instant::now();
			match info {
				Some((epoch, lease, attached)) => {
					if clock.as_ref().is_none_or(|c| c.epoch != epoch) {
						clock = Some(crate::desktop::grace::Grace::new(epoch, lease, now, attach, grace));
						published = None;
					}
					let current = clock.as_mut().expect("created above");
					current.observe(now, attached);
					if current.expired(now) {
						let mut inner = core.lock().await;
						// A reconnect may have authenticated while the lock was pending.
						let present = *presence.borrow();
						let attached = inner.authorization_tx.as_ref().map(|tx| tx.borrow().generation())
							== Some(present.generation)
							&& present.attached;
						if !attached {
							core.begin_teardown(&mut inner, Some(epoch), SessionShutdownReason::DesktopGraceExpired);
						}
						clock = None;
						published = None;
					} else if published != Some(current.deadline) {
						published = Some(current.deadline);
						grace_revision += 1;
						let revision = grace_revision;
						let client = crate::desktop::Client::observer(current.lease.clone());
						let deadline_ms = current.deadline.map(|deadline| {
							let remaining = deadline.saturating_duration_since(Instant::now());
							let epoch = std::time::SystemTime::now()
								.duration_since(std::time::UNIX_EPOCH)
								.unwrap_or_default();
							epoch.saturating_add(remaining).as_millis().min(u64::MAX as u128) as u64
						});
						tokio::task::spawn_blocking(move || {
							if let Err(error) = client.grace(deadline_ms, revision) {
								tracing::debug!(%error,"Desktop grace status update failed");
							}
						});
					}
				},
				None => {
					clock = None;
					published = None;
				},
			}
			let deadline = clock.as_ref().and_then(|c| c.deadline);
			tokio::select! {
				_ = core.shutdown.wait_shutdown_triggered() => return,
				changed = status.changed() => if changed.is_err() { return; },
				changed = presence.changed() => if changed.is_err() { return; },
				_ = async { match deadline { Some(d) => tokio::time::sleep_until(d.into()).await, None => std::future::pending::<()>().await } } => {},
			}
		}
	});
}
