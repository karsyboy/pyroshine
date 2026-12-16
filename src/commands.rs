//! Subcommands that talk to the running server or the desktop.
//!
//! None of them loads or creates a configuration, probes the GPU or takes the
//! daemon's state lock.

use crate::cli::{DesktopCommand, WebCommand};
use crate::web;

pub async fn desktop(action: DesktopCommand) -> Result<(), String> {
	use moonshine_core::desktop;
	if matches!(action, DesktopCommand::Authorize) {
		return desktop::authorize().await.map_err(|e| e.to_string());
	}
	tokio::task::spawn_blocking(move || {
		let status = match action {
			DesktopCommand::Guard => return desktop::run_guard(),
			DesktopCommand::Restore => desktop::restore()?,
			DesktopCommand::Status | DesktopCommand::Authorize => desktop::status()?,
		};
		println!("{}", serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?);
		Ok(())
	})
	.await
	.map_err(|e| format!("Desktop command failed: {e}"))?
}

pub async fn web(action: WebCommand) -> Result<(), String> {
	let action = match action {
		WebCommand::Url => web::Action::Url,
		WebCommand::Setup { reset } => web::Action::Setup { reset },
	};
	web::run(action, moonshine_core::runtime::management_address()).await
}
