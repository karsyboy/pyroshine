//! The client's input: keyboard, pointer, touch and pen go to the capture
//! backend, controllers to virtual devices.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use async_shutdown::ShutdownManager;
use moonshine_management::dto::ClientPermissions;
use tokio::sync::mpsc;

use self::error::InputError;
use self::event::InputEvent;
use self::gamepad::{Gamepad, GamepadConfig, GamepadInfo, VirtualGamepad, VirtualIdentity};
use self::gamepad_buttons::GamepadButtons;
use self::gamepads::{GamepadCommand, run_gamepad_handler};
use self::mouse::MouseButtons;
use self::ownership::FeedbackRoute;
use self::touch::PointerEventKind;
use self::touchpad::TouchpadMouse;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::error::StreamSetupError;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;
use crate::session::profile_choice::ProfileSelection;
use crate::session::stream::control::FeedbackCommand;

mod error;
mod event;
pub(crate) mod gamepad;
mod gamepad_buttons;
mod gamepads;
mod keyboard;
mod mouse;
mod ownership;
mod remap;
mod slot;
#[cfg(test)]
mod tests;
pub(crate) mod touch;
pub(crate) mod touchpad;
#[cfg(test)]
mod touchpad_tests;
mod trouble;
pub(crate) mod virtual_pad;

pub(crate) use self::trouble::InputTrouble;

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
	/// Controllers steer it as long as it is there.
	pub(super) selection: Option<Arc<ProfileSelection>>,
	keys: BTreeSet<u32>,
	mouse: MouseButtons,
	touchpad: Option<Box<TouchpadMouse>>,
	buttons: Option<GamepadButtons>,
	legacy_moonlight_tvos_workaround: bool,
	input_tx: calloop::channel::Sender<CaptureInputEvent>,
	gamepad_tx: mpsc::Sender<GamepadCommand>,
	/// What the client that owns the session may send.
	permissions: ClientPermissions,
	/// See [`Self::set_paused`].
	paused: bool,
	trouble: Arc<InputTrouble>,
}

impl InputHandler {
	/// `device_tag` tags the session's gamepads for the application sandbox (Game Mode only; see
	/// [`Gamepad::new`]).
	pub fn new(
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: Option<String>,
		controllers: Vec<GamepadInfo>,
	) -> Result<Self, StreamSetupError> {
		Self::with_gamepads(
			input_tx,
			stop_session_manager,
			gamepad_config,
			controllers,
			move |info: &GamepadInfo, route: FeedbackRoute, identity: VirtualIdentity| {
				Gamepad::new(info, route, identity, device_tag.as_deref())
			},
		)
	}

	fn with_gamepads<D, F>(
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		controllers: Vec<GamepadInfo>,
		create_gamepad: F,
	) -> Result<Self, StreamSetupError>
	where
		D: VirtualGamepad + 'static,
		F: Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<D> + Send + 'static,
	{
		let (gamepad_tx, gamepad_rx) = mpsc::channel(10);
		let legacy_moonlight_tvos_workaround = gamepad_config.moonlight_tvos_workaround;
		let touchpad = TouchpadMouse::new(gamepad_config.clone());
		let trouble = Arc::new(InputTrouble::default());
		let pad_trouble = trouble.clone();

		// Registered before the thread exists so virtual devices are always
		// destroyed before the session reports completion.
		let worker = WorkerGuard::register(&stop_session_manager, SessionShutdownReason::InputHandlerStopped)?;
		std::thread::Builder::new()
			.name("gamepad-input".to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early();
				let _worker = worker;
				let rt = tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
					.expect("Failed to create tokio runtime for input handler");

				rt.block_on(async move {
					let local = tokio::task::LocalSet::new();
					local
						.run_until(async move {
							run_gamepad_handler(
								gamepad_rx,
								stop_session_manager,
								gamepad_config,
								controllers,
								create_gamepad,
								pad_trouble,
							)
							.await;
						})
						.await;
				});
			})
			.map_err(|source| StreamSetupError::Thread {
				name: "gamepad input",
				source,
			})?;

		Ok(Self {
			mouse: MouseButtons::new(input_tx.clone()),
			touchpad,
			buttons: legacy_moonlight_tvos_workaround.then(GamepadButtons::default),
			legacy_moonlight_tvos_workaround,
			input_tx,
			gamepad_tx,
			keys: Default::default(),
			permissions: ClientPermissions::ALL,
			paused: false,
			trouble,
			selection: None,
		})
	}

	/// What goes wrong with the input of the current client.
	pub(super) fn trouble(&self) -> Arc<InputTrouble> {
		self.trouble.clone()
	}

	/// Start with fresh button history for each launch or resume authorization.
	pub(super) fn set_moonlight_tvos_workaround(&mut self, choice: Option<bool>) {
		self.buttons = choice
			.unwrap_or(self.legacy_moonlight_tvos_workaround)
			.then(GamepadButtons::default);
	}

	/// The pad a new client picked for its controllers, before the host's choice.
	pub(super) async fn choose_gamepad(&self, choice: Option<gamepad::VirtualIdentity>) -> Result<(), InputStopped> {
		self.gamepad_tx
			.send(GamepadCommand::Choice(choice))
			.await
			.map_err(|_| InputStopped)
	}

	/// Follow the client's permissions. If it lost one while streaming,
	/// everything it holds is released: it can no longer do that itself.
	pub(super) async fn set_permissions(&mut self, permissions: ClientPermissions) -> Result<(), InputStopped> {
		let before = std::mem::replace(&mut self.permissions, permissions);
		if before != permissions {
			tracing::info!(?permissions, "The client's permissions changed");
			self.trouble.forget_refusals();
		}
		let lost = (before.keyboard && !permissions.keyboard)
			|| (before.pointer && !permissions.pointer)
			|| (before.controllers && !permissions.controllers);
		if lost { self.reset().await } else { Ok(()) }
	}

	/// The layout of the client's keyboard; `None` once it is gone.
	pub(super) fn follow_keyboard(&self, layout: Option<crate::session::capture::input::KeyboardLayout>) {
		if layout.is_none() || self.permissions.keyboard {
			// A compositor that stopped takes no more; the session is ending.
			let _ = self.input_tx.send(CaptureInputEvent::KeyboardLayout(layout));
		}
	}

	/// How bright the client's HDR display is.
	pub(super) fn follow_display(&self, display: Option<crate::session::display_luminance::DisplayLuminance>) {
		let _ = self.input_tx.send(CaptureInputEvent::DisplayLuminance(display));
	}

	/// Drop input while the application is paused, after releasing what the
	/// client holds. A paused application reads nothing: its connections would
	/// fill up and break, and it would act on all of it at once when it resumes.
	pub(super) async fn set_paused(&mut self, paused: bool) -> Result<(), InputStopped> {
		if std::mem::replace(&mut self.paused, paused) == paused || !paused {
			return Ok(());
		}
		self.reset().await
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
			InputEvent::MouseButtonDown(button) => self.mouse.remote(button, true),
			InputEvent::MouseButtonUp(button) => self.mouse.remote(button, false),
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
					barrel_roll: event.barrel_roll,
				});
			},
			InputEvent::Utf8Text(text) => {
				tracing::debug!("Typing clipboard text.");
				let _ = self.input_tx.send(CaptureInputEvent::TypeText { text });
			},
			// Gamepad events: forward to gamepad handler thread.
			mut gamepad_event => {
				match &mut gamepad_event {
					InputEvent::GamepadInfo(info) => {
						if let Some(selection) = &self.selection {
							selection.controller_arrived(info.kind);
						}
						if let Some(buttons) = &mut self.buttons {
							buttons.arrival(info);
						}
						if let Some(touchpad) = &mut self.touchpad {
							touchpad.arrival(info, &mut self.mouse);
						}
					},
					InputEvent::GamepadUpdate(update) => {
						let now = Instant::now();
						let raw = update.button_flags();
						if let Some(selection) = &self.selection {
							selection.controller(update);
						}
						if let Some(buttons) = &mut self.buttons {
							buttons.update(update, now);
						}
						if let Some(touchpad) = &mut self.touchpad {
							touchpad.update(update, raw, now, &mut self.mouse);
						}
					},
					InputEvent::GamepadTouch(touch) => {
						let now = Instant::now();
						if let Some(buttons) = &mut self.buttons {
							buttons.touch(touch, now);
						}
						if self
							.touchpad
							.as_mut()
							.is_some_and(|pad| !pad.touch(touch, now, &mut self.mouse))
						{
							return;
						}
					},
					_ => {},
				}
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
		if let Some(selection) = &self.selection {
			selection.forget_controllers();
		}
		if let Some(buttons) = &mut self.buttons {
			*buttons = GamepadButtons::default();
		}
		if let Some(touchpad) = &mut self.touchpad {
			touchpad.reset();
		}
		let (ready, waiting) = tokio::sync::oneshot::channel();
		self.input_tx
			.send(CaptureInputEvent::Reset {
				keys: std::mem::take(&mut self.keys).into_iter().collect(),
				buttons: self.mouse.take_held().into_iter().collect(),
				ready,
			})
			.map_err(|_| InputStopped)?;
		let (done, gamepads_done) = tokio::sync::oneshot::channel();
		self.gamepad_tx
			.send(GamepadCommand::RevokeOwner(done))
			.await
			.map_err(|_| InputStopped)?;
		gamepads_done.await.map_err(|_| InputStopped)?;
		self.trouble.forget_refusals();
		waiting.await.map_err(|_| InputStopped)
	}

	pub(super) fn touchpad_deadline(&self) -> Option<Instant> {
		self.touchpad
			.as_ref()
			.and_then(|touchpad| touchpad.deadline())
			.into_iter()
			.chain(self.buttons.as_ref().and_then(GamepadButtons::deadline))
			.min()
	}

	pub(super) async fn flush_touchpad(
		&mut self,
		feedback: &mpsc::Sender<FeedbackCommand>,
	) -> Result<(), InputStopped> {
		let now = Instant::now();
		while let Some(mut update) = self.buttons.as_mut().and_then(|buttons| buttons.due(now)) {
			if let Some(touchpad) = &mut self.touchpad {
				let raw = update.button_flags();
				touchpad.update(&mut update, raw, now, &mut self.mouse);
			}
			self.gamepad_tx
				.send(GamepadCommand::Input(
					InputEvent::GamepadUpdate(update),
					feedback.clone(),
				))
				.await
				.map_err(|_| InputStopped)?;
		}
		if let Some(touchpad) = &mut self.touchpad {
			for switch in touchpad.flush(now, &mut self.mouse) {
				self.gamepad_tx
					.send(GamepadCommand::TouchpadSwitch(switch, feedback.clone()))
					.await
					.map_err(|_| InputStopped)?;
			}
		}
		Ok(())
	}

	/// Apply one input packet of the client that owns the session.
	pub async fn handle_raw_input(&mut self, event: &[u8], feedback: &mpsc::Sender<FeedbackCommand>) {
		match InputEvent::from_bytes(event) {
			Ok(event) if !event.allowed(&self.permissions) => {
				tracing::trace!("Dropping input the client may not send: {event:?}");
				if event.is_played() {
					self.trouble.refuse();
				}
			},
			// Controllers may come while the application is paused; it finds them later.
			Ok(event) if self.paused && !event.announces_controller() => {},
			Ok(event) => self.handle_input(event, feedback).await,
			Err(InputError::NoKey) => {},
			Err(error) => tracing::warn!(%error, "Ignoring an input event"),
		}
	}
}

impl Drop for InputHandler {
	fn drop(&mut self) {
		for button in self.mouse.take_held() {
			self.mouse.send(CaptureInputEvent::MouseButtonUp { button });
		}
	}
}
