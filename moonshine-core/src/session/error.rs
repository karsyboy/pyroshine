//! Errors of requests to a running session.
//!
//! [`SessionError`] says why the session manager refused or could not finish a
//! request; [`StreamError`] is the part that comes from the capture backend and
//! the media workers. [`SessionFailure`](super::failure::SessionFailure) is the
//! operator-facing counterpart for launching a session.

use super::keys::RtspKeyError;

/// Why the capture backend or a media worker could not follow the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
	/// The worker ended before it acknowledged a command.
	#[error("the {0} worker stopped")]
	WorkerStopped(Worker),
	#[error("the {0} stream could not be started")]
	Start(Worker),
	#[error("the capture backend could not apply the output mode")]
	OutputMode,
	/// The backend can produce HDR but did not, so the client would decode SDR
	/// content as HDR or the reverse.
	#[error("the capture backend could not apply the negotiated HDR mode")]
	HdrMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Worker {
	Audio,
	Video,
}

impl std::fmt::Display for Worker {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Audio => "audio",
			Self::Video => "video",
		})
	}
}

/// Why the session manager could not be created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionManagerError {
	#[error("the service is already shutting down")]
	ShuttingDown,
	#[error("the session manager needs a Tokio runtime")]
	NoRuntime,
}

/// Why the session manager did not carry out a request.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
	#[error("no session is running")]
	NoSession,
	#[error("the session is stopping")]
	Stopping,
	#[error("another change of the session is in progress")]
	Busy,
	#[error("the application has not been launched yet")]
	NotLaunched,
	/// A later `/launch` or `/resume` took the session over.
	#[error("another launch or resume replaced this client's authorization")]
	Replaced,
	#[error("no stream settings were announced for this authorization")]
	NotAnnounced,
	#[error("{0}")]
	InvalidStream(String),
	#[error("the session has no keys")]
	NoKeys,
	#[error("the session keys were rejected: {0}")]
	Keys(#[source] RtspKeyError),
	#[error("the client could not be authorized")]
	Authorization,
	#[error("the desktop could not be prepared for the client: {0}")]
	Desktop(String),
	#[error(transparent)]
	Stream(#[from] StreamError),
	#[error("the session did not stop cleanly")]
	Teardown,
	#[error("the request failed unexpectedly")]
	Internal,
}
