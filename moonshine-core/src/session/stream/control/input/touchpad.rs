//! Translate controller contacts to the active peer's session pointer.
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::gamepad::{
	GamepadConfig, GamepadEmulation, GamepadInfo, GamepadTouch, GamepadUpdate, MotionProfile, PlayStationFallback,
	SonyTransport, VirtualIdentity, XboxFallback,
};
use super::gamepads::SLOTS;
use super::mouse::{MouseButton, MouseButtons};
use super::touch::PointerEventKind;
use super::virtual_pad::buttons;
use crate::session::capture::input::CaptureInputEvent;

const SENSITIVITY: std::ops::RangeInclusive<u16> = 25..=400;
pub(super) const TOGGLE_HOLD: Duration = Duration::from_millis(500);
const TAP_TIME: Duration = Duration::from_millis(220);
const FINGER_JOIN: Duration = Duration::from_millis(60);
const TAP_TRAVEL: f32 = 0.025;
const SCROLL_START: f32 = 0.025;
/// One touchpad width or height at 100% sensitivity corresponds to eight wheel detents.
const SCROLL_SCALE: f32 = 8.0 * 120.0;
// A mechanical press can arrive just after the contact UP on the input channel.
const PRESS_GRACE: Duration = Duration::from_millis(40);
const TAP_PULSE: Duration = Duration::from_millis(50);
const STALE_CONTACT: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchpadMode {
	#[default]
	Native,
	Mouse,
	Both,
}

impl TouchpadMode {
	/// The dropdown and the runtime shortcut use the same presentation order.
	pub const ALL: [Self; 3] = [Self::Native, Self::Mouse, Self::Both];

	fn next(self) -> Self {
		match self {
			Self::Native => Self::Mouse,
			Self::Mouse => Self::Both,
			Self::Both => Self::Native,
		}
	}

	fn routes_mouse(self) -> bool {
		self != Self::Native
	}

	fn routes_native(self) -> bool {
		self != Self::Mouse
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchpadGesture {
	#[default]
	On,
	Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchpadToggle {
	#[default]
	#[serde(alias = "off")]
	Disabled,
	Share,
	#[serde(alias = "on")]
	Options,
	#[serde(rename = "l3_r3")]
	L3R3,
}

impl TouchpadToggle {
	pub const ALL: [Self; 4] = [Self::Disabled, Self::Share, Self::Options, Self::L3R3];

	fn buttons(self, share: u32) -> u32 {
		match self {
			Self::Disabled => 0,
			Self::Share => share,
			Self::Options => buttons::START,
			Self::L3R3 => buttons::LEFT_STICK | buttons::RIGHT_STICK,
		}
	}
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TouchpadConfig {
	pub touchpad_mode: TouchpadMode,
	pub touchpad_options_switch: TouchpadToggle,
	pub touchpad_scroll: TouchpadGesture,
	pub touchpad_sensitivity: u16,
	pub touchpad_tap: TouchpadGesture,
	pub touchpad_press: TouchpadGesture,
	pub touchpad_two_finger: TouchpadGesture,
	pub touchpad_corner: TouchpadGesture,
}

impl Default for TouchpadConfig {
	fn default() -> Self {
		Self {
			touchpad_mode: TouchpadMode::Native,
			touchpad_options_switch: TouchpadToggle::Disabled,
			touchpad_scroll: TouchpadGesture::On,
			touchpad_sensitivity: 100,
			touchpad_tap: TouchpadGesture::On,
			touchpad_press: TouchpadGesture::On,
			touchpad_two_finger: TouchpadGesture::On,
			touchpad_corner: TouchpadGesture::On,
		}
	}
}

impl TouchpadConfig {
	pub(super) fn switches_modes(self) -> bool {
		self.touchpad_options_switch != TouchpadToggle::Disabled
	}

	pub(crate) fn validate(&self) -> Result<(), String> {
		validate_sensitivity(self.touchpad_sensitivity, "stream.control.gamepad.touchpad_sensitivity")
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadOverride {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub gamepad_emulation: Option<GamepadEmulation>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub gamepad_sony_transport: Option<SonyTransport>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub gamepad_xbox_fallback: Option<XboxFallback>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub gamepad_playstation_fallback: Option<PlayStationFallback>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub gamepad_motion_profile: Option<MotionProfile>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_mode: Option<TouchpadMode>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_options_switch: Option<TouchpadToggle>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_scroll: Option<TouchpadGesture>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_sensitivity: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_tap: Option<TouchpadGesture>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_press: Option<TouchpadGesture>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_two_finger: Option<TouchpadGesture>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub touchpad_corner: Option<TouchpadGesture>,
}

impl GamepadOverride {
	pub(crate) fn apply(self, config: &mut GamepadConfig) {
		config.emulation = self.gamepad_emulation.unwrap_or(config.emulation);
		config.sony_transport = self.gamepad_sony_transport.unwrap_or(config.sony_transport);
		config.xbox_fallback = self.gamepad_xbox_fallback.unwrap_or(config.xbox_fallback);
		config.playstation_fallback = self.gamepad_playstation_fallback.unwrap_or(config.playstation_fallback);
		config.motion_profile = self.gamepad_motion_profile.unwrap_or(config.motion_profile);
		let touch = &mut config.touchpad;
		touch.touchpad_mode = self.touchpad_mode.unwrap_or(touch.touchpad_mode);
		touch.touchpad_options_switch = self.touchpad_options_switch.unwrap_or(touch.touchpad_options_switch);
		touch.touchpad_scroll = self.touchpad_scroll.unwrap_or(touch.touchpad_scroll);
		touch.touchpad_sensitivity = self.touchpad_sensitivity.unwrap_or(touch.touchpad_sensitivity);
		touch.touchpad_tap = self.touchpad_tap.unwrap_or(touch.touchpad_tap);
		touch.touchpad_press = self.touchpad_press.unwrap_or(touch.touchpad_press);
		touch.touchpad_two_finger = self.touchpad_two_finger.unwrap_or(touch.touchpad_two_finger);
		touch.touchpad_corner = self.touchpad_corner.unwrap_or(touch.touchpad_corner);
	}

	pub(crate) fn validate(&self, owner: &str) -> Result<(), String> {
		if let Some(value) = self.touchpad_sensitivity {
			validate_sensitivity(value, &format!("touchpad_sensitivity of {owner}"))?;
		}
		Ok(())
	}
}

fn validate_sensitivity(value: u16, field: &str) -> Result<(), String> {
	if !SENSITIVITY.contains(&value) {
		return Err(format!("{field} must be between 25 and 400 percent"));
	}
	Ok(())
}

#[derive(Clone, Copy)]
struct Contact {
	id: u32,
	position: [f32; 2],
	origin: [f32; 2],
	last_seen: Instant,
}

#[derive(Default)]
struct Pad {
	contacts: [Option<Contact>; 2],
	has_contact_edges: bool,
	// A lone late Move after Up must never activate a finger.
	motion_anchors: [Option<Contact>; 2],
	down_events: u64,
	up_events: u64,
	move_events: u64,
	pointer_events: u64,
	scroll_events: u64,
	recovered_moves: u64,
	expired_contacts: u64,
	finishing_pair: bool,
	// A contact that never lifted can confirm it is still present by moving.
	rejoining: Option<Contact>,
	reanchor: bool,
	interrupted_pairs: u64,
	started: Option<Instant>,
	initial_motion: Option<(Instant, [f32; 2])>,
	tap: Option<MouseButton>,
	pending: Option<(Instant, MouseButton)>,
	tap_release: Option<(Instant, MouseButton)>,
	remainder: [f32; 2],
	scroll_delta: [f32; 2],
	scrolling: bool,
}

impl Pad {
	fn release_tap(&mut self, mouse: &mut MouseButtons) {
		if let Some((_, button)) = self.tap_release.take() {
			mouse.synthetic(button, false);
		}
	}

	fn emit_tap(&mut self, button: MouseButton, now: Instant, mouse: &mut MouseButtons) {
		// Games that poll mouse state need time to see the button down.
		self.release_tap(mouse);
		mouse.synthetic(button, true);
		self.tap_release = Some((now + TAP_PULSE, button));
	}

	fn deadline(&self) -> Option<Instant> {
		self.pending
			.into_iter()
			.chain(self.tap_release)
			.map(|(at, _)| at)
			.chain(self.initial_motion.map(|(at, _)| at))
			.min()
	}

	fn flush(&mut self, now: Instant, config: TouchpadConfig, mouse: &mut MouseButtons) {
		if let Some((at, delta)) = self.initial_motion
			&& at <= now
		{
			self.initial_motion = None;
			self.move_pointer(delta, config, mouse);
		}
		if self.tap_release.is_some_and(|(at, _)| at <= now) {
			self.release_tap(mouse);
		}
		if let Some((at, button)) = self.pending
			&& at <= now
		{
			self.pending = None;
			self.emit_tap(button, now, mouse);
		}
	}

	fn click(&self, config: TouchpadConfig) -> MouseButton {
		let mut contacts = self.contacts.iter().flatten();
		let first = contacts.next();
		let right = if contacts.next().is_some() {
			config.touchpad_two_finger == TouchpadGesture::On
		} else {
			config.touchpad_corner == TouchpadGesture::On
				&& first.is_some_and(|finger| finger.position[0] >= 0.75 && finger.position[1] >= 0.75)
		};
		if right { MouseButton::Right } else { MouseButton::Left }
	}

	/// Each contact arrives separately, so its contribution to the midpoint is half its delta.
	fn scroll(&mut self, delta: [f32; 2], config: TouchpadConfig, mouse: &MouseButtons) {
		for (accumulated, movement) in self.scroll_delta.iter_mut().zip(delta) {
			*accumulated += movement * 0.5;
		}
		if !self.scrolling {
			if self.scroll_delta.iter().map(|value| value.abs()).sum::<f32>() < SCROLL_START {
				return;
			}
			self.scrolling = true;
			self.tap = None;
		}

		let scale = SCROLL_SCALE * f32::from(config.touchpad_sensitivity) / 100.0;
		let [horizontal, vertical] = self.scroll_delta.each_mut().map(|accumulated| {
			let amount = (*accumulated * scale) as i16;
			*accumulated -= f32::from(amount) / scale;
			amount
		});
		if horizontal != 0 || vertical != 0 {
			self.scroll_events += 1;
		}
		if horizontal != 0 {
			mouse.send(CaptureInputEvent::ScrollHorizontal { amount: horizontal });
		}
		if vertical != 0 {
			mouse.send(CaptureInputEvent::ScrollVertical { amount: -vertical });
		}
	}

	fn move_pointer(&mut self, delta: [f32; 2], config: TouchpadConfig, mouse: &MouseButtons) {
		let scale = 8.0 * f32::from(config.touchpad_sensitivity);
		let [dx, dy] = std::array::from_fn(|axis| {
			let amount = self.remainder[axis] + delta[axis] * scale;
			let pixels = amount as i16;
			self.remainder[axis] = amount - f32::from(pixels);
			pixels
		});
		if dx != 0 || dy != 0 {
			self.pointer_events += 1;
			mouse.send(CaptureInputEvent::MouseMoveRelative { dx, dy });
		}
	}

	// End the two-finger route at the first lift, even if the gesture
	// travelled too far for a tap or never crossed the scroll threshold.
	fn lift(&mut self, index: usize) {
		self.initial_motion = None;
		self.contacts[index] = None;
		self.finishing_pair = self.contacts.iter().any(Option::is_some);
		self.reanchor = self.finishing_pair && self.scrolling;
		self.scrolling = false;
		self.remainder = [0.0; 2];
		self.scroll_delta = [0.0; 2];
	}

	fn report_recovery(&self) {
		if self.down_events != 0 || self.move_events != 0 || self.up_events != 0 {
			tracing::trace!(
				down_events = self.down_events,
				up_events = self.up_events,
				move_events = self.move_events,
				pointer_events = self.pointer_events,
				scroll_events = self.scroll_events,
				recovered_moves = self.recovered_moves,
				expired_contacts = self.expired_contacts,
				interrupted_pairs = self.interrupted_pairs,
				"Touchpad mouse recovery since last reset"
			);
		}
	}

	fn touch(
		&mut self,
		kind: PointerEventKind,
		touch: &GamepadTouch,
		config: TouchpadConfig,
		pressed: bool,
		now: Instant,
		mouse: &mut MouseButtons,
	) {
		let position = [touch.x, touch.y];
		self.has_contact_edges |= matches!(kind, PointerEventKind::Down | PointerEventKind::Up);
		match kind {
			PointerEventKind::Down => self.down_events += 1,
			PointerEventKind::Up => self.up_events += 1,
			PointerEventKind::Move => self.move_events += 1,
			_ => return,
		}
		if kind != PointerEventKind::Move {
			self.motion_anchors = [None; 2];
			self.rejoining = None;
		}
		if kind == PointerEventKind::Down {
			// A stationary finger still participates in an active scroll. Only
			// reconcile abandoned contacts at the start of another stroke.
			// A repeated Down in a full pair starts a new stroke too.
			if self.finishing_pair || self.contacts.iter().all(Option::is_some) {
				self.interrupted_pairs += 1;
				if self.finishing_pair {
					self.rejoining = self.contacts.iter().flatten().copied().find(|finger| {
						finger.id != touch.pointer_id && now.duration_since(finger.last_seen) < STALE_CONTACT
					});
				}
				self.contacts = [None; 2];
				self.finishing_pair = false;
				self.reanchor = false;
				self.tap = None;
			}
			for contact in &mut self.contacts {
				let Some(finger) = contact else { continue };
				if finger.id != touch.pointer_id {
					if now.duration_since(finger.last_seen) < STALE_CONTACT {
						continue;
					}
					self.expired_contacts += 1;
				}
				*contact = None;
				self.tap = None;
			}
		}
		// If one finger briefly lifts during a scroll, the other sends no
		// second Down. Keep the new stroke independent until that finger
		// actually moves again. An unchanged sample cannot revive a pair.
		if kind == PointerEventKind::Move
			&& let Some(finger) = self.rejoining
			&& finger.id == touch.pointer_id
			&& position != finger.position
		{
			self.rejoining = None;
			if now.duration_since(finger.last_seen) < STALE_CONTACT
				&& let Some(free) = self.contacts.iter_mut().find(|slot| slot.is_none())
			{
				*free = Some(finger);
				self.initial_motion = None;
				self.tap = None;
				self.remainder = [0.0; 2];
			}
		}
		let existing = self
			.contacts
			.iter()
			.position(|finger| finger.is_some_and(|finger| finger.id == touch.pointer_id));
		let count = self.contacts.iter().flatten().count();
		let sample = Contact {
			id: touch.pointer_id,
			position,
			origin: position,
			last_seen: now,
		};
		if kind == PointerEventKind::Move && existing.is_none() && self.has_contact_edges {
			// Interleaved updates from an already released finger must neither
			// replace the moving finger's baseline nor start a scroll.
			if count == 2 {
				return;
			}
			let anchor = self
				.motion_anchors
				.iter_mut()
				.find(|entry| entry.is_some_and(|contact| contact.id == touch.pointer_id));
			let Some(anchor) = anchor else {
				let target = self
					.motion_anchors
					.iter_mut()
					.min_by_key(|entry| entry.map(|c| c.last_seen))
					.unwrap();
				*target = Some(sample);
				return;
			};
			let previous = anchor.replace(sample).unwrap();
			if now.duration_since(previous.last_seen) >= STALE_CONTACT {
				return;
			}
			let delta = [position[0] - previous.position[0], position[1] - previous.position[1]];
			if delta != [0.0; 2] {
				self.tap = None;
				self.recovered_moves += 1;
				self.move_pointer(delta, config, mouse);
			}
			return;
		}
		match kind {
			PointerEventKind::Down | PointerEventKind::Move if existing.is_none() => {
				let Some(free) = self.contacts.iter_mut().find(|finger| finger.is_none()) else {
					self.tap = None;
					return;
				};
				*free = Some(sample);
				self.initial_motion = None;
				self.remainder = [0.0; 2];
				self.scroll_delta = [0.0; 2];
				if count == 0 {
					self.reanchor = false;
					self.scrolling = false;
					self.started = Some(now);
					self.tap = (kind == PointerEventKind::Down && !pressed).then(|| self.click(config));
				} else {
					if self
						.started
						.is_some_and(|start| now.duration_since(start) <= FINGER_JOIN)
					{
						self.started = Some(now);
					}
					if self.tap.is_some() {
						self.tap = Some(self.click(config));
					}
				}
			},
			PointerEventKind::Move => {
				let Some(index) = existing else { return };
				let finger = self.contacts[index].as_mut().expect("located contact");
				let delta = [position[0] - finger.position[0], position[1] - finger.position[1]];
				if delta == [0.0; 2] {
					return;
				}
				finger.position = position;
				finger.last_seen = now;
				// Back-and-forth jitter during a tap is not cumulative travel.
				let displacement = [position[0] - finger.origin[0], position[1] - finger.origin[1]];
				let moved = displacement[0].abs() + displacement[1].abs() > TAP_TRAVEL;
				if moved {
					// Movement of the last finger can resume pointer motion, but
					// cannot undo the first lift when the next Down arrives.
					self.tap = None;
				}
				if count == 2 && config.touchpad_scroll == TouchpadGesture::On && !pressed {
					self.scroll(delta, config, mouse);
				}
				if count == 1 && !std::mem::take(&mut self.reanchor) {
					// Keep small adjustments local while a second finger can join.
					// An unambiguous drag delivers the full displacement immediately.
					if !pressed && !moved && self.tap.is_some() {
						if self.finishing_pair {
							return;
						}
						if let Some(start) = self.started
							&& now < start + FINGER_JOIN
						{
							self.initial_motion = Some((start + FINGER_JOIN, displacement));
							return;
						}
					}
					let movement = if self.initial_motion.take().is_some() {
						displacement
					} else {
						delta
					};
					self.move_pointer(movement, config, mouse);
				}
			},
			PointerEventKind::Up => {
				let Some(index) = existing else { return };
				// Classify the gesture from its Down and Move samples. A client
				// can clear the final coordinates while reporting the release.
				self.lift(index);
				if count == 1
					&& config.touchpad_tap == TouchpadGesture::On
					&& let Some(button) = self.tap.take()
					&& self.started.is_some_and(|start| now.duration_since(start) <= TAP_TIME)
					&& let Some((_, previous)) = self.pending.replace((now + PRESS_GRACE, button))
				{
					self.emit_tap(previous, now, mouse);
				}
			},
			_ => {},
		}
	}
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ToggleHold {
	#[default]
	Released,
	Pending(Instant),
	/// Wait for all shortcut buttons to come up after a toggle, conflict or reconnect.
	Draining,
}

impl ToggleHold {
	fn update(&mut self, mask: u32, flags: u32, now: Instant) {
		let down = flags & mask;
		let home_chord = (mask & buttons::START != 0 && flags & buttons::BACK != 0)
			|| (mask & buttons::BACK != 0 && flags & buttons::START != 0);
		*self = match (*self, down) {
			(_, 0) => Self::Released,
			_ if home_chord => Self::Draining,
			(Self::Released, down) if down == mask => Self::Pending(now + TOGGLE_HOLD),
			(Self::Pending(_), down) if down != mask => Self::Draining,
			(state, _) => state,
		};
	}

	fn deadline(self) -> Option<Instant> {
		match self {
			Self::Pending(at) => Some(at),
			_ => None,
		}
	}

	fn status(self) -> &'static str {
		match self {
			Self::Released => "released",
			Self::Pending(_) => "pending",
			Self::Draining => "waiting for release",
		}
	}

	fn after_reconnect(self) -> Self {
		match self {
			Self::Released => Self::Released,
			Self::Pending(_) | Self::Draining => Self::Draining,
		}
	}
}

// Summarize input even when Native bypasses the gesture recognizer. Bound
// edge logging independently of the client's report rate.
#[derive(Default)]
struct InputStats {
	since: Option<Instant>,
	updates: u64,
	shortcut_reports: u64,
	shortcut_buttons_seen: u32,
	downs: u64,
	ups: u64,
	moves: [u64; 3],
	other: u64,
	unbound: u64,
	edges: u8,
}

impl InputStats {
	fn log_edge(&mut self) -> bool {
		if self.edges >= 12 {
			return false;
		}
		self.edges += 1;
		true
	}
}

#[derive(Default)]
struct Slot {
	stats: InputStats,
	identity: Option<VirtualIdentity>,
	toggle_mask: u32,
	pads: [Pad; 2],
	last_pad: usize,
	pressed: bool,
	mode: TouchpadMode,
	toggle_hold: ToggleHold,
	suppress_native_press: bool,
	held: Option<MouseButton>,
}

impl Slot {
	fn sample(&mut self, index: usize, now: Instant) {
		if now.duration_since(*self.stats.since.get_or_insert(now)) >= Duration::from_secs(1) {
			self.report(index);
			self.stats.since = Some(now);
		}
	}

	fn report(&mut self, index: usize) {
		let stats = std::mem::take(&mut self.stats);
		if stats.since.is_some() {
			let seen = stats.shortcut_buttons_seen;
			tracing::trace!(
				index, mode = ?self.mode, shortcut_enabled = self.toggle_mask != 0,
				hold = self.toggle_hold.status(), pressed = self.pressed,
				updates = stats.updates, shortcut_reports = stats.shortcut_reports, downs = stats.downs, ups = stats.ups,
				start_seen = seen & buttons::START != 0, back_seen = seen & buttons::BACK != 0,
				misc_seen = seen & buttons::MISC != 0, home_seen = seen & buttons::HOME != 0,
				l3_seen = seen & buttons::LEFT_STICK != 0, r3_seen = seen & buttons::RIGHT_STICK != 0,
				moves = ?stats.moves, other = stats.other, unbound = stats.unbound,
				active = ?self.pads.each_ref().map(|pad| pad.contacts.iter().flatten().count()),
				pointer_total = self.pads.iter().map(|pad| pad.pointer_events).sum::<u64>(),
				scroll_total = self.pads.iter().map(|pad| pad.scroll_events).sum::<u64>(),
				"Touchpad input window"
			);
		}
	}

	fn cancel_gesture(&mut self, mouse: &mut MouseButtons) {
		self.release(mouse);
		for pad in &mut self.pads {
			pad.report_recovery();
			pad.release_tap(mouse);
		}
		self.pads = Default::default();
		self.last_pad = 0;
	}

	fn release(&mut self, mouse: &mut MouseButtons) {
		if let Some(button) = self.held.take() {
			mouse.synthetic(button, false);
		}
	}

	fn press(&mut self, pressed: bool, config: TouchpadConfig, now: Instant, mouse: &mut MouseButtons) {
		if self.pressed == pressed {
			return;
		}
		self.pressed = pressed;
		if !pressed {
			self.release(mouse);
			return;
		}
		let pad = &mut self.pads[self.last_pad];
		pad.initial_motion = None;
		let pending = pad.pending.take();
		// Prefer the completed gesture when UP preceded the mechanical press.
		let button = match pending {
			Some((deadline, button)) if now <= deadline => button,
			Some((_, button)) => {
				pad.emit_tap(button, now, mouse);
				pad.click(config)
			},
			None => pad.click(config),
		};
		pad.tap = None;
		if config.touchpad_press == TouchpadGesture::On {
			self.held = Some(button);
			mouse.synthetic(button, true);
		}
	}

	fn clear(&mut self, mouse: &mut MouseButtons) {
		self.cancel_gesture(mouse);
		*self = Self {
			mode: self.mode,
			..Self::default()
		};
	}

	fn set_identity(&mut self, identity: VirtualIdentity, mouse: &mut MouseButtons) {
		if self.identity.is_some_and(|previous| previous != identity) {
			// Keep the raw button baseline and selected mode across profile replacement.
			self.cancel_gesture(mouse);
		}
		self.identity = Some(identity);
	}
}

pub(super) struct TouchpadMouse {
	config: GamepadConfig,
	slots: [Slot; SLOTS],
	active_mask: u16,
	deadline: Option<Instant>,
}

pub(super) struct TouchpadSwitch {
	pub index: u8,
	pub cancel_native_touch: bool,
}

impl TouchpadMouse {
	pub(super) fn new(config: GamepadConfig) -> Option<Box<Self>> {
		(config.touchpad.touchpad_mode.routes_mouse() || config.touchpad.switches_modes()).then(|| {
			let slots = std::array::from_fn(|_| Slot {
				mode: config.touchpad.touchpad_mode,
				..Default::default()
			});
			Box::new(Self {
				config,
				slots,
				active_mask: 0,
				deadline: None,
			})
		})
	}

	pub(super) fn arrival(&mut self, info: &GamepadInfo, mouse: &mut MouseButtons) {
		if let Some(slot) = self.slots.get_mut(usize::from(info.index)) {
			slot.set_identity(info.virtual_identity(&self.config), mouse);
			let mask = if info.has_touchpad() && self.config.touchpad.switches_modes() {
				self.config
					.touchpad
					.touchpad_options_switch
					.buttons(info.share_button())
			} else {
				0
			};
			if slot.toggle_mask != mask {
				slot.toggle_hold = slot.toggle_hold.after_reconnect();
				slot.toggle_mask = mask;
			}
			tracing::debug!(index = info.index, mode = ?slot.mode, shortcut = ?self.config.touchpad.touchpad_options_switch,
				enabled = mask != 0, hold = slot.toggle_hold.status(), "Touchpad controller announced");
			self.active_mask |= 1 << info.index;
		}
	}

	pub(super) fn update(
		&mut self,
		update: &mut GamepadUpdate,
		raw: u32,
		now: Instant,
		mouse_buttons: &mut MouseButtons,
	) {
		let index = usize::from(update.index);
		if index >= SLOTS {
			return;
		}
		let mut removed = self.active_mask & !update.active_gamepad_mask;
		while removed != 0 {
			let index = removed.trailing_zeros() as usize;
			self.slots[index].report(index);
			self.slots[index].clear(mouse_buttons);
			removed &= removed - 1;
		}
		if update.active_gamepad_mask & (1 << index) != 0 {
			let slot = &mut self.slots[index];
			slot.identity
				.get_or_insert_with(|| GamepadInfo::default_for_index(index as u8).virtual_identity(&self.config));
			let config = self.config.touchpad;
			let flags = update.button_flags();
			let pressed = flags & buttons::TOUCHPAD != 0;
			slot.sample(index, now);
			slot.stats.updates += 1;
			// Observe possible shortcut mappings before any remap or suppression.
			slot.stats.shortcut_buttons_seen |= raw
				& (buttons::START
					| buttons::BACK
					| buttons::MISC
					| buttons::LEFT_STICK
					| buttons::RIGHT_STICK
					| buttons::HOME);
			if slot.toggle_mask != 0 && flags & slot.toggle_mask == slot.toggle_mask {
				slot.stats.shortcut_reports += 1;
			}
			let previous = slot.toggle_hold;
			if slot.toggle_mask != 0 {
				slot.toggle_hold.update(slot.toggle_mask, flags, now);
				if let Some(at) = slot.toggle_hold.deadline() {
					self.deadline = Some(self.deadline.map_or(at, |current| current.min(at)));
				}
			} else if flags == 0 {
				// A neutral report from the new peer can precede its announcement.
				// It releases every shortcut without assuming a controller family.
				slot.toggle_hold = ToggleHold::Released;
			}
			if previous != slot.toggle_hold && slot.stats.log_edge() {
				tracing::trace!(index, mode = ?slot.mode, from = previous.status(), to = slot.toggle_hold.status(),
					shortcut_down = flags & slot.toggle_mask != 0, inferred_options = flags & buttons::START != 0 && raw & buttons::START == 0,
					held_ms = ?previous.deadline().map(|at| now.saturating_duration_since(at - TOGGLE_HOLD).as_millis()),
					"Touchpad shortcut transition");
			}
			if slot.mode.routes_mouse() {
				slot.press(pressed, config, now, mouse_buttons);
			} else {
				slot.pressed = pressed;
			}
			slot.suppress_native_press &= pressed;
			if slot.suppress_native_press || !slot.mode.routes_native() {
				update.suppress_touchpad_click();
			}
		} else {
			update.suppress_touchpad_click();
		}
		self.active_mask = update.active_gamepad_mask;
	}

	pub(super) fn touch(&mut self, touch: &GamepadTouch, now: Instant, mouse: &mut MouseButtons) -> bool {
		let Some(slot) = self.slots.get_mut(usize::from(touch.index)) else {
			return self.config.touchpad.touchpad_mode.routes_native();
		};
		let forward_native = slot.mode.routes_native();
		let kind = PointerEventKind::from_repr(touch.event_type);
		slot.sample(usize::from(touch.index), now);
		let stats = &mut slot.stats;
		stats.unbound += u64::from(slot.identity.is_none());
		match kind {
			Some(PointerEventKind::Down) => stats.downs += 1,
			Some(PointerEventKind::Up) => stats.ups += 1,
			Some(PointerEventKind::Move) => stats.moves[touch.pointer_id.min(2) as usize] += 1,
			_ => stats.other += 1,
		}
		if kind != Some(PointerEventKind::Move) && stats.log_edge() {
			tracing::trace!(index = touch.index, pad = touch.touchpad, finger = touch.pointer_id.min(2),
				?kind, mode = ?slot.mode, bound = slot.identity.is_some(), "Touchpad contact edge");
		}
		if slot.identity.is_none() || !slot.mode.routes_mouse() {
			return forward_native;
		}
		let index = usize::from(touch.touchpad);
		match kind {
			Some(PointerEventKind::CancelAll) => {
				slot.cancel_gesture(mouse);
				for pad in &mut slot.pads {
					pad.has_contact_edges = true;
				}
			},
			Some(PointerEventKind::Cancel | PointerEventKind::HoverLeave) if index < slot.pads.len() => {
				let pad = &mut slot.pads[index];
				pad.has_contact_edges = true;
				pad.motion_anchors = [None; 2];
				pad.rejoining = None;
				if let Some(index) = pad
					.contacts
					.iter()
					.position(|contact| contact.is_some_and(|finger| finger.id == touch.pointer_id))
				{
					pad.lift(index);
				}
				pad.tap = None;
				pad.pending = None;
				pad.release_tap(mouse);
				if slot.last_pad == index {
					slot.release(mouse);
				}
			},
			Some(kind @ (PointerEventKind::Down | PointerEventKind::Move | PointerEventKind::Up))
				if index < slot.pads.len() =>
			{
				slot.last_pad = index;
				let pad = &mut slot.pads[index];
				pad.touch(kind, touch, self.config.touchpad, slot.pressed, now, mouse);
				if let Some(deadline) = pad.deadline() {
					self.deadline = Some(self.deadline.map_or(deadline, |current| current.min(deadline)));
				}
			},
			_ => {},
		}
		forward_native
	}

	pub(super) fn deadline(&self) -> Option<Instant> {
		self.deadline
	}

	pub(super) fn flush(
		&mut self,
		now: Instant,
		mouse: &mut MouseButtons,
	) -> impl Iterator<Item = TouchpadSwitch> + use<> {
		if self.deadline.is_none_or(|deadline| deadline > now) {
			return None.into_iter().flatten().flatten();
		}
		self.deadline = None;
		let switches: [Option<TouchpadSwitch>; SLOTS] = std::array::from_fn(|index| {
			let slot = &mut self.slots[index];
			let switched = match slot.toggle_hold.deadline() {
				Some(at) if at <= now => {
					slot.report(index);
					slot.toggle_hold = ToggleHold::Draining;
					let previous = slot.mode;
					slot.mode = previous.next();
					if !slot.mode.routes_mouse() {
						slot.cancel_gesture(mouse);
					}
					if !previous.routes_native() && slot.mode.routes_native() {
						// A click held during the switch belongs to the old route until released.
						slot.suppress_native_press = slot.pressed;
					}
					tracing::debug!(index, ?previous, mode = ?slot.mode, "Touchpad mode changed");
					Some(TouchpadSwitch {
						index: index as u8,
						cancel_native_touch: !slot.mode.routes_native(),
					})
				},
				Some(at) => {
					self.deadline = Some(self.deadline.map_or(at, |current| current.min(at)));
					None
				},
				None => None,
			};
			for pad in &mut slot.pads {
				pad.flush(now, self.config.touchpad, mouse);
				if let Some(at) = pad.deadline() {
					self.deadline = Some(self.deadline.map_or(at, |current| current.min(at)));
				}
			}
			switched
		});
		Some(switches).into_iter().flatten().flatten()
	}

	pub(super) fn reset(&mut self) {
		// Held input belongs to the retired peer; the selected mode belongs to the session slot.
		for (index, slot) in self.slots.iter_mut().enumerate() {
			slot.report(index);
			for pad in &slot.pads {
				pad.report_recovery();
			}
			*slot = Slot {
				mode: slot.mode,
				toggle_hold: slot.toggle_hold.after_reconnect(),
				..Default::default()
			};
		}
		self.active_mask = 0;
		self.deadline = None;
	}
}
