//! The native Valve USB controller interface: the classic (2015) Steam Controller, wired
//! (28de:1102, state message 1), and the Steam Deck's built-in controller (28de:1205, state
//! message 9). Report layouts follow Linux `hid-steam` and SDL's Valve HIDAPI drivers.
//!
//! Both send unnumbered 64-byte input reports. Steam, SDL and `hid-steam` send commands as
//! unnumbered feature reports (a command byte, a length, the arguments) and read the answer with
//! a feature report read; simple rumble is command 0xEB.
//!
//! The classic pad multiplexes its left stick and left trackpad over two reports. Moonlight only
//! has the normalized D-pad, so the second report carries the D-pad as left pad positions; no
//! physical left pad contacts are invented. The classic pad gets no touch at all: Moonlight's
//! right pad axes are its right stick.

use std::time::Duration;

use super::{Feedback, GRAVITY, Identity, PadState, Profile, Reaction, TouchPoint, buttons, uhid};

/// A vendor application collection with unnumbered 64-byte input and feature reports.
/// `hid-steam` recognizes the controller interface by its feature report.
const DESCRIPTOR: &[u8] = &[
	0x06, 0x00, 0xFF, // Usage Page (Vendor Defined 0xFF00)
	0x09, 0x01, // Usage (0x01)
	0xA1, 0x01, // Collection (Application)
	0x15, 0x00, //   Logical Minimum (0)
	0x26, 0xFF, 0x00, //   Logical Maximum (255)
	0x75, 0x08, //   Report Size (8)
	0x95, 0x40, //   Report Count (64)
	0x09, 0x01, //   Usage (0x01)
	0x81, 0x02, //   Input (Data,Var,Abs)
	0x09, 0x01, //   Usage (0x01)
	0xB1, 0x02, //   Feature (Data,Var,Abs)
	0xC0, // End Collection
];

const REPORT_SIZE: usize = 64;
/// The feature reply: report ID 0, then the 64-byte answer.
const FEATURE_REPLY_SIZE: usize = 65;

// Commands.
const CLEAR_MAPPINGS: u8 = 0x81;
const GET_MAPPINGS: u8 = 0x82;
const GET_ATTRIBUTES: u8 = 0x83;
const DISABLE_LIZARD_MODE: u8 = 0x85;
const SET_SETTINGS: u8 = 0x87;
const LOAD_DEFAULT_SETTINGS: u8 = 0x8E;
const GET_SETTINGS: u8 = 0x89;
const RESET_SETTINGS: u8 = 0x88;
const GET_STRING_ATTRIBUTE: u8 = 0xAE;
const TRIGGER_RUMBLE: u8 = 0xEB;

// Attributes in the attributes answer.
const ATTRIBUTE_PRODUCT_ID: u8 = 1;
const ATTRIBUTE_CONNECTION_INTERVAL_US: u8 = 11;

/// Gyroscope units per degree per second, and accelerometer units per m/s² (2000 °/s and 2 g
/// over 32768).
const GYRO_SCALE: f32 = 32768.0 / 2000.0;
const ACCEL_SCALE: f32 = 32768.0 / (2.0 * GRAVITY);

/// Moonlight's buttons and their bits (byte, bit) in both pads' reports.
const COMMON_BUTTONS: [(u32, usize, u8); 14] = [
	(buttons::A, 8, 7),
	(buttons::B, 8, 5),
	(buttons::X, 8, 6),
	(buttons::Y, 8, 4),
	(buttons::LEFT_SHOULDER, 8, 3),
	(buttons::RIGHT_SHOULDER, 8, 2),
	(buttons::UP, 9, 0),
	(buttons::DOWN, 9, 3),
	(buttons::LEFT, 9, 2),
	(buttons::RIGHT, 9, 1),
	(buttons::BACK, 9, 4),
	(buttons::HOME, 9, 5),
	(buttons::START, 9, 6),
	(buttons::LEFT_STICK, 10, 6),
];

/// The Deck's other buttons: right stick click, the four back buttons (R4, L4, R5, L5), the
/// Quick Access button and the right pad's click.
const DECK_BUTTONS: [(u32, usize, u8); 7] = [
	(buttons::RIGHT_STICK, 11, 2),
	(buttons::PADDLE1, 13, 2),
	(buttons::PADDLE2, 13, 1),
	(buttons::PADDLE3, 10, 0),
	(buttons::PADDLE4, 9, 7),
	(buttons::MISC, 14, 2),
	(buttons::TOUCHPAD, 10, 2),
];

/// The classic pad's other buttons: the right and left grips and the right pad's click (which
/// Moonlight sends as the right stick).
const CLASSIC_BUTTONS: [(u32, usize, u8); 3] = [
	(buttons::PADDLE1, 10, 0),
	(buttons::PADDLE2, 9, 7),
	(buttons::RIGHT_STICK, 10, 2),
];

/// The classic pad's left pad position for a D-pad direction.
const CLASSIC_DPAD_POSITION: i16 = 24000;

pub(super) struct SteamNative {
	deck: bool,
	index: u8,
	sequence: u32,
	/// The answer that the next feature report read gets.
	reply: [u8; FEATURE_REPLY_SIZE],
	/// What Steam stored with the settings command, which it reads back.
	settings: [u16; 256],
}

impl SteamNative {
	/// `mac[4]` is the pad's index, which keeps its serial (Steam's saved settings) per slot.
	pub fn new(mac: [u8; 6], deck: bool) -> Self {
		Self {
			deck,
			index: mac[4],
			sequence: 0,
			reply: [0; FEATURE_REPLY_SIZE],
			settings: [0; 256],
		}
	}

	fn product(&self) -> u16 {
		if self.deck { 0x1205 } else { 0x1102 }
	}

	/// The native report interval: SDL's Deck driver times its sensors by 4 ms; classic readers
	/// get the interval from the attributes answer.
	fn report_period(&self) -> Duration {
		Duration::from_millis(if self.deck { 4 } else { 10 })
	}

	fn serial(&self) -> String {
		format!("PYROVALVE{:02X}", self.index)
	}

	/// The report for `state`, with the next sequence number. `pad_frame` (classic only) makes the
	/// frame that carries the D-pad as left pad positions.
	fn report(&mut self, state: &PadState, pad_frame: bool) -> Vec<u8> {
		let mut report = vec![0u8; REPORT_SIZE];
		let deck = self.deck;
		report[..4].copy_from_slice(&[1, 0, if deck { 9 } else { 1 }, if deck { 64 } else { 60 }]);
		self.sequence = self.sequence.wrapping_add(1);
		report[4..8].copy_from_slice(&self.sequence.to_le_bytes());
		let put = |report: &mut [u8], offset: usize, value: i16| {
			report[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
		};

		let extra: &[(u32, usize, u8)] = if deck { &DECK_BUTTONS } else { &CLASSIC_BUTTONS };
		for &(flag, byte, bit) in COMMON_BUTTONS.iter().chain(extra) {
			if state.pressed(flag) {
				report[byte] |= 1 << bit;
			}
		}
		// The triggers' full-press bits.
		report[8] |= u8::from(state.right_trigger == u8::MAX) | (u8::from(state.left_trigger == u8::MAX) << 1);

		if deck {
			let trigger = |value: u8| (u32::from(value) * 32767 / 255) as i16;
			put(&mut report, 44, trigger(state.left_trigger));
			put(&mut report, 46, trigger(state.right_trigger));
			put(&mut report, 48, state.left_stick.0);
			put(&mut report, 50, state.left_stick.1);
			put(&mut report, 52, state.right_stick.0);
			put(&mut report, 54, state.right_stick.1);
			// Touch point 1 is the left pad, point 0 the right one (as on the 2026 model).
			for (pad, point) in [(0, state.touch[1]), (1, state.touch[0])] {
				write_contact(&mut report, pad, &point);
			}
		} else {
			// SDL normalizes the classic raw trigger by its 26000/129 endpoint.
			let raw = |trigger: u8| ((u32::from(trigger) * 26000 + (255 * 129 / 2)) / (255 * 129)) as u8;
			report[11] = raw(state.left_trigger);
			report[12] = raw(state.right_trigger);
			put(&mut report, 20, state.right_stick.0);
			put(&mut report, 22, state.right_stick.1);
			let dpad = state.buttons & (buttons::UP | buttons::DOWN | buttons::LEFT | buttons::RIGHT);
			if pad_frame {
				// Left pad data, with the stick still held (0x08 | 0x80).
				report[10] |= 0x88;
				let axis = |positive: u32, negative: u32| {
					if dpad & positive != 0 {
						CLASSIC_DPAD_POSITION
					} else if dpad & negative != 0 {
						-CLASSIC_DPAD_POSITION
					} else {
						0
					}
				};
				put(&mut report, 16, axis(buttons::RIGHT, buttons::LEFT));
				put(&mut report, 18, axis(buttons::UP, buttons::DOWN));
			} else {
				if dpad != 0 {
					report[10] |= 0x80;
				}
				put(&mut report, 16, state.left_stick.0);
				put(&mut report, 18, state.left_stick.1);
			}
		}

		// Motion: X, -Z and Y of SDL's axes (the classic gyro uses +Z).
		let (accel_at, gyro_at) = if deck { (24, 30) } else { (28, 34) };
		let [ax, ay, az] = state.accel;
		let [gx, gy, gz] = state.gyro;
		let gyro_z = if deck { -gz } else { gz };
		for (offset, values, scale) in [
			(accel_at, [ax, -az, ay], ACCEL_SCALE),
			(gyro_at, [gx, gyro_z, gy], GYRO_SCALE),
		] {
			for (i, value) in values.into_iter().enumerate() {
				put(&mut report, offset + 2 * i, super::scale_i16(value, scale));
			}
		}
		report
	}

	/// Run a command; an `Err` is the errno for the driver. Returns simple rumble, if any.
	fn command(&mut self, data: &[u8]) -> Result<Option<(u16, u16)>, u16> {
		const EINVAL: u16 = 22;
		const EOPNOTSUPP: u16 = 95;
		// hidraw and hid-steam send report ID 0 first.
		let data = if data.first() == Some(&0) { &data[1..] } else { data };
		let (&command, rest) = data.split_first().ok_or(EINVAL)?;
		let size = usize::from(rest.first().copied().unwrap_or(0));
		if size > rest.len().saturating_sub(1) {
			return Err(EINVAL);
		}
		let args = rest.get(1..1 + size).unwrap_or(&[]);
		self.reply.fill(0);
		self.reply[1] = command;
		match command {
			GET_ATTRIBUTES => {
				// The attributes of this virtual model; no invented hardware calibration.
				self.reply[2] = 10;
				self.reply[3] = ATTRIBUTE_PRODUCT_ID;
				let product = u32::from(self.product());
				self.reply[4..8].copy_from_slice(&product.to_le_bytes());
				self.reply[8] = ATTRIBUTE_CONNECTION_INTERVAL_US;
				let interval = self.report_period().as_micros() as u32;
				self.reply[9..13].copy_from_slice(&interval.to_le_bytes());
			},
			GET_STRING_ATTRIBUTE if args.first() == Some(&1) => {
				let serial = self.serial();
				self.reply[2] = 1 + serial.len() as u8;
				self.reply[3] = 1;
				self.reply[4..4 + serial.len()].copy_from_slice(serial.as_bytes());
			},
			SET_SETTINGS if args.len().is_multiple_of(3) => {
				for &[number, low, high] in args.as_chunks::<3>().0 {
					self.settings[usize::from(number)] = u16::from_le_bytes([low, high]);
				}
			},
			GET_SETTINGS if args.len().is_multiple_of(3) && args.len() <= 60 => {
				self.reply[2] = size as u8;
				for (i, &[number, ..]) in args.as_chunks::<3>().0.iter().enumerate() {
					self.reply[3 + i * 3] = number;
					self.reply[4 + i * 3..6 + i * 3].copy_from_slice(&self.settings[usize::from(number)].to_le_bytes());
				}
			},
			// No keyboard or mouse interfaces, and no lizard mode to toggle.
			CLEAR_MAPPINGS | GET_MAPPINGS | DISABLE_LIZARD_MODE => {},
			RESET_SETTINGS | LOAD_DEFAULT_SETTINGS => self.settings.fill(0),
			TRIGGER_RUMBLE if args.len() >= 7 => {
				return Ok(Some((
					u16::from_le_bytes([args[3], args[4]]),
					u16::from_le_bytes([args[5], args[6]]),
				)));
			},
			// Moonlight's motor amplitudes cannot carry pulse waveforms, and the pad has no real
			// calibration or firmware: refuse such commands rather than acknowledge them.
			_ => return Err(EOPNOTSUPP),
		}
		Ok(None)
	}
}

/// Write a Deck pad's contact: position at 16 (left) or 20 (right), pressure at 56 or 58, and its
/// touch bit.
fn write_contact(report: &mut [u8], pad: usize, point: &TouchPoint) {
	if !point.active {
		return;
	}
	report[10] |= 1 << (3 + pad);
	let x = ((point.x - 0.5) * 65536.0).clamp(-32768.0, 32767.0) as i16;
	let y = ((0.5 - point.y) * 65536.0).clamp(-32768.0, 32767.0) as i16;
	let pressure = (point.pressure.clamp(0.0, 1.0) * 32767.0) as i16;
	report[16 + pad * 4..18 + pad * 4].copy_from_slice(&x.to_le_bytes());
	report[18 + pad * 4..20 + pad * 4].copy_from_slice(&y.to_le_bytes());
	report[56 + pad * 2..58 + pad * 2].copy_from_slice(&pressure.to_le_bytes());
}

impl Profile for SteamNative {
	fn identity(&self) -> Identity {
		Identity {
			bus: uhid::BUS_USB,
			vendor: 0x28DE,
			product: u32::from(self.product()),
			version: 0x0111,
			descriptor: DESCRIPTOR,
		}
	}

	fn uniq(&self) -> Option<String> {
		Some(self.serial())
	}

	fn input_report(&mut self, state: &PadState) -> Vec<u8> {
		self.report(state, false)
	}

	fn extra_input_report(&mut self, state: &PadState) -> Option<Vec<u8>> {
		let dpad = buttons::UP | buttons::DOWN | buttons::LEFT | buttons::RIGHT;
		(!self.deck && state.buttons & dpad != 0).then(|| self.report(state, true))
	}

	fn battery_report(&self, state: &PadState) -> Option<Vec<u8>> {
		// The Deck reports no battery in its controller interface. The classic pad has a battery
		// status message.
		if self.deck {
			return None;
		}
		let mut report = vec![0u8; REPORT_SIZE];
		report[..4].copy_from_slice(&[1, 0, 4, 11]);
		report[14] = state.battery_percent.min(100);
		Some(report)
	}

	fn feature_report(&mut self, number: u8) -> Option<Vec<u8>> {
		(number == 0).then(|| self.reply.to_vec())
	}

	fn output_report(&mut self, _report: &[u8], _state: &PadState, _reaction: &mut Reaction) {
		// Commands come as feature reports (see `set_report`); there are no output reports.
	}

	fn set_report(&mut self, number: u8, data: Vec<u8>, _state: &PadState, reaction: &mut Reaction) -> Result<(), u16> {
		if number != 0 {
			return Err(22);
		}
		if let Some((low_frequency, high_frequency)) = self.command(&data)? {
			reaction.feedback.push(Feedback::Rumble {
				low_frequency,
				high_frequency,
			});
		}
		Ok(())
	}

	fn period(&self) -> Option<Duration> {
		// Native readers expect a live stream, unchanged state included.
		Some(self.report_period())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn pad(deck: bool) -> SteamNative {
		SteamNative::new([0x00, 0x11, 0x22, 0x33, 0x0F, 0x00], deck)
	}

	fn i16_at(bytes: &[u8], offset: usize) -> i16 {
		i16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
	}

	#[test]
	fn identity_and_header() {
		for deck in [false, true] {
			let mut pad = pad(deck);
			let identity = pad.identity();
			assert_eq!((identity.bus, identity.vendor), (uhid::BUS_USB, 0x28DE));
			assert_eq!(identity.product, if deck { 0x1205 } else { 0x1102 });
			assert_eq!(pad.uniq().as_deref(), Some("PYROVALVE0F"));
			let report = pad.input_report(&PadState::default());
			assert_eq!(report.len(), 64);
			assert_eq!(&report[..4], if deck { &[1, 0, 9, 64] } else { &[1, 0, 1, 60] });
			let next = pad.input_report(&PadState::default());
			assert_ne!(report[4..8], next[4..8], "sequence advances");
		}
	}

	#[test]
	fn paddles_leave_the_other_buttons_alone() {
		for deck in [false, true] {
			for pressed in 0u32..16 {
				let mut pad = pad(deck);
				let state = PadState {
					buttons: (pressed << 16) | buttons::A,
					..Default::default()
				};
				let report = pad.input_report(&state);
				assert_eq!(report[8], 0x80, "A only");
				let bit = |n: u32| u8::from(pressed & n != 0);
				if deck {
					assert_eq!(report[9] & 0x80, bit(8) * 0x80);
					assert_eq!(report[10] & 1, bit(4));
					assert_eq!(report[13], (bit(1) * 4) | (bit(2) * 2));
				} else {
					assert_eq!(report[9] & 0x80, bit(2) * 0x80);
					assert_eq!(report[10] & 1, bit(1));
					assert_eq!(report[13], 0);
				}
				let released = pad.input_report(&PadState::default());
				assert_eq!(&released[8..16], &[0; 8]);
			}
		}
	}

	#[test]
	fn axes_and_classic_dpad_frames() {
		let state = PadState {
			buttons: buttons::A | buttons::UP | (0xF << 16),
			left_trigger: 64,
			right_trigger: 128,
			left_stick: (-12345, 23456),
			right_stick: (4567, -7654),
			..Default::default()
		};
		let mut deck = pad(true);
		let report = deck.input_report(&state);
		assert_eq!(i16_at(&report, 48), -12345);
		assert_eq!(i16_at(&report, 54), -7654);
		assert_eq!(i16_at(&report, 44), (64 * 32767 / 255) as i16);
		assert_eq!(deck.extra_input_report(&state), None);

		let mut classic = pad(false);
		let stick = classic.input_report(&state);
		let dpad = classic.extra_input_report(&state).unwrap();
		assert_eq!((stick[11], stick[12]), (51, 101));
		assert_eq!(i16_at(&stick, 16), -12345);
		assert_eq!(i16_at(&dpad, 18), CLASSIC_DPAD_POSITION);
		assert_eq!(stick[10] & 0x88, 0x80);
		assert_eq!(dpad[10] & 0x88, 0x88);
		assert_ne!(stick[4..8], dpad[4..8]);
		assert_eq!(classic.extra_input_report(&PadState::default()), None);

		let mut neutral = state.clone();
		neutral.neutralize();
		for deck in [false, true] {
			let mut pad = pad(deck);
			let report = pad.input_report(&neutral);
			let accel = if deck { 24 } else { 28 };
			assert_eq!(&report[8..accel], &vec![0; accel - 8][..]);
			assert_eq!(&report[accel + 6..], &vec![0; 64 - accel - 6][..]);
		}
	}

	#[test]
	fn deck_contacts() {
		let mut pad = pad(true);
		let point = |x, y, pressure| TouchPoint {
			id: 1,
			active: true,
			x,
			y,
			pressure,
		};
		let mut state = PadState::default();
		state.touch[1] = point(0.25, 0.75, 0.1);
		state.touch[0] = point(1.0, 0.0, 1.0);
		let report = pad.input_report(&state);
		assert_eq!(report[10] & 0x18, 0x18);
		assert_eq!((i16_at(&report, 16), i16_at(&report, 18)), (-16384, -16384));
		assert_eq!((i16_at(&report, 20), i16_at(&report, 22)), (32767, 32767));
		assert_eq!(i16_at(&report, 56), 3276);
		assert_eq!(i16_at(&report, 58), 32767);
		state.touch[1].active = false;
		let report = pad.input_report(&state);
		assert_eq!(report[10] & 0x18, 0x10);
		assert_eq!(i16_at(&report, 56), 0);
		// No contacts on the classic pad.
		let mut classic = SteamNative::new([0; 6], false);
		state.touch[1].active = true;
		let report = classic.input_report(&state);
		assert_eq!(report[10] & 0x18, 0);
	}

	#[test]
	fn motion_in_native_axes_and_units() {
		for deck in [false, true] {
			let mut pad = pad(deck);
			let state = PadState {
				gyro: [1000.0, 500.0, -250.0],
				accel: [0.0, GRAVITY, 0.0],
				..Default::default()
			};
			let report = pad.input_report(&state);
			let (accel, gyro) = if deck { (24, 30) } else { (28, 34) };
			assert_eq!(i16_at(&report, gyro), 16384);
			assert_eq!(i16_at(&report, gyro + 2), if deck { 4096 } else { -4096 });
			assert_eq!(i16_at(&report, gyro + 4), 8192);
			assert_eq!(i16_at(&report, accel + 4), 16384);
			let state = PadState {
				gyro: [f32::MAX, 0.0, f32::MIN],
				..Default::default()
			};
			let report = pad.input_report(&state);
			assert_eq!(i16_at(&report, gyro), 32767);
		}
	}

	#[test]
	fn commands() {
		let mut pad = pad(true);
		let mut reaction = Reaction::default();
		let state = PadState::default();
		let mut set = |pad: &mut SteamNative, data: &[u8]| pad.set_report(0, data.to_vec(), &state, &mut reaction);
		assert_eq!(set(&mut pad, &[0, GET_ATTRIBUTES]), Ok(()));
		let reply = pad.feature_report(0).unwrap();
		assert_eq!(reply.len(), FEATURE_REPLY_SIZE);
		assert_eq!(&reply[..4], &[0, GET_ATTRIBUTES, 10, 1]);
		assert_eq!(&reply[4..8], &0x1205u32.to_le_bytes());
		assert_eq!(&reply[9..13], &4000u32.to_le_bytes());
		assert_eq!(set(&mut pad, &[0, GET_STRING_ATTRIBUTE, 1, 1]), Ok(()));
		assert_eq!(&pad.feature_report(0).unwrap()[4..15], b"PYROVALVE0F");
		assert_eq!(set(&mut pad, &[0, SET_SETTINGS, 3, 48, 0x34, 0x12]), Ok(()));
		assert_eq!(set(&mut pad, &[0, GET_SETTINGS, 3, 48, 0, 0]), Ok(()));
		assert_eq!(&pad.feature_report(0).unwrap()[3..6], &[48, 0x34, 0x12]);
		assert!(set(&mut pad, &[0, TRIGGER_RUMBLE, 255]).is_err());
		assert!(set(&mut pad, &[0, 0xAA, 0]).is_err(), "no calibration");
		assert!(set(&mut pad, &[0, 0x8F, 0]).is_err(), "no pulse waveforms");
		assert!(set(&mut pad, &[]).is_err());
		assert!(
			pad.set_report(1, vec![1, GET_ATTRIBUTES], &state, &mut Reaction::default())
				.is_err()
		);
		assert_eq!(pad.feature_report(1), None);

		let mut reaction = Reaction::default();
		let rumble = [0, TRIGGER_RUMBLE, 9, 0, 0, 0, 0x34, 0x12, 0x78, 0x56, 2, 0];
		assert_eq!(pad.set_report(0, rumble.to_vec(), &state, &mut reaction), Ok(()));
		assert_eq!(
			reaction.feedback,
			vec![Feedback::Rumble {
				low_frequency: 0x1234,
				high_frequency: 0x5678
			}]
		);
	}

	#[test]
	fn battery() {
		use super::super::BatteryState;
		let state = PadState {
			battery_state: BatteryState::Discharging,
			battery_percent: 42,
			..Default::default()
		};
		assert_eq!(pad(true).battery_report(&state), None);
		let report = pad(false).battery_report(&state).unwrap();
		assert_eq!((&report[..4], report[14]), (&[1u8, 0, 4, 11][..], 42));
	}
}
