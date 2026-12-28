//! The connected controllers, on their own thread.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

use super::event::InputEvent;
use super::gamepad::{
	ControllerIdentity, GamepadConfig, GamepadInfo, GamepadTouch, GamepadUpdate, VirtualGamepad, VirtualIdentity,
};
use super::ownership::FeedbackRoute;
use super::slot::GamepadSlot;
use super::touchpad::TouchpadSwitch;
use super::trouble::InputTrouble;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::control::FeedbackCommand;

/// Controllers a client can have: the active mask has 16 bits.
pub(super) const SLOTS: usize = 16;

type Slots<D> = Arc<Mutex<[Option<GamepadSlot<D>>; SLOTS]>>;

pub(super) enum GamepadCommand {
	/// Input from the active peer, with that peer's feedback channel.
	Input(InputEvent, mpsc::Sender<FeedbackCommand>),
	TouchpadSwitch(TouchpadSwitch, mpsc::Sender<FeedbackCommand>),
	/// The next arrivals are of a client that picked this pad, or none.
	Choice(Option<VirtualIdentity>),
	/// The controlling peer lost ownership: neutralize and unbind every
	/// controller, but keep the devices.
	RevokeOwner(oneshot::Sender<()>),
}

struct Gamepads<D: VirtualGamepad, F> {
	slots: Slots<D>,
	/// The identity each controller's client sent for its next arrival (see
	/// [`ControllerIdentity`]); the arrival takes it.
	identities: std::sync::Mutex<[Option<ControllerIdentity>; SLOTS]>,
	config: GamepadConfig,
	/// Wakes the timer task for a changed deadline.
	timer_wake: Arc<Notify>,
	create: F,
	awaited: std::sync::Mutex<Awaited>,
	trouble: Arc<InputTrouble>,
}

/// How long pads made at the launch wait for their controllers, from the
/// client's first message on.
const ARRIVAL_WAIT: Duration = Duration::from_secs(5);

/// Pads made at the launch whose controllers have not come yet. Clients report
/// their controllers one after another, each time as if there were no more.
#[derive(Default)]
struct Awaited {
	pads: u16,
	until: Option<Instant>,
}

impl Awaited {
	fn contains(&mut self, index: usize, now: Instant) -> bool {
		self.pads & (1 << index) != 0 && now < *self.until.get_or_insert(now + ARRIVAL_WAIT)
	}

	fn arrived(&mut self, index: usize) {
		self.pads &= !(1 << index);
	}
}

pub(super) async fn run_gamepad_handler<D, F>(
	mut commands: mpsc::Receiver<GamepadCommand>,
	stop: ShutdownManager<SessionShutdownReason>,
	config: GamepadConfig,
	launch: Vec<GamepadInfo>,
	create: F,
	trouble: Arc<InputTrouble>,
) where
	D: VirtualGamepad + 'static,
	F: Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<D>,
{
	let mut gamepads = Gamepads {
		slots: Arc::new(Mutex::new([const { None }; SLOTS])),
		identities: std::sync::Mutex::new([None; SLOTS]),
		config,
		timer_wake: Arc::new(Notify::new()),
		create,
		awaited: Default::default(),
		trouble,
	};
	// The application starts later and may look for controllers only once. Nobody
	// owns these pads until the client's controllers arrive.
	gamepads.prepare(&launch).await;
	// Advances gamepads with pending deadlines.
	let timer = tokio::task::spawn_local(run_timer_task(gamepads.slots.clone(), gamepads.timer_wake.clone()));

	while let Ok(Some(command)) = stop.wrap_cancel(commands.recv()).await {
		match command {
			GamepadCommand::Choice(choice) => gamepads.config.client_choice = choice,
			GamepadCommand::RevokeOwner(done) => {
				gamepads.revoke_owner().await;
				let _ = done.send(());
			},
			GamepadCommand::Input(_, owner) if owner.is_closed() => {},
			GamepadCommand::Input(event, owner) => gamepads.apply(event, &owner).await,
			GamepadCommand::TouchpadSwitch(switch, owner) if !owner.is_closed() => {
				gamepads
					.with_slot(switch.index.into(), &owner, |slot| {
						if switch.cancel_native_touch {
							slot.device.touch(&GamepadTouch::cancel_all(switch.index));
						}
						slot.pulse_touchpad_mode(Instant::now());
					})
					.await;
			},
			GamepadCommand::TouchpadSwitch(_, _) => {},
		}
	}

	// The timer owns an Arc to every slot; explicitly stop it and drop devices
	// on session shutdown so a later session cannot inherit them.
	timer.abort();
	for slot in gamepads.slots.lock().await.iter_mut() {
		*slot = None;
	}
	tracing::debug!("Input handler stopped.");
}

impl<D, F> Gamepads<D, F>
where
	D: VirtualGamepad,
	F: Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<D>,
{
	async fn prepare(&self, launch: &[GamepadInfo]) {
		let mut slots = self.slots.lock().await;
		for info in launch {
			let index = usize::from(info.index);
			if let Some(slot) = slots.get_mut(index)
				&& self.connect(slot, info, "launch").is_some()
			{
				self.awaited().pads |= 1 << index;
			}
		}
	}

	fn awaited(&self) -> std::sync::MutexGuard<'_, Awaited> {
		self.awaited.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// The timer uses the same mutex, so after this it can never advance a
	/// previous owner's state, and no native callback can reach the old (or any)
	/// peer until a new owner claims a slot. Devices stay connected: a
	/// retained-session reconnect must not look like an unplug to the running game.
	async fn revoke_owner(&self) {
		// An identity names the previous owner's controller, not the next one's.
		*self
			.identities
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = [None; SLOTS];
		for slot in self.slots.lock().await.iter_mut().flatten() {
			slot.revoke_owner();
		}
		self.trouble.forget_pads();
		self.timer_wake.notify_one();
	}

	async fn apply(&self, event: InputEvent, owner: &mpsc::Sender<FeedbackCommand>) {
		tracing::trace!(?event, "Gamepad event");
		match event {
			InputEvent::ControllerIdentity(identity) => {
				tracing::debug!("Controller identity: {identity:?}");
				let mut identities = self
					.identities
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				match identities.get_mut(usize::from(identity.index)) {
					Some(pending) => *pending = Some(identity),
					None => tracing::warn!(
						"Received the identity of gamepad {}, but there are {SLOTS} slots.",
						identity.index
					),
				}
			},
			InputEvent::GamepadInfo(info) => {
				let identity = self
					.identities
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner)
					.get_mut(usize::from(info.index))
					.and_then(Option::take);
				let info = identity.map_or(info, |identity| info.identified(identity));
				let mut slots = self.slots.lock().await;
				let Some(slot) = slots.get_mut(usize::from(info.index)) else {
					tracing::warn!("Received info for gamepad {}, but there are {SLOTS} slots.", info.index);
					return;
				};
				self.awaited().arrived(info.index.into());
				let connected = self.connect(slot, &info, "arrival");
				self.trouble.pad(info.index.into(), connected.is_some());
				if let Some(slot) = connected {
					slot.claim(owner);
				}
			},
			InputEvent::GamepadTouch(touch) => {
				self.with_slot(touch.index.into(), owner, |slot| slot.device.touch(&touch))
					.await
			},
			InputEvent::GamepadMotion(motion) => {
				self.with_slot(motion.index.into(), owner, |slot| slot.device.set_motion(&motion))
					.await
			},
			InputEvent::GamepadBattery(battery) => {
				self.with_slot(battery.index.into(), owner, |slot| slot.device.set_battery(&battery))
					.await
			},
			InputEvent::GamepadUpdate(update) => self.update(&update, owner).await,
			// Haptics are always on.
			InputEvent::GamepadEnableHaptics => {},
			_ => tracing::warn!("Gamepad handler received unexpected non-gamepad event."),
		}
	}

	/// Give `owner` the connected gamepad `index`, and change it. Never waits on
	/// the owner's feedback channel, so a full channel cannot stall gamepad
	/// commands or shutdown.
	async fn with_slot(
		&self,
		index: usize,
		owner: &mpsc::Sender<FeedbackCommand>,
		apply: impl FnOnce(&mut GamepadSlot<D>),
	) {
		match self.slots.lock().await.get_mut(index) {
			Some(Some(slot)) => {
				slot.claim(owner);
				apply(slot);
			},
			Some(None) => tracing::warn!("Received input for gamepad {index}, which is not connected."),
			None => tracing::warn!("Received input for gamepad {index}, but there are {SLOTS} slots."),
		}
	}

	async fn update(&self, update: &GamepadUpdate, owner: &mpsc::Sender<FeedbackCommand>) {
		let index = usize::from(update.index);
		if index >= SLOTS {
			tracing::warn!("Received input for gamepad {index}, but there are {SLOTS} slots.");
			return;
		}
		let is_active = |index: usize| update.active_gamepad_mask & (1 << index) != 0;
		let mut slots = self.slots.lock().await;
		// Some clients (e.g. Moonlight Android OSC) send GamepadUpdate without a
		// preceding GamepadInfo. Auto-create a default gamepad in that case.
		if slots[index].is_none() && is_active(index) {
			let connected = self.connect(
				&mut slots[index],
				&GamepadInfo::default_for_index(index as u8),
				"missing arrival",
			);
			self.trouble.pad(index, connected.is_some());
		}
		match &mut slots[index] {
			Some(slot) => {
				slot.claim(owner);
				let now = Instant::now();
				slot.apply_update(update, now);
			},
			None => tracing::warn!("Received input for gamepad {index}, which is not connected."),
		}
		// The client reports controllers that are no longer present: that is a
		// real removal, so destroy the device. The remap state is owned by the
		// slot, so dropping it resets hold-to-Home.
		let now = Instant::now();
		self.awaited().arrived(index);
		self.trouble.keep_pads(update.active_gamepad_mask);
		for (index, slot) in slots.iter_mut().enumerate() {
			if slot.is_some() && !is_active(index) && !self.awaited().contains(index, now) {
				tracing::debug!(index, active_mask = update.active_gamepad_mask, "Gamepad disconnected.");
				*slot = None;
			}
		}
	}

	/// Make `slot` hold a device for `info`, reusing a compatible one. `None` if
	/// a required device could not be created.
	fn connect<'a>(
		&self,
		slot: &'a mut Option<GamepadSlot<D>>,
		info: &GamepadInfo,
		source: &'static str,
	) -> Option<&'a mut GamepadSlot<D>> {
		let identity = info.virtual_identity(&self.config);
		let previous = slot.as_ref().map(|slot| slot.identity);
		tracing::debug!(
			?info, source, ?previous, profile = ?identity,
			emulation = ?self.config.emulation, xbox_fallback = ?self.config.xbox_fallback,
			playstation_fallback = ?self.config.playstation_fallback, motion_profile = ?self.config.motion_profile,
			action = if previous == Some(identity) { "reuse" } else if previous.is_some() { "replace" } else { "create" },
			"Selected virtual gamepad identity"
		);
		if slot.as_ref().is_some_and(|slot| slot.identity == identity) {
			// Same native device: keep it plugged in for the running game.
			let slot = slot.as_mut()?;
			slot.refresh(info);
			return Some(slot);
		}
		// Destroy the old UHID device before reusing its MAC. This also handles
		// late arrivals after compatibility creation and a changed subtype.
		*slot = None;
		match GamepadSlot::new(info, &self.config, self.timer_wake.clone(), &self.create) {
			Ok(created) => Some(slot.insert(created)),
			Err(error) => {
				tracing::warn!(index = info.index, %error, "Failed to create a gamepad");
				None
			},
		}
	}
}

/// Retry interval for feedback an owner's full channel could not take.
const FEEDBACK_RETRY: Duration = Duration::from_millis(5);

async fn run_timer_task<D: VirtualGamepad>(gamepads: Slots<D>, wake: Arc<Notify>) {
	loop {
		// Find the soonest deadline across all gamepads, retrying pending
		// feedback (see `FeedbackRoute::deliver`) until it is accepted.
		let next_deadline = {
			let gamepads = gamepads.lock().await;
			let pending = gamepads
				.iter()
				.flatten()
				.fold(false, |pending, slot| slot.route.flush_pending() | pending);
			gamepads
				.iter()
				.filter_map(|s| s.as_ref().and_then(|s| s.next_deadline()))
				.chain(pending.then(|| Instant::now() + FEEDBACK_RETRY))
				.min()
		};

		let timer = async {
			match next_deadline {
				Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
				None => std::future::pending::<()>().await,
			}
		};

		tokio::select! {
			_ = timer => {},
			_ = wake.notified() => {},
		}

		// Advance any gamepad whose deadline has passed.
		let now = Instant::now();
		let mut gamepads = gamepads.lock().await;
		for slot in gamepads.iter_mut().flatten() {
			if slot.next_deadline().is_some_and(|d| now >= d) {
				slot.advance(now);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A client's report that changes buttons and sticks is one report of the pad: a game never
	/// reads the new buttons with the old sticks.
	#[tokio::test]
	async fn a_clients_report_is_one_report_of_the_pad() {
		use super::super::gamepad::Gamepad;

		let (pad_end, kernel) = std::os::unix::net::UnixDatagram::pair().unwrap();
		pad_end.set_nonblocking(true).unwrap();
		kernel.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
		let pad_end = std::cell::RefCell::new(Some(std::os::fd::OwnedFd::from(pad_end)));
		let gamepads = Gamepads {
			slots: Arc::new(Mutex::new([const { None }; SLOTS])),
			identities: Default::default(),
			config: GamepadConfig::default(),
			timer_wake: Arc::default(),
			create: |_: &GamepadInfo, _, identity| Gamepad::on_fd(pad_end.take().unwrap(), identity),
			awaited: Default::default(),
			trouble: Arc::default(),
		};
		let mut packet = [0u8; 26];
		packet[4] = 1;
		packet[8..10].copy_from_slice(&0x1000u16.to_le_bytes());
		packet[10] = 255;
		packet[12..14].copy_from_slice(&i16::MAX.to_le_bytes());
		let (owner, _feedback) = mpsc::channel(1);
		let update = InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&packet).unwrap());
		gamepads.apply(update, &owner).await;

		let mut event = [0; 4096];
		// The device's creation, as an Xbox pad: it repeats nothing on its own, so every report
		// is counted.
		kernel.recv(&mut event).unwrap();
		kernel.recv(&mut event).unwrap();
		// The event's type and size come before the report: its ID, the left stick's X axis, and
		// further on the left trigger and the face buttons.
		let report = &event[6..];
		assert_eq!(report[1..3], [0xff, 0xff], "the stick");
		assert_eq!(report[9..11], 1023u16.to_le_bytes(), "the trigger");
		assert_eq!(report[14], 1, "the A button");
		assert!(kernel.recv(&mut event).is_err(), "one report");
	}

	#[test]
	fn a_pad_made_at_the_launch_waits_only_so_long() {
		let start = Instant::now();
		let mut awaited = Awaited {
			pads: 0b110,
			until: None,
		};
		// The wait starts with the client's first message, however late.
		assert!(awaited.contains(1, start));
		assert!(!awaited.contains(0, start));
		awaited.arrived(1);
		assert!(!awaited.contains(1, start));
		assert!(awaited.contains(2, start + ARRIVAL_WAIT - Duration::from_millis(1)));
		assert!(!awaited.contains(2, start + ARRIVAL_WAIT), "it was unplugged meanwhile");
	}
}
