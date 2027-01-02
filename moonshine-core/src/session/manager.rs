//! Session ownership: lifecycle, transitions, cancellation and teardown.
//!
//! The manager owns at most one session. Its lifecycle is explicit:
//!
//! - `Idle`: no session and no resources. Only this state accepts a new launch.
//! - `Live`: a session record plus either the owned state (`Initialized`,
//!   `Launched`, `Active`) or a transition that has checked the state out.
//!   Absence of state therefore always means "a transition owns it", never idle.
//! - `Stopping`: a single teardown task owns everything. Replacement waits for
//!   it, so new sessions never race the previous session's ports, Pulse socket,
//!   application unit or GPU objects.
//!
//! Slow work (systemd, compositor start, worker spawn, pause/reconfigure) runs
//! in manager-owned transition tasks outside the mutex. A transition holds a
//! completion token of its session, so a stop cancels it and waits for it to
//! hand any state back; a transition commits only if its session epoch and
//! transition id are still current and the session is not stopping. See
//! `docs/ARCHITECTURE.md` ("Session ownership and shutdown").

use crate::session::error::{SessionError, SessionManagerError};
use crate::session::ids::SessionEpoch;
use crate::session::network_test::{NetworkTest, Refused};
use crate::session::stream::encryption::{EncryptionMode, EncryptionPolicy};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use moonshine_management::dto::ClientPermissions;
use tokio::sync::{broadcast, watch};

use crate::ShutdownReason;
use crate::config::{Config, DesktopConfig, FrameLimitConfig, RuntimeConfig, SandboxConfig};
use crate::profiles::ProfileUpkeep;
use crate::session::FrameStats;
use crate::session::ResumeRequest;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionScope;
use crate::session::SystemSession;
use crate::session::authorization::StreamAuthorization;
use crate::session::compositor::CompositorConfig;
use crate::session::failure::{Problem, SessionFailure};
use crate::session::keys::RtspKeyError;
use crate::session::status::{
	ClientPresence, LifecycleStatus, ManagerStatus, SessionPhase, TeardownFailure, derive_phase,
};
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::{EncoderTable, VideoStreamConfig};

mod away;
mod backend;
mod bitrate;
mod browser;
mod choosing;
mod client_view;
mod desktop;
mod display_scale;
mod launch;
mod live_mode;
mod reconnect;
mod session_core;
mod state;
mod teardown;
#[cfg(test)]
mod test_support;
mod transition;

use self::away::spawn_away_deadline;
pub(crate) use self::backend::{ModePlan, ResumePlan, SessionBackend, StartRequest};
pub(crate) use self::bitrate::{ClientListening, LiveBitrateRefusal};
pub(crate) use self::client_view::{ClientCurtain, ClientSession, SessionOwner};
use self::desktop::spawn_desktop_deadlines;
pub(crate) use self::session_core::SessionCore;
pub(crate) use self::state::SessionView;
use self::state::{Lifecycle, SessionManagerInner};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// Session manager is shutting down.
	ManagerShutdown,
	/// The session was stopped by the user.
	UserStopped,
	/// The launched application exited.
	ApplicationStopped,
	/// Video packet handler stopped unexpectedly.
	VideoPacketHandlerStopped,
	/// Video encoder stopped unexpectedly.
	VideoEncoderStopped,
	/// Audio packet handler stopped unexpectedly.
	AudioPacketHandlerStopped,
	/// PulseAudio server stopped unexpectedly.
	PulseServerStopped,
	/// Audio encoder stopped unexpectedly.
	AudioEncoderStopped,
	/// Control stream stopped unexpectedly.
	ControlStreamStopped,
	/// Input handler stopped unexpectedly.
	InputHandlerStopped,
	/// Compositor stopped unexpectedly.
	CompositorStopped,
	/// Desktop Mode capture ended (sharing stopped on the desktop, the
	/// output or desktop went away, or the capture failed).
	DesktopCaptureStopped,
	/// Desktop reconnect grace or initial client-attachment deadline expired.
	DesktopGraceExpired,
	/// Nobody streamed the session again within the time the operator allows.
	ClientStayedAway,
	/// A launch, start or reconfiguration failed after changing resources.
	TransitionFailed,
}

impl<B: SessionBackend> Drop for SessionManagerInner<B> {
	fn drop(&mut self) {
		// Narrow fallback only; the shutdown supervisor normally tears the
		// session down. Never block here.
		if let Lifecycle::Live(live) = &self.lifecycle {
			let _ = live
				.record
				.stop
				.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
		}
	}
}

impl<B: SessionBackend> Clone for SessionCore<B> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			backend: self.backend.clone(),
			shutdown: self.shutdown.clone(),
			status: self.status.clone(),
			network_tests: self.network_tests.clone(),
		}
	}
}

/// What a [`SessionManager`] builds its sessions from.
#[derive(Clone, Debug)]
pub struct SessionManagerConfig {
	/// Address the stream sockets bind to.
	pub address: String,
	pub compositor: CompositorConfig,
	pub desktop: DesktopConfig,
	pub video: VideoStreamConfig,
	pub audio: AudioStreamConfig,
	pub control: ControlStreamConfig,
	/// Time the active client may go without a control ping.
	pub stream_timeout: Duration,
	/// How long after its client left the application is paused, if ever.
	pub pause_after_disconnect: Option<Duration>,
	/// How long after its client left the session is ended, if ever.
	pub close_after_disconnect: Option<Duration>,
	pub inhibit_sleep: bool,
	/// Where a client's stream may go when its address changes.
	pub encryption_policy: EncryptionPolicy,
	/// `[frame_limit]`, applied when an application launches.
	pub frame_limit: FrameLimitConfig,
	/// `[sandbox]`, for each application.
	pub sandbox: SandboxConfig,
	/// The encoder backend the startup probe chose for each profile. Empty
	/// when nothing was probed: the pipeline then probes at stream start.
	pub encoder_table: EncoderTable,
	/// What applications in profiles see and the shared games they have. `None`: profiles are
	/// home folders and nothing else.
	pub profiles: Option<ProfileUpkeep>,
}

impl SessionManagerConfig {
	fn new(settings: &Config, encoder_table: EncoderTable) -> Self {
		// 0 stands for never.
		let seconds = |seconds| (seconds > 0).then(|| Duration::from_secs(seconds));
		Self {
			address: settings.address.clone(),
			compositor: settings.compositor.clone(),
			desktop: settings.desktop.clone(),
			video: settings.stream.video.clone(),
			audio: settings.stream.audio.clone(),
			control: settings.stream.control.clone(),
			stream_timeout: Duration::from_secs(settings.stream.timeout),
			pause_after_disconnect: seconds(settings.stream.pause_after_disconnect_secs),
			close_after_disconnect: seconds(settings.stream.close_after_disconnect_secs),
			inhibit_sleep: settings.inhibit_sleep,
			encryption_policy: settings.stream.encryption_policy(),
			frame_limit: settings.frame_limit.clone(),
			sandbox: settings.sandbox.clone(),
			encoder_table,
			profiles: None,
		}
	}
}

impl From<&RuntimeConfig> for SessionManagerConfig {
	fn from(runtime: &RuntimeConfig) -> Self {
		Self::new(&runtime.settings, runtime.host.encoder_table.clone())
	}
}

impl Default for SessionManagerConfig {
	/// The default settings of an unprobed host, for tools and tests.
	fn default() -> Self {
		Self::new(&Config::default(), EncoderTable::default())
	}
}

/// The production session manager.
#[derive(Clone)]
pub struct SessionManager {
	core: SessionCore<SystemSession>,
	stats_tx: broadcast::Sender<FrameStats>,
	counters: Arc<crate::session::stream::counters::StreamCounters>,
	/// Control-stream ownership of the current generation (see `session::status`).
	presence_tx: Arc<watch::Sender<ClientPresence>>,
	/// Failures reported to the operator (see [`Problem`]).
	problems_tx: broadcast::Sender<Problem>,
	/// The keymap follows the client's keyboard.
	client_keyboard: bool,
	/// `[stream.video].adaptive_bitrate`.
	adaptive_bitrate: bool,
	/// How long a session waits for its client before it counts as away.
	client_patience: Duration,
	profiles: Option<ProfileUpkeep>,
	pub(super) doctor: crate::session::doctor::StreamDoctor,
}

impl SessionManager {
	pub fn new(
		config: SessionManagerConfig,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, SessionManagerError> {
		let stats_tx = broadcast::channel(256).0;
		let counters = Arc::new(crate::session::stream::counters::StreamCounters::default());
		let presence_tx = Arc::new(watch::channel(ClientPresence::default()).0);
		let attach = config.stream_timeout.max(Duration::from_secs(1));
		let grace = Duration::from_secs(config.desktop.disconnect_grace_secs);
		let close_after = config.close_after_disconnect;
		let client_keyboard = config.compositor.keyboard.follows_client();
		let adaptive_bitrate = config.video.adaptive_bitrate;
		let profiles = config.profiles.clone();
		let vrr_capture = config.compositor.vrr_capture;
		let backend = SystemSession {
			config,
			stats_tx: stats_tx.clone(),
			counters: counters.clone(),
			presence_tx: presence_tx.clone(),
		};
		let core = SessionCore::new(backend, shutdown, vrr_capture)?;
		spawn_desktop_deadlines(core.clone(), presence_tx.subscribe(), attach, grace);
		if let Some(patience) = close_after {
			spawn_away_deadline(core.clone(), presence_tx.subscribe(), patience);
		}
		Ok(Self {
			core,
			stats_tx,
			counters,
			presence_tx,
			problems_tx: broadcast::channel(32).0,
			client_keyboard,
			adaptive_bitrate,
			client_patience: attach,
			profiles,
			doctor: Default::default(),
		})
	}

	/// What keeps the profiles' shared games in step, if this server does.
	pub(crate) fn profiles(&self) -> Option<&ProfileUpkeep> {
		self.profiles.as_ref()
	}

	pub(crate) async fn finish_desktop_recovery(&self) {
		let mut guard = self.core.lock().await;
		if let Some(stop) = &mut guard.last_stop
			&& stop.failure == Some(TeardownFailure::DesktopNotRestored)
		{
			stop.failure = None;
		}
	}

	/// Report a failure the operator should see: a rejected launch or
	/// negotiation. Logged here; delivered to the management interface when
	/// it runs. Never blocks.
	pub(crate) fn report_problem(&self, problem: Problem) {
		tracing::warn!(code = problem.code, hint = problem.hint, "{}", problem.message);
		let _ = self.problems_tx.send(problem);
	}

	pub(crate) fn subscribe_problems(&self) -> broadcast::Receiver<Problem> {
		self.problems_tx.subscribe()
	}

	/// Follow the manager lifecycle (see `session::status`).
	pub(crate) fn subscribe_status(&self) -> watch::Receiver<ManagerStatus> {
		self.core.subscribe_status()
	}

	/// Whether the session manager has released all session resources.
	pub fn is_idle(&self) -> bool {
		matches!(self.core.status.borrow().lifecycle, LifecycleStatus::Idle)
	}

	/// Let a client test its network, while there is no session.
	pub(crate) fn start_network_test(&self) -> Result<NetworkTest, Refused> {
		let test = self.core.network_tests.start()?;
		if self.is_idle() {
			Ok(test)
		} else {
			Err(Refused::Session)
		}
	}

	/// Follow control-stream ownership of the current generation.
	pub(crate) fn subscribe_presence(&self) -> watch::Receiver<ClientPresence> {
		self.presence_tx.subscribe()
	}

	/// Receiver for per-frame statistics, for management telemetry. The
	/// channel never blocks the pipeline: a receiver that falls behind loses
	/// the oldest samples. Drop it when no consumer needs telemetry.
	pub(crate) fn frame_stats_receiver(&self) -> broadcast::Receiver<FrameStats> {
		self.stats_tx.subscribe()
	}

	/// Totals of the client's FEC status reports across sessions; telemetry
	/// reports the difference between two readings.
	pub(crate) fn stream_counters(&self) -> Arc<crate::session::stream::counters::StreamCounters> {
		self.counters.clone()
	}

	pub(crate) async fn subscribe_foreground(
		&self,
	) -> Option<watch::Receiver<Option<crate::session::status::ForegroundApplication>>> {
		self.core.subscribe_foreground().await
	}

	/// Steam's state of the launched game while a Steam game's session is live.
	pub(crate) async fn subscribe_steam_game(
		&self,
	) -> Option<watch::Receiver<Option<crate::session::steam_game::SteamGame>>> {
		self.core.subscribe_steam_game().await
	}

	/// Whether the application of the live session is paused.
	pub(crate) async fn subscribe_pause(&self) -> Option<watch::Receiver<Option<super::pause::Paused>>> {
		self.core.subscribe_pause().await
	}

	/// Read-only view of the live session, if any.
	pub(crate) async fn session_view(&self) -> Option<SessionView> {
		self.core.session_view().await
	}

	/// Returns a receiver for per-frame encoding statistics.
	///
	/// Call **before** `initialize_session()` to receive stats from the start.
	/// Multiple receivers can be created — each receives a copy of every message.
	pub fn bench_stats_receiver(&self) -> broadcast::Receiver<FrameStats> {
		self.stats_tx.subscribe()
	}

	/// Start a new authorization generation with `keys`, exactly as an
	/// authenticated HTTPS `/resume` from `client_ip` would. For the benchmark's
	/// reconnect cycles, which have no Moonlight client; servers use `/resume`.
	/// `vrr_requested` is the client's `clientVrrRequested` parameter.
	pub async fn bench_resume(
		&self,
		keys: SessionKeyData,
		client_ip: IpAddr,
		vrr_requested: bool,
	) -> Result<(), SessionError> {
		let request = ResumeRequest {
			options: crate::session::ClientOptions::with_vrr(vrr_requested),
			..ResumeRequest::default()
		};
		self.resume_session(keys, request, client_ip).await
	}

	/// Trigger the video and audio pipelines to start encoding.
	///
	/// In the normal flow, this is triggered by the control stream when the
	/// client sends `StartB`. Call this from external callers (e.g. bench binary)
	/// that have no Moonlight client. Must be called after `start_session()`.
	/// Idempotent, and equivalent to (and compatible with) a client `StartB`.
	pub async fn trigger_streams_start(&self) {
		self.core.trigger_streams_start().await;
	}

	/// Authorize an RTSP peer for the current launch/resume generation.
	///
	/// The returned grant must accompany the ANNOUNCE and PLAY it authorizes;
	/// they are rejected if a later launch/resume replaced its generation.
	pub async fn authorize_stream(&self, peer: IpAddr) -> Option<StreamAuthorization> {
		self.core.authorize_stream(peer).await
	}

	/// Admit a fresh encrypted RTSP key at the authenticated HTTP boundary.
	pub(crate) async fn reserve_rtsp_key(&self, keys: &SessionKeyData) -> Result<(), RtspKeyError> {
		self.core.reserve_rtsp_key(keys).await
	}

	pub(crate) async fn authorize_rtsp(
		&self,
		peer: IpAddr,
	) -> Option<(StreamAuthorization, Option<crate::session::keys::ActiveKeys>)> {
		self.core.authorize_rtsp(peer).await
	}

	/// Take the ciphers that the client of `grant` picked; false if it picked others before.
	pub(crate) async fn choose_ciphers(
		&self,
		grant: &StreamAuthorization,
		ciphers: crate::session::stream::cipher::SessionCiphers,
	) -> bool {
		self.core.choose_ciphers(grant, ciphers).await
	}

	/// The ANNOUNCE of `grant` was accepted under `mode`: the client's stream may
	/// follow it to where the policy asks for no more.
	pub(crate) async fn record_encryption_mode(&self, grant: &StreamAuthorization, mode: EncryptionMode) {
		self.core.record_encryption_mode(grant, mode).await;
	}

	/// Set the video and audio stream contexts after receiving RTSP ANNOUNCE.
	///
	/// `session_id_v1` records that the client announced Moonlight's
	/// `ML_FF_SESSION_ID_V1`, after which media and control discovery require
	/// the generation's session identifiers.
	pub async fn set_stream_context(
		&self,
		grant: &StreamAuthorization,
		video_stream_context: VideoStreamContext,
		audio_stream_context: AudioStreamContext,
		session_id_v1: bool,
	) -> Result<(), SessionError> {
		self.core
			.set_stream_context(grant, video_stream_context, audio_stream_context, session_id_v1)
			.await
	}

	pub(crate) async fn allows_dynamic_hdr(&self, grant: &StreamAuthorization) -> bool {
		self.core.allows_dynamic_hdr(grant).await
	}

	pub(crate) async fn cached_announce(
		&self,
		grant: &StreamAuthorization,
		body: [u8; 32],
	) -> Option<super::dynamic_hdr::AcceptedAnnounce> {
		self.core.cached_announce(grant, body).await
	}

	pub(crate) async fn commit_announce(
		&self,
		grant: &StreamAuthorization,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		session_id_v1: bool,
		accepted: Option<super::dynamic_hdr::AcceptedAnnounce>,
	) -> Result<Option<super::dynamic_hdr::AcceptedAnnounce>, SessionError> {
		self.core
			.commit_stream_context(grant, video, audio, session_id_v1, accepted)
			.await
	}

	/// Get the current session context if there is a live session (including
	/// one in a transition); otherwise return `None`. A session that is
	/// stopping is not reported.
	pub async fn get_session_context(&self) -> Option<SessionContext> {
		self.core.get_session_context().await
	}

	pub(crate) async fn codec_mask_for(&self, grant: &StreamAuthorization, game_codecs: u32) -> Option<u32> {
		self.core.codec_mask_for(grant, game_codecs).await
	}

	pub(crate) async fn observe_rtsp(
		&self,
		grant: &StreamAuthorization,
		observation: super::client_observation::RtspObservation,
	) {
		let mut guard = self.core.lock().await;
		if guard.is_current(grant)
			&& let Some(summary) = &mut guard.client_observation
		{
			summary.record_rtsp(grant.generation(), observation);
		}
	}

	/// Audio layout the current launch or resume request asked for over HTTP.
	pub(crate) async fn requested_audio_layout(&self) -> Option<(crate::session::stream::audio::AudioChannels, u32)> {
		self.core.requested_audio_layout().await
	}

	pub(crate) async fn requested_hdr(
		&self,
		grant: &StreamAuthorization,
	) -> Option<crate::session::client_observation::HdrRequest> {
		self.core.requested_hdr(grant).await
	}

	/// What DESCRIBE offers beyond stock Moonlight for the live session.
	pub(crate) async fn offers(&self) -> crate::extensions::SessionOffers {
		let offers = self.core.offers().await;
		let settings = self.core.client_settings().await;
		crate::extensions::SessionOffers {
			client_keyboard: offers.game_mode && self.client_keyboard,
			adaptive_bitrate: settings.adaptive_bitrate.unwrap_or(self.adaptive_bitrate),
			..offers
		}
	}

	pub(crate) async fn requested_surround_params(&self) -> Option<crate::session::stream::audio::SurroundParams> {
		self.core.requested_surround_params().await
	}

	/// Initialize a new session with the provided context.
	///
	/// The session is not launched until `launch_session` is called.
	pub async fn initialize_session(&self, context: SessionContext) -> Result<(), SessionFailure> {
		self.core.initialize_session(context).await
	}

	pub(crate) async fn initialize_session_observed(
		&self,
		context: SessionContext,
		observation: super::client_observation::HttpObservation,
	) -> Result<(), SessionFailure> {
		self.core.initialize_session_observed(context, Some(observation)).await
	}

	/// Launch the session by starting the compositor and application, but don't start streams until RTSP ANNOUNCE is received.
	pub async fn launch_session(&self) -> Result<(), SessionFailure> {
		self.core.launch_session().await
	}

	/// Start the video and audio streams.
	///
	/// Returns `Ok(())` only after all three streams (video, audio, control) are
	/// successfully constructed.
	pub async fn start_session(&self, grant: &StreamAuthorization) -> Result<(), SessionError> {
		self.core.start_session(grant).await
	}

	/// Stop the session and return to the idle state. Completes only after the
	/// application unit and every session worker have been released.
	pub async fn stop_session(&self) -> Result<(), SessionError> {
		self.core.stop_session().await
	}

	/// Stop the session for a client whose permissions cover `scope`.
	pub(crate) async fn stop_session_in_scope(&self, scope: &SessionScope) -> Result<(), SessionError> {
		self.core.stop_session_in_scope(scope).await
	}

	pub(crate) async fn stop_session_if_application(
		&self,
		expected_id: i32,
		scope: &SessionScope,
	) -> Result<bool, SessionError> {
		self.core.stop_session_if_application(expected_id, scope).await
	}

	/// The public phase, and the live session as `client` may see it.
	pub(crate) async fn client_session(&self, client: &str) -> (SessionPhase, Option<ClientSession>) {
		let session = self.core.client_session(client).await;
		let status = self.core.subscribe_status().borrow().clone();
		let presence = *self.presence_tx.borrow();
		let phase = derive_phase(&status, &presence, std::time::Instant::now(), self.client_patience);
		(phase, session)
	}

	/// The launch curtain as `client` may see it; `None` without a session.
	pub(crate) async fn client_curtain(&self, client: &str) -> Option<ClientCurtain> {
		let presence = *self.presence_tx.borrow();
		self.core.client_curtain(client, &presence).await
	}

	/// Lift the launch curtain of `client`, which owns the session, if there is one.
	pub(crate) async fn lift_curtain(&self, client: &str) -> Result<(), SessionError> {
		let presence = *self.presence_tx.borrow();
		self.core.lift_curtain(client, &presence).await
	}

	/// End the stream of `client`, which owns the session, and keep the session.
	pub(crate) async fn dismiss_client(&self, client: &str) -> Result<(), SessionError> {
		let mut presence = self.presence_tx.subscribe();
		self.core.dismiss_client(client).await?;
		// The control stream lets it go; whoever reads the session next should see
		// that.
		let _ = tokio::time::timeout(Duration::from_secs(1), presence.wait_for(|presence| !presence.attached)).await;
		Ok(())
	}

	/// End another client's stream for `client`, which resumes the session next.
	/// A client whose connection merely breaks would come back and take the
	/// stream away again, so it has to be told while its keys are still in use.
	pub(crate) async fn make_way(&self, client: &str) -> Result<(), SessionError> {
		let mut presence = self.presence_tx.subscribe();
		if self.core.make_way(client).await? {
			let gone = presence.wait_for(|presence| !presence.attached);
			let _ = tokio::time::timeout(Duration::from_secs(1), gone).await;
		}
		Ok(())
	}

	/// Whether a client limited to `scope` may act on the live session, if any.
	pub(crate) async fn admits_scope(&self, scope: &SessionScope) -> bool {
		self.core.admits_scope(scope).await
	}

	/// The GPU of the stream that `client` receives; `None` without one.
	pub(crate) async fn stream_gpu(&self, client: &str) -> Option<std::path::PathBuf> {
		self.core.stream_gpu(client).await
	}

	/// Apply the owner's stored permissions to the running session.
	pub(crate) async fn refresh_permissions(&self, lookup: impl FnOnce(&str) -> ClientPermissions) {
		self.core.refresh_permissions(lookup).await;
	}

	pub(crate) async fn stop_desktop_if_epoch(&self, epoch: SessionEpoch) -> Result<(), SessionError> {
		self.core.stop_desktop_if_epoch(epoch).await
	}

	/// Whether a `/resume` has no session to return to: none runs, or the
	/// running one is ending. A session that is still starting is not this.
	pub(crate) async fn nothing_to_resume(&self) -> bool {
		self.core.nothing_to_resume().await
	}

	/// Update keys and retain authenticated session-level resume parameters.
	pub(crate) async fn resume_session(
		&self,
		keys: SessionKeyData,
		request: ResumeRequest,
		client_ip: IpAddr,
	) -> Result<(), SessionError> {
		self.core.resume_session(keys, request, client_ip).await
	}
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests;
