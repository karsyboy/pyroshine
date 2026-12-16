//! A browser as the control stream's client (see `session::browser`).

use super::{feedback::FeedbackCommand, input::InputHandler};
use crate::session::browser::{BrowserCommand, BrowserEndpoint};
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::video::VideoStreamHandle;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// How long the control loop waits for a browser's command before it polls ENet.
const BROWSER_ENET_POLL: Duration = Duration::from_millis(5);

/// Browser commands handled before ENet is polled again.
const BROWSER_COMMAND_BATCH: usize = 64;

/// The browser that owns the current generation (see `session::browser`).
pub(super) struct BrowserControl {
	pub(super) endpoint: Arc<BrowserEndpoint>,
	commands: mpsc::Receiver<BrowserCommand>,
}

impl BrowserControl {
	/// Take over `endpoint`'s commands; `None` when another control loop took them.
	pub(super) fn adopt(endpoint: Arc<BrowserEndpoint>) -> Option<Self> {
		let commands = endpoint.take_commands()?;
		tracing::info!("A browser owns the session");
		Some(Self { endpoint, commands })
	}

	/// Wait up to [`BROWSER_ENET_POLL`] for a command, then take what else is queued, up to
	/// [`BROWSER_COMMAND_BATCH`] so that ENet is still polled during an input burst. Also returns
	/// whether the browser's link closed (after the returned commands).
	pub(super) async fn next_commands(&mut self) -> (Vec<BrowserCommand>, bool) {
		let first = tokio::select! {
			command = self.commands.recv() => command,
			() = tokio::time::sleep(BROWSER_ENET_POLL) => return (Vec::new(), false),
		};
		let Some(first) = first else {
			return (Vec::new(), true);
		};
		let mut commands = vec![first];
		while commands.len() < BROWSER_COMMAND_BATCH {
			match self.commands.try_recv() {
				Ok(command) => commands.push(command),
				Err(mpsc::error::TryRecvError::Empty) => break,
				Err(mpsc::error::TryRecvError::Disconnected) => return (commands, true),
			}
		}
		(commands, false)
	}
}

/// Dispatch a browser's command like the active peer's control message.
pub(super) async fn handle_browser_command(
	command: BrowserCommand,
	input: &mut InputHandler,
	video: &VideoStreamHandle,
	audio: &AudioStartHandle,
	audio_triggered: &mut bool,
	feedback_tx: &mpsc::Sender<FeedbackCommand>,
) {
	match command {
		BrowserCommand::Start => {
			video.trigger();
			if !*audio_triggered {
				audio.trigger();
				*audio_triggered = true;
			}
		},
		BrowserCommand::Input(event) => {
			let _ = input.handle_raw_input(&event, feedback_tx).await;
		},
		BrowserCommand::RequestKeyFrame => video.request_idr_frame(),
		BrowserCommand::InvalidateReferenceFrames { first, last } => video.invalidate_reference_frames(first, last),
	}
}
