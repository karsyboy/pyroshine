//! Termination signals and the process exit code.

use async_shutdown::ShutdownManager;
use moonshine_core::ShutdownReason;
use tokio::signal::unix::{SignalKind, signal};

/// Shut the server down on SIGINT and SIGTERM.
pub fn on_signals(shutdown: ShutdownManager<ShutdownReason>) -> std::io::Result<()> {
	let mut terminate = signal(SignalKind::terminate())?;
	tokio::spawn(async move {
		tokio::select! {
			_ = tokio::signal::ctrl_c() => {
				tracing::info!("Received SIGINT, shutting down...");
			},
			_ = terminate.recv() => {
				tracing::info!("Received SIGTERM, shutting down...");
			}
		}
		shutdown.trigger_shutdown(ShutdownReason::AppQuit).ok();
	});
	Ok(())
}

pub fn exit_code(reason: ShutdownReason, session_is_idle: bool) -> i32 {
	match reason {
		ShutdownReason::AppQuit if session_is_idle => 0,
		_ => reason as i32,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_clean_signal_shutdown_exits_successfully() {
		assert_eq!(exit_code(ShutdownReason::AppQuit, true), 0);
		assert_eq!(exit_code(ShutdownReason::AppQuit, false), 1);
		assert_eq!(exit_code(ShutdownReason::HttpShutdown, true), 2);
		assert_eq!(exit_code(ShutdownReason::HttpsShutdown, true), 3);
		assert_eq!(exit_code(ShutdownReason::RtspShutdown, true), 4);
		assert_eq!(exit_code(ShutdownReason::SessionManagerShutdown, true), 5);
		assert_eq!(exit_code(ShutdownReason::Restart, true), 6);
	}
}
