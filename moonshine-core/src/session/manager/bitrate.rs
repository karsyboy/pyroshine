//! Live encoder bitrate requests against the streaming epoch.

use super::SessionManager;
use super::state::SessionState;
use crate::session::doctor::{EncoderFacts, StreamFacts};
use crate::session::stream::audio::{ListeningChoice, ListeningSwitches};
use crate::session::stream::video::{EncoderBackend, VideoCodec};

/// How a client listens to its stream.
pub(crate) struct ClientListening {
	pub(crate) switches: std::sync::Arc<ListeningSwitches>,
	/// What its launch or resume named.
	pub(crate) named: ListeningChoice,
	pub(crate) application_id: i32,
}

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
	/// itself (`GET /bitrate`). Only the paired client that owns the session
	/// may change it, and only for that generation: a reconnect renegotiates
	/// the bitrate in its own ANNOUNCE and makes an unapplied request stale.
	pub(crate) async fn client_set_bitrate(
		&self,
		client: &str,
		bitrate: u32,
	) -> Result<tokio::sync::oneshot::Receiver<crate::session::stream::video::rate::RateUpdate>, LiveBitrateRefusal>
	{
		self.request_live_bitrate(Some(client), bitrate).await
	}

	async fn request_live_bitrate(
		&self,
		client: Option<&str>,
		bitrate: u32,
	) -> Result<tokio::sync::oneshot::Receiver<crate::session::stream::video::rate::RateUpdate>, LiveBitrateRefusal>
	{
		let mut guard = self.core.lock().await;
		let (generation, settings) = {
			let authorization = guard
				.authorization_tx
				.as_ref()
				.ok_or(LiveBitrateRefusal::NoStream)?
				.borrow();
			(authorization.generation(), authorization.options().settings.clone())
		};
		let live = guard.live().ok_or(LiveBitrateRefusal::NoStream)?;
		if client.is_some_and(|client| live.record.owner.as_deref() != Some(client)) {
			return Err(LiveBitrateRefusal::NoStream);
		}
		if live.transition.is_some() {
			return Err(LiveBitrateRefusal::Transition);
		}
		let limits = live.record.limits();
		let Some(SessionState::Active(active)) = &live.state else {
			return Err(LiveBitrateRefusal::NoStream);
		};
		let rate = active.rate_control();
		match client {
			Some(_) => {
				let bitrate = crate::clients::settings::within_limit(&settings, bitrate as usize);
				rate.request_by_client(generation, limits.bitrate(bitrate) as u32)
			},
			None => rate.request(generation, bitrate),
		}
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

	/// The clipboard of the session that `client` streams, if it has one.
	pub(crate) async fn clipboard(&self, client: &str) -> Option<crate::session::capture::clipboard::Clipboard> {
		let mut guard = self.core.lock().await;
		let live = guard.live()?;
		if live.record.owner.as_deref() != Some(client) {
			return None;
		}
		match &live.state {
			Some(SessionState::Active(active)) => active.clipboard(),
			_ => None,
		}
	}

	/// How `client` listens to the stream it receives. `None` without one.
	pub(crate) async fn listening(&self, client: &str) -> Option<ClientListening> {
		let presence = *self.presence_tx.borrow();
		let mut guard = self.core.lock().await;
		let (generation, named) = {
			let authorization = guard.authorization_tx.as_ref()?.borrow();
			(authorization.generation(), authorization.options().listening)
		};
		if !presence.attached || presence.generation != generation {
			return None;
		}
		let live = guard.live()?;
		if live.record.owner.as_deref() != Some(client) {
			return None;
		}
		let Some(SessionState::Active(active)) = &live.state else {
			return None;
		};
		Some(ClientListening {
			switches: active.listening(),
			named,
			application_id: live.record.context.application_id,
		})
	}

	/// The stream that `client` receives. `None` without one.
	pub(crate) async fn stream_facts(&self, client: &str) -> Option<StreamFacts> {
		let presence = *self.presence_tx.borrow();
		let mut guard = self.core.lock().await;
		let generation = guard.authorization_tx.as_ref()?.borrow().generation();
		if !presence.attached || presence.generation != generation {
			return None;
		}
		let live = guard.live()?;
		if live.record.owner.as_deref() != Some(client) {
			return None;
		}
		let Some(SessionState::Active(active)) = &live.state else {
			return None;
		};
		let context = live.record.streams.as_ref()?.0.clone();
		let negotiated = u32::try_from(context.bitrate).unwrap_or(u32::MAX);
		let telemetry = active.telemetry();
		let facts = EncoderFacts {
			backend: match context.format.codec {
				VideoCodec::PyroWave => "pyrowave",
				_ => telemetry.encoder().map_or("unknown", EncoderBackend::id),
			},
			bitrate_kbps: active.rate_control().applied().unwrap_or(negotiated).div_ceil(1000),
			context,
		};
		Some(StreamFacts {
			generation,
			encoder: facts,
			counts: telemetry.rates.counts(),
			problems: active.problems(),
		})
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
