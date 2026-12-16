//! Live encoder bitrate requests against the streaming epoch.

use std::net::IpAddr;

use super::SessionManager;
use super::state::SessionState;

/// Why a live bitrate request was not staged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LiveBitrateRefusal {
	/// No video is streaming, or the requesting peer does not hold the
	/// current stream authorization.
	NoStream,
	/// A reconnect or reconfiguration is in progress.
	Transition,
	/// The video epoch's rate control refused it.
	Refused(String),
}

impl std::fmt::Display for LiveBitrateRefusal {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::NoStream => f.write_str("no active stream for this client"),
			Self::Transition => f.write_str("session transition in progress"),
			Self::Refused(reason) => f.write_str(reason),
		}
	}
}

impl SessionManager {
	/// Stage an encoder bitrate for this authorization generation.
	/// Benchmark entry: any peer, no operator setting or ABR policy.
	/// The reply identifies the first submitted picture or the terminal failure.
	pub async fn bench_set_bitrate(
		&self,
		bitrate: u32,
	) -> Result<tokio::sync::oneshot::Receiver<crate::session::stream::video::rate::RateUpdate>, String> {
		self.request_live_bitrate(None, bitrate)
			.await
			.map_err(|refusal| refusal.to_string())
	}

	/// Stage an encoder bitrate requested by the streaming client
	/// itself (`GET /bitrate`). Only the peer holding the current authorization
	/// may change it, and only for that generation: a reconnect renegotiates
	/// the bitrate in its own ANNOUNCE and makes an unapplied request stale.
	pub(crate) async fn client_set_bitrate(
		&self,
		peer: IpAddr,
		bitrate: u32,
	) -> Result<tokio::sync::oneshot::Receiver<crate::session::stream::video::rate::RateUpdate>, LiveBitrateRefusal>
	{
		self.request_live_bitrate(Some(peer), bitrate).await
	}

	async fn request_live_bitrate(
		&self,
		peer: Option<IpAddr>,
		bitrate: u32,
	) -> Result<tokio::sync::oneshot::Receiver<crate::session::stream::video::rate::RateUpdate>, LiveBitrateRefusal>
	{
		let mut guard = self.core.lock().await;
		let generation = {
			let authorization = guard
				.authorization_tx
				.as_ref()
				.ok_or(LiveBitrateRefusal::NoStream)?
				.borrow();
			if peer.is_some_and(|peer| !authorization.admits_peer(peer)) {
				return Err(LiveBitrateRefusal::NoStream);
			}
			authorization.generation()
		};
		let live = guard.live().ok_or(LiveBitrateRefusal::NoStream)?;
		if live.transition.is_some() {
			return Err(LiveBitrateRefusal::Transition);
		}
		let Some(SessionState::Active(active)) = &live.state else {
			return Err(LiveBitrateRefusal::NoStream);
		};
		active
			.rate_control()
			.request(generation, bitrate)
			.map_err(LiveBitrateRefusal::Refused)
	}

	/// Encoder bitrate of the streaming video as (current, negotiated) bits
	/// per second: a live request may have replaced the negotiated rate.
	pub(crate) async fn video_bitrate(&self) -> Option<(u32, u32)> {
		let mut guard = self.core.lock().await;
		let live = guard.live()?;
		let Some(SessionState::Active(active)) = &live.state else {
			return None;
		};
		let negotiated = u32::try_from(live.record.streams.as_ref()?.0.bitrate).unwrap_or(u32::MAX);
		Some((active.rate_control().applied().unwrap_or(negotiated), negotiated))
	}

	/// Last rate request for diagnostics; a staged rate is not yet installed.
	pub async fn bench_bitrate_status(&self) -> Option<crate::session::stream::video::rate::RateUpdate> {
		let mut guard = self.core.lock().await;
		let live = guard.live()?;
		let Some(SessionState::Active(active)) = &live.state else {
			return None;
		};
		active.rate_control().status()
	}
}
