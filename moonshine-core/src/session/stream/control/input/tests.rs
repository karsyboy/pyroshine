use super::InputEvent;

#[tokio::test]
async fn owner_reset_orders_key_modifier_mouse_pointer_text_and_gamepad_cleanup() {
	use super::*;
	let stop = ShutdownManager::new();
	let (tx, rx) = calloop::channel::channel();
	let mut handler = InputHandler::new(tx, stop.clone(), Default::default(), None, Vec::new()).unwrap();
	let (feedback, _feedback_rx) = mpsc::channel(10);
	for event in [
		InputEvent::KeyDown(keyboard::Key::A),
		InputEvent::KeyDown(keyboard::Key::LeftControl),
		InputEvent::MouseButtonDown(mouse::MouseButton::Left),
		InputEvent::Utf8Text("queued text".into()),
		InputEvent::Touch(touch::Touch {
			event_kind: PointerEventKind::Down,
			pointer_id: 7,
			x: 0.2,
			y: 0.4,
		}),
		InputEvent::Pen(touch::Pen {
			event_kind: PointerEventKind::Down,
			tool_kind: touch::PenToolKind::Pen,
			buttons: 3,
			x: 0.2,
			y: 0.4,
			pressure_or_distance: 0.5,
			rotation: 0,
			tilt: 0,
			barrel_roll: None,
		}),
	] {
		handler.handle_input(event, &feedback).await;
	}
	let reset = tokio::spawn(async move {
		handler.reset().await.unwrap();
		handler
	});
	let ready = loop {
		if let Ok(CaptureInputEvent::Reset { keys, buttons, ready }) = rx.try_recv() {
			assert_eq!(keys, vec![29, 30]);
			assert_eq!(buttons, vec![0x110]);
			break ready;
		}
		tokio::task::yield_now().await;
	};
	assert!(!reset.is_finished(), "reset waits for compositor cleanup");
	ready.send(()).unwrap();
	let mut handler = reset.await.unwrap();
	assert!(handler.keys.is_empty() && handler.mouse.take_held().is_empty());
	handler
		.handle_input(InputEvent::KeyDown(keyboard::Key::B), &feedback)
		.await;
	assert_eq!(handler.keys.iter().copied().collect::<Vec<_>>(), vec![48]);
	stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	stop.wait_shutdown_complete().await;
}

/// Recording stand-in for a virtual pad, so ownership can be tested
/// without uhid access.
mod fake {
	use super::super::*;
	use crate::session::stream::control::input::gamepad::GamepadBattery;
	use crate::session::stream::control::input::gamepad::GamepadMotion;
	use crate::session::stream::control::input::gamepad::GamepadTouch;
	use crate::session::stream::control::input::gamepad::GamepadUpdate;
	use std::sync::Arc;
	use std::sync::Mutex as StdMutex;

	#[derive(Clone, Default)]
	pub struct Log {
		pub events: Arc<StdMutex<Vec<String>>>,
		pub routes: Arc<StdMutex<Vec<FeedbackRoute>>>,
		/// The virtual model of each device created, in creation order.
		pub models: Arc<StdMutex<Vec<VirtualIdentity>>>,
	}

	impl Log {
		pub fn push(&self, event: String) {
			self.events.lock().unwrap().push(event);
		}
		pub fn take(&self) -> Vec<String> {
			std::mem::take(&mut self.events.lock().unwrap())
		}
		pub fn snapshot(&self) -> Vec<String> {
			self.events.lock().unwrap().clone()
		}
		/// The feedback route held by the device's thread.
		pub fn route(&self, device: usize) -> FeedbackRoute {
			self.routes.lock().unwrap()[device].clone()
		}
	}

	pub struct Pad {
		id: usize,
		log: Log,
		sounds: std::sync::atomic::AtomicBool,
	}

	pub fn factory(log: Log) -> impl Fn(&GamepadInfo, FeedbackRoute, VirtualIdentity) -> std::io::Result<Pad> + Send {
		move |info, route, model| {
			log.models.lock().unwrap().push(model);
			let id = {
				let mut routes = log.routes.lock().unwrap();
				routes.push(route);
				routes.len() - 1
			};
			log.push(format!("create {id} index {}", info.index));
			Ok(Pad {
				id,
				log: log.clone(),
				sounds: Default::default(),
			})
		}
	}

	impl VirtualGamepad for Pad {
		fn neutralize(&mut self) {
			self.log.push(format!("neutralize {}", self.id));
		}
		fn set_pressed(&self, flags: u32) {
			self.log.push(format!("pressed {} {flags:#x}", self.id));
		}
		fn apply_update(&self, _: &GamepadUpdate) {}
		fn set_touch_layout(&mut self, layout: gamepad::TouchLayout) {
			self.log.push(format!("layout {} {layout:?}", self.id));
		}
		fn touch(&mut self, touch: &GamepadTouch) {
			self.log.push(format!("touch {} {}", self.id, touch.event_type));
		}
		fn set_motion(&self, _: &GamepadMotion) {}
		fn set_battery(&self, _: &GamepadBattery) {}
		fn set_haptics(&mut self, plays: bool) {
			if plays {
				self.log.push(format!("haptics {}", self.id));
			}
		}
		fn sound_message(&self, message: &PadSoundMessage) {
			self.sounds.store(true, std::sync::atomic::Ordering::Relaxed);
			self.log.push(match message {
				PadSoundMessage::Status { flags, .. } => format!("sound {} {flags}", self.id),
				PadSoundMessage::Microphone { samples, .. } => format!("voice {} {}", self.id, samples.len()),
			});
		}
		fn forget_sound(&self) {
			if self.sounds.swap(false, std::sync::atomic::Ordering::Relaxed) {
				self.log.push(format!("silence {}", self.id));
			}
		}
	}

	impl Drop for Pad {
		fn drop(&mut self) {
			self.log.push(format!("destroy {}", self.id));
		}
	}
}

mod ownership_tests {
	use super::super::*;
	use super::fake;
	use crate::session::stream::control::feedback::RumbleCommand;
	use crate::session::stream::control::input::gamepad::GamepadUpdate;
	use crate::session::stream::control::input::remap::{BACK_FLAG, SPECIAL_FLAG};
	use std::time::Duration;

	const PLAYSTATION: u8 = 2;
	const UNKNOWN: u8 = 0;
	const XBOX: u8 = 1;

	fn arrival(index: u8, kind: u8) -> InputEvent {
		InputEvent::GamepadInfo(GamepadInfo::from_bytes(&[index, kind, 0xff, 0, 0, 0, 0, 0]).unwrap())
	}

	fn update(index: u8, mask: u16, buttons: u16) -> InputEvent {
		let mut packet = [0u8; 26];
		packet[2..4].copy_from_slice(&u16::from(index).to_le_bytes());
		packet[4..6].copy_from_slice(&mask.to_le_bytes());
		packet[8..10].copy_from_slice(&buttons.to_le_bytes());
		InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&packet).unwrap())
	}

	fn rumble(level: u16) -> FeedbackCommand {
		FeedbackCommand::Rumble(RumbleCommand {
			id: 0,
			low_frequency: level,
			high_frequency: level,
		})
	}

	struct Harness {
		handler: InputHandler,
		compositor: calloop::channel::Channel<CaptureInputEvent>,
		log: fake::Log,
		stop: ShutdownManager<SessionShutdownReason>,
	}

	impl Harness {
		fn new(config: GamepadConfig) -> Self {
			Self::launched(config, "")
		}

		/// With the client's list of controllers at the launch.
		fn launched(config: GamepadConfig, controllers: &str) -> Self {
			let stop = ShutdownManager::new();
			let controllers = GamepadInfo::parse_list(controllers);
			let (tx, compositor) = calloop::channel::channel();
			let log = fake::Log::default();
			let handler =
				InputHandler::with_gamepads(tx, stop.clone(), config, controllers, fake::factory(log.clone())).unwrap();
			Self {
				handler,
				compositor,
				log,
				stop,
			}
		}

		async fn send(&mut self, event: InputEvent, owner: &mpsc::Sender<FeedbackCommand>) {
			self.handler.handle_input(event, owner).await;
		}

		/// Wait until the gamepad thread has logged `count` events.
		async fn settle(&self, count: usize) -> Vec<String> {
			for _ in 0..200 {
				if self.log.snapshot().len() >= count {
					break;
				}
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			self.log.take()
		}

		/// Revoke the owner as a peer disconnect/replacement does,
		/// acknowledging the compositor part of the reset.
		async fn revoke(&mut self) {
			let compositor = &self.compositor;
			let ack = async {
				loop {
					if let Ok(CaptureInputEvent::Reset { ready, .. }) = compositor.try_recv() {
						ready.send(()).unwrap();
						break;
					}
					tokio::task::yield_now().await;
				}
			};
			let (reset, ()) = tokio::join!(self.handler.reset(), ack);
			reset.unwrap();
		}

		async fn stop(self) -> Vec<String> {
			self.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			self.stop.wait_shutdown_complete().await;
			self.log.take()
		}
	}

	/// The pads of the controllers a client lists at its launch exist before it
	/// connects, and its controllers take them over.
	#[tokio::test]
	async fn pads_made_at_the_launch_are_taken_by_their_controllers() {
		let mut h = Harness::launched(GamepadConfig::default(), "0:1:3:0,1:2:255:0");
		assert_eq!(h.settle(2).await, ["create 0 index 0", "create 1 index 1"]);
		use virtual_pad::ProfileKind::{DualSense, DualShock4, XboxOne};
		assert_eq!(*h.log.models.lock().unwrap(), [XboxOne, DualSense]);
		// The application rumbles before anybody is there.
		h.log.route(0).deliver(rumble(7));

		// What a client that connects does first.
		h.handler.choose_gamepad(None).await.unwrap();
		let (owner, mut rx) = mpsc::channel(16);
		h.send(arrival(0, XBOX), &owner).await;
		// Its second controller has not been reported yet.
		h.send(update(0, 0b01, 0), &owner).await;
		h.send(arrival(1, PLAYSTATION), &owner).await;
		h.send(update(1, 0b11, 0), &owner).await;
		assert_eq!(
			h.settle(2).await,
			["pressed 0 0x0", "pressed 1 0x0"],
			"no pad was replaced"
		);
		while rx.try_recv().is_ok() {}
		h.log.route(1).deliver(rumble(9));
		assert_eq!(rx.try_recv().unwrap(), rumble(9));

		// Once it arrived, a controller that goes is gone.
		h.send(update(0, 0b01, 0), &owner).await;
		let events = h.settle(3).await;
		assert!(events.contains(&"destroy 1".to_string()), "{events:?}");

		// Another client picks its own pad.
		h.revoke().await;
		h.log.take();
		h.handler
			.choose_gamepad(gamepad::client_choice("vhf_ds4"))
			.await
			.unwrap();
		let (next, _rx) = mpsc::channel(16);
		h.send(arrival(0, XBOX), &next).await;
		h.settle(3).await;
		assert_eq!(*h.log.models.lock().unwrap(), [XboxOne, DualSense, DualShock4]);
		h.stop().await;
	}

	/// What the Stream Doctor tells the client about its input.
	#[tokio::test]
	async fn missing_pads_and_refused_input_are_trouble_of_this_client_only() {
		let stop = ShutdownManager::new();
		let (tx, compositor) = calloop::channel::channel();
		let create = |_: &GamepadInfo, _: FeedbackRoute, _: VirtualIdentity| -> std::io::Result<fake::Pad> {
			Err(std::io::ErrorKind::PermissionDenied.into())
		};
		let handler = InputHandler::with_gamepads(tx, stop.clone(), Default::default(), Vec::new(), create).unwrap();
		let trouble = handler.trouble();
		let log = fake::Log::default();
		let mut h = Harness {
			handler,
			compositor,
			log,
			stop,
		};
		let (owner, _rx) = mpsc::channel(16);
		let settle = async |wanted: bool| {
			for _ in 0..200 {
				if trouble.pads_fail() == wanted {
					return;
				}
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			panic!("pads_fail never became {wanted}");
		};
		assert!(!trouble.pads_fail() && !trouble.input_refused());
		h.send(arrival(1, XBOX), &owner).await;
		settle(true).await;
		// It was unplugged.
		h.send(update(0, 0, 0), &owner).await;
		settle(false).await;

		// The packet of a relative mouse movement.
		let mut packet = vec![0x07, 0, 0, 0];
		packet.extend([0, 1, 0, 1]);
		h.handler.handle_raw_input(&packet, &owner).await;
		assert!(!trouble.input_refused());
		h.handler.permissions = ClientPermissions::NONE;
		h.handler.handle_raw_input(&packet, &owner).await;
		assert!(trouble.input_refused());
		h.revoke().await;
		assert!(!trouble.input_refused(), "the next client did nothing yet");
		h.stop().await;
	}

	/// A controller's sound follows the client's permissions, and leaves with it.
	#[tokio::test]
	async fn a_controllers_sound_needs_the_clients_permissions() {
		let status = |flags| PadSoundMessage::Status { pad: 0, flags };
		let voice = || PadSoundMessage::Microphone {
			pad: 0,
			samples: vec![0.5; 4],
		};
		let mut h = Harness::new(GamepadConfig::default());
		let (owner, _rx) = mpsc::channel(16);
		// Before there is a controller.
		h.handler.handle_pad_sound(status(3), &owner).await;
		h.send(arrival(0, PLAYSTATION), &owner).await;
		h.handler.handle_pad_sound(status(3), &owner).await;
		h.handler.handle_pad_sound(voice(), &owner).await;
		assert_eq!(h.settle(3).await, ["create 0 index 0", "sound 0 3", "voice 0 4"]);

		// A controller that now plays the waveform is the same controller.
		let plays = GamepadInfo::from_bytes(&[0, PLAYSTATION, 0xff, 0x80, 0, 0, 0, 0]).unwrap();
		h.send(InputEvent::GamepadInfo(plays), &owner).await;
		assert_eq!(h.settle(1).await, ["haptics 0"]);

		let microphone = |microphone| ClientPermissions {
			microphone,
			..ClientPermissions::ALL
		};
		h.handler.set_permissions(microphone(false)).await.unwrap();
		h.handler.handle_pad_sound(voice(), &owner).await;
		h.handler.handle_pad_sound(status(3), &owner).await;
		assert_eq!(h.settle(1).await, ["sound 0 1"], "it plays, and does not record");
		h.handler.set_permissions(microphone(true)).await.unwrap();

		h.revoke().await;
		assert_eq!(h.settle(2).await, ["neutralize 0", "silence 0"]);

		// Without the permission for controllers.
		h.handler.permissions.controllers = false;
		h.handler.handle_pad_sound(status(3), &owner).await;
		h.handler.handle_pad_sound(voice(), &owner).await;
		h.handler.permissions.controllers = true;
		h.handler.handle_pad_sound(status(1), &owner).await;
		assert_eq!(h.settle(1).await, ["sound 0 1"]);
		h.stop().await;
	}

	#[test]
	fn a_launch_lists_controllers_as_their_arrivals_will() {
		let listed = GamepadInfo::parse_list("0:2:255:1024, 3:1:3:0");
		let arrival = |index, kind, capabilities, buttons: u32| {
			let mut bytes = vec![index, kind, capabilities, 0];
			bytes.extend(buttons.to_le_bytes());
			GamepadInfo::from_bytes(&bytes).unwrap()
		};
		assert_eq!(listed, [arrival(0, 2, 255, 1024), arrival(3, 1, 3, 0)]);
		for nonsense in [
			"",
			",",
			"0",
			"0:1:3",
			"x:1:3:0",
			"16:1:3:0",
			"0:9:3:0",
			"0:300:3:0",
			"0:1:70000:0",
			"-1:1:3:0",
		] {
			assert!(GamepadInfo::parse_list(nonsense).is_empty(), "{nonsense}");
		}
		assert_eq!(
			GamepadInfo::parse_list("0:1:3:0,0:2:3:0").len(),
			1,
			"one pad for each number"
		);
	}

	#[test]
	fn the_clients_pad_comes_before_the_hosts() {
		use virtual_pad::ProfileKind as Model;
		let config = |name: &str, sony_transport| GamepadConfig {
			emulation: gamepad::GamepadEmulation::Xbox,
			sony_transport,
			client_choice: gamepad::client_choice(name),
			..Default::default()
		};
		let xbox = GamepadInfo::from_bytes(&[0, XBOX, 3, 0, 0, 0, 0, 0]).unwrap();
		use gamepad::SonyTransport::{Bluetooth, Usb};
		for (name, transport, model) in [
			("auto", Bluetooth, Model::XboxOne),
			("something new", Bluetooth, Model::XboxOne),
			(" VHF_DS4 ", Bluetooth, Model::DualShock4),
			("vhf_ds5", Bluetooth, Model::DualSense),
			("vhf_ds5", Usb, Model::DualSenseUsb),
			("usbip_ds5", Bluetooth, Model::DualSenseUsb),
			("usbip_switch2", Bluetooth, Model::SwitchPro),
			("vhf_steam", Bluetooth, Model::SteamController),
		] {
			assert_eq!(xbox.virtual_identity(&config(name, transport)), model, "{name}");
		}
	}

	#[tokio::test]
	async fn retained_controller_refreshes_capabilities_without_replugging() {
		use crate::session::stream::control::feedback::RumbleTriggersCommand;
		let mut h = Harness::new(GamepadConfig {
			emulation: gamepad::GamepadEmulation::Dualshock4,
			..Default::default()
		});
		let (owner, mut rx) = mpsc::channel(16);
		h.send(update(0, 1, 0), &owner).await;
		assert_eq!(h.settle(2).await, ["create 0 index 0", "pressed 0 0x0"]);
		let route = h.log.route(0);
		let trigger = FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
			id: 0,
			left: 1,
			right: 2,
		});
		let announce = |caps, dual| {
			InputEvent::GamepadInfo(GamepadInfo::from_bytes(&[0, PLAYSTATION, caps, dual, 0, 0, 0, 0]).unwrap())
		};
		h.send(announce(4, 1), &owner).await;
		h.send(announce(4, 1), &owner).await;
		h.send(update(0, 1, 0), &owner).await;
		assert_eq!(h.settle(3).await, ["touch 0 7", "layout 0 Halves", "pressed 0 0x0"]);
		while rx.try_recv().is_ok() {}
		route.deliver(trigger.clone());
		assert_eq!(rx.try_recv().unwrap(), trigger);
		h.revoke().await;
		h.log.take();
		let (next, mut rx) = mpsc::channel(16);
		h.send(announce(0, 0), &next).await;
		h.send(update(0, 1, 0), &next).await;
		assert_eq!(h.settle(3).await, ["touch 0 7", "layout 0 Fingers", "pressed 0 0x0"]);
		while rx.try_recv().is_ok() {}
		route.deliver(trigger);
		route.deliver(rumble(9));
		assert_eq!(rx.try_recv().unwrap(), rumble(9));
		h.stop().await;
	}

	#[tokio::test]
	async fn desktop_keeps_native_touch_and_respects_the_tvos_setting_across_resume() {
		use crate::session::application::{ApplicationConfig, SessionMode};
		use touchpad::{TouchpadMode, TouchpadToggle};
		use virtual_pad::buttons::{BACK, HOME, START};

		let mut app = ApplicationConfig {
			mode: SessionMode::Desktop,
			..Default::default()
		};
		app.gamepad.touchpad_mode = Some(TouchpadMode::Mouse);
		app.gamepad.touchpad_options_switch = Some(TouchpadToggle::Options);
		for enabled in [true, false] {
			let mut config = GamepadConfig {
				moonlight_tvos_workaround: enabled,
				..Default::default()
			};
			config.touchpad.touchpad_mode = TouchpadMode::Both;
			config.touchpad.touchpad_options_switch = TouchpadToggle::Share;
			app.apply_gamepad_settings(&mut config);
			let mut h = Harness::new(config);
			assert!(h.handler.touchpad.is_none());
			for initial in [true, false] {
				let (owner, _rx) = mpsc::channel(10);
				let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
				h.send(InputEvent::GamepadInfo(info), &owner).await;
				if initial {
					assert_eq!(h.settle(1).await, ["create 0 index 0"]);
				}
				h.send(update(0, 1, (BACK | HOME) as u16), &owner).await;
				let expected = if enabled { START } else { BACK | HOME };
				assert_eq!(h.settle(1).await, [format!("pressed 0 {expected:#x}")]);
				assert!(h.handler.touchpad_deadline().is_none());
				for (kind, x) in [(PointerEventKind::Down, 0.1_f32), (PointerEventKind::Move, 0.5)] {
					let mut bytes = [0; 20];
					bytes[1] = kind as u8;
					bytes[8..12].copy_from_slice(&x.to_le_bytes());
					h.send(
						InputEvent::GamepadTouch(gamepad::GamepadTouch::from_bytes(&bytes).unwrap()),
						&owner,
					)
					.await;
				}
				assert_eq!(h.settle(2).await, ["touch 0 1", "touch 0 3"]);
				assert!(h.compositor.try_recv().is_err());
				h.revoke().await;
				h.log.take();
			}
			h.stop().await;
		}
	}

	#[tokio::test]
	async fn touch_after_first_snapshot_recovers_one_native_tap_without_a_shortcut() {
		use gamepad::{GamepadTouch, HomeTrigger};
		use touchpad::{TouchpadMode, TouchpadToggle};
		// The workaround is opt-in: these sessions come from Moonlight on tvOS.
		let mut config = GamepadConfig {
			moonlight_tvos_workaround: true,
			..Default::default()
		};
		config.touchpad.touchpad_mode = TouchpadMode::Mouse;
		config.touchpad.touchpad_options_switch = TouchpadToggle::Share;
		config.home_button.trigger = Some(HomeTrigger::HoldBack);
		config.home_button.hold_ms = 10;
		let mut h = Harness::new(config);
		let (owner, _rx) = mpsc::channel(10);
		let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
		h.send(InputEvent::GamepadInfo(info), &owner).await;
		h.send(update(0, 1, BACK_FLAG as u16), &owner).await;
		let mut bytes = [0; 20];
		bytes[1] = PointerEventKind::Down as u8;
		h.send(
			InputEvent::GamepadTouch(GamepadTouch::from_bytes(&bytes).unwrap()),
			&owner,
		)
		.await;
		assert_eq!(h.settle(2).await, ["create 0 index 0", "pressed 0 0x0"]);
		tokio::time::sleep(Duration::from_millis(40)).await;
		h.handler.flush_touchpad(&owner).await.unwrap();
		assert!(h.handler.touchpad_deadline().is_none());
		h.send(update(0, 1, 0), &owner).await;
		assert_eq!(h.settle(2).await, ["pressed 0 0x20", "pressed 0 0x0"]);
		h.send(update(0, 1, 0), &owner).await;
		assert_eq!(h.settle(1).await, ["pressed 0 0x0"]);
		h.stop().await;
	}

	#[tokio::test]
	async fn disabling_tvos_workaround_preserves_share_and_home_across_resume() {
		use touchpad::TouchpadToggle;
		use virtual_pad::buttons::{A, BACK, HOME};
		let mut config = GamepadConfig {
			moonlight_tvos_workaround: false,
			..Default::default()
		};
		config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
		let mut h = Harness::new(config);
		for first in [BACK | A, BACK | HOME] {
			let (owner, _rx) = mpsc::channel(10);
			let info = GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap();
			h.send(InputEvent::GamepadInfo(info), &owner).await;
			if first == BACK | A {
				assert_eq!(h.settle(1).await, ["create 0 index 0"]);
			}
			for raw in [0, first, BACK, BACK | HOME, 0] {
				h.send(update(0, 1, raw as u16), &owner).await;
				let events = h.settle(1).await;
				assert!(events.contains(&format!("pressed 0 {raw:#x}")), "{events:?}");
				assert!(h.handler.touchpad_deadline().is_none());
			}
			h.revoke().await;
			h.log.take();
		}
		h.stop().await;
	}

	#[tokio::test]
	async fn native_options_recovers_before_home_remapping_even_without_mouse_input() {
		use gamepad::HomeTrigger;
		use virtual_pad::buttons::{A, BACK, HOME, LEFT_SHOULDER, RIGHT_SHOULDER, START};
		// The workaround is opt-in: these sessions come from Moonlight on tvOS.
		let mut config = GamepadConfig {
			moonlight_tvos_workaround: true,
			..Default::default()
		};
		config.home_button.trigger = Some(HomeTrigger::BackStart);
		config.home_button.hold_ms = 500;
		let mut h = Harness::new(config);
		assert!(h.handler.touchpad.is_none());
		let (owner, _rx) = mpsc::channel(10);
		let ds4 = || InputEvent::GamepadInfo(GamepadInfo::from_bytes(&[0, 2, 0xea, 0, 0xff, 0xf3, 0x10, 0]).unwrap());
		h.send(ds4(), &owner).await;
		assert_eq!(h.settle(1).await, ["create 0 index 0"]);
		for (raw, expected) in [
			(0, 0),
			(BACK | HOME, START),
			(BACK, 0),
			(BACK | A, A),
			(BACK | A | HOME, START | A),
			(BACK | LEFT_SHOULDER | START, LEFT_SHOULDER | START),
			(BACK | RIGHT_SHOULDER | HOME, RIGHT_SHOULDER | START),
			(BACK, 0),
			(0, BACK),
			(BACK, BACK),
			(BACK | HOME, BACK | HOME),
			(0, 0),
			(START, START),
		] {
			h.send(update(0, 1, raw as u16), &owner).await;
			if raw == 0 && expected == BACK {
				assert_eq!(h.settle(2).await, ["pressed 0 0x20", "pressed 0 0x0"]);
			} else {
				assert_eq!(h.settle(1).await, [format!("pressed 0 {expected:#x}")], "raw {raw:#x}");
			}
		}
		h.stop().await;
	}

	#[tokio::test]
	async fn touchpad_modes_route_raw_press_before_virtual_controller_mapping() {
		use gamepad::GamepadEmulation;
		use touchpad::TouchpadMode;
		for (mode, native, pointer) in [
			(TouchpadMode::Native, 0x10_0000, false),
			(TouchpadMode::Mouse, 0, true),
			(TouchpadMode::Both, 0x10_0000, true),
		] {
			let mut config = GamepadConfig {
				emulation: GamepadEmulation::Xbox,
				..Default::default()
			};
			config.touchpad.touchpad_mode = mode;
			let mut h = Harness::new(config);
			let (owner, _rx) = mpsc::channel(10);
			let mut bytes = [0; 26];
			bytes[4] = 1;
			bytes[22] = 0x10;
			let update = GamepadUpdate::from_bytes(&bytes).unwrap();
			h.send(InputEvent::GamepadUpdate(update), &owner).await;
			assert_eq!(
				h.settle(2).await,
				["create 0 index 0", &format!("pressed 0 {native:#x}")]
			);
			assert_eq!(
				matches!(
					h.compositor.try_recv(),
					Ok(CaptureInputEvent::MouseButtonDown { button: 0x110 })
				),
				pointer
			);
			let (reset, ack) = tokio::join!(h.handler.reset(), async {
				loop {
					if let Ok(CaptureInputEvent::Reset { buttons, ready, .. }) = h.compositor.try_recv() {
						assert_eq!(buttons, if pointer { vec![0x110] } else { vec![] });
						break ready.send(());
					}
					tokio::task::yield_now().await;
				}
			});
			reset.unwrap();
			ack.unwrap();
			h.stop().await;
		}
	}

	#[tokio::test]
	async fn options_cancels_native_touch_and_preserves_the_home_shortcut() {
		use gamepad::{GamepadTouch, HomeTrigger};
		use remap::START_FLAG;
		use touchpad::{TOGGLE_HOLD, TouchpadToggle};

		let mut config = GamepadConfig::default();
		config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
		config.home_button.trigger = Some(HomeTrigger::BackStart);
		config.home_button.hold_ms = 25;
		let mut h = Harness::new(config);
		let (owner, _rx) = mpsc::channel(10);
		let info = GamepadInfo::from_bytes(&[0, PLAYSTATION, 0x08, 0, 0, 0, 0, 0]).unwrap();
		h.send(InputEvent::GamepadInfo(info), &owner).await;
		let mut bytes = [0; 20];
		bytes[1] = PointerEventKind::Down as u8;
		let touch = GamepadTouch::from_bytes(&bytes).unwrap();
		h.send(InputEvent::GamepadTouch(touch), &owner).await;
		assert_eq!(h.settle(2).await, ["create 0 index 0", "touch 0 1"]);

		h.send(update(0, 1, START_FLAG as u16), &owner).await;
		assert_eq!(h.settle(1).await, ["pressed 0 0x10"]);
		tokio::time::sleep(TOGGLE_HOLD).await;
		h.handler.flush_touchpad(&owner).await.unwrap();
		assert_eq!(h.settle(1).await, ["touch 0 7"]);
		h.send(update(0, 1, 0), &owner).await;
		assert_eq!(h.settle(1).await, ["pressed 0 0x0"]);
		h.send(update(0, 1, (BACK_FLAG | START_FLAG) as u16), &owner).await;
		assert_eq!(&h.settle(2).await[..2], ["pressed 0 0x0", "pressed 0 0x400"]);
		h.revoke().await;
		h.log.take();
		let (replacement, _replacement_rx) = mpsc::channel(10);
		h.send(arrival(0, PLAYSTATION), &replacement).await;
		let send_touch = |kind: PointerEventKind, x: f32, bytes: &mut [u8; 20]| {
			bytes[1] = kind as u8;
			bytes[8..12].copy_from_slice(&x.to_le_bytes());
			InputEvent::GamepadTouch(GamepadTouch::from_bytes(bytes).unwrap())
		};
		h.send(send_touch(PointerEventKind::Down, 0.0, &mut bytes), &replacement)
			.await;
		h.send(send_touch(PointerEventKind::Move, 0.5, &mut bytes), &replacement)
			.await;
		assert!(matches!(
			h.compositor.try_recv(),
			Ok(CaptureInputEvent::MouseMoveRelative { dx: 400, dy: 0 })
		));

		let xbox = GamepadInfo::from_bytes(&[1, 1, 0, 0, 0, 0, 0, 0]).unwrap();
		h.send(InputEvent::GamepadInfo(xbox), &replacement).await;
		h.send(update(1, 3, START_FLAG as u16), &replacement).await;
		let events = h.settle(2).await;
		assert_eq!(&events[..2], ["create 1 index 1", "pressed 1 0x10"]);
		h.stop().await;
	}

	#[tokio::test]
	async fn mode_switch_pulses_only_the_controller_that_toggled() {
		use gamepad::GamepadInfo;
		use remap::START_FLAG;
		use touchpad::{TOGGLE_HOLD, TouchpadToggle};

		let mut config = GamepadConfig::default();
		config.touchpad.touchpad_options_switch = TouchpadToggle::Options;
		let mut h = Harness::new(config);
		let (owner, mut feedback) = mpsc::channel(10);
		h.send(arrival(0, PLAYSTATION), &owner).await;
		let no_rumble = GamepadInfo::from_bytes(&[1, PLAYSTATION, 0x08, 0, 0, 0, 0, 0]).unwrap();
		h.send(InputEvent::GamepadInfo(no_rumble), &owner).await;
		h.settle(2).await;

		h.send(update(0, 3, START_FLAG as u16), &owner).await;
		h.send(update(1, 3, START_FLAG as u16), &owner).await;
		tokio::time::sleep(TOGGLE_HOLD).await;
		h.handler.flush_touchpad(&owner).await.unwrap();

		let pulses = tokio::time::timeout(Duration::from_secs(2), async {
			let mut pulses = Vec::new();
			while let Some(command) = feedback.recv().await {
				if let FeedbackCommand::Rumble(rumble) = command {
					let stopped = rumble.low_frequency == 0 && rumble.high_frequency == 0;
					pulses.push(rumble);
					if stopped {
						break;
					}
				}
			}
			pulses
		})
		.await
		.unwrap();
		assert_eq!(pulses.len(), 2);
		assert_eq!((pulses[0].id, pulses[1].id), (0, 0));
		assert_eq!(pulses[0].low_frequency, 0);
		assert_eq!(pulses[0].high_frequency, u16::MAX);
		h.stop().await;
	}

	fn drain(rx: &mut mpsc::Receiver<FeedbackCommand>) -> Vec<FeedbackCommand> {
		std::iter::from_fn(|| rx.try_recv().ok()).collect()
	}

	/// Each virtual pad delivers its feedback from its own thread.
	fn native_feedback(route: &FeedbackRoute, command: FeedbackCommand) {
		let route = route.clone();
		std::thread::spawn(move || route.deliver(command)).join().unwrap();
	}

	/// Review 2026-10-05 STAB-004: a full feedback queue must not block
	/// shutdown. The PlayStation claim on arrival publishes motion enables
	/// with an awaited send outside the handler's cancellation, so a
	/// production-capacity (ten-entry) feedback receiver that is not being
	/// drained holds the gamepad worker, and the session, open.
	/// Review 2026-10-05 STAB-004 at production capacity: sixteen
	/// PlayStation slots claimed while the owner's ten-entry feedback queue
	/// is full, plus a native rumble storm, never block the gamepad thread.
	/// Once the owner drains, the timer task delivers every pending motion
	/// enable and each slot's latest rumble; a stop is prompt throughout.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn sixteen_saturated_slots_progress_and_stop_promptly() {
		let mut h = Harness::new(GamepadConfig::default());
		let (owner, mut rx) = mpsc::channel(10);
		while owner.try_send(rumble(1)).is_ok() {}
		for index in 0..16 {
			h.send(arrival(index, PLAYSTATION), &owner).await;
		}
		assert_eq!(h.settle(16).await.len(), 16, "all sixteen devices created");
		let rumble_for = |device: usize, level: u16| {
			FeedbackCommand::Rumble(RumbleCommand {
				id: device as u16,
				low_frequency: level,
				high_frequency: level,
			})
		};
		for device in 0..16 {
			for level in 2..20 {
				native_feedback(&h.log.route(device), rumble_for(device, level));
			}
			native_feedback(&h.log.route(device), rumble_for(device, 0));
		}
		let mut enables = 0;
		let mut stops = std::collections::HashSet::new();
		tokio::time::timeout(Duration::from_secs(5), async {
			while enables < 32 || stops.len() < 16 {
				match rx.recv().await.unwrap() {
					FeedbackCommand::EnableMotionEvent(_) => enables += 1,
					FeedbackCommand::Rumble(command) if command.low_frequency == 0 => {
						stops.insert(command.id);
					},
					_ => {},
				}
			}
		})
		.await
		.expect("pending feedback must reach the owner once it drains");
		let stopped = tokio::time::Instant::now();
		h.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(5), h.stop.wait_shutdown_complete())
			.await
			.unwrap();
		assert!(stopped.elapsed() < Duration::from_secs(1));
	}

	#[tokio::test]
	async fn full_feedback_queue_cannot_block_gamepad_shutdown() {
		let mut h = Harness::new(GamepadConfig::default());
		let (owner, mut rx) = mpsc::channel(10);
		while owner.try_send(rumble(1)).is_ok() {}
		h.send(arrival(0, PLAYSTATION), &owner).await;
		// The device exists, so the handler has taken the arrival and is
		// in (or past) the claim that follows creation.
		assert_eq!(h.settle(1).await, vec!["create 0 index 0".to_string()]);
		h.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		let completed = tokio::time::timeout(Duration::from_secs(5), h.stop.wait_shutdown_complete())
			.await
			.is_ok();
		// Unblock the worker either way so a failure does not leak the thread.
		rx.close();
		assert!(
			completed,
			"review 2026-10-05 STAB-004: gamepad shutdown waited on a full, undrained feedback queue"
		);
	}

	#[tokio::test]
	async fn native_model_changes_recreate_and_paddles_release_across_owners() {
		let mut harness = Harness::new(GamepadConfig::default());
		let (owner, _rx) = mpsc::channel(64);
		for (device, (kind, caps)) in [
			(1u8, 0u16),
			(1, 0x400),
			(4, 0x800),
			(4, 0x1000),
			(4, 0),
			(2, 0x200),
			(2, 0),
			(3, 0),
		]
		.into_iter()
		.enumerate()
		{
			let mut bytes = [0u8; 8];
			bytes[1] = kind;
			bytes[2..4].copy_from_slice(&caps.to_le_bytes());
			bytes[4..].copy_from_slice(&0xf0000u32.to_le_bytes());
			let info = GamepadInfo::from_bytes(&bytes).unwrap();
			harness.send(InputEvent::GamepadInfo(info), &owner).await;
			let events = harness.settle(if device == 0 { 1 } else { 3 }).await;
			if device > 0 {
				assert_eq!(
					&events[..2],
					&[format!("neutralize {}", device - 1), format!("destroy {}", device - 1)]
				);
			}
			assert_eq!(events.last().unwrap(), &format!("create {device} index 0"));
			// Same native identity reuses the device, even if capability bits change: the
			// Elite Series 2 bit too, since both Elite generations are one Series 2 pad.
			bytes[2] |= 0x40;
			bytes[3] |= 0x20;
			harness
				.send(
					InputEvent::GamepadInfo(GamepadInfo::from_bytes(&bytes).unwrap()),
					&owner,
				)
				.await;
			let mut packet = [0u8; 26];
			packet[4..6].copy_from_slice(&1u16.to_le_bytes());
			packet[22..24].copy_from_slice(&15u16.to_le_bytes());
			harness
				.send(
					InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&packet).unwrap()),
					&owner,
				)
				.await;
			assert_eq!(harness.settle(1).await, vec![format!("pressed {device} 0xf0000")]);
			packet[22..24].fill(0);
			harness
				.send(
					InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&packet).unwrap()),
					&owner,
				)
				.await;
			assert_eq!(harness.settle(1).await, vec![format!("pressed {device} 0x0")]);
		}
		harness.revoke().await;
		assert_eq!(harness.log.take(), vec!["neutralize 7"]);
		let (replacement, _rx) = mpsc::channel(64);
		harness.send(arrival(0, 3), &replacement).await;
		harness.send(update(0, 1, 0), &replacement).await;
		assert_eq!(harness.settle(1).await, vec!["pressed 7 0x0"]);
		// Active-mask removal neutralizes and destroys; reconnect makes a new device.
		harness.send(update(0, 0, 0), &replacement).await;
		let events = harness.settle(3).await;
		assert_eq!(events, vec!["pressed 7 0x0", "neutralize 7", "destroy 7"]);
		harness.send(arrival(0, XBOX), &replacement).await;
		assert_eq!(harness.settle(1).await, vec!["create 8 index 0"]);
		assert_eq!(harness.stop().await, vec!["neutralize 8", "destroy 8"]);
	}

	/// Nightjar names each controller just before its arrival. The arrival
	/// takes the identity of its own index, once; a revoked owner's identities
	/// never reach the next owner's arrivals.
	#[tokio::test]
	async fn controller_identities_name_the_next_arrival_of_their_controller() {
		use crate::session::stream::control::input::gamepad::ControllerIdentity;
		use crate::session::stream::control::input::virtual_pad::ProfileKind;
		let identity = |index: u8, vendor: u16, product: u16| {
			let mut bytes = [0u8; 8];
			bytes[0] = index;
			bytes[2..4].copy_from_slice(&vendor.to_le_bytes());
			bytes[4..6].copy_from_slice(&product.to_le_bytes());
			InputEvent::ControllerIdentity(ControllerIdentity::from_bytes(&bytes).unwrap())
		};
		let mut h = Harness::new(GamepadConfig::default());
		let models = |h: &Harness| h.log.models.lock().unwrap().clone();
		async fn created(h: &Harness, count: usize) {
			for _ in 0..200 {
				if h.log.models.lock().unwrap().len() >= count {
					return;
				}
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			panic!("{count} devices were not created");
		}
		let (owner, _rx) = mpsc::channel(64);
		// A Steam Deck that Nightjar announces without a family, and an Elite
		// Series 2 for another controller number.
		h.send(identity(0, 0x28de, 0x1205), &owner).await;
		h.send(identity(1, 0x045e, 0x0b22), &owner).await;
		h.send(arrival(1, XBOX), &owner).await;
		h.send(arrival(0, UNKNOWN), &owner).await;
		created(&h, 2).await;
		assert_eq!(models(&h), vec![ProfileKind::XboxElite, ProfileKind::SteamDeck]);
		// The identity was taken: a later bare arrival is the generic model again.
		h.send(arrival(0, XBOX), &owner).await;
		created(&h, 3).await;
		assert_eq!(models(&h).last(), Some(&ProfileKind::XboxOne));
		// An identity left pending when the owner changes is dropped.
		h.send(identity(2, 0x054c, 0x0df2), &owner).await;
		h.revoke().await;
		let (next, _rx) = mpsc::channel(64);
		h.send(arrival(2, PLAYSTATION), &next).await;
		created(&h, 4).await;
		assert_eq!(models(&h).last(), Some(&ProfileKind::DualSense));
		h.stop().await;
	}

	#[tokio::test]
	async fn peer_replacement_keeps_the_device_but_revokes_state_and_feedback() {
		let mut harness = Harness::new(GamepadConfig::default());
		let (old, mut old_rx) = mpsc::channel(10);
		harness.send(arrival(0, PLAYSTATION), &old).await;
		harness.send(update(0, 1, 0x1000), &old).await;
		assert_eq!(harness.settle(2).await, vec!["create 0 index 0", "pressed 0 0x1000"]);
		assert_eq!(drain(&mut old_rx).len(), 2, "motion enabled for the owner");
		let route = harness.log.route(0);

		// Ownership loss neutralizes the device without unplugging it.
		harness.revoke().await;
		assert_eq!(harness.log.take(), vec!["neutralize 0"]);
		native_feedback(&route, rumble(1));
		assert!(drain(&mut old_rx).is_empty(), "no feedback after revocation");

		// The replacement peer reconnects the same controller: same device,
		// fresh motion enable, and native feedback now reaches only it.
		let (new, mut new_rx) = mpsc::channel(10);
		harness.send(arrival(0, PLAYSTATION), &new).await;
		harness.send(update(0, 1, 0x2000), &new).await;
		assert_eq!(harness.settle(1).await, vec!["pressed 0 0x2000"]);
		assert_eq!(drain(&mut new_rx).len(), 2, "motion re-enabled for the new owner");
		native_feedback(&route, rumble(2));
		assert_eq!(drain(&mut new_rx), vec![rumble(2)]);
		assert!(drain(&mut old_rx).is_empty());

		// Session teardown still destroys the device.
		assert_eq!(harness.stop().await, vec!["neutralize 0", "destroy 0"]);
	}

	#[tokio::test]
	async fn input_without_arrival_rebinds_a_retained_device() {
		let mut harness = Harness::new(GamepadConfig::default());
		let (old, _old_rx) = mpsc::channel(10);
		harness.send(update(0, 1, 0x1000), &old).await;
		assert_eq!(harness.settle(2).await, vec!["create 0 index 0", "pressed 0 0x1000"]);
		harness.revoke().await;
		harness.log.take();

		// Some clients send state without an arrival; the retained device
		// is claimed rather than recreated.
		let (new, mut new_rx) = mpsc::channel(10);
		harness.send(update(0, 1, 0x10), &new).await;
		assert_eq!(harness.settle(1).await, vec!["pressed 0 0x10"]);
		native_feedback(&harness.log.route(0), rumble(3));
		assert_eq!(drain(&mut new_rx), vec![rumble(3)]);
		harness.stop().await;
	}

	#[tokio::test]
	async fn reported_removal_and_identity_change_still_destroy_devices() {
		let mut harness = Harness::new(GamepadConfig::default());
		let (owner, _rx) = mpsc::channel(10);
		harness.send(arrival(0, XBOX), &owner).await;
		harness.send(arrival(1, XBOX), &owner).await;
		assert_eq!(harness.settle(2).await, vec!["create 0 index 0", "create 1 index 1"]);

		// A different virtual identity at the same index replaces the device.
		harness.send(arrival(0, PLAYSTATION), &owner).await;
		assert_eq!(
			harness.settle(3).await,
			vec!["neutralize 0", "destroy 0", "create 2 index 0"]
		);

		// After a reconnect the new client reports only controller 0: the
		// missing controller is a real removal.
		harness.revoke().await;
		harness.log.take();
		let (new, _new_rx) = mpsc::channel(10);
		harness.send(update(0, 0b01, 0), &new).await;
		let events = harness.settle(3).await;
		assert!(events.contains(&"destroy 1".to_string()), "{events:?}");
		assert!(!events.iter().any(|event| event.starts_with("create")), "{events:?}");
		assert!(!events.contains(&"destroy 2".to_string()), "{events:?}");
		harness.stop().await;
	}

	#[tokio::test]
	async fn pending_home_hold_never_fires_across_owners() {
		let mut config = GamepadConfig::default();
		config.home_button.hold_ms = 40;
		let mut harness = Harness::new(config);
		let (old, mut old_rx) = mpsc::channel(10);
		harness.send(update(0, 1, BACK_FLAG as u16), &old).await;
		harness.settle(2).await;

		// Ownership is lost while Back is held and the Home deadline pending.
		harness.revoke().await;
		let (new, mut new_rx) = mpsc::channel(10);
		tokio::time::sleep(Duration::from_millis(120)).await;
		let events = harness.log.take();
		assert!(
			!events.iter().any(|event| event.contains(&format!("{SPECIAL_FLAG:#x}"))),
			"old Home shortcut fired: {events:?}"
		);
		assert!(drain(&mut old_rx).is_empty(), "no activation pulse");

		// The new owner starts from rest and its own hold still works.
		harness.send(update(0, 1, 0), &new).await;
		harness.settle(1).await;
		harness.send(update(0, 1, BACK_FLAG as u16), &new).await;
		tokio::time::sleep(Duration::from_millis(120)).await;
		let events = harness.log.take();
		assert!(
			events.iter().any(|event| event.contains(&format!("{SPECIAL_FLAG:#x}"))),
			"{events:?}"
		);
		assert!(
			drain(&mut new_rx)
				.iter()
				.any(|command| matches!(command, FeedbackCommand::Rumble(_)))
		);
		harness.stop().await;
	}
}

#[test]
fn parses_utf8_text_event() {
	let payload = [0x17, 0x00, 0x00, 0x00, b'h', b'e', b'y'];
	assert!(matches!(
		InputEvent::from_bytes(&payload),
		Ok(InputEvent::Utf8Text(text)) if text == "hey"
	));
}

#[test]
fn rejects_empty_utf8_text_event() {
	let payload = [0x17, 0x00, 0x00, 0x00];
	assert!(InputEvent::from_bytes(&payload).is_err());
}

const EVENT_TYPES: [u32; 17] = [
	0x03,
	0x04,
	0x05,
	0x07,
	0x08,
	0x09,
	0x0A,
	0x5500_0001,
	0x5500_0002,
	0x5500_0003,
	0x5500_0004,
	0x5500_0005,
	0x5500_0006,
	0x5500_0007,
	0x0C,
	0x0D,
	0x17,
];

/// Every subtype decoder bounds-checks before reading: all truncations of
/// zero-, one- and pattern-filled payloads yield a value or an error.
#[test]
fn every_subtype_truncation_is_bounded() {
	for event_type in EVENT_TYPES {
		for fill in [0x00, 0x01, 0xff, 0x7f] {
			for len in 0..64 {
				let mut payload = event_type.to_le_bytes().to_vec();
				payload.extend(std::iter::repeat_n(fill, len));
				let _ = InputEvent::from_bytes(&payload);
			}
		}
	}
	for len in 0..4 {
		assert!(InputEvent::from_bytes(&[0x03; 4][..len]).is_err());
	}
}

/// Non-finite motion and touch values are rejected before they reach the
/// native device or the touchpad conversion.
#[test]
fn rejects_non_finite_gamepad_values() {
	let finite = 0.5_f32.to_le_bytes();
	for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
		for field in 0..3 {
			let mut motion = 0x5500_0006_u32.to_le_bytes().to_vec();
			motion.extend([0, 1, 0, 0]); // index, acceleration, reserved
			for i in 0..3 {
				motion.extend(if i == field { bad.to_le_bytes() } else { finite });
			}
			assert!(InputEvent::from_bytes(&motion).is_err(), "motion {field} {bad}");

			let mut touch = 0x5500_0005_u32.to_le_bytes().to_vec();
			touch.extend([0, 1, 0, 0, 1, 0, 0, 0]); // index, event, reserved, pointer
			for i in 0..3 {
				touch.extend(if i == field { bad.to_le_bytes() } else { finite });
			}
			assert!(InputEvent::from_bytes(&touch).is_err(), "touch {field} {bad}");
		}
	}
	let mut motion = 0x5500_0006_u32.to_le_bytes().to_vec();
	motion.extend([0, 2, 0, 0]);
	motion.extend(finite.repeat(3));
	assert!(matches!(
		InputEvent::from_bytes(&motion),
		Ok(InputEvent::GamepadMotion(_))
	));
}
