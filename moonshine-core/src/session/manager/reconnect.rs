//! Negotiation, PLAY and resume: committing a client's media epoch to the
//! session.

use crate::session::ResumeRequest;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::authorization::{ClientMover, StreamAuthorization};
use crate::session::dynamic_hdr::AcceptedAnnounce;
use crate::session::error::{SessionError, StreamError};
use crate::session::lifecycle::StartLatch;
use crate::session::live_mode::{ModeRequests, NewestRequest};
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::LaunchProgress;
use crate::session::stream::video::VideoStreamContext;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::watch;

use super::SessionShutdownReason;
use super::backend::{ResumePlan, SessionBackend, StartRequest};
use super::client_view::StreamMove;
use super::session_core::{InnerGuard, SessionCore};
use super::state::{PendingStreams, SessionManagerInner, SessionState};
use super::transition::{TransitionKind, TransitionTicket};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReconnectDecision {
	FastResume,
	Reconfigure {
		video_changed_fields: Vec<&'static str>,
		audio_changed: bool,
	},
}

pub(super) fn reconnect_decision(
	active_video: &VideoStreamContext,
	requested_video: &VideoStreamContext,
	active_audio: &AudioStreamContext,
	requested_audio: &AudioStreamContext,
) -> ReconnectDecision {
	let video_changed_fields = active_video.changed_fields(requested_video);
	let audio_changed = active_audio != requested_audio;
	if video_changed_fields.is_empty() && !audio_changed {
		ReconnectDecision::FastResume
	} else {
		ReconnectDecision::Reconfigure {
			video_changed_fields,
			audio_changed,
		}
	}
}

/// How long an ANNOUNCE waits for a live mode change that its `/resume` overtook.
const MODE_CHANGE_PATIENCE: Duration = Duration::from_secs(2);

/// A PLAY whose prerequisites hold: the state it took out of the session, and
/// the negotiated streams it commits.
struct PreparedStart<B: SessionBackend> {
	ticket: TransitionTicket,
	work: StartWork<B>,
	streams: (VideoStreamContext, AudioStreamContext),
	/// The other end of [`StartRequest::mode_requests`].
	mode_requests: (
		std::sync::Weak<watch::Sender<NewestRequest>>,
		watch::Receiver<NewestRequest>,
	),
}

enum StartWork<B: SessionBackend> {
	Start(B::Launched, StartRequest),
	Resume(B::Active, ResumePlan),
}

enum StartOutcome<B: SessionBackend> {
	/// With the latches that release media, for a first start.
	Running(B::Active, Option<Vec<StartLatch>>),
	/// With what still runs and must be torn down.
	Failed(StreamError, Option<B::Active>),
	Cancelled(Option<B::Active>),
}

impl<B: SessionBackend> SessionManagerInner<B> {
	/// Check every prerequisite of a PLAY under `grant`, then consume the
	/// announcement and take the state to change out of the session.
	fn prepare_start(&mut self, grant: &StreamAuthorization) -> Result<PreparedStart<B>, SessionError> {
		let generation = grant.generation();
		let announced = self.pending.as_ref().map(|pending| pending.generation);
		let current = self.is_current(grant);
		if !current || announced != Some(generation) {
			tracing::warn!(
				%generation,
				pending_generation = ?announced,
				"Rejecting RTSP PLAY without a pending ANNOUNCE from the current generation"
			);
			return Err(if current {
				SessionError::NotAnnounced
			} else {
				SessionError::Replaced
			});
		}
		let authorization_tx = self
			.authorization_tx
			.as_ref()
			.expect("a current grant implies an authorization channel");
		let authorization_rx = authorization_tx.subscribe();
		let mover = ClientMover::new(authorization_tx);
		let Some(keys) = self.keys_tx.as_ref().map(|keys_tx| keys_tx.borrow().clone()) else {
			tracing::warn!("StartSession rejected: the session has no published keys");
			return Err(SessionError::NoKeys);
		};
		let state = self.live().map(|live| &live.state);
		match state {
			Some(Some(SessionState::Launched(_) | SessionState::Active(_))) => {},
			Some(Some(SessionState::Initialized(_))) => {
				tracing::warn!("StartSession rejected: session not yet launched");
				return Err(SessionError::NotLaunched);
			},
			Some(None) => {
				tracing::warn!("StartSession rejected: a session transition is in progress");
				return Err(SessionError::Busy);
			},
			None => {
				tracing::warn!("StartSession rejected: no active session");
				return Err(SessionError::NoSession);
			},
		}
		let ticket = self.begin_transition(TransitionKind::Start)?;

		let PendingStreams { video, audio, .. } = self.pending.take().expect("checked above");
		let resume_request = self.resume_request.take();
		let capture_pacing = grant.capture_pacing();
		tracing::debug!(
			%generation,
			vrr_requested = grant.options().vrr_requested,
			capture_pacing = capture_pacing.as_str(),
			"Selected capture pacing for PLAY"
		);
		let (mode_requests_tx, mode_requests_rx) = watch::channel(None);
		let mode_requests_tx: ModeRequests = std::sync::Arc::new(mode_requests_tx);
		let mode_requests = (std::sync::Arc::downgrade(&mode_requests_tx), mode_requests_rx);
		let live = self.live().expect("checked above");
		let work = match live.state.take().expect("checked above") {
			SessionState::Launched(launched) => StartWork::Start(
				launched,
				StartRequest {
					video: video.clone(),
					audio: audio.clone(),
					capture_pacing,
					generation,
					authorization_rx,
					mover,
					launch: LaunchProgress {
						selection: live
							.record
							.context
							.launch_metadata
							.selection
							.as_ref()
							.map(|it| it.stage()),
						started: Instant::now(),
						foreground: live.record.foreground.clone(),
						steam_game: live.record.steam_game.clone(),
					},
					mode_requests: mode_requests_tx,
					pause: live.record.pause.clone(),
					stop: live.record.stop.clone(),
				},
			),
			SessionState::Active(active) => {
				if let Some(transition) = live.transition.as_mut() {
					transition.kind = TransitionKind::Resume;
				}
				let (active_video, active_audio) = live
					.record
					.streams
					.as_ref()
					.expect("active sessions record their streams");
				let changed = changed_video(active_video, &video, active_audio, &audio);
				tracing::debug!(?resume_request, "Committing reconnect PLAY");
				StartWork::Resume(
					active,
					ResumePlan {
						video: changed.then(|| video.clone()),
						audio: audio.clone(),
						capture_pacing,
						generation,
						keys,
					},
				)
			},
			SessionState::Initialized(_) => unreachable!("checked above"),
		};
		Ok(PreparedStart {
			ticket,
			work,
			streams: (video, audio),
			mode_requests,
		})
	}
}

/// Whether a reconnect needs another video pipeline, logging what it changes.
fn changed_video(
	active_video: &VideoStreamContext,
	video: &VideoStreamContext,
	active_audio: &AudioStreamContext,
	audio: &AudioStreamContext,
) -> bool {
	match reconnect_decision(active_video, video, active_audio, audio) {
		ReconnectDecision::FastResume => {
			tracing::info!("Reconnect stream configuration unchanged; using fast resume path");
			false
		},
		ReconnectDecision::Reconfigure {
			video_changed_fields,
			audio_changed,
		} => {
			if !video_changed_fields.is_empty() {
				tracing::info!(changed_fields = ?video_changed_fields, "Recreating video pipeline for changed reconnect configuration");
			}
			if audio_changed {
				tracing::info!("Recreating audio epoch for changed reconnect configuration");
			}
			!video_changed_fields.is_empty()
		},
	}
}

/// Log what a reconnecting client asks for next to what runs.
fn log_renegotiation(
	(active_video, active_audio): &(VideoStreamContext, AudioStreamContext),
	(video, audio): (&VideoStreamContext, &AudioStreamContext),
	resume_request: Option<&ResumeRequest>,
) {
	tracing::info!(
		active_width = active_video.width,
		active_height = active_video.height,
		active_fps = active_video.fps,
		active_codec = %active_video.format.codec,
		active_chroma = %active_video.format.chroma,
		active_bit_depth = active_video.format.bit_depth.bits(),
		active_hdr = active_video.format.hdr,
		active_bitrate = active_video.bitrate,
		requested_width = video.width,
		requested_height = video.height,
		requested_fps = video.fps,
		requested_codec = %video.format.codec,
		requested_chroma = %video.format.chroma,
		requested_bit_depth = video.format.bit_depth.bits(),
		requested_hdr = video.format.hdr,
		requested_bitrate = video.bitrate,
		changed_fields = ?active_video.changed_fields(video),
		audio_changed = active_audio != audio,
		"Reconnect negotiation received"
	);
	let Some(request) = resume_request else {
		return;
	};
	let differs = request
		.resolution
		.is_some_and(|value| value != (video.width, video.height))
		|| request.refresh_rate.is_some_and(|value| value != video.fps)
		|| request.hdr.is_some_and(|value| value != video.format.hdr);
	if differs {
		tracing::warn!(
			?request,
			"HTTP resume parameters differ from authoritative RTSP negotiation"
		);
	}
}

impl<B: SessionBackend> SessionManagerInner<B> {
	fn cached_announce(&self, grant: &StreamAuthorization, body: [u8; 32]) -> Option<AcceptedAnnounce> {
		let current = self.authorization_tx.as_ref()?.borrow();
		if current.generation() != grant.generation() || !current.admits_peer(grant.client_ip()) {
			return None;
		}
		current
			.accepted_announce
			.filter(|accepted| accepted.body == body && accepted.peer == grant.client_ip())
	}
}

impl<B: SessionBackend> SessionCore<B> {
	/// Set the video and audio stream contexts after receiving RTSP ANNOUNCE.
	///
	/// For an active session the live epoch is paused first; the contexts are
	/// published (and may be committed by PLAY) only after that barrier.
	pub(crate) async fn set_stream_context(
		&self,
		grant: &StreamAuthorization,
		video_stream_context: VideoStreamContext,
		audio_stream_context: AudioStreamContext,
		session_id_v1: bool,
	) -> Result<(), SessionError> {
		self.commit_stream_context(grant, video_stream_context, audio_stream_context, session_id_v1, None)
			.await
			.map(|_| ())
	}

	pub(super) async fn cached_announce(
		&self,
		grant: &StreamAuthorization,
		body: [u8; 32],
	) -> Option<AcceptedAnnounce> {
		self.lock().await.cached_announce(grant, body)
	}

	/// The manager's lock, once no live mode change holds the session. `/resume` is accepted
	/// during one, which belongs to the client it replaced and ends on its own. The wait owns
	/// nothing and leaves the lock free, so the change can commit and a stop can take over.
	/// After [`MODE_CHANGE_PATIENCE`] the caller finds the session still busy.
	async fn lock_after_mode_change(&self, grant: &StreamAuthorization) -> InnerGuard<'_, B> {
		let deadline = tokio::time::Instant::now() + MODE_CHANGE_PATIENCE;
		let mut status = self.subscribe_status();
		loop {
			let mut guard = self.lock().await;
			let changing = guard.is_current(grant)
				&& guard
					.live()
					.and_then(|live| live.transition)
					.is_some_and(|transition| transition.kind == TransitionKind::ChangeMode);
			if !changing || tokio::time::Instant::now() >= deadline {
				return guard;
			}
			drop(guard);
			// Releasing the lock publishes the end of a transition.
			let _ = tokio::time::timeout_at(deadline, status.changed()).await;
		}
	}

	pub(super) async fn commit_stream_context(
		&self,
		grant: &StreamAuthorization,
		video_stream_context: VideoStreamContext,
		audio_stream_context: AudioStreamContext,
		session_id_v1: bool,
		accepted: Option<AcceptedAnnounce>,
	) -> Result<Option<AcceptedAnnounce>, SessionError> {
		// RTSP validates first to return a precise error; this guard keeps any
		// other caller from pausing or replacing a working epoch with values
		// the encoders, timers or transport cannot use.
		if let Err(reason) = video_stream_context.validate().and_then(|()| {
			crate::session::negotiation::validate_audio_packet_duration(audio_stream_context.packet_duration_ms)
		}) {
			tracing::warn!(
				reason,
				"Rejecting invalid stream negotiation before changing the session"
			);
			return Err(SessionError::InvalidStream(reason));
		}
		let pending = PendingStreams {
			video: video_stream_context,
			audio: audio_stream_context,
			generation: grant.generation(),
		};
		let (ticket, pause) = {
			let mut guard = self.lock_after_mode_change(grant).await;
			if !guard.is_current(grant) {
				tracing::warn!(
					generation = %grant.generation(),
					"Rejecting RTSP ANNOUNCE from a replaced launch/resume generation"
				);
				return Err(SessionError::Replaced);
			}
			if let Some(cached) = accepted.and_then(|candidate| guard.cached_announce(grant, candidate.body)) {
				return Ok(Some(cached));
			}
			let resume_request = guard.resume_request.clone();
			let Some(live) = guard.live() else {
				tracing::warn!("SetStreamContext rejected: no active session");
				return Err(SessionError::NoSession);
			};
			if let Some(transition) = live.transition {
				tracing::warn!(in_progress = ?transition.kind, "SetStreamContext rejected: a session transition is in progress");
				return Err(SessionError::Busy);
			}
			let (video, audio) = (&pending.video, &pending.audio);
			if let Some(mask) = live.record.desktop_codec_mask
				&& !crate::healthcheck::supports_video_format(mask, video.format)
			{
				tracing::warn!(format = ?video.format, "Rejecting a profile not supported by the desktop GPU");
				return Err(SessionError::Stream(StreamError::UnsupportedVideoFormat));
			}
			let pause = match &live.state {
				Some(SessionState::Launched(_)) => {
					tracing::debug!("Stream contexts received via RTSP ANNOUNCE.");
					None
				},
				Some(SessionState::Active(active)) => {
					let streams = live
						.record
						.streams
						.as_ref()
						.expect("active sessions record their streams");
					log_renegotiation(streams, (video, audio), resume_request.as_ref());
					// Every reconnect needs a barrier, including identical-mode resume.
					Some(self.backend.pause(active))
				},
				Some(SessionState::Initialized(_)) => {
					tracing::warn!("SetStreamContext rejected: session not yet launched (Initialized state)");
					return Err(SessionError::NotLaunched);
				},
				None => unreachable!("state is checked out only by a transition"),
			};
			match pause {
				None => {
					publish_pending(&mut guard, pending, session_id_v1, accepted);
					return Ok(accepted);
				},
				Some(pause) => (guard.begin_transition(TransitionKind::Announce)?, pause),
			}
		};

		let core = self.clone();
		let grant = grant.clone();
		let task = tokio::spawn(async move {
			let paused = ticket.stop.wrap_cancel(pause).await;
			let mut guard = core.lock().await;
			let committable = guard.committable(&ticket).is_some();
			guard.end_transition(&ticket);
			match paused {
				Ok(Ok(())) if !committable => Err(SessionError::Stopping),
				Ok(Ok(())) if !guard.is_current(&grant) => {
					tracing::warn!("Discarding ANNOUNCE contexts from a replaced generation");
					Err(SessionError::Replaced)
				},
				Ok(Ok(())) => {
					publish_pending(&mut guard, pending, session_id_v1, accepted);
					Ok(accepted)
				},
				// A failed pause may have paused one medium and not the other, and
				// means a media worker no longer answers. Neither the old epoch nor
				// a new negotiation can be trusted: hand the session to teardown.
				Ok(Err(error)) => {
					if committable {
						tracing::error!(epoch = %ticket.epoch, %error, "Reconnect pause failed; stopping the session");
						core.begin_teardown(&mut guard, Some(ticket.epoch), SessionShutdownReason::TransitionFailed);
					}
					Err(error.into())
				},
				Err(_) => Err(SessionError::Stopping),
			}
		});
		task.await.map_err(|e| {
			tracing::error!("ANNOUNCE task failed: {e}");
			SessionError::Internal
		})?
	}

	/// Start the streams of a launched session, or commit a reconnect epoch of
	/// an active one.
	///
	/// `grant` must be the authorization under which the pending contexts were
	/// announced; PLAY from a replaced generation cannot commit them. Every
	/// prerequisite is checked before anything moves, so a duplicate,
	/// premature or stale PLAY leaves the session (and its application) as is.
	pub(crate) async fn start_session(&self, grant: &StreamAuthorization) -> Result<(), SessionError> {
		let prepared = self.lock().await.prepare_start(grant)?;
		let core = self.clone();
		let grant = grant.clone();
		let task = tokio::spawn(async move { core.run_start(prepared, &grant).await });
		task.await.map_err(|e| {
			tracing::error!("Session start task failed: {e}");
			SessionError::Internal
		})?
	}

	/// Start or resume the streams and commit the result.
	async fn run_start(&self, prepared: PreparedStart<B>, grant: &StreamAuthorization) -> Result<(), SessionError> {
		let PreparedStart {
			ticket,
			work,
			streams,
			mode_requests,
		} = prepared;
		let reconnect = matches!(work, StartWork::Resume(..));
		let outcome: StartOutcome<B> = match work {
			StartWork::Start(launched, request) => {
				tracing::info!("Starting session streams.");
				match ticket.stop.wrap_cancel(self.backend.start(launched, request)).await {
					Ok(Ok((active, latches))) => StartOutcome::Running(active, Some(latches)),
					Ok(Err(error)) => StartOutcome::Failed(error, None),
					Err(_) => StartOutcome::Cancelled(None),
				}
			},
			StartWork::Resume(mut active, plan) => {
				match ticket.stop.wrap_cancel(self.backend.resume(&mut active, plan)).await {
					Ok(Ok(())) => StartOutcome::Running(active, None),
					// A partially applied reconfiguration cannot be trusted; the
					// application is stopped cleanly with the rest of the session.
					Ok(Err(error)) => StartOutcome::Failed(error, Some(active)),
					Err(_) => StartOutcome::Cancelled(Some(active)),
				}
			},
		};

		let mut guard = self.lock().await;
		let current = guard.is_current(grant);
		match outcome {
			StartOutcome::Running(active, latches) => {
				let state = SessionState::Active(active);
				let Some(live) = guard.committable(&ticket) else {
					guard.orphan(&ticket, state);
					return Err(SessionError::Stopping);
				};
				// The backend applied the authoritative RTSP output mode. Record
				// what the workers now run even if this PLAY was superseded, so the
				// next reconnect compares against reality.
				record_negotiated_mode(&mut live.record.context, &streams.0, &streams.1);
				live.record.streams = Some(streams);
				if let Some(latches) = latches {
					// Ends with the session's control stream.
					tokio::spawn(self.clone().follow_mode_requests(mode_requests.0, mode_requests.1));
					live.record.start_latches = latches;
				}
				live.state = Some(state);
				live.transition = None;
				guard.progress_at = Instant::now();
				if !current {
					// A newer `/resume` replaced this PLAY's generation while it
					// reconfigured. Its epoch was activated for the old
					// generation, which the media senders no longer serve;
					// the new client's ANNOUNCE/PLAY activates its own epoch.
					tracing::warn!(
						generation = %grant.generation(),
						"Reconnect PLAY was superseded by a newer resume; not activating its epoch"
					);
					return Err(SessionError::Replaced);
				}
				Ok(())
			},
			StartOutcome::Failed(error, active) => {
				tracing::error!(%error, reconnect, "Failed to start the session's streams.");
				self.fail_transition(&mut guard, &ticket, active.map(SessionState::Active));
				Err(error.into())
			},
			StartOutcome::Cancelled(active) => {
				if let Some(active) = active {
					guard.orphan(&ticket, SessionState::Active(active));
				}
				Err(SessionError::Stopping)
			},
		}
	}

	/// Whether [`resume_session`](Self::resume_session) would find no session,
	/// or only one that is ending.
	pub(crate) async fn nothing_to_resume(&self) -> bool {
		self.lock()
			.await
			.live()
			.is_none_or(|live| live.record.stop.is_shutdown_triggered())
	}

	/// Update keys and retain authenticated session-level resume parameters.
	///
	/// A resume starts a new authorization generation for `client_ip`: the
	/// previous client's RTSP, control and media discovery stop being accepted.
	pub(crate) async fn resume_session(
		&self,
		keys: SessionKeyData,
		request: ResumeRequest,
		client_ip: IpAddr,
	) -> Result<(), SessionError> {
		self.resume_session_checked(keys, request, client_ip, None).await
	}

	pub(super) async fn resume_session_checked(
		&self,
		keys: SessionKeyData,
		request: ResumeRequest,
		client_ip: IpAddr,
		expected: Option<(
			&StreamAuthorization,
			&watch::Sender<crate::session::status::ClientPresence>,
		)>,
	) -> Result<(), SessionError> {
		let mut guard = self.lock().await;
		if let Some((grant, presence)) = expected {
			if !guard.is_current(grant) {
				return Err(SessionError::Replaced);
			}
			let live = guard.live().ok_or(SessionError::NoSession)?;
			let presence = *presence.borrow();
			if live.transition.is_some()
				|| live.record.streams.is_none()
				|| (presence.attached && presence.generation == grant.generation())
			{
				return Err(SessionError::Busy);
			}
		}
		if !guard.admits_scope(&request.scope) {
			return Err(SessionError::OtherOwner);
		}
		let resumable = match guard.live() {
			Some(live) if live.record.stop.is_shutdown_triggered() => {
				tracing::warn!("Session is shutting down; rejecting resume key update.");
				return Err(SessionError::Stopping);
			},
			// A reconnect: the resuming client's PLAY resumes the streams.
			Some(live) if live.record.streams.is_some() => true,
			// Launched (or launching), but the client gave up before its first
			// ANNOUNCE/PLAY. Clients resume because the host reports the game as
			// running; the resuming client's ANNOUNCE/PLAY starts the streams.
			// An initialized session or a first PLAY in progress is refused.
			Some(live) => matches!(
				(&live.state, live.transition.map(|transition| transition.kind)),
				(Some(SessionState::Launched(_)), None) | (None, Some(TransitionKind::Launch))
			),
			None => false,
		};
		if !resumable {
			tracing::warn!("No launched session to update keys for.");
			return Err(if guard.live().is_some() {
				SessionError::Busy
			} else {
				SessionError::NoSession
			});
		}
		if guard.keys_tx.is_none() {
			tracing::warn!("Active streaming session has no key sender; rejecting resume.");
			return Err(SessionError::NoKeys);
		}
		// Consume the encrypted RTSP admission before changing the desktop,
		// rotating authorization or publishing the key to stream workers.
		let keys = guard.key_ledger.publish_admitted(keys).map_err(|error| {
			tracing::warn!(?error, "Rejected resume key publication");
			SessionError::Keys(error)
		})?;
		if let Some(client) = request.client_identity.clone()
			&& let Some(lease) = guard.live().and_then(|live| live.record.desktop_lease.clone())
		{
			// Administrative work only. Serialize client selection with resume
			// generations; no frame or input-event loop performs this RPC.
			tokio::task::spawn_blocking(move || crate::desktop::Client::observer(lease).select_client(client))
				.await
				.map_err(|e| {
					tracing::warn!("Desktop client selection task failed: {e}");
					SessionError::Internal
				})?
				.map_err(|e| {
					tracing::warn!("Cannot apply the resuming client's desktop scale: {e}");
					SessionError::Desktop(e.to_string())
				})?;
		}
		if let Some(live) = guard.live() {
			let owner = request.client_identity.clone();
			let previous = std::mem::replace(&mut live.record.owner, owner.clone());
			live.record.curtain_lifted &= previous == owner;
			live.record.moved = StreamMove::after(live.record.moved.take(), previous, owner);
		}
		let observation = request.observation.filter(|_| {
			request.browser.is_none()
				&& guard
					.live()
					.is_some_and(|live| live.record.context.application.mode.is_game())
		});
		guard
			.rotate_authorization(
				client_ip,
				request.options.clone(),
				request.browser.clone(),
				observation,
				request.client_identity.as_deref(),
			)
			.map_err(|_| SessionError::Authorization)?;
		// The admitted keys and authorization are published under the same lock.
		// Legacy plaintext RTSP can still reuse keys without resetting host nonces.
		if let Some(keys_tx) = &guard.keys_tx {
			keys_tx.send_replace(keys);
		}
		// Contexts announced under the previous generation must not be committed.
		guard.pending = None;
		guard.resume_request = Some(request);

		Ok(())
	}
}

/// Publish the negotiated output/audio mode an epoch actually runs with.
pub(super) fn record_negotiated_mode(
	context: &mut SessionContext,
	video: &VideoStreamContext,
	audio: &AudioStreamContext,
) {
	context.resolution = (video.width, video.height);
	context.refresh_rate = video.fps;
	context.hdr = video.format.hdr;
	context.output_luminance = video.output_luminance;
	context.audio_channels = audio.audio_config.channels;
	context.audio_channel_mask = audio.audio_config.channel_mask;
}

fn publish_pending<B: SessionBackend>(
	guard: &mut SessionManagerInner<B>,
	pending: PendingStreams,
	session_id_v1: bool,
	accepted: Option<AcceptedAnnounce>,
) {
	let encrypted = pending.video.encrypt_video && pending.audio.encrypt_audio;
	let hdr = pending.video.format.hdr;
	guard.pending = Some(pending);
	guard.progress_at = Instant::now();
	if let Some(tx) = &guard.authorization_tx {
		tx.send_modify(|authorization| {
			authorization.accepted_announce = accepted;
			authorization.record_qt_cursor_output(hdr);
			authorization.record_media_encryption(encrypted);
			if session_id_v1 {
				authorization.require_session_id();
			}
		});
	}
}
