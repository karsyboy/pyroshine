use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_enet::{Host, HostConfig};

pub(crate) use self::input::InputTrouble;
use self::input::gamepad::GamepadInfo;
pub use self::input::gamepad::{GamepadConfig, GamepadEmulation, MotionProfile, PlayStationFallback, XboxFallback};
pub use self::input::touchpad::{GamepadOverride, TouchpadConfig, TouchpadGesture, TouchpadMode, TouchpadToggle};
use self::{feedback::FeedbackCommand, input::InputHandler};
use crate::session::authorization::ClientMover;
use crate::session::capture::clipboard::Clipboard;
use crate::session::capture::cursor::CursorEndpoint;
use crate::session::capture::frame::HdrModeState;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::phase_lock::PhaseLockUpdate;
use crate::session::error::StreamSetupError;
use crate::session::lifecycle::WorkerGuard;
use crate::session::live_mode::NewestRequest;
use crate::session::manager::SessionShutdownReason;
use crate::session::pause::GamePause;
use crate::session::profile_choice::ProfileSelection;
use crate::session::status::ClientPresence;
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::encryption::EncryptionPolicy;
use crate::session::stream::port_socket::ControlSocket;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

pub(crate) mod clipboard;
mod feedback;
pub(crate) mod input;
mod pc_commands;
mod peers;

mod browser;
mod cipher;
mod connection;
pub(crate) mod cursor;
pub(crate) mod keyboard_layout;
pub(crate) mod launch_curtain;
pub(crate) mod network;
pub(crate) mod overlay;
pub(crate) mod pause;
mod presence;
mod protocol;
pub(crate) mod roaming;

pub(in crate::session::stream) use self::cipher::ControlCipher;
use self::connection::{ClientMedia, run_control_loop};
pub(crate) use self::launch_curtain::{LaunchProgress, Phase as CurtainPhase, ShownCurtain};
pub use self::pc_commands::PcCommand;
pub(crate) use self::pc_commands::validate as validate_pc_commands;
pub(in crate::session::stream) use self::protocol::ControlParseError;

/// Configuration for the control stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlStreamConfig {
	/// Port to use for streaming control data.
	pub port: u16,

	/// Configuration for gamepad input remapping (e.g. hold-to-Home).
	pub gamepad: GamepadConfig,

	/// What clients with the permission may run on this PC.
	#[serde(rename = "command")]
	pub commands: Vec<PcCommand>,
}

impl Default for ControlStreamConfig {
	fn default() -> Self {
		Self {
			port: 47999,
			gamepad: GamepadConfig::default(),
			commands: Vec::new(),
		}
	}
}

/// Context passed to the control stream from Session.
#[derive(Clone)]
pub(crate) struct ControlStreamContext {
	pub keys_rx: SessionKeysReceiver,
	/// Authorized client and generation; peers are bound to it (see `peers`).
	pub authorization_rx: AuthorizationReceiver,
	/// Moves the client to another address once it proved it (see `roaming`).
	pub mover: ClientMover,
	pub encryption_policy: EncryptionPolicy,
	/// Where active-peer ownership is reported for session status.
	pub presence: Arc<watch::Sender<ClientPresence>>,
	pub launch: LaunchProgress,
	/// Where the client's requests for another size or frame rate go.
	pub mode_requests: watch::Sender<NewestRequest>,
	/// Pauses the application, if the session launched one.
	pub pause: Option<Arc<GamePause>>,
}

/// What a client can control beyond input, where the capture backend and the
/// application support it. Desktop Mode has none of it.
#[derive(Default)]
pub(crate) struct ClientControls {
	pub phase_lock: Option<calloop::channel::Sender<PhaseLockUpdate>>,
	pub cursor: Option<CursorEndpoint>,
	/// Pause the application this long after its client left.
	pub pause_after_disconnect: Option<Duration>,
	pub clipboard: Option<Clipboard>,
	/// The player chooses a profile in the stream first. Controllers steer that.
	pub selection: Option<Arc<ProfileSelection>>,
}

pub(crate) struct ControlStream {
	stop: ShutdownManager<SessionShutdownReason>,
	input_handler: InputHandler,
	host: Host,
	/// The host's socket.
	socket: ControlSocket,
	controls: ClientControls,
	commands: Vec<PcCommand>,
}

impl ControlStream {
	pub fn new(
		config: ControlStreamConfig,
		address: String,
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		controls: ClientControls,
		device_tag: Option<String>,
		controllers: Vec<GamepadInfo>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, StreamSetupError> {
		let mut input_handler = InputHandler::new(
			input_tx,
			stop_session_manager.clone(),
			config.gamepad.clone(),
			device_tag,
			controllers,
		)?;
		input_handler.selection = controls.selection.clone();

		let socket_address = SocketAddr::new(
			address.parse().map_err(|_| StreamSetupError::Address(address))?,
			config.port,
		);

		// One client owns a session at a time, and refused peers are dropped at
		// once (`disconnect_now`), so 16 slots cover reconnect overlap. ENet
		// scans every slot whenever it is waited for.
		let host_config = HostConfig {
			peer_count: 16,
			channel_limit: 0x30,
			intercept: Some(roaming::is_roaming),
			..Default::default()
		};

		let socket = ControlSocket::bind(socket_address).map_err(StreamSetupError::Socket)?;
		let host = Host::from_socket(Arc::new(socket.clone()), host_config).map_err(StreamSetupError::Control)?;

		tracing::debug!("Listening for control messages on {:?}", socket_address);

		Ok(Self {
			stop: stop_session_manager,
			input_handler,
			host,
			socket,
			controls,
			commands: config.commands,
		})
	}

	/// What goes wrong with the client's input, while the stream runs.
	pub(crate) fn input_trouble(&self) -> Arc<InputTrouble> {
		self.input_handler.trouble()
	}

	pub fn start(
		self,
		stream_timeout: Duration,
		context: ControlStreamContext,
		video: VideoStreamHandle,
		audio: AudioStartHandle,
		hdr_metadata: watch::Receiver<HdrModeState>,
	) {
		// Registered before spawning so a stop that races the first poll still
		// waits for the ENet host to be released.
		let Ok(worker) = WorkerGuard::register(&self.stop, SessionShutdownReason::ControlStreamStopped) else {
			return;
		};
		let media = ClientMedia {
			video,
			audio,
			hdr_metadata,
			phase_lock: self.controls.phase_lock,
			cursor: self.controls.cursor,
			pause_after_disconnect: self.controls.pause_after_disconnect,
			commands: pc_commands::PcCommands::new(self.commands),
			clipboard: self.controls.clipboard.map(clipboard::ClipboardSync::new),
		};
		tokio::spawn(async move {
			let _worker = worker;
			run_control_loop(
				stream_timeout,
				(self.host, self.socket),
				self.input_handler,
				media,
				context,
				self.stop,
			)
			.await;
		});
	}
}

#[cfg(test)]
mod tests;
