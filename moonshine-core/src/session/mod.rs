use tokio::sync::watch;

use crate::session::stream::video::FrameStats;

pub mod application;
mod application_environment;
pub mod authorization;
pub mod auto_hdr;
pub mod browser;
pub(crate) mod capture;
pub(crate) mod client_observation;
pub mod compositor;
pub(crate) mod display_luminance;
pub(crate) mod display_scale;
pub(crate) mod doctor;
pub(crate) mod dynamic_hdr;
pub mod error;
pub mod failure;
pub mod frame_limit;
pub mod ids;
pub mod inhibit;
pub mod keys;
pub(crate) mod lifecycle;
pub(crate) mod live_mode;
pub mod manager;
pub(crate) mod negotiation;
pub(crate) mod network_test;
pub(crate) mod pause;
pub(crate) mod profile_choice;
pub(crate) mod runtime_folder;
pub mod scheduling;
pub(crate) mod status;
pub(crate) mod steam_game;
pub(crate) mod steam_instance;
pub mod stream;
pub(crate) mod x11_display;

/// Timeout in seconds for the HTTP launch endpoint to wait for the session to launch.
///
/// The launch itself is owned by the session manager, not the HTTP request:
/// when this expires the handler stops the session, which cancels the launch
/// and awaits its registered sandbox lifecycle. This is the aggregate launch
/// wait for HTTP/browser, not the per-command or early-exit timeout.
pub(crate) const APP_LAUNCH_HTTP_TIMEOUT_SECS: u64 = 60;

pub use self::capture::portal::probe as desktop_probe;
pub use self::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};

mod context;
mod system;
mod unit;

pub use self::context::{ClientOptions, LaunchMetadata, SessionContext, SessionKeys};
pub(crate) use self::context::{ResumeRequest, SessionScope};
pub(crate) use self::system::SystemSession;
pub use self::unit::{application_running, application_unit_name, pulse_runtime_subdir, use_default_application_unit};

pub(crate) type SessionKeysReceiver = watch::Receiver<keys::ActiveKeys>;
pub(crate) type SessionKeysSender = watch::Sender<keys::ActiveKeys>;
pub(crate) type AuthorizationReceiver = watch::Receiver<authorization::StreamAuthorization>;
