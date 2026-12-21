use std::time::{Duration, Instant};

use super::gamepad::{GamepadConfig, GamepadEmulation, GamepadInfo, GamepadTouch, GamepadUpdate};
use super::mouse::{MouseButton, MouseButtons};
use super::touch::PointerEventKind::{self, *};
use super::touchpad::{TouchpadGesture, TouchpadMode, TouchpadMouse, TouchpadSwitch, TouchpadToggle};
use super::virtual_pad::buttons;
use crate::session::capture::input::CaptureInputEvent;

struct Harness {
	state: Box<TouchpadMouse>,
	buttons_state: super::GamepadButtons,
	mouse: MouseButtons,
	events: calloop::channel::Channel<CaptureInputEvent>,
	now: Instant,
}

impl Harness {
	fn new(config: GamepadConfig) -> Self {
		let (tx, events) = calloop::channel::channel();
		let mut harness = Self {
			state: TouchpadMouse::new(config).unwrap(),
			buttons_state: Default::default(),
			mouse: MouseButtons::new(tx),
			events,
			now: Instant::now(),
		};
		harness.update(0, 1, false);
		harness
	}

	fn touch(&mut self, kind: PointerEventKind, id: u32, x: f32, y: f32) -> bool {
		self.state.touch(
			&GamepadTouch {
				index: 0,
				event_type: kind as u8,
				touchpad: 0,
				pointer_id: id,
				x,
				y,
				pressure: 0.0,
			},
			self.now,
			&mut self.mouse,
		)
	}

	fn update(&mut self, index: u16, mask: u16, pressed: bool) {
		self.buttons(index, mask, if pressed { buttons::TOUCHPAD } else { 0 });
	}

	fn buttons(&mut self, index: u16, mask: u16, flags: u32) -> GamepadUpdate {
		let mut bytes = [0; 26];
		bytes[2..4].copy_from_slice(&index.to_le_bytes());
		bytes[4..6].copy_from_slice(&mask.to_le_bytes());
		let flags = flags.to_le_bytes();
		bytes[8..10].copy_from_slice(&flags[..2]);
		bytes[22..24].copy_from_slice(&flags[2..]);
		let mut update = GamepadUpdate::from_bytes(&bytes).unwrap();
		self.buttons_state.update(&mut update, self.now);
		self.state
			.update(&mut update, u32::from_le_bytes(flags), self.now, &mut self.mouse);
		update
	}

	fn reset(&mut self) {
		self.buttons_state = Default::default();
		self.state.reset();
	}

	fn arrival(&mut self, info: &GamepadInfo) {
		self.buttons_state.arrival(info);
		self.state.arrival(info, &mut self.mouse);
	}

	fn announce_touchpad(&mut self, index: u8) {
		let info = GamepadInfo::from_bytes(&[index, 0x02, 0x08, 0, 0, 0, 0, 0]).unwrap();
		self.arrival(&info);
	}

	fn advance(&mut self, millis: u64) -> Vec<TouchpadSwitch> {
		let end = self.now + Duration::from_millis(millis);
		let mut switches = Vec::new();
		while let Some(at) = self.state.deadline().filter(|at| *at <= end) {
			self.now = self.now.max(at);
			switches.extend(self.state.flush(self.now, &mut self.mouse));
		}
		self.now = end;
		switches
	}

	fn drain(&self) -> Vec<(u32, bool)> {
		std::iter::from_fn(|| self.events.try_recv().ok())
			.map(|event| match event {
				CaptureInputEvent::MouseButtonDown { button } => (button, true),
				CaptureInputEvent::MouseButtonUp { button } => (button, false),
				_ => panic!("expected a mouse button event"),
			})
			.collect()
	}
}

fn mouse_mode() -> GamepadConfig {
	let mut config = GamepadConfig {
		emulation: GamepadEmulation::Xbox,
		..Default::default()
	};
	config.touchpad.touchpad_mode = TouchpadMode::Mouse;
	config
}

#[test]
fn one_finger_moves_without_a_jump_and_drag_releases_the_original_button() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 7, 0.5, 0.5);
	assert!(h.events.try_recv().is_err());
	h.update(0, 1, true);
	assert_eq!(h.drain(), [(0x110, true)]);
	h.touch(Move, 7, 0.875, 0.875);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 300, dy: 300 }
	));
	h.touch(Up, 7, 0.875, 0.875);
	h.update(0, 1, false);
	h.advance(100);
	assert_eq!(h.drain(), [(0x110, false)]);
}

#[test]
fn tap_with_cleared_release_coordinates_holds_the_button_for_polling_games() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 7, 0.5, 0.5);
	h.touch(Up, 7, 0.0, 0.0);
	h.advance(39);
	assert!(h.drain().is_empty());
	h.advance(1);
	assert_eq!(h.drain(), [(0x110, true)]);
	h.advance(49);
	assert!(h.drain().is_empty());
	h.advance(1);
	assert_eq!(h.drain(), [(0x110, false)]);
}

#[test]
fn a_new_contact_recovers_from_abandoned_contacts_without_a_jump() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 7, 0.1, 0.1);
	h.touch(Down, 8, 0.1, 0.1);
	h.advance(400);
	h.touch(Down, 9, 0.5, 0.5);
	assert!(h.events.try_recv().is_err());
	h.touch(Move, 9, 0.75, 0.5);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
	));
	h.touch(Down, 9, 0.25, 0.5);
	h.touch(Move, 9, 0.5, 0.5);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
	));
}

#[test]
fn staggered_fingers_choose_right_tap_or_scroll_without_pointer_drift() {
	for scroll in [false, true] {
		let mut h = Harness::new(mouse_mode());
		h.touch(Down, 0, 0.25, 0.25);
		h.advance(20);
		h.touch(Move, 0, 0.265625, 0.25);
		h.advance(35);
		h.touch(Down, 1, 0.75, 0.25);
		h.advance(150);
		assert!(h.events.try_recv().is_err());
		if scroll {
			h.touch(Move, 0, 0.265625, 0.375);
			h.touch(Move, 1, 0.75, 0.375);
			for _ in 0..2 {
				assert!(matches!(
					h.events.try_recv(),
					Ok(CaptureInputEvent::ScrollVertical { amount: -60 })
				));
			}
		}
		h.touch(Up, 0, 0.0, 0.0);
		h.advance(30);
		h.touch(Move, 1, 0.76, if scroll { 0.375 } else { 0.25 });
		h.touch(Up, 1, 0.0, 0.0);
		h.advance(100);
		if scroll {
			assert!(h.drain().is_empty());
		} else {
			assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);
		}
	}
}

#[test]
fn single_finger_motion_is_delivered_once_at_deadline_or_when_drag_is_clear() {
	for fast in [false, true] {
		let mut h = Harness::new(mouse_mode());
		h.touch(Down, 0, 0.25, 0.25);
		h.advance(10);
		h.touch(Move, 0, 0.265625, 0.25);
		h.advance(49);
		assert!(h.events.try_recv().is_err());
		if fast {
			h.touch(Move, 0, 0.375, 0.25);
		} else {
			h.advance(1);
		}
		let expected = if fast { 100 } else { 12 };
		assert!(
			matches!(h.events.try_recv(), Ok(CaptureInputEvent::MouseMoveRelative { dx, dy: 0 }) if dx == expected)
		);
		h.advance(100);
		assert!(h.events.try_recv().is_err());
	}
}

#[test]
fn two_finger_and_corner_tap_and_press_choose_right_click_once() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 3, 0.5, 0.5);
	h.touch(Down, 4, 0.5, 0.5);
	h.touch(Up, 3, 0.5, 0.5);
	h.touch(Up, 4, 0.5, 0.5);
	assert!(h.drain().is_empty());
	h.advance(10);
	h.update(0, 1, true);
	h.update(0, 1, false);
	h.advance(100);
	assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);

	h.touch(Down, 6, 0.75, 0.75);
	h.touch(Up, 6, 0.75, 0.75);
	h.advance(100);
	assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);
}

#[test]
fn repeated_right_taps_allow_motion_without_another_down() {
	for mode in [TouchpadMode::Mouse, TouchpadMode::Both] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = mode;
		let mut h = Harness::new(config);
		for _ in 0..3 {
			h.touch(Down, 0, 0.25, 0.5);
			h.touch(Down, 1, 0.5, 0.5);
			h.touch(Up, 1, 0.0, 0.0);
			h.touch(Up, 0, 0.0, 0.0);
			h.advance(100);
			assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);
			h.touch(Move, 0, 0.25, 0.5);
			assert!(h.events.try_recv().is_err());
			h.touch(Move, 0, 0.5, 0.5);
			assert!(matches!(
				h.events.try_recv().unwrap(),
				CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
			));
			h.touch(Up, 0, 0.0, 0.0);
			h.advance(100);
			assert!(h.drain().is_empty());
		}
	}
}

#[test]
fn a_missing_second_release_cannot_keep_a_moving_finger_in_scroll_mode() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 0, 0.25, 0.5);
	h.touch(Down, 1, 0.5, 0.5);
	h.touch(Up, 0, 0.0, 0.0);
	h.advance(100);
	h.touch(Down, 0, 0.25, 0.5);
	h.advance(260);
	h.touch(Move, 0, 0.5, 0.5);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
	));
}

#[test]
fn late_motion_after_two_finger_taps_cannot_block_one_finger_pointer_motion() {
	for mode in [TouchpadMode::Mouse, TouchpadMode::Both] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = mode;
		let mut h = Harness::new(config);
		for _ in 0..3 {
			h.touch(Down, 0, 0.25, 0.5);
			h.touch(Down, 1, 0.5, 0.5);
			h.touch(Up, 0, 0.0, 0.0);
			h.touch(Up, 1, 0.0, 0.0);
			assert_eq!(h.touch(Move, 1, 0.5, 0.5), mode == TouchpadMode::Both);
			h.advance(100);
			assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);

			h.touch(Down, 0, 0.25, 0.5);
			h.touch(Move, 0, 0.5, 0.5);
			assert!(matches!(
				h.events.try_recv().unwrap(),
				CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
			));
			h.touch(Up, 0, 0.0, 0.0);
		}
	}
}

#[test]
fn gesture_switches_and_cancel_suppress_clicks() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_press = TouchpadGesture::Off;
	config.touchpad.touchpad_corner = TouchpadGesture::Off;
	config.touchpad.touchpad_two_finger = TouchpadGesture::Off;
	let mut h = Harness::new(config);
	h.touch(Down, 1, 0.9, 0.9);
	h.touch(Down, 2, 0.5, 0.5);
	h.touch(Up, 1, 0.9, 0.9);
	h.touch(Up, 2, 0.5, 0.5);
	h.advance(100);
	assert_eq!(h.drain(), [(0x110, true), (0x110, false)]);
	h.update(0, 1, true);
	h.update(0, 1, false);
	h.touch(Down, 1, 0.5, 0.5);
	h.touch(Cancel, 1, 0.0, 0.0);
	h.touch(Up, 1, 0.5, 0.5);
	h.advance(100);
	assert!(h.drain().is_empty());

	h.touch(Down, 1, 0.5, 0.5);
	h.touch(Up, 1, 0.5, 0.5);
	h.reset();
	h.advance(100);
	assert!(h.drain().is_empty());
}

#[test]
fn remote_mouse_and_two_slots_share_a_hold_until_the_last_source_releases() {
	let mut h = Harness::new(mouse_mode());
	h.update(0, 3, true);
	h.mouse.remote(MouseButton::Left, true);
	h.update(1, 3, true);
	assert_eq!(h.drain(), [(0x110, true)]);
	h.update(0, 2, false);
	h.mouse.remote(MouseButton::Left, false);
	assert!(h.drain().is_empty());
	h.update(1, 0, false);
	assert_eq!(h.drain(), [(0x110, false)]);
}

#[test]
fn unchanged_arrival_keeps_a_hold_and_identity_change_releases_it() {
	let mut config = mouse_mode();
	config.emulation = GamepadEmulation::Auto;
	let mut h = Harness::new(config);
	h.update(0, 1, true);
	let info = GamepadInfo::from_bytes(&[0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
	h.arrival(&info);
	assert_eq!(h.drain(), [(0x110, true)]);
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0, 0, 0, 0]).unwrap();
	h.arrival(&info);
	h.update(0, 1, true);
	assert_eq!(h.drain(), [(0x110, false)]);
	h.update(0, 1, false);
	h.update(0, 1, true);
	assert_eq!(h.drain(), [(0x110, true)]);
}

#[test]
fn long_options_toggles_while_held_and_releases_drag_on_return() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_mode = TouchpadMode::Native;
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	h.announce_touchpad(0);

	assert!(h.touch(Down, 1, 0.5, 0.5));
	h.buttons(0, 1, buttons::START);
	assert!(h.advance(499).is_empty());
	h.buttons(0, 1, 0);
	assert!(h.touch(Move, 1, 0.6, 0.6));

	h.buttons(0, 1, buttons::START);
	let switches = h.advance(500);
	assert_eq!(switches.len(), 1);
	assert!(switches[0].cancel_native_touch);
	h.buttons(0, 1, buttons::START);
	assert!(h.advance(500).is_empty(), "a held button switches only once");
	h.buttons(0, 1, 0);
	assert!(!h.touch(Move, 1, 0.7, 0.7));
	assert!(h.events.try_recv().is_err(), "first move reanchors the finger");
	let pressed = h.buttons(0, 1, buttons::TOUCHPAD);
	assert_eq!(pressed.button_flags() & buttons::TOUCHPAD, 0);
	assert_eq!(h.drain(), [(0x110, true)]);

	h.buttons(0, 1, buttons::START | buttons::TOUCHPAD);
	h.advance(500);
	let both = h.buttons(0, 1, buttons::TOUCHPAD);
	assert_eq!(
		both.button_flags() & buttons::TOUCHPAD,
		0,
		"a held mouse click does not become a native press"
	);
	assert!(
		h.drain().is_empty(),
		"the mouse drag survives when the native route is added"
	);
	assert!(h.touch(Move, 1, 0.7, 0.7));

	h.buttons(0, 1, buttons::START | buttons::TOUCHPAD);
	h.advance(500);
	let native = h.buttons(0, 1, buttons::TOUCHPAD);
	assert_eq!(native.button_flags() & buttons::TOUCHPAD, 0);
	assert_eq!(h.drain(), [(0x110, false)]);
	assert!(h.touch(Move, 1, 0.75, 0.75));
	h.update(0, 1, false);
	assert_eq!(h.buttons(0, 1, buttons::TOUCHPAD).button_flags(), buttons::TOUCHPAD);
}

#[test]
fn options_toggle_discards_pending_mouse_tap_and_home_chord_never_toggles() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_mode = TouchpadMode::Both;
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	h.announce_touchpad(0);

	h.buttons(0, 1, buttons::START);
	h.buttons(0, 1, buttons::START | buttons::BACK);
	h.advance(500);
	h.buttons(0, 1, buttons::START);
	h.buttons(0, 1, 0);
	assert!(h.touch(Down, 1, 0.5, 0.5));
	h.touch(CancelAll, 0, 0.0, 0.0);

	h.buttons(0, 1, buttons::START);
	h.advance(480);
	h.touch(Down, 1, 0.5, 0.5);
	h.touch(Up, 1, 0.5, 0.5);
	assert_eq!(h.advance(20).len(), 1);
	h.buttons(0, 1, 0);
	h.advance(100);
	assert!(h.drain().is_empty(), "a pending tap belongs to the old route");
	assert!(h.touch(Move, 1, 0.5, 0.5));
}

#[test]
fn mode_cycle_is_per_slot_and_survives_reconnect() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	h.announce_touchpad(0);
	h.buttons(0, 3, buttons::START);
	h.advance(500);
	h.buttons(0, 3, 0);
	assert!(h.touch(Down, 1, 0.5, 0.5));
	h.buttons(1, 3, buttons::TOUCHPAD);
	assert_eq!(h.drain(), [(0x110, true)], "slot 1 still uses Mouse only");

	h.buttons(0, 3, buttons::START);
	h.reset();
	h.mouse.take_held();
	h.announce_touchpad(0);
	h.buttons(0, 1, buttons::START);
	h.advance(500);
	h.update(0, 1, false);
	h.touch(Down, 1, 0.5, 0.5);
	assert!(h.touch(Move, 1, 0.75, 0.5));
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
	));
	assert!(
		h.events.try_recv().is_err(),
		"reconnect retains Both and cancels the previous hold"
	);

	h.buttons(0, 1, buttons::START);
	h.advance(500);
	h.buttons(0, 1, 0);
	assert!(h.touch(Move, 1, 0.875, 0.5));
	assert!(h.events.try_recv().is_err(), "the next toggle selects Native");
}

#[test]
fn cycle_starts_at_the_configured_mode_and_wraps_in_dropdown_order() {
	for (start, cycle) in [
		(
			TouchpadMode::Native,
			[TouchpadMode::Mouse, TouchpadMode::Both, TouchpadMode::Native],
		),
		(
			TouchpadMode::Mouse,
			[TouchpadMode::Both, TouchpadMode::Native, TouchpadMode::Mouse],
		),
		(
			TouchpadMode::Both,
			[TouchpadMode::Native, TouchpadMode::Mouse, TouchpadMode::Both],
		),
	] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = start;
		config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
		let mut h = Harness::new(config);
		h.announce_touchpad(0);
		for expected in std::iter::once(start).chain(cycle) {
			h.touch(Down, 1, 0.25, 0.25);
			assert_eq!(h.touch(Move, 1, 0.5, 0.25), expected != TouchpadMode::Mouse);
			assert_eq!(
				matches!(
					h.events.try_recv(),
					Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
				),
				expected != TouchpadMode::Native
			);
			h.touch(Up, 1, 0.5, 0.25);
			h.buttons(0, 1, buttons::START);
			let switches = h.advance(500);
			assert_eq!(switches.len(), 1);
			assert_eq!(switches[0].cancel_native_touch, expected == TouchpadMode::Native);
			h.buttons(0, 1, 0);
		}
	}
}

#[test]
fn share_uses_the_physical_family_mapping_and_keeps_the_button_flags() {
	for (family, share, unrelated) in [(2, buttons::BACK, buttons::MISC), (0, buttons::MISC, buttons::BACK)] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_options_switch = TouchpadToggle::Share;
		let mut h = Harness::new(config);
		let info = GamepadInfo::from_bytes(&[0, family, 0x08, 0, 0, 0, 0, 0]).unwrap();
		h.arrival(&info);
		h.buttons(0, 1, unrelated);
		h.advance(500);
		h.buttons(0, 1, 0);
		assert!(!h.touch(Down, 1, 0.5, 0.5));
		assert_eq!(h.buttons(0, 1, share).button_flags(), share);
		h.advance(500);
		h.buttons(0, 1, 0);
		assert!(h.touch(Move, 1, 0.5, 0.5));
	}
}

#[test]
fn stick_click_chord_requires_both_buttons_and_rearms_after_both_are_released() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_mode = TouchpadMode::Native;
	config.touchpad.touchpad_options_switch = TouchpadToggle::L3R3;
	let mut h = Harness::new(config);
	h.announce_touchpad(0);
	let l3 = buttons::LEFT_STICK;
	let r3 = buttons::RIGHT_STICK;
	h.buttons(0, 1, l3);
	h.advance(500);
	assert_eq!(h.buttons(0, 1, l3 | r3).button_flags(), l3 | r3);
	h.advance(499);
	h.buttons(0, 1, r3);

	h.buttons(0, 1, l3 | r3);
	h.advance(800);
	h.buttons(0, 1, 0);
	assert!(h.touch(Down, 1, 0.5, 0.5), "release both before starting another hold");
	h.buttons(0, 1, l3 | r3);
	assert!(h.advance(500)[0].cancel_native_touch);
	h.buttons(0, 1, l3);
	assert!(!h.touch(Move, 1, 0.6, 0.6));
}

#[test]
fn leaving_both_releases_only_the_mouse_side_of_a_native_press() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_mode = TouchpadMode::Both;
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	h.announce_touchpad(0);

	assert_eq!(h.buttons(0, 1, buttons::TOUCHPAD).button_flags(), buttons::TOUCHPAD);
	assert_eq!(h.drain(), [(0x110, true)]);
	h.buttons(0, 1, buttons::START | buttons::TOUCHPAD);
	h.advance(500);
	let native = h.buttons(0, 1, buttons::TOUCHPAD);
	assert_eq!(native.button_flags(), buttons::TOUCHPAD);
	assert_eq!(h.drain(), [(0x110, false)]);
}

#[test]
fn pointer_recovers_after_repeated_jittery_taps_and_interleaved_moves() {
	for mode in [TouchpadMode::Mouse, TouchpadMode::Both] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = mode;
		let mut h = Harness::new(config);
		for i in 0..12 {
			h.touch(Down, 0, 0.25, 0.25);
			h.touch(Down, 1, 0.5, 0.25);
			for _ in 0..3 {
				h.touch(Move, 0, 0.26, 0.25);
				h.touch(Move, 0, 0.25, 0.25);
			}
			h.touch(Up, i % 2, 0.0, 0.0);
			h.touch(Up, 1 - i % 2, 0.0, 0.0);
			h.advance(100);
			assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);
			h.touch(Move, 0, 0.25, 0.5);
			h.touch(Move, 1, 0.5, 0.25);
			h.touch(Move, 1, 0.5, 0.25);
			h.touch(Move, 0, 0.5, 0.5);
			assert!(matches!(
				h.events.try_recv().unwrap(),
				CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
			));
		}
	}
}

#[test]
fn unchanged_second_contact_cannot_keep_scroll_active_indefinitely() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 0, 0.25, 0.5);
	h.touch(Down, 1, 0.5, 0.5);
	h.touch(Up, 0, 0.0, 0.0);
	h.advance(100);
	h.touch(Down, 0, 0.25, 0.5);
	for _ in 0..3 {
		h.advance(100);
		h.touch(Move, 1, 0.5, 0.5);
	}
	h.touch(Move, 0, 0.5, 0.5);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
	));
}

#[test]
fn next_stroke_is_independent_of_two_finger_travel_and_release_order() {
	for travel in [0.0, 0.035, 0.25] {
		for first in [0, 1] {
			let mut h = Harness::new(mouse_mode());
			h.touch(Down, 0, 0.25, 0.25);
			h.touch(Down, 1, 0.75, 0.25);
			h.touch(Move, 0, 0.25, 0.25 + travel);
			if travel == 0.25 {
				assert!(matches!(
					h.events.try_recv(),
					Ok(CaptureInputEvent::ScrollVertical { .. })
				));
			}
			h.advance(250);
			h.touch(Up, first, 0.0, 0.0);
			h.touch(Down, first, 0.25, 0.5);
			h.touch(Up, 1 - first, 0.0, 0.0);
			h.touch(Move, first, 0.5, 0.5);
			assert!(matches!(
				h.events.try_recv(),
				Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
			));
			h.touch(Up, first, 0.0, 0.0);
			h.advance(100);
			assert!(h.drain().is_empty());
		}
	}
}

#[test]
fn movement_without_down_recovers_after_scroll_release_or_cancel() {
	for end in [Up, Cancel, HoverLeave] {
		let mut h = Harness::new(mouse_mode());
		h.touch(Down, 0, 0.25, 0.25);
		h.touch(Down, 1, 0.75, 0.25);
		h.touch(Move, 1, 0.75, 0.5);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::ScrollVertical { .. })
		));
		h.touch(end, 0, 0.0, 0.0);
		h.touch(end, 1, 0.0, 0.0);
		h.touch(Move, 0, 0.25, 0.5);
		h.touch(Move, 0, 0.5, 0.5);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
		));
	}
}

#[test]
fn a_stationary_finger_keeps_the_scroll_route_until_release() {
	for mode in [TouchpadMode::Mouse, TouchpadMode::Both] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = mode;
		let mut h = Harness::new(config);
		h.touch(Down, 0, 0.25, 0.125);
		h.touch(Down, 1, 0.5, 0.125);
		for step in 2..=7 {
			h.advance(200);
			h.touch(Move, 0, 0.25, step as f32 / 8.0);
			assert!(matches!(
				h.events.try_recv().unwrap(),
				CaptureInputEvent::ScrollVertical { amount: -60 }
			));
		}
		h.touch(Up, 0, 0.0, 0.0);
		h.touch(Up, 1, 0.0, 0.0);
		h.touch(Down, 1, 0.25, 0.25);
		h.touch(Move, 1, 0.5, 0.25);
		assert!(matches!(
			h.events.try_recv().unwrap(),
			CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
		));
	}
}

#[test]
fn a_fresh_stroke_after_a_partial_tap_does_not_scroll() {
	let mut h = Harness::new(mouse_mode());
	for id in [0, 1, 0, 1] {
		h.touch(Down, 0, 0.25, 0.5);
		h.touch(Down, 1, 0.75, 0.5);
		h.touch(Up, id, 0.0, 0.0);
		h.touch(Down, id, 0.25, 0.25);
		h.touch(Move, id, 0.5, 0.25);
		assert!(matches!(
			h.events.try_recv().unwrap(),
			CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 }
		));
		h.touch(Up, 1 - id, 0.0, 0.0);
		h.touch(Up, id, 0.0, 0.0);
	}
}

#[test]
fn two_finger_motion_scrolls_both_axes_without_tap_or_pointer_jump() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 1, 0.25, 0.25);
	h.touch(Down, 2, 0.5, 0.5);
	h.touch(Move, 1, 0.375, 0.375);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::ScrollHorizontal { amount: 60 }
	));
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::ScrollVertical { amount: -60 }
	));
	h.touch(Move, 2, 0.5, 0.625);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::ScrollVertical { amount: -60 }
	));
	h.touch(Up, 2, 0.5, 0.625);
	h.touch(Move, 1, 0.75, 0.75);
	assert!(h.events.try_recv().is_err(), "the first move reanchors the pointer");
	h.touch(Move, 1, 0.875, 0.75);
	assert!(matches!(
		h.events.try_recv().unwrap(),
		CaptureInputEvent::MouseMoveRelative { dx: 100, dy: 0 }
	));
	h.touch(Up, 1, 0.75, 0.75);
	h.advance(100);
	assert!(h.drain().is_empty());
}

#[test]
fn disabling_scroll_leaves_two_finger_tap_available() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_scroll = TouchpadGesture::Off;
	let mut h = Harness::new(config);
	h.touch(Down, 1, 0.25, 0.25);
	h.touch(Down, 2, 0.5, 0.5);
	h.touch(Up, 1, 0.25, 0.25);
	h.touch(Up, 2, 0.5, 0.5);
	h.advance(100);
	assert_eq!(h.drain(), [(0x111, true), (0x111, false)]);
	h.touch(Down, 1, 0.25, 0.25);
	h.touch(Down, 2, 0.5, 0.5);
	h.touch(Move, 1, 0.375, 0.375);
	assert!(h.events.try_recv().is_err());
}

#[test]
fn movement_during_a_staggered_lift_cannot_pair_with_the_next_stroke() {
	for first in [0, 1] {
		let mut h = Harness::new(mouse_mode());
		h.touch(Down, 0, 0.25, 0.25);
		h.advance(35);
		h.touch(Down, 1, 0.75, 0.25);
		h.touch(Move, 0, 0.25, 0.5);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::ScrollVertical { .. })
		));
		h.touch(Up, first, 0.5, 0.5);
		h.touch(Move, 1 - first, 0.75, 0.625);
		h.advance(80);
		h.touch(Down, first, 0.25, 0.25);
		h.touch(Move, first, 0.5, 0.25);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
		));
	}
}

#[test]
fn neutral_report_before_resume_announcement_rearms_the_shortcut() {
	for (shortcut, flags) in [
		(TouchpadToggle::Options, buttons::START),
		(TouchpadToggle::Share, buttons::BACK),
		(TouchpadToggle::L3R3, buttons::LEFT_STICK | buttons::RIGHT_STICK),
	] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_mode = TouchpadMode::Both;
		config.touchpad.touchpad_options_switch = shortcut;
		let mut h = Harness::new(config);
		h.announce_touchpad(0);
		h.buttons(0, 1, flags);
		assert_eq!(h.advance(500).len(), 1);
		h.reset();
		h.buttons(0, 1, 0);
		h.announce_touchpad(0);
		h.buttons(0, 1, flags);
		assert_eq!(h.advance(500).len(), 1);
		assert!(!h.touch(Down, 0, 0.25, 0.25));
	}
}

#[test]
fn repeated_down_in_a_full_pair_starts_a_fresh_stroke() {
	let mut h = Harness::new(mouse_mode());
	h.touch(Down, 0, 0.25, 0.25);
	h.touch(Down, 1, 0.75, 0.25);
	h.touch(Down, 0, 0.25, 0.25);
	h.touch(Move, 0, 0.5, 0.25);
	assert!(matches!(
		h.events.try_recv(),
		Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
	));
}

#[test]
fn continuous_controller_reports_after_two_finger_input_keep_the_original_hold_deadline() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_mode = TouchpadMode::Both;
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	for _ in 0..3 {
		h.reset();
		h.announce_touchpad(0);
		h.buttons(0, 1, 0);
		h.touch(Down, 0, 0.25, 0.25);
		h.touch(Down, 1, 0.75, 0.25);
		h.touch(Move, 0, 0.25, 0.5);
		h.touch(Move, 1, 0.75, 0.5);
		h.touch(Up, 0, 0.5, 0.5);
		h.touch(Up, 1, 0.5, 0.5);
		h.touch(Down, 0, 0.25, 0.25);
		for n in 0..50 {
			h.touch(Move, 0, 0.25 + n as f32 * 0.01, 0.25);
			h.buttons(0, 1, buttons::START);
			assert_eq!(h.advance(10).len(), usize::from(n == 49));
		}
		h.buttons(0, 1, 0);
	}
}

#[test]
fn moving_contact_rejoins_scroll_when_the_other_finger_returns() {
	for lifted in [0, 1] {
		let mut h = Harness::new(mouse_mode());
		let held = 1 - lifted;
		h.touch(Down, held, 0.25, 0.25);
		h.touch(Down, lifted, 0.75, 0.25);
		h.touch(Move, held, 0.25, 0.375);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::ScrollVertical { .. })
		));
		h.touch(Up, lifted, 0.5, 0.5);
		h.advance(75);
		h.touch(Down, lifted, 0.75, 0.375);
		h.touch(Move, lifted, 0.75, 0.38);
		h.advance(15);
		h.touch(Move, held, 0.25, 0.5);
		h.touch(Move, lifted, 0.75, 0.5);
		h.advance(100);
		for _ in 0..2 {
			assert!(matches!(
				h.events.try_recv(),
				Ok(CaptureInputEvent::ScrollVertical { .. })
			));
		}
		h.touch(Up, lifted, 0.5, 0.5);
		h.touch(Up, held, 0.5, 0.5);
		h.touch(Down, held, 0.25, 0.25);
		h.touch(Move, held, 0.5, 0.25);
		assert!(matches!(
			h.events.try_recv(),
			Ok(CaptureInputEvent::MouseMoveRelative { dx: 200, dy: 0 })
		));
	}
}

#[test]
fn options_can_be_reported_as_home_when_share_is_held_from_startup() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	h.arrival(&info);
	h.buttons(0, 1, 0);
	h.buttons(0, 1, buttons::BACK);
	h.buttons(0, 1, buttons::BACK | buttons::HOME);
	assert!(h.advance(600).is_empty());
	h.buttons(0, 1, buttons::BACK);
	assert!(h.advance(1400).is_empty());
	for _ in 0..2 {
		let chord = buttons::BACK | buttons::HOME;
		assert_eq!(h.buttons(0, 1, chord).button_flags(), buttons::START);
		assert!(h.advance(499).is_empty());
		assert_eq!(h.advance(1).len(), 1);
		assert!(h.advance(500).is_empty());
		h.buttons(0, 1, buttons::BACK);
	}
	h.reset();
	h.arrival(&info);
	h.buttons(0, 1, 0);
	h.buttons(0, 1, buttons::START);
	assert_eq!(h.advance(500).len(), 1);
}

#[test]
fn home_and_deliberate_share_chords_are_not_options() {
	for (family, home, prefix) in [
		(2, 4, vec![buttons::BACK]),
		(1, 0, vec![buttons::BACK]),
		(2, 0, vec![0, buttons::BACK]),
		(2, 0, vec![buttons::BACK, 0, buttons::BACK]),
		(2, 0, vec![buttons::START, 0, buttons::BACK]),
	] {
		let mut config = mouse_mode();
		config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
		let mut h = Harness::new(config);
		let info = GamepadInfo::from_bytes(&[0, family, 8, 0, 0x30, home, 0, 0]).unwrap();
		h.arrival(&info);
		h.buttons(0, 1, 0);
		for flags in prefix {
			h.buttons(0, 1, flags);
		}
		h.advance(3000);
		for flags in [
			buttons::BACK | buttons::HOME,
			buttons::HOME,
			buttons::BACK | buttons::START,
		] {
			h.buttons(0, 1, flags);
			assert!(h.advance(600).is_empty());
			h.buttons(0, 1, 0);
		}
	}
}

#[test]
fn disconnect_chord_cancels_inferred_options_without_consuming_buttons() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	h.arrival(&info);
	h.buttons(0, 1, 0);
	h.buttons(0, 1, buttons::BACK);
	h.advance(3000);
	let translated = buttons::BACK | buttons::HOME;
	h.buttons(0, 1, translated);
	h.advance(200);
	let shoulders = buttons::LEFT_SHOULDER | buttons::RIGHT_SHOULDER;
	for flags in [translated | shoulders, buttons::BACK | buttons::START | shoulders] {
		assert_eq!(h.buttons(0, 1, flags).button_flags(), flags);
		assert!(h.advance(600).is_empty());
	}
	h.buttons(0, 1, 0);
	h.buttons(0, 1, buttons::START);
	assert_eq!(h.advance(500).len(), 1);
}

#[test]
fn first_options_after_resume_can_arrive_as_back_and_home_together() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
	let mut h = Harness::new(config);
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	let chord = buttons::BACK | buttons::HOME;
	for durations in [[1951, 1617, 1590], [1891, 1513, 1394]] {
		h.reset();
		h.arrival(&info);
		h.buttons(0, 1, 0);
		h.advance(3304);
		for duration in durations {
			assert_eq!(h.buttons(0, 1, chord).button_flags(), buttons::START);
			assert!(h.advance(499).is_empty());
			assert_eq!(h.advance(1).len(), 1);
			assert!(h.advance(duration - 500).is_empty());
			h.buttons(0, 1, buttons::BACK);
			assert!(h.advance(1800).is_empty());
		}
		h.buttons(0, 1, 0);
		h.buttons(0, 1, chord);
		assert!(h.advance(600).is_empty(), "Back was released");
		h.buttons(0, 1, 0);
		h.buttons(0, 1, buttons::START);
		assert_eq!(h.advance(500).len(), 1);
		h.buttons(0, 1, 0);
	}
}

#[test]
fn neutral_first_share_report_does_not_invent_a_press_or_hide_the_next_share() {
	let mut h = Harness::new(mouse_mode());
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	h.arrival(&info);
	for flags in [0, 0, buttons::BACK, 0, buttons::START, 0] {
		let mut report = h.buttons(0, 1, flags);
		if let Some(at) = h.buttons_state.deadline() {
			report = h.buttons_state.due(at).unwrap();
		}
		assert_eq!(report.button_flags(), flags);
		h.advance(150);
	}
}

#[test]
fn options_translation_is_local_to_the_announced_controller_and_owner() {
	let mut h = Harness::new(mouse_mode());
	let ds4 = |index| GamepadInfo::from_bytes(&[index, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	h.arrival(&ds4(0));
	h.arrival(&ds4(1));
	let chord = buttons::BACK | buttons::HOME;
	assert_eq!(h.buttons(0, 3, chord).button_flags(), buttons::START);
	assert_eq!(h.buttons(1, 3, buttons::BACK).button_flags(), 0);
	let at = h.buttons_state.deadline().unwrap();
	let delayed = h.buttons_state.due(at).unwrap();
	assert_eq!((delayed.index, delayed.button_flags()), (1, buttons::BACK));
	h.arrival(&ds4(0));
	assert_eq!(h.buttons(0, 3, buttons::BACK).button_flags(), 0);
	h.buttons(1, 2, 0);
	assert_eq!(h.buttons(0, 3, chord).button_flags(), chord);
	h.arrival(&ds4(0));
	assert_eq!(h.buttons(0, 3, chord).button_flags(), buttons::START);
	h.reset();
	assert_eq!(h.buttons(0, 1, chord).button_flags(), chord);
}

#[test]
fn first_share_with_cross_is_filtered_through_release_and_rearmed_on_resume() {
	let mut config = mouse_mode();
	config.touchpad.touchpad_options_switch = TouchpadToggle::Share;
	let mut h = Harness::new(config);
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	for _ in 0..2 {
		h.reset();
		h.arrival(&info);
		h.buttons(0, 1, 0);
		let cross = buttons::A;
		assert_eq!(h.buttons(0, 1, buttons::BACK | cross).button_flags(), cross);
		assert_eq!(h.buttons(0, 1, buttons::BACK).button_flags(), 0);
		assert!(h.advance(700).is_empty());
		assert_eq!(
			h.buttons(0, 1, buttons::BACK | buttons::HOME).button_flags(),
			buttons::START
		);
		h.buttons(0, 1, 0);
		let genuine = buttons::BACK | cross;
		assert_eq!(h.buttons(0, 1, genuine).button_flags(), genuine);
		assert_eq!(h.advance(500).len(), 1);
		h.buttons(0, 1, 0);
	}
}

#[test]
fn only_simultaneous_first_share_edges_are_filtered() {
	let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
	for (previous, current, expected) in [
		(buttons::A, buttons::A | buttons::BACK, buttons::A | buttons::BACK),
		(
			buttons::A,
			buttons::A | buttons::B | buttons::BACK,
			buttons::A | buttons::B,
		),
		(0, buttons::BACK, buttons::BACK),
		(0, buttons::BACK | buttons::START, buttons::BACK | buttons::START),
		(
			0,
			buttons::BACK | buttons::LEFT_SHOULDER | buttons::RIGHT_SHOULDER,
			buttons::BACK | buttons::LEFT_SHOULDER | buttons::RIGHT_SHOULDER,
		),
	] {
		let mut h = Harness::new(mouse_mode());
		h.arrival(&info);
		h.buttons(0, 1, previous);
		let mut report = h.buttons(0, 1, current);
		if let Some(at) = h.buttons_state.deadline() {
			report = h.buttons_state.due(at).unwrap();
		}
		assert_eq!(report.button_flags(), expected);
	}
}
