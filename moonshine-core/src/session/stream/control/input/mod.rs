//! The client's input: keyboard, pointer, touch and pen go to the capture
//! backend, controllers to virtual devices.

use std::collections::BTreeSet;

use async_shutdown::ShutdownManager;
use tokio::sync::mpsc;

use self::error::InputError;
use self::event::InputEvent;
use self::gamepad::{Gamepad, GamepadConfig, GamepadInfo, VirtualGamepad, VirtualIdentity};
use self::gamepads::{GamepadCommand, run_gamepad_handler};
use self::ownership::FeedbackRoute;
use self::touch::PointerEventKind;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::error::StreamSetupError;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::control::FeedbackCommand;

mod error;
mod event;
pub(crate) mod gamepad;
mod gamepads;
mod keyboard;
mod mouse;
mod ownership;
mod remap;
mod slot;
#[cfg(test)]
mod tests;
mod touch;
pub(crate) mod virtual_pad;

/// The capture backend or the gamepad thread ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the input handler stopped")]
pub(crate) struct InputStopped;

/// Decode an input event without dispatching it (parser regression tests).
#[cfg(test)]
pub(super) fn parse_input_event(buffer: &[u8]) -> Result<(), impl std::error::Error + use<>> {
	InputEvent::from_bytes(buffer).map(|_| ())
}

pub(crate) struct InputHandler {
	keys: BTreeSet<u32>,
	buttons: BTreeSet<u32>,
	input_tx: calloop::channel::Sender<CaptureInputEvent>,
	gamepad_tx: mpsc::Sender<GamepadCommand>,
}

impl InputHandler {
	/// `device_tag` tags the session's gamepads for the application sandbox (Game Mode only; see
	/// [`Gamepad::new`]).
	pub fn new(
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: Option<String>,
	) -> Result<Self, StreamSetupError> {
		Self::with_gamepads(
			input_tx,
			stop_session_manager,
			gamepad_config,
			move |info: &GamepadInfo, route: FeedbackRoute, identity: VirtualIdentity| {
				Gamepad::new(info, route, identity, device_tag.as_deref())
			},
		)
	}

	fn with_gamepads<D, F>(
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		create_gamepad: F,
	) -> Result<Self, StreamSetupError>
	where
		D: VirtualGamepad + 'static,
		F: Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<D> + Send + 'static,
	{
		let (gamepad_tx, gamepad_rx) = mpsc::channel(10);

		// Registered before the thread exists so virtual devices are always
		// destroyed before the session reports completion.
		let worker = WorkerGuard::register(&stop_session_manager, SessionShutdownReason::InputHandlerStopped)?;
		std::thread::Builder::new()
			.name("gamepad-input".to_string())
			.spawn(move || {
				let _worker = worker;
				let rt = tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
					.expect("Failed to create tokio runtime for input handler");

				rt.block_on(async move {
					let local = tokio::task::LocalSet::new();
					local
						.run_until(async move {
							run_gamepad_handler(gamepad_rx, stop_session_manager, gamepad_config, create_gamepad).await;
						})
						.await;
				});
			})
			.map_err(|source| StreamSetupError::Thread {
				name: "gamepad input",
				source,
			})?;

		Ok(Self {
			input_tx,
			gamepad_tx,
			keys: Default::default(),
			buttons: Default::default(),
		})
	}

	async fn handle_input(&mut self, event: InputEvent, feedback: &mpsc::Sender<FeedbackCommand>) {
		match event {
			InputEvent::KeyDown(key) => {
				if let Some(keycode) = key.to_linux_keycode() {
					self.keys.insert(keycode);
					tracing::trace!("Pressing key: {key:?} (keycode: {keycode})");
					let _ = self.input_tx.send(CaptureInputEvent::KeyDown { keycode });
				}
			},
			InputEvent::KeyUp(key) => {
				if let Some(keycode) = key.to_linux_keycode() {
					self.keys.remove(&keycode);
					tracing::trace!("Releasing key: {key:?} (keycode: {keycode})");
					let _ = self.input_tx.send(CaptureInputEvent::KeyUp { keycode });
				}
			},
			InputEvent::MouseMoveAbsolute(event) => {
				tracing::trace!("Absolute mouse movement: {event:?}");
				let _ = self.input_tx.send(CaptureInputEvent::MouseMoveAbsolute {
					x: event.x,
					y: event.y,
					screen_width: event.screen_width,
					screen_height: event.screen_height,
				});
			},
			InputEvent::MouseMoveRelative(event) => {
				tracing::trace!("Moving mouse relative: {event:?}");
				let _ = self.input_tx.send(CaptureInputEvent::MouseMoveRelative {
					dx: event.x,
					dy: event.y,
				});
			},
			InputEvent::MouseButtonDown(button) => {
				tracing::trace!("Pressing mouse button: {button:?}");
				let button_code: u32 = button.into();
				self.buttons.insert(button_code);
				let _ = self
					.input_tx
					.send(CaptureInputEvent::MouseButtonDown { button: button_code });
			},
			InputEvent::MouseButtonUp(button) => {
				tracing::trace!("Releasing mouse button: {button:?}");
				let button_code: u32 = button.into();
				self.buttons.remove(&button_code);
				let _ = self
					.input_tx
					.send(CaptureInputEvent::MouseButtonUp { button: button_code });
			},
			InputEvent::MouseScrollVertical(event) => {
				tracing::trace!("Scrolling vertically: {event:?}");
				let _ = self
					.input_tx
					.send(CaptureInputEvent::ScrollVertical { amount: event.amount });
			},
			InputEvent::MouseScrollHorizontal(event) => {
				tracing::trace!("Scrolling horizontally: {event:?}");
				let _ = self
					.input_tx
					.send(CaptureInputEvent::ScrollHorizontal { amount: event.amount });
			},
			InputEvent::Touch(event) => {
				tracing::trace!("Touch input: {event:?}");
				let (slot, x, y) = (event.pointer_id, event.x, event.y);
				let event = match event.event_kind {
					PointerEventKind::Down => CaptureInputEvent::TouchDown { slot, x, y },
					PointerEventKind::Move => CaptureInputEvent::TouchMove { slot, x, y },
					PointerEventKind::Up | PointerEventKind::Cancel => CaptureInputEvent::TouchUp { slot },
					PointerEventKind::CancelAll => CaptureInputEvent::TouchCancelAll,
					PointerEventKind::Hover | PointerEventKind::ButtonOnly | PointerEventKind::HoverLeave => return,
				};
				let _ = self.input_tx.send(event);
			},
			InputEvent::Pen(event) => {
				tracing::trace!("Pen input: {event:?}");
				let _ = self.input_tx.send(CaptureInputEvent::Pen {
					event_kind: event.event_kind as u8,
					tool_kind: event.tool_kind as u8,
					buttons: event.buttons,
					x: event.x,
					y: event.y,
					pressure_or_distance: event.pressure_or_distance,
					rotation: event.rotation,
					tilt: event.tilt,
				});
			},
			InputEvent::Utf8Text(text) => {
				tracing::debug!("Typing clipboard text.");
				let _ = self.input_tx.send(CaptureInputEvent::TypeText { text });
			},
			// Gamepad events: forward to gamepad handler thread.
			gamepad_event => {
				let command = GamepadCommand::Input(gamepad_event, feedback.clone());
				if self.gamepad_tx.send(command).await.is_err() {
					tracing::warn!("The gamepad thread ended; dropping its input");
				}
			},
		}
	}

	/// Called only after ControlPeers revokes the active owner. Both queues are
	/// ordered; completion means no key, button, contact, text, controller
	/// state, Home timer or feedback route of the old owner survives. Virtual
	/// controllers themselves stay plugged in for the next owner.
	pub async fn reset(&mut self) -> Result<(), InputStopped> {
		let (ready, waiting) = tokio::sync::oneshot::channel();
		self.input_tx
			.send(CaptureInputEvent::Reset {
				keys: std::mem::take(&mut self.keys).into_iter().collect(),
				buttons: std::mem::take(&mut self.buttons).into_iter().collect(),
				ready,
			})
			.map_err(|_| InputStopped)?;
		let (done, gamepads_done) = tokio::sync::oneshot::channel();
		self.gamepad_tx
			.send(GamepadCommand::RevokeOwner(done))
			.await
			.map_err(|_| InputStopped)?;
		gamepads_done.await.map_err(|_| InputStopped)?;
		waiting.await.map_err(|_| InputStopped)
	}

	/// Apply one input packet of the client that owns the session.
	pub async fn handle_raw_input(&mut self, event: &[u8], feedback: &mpsc::Sender<FeedbackCommand>) {
		match InputEvent::from_bytes(event) {
			Ok(event) => self.handle_input(event, feedback).await,
			Err(InputError::NoKey) => {},
			Err(error) => tracing::warn!(%error, "Ignoring an input event"),
		}
	}
}
