//! What the player chooses in the stream, when a launch has several consoles
//! (`session::console_choice`).
//!
//! Deciding what may start stays here, as for every launch: when the player has chosen, the client's
//! list is made again, and only what it still offers in that console starts. The operator may
//! have changed it meanwhile.

use std::sync::Arc;

use super::Webserver;
use super::client_list::{Place, Read};
use crate::session::console_choice::{Answer, Choice, ConsoleSelection, registry_icons};
use crate::session::failure::{Problem, SessionFailure};

impl Webserver {
	/// The selection of one of `places`, in which the client may start the application called `title`.
	/// The one that it used last is first, then the Main console, then the others by name.
	pub(super) fn console_selection(
		&self,
		title: String,
		places: Vec<Place<'_>>,
	) -> std::io::Result<Arc<ConsoleSelection>> {
		let mut choices: Vec<_> = places
			.into_iter()
			.map(|Place { console, .. }| Choice {
				name: self.consoles.name(console.as_deref()),
				color: console.as_deref().and_then(|id| self.consoles.color(id)),
				console,
			})
			.collect();
		choices[1..].sort_by_cached_key(|choice| {
			choice
				.console
				.as_ref()
				.map(|id| (choice.name.to_lowercase(), id.clone()))
		});
		// A restored backup may bring a name twice.
		let names: Vec<_> = choices.iter().map(|choice| choice.name.to_lowercase()).collect();
		for choice in &mut choices {
			let same = names.iter().filter(|name| **name == choice.name.to_lowercase()).count();
			if let Some(id) = choice.console.as_ref().filter(|_| same > 1) {
				choice.name = format!("{} ({id})", choice.name);
			}
		}
		ConsoleSelection::new(title, choices, registry_icons(self.consoles.registry.clone()))
	}

	/// Do what the player of `client` wants, until the application `id` runs or there is no session
	/// any more.
	pub(super) async fn follow_selection(self, selection: Arc<ConsoleSelection>, client: String, id: i32) {
		let sessions = &self.session_manager;
		let mut answer = sessions.await_answer(&selection).await;
		loop {
			let chosen = match answer {
				Some(Answer::Console(index)) => &selection.choices[index],
				Some(Answer::Leave) => {
					tracing::info!("The player left the selection of a console");
					let cause = "The player left the selection of a console.";
					return sessions.end_selection(&selection, Some(cause)).await;
				},
				Some(Answer::Nobody) => {
					let cause = "The session was ended because nobody chose a console.";
					return sessions.end_selection(&selection, Some(cause)).await;
				},
				None => return,
			};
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
				Ok(()) => return self.remember_console(&client, chosen.console.clone()),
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

	async fn start_chosen(
		&self,
		selection: &Arc<ConsoleSelection>,
		chosen: &Choice,
		client: &str,
		id: i32,
	) -> Result<(), SessionFailure> {
		// As every launch: no console is reset or deleted, and no client loses its trust, before the
		// session has its console.
		let _authorization = self.client_manager.authorization_gate.read().await;
		let list = self.client_list(Some(client), Read::Now).await;
		let mut places = list.places(id).into_iter();
		let place = places.find(|place| place.console == chosen.console);
		let place = place.filter(|_| self.client_manager.permissions(client).launch);
		let place = place.ok_or_else(|| {
			SessionFailure::new(
				"console_not_offered",
				format!("This device can no longer start it in {}.", chosen.name),
			)
		})?;
		let mut application = place.entry.application.clone();
		application.profile = place.console;
		tracing::info!(console = application.profile, "The player chose the console");
		self.session_manager.launch_chosen(selection.clone(), application).await
	}
}
