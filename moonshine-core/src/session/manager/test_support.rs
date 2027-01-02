//! Constructors and seeded state for tests of other modules.

use crate::ShutdownReason;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::authorization::StreamAuthorization;
use crate::session::failure::StopCauseSlot;
use crate::session::manager::SessionEpoch;
use crate::session::manager::SessionManagerConfig;
use async_shutdown::ShutdownManager;
use std::net::IpAddr;
use std::time::SystemTime;
use tokio::sync::watch;

use super::SessionManager;
use super::backend::SessionBackend;
use super::session_core::SessionCore;
use super::state::{Lifecycle, LiveSession, SessionRecord};
use crate::session::client_observation::{ClientObservation, HttpObservation};

#[cfg(test)]
impl SessionManager {
	/// Manager with default stream configuration, for RTSP/ingress tests.
	pub(crate) fn for_test(shutdown: ShutdownManager<ShutdownReason>) -> Self {
		Self::with_profiles_for_test(shutdown, None)
	}

	pub(crate) fn with_profiles_for_test(
		shutdown: ShutdownManager<ShutdownReason>,
		profiles: Option<crate::profiles::ProfileUpkeep>,
	) -> Self {
		Self::new(
			SessionManagerConfig {
				address: "127.0.0.1".into(),
				stream_timeout: std::time::Duration::from_secs(30),
				inhibit_sleep: false,
				profiles,
				..Default::default()
			},
			shutdown,
		)
		.unwrap()
	}

	/// Seed reporting state without opening the production compositor or audio
	/// sockets. D-Bus tests exercise subscriptions/snapshots over this record;
	/// backend lifetime behavior is covered by the lifecycle harness.
	pub(crate) async fn reporting_session_for_test(
		&self,
		context: SessionContext,
	) -> watch::Sender<Option<crate::session::status::ForegroundApplication>> {
		let (sender, foreground) = watch::channel(None);
		let mut guard = self.core.lock().await;
		assert!(matches!(guard.lifecycle, Lifecycle::Idle));
		guard.lifecycle = Lifecycle::Live(Box::new(LiveSession {
			record: SessionRecord {
				epoch: SessionEpoch::new(1),
				stop: ShutdownManager::new(),
				launch_stop: ShutdownManager::new(),
				moved: None,
				curtain_lifted: false,
				owner: context.client_identity.clone(),
				context,
				foreground,
				steam_game: None,
				streams: None,
				application_unit: None,
				pause: None,
				choosing: None,
				start_latches: Vec::new(),
				started_at: SystemTime::now(),
				first_generation: None,
				cause: StopCauseSlot::default(),
				capture: None,
				desktop_lease: None,
				desktop_codec_mask: None,
				desktop_video: None,
			},
			state: None,
			transition: None,
		}));
		sender
	}

	/// The live test session negotiated its streams, captured on `render_node`.
	pub(crate) async fn negotiated_for_test(&self, render_node: std::path::PathBuf) {
		let mut guard = self.core.lock().await;
		let record = &mut guard.live().expect("a live test session").record;
		record.streams = Some(Default::default());
		record.capture = Some(crate::session::capture::CaptureDetails {
			render_node,
			hdr: false,
			desktop: None,
		});
	}

	/// `client` has the live test session now, as after its resume.
	pub(crate) async fn taken_over_for_test(&self, client: &str) {
		let mut guard = self.core.lock().await;
		guard.live().expect("a live test session").record.owner = Some(client.into());
	}

	/// Ask the live test session to stop, as its application's exit does,
	/// before any teardown takes it over.
	pub(crate) async fn request_stop_for_test(&self) {
		let mut guard = self.core.lock().await;
		let stop = &guard.live().expect("a live test session").record.stop;
		stop.trigger_shutdown(super::SessionShutdownReason::ApplicationStopped)
			.unwrap();
	}

	/// Attach a Steam game state to the live test session, as launching a
	/// Steam game does.
	pub(crate) async fn report_steam_game_for_test(
		&self,
	) -> watch::Sender<Option<crate::session::steam_game::SteamGame>> {
		let (sender, receiver) = watch::channel(None);
		let mut guard = self.core.lock().await;
		guard.live().expect("a live test session").record.steam_game = Some(receiver);
		sender
	}

	/// Start an authorization generation without launching a session, as an
	/// authenticated `/launch` would.
	pub(crate) async fn authorize_client_for_test(&self, client_ip: IpAddr) -> StreamAuthorization {
		self.core.authorize_client_for_test(client_ip).await
	}

	pub(crate) async fn authorize_observed_client_for_test(
		&self,
		client_ip: IpAddr,
		observation: HttpObservation,
	) -> StreamAuthorization {
		let mut guard = self.core.lock().await;
		guard
			.rotate_authorization(client_ip, Default::default(), None, Some(observation), None)
			.unwrap();
		guard.authorization_tx.as_ref().unwrap().borrow().clone()
	}

	pub(crate) async fn client_observation_for_test(&self) -> Option<ClientObservation> {
		self.core.lock().await.client_observation.clone()
	}

	pub(crate) async fn authorize_encrypted_rtsp_for_test(&self, client_ip: IpAddr, keys: SessionKeyData) {
		let mut guard = self.core.lock().await;
		guard
			.rotate_authorization(client_ip, Default::default(), None, None, None)
			.unwrap();
		let keys = keys.with_rtsp_encryption(true);
		guard.key_ledger.reserve_rtsp_key(&keys).unwrap();
		let keys = guard.key_ledger.publish(keys);
		guard.keys_tx = Some(watch::channel(keys).0);
	}
}

#[cfg(test)]
impl<B: SessionBackend> SessionCore<B> {
	pub(crate) async fn authorize_client_for_test(&self, client_ip: IpAddr) -> StreamAuthorization {
		let mut guard = self.lock().await;
		guard
			.rotate_authorization(client_ip, Default::default(), None, None, None)
			.unwrap();
		guard.authorization_tx.as_ref().unwrap().borrow().clone()
	}
}
