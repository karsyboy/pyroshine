//! Ordered, bounded teardown with a single owner.

use crate::ShutdownReason;
use crate::sandbox::StopError;
use crate::session::SessionScope;
use crate::session::error::SessionError;
use crate::session::ids::SessionEpoch;
use crate::session::status::{StopRecord, TeardownFailure};
use async_shutdown::ShutdownManager;
use std::time::{Duration, SystemTime};
use tokio::sync::watch;

use super::SessionShutdownReason;
use super::backend::SessionBackend;
use super::session_core::SessionCore;
use super::state::{Lifecycle, LiveSession, SessionManagerInner, SessionState};
use super::transition::TransitionKind;

/// Bound for stopping the application lifecycle, including host cleanup.
const APPLICATION_STOP_TIMEOUT: Duration = crate::session::application::APPLICATION_STOP_DEADLINE;

/// Bound for every session worker to exit and release its resources.
const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// End-to-end teardown deadline, from the stop request through application
/// cleanup and every worker's exit. Exceeding it, or failing to establish that
/// the application terminated, is a terminal failure: the session stays
/// `Stopping` (it may still own resources) and the service shuts down so its
/// supervisor can restart it.
pub(crate) const SESSION_TEARDOWN_DEADLINE: Duration =
	Duration::from_secs(APPLICATION_STOP_TIMEOUT.as_secs() + WORKER_SHUTDOWN_TIMEOUT.as_secs());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TeardownStatus {
	Running,
	Completed,
	Failed,
}

/// Completion of one session teardown.
#[derive(Clone)]
pub(super) struct TeardownWaiter(watch::Receiver<TeardownStatus>);

impl TeardownWaiter {
	pub(super) async fn wait(mut self) -> Result<(), SessionError> {
		match self.0.wait_for(|status| *status != TeardownStatus::Running).await {
			Ok(status) if *status == TeardownStatus::Completed => Ok(()),
			_ => Err(SessionError::Teardown),
		}
	}
}

impl<B: SessionBackend> SessionCore<B> {
	/// Begin tearing down the live session, or join the teardown in progress.
	/// `epoch` restricts the request to one session (stale watchdogs are no-ops).
	pub(super) fn begin_teardown(
		&self,
		guard: &mut SessionManagerInner<B>,
		epoch: Option<SessionEpoch>,
		reason: SessionShutdownReason,
	) -> Option<TeardownWaiter> {
		match &guard.lifecycle {
			Lifecycle::Idle => return None,
			Lifecycle::Stopping(waiter) => return Some(waiter.clone()),
			Lifecycle::Live(live) if epoch.is_some_and(|epoch| epoch != live.record.epoch) => return None,
			Lifecycle::Live(_) => {},
		}
		let (done, waiter) = watch::channel(TeardownStatus::Running);
		let waiter = TeardownWaiter(waiter);
		let Lifecycle::Live(live) = std::mem::replace(&mut guard.lifecycle, Lifecycle::Stopping(waiter.clone())) else {
			unreachable!("checked above");
		};
		// The cause is decided now: an application exit observed while
		// teardown stops it is a consequence, not the reason for this stop.
		live.record.cause.seal();
		// Retire every identifier immediately: nothing may negotiate, discover
		// endpoints or commit into a session that is being torn down.
		guard.keys_tx = None;
		guard.pending = None;
		guard.resume_request = None;
		guard.authorization_tx = None;
		guard.client_observation = None;
		tokio::spawn(self.clone().run_teardown(*live, reason, done));
		Some(waiter)
	}

	/// The single asynchronous owner of a session's teardown.
	async fn run_teardown(
		self,
		live: LiveSession<B>,
		reason: SessionShutdownReason,
		done: watch::Sender<TeardownStatus>,
	) {
		let LiveSession {
			mut record,
			state,
			transition,
		} = live;
		let epoch = record.epoch;
		let cause = record.cause.clone();
		tracing::info!(
			%epoch,
			?reason,
			state = state.as_ref().map(SessionState::name),
			transition = ?transition.map(|t| t.kind),
			"Stopping session"
		);
		let desktop_session = record.context.application.mode == crate::session::application::SessionMode::Desktop;
		let allowance = if desktop_session {
			Duration::from_secs(30)
		} else {
			SESSION_TEARDOWN_DEADLINE
		};
		let deadline = tokio::time::Instant::now() + allowance;
		let result = tokio::time::timeout_at(deadline, async {
			let mut application = record.application_unit;
			let mut application_result = Ok(());
			// Cancel an in-flight Game Mode launch separately from worker shutdown.
			// Its backend stops the owner before dropping the partially launched state.
			// Wait for handback so a late registration cannot escape stop_application.
			let cancelling_launch =
				!desktop_session && transition.is_some_and(|transition| transition.kind == TransitionKind::Launch);
			// The same for the start of an application after the choice of its profile.
			if cancelling_launch || record.choosing.is_some() {
				let _ = record.launch_stop.trigger_shutdown(reason);
				record.launch_stop.wait_shutdown_complete().await;
			}
			// In ordinary stop (or after launch handback), keep session services alive
			// until the owner has finished. Other in-flight transitions retain their
			// existing worker cancellation boundary.
			if (transition.is_none() || cancelling_launch)
				&& let Some(unit) = application.take()
			{
				application_result = self.stop_application(unit).await;
			}
			let _ = record.stop.trigger_shutdown(reason);
			drop((state, record.choosing.take()));
			// Every worker and transition holds this open until its sockets,
			// threads, GPU objects and checked-out state are released.
			record.stop.wait_shutdown_complete().await;
			let orphans: Vec<_> = {
				let mut guard = self.lock().await;
				let (orphans, rest) = std::mem::take(&mut guard.orphans)
					.into_iter()
					.partition(|(orphan_epoch, _)| *orphan_epoch <= epoch);
				guard.orphans = rest;
				orphans
			};
			drop(orphans);
			if let Some(unit) = application {
				application_result = self.stop_application(unit).await;
			}
			// Workers are released either way; both termination and successful cleanup
			// are required before the session can become idle.
			application_result
		})
		.await;
		// If the deadline expired before reaching worker shutdown, still request it.
		let _ = record.stop.trigger_shutdown(reason);

		let mut failure = match result {
			Ok(Ok(())) => None,
			Ok(Err(StopError::ApplicationNotStopped)) => Some(TeardownFailure::ApplicationNotStopped),
			Ok(Err(StopError::CleanupFailed)) => Some(TeardownFailure::ApplicationCleanupFailed),
			Err(_) => Some(TeardownFailure::DeadlineExceeded),
		};
		if desktop_session
			&& failure.is_none()
			&& !tokio::time::timeout_at(deadline, self.backend.desktop_restored())
				.await
				.unwrap_or(false)
		{
			failure = Some(TeardownFailure::DesktopNotRestored);
		}
		let mut guard = self.lock().await;
		guard.last_stop = Some(StopRecord {
			epoch,
			reason,
			cause: cause.get(),
			failure,
			at: SystemTime::now(),
		});
		let result = match failure {
			None => Ok(()),
			Some(TeardownFailure::ApplicationNotStopped) => {
				Err("the application unit's termination could not be established")
			},
			Some(TeardownFailure::ApplicationCleanupFailed) => {
				Err("a host cleanup command or sandbox helper could not be confirmed stopped")
			},
			Some(TeardownFailure::DeadlineExceeded) => Err("teardown exceeded its deadline"),
			Some(TeardownFailure::DesktopNotRestored) => Err("desktop restoration is incomplete"),
		};
		match result {
			Ok(()) => {
				guard.lifecycle = Lifecycle::Idle;
				drop(guard);
				tracing::info!(%epoch, "Session stopped; ready for a new session.");
				done.send_replace(TeardownStatus::Completed);
				release_freed_memory();
			},
			Err(detail) if failure == Some(TeardownFailure::DesktopNotRestored) => {
				// The application and all streaming workers are already gone.
				// Desktop Guard owns its durable journal independently; only a
				// later Desktop Mode launch must wait for that recovery.
				guard.lifecycle = Lifecycle::Idle;
				drop(guard);
				tracing::warn!(
					%epoch,
					detail,
					"Desktop recovery remains pending; Game Mode is available"
				);
				done.send_replace(TeardownStatus::Completed);
				release_freed_memory();
			},
			Err(detail) => {
				// Workers may still own ports, the Pulse socket or GPU objects, or the
				// application may still run: never report idle. Restarting the service
				// is the only safe recovery.
				guard.teardown_failed = true;
				crate::kept::left_behind();
				drop(guard);
				tracing::error!(
					%epoch,
					detail,
					deadline_secs = allowance.as_secs(),
					"Session teardown failed; refusing new sessions until recovery"
				);
				let _ = self.shutdown.trigger_shutdown(ShutdownReason::SessionManagerShutdown);
				done.send_replace(TeardownStatus::Failed);
			},
		}
	}

	/// Whether the entire application lifecycle stopped successfully.
	async fn stop_application(&self, unit: &'static str) -> Result<(), StopError> {
		match tokio::time::timeout(APPLICATION_STOP_TIMEOUT, self.backend.stop_application(unit)).await {
			Ok(result) => result,
			Err(_) => {
				tracing::error!(
					unit,
					timeout_secs = APPLICATION_STOP_TIMEOUT.as_secs(),
					"Timed out stopping the application lifecycle"
				);
				Err(StopError::ApplicationNotStopped)
			},
		}
	}

	/// Watch a session for a stop from any worker and give it to teardown.
	pub(super) fn spawn_watchdog(&self, epoch: SessionEpoch, stop: ShutdownManager<SessionShutdownReason>) {
		let core = self.clone();
		tokio::spawn(async move {
			let reason = stop.wait_shutdown_triggered().await;
			// This task owns nothing that teardown cancels; it only hands over.
			let mut guard = core.lock().await;
			let requested = matches!(
				reason,
				SessionShutdownReason::UserStopped | SessionShutdownReason::ManagerShutdown
			);
			// An application exiting because teardown stopped it is expected.
			if requested || matches!(guard.lifecycle, Lifecycle::Stopping(_)) {
				tracing::debug!(?reason, "Session stop observed.");
			} else {
				tracing::warn!(?reason, "Session stopped unexpectedly.");
			}
			core.begin_teardown(&mut guard, Some(epoch), reason);
		});
	}

	/// A failed browser launch may clean up only the generation it owns.
	pub(super) async fn stop_browser_launch(
		&self,
		grant: &crate::session::authorization::StreamAuthorization,
	) -> Result<(), SessionError> {
		let waiter = {
			let mut guard = self.lock().await;
			if grant.browser().is_none() || !guard.is_current(grant) {
				return Ok(());
			}
			self.begin_teardown(&mut guard, None, SessionShutdownReason::UserStopped)
		};
		if let Some(waiter) = waiter {
			waiter.wait().await?;
		}
		Ok(())
	}

	/// Stop the session (if any) and wait until its teardown has completed.
	pub(super) async fn stop(&self, reason: SessionShutdownReason) -> Result<(), SessionError> {
		let waiter = {
			let mut guard = self.lock().await;
			self.begin_teardown(&mut guard, None, reason)
		};
		match waiter {
			Some(waiter) => waiter.wait().await,
			None => Ok(()),
		}
	}

	/// Stop the session and return to `Idle`. Returns only after every owned
	/// worker, socket and the application unit have been released.
	pub(crate) async fn stop_session(&self) -> Result<(), SessionError> {
		self.stop(SessionShutdownReason::UserStopped).await
	}

	/// Stop the session for a client, if `scope` covers it. Ownership is
	/// compared under the lifecycle lock: a session that another client resumed
	/// meanwhile is not stopped.
	pub(crate) async fn stop_session_in_scope(&self, scope: &SessionScope) -> Result<(), SessionError> {
		let waiter = {
			let mut guard = self.lock().await;
			if !guard.admits_scope(scope) {
				return Err(SessionError::OtherOwner);
			}
			self.begin_teardown(&mut guard, None, SessionShutdownReason::UserStopped)
		};
		match waiter {
			Some(waiter) => waiter.wait().await,
			None => Ok(()),
		}
	}

	/// Compare and stop under the lifecycle lock. An integration's stale End
	/// Game action cannot tear down a different application that replaced it.
	pub(crate) async fn stop_session_if_application(
		&self,
		expected_id: i32,
		scope: &SessionScope,
	) -> Result<bool, SessionError> {
		let waiter = {
			let mut guard = self.lock().await;
			if !guard.admits_scope(scope) {
				return Err(SessionError::OtherOwner);
			}
			if !matches!(&guard.lifecycle, Lifecycle::Live(live) if live.record.context.application_id == expected_id) {
				return Ok(false);
			}
			self.begin_teardown(&mut guard, None, SessionShutdownReason::UserStopped)
		};
		if let Some(waiter) = waiter {
			waiter.wait().await?;
		}
		Ok(true)
	}

	/// An asynchronous desktop restore must not stop a replacement Game Mode.
	pub(crate) async fn stop_desktop_if_epoch(&self, epoch: SessionEpoch) -> Result<(), SessionError> {
		let waiter = {
			let mut guard = self.lock().await;
			if !matches!(&guard.lifecycle, Lifecycle::Live(live)
				if live.record.epoch == epoch && live.record.context.application.mode == crate::session::application::SessionMode::Desktop)
			{
				return Ok(());
			}
			self.begin_teardown(&mut guard, Some(epoch), SessionShutdownReason::UserStopped)
		};
		if let Some(waiter) = waiter {
			waiter.wait().await?;
		}
		Ok(())
	}
}

/// Return memory freed by the stopped session to the system. Each session's
/// threads get their own glibc arenas, which keep freed memory: without this a
/// long-running service grew about 12 MiB per session up to a ~240 MiB plateau
/// (30 sessions). Runs off the runtime; trimming walks every arena.
fn release_freed_memory() {
	#[cfg(target_env = "gnu")]
	tokio::task::spawn_blocking(|| {
		// SAFETY: `malloc_trim` only releases free memory and is thread-safe.
		unsafe { libc::malloc_trim(0) };
	});
}
