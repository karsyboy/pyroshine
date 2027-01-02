//! Input event processing for the compositor.
//!
//! Input events from the Moonlight control stream and the sandbox's uinput
//! proxy are sent to the compositor via a `calloop::channel`. The compositor
//! injects them directly into the Smithay `Seat` — no libei or EIS socket needed.

use std::collections::{BTreeSet, HashMap};

use smithay::backend::input::{
	Axis, ButtonState, InputTime, KeyState, TabletToolCapabilities, TabletToolDescriptor, TabletToolType, TouchSlot,
};
use smithay::desktop::WindowSurfaceType;
use smithay::input::SeatHandler;
use smithay::input::keyboard::{FilterResult, KeyboardHandle, KeyboardSource, Keycode};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent};
use smithay::input::tablet::tool::{
	AxisFrame as TabletAxisFrame, ButtonEvent as TabletButtonEvent, DownEvent as TabletDownEvent,
	MotionEvent as TabletMotionEvent, ProximityInEvent, ProximityOutEvent, TabletToolHandle, UpEvent as TabletUpEvent,
};
use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait};
use smithay::input::touch::{DownEvent as TouchDownEvent, MotionEvent as TouchMotionEvent, UpEvent as TouchUpEvent};
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use smithay::wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint};
use smithay::wayland::seat::WaylandFocus;

use crate::session::capture::input::{CaptureInputEvent, SandboxInputEvent, SandboxInputMessage};
use crate::session::compositor::state::{MoonshineCompositor, PointerSceneMapping};

/// The seat combines multiple input sources. A key/button is released only
/// after its last owner releases it, including on device removal or client reset.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum HeldInput {
	Key(u32),
	Button(u32),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum InputSource {
	Remote,
	Sandbox(u64),
}

/// The virtual pen tablet.
pub(super) struct PenState {
	pub(super) tablet: TabletDescriptor,
	/// The tool in proximity, as the client numbers tool kinds.
	tool: Option<u8>,
	/// The client's last button mask.
	buttons: u8,
	/// The tip touches the surface.
	down: bool,
}

impl PenState {
	pub(super) fn new() -> Self {
		Self {
			tablet: TabletDescriptor {
				name: "Moonlight Pen".to_owned(),
				usb_id: None,
				syspath: None,
			},
			tool: None,
			buttons: 0,
			down: false,
		}
	}
}

#[derive(Default)]
pub(super) struct InputSources {
	held: HashMap<HeldInput, BTreeSet<InputSource>>,
}

impl InputSources {
	/// Returns true only for the first press and the last release.
	fn update(&mut self, source: InputSource, input: HeldInput, pressed: bool) -> bool {
		if pressed {
			let owners = self.held.entry(input).or_default();
			let first = owners.is_empty();
			owners.insert(source);
			first
		} else {
			let Some(owners) = self.held.get_mut(&input) else {
				return false;
			};
			if !owners.remove(&source) || !owners.is_empty() {
				return false;
			}
			self.held.remove(&input);
			true
		}
	}

	fn release(&mut self, source: InputSource) -> Vec<HeldInput> {
		self.release_matching(|owner| owner == source)
	}

	fn release_sandbox(&mut self) -> Vec<HeldInput> {
		self.release_matching(|owner| matches!(owner, InputSource::Sandbox(_)))
	}

	fn release_matching(&mut self, matches: impl Fn(InputSource) -> bool) -> Vec<HeldInput> {
		let mut released = Vec::new();
		self.held.retain(|input, owners| {
			owners.retain(|owner| !matches(*owner));
			if owners.is_empty() {
				released.push(*input);
				false
			} else {
				true
			}
		});
		released.sort_unstable();
		released
	}
}

fn held_event(input: HeldInput, pressed: bool) -> CaptureInputEvent {
	match (input, pressed) {
		(HeldInput::Key(keycode), true) => CaptureInputEvent::KeyDown { keycode },
		(HeldInput::Key(keycode), false) => CaptureInputEvent::KeyUp { keycode },
		(HeldInput::Button(button), true) => CaptureInputEvent::MouseButtonDown { button },
		(HeldInput::Button(button), false) => CaptureInputEvent::MouseButtonUp { button },
	}
}

fn update_held(state: &mut MoonshineCompositor, source: InputSource, input: HeldInput, pressed: bool) {
	if state.input_sources.update(source, input, pressed) {
		inject_input(held_event(input, pressed), state);
	}
}

fn release_source(state: &mut MoonshineCompositor, source: InputSource) {
	let released = state.input_sources.release(source);
	inject_releases(state, released);
}

fn inject_releases(state: &mut MoonshineCompositor, released: Vec<HeldInput>) {
	for input in released {
		inject_input(held_event(input, false), state);
	}
}

/// Route input from the control stream or the session's uinput proxy into the
/// same Smithay seat, preserving independent key/button ownership.
pub(crate) fn process_input(event: CaptureInputEvent, state: &mut MoonshineCompositor) {
	use CaptureInputEvent as Event;
	match event {
		Event::KeyDown { keycode } => update_held(state, InputSource::Remote, HeldInput::Key(keycode), true),
		Event::KeyUp { keycode } => update_held(state, InputSource::Remote, HeldInput::Key(keycode), false),
		Event::MouseButtonDown { button } => update_held(state, InputSource::Remote, HeldInput::Button(button), true),
		Event::MouseButtonUp { button } => update_held(state, InputSource::Remote, HeldInput::Button(button), false),
		Event::Reset { .. } => {
			// Release what the seat records for the client rather than the
			// control stream's list: a key also held by a sandbox device stays down.
			release_source(state, InputSource::Remote);
			inject_input(event, state);
		},
		Event::SandboxInputReady(queue) => {
			// Keep the mailbox pending until the end of this dispatch. A busy
			// proxy cannot refill it and post another wake while calloop drains
			// the input channel, or monopolize the loop with repeated batches.
			state.handle.insert_idle(move |state| {
				for message in queue.take() {
					process_sandbox_input(message, state);
				}
				let _ = state.display_handle.flush_clients();
			});
		},
		_ => inject_input(event, state),
	}
}

fn process_sandbox_input(message: SandboxInputMessage, state: &mut MoonshineCompositor) {
	use CaptureInputEvent as Event;
	match message {
		SandboxInputMessage::Removed { device } => release_source(state, InputSource::Sandbox(device)),
		SandboxInputMessage::ResetAll => {
			let released = state.input_sources.release_sandbox();
			inject_releases(state, released);
		},
		SandboxInputMessage::Frame { device, events } => {
			let source = InputSource::Sandbox(device);
			for event in events {
				match event {
					SandboxInputEvent::Key { code, pressed } => {
						update_held(state, source, HeldInput::Key(code), pressed)
					},
					SandboxInputEvent::Button { code, pressed } => {
						update_held(state, source, HeldInput::Button(code), pressed)
					},
					SandboxInputEvent::Relative { dx, dy } => inject_input(Event::MouseMoveRelative { dx, dy }, state),
					SandboxInputEvent::Absolute { x, y } => inject_input(
						Event::MouseMoveAbsolute {
							x,
							y,
							screen_width: i16::MAX,
							screen_height: i16::MAX,
						},
						state,
					),
					SandboxInputEvent::Scroll { horizontal, amount } => inject_input(
						if horizontal {
							Event::ScrollHorizontal { amount }
						} else {
							Event::ScrollVertical { amount }
						},
						state,
					),
				}
			}
		},
	}
}

/// The surface under a point, and its origin.
pub(super) type SurfaceUnder = Option<(<MoonshineCompositor as SeatHandler>::PointerFocus, Point<f64, Logical>)>;

/// Inject already-routed input on the compositor's calloop thread.
fn inject_input(event: CaptureInputEvent, state: &mut MoonshineCompositor) {
	use CaptureInputEvent as Event;
	let time = InputTime::from_millis(state.clock.now().as_millis());
	match event {
		Event::SandboxInputReady(_) => unreachable!("process_input drains the sandbox mailbox"),
		// Held keys and buttons were released by `process_input`.
		Event::Reset { ready, .. } => {
			state.pending_text.clear();
			cancel_touches(state);
			release_pen(state, time);
			let _ = ready.send(());
		},
		Event::KeyboardLayout(layout) => state.follow_client_keyboard(layout.as_ref()),
		Event::DisplayLuminance(display) => {
			if let Some(color_management) = &mut state.color_management
				&& color_management.show_on(display)
			{
				// Also a picture that stands still goes out with the new range.
				state.screen_dirty = true;
			}
		},
		Event::KeyDown { keycode } => key(state, keycode, KeyState::Pressed, time),
		Event::KeyUp { keycode } => key(state, keycode, KeyState::Released, time),
		Event::TypeText { text } => {
			if state.pending_text.len() < MAX_PENDING_TEXT {
				state.pending_text.push_str(&text);
				if state.pending_text.len() >= MAX_PENDING_TEXT {
					tracing::warn!("Clipboard text exceeds {MAX_PENDING_TEXT} bytes, ignoring the rest.");
				}
			}
		},
		Event::TouchDown { slot, x, y } => {
			let location = normalized_pointer_location(state, x, y);
			let under = find_surface_at(state, location);
			let event = TouchDownEvent {
				slot: TouchSlot::from(Some(slot)),
				location,
				serial: SERIAL_COUNTER.next_serial(),
				time,
			};
			if let Some(touch) = state.seat.get_touch() {
				touch.down(state, under, &event);
				touch.frame(state);
			}
		},
		Event::TouchMove { slot, x, y } => {
			let location = normalized_pointer_location(state, x, y);
			let under = find_surface_at(state, location);
			let event = TouchMotionEvent {
				slot: TouchSlot::from(Some(slot)),
				location,
				time,
			};
			if let Some(touch) = state.seat.get_touch() {
				touch.motion(state, under, &event);
				touch.frame(state);
			}
		},
		Event::TouchUp { slot } => {
			let event = TouchUpEvent {
				slot: TouchSlot::from(Some(slot)),
				serial: SERIAL_COUNTER.next_serial(),
				time,
			};
			if let Some(touch) = state.seat.get_touch() {
				touch.up(state, &event);
				touch.frame(state);
			}
		},
		Event::TouchCancelAll => cancel_touches(state),
		pointer => {
			// Pointer use activates the fallback cursor; it never overrides an app hide.
			state.cursor.activate_pointer();
			state.cursor_changed();
			inject_pointer(pointer, state, time);
		},
	}
}

/// Mouse and pen events.
fn inject_pointer(event: CaptureInputEvent, state: &mut MoonshineCompositor, time: InputTime) {
	use CaptureInputEvent as Event;
	match event {
		Event::MouseMoveAbsolute {
			x,
			y,
			screen_width,
			screen_height,
		} => move_to(state, (x, y), (screen_width, screen_height), time),
		Event::MouseMoveRelative { dx, dy } => move_by(state, dx, dy, time),
		Event::MouseButtonDown { button } => pointer_button(state, button, ButtonState::Pressed, time),
		Event::MouseButtonUp { button } => pointer_button(state, button, ButtonState::Released, time),
		// Wayland's vertical axis points down.
		Event::ScrollVertical { amount } => scroll(state, Axis::Vertical, -i32::from(amount), time),
		Event::ScrollHorizontal { amount } => scroll(state, Axis::Horizontal, i32::from(amount), time),
		Event::Pen {
			event_kind,
			tool_kind,
			buttons,
			x,
			y,
			pressure_or_distance,
			rotation,
			tilt,
			barrel_roll,
		} => {
			let input = PenInput {
				event_kind,
				tool_kind,
				buttons,
				x,
				y,
				pressure_or_distance,
				rotation,
				tilt,
				barrel_roll,
			};
			process_pen_input(state, input, SERIAL_COUNTER.next_serial(), time);
		},
		_ => {},
	}
}

fn cancel_touches(state: &mut MoonshineCompositor) {
	if let Some(touch) = state.seat.get_touch() {
		touch.cancel(state);
	}
}

/// `keycode` is a Linux input event code; XKB key codes are eight higher.
fn key(state: &mut MoonshineCompositor, keycode: u32, pressed: KeyState, time: InputTime) {
	tracing::trace!(target: "input", "Key {pressed:?}: {keycode}");
	if let Some(keyboard) = state.seat.get_keyboard() {
		let serial = SERIAL_COUNTER.next_serial();
		keyboard.input::<(), _>(state, Keycode::from(keycode + 8), pressed, serial, time, |_, _, _| {
			FilterResult::Forward
		});
	}
}

fn pointer_button(state: &mut MoonshineCompositor, button: u32, pressed: ButtonState, time: InputTime) {
	tracing::trace!(target: "input", "Mouse button {pressed:?}: {button:#x}");
	let pointer = state.seat.get_pointer().expect("pointer should exist");
	let event = ButtonEvent {
		serial: SERIAL_COUNTER.next_serial(),
		time,
		button,
		state: pressed,
	};
	pointer.button(state, &event);
	pointer.frame(state);
}

/// `v120` is the distance in 120ths of a wheel detent.
fn scroll(state: &mut MoonshineCompositor, axis: Axis, v120: i32, time: InputTime) {
	tracing::trace!(target: "input", "Scroll {axis:?}: {v120}");
	/// Distance of one detent in surface coordinates, as other compositors use.
	const DETENT: f64 = 15.0;
	let pointer = state.seat.get_pointer().expect("pointer should exist");
	let frame = AxisFrame::new(time)
		.value(axis, f64::from(v120) / 120.0 * DETENT)
		.v120(axis, v120);
	pointer.axis(state, frame);
	pointer.frame(state);
}

/// Move the pointer to a position on the client's screen.
fn move_to(state: &mut MoonshineCompositor, (x, y): (i16, i16), screen: (i16, i16), time: InputTime) {
	tracing::trace!(target: "input", "Mouse absolute: ({x}, {y}) screen: ({}x{})", screen.0, screen.1);
	let output = state.output_rect().size;
	let scale = |position: i16, screen: i16, output: i32| {
		if screen > 0 {
			f64::from(position) / f64::from(screen) * f64::from(output)
		} else {
			f64::from(position)
		}
	};
	let position = Point::from((scale(x, screen.0, output.w), scale(y, screen.1, output.h)));
	// Input is in output coordinates; the scene may be scaled.
	let mapping = state.pointer_scene_mapping();
	state.cursor_position = mapping.position(position);
	clamp_cursor(state, &mapping);
	let under = find_surface_under(state);
	pointer_motion(state, under, time);
}

fn move_by(state: &mut MoonshineCompositor, dx: i16, dy: i16, time: InputTime) {
	tracing::trace!(target: "input", "Mouse relative: ({dx}, {dy})");
	let mapping = state.pointer_scene_mapping();
	let delta = mapping.relative_delta(dx, dy);
	let pointer = state.seat.get_pointer().expect("pointer should exist");
	let under = find_surface_under(state);
	let locked = under.as_ref().is_some_and(|(surface, _)| {
		with_pointer_constraint(surface, &pointer, |constraint| {
			constraint.is_some_and(|constraint| {
				constraint.is_active() && matches!(&*constraint, PointerConstraint::Locked(_))
			})
		})
	});
	let motion = RelativeMotionEvent {
		delta,
		delta_unaccel: delta,
		time,
	};
	pointer.relative_motion(state, under.clone(), &motion);
	state.cursor_position += delta;
	clamp_cursor(state, &mapping);
	if locked {
		pointer.frame(state);
	} else {
		pointer_motion(state, under, time);
	}
}

/// Keep the seat and the rendered cursor at the same position after a scale
/// change, including when the next input is a click without a preceding move.
pub(super) fn refresh_pointer_after_scale(state: &mut MoonshineCompositor) {
	let mapping = state.pointer_scene_mapping();
	clamp_cursor(state, &mapping);
	let time = InputTime::from_millis(state.clock.now().as_millis());
	let under = find_surface_under(state);
	pointer_motion(state, under, time);
}

/// Tell `under` that the pointer is at the cursor position.
fn pointer_motion(state: &mut MoonshineCompositor, under: SurfaceUnder, time: InputTime) {
	let pointer = state.seat.get_pointer().expect("pointer should exist");
	let motion = MotionEvent {
		location: state.cursor_position,
		serial: SERIAL_COUNTER.next_serial(),
		time,
	};
	pointer.motion(state, under, &motion);
	pointer.frame(state);
}

/// Modifier keys used to type a code point through the "Ctrl+Shift+U" Unicode
/// input method. These are xkb keycodes (evdev keycode + 8) for standard keys.
const KEY_LEFTCTRL: u32 = 37; // evdev 29
const KEY_LEFTSHIFT: u32 = 50; // evdev 42
const KEY_U: u32 = 30; // evdev 22
const KEY_ENTER: u32 = 36; // evdev 28

/// Upper bound on queued clipboard text, to bound memory on a huge payload.
const MAX_PENDING_TEXT: usize = 64 * 1024;

/// Number of characters typed per frame tick.
const CHARS_PER_TICK: usize = 8;

/// Type a bounded batch of the queued clipboard text.
///
/// A paste arrives as one `TypeText` event per code point. Injecting each in
/// its own compositor callback (and flushing after every one) backpressures
/// the single calloop thread and starves the frame timer, stalling the stream.
/// Instead the text is queued and typed in bounded batches on successive frame
/// ticks, so the compositor always returns to render between batches.
pub(crate) fn drain_pending_text(state: &mut MoonshineCompositor) {
	if state.pending_text.is_empty() {
		return;
	}

	// Split off at most `CHARS_PER_TICK` characters, on a char boundary, so a
	// Ctrl+Shift+U sequence is never split mid-character.
	let end = state
		.pending_text
		.char_indices()
		.nth(CHARS_PER_TICK)
		.map(|(i, _)| i)
		.unwrap_or(state.pending_text.len());
	let remainder = state.pending_text.split_off(end);
	let batch = std::mem::replace(&mut state.pending_text, remainder);

	tracing::debug!(target: "input", "Typing queued clipboard text.");
	let time = InputTime::from_millis(state.clock.now().as_millis());
	type_text(state, &batch, time);
	let _ = state.display_handle.flush_clients();
}

/// Type `text` by synthesizing the "Ctrl+Shift+U <hex> Enter" Unicode input
/// sequence for each code point.
///
/// This is layout-independent in that it relies on the application's input
/// method (GTK/Qt/IBus) rather than the keyboard layout. It only works in apps
/// that implement that input method; games and bare X11 apps receive the
/// keystrokes literally.
fn type_text(state: &mut MoonshineCompositor, text: &str, time: InputTime) {
	let Some(keyboard) = state.seat.get_keyboard() else {
		return;
	};

	// The normal remote/uinput owners enter Smithay through MAIN. A
	// synthetic modifier or key tap must never release one of those owners.
	let source = KeyboardSource::new_auxiliary();
	for codepoint in text.chars() {
		type_codepoint(state, &keyboard, source, codepoint, time);
	}
}

/// Type a single code point via Ctrl+Shift+U.
fn type_codepoint<D: SeatHandler>(
	state: &mut D,
	keyboard: &KeyboardHandle<D>,
	source: KeyboardSource,
	codepoint: char,
	time: InputTime,
) {
	// Ctrl+Shift+U opens the Unicode input method. The modifiers are released
	// before the hex digits. Other sources retain their held modifiers.
	inject_key(
		state,
		keyboard,
		source,
		Keycode::new(KEY_LEFTCTRL),
		KeyState::Pressed,
		time,
	);
	inject_key(
		state,
		keyboard,
		source,
		Keycode::new(KEY_LEFTSHIFT),
		KeyState::Pressed,
		time,
	);
	tap_key(state, keyboard, source, Keycode::new(KEY_U), time);
	inject_key(
		state,
		keyboard,
		source,
		Keycode::new(KEY_LEFTSHIFT),
		KeyState::Released,
		time,
	);
	inject_key(
		state,
		keyboard,
		source,
		Keycode::new(KEY_LEFTCTRL),
		KeyState::Released,
		time,
	);

	for digit in format!("{:X}", codepoint as u32).chars() {
		tap_key(state, keyboard, source, hex_keycode(digit), time);
	}

	// Enter commits the code point.
	tap_key(state, keyboard, source, Keycode::new(KEY_ENTER), time);
}

/// Map an uppercase hex digit to the xkb keycode of its standard key.
fn hex_keycode(digit: char) -> Keycode {
	let evdev = match digit {
		'0' => 11,
		'1' => 2,
		'2' => 3,
		'3' => 4,
		'4' => 5,
		'5' => 6,
		'6' => 7,
		'7' => 8,
		'8' => 9,
		'9' => 10,
		'A' => 30,
		'B' => 48,
		'C' => 46,
		'D' => 32,
		'E' => 18,
		'F' => 33,
		_ => unreachable!("not a hex digit: {digit}"),
	};
	Keycode::new(evdev + 8)
}

fn tap_key<D: SeatHandler>(
	state: &mut D,
	keyboard: &KeyboardHandle<D>,
	source: KeyboardSource,
	keycode: Keycode,
	time: InputTime,
) {
	inject_key(state, keyboard, source, keycode, KeyState::Pressed, time);
	inject_key(state, keyboard, source, keycode, KeyState::Released, time);
}

pub(super) fn inject_key<D: SeatHandler>(
	state: &mut D,
	keyboard: &KeyboardHandle<D>,
	source: KeyboardSource,
	keycode: Keycode,
	key_state: KeyState,
	time: InputTime,
) {
	keyboard.input_from_source::<(), _>(
		source,
		state,
		keycode,
		key_state,
		SERIAL_COUNTER.next_serial(),
		time,
		|_, _, _| FilterResult::Forward,
	);
}

#[derive(Debug, Clone, Copy)]
struct PenInput {
	event_kind: u8,
	tool_kind: u8,
	buttons: u8,
	x: f32,
	y: f32,
	pressure_or_distance: f32,
	rotation: u16,
	tilt: u8,
	barrel_roll: Option<u16>,
}

const POINTER_EVENT_HOVER: u8 = 0x00;
const POINTER_EVENT_DOWN: u8 = 0x01;
const POINTER_EVENT_UP: u8 = 0x02;
const POINTER_EVENT_MOVE: u8 = 0x03;
const POINTER_EVENT_CANCEL: u8 = 0x04;
const POINTER_EVENT_BUTTON_ONLY: u8 = 0x05;
const POINTER_EVENT_HOVER_LEAVE: u8 = 0x06;
const POINTER_EVENT_CANCEL_ALL: u8 = 0x07;

const PEN_TOOL_ERASER: u8 = 0x02;
const ROTATION_UNKNOWN: u16 = 0xFFFF;
const TILT_UNKNOWN: u8 = 0xFF;

fn pen_tool_descriptor(tool_kind: u8) -> TabletToolDescriptor {
	let is_eraser = tool_kind == PEN_TOOL_ERASER;
	TabletToolDescriptor {
		tool_type: if is_eraser {
			TabletToolType::Eraser
		} else {
			TabletToolType::Pen
		},
		hardware_serial: u64::from(tool_kind),
		hardware_id_wacom: 0,
		capabilities: TabletToolCapabilities::PRESSURE
			| TabletToolCapabilities::DISTANCE
			| TabletToolCapabilities::TILT
			| TabletToolCapabilities::ROTATION,
	}
}

fn get_pen_tool(state: &mut MoonshineCompositor, tool_kind: u8) -> TabletToolHandle<MoonshineCompositor> {
	let tablet_seat = state.seat.tablet_seat();
	let descriptor = pen_tool_descriptor(tool_kind);
	if let Some(tool) = tablet_seat.get_tool(&descriptor) {
		return tool;
	}

	// `add_tool` would keep it from applications.
	let display = state.display_handle.clone();
	tablet_seat.add_wp_tool(state, &display, &descriptor)
}

fn release_pen(state: &mut MoonshineCompositor, time: InputTime) {
	state.pen.down = false;
	let Some(tool_kind) = state.pen.tool.take() else {
		state.pen.buttons = 0;
		return;
	};

	if let Some(tool) = state.seat.tablet_seat().get_tool(&pen_tool_descriptor(tool_kind)) {
		// `proximity_out` internally releases any pressed buttons and lifts the tip.
		tool.proximity_out(
			state,
			&ProximityOutEvent {
				serial: SERIAL_COUNTER.next_serial(),
				time,
			},
		);
	}
	state.pen.buttons = 0;
}

fn sync_pen_buttons(
	state: &mut MoonshineCompositor,
	tool: &TabletToolHandle<MoonshineCompositor>,
	old_buttons: u8,
	new_buttons: u8,
	time: InputTime,
) {
	const BUTTONS: [(u8, u32); 3] = [
		(0x01, 0x14B), // BTN_STYLUS
		(0x02, 0x14C), // BTN_STYLUS2
		(0x04, 0x149), // BTN_STYLUS3
	];

	for (mask, button) in BUTTONS {
		if old_buttons & mask != new_buttons & mask {
			let button_state = if new_buttons & mask != 0 {
				ButtonState::Pressed
			} else {
				ButtonState::Released
			};
			tool.button(
				state,
				&TabletButtonEvent {
					serial: SERIAL_COUNTER.next_serial(),
					button,
					state: button_state,
					time,
				},
			);
		}
	}
}

fn process_pen_input(
	state: &mut MoonshineCompositor,
	event: PenInput,
	serial: smithay::utils::Serial,
	time: InputTime,
) {
	if matches!(
		event.event_kind,
		POINTER_EVENT_CANCEL | POINTER_EVENT_HOVER_LEAVE | POINTER_EVENT_CANCEL_ALL
	) {
		release_pen(state, time);
		return;
	}

	if event.event_kind == POINTER_EVENT_BUTTON_ONLY {
		if let Some(tool_kind) = state.pen.tool {
			let tool = get_pen_tool(state, tool_kind);
			sync_pen_buttons(state, &tool, state.pen.buttons, event.buttons, time);
			state.pen.buttons = event.buttons;
		}
		return;
	}

	if state.pen.tool.is_some_and(|active| active != event.tool_kind) {
		release_pen(state, time);
	}

	let tool = get_pen_tool(state, event.tool_kind);
	let Some(tablet) = state.seat.tablet_seat().get_tablet(&state.pen.tablet) else {
		return;
	};
	let location = normalized_pointer_location(state, event.x, event.y);
	let focus = find_surface_at(state, location);
	state.cursor_position = location;

	if state.pen.tool.is_none() {
		if focus.is_none() {
			return;
		}
		tool.proximity_in(
			state,
			focus.clone(),
			tablet,
			&ProximityInEvent {
				location,
				axis: None,
				serial,
				time,
			},
		);
		state.pen.tool = Some(event.tool_kind);
	}

	let value = event.pressure_or_distance.clamp(0.0, 1.0) as f64;
	let mut axis = TabletAxisFrame::new();
	if event.event_kind == POINTER_EVENT_HOVER {
		axis = axis.distance(value);
	} else {
		axis = axis.pressure(value);
	}

	if event.rotation != ROTATION_UNKNOWN && event.tilt != TILT_UNKNOWN {
		let angle = (event.rotation as f64).to_radians();
		let magnitude = f64::from(event.tilt.min(90));
		axis = axis.tilt(magnitude * angle.sin(), -magnitude * angle.cos());
	}
	if let Some(roll) = event.barrel_roll {
		axis = axis.rotation(roll.into());
	}
	tool.axis(state, axis);

	tool.motion(state, focus, &TabletMotionEvent { location, serial, time });
	sync_pen_buttons(state, &tool, state.pen.buttons, event.buttons, time);
	state.pen.buttons = event.buttons;

	match event.event_kind {
		// A stroke is one contact, however many moves it has.
		POINTER_EVENT_DOWN | POINTER_EVENT_MOVE if !state.pen.down => {
			state.pen.down = true;
			tool.down(
				state,
				&TabletDownEvent {
					serial: SERIAL_COUNTER.next_serial(),
					time,
				},
			);
		},
		POINTER_EVENT_UP if state.pen.down => {
			state.pen.down = false;
			tool.up(
				state,
				&TabletUpEvent {
					serial: SERIAL_COUNTER.next_serial(),
					time,
				},
			);
		},
		_ => {},
	}

	tool.frame(state, time);
}

fn normalized_pointer_location(state: &MoonshineCompositor, x: f32, y: f32) -> Point<f64, Logical> {
	let output_size = state.output_rect().size;
	let max_x = output_size.w.saturating_sub(1).max(0) as f64;
	let max_y = output_size.h.saturating_sub(1).max(0) as f64;
	Point::from((x.clamp(0.0, 1.0) as f64 * max_x, y.clamp(0.0, 1.0) as f64 * max_y))
}

/// Clamp the scene-space pointer to the visible output, expanded to include
/// the override window's geometry if one is active.
fn clamp_cursor(state: &mut MoonshineCompositor, mapping: &PointerSceneMapping) {
	// Both the pointer and the bounds must use scene coordinates. The
	// output can cover an entire game buffer larger than the current mode.
	let (first, last) = mapping.bounds(state.output_rect().size);
	let (mut min_x, mut min_y, mut max_x, mut max_y) = (first.x, first.y, last.x, last.y);

	// Expand bounds to include the override window's geometry if active.
	// This allows the cursor to move within the dropdown area.
	if let Some(ref override_win) = state.focus.override_window
		&& let Some(geo) = state.space.element_geometry(override_win)
	{
		let override_min_x = geo.loc.x as f64;
		let override_min_y = geo.loc.y as f64;
		let override_max_x = (geo.loc.x + geo.size.w - 1) as f64;
		let override_max_y = (geo.loc.y + geo.size.h - 1) as f64;
		min_x = min_x.min(override_min_x);
		min_y = min_y.min(override_min_y);
		max_x = max_x.max(override_max_x);
		max_y = max_y.max(override_max_y);
	}

	state.cursor_position.x = state.cursor_position.x.clamp(min_x, max_x);
	state.cursor_position.y = state.cursor_position.y.clamp(min_y, max_y);
}

/// Find the Wayland surface under the current cursor position.
///
/// Priority order:
/// 1. An interactive Steam input-focus window, then a dropdown (override
///    window), when they accept pointer input.
/// 2. The topmost actual scene surface accepting input.
pub(super) fn find_surface_under(state: &MoonshineCompositor) -> SurfaceUnder {
	find_surface_at(state, state.cursor_position)
}

fn find_surface_at(state: &MoonshineCompositor, position: Point<f64, Logical>) -> SurfaceUnder {
	// Input state is independent of which buffer supplies the video frame.
	// Interactive Steam focus takes precedence over dropdown routing.
	for (window, focus_fallback) in [
		(state.focus.input.as_ref(), true),
		(state.focus.override_window.as_ref(), false),
	]
	.into_iter()
	.filter_map(|(window, fallback)| window.map(|window| (window, fallback)))
	{
		if state
			.window_metadata
			.get(window)
			.is_some_and(|m| !m.accepts_pointer_input())
		{
			continue;
		}
		let Some(geometry) = state.space.element_geometry(window) else {
			continue;
		};
		let location = geometry.loc.to_f64();
		if let Some((surface, offset)) = window.surface_under(position - location, WindowSurfaceType::ALL) {
			return Some((surface, offset.to_f64() + location));
		}
		if focus_fallback && let Some(surface) = window.wl_surface() {
			return Some((surface.into_owned(), location));
		}
	}
	// Passive notifications are render-only, including over their own pixels.
	for window in state.space.elements().rev() {
		if state
			.window_metadata
			.get(window)
			.is_some_and(|m| !m.accepts_pointer_input())
			|| state.hides_behind_focus(window)
		{
			continue;
		}
		let Some(location) = state.space.element_location(window) else {
			continue;
		};
		let geometry = window.geometry();
		let native = window.toplevel().is_some();
		let bounds = smithay::utils::Rectangle::new(location, geometry.size);
		// A scaled native game can draw and accept input outside its XDG
		// window geometry while retaining a larger buffer. Let Smithay
		// check the committed surface tree and its actual input regions.
		if !(bounds.to_f64().contains(position)
			|| native && state.focus.window.as_ref() == Some(window) && state.input_output_scale().is_some())
		{
			continue;
		}
		let origin = if native { location - geometry.loc } else { location }.to_f64();
		if let Some((surface, offset)) = window.surface_under(position - origin, WindowSurfaceType::ALL) {
			return Some((surface, offset.to_f64() + origin));
		}
	}
	None
}

#[cfg(test)]
mod source_tests {
	use super::*;

	#[test]
	fn first_press_and_last_release_across_remote_and_local_sources() {
		let mut state = InputSources::default();
		let key = HeldInput::Key(17);
		let local = InputSource::Sandbox(1);
		assert!(state.update(InputSource::Remote, key, true));
		assert!(!state.update(local, key, true));
		assert!(!state.update(local, key, true));
		assert!(!state.update(InputSource::Sandbox(2), key, false));
		assert!(!state.update(InputSource::Remote, key, false));
		assert!(state.update(local, key, false));
		assert!(!state.update(local, key, false));
		assert!(state.held.is_empty());
	}

	#[test]
	fn reset_and_unplug_release_only_their_own_keys_and_buttons() {
		let mut state = InputSources::default();
		let key = HeldInput::Key(17);
		let button = HeldInput::Button(0x110);
		let remote_key = HeldInput::Key(30);
		let first = InputSource::Sandbox(1);
		let second = InputSource::Sandbox(2);
		assert!(state.update(InputSource::Remote, key, true));
		assert!(state.update(InputSource::Remote, remote_key, true));
		assert!(!state.update(first, key, true));
		assert!(state.update(first, button, true));
		assert!(!state.update(second, button, true));
		assert_eq!(state.release(InputSource::Remote), vec![remote_key]);
		assert_eq!(state.release(first), vec![key]);
		assert_eq!(state.release(second), vec![button]);
		assert!(state.release(first).is_empty());
		assert!(state.held.is_empty());
	}

	#[test]
	fn sandbox_overload_releases_only_sandbox_owners() {
		let mut state = InputSources::default();
		let shared_key = HeldInput::Key(17);
		let sandbox_key = HeldInput::Key(30);
		let sandbox_button = HeldInput::Button(0x110);
		let remote_button = HeldInput::Button(0x111);
		let local = InputSource::Sandbox(1);
		assert!(state.update(InputSource::Remote, shared_key, true));
		assert!(!state.update(local, shared_key, true));
		assert!(state.update(local, sandbox_key, true));
		assert!(state.update(InputSource::Sandbox(2), sandbox_button, true));
		assert!(state.update(InputSource::Remote, remote_button, true));
		assert_eq!(state.release_sandbox(), vec![sandbox_key, sandbox_button]);
		assert!(state.release_sandbox().is_empty());
		assert!(state.release(local).is_empty());
		assert!(state.update(local, sandbox_key, true));
		assert!(state.update(local, sandbox_key, false));
		assert_eq!(state.release(InputSource::Remote), vec![shared_key, remote_button]);
		assert!(state.held.is_empty());
	}

	// No GPU or Wayland client is needed to exercise Smithay's real seat state.
	struct KeyboardTestState {
		seats: smithay::input::SeatState<Self>,
	}

	use smithay::reexports::wayland_server::{Client, protocol::wl_surface::WlSurface};
	use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
	use smithay::wayland::pointer_constraints::PointerConstraintsHandler;

	impl SeatHandler for KeyboardTestState {
		type KeyboardFocus = WlSurface;
		type PointerFocus = WlSurface;
		type TouchFocus = WlSurface;

		fn seat_state(&mut self) -> &mut smithay::input::SeatState<Self> {
			&mut self.seats
		}
	}

	impl CompositorHandler for KeyboardTestState {
		fn compositor_state(&mut self) -> &mut CompositorState {
			unreachable!("no Wayland surfaces in this test")
		}

		fn client_compositor_state<'a>(&self, _: &'a Client) -> &'a CompositorClientState {
			unreachable!("no Wayland clients in this test")
		}

		fn commit(&mut self, _: &WlSurface) {}
	}

	impl PointerConstraintsHandler for KeyboardTestState {}

	#[test]
	fn synthetic_text_and_action_taps_do_not_release_main_keys() {
		let mut state = KeyboardTestState {
			seats: smithay::input::SeatState::new(),
		};
		let mut seat = state.seats.new_seat("input-test");
		let keyboard = seat
			.add_keyboard(smithay::input::keyboard::XkbConfig::default(), 200, 25)
			.unwrap();
		let time = InputTime::now();
		let main = KeyboardSource::MAIN;
		let ctrl = Keycode::new(KEY_LEFTCTRL);
		let shift = Keycode::new(KEY_LEFTSHIFT);
		let enter = Keycode::new(KEY_ENTER);
		for key in [ctrl, shift, enter] {
			inject_key(&mut state, &keyboard, main, key, KeyState::Pressed, time);
		}
		let held = keyboard.pressed_keys();
		assert_eq!(held.len(), 3);
		// Run the actual Moonlight Unicode sequence, including the shared modifiers.
		type_codepoint(&mut state, &keyboard, KeyboardSource::new_auxiliary(), 'é', time);
		assert_eq!(keyboard.pressed_keys(), held);
		// The Steam input method uses the same source-aware injector for its taps.
		tap_key(&mut state, &keyboard, KeyboardSource::new_auxiliary(), enter, time);
		assert_eq!(keyboard.pressed_keys(), held);
		for key in [ctrl, shift, enter] {
			inject_key(&mut state, &keyboard, main, key, KeyState::Released, time);
		}
		assert!(keyboard.pressed_keys().is_empty());
	}
}
