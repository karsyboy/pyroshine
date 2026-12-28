//! A browser as the control stream's client (see `session::browser`).

use crate::session::browser::{BrowserCommand, BrowserEndpoint};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Browser commands handled before ENet's socket is read again.
const BROWSER_COMMAND_BATCH: usize = 64;

/// The browser that owns the current generation (see `session::browser`).
pub(super) struct BrowserControl {
	pub(super) endpoint: Arc<BrowserEndpoint>,
	commands: mpsc::Receiver<BrowserCommand>,
	/// The last batch was full; see [`Self::take_burst`].
	burst: bool,
}

impl BrowserControl {
	/// Take over `endpoint`'s commands; `None` when another control loop took them.
	pub(super) fn adopt(endpoint: Arc<BrowserEndpoint>) -> Option<Self> {
		let commands = endpoint.take_commands()?;
		tracing::info!("A browser owns the session");
		Some(Self {
			endpoint,
			commands,
			burst: false,
		})
	}

	/// Wait for a command, then take what else is queued, up to [`BROWSER_COMMAND_BATCH`]. Also
	/// returns whether the browser's link closed (after the returned commands). Cancelling this
	/// loses nothing: it only waits before it takes the first command.
	async fn next_commands(&mut self) -> (Vec<BrowserCommand>, bool) {
		let Some(first) = self.commands.recv().await else {
			return (Vec::new(), true);
		};
		let mut commands = vec![first];
		while commands.len() < BROWSER_COMMAND_BATCH {
			match self.commands.try_recv() {
				Ok(command) => commands.push(command),
				Err(mpsc::error::TryRecvError::Empty) => return (commands, false),
				Err(mpsc::error::TryRecvError::Disconnected) => return (commands, true),
			}
		}
		self.burst = true;
		(commands, false)
	}

	/// Whether the last batch was full, so more commands may wait already. The control loop then
	/// reads ENet's socket once before it takes them, else a flood of commands could keep a
	/// connection there from being answered.
	pub(super) fn take_burst(&mut self) -> bool {
		std::mem::take(&mut self.burst)
	}
}

/// What a browser that owns the session asks for (see [`BrowserControl::next_commands`]). Never
/// ends without one.
pub(super) async fn browser_commands(browser: &mut Option<BrowserControl>) -> (Vec<BrowserCommand>, bool) {
	match browser {
		Some(browser) => browser.next_commands().await,
		None => std::future::pending().await,
	}
}
