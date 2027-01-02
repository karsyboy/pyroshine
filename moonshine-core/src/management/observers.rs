//! Follows the session, pairing, problems and statistics and publishes their
//! changes.

use super::history::Game;
use super::hub::EventKind;
use super::telemetry::unix_millis;
use crate::clients::PairingEvent;
use crate::gpu_sensors::GpuSampler;
use crate::session::status;
use moonshine_management::dto::{PairingOutcome, PairingResolution, ServerEvent, SessionPhase};
use std::path::PathBuf;
use std::time::Instant;
use tokio::sync::{broadcast, watch};

use super::{Management, findings, library, profiles, telemetry};

/// Follow the daemon's state and publish every change to the hub.
pub(super) async fn follow(management: &Management) {
	tokio::join!(
		follow_sessions(management),
		follow_pairing(management),
		follow_stats(management),
		follow_problems(management),
		library::follow_library(management),
		profiles::follow_profiles(management),
		profiles::follow_copies(management),
		profiles::follow_emptied(management),
	);
}

pub(super) fn json<T: serde::Serialize>(value: &T) -> String {
	serde_json::to_string(value).expect("management documents serialize")
}

/// Recompute the public session state on lifecycle, client ownership,
/// compositor foreground or Steam game state changes, or when a waiting
/// session runs out of patience.
async fn follow_sessions(management: &Management) {
	let mut status = management.sessions.subscribe_status();
	let mut presence = management.sessions.subscribe_presence();
	let mut reported_stop = status.borrow().last_stop.clone();
	loop {
		let manager = status.borrow_and_update().clone();
		let client = *presence.borrow_and_update();
		let mut foreground = management.sessions.subscribe_foreground().await;
		if let Some(receiver) = foreground.as_mut() {
			receiver.borrow_and_update();
		}
		let mut steam_game = management.sessions.subscribe_steam_game().await;
		if let Some(receiver) = steam_game.as_mut() {
			receiver.borrow_and_update();
		}
		let snapshot = management.session_snapshot(&manager, &client).await;
		let changed = management.session.send_if_modified(|current| {
			let changed = *current != snapshot;
			if changed {
				*current = snapshot.clone();
			}
			changed
		});
		if changed {
			management.hub.publish(EventKind::Session, json(&snapshot));
			management
				.history
				.observe(&snapshot, |address| management.client_label(address));
			management.publish_profiles();
		}
		// A window can become a game's without another title, which changes no snapshot.
		if snapshot
			.session
			.as_ref()
			.is_some_and(|session| session.profile.is_some())
			&& let Some(session) = management.sessions.session_view().await
		{
			management.history.set_game(session.epoch.get(), Game::of(&session));
		}
		if manager.last_stop != reported_stop {
			reported_stop = manager.last_stop.clone();
			// A launch failure's cause was already reported by the launch.
			let reported = manager
				.last_stop
				.as_ref()
				.and_then(|stop| stop.cause.as_ref())
				.is_some_and(|cause| cause.reported);
			let failure = manager.last_stop.as_ref().and_then(|stop| stop.failure);
			if let Some(stop) = snapshot
				.last_stop
				.as_ref()
				.filter(|stop| (stop.unexpected && !reported) || !stop.completed)
			{
				let event = ServerEvent {
					level: if stop.completed { "warning" } else { "error" }.into(),
					code: stop.reason.clone(),
					message: match failure {
						None => stop.detail.clone().unwrap_or_else(|| stop.message.clone()),
						Some(failure) => failure.message().into(),
					},
					at_ms: stop.at_ms,
					hint: stop.hint.clone().filter(|_| stop.completed),
				};
				management.publish_event(event);
			}
		}

		// A closed producer is a stopped compositor. Wait for lifecycle teardown
		// instead of repeatedly waking on the closed channel.
		let wait_foreground = async {
			if let Some(receiver) = foreground.as_mut()
				&& receiver.changed().await.is_ok()
			{
				return;
			}
			std::future::pending::<()>().await;
		};
		let deadline = status::patience_deadline(&manager, &client, management.client_patience);
		let wait_patience = async {
			match deadline {
				Some(deadline) if deadline > Instant::now() => {
					tokio::time::sleep_until(deadline.into()).await;
				},
				_ => std::future::pending().await,
			}
		};
		// Like the compositor's, a closed Steam observer is a stopped session.
		let wait_steam_game = async {
			if let Some(receiver) = steam_game.as_mut()
				&& receiver.changed().await.is_ok()
			{
				return;
			}
			std::future::pending::<()>().await;
		};
		tokio::select! {
			changed = status.changed() => if changed.is_err() { return },
			changed = presence.changed() => if changed.is_err() { return },
			() = wait_patience => {},
			() = wait_foreground => {},
			() = wait_steam_game => {},
		}
	}
}

/// Forward problems reported by the launch and negotiation paths.
async fn follow_problems(management: &Management) {
	let mut problems = management.sessions.subscribe_problems();
	loop {
		match problems.recv().await {
			Ok(problem) => {
				let event = ServerEvent {
					level: "error".into(),
					code: problem.code.into(),
					message: problem.message,
					at_ms: unix_millis(problem.at),
					hint: problem.hint,
				};
				management.publish_event(event);
			},
			Err(broadcast::error::RecvError::Lagged(missed)) => {
				tracing::debug!(missed, "Management missed reported problems");
			},
			Err(broadcast::error::RecvError::Closed) => return,
		}
	}
}

/// Publish pairing and trust events.
async fn follow_pairing(management: &Management) {
	let mut events = management.clients.subscribe();
	let mut session = management.sessions.subscribe_status();
	let mut authorized = session.borrow_and_update().client_profile().cloned();
	loop {
		let event = tokio::select! {
			event = events.recv() => event,
			result = session.changed() => {
				if result.is_err() {
					return;
				}
				let current = session.borrow_and_update().client_profile().cloned();
				if current != authorized {
					authorized = current;
					if let Ok(clients) = management.clients_snapshot() {
						management.hub.publish(EventKind::Clients, json(&clients));
					}
				}
				continue;
			}
		};
		let (pairing_changed, clients_changed) = match event {
			Ok(PairingEvent::Requested { client_id, approval }) => {
				if let Some(request) = management.pending(&client_id, &approval) {
					management.hub.publish(EventKind::PairingRequested, json(&request));
				}
				(true, false)
			},
			Ok(PairingEvent::Approved { .. }) => (true, false),
			Ok(PairingEvent::Resolved {
				client_id,
				approval,
				outcome,
			}) => {
				let resolution = PairingResolution {
					client_id,
					request: approval,
					outcome,
				};
				management.hub.publish(EventKind::PairingResolved, json(&resolution));
				(true, outcome == PairingOutcome::Paired)
			},
			Ok(PairingEvent::TrustChanged) => (false, true),
			// Missed events: send complete snapshots instead.
			Err(broadcast::error::RecvError::Lagged(_)) => (true, true),
			Err(broadcast::error::RecvError::Closed) => return,
		};
		if pairing_changed {
			management.hub.publish(EventKind::Pairing, json(&management.pairing()));
		}
		if clients_changed && let Ok(clients) = management.clients_snapshot() {
			management.hub.publish(EventKind::Clients, json(&clients));
			management.publish_profiles();
		}
	}
}

/// Aggregate frame statistics and GPU readings while a client streams.
/// Every window is kept for support bundles; it is published while someone
/// watches (see `Hub::observed`).
async fn follow_stats(management: &Management) {
	let mut session = management.session.subscribe();
	let (active_tx, active) = watch::channel(false);
	loop {
		let streaming = {
			let snapshot = session.borrow_and_update();
			(snapshot.phase == SessionPhase::Streaming)
				.then(|| snapshot.session.as_ref().map(|session| session.epoch))
				.flatten()
		};
		active_tx.send_replace(streaming.is_some());
		if let Some(epoch) = streaming {
			let receiver = management.sessions.frame_stats_receiver();
			let counters = management.sessions.stream_counters();
			let pause = management.sessions.subscribe_pause().await;
			let (target, application, capture) = {
				let snapshot = session.borrow();
				let details = snapshot.session.as_ref().filter(|session| session.epoch == epoch);
				let video = details.and_then(|session| session.video.as_ref());
				(
					findings::StreamTarget {
						fps: video.map_or(0, |video| video.fps),
						bitrate_bps: video.map_or(0, |video| video.bitrate_bps),
					},
					details.map_or_else(String::new, |session| session.application.title.clone()),
					details
						.and_then(|session| session.capture.as_ref())
						.map(|capture| PathBuf::from(&capture.render_node)),
				)
			};
			// Opening may load NVML; keep it off the async workers, and never
			// let it hold up the statistics.
			let opening = tokio::task::spawn_blocking(move || capture.as_deref().and_then(GpuSampler::open));
			let sampler = match tokio::time::timeout(telemetry::GPU_DEADLINE, opening).await {
				Ok(Ok(sampler)) => sampler,
				Ok(Err(error)) => {
					tracing::warn!("Opening the GPU for readings failed ({error}); statistics continue without them");
					None
				},
				Err(_) => {
					tracing::warn!(
						"Opening the GPU for readings did not finish within {} s; statistics continue without them",
						telemetry::GPU_DEADLINE.as_secs()
					);
					None
				},
			};
			tracing::info!(
				epoch,
				gpu = sampler.as_ref().map_or("none", GpuSampler::source),
				"Collecting stream statistics"
			);
			let gpu = sampler.map(|sampler| telemetry::GpuProbe::new(sampler, application));
			let aggregation = telemetry::aggregate(
				telemetry::ObservedStream {
					receiver,
					counters,
					epoch,
					target,
				},
				gpu,
				active.clone(),
				&management.stats,
				|| management.hub.is_observed(),
				|stats| {
					management.record_stats(stats);
					let paused = pause.as_ref().is_some_and(|pause| pause.borrow().is_some());
					management.history.observe_stats(stats, paused);
					if management.hub.is_observed() {
						management.hub.publish(EventKind::Stats, json(stats));
					}
				},
			);
			tokio::pin!(aggregation);
			// Aggregate until the phase or epoch changes.
			loop {
				tokio::select! {
					() = &mut aggregation => break,
					changed = session.changed() => if changed.is_err() { return },
				}
				let snapshot = session.borrow().clone();
				let still = snapshot.phase == SessionPhase::Streaming
					&& snapshot.session.as_ref().map(|session| session.epoch) == Some(epoch);
				if !still {
					active_tx.send_replace(false);
					(&mut aggregation).await;
					break;
				}
			}
			continue;
		}
		management.stats.send_replace(None);
		if session.changed().await.is_err() {
			return;
		}
	}
}
