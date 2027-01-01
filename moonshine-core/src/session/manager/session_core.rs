//! The manager lock, status publication and read-only queries of the session.

use crate::ShutdownReason;
use crate::extensions::SessionOffers;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionScope;
use crate::session::authorization::StreamAuthorization;
use crate::session::compositor::VrrCapture;
use crate::session::error::SessionManagerError;
use crate::session::keys::RtspKeyError;
use crate::session::network_test::NetworkTests;
use crate::session::status::ManagerStatus;
use crate::session::stream::cipher::SessionCiphers;
use crate::session::stream::encryption::EncryptionMode;
use crate::session::stream::video::VideoStreamContext;
use async_shutdown::ShutdownManager;
use moonshine_management::dto::{ClientPermissions, ClientSettings};
use std::net::IpAddr;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard, watch};

use super::SessionShutdownReason;
use super::backend::SessionBackend;
use super::state::{SessionManagerInner, SessionView};

/// Session manager over a [`SessionBackend`]; [`SessionManager`](super::SessionManager) is the
/// production instance. Generic so lifecycle tests can substitute subsystems.
pub(crate) struct SessionCore<B: SessionBackend> {
	pub(super) inner: Arc<Mutex<SessionManagerInner<B>>>,
	pub(super) backend: Arc<B>,
	/// Shutdown manager for the entire application.
	pub(super) shutdown: ShutdownManager<ShutdownReason>,
	/// Latest [`ManagerStatus`], republished whenever the manager lock is
	/// released after a change.
	pub(super) status: Arc<watch::Sender<ManagerStatus>>,
	pub(super) network_tests: NetworkTests,
}

impl<B: SessionBackend> SessionCore<B> {
	pub(crate) fn new(
		backend: B,
		shutdown: ShutdownManager<ShutdownReason>,
		vrr_capture: VrrCapture,
	) -> Result<Self, SessionManagerError> {
		let delay = shutdown
			.delay_shutdown_token()
			.map_err(|_| SessionManagerError::ShuttingDown)?;
		let trigger = shutdown.trigger_shutdown_token(ShutdownReason::SessionManagerShutdown);
		let core = Self {
			inner: Arc::new(Mutex::new(SessionManagerInner::new(vrr_capture))),
			backend: Arc::new(backend),
			shutdown,
			status: Arc::new(watch::channel(ManagerStatus::default()).0),
			network_tests: NetworkTests::default(),
		};

		// Global shutdown owner: tear the session down (application included)
		// before releasing the service's shutdown, within the session deadline.
		let supervisor = core.clone();
		let runtime = tokio::runtime::Handle::try_current().map_err(|_| SessionManagerError::NoRuntime)?;
		runtime.spawn(async move {
			// If this task ends for any other reason, stop the service.
			let _trigger = trigger;
			let _delay = delay;
			supervisor.shutdown.wait_shutdown_triggered().await;
			tracing::debug!("Global shutdown triggered, stopping active session.");
			if supervisor.stop(SessionShutdownReason::ManagerShutdown).await.is_err() {
				tracing::error!("Session did not stop cleanly during service shutdown");
			}
		});
		Ok(core)
	}

	pub(super) async fn lock(&self) -> InnerGuard<'_, B> {
		InnerGuard {
			guard: self.inner.lock().await,
			status: &self.status,
		}
	}

	/// Follow the manager status (see `session::status`).
	pub(crate) fn subscribe_status(&self) -> watch::Receiver<ManagerStatus> {
		self.status.subscribe()
	}

	/// Subscribe before reading the snapshot so focus-only changes cannot be lost.
	pub(crate) async fn subscribe_foreground(
		&self,
	) -> Option<watch::Receiver<Option<crate::session::status::ForegroundApplication>>> {
		self.lock().await.live().map(|live| live.record.foreground.clone())
	}

	pub(crate) async fn subscribe_steam_game(
		&self,
	) -> Option<watch::Receiver<Option<crate::session::steam_game::SteamGame>>> {
		self.lock().await.live().and_then(|live| live.record.steam_game.clone())
	}

	pub(crate) async fn subscribe_pause(&self) -> Option<watch::Receiver<Option<crate::session::pause::Paused>>> {
		let mut guard = self.lock().await;
		guard.live()?.record.pause.as_ref().map(|pause| pause.subscribe())
	}

	/// Read-only view of the live session for status reporting.
	pub(crate) async fn session_view(&self) -> Option<SessionView> {
		let mut guard = self.lock().await;
		// Authorization is the source of current client identity; the context
		// retains the launch address. Read both under the manager lock so a
		// concurrent resume cannot mix session and authorization generations.
		let client_ip = guard.authorization_tx.as_ref().map(|tx| tx.borrow().client_ip());
		guard.live().map(|live| {
			let context = &live.record.context;
			SessionView {
				epoch: live.record.epoch,
				started_at: live.record.started_at,
				application_title: context.application.title.clone(),
				application_id: context.application_id,
				starts_steam: crate::session::steam_instance::runs_steam(&context.application.command),
				profile: context.application.profile.clone(),
				started_by: context.client_identity.clone(),
				choosing: context.launch_metadata.selection.is_some(),
				foreground_application: live.record.foreground.borrow().clone(),
				steam_game: live.record.steam_game.as_ref().and_then(|state| state.borrow().clone()),
				resolution: context.resolution,
				refresh_rate: context.refresh_rate,
				hdr: context.hdr,
				audio_channels: context.audio_channels,
				audio_channel_mask: context.audio_channel_mask,
				// Initialization publishes the record before creating its first grant.
				client_ip: client_ip.unwrap_or(context.client_ip),
				streams: live.record.streams.clone(),
				capture: live.record.capture.clone(),
				desktop_video: live.record.desktop_video.clone(),
			}
		})
	}

	/// Whether a client limited to `scope` may act on the live session, if any.
	pub(crate) async fn admits_scope(&self, scope: &SessionScope) -> bool {
		self.lock().await.admits_scope(scope)
	}

	/// The GPU of the stream that `client` negotiated in its own session.
	pub(crate) async fn stream_gpu(&self, client: &str) -> Option<std::path::PathBuf> {
		let mut guard = self.lock().await;
		let record = &guard.live()?.record;
		let streams = record.owner.as_deref() == Some(client) && record.streams.is_some();
		let capture = record.capture.as_ref().filter(|_| streams)?;
		Some(capture.render_node.clone())
	}

	/// Apply the owner's current permissions to the running session. `lookup`
	/// reads them while the manager is locked, so of two concurrent refreshes
	/// the later one always sees the newest stored permissions.
	pub(crate) async fn refresh_permissions(&self, lookup: impl FnOnce(&str) -> ClientPermissions) {
		let mut guard = self.lock().await;
		let Some(owner) = guard.live().and_then(|live| live.record.owner.clone()) else {
			return;
		};
		let permissions = lookup(&owner);
		if let Some(tx) = &guard.authorization_tx {
			tx.send_if_modified(|authorization| authorization.set_permissions(permissions));
		}
	}

	/// The current generation, when it belongs to `endpoint` (see `session::browser`).
	pub(crate) async fn browser_grant(
		&self,
		endpoint: &Arc<crate::session::browser::BrowserEndpoint>,
	) -> Option<StreamAuthorization> {
		let guard = self.lock().await;
		let authorization = guard.authorization_tx.as_ref()?.borrow().clone();
		(authorization.browser() == Some(endpoint)).then_some(authorization)
	}

	pub(crate) async fn authorize_stream(&self, peer: IpAddr) -> Option<StreamAuthorization> {
		let guard = self.lock().await;
		let authorization = guard.authorization_tx.as_ref()?.borrow().clone();
		authorization.admits_peer(peer).then_some(authorization)
	}

	/// Reserve encrypted RTSP key material before any session mutation. The
	/// same lock serializes admissions across concurrent HTTPS requests.
	pub(super) async fn reserve_rtsp_key(&self, keys: &SessionKeyData) -> Result<(), RtspKeyError> {
		if !keys.rtsp_encrypted {
			return Ok(());
		}
		self.lock().await.key_ledger.reserve_rtsp_key(keys)
	}

	/// Snapshot the grant and its keys under the same manager lock. A resume
	/// cannot pair an old authorization generation with newly published keys.
	pub(super) async fn authorize_rtsp(
		&self,
		peer: IpAddr,
	) -> Option<(StreamAuthorization, Option<crate::session::keys::ActiveKeys>)> {
		let guard = self.lock().await;
		let authorization = guard.authorization_tx.as_ref()?.borrow().clone();
		if !authorization.admits_peer(peer) {
			return None;
		}
		let keys = guard.keys_tx.as_ref().map(|tx| tx.borrow().clone());
		let keys = keys.filter(|keys| keys.rtsp_encrypted);
		// Plaintext RTSP knows its client by the address alone. That is no proof at
		// an address it moved to, which it may share with others.
		if authorization.roamed() && keys.is_none() {
			tracing::warn!(%peer, "Refused plaintext RTSP from the address that the client moved to");
			return None;
		}
		Some((authorization, keys))
	}

	/// Take the ciphers that the client of `grant` picked. False if it picked others before; a
	/// client that was replaced is refused later.
	pub(super) async fn choose_ciphers(&self, grant: &StreamAuthorization, ciphers: SessionCiphers) -> bool {
		let guard = self.lock().await;
		!guard.is_current(grant)
			|| guard
				.keys_tx
				.as_ref()
				.is_none_or(|keys| keys.borrow().choose_ciphers(ciphers))
	}

	/// The ANNOUNCE of `grant` was accepted under `mode`.
	pub(super) async fn record_encryption_mode(&self, grant: &StreamAuthorization, mode: EncryptionMode) {
		let guard = self.lock().await;
		if guard.is_current(grant)
			&& let Some(tx) = &guard.authorization_tx
		{
			tx.send_modify(|authorization| authorization.record_encryption_mode(mode));
		}
	}

	/// Context of the live session, including one inside a transition.
	pub(crate) async fn get_session_context(&self) -> Option<SessionContext> {
		let mut guard = self.lock().await;
		guard.live().map(|live| live.record.context.clone())
	}

	/// Audio layout the current launch or resume request asked for over HTTP,
	/// for an ANNOUNCE that does not state one. A pending `/resume` wins over
	/// the live context, which holds the previous epoch's negotiated layout.
	pub(crate) async fn requested_audio_layout(&self) -> Option<(crate::session::stream::audio::AudioChannels, u32)> {
		let mut guard = self.lock().await;
		let resumed = guard
			.resume_request
			.as_ref()
			.and_then(|request| request.audio_channels.zip(request.audio_channel_mask));
		let context = guard.live().map(|live| {
			(
				live.record.context.audio_channels,
				live.record.context.audio_channel_mask,
			)
		});
		resumed.or(context)
	}

	/// The Opus layout the current client asked for with `surroundParams`.
	/// Per connection: a resuming client that sends none gets the standard
	/// layouts, whatever the launching client asked for.
	pub(crate) async fn requested_surround_params(&self) -> Option<crate::session::stream::audio::SurroundParams> {
		let mut guard = self.lock().await;
		if let Some(request) = guard.resume_request.as_ref() {
			return request.surround_params;
		}
		let raw = &guard.live()?.record.context.launch_metadata.surround_params;
		crate::session::stream::audio::SurroundParams::parse(raw).ok()
	}

	/// Snapshot the HDR hint and display limits of the grant being negotiated.
	pub(crate) async fn requested_hdr(
		&self,
		grant: &StreamAuthorization,
	) -> Option<crate::session::client_observation::HdrRequest> {
		use crate::session::client_observation::Field;

		let mut guard = self.lock().await;
		if !guard.is_current(grant) {
			return None;
		}
		let observation = guard.client_observation.as_ref();
		let reported_hdr = observation.map(|summary| summary.http.hdr_mode);
		let luminance = observation.map(|summary| summary.luminance());
		let same_verified_client = observation
			.and_then(|summary| summary.profile.as_ref())
			.map(|profile| profile.fingerprint.clone());
		use crate::session::auto_hdr::ClientPermission;
		let auto_hdr_permission = match observation.and_then(|summary| summary.profile.as_ref()) {
			Some(profile) if profile.effective.auto_hdr_veto => ClientPermission::Veto,
			Some(profile) => profile
				.effective
				.auto_hdr_tuning
				.map_or(ClientPermission::Allow, ClientPermission::AllowWithTuning),
			None => ClientPermission::Unverified,
		};
		let resumed = guard.resume_request.as_ref().and_then(|request| request.hdr);
		let launch = guard.live().map(|live| &live.record.context);
		let hdr = match reported_hdr {
			Some(Field::Value(value)) => Some(value != 0),
			// Preserve legacy SDR10 resume for the certificate that launched
			// the app. A different client supplies an independent offer.
			Some(Field::Absent) => launch
				.filter(|context| {
					same_verified_client.is_some()
						&& context.client_identity.as_deref() == same_verified_client.as_deref()
				})
				.and_then(|context| context.hdr_mode),
			Some(Field::Invalid) => None,
			// Browser and Desktop Mode keep their historical HTTP hint handling.
			None => resumed.or_else(|| launch.and_then(|context| context.hdr_mode)),
		};
		Some(crate::session::client_observation::HdrRequest {
			game_mode: launch.is_none_or(|context| context.application.mode.is_game()),
			hdr,
			luminance,
			auto_hdr_permission,
		})
	}

	/// Standard compatibility preserves the ordinary ANNOUNCE contract.
	pub(super) async fn allows_dynamic_hdr(&self, grant: &StreamAuthorization) -> bool {
		let mut guard = self.lock().await;
		guard.is_current(grant)
			&& guard
				.live()
				.is_none_or(|live| live.record.context.application.mode.is_game())
			&& guard
				.client_observation
				.as_ref()
				.and_then(|client| client.profile.as_ref())
				.is_none_or(|profile| {
					profile.effective.compatibility != moonshine_management::dto::ClientCompatibility::Standard
				})
	}

	/// What the operator set for the client that owns the session.
	pub(crate) async fn client_settings(&self) -> ClientSettings {
		self.lock()
			.await
			.authorization_tx
			.as_ref()
			.map(|authorization| authorization.borrow().options().settings.clone())
			.unwrap_or_default()
	}

	/// What DESCRIBE offers beyond stock Moonlight for the live session. Without
	/// one (the RTSP protocol tests), as Game Mode before its application runs.
	pub(crate) async fn offers(&self) -> SessionOffers {
		let mut guard = self.lock().await;
		let (launch_curtain, clipboard) = guard.authorization_tx.as_ref().map_or((false, false), |authorization| {
			let authorization = authorization.borrow();
			(
				authorization.options().launch_curtain,
				authorization.permissions().clipboard,
			)
		});
		let Some(live) = guard.live() else {
			return SessionOffers {
				game_mode: true,
				cursor_in_video: false,
				qt_cursor: false,
				pause: false,
				launch_curtain: false,
				client_keyboard: false,
				adaptive_bitrate: false,
				clipboard: false,
			};
		};
		let game_mode = live.record.context.application.mode.is_game();
		SessionOffers {
			game_mode,
			cursor_in_video: false,
			qt_cursor: false,
			launch_curtain: game_mode && launch_curtain,
			client_keyboard: false,
			adaptive_bitrate: false,
			clipboard: game_mode && clipboard,
			pause: live.record.application_unit.is_some_and(crate::sandbox::pausable),
		}
	}

	/// The global startup advertisement belongs to Game Mode only. A stale
	/// grant or a desktop whose probe has not completed has no codec mask.
	pub(super) async fn codec_mask_for(&self, grant: &StreamAuthorization, game_codecs: u32) -> Option<u32> {
		let mut guard = self.lock().await;
		if !guard.is_current(grant) {
			return None;
		}
		match guard.live() {
			Some(live) if !live.record.context.application.mode.is_game() => live.record.desktop_codec_mask,
			// A current grant without a live record cannot start streams. The
			// RTSP protocol tests exercise this path with a bare authorization.
			_ => Some(game_codecs),
		}
	}

	/// Resolve an offer against the current session, not a startup advertisement or stale grant.
	pub(super) async fn select_browser_video(
		&self,
		grant: &StreamAuthorization,
		offer: &crate::session::browser::BrowserVideoOffer,
	) -> Result<VideoStreamContext, String> {
		let mut guard = self.lock().await;
		if !guard.is_current(grant) {
			return Err("Another device took over the session before negotiation.".to_string());
		}
		let live = guard
			.live()
			.ok_or_else(|| "No session runs to negotiate.".to_string())?;
		if live.record.context.application.mode.is_game() {
			offer.select_game()
		} else {
			let mask = live
				.record
				.desktop_codec_mask
				.ok_or_else(|| "Desktop video capabilities are not ready.".to_string())?;
			offer.select_desktop(mask)
		}
	}

	/// Open every stream start latch of the live session (bench/external start).
	pub(crate) async fn trigger_streams_start(&self) {
		let mut guard = self.lock().await;
		if let Some(live) = guard.live() {
			for latch in &live.record.start_latches {
				latch.open();
			}
		}
	}
}

/// The manager mutex guard. Releasing it publishes the manager status if it
/// changed, so every state change reaches status consumers without each
/// transition having to remember to report it.
pub(super) struct InnerGuard<'a, B: SessionBackend> {
	guard: MutexGuard<'a, SessionManagerInner<B>>,
	status: &'a watch::Sender<ManagerStatus>,
}

impl<B: SessionBackend> Deref for InnerGuard<'_, B> {
	type Target = SessionManagerInner<B>;

	fn deref(&self) -> &Self::Target {
		&self.guard
	}
}

impl<B: SessionBackend> DerefMut for InnerGuard<'_, B> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.guard
	}
}

impl<B: SessionBackend> Drop for InnerGuard<'_, B> {
	fn drop(&mut self) {
		let status = self.guard.status();
		self.status.send_if_modified(|current| {
			let changed = *current != status;
			if changed {
				*current = status;
			}
			changed
		});
	}
}
