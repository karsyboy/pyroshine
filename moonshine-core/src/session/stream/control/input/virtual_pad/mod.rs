//! Virtual gamepads on uhid: the kernel's HID driver for the emulated pad (`hid-playstation`,
//! `hid-nintendo`, `hid-microsoft`, `hid-steam`) makes the input devices, and SDL and Steam can talk
//! to the `hidraw` node as they talk to a real pad. The Steam Controller (2026 model) has no kernel
//! driver: only its `hidraw` node exists. 8BitDo's pads get a plain gamepad from `hid-generic`.
//!
//! A [`VirtualPad`] owns one uhid device and one thread. The thread answers the driver's requests
//! (feature reports, the Switch handshake), turns output reports into [`Feedback`], and sends the
//! pad's state again at the interval a real pad would, for profiles that need that.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod crc;
mod dualsense;
mod dualshock4;
mod eightbitdo;
mod steam_controller;
mod steam_native;
mod switch_pro;
mod uhid;
mod xbox_one;

pub(crate) use eightbitdo::Model as EightBitDoModel;

/// Moonlight's button flags (`*_FLAG` in `Limelight.h`).
pub(crate) mod buttons {
	pub const UP: u32 = 0x0001;
	pub const DOWN: u32 = 0x0002;
	pub const LEFT: u32 = 0x0004;
	pub const RIGHT: u32 = 0x0008;
	pub const START: u32 = 0x0010;
	pub const BACK: u32 = 0x0020;
	pub const LEFT_STICK: u32 = 0x0040;
	pub const RIGHT_STICK: u32 = 0x0080;
	pub const LEFT_SHOULDER: u32 = 0x0100;
	pub const RIGHT_SHOULDER: u32 = 0x0200;
	pub const HOME: u32 = 0x0400;
	pub const A: u32 = 0x1000;
	pub const B: u32 = 0x2000;
	pub const X: u32 = 0x4000;
	pub const Y: u32 = 0x8000;
	pub const PADDLE1: u32 = 0x01_0000;
	pub const PADDLE2: u32 = 0x02_0000;
	pub const PADDLE3: u32 = 0x04_0000;
	pub const PADDLE4: u32 = 0x08_0000;
	pub const TOUCHPAD: u32 = 0x10_0000;
	pub const MISC: u32 = 0x20_0000;
}

/// Standard gravity, in m/s².
const GRAVITY: f32 = 9.80665;

/// The emulated pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileKind {
	DualSense,
	/// A DualSense Edge: a DualSense with four back and function buttons.
	DualSenseEdge,
	DualSenseUsb,
	DualSenseEdgeUsb,
	DualShock4,
	DualShock4Usb,
	SwitchPro,
	/// The Steam Controller (2026 model).
	SteamController,
	/// The classic (2015) Steam Controller, wired.
	SteamControllerClassic,
	/// The Steam Deck's built-in controller.
	SteamDeck,
	XboxOne,
	/// An Xbox Elite Series 2 on Bluetooth: an Xbox pad with four paddles.
	XboxElite,
	/// An 8BitDo pad in its native mode.
	EightBitDo(EightBitDoModel),
}

impl ProfileKind {
	/// Whether the pad has an accelerometer and a gyroscope.
	pub fn has_motion(self) -> bool {
		match self {
			Self::XboxOne | Self::XboxElite => false,
			Self::EightBitDo(model) => model.has_motion(),
			_ => true,
		}
	}

	pub(crate) fn model_label(self) -> &'static str {
		match self {
			Self::DualSense | Self::DualSenseUsb => "DualSense",
			Self::DualSenseEdge | Self::DualSenseEdgeUsb => "DualSense Edge",
			Self::DualShock4 | Self::DualShock4Usb => "DUALSHOCK 4",
			Self::SwitchPro => "Nintendo Switch Pro Controller",
			Self::SteamController => "Steam Controller (2026)",
			Self::SteamControllerClassic => "Steam Controller (2015)",
			Self::SteamDeck => "Steam Deck",
			Self::XboxOne => "Xbox Wireless Controller",
			Self::XboxElite => "Xbox Elite Wireless Controller Series 2",
			Self::EightBitDo(model) => model.label(),
		}
	}

	/// The device name, before the sandbox's suffix. Games show the name that SDL or Steam give
	/// the vendor and product ID instead.
	pub fn name(self) -> &'static str {
		match self {
			Self::DualSense | Self::DualSenseUsb => "Moonshine PS5 controller",
			Self::DualSenseEdge | Self::DualSenseEdgeUsb => "Moonshine DualSense Edge controller",
			Self::DualShock4 | Self::DualShock4Usb => "Moonshine PS4 controller",
			Self::SwitchPro => "Moonshine Switch controller",
			Self::SteamController => "Moonshine Steam controller",
			// hid-steam names its own input devices; these keep the native product names.
			Self::SteamControllerClassic => "Steam Controller",
			Self::SteamDeck => "Steam Deck",
			Self::XboxOne => "Moonshine XOne controller",
			Self::XboxElite => "Moonshine Xbox Elite Series 2 controller",
			Self::EightBitDo(model) => model.name(),
		}
	}

	/// Whether the sandbox's name suffix applies. The native Valve pads keep their product names:
	/// the udev rule and the sandbox recognize them by their HID `phys`.
	pub fn sandbox_suffix(self) -> bool {
		!matches!(self, Self::SteamControllerClassic | Self::SteamDeck)
	}

	/// Whether a kernel driver reliably makes input devices (event and joystick nodes) for the
	/// pad. `hid-steam` makes them only while no program has the `hidraw` node open.
	fn has_input_nodes(self) -> bool {
		!matches!(
			self,
			Self::SteamController | Self::SteamControllerClassic | Self::SteamDeck
		)
	}

	fn profile(self, mac: [u8; 6]) -> Box<dyn Profile> {
		match self {
			Self::DualSense => Box::new(dualsense::DualSense::new(mac, false, false)),
			Self::DualSenseUsb => Box::new(dualsense::DualSense::new(mac, false, true)),
			Self::DualSenseEdge => Box::new(dualsense::DualSense::new(mac, true, false)),
			Self::DualSenseEdgeUsb => Box::new(dualsense::DualSense::new(mac, true, true)),
			Self::DualShock4 => Box::new(dualshock4::DualShock4::new(mac, false)),
			Self::DualShock4Usb => Box::new(dualshock4::DualShock4::new(mac, true)),
			Self::SwitchPro => Box::new(switch_pro::SwitchPro::new(mac)),
			Self::SteamController => Box::new(steam_controller::SteamController::new(mac)),
			Self::SteamControllerClassic => Box::new(steam_native::SteamNative::new(mac, false)),
			Self::SteamDeck => Box::new(steam_native::SteamNative::new(mac, true)),
			Self::XboxOne => Box::new(xbox_one::XboxOne::new(false)),
			Self::XboxElite => Box::new(xbox_one::XboxOne::new(true)),
			Self::EightBitDo(model) => Box::new(eightbitdo::EightBitDo::new(model)),
		}
	}
}

/// The battery state that a pad reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatteryState {
	Discharging,
	Charging,
	Full,
}

/// A finger on the touchpad, in `0..=1` of its width and height.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TouchPoint {
	/// The contact's tracking number (7 bits), new for each touch.
	pub id: u8,
	pub active: bool,
	pub x: f32,
	pub y: f32,
	/// `0..=1`, for pads that report it (the Steam Deck).
	pub pressure: f32,
}

/// The state of a pad, in Moonlight's terms.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PadState {
	/// Moonlight's button flags (see [`buttons`]).
	pub buttons: u32,
	pub left_trigger: u8,
	pub right_trigger: u8,
	/// X to the right, Y up.
	pub left_stick: (i16, i16),
	pub right_stick: (i16, i16),
	/// Acceleration in m/s², gravity included, in SDL's sensor axes.
	pub accel: [f32; 3],
	/// Angular speed in degrees per second, in SDL's sensor axes.
	pub gyro: [f32; 3],
	pub touch: [TouchPoint; 2],
	pub battery_state: BatteryState,
	pub battery_percent: u8,
}

impl Default for PadState {
	fn default() -> Self {
		Self {
			buttons: 0,
			left_trigger: 0,
			right_trigger: 0,
			left_stick: (0, 0),
			right_stick: (0, 0),
			// A pad that lies still and flat.
			accel: [0.0, GRAVITY, 0.0],
			gyro: [0.0; 3],
			touch: [TouchPoint::default(); 2],
			battery_state: BatteryState::Full,
			battery_percent: 100,
		}
	}
}

impl PadState {
	/// Release buttons, sticks, triggers, touch contacts and angular speed. The accelerometer
	/// keeps its last sample: zero would read as free fall rather than rest.
	pub fn neutralize(&mut self) {
		*self = Self {
			accel: self.accel,
			battery_state: self.battery_state,
			battery_percent: self.battery_percent,
			touch: self.touch.map(|point| TouchPoint { active: false, ..point }),
			..Self::default()
		};
	}

	fn pressed(&self, button: u32) -> bool {
		self.buttons & button != 0
	}

	/// The d-pad as a hat: 0 is up, then clockwise to 7; 8 is released. Opposite directions
	/// cancel out.
	fn hat(&self) -> u8 {
		let vertical = i8::from(self.pressed(buttons::DOWN)) - i8::from(self.pressed(buttons::UP));
		let horizontal = i8::from(self.pressed(buttons::RIGHT)) - i8::from(self.pressed(buttons::LEFT));
		match (vertical, horizontal) {
			(-1, 0) => 0,
			(-1, 1) => 1,
			(0, 1) => 2,
			(1, 1) => 3,
			(1, 0) => 4,
			(1, -1) => 5,
			(0, -1) => 6,
			(-1, -1) => 7,
			_ => 8,
		}
	}
}

/// A stick axis (`-32768..=32767`) as `0..=255`, 128 in the middle.
fn axis_u8(value: i16) -> u8 {
	scale_axis(i32::from(value), 255)
}

/// A stick axis with Y up as `0..=255` with Y down, 128 in the middle.
fn axis_u8_inverted(value: i16) -> u8 {
	scale_axis(-i32::from(value), 255)
}

/// `value` (`-32768..=32768`) scaled to `0..=max`, rounded.
fn scale_axis(value: i32, max: u32) -> u8 {
	let value = (value + 32768).clamp(0, 65535) as u32;
	((value * max + 32767) / 65535) as u8
}

/// `value * scale`, rounded and clamped to `i16`.
fn scale_i16(value: f32, scale: f32) -> i16 {
	(value * scale).round().clamp(-32768.0, 32767.0) as i16
}

/// What a pad asks of the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Feedback {
	/// Motor strengths, `0..=0xFFFF`.
	Rumble {
		low_frequency: u16,
		high_frequency: u16,
	},
	/// Trigger motor strengths, `0..=0xFFFF`.
	TriggerRumble {
		left: u16,
		right: u16,
	},
	Led {
		red: u8,
		green: u8,
		blue: u8,
	},
	/// A DualSense adaptive trigger effect, as the DualSense report has it.
	TriggerEffect {
		flags: u8,
		type_left: u8,
		type_right: u8,
		left: [u8; 10],
		right: [u8; 10],
	},
}

/// What a profile does with an output report.
#[derive(Debug, Default, PartialEq)]
struct Reaction {
	feedback: Vec<Feedback>,
	/// Input reports to send right away (answers to commands).
	replies: Vec<Vec<u8>>,
}

/// How the kernel sees the device.
struct Identity {
	bus: u16,
	vendor: u32,
	product: u32,
	version: u32,
	descriptor: &'static [u8],
}

/// The report layouts and protocol of one emulated pad.
trait Profile: Send {
	fn identity(&self) -> Identity;

	/// The device's `uniq` (SDL's serial), if not the pad's address.
	fn uniq(&self) -> Option<String> {
		None
	}

	/// The input report for `state`.
	fn input_report(&mut self, state: &PadState) -> Vec<u8>;

	/// A second input report that follows each [`Self::input_report`], for pads that multiplex
	/// their state over two reports (the classic Steam Controller's left pad and stick).
	fn extra_input_report(&mut self, _state: &PadState) -> Option<Vec<u8>> {
		None
	}

	/// A separate report for the battery, for pads that do not carry it in the input report.
	fn battery_report(&self, _state: &PadState) -> Option<Vec<u8>> {
		None
	}

	/// A feature report that the driver asks for, or `None` if the pad has no such report.
	fn feature_report(&mut self, _number: u8) -> Option<Vec<u8>> {
		None
	}

	/// Handle an output report (or a report that the driver sets). Replies carry `state`.
	fn output_report(&mut self, report: &[u8], state: &PadState, reaction: &mut Reaction);

	/// Handle a report that the driver sets (`number` is its report number, 0 for unnumbered
	/// reports), or refuse it with an errno.
	fn set_report(
		&mut self,
		number: u8,
		mut data: Vec<u8>,
		state: &PadState,
		reaction: &mut Reaction,
	) -> Result<(), u16> {
		if number != 0 && data.first() != Some(&number) {
			data.insert(0, number);
		}
		self.output_report(&data, state, reaction);
		Ok(())
	}

	/// How often a real pad sends its state when nothing changes, if programs rely on that.
	fn period(&self) -> Option<Duration>;

	/// Whether the pad sends its state only at [`Self::period`], never right away: for pads whose
	/// readers tell the time by counting reports.
	fn fixed_rate(&self) -> bool {
		false
	}

	/// How often the pad sends its battery report, for pads that send it on their own (programs
	/// that open the pad later would otherwise never get it). A multiple of [`Self::period`].
	fn battery_period(&self) -> Option<Duration> {
		None
	}
}

/// `EINVAL`, for a feature report the pad does not have.
const EINVAL: u16 = 22;

/// How long the pad waits for the kernel to make its nodes.
const NODES_TIMEOUT: Duration = Duration::from_secs(5);

/// The most button changes that wait for a fixed-rate pad's next reports.
const MAX_WAITING_BUTTONS: usize = 8;

struct Inner {
	profile: Box<dyn Profile>,
	state: PadState,
	/// Button states that a fixed-rate pad ([`Profile::fixed_rate`]) has not sent yet, oldest
	/// first. The last one is the current one. Without them, a tap between two reports is lost.
	waiting_buttons: VecDeque<u32>,
}

impl Inner {
	fn queue_buttons(&mut self) {
		if self.waiting_buttons.len() == MAX_WAITING_BUTTONS {
			self.waiting_buttons.pop_front();
		}
		self.waiting_buttons.push_back(self.state.buttons);
	}
}

struct Shared {
	fd: OwnedFd,
	inner: Mutex<Inner>,
}

impl Shared {
	fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
		self.inner.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn write(&self, event: &[u8]) {
		if let Err(e) = uhid::write(&self.fd, event) {
			tracing::trace!("Failed to write a uhid event: {e}");
		}
	}

	fn send_state(&self, inner: &mut Inner) {
		let report = inner.profile.input_report(&inner.state);
		self.write(&uhid::input2(&report));
		if let Some(report) = inner.profile.extra_input_report(&inner.state) {
			self.write(&uhid::input2(&report));
		}
	}

	/// See [`VirtualPad::update`].
	fn update(&self, change: impl FnOnce(&mut PadState)) {
		let mut inner = self.lock();
		let before = inner.state.clone();
		change(&mut inner.state);
		if inner.state == before {
			return;
		}
		if !inner.profile.fixed_rate() {
			self.send_state(&mut inner);
		} else if inner.state.buttons != before.buttons {
			inner.queue_buttons();
		}
		if (inner.state.battery_state, inner.state.battery_percent) != (before.battery_state, before.battery_percent)
			&& let Some(report) = inner.profile.battery_report(&inner.state)
		{
			self.write(&uhid::input2(&report));
		}
	}

	/// Send the state at the pad's interval, with the oldest button change that waits for it.
	fn send_periodic_state(&self, inner: &mut Inner) {
		let current = inner.state.buttons;
		if let Some(waiting) = inner.waiting_buttons.pop_front() {
			inner.state.buttons = waiting;
		}
		self.send_state(inner);
		inner.state.buttons = current;
	}
}

/// A virtual pad. Dropping it removes the device.
pub(crate) struct VirtualPad {
	shared: Arc<Shared>,
	phys: String,
	input_nodes: bool,
	/// Dropping this wakes and stops the thread.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl VirtualPad {
	/// Create a pad. `mac` is the pad's address, in the order it is written (`00:11:..`). It
	/// becomes the device's `uniq` (unless the profile has its own). `on_feedback` runs on the
	/// pad's thread and must not block.
	pub fn new(
		kind: ProfileKind,
		name: &str,
		phys: &str,
		mac: [u8; 6],
		on_feedback: impl Fn(Feedback) + Send + 'static,
	) -> std::io::Result<Self> {
		Self::with_fd(uhid::open()?, kind, name, phys, mac, on_feedback)
	}

	/// [`Self::new`] on an open uhid file (or, in tests, one end of a socket pair).
	pub(super) fn with_fd(
		fd: OwnedFd,
		kind: ProfileKind,
		name: &str,
		phys: &str,
		mac: [u8; 6],
		on_feedback: impl Fn(Feedback) + Send + 'static,
	) -> std::io::Result<Self> {
		let profile = kind.profile(mac);
		let identity = profile.identity();
		let uniq = profile
			.uniq()
			.unwrap_or_else(|| mac.map(|b| format!("{b:02x}")).join(":"));
		uhid::write(
			&fd,
			&uhid::create2(&uhid::DeviceInfo {
				name,
				phys,
				uniq: &uniq,
				bus: identity.bus,
				vendor: identity.vendor,
				product: identity.product,
				version: identity.version,
				descriptor: identity.descriptor,
			}),
		)?;

		let period = profile.period();
		let battery_period = profile.battery_period();
		let state = PadState::default();
		let shared = Arc::new(Shared {
			fd,
			inner: Mutex::new(Inner {
				profile,
				state,
				waiting_buttons: VecDeque::with_capacity(MAX_WAITING_BUTTONS),
			}),
		});
		let (stop_rx, stop_tx) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
		let thread = std::thread::Builder::new().name("virtual-pad".into()).spawn({
			let shared = shared.clone();
			move || {
				crate::session::scheduling::wake_early();
				run(&shared, &stop_rx, period, battery_period, &on_feedback)
			}
		})?;

		Ok(Self {
			shared,
			phys: phys.to_string(),
			input_nodes: kind.has_input_nodes(),
			stop: Some(stop_tx),
			thread: Some(thread),
		})
	}

	/// Change the state and send it: right away, or with a fixed-rate pad's next report.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		self.shared.update(change);
	}

	/// Wait until the driver made the pad's nodes, and return them: the `hidraw` node and the
	/// event and joystick nodes. It blocks for up to a few seconds.
	pub fn nodes(&self) -> Vec<String> {
		wait_for_nodes(&self.phys, self.input_nodes)
	}
}

fn wait_for_nodes(phys: &str, input_nodes: bool) -> Vec<String> {
	let start = Instant::now();
	let mut last = Vec::new();
	while start.elapsed() < NODES_TIMEOUT {
		let nodes = uhid::nodes(phys);
		// The driver adds its input devices one after the other: wait until the list holds
		// still for a moment.
		if !nodes.is_empty() && nodes == last && (!input_nodes || nodes.iter().any(|n| n.starts_with("/dev/input/"))) {
			return nodes;
		}
		last = nodes;
		std::thread::sleep(Duration::from_millis(200));
	}
	last
}

impl Drop for VirtualPad {
	fn drop(&mut self) {
		drop(self.stop.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
		self.shared.write(&uhid::destroy());
	}
}

/// The pad's thread: answer the kernel and send the state at the pad's interval.
fn run(
	shared: &Shared,
	stop: &OwnedFd,
	period: Option<Duration>,
	battery_period: Option<Duration>,
	on_feedback: &dyn Fn(Feedback),
) {
	use rustix::event::{PollFd, PollFlags, Timespec, poll};

	let mut next_report = period.map(|p| Instant::now() + p);
	let mut next_battery = battery_period.map(|_| Instant::now());
	loop {
		let timeout = next_report.map(|at| {
			let left = at.saturating_duration_since(Instant::now());
			Timespec {
				tv_sec: left.as_secs() as _,
				tv_nsec: left.subsec_nanos() as _,
			}
		});
		let mut fds = [PollFd::new(&shared.fd, PollFlags::IN), PollFd::new(stop, PollFlags::IN)];
		match poll(&mut fds, timeout.as_ref()) {
			Ok(_) | Err(rustix::io::Errno::INTR) => {},
			Err(e) => {
				tracing::warn!("Failed to wait for uhid events: {e}");
				return;
			},
		}
		if !fds[1].revents().is_empty() {
			return;
		}
		if !fds[0].revents().is_empty() {
			loop {
				match uhid::read(&shared.fd) {
					Ok(Some(event)) => {
						for feedback in handle(shared, event) {
							on_feedback(feedback);
						}
					},
					Ok(None) => break,
					Err(e) => {
						tracing::warn!("Failed to read a uhid event: {e}");
						return;
					},
				}
			}
		}
		if let (Some(at), Some(period)) = (next_report, period)
			&& Instant::now() >= at
		{
			let mut inner = shared.lock();
			shared.send_periodic_state(&mut inner);
			if let (Some(at), Some(battery_period)) = (next_battery, battery_period)
				&& Instant::now() >= at
				&& let Some(report) = inner.profile.battery_report(&inner.state)
			{
				shared.write(&uhid::input2(&report));
				next_battery = Some(Instant::now() + battery_period);
			}
			drop(inner);
			next_report = Some(at.max(Instant::now() - period) + period);
		}
	}
}

/// Answer one kernel event. Returns the feedback for the client.
fn handle(shared: &Shared, event: uhid::Event) -> Vec<Feedback> {
	let mut reaction = Reaction::default();
	match event {
		uhid::Event::Output(report) => {
			let inner = &mut *shared.lock();
			inner.profile.output_report(&report, &inner.state, &mut reaction);
		},
		uhid::Event::GetReport { id, number } => {
			let report = shared.lock().profile.feature_report(number);
			tracing::trace!(number, known = report.is_some(), "Feature report requested.");
			shared.write(&uhid::get_report_reply(id, report.as_deref().ok_or(EINVAL)));
		},
		uhid::Event::SetReport { id, number, data } => {
			let inner = &mut *shared.lock();
			let result = inner.profile.set_report(number, data, &inner.state, &mut reaction);
			shared.write(&uhid::set_report_reply(id, result.err().unwrap_or(0)));
		},
		uhid::Event::Start => tracing::trace!("uhid device started."),
		uhid::Event::Open | uhid::Event::Close | uhid::Event::Stop | uhid::Event::Other(_) => {},
	}
	for reply in &reaction.replies {
		shared.write(&uhid::input2(reply));
	}
	reaction.feedback
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hat_follows_the_dpad() {
		let hat = |buttons| {
			PadState {
				buttons,
				..Default::default()
			}
			.hat()
		};
		assert_eq!(hat(0), 8);
		assert_eq!(hat(buttons::UP), 0);
		assert_eq!(hat(buttons::UP | buttons::RIGHT), 1);
		assert_eq!(hat(buttons::RIGHT), 2);
		assert_eq!(hat(buttons::DOWN | buttons::RIGHT), 3);
		assert_eq!(hat(buttons::DOWN), 4);
		assert_eq!(hat(buttons::DOWN | buttons::LEFT), 5);
		assert_eq!(hat(buttons::LEFT), 6);
		assert_eq!(hat(buttons::UP | buttons::LEFT), 7);
		assert_eq!(hat(buttons::UP | buttons::DOWN), 8);
	}

	#[test]
	fn axes() {
		assert_eq!(axis_u8(-32768), 0);
		assert_eq!(axis_u8(0), 128);
		assert_eq!(axis_u8(32767), 255);
		assert_eq!(axis_u8_inverted(0), 128);
		assert_eq!(axis_u8_inverted(32767), 0);
		assert_eq!(axis_u8_inverted(-32768), 255);
		assert_eq!(scale_i16(1e9, 1.0), 32767);
		assert_eq!(scale_i16(-1.5, 2.0), -3);
	}

	/// The kernel's side of a pad, on the other end of a datagram socket pair: one event per
	/// datagram, as `/dev/uhid` takes and gives them.
	struct FakeKernel(std::os::unix::net::UnixDatagram);

	impl FakeKernel {
		/// The next event of type `kind`, skipping the others (the pad's regular input reports).
		fn next(&self, kind: u32) -> Vec<u8> {
			let mut buffer = vec![0u8; uhid::EVENT_SIZE];
			loop {
				let n = self.0.recv(&mut buffer).expect("an event from the pad");
				if buffer[..4] == kind.to_ne_bytes() {
					return buffer[..n].to_vec();
				}
			}
		}

		/// `UHID_SET_REPORT` (13) of feature report 0 with `data`.
		fn set_report(&self, id: u32, data: &[u8]) {
			let mut event = vec![0u8; uhid::EVENT_SIZE];
			event[..4].copy_from_slice(&13u32.to_ne_bytes());
			event[4..8].copy_from_slice(&id.to_ne_bytes());
			event[10..12].copy_from_slice(&(data.len() as u16).to_ne_bytes());
			event[12..12 + data.len()].copy_from_slice(data);
			self.0.send(&event).unwrap();
		}

		/// `UHID_GET_REPORT` (9) of feature report 0.
		fn get_report(&self, id: u32) {
			let mut event = vec![0u8; uhid::EVENT_SIZE];
			event[..4].copy_from_slice(&9u32.to_ne_bytes());
			event[4..8].copy_from_slice(&id.to_ne_bytes());
			self.0.send(&event).unwrap();
		}
	}

	fn u32_at(event: &[u8], offset: usize) -> u32 {
		u32::from_ne_bytes(event[offset..offset + 4].try_into().unwrap())
	}

	fn u16_at(event: &[u8], offset: usize) -> u16 {
		u16::from_ne_bytes(event[offset..offset + 2].try_into().unwrap())
	}

	/// A pad's whole life through its own thread: creation, input, the driver's feature requests
	/// and rumble, and destruction only after the thread (and with it the feedback callback) is
	/// gone.
	#[test]
	fn pad_answers_the_kernel_and_is_destroyed_after_its_thread() {
		const CREATE2: u32 = 11;
		const INPUT2: u32 = 12;
		const SET_REPORT_REPLY: u32 = 14;
		const GET_REPORT_REPLY: u32 = 10;
		const DESTROY: u32 = 1;

		let (pad_end, kernel_end) = std::os::unix::net::UnixDatagram::pair().unwrap();
		pad_end.set_nonblocking(true).unwrap();
		kernel_end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		let kernel = FakeKernel(kernel_end);
		let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
		let mac = [0x00, 0x11, 0x22, 0x33, 0x02, 0x00];
		let pad = VirtualPad::with_fd(
			pad_end.into(),
			ProfileKind::SteamDeck,
			"Steam Deck",
			"test/2",
			mac,
			move |f| {
				feedback_tx.send(f).unwrap();
			},
		)
		.unwrap();

		let create = kernel.next(CREATE2);
		assert!(create[4..].starts_with(b"Steam Deck\0"));
		assert!(create[132..].starts_with(b"test/2\0"));
		assert!(
			create[196..].starts_with(b"PYROVALVE02\0"),
			"the Valve serial, not the address"
		);
		assert_eq!((u32_at(&create, 264), u32_at(&create, 268)), (0x28DE, 0x1205));

		// Input arrives at once and at the Deck's interval, unchanged state included.
		pad.update(|state| state.buttons = buttons::A);
		let input = kernel.next(INPUT2);
		assert_eq!(
			usize::from(u16_at(&input, 4)),
			input.len() - 6,
			"only the report is written"
		);
		kernel.next(INPUT2);

		// hid-steam's attribute request: a set report, then the reply as a feature report.
		kernel.set_report(7, &[0, 0x83]);
		let reply = kernel.next(SET_REPORT_REPLY);
		assert_eq!((u32_at(&reply, 4), u16_at(&reply, 8)), (7, 0));
		kernel.get_report(8);
		let reply = kernel.next(GET_REPORT_REPLY);
		assert_eq!((u32_at(&reply, 4), u16_at(&reply, 8), u16_at(&reply, 10)), (8, 0, 65));
		assert_eq!(&reply[12..16], &[0, 0x83, 10, 1]);
		assert_eq!(&reply[16..20], &0x1205u32.to_le_bytes());

		// Rumble becomes feedback; what the pad cannot do is refused.
		kernel.set_report(9, &[0, 0xEB, 9, 0, 0, 0, 0x34, 0x12, 0x78, 0x56, 2, 0]);
		assert_eq!(u16_at(&kernel.next(SET_REPORT_REPLY), 8), 0);
		assert_eq!(
			feedback_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
			Feedback::Rumble {
				low_frequency: 0x1234,
				high_frequency: 0x5678
			}
		);
		kernel.set_report(10, &[0, 0x8F, 0]);
		let reply = kernel.next(SET_REPORT_REPLY);
		assert_eq!((u32_at(&reply, 4), u16_at(&reply, 8)), (10, 95));

		drop(pad);
		// The thread, which owns the callback, is gone before the device is.
		assert!(matches!(
			feedback_rx.try_recv(),
			Err(std::sync::mpsc::TryRecvError::Disconnected)
		));
		kernel.next(DESTROY);
		kernel.0.set_nonblocking(true).unwrap();
		let mut buffer = vec![0u8; uhid::EVENT_SIZE];
		assert!(kernel.0.recv(&mut buffer).is_err(), "nothing after the destruction");
	}

	/// A fixed-rate pad sends nothing between its reports, and shows every tap in them.
	#[test]
	fn fixed_rate_pads_queue_their_buttons_for_the_next_reports() {
		let (pad_end, kernel_end) = std::os::unix::net::UnixDatagram::pair().unwrap();
		kernel_end.set_nonblocking(true).unwrap();
		let kind = ProfileKind::EightBitDo(EightBitDoModel::Ultimate2Wireless);
		let shared = Shared {
			fd: pad_end.into(),
			inner: Mutex::new(Inner {
				profile: kind.profile([0; 6]),
				state: PadState::default(),
				waiting_buttons: VecDeque::new(),
			}),
		};
		let mut event = [0u8; 64];
		// The event's type and size come before the report.
		let mut next_buttons = |report_due: bool| {
			if report_due {
				shared.send_periodic_state(&mut shared.lock());
			}
			kernel_end.recv(&mut event).ok().map(|_| event[6 + 8])
		};

		for _ in 0..2 {
			shared.update(|state| state.buttons = buttons::A);
			shared.update(|state| state.gyro[0] += 1.0);
			shared.update(|state| state.buttons = 0);
		}
		shared.update(|state| state.buttons = buttons::B);
		assert_eq!(next_buttons(false), None, "no report between the pad's own");
		for expected in [1, 0, 1, 0, 2, 2] {
			assert_eq!(next_buttons(true), Some(expected));
			assert_eq!(next_buttons(false), None, "one report at a time");
		}

		// The queue is bounded, and ends with the current state whatever it dropped.
		for count in 0..MAX_WAITING_BUTTONS as u32 * 3 {
			shared.update(|state| state.buttons = if count % 2 == 0 { buttons::A } else { 0 });
		}
		shared.update(|state| state.buttons = buttons::X);
		assert_eq!(shared.lock().waiting_buttons.len(), MAX_WAITING_BUTTONS);
		let sent: Vec<_> = (0..MAX_WAITING_BUTTONS).map(|_| next_buttons(true).unwrap()).collect();
		assert_eq!(sent.last(), Some(&8));
		assert_eq!(next_buttons(true), Some(8));
	}
}
