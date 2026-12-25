//! 8BitDo's pads in their native (D-input) mode, the only one with independent extra buttons: the
//! Ultimate 2 Wireless, Ultimate 2C Wireless, Pro 2 and Pro 3.
//!
//! No kernel driver knows them. `hid-generic` makes a plain gamepad of them, whose extra buttons
//! are ordinary joystick buttons; SDL and Steam read the `hidraw` node with their 8BitDo driver,
//! which names the extra buttons and reads the motion sensors.
//!
//! The report layout is the one of SDL's `SDL_hidapi_8bitdo.c`. The descriptor of the Ultimate 2
//! Wireless is a real one's. The others are assembled from it and from SDL's layout: they are not
//! dumps of real pads.

use std::time::{Duration, Instant};

use super::{BatteryState, Feedback, GRAVITY, Identity, PadState, Profile, Reaction, buttons, scale_i16};

const VENDOR: u16 = 0x2DC8;

/// The state report of a pad on Bluetooth, and of the Ultimate 2 Wireless' receiver.
const STATE_REPORT: u8 = 0x01;
/// The state report of a Pro 2 or Pro 3 on USB, once SDL asked for [`ENHANCED_MODE_REPORT`].
const ENHANCED_STATE_REPORT: u8 = 0x04;
const RUMBLE_REPORT: u8 = 0x05;
/// SDL reads this feature report from a Pro 2 or Pro 3 to turn on sensors, battery and rumble.
const ENHANCED_MODE_REPORT: u8 = 0x06;

/// The size of a state report with sensors, report ID included. SDL takes a shorter one from an
/// Ultimate 2 Wireless for its first firmware, and then ignores its sensors, battery and rumble.
const STATE_SIZE: usize = 34;
/// The size of an Ultimate 2C Wireless' state report, which ends with the buttons.
const SHORT_STATE_SIZE: usize = 11;
const ENHANCED_MODE_SIZE: usize = 32;

/// Where [`ENHANCED_MODE_REPORT`] says that state reports carry a sensor clock, and how.
const SENSOR_CLOCK_OFFSET: usize = 13;
const SENSOR_CLOCK: u8 = 0xAA;

/// The hat's value when the D-pad is released.
const HAT_RELEASED: u8 = 0x0F;

/// Gyroscope units per degree per second (2000 degrees per second are the largest value), and
/// accelerometer units per m/s² (4096 per g).
const GYRO_SCALE: f32 = 32767.0 / 2000.0;
const ACCEL_SCALE: f32 = 4096.0 / GRAVITY;

// The three button bytes (8 to 10) of the state report, as one little-endian number. The first four
// are named by their labels on an Ultimate, whose A is the lower button.
const BUTTON_A: u32 = 0x00_0001;
const BUTTON_B: u32 = 0x00_0002;
const BUTTON_X: u32 = 0x00_0008;
const BUTTON_Y: u32 = 0x00_0010;
/// The right back button (PR), and L4 of the Ultimate 2C.
const BUTTON_3: u32 = 0x00_0004;
/// The left back button (PL), and R4 of the Ultimate 2C.
const BUTTON_6: u32 = 0x00_0020;
const BUTTON_L4: u32 = 0x01_0000;
const BUTTON_R4: u32 = 0x02_0000;

/// Moonlight's buttons and the pad's, for the ones every model has in the same place.
const COMMON_BUTTONS: &[(u32, u32)] = &[
	(buttons::LEFT_SHOULDER, 0x00_0040),
	(buttons::RIGHT_SHOULDER, 0x00_0080),
	(buttons::BACK, 0x00_0400),
	(buttons::START, 0x00_0800),
	(buttons::HOME, 0x00_1000),
	(buttons::LEFT_STICK, 0x00_2000),
	(buttons::RIGHT_STICK, 0x00_4000),
];

/// Moonlight names the face buttons by their place (A is the lower one).
const XBOX_FACE_BUTTONS: &[(u32, u32)] = &[
	(buttons::A, BUTTON_A),
	(buttons::B, BUTTON_B),
	(buttons::X, BUTTON_X),
	(buttons::Y, BUTTON_Y),
];
/// The Pro pads have Nintendo's labels, and their bits follow the labels: the lower button is B.
const NINTENDO_FACE_BUTTONS: &[(u32, u32)] = &[
	(buttons::A, BUTTON_B),
	(buttons::B, BUTTON_A),
	(buttons::X, BUTTON_Y),
	(buttons::Y, BUTTON_X),
];

// Moonlight's paddles and the pad's extra buttons, as SDL's mappings of these pads pair them: a
// client's SDL sends them that way, and the application's SDL undoes it.
const FOUR_EXTRA_BUTTONS: &[(u32, u32)] = &[
	(buttons::PADDLE1, BUTTON_R4),
	(buttons::PADDLE2, BUTTON_L4),
	(buttons::PADDLE3, BUTTON_3),
	(buttons::PADDLE4, BUTTON_6),
];
const PRO_2_BACK_BUTTONS: &[(u32, u32)] = &[(buttons::PADDLE1, BUTTON_3), (buttons::PADDLE2, BUTTON_6)];
const ULTIMATE_2C_EXTRA_BUTTONS: &[(u32, u32)] = &[(buttons::PADDLE1, BUTTON_6), (buttons::PADDLE2, BUTTON_3)];

/// A gamepad's report descriptor: the hat, sticks, triggers and 24 buttons that every model has in
/// input report `$state`, item by item as in the Ultimate 2 Wireless', then what the model adds.
macro_rules! descriptor {
	($state:expr; $($model:expr),* $(,)?) => {
		&[
			0x05, 0x01, // Usage Page (Generic Desktop)
			0x09, 0x05, // Usage (Game Pad)
			0xA1, 0x01, // Collection (Application)
			0x85, $state, //   Report ID
			0x05, 0x01, //   Usage Page (Generic Desktop)
			0x15, 0x00, //   Logical Minimum (0)
			0x25, 0x07, //   Logical Maximum (7)
			0x46, 0x3B, 0x01, //   Physical Maximum (315)
			0x95, 0x01, //   Report Count (1)
			0x75, 0x04, //   Report Size (4)
			0x65, 0x14, //   Unit (Degrees)
			0x09, 0x39, //   Usage (Hat switch)
			0x81, 0x42, //   Input (Data,Var,Abs,Null)
			0x75, 0x01, //   Report Size (1)
			0x95, 0x04, //   Report Count (4)
			0x81, 0x01, //   Input (Const)
			0x15, 0x00, //   Logical Minimum (0)
			0x26, 0xFF, 0x00, //   Logical Maximum (255)
			0x09, 0x30, //   Usage (X)
			0x09, 0x31, //   Usage (Y)
			0x09, 0x32, //   Usage (Z)
			0x09, 0x35, //   Usage (Rz)
			0x95, 0x04, //   Report Count (4)
			0x75, 0x08, //   Report Size (8)
			0x81, 0x02, //   Input (Data,Var,Abs)
			0x05, 0x02, //   Usage Page (Simulation Controls)
			0x15, 0x00, //   Logical Minimum (0)
			0x26, 0xFF, 0x00, //   Logical Maximum (255)
			0x09, 0xC4, //   Usage (Accelerator)
			0x09, 0xC5, //   Usage (Brake)
			0x95, 0x02, //   Report Count (2)
			0x75, 0x08, //   Report Size (8)
			0x81, 0x02, //   Input (Data,Var,Abs)
			0x05, 0x09, //   Usage Page (Button)
			0x19, 0x01, //   Usage Minimum (1)
			0x29, 0x18, //   Usage Maximum (24)
			0x15, 0x00, //   Logical Minimum (0)
			0x25, 0x01, //   Logical Maximum (1)
			0x75, 0x01, //   Report Size (1)
			0x95, 0x18, //   Report Count (24)
			0x81, 0x02, //   Input (Data,Var,Abs)
			$($model,)*
			0xC0, // End Collection
		]
	};
}

/// The descriptor of a real one's 2.4 GHz receiver in D-input mode, byte for byte.
const ULTIMATE_2_DESCRIPTOR: &[u8] = descriptor! {
	STATE_REPORT;
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x20, //   Usage (0x20): battery and sensors
	0x75, 0x08, //   Report Size (8)
	0x95, 0x17, //   Report Count (23)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x05, 0x0F, //   Usage Page (Physical Input Device)
	0x09, 0x70, //   Usage (Magnitude)
	0x85, RUMBLE_REPORT, //   Report ID (5)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x64, //   Logical Maximum (100)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x04, //   Report Count (4)
	0x91, 0x02, //   Output (Data,Var,Abs)
};

const PRO_DESCRIPTOR: &[u8] = descriptor! {
	ENHANCED_STATE_REPORT;
	0x06, 0x00, 0xFF, //   Usage Page (Vendor Defined 0xFF00)
	0x09, 0x20, //   Usage (0x20): battery and sensors
	0x75, 0x08, //   Report Size (8)
	0x95, 0x17, //   Report Count (23)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x85, ENHANCED_MODE_REPORT, //   Report ID (6)
	0x09, 0x21, //   Usage (0x21)
	0x95, 0x1F, //   Report Count (31)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0x05, 0x0F, //   Usage Page (Physical Input Device)
	0x09, 0x70, //   Usage (Magnitude)
	0x85, RUMBLE_REPORT, //   Report ID (5)
	0x15, 0x00, //   Logical Minimum (0)
	0x25, 0x64, //   Logical Maximum (100)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x04, //   Report Count (4)
	0x91, 0x02, //   Output (Data,Var,Abs)
};

const ULTIMATE_2C_DESCRIPTOR: &[u8] = descriptor! { STATE_REPORT; };

/// The 8BitDo pads that have extra buttons which SDL reads, on the client and in applications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Model {
	/// The Ultimate 2 Wireless, on its 2.4 GHz receiver.
	Ultimate2Wireless,
	/// The Ultimate 2C Wireless, on Bluetooth. It has no motion sensors, and no rumble there.
	Ultimate2CWireless,
	Pro2,
	Pro3,
}

impl Model {
	#[cfg(test)]
	pub(crate) const ALL: [Self; 4] = [
		Self::Ultimate2Wireless,
		Self::Ultimate2CWireless,
		Self::Pro2,
		Self::Pro3,
	];

	/// The model behind a USB or Bluetooth identity. In X-input or Switch mode the pads have other
	/// identities, and no extra buttons to pass on.
	pub(crate) fn from_usb(vendor: u16, product: u16) -> Option<Self> {
		if vendor != VENDOR {
			return None;
		}
		match product {
			0x6012 => Some(Self::Ultimate2Wireless),
			0x301B => Some(Self::Ultimate2CWireless),
			0x6003 | 0x6006 => Some(Self::Pro2),
			0x6009 => Some(Self::Pro3),
			_ => None,
		}
	}

	pub(super) fn label(self) -> &'static str {
		match self {
			Self::Ultimate2Wireless => "8BitDo Ultimate 2 Wireless",
			Self::Ultimate2CWireless => "8BitDo Ultimate 2C Wireless",
			Self::Pro2 => "8BitDo Pro 2",
			Self::Pro3 => "8BitDo Pro 3",
		}
	}

	pub(super) fn name(self) -> &'static str {
		match self {
			Self::Ultimate2Wireless => "Moonshine 8BitDo Ultimate 2 Wireless controller",
			Self::Ultimate2CWireless => "Moonshine 8BitDo Ultimate 2C Wireless controller",
			Self::Pro2 => "Moonshine 8BitDo Pro 2 controller",
			Self::Pro3 => "Moonshine 8BitDo Pro 3 controller",
		}
	}

	pub(super) fn has_motion(self) -> bool {
		self != Self::Ultimate2CWireless
	}

	/// Whether the face buttons have Nintendo's labels. SDL counts such pads to the Nintendo family.
	pub(crate) fn has_nintendo_labels(self) -> bool {
		matches!(self, Self::Pro2 | Self::Pro3)
	}

	fn extra_buttons(self) -> &'static [(u32, u32)] {
		match self {
			Self::Ultimate2Wireless | Self::Pro3 => FOUR_EXTRA_BUTTONS,
			Self::Ultimate2CWireless => ULTIMATE_2C_EXTRA_BUTTONS,
			Self::Pro2 => PRO_2_BACK_BUTTONS,
		}
	}
}

pub(super) struct EightBitDo {
	model: Model,
	/// The sensor clock starts when the pad does.
	start: Instant,
	last_rumble: Option<(u8, u8)>,
}

impl EightBitDo {
	pub fn new(model: Model) -> Self {
		Self {
			model,
			start: Instant::now(),
			last_rumble: None,
		}
	}
}

/// A stick axis (`-32768..=32768`) as `0..=255`. The middle is 127, which SDL reads as exactly 0;
/// [`super::axis_u8`]'s 128 would be a slight push.
fn axis(value: i32) -> u8 {
	let value = (value + 32768).clamp(0, 65535) as u32;
	(value * 255 / 65535) as u8
}

impl Profile for EightBitDo {
	fn identity(&self) -> Identity {
		let (bus, product, version, descriptor) = match self.model {
			Model::Ultimate2Wireless => (super::uhid::BUS_USB, 0x6012, 0x0001, ULTIMATE_2_DESCRIPTOR),
			Model::Ultimate2CWireless => (super::uhid::BUS_BLUETOOTH, 0x301B, 0x0001, ULTIMATE_2C_DESCRIPTOR),
			Model::Pro2 => (super::uhid::BUS_USB, 0x6006, 0x0111, PRO_DESCRIPTOR),
			Model::Pro3 => (super::uhid::BUS_USB, 0x6009, 0x0111, PRO_DESCRIPTOR),
		};
		Identity {
			bus,
			vendor: u32::from(VENDOR),
			product,
			version,
			descriptor,
		}
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		let mut report = vec![
			0u8;
			if self.model == Model::Ultimate2CWireless {
				SHORT_STATE_SIZE
			} else {
				STATE_SIZE
			}
		];
		report[0] = match self.model {
			Model::Pro2 | Model::Pro3 => ENHANCED_STATE_REPORT,
			Model::Ultimate2Wireless | Model::Ultimate2CWireless => STATE_REPORT,
		};
		report[1] = match state.hat() {
			8 => HAT_RELEASED,
			direction => direction,
		};
		report[2] = axis(i32::from(state.left_stick.0));
		report[3] = axis(-i32::from(state.left_stick.1));
		report[4] = axis(i32::from(state.right_stick.0));
		report[5] = axis(-i32::from(state.right_stick.1));
		report[6] = state.right_trigger;
		report[7] = state.left_trigger;

		let face_buttons = if self.model.has_nintendo_labels() {
			NINTENDO_FACE_BUTTONS
		} else {
			XBOX_FACE_BUTTONS
		};
		let pad_buttons = COMMON_BUTTONS
			.iter()
			.chain(face_buttons)
			.chain(self.model.extra_buttons())
			.filter(|(moonlight, _)| state.pressed(*moonlight))
			.fold(0, |bits, (_, pad)| bits | pad);
		report[8..11].copy_from_slice(&pad_buttons.to_le_bytes()[..3]);
		if self.model == Model::Ultimate2CWireless {
			return report;
		}

		let percent = state.battery_percent.min(100);
		report[14] = match state.battery_state {
			BatteryState::Discharging => percent,
			BatteryState::Charging => 0x80 | percent,
			BatteryState::Full => 100,
		};
		// The pad's X, Y and Z are SDL's -Z, -X and Y.
		let [ax, ay, az] = state.accel;
		let [gx, gy, gz] = state.gyro;
		let motion = [
			scale_i16(-az, ACCEL_SCALE),
			scale_i16(-ax, ACCEL_SCALE),
			scale_i16(ay, ACCEL_SCALE),
			scale_i16(-gz, GYRO_SCALE),
			scale_i16(-gx, GYRO_SCALE),
			scale_i16(gy, GYRO_SCALE),
		];
		for (index, value) in motion.into_iter().enumerate() {
			report[15 + 2 * index..][..2].copy_from_slice(&value.to_le_bytes());
		}
		if self.model != Model::Ultimate2Wireless {
			let clock = self.start.elapsed().as_micros() as u32;
			report[27..31].copy_from_slice(&clock.to_le_bytes());
		}
		report
	}

	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		if number != ENHANCED_MODE_REPORT || !matches!(self.model, Model::Pro2 | Model::Pro3) {
			return None;
		}
		let mut report = vec![0u8; ENHANCED_MODE_SIZE];
		report[0] = ENHANCED_MODE_REPORT;
		// The address stays 0: SDL then keeps the device's `uniq` as the serial.
		report[SENSOR_CLOCK_OFFSET] = SENSOR_CLOCK;
		Some(report)
	}

	fn output_report(&mut self, report: &[u8], _state: &PadState, reaction: &mut Reaction) {
		if self.model == Model::Ultimate2CWireless {
			return;
		}
		// The motors, then the trigger motors that these models lack.
		let &[RUMBLE_REPORT, low, high, ..] = report else {
			return;
		};
		if self.last_rumble != Some((low, high)) {
			self.last_rumble = Some((low, high));
			reaction.feedback.push(Feedback::Rumble {
				low_frequency: u16::from(low) * 0x101,
				high_frequency: u16::from(high) * 0x101,
			});
		}
	}

	fn period(&self) -> Option<Duration> {
		Some(match self.model {
			Model::Ultimate2Wireless => Duration::from_millis(1),
			_ => Duration::from_millis(10),
		})
	}

	/// The Ultimate 2 Wireless' reports have no sensor clock: SDL counts each one on USB as a
	/// millisecond of motion, as the real receiver sends 1000 a second. More or fewer of them would
	/// make the gyroscope turn too far or not far enough.
	fn fixed_rate(&self) -> bool {
		self.model == Model::Ultimate2Wireless
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn report(model: Model, state: &PadState) -> Vec<u8> {
		EightBitDo::new(model).input_report(state)
	}

	fn pressed(model: Model, buttons: u32) -> [u8; 3] {
		let state = PadState {
			buttons,
			..Default::default()
		};
		report(model, &state)[8..11].try_into().unwrap()
	}

	fn i16_at(report: &[u8], offset: usize) -> i16 {
		i16::from_le_bytes([report[offset], report[offset + 1]])
	}

	/// The size of each report that a descriptor declares: (main item tag, report ID, bytes with
	/// the ID). Enough of a parser for the short items above.
	fn declared_reports(descriptor: &[u8]) -> Vec<(u8, u8, usize)> {
		let (mut size, mut count, mut id) = (0usize, 0usize, 0u8);
		let mut bits: Vec<(u8, u8, usize)> = Vec::new();
		let mut depth = 0;
		let mut rest = descriptor;
		while let [prefix, tail @ ..] = rest {
			let length = [0, 1, 2, 4][usize::from(prefix & 3)];
			let (data, after) = tail.split_at(length);
			rest = after;
			match prefix & 0xFC {
				0x74 => size = usize::from(data[0]),
				0x94 => count = usize::from(data[0]),
				0x84 => id = data[0],
				0xA0 => depth += 1,
				0xC0 => depth -= 1,
				tag @ (0x80 | 0x90 | 0xB0) => match bits.iter_mut().find(|r| (r.0, r.1) == (tag, id)) {
					Some(known) => known.2 += size * count,
					None => bits.push((tag, id, size * count)),
				},
				_ => {},
			}
		}
		assert_eq!(depth, 0, "every collection ends");
		bits.into_iter()
			.map(|(tag, id, bits)| {
				assert_eq!(bits % 8, 0, "report {id} ends on a byte");
				(tag, id, bits / 8 + 1)
			})
			.collect()
	}

	/// hid-generic drops input reports shorter than declared, and cuts longer ones.
	#[test]
	fn reports_have_the_size_that_the_descriptor_declares() {
		const INPUT: u8 = 0x80;
		const OUTPUT: u8 = 0x90;
		const FEATURE: u8 = 0xB0;
		for model in Model::ALL {
			let mut pad = EightBitDo::new(model);
			let declared = declared_reports(pad.identity().descriptor);
			let input = pad.input_report(&PadState::default());
			let mut expected = vec![(INPUT, input[0], input.len())];
			if let Some(feature) = pad.feature_report(ENHANCED_MODE_REPORT) {
				expected.push((FEATURE, feature[0], feature.len()));
			}
			if model != Model::Ultimate2CWireless {
				expected.push((OUTPUT, RUMBLE_REPORT, 5));
			}
			assert_eq!(declared, expected, "{model:?}");
		}
	}

	/// `/sys/class/hidraw/hidrawN/device/report_descriptor` of a real receiver (`2dc8:6012`,
	/// `bcdDevice` 0001).
	#[test]
	fn the_ultimate_2_descriptor_is_the_real_one() {
		#[rustfmt::skip]
		const DUMP: [u8; 113] = [
			0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x85, 0x01, 0x05, 0x01, 0x15, 0x00, 0x25, 0x07, 0x46, 0x3B,
			0x01, 0x95, 0x01, 0x75, 0x04, 0x65, 0x14, 0x09, 0x39, 0x81, 0x42, 0x75, 0x01, 0x95, 0x04, 0x81,
			0x01, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35, 0x95, 0x04,
			0x75, 0x08, 0x81, 0x02, 0x05, 0x02, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x09, 0xC4, 0x09, 0xC5, 0x95,
			0x02, 0x75, 0x08, 0x81, 0x02, 0x05, 0x09, 0x19, 0x01, 0x29, 0x18, 0x15, 0x00, 0x25, 0x01, 0x75,
			0x01, 0x95, 0x18, 0x81, 0x02, 0x06, 0x00, 0xFF, 0x09, 0x20, 0x75, 0x08, 0x95, 0x17, 0x81, 0x02,
			0x05, 0x0F, 0x09, 0x70, 0x85, 0x05, 0x15, 0x00, 0x25, 0x64, 0x75, 0x08, 0x95, 0x04, 0x91, 0x02,
			0xC0,
		];
		assert_eq!(ULTIMATE_2_DESCRIPTOR, DUMP);
	}

	#[test]
	fn identities() {
		for (model, bus, product) in [
			(Model::Ultimate2Wireless, 0x03, 0x6012),
			(Model::Ultimate2CWireless, 0x05, 0x301B),
			(Model::Pro2, 0x03, 0x6006),
			(Model::Pro3, 0x03, 0x6009),
		] {
			let identity = EightBitDo::new(model).identity();
			assert_eq!(
				(identity.bus, identity.vendor, identity.product),
				(bus, 0x2DC8, product),
				"{model:?}"
			);
			// The virtual pad is the model it stands for.
			assert_eq!(Model::from_usb(VENDOR, product as u16), Some(model));
		}
		assert_eq!(Model::from_usb(VENDOR, 0x6003), Some(Model::Pro2));
		// X-input mode, another vendor.
		assert_eq!(Model::from_usb(VENDOR, 0x310B), None);
		assert_eq!(Model::from_usb(0x057E, 0x6012), None);
	}

	#[test]
	fn a_pad_at_rest() {
		for model in Model::ALL {
			let report = report(model, &PadState::default());
			assert_eq!(
				&report[1..11],
				&[0x0F, 0x7F, 0x7F, 0x7F, 0x7F, 0, 0, 0, 0, 0],
				"{model:?}"
			);
		}
	}

	#[test]
	fn sticks_triggers_and_hat() {
		let state = PadState {
			buttons: buttons::DOWN | buttons::LEFT,
			left_stick: (-32768, 32767),
			right_stick: (32767, -32768),
			left_trigger: 0x12,
			right_trigger: 0xFE,
			..Default::default()
		};
		// Y points down in the report; the right trigger comes first.
		assert_eq!(
			&report(Model::Ultimate2Wireless, &state)[..8],
			&[0x01, 5, 0, 0, 255, 255, 0xFE, 0x12]
		);
		assert_eq!(report(Model::Pro3, &state)[0], 0x04);
	}

	#[test]
	fn buttons_on_every_model() {
		for model in Model::ALL {
			for (moonlight, expected) in [
				(buttons::LEFT_SHOULDER, [0x40, 0, 0]),
				(buttons::RIGHT_SHOULDER, [0x80, 0, 0]),
				(buttons::BACK, [0, 0x04, 0]),
				(buttons::START, [0, 0x08, 0]),
				(buttons::HOME, [0, 0x10, 0]),
				(buttons::LEFT_STICK, [0, 0x20, 0]),
				(buttons::RIGHT_STICK, [0, 0x40, 0]),
				(buttons::MISC | buttons::TOUCHPAD, [0; 3]),
			] {
				assert_eq!(pressed(model, moonlight), expected, "{model:?} {moonlight:#x}");
			}
		}
	}

	/// The lower button stays the lower button, whatever its label.
	#[test]
	fn face_buttons_follow_the_labels() {
		let face = [buttons::A, buttons::B, buttons::X, buttons::Y];
		for model in [Model::Ultimate2Wireless, Model::Ultimate2CWireless] {
			assert_eq!(
				face.map(|b| pressed(model, b)[0]),
				[0x01, 0x02, 0x08, 0x10],
				"{model:?}"
			);
		}
		for model in [Model::Pro2, Model::Pro3] {
			assert_eq!(
				face.map(|b| pressed(model, b)[0]),
				[0x02, 0x01, 0x10, 0x08],
				"{model:?}"
			);
		}
	}

	#[test]
	fn extra_buttons_are_independent() {
		let paddles = [buttons::PADDLE1, buttons::PADDLE2, buttons::PADDLE3, buttons::PADDLE4];
		for (model, expected) in [
			// R4, L4, PR, PL.
			(
				Model::Ultimate2Wireless,
				[[0, 0, 0x02], [0, 0, 0x01], [0x04, 0, 0], [0x20, 0, 0]],
			),
			(Model::Pro3, [[0, 0, 0x02], [0, 0, 0x01], [0x04, 0, 0], [0x20, 0, 0]]),
			// PR, PL.
			(Model::Pro2, [[0x04, 0, 0], [0x20, 0, 0], [0; 3], [0; 3]]),
			// R4, L4.
			(Model::Ultimate2CWireless, [[0x20, 0, 0], [0x04, 0, 0], [0; 3], [0; 3]]),
		] {
			assert_eq!(paddles.map(|b| pressed(model, b)), expected, "{model:?}");
		}
	}

	#[test]
	fn motion() {
		for model in [Model::Ultimate2Wireless, Model::Pro2, Model::Pro3] {
			let state = PadState {
				accel: [GRAVITY, 2.0 * GRAVITY, -GRAVITY],
				gyro: [800.0, -2000.0, 500.0],
				..Default::default()
			};
			let report = report(model, &state);
			let values: Vec<i16> = (0..6).map(|i| i16_at(&report, 15 + 2 * i)).collect();
			assert_eq!(values, [4096, -4096, 8192, -8192, -13107, -32767], "{model:?}");
		}
	}

	#[test]
	fn battery() {
		for (battery_state, battery_percent, expected) in [
			(BatteryState::Discharging, 42, 42),
			(BatteryState::Charging, 42, 0x80 | 42),
			(BatteryState::Full, 97, 100),
			(BatteryState::Discharging, 255, 100),
		] {
			let state = PadState {
				battery_state,
				battery_percent,
				..Default::default()
			};
			assert_eq!(report(Model::Ultimate2Wireless, &state)[14], expected);
		}
	}

	/// Only the Pro pads answer SDL's request, and only their reports carry the clock it promises.
	#[test]
	fn the_sensor_clock_is_announced() {
		for model in Model::ALL {
			let mut pad = EightBitDo::new(model);
			let clock = |pad: &mut EightBitDo| {
				let report = pad.input_report(&PadState::default());
				report.get(27..31).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
			};
			let first = clock(&mut pad);
			std::thread::sleep(Duration::from_millis(2));
			let second = clock(&mut pad);
			match pad.feature_report(ENHANCED_MODE_REPORT) {
				Some(answer) => {
					assert!(model.has_nintendo_labels());
					assert_eq!((answer[0], answer[13]), (0x06, 0xAA));
					assert!(second.unwrap() - first.unwrap() >= 2000, "microseconds");
				},
				None => assert_eq!(first.unwrap_or(0), second.unwrap_or(0)),
			}
			assert_eq!(pad.feature_report(0x30), None);
		}
	}

	#[test]
	fn rumble() {
		let state = PadState::default();
		for model in Model::ALL {
			let mut pad = EightBitDo::new(model);
			let mut reaction = Reaction::default();
			// The same strengths again are not sent twice; other and cut-off reports are ignored.
			for report in [
				&[0x05, 0x80, 0xFF, 0, 0][..],
				&[0x05, 0x80, 0xFF, 0, 0],
				&[0x81, 1, 2],
				&[0x05, 1],
			] {
				pad.output_report(report, &state, &mut reaction);
			}
			if model == Model::Ultimate2CWireless {
				assert!(reaction.feedback.is_empty());
				continue;
			}
			pad.output_report(&[0x05, 0, 0, 0, 0], &state, &mut reaction);
			assert_eq!(
				reaction.feedback,
				[
					Feedback::Rumble {
						low_frequency: 0x8080,
						high_frequency: 0xFFFF
					},
					Feedback::Rumble {
						low_frequency: 0,
						high_frequency: 0
					}
				],
				"{model:?}"
			);
		}
	}
}
