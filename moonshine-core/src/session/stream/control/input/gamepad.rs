use serde::{Deserialize, Serialize};
use strum_macros::FromRepr;

use super::error::{InputError, payload};
use super::ownership::FeedbackRoute;
use super::virtual_pad::{self, EightBitDoModel, Feedback, ProfileKind, TouchPoint, VirtualPad};
use crate::session::stream::control::{
	FeedbackCommand,
	feedback::{RumbleCommand, RumbleTriggersCommand, SetLedCommand, TriggerEffectCommand},
};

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
	/// UPGRADE: from 0.26, remove in 0.29.
	/// Default for clients that have not set a per-client workaround.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub moonlight_tvos_workaround: bool,
	/// Configuration for the intentional Home shortcut.
	pub home_button: HomeButtonConfig,
	/// Virtual controller model; auto uses metadata and the configured fallbacks.
	pub emulation: GamepadEmulation,
	/// Host-side HID transport for the selected Sony model.
	pub sony_transport: SonyTransport,
	/// Model for a generic Xbox announcement in Auto.
	pub xbox_fallback: XboxFallback,
	/// Model for a generic PlayStation announcement in Auto.
	pub playstation_fallback: PlayStationFallback,
	/// With `auto` emulation, the virtual pad for a controller of unknown type that has a
	/// gyroscope or an accelerometer. Known controller types keep their own virtual pad.
	pub motion_profile: MotionProfile,
	#[serde(flatten)]
	pub touchpad: super::touchpad::TouchpadConfig,
	/// The pad the client picked for this game ([`client_choice`]). It knows what
	/// the player wants, so it comes before all of the above.
	#[serde(skip)]
	pub(crate) client_choice: Option<VirtualIdentity>,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamepadEmulation {
	#[default]
	Auto,
	Xbox,
	XboxElite,
	/// Compatibility policy for configurations saved before all models were selectable.
	Playstation,
	#[serde(alias = "nintendo")]
	SwitchPro,
	Dualshock4,
	Dualsense,
	DualsenseEdge,
	SteamController,
	SteamControllerClassic,
	SteamDeck,
}

impl GamepadEmulation {
	pub const ALL: [Self; 11] = [
		Self::Auto,
		Self::Xbox,
		Self::XboxElite,
		Self::Dualshock4,
		Self::Dualsense,
		Self::DualsenseEdge,
		Self::SwitchPro,
		Self::SteamControllerClassic,
		Self::SteamController,
		Self::SteamDeck,
		Self::Playstation,
	];

	pub(crate) fn forced_model(self) -> Option<ProfileKind> {
		Some(match self {
			Self::Auto | Self::Playstation => return None,
			Self::Xbox => ProfileKind::XboxOne,
			Self::XboxElite => ProfileKind::XboxElite,
			Self::Dualshock4 => ProfileKind::DualShock4,
			Self::Dualsense => ProfileKind::DualSense,
			Self::DualsenseEdge => ProfileKind::DualSenseEdge,
			Self::SwitchPro => ProfileKind::SwitchPro,
			Self::SteamController => ProfileKind::SteamController,
			Self::SteamControllerClassic => ProfileKind::SteamControllerClassic,
			Self::SteamDeck => ProfileKind::SteamDeck,
		})
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SonyTransport {
	#[default]
	Bluetooth,
	Usb,
}

impl SonyTransport {
	pub(crate) const ALL: [Self; 2] = [Self::Bluetooth, Self::Usb];

	fn apply(self, model: ProfileKind) -> ProfileKind {
		match (self, model) {
			(Self::Usb, ProfileKind::DualShock4) => ProfileKind::DualShock4Usb,
			(Self::Usb, ProfileKind::DualSense) => ProfileKind::DualSenseUsb,
			(Self::Usb, ProfileKind::DualSenseEdge) => ProfileKind::DualSenseEdgeUsb,
			_ => model,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XboxFallback {
	#[default]
	Xbox,
	XboxElite,
}

impl XboxFallback {
	pub const ALL: [Self; 2] = [Self::Xbox, Self::XboxElite];

	pub(crate) fn model(self) -> ProfileKind {
		match self {
			Self::Xbox => ProfileKind::XboxOne,
			Self::XboxElite => ProfileKind::XboxElite,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayStationFallback {
	Dualshock4,
	#[default]
	Dualsense,
	DualsenseEdge,
}

impl PlayStationFallback {
	pub const ALL: [Self; 3] = [Self::Dualshock4, Self::Dualsense, Self::DualsenseEdge];

	pub(crate) fn model(self) -> ProfileKind {
		match self {
			Self::Dualshock4 => ProfileKind::DualShock4,
			Self::Dualsense => ProfileKind::DualSense,
			Self::DualsenseEdge => ProfileKind::DualSenseEdge,
		}
	}
}

/// The virtual pad for a client pad of unknown kind that has motion sensors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionProfile {
	/// Such pads get an Xbox pad, and lose their motion sensors.
	Off,
	/// A DualSense (PS5) pad.
	#[default]
	Dualsense,
	/// A DualSense Edge pad.
	DualsenseEdge,
	/// A DUALSHOCK 4 (PS4) pad.
	Dualshock4,
	/// A Switch Pro Controller.
	SwitchPro,
	/// A Steam Controller (the 2026 model). Only Steam and SDL see it: it has no kernel driver.
	SteamController,
}

impl MotionProfile {
	/// Every value, in the order the web interface offers them.
	pub const ALL: [Self; 6] = [
		Self::Off,
		Self::Dualsense,
		Self::DualsenseEdge,
		Self::Dualshock4,
		Self::SwitchPro,
		Self::SteamController,
	];

	pub(crate) fn model(self) -> ProfileKind {
		match self {
			Self::Off => ProfileKind::XboxOne,
			Self::Dualshock4 => ProfileKind::DualShock4,
			Self::Dualsense => ProfileKind::DualSense,
			Self::DualsenseEdge => ProfileKind::DualSenseEdge,
			Self::SwitchPro => ProfileKind::SwitchPro,
			Self::SteamController => ProfileKind::SteamController,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, FromRepr)]
#[repr(u8)]
pub(crate) enum GamepadKind {
	Unknown = 0x00,
	Xbox = 0x01,
	PlayStation = 0x02,
	Nintendo = 0x03,
	/// A Steam Controller or Steam Deck: an Xbox layout with touchpads and motion sensors.
	Steam = 0x04,
}

#[derive(Copy, Clone, Debug)]
#[repr(u16)]
enum GamepadCapability {
	/// Reports values between 0x00 and 0xFF for trigger axes.
	_AnalogTriggers = 0x01,

	/// Can rumble.
	Rumble = 0x02,

	/// Can rumble triggers.
	TriggerRumble = 0x04,

	/// Reports touchpad events.
	Touchpad = 0x08,

	/// Can report accelerometer events.
	Acceleration = 0x10,

	/// Can report gyroscope events.
	Gyro = 0x20,

	/// Reports battery state.
	_BatteryState = 0x40,

	// Can set RGB LED state.
	_RgbLed = 0x80,

	/// Has two touchpads (left and right, such as a Steam Deck); touch events name the touchpad.
	DualTouchpad = 0x100,

	/// LI_CCAP_DUALSENSE_EDGE; subtype, never a new controller family.
	DualSenseEdge = 0x200,
	XboxElite = 0x400,
	SteamController = 0x800,
	SteamDeck = 0x1000,
	/// Refines `XboxElite`; Series 1 and 2 share the virtual Elite Series 2.
	XboxEliteSeries2 = 0x2000,
}

/// The capability bits that name a controller model rather than a feature.
const MODEL_CAPABILITIES: u16 = GamepadCapability::DualSenseEdge as u16
	| GamepadCapability::XboxElite as u16
	| GamepadCapability::SteamController as u16
	| GamepadCapability::SteamDeck as u16
	| GamepadCapability::XboxEliteSeries2 as u16;

/// The physical controller behind a client's gamepad, as Nightjar names it
/// (Rubylight's `ControllerIdentity`, input magic `0x55000080`): sent on the
/// gamepad's channel just before its arrival, and only to a host whose
/// serverinfo lists `ControllerIdentityVersion`.
///
/// Payload after the magic: `controller u8`, `reserved u8`, `vendor u16 LE`,
/// `product u16 LE`, `reserved u16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControllerIdentity {
	pub index: u8,
	pub vendor: u16,
	pub product: u16,
}

impl ControllerIdentity {
	/// The version serverinfo advertises.
	pub const VERSION: u32 = 1;

	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 8] = payload("a controller identity", buffer)?;
		Ok(Self {
			index: buffer[0],
			vendor: u16::from_le_bytes([buffer[2], buffer[3]]),
			product: u16::from_le_bytes([buffer[4], buffer[5]]),
		})
	}

	/// The PlayStation models that have no capability bit of their own: the family
	/// alone would leave them to `playstation_fallback`.
	fn exact_playstation_model(self) -> Option<ProfileKind> {
		match (self.vendor, self.product) {
			(0x054c, 0x05c4 | 0x09cc | 0x0ba0) => Some(ProfileKind::DualShock4),
			(0x054c, 0x0ce6) => Some(ProfileKind::DualSense),
			_ => None,
		}
	}

	/// The family and model bits Pyroshine's native virtual models answer to, for the
	/// exact USB identities SDL lists for them.
	/// Other controllers keep the client's arrival as it is.
	fn native_model(self) -> Option<(GamepadKind, u16)> {
		use GamepadCapability::*;
		match (self.vendor, self.product) {
			(0x045e, 0x02e3) => Some((GamepadKind::Xbox, XboxElite as u16)),
			(0x045e, 0x0b00 | 0x0b05 | 0x0b22) => Some((GamepadKind::Xbox, XboxElite as u16 | XboxEliteSeries2 as u16)),
			(0x28de, 0x1101 | 0x1102 | 0x1105 | 0x1106 | 0x1142) => Some((GamepadKind::Steam, SteamController as u16)),
			(0x28de, 0x1205) => Some((GamepadKind::Steam, SteamDeck as u16)),
			// The 2026 Steam Controller (USB, Bluetooth LE, wireless puck): a Steam
			// pad without a model bit, which is the virtual 2026 controller.
			(0x28de, 0x1302..=0x1304) => Some((GamepadKind::Steam, 0)),
			(0x054c, 0x0df2) => Some((GamepadKind::PlayStation, DualSenseEdge as u16)),
			_ => None,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GamepadInfo {
	pub index: u8,
	pub(crate) kind: GamepadKind,
	capabilities: u16,
	supported_buttons: u32,
	/// A model the client's controller identity named that no capability bit carries.
	identified_model: Option<ProfileKind>,
}

impl GamepadInfo {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 8] = payload("a gamepad arrival", buffer)?;

		Ok(Self {
			index: buffer[0],
			kind: GamepadKind::from_repr(buffer[1]).unwrap_or_else(|| {
				tracing::warn!("Unknown gamepad kind: {}; using compatibility device", buffer[1]);
				GamepadKind::Unknown
			}),
			capabilities: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			supported_buttons: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			identified_model: None,
		})
	}

	/// The controllers a client lists at a launch: comma-separated entries of
	/// `index:kind:capabilities:buttons` in decimal, as each one's arrival will
	/// say. What cannot be read is left out: the pad is then made at the arrival.
	pub(crate) fn parse_list(list: &str) -> Vec<Self> {
		let mut controllers: Vec<Self> = Vec::new();
		for entry in list.split(',') {
			let mut fields = entry.split(':').map(str::trim);
			let mut number = || fields.next()?.parse::<u32>().ok();
			let (Some(index), Some(kind), Some(capabilities), Some(supported_buttons)) =
				(number(), number(), number(), number())
			else {
				continue;
			};
			let (Ok(index), Some(kind), Ok(capabilities)) = (
				u8::try_from(index),
				u8::try_from(kind).ok().and_then(GamepadKind::from_repr),
				u16::try_from(capabilities),
			) else {
				continue;
			};
			if usize::from(index) >= super::gamepads::SLOTS || controllers.iter().any(|known| known.index == index) {
				continue;
			}
			controllers.push(Self {
				index,
				kind,
				capabilities,
				supported_buttons,
				identified_model: None,
			});
		}
		controllers
	}

	/// This arrival with the model that `identity` names. An arrival that already
	/// carries model bits keeps them: the client knew better. So does an arrival of
	/// another family than the hardware's: the user chose that type in the client
	/// (Nightjar's "Emulated controller" and "Connect as"), which still sends the
	/// hardware's identity.
	pub fn identified(mut self, identity: ControllerIdentity) -> Self {
		if self.capabilities & MODEL_CAPABILITIES != 0 {
			return self;
		}
		let accepts = |family| self.kind == GamepadKind::Unknown || self.kind == family;
		if let Some((family, model)) = identity.native_model() {
			if accepts(family) {
				self.kind = family;
				self.capabilities |= model;
			}
		} else if let Some(model) = identity.exact_playstation_model()
			&& accepts(GamepadKind::PlayStation)
		{
			self.kind = GamepadKind::PlayStation;
			self.identified_model = Some(model);
		} else if let Some(model) = EightBitDoModel::from_usb(identity.vendor, identity.product)
			&& (self.kind == GamepadKind::Unknown || self.kind == GamepadKind::Nintendo && model.has_nintendo_labels())
		{
			// These pads have no family on the wire. Newer SDLs count the ones with
			// Nintendo's labels to Nintendo's, and older ones to none.
			self.identified_model = Some(ProfileKind::EightBitDo(model));
		}
		self
	}

	fn is_dualsense_edge(&self) -> bool {
		self.kind == GamepadKind::PlayStation && self.has_capability(GamepadCapability::DualSenseEdge)
	}

	pub(super) fn has_touchpad(&self) -> bool {
		self.has_capability(GamepadCapability::Touchpad)
			|| self.has_capability(GamepadCapability::DualTouchpad)
			|| self.supported_buttons & super::virtual_pad::buttons::TOUCHPAD != 0
	}

	pub(super) fn has_trigger_rumble(&self) -> bool {
		self.has_capability(GamepadCapability::TriggerRumble)
	}

	pub(super) fn touch_layout(&self, identity: VirtualIdentity) -> TouchLayout {
		TouchLayout::new(identity, self.has_capability(GamepadCapability::DualTouchpad))
	}

	pub(super) fn has_rumble(&self) -> bool {
		self.has_capability(GamepadCapability::Rumble)
	}

	pub(super) fn playstation_without_home(&self) -> bool {
		use super::virtual_pad::buttons::{BACK, HOME, START};
		self.kind == GamepadKind::PlayStation && self.supported_buttons & (BACK | START | HOME) == BACK | START
	}

	pub(super) fn share_button(&self) -> u32 {
		use super::virtual_pad::buttons;
		// PlayStation Share/Create is Select on the wire. MISC is a different control.
		if self.kind == GamepadKind::PlayStation {
			buttons::BACK
		} else {
			buttons::MISC
		}
	}

	pub fn default_for_index(index: u8) -> Self {
		Self {
			index,
			kind: GamepadKind::Unknown,
			capabilities: 0,
			supported_buttons: 0,
			identified_model: None,
		}
	}

	fn has_capability(&self, capability: GamepadCapability) -> bool {
		(self.capabilities & capability as u16) != 0
	}

	/// The virtual pad this arrival produces under `config`'s emulation policy and motion
	/// profile. It decides both creation and whether a slot's device can be reused.
	pub fn virtual_identity(&self, config: &GamepadConfig) -> VirtualIdentity {
		let model = config.client_choice.unwrap_or_else(|| self.virtual_model(config));
		config.sony_transport.apply(model)
	}

	fn virtual_model(&self, config: &GamepadConfig) -> ProfileKind {
		if let Some(model) = config.emulation.forced_model() {
			return model;
		}
		if config.emulation == GamepadEmulation::Playstation {
			return if self.is_dualsense_edge() {
				ProfileKind::DualSenseEdge
			} else {
				ProfileKind::DualSense
			};
		}
		// Nightjar named the exact model: the family's fallback is only for a guess.
		if let Some(model) = self.identified_model {
			return model;
		}
		match self.kind {
			GamepadKind::Xbox if self.has_capability(GamepadCapability::XboxElite) => ProfileKind::XboxElite,
			GamepadKind::Xbox => config.xbox_fallback.model(),
			GamepadKind::PlayStation if self.is_dualsense_edge() => ProfileKind::DualSenseEdge,
			// Stock clients collapse several models into this family. Their button masks
			// describe mappings, so MISC and paddle bits are not hardware identifiers.
			GamepadKind::PlayStation => config.playstation_fallback.model(),
			GamepadKind::Nintendo => ProfileKind::SwitchPro,
			GamepadKind::Steam => match self.capabilities
				& (GamepadCapability::SteamController as u16 | GamepadCapability::SteamDeck as u16)
			{
				0x800 => ProfileKind::SteamControllerClassic,
				0x1000 => ProfileKind::SteamDeck,
				// Without a model (upstream Moonlight's Steam Deck) or with contradictory
				// models: the 2026 Steam Controller, which has every control of both.
				_ => ProfileKind::SteamController,
			},
			GamepadKind::Unknown => {
				let has_motion = self.has_capability(GamepadCapability::Gyro)
					|| self.has_capability(GamepadCapability::Acceleration);
				if has_motion {
					config.motion_profile.model()
				} else {
					ProfileKind::XboxOne
				}
			},
		}
	}
}

/// The pad behind one of Rubylight's `rlGamepad` names. `None` for `auto` and
/// names this host does not know, which leave the host's own choice.
pub(crate) fn client_choice(name: &str) -> Option<VirtualIdentity> {
	Some(match name.trim().to_ascii_lowercase().as_str() {
		"vhf_xbox" | "vhf_xbox_one" | "vigem_x360" => ProfileKind::XboxOne,
		"vhf_ds4" | "vigem_ds4" => ProfileKind::DualShock4,
		"vhf_ds5" => ProfileKind::DualSense,
		"usbip_ds5" => ProfileKind::DualSenseUsb,
		"vhf_switch" | "usbip_switch2" => ProfileKind::SwitchPro,
		"vhf_steam" => ProfileKind::SteamController,
		_ => return None,
	})
}

/// The virtual pad models; the model decides native hardware identity and slot recreation.
pub(crate) type VirtualIdentity = ProfileKind;

/// Operations the gamepad thread applies to a virtual controller.
///
/// Implemented by the uhid-backed [`Gamepad`]; tests substitute a
/// recording device to exercise ownership without uhid access.
pub(crate) trait VirtualGamepad {
	/// Return every persistent input to rest without removing the device.
	fn neutralize(&mut self);
	fn set_pressed(&self, button_flags: u32);
	/// Set `buttons` with the sticks and triggers of `update` (not its buttons, which are not
	/// remapped yet) as one change.
	fn apply_update(&self, update: &GamepadUpdate, buttons: u32);
	fn set_touch_layout(&mut self, layout: TouchLayout);
	fn touch(&mut self, touch: &GamepadTouch);
	fn set_motion(&self, motion: &GamepadMotion);
	fn set_battery(&self, battery: &GamepadBattery);
}

#[derive(Debug)]
pub(crate) struct GamepadTouch {
	pub index: u8,
	pub(super) event_type: u8,
	pub(super) touchpad: u8,
	// payload byte 2 is reserved; byte 3 is touchpad index.
	pub(super) pointer_id: u32,
	pub x: f32,
	pub y: f32,
	pub pressure: f32,
}

impl GamepadTouch {
	pub(super) fn cancel_all(index: u8) -> Self {
		Self {
			index,
			event_type: super::touch::PointerEventKind::CancelAll as u8,
			touchpad: 0,
			pointer_id: 0,
			x: 0.0,
			y: 0.0,
			pressure: 0.0,
		}
	}

	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 20] = payload("a gamepad touch", buffer)?;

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
			return Err(InputError::NotFinite("a gamepad touch"));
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct GamepadUpdate {
	pub(super) recover_share: bool,
	pub index: u16,
	pub active_gamepad_mask: u16,
	pub(super) button_flags: u32,
	left_trigger: u8,
	right_trigger: u8,
	left_stick: (i16, i16),
	right_stick: (i16, i16),
}

impl GamepadUpdate {
	/// The left stick, to the right and up.
	pub(crate) fn left_stick(&self) -> (i16, i16) {
		self.left_stick
	}

	/// How far the left and the right trigger are pulled.
	pub(crate) fn triggers(&self) -> (u8, u8) {
		(self.left_trigger, self.right_trigger)
	}

	#[cfg(test)]
	pub(crate) fn with_triggers(mut self, left: u8, right: u8) -> Self {
		(self.left_trigger, self.right_trigger) = (left, right);
		self
	}

	#[cfg(test)]
	pub(crate) fn for_test(index: u16, button_flags: u32, left_stick: (i16, i16)) -> Self {
		Self {
			recover_share: false,
			index,
			active_gamepad_mask: 1 << index,
			button_flags,
			left_trigger: 0,
			right_trigger: 0,
			left_stick,
			right_stick: (0, 0),
		}
	}

	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 26] = payload("a gamepad update", buffer)?;

		Ok(Self {
			index: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			recover_share: false,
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

	/// Compare activity per control so a held stick does not hide a later real Share.
	pub(super) fn analog_controls(&self) -> u8 {
		let (lx, ly) = self.left_stick;
		let (rx, ry) = self.right_stick;
		u8::from(lx != 0)
			| (u8::from(ly != 0) << 1)
			| (u8::from(rx != 0) << 2)
			| (u8::from(ry != 0) << 3)
			| (u8::from(self.left_trigger != 0) << 4)
			| (u8::from(self.right_trigger != 0) << 5)
	}

	pub fn button_flags(&self) -> u32 {
		self.button_flags
	}

	pub(super) fn suppress_touchpad_click(&mut self) {
		self.button_flags &= !super::virtual_pad::buttons::TOUCHPAD;
	}
}

/// Moonlight's motion types (`LI_MOTION_TYPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MotionType {
	/// m/s², gravity included.
	Acceleration = 0x01,
	/// Degrees per second.
	Gyroscope = 0x02,
}

#[derive(Debug)]
pub(crate) struct GamepadMotion {
	pub index: u8,
	motion_type: MotionType,
	// zero: [u8; 2], // Alignment/reserved
	x: f32,
	y: f32,
	z: f32,
}

impl GamepadMotion {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 16] = payload("a gamepad motion", buffer)?;

		Ok(Self {
			index: buffer[0],
			motion_type: match buffer[1] {
				1 => MotionType::Acceleration,
				2 => MotionType::Gyroscope,
				value => {
					return Err(InputError::Unknown {
						what: "gamepad motion type",
						value: value.into(),
					});
				},
			},
			// zero: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			x: finite_motion(buffer[4..8].try_into().unwrap())?,
			y: finite_motion(buffer[8..12].try_into().unwrap())?,
			z: finite_motion(buffer[12..16].try_into().unwrap())?,
		})
	}
}

/// Motion samples become the virtual pad's integer sensor values; reject NaN/infinity
/// instead of relying on float-to-integer saturation.
fn finite_motion(bytes: [u8; 4]) -> Result<f32, InputError> {
	let value = f32::from_le_bytes(bytes);
	if !value.is_finite() {
		return Err(InputError::NotFinite("a gamepad motion"));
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
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, InputError> {
		let buffer: &[u8; 4] = payload("a gamepad battery", buffer)?;

		Ok(Self {
			index: buffer[0],
			battery_state: BatteryState::from_repr(buffer[1]).ok_or(InputError::Unknown {
				what: "battery state",
				value: buffer[1].into(),
			})?,
			battery_percentage: buffer[2],
		})
	}
}

pub(crate) struct Gamepad {
	/// The virtual pad that buttons, sticks, triggers, touchpad and motion go to.
	pad: VirtualPad,
	/// The next touch contact number (7 bits).
	next_touch_id: u8,
	/// Where the client's touches go on the virtual pad.
	touch_layout: TouchLayout,
}

/// Where the client's touches go on the virtual pad's touch points ([`virtual_pad::PadState::touch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TouchLayout {
	/// The pad has no touch input that Moonlight can fill: the classic Steam Controller, whose
	/// pads Moonlight sends as the D-pad and right stick.
	None,
	/// Each finger (pointer 0 and 1) has its own point on the whole touchpad.
	Fingers,
	/// Two touchpads on a pad with one: the left one is the touchpad's left half, the right one
	/// its right half.
	Halves,
	/// The Steam Controller's and Steam Deck's trackpads: point 0 is the right one, point 1 the
	/// left one. A client with one touchpad has only the right one.
	Trackpads { dual: bool },
}

impl TouchLayout {
	fn new(profile: ProfileKind, dual_touchpad: bool) -> Self {
		match profile {
			ProfileKind::SteamController => Self::Trackpads { dual: dual_touchpad },
			// The Deck's own client always names the touchpad of each touch.
			ProfileKind::SteamDeck => Self::Trackpads { dual: true },
			ProfileKind::SteamControllerClassic => Self::None,
			_ if dual_touchpad => Self::Halves,
			_ => Self::Fingers,
		}
	}

	/// The touch point and the X position for a touch, or `None` to ignore the touch.
	fn place(self, touch: &GamepadTouch) -> Option<(usize, f32)> {
		let finger = usize::try_from(touch.pointer_id).ok()?;
		match self {
			Self::None => None,
			Self::Fingers => (finger < 2).then_some((finger, touch.x)),
			Self::Halves => match touch.touchpad {
				pad @ (0 | 1) if finger == 0 => Some((usize::from(pad), (f32::from(pad) + touch.x) / 2.0)),
				_ => None,
			},
			Self::Trackpads { dual: true } => match touch.touchpad {
				0 if finger == 0 => Some((1, touch.x)),
				1 if finger == 0 => Some((0, touch.x)),
				_ => None,
			},
			Self::Trackpads { dual: false } => (finger == 0).then_some((0, touch.x)),
		}
	}
}

impl Gamepad {
	/// Create the virtual pad `kind` for `info`. Its feedback goes to `route`, never to a
	/// particular peer's channel, so the device can outlive its first owner.
	///
	/// `device_tag` (Game Mode only) tags the device for the session's application sandbox:
	/// its `phys` starts with the tag and its name ends in [`crate::sandbox::NAME_SUFFIX`], so
	/// the sandbox's device task adds it and the udev rule keeps it from the desktop's user.
	/// Desktop Mode streams to the desktop, so its devices stay untagged. The pad's address (its
	/// `uniq`) depends only on its index, so the pad's identity (Steam's saved settings, SDL's
	/// serial) stays the same across sessions.
	pub fn new(
		info: &GamepadInfo,
		route: FeedbackRoute,
		kind: ProfileKind,
		device_tag: Option<&str>,
	) -> std::io::Result<Self> {
		let mac = [0x00, 0x11, 0x22, 0x33, info.index, 0x00];
		let address = mac.map(|b| format!("{b:02x}")).join(":");
		let phys = match device_tag {
			Some(tag) => format!("{tag}{}", info.index),
			None => address,
		};
		let name = match device_tag {
			Some(_) if kind.sandbox_suffix() => format!("{}{}", kind.name(), crate::sandbox::NAME_SUFFIX),
			_ => kind.name().to_string(),
		};

		let id = u16::from(info.index);
		let on_feedback = move |feedback| {
			// Never blocks: the route coalesces what the owner has no room for.
			route.deliver(feedback_command(id, feedback));
		};
		let pad = VirtualPad::new(kind, &name, &phys, mac, on_feedback)?;
		tracing::info!(
			index = info.index,
			client_kind = ?info.kind,
			capabilities = format_args!("{:#06x}", info.capabilities),
			supported_buttons = format_args!("{:#010x}", info.supported_buttons),
			profile = ?kind,
			"Gamepad connected."
		);

		Ok(Self {
			pad,
			next_touch_id: 0,
			touch_layout: info.touch_layout(kind),
		})
	}

	/// A pad on `fd`, one end of a socket pair, instead of a uhid device.
	#[cfg(test)]
	pub(super) fn on_fd(fd: std::os::fd::OwnedFd, kind: ProfileKind) -> std::io::Result<Self> {
		Ok(Self {
			pad: VirtualPad::with_fd(fd, kind, kind.name(), "test", [0; 6], |_| {})?,
			next_touch_id: 0,
			touch_layout: TouchLayout::Fingers,
		})
	}
}

impl VirtualGamepad for Gamepad {
	/// Release buttons, sticks, triggers, touchpad contacts and angular rate.
	/// The accelerometer keeps its last (orientation) sample: zero would read
	/// as free fall rather than rest.
	fn neutralize(&mut self) {
		self.pad.update(virtual_pad::PadState::neutralize);
	}

	fn set_pressed(&self, button_flags: u32) {
		self.pad.update(|state| state.buttons = button_flags);
	}

	fn apply_update(&self, update: &GamepadUpdate, buttons: u32) {
		self.pad.update(|state| {
			state.buttons = buttons;
			state.left_stick = update.left_stick;
			state.right_stick = update.right_stick;
			state.left_trigger = update.left_trigger;
			state.right_trigger = update.right_trigger;
		});
	}

	fn set_touch_layout(&mut self, layout: TouchLayout) {
		self.touch_layout = layout;
	}

	fn touch(&mut self, touch: &GamepadTouch) {
		// The touch event types.
		const DOWN: u8 = 0x01;
		const UP: u8 = 0x02;
		const MOVE: u8 = 0x03;
		const CANCEL: u8 = 0x04;
		const HOVER_LEAVE: u8 = 0x06;
		const CANCEL_ALL: u8 = 0x07;

		// The event decides the contact's life, not its pressure: a light touch is a touch.
		let pressed = match touch.event_type {
			DOWN | MOVE => true,
			UP | CANCEL | HOVER_LEAVE => false,
			CANCEL_ALL => {
				self.pad
					.update(|state| state.touch.iter_mut().for_each(|point| point.active = false));
				return;
			},
			// Hover and button-only events do not touch the pad.
			_ => return,
		};
		let Some((slot, x)) = self.touch_layout.place(touch) else {
			return;
		};
		let next_touch_id = &mut self.next_touch_id;
		self.pad.update(|state| {
			let point = &mut state.touch[slot];
			if !pressed {
				point.active = false;
				return;
			}
			if !point.active {
				// A new contact gets a new number.
				*next_touch_id = (*next_touch_id + 1) & 0x7F;
				point.id = *next_touch_id;
			}
			*point = TouchPoint {
				id: point.id,
				active: true,
				x,
				y: touch.y,
				pressure: touch.pressure,
			};
		});
	}

	fn set_motion(&self, motion: &GamepadMotion) {
		let values = [motion.x, motion.y, motion.z];
		self.pad.update(|state| match motion.motion_type {
			MotionType::Acceleration => state.accel = values,
			MotionType::Gyroscope => state.gyro = values,
		});
	}

	fn set_battery(&self, gamepad_battery: &GamepadBattery) {
		let battery_state = match gamepad_battery.battery_state {
			BatteryState::Discharging => virtual_pad::BatteryState::Discharging,
			BatteryState::Charging => virtual_pad::BatteryState::Charging,
			BatteryState::Full => virtual_pad::BatteryState::Full,
			BatteryState::NotPresent | BatteryState::NotCharging | BatteryState::Unknown => return,
			BatteryState::PercentageUnknown => {
				tracing::warn!("Unknown battery state: {:?}", gamepad_battery.battery_state);
				return;
			},
		};
		let percentage = gamepad_battery.battery_percentage;
		self.pad.update(|state| {
			state.battery_state = battery_state;
			if percentage != 0xFF {
				state.battery_percent = percentage.min(100);
			}
		});
	}
}

/// The message to the client for a pad's feedback.
fn feedback_command(id: u16, feedback: Feedback) -> FeedbackCommand {
	match feedback {
		Feedback::Rumble {
			low_frequency,
			high_frequency,
		} => FeedbackCommand::Rumble(RumbleCommand {
			id,
			low_frequency,
			high_frequency,
		}),
		Feedback::TriggerRumble { left, right } => {
			FeedbackCommand::RumbleTriggers(RumbleTriggersCommand { id, left, right })
		},
		Feedback::Led { red, green, blue } => FeedbackCommand::SetLed(SetLedCommand {
			id,
			rgb: (red, green, blue),
		}),
		Feedback::TriggerEffect {
			flags,
			type_left,
			type_right,
			left,
			right,
		} => FeedbackCommand::TriggerEffect(TriggerEffectCommand {
			id,
			trigger_event_flags: flags,
			type_left,
			type_right,
			left,
			right,
		}),
	}
}

#[cfg(test)]
mod compatibility_tests {
	use super::*;

	fn auto() -> GamepadConfig {
		GamepadConfig::default()
	}

	fn policy(emulation: GamepadEmulation) -> GamepadConfig {
		GamepadConfig {
			emulation,
			..Default::default()
		}
	}

	fn info(kind: u8, capabilities: u16) -> GamepadInfo {
		let mut bytes = vec![0, kind];
		bytes.extend_from_slice(&capabilities.to_le_bytes());
		bytes.extend_from_slice(&0u32.to_le_bytes());
		GamepadInfo::from_bytes(&bytes).unwrap()
	}

	fn identity(vendor: u16, product: u16) -> ControllerIdentity {
		let mut bytes = [3u8, 0, 0, 0, 0, 0, 0, 0];
		bytes[2..4].copy_from_slice(&vendor.to_le_bytes());
		bytes[4..6].copy_from_slice(&product.to_le_bytes());
		ControllerIdentity::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn controller_identity_parses_nightjars_layout() {
		// After the magic: controller, reserved, vendor LE, product LE, reserved.
		let parsed = ControllerIdentity::from_bytes(&[5, 0, 0xde, 0x28, 0x05, 0x12, 0, 0]).unwrap();
		assert_eq!(
			parsed,
			ControllerIdentity {
				index: 5,
				vendor: 0x28de,
				product: 0x1205
			}
		);
		assert!(ControllerIdentity::from_bytes(&[5, 0, 0xde, 0x28, 0x05, 0x12, 0]).is_err());
	}

	#[test]
	fn controller_identities_select_the_native_models() {
		const XBOX: u8 = 1;
		for (vendor, product, kind, expected) in [
			(0x045e, 0x02e3, XBOX, ProfileKind::XboxElite),
			(0x045e, 0x0b00, XBOX, ProfileKind::XboxElite),
			(0x045e, 0x0b05, XBOX, ProfileKind::XboxElite),
			(0x045e, 0x0b22, XBOX, ProfileKind::XboxElite),
			(0x28de, 0x1102, 0, ProfileKind::SteamControllerClassic),
			(0x28de, 0x1142, 0, ProfileKind::SteamControllerClassic),
			(0x28de, 0x1205, 0, ProfileKind::SteamDeck),
			(0x28de, 0x1302, 0, ProfileKind::SteamController),
			(0x28de, 0x1304, 0, ProfileKind::SteamController),
			(0x054c, 0x0df2, 2, ProfileKind::DualSenseEdge),
			(0x054c, 0x0ce6, 2, ProfileKind::DualSense),
			(0x054c, 0x05c4, 2, ProfileKind::DualShock4),
			(0x054c, 0x09cc, 2, ProfileKind::DualShock4),
			(0x054c, 0x0ba0, 0, ProfileKind::DualShock4),
			// 8BitDo's native mode, with and without SDL's Nintendo type for the Pro pads.
			(
				0x2dc8,
				0x6012,
				0,
				ProfileKind::EightBitDo(EightBitDoModel::Ultimate2Wireless),
			),
			(
				0x2dc8,
				0x301b,
				0,
				ProfileKind::EightBitDo(EightBitDoModel::Ultimate2CWireless),
			),
			(0x2dc8, 0x6003, 0, ProfileKind::EightBitDo(EightBitDoModel::Pro2)),
			(0x2dc8, 0x6006, 3, ProfileKind::EightBitDo(EightBitDoModel::Pro2)),
			(0x2dc8, 0x6009, 0, ProfileKind::EightBitDo(EightBitDoModel::Pro3)),
			(0x2dc8, 0x6009, 3, ProfileKind::EightBitDo(EightBitDoModel::Pro3)),
			// Unrecognized hardware keeps the client's own family.
			(0x2dc8, 0x310b, XBOX, ProfileKind::XboxOne),
			(0x2dc8, 0x6001, 3, ProfileKind::SwitchPro),
			(0x054c, 0x0e5f, 2, ProfileKind::DualSense),
			(0x045e, 0x0b12, XBOX, ProfileKind::XboxOne),
			(0x28de, 0x11ff, XBOX, ProfileKind::XboxOne),
			(0x057e, 0x2069, 3, ProfileKind::SwitchPro),
		] {
			let identified = info(kind, 0x30).identified(identity(vendor, product));
			assert_eq!(
				identified.virtual_identity(&auto()),
				expected,
				"{vendor:04x}:{product:04x}"
			);
			// Feature bits the client reported stay.
			assert_eq!(identified.capabilities & 0x30, 0x30);
		}
		// A named PlayStation model is not a guess: the fallback does not replace it.
		for fallback in PlayStationFallback::ALL {
			let config = GamepadConfig {
				playstation_fallback: fallback,
				..Default::default()
			};
			for (product, expected) in [(0x0ce6, ProfileKind::DualSense), (0x09cc, ProfileKind::DualShock4)] {
				let identified = info(2, 0).identified(identity(0x054c, product));
				assert_eq!(
					identified.virtual_identity(&config),
					expected,
					"{fallback:?} {product:04x}"
				);
			}
			assert_eq!(info(2, 0).virtual_identity(&config), fallback.model());
		}
		// An arrival that names its model itself keeps it.
		let named = info(4, 0x800).identified(identity(0x28de, 0x1205));
		assert_eq!(named.virtual_identity(&auto()), ProfileKind::SteamControllerClassic);
		// An explicit emulation policy still wins over the hardware.
		let forced = info(0, 0).identified(identity(0x28de, 0x1205));
		assert_eq!(
			forced.virtual_identity(&policy(GamepadEmulation::Xbox)),
			ProfileKind::XboxOne
		);
		let forced = info(0, 0x30).identified(identity(0x2dc8, 0x6012));
		for (emulation, expected) in [
			(GamepadEmulation::DualsenseEdge, ProfileKind::DualSenseEdge),
			(GamepadEmulation::Playstation, ProfileKind::DualSense),
		] {
			assert_eq!(forced.virtual_identity(&policy(emulation)), expected);
		}
	}

	/// A family other than the hardware's is the user's choice in the client.
	#[test]
	fn controller_identities_keep_the_type_chosen_in_the_client() {
		const XBOX: u8 = 1;
		const PLAYSTATION: u8 = 2;
		const NINTENDO: u8 = 3;
		const STEAM: u8 = 4;
		for (vendor, product, chosen, expected) in [
			// DualSense, DualSense Edge and DUALSHOCK 4.
			(0x054c, 0x0ce6, XBOX, ProfileKind::XboxOne),
			(0x054c, 0x0df2, XBOX, ProfileKind::XboxOne),
			(0x054c, 0x09cc, XBOX, ProfileKind::XboxOne),
			(0x054c, 0x0ce6, NINTENDO, ProfileKind::SwitchPro),
			(0x054c, 0x0ce6, STEAM, ProfileKind::SteamController),
			// Xbox Elite.
			(0x045e, 0x0b00, PLAYSTATION, ProfileKind::DualSense),
			// Steam Controllers and the Steam Deck.
			(0x28de, 0x1102, XBOX, ProfileKind::XboxOne),
			(0x28de, 0x1205, XBOX, ProfileKind::XboxOne),
			(0x28de, 0x1205, PLAYSTATION, ProfileKind::DualSense),
			(0x28de, 0x1302, XBOX, ProfileKind::XboxOne),
			// 8BitDo pads.
			(0x2dc8, 0x6012, XBOX, ProfileKind::XboxOne),
			(0x2dc8, 0x6012, PLAYSTATION, ProfileKind::DualSense),
			(0x2dc8, 0x6012, NINTENDO, ProfileKind::SwitchPro),
			(0x2dc8, 0x6009, XBOX, ProfileKind::XboxOne),
		] {
			let arrival = info(chosen, 0x02);
			let identified = arrival.identified(identity(vendor, product));
			assert_eq!(identified, arrival, "{vendor:04x}:{product:04x} as {chosen}");
			assert_eq!(
				identified.virtual_identity(&auto()),
				expected,
				"{vendor:04x}:{product:04x} as {chosen}"
			);
		}
	}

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
	fn forced_policy_overrides_every_kind() {
		for kind in [0, 1, 2, 3, 4, 255] {
			for caps in [0u16, 0x30, 0x200, 0x400, 0x800, 0x1000, 0xffff] {
				let info = info(kind, caps);
				assert_eq!(
					info.virtual_identity(&policy(GamepadEmulation::Xbox)),
					ProfileKind::XboxOne
				);
				assert_eq!(
					info.virtual_identity(&policy(GamepadEmulation::SwitchPro)),
					ProfileKind::SwitchPro
				);
				let edge = kind == 2 && caps & 0x200 != 0;
				assert_eq!(
					info.virtual_identity(&policy(GamepadEmulation::Playstation)),
					if edge {
						ProfileKind::DualSenseEdge
					} else {
						ProfileKind::DualSense
					}
				);
			}
		}
	}

	#[test]
	fn sony_transport_applies_after_model_selection() {
		use ProfileKind::*;
		let mut config = GamepadConfig {
			sony_transport: SonyTransport::Usb,
			..auto()
		};
		let generic = info(2, 0);
		let edge = info(2, GamepadCapability::DualSenseEdge as u16);
		assert_eq!(generic.virtual_identity(&config), DualSenseUsb);
		config.playstation_fallback = PlayStationFallback::Dualshock4;
		assert_eq!(generic.virtual_identity(&config), DualShock4Usb);
		assert_eq!(edge.virtual_identity(&config), DualSenseEdgeUsb);
		assert_eq!(info(1, 0).virtual_identity(&config), XboxOne);
		assert_eq!(
			info(0, GamepadCapability::Gyro as u16).virtual_identity(&config),
			DualSenseUsb
		);

		config.emulation = GamepadEmulation::Dualsense;
		assert_eq!(edge.virtual_identity(&config), DualSenseUsb);
		config.emulation = GamepadEmulation::DualsenseEdge;
		assert_eq!(generic.virtual_identity(&config), DualSenseEdgeUsb);
		config.emulation = GamepadEmulation::Playstation;
		assert_eq!(generic.virtual_identity(&config), DualSenseUsb);
		config.sony_transport = SonyTransport::Bluetooth;
		assert_eq!(generic.virtual_identity(&config), DualSense);
	}

	#[test]
	fn every_selectable_model_overrides_family_and_subtype() {
		use ProfileKind::*;
		for (value, expected) in [
			("xbox", XboxOne),
			("xbox_elite", XboxElite),
			("dualshock4", DualShock4),
			("dualsense", DualSense),
			("dualsense_edge", DualSenseEdge),
			("switch_pro", SwitchPro),
			("steam_controller", SteamController),
			("steam_controller_classic", SteamControllerClassic),
			("steam_deck", SteamDeck),
		] {
			let config: GamepadConfig = toml::from_str(&format!("emulation = \"{value}\"")).unwrap();
			for raw_kind in [0, 1, 2, 3, 4] {
				assert_eq!(info(raw_kind, 0xffff).virtual_identity(&config), expected);
			}
		}

		let nintendo: GamepadConfig = toml::from_str(r#"emulation = "nintendo""#).unwrap();
		assert_eq!(info(0, 0).virtual_identity(&nintendo), SwitchPro);
		let playstation: GamepadConfig = toml::from_str(r#"emulation = "playstation""#).unwrap();
		assert_eq!(info(0, 0).virtual_identity(&playstation), DualSense);
		assert_eq!(info(2, 0x0200).virtual_identity(&playstation), DualSenseEdge);
	}

	#[test]
	fn xbox_fallback_only_changes_generic_xbox_in_auto() {
		let mut config: GamepadConfig = toml::from_str(r#"xbox_fallback = "xbox_elite""#).unwrap();
		for caps in [0, 0x07, 0x2000] {
			assert_eq!(info(1, caps).virtual_identity(&auto()), ProfileKind::XboxOne);
			assert_eq!(info(1, caps).virtual_identity(&config), ProfileKind::XboxElite);
		}
		for caps in [0x0400, 0x2400] {
			assert_eq!(info(1, caps).virtual_identity(&auto()), ProfileKind::XboxElite);
			assert_eq!(info(1, caps).virtual_identity(&config), ProfileKind::XboxElite);
		}
		assert_eq!(info(0, 0).virtual_identity(&config), ProfileKind::XboxOne);
		assert_eq!(info(2, 0).virtual_identity(&config), ProfileKind::DualSense);
		assert_eq!(info(2, 0x0200).virtual_identity(&config), ProfileKind::DualSenseEdge);
		config.emulation = GamepadEmulation::Xbox;
		assert_eq!(info(1, 0x2400).virtual_identity(&config), ProfileKind::XboxOne);
		assert!(toml::from_str::<GamepadConfig>(r#"xbox_fallback = "dualsense""#).is_err());
	}

	#[test]
	fn playstation_fallback_only_changes_generic_playstation_in_auto() {
		for (fallback, model) in [
			("dualshock4", ProfileKind::DualShock4),
			("dualsense", ProfileKind::DualSense),
			("dualsense_edge", ProfileKind::DualSenseEdge),
		] {
			let mut config: GamepadConfig = toml::from_str(&format!("playstation_fallback = \"{fallback}\"")).unwrap();
			assert_eq!(info(2, 0xea).virtual_identity(&config), model);
			assert_eq!(info(2, 0x02ea).virtual_identity(&config), ProfileKind::DualSenseEdge);
			assert_eq!(info(0, 0).virtual_identity(&config), ProfileKind::XboxOne);
			// Unknown pads with motion follow `motion_profile`, not this fallback.
			assert_eq!(info(0, 0x20).virtual_identity(&config), ProfileKind::DualSense);
			config.emulation = GamepadEmulation::Xbox;
			assert_eq!(info(2, 0xea).virtual_identity(&config), ProfileKind::XboxOne);
		}
	}

	#[test]
	fn edge_identity_requires_playstation_and_explicit_capability() {
		for kind in [0, 1, 2, 3, 4, 255] {
			for caps in [0u16, 0xff, 0x100, 0x200, 0xffff] {
				let info = info(kind, caps);
				let edge = kind == 2 && caps & 0x200 != 0;
				assert_eq!(info.is_dualsense_edge(), edge);
				assert_eq!(info.virtual_identity(&auto()) == ProfileKind::DualSenseEdge, edge);
			}
		}
		assert!(!GamepadInfo::default_for_index(0).is_dualsense_edge());
	}

	/// Auto keeps the client's model, from its family and subtype bits, never from its buttons.
	#[test]
	fn explicit_models_preserve_auto_identity_without_button_count_heuristics() {
		use ProfileKind::*;
		for (kind, caps, model) in [
			(1, 0, XboxOne),
			(1, 0x30, XboxOne),
			(1, 0x400, XboxElite),
			(1, 0x2400, XboxElite),
			(1, 0x2000, XboxOne),
			(1, 0x1800, XboxOne),
			(2, 0, DualSense),
			(2, 0x200, DualSenseEdge),
			(2, 0x2400, DualSense),
			(3, 0, SwitchPro),
			(3, 0x30, SwitchPro),
			(4, 0x800, SteamControllerClassic),
			(4, 0x1000, SteamDeck),
			(4, 0, SteamController),
			(4, 0x1800, SteamController),
			(4, 0x200, SteamController),
			(255, 0xffcf, XboxOne),
			(255, 0xffff, DualSense),
		] {
			for buttons in [0u32, 0xf0000] {
				let mut packet = [0u8; 8];
				packet[1] = kind;
				packet[2..4].copy_from_slice(&(caps as u16).to_le_bytes());
				packet[4..8].copy_from_slice(&buttons.to_le_bytes());
				let info = GamepadInfo::from_bytes(&packet).unwrap();
				assert_eq!(info.virtual_identity(&auto()), model, "kind {kind}, caps {caps:#x}");
			}
		}
	}

	#[test]
	fn generic_playstation_arrivals_use_the_fallback_even_with_misc_or_paddles() {
		for buttons in [0x0010_f3ff_u32, 0x0030_f3ff, 0x0013_f3ff, 0x0033_f3ff, 0x003f_f3ff] {
			let mut packet = [0, GamepadKind::PlayStation as u8, 0xea, 0, 0, 0, 0, 0];
			packet[4..].copy_from_slice(&buttons.to_le_bytes());
			let info = GamepadInfo::from_bytes(&packet).unwrap();
			assert_eq!(info.virtual_identity(&auto()), ProfileKind::DualSense);
			assert_eq!(
				info.virtual_identity(&policy(GamepadEmulation::Dualshock4)),
				ProfileKind::DualShock4
			);
		}
	}

	#[test]
	fn motion_profile_applies_only_to_unknown_pads_with_motion() {
		const GYRO: u16 = GamepadCapability::Gyro as u16;
		const ACCEL: u16 = GamepadCapability::Acceleration as u16;
		let with = |motion_profile| GamepadConfig {
			motion_profile,
			..Default::default()
		};
		for (profile, expected) in [
			(MotionProfile::Off, ProfileKind::XboxOne),
			(MotionProfile::Dualsense, ProfileKind::DualSense),
			(MotionProfile::DualsenseEdge, ProfileKind::DualSenseEdge),
			(MotionProfile::Dualshock4, ProfileKind::DualShock4),
			(MotionProfile::SwitchPro, ProfileKind::SwitchPro),
			(MotionProfile::SteamController, ProfileKind::SteamController),
		] {
			assert_eq!(info(0, GYRO).virtual_identity(&with(profile)), expected);
			assert_eq!(info(0, ACCEL).virtual_identity(&with(profile)), expected);
			// Without sensors, an Xbox pad; known kinds keep their own pad.
			assert_eq!(info(0, 0).virtual_identity(&with(profile)), ProfileKind::XboxOne);
			assert_eq!(info(1, GYRO).virtual_identity(&with(profile)), ProfileKind::XboxOne);
			assert_eq!(info(3, GYRO).virtual_identity(&with(profile)), ProfileKind::SwitchPro);
			// A forced policy wins.
			let forced = GamepadConfig {
				emulation: GamepadEmulation::Xbox,
				motion_profile: profile,
				..Default::default()
			};
			assert_eq!(info(0, GYRO).virtual_identity(&forced), ProfileKind::XboxOne);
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

	fn touch(touchpad: u8, pointer_id: u32, x: f32) -> GamepadTouch {
		let mut bytes = vec![0, 0x01, 0, touchpad];
		bytes.extend(pointer_id.to_le_bytes());
		for value in [x, 0.5, 1.0f32] {
			bytes.extend(value.to_le_bytes());
		}
		GamepadTouch::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn touch_layouts() {
		// One touchpad: each finger has its own point.
		let fingers = TouchLayout::new(ProfileKind::DualSense, false);
		assert_eq!(fingers.place(&touch(0, 1, 0.25)), Some((1, 0.25)));
		assert_eq!(fingers.place(&touch(0, 2, 0.25)), None);
		// Two touchpads on a DualSense: the halves of its touchpad.
		let halves = TouchLayout::new(ProfileKind::DualSenseEdge, true);
		assert_eq!(halves.place(&touch(0, 0, 0.5)), Some((0, 0.25)));
		assert_eq!(halves.place(&touch(1, 0, 0.5)), Some((1, 0.75)));
		// A Steam Controller: the left touchpad is point 1, the right one point 0.
		let trackpads = TouchLayout::new(ProfileKind::SteamController, true);
		assert_eq!(trackpads.place(&touch(0, 0, 0.5)), Some((1, 0.5)));
		assert_eq!(trackpads.place(&touch(1, 0, 0.5)), Some((0, 0.5)));
		// With one touchpad, it is the right trackpad.
		let right = TouchLayout::new(ProfileKind::SteamController, false);
		assert_eq!(right.place(&touch(0, 0, 0.5)), Some((0, 0.5)));
		assert_eq!(right.place(&touch(0, 1, 0.5)), None);
		// The Deck keeps its two pads apart even without the dual-touchpad capability.
		let deck = TouchLayout::new(ProfileKind::SteamDeck, false);
		assert_eq!(deck.place(&touch(0, 0, 0.5)), Some((1, 0.5)));
		assert_eq!(deck.place(&touch(1, 0, 0.5)), Some((0, 0.5)));
		assert_eq!(deck.place(&touch(2, 0, 0.5)), None);
		// No invented classic touch.
		let classic = TouchLayout::new(ProfileKind::SteamControllerClassic, true);
		assert_eq!(classic.place(&touch(0, 0, 0.5)), None);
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
		assert_eq!(config.motion_profile, MotionProfile::Dualsense);
		assert_eq!(config.playstation_fallback, PlayStationFallback::Dualsense);
		assert!(!config.moonlight_tvos_workaround);
		for value in ["auto", "xbox", "playstation", "nintendo"] {
			assert!(toml::from_str::<GamepadConfig>(&format!("emulation = \"{value}\"")).is_ok());
		}
		assert!(toml::from_str::<GamepadConfig>("emulation = \"invalid\"").is_err());
		for (value, expected) in [
			("off", MotionProfile::Off),
			("dualsense", MotionProfile::Dualsense),
			("dualsense_edge", MotionProfile::DualsenseEdge),
			("dualshock4", MotionProfile::Dualshock4),
			("switch_pro", MotionProfile::SwitchPro),
			("steam_controller", MotionProfile::SteamController),
		] {
			let config: GamepadConfig = toml::from_str(&format!("motion_profile = \"{value}\"")).unwrap();
			assert_eq!(config.motion_profile, expected);
		}
		assert!(toml::from_str::<GamepadConfig>("motion_profile = \"invalid\"").is_err());
	}

	#[test]
	fn feedback_becomes_the_client_message() {
		assert_eq!(
			feedback_command(3, Feedback::TriggerRumble { left: 1, right: 2 }),
			FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
				id: 3,
				left: 1,
				right: 2
			})
		);
		assert_eq!(
			feedback_command(
				4,
				Feedback::Led {
					red: 1,
					green: 2,
					blue: 3
				}
			),
			FeedbackCommand::SetLed(SetLedCommand { id: 4, rgb: (1, 2, 3) })
		);
	}

	/// Game Mode's pads carry the session's sandbox tag in their HID `phys`, which the sandbox's
	/// device task and the isolation udev rule match; Desktop Mode's pads stay untagged.
	/// `MOONSHINE_TEST_DEVICES=1 cargo test -p moonshine-core game_mode_pads -- --ignored --nocapture`
	#[test]
	#[ignore = "needs /dev/uhid access: MOONSHINE_TEST_DEVICES=1"]
	fn game_mode_pads_are_tagged_for_the_sandbox() {
		use super::super::ownership::FeedbackRoute;
		use std::sync::Arc;
		assert!(
			std::env::var_os("MOONSHINE_TEST_DEVICES").is_some(),
			"set MOONSHINE_TEST_DEVICES=1"
		);
		let tag = format!("moonshine/pyroshine-test-{}/", std::process::id());
		let create = |index: u8, kind: u8, capabilities: u16, tag: Option<&str>| {
			let [low, high] = capabilities.to_le_bytes();
			let info = GamepadInfo::from_bytes(&[index, kind, low, high, 0, 0, 0, 0]).unwrap();
			let route = FeedbackRoute::new(index, true, Arc::new(tokio::sync::Notify::new()));
			let identity = info.virtual_identity(&GamepadConfig::default());
			Gamepad::new(&info, route, identity, tag).expect("device creation")
		};
		// Xbox, DualSense, Switch, Steam Deck, Elite, Edge; and an untagged Xbox pad (Desktop Mode).
		let pads = [
			create(0, 1, 0, Some(&tag)),
			create(1, 2, 0, Some(&tag)),
			create(2, 3, 0, Some(&tag)),
			create(3, 4, 0x1000, Some(&tag)),
			create(4, 1, 0x2400, Some(&tag)),
			create(5, 2, 0x200, Some(&tag)),
			create(6, 1, 0, None),
		];
		std::thread::sleep(std::time::Duration::from_millis(1000));
		let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
		let names: Vec<String> = std::fs::read_dir("/sys/class/input")
			.unwrap()
			.filter_map(Result::ok)
			.map(|entry| read(entry.path().join("name")).trim().to_string())
			.filter(|name| !name.is_empty())
			.collect();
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
		for index in 0..6 {
			let phys = format!("{tag}{index}");
			assert!(hid_phys.contains(&phys), "{phys} in {hid_phys:?}");
		}
		assert!(
			names.iter().any(|n| n == "Moonshine XOne controller (sandbox)"),
			"tagged pads carry the suffix: {names:?}"
		);
		assert!(
			names.iter().any(|n| n == "Moonshine XOne controller"),
			"the untagged pad keeps its name: {names:?}"
		);
		drop(pads);
	}

	/// Review 2026-10-05 STAB-005 through the production wrapper on real devices: sixteen
	/// DualSense slots plus Xbox, Switch and Steam Deck pads receive input while their threads
	/// run, then are destroyed. Each pad's thread is joined, so each destruction is prompt and the
	/// process returns to its thread count.
	/// `MOONSHINE_TEST_DEVICES=1 cargo test -p moonshine-core native_devices_join -- --ignored --nocapture`
	#[test]
	#[ignore = "needs /dev/uhid access: MOONSHINE_TEST_DEVICES=1"]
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
			for (index, kind, caps) in
				(0..16u8)
					.map(|index| (index, 2u8, 0xffu16))
					.chain([(0, 1, 0), (1, 3, 0), (2, 4, 0x1000)])
			{
				let [low, high] = caps.to_le_bytes();
				let info = GamepadInfo::from_bytes(&[index, kind, low, high, 0, 0, 0, 0]).unwrap();
				let route = FeedbackRoute::new(index, true, Arc::new(tokio::sync::Notify::new()));
				let identity = info.virtual_identity(&GamepadConfig::default());
				pads.push(Gamepad::new(&info, route, identity, None).expect("device creation"));
			}
			for buttons in 0..200u32 {
				for pad in &pads {
					pad.set_pressed(buttons & 0xffff);
				}
			}
			let started = Instant::now();
			drop(pads);
			let elapsed = started.elapsed();
			eprintln!("round {round}: destroyed 19 devices in {elapsed:?}");
			assert!(elapsed < Duration::from_secs(2), "destruction waited on pad threads");
			let deadline = Instant::now() + Duration::from_millis(500);
			while threads() != baseline && Instant::now() < deadline {
				std::thread::sleep(Duration::from_millis(5));
			}
			assert_eq!(threads(), baseline, "round {round}: pad threads outlived their devices");
		}
	}
}
