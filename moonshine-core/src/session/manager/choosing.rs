//! A session whose player chooses the profile first (`session::profile_choice`).
//!
//! It is launched and streams like any other, but without an application. The choice starts that in
//! the same session: the record gets the profile's application, and the backend starts it with what
//! the launch prepared. Whoever stops the session meanwhile stops that start first, as in a launch.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::session::application::ApplicationConfig;
use crate::session::failure::{SessionFailure, StopCause};
use crate::session::profile_choice::{Answer, ProfileSelection};
use crate::session::status::ClientPresence;
use crate::session::steam_game::{self, SteamGame};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::away::Away;
use super::backend::SessionBackend;
use super::session_core::SessionCore;
use super::state::{SessionManagerInner, SessionRecord};
use super::{SessionManager, SessionShutdownReason};

/// How long a selection waits for a client that left: enough for one that changes its picture's size
/// or its network, and no longer, because nothing runs.
const GRACE: Duration = Duration::from_secs(10);

/// What a session has for the application that the player chooses the profile of.
pub(super) struct Choosing<B: SessionBackend> {
	/// Where the application starts.
	place: Arc<B::Place>,
	/// Tells about the game's state once it is started.
	steam_game: Option<Arc<watch::Sender<Option<SteamGame>>>>,
	/// Follows the game that was started last.
	follower: Option<AbortHandle>,
	/// It is being started.
	starting: bool,
	/// The one that runs.
	pub(super) application: Option<B::Application>,
}

impl<B: SessionBackend> Choosing<B> {
	/// For the session of `record`, which was launched without an application.
	pub(super) fn begin(record: &mut SessionRecord<B>, place: B::Place) -> Self {
		let steam_game = steam_game::expect(&record.context.application).map(|(sender, receiver)| {
			record.steam_game = Some(receiver);
			Arc::new(sender)
		});
		Self {
			place: Arc::new(place),
			steam_game,
			follower: None,
			starting: false,
			application: None,
		}
	}
}

impl<B: SessionBackend> SessionManagerInner<B> {
	/// The live session, if its player still makes `selection`.
	fn choosing(&mut self, selection: &ProfileSelection) -> Option<&mut SessionRecord<B>> {
		let record = &mut self.live()?.record;
		let own = record.context.launch_metadata.selection.as_deref() == Some(selection);
		(own && !record.stop.is_shutdown_triggered()).then_some(record)
	}
}

impl<B: SessionBackend> SessionCore<B> {
	/// Start `application`, in the profile that it names, in the session of `selection`. After a failure
	/// the player can choose again. It is finished also if nobody waits for it.
	pub(crate) async fn launch_chosen(
		&self,
		selection: Arc<ProfileSelection>,
		application: ApplicationConfig,
	) -> Result<(), SessionFailure> {
		let (place, context, launch_stop, held) = {
			let mut guard = self.lock().await;
			let record = guard.choosing(&selection).ok_or_else(SessionFailure::cancelled)?;
			// Whoever stops the session waits for this.
			let held = record
				.launch_stop
				.delay_shutdown_token()
				.map_err(|_| SessionFailure::cancelled())?;
			let busy = || SessionFailure::busy("The application is started already.");
			let choosing = record.choosing.as_mut().ok_or_else(busy)?;
			if choosing.starting {
				return Err(busy());
			}
			choosing.starting = true;
			// Before the application starts, so that Steam's first log lines count.
			choosing.follower = choosing
				.steam_game
				.as_ref()
				.and_then(|sender| steam_game::follow(&application, sender.clone(), record.stop.clone()));
			record.context.application = application;
			let choosing = record.choosing.as_ref().expect("checked above");
			(
				choosing.place.clone(),
				record.context.clone(),
				record.launch_stop.clone(),
				held,
			)
		};
		selection.starting();
		let core = self.clone();
		let task = tokio::spawn(async move {
			let result = core.backend.launch_application(&place, &context, launch_stop).await;
			let mut guard = core.lock().await;
			let outcome = match (guard.choosing(&selection), result) {
				(Some(record), Ok(application)) => {
					tracing::info!(
						profile = context.application.profile,
						"The application runs in the chosen profile"
					);
					let choosing = record.choosing.as_mut().expect("nothing else takes it");
					choosing.starting = false;
					choosing.application = Some(application);
					record.context.launch_metadata.selection = None;
					Ok(())
				},
				(Some(record), Err(failure)) => {
					tracing::warn!(code = failure.code, %failure, "The application did not start in the chosen profile");
					let choosing = record.choosing.as_mut().expect("nothing else takes it");
					choosing.starting = false;
					if let Some(follower) = choosing.follower.take() {
						follower.abort();
					}
					if let Some(steam_game) = &choosing.steam_game {
						steam_game.send_replace(None);
					}
					// Nothing runs in that profile now.
					record.context.application.profile = None;
					Err(failure)
				},
				// The session is being stopped. Whoever does that stops the application too, by its name,
				// but not before this lets go of it.
				(None, result) => {
					drop(guard);
					if result.is_ok() {
						let unit = crate::session::application_unit_name();
						let _ = core.backend.stop_application(unit).await;
					}
					drop((result, held));
					return Err(SessionFailure::cancelled());
				},
			};
			drop((guard, held));
			outcome
		});
		task.await.map_err(|error| {
			tracing::error!("Starting the application in the chosen profile failed: {error}");
			SessionFailure::see_log("internal_error", "Starting the application failed unexpectedly.")
		})?
	}

	/// End the session of `selection`, whatever is being started in it. `cause` is for the operator.
	pub(crate) async fn end_selection(&self, selection: &ProfileSelection, cause: Option<&str>) {
		let waiter = {
			let mut guard = self.lock().await;
			let Some(record) = guard.choosing(selection) else {
				return;
			};
			if let Some(detail) = cause {
				record.cause.record(StopCause {
					detail: detail.into(),
					hint: None,
					unexpected: false,
					reported: false,
				});
			}
			let epoch = record.epoch;
			self.begin_teardown(&mut guard, Some(epoch), SessionShutdownReason::UserStopped)
		};
		if let Some(waiter) = waiter {
			let _ = waiter.wait().await;
		}
	}

	/// The player's next answer to `selection`, or [`Answer::Nobody`] once its client stayed away.
	/// `None` when there is no such selection any more.
	pub(super) async fn await_answer(
		&self,
		selection: &ProfileSelection,
		mut presence: watch::Receiver<ClientPresence>,
	) -> Option<Answer> {
		let mut status = self.subscribe_status();
		let mut away = Away::default();
		loop {
			self.lock().await.choosing(selection)?;
			let since = away.observe(
				Instant::now(),
				&status.borrow_and_update(),
				&presence.borrow_and_update(),
			);
			let expired = async {
				match since {
					Some(since) => tokio::time::sleep_until((since + GRACE).into()).await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				answer = selection.answer() => return Some(answer),
				() = expired => return Some(Answer::Nobody),
				changed = status.changed() => changed.ok()?,
				changed = presence.changed() => changed.ok()?,
			}
		}
	}
}

impl SessionManager {
	pub(crate) async fn await_answer(&self, selection: &ProfileSelection) -> Option<Answer> {
		self.core.await_answer(selection, self.presence_tx.subscribe()).await
	}

	pub(crate) async fn launch_chosen(
		&self,
		selection: Arc<ProfileSelection>,
		application: ApplicationConfig,
	) -> Result<(), SessionFailure> {
		self.core.launch_chosen(selection, application).await
	}

	pub(crate) async fn end_selection(&self, selection: &ProfileSelection, cause: Option<&str>) {
		self.core.end_selection(selection, cause).await;
	}

	/// The selection that the player makes now, if any.
	pub(crate) async fn selection(&self) -> Option<Arc<ProfileSelection>> {
		let context = self.get_session_context().await?;
		context.launch_metadata.selection
	}
}
