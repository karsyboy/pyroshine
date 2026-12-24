//! The client's input events (Moonlight's input packets).

use moonshine_management::dto::ClientPermissions;
use strum_macros::FromRepr;

use super::error::{InputError, payload};
use super::gamepad::{ControllerIdentity, GamepadBattery, GamepadInfo, GamepadMotion, GamepadTouch, GamepadUpdate};
use super::keyboard::Key;
use super::mouse::{MouseButton, MouseMoveAbsolute, MouseMoveRelative, MouseScroll};
use super::touch::{Pen, Touch};

#[derive(FromRepr)]
#[repr(u32)]
enum InputEventType {
	KeyDown = 0x00000003,
	KeyUp = 0x00000004,
	MouseMoveAbsolute = 0x00000005,
	MouseMoveRelative = 0x00000007,
	MouseButtonDown = 0x00000008,
	MouseButtonUp = 0x00000009,
	MouseScrollVertical = 0x0000000A,
	MouseScrollHorizontal = 0x55000001,
	Touch = 0x55000002,
	Pen = 0x55000003,
	PenBarrelRoll = 0x5500000B,
	GamepadInfo = 0x55000004, // Called ControllerArrival in Moonlight.
	GamepadTouch = 0x55000005,
	GamepadMotion = 0x55000006,
	GamepadBattery = 0x55000007,
	/// Nightjar's (Rubylight's) physical controller identity, before an arrival.
	ControllerIdentity = 0x55000080,
	GamepadUpdate = 0x0000000C,
	GamepadEnableHaptics = 0x0000000D,
	Utf8Text = 0x00000017,
}

#[derive(Debug)]
pub(super) enum InputEvent {
	KeyDown(Key),
	KeyUp(Key),
	MouseMoveAbsolute(MouseMoveAbsolute),
	MouseMoveRelative(MouseMoveRelative),
	MouseButtonDown(MouseButton),
	MouseButtonUp(MouseButton),
	MouseScrollVertical(MouseScroll),
	MouseScrollHorizontal(MouseScroll),
	Touch(Touch),
	Pen(Pen),
	GamepadInfo(GamepadInfo),
	GamepadTouch(GamepadTouch),
	GamepadMotion(GamepadMotion),
	GamepadBattery(GamepadBattery),
	ControllerIdentity(ControllerIdentity),
	GamepadUpdate(GamepadUpdate),
	GamepadEnableHaptics,
	Utf8Text(String),
}

impl InputEvent {
	/// Whether a client with `permissions` may send this.
	pub fn allowed(&self, permissions: &ClientPermissions) -> bool {
		match self {
			Self::KeyDown(_) | Self::KeyUp(_) | Self::Utf8Text(_) => permissions.keyboard,
			Self::MouseMoveAbsolute(_)
			| Self::MouseMoveRelative(_)
			| Self::MouseButtonDown(_)
			| Self::MouseButtonUp(_)
			| Self::MouseScrollVertical(_)
			| Self::MouseScrollHorizontal(_)
			| Self::Touch(_)
			| Self::Pen(_) => permissions.pointer,
			Self::GamepadInfo(_)
			| Self::GamepadTouch(_)
			| Self::GamepadMotion(_)
			| Self::GamepadBattery(_)
			| Self::ControllerIdentity(_)
			| Self::GamepadUpdate(_)
			| Self::GamepadEnableHaptics => permissions.controllers,
		}
	}

	/// Whether the player did this. The rest a client sends by itself: at every
	/// start, Moonlight clients turn haptics on, also without a controller, and
	/// move the mouse there and back by one to wake the screen.
	pub fn is_played(&self) -> bool {
		match self {
			Self::GamepadInfo(_) | Self::ControllerIdentity(_) => false,
			Self::GamepadBattery(_) | Self::GamepadEnableHaptics => false,
			Self::MouseMoveRelative(moved) => moved.x.unsigned_abs().max(moved.y.unsigned_abs()) > 1,
			_ => true,
		}
	}

	/// Whether this only says which controller there is.
	pub fn announces_controller(&self) -> bool {
		matches!(self, Self::GamepadInfo(_) | Self::ControllerIdentity(_))
	}

	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let event_type = u32::from_le_bytes(*payload("an input event", buffer)?);
		let payload = &buffer[4..];
		let event_type = InputEventType::from_repr(event_type).ok_or(InputError::Unknown {
			what: "input event",
			value: event_type,
		})?;
		Ok(match event_type {
			InputEventType::KeyDown => Self::KeyDown(Key::from_bytes(payload)?),
			InputEventType::KeyUp => Self::KeyUp(Key::from_bytes(payload)?),
			InputEventType::MouseMoveAbsolute => Self::MouseMoveAbsolute(MouseMoveAbsolute::from_bytes(payload)?),
			InputEventType::MouseMoveRelative => Self::MouseMoveRelative(MouseMoveRelative::from_bytes(payload)?),
			InputEventType::MouseButtonDown => Self::MouseButtonDown(MouseButton::from_bytes(payload)?),
			InputEventType::MouseButtonUp => Self::MouseButtonUp(MouseButton::from_bytes(payload)?),
			InputEventType::MouseScrollVertical => Self::MouseScrollVertical(MouseScroll::from_bytes(payload)?),
			InputEventType::MouseScrollHorizontal => Self::MouseScrollHorizontal(MouseScroll::from_bytes(payload)?),
			InputEventType::Touch => Self::Touch(Touch::from_bytes(payload)?),
			InputEventType::Pen => Self::Pen(Pen::from_bytes(payload)?),
			InputEventType::PenBarrelRoll => Self::Pen(Pen::with_barrel_roll(payload)?),
			InputEventType::GamepadInfo => Self::GamepadInfo(GamepadInfo::from_bytes(payload)?),
			InputEventType::GamepadTouch => Self::GamepadTouch(GamepadTouch::from_bytes(payload)?),
			InputEventType::GamepadMotion => Self::GamepadMotion(GamepadMotion::from_bytes(payload)?),
			InputEventType::GamepadBattery => Self::GamepadBattery(GamepadBattery::from_bytes(payload)?),
			InputEventType::ControllerIdentity => Self::ControllerIdentity(ControllerIdentity::from_bytes(payload)?),
			InputEventType::GamepadUpdate => Self::GamepadUpdate(GamepadUpdate::from_bytes(payload)?),
			InputEventType::GamepadEnableHaptics => Self::GamepadEnableHaptics,
			InputEventType::Utf8Text => match std::str::from_utf8(payload) {
				Ok(text) if !text.is_empty() => Self::Utf8Text(text.to_string()),
				_ => return Err(InputError::Text),
			},
		})
	}
}
