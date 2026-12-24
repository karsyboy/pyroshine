//! The web interface's Play page as a session client.

use crate::session::SessionContext;
use crate::session::stream::video::VideoStreamContext;
use std::sync::Arc;
use std::time::Duration;

use super::SessionManager;

impl SessionManager {
	/// A browser starts what the Main profile has, and like a client with only that profile it does not
	/// go on with what a client started in a profile with a PIN.
	fn refuse_behind_pin(&self, session: &SessionContext) -> Result<(), String> {
		let profile = session.application.profile.as_deref();
		let has_pin = |id| self.profiles().is_some_and(|profiles| profiles.has_pin(id));
		if session.client_identity.is_some() && profile.is_some_and(has_pin) {
			return Err(
				"The running session is in a profile with a PIN. Continue it on a device of that profile, \
				 or end it first."
					.to_string(),
			);
		}
		Ok(())
	}

	/// Stream to a browser (see `session::browser`): launch `start.application` for it, or let
	/// it join the running session when that session's client left. A session that another
	/// client streams, or one that is starting or stopping, is refused with a reason for the
	/// user. The steps are a Moonlight client's: `/launch` or `/resume`, then ANNOUNCE and PLAY.
	pub(crate) async fn stream_to_browser(
		&self,
		start: crate::session::browser::BrowserStart,
		endpoint: Arc<crate::session::browser::BrowserEndpoint>,
	) -> Result<VideoStreamContext, String> {
		use crate::session::browser::BrowserStart;
		use crate::session::status::LifecycleStatus;

		let BrowserStart {
			application,
			launch_metadata,
			peer,
			video: offer,
			audio,
		} = start;
		let keys = crate::session::browser::session_keys()?;
		let status = self.core.subscribe_status().borrow().clone();
		let launches = matches!(status.lifecycle, LifecycleStatus::Idle);
		let replaced = || "Another device took over the session before the browser could stream.".to_string();
		let grant = match status.lifecycle {
			LifecycleStatus::Idle => {
				let Some((application, application_id)) = application else {
					return Err("No session runs to resume.".to_string());
				};
				// Validate the offer before launching. Desktop capability selection is deferred
				// until its real GPU has been probed; this preliminary check assumes all codecs.
				let video = if application.mode.is_game() {
					offer.select_game()?
				} else {
					offer.select_desktop(u32::MAX)?
				};
				let title = application.title.clone();
				self.core
					.initialize_session(SessionContext {
						application,
						application_id,
						launch_metadata,
						resolution: (video.width, video.height),
						refresh_rate: video.fps,
						keys: crate::session::SessionKeys::Keys(keys),
						audio_channels: audio.audio_config.channels,
						audio_channel_mask: audio.audio_config.channel_mask,
						hdr: video.format.hdr,
						hdr_mode: Some(video.format.hdr),
						output_luminance: None,
						client_ip: peer,
						client_identity: None,
						options: Default::default(),
						browser: Some(endpoint.clone()),
					})
					.await
					.map_err(|failure| failure.message)?;
				let grant = self.core.browser_grant(&endpoint).await.ok_or_else(replaced)?;
				let launched = tokio::time::timeout(
					Duration::from_secs(crate::session::APP_LAUNCH_HTTP_TIMEOUT_SECS),
					self.core.launch_session_checked(Some(&grant)),
				)
				.await;
				match launched {
					Ok(Ok(())) => {},
					Ok(Err(failure)) => {
						let _ = self.core.stop_browser_launch(&grant).await;
						return Err(failure.message);
					},
					Err(_) => {
						let _ = self.core.stop_browser_launch(&grant).await;
						return Err(format!("{title} did not finish launching in time."));
					},
				}
				grant
			},
			LifecycleStatus::Live(live) if live.streams_committed && live.transition.is_none() && !live.stopping => {
				// Snapshot the current generation and application together, then reject a
				// replaced generation before rotating authorization or pausing its streams.
				let previous = {
					let mut guard = self.core.lock().await;
					let previous = guard
						.authorization_tx
						.as_ref()
						.map(|tx| tx.borrow().clone())
						.ok_or_else(replaced)?;
					if Some(previous.generation()) != live.generation {
						return Err(replaced());
					}
					let current = guard.live().ok_or_else(replaced)?;
					if current.record.epoch != live.epoch
						|| current.transition.is_some()
						|| current.record.stop.is_shutdown_triggered()
					{
						return Err(replaced());
					}
					if current.record.context.launch_metadata.selection.is_some() {
						return Err("Another device is choosing a profile. Try again in a moment.".to_string());
					}
					self.refuse_behind_pin(&current.record.context)?;
					let presence = *self.presence_tx.borrow();
					if presence.attached && presence.generation == previous.generation() {
						return Err("Another device streams now. Stop that stream first.".to_string());
					}
					if let Some((application, application_id)) = &application
						&& current.record.context.application_id != *application_id
					{
						return Err(format!(
							"Another application runs. Resume it, or stop it before you start {}.",
							application.title
						));
					}
					previous
				};
				let video = self.core.select_browser_video(&previous, &offer).await?;
				self.core
					.resume_session_checked(
						keys,
						crate::session::ResumeRequest {
							resolution: Some((video.width, video.height)),
							refresh_rate: Some(video.fps),
							hdr: Some(video.format.hdr),
							audio_channels: Some(audio.audio_config.channels),
							audio_channel_mask: Some(audio.audio_config.channel_mask),
							browser: Some(endpoint.clone()),
							..Default::default()
						},
						peer,
						Some((&previous, self.presence_tx.as_ref())),
					)
					.await
					.map_err(|error| format!("The session could not be resumed: {error}."))?;
				self.core.browser_grant(&endpoint).await.ok_or_else(replaced)?
			},
			LifecycleStatus::Live(_) => {
				return Err("A device is starting or changing the stream. Try again in a moment.".to_string());
			},
			LifecycleStatus::Stopping | LifecycleStatus::Failed => {
				return Err("The previous session is stopping. Try again in a moment.".to_string());
			},
		};

		let result = async {
			let video = self.core.select_browser_video(&grant, &offer).await?;
			let failed = |error| format!("The stream failed to start: {error}.");
			self.core
				.set_stream_context(&grant, video.clone(), audio, false)
				.await
				.map_err(failed)?;
			self.core.start_session(&grant).await.map_err(failed)?;
			Ok(video)
		}
		.await;
		// A failed new browser launch must restore the desktop, but a failed resume
		// leaves the existing session for its client, and a newer grant is never stopped.
		if launches && result.is_err() {
			let _ = self.core.stop_browser_launch(&grant).await;
		}
		result
	}
}
