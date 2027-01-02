pub mod app_scanner;
pub mod clients;
pub mod config;
pub(crate) mod crypto;
pub mod desktop;
pub mod discovery;
pub(crate) mod durable;
pub(crate) mod egl;
pub(crate) mod extensions;
pub(crate) mod gpu;
pub(crate) mod gpu_sensors;
pub(crate) mod hardware_metrics;
pub mod healthcheck;
pub(crate) mod https;
pub(crate) mod ingress;
pub mod kept;
pub mod management;
pub(crate) mod parent_thread;
pub(crate) mod power;
pub mod profiles;
pub mod rtsp;
pub mod runtime;
pub mod sandbox;
pub mod service_capabilities;
pub mod session;
pub(crate) mod state;
pub mod support;
#[cfg(test)]
pub(crate) mod test_fuzz;
pub mod tls;
pub(crate) mod true_hdr_runtime;
pub(crate) mod untrusted;
pub mod webserver;

pub use gpu::{request_low_latency_encoding, restore_driver_options};

/// Reasons for initiating a global shutdown.
///
/// Used as the type parameter for `ShutdownManager<ShutdownReason>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
	/// Application quit signal (Ctrl+C or SIGTERM).
	AppQuit = 1,
	/// HTTP webserver is shutting down.
	HttpShutdown = 2,
	/// HTTPS webserver is shutting down.
	HttpsShutdown = 3,
	/// RTSP server is shutting down.
	RtspShutdown = 4,
	/// Session manager guard token (trigger_shutdown_token, not a shutdown trigger).
	SessionManagerShutdown = 5,
	/// The operator asked for a restart (web interface or session bus): after
	/// the normal shutdown the process starts its executable again.
	Restart = 6,
}
