//! Relay keyboard and pointer events written through the session's uinput proxy to the Game Mode
//! compositor's seat, which reads no evdev devices.
//!
//! The real uinput device still receives every write. Only successful writes to devices whose
//! accepted capabilities make them a keyboard or a mouse are relayed, one frame per
//! `SYN_REPORT`. Controllers (including hybrid gamepads), tablets and touchscreens stay on the
//! kernel path alone. See `docs/COMPOSITOR.md`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::session::capture::input::{CaptureInputEvent, SandboxInputEvent, SandboxInputMessage, SandboxInputQueue};

pub(crate) type InputSender = calloop::channel::Sender<CaptureInputEvent>;

pub(super) struct SeatInputSender {
	tx: InputSender,
	queue: SandboxInputQueue,
}

impl SeatInputSender {
	pub(super) fn new(tx: InputSender) -> Self {
		Self {
			tx,
			queue: SandboxInputQueue::default(),
		}
	}

	fn send(&self, message: SandboxInputMessage) {
		if self.queue.push(message) {
			let _ = self.tx.send(CaptureInputEvent::SandboxInputReady(self.queue.clone()));
		}
	}
}

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_TOUCH: u16 = 0x14a;
const INPUT_PROP_DIRECT: u16 = 1;
// uinput ioctl numbers (`_IOW('U', nr, int)`) whose accepted bits are recorded.
const UI_SET_EVBIT: u32 = 100;
const UI_SET_KEYBIT: u32 = 101;
const UI_SET_RELBIT: u32 = 102;
const UI_SET_ABSBIT: u32 = 103;
const UI_SET_PROPBIT: u32 = 110;
const ABS_MAX: usize = 0x3f;
const ABS_COUNT: usize = ABS_MAX + 1;
const MAX_FRAME_EVENTS: usize = 256;
// Native uinput ABI on the supported 64-bit hosts: timeval, u16, u16, i32.
const EVENT_SIZE: usize = std::mem::size_of::<libc::timeval>() + 8;
static NEXT_DEVICE: AtomicU64 = AtomicU64::new(1);

fn keyboard_key(code: u16) -> bool {
	matches!(code, 1..=0xff | 0x160..=0x2bf)
}

fn pointer_button(code: u16) -> bool {
	matches!(code, 0x110..=0x117)
}

fn gamepad_button(code: u16) -> bool {
	matches!(code, 0x120..=0x13f | 0x220..=0x223 | 0x2c0..=0x2ff)
}

#[derive(Clone, Copy, Debug)]
struct AbsoluteAxis {
	min: i32,
	max: i32,
	value: i32,
}

impl AbsoluteAxis {
	fn normalized(self) -> i16 {
		let fraction = (f64::from(self.value) - f64::from(self.min)) / (f64::from(self.max) - f64::from(self.min));
		(fraction.clamp(0.0, 1.0) * f64::from(i16::MAX)).round() as i16
	}
}

/// The relay state of one open uinput file: the capabilities of the device being set up, then,
/// once created and classified, the frame being collected.
#[derive(Default)]
pub(super) struct SeatDevice {
	event_types: BTreeSet<u16>,
	keys: BTreeSet<u16>,
	rel: BTreeSet<u16>,
	abs: BTreeSet<u16>,
	/// `INPUT_PROP_DIRECT`: a touchscreen or pen display, never a mouse.
	direct: bool,
	/// Set up by a 32-bit caller, whose writes use another `input_event` layout.
	excluded: bool,
	/// `ABS_X` and `ABS_Y` ranges, needed to normalize an absolute mouse.
	axes: [Option<AbsoluteAxis>; 2],
	/// The seat's source ID while the device is relayed; never reused.
	id: Option<u64>,
	absolute_pointer: bool,
	pending: Vec<SandboxInputEvent>,
	delta: [i32; 2],
	/// Legacy wheel steps in 1/120 units, used only without a high-resolution value.
	wheel: [i32; 2],
	wheel_hi: [Option<i32>; 2],
	absolute_changed: bool,
	/// The frame exceeded `MAX_FRAME_EVENTS` or was marked dropped: discard it at `SYN_REPORT`.
	overflow: bool,
}

impl SeatDevice {
	/// Track only ioctls that the real uinput device accepted, and Print Screen, which the proxy keeps
	/// from the real device.
	pub(super) fn set_bit(&mut self, nr: u32, arg: u64) {
		if self.id.is_some() {
			return;
		}
		let Ok(code) = u16::try_from(arg) else {
			return;
		};
		let bits = match nr {
			UI_SET_EVBIT => &mut self.event_types,
			UI_SET_KEYBIT => &mut self.keys,
			UI_SET_RELBIT => &mut self.rel,
			UI_SET_ABSBIT => &mut self.abs,
			UI_SET_PROPBIT => {
				self.direct |= code == INPUT_PROP_DIRECT;
				return;
			},
			_ => return,
		};
		bits.insert(code);
	}

	/// Never relay this device: see [`Self::excluded`].
	pub(super) fn exclude(&mut self) {
		self.excluded = true;
	}

	/// UI_ABS_SETUP: u16 code, padding, then six native-endian i32 fields.
	pub(super) fn abs_setup(&mut self, data: &[u8]) {
		if self.id.is_some() || data.len() != 28 {
			return;
		}
		let code = u16::from_ne_bytes([data[0], data[1]]);
		self.abs.insert(code);
		self.set_axis(code, read_i32(data, 4), read_i32(data, 8), read_i32(data, 12));
	}

	fn set_axis(&mut self, code: u16, value: i32, min: i32, max: i32) {
		if let Some(axis) = self.axes.get_mut(usize::from(code)) {
			*axis = (max > min).then_some(AbsoluteAxis { min, max, value });
		}
	}

	/// The legacy uinput_user_dev setup (used by some remappers) precedes CREATE.
	fn legacy_setup(&mut self, data: &[u8]) {
		const HEADER: usize = 80 + 8 + 4; // name, input_id, ff_effects_max
		if data.len() != HEADER + 4 * ABS_COUNT * 4 {
			return;
		}
		for code in [ABS_X, ABS_Y] {
			let offset = HEADER + usize::from(code) * 4;
			self.set_axis(code, 0, read_i32(data, offset + ABS_COUNT * 4), read_i32(data, offset));
		}
	}

	/// Conservative capability classification, not a match on the application's name.
	/// Do not turn controller axes, touch/pen devices or joystick buttons into seat input.
	pub(super) fn activate(&mut self) -> bool {
		if self.id.is_some() || self.excluded || self.keys.iter().copied().any(gamepad_button) {
			return false;
		}
		let tablet = self
			.keys
			.iter()
			.any(|code| (0x140..=0x14f).contains(code) && *code != BTN_TOUCH);
		let mouse = self.event_types.contains(&EV_KEY) && self.keys.iter().copied().any(pointer_button);
		let keyboard = self.event_types.contains(&EV_KEY) && self.keys.iter().copied().any(keyboard_key);
		let relative = self.event_types.contains(&EV_REL)
			&& self.rel.iter().any(|code| {
				matches!(
					*code,
					REL_X | REL_Y | REL_WHEEL | REL_HWHEEL | REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES
				)
			});
		self.absolute_pointer = mouse
			&& self.event_types.contains(&EV_ABS)
			&& self.abs.contains(&ABS_X)
			&& self.abs.contains(&ABS_Y)
			&& self.abs.iter().all(|code| matches!(*code, ABS_X | ABS_Y))
			&& self.axes.iter().all(Option::is_some);
		// Absolute mice may advertise BTN_TOUCH for compatibility, but a
		// direct-touch device, a pen, or a contact-only touchscreen is not a mouse.
		if self.direct
			|| tablet
			|| (self.keys.contains(&BTN_TOUCH) && !self.absolute_pointer)
			|| !(keyboard || mouse || relative)
		{
			return false;
		}
		self.id = Some(NEXT_DEVICE.fetch_add(1, Ordering::Relaxed));
		true
	}

	pub(super) fn remove(&mut self, tx: &SeatInputSender) {
		if let Some(device) = self.id.take() {
			tx.send(SandboxInputMessage::Removed { device });
		}
	}

	/// Called only after a successful kernel write, including partial writes.
	pub(super) fn write(&mut self, data: &[u8], tx: &SeatInputSender) {
		let Some(device) = self.id else {
			self.legacy_setup(data);
			return;
		};
		// The proxy already uses the native 64-bit uinput ABI. Avoid unaligned casts:
		// the last eight bytes of input_event are type, code and value.
		for event in data.as_chunks::<EVENT_SIZE>().0 {
			let tail = &event[EVENT_SIZE - 8..];
			let kind = u16::from_ne_bytes([tail[0], tail[1]]);
			let code = u16::from_ne_bytes([tail[2], tail[3]]);
			let value = read_i32(tail, 4);
			if kind == EV_SYN && code == SYN_REPORT {
				self.flush_motion();
				self.flush_wheel();
				if self.overflow {
					// Malformed/unbounded frame: release only this device's held inputs.
					tx.send(SandboxInputMessage::Removed { device });
					self.pending.clear();
					self.overflow = false;
				} else if !self.pending.is_empty() {
					let events = std::mem::take(&mut self.pending);
					tx.send(SandboxInputMessage::Frame { device, events });
				}
			} else if kind == EV_SYN && code == SYN_DROPPED {
				self.overflow = true;
			} else if !self.overflow {
				self.event(kind, code, value);
			}
		}
	}

	fn push(&mut self, event: SandboxInputEvent) {
		if self.pending.len() < MAX_FRAME_EVENTS && !self.overflow {
			self.pending.push(event);
		} else {
			self.overflow = true;
		}
	}

	fn event(&mut self, kind: u16, code: u16, value: i32) {
		if !self.event_types.contains(&kind) {
			return;
		}
		match kind {
			EV_KEY if self.keys.contains(&code) && matches!(value, 0 | 1) => {
				// Wayland clients implement key repeat. Do not mirror EV_KEY value 2.
				if keyboard_key(code) || pointer_button(code) {
					self.flush_motion();
					let event = if pointer_button(code) {
						SandboxInputEvent::Button {
							code: u32::from(code),
							pressed: value == 1,
						}
					} else {
						SandboxInputEvent::Key {
							code: u32::from(code),
							pressed: value == 1,
						}
					};
					self.push(event);
				}
			},
			EV_REL if self.rel.contains(&code) => match code {
				REL_X | REL_Y => {
					let axis = &mut self.delta[usize::from(code)];
					*axis = axis.saturating_add(value);
				},
				REL_WHEEL | REL_HWHEEL => {
					let axis = &mut self.wheel[(code == REL_HWHEEL) as usize];
					*axis = axis.saturating_add(value.saturating_mul(120));
				},
				REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES => {
					let axis = &mut self.wheel_hi[(code == REL_HWHEEL_HI_RES) as usize];
					*axis = Some(axis.unwrap_or(0).saturating_add(value));
				},
				_ => {},
			},
			EV_ABS if self.absolute_pointer && matches!(code, ABS_X | ABS_Y) => {
				if let Some(axis) = &mut self.axes[usize::from(code)] {
					axis.value = value;
					self.absolute_changed = true;
				}
			},
			_ => {},
		}
	}

	fn flush_motion(&mut self) {
		let [dx, dy] = std::mem::take(&mut self.delta);
		if dx != 0 || dy != 0 {
			self.push(SandboxInputEvent::Relative {
				dx: narrow(dx),
				dy: narrow(dy),
			});
		}
		if std::mem::take(&mut self.absolute_changed)
			&& let [Some(x), Some(y)] = self.axes
		{
			self.push(SandboxInputEvent::Absolute {
				x: x.normalized(),
				y: y.normalized(),
			});
		}
	}

	fn flush_wheel(&mut self) {
		let wheel = std::mem::take(&mut self.wheel);
		let high = std::mem::take(&mut self.wheel_hi);
		for (i, (low, high)) in wheel.into_iter().zip(high).enumerate() {
			let amount = high.unwrap_or(low);
			if amount != 0 {
				self.push(SandboxInputEvent::Scroll {
					horizontal: i == 1,
					amount: narrow(amount),
				});
			}
		}
	}
}

fn read_i32(data: &[u8], offset: usize) -> i32 {
	i32::from_ne_bytes(data[offset..offset + 4].try_into().expect("validated input structure"))
}

fn narrow(value: i32) -> i16 {
	value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::cell::RefCell;
	use std::collections::VecDeque;

	struct TestReceiver {
		rx: calloop::channel::Channel<CaptureInputEvent>,
		messages: RefCell<VecDeque<SandboxInputMessage>>,
	}

	impl TestReceiver {
		fn try_recv(&self) -> Option<SandboxInputMessage> {
			let mut messages = self.messages.borrow_mut();
			if messages.is_empty() {
				match self.rx.try_recv().ok()? {
					CaptureInputEvent::SandboxInputReady(queue) => messages.extend(queue.take()),
					other => panic!("expected a sandbox input wake, got {other:?}"),
				}
			}
			messages.pop_front()
		}
	}

	fn test_channel() -> (SeatInputSender, TestReceiver) {
		let (tx, rx) = calloop::channel::channel();
		(
			SeatInputSender::new(tx),
			TestReceiver {
				rx,
				messages: RefCell::default(),
			},
		)
	}

	fn native_event(kind: u16, code: u16, value: i32) -> Vec<u8> {
		let mut data = vec![0; EVENT_SIZE - 8];
		data.extend_from_slice(&kind.to_ne_bytes());
		data.extend_from_slice(&code.to_ne_bytes());
		data.extend_from_slice(&value.to_ne_bytes());
		data
	}

	fn write(device: &mut SeatDevice, tx: &SeatInputSender, events: &[(u16, u16, i32)]) {
		let data: Vec<u8> = events
			.iter()
			.flat_map(|&(kind, code, value)| native_event(kind, code, value))
			.collect();
		device.write(&data, tx);
	}

	fn frame(rx: &TestReceiver) -> (u64, Vec<SandboxInputEvent>) {
		match rx.try_recv().unwrap() {
			SandboxInputMessage::Frame { device, events } => (device, events),
			other => panic!("expected a sandbox input frame, got {other:?}"),
		}
	}

	fn keyboard() -> SeatDevice {
		let mut device = SeatDevice::default();
		device.set_bit(UI_SET_EVBIT, u64::from(EV_KEY));
		device.set_bit(UI_SET_KEYBIT, 17); // KEY_W
		assert!(device.activate());
		device
	}

	#[test]
	fn keyboard_waits_for_syn_and_ignores_repeat_and_unconfigured_keys() {
		let (tx, rx) = test_channel();
		let mut device = keyboard();
		write(&mut device, &tx, &[(EV_KEY, 17, 1), (EV_KEY, 17, 2), (EV_KEY, 30, 1)]);
		assert!(rx.try_recv().is_none());
		write(&mut device, &tx, &[(EV_SYN, SYN_REPORT, 0)]);
		let (id, events) = frame(&rx);
		assert_eq!(
			events,
			vec![SandboxInputEvent::Key {
				code: 17,
				pressed: true
			}]
		);
		write(&mut device, &tx, &[(EV_KEY, 17, 0), (EV_SYN, SYN_REPORT, 0)]);
		assert_eq!(
			frame(&rx),
			(
				id,
				vec![SandboxInputEvent::Key {
					code: 17,
					pressed: false
				}]
			)
		);
		assert!(rx.try_recv().is_none());
	}

	#[test]
	fn mouse_combines_axes_preserves_button_order_and_deduplicates_wheel() {
		let (tx, rx) = test_channel();
		let mut device = SeatDevice::default();
		device.set_bit(UI_SET_EVBIT, u64::from(EV_KEY));
		device.set_bit(UI_SET_EVBIT, u64::from(EV_REL));
		device.set_bit(UI_SET_KEYBIT, 0x110);
		for code in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES] {
			device.set_bit(UI_SET_RELBIT, u64::from(code));
		}
		assert!(device.activate());
		write(
			&mut device,
			&tx,
			&[
				(EV_REL, REL_X, 3),
				(EV_REL, REL_X, 2),
				(EV_REL, REL_Y, -4),
				(EV_REL, REL_WHEEL, 1),
				(EV_KEY, 0x110, 1),
				(EV_REL, REL_WHEEL_HI_RES, 120),
				(EV_REL, REL_HWHEEL, -1),
				(EV_SYN, SYN_REPORT, 0),
			],
		);
		assert_eq!(
			frame(&rx).1,
			vec![
				SandboxInputEvent::Relative { dx: 5, dy: -4 },
				SandboxInputEvent::Button {
					code: 0x110,
					pressed: true
				},
				SandboxInputEvent::Scroll {
					horizontal: false,
					amount: 120
				},
				SandboxInputEvent::Scroll {
					horizontal: true,
					amount: -120
				},
			]
		);
	}

	fn absolute_mouse() -> SeatDevice {
		let mut device = SeatDevice::default();
		device.set_bit(UI_SET_EVBIT, u64::from(EV_KEY));
		device.set_bit(UI_SET_EVBIT, u64::from(EV_ABS));
		device.set_bit(UI_SET_KEYBIT, 0x110);
		for code in [ABS_X, ABS_Y] {
			device.set_bit(UI_SET_ABSBIT, u64::from(code));
		}
		device
	}

	#[test]
	fn legacy_absolute_mouse_normalizes_both_axes() {
		let (tx, rx) = test_channel();
		let mut device = absolute_mouse();
		// Spring-mode mice may advertise BTN_TOUCH in addition to mouse buttons.
		device.set_bit(UI_SET_KEYBIT, u64::from(BTN_TOUCH));
		let mut setup = vec![0u8; 92 + 4 * ABS_COUNT * 4];
		for (i, min, max) in [(0usize, -100i32, 100i32), (1, 0, 1000)] {
			setup[92 + i * 4..96 + i * 4].copy_from_slice(&max.to_ne_bytes());
			let offset = 92 + ABS_COUNT * 4 + i * 4;
			setup[offset..offset + 4].copy_from_slice(&min.to_ne_bytes());
		}
		device.write(&setup, &tx);
		assert!(device.activate());
		write(
			&mut device,
			&tx,
			&[(EV_ABS, ABS_X, -100), (EV_ABS, ABS_Y, 1000), (EV_SYN, SYN_REPORT, 0)],
		);
		assert_eq!(frame(&rx).1, vec![SandboxInputEvent::Absolute { x: 0, y: i16::MAX }]);
		write(&mut device, &tx, &[(EV_ABS, ABS_X, 0), (EV_SYN, SYN_REPORT, 0)]);
		assert_eq!(
			frame(&rx).1,
			vec![SandboxInputEvent::Absolute { x: 16384, y: i16::MAX }]
		);
	}

	#[test]
	fn modern_absolute_setup_and_clamping() {
		let (tx, rx) = test_channel();
		let mut device = absolute_mouse();
		for code in [ABS_X, ABS_Y] {
			let mut data = vec![0u8; 28];
			data[..2].copy_from_slice(&code.to_ne_bytes());
			data[12..16].copy_from_slice(&100i32.to_ne_bytes());
			device.abs_setup(&data);
		}
		assert!(device.activate());
		write(
			&mut device,
			&tx,
			&[(EV_ABS, ABS_X, 120), (EV_ABS, ABS_Y, -10), (EV_SYN, SYN_REPORT, 0)],
		);
		assert_eq!(frame(&rx).1, vec![SandboxInputEvent::Absolute { x: i16::MAX, y: 0 }]);
	}

	#[test]
	fn gamepad_and_tablet_do_not_reach_seat_even_with_keyboard_or_mouse_bits() {
		let (tx, rx) = test_channel();
		for button in [0x130, 0x220, 0x2c0, 0x14a] {
			let mut device = absolute_mouse();
			device.set_bit(UI_SET_KEYBIT, button);
			device.set_bit(UI_SET_KEYBIT, 17);
			assert!(!device.activate());
			write(
				&mut device,
				&tx,
				&[(EV_KEY, 17, 1), (EV_ABS, ABS_X, 123), (EV_SYN, SYN_REPORT, 0)],
			);
			device.remove(&tx);
			assert!(rx.try_recv().is_none());
		}
	}

	#[test]
	fn devices_set_up_by_32_bit_callers_are_not_relayed() {
		let mut device = SeatDevice::default();
		device.set_bit(UI_SET_EVBIT, u64::from(EV_KEY));
		device.set_bit(UI_SET_KEYBIT, 17);
		device.exclude();
		assert!(!device.activate());
	}

	#[test]
	fn direct_touch_is_not_an_absolute_mouse() {
		let mut device = absolute_mouse();
		device.set_bit(UI_SET_KEYBIT, u64::from(BTN_TOUCH));
		device.set_bit(UI_SET_PROPBIT, u64::from(INPUT_PROP_DIRECT));
		for code in [ABS_X, ABS_Y] {
			let mut data = vec![0u8; 28];
			data[..2].copy_from_slice(&code.to_ne_bytes());
			data[12..16].copy_from_slice(&100i32.to_ne_bytes());
			device.abs_setup(&data);
		}
		assert!(!device.activate());
	}

	#[test]
	fn removal_discards_partial_frames_and_ids_are_not_reused() {
		let (tx, rx) = test_channel();
		let mut first = keyboard();
		write(&mut first, &tx, &[(EV_KEY, 17, 1), (EV_SYN, SYN_REPORT, 0)]);
		let id = frame(&rx).0;
		write(&mut first, &tx, &[(EV_KEY, 17, 0)]);
		first.remove(&tx);
		assert!(matches!(rx.try_recv().unwrap(), SandboxInputMessage::Removed { device } if device == id));
		first.remove(&tx);
		assert!(rx.try_recv().is_none());
		let mut second = keyboard();
		write(&mut second, &tx, &[(EV_KEY, 17, 1), (EV_SYN, SYN_REPORT, 0)]);
		assert_ne!(frame(&rx).0, id);
	}

	#[test]
	fn oversized_or_dropped_frame_releases_device_without_replaying_partial_input() {
		let (tx, rx) = test_channel();
		let mut device = keyboard();
		let id = device.id.unwrap();
		for i in 0..=MAX_FRAME_EVENTS {
			write(&mut device, &tx, &[(EV_KEY, 17, (i % 2) as i32)]);
		}
		write(&mut device, &tx, &[(EV_SYN, SYN_REPORT, 0)]);
		assert!(matches!(rx.try_recv().unwrap(), SandboxInputMessage::Removed { device } if device == id));
		write(
			&mut device,
			&tx,
			&[(EV_KEY, 17, 1), (EV_SYN, SYN_DROPPED, 0), (EV_SYN, SYN_REPORT, 0)],
		);
		assert!(matches!(rx.try_recv().unwrap(), SandboxInputMessage::Removed { device } if device == id));
		write(&mut device, &tx, &[(EV_KEY, 17, 1), (EV_SYN, SYN_REPORT, 0)]);
		assert_eq!(
			frame(&rx),
			(
				id,
				vec![SandboxInputEvent::Key {
					code: 17,
					pressed: true
				}]
			)
		);
	}

	#[test]
	fn proxy_coalesces_wakes_and_preserves_frame_and_removal_order() {
		let (tx, rx) = calloop::channel::channel();
		let sender = SeatInputSender::new(tx.clone());
		let mut device = keyboard();
		let id = device.id.unwrap();
		write(&mut device, &sender, &[(EV_KEY, 17, 1), (EV_SYN, SYN_REPORT, 0)]);
		write(&mut device, &sender, &[(EV_KEY, 17, 0), (EV_SYN, SYN_REPORT, 0)]);
		device.remove(&sender);
		tx.send(CaptureInputEvent::KeyDown { keycode: 30 }).unwrap();
		let CaptureInputEvent::SandboxInputReady(queue) = rx.try_recv().unwrap() else {
			panic!("expected one sandbox wake");
		};
		assert!(matches!(
			rx.try_recv().unwrap(),
			CaptureInputEvent::KeyDown { keycode: 30 }
		));
		assert!(rx.try_recv().is_err());
		assert_eq!(
			queue.take(),
			vec![
				SandboxInputMessage::Frame {
					device: id,
					events: vec![SandboxInputEvent::Key {
						code: 17,
						pressed: true
					}],
				},
				SandboxInputMessage::Frame {
					device: id,
					events: vec![SandboxInputEvent::Key {
						code: 17,
						pressed: false
					}],
				},
				SandboxInputMessage::Removed { device: id },
			]
		);
		let mut replacement = keyboard();
		write(&mut replacement, &sender, &[(EV_KEY, 17, 1), (EV_SYN, SYN_REPORT, 0)]);
		let CaptureInputEvent::SandboxInputReady(queue) = rx.try_recv().unwrap() else {
			panic!("expected a fresh sandbox wake");
		};
		assert_eq!(queue.take().len(), 1);
		assert!(rx.try_recv().is_err());
	}
}
