//! An Xbox Wireless Controller (Xbox One S) over Bluetooth, or an Xbox Elite Series 2.
//!
//! The Elite Series 2 (BLE, 045e:0b22) sends the same report with three more bytes: the active
//! profile, a reserved byte, and the four paddles (SDL's `HIDAPI_DriverXboxOneBluetooth`, 5.13+
//! firmware). Profile 0 means the paddles are not mapped to other buttons, so SDL and Steam report
//! them as paddles. `hid-microsoft` binds the pad as it binds the real one, with force feedback.

use std::time::Duration;

use super::{Feedback, Identity, PadState, Profile, Reaction, buttons, uhid};

const INPUT_REPORT: u8 = 0x01;
const INPUT_REPORT_SIZE: usize = 17;
const ELITE_INPUT_REPORT_SIZE: usize = 20;
/// The Elite's paddle byte, and its bits by Moonlight's paddles (SDL's paddle order).
const ELITE_PADDLES: usize = 19;
const ELITE_PADDLE_BITS: [(u32, u8); 4] = [
	(buttons::PADDLE1, 0x01),
	(buttons::PADDLE2, 0x02),
	(buttons::PADDLE3, 0x04),
	(buttons::PADDLE4, 0x08),
];
const RUMBLE_REPORT: u8 = 0x03;
const BATTERY_REPORT: u8 = 0x04;

// The rumble report's motor enable bits.
const ENABLE_HIGH_FREQUENCY: u8 = 0x01;
const ENABLE_LOW_FREQUENCY: u8 = 0x02;
const ENABLE_RIGHT_TRIGGER: u8 = 0x04;
const ENABLE_LEFT_TRIGGER: u8 = 0x08;

/// The report descriptor: sticks, triggers, hat, 15 buttons and Record (Share); rumble in
/// report 3 (four motors, magnitudes 0 to 100); battery strength in report 4.
const DESCRIPTOR: &[u8] = &[
	0x05, 0x01, // Usage Page (Generic Desktop)
	0x09, 0x05, // Usage (Game Pad)
	0xA1, 0x01, // Collection (Application)
	0x85, 0x01, //   Report ID (1)
	0x09, 0x01, //   Usage (Pointer)
	0xA1, 0x00, //   Collection (Physical)
	0x09, 0x30, //     Usage (X)
	0x09, 0x31, //     Usage (Y)
	0x15, 0x00, //     Logical Minimum (0)
	0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
	0x95, 0x02, //     Report Count (2)
	0x75, 0x10, //     Report Size (16)
	0x81, 0x02, //     Input (Data,Var,Abs)
	0xC0, //   End Collection
	0x09, 0x01, //   Usage (Pointer)
	0xA1, 0x00, //   Collection (Physical)
	0x09, 0x33, //     Usage (Rx)
	0x09, 0x34, //     Usage (Ry)
	0x15, 0x00, //     Logical Minimum (0)
	0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
	0x95, 0x02, //     Report Count (2)
	0x75, 0x10, //     Report Size (16)
	0x81, 0x02, //     Input (Data,Var,Abs)
	0xC0, //   End Collection
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x32, //   Usage (Z)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x03, //   Logical Maximum (1023)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x0A, //   Report Size (10)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x35, //   Usage (Rz)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x03, //   Logical Maximum (1023)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x0A, //   Report Size (10)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x39, //   Usage (Hat switch)
	0x15, 0x01, //   Logical Minimum (1)
	0x25, 0x08, //   Logical Maximum (8)
	0x35, 0x00, //   Physical Minimum (0)
	0x46, 0x3B, 0x01, //   Physical Maximum (315)
	0x66, 0x14, 0x00, //   Unit (Degrees)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x42, //   Input (Data,Var,Abs,Null State)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x35, 0x00, //   Physical Minimum (0)
	0x45, 0x00, //   Physical Maximum (0)
	0x65, 0x00, //   Unit (None)
	0x81, 0x03, //   Input (Const)
	0x05, 0x09, //   Usage Page (Button)
	0x19, 0x01, //   Usage Minimum (1)
	0x29, 0x0F, //   Usage Maximum (15)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x75, 0x01, //   Report Size (1)
	0x95, 0x0F, //   Report Count (15)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x01, //   Report Size (1)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x0C, //   Usage Page (Consumer)
	0x0A, 0xB2, 0x00, //   Usage (Record)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x01, //   Report Size (1)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x07, //   Report Size (7)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x0F, //   Usage Page (Physical Interface Device)
	0x09, 0x21, //   Usage (Set Effect Report)
	0x85, 0x03, //   Report ID (3)
	0xA1, 0x02, //   Collection (Logical)
	0x09, 0x97, //     Usage (DC Enable Actuators)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x01, //     Logical Maximum (1)
	0x75, 0x04, //     Report Size (4)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x00, //     Logical Maximum (0)
	0x75, 0x04, //     Report Size (4)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x03, //     Output (Const)
	0x09, 0x70, //     Usage (Magnitude)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x64, //     Logical Maximum (100)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x04, //     Report Count (4)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x09, 0x50, //     Usage (Duration)
	0x66, 0x01, 0x10, //     Unit (Seconds)
	0x55, 0x0E, //     Unit Exponent (-2)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x09, 0xA7, //     Usage (Start Delay)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x65, 0x00, //     Unit (None)
	0x55, 0x00, //     Unit Exponent (0)
	0x09, 0x7C, //     Usage (Loop Count)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0xC0, //   End Collection
	0x05, 0x06, //   Usage Page (Generic Device Controls)
	0x09, 0x20, //   Usage (Battery Strength)
	0x85, 0x04, //   Report ID (4)
	0x15, 0x04, //   Logical Minimum (4: wireless, empty)
	0x25, 0x07, //   Logical Maximum (7: wireless, full)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0xC0, // End Collection
];

/// The Elite Series 2's report descriptor: [`DESCRIPTOR`] with the profile byte, a reserved byte
/// and the paddles (buttons 17 to 20) after Record, as the 5.13 firmware's 20-byte report has
/// them. Its first button field has 16 buttons, not 12 or 15: SDL 3.4 reads Xbox pads by their
/// descriptor only for those counts, and that reader has no paddles, while its report reader
/// takes the paddles from byte 19.
const ELITE_DESCRIPTOR: &[u8] = &[
	0x05, 0x01, // Usage Page (Generic Desktop)
	0x09, 0x05, // Usage (Game Pad)
	0xA1, 0x01, // Collection (Application)
	0x85, 0x01, //   Report ID (1)
	0x09, 0x01, //   Usage (Pointer)
	0xA1, 0x00, //   Collection (Physical)
	0x09, 0x30, //     Usage (X)
	0x09, 0x31, //     Usage (Y)
	0x15, 0x00, //     Logical Minimum (0)
	0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
	0x95, 0x02, //     Report Count (2)
	0x75, 0x10, //     Report Size (16)
	0x81, 0x02, //     Input (Data,Var,Abs)
	0xC0, //   End Collection
	0x09, 0x01, //   Usage (Pointer)
	0xA1, 0x00, //   Collection (Physical)
	0x09, 0x33, //     Usage (Rx)
	0x09, 0x34, //     Usage (Ry)
	0x15, 0x00, //     Logical Minimum (0)
	0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
	0x95, 0x02, //     Report Count (2)
	0x75, 0x10, //     Report Size (16)
	0x81, 0x02, //     Input (Data,Var,Abs)
	0xC0, //   End Collection
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x32, //   Usage (Z)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x03, //   Logical Maximum (1023)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x0A, //   Report Size (10)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x35, //   Usage (Rz)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x03, //   Logical Maximum (1023)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x0A, //   Report Size (10)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x06, //   Report Size (6)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x01, //   Usage Page (Generic Desktop)
	0x09, 0x39, //   Usage (Hat switch)
	0x15, 0x01, //   Logical Minimum (1)
	0x25, 0x08, //   Logical Maximum (8)
	0x35, 0x00, //   Physical Minimum (0)
	0x46, 0x3B, 0x01, //   Physical Maximum (315)
	0x66, 0x14, 0x00, //   Unit (Degrees)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x42, //   Input (Data,Var,Abs,Null State)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x35, 0x00, //   Physical Minimum (0)
	0x45, 0x00, //   Physical Maximum (0)
	0x65, 0x00, //   Unit (None)
	0x81, 0x03, //   Input (Const)
	0x05, 0x09, //   Usage Page (Button)
	0x19, 0x01, //   Usage Minimum (1)
	0x29, 0x10, //   Usage Maximum (16)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x75, 0x01, //   Report Size (1)
	0x95, 0x10, //   Report Count (16)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x05, 0x0C, //   Usage Page (Consumer)
	0x0A, 0xB2, 0x00, //   Usage (Record)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x95, 0x01, //   Report Count (1)
	0x75, 0x01, //   Report Size (1)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x07, //   Report Size (7)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x01, //   Usage (0x01): profile, then a reserved byte
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x02, //   Report Count (2)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x05, 0x09, //   Usage Page (Button)
	0x19, 0x11, //   Usage Minimum (17)
	0x29, 0x14, //   Usage Maximum (20)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x01, //   Logical Maximum (1)
	0x75, 0x01, //   Report Size (1)
	0x95, 0x04, //   Report Count (4)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x00, //   Logical Maximum (0)
	0x75, 0x04, //   Report Size (4)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x03, //   Input (Const)
	0x05, 0x0F, //   Usage Page (Physical Interface Device)
	0x09, 0x21, //   Usage (Set Effect Report)
	0x85, 0x03, //   Report ID (3)
	0xA1, 0x02, //   Collection (Logical)
	0x09, 0x97, //     Usage (DC Enable Actuators)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x01, //     Logical Maximum (1)
	0x75, 0x04, //     Report Size (4)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x00, //     Logical Maximum (0)
	0x75, 0x04, //     Report Size (4)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x03, //     Output (Const)
	0x09, 0x70, //     Usage (Magnitude)
	0x15, 0x00, //     Logical Minimum (0)
	0x25, 0x64, //     Logical Maximum (100)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x04, //     Report Count (4)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x09, 0x50, //     Usage (Duration)
	0x66, 0x01, 0x10, //     Unit (Seconds)
	0x55, 0x0E, //     Unit Exponent (-2)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x09, 0xA7, //     Usage (Start Delay)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0x65, 0x00, //     Unit (None)
	0x55, 0x00, //     Unit Exponent (0)
	0x09, 0x7C, //     Usage (Loop Count)
	0x15, 0x00, //     Logical Minimum (0)
	0x26, 0xFF, 0x00, //     Logical Maximum (255)
	0x75, 0x08, //     Report Size (8)
	0x95, 0x01, //     Report Count (1)
	0x91, 0x02, //     Output (Data,Var,Abs)
	0xC0, //   End Collection
	0x05, 0x06, //   Usage Page (Generic Device Controls)
	0x09, 0x20, //   Usage (Battery Strength)
	0x85, 0x04, //   Report ID (4)
	0x15, 0x04, //   Logical Minimum (4: wireless, empty)
	0x25, 0x07, //   Logical Maximum (7: wireless, full)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x01, //   Report Count (1)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0xC0, // End Collection
];

pub(super) struct XboxOne {
	elite: bool,
	last_trigger_rumble: Option<(u16, u16)>,
}

impl XboxOne {
	pub fn new(elite: bool) -> Self {
		Self {
			elite,
			last_trigger_rumble: None,
		}
	}
}

/// A stick axis as `0..=65535`, with `invert` for Y (the report has Y down).
fn axis_u16(value: i16, invert: bool) -> u16 {
	let value = i32::from(value);
	let value = if invert { -value } else { value };
	(value + 32768).clamp(0, 65535) as u16
}

/// A trigger (`0..=255`) as `0..=1023`.
fn trigger_u10(value: u8) -> u16 {
	((u32::from(value) * 1023 + 127) / 255) as u16
}

/// A rumble magnitude (`0..=100`) as `0..=0xFFFF`.
fn magnitude(value: u8) -> u16 {
	((u32::from(value.min(100)) * 65535 + 50) / 100) as u16
}

impl Profile for XboxOne {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_BLUETOOTH,
			vendor: 0x045E,
			product: if self.elite { 0x0B22 } else { 0x0B20 },
			version: 0x0513,
			descriptor: if self.elite { ELITE_DESCRIPTOR } else { DESCRIPTOR },
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		let mut report = vec![
			0u8;
			if self.elite {
				ELITE_INPUT_REPORT_SIZE
			} else {
				INPUT_REPORT_SIZE
			}
		];
		report[0] = INPUT_REPORT;
		report[1..3].copy_from_slice(&axis_u16(state.left_stick.0, false).to_le_bytes());
		report[3..5].copy_from_slice(&axis_u16(state.left_stick.1, true).to_le_bytes());
		report[5..7].copy_from_slice(&axis_u16(state.right_stick.0, false).to_le_bytes());
		report[7..9].copy_from_slice(&axis_u16(state.right_stick.1, true).to_le_bytes());
		report[9..11].copy_from_slice(&trigger_u10(state.left_trigger).to_le_bytes());
		report[11..13].copy_from_slice(&trigger_u10(state.right_trigger).to_le_bytes());
		// The hat counts from 1 (up); 0 is released.
		report[13] = match state.hat() {
			8 => 0,
			hat => hat + 1,
		};
		for (flag, byte, bit) in [
			(buttons::A, 14, 0x01),
			(buttons::B, 14, 0x02),
			(buttons::X, 14, 0x08),
			(buttons::Y, 14, 0x10),
			(buttons::LEFT_SHOULDER, 14, 0x40),
			(buttons::RIGHT_SHOULDER, 14, 0x80),
			(buttons::BACK, 15, 0x04),
			(buttons::START, 15, 0x08),
			(buttons::HOME, 15, 0x10),
			(buttons::LEFT_STICK, 15, 0x20),
			(buttons::RIGHT_STICK, 15, 0x40),
			(buttons::MISC, 16, 0x01),
		] {
			if state.pressed(flag) {
				report[byte] |= bit;
			}
		}
		if self.elite {
			for (flag, bit) in ELITE_PADDLE_BITS {
				if state.pressed(flag) {
					report[ELITE_PADDLES] |= bit;
				}
			}
		}
		report
	}

	fn battery_report(&self, state: &PadState) -> Option<Vec<u8>> {
		// Wireless (0x04) with level 0 (about 10%) to 3 (full).
		let level = match state.battery_percent.min(100) {
			0..=25 => 0,
			26..=55 => 1,
			56..=85 => 2,
			_ => 3,
		};
		Some(vec![BATTERY_REPORT, 0x04 | level])
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		if report.len() < 9 || report[0] != RUMBLE_REPORT {
			tracing::trace!("Unhandled Xbox output report: {report:02x?}");
			return;
		}
		let enable = report[1] & 0x0F;
		let duration = report[6];
		let motor = |bit: u8, value: u8| {
			if duration == 0 || enable & bit == 0 {
				0
			} else {
				magnitude(value)
			}
		};
		reaction.feedback.push(Feedback::Rumble {
			low_frequency: motor(ENABLE_LOW_FREQUENCY, report[4]),
			high_frequency: motor(ENABLE_HIGH_FREQUENCY, report[5]),
		});
		let triggers = (
			motor(ENABLE_LEFT_TRIGGER, report[2]),
			motor(ENABLE_RIGHT_TRIGGER, report[3]),
		);
		if self.last_trigger_rumble != Some(triggers) {
			self.last_trigger_rumble = Some(triggers);
			reaction.feedback.push(Feedback::TriggerRumble {
				left: triggers.0,
				right: triggers.1,
			});
		}
	}

	fn period(&self) -> Option<Duration> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::super::BatteryState;
	use super::*;

	#[test]
	fn report_layout() {
		let mut pad = XboxOne::new(false);
		assert_eq!(
			pad.input_report(&PadState::default()),
			[
				0x01, 0x00, 0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x80, 0, 0, 0, 0, 0, 0, 0, 0
			]
		);
		let state = PadState {
			buttons: buttons::A
				| buttons::Y
				| buttons::RIGHT_SHOULDER
				| buttons::BACK
				| buttons::HOME
				| buttons::RIGHT_STICK
				| buttons::LEFT
				| buttons::MISC,
			left_trigger: 255,
			right_trigger: 128,
			left_stick: (32767, 32767),
			right_stick: (-32768, -32768),
			..Default::default()
		};
		assert_eq!(
			pad.input_report(&state),
			[
				0x01, 0xFF, 0xFF, 0x01, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x03, 0x02, 0x02, 0x07, 0x91, 0x54, 0x01
			]
		);
	}

	#[test]
	fn battery() {
		let pad = XboxOne::new(false);
		let state = PadState {
			battery_state: BatteryState::Discharging,
			battery_percent: 40,
			..Default::default()
		};
		assert_eq!(pad.battery_report(&state), Some(vec![0x04, 0x05]));
	}

	#[test]
	fn rumble() {
		let mut pad = XboxOne::new(false);
		// The kernel's force feedback: both main motors, 255 x 10 ms.
		let mut reaction = Reaction::default();
		pad.output_report(
			&[0x03, 0x03, 0, 0, 100, 50, 0xFF, 0, 0],
			&PadState::default(),
			&mut reaction,
		);
		assert_eq!(
			reaction.feedback,
			vec![
				Feedback::Rumble {
					low_frequency: 0xFFFF,
					high_frequency: 0x8000
				},
				Feedback::TriggerRumble { left: 0, right: 0 },
			]
		);

		// Trigger motors; the same trigger state is not sent again.
		let mut reaction = Reaction::default();
		pad.output_report(
			&[0x03, 0x0F, 25, 100, 0, 0, 0x10, 0, 0],
			&PadState::default(),
			&mut reaction,
		);
		assert_eq!(
			reaction.feedback[1],
			Feedback::TriggerRumble {
				left: 0x4000,
				right: 0xFFFF
			}
		);
		let mut reaction = Reaction::default();
		pad.output_report(
			&[0x03, 0x0F, 25, 100, 0, 0, 0x10, 0, 0],
			&PadState::default(),
			&mut reaction,
		);
		assert_eq!(reaction.feedback.len(), 1);
	}

	/// The Elite's report is 20 bytes, with the paddles in byte 19 and profile 0; the ordinary
	/// buttons are the Xbox pad's. A plain Xbox pad ignores the paddles.
	#[test]
	fn elite_paddles() {
		let mut elite = XboxOne::new(true);
		let mut plain = XboxOne::new(false);
		assert_eq!(elite.identity().product, 0x0B22);
		assert_eq!(plain.identity().product, 0x0B20);
		for pressed in 0u32..16 {
			let state = PadState {
				buttons: (pressed << 16) | buttons::A | buttons::MISC,
				..Default::default()
			};
			let report = elite.input_report(&state);
			assert_eq!(report.len(), 20);
			assert_eq!(report[17], 0, "profile 0: paddles unmapped");
			assert_eq!(report[19], pressed as u8);
			assert_eq!(
				&report[..17],
				&plain.input_report(&state)[..],
				"ordinary controls unchanged"
			);
			assert_eq!(elite.input_report(&PadState::default())[19], 0, "released");
		}
	}

	/// The Elite descriptor's fields add up to the 20-byte report (19 bytes after the report ID).
	#[test]
	fn elite_descriptor_matches_the_report() {
		let mut bits = 0usize;
		let (mut size, mut count, mut report_id) = (0usize, 0usize, 0u8);
		let mut i = 0;
		while i < ELITE_DESCRIPTOR.len() {
			let prefix = ELITE_DESCRIPTOR[i];
			let len = match prefix & 0x03 {
				3 => 4,
				n => usize::from(n),
			};
			let data = ELITE_DESCRIPTOR[i + 1..i + 1 + len]
				.iter()
				.rev()
				.fold(0usize, |value, byte| (value << 8) | usize::from(*byte));
			match prefix & 0xFC {
				0x74 => size = data,
				0x94 => count = data,
				0x84 => report_id = data as u8,
				0x80 if report_id == INPUT_REPORT => bits += size * count,
				_ => {},
			}
			i += 1 + len;
		}
		assert_eq!(bits, (ELITE_INPUT_REPORT_SIZE - 1) * 8);
	}
}
