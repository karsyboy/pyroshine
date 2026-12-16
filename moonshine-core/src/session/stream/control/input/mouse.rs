use strum_macros::FromRepr;

use super::error::{InputError, payload};

#[derive(Debug)]
pub(crate) struct MouseMoveAbsolute {
	pub x: i16,
	pub y: i16,
	pub screen_width: i16,
	pub screen_height: i16,
}

impl MouseMoveAbsolute {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 10] = payload("an absolute mouse move", buffer)?;

		Ok(Self {
			x: i16::from_be_bytes(buffer[0..2].try_into().unwrap()),
			y: i16::from_be_bytes(buffer[2..4].try_into().unwrap()),
			screen_width: i16::from_be_bytes(buffer[6..8].try_into().unwrap()),
			screen_height: i16::from_be_bytes(buffer[8..10].try_into().unwrap()),
		})
	}
}

#[derive(Debug)]
pub(crate) struct MouseMoveRelative {
	pub x: i16,
	pub y: i16,
}

impl MouseMoveRelative {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 4] = payload("a relative mouse move", buffer)?;

		Ok(Self {
			x: i16::from_be_bytes(buffer[0..2].try_into().unwrap()),
			y: i16::from_be_bytes(buffer[2..4].try_into().unwrap()),
		})
	}
}

#[derive(Debug, Eq, PartialEq, FromRepr)]
#[repr(u8)]
pub(crate) enum MouseButton {
	Left = 0x01,
	Middle = 0x02,
	Right = 0x03,
	Side = 0x04,
	Extra = 0x05,
}

impl MouseButton {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 1] = payload("a mouse button", buffer)?;

		MouseButton::from_repr(buffer[0]).ok_or(InputError::Unknown {
			what: "mouse button",
			value: buffer[0].into(),
		})
	}
}

impl From<MouseButton> for u32 {
	fn from(val: MouseButton) -> Self {
		match val {
			MouseButton::Left => 0x110,
			MouseButton::Middle => 0x112,
			MouseButton::Right => 0x111,
			MouseButton::Side => 0x113,
			MouseButton::Extra => 0x114,
		}
	}
}

#[derive(Debug)]
pub(crate) struct MouseScroll {
	pub amount: i16,
}

impl MouseScroll {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 2] = payload("a mouse scroll", buffer)?;
		Ok(Self {
			amount: i16::from_be_bytes(*buffer),
		})
	}
}
