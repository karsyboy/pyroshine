mod valve;

use inputtino::{
	BatteryState as InputtinoBatterState, DeviceDefinition, Joypad, JoypadMotionType, JoypadStickPosition, PS5Joypad,
	SwitchJoypad, XboxOneJoypad,
};
use serde::{Deserialize, Serialize};
use strum_macros::FromRepr;

use super::ownership::FeedbackRoute;
use crate::session::stream::control::{
	FeedbackCommand,
	feedback::{RumbleCommand, SetLedCommand, TriggerEffectCommand},
};

const SONY_VENDOR: u16 = 0x054c;
const DUALSENSE_PRODUCT: u16 = 0x0ce6;
const DUALSENSE_EDGE_PRODUCT: u16 = 0x0df2;

/// Intentional synthetic Guide shortcut. Physical Guide is already carried by
/// Moonlight's SPECIAL flag; no shortcut is needed for clients that send it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeTrigger {
	Disabled,
	HoldBack,
	BackStart,
}

/// Home/Guide policy. An omitted trigger retains legacy `hold_ms` semantics;
/// the default zero threshold leaves ordinary controller input untouched.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeButtonConfig {
	/// None means legacy: nonzero hold_ms selects HoldBack, zero disables it.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub trigger: Option<HomeTrigger>,
	/// Hold threshold; zero disables synthetic remapping for every policy.
	pub hold_ms: u64,
	/// Activation rumble duration; zero disables the pulse.
	pub rumble_duration_ms: u64,
	/// Activation rumble intensity (0.0-1.0).
	pub rumble_intensity: f64,
	/// Drop physical Guide, independently of synthetic shortcut activation.
	pub suppress_home: bool,
}

impl HomeButtonConfig {
	pub fn trigger(&self) -> HomeTrigger {
		if self.hold_ms == 0 {
			HomeTrigger::Disabled
		} else {
			self.trigger.unwrap_or(HomeTrigger::HoldBack)
		}
	}
}

impl Default for HomeButtonConfig {
	fn default() -> Self {
		Self {
			trigger: None,
			hold_ms: 0,
			rumble_duration_ms: 50,
			rumble_intensity: 0.5,
			suppress_home: false,
		}
	}
}

/// Configuration for gamepad input handling.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadConfig {
	/// Configuration for the intentional Home shortcut.
	pub home_button: HomeButtonConfig,
	/// Virtual controller family; auto preserves native client features.
	pub emulation: GamepadEmulation,
}

#[derive(Default, Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamepadEmulation {
	#[default]
	Auto,
	Xbox,
	Playstation,
	Nintendo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, FromRepr)]
#[repr(u8)]
pub(crate) enum GamepadKind {
	Unknown = 0x00,
	Xbox = 0x01,
	PlayStation = 0x02,
	Nintendo = 0x03,
	Steam = 0x04,
}

#[derive(Copy, Clone, Debug)]
#[repr(u16)]
enum GamepadCapability {
	/// Reports values between 0x00 and 0xFF for trigger axes.
	_AnalogTriggers = 0x01,

	/// Can rumble.
	_Rumble = 0x02,

	/// Can rumble triggers.
	_TriggerRumble = 0x04,

	/// Reports touchpad events.
	_Touchpad = 0x08,

	/// Can report accelerometer events.
	_Acceleration = 0x10,

	/// Can report gyroscope events.
	_Gyro = 0x20,

	/// Reports battery state.
	_BatteryState = 0x40,

	// Can set RGB LED state.
	_RgbLed = 0x80,

	/// LI_CCAP_DUALSENSE_EDGE; subtype, never a new controller family.
	DualSenseEdge = 0x200,
	XboxElite = 0x400,
	SteamController = 0x800,
	SteamDeck = 0x1000,
	XboxEliteSeries2 = 0x2000,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GamepadInfo {
	pub index: u8,
	kind: GamepadKind,
	capabilities: u16,
	supported_buttons: u32,
}

impl GamepadInfo {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // kind
			+ std::mem::size_of::<u16>() // capabilities
			+ std::mem::size_of::<u32>() // supported_buttons
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadInfo, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			kind: GamepadKind::from_repr(buffer[1]).unwrap_or_else(|| {
				tracing::warn!("Unknown gamepad kind: {}; using compatibility device", buffer[1]);
				GamepadKind::Unknown
			}),
			capabilities: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			supported_buttons: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
		})
	}

	fn is_dualsense_edge(&self) -> bool {
		self.kind == GamepadKind::PlayStation && self.has_capability(&GamepadCapability::DualSenseEdge)
	}

	fn playstation_product(&self) -> u16 {
		if self.is_dualsense_edge() {
			DUALSENSE_EDGE_PRODUCT
		} else {
			DUALSENSE_PRODUCT
		}
	}

	pub fn default_for_index(index: u8) -> Self {
		Self {
			index,
			kind: GamepadKind::Unknown,
			capabilities: 0,
			supported_buttons: 0,
		}
	}

	fn has_capability(&self, capability: &GamepadCapability) -> bool {
		(self.capabilities & *capability as u16) != 0
	}

	/// The virtual device this arrival produces under `policy`.
	pub fn virtual_identity(&self, policy: GamepadEmulation) -> VirtualIdentity {
		match policy {
			GamepadEmulation::Xbox => VirtualIdentity::Xbox,
			GamepadEmulation::Nintendo => VirtualIdentity::Switch,
			GamepadEmulation::Playstation => {
				if self.is_dualsense_edge() {
					VirtualIdentity::DualSenseEdge
				} else {
					VirtualIdentity::DualSense
				}
			},
			GamepadEmulation::Auto => match self.kind {
				GamepadKind::Xbox if self.has_capability(&GamepadCapability::XboxElite) => {
					if self.has_capability(&GamepadCapability::XboxEliteSeries2) {
						VirtualIdentity::XboxEliteSeries2
					} else {
						VirtualIdentity::XboxElite
					}
				},
				GamepadKind::PlayStation => {
					if self.is_dualsense_edge() {
						VirtualIdentity::DualSenseEdge
					} else {
						VirtualIdentity::DualSense
					}
				},
				GamepadKind::Nintendo => VirtualIdentity::Switch,
				GamepadKind::Steam => match self.capabilities
					& (GamepadCapability::SteamController as u16 | GamepadCapability::SteamDeck as u16)
				{
					0x800 => VirtualIdentity::SteamController,
					0x1000 => VirtualIdentity::SteamDeck,
					// Missing or contradictory metadata must not select native hardware.
					_ => VirtualIdentity::Xbox,
				},
				_ => VirtualIdentity::Xbox,
			},
		}
	}
}

/// Models that determine native hardware identity and slot recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualIdentity {
	Xbox,
	XboxElite,
	XboxEliteSeries2,
	DualSense,
	DualSenseEdge,
	Switch,
	SteamController,
	SteamDeck,
}

impl VirtualIdentity {
	pub fn has_motion(self) -> bool {
		matches!(
			self,
			Self::DualSense | Self::DualSenseEdge | Self::SteamController | Self::SteamDeck
		)
	}

	fn is_valve(self) -> bool {
		matches!(self, Self::SteamController | Self::SteamDeck)
	}

	fn kind(self) -> GamepadKind {
		match self {
			Self::Xbox | Self::XboxElite | Self::XboxEliteSeries2 => GamepadKind::Xbox,
			Self::DualSense | Self::DualSenseEdge => GamepadKind::PlayStation,
			Self::Switch => GamepadKind::Nintendo,
			Self::SteamController | Self::SteamDeck => GamepadKind::Steam,
		}
	}
}

/// Operations the gamepad thread applies to a virtual controller.
///
/// Implemented by the Inputtino-backed [`Gamepad`]; tests substitute a
/// recording device to exercise ownership without uinput/uhid access.
pub(crate) trait VirtualGamepad {
	/// Return every persistent input to rest without removing the device.
	fn neutralize(&mut self);
	fn set_pressed(&self, button_flags: u32);
	fn apply_update(&self, update: &GamepadUpdate);
	fn touch(&mut self, touch: &GamepadTouch);
	fn set_motion(&self, motion: &GamepadMotion);
	fn set_battery(&self, battery: &GamepadBattery);
}

#[derive(Debug)]
pub(crate) struct GamepadTouch {
	pub index: u8,
	event_type: u8,
	touchpad: u8,
	// payload byte 2 is reserved; byte 3 is touchpad index.
	pointer_id: u32,
	pub x: f32,
	pub y: f32,
	pub pressure: f32,
}

impl GamepadTouch {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // event_type
			+ std::mem::size_of::<u16>() // zero
			+ std::mem::size_of::<u32>() // pointer_id
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // pressure
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadTouch, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		// Cancellation ignores coordinates/pressure by protocol contract. A
		// non-finite unused coordinate must not prevent releasing a contact.
		let cancelled = matches!(buffer[1], 4 | 7);
		let x = if cancelled {
			0.0
		} else {
			f32::from_le_bytes(buffer[8..12].try_into().unwrap())
		};
		let y = if cancelled {
			0.0
		} else {
			f32::from_le_bytes(buffer[12..16].try_into().unwrap())
		};
		let pressure = if cancelled {
			0.0
		} else {
			f32::from_le_bytes(buffer[16..20].try_into().unwrap())
		};
		// `clamp` keeps NaN, which would otherwise reach the touchpad conversion.
		if !x.is_finite() || !y.is_finite() || !pressure.is_finite() {
			tracing::warn!(?x, ?y, ?pressure, "Ignoring gamepad touch with non-finite values");
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			event_type: buffer[1],
			touchpad: buffer[3],
			pointer_id: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			x: x.clamp(0.0, 1.0),
			y: y.clamp(0.0, 1.0),
			pressure: pressure.clamp(0.0, 1.0),
		})
	}
}

#[derive(Debug)]
pub(crate) struct GamepadUpdate {
	pub index: u16,
	pub active_gamepad_mask: u16,
	button_flags: u32,
	left_trigger: u8,
	right_trigger: u8,
	left_stick: (i16, i16),
	right_stick: (i16, i16),
}

impl GamepadUpdate {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u16>()   // header
			+ std::mem::size_of::<u16>() // index
			+ std::mem::size_of::<u16>() // active gamepad mask
			+ std::mem::size_of::<u16>() // mid B
			+ std::mem::size_of::<u16>() // button flags
			+ std::mem::size_of::<u8>()  // left trigger
			+ std::mem::size_of::<u8>()  // right trigger
			+ std::mem::size_of::<i16>() // left stick x
			+ std::mem::size_of::<i16>() // left stick y
			+ std::mem::size_of::<i16>() // right stick x
			+ std::mem::size_of::<i16>() // right stick y
			+ std::mem::size_of::<i16>() // tail a
			+ std::mem::size_of::<i16>() // button flags 2
			+ std::mem::size_of::<i16>() // tail b
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadUpdate, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			active_gamepad_mask: u16::from_le_bytes(buffer[4..6].try_into().unwrap()),
			button_flags: u16::from_le_bytes(buffer[8..10].try_into().unwrap()) as u32
				| (u16::from_le_bytes(buffer[22..24].try_into().unwrap()) as u32) << 16,
			left_trigger: buffer[10],
			right_trigger: buffer[11],
			left_stick: (
				i16::from_le_bytes(buffer[12..14].try_into().unwrap()),
				i16::from_le_bytes(buffer[14..16].try_into().unwrap()),
			),
			right_stick: (
				i16::from_le_bytes(buffer[16..18].try_into().unwrap()),
				i16::from_le_bytes(buffer[18..20].try_into().unwrap()),
			),
		})
	}

	pub fn button_flags(&self) -> u32 {
		self.button_flags
	}
}

#[derive(Debug)]
pub(crate) struct GamepadMotion {
	pub index: u8,
	motion_type: JoypadMotionType,
	// zero: [u8; 2], // Alignment/reserved
	x: f32,
	y: f32,
	z: f32,
}

impl GamepadMotion {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // motion type
			+ std::mem::size_of::<u16>() // alignment/reserved
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // z
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadMotion, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			motion_type: match buffer[1] {
				1 => JoypadMotionType::ACCELERATION,
				2 => JoypadMotionType::GYROSCOPE,
				_ => {
					tracing::warn!("Unknown gamepad motion type: {}", buffer[1]);
					return Err(());
				},
			},
			// zero: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			x: finite_motion(buffer[4..8].try_into().unwrap())?,
			y: finite_motion(buffer[8..12].try_into().unwrap())?,
			z: finite_motion(buffer[12..16].try_into().unwrap())?,
		})
	}
}

/// Motion samples are passed to the native device; reject NaN/infinity
/// instead of relying on float-to-integer conversion behavior there.
fn finite_motion(bytes: [u8; 4]) -> Result<f32, ()> {
	let value = f32::from_le_bytes(bytes);
	if !value.is_finite() {
		tracing::warn!(?value, "Ignoring gamepad motion with a non-finite value");
		return Err(());
	}
	Ok(value)
}

#[derive(Debug, FromRepr)]
#[repr(u8)]
enum BatteryState {
	Unknown = 0x00,
	NotPresent = 0x01,
	Discharging = 0x02,
	Charging = 0x03,
	NotCharging = 0x04,
	Full = 0x05,
	PercentageUnknown = 0xFF,
}

#[derive(Debug)]
pub(crate) struct GamepadBattery {
	pub index: u8,
	battery_state: BatteryState,
	battery_percentage: u8,
}

impl GamepadBattery {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // battery state
			+ std::mem::size_of::<u8>() // battery percentage
			+ std::mem::size_of::<u8>() // padding
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadBattery, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			battery_state: BatteryState::from_repr(buffer[1])
				.ok_or_else(|| tracing::warn!("Unknown battery state: {}", buffer[1]))?,
			battery_percentage: buffer[2],
		})
	}
}

enum NativeGamepad {
	Inputtino(Joypad),
	Valve(valve::ValveGamepad),
}

pub(crate) struct Gamepad {
	/// The selected native backend, used to inject button presses, stick
	/// positions, triggers, touchpad events, and motion data.
	gamepad: NativeGamepad,
	/// Touchpad contacts currently placed, released when ownership is lost.
	fingers: std::collections::BTreeSet<u32>,
}

impl Gamepad {
	/// Create the native device. Its feedback callbacks hold `route`, never a
	/// particular peer's channel, so the device can outlive its first owner.
	///
	/// `device_tag` (Game Mode only) tags the device for the session's application sandbox:
	/// its `phys` starts with the tag and its name ends in [`crate::sandbox::NAME_SUFFIX`], so
	/// the sandbox's device task adds it and the udev rule keeps it from the desktop's user.
	/// Desktop Mode streams to the desktop, so its devices stay untagged. `uniq` keeps the
	/// MAC-like form, so the pad's identity (Steam's saved settings, SDL's serial) stays.
	pub fn new(
		info: &GamepadInfo,
		route: FeedbackRoute,
		policy: GamepadEmulation,
		device_tag: Option<&str>,
	) -> Result<Self, ()> {
		let phys = device_tag.map(|tag| format!("{tag}{}", info.index));
		let identity = info.virtual_identity(policy);
		let kind = identity.kind();
		tracing::debug!(index = info.index, incoming = ?info.kind, ?policy, virtual_identity = ?identity,
			edge = info.is_dualsense_edge(), supported_buttons = format_args!("{:#010x}", info.supported_buttons),
			capabilities = format_args!("{:#06x}", info.capabilities),
			"Creating virtual controller");
		if identity.is_valve() {
			return Ok(Self {
				gamepad: NativeGamepad::Valve(
					valve::ValveGamepad::new(identity, info.index, route, phys.as_deref())
						.map_err(|e| tracing::warn!("Failed to create Valve controller: {e}"))?,
				),
				fingers: Default::default(),
			});
		}
		let id = format!("00:11:22:33:44:{:02x}", info.index);
		let phys = phys.as_deref().unwrap_or(id.as_str());
		let name = |name: &str| match device_tag {
			Some(_) => format!("{name}{}", crate::sandbox::NAME_SUFFIX),
			None => name.to_string(),
		};
		let definition = match kind {
			GamepadKind::Unknown | GamepadKind::Steam | GamepadKind::Xbox => DeviceDefinition::new(
				&name(match identity {
					VirtualIdentity::XboxElite => "Moonshine Xbox Elite controller",
					VirtualIdentity::XboxEliteSeries2 => "Moonshine Xbox Elite Series 2 controller",
					_ => "Moonshine XOne controller",
				}),
				0x045e,
				match identity {
					VirtualIdentity::XboxElite => 0x02e3,
					VirtualIdentity::XboxEliteSeries2 => 0x0b00,
					_ => 0x02dd,
				},
				0x0100,
				phys,
				id.as_str(),
			),
			GamepadKind::PlayStation => DeviceDefinition::new(
				&name(if info.is_dualsense_edge() {
					"Moonshine DualSense Edge controller"
				} else {
					"Moonshine PS5 controller"
				}),
				SONY_VENDOR,
				info.playstation_product(),
				0x8111,
				phys,
				id.as_str(),
			),
			GamepadKind::Nintendo => DeviceDefinition::new(
				&name("Moonshine Switch controller"),
				0x057e,
				0x2009,
				0x8111,
				phys,
				id.as_str(),
			),
		};

		if kind == GamepadKind::PlayStation {
			tracing::debug!(
				vendor = format_args!("{SONY_VENDOR:#06x}"),
				product = format_args!("{:#06x}", info.playstation_product()),
				"Selected virtual PlayStation identity"
			);
		}

		let mut gamepad = match kind {
			GamepadKind::Unknown | GamepadKind::Steam | GamepadKind::Xbox => Joypad::XboxOne(
				XboxOneJoypad::new(&definition).map_err(|e| tracing::warn!("Failed to create gamepad: {e}"))?,
			),
			GamepadKind::PlayStation => {
				let mut gamepad =
					PS5Joypad::new(&definition).map_err(|e| tracing::warn!("Failed to create gamepad: {e}"))?;

				gamepad.set_on_led({
					let route = route.clone();
					let index = info.index;
					move |r, g, b| {
						route.deliver(FeedbackCommand::SetLed(SetLedCommand {
							id: index as u16,
							rgb: (r as u8, g as u8, b as u8),
						}));
					}
				});

				gamepad.set_on_trigger_effect({
					let route = route.clone();
					let index = info.index;
					move |trigger_event_flags, type_left, type_right, left, right| {
						let left: &[u8; 10] = if let Ok(left) = left.try_into() {
							left
						} else {
							tracing::warn!("Couldn't convert left trigger effect.");
							return;
						};

						let right: &[u8; 10] = if let Ok(right) = right.try_into() {
							right
						} else {
							tracing::warn!("Couldn't convert right trigger effect.");
							return;
						};

						// tracing::info!("Trigger effect: {:?} {:?} {:?} {:?}", type_left, type_right, left, right);

						route.deliver(FeedbackCommand::TriggerEffect(TriggerEffectCommand {
							id: index as u16,
							trigger_event_flags,
							type_left,
							type_right,
							left: left.to_owned(),
							right: right.to_owned(),
						}));
					}
				});

				// Gyro/accelerometer reports are enabled per owner when the
				// route is claimed (see `FeedbackRoute::claim`).
				Joypad::PS5(gamepad)
			},
			GamepadKind::Nintendo => Joypad::Switch(
				SwitchJoypad::new(&definition).map_err(|e| tracing::warn!("Failed to create gamepad: {e}"))?,
			),
		};

		gamepad.set_on_rumble({
			let index = info.index;
			move |low_frequency, high_frequency| {
				route.deliver(FeedbackCommand::Rumble(RumbleCommand {
					id: index as u16,
					low_frequency: low_frequency as u16,
					high_frequency: high_frequency as u16,
				}));
			}
		});

		// The sandbox cannot recognize uinput pads by `phys` (inputtino does not set it for them):
		// tell it their nodes.
		if let Some(tag) = device_tag {
			let nodes = match &gamepad {
				Joypad::XboxOne(pad) => pad.get_nodes().ok(),
				Joypad::Switch(pad) => pad.get_nodes().ok(),
				_ => None,
			};
			if let Some(nodes) = nodes {
				let nodes: Vec<String> = nodes.iter().map(|n| n.to_string_lossy().into_owned()).collect();
				crate::sandbox::announce_nodes(tag, &nodes);
			}
		}

		Ok(Self {
			gamepad: NativeGamepad::Inputtino(gamepad),
			fingers: Default::default(),
		})
	}
}

impl VirtualGamepad for Gamepad {
	/// Release buttons, sticks, triggers, touchpad contacts and angular rate.
	/// The accelerometer keeps its last (orientation) sample: zero would read
	/// as free fall rather than rest.
	fn neutralize(&mut self) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.neutralize();
			return;
		}
		let NativeGamepad::Inputtino(gamepad) = &self.gamepad else {
			return;
		};
		self.set_pressed(0);
		gamepad.set_stick(JoypadStickPosition::LS, 0, 0);
		gamepad.set_stick(JoypadStickPosition::RS, 0, 0);
		gamepad.set_triggers(0, 0);
		if let NativeGamepad::Inputtino(Joypad::PS5(gamepad)) = &self.gamepad {
			for finger in std::mem::take(&mut self.fingers) {
				gamepad.release_finger(finger);
			}
			gamepad.set_motion(JoypadMotionType::GYROSCOPE, 0.0, 0.0, 0.0);
		}
	}

	fn set_pressed(&self, button_flags: u32) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.set_pressed(button_flags);
		}
		if let NativeGamepad::Inputtino(gamepad) = &self.gamepad {
			gamepad.set_pressed(button_flags as i32);
		}
	}

	/// Apply a gamepad update (sticks, triggers) to the device.
	fn apply_update(&self, update: &GamepadUpdate) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.apply_update(update);
			return;
		}
		let NativeGamepad::Inputtino(gamepad) = &self.gamepad else {
			return;
		};
		// Send analog triggers.
		gamepad.set_stick(JoypadStickPosition::LS, update.left_stick.0, update.left_stick.1);
		gamepad.set_stick(JoypadStickPosition::RS, update.right_stick.0, update.right_stick.1);
		gamepad.set_triggers(update.left_trigger as i16, update.right_trigger as i16);
	}

	fn touch(&mut self, touch: &GamepadTouch) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.touch(touch);
			return;
		}
		if let NativeGamepad::Inputtino(Joypad::PS5(gamepad)) = &self.gamepad {
			if touch.pressure > 0.5 {
				self.fingers.insert(touch.pointer_id);
				gamepad.place_finger(
					touch.pointer_id,
					(touch.x * PS5Joypad::TOUCHPAD_WIDTH as f32) as u16,
					(touch.y * PS5Joypad::TOUCHPAD_HEIGHT as f32) as u16,
				);
			} else {
				self.fingers.remove(&touch.pointer_id);
				gamepad.release_finger(touch.pointer_id);
			}
		}
	}

	fn set_motion(&self, motion: &GamepadMotion) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.set_motion(motion);
			return;
		}
		if let NativeGamepad::Inputtino(Joypad::PS5(gamepad)) = &self.gamepad {
			gamepad.set_motion(
				motion.motion_type,
				motion.x.to_radians(),
				motion.y.to_radians(),
				motion.z.to_radians(),
			);
		}
	}

	fn set_battery(&self, gamepad_battery: &GamepadBattery) {
		if let NativeGamepad::Valve(valve) = &self.gamepad {
			valve.set_battery(gamepad_battery);
			return;
		}
		if let NativeGamepad::Inputtino(Joypad::PS5(gamepad)) = &self.gamepad {
			let state = match gamepad_battery.battery_state {
				BatteryState::Discharging => InputtinoBatterState::BATTERY_DISCHARGING,
				BatteryState::Charging => InputtinoBatterState::BATTERY_CHARGHING,
				BatteryState::Full => InputtinoBatterState::BATTERY_FULL,
				BatteryState::NotPresent => return,
				BatteryState::NotCharging => return,
				BatteryState::Unknown => return,
				_ => {
					tracing::warn!("Unknown battery state: {:?}", gamepad_battery.battery_state);
					return;
				},
			};

			gamepad.set_battery(state, gamepad_battery.battery_percentage);
		}
	}
}

#[cfg(test)]
mod compatibility_tests {
	use super::*;
	#[test]
	fn all_moonlight_controller_kinds_and_future_values_are_accepted() {
		for raw in [0, 1, 2, 3, 4, 255] {
			let info = GamepadInfo::from_bytes(&[15, raw, 0x7f, 0, 0, 0, 0, 0]).unwrap();
			assert_eq!(info.index, 15);
			if raw == 4 {
				assert_eq!(info.kind, GamepadKind::Steam);
			}
			if raw == 255 {
				assert_eq!(info.kind, GamepadKind::Unknown);
			}
		}
		assert!(GamepadInfo::from_bytes(&[0, 4]).is_err());
	}
	#[test]
	fn auto_preserves_native_families_and_forced_policy_overrides_every_kind() {
		for kind in [
			GamepadKind::Unknown,
			GamepadKind::Xbox,
			GamepadKind::PlayStation,
			GamepadKind::Nintendo,
			GamepadKind::Steam,
		] {
			assert_eq!(
				GamepadInfo {
					kind,
					..GamepadInfo::default_for_index(0)
				}
				.virtual_identity(GamepadEmulation::Xbox)
				.kind(),
				GamepadKind::Xbox
			);
			assert_eq!(
				GamepadInfo {
					kind,
					..GamepadInfo::default_for_index(0)
				}
				.virtual_identity(GamepadEmulation::Playstation)
				.kind(),
				GamepadKind::PlayStation
			);
			assert_eq!(
				GamepadInfo {
					kind,
					..GamepadInfo::default_for_index(0)
				}
				.virtual_identity(GamepadEmulation::Nintendo)
				.kind(),
				GamepadKind::Nintendo
			);
		}
		assert_eq!(
			GamepadInfo {
				kind: GamepadKind::PlayStation,
				..GamepadInfo::default_for_index(0)
			}
			.virtual_identity(GamepadEmulation::Auto)
			.kind(),
			GamepadKind::PlayStation
		);
		assert_eq!(
			GamepadInfo {
				kind: GamepadKind::Nintendo,
				..GamepadInfo::default_for_index(0)
			}
			.virtual_identity(GamepadEmulation::Auto)
			.kind(),
			GamepadKind::Nintendo
		);
		assert_eq!(
			GamepadInfo {
				kind: GamepadKind::Steam,
				..GamepadInfo::default_for_index(0)
			}
			.virtual_identity(GamepadEmulation::Auto)
			.kind(),
			GamepadKind::Xbox
		);
		assert_eq!(
			GamepadInfo::default_for_index(0)
				.virtual_identity(GamepadEmulation::Auto)
				.kind(),
			GamepadKind::Xbox
		);
	}
	#[test]
	fn edge_identity_requires_playstation_and_explicit_capability() {
		for kind in [0, 1, 2, 3, 4, 255] {
			for caps in [0u16, 0xff, 0x100, 0x200, 0xffff] {
				let mut arrival = [0u8; 8];
				arrival[1] = kind;
				arrival[2..4].copy_from_slice(&caps.to_le_bytes());
				arrival[4..8].copy_from_slice(&0x000f0000u32.to_le_bytes());
				let info = GamepadInfo::from_bytes(&arrival).unwrap();
				let edge = kind == 2 && caps & 0x200 != 0;
				assert_eq!(info.is_dualsense_edge(), edge);
				assert_eq!(info.playstation_product(), if edge { 0x0df2 } else { 0x0ce6 });
				assert_eq!(
					info.virtual_identity(GamepadEmulation::Playstation).kind(),
					GamepadKind::PlayStation
				);
			}
		}
		assert!(!GamepadInfo::default_for_index(0).is_dualsense_edge());
	}

	#[test]
	fn explicit_models_preserve_auto_identity_without_button_count_heuristics() {
		use VirtualIdentity::*;
		for (kind, caps, model) in [
			(1, 0, Xbox),
			(1, 0x400, XboxElite),
			(1, 0x2400, XboxEliteSeries2),
			(1, 0x2000, Xbox),
			(2, 0, DualSense),
			(2, 0x200, DualSenseEdge),
			(3, 0, Switch),
			(4, 0x800, SteamController),
			(4, 0x1000, SteamDeck),
			(4, 0, Xbox),
			(4, 0x1800, Xbox),
			(255, 0xffff, Xbox),
			(1, 0x1800, Xbox),
			(4, 0x200, Xbox),
			(2, 0x2400, DualSense),
		] {
			for buttons in [0u32, 0xf0000] {
				let mut packet = [0u8; 8];
				packet[1] = kind;
				packet[2..4].copy_from_slice(&(caps as u16).to_le_bytes());
				packet[4..8].copy_from_slice(&buttons.to_le_bytes());
				let info = GamepadInfo::from_bytes(&packet).unwrap();
				assert_eq!(info.virtual_identity(GamepadEmulation::Auto), model);
				assert_eq!(info.virtual_identity(GamepadEmulation::Xbox), Xbox);
				assert_eq!(info.virtual_identity(GamepadEmulation::Nintendo), Switch);
				assert_eq!(
					info.virtual_identity(GamepadEmulation::Playstation),
					if model == DualSenseEdge {
						DualSenseEdge
					} else {
						DualSense
					}
				);
			}
		}
	}

	#[test]
	fn touch_wire_uses_the_pad_index_after_the_reserved_byte() {
		let mut bytes = [0u8; 20];
		bytes[1] = 3; // MOVE
		bytes[2] = 0; // Reserved, not the pad index.
		bytes[3] = 1; // Right pad.
		bytes[8..12].copy_from_slice(&0.25f32.to_le_bytes());
		bytes[12..16].copy_from_slice(&0.75f32.to_le_bytes());
		let touch = GamepadTouch::from_bytes(&bytes).unwrap();
		assert_eq!(touch.touchpad, 1);
		assert_eq!(touch.event_type, 3);
		assert_eq!(touch.x, 0.25);
		assert_eq!(touch.y, 0.75);
		for event in [4, 7] {
			bytes[1] = event;
			bytes[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
			let cancelled = GamepadTouch::from_bytes(&bytes).unwrap();
			assert_eq!(cancelled.pressure, 0.0);
		}
	}

	#[test]
	fn extended_buttons_round_trip_press_release_and_ordinary_buttons() {
		for flags in [0u32, 0x10000, 0x20000, 0x40000, 0x80000, 0x3f0000, 0x3ff3ff, 0] {
			let mut packet = [0u8; 26];
			packet[8..10].copy_from_slice(&(flags as u16).to_le_bytes());
			packet[22..24].copy_from_slice(&((flags >> 16) as u16).to_le_bytes());
			assert_eq!(GamepadUpdate::from_bytes(&packet).unwrap().button_flags(), flags);
		}
		assert!(GamepadUpdate::from_bytes(&[0; 25]).is_err());
	}

	#[test]
	fn edge_buttons_survive_home_remap_and_timer_without_stuck_release() {
		use super::super::remap::{BACK_FLAG, HoldToHome, SPECIAL_FLAG};
		use std::time::{Duration, Instant};
		let now = Instant::now();
		for paddle in [0x10000, 0x20000, 0x40000, 0x80000] {
			let mut config = GamepadConfig::default();
			let mut remap = HoldToHome::new(&config);
			assert_eq!(remap.apply(paddle | 0x1000, now).0, paddle | 0x1000);
			assert_eq!(remap.apply(0, now).0, 0);
			config.home_button.hold_ms = 500;
			config.home_button.suppress_home = true;
			let mut remap = HoldToHome::new(&config);
			assert_eq!(remap.apply(paddle | 0x1000 | BACK_FLAG, now).0, paddle | 0x1000);
			let deadline = now + Duration::from_millis(500);
			assert_eq!(remap.advance(deadline).0, paddle | 0x1000 | SPECIAL_FLAG);
			assert_eq!(remap.apply(0, deadline).0, 0);
			assert!(remap.next_deadline().is_none());
			// A release while the Home timer is pending must not reassert a paddle.
			let mut remap = HoldToHome::new(&config);
			remap.apply(paddle | BACK_FLAG, now);
			remap.apply(BACK_FLAG, now + Duration::from_millis(100));
			assert_eq!(remap.advance(deadline).0, SPECIAL_FLAG);
			assert_eq!(remap.apply(0, deadline).0, 0);
		}
	}

	#[test]
	fn home_policy_migration_is_explicit_and_round_trips() {
		for (text, expected) in [
			("", HomeTrigger::Disabled),
			("hold_ms = 750", HomeTrigger::HoldBack),
			("hold_ms = 0", HomeTrigger::Disabled),
			("trigger = \"disabled\"\nhold_ms = 750", HomeTrigger::Disabled),
			("trigger = \"hold_back\"\nhold_ms = 750", HomeTrigger::HoldBack),
			("trigger = \"back_start\"\nhold_ms = 750", HomeTrigger::BackStart),
		] {
			let config: HomeButtonConfig = toml::from_str(text).unwrap();
			assert_eq!(config.trigger(), expected);
			let encoded = toml::to_string(&config).unwrap();
			assert_eq!(
				toml::from_str::<HomeButtonConfig>(&encoded).unwrap().trigger(),
				expected
			);
		}
		assert!(toml::from_str::<HomeButtonConfig>("trigger = \"invalid\"").is_err());
	}

	#[test]
	fn configuration_defaults_and_invalid_policies() {
		let config: GamepadConfig = toml::from_str("").unwrap();
		assert!(matches!(config.emulation, GamepadEmulation::Auto));
		for value in ["auto", "xbox", "playstation", "nintendo"] {
			assert!(toml::from_str::<GamepadConfig>(&format!("emulation = \"{value}\"")).is_ok());
		}
		assert!(toml::from_str::<GamepadConfig>("emulation = \"invalid\"").is_err());
	}

	/// Review 2026-10-05 STAB-005 through the production wrapper on real
	/// devices: sixteen DualSense (UHID) slots plus Xbox and Switch (uinput)
	/// pads receive input while their native threads run, then are destroyed. Native threads
	/// are joined, so each destruction is prompt and the process returns to
	/// its thread count. `MOONSHINE_TEST_DEVICES=1 cargo test -p moonshine-core
	/// native_devices_join -- --ignored --nocapture`
	/// Game Mode's pads carry the session's sandbox tag: the uinput pads (Xbox, Switch) by their
	/// name, the HID pads (DualSense, Steam Deck) by their HID `phys`, which the sandbox's device
	/// task and the isolation udev rule match. Desktop Mode's pads stay untagged.
	#[test]
	#[ignore = "needs /dev/uhid and /dev/uinput access: MOONSHINE_TEST_DEVICES=1"]
	fn game_mode_pads_are_tagged_for_the_sandbox() {
		use super::super::ownership::FeedbackRoute;
		use std::sync::Arc;
		assert!(
			std::env::var_os("MOONSHINE_TEST_DEVICES").is_some(),
			"set MOONSHINE_TEST_DEVICES=1"
		);
		let tag = format!("moonshine/pyroshine-test-{}/", std::process::id());
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let local = tokio::task::LocalSet::new();
		local.block_on(&runtime, async {
			let create = |index: u8, kind: u8, capabilities: u16, tag: Option<&str>| {
				let [low, high] = capabilities.to_le_bytes();
				let info = GamepadInfo::from_bytes(&[index, kind, low, high, 0, 0, 0, 0]).unwrap();
				let route = FeedbackRoute::new(index, true, Arc::new(tokio::sync::Notify::new()));
				Gamepad::new(&info, route, GamepadEmulation::Auto, tag).expect("device creation")
			};
			// Xbox, DualSense, Switch, Steam Deck; and an untagged Xbox pad (Desktop Mode).
			let pads = [
				create(0, 1, 0, Some(&tag)),
				create(1, 2, 0, Some(&tag)),
				create(2, 3, 0, Some(&tag)),
				create(3, 4, 0x1000, Some(&tag)),
				create(4, 1, 0, None),
			];
			tokio::time::sleep(std::time::Duration::from_millis(500)).await;
			let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
			let names: Vec<String> = std::fs::read_dir("/sys/class/input")
				.unwrap()
				.filter_map(Result::ok)
				.map(|entry| read(entry.path().join("name")).trim().to_string())
				.filter(|name| !name.is_empty())
				.collect();
			// The HID devices themselves: a driver (and so a hidraw node) may bind later.
			let hid_phys: Vec<String> = std::fs::read_dir("/sys/bus/hid/devices")
				.unwrap()
				.filter_map(Result::ok)
				.filter_map(|entry| {
					read(entry.path().join("uevent"))
						.lines()
						.find_map(|line| line.strip_prefix("HID_PHYS=").map(str::to_string))
				})
				.collect();
			eprintln!("names: {names:?}\nHID phys: {hid_phys:?}");
			for name in [
				"Moonshine XOne controller (sandbox)",
				"Moonshine Switch controller (sandbox)",
			] {
				assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
			}
			for index in [1, 3] {
				let phys = format!("{tag}{index}");
				assert!(hid_phys.contains(&phys), "{phys} in {hid_phys:?}");
			}
			assert!(
				names.iter().any(|n| n == "Moonshine XOne controller"),
				"the untagged pad keeps its name: {names:?}"
			);
			drop(pads);
		});
	}

	#[test]
	#[ignore = "needs /dev/uhid and /dev/uinput access: MOONSHINE_TEST_DEVICES=1"]
	fn native_devices_join_their_threads_on_destruction() {
		use super::super::ownership::FeedbackRoute;
		use std::sync::Arc;
		use std::time::{Duration, Instant};
		assert!(
			std::env::var_os("MOONSHINE_TEST_DEVICES").is_some(),
			"set MOONSHINE_TEST_DEVICES=1"
		);
		let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
		let baseline = threads();
		for round in 0..3 {
			let mut pads = Vec::new();
			for (index, kind) in (0..16u8).map(|index| (index, 2u8)).chain([(0, 1), (1, 3)]) {
				let info = GamepadInfo::from_bytes(&[index, kind, 0xff, 0, 0, 0, 0, 0]).unwrap();
				let route = FeedbackRoute::new(index, true, Arc::new(tokio::sync::Notify::new()));
				pads.push(Gamepad::new(&info, route, GamepadEmulation::Auto, None).expect("device creation"));
			}
			// The gamepad thread is the only Rust caller; native report and event
			// threads run concurrently with it.
			for buttons in 0..200u32 {
				for pad in &pads {
					pad.set_pressed(buttons & 0xffff);
				}
			}
			let started = Instant::now();
			drop(pads);
			let elapsed = started.elapsed();
			eprintln!("round {round}: destroyed 18 devices in {elapsed:?}");
			assert!(elapsed < Duration::from_secs(2), "destruction waited on native threads");
			let deadline = Instant::now() + Duration::from_millis(500);
			while threads() != baseline && Instant::now() < deadline {
				std::thread::sleep(Duration::from_millis(5));
			}
			assert_eq!(
				threads(),
				baseline,
				"round {round}: native threads outlived their devices"
			);
		}
	}
}
