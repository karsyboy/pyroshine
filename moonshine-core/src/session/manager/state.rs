//! Authoritative lifecycle state of the one session the manager owns.

use crate::session::ClientOptions;
use crate::session::ResumeRequest;
use crate::session::SessionContext;
use crate::session::SessionKeysSender;
use crate::session::SessionScope;
use crate::session::authorization::StreamAuthorization;
use crate::session::client_observation::{ClientObservation, HttpObservation};
use crate::session::compositor::VrrCapture;
use crate::session::failure::StopCauseSlot;
use crate::session::ids::AuthorizationGeneration;
use crate::session::ids::SessionEpoch;
use crate::session::ids::TransitionId;
use crate::session::keys::KeyLedger;
use crate::session::lifecycle::StartLatch;
use crate::session::pause::GamePause;
use crate::session::status::{LifecycleStatus, LiveStatus, ManagerStatus, StopRecord};
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ShownCurtain;
use crate::session::stream::video::VideoStreamContext;
use async_shutdown::ShutdownManager;
use moonshine_management::dto::ClientPermissions;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::watch;

use super::SessionShutdownReason;
use super::backend::SessionBackend;
use super::teardown::TeardownWaiter;
use super::transition::Transition;

pub(super) enum SessionState<B: SessionBackend> {
	/// Session initialized; compositor and app not yet started.
	Initialized(B::Initialized),
	/// Compositor and app launched; waiting for RTSP PLAY.
	Launched(B::Launched),
	/// Streams active.
	Active(B::Active),
}

impl<B: SessionBackend> SessionState<B> {
	pub(super) fn name(&self) -> &'static str {
		match self {
			Self::Initialized(_) => "initialized",
			Self::Launched(_) => "launched",
			Self::Active(_) => "active",
		}
	}
}

/// Everything the manager knows about the current session, independent of
/// which state object currently exists.
pub(super) struct SessionRecord<B: SessionBackend> {
	/// Session lifetime number, distinct from authorization generations.
	pub(super) epoch: SessionEpoch,
	/// Cancellation and completion boundary of this session.
	pub(super) stop: ShutdownManager<SessionShutdownReason>,
	/// Separate Game Mode launch cancellation; does not shut down the compositor or audio.
	pub(super) launch_stop: ShutdownManager<SessionShutdownReason>,
	/// Authoritative context reported to HTTP/RTSP.
	pub(super) context: SessionContext,
	/// Certificate fingerprint of the paired client that launched or last
	/// resumed the session. `None` for a browser or a local tool. Unlike the
	/// context's `client_identity`, it follows each resume.
	pub(super) owner: Option<String>,
	/// The last time the stream went to another client.
	pub(super) moved: Option<super::client_view::StreamMove>,
	/// The owner lifted its launch curtain. Holds for its later streams, too.
	pub(super) curtain_lifted: bool,
	/// Compositor state belongs to this session lifetime, not a client generation.
	pub(super) foreground: watch::Receiver<Option<crate::session::status::ForegroundApplication>>,
	/// Steam's state of the launched game, once a Steam game was launched.
	pub(super) steam_game: Option<watch::Receiver<Option<crate::session::steam_game::SteamGame>>>,
	/// Contexts used by the live encoders, once streaming.
	pub(super) streams: Option<(VideoStreamContext, AudioStreamContext)>,
	/// Application unit this session may own. Recorded before the launch is
	/// attempted so teardown stops it even when the launch was cancelled.
	pub(super) application_unit: Option<&'static str>,
	/// Pauses that application, for its client's stream and the HTTP API alike.
	pub(super) pause: Option<Arc<GamePause>>,
	/// For a session whose player chooses the profile first, from its launch to its end.
	pub(super) choosing: Option<super::choosing::Choosing<B>>,
	/// Start latches of the live stream workers.
	pub(super) start_latches: Vec<StartLatch>,
	/// When the launch was accepted, for status reporting.
	pub(super) started_at: SystemTime,
	/// Authorization generation created by the launch; later generations
	/// come from `/resume`.
	pub(super) first_generation: Option<AuthorizationGeneration>,
	/// Why the session ended, recorded by whatever ended it.
	pub(super) cause: StopCauseSlot,
	/// The running capture backend, once launched.
	pub(super) capture: Option<crate::session::capture::CaptureDetails>,
	pub(super) desktop_lease: Option<String>,
	pub(super) desktop_codec_mask: Option<u32>,
	pub(super) desktop_video: Option<crate::session::capture::portal::DesktopVideoCapabilities>,
}

pub(super) struct LiveSession<B: SessionBackend> {
	pub(super) record: SessionRecord<B>,
	/// `None` only while `transition` has checked the state out.
	pub(super) state: Option<SessionState<B>>,
	pub(super) transition: Option<Transition>,
}

pub(super) enum Lifecycle<B: SessionBackend> {
	Idle,
	Live(Box<LiveSession<B>>),
	Stopping(TeardownWaiter),
}

pub(super) struct PendingStreams {
	pub(super) video: VideoStreamContext,
	pub(super) audio: AudioStreamContext,
	/// Generation that announced them. PLAY commits them only if no later
	/// launch/resume replaced that generation.
	pub(super) generation: AuthorizationGeneration,
}

/// Read-only view of the live session for status reporting. It carries no
/// key material: session keys stay inside the manager and stream workers.
pub(crate) struct SessionView {
	pub epoch: SessionEpoch,
	pub started_at: SystemTime,
	pub application_title: String,
	pub application_id: i32,
	/// Its application is Steam, or a game that Steam starts.
	pub starts_steam: bool,
	/// The profile it runs in, by id.
	pub profile: Option<String>,
	/// The paired client that launched it, whoever has it now. `None` for a browser or a local tool.
	pub started_by: Option<String>,
	/// The player still chooses the profile. Nothing runs.
	pub choosing: bool,
	pub foreground_application: Option<crate::session::status::ForegroundApplication>,
	pub steam_game: Option<crate::session::steam_game::SteamGame>,
	pub resolution: (u32, u32),
	pub refresh_rate: u32,
	pub hdr: bool,
	pub audio_channels: crate::session::stream::audio::AudioChannels,
	pub audio_channel_mask: u32,
	/// Current authorized launch/resume client, or the launch client while initializing.
	pub client_ip: IpAddr,
	pub streams: Option<(VideoStreamContext, AudioStreamContext)>,
	pub capture: Option<crate::session::capture::CaptureDetails>,
	pub desktop_video: Option<crate::session::capture::portal::DesktopVideoCapabilities>,
}

pub(super) struct SessionManagerInner<B: SessionBackend> {
	pub(super) lifecycle: Lifecycle<B>,
	vrr_capture: VrrCapture,

	/// State handed back by transitions that were cancelled or superseded.
	/// Drained by the teardown of their epoch after all workers completed.
	pub(super) orphans: Vec<(SessionEpoch, SessionState<B>)>,

	pub(super) next_epoch: SessionEpoch,
	pub(super) next_transition: TransitionId,

	/// Sender for session keys, used to update keys from the webserver in different subsystems.
	///
	/// Subsystems that get updated are: video encoder, audio encoder and input handler.
	pub(super) keys_tx: Option<SessionKeysSender>,

	/// Key-scoped nonce owner. Never reset: a key that is reused after a
	/// resume, reconfigure or new launch continues its nonce sequences.
	pub(super) key_ledger: KeyLedger,

	/// Stream contexts received via RTSP ANNOUNCE. For an active session these
	/// belong to the reconnecting client; they are published only after the
	/// live epoch has been paused, and PLAY commits them.
	pub(super) pending: Option<PendingStreams>,

	/// Authenticated session-level settings from the most recent `/resume`.
	pub(super) resume_request: Option<ResumeRequest>,

	/// Authorization of the current launch/resume generation. RTSP, control and
	/// media endpoint discovery accept only this client and generation.
	pub(super) authorization_tx: Option<watch::Sender<StreamAuthorization>>,

	/// Next authorization generation. Never reset, so a stale grant from an
	/// earlier session cannot match a later one.
	pub(super) client_observation: Option<ClientObservation>,
	next_generation: AuthorizationGeneration,

	/// Last client-driven protocol progress (launch, resume, ANNOUNCE, PLAY);
	/// status consumers bound how long a session waits for its client.
	pub(super) progress_at: Instant,

	/// The launch curtain that the native API showed last, and how often it changed.
	pub(super) seen_curtain: (Option<ShownCurtain>, u64),

	/// How the most recent session ended.
	pub(super) last_stop: Option<StopRecord>,

	/// A teardown exceeded its deadline; the service is shutting down.
	pub(super) teardown_failed: bool,
}

impl<B: SessionBackend> SessionManagerInner<B> {
	pub(super) fn new(vrr_capture: VrrCapture) -> Self {
		Self {
			lifecycle: Lifecycle::Idle,
			vrr_capture,
			orphans: Vec::new(),
			next_epoch: SessionEpoch::FIRST,
			next_transition: TransitionId::FIRST,
			keys_tx: None,
			key_ledger: KeyLedger::default(),
			pending: None,
			resume_request: None,
			authorization_tx: None,
			client_observation: None,
			next_generation: AuthorizationGeneration::FIRST,
			progress_at: Instant::now(),
			seen_curtain: Default::default(),
			last_stop: None,
			teardown_failed: false,
		}
	}

	/// The current launch or resume authorization.
	pub(super) fn generation(&self) -> Option<AuthorizationGeneration> {
		self.authorization_tx.as_ref().map(|tx| tx.borrow().generation())
	}

	/// Snapshot published to status consumers (see `session::status`).
	pub(super) fn status(&self) -> ManagerStatus {
		let lifecycle = match &self.lifecycle {
			Lifecycle::Idle => LifecycleStatus::Idle,
			Lifecycle::Stopping(_) if self.teardown_failed => LifecycleStatus::Failed,
			Lifecycle::Stopping(_) => LifecycleStatus::Stopping,
			Lifecycle::Live(live) => {
				let streaming = live.record.streams.is_some();
				LifecycleStatus::Live(LiveStatus {
					epoch: live.record.epoch,
					transition: live.transition.map(|transition| transition.kind.into()),
					streams_committed: streaming,
					stopping: live.record.stop.is_shutdown_triggered(),
					reconnect_pending: streaming && (self.pending.is_some() || self.resume_request.is_some()),
					generation: self.generation(),
					client_profile: self
						.client_observation
						.as_ref()
						.and_then(|observation| observation.profile.clone()),
					first_generation: live.record.first_generation,
					choosing: live.record.context.launch_metadata.selection.is_some(),
					profile: live.record.context.application.profile.clone(),
					awaiting_since: self.progress_at,
				})
			},
		};
		ManagerStatus {
			lifecycle,
			last_stop: self.last_stop.clone(),
		}
	}

	/// Start a new authorization generation for `client_ip`, replacing every
	/// identifier the previous generation handed out.
	///
	/// The session's owner must already be recorded: a paired client may send
	/// no input until its permissions are applied
	/// ([`SessionCore::refresh_permissions`](super::session_core::SessionCore::refresh_permissions)).
	pub(super) fn rotate_authorization(
		&mut self,
		client_ip: IpAddr,
		options: ClientOptions,
		browser: Option<Arc<crate::session::browser::BrowserEndpoint>>,
		observation: Option<HttpObservation>,
		verified_fingerprint: Option<&str>,
	) -> Result<(), aws_lc_rs::error::Unspecified> {
		let mut authorization = StreamAuthorization::new(self.next_generation, client_ip)?
			.with_options(options)
			.with_browser(browser);
		let vrr_enabled = self.vrr_capture.enabled();
		let observation = observation.map(|http| ClientObservation::new(http, verified_fingerprint));
		if let Some(live) = self.live() {
			if live.record.owner.is_some() {
				authorization.set_permissions(ClientPermissions::NONE);
			}
			authorization.set_curtain_lifted(live.record.curtain_lifted);
			authorization.resolve_capture_pacing(
				vrr_enabled && live.record.context.application.mode.is_game() && authorization.browser().is_none(),
				observation.as_ref().is_some_and(ClientObservation::uses_foundation_vrr),
			);
		}
		self.client_observation = observation;
		if let Some(summary) = &self.client_observation {
			summary.log(self.next_generation, "authorization");
		}
		self.next_generation.advance();
		self.progress_at = Instant::now();
		match &self.authorization_tx {
			Some(tx) => {
				tx.send_replace(authorization);
			},
			None => self.authorization_tx = Some(watch::channel(authorization).0),
		}
		Ok(())
	}

	/// Whether a client limited to `scope` may act on the live session. Without
	/// one there is nothing to protect.
	pub(super) fn admits_scope(&mut self, scope: &SessionScope) -> bool {
		match scope {
			SessionScope::Any => true,
			SessionScope::OwnedBy(client) => self
				.live()
				.is_none_or(|live| live.record.owner.as_deref() == Some(client)),
			SessionScope::Session(epoch) => self.live().is_none_or(|live| live.record.epoch == *epoch),
		}
	}

	/// Whether `grant` belongs to the current generation, and its client is still
	/// where the grant says: what was negotiated for one address does not hold at
	/// another.
	pub(super) fn is_current(&self, grant: &StreamAuthorization) -> bool {
		self.authorization_tx.as_ref().is_some_and(|tx| {
			let current = tx.borrow();
			current.generation() == grant.generation() && current.client_ip() == grant.client_ip()
		})
	}

	pub(super) fn live(&mut self) -> Option<&mut LiveSession<B>> {
		match &mut self.lifecycle {
			Lifecycle::Live(live) => Some(live),
			_ => None,
		}
	}
}
