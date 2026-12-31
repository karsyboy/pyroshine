//! What the player chooses in the stream, when a launch has several profiles or its profile has a
//! PIN (`session::profile_choice`).
//!
//! The PIN is checked here, when the player has chosen, and nothing starts in a profile with a PIN
//! without it, whatever the window knew or sent.
//!
//! Deciding what may start stays here, as for every launch: when the player has chosen, the client's
//! list is made again, and only what it still offers in that profile starts. The operator may
//! have changed it meanwhile.

use std::sync::Arc;

use super::Webserver;
use super::client_list::{Place, Read};
use crate::profiles::pin::{Pin, Tried};
use crate::session::failure::{Problem, SessionFailure};
use crate::session::profile_choice::{Answer, Choice, ProfileSelection, registry_icons};

impl Webserver {
	/// A launch with these places begins with the selection in the stream: the player chooses one
	/// of several profiles, or types the PIN of the only one. Desktop Mode has no window of ours to
	/// ask in, so the PIN of the Main profile does not stand before it.
	pub(super) fn asks(&self, places: &[Place]) -> bool {
		match places {
			[] => false,
			[only] => only.entry.application.mode.is_game() && self.profiles.registry.has_pin(only.profile.as_deref()),
			_ => true,
		}
	}

	/// The selection of one of `places`, in which the client may start the application called `title`.
	/// The one that it used last is first, then the Main profile, then the others by name.
	pub(super) fn profile_selection(
		&self,
		title: String,
		places: Vec<Place<'_>>,
	) -> std::io::Result<Arc<ProfileSelection>> {
		let mut choices: Vec<_> = places
			.into_iter()
			.map(|Place { profile, .. }| Choice {
				name: self.profiles.name(profile.as_deref()),
				color: profile.as_deref().and_then(|id| self.profiles.color(id)),
				locked: self.profiles.registry.has_pin(profile.as_deref()),
				profile,
			})
			.collect();
		choices[1..].sort_by_cached_key(|choice| {
			choice
				.profile
				.as_ref()
				.map(|id| (choice.name.to_lowercase(), id.clone()))
		});
		// A restored backup may bring a name twice.
		let names: Vec<_> = choices.iter().map(|choice| choice.name.to_lowercase()).collect();
		for choice in &mut choices {
			let same = names.iter().filter(|name| **name == choice.name.to_lowercase()).count();
			if let Some(id) = choice.profile.as_ref().filter(|_| same > 1) {
				choice.name = format!("{} ({id})", choice.name);
			}
		}
		ProfileSelection::new(title, choices, registry_icons(self.profiles.registry.clone()))
	}

	/// Do what the player of `client` wants, until the application `id` runs or there is no session
	/// any more.
	pub(super) async fn follow_selection(self, selection: Arc<ProfileSelection>, client: String, id: i32) {
		let sessions = &self.session_manager;
		let mut answer = sessions.await_answer(&selection).await;
		loop {
			let (index, chosen, pin) = match answer {
				Some(Answer::Profile(index, pin)) => (index, &selection.choices[index], pin),
				Some(Answer::Leave) => {
					tracing::info!("The player left the selection of a profile");
					let cause = "The player left the selection of a profile.";
					return sessions.end_selection(&selection, Some(cause)).await;
				},
				Some(Answer::Nobody) => {
					let cause = "The session was ended because nobody chose a profile.";
					return sessions.end_selection(&selection, Some(cause)).await;
				},
				None => return,
			};
			let tried = self.try_pin(chosen.profile.clone(), pin).await;
			if !tried.lets_in() {
				match tried {
					Tried::Wrong(None) => tracing::info!(profile = chosen.profile, "The player typed a wrong PIN"),
					Tried::Wrong(Some(wait)) => tracing::warn!(
						target: "pyroshine::audit",
						profile = chosen.profile,
						client,
						wait_s = wait.as_secs(),
						"Too many wrong PINs for a profile"
					),
					_ => {},
				}
				selection.pin_tried(index, tried);
				answer = sessions.await_answer(&selection).await;
				continue;
			}
			let mut start = std::pin::pin!(self.start_chosen(&selection, chosen, &client, id));
			let started = tokio::select! {
				biased;
				started = &mut start => started,
				next = sessions.await_answer(&selection) => match next {
					// The player does not want to wait for it. Ending the session ends the start.
					Some(next) => {
						answer = Some(next);
						continue;
					},
					// There is nothing to choose any more: the application runs, or the session ended.
					None => start.await,
				},
			};
			match started {
				Ok(()) => return self.remember_profile(&client, chosen.profile.clone()),
				Err(failure) => {
					if failure.code != SessionFailure::cancelled().code {
						let mut problem = Problem::from(&failure);
						problem.message = format!(
							"Launching {} in {} failed: {}",
							selection.title, chosen.name, failure.message
						);
						sessions.report_problem(problem);
					}
					selection.failed(&failure);
				},
			}
			answer = sessions.await_answer(&selection).await;
		}
	}

	/// Try `pin` for `profile`, off the async workers. What cannot be checked lets nobody in.
	async fn try_pin(&self, profile: Option<String>, pin: Option<Pin>) -> Tried {
		let registry = self.profiles.registry.clone();
		let tried = tokio::task::spawn_blocking(move || registry.try_pin(profile.as_deref(), pin)).await;
		match tried {
			Ok(Ok(tried)) => tried,
			Ok(Err(error)) => {
				tracing::error!(%error, "Cannot read the PIN of a profile");
				Tried::Wrong(None)
			},
			Err(error) => {
				tracing::error!(%error, "Checking the PIN of a profile failed");
				Tried::Wrong(None)
			},
		}
	}

	async fn start_chosen(
		&self,
		selection: &Arc<ProfileSelection>,
		chosen: &Choice,
		client: &str,
		id: i32,
	) -> Result<(), SessionFailure> {
		// As every launch: no profile is reset or deleted, and no client loses its trust, before the
		// session has its profile.
		let _authorization = self.client_manager.authorization_gate.read().await;
		let list = self.client_list(Some(client), Read::Now).await;
		let mut places = list.places(id).into_iter();
		let place = places.find(|place| place.profile == chosen.profile);
		let place = place.filter(|_| self.client_manager.permissions(client).launch);
		let place = place.ok_or_else(|| {
			SessionFailure::new(
				"profile_not_offered",
				format!("This device can no longer start it in {}.", chosen.name),
			)
		})?;
		let mut application = place.entry.application.clone();
		application.profile = place.profile;
		tracing::info!(profile = application.profile, "The player chose the profile");
		self.session_manager.launch_chosen(selection.clone(), application).await
	}
}
