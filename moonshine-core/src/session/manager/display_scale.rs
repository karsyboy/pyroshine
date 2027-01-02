use tokio::sync::oneshot;

use super::SessionManager;
use super::state::SessionState;
use crate::session::display_scale::{DisplayScale, ScaleError, ScalePeer};
use crate::session::stream::video::VideoCodec;

impl SessionManager {
	/// Reads or changes the current peer's isolated output. A resize or a
	/// resume can transiently own the compositor. The paired session owner
	/// can read the choices immediately after PLAY, before StartB arrives.
	/// A write also needs an attached control peer at the compositor.
	///
	/// The compositor checks the peer again when it gets to the request, so
	/// the caller holds no authorization while it waits for the answer.
	pub(crate) async fn request_display_scale(
		&self,
		client: &str,
		percent: Option<u16>,
	) -> Result<oneshot::Receiver<Result<DisplayScale, ScaleError>>, ScaleError> {
		let mut guard = self.core.lock().await;
		let authorization = guard.authorization_tx.as_ref().ok_or(ScaleError::NoStream)?.subscribe();
		let generation = {
			let grant = authorization.borrow();
			if grant.browser().is_some() || !crate::clients::settings::mac_foundation(&grant.options().settings) {
				return Err(ScaleError::NoStream);
			}
			grant.generation()
		};
		let live = guard.live().ok_or(ScaleError::NoStream)?;
		if live.record.owner.as_deref() != Some(client)
			|| !live.record.context.application.mode.is_game()
			|| !live
				.record
				.streams
				.as_ref()
				.is_some_and(|(video, _)| video.format.codec != VideoCodec::PyroWave)
		{
			return Err(ScaleError::NoStream);
		}
		if live.transition.is_some() {
			return Err(ScaleError::Busy);
		}
		let Some(SessionState::Active(active)) = &live.state else {
			return Err(ScaleError::NoStream);
		};
		let output = active.isolated_output().ok_or(ScaleError::NoStream)?;
		let peer = ScalePeer {
			authorization,
			presence: self.presence_tx.subscribe(),
			generation,
		};
		output.request_scale(peer, percent)
	}
}
