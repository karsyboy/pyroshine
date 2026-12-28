//! One connected controller: its virtual device, button remapping and feedback.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use super::gamepad::{GamepadConfig, GamepadInfo, GamepadUpdate, VirtualGamepad, VirtualIdentity};
use super::ownership::FeedbackRoute;
use super::remap::{BACK_FLAG, HoldToHome, HoldTransition};
use crate::session::stream::control::FeedbackCommand;
use crate::session::stream::control::feedback::RumbleCommand;

const TOUCHPAD_PULSE_DURATION: Duration = Duration::from_millis(150);

/// Per-gamepad slot holding the virtual device, remap state, feedback route
/// and rumble tracking.
///
/// A slot's device lives as long as its identity: it is destroyed only when
/// the client reports the controller gone (active mask), an arrival needs a
/// different virtual identity, or the session ends. Ownership changes only
/// neutralize the device and rebind its feedback route.
pub(super) struct GamepadSlot<D: VirtualGamepad> {
	/// Arrival metadata of the current owner's controller.
	pub info: GamepadInfo,
	/// Native identity of `device`; arrivals that keep it reuse the device.
	pub identity: VirtualIdentity,
	/// The underlying virtual device.
	pub device: D,

	/// Hold-to-Home button remap state machine.
	remap: HoldToHome,

	/// Current owner's feedback destination, shared with the pad's thread.
	pub route: FeedbackRoute,

	/// Gamepad index assigned by the client (0-15).
	index: u8,

	/// Wakes the timer task when a new hold-to-Home deadline is set.
	timer_wake: Arc<Notify>,

	/// Rumble intensity for the hold-to-Home activation pulse (0.0-1.0).
	home_rumble_intensity: f64,

	/// Duration of the hold-to-Home activation rumble pulse.
	home_rumble_duration: Duration,

	/// Instant at which the hold-to-Home rumble pulse should be turned off,
	/// or `None` if no pulse is active.
	home_rumble_off_at: Option<Instant>,
	touchpad_rumble_off_at: Option<Instant>,
	share_release: Option<Instant>,
}

impl<D: VirtualGamepad> GamepadSlot<D> {
	pub fn new(
		info: &GamepadInfo,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
		create_gamepad: &impl Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<D>,
	) -> std::io::Result<Self> {
		let identity = info.virtual_identity(config);
		let route = FeedbackRoute::new(info.index, identity.has_motion(), timer_wake.clone());
		route.set_trigger_motors(info.has_trigger_rumble());
		let device = create_gamepad(info, route.clone(), identity)?;
		Ok(Self {
			info: *info,
			identity,
			device,
			remap: HoldToHome::new(config),
			route,
			index: info.index,
			timer_wake,
			home_rumble_intensity: config.home_button.rumble_intensity,
			home_rumble_duration: Duration::from_millis(config.home_button.rumble_duration_ms),
			home_rumble_off_at: None,
			touchpad_rumble_off_at: None,
			share_release: None,
		})
	}

	pub(super) fn refresh(&mut self, info: &GamepadInfo) {
		let layout = info.touch_layout(self.identity);
		if self.info.touch_layout(self.identity) != layout {
			// Release the old points before changing the mapping of finger IDs.
			self.device.touch(&super::gamepad::GamepadTouch::cancel_all(info.index));
			self.device.set_touch_layout(layout);
		}
		self.route.set_trigger_motors(info.has_trigger_rumble());
		self.info = *info;
	}

	/// Bind the device to the peer whose input is being applied; the route
	/// replays persistent state and motion enables without blocking.
	pub fn claim(&mut self, owner: &mpsc::Sender<FeedbackCommand>) {
		if self.route.claim(owner) {
			tracing::debug!(index = self.index, "Gamepad bound to the controlling peer");
		}
	}

	pub(super) fn pulse_touchpad_mode(&mut self, now: Instant) {
		if self.info.has_rumble() && self.route.start_touchpad_pulse() {
			self.touchpad_rumble_off_at = Some(now + TOUCHPAD_PULSE_DURATION);
			self.timer_wake.notify_one();
		}
	}

	/// Ownership was lost: stop the shortcut pulse at the old owner, cancel
	/// any pending Home/Guide transition, return every input to rest and
	/// unbind feedback. The device stays connected.
	pub fn revoke_owner(&mut self) {
		if self.touchpad_rumble_off_at.take().is_some() {
			self.route.stop_touchpad_pulse();
		}
		if self.home_rumble_off_at.take().is_some() {
			self.send_rumble(0, 0);
		}
		self.share_release = None;
		self.remap.cancel();
		self.device.neutralize();
		self.route.revoke();
	}

	/// Apply a report of the client: its buttons through the remap layer, sticks and triggers as
	/// they are. The device gets them as one change, so that the game never reads the new buttons
	/// with the old sticks. Returns any transition.
	pub fn apply_update(&mut self, update: &GamepadUpdate, now: Instant) -> HoldTransition {
		let flags = update.button_flags();
		let had_deadline = self.next_deadline().is_some();
		// Recover only a native tap, never a new Home or touchpad shortcut.
		if update.recover_share {
			self.share_release = Some(now + Duration::from_millis(60));
		} else if flags != 0 {
			self.share_release = None;
		}
		let (remapped, transition) = self.remap.apply(flags, now);
		let buttons = self.with_share(remapped, now);
		self.device.apply_update(update, buttons);
		self.check_rumble(now);
		let transition = self.maybe_fire_rumble(transition, now);
		// Only wake the timer task when a deadline was armed, updated, or cleared.
		if had_deadline || self.next_deadline().is_some() {
			self.timer_wake.notify_one();
		}
		transition
	}

	/// Advance the remap state machine using internally tracked button state.
	pub fn advance(&mut self, now: Instant) -> HoldTransition {
		if !self.route.is_owned() {
			// Defensive: revocation already cancelled the timers.
			self.share_release = None;
			self.remap.cancel();
			self.home_rumble_off_at = None;
			self.touchpad_rumble_off_at = None;
			self.device.neutralize();
			return HoldTransition::None;
		}
		self.check_rumble(now);
		let (remapped, transition) = self.remap.advance(now);
		let buttons = self.with_share(remapped, now);
		self.device.set_pressed(buttons);
		self.maybe_fire_rumble(transition, now)
	}

	/// `flags` with Share while a recovered tap of it is held.
	fn with_share(&mut self, flags: u32, now: Instant) -> u32 {
		if self.share_release.is_some_and(|at| now >= at) {
			self.share_release = None;
		}
		if self.share_release.is_some() {
			flags | BACK_FLAG
		} else {
			flags
		}
	}

	/// The next time at which `advance()` should be called, or `None`.
	/// Includes both remap deadlines and the rumble turn-off deadline.
	pub fn next_deadline(&self) -> Option<Instant> {
		let remap = self.remap.next_deadline();
		let rumble = self.home_rumble_off_at;
		remap
			.into_iter()
			.chain(rumble)
			.chain(self.touchpad_rumble_off_at)
			.chain(self.share_release)
			.min()
	}

	fn check_rumble(&mut self, now: Instant) {
		if self.touchpad_rumble_off_at.is_some_and(|off_at| now >= off_at) {
			self.touchpad_rumble_off_at = None;
			self.route.stop_touchpad_pulse();
		}
		if let Some(off_at) = self.home_rumble_off_at
			&& now >= off_at
		{
			self.send_rumble(0, 0);
			self.home_rumble_off_at = None;
		}
	}

	fn maybe_fire_rumble(&mut self, transition: HoldTransition, now: Instant) -> HoldTransition {
		if transition == HoldTransition::HomeActivated
			&& self.home_rumble_off_at.is_none()
			&& self.home_rumble_intensity > 0.0
			&& !self.home_rumble_duration.is_zero()
		{
			let intensity = (self.home_rumble_intensity * u16::MAX as f64) as u16;
			self.send_rumble(intensity, intensity);
			self.home_rumble_off_at = Some(now + self.home_rumble_duration);
		}
		transition
	}

	fn send_rumble(&self, low_frequency: u16, high_frequency: u16) {
		self.route.deliver(FeedbackCommand::Rumble(RumbleCommand {
			id: self.index as u16,
			low_frequency,
			high_frequency,
		}));
	}
}

impl<D: VirtualGamepad> Drop for GamepadSlot<D> {
	fn drop(&mut self) {
		// Release input and shortcut pulses before destroying/reusing a slot.
		if self.touchpad_rumble_off_at.is_some() {
			self.route.stop_touchpad_pulse();
		}
		self.device.neutralize();
		if self.home_rumble_off_at.is_some() {
			self.send_rumble(0, 0);
		}
	}
}
