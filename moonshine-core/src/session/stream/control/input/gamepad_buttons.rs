//! Normalize controller reports before touchpad shortcuts and native Home mapping.
use std::time::{Duration, Instant};

use super::gamepad::{GamepadInfo, GamepadTouch, GamepadUpdate};
use super::gamepads::SLOTS;
use super::touch::PointerEventKind;
use super::virtual_pad::buttons::{BACK, HOME, LEFT_SHOULDER, RIGHT_SHOULDER, START};

// Touch and the accompanying snapshot travel separately and can arrive in either order.
const JOIN: Duration = Duration::from_millis(32);

#[derive(Default)]
struct Controller {
	source: OptionsSource,
	analog: u8,
	touch: Option<Instant>,
	pending: Option<(Instant, GamepadUpdate)>,
	hidden_back: bool,
}

#[derive(Default)]
pub(super) struct GamepadButtons {
	slots: [Controller; SLOTS],
	deadline: Option<Instant>,
	active: u16,
}

impl GamepadButtons {
	pub fn arrival(&mut self, info: &GamepadInfo) {
		let Some(slot) = self.slots.get_mut(usize::from(info.index)) else {
			return;
		};
		if !info.has_touchpad() || !info.playstation_without_home() {
			*slot = Controller::default();
		} else if matches!(slot.source, OptionsSource::Unsupported) {
			slot.source = OptionsSource::Arrival;
		}
		self.active |= 1 << info.index;
	}

	pub fn touch(&mut self, touch: &GamepadTouch, now: Instant) {
		let Some(slot) = self.slots.get_mut(usize::from(touch.index)) else {
			return;
		};
		if !matches!(
			PointerEventKind::from_repr(touch.event_type),
			Some(PointerEventKind::Down | PointerEventKind::Move)
		) {
			return;
		}
		if slot.pending.take().is_some() {
			slot.source = OptionsSource::Translated;
			slot.hidden_back = true;
		} else if slot.source.awaiting_share() {
			slot.touch = Some(now);
		}
	}

	pub fn deadline(&self) -> Option<Instant> {
		self.deadline
	}

	// Only the first isolated Back can need a timer. Never replay another
	// controller's old presence mask after a hotplug.
	pub fn due(&mut self, now: Instant) -> Option<GamepadUpdate> {
		if self.deadline.is_none_or(|at| at > now) {
			return None;
		}
		self.deadline = None;
		let mut due = None;
		for slot in &mut self.slots {
			if let Some((at, mut report)) = slot.pending {
				if at <= now && due.is_none() {
					slot.pending = None;
					report.active_gamepad_mask = self.active;
					due = Some(report);
				} else {
					self.deadline = Some(self.deadline.map_or(at, |d| d.min(at)));
				}
			}
		}
		due
	}

	pub fn update(&mut self, update: &mut GamepadUpdate, now: Instant) {
		let index = usize::from(update.index);
		if index >= SLOTS {
			return;
		}
		let mut removed = self.active & !update.active_gamepad_mask;
		while removed != 0 {
			self.slots[removed.trailing_zeros() as usize] = Controller::default();
			removed &= removed - 1;
		}
		self.active = update.active_gamepad_mask;
		if self.active & (1 << update.index) != 0 {
			let slot = &mut self.slots[index];
			if slot.pending.is_none() && matches!(slot.source, OptionsSource::Unsupported | OptionsSource::Standard) {
				return;
			}
			let raw = update.button_flags();
			let analog = update.analog_controls();
			let new_axis = analog & !slot.analog != 0;
			slot.analog = analog;
			if let Some((at, _)) = slot.pending.take() {
				if raw == BACK && !new_axis {
					slot.pending = Some((at, *update));
					update.button_flags = 0;
					return;
				}
				if raw == BACK {
					slot.source = OptionsSource::Translated;
				} else if raw == 0 {
					// A genuine quick tap ended before the join window.
					update.recover_share = true;
				}
			}
			let first = slot.source.awaiting_share();
			let concurrent = new_axis || slot.touch.is_some_and(|at| now.saturating_duration_since(at) <= JOIN);
			if first
				&& concurrent
				&& raw & (BACK | START | HOME) == BACK
				&& raw & (LEFT_SHOULDER | RIGHT_SHOULDER) != LEFT_SHOULDER | RIGHT_SHOULDER
			{
				slot.source = OptionsSource::Translated;
			}
			update.button_flags = slot.source.normalize(raw, now);
			if first && raw == BACK && update.button_flags == BACK {
				let at = now + JOIN;
				slot.pending = Some((at, *update));
				self.deadline = Some(self.deadline.map_or(at, |d| d.min(at)));
				update.button_flags = 0;
			}
			// A standalone falling edge after hidden Back is the only evidence
			// of the physical Share tap. Do not recover a chord or disconnect.
			update.recover_share |= slot.hidden_back && raw == 0;
			slot.hidden_back = matches!(slot.source, OptionsSource::Translated) && raw == BACK;
		}
	}
}

// Moonlight on tvOS can report Share held from startup and translate
// Options into Home. Until Share is released, the wire sequence is
// Back+Home -> Back instead of Start -> neutral.
#[derive(Default, Clone, Copy)]
enum OptionsSource {
	#[default]
	Unsupported,
	Standard,
	Arrival,
	FirstReport,
	AwaitShare(u32),
	BackHeld(Instant),
	Translated,
}

impl OptionsSource {
	fn awaiting_share(self) -> bool {
		matches!(self, Self::Arrival | Self::FirstReport | Self::AwaitShare(_))
	}

	fn normalize(&mut self, flags: u32, now: Instant) -> u32 {
		let controls = flags & (BACK | START | HOME);
		let shoulders = flags & (LEFT_SHOULDER | RIGHT_SHOULDER);
		let translated = controls == (BACK | HOME) && shoulders == 0;
		let other = flags & !(BACK | START | HOME);
		let disconnect = shoulders == (LEFT_SHOULDER | RIGHT_SHOULDER);
		*self = match *self {
			Self::Unsupported | Self::Standard => return flags,
			Self::Arrival if flags == 0 => Self::FirstReport,
			Self::Arrival | Self::FirstReport if translated => Self::Translated,
			// Compare edges, not held buttons. Keep a real Share pressed
			// after another button, and reserve Home and disconnect chords.
			Self::Arrival | Self::FirstReport | Self::AwaitShare(_) if flags & BACK == 0 => Self::AwaitShare(other),
			Self::Arrival | Self::FirstReport if controls == BACK && other == 0 => Self::BackHeld(now),
			Self::Arrival | Self::FirstReport if controls == BACK && !disconnect => Self::Translated,
			Self::AwaitShare(previous) if controls == BACK && !disconnect && other & !previous != 0 => Self::Translated,
			Self::BackHeld(since) if controls & (BACK | START) == BACK => {
				// Allow a deliberate Share-first Home chord before inferring a stuck button.
				if translated && now.duration_since(since) >= Duration::from_secs(2) {
					Self::Translated
				} else {
					Self::BackHeld(since)
				}
			},
			// L1 bypasses Moonlight's Home emulation, so Start can arrive
			// directly while Back is still stuck. Preserve disconnect chords.
			Self::Translated
				if flags & BACK != 0 && !disconnect && (flags & START == 0 || flags & LEFT_SHOULDER != 0) =>
			{
				Self::Translated
			},
			_ => Self::Standard,
		};
		if matches!(self, Self::Translated) {
			(flags & !(BACK | HOME)) | if flags & HOME != 0 { START } else { 0 }
		} else {
			flags
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::virtual_pad::buttons::A;
	use super::*;

	fn controller() -> GamepadButtons {
		let mut buttons = GamepadButtons::default();
		for index in 0..2 {
			buttons.arrival(&GamepadInfo::from_bytes(&[index, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap());
		}
		buttons
	}

	fn report(buttons: &mut GamepadButtons, flags: u32, axis: Option<usize>, now: Instant) -> GamepadUpdate {
		let mut bytes = [0; 26];
		bytes[4] = 3;
		bytes[8..10].copy_from_slice(&(flags as u16).to_le_bytes());
		if let Some(offset) = axis {
			bytes[offset] = 100;
		}
		let mut update = GamepadUpdate::from_bytes(&bytes).unwrap();
		buttons.update(&mut update, now);
		update
	}

	#[test]
	fn analog_then_share_and_simultaneous_share_are_distinct() {
		let now = Instant::now();
		for axis in [10, 11, 12, 14, 16, 18] {
			let mut buttons = controller();
			let first = report(&mut buttons, BACK, Some(axis), now);
			assert_eq!(first.button_flags(), 0);
			assert_ne!(first.analog_controls(), 0);
			assert_eq!(report(&mut buttons, BACK | HOME, None, now).button_flags(), START);
			assert_eq!(report(&mut buttons, BACK, None, now).button_flags(), 0);
			assert!(report(&mut buttons, 0, None, now).recover_share);
			assert!(!report(&mut buttons, 0, None, now).recover_share);
			assert_eq!(report(&mut buttons, BACK | A, None, now).button_flags(), BACK | A);

			let mut buttons = controller();
			report(&mut buttons, 0, Some(axis), now);
			report(&mut buttons, BACK, Some(axis), now);
			assert_eq!(buttons.due(now + JOIN).unwrap().button_flags(), BACK);
		}
	}

	#[test]
	fn touch_correlates_in_either_order_only_on_the_same_controller() {
		let now = Instant::now();
		for kind in [PointerEventKind::Down, PointerEventKind::Move] {
			let mut bytes = [0; 20];
			bytes[1] = kind as u8;
			let mut touch = GamepadTouch::from_bytes(&bytes).unwrap();
			for touch_first in [true, false] {
				let mut buttons = controller();
				if touch_first {
					buttons.touch(&touch, now);
					report(&mut buttons, 0, None, now);
				}
				assert_eq!(report(&mut buttons, BACK, None, now).button_flags(), 0);
				if !touch_first {
					buttons.touch(&touch, now + JOIN / 2);
				}
				assert!(buttons.due(now + JOIN).is_none());
				assert_eq!(report(&mut buttons, BACK, None, now + JOIN).button_flags(), 0);
				assert!(report(&mut buttons, 0, None, now + JOIN).recover_share);
			}
			let mut buttons = controller();
			buttons.touch(&touch, now);
			touch.index = 1;
			report(&mut buttons, BACK, None, now + JOIN * 2);
			buttons.touch(&touch, now + JOIN * 2);
			assert_eq!(buttons.due(now + JOIN * 3).unwrap().button_flags(), BACK);
		}
	}

	#[test]
	fn detached_pad_and_released_chord_do_not_replay_share() {
		let now = Instant::now();
		let mut buttons = controller();
		report(&mut buttons, BACK | A, None, now);
		assert!(!report(&mut buttons, 0, None, now).recover_share);
		let mut buttons = controller();
		report(&mut buttons, BACK, None, now);
		let mut removal = GamepadUpdate::from_bytes(&[0; 26]).unwrap();
		buttons.update(&mut removal, now);
		assert!(!removal.recover_share);
		assert!(buttons.due(now + JOIN).is_none());
	}
}
