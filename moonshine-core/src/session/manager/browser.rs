//! The web interface's Play page as a session client.

use crate::session::SessionContext;
use std::sync::Arc;
use std::time::Duration;

use super::SessionManager;

impl SessionManager {
	/// Stream to a browser (see `session::browser`): launch `start.application` for it, or let
	/// it join the running session when that session's client left. A session that another
	/// client streams, or one that is starting or stopping, is refused with a reason for the
	/// user. The steps are a Moonlight client's: `/launch` or `/resume`, then ANNOUNCE and PLAY.
	pub(crate) async fn stream_to_browser(
		&self,
		start: crate::session::browser::BrowserStart,
		endpoint: Arc<crate::session::browser::BrowserEndpoint>,
	) -> Result<(), String> {
		use crate::session::browser::BrowserStart;
		use crate::session::status::LifecycleStatus;

		let BrowserStart {
			application,
			launch_metadata,
			peer,
			video,
			audio,
		} = start;
		let keys = crate::session::browser::session_keys()?;
		let status = self.core.subscribe_status().borrow().clone();
		let launches = matches!(status.lifecycle, LifecycleStatus::Idle);
		match status.lifecycle {
			LifecycleStatus::Idle => {
				let Some((application, application_id)) = application else {
					return Err("No session runs to resume.".to_string());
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
						client_ip: peer,
						client_identity: None,
						vrr_requested: false,
						browser: Some(endpoint.clone()),
					})
					.await
					.map_err(|failure| failure.message)?;
				let launched = tokio::time::timeout(
					Duration::from_secs(crate::session::APP_LAUNCH_HTTP_TIMEOUT_SECS),
					self.core.launch_session(),
				)
				.await;
				match launched {
					Ok(Ok(())) => {},
					Ok(Err(failure)) => {
						let _ = self.stop_session().await;
						return Err(failure.message);
					},
					Err(_) => {
						let _ = self.stop_session().await;
						return Err(format!("{title} did not finish launching in time."));
					},
				}
			},
			LifecycleStatus::Live(live) if live.streams_committed && live.transition.is_none() && !live.stopping => {
				let presence = *self.presence_tx.borrow();
				if presence.attached && Some(presence.generation) == live.generation {
					return Err("Another device streams now. Stop that stream first.".to_string());
				}
				let running = self
					.core
					.get_session_context()
					.await
					.map(|context| context.application_id);
				if let Some((application, application_id)) = &application
					&& running != Some(*application_id)
				{
					return Err(format!(
						"Another application runs. Resume it, or stop it before you start {}.",
						application.title
					));
				}
				self.core
					.resume_session(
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
					)
					.await
					.map_err(|error| format!("The session could not be resumed: {error}."))?;
			},
			LifecycleStatus::Live(_) => {
				return Err("A device is starting or changing the stream. Try again in a moment.".to_string());
			},
			LifecycleStatus::Stopping | LifecycleStatus::Failed => {
				return Err("The previous session is stopping. Try again in a moment.".to_string());
			},
		}

		let failed = || "The stream failed to start. The log of Pyroshine says why.".to_string();
		let grant = self
			.core
			.browser_grant(&endpoint)
			.await
			.ok_or_else(|| "Another device took over the session before the browser could stream.".to_string())?;
		if self.core.set_stream_context(&grant, video, audio, false).await.is_err()
			|| self.core.start_session(&grant).await.is_err()
		{
			// A session that the browser launched has no other client: stop it. A resumed one
			// waits for its client, as after any failed resume.
			if launches {
				let _ = self.stop_session().await;
			}
			return Err(failed());
		}
		Ok(())
	}
}
