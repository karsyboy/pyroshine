//! Creating a session and launching its application.

use crate::session::SessionContext;
use crate::session::SessionKeys;
use crate::session::application_unit_name;
use crate::session::client_observation::HttpObservation;
use crate::session::failure::{SessionFailure, StopCauseSlot};
use crate::session::pause::GamePause;
use async_shutdown::ShutdownManager;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::watch;

use super::backend::SessionBackend;
use super::choosing::Choosing;
use super::session_core::SessionCore;
use super::state::{Lifecycle, LiveSession, SessionRecord, SessionState};
use super::teardown::SESSION_TEARDOWN_DEADLINE;
use super::transition::TransitionKind;

impl<B: SessionBackend> SessionCore<B> {
	/// Initialize a new session with the provided context.
	///
	/// The session is not launched until `launch_session` is called. A
	/// previous session that is still stopping is awaited first, and a client’s
	/// network test ends before the game starts.
	pub(crate) async fn initialize_session(&self, context: SessionContext) -> Result<(), SessionFailure> {
		self.initialize_session_observed(context, None).await
	}

	pub(crate) async fn initialize_session_observed(
		&self,
		mut context: SessionContext,
		observation: Option<HttpObservation>,
	) -> Result<(), SessionFailure> {
		let _no_test = self.network_tests.hold_off().await;
		let observation = observation.filter(|_| context.application.mode.is_game() && context.browser.is_none());
		if context.hdr {
			context.output_luminance = observation.map(|http| {
				crate::session::client_observation::ClientObservation::new(http, context.client_identity.as_deref())
					.luminance()
			});
		}
		let (ticket, keys_tx, foreground_tx, cause) = loop {
			let mut guard = self.lock().await;
			if self.shutdown.is_shutdown_triggered() {
				tracing::warn!("Service is shutting down; rejecting InitializeSession command.");
				return Err(SessionFailure::shutting_down());
			}
			match &guard.lifecycle {
				Lifecycle::Idle => {},
				Lifecycle::Live(_) => {
					tracing::warn!("Session already initialized, rejecting InitializeSession command.");
					return Err(SessionFailure::new(
						"session_exists",
						"Another session is already running on this host.",
					)
					.with_hint(
						"Resume it from Moonlight, or end it (Moonlight's Quit, or End session in the Pyroshine app) first.",
					));
				},
				Lifecycle::Stopping(waiter) => {
					let waiter = waiter.clone();
					drop(guard);
					tracing::info!("Waiting for the previous session to finish stopping.");
					if !matches!(
						tokio::time::timeout(SESSION_TEARDOWN_DEADLINE, waiter.wait()).await,
						Ok(Ok(()))
					) {
						tracing::warn!("Previous session did not stop; rejecting InitializeSession command.");
						return Err(SessionFailure::see_log(
							"previous_session_stuck",
							"The previous session did not finish stopping.",
						));
					}
					continue;
				},
			}

			// Extract the raw keys from context and create the watch channel.
			let session_keys = match context.keys {
				SessionKeys::Keys(data) => data,
				SessionKeys::Rx(_) => {
					tracing::error!("Session keys already initialized as a watch receiver");
					return Err(SessionFailure::see_log(
						"internal_error",
						"Pyroshine rejected the session keys.",
					));
				},
			};
			let published = guard.key_ledger.publish_admitted(session_keys).map_err(|error| {
				tracing::warn!(?error, "Rejected session key publication");
				SessionFailure::new(
					"rtsp_key_admission",
					"Pyroshine rejected the session keys; reconnect with a fresh key.",
				)
			})?;
			let (tx, rx) = watch::channel(published);
			context.keys = SessionKeys::Rx(rx);

			let epoch = guard.next_epoch.advance();
			let stop = ShutdownManager::new();
			let cause = StopCauseSlot::default();
			let (foreground_tx, foreground) = watch::channel(None);
			guard.lifecycle = Lifecycle::Live(Box::new(LiveSession {
				record: SessionRecord {
					epoch,
					stop: stop.clone(),
					launch_stop: ShutdownManager::new(),
					owner: context.client_identity.clone(),
					moved: None,
					curtain_lifted: false,
					context: context.clone(),
					foreground,
					steam_game: None,
					streams: None,
					application_unit: None,
					pause: None,
					choosing: None,
					start_latches: Vec::new(),
					started_at: SystemTime::now(),
					first_generation: None,
					cause: cause.clone(),
					capture: None,
					desktop_lease: None,
					desktop_codec_mask: None,
					desktop_video: None,
				},
				state: None,
				transition: None,
			}));
			let ticket = guard
				.begin_transition(TransitionKind::Initialize)
				.map_err(|_| SessionFailure::busy("The new session could not be started."))?;
			self.spawn_watchdog(epoch, stop);
			break (ticket, tx, foreground_tx, cause);
		};

		let client_ip = context.client_ip;
		let options = context.options.clone();
		let browser = context.browser.clone();
		let identity = context.client_identity.clone();
		let core = self.clone();
		let task = tokio::spawn(async move {
			let result = ticket
				.stop
				.wrap_cancel(
					core.backend
						.initialize(context, ticket.stop.clone(), cause.clone(), foreground_tx),
				)
				.await;
			let mut guard = core.lock().await;
			let outcome = match result {
				Ok(Ok(session)) => {
					let state = SessionState::Initialized(session);
					if guard.committable(&ticket).is_none() {
						guard.orphan(&ticket, state);
						Err(SessionFailure::cancelled())
					} else if guard
						.rotate_authorization(client_ip, options, browser, observation, identity.as_deref())
						.is_err()
					{
						let failure = SessionFailure::see_log(
							"internal_error",
							"Pyroshine could not authorize the client for the new session.",
						);
						cause.record(failure.stop_cause());
						core.fail_transition(&mut guard, &ticket, Some(state));
						Err(failure)
					} else {
						// Set here so keys exist only for an initialized session.
						guard.keys_tx = Some(keys_tx);
						let generation = guard.authorization_tx.as_ref().map(|tx| tx.borrow().generation());
						let live = guard.committable(&ticket).expect("checked above");
						live.record.first_generation = generation;
						live.state = Some(state);
						live.transition = None;
						tracing::info!(
							epoch = %ticket.epoch,
							"Session initialized successfully, waiting to be launched."
						);
						Ok(())
					}
				},
				Ok(Err(failure)) => {
					cause.record(failure.stop_cause());
					core.fail_transition(&mut guard, &ticket, None);
					Err(failure)
				},
				Err(_) => Err(SessionFailure::cancelled()),
			};
			drop(guard);
			drop(ticket);
			outcome
		});
		task.await.map_err(|e| {
			tracing::error!("Session initialization task failed: {e}");
			SessionFailure::see_log("internal_error", "Session initialization failed unexpectedly.")
		})?
	}

	/// Launch the session by starting the compositor and application, but don't start streams until RTSP ANNOUNCE is received.
	///
	/// The launch is owned by the manager: if the caller stops waiting (e.g.
	/// an HTTP timeout), it still commits or is cancelled by a session stop.
	pub(crate) async fn launch_session(&self) -> Result<(), SessionFailure> {
		self.launch_session_checked(None).await
	}

	pub(super) async fn launch_session_checked(
		&self,
		grant: Option<&crate::session::authorization::StreamAuthorization>,
	) -> Result<(), SessionFailure> {
		let (ticket, session, cause, game_mode) = {
			let mut guard = self.lock().await;
			if grant.is_some_and(|grant| !guard.is_current(grant)) {
				return Err(SessionFailure::cancelled());
			}
			let Some(live) = guard.live() else {
				tracing::warn!("LaunchSession rejected: no active session");
				return Err(SessionFailure::cancelled());
			};
			if !matches!(live.state, Some(SessionState::Initialized(_))) || live.transition.is_some() {
				tracing::warn!(
					state = live.state.as_ref().map(SessionState::name),
					transition = ?live.transition.map(|t| t.kind),
					"LaunchSession rejected: session is not waiting to be launched"
				);
				return Err(SessionFailure::busy("The session is not waiting to be launched."));
			}
			let ticket = guard
				.begin_transition(TransitionKind::Launch)
				.map_err(|_| SessionFailure::busy("The session could not be launched."))?;
			let live = guard.live().expect("checked above");
			// Recorded before anything can create the unit. Desktop Mode
			// launches no application, so its teardown stops no unit.
			if live.record.context.application.mode.is_game() {
				live.record.application_unit = Some(application_unit_name());
				live.record.pause = Some(Arc::new(GamePause::new(application_unit_name())));
			}
			// Before the application starts, so Steam's first log lines (an
			// update right after start) are not mistaken for earlier history.
			// With a choice of profiles, that is only then.
			if live.record.context.launch_metadata.selection.is_none() {
				live.record.steam_game =
					crate::session::steam_game::observe(&live.record.context.application, live.record.stop.clone());
			}
			let Some(SessionState::Initialized(session)) = live.state.take() else {
				unreachable!("checked above");
			};
			(
				ticket,
				session,
				live.record.cause.clone(),
				live.record.context.application.mode.is_game(),
			)
		};

		tracing::info!("Launching session (starting compositor and app).");
		let core = self.clone();
		let task = tokio::spawn(async move {
			let launch = core.backend.launch(session, ticket.launch_stop.clone());
			let result = if game_mode {
				// The backend owns cancellation through host cleanup; do not drop its
				// capture/audio handles by racing the worker shutdown against it.
				Ok(launch.await)
			} else {
				ticket.stop.wrap_cancel(launch).await
			};
			let mut guard = core.lock().await;
			let outcome = match result {
				Ok(Ok(launched)) => {
					let capture = B::capture_details(&launched);
					let desktop_lease = B::desktop_lease(&launched);
					let desktop_codec_mask = B::desktop_codec_mask(&launched);
					let desktop_video = B::desktop_video(&launched);
					let place = B::place(&launched);
					let state = SessionState::Launched(launched);
					match guard.committable(&ticket) {
						Some(live) => {
							live.record.capture = capture;
							live.record.desktop_lease = desktop_lease;
							live.record.desktop_codec_mask = desktop_codec_mask;
							live.record.desktop_video = desktop_video;
							live.record.choosing = place.map(|place| Choosing::begin(&mut live.record, place));
							live.state = Some(state);
							live.transition = None;
							guard.progress_at = Instant::now();
							tracing::info!("Session launched successfully, waiting for RTSP ANNOUNCE.");
							Ok(())
						},
						None => {
							guard.orphan(&ticket, state);
							Err(SessionFailure::cancelled())
						},
					}
				},
				Ok(Err(failure)) => {
					tracing::error!(code = failure.code, %failure, "Failed to launch session.");
					cause.record(failure.stop_cause());
					core.fail_transition(&mut guard, &ticket, None);
					Err(failure)
				},
				Err(_) => {
					tracing::info!("Session launch cancelled.");
					Err(SessionFailure::cancelled())
				},
			};
			drop(guard);
			drop(ticket);
			outcome
		});
		task.await.map_err(|e| {
			tracing::error!("Session launch task failed: {e}");
			SessionFailure::see_log("internal_error", "Launching the session failed unexpectedly.")
		})?
	}
}
