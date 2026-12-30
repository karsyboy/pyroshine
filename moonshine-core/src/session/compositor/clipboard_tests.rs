//! Copies between X11 and Wayland programs, through XWayland.

use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
	ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
	WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::hostile_tests::{Arg, Attack, Program, message};
use super::xwayland_tests::{launch, shut_down, wait_until};

const ATOM: u32 = 4;
const TEXT: &str = "text/plain;charset=utf-8";

/// What an X11 program says when it is asked for its copy.
#[derive(Clone, Copy)]
enum Answer<'a> {
	Data(&'a [u8]),
	Refuse,
	Nothing,
}

/// An X11 program that copies and pastes text.
struct X11Program {
	conn: RustConnection,
	window: u32,
	clipboard: u32,
	targets: u32,
	text: u32,
	incr: u32,
	property: u32,
}

impl X11Program {
	fn new(launched: &super::LaunchedCompositor) -> Self {
		let (conn, screen) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let window = conn.generate_id().unwrap();
		let root = conn.setup().roots[screen].root;
		let events = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
		let class = WindowClass::INPUT_OUTPUT;
		conn.create_window(0, window, root, 0, 0, 9, 9, 0, class, 0, &events)
			.unwrap();
		let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
		Self {
			window,
			clipboard: atom("CLIPBOARD"),
			targets: atom("TARGETS"),
			text: atom("UTF8_STRING"),
			incr: atom("INCR"),
			property: atom("PASTED"),
			conn,
		}
	}

	fn copy(&self) {
		self.conn
			.set_selection_owner(self.window, self.clipboard, 0u32)
			.unwrap();
		self.conn.flush().unwrap();
	}

	/// Say what there is, and `answer` whoever asks for it.
	fn serve(&self, answer: Answer<'_>) {
		while let Some(event) = self.conn.poll_for_event().unwrap() {
			let Event::SelectionRequest(asked) = event else {
				continue;
			};
			let given = if asked.target == self.targets {
				let offered = [self.targets, self.text];
				self.conn
					.change_property32(PropMode::REPLACE, asked.requestor, asked.property, ATOM, &offered)
					.unwrap();
				asked.property
			} else {
				match answer {
					Answer::Data(data) => {
						self.conn
							.change_property8(PropMode::REPLACE, asked.requestor, asked.property, asked.target, data)
							.unwrap();
						asked.property
					},
					Answer::Refuse => x11rb::NONE,
					Answer::Nothing => continue,
				}
			};
			let told = SelectionNotifyEvent {
				response_type: SELECTION_NOTIFY_EVENT,
				sequence: 0,
				time: asked.time,
				requestor: asked.requestor,
				selection: asked.selection,
				target: asked.target,
				property: given,
			};
			self.conn
				.send_event(false, asked.requestor, EventMask::NO_EVENT, told)
				.unwrap();
			self.conn.flush().unwrap();
		}
	}

	/// What the property holds, which goes with it.
	fn take(&self) -> (u32, Vec<u8>) {
		let all = self
			.conn
			.get_property(true, self.window, self.property, 0u32, 0, u32::MAX / 4);
		let property = all.unwrap().reply().unwrap();
		(property.type_, property.value)
	}

	/// The text that another program copied; large ones come in parts. `meanwhile` lets that program answer.
	fn paste(&self, mut meanwhile: impl FnMut()) -> Vec<u8> {
		self.conn
			.convert_selection(self.window, self.clipboard, self.text, self.property, 0u32)
			.unwrap();
		self.conn.flush().unwrap();
		let mut parts = None;
		let deadline = Instant::now() + Duration::from_secs(20);
		loop {
			assert!(Instant::now() < deadline, "the paste ends, {parts:?}");
			meanwhile();
			match self.conn.poll_for_event().unwrap() {
				Some(Event::SelectionNotify(answer)) => {
					assert_eq!(answer.property, self.property, "refused");
					let (kind, data) = self.take();
					if kind != self.incr {
						return data;
					}
					parts = Some(Vec::new());
				},
				Some(Event::PropertyNotify(change))
					if change.atom == self.property && change.state == Property::NEW_VALUE =>
				{
					if let Some(all) = &mut parts {
						let (_, part) = self.take();
						if part.is_empty() {
							return std::mem::take(all);
						}
						all.extend(part);
					}
				},
				Some(_) => {},
				None => std::thread::sleep(Duration::from_millis(1)),
			}
		}
	}
}

/// A Wayland program that has the keyboard, and so the clipboard.
struct WaylandProgram {
	it: Attack,
	devices: u32,
	device: u32,
}

impl WaylandProgram {
	fn new(launched: &super::LaunchedCompositor) -> Self {
		let mut it = Attack::new(Program::over(Program::socket(launched)));
		let seat = it.program.bind("wl_seat");
		let devices = it.program.bind("wl_data_device_manager");
		let device = it.program.create(devices, 1, &[Arg::Uint(seat)]);
		it.window();
		Self { it, devices, device }
	}

	fn copy(&mut self) {
		let program = &mut self.it.program;
		let source = program.create(self.devices, 0, &[]);
		program.send(&message(source, 0, &[Arg::Text(TEXT)]));
		program.send(&message(self.device, 1, &[Arg::Uint(source), Arg::Uint(0)]));
		program.sync().unwrap();
	}

	/// Write `data` to whoever pastes.
	fn serve(&mut self, data: &[u8]) {
		self.it.program.sync().unwrap();
		for to in self.it.program.given.drain(..) {
			let data = data.to_vec();
			std::thread::spawn(move || std::fs::File::from(to).write_all(&data));
		}
	}

	/// What the X11 program offers, once it is there.
	fn offer(&mut self, x11: &X11Program) -> u32 {
		self.it.program.told.remove(&self.device);
		x11.copy();
		assert!(wait_until(|| {
			x11.serve(Answer::Nothing);
			self.it.program.sync().unwrap();
			self.it.program.told.contains_key(&self.device)
		}));
		self.it.program.told[&self.device]
	}

	fn ask(&mut self, offer: u32) -> std::io::PipeReader {
		let (reader, writer) = std::io::pipe().unwrap();
		let request = message(offer, 1, &[Arg::Text(TEXT)]);
		self.it.program.send_with(&request, writer.as_fd());
		reader
	}

	fn paste(&mut self, offer: u32, x11: &X11Program, answer: Answer<'_>) -> Vec<u8> {
		let mut reader = self.ask(offer);
		let pasted = std::thread::spawn(move || {
			let mut all = Vec::new();
			reader.read_to_end(&mut all).unwrap();
			all
		});
		assert!(wait_until(|| {
			x11.serve(answer);
			pasted.is_finished()
		}));
		pasted.join().unwrap()
	}
}

/// Short copies, and those that go in parts, in both directions, one after another as in use.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn copies_reach_the_other_kind_of_program_whole() {
	let (stop, _handles, launched) = launch();
	let x11 = X11Program::new(&launched);
	let mut wayland = WaylandProgram::new(&launched);
	for (round, size) in [5, 64 * 1024, 1_000_000, 7].into_iter().enumerate() {
		let data: Vec<u8> = (0..size).map(|at| b'a' + ((at + round) % 23) as u8).collect();
		let offer = wayland.offer(&x11);
		for _ in 0..2 {
			assert!(
				wayland.paste(offer, &x11, Answer::Data(&data)) == data,
				"{size} from X11"
			);
		}
		wayland.copy();
		for _ in 0..2 {
			assert!(x11.paste(|| wayland.serve(&data)) == data, "{size} to X11");
		}
	}
	// A program that says no has answered, however often it does.
	let offer = wayland.offer(&x11);
	for _ in 0..50 {
		assert_eq!(wayland.paste(offer, &x11, Answer::Refuse), b"");
	}
	assert_eq!(wayland.paste(offer, &x11, Answer::Data(b"yes")), b"yes");
	assert!(!stop.is_shutdown_triggered());
	shut_down(stop);
}

/// An X11 program copies something and never hands it over, and a Wayland program asks for it again and again. Each
/// time the server keeps a descriptor.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn pastes_that_nobody_answers_do_not_use_up_the_descriptors() {
	let (stop, _handles, launched) = launch();
	let x11 = X11Program::new(&launched);
	let mut wayland = WaylandProgram::new(&launched);
	let offer = wayland.offer(&x11);
	let open = || std::fs::read_dir("/proc/self/fd").unwrap().count();
	let before = open();
	for _ in 0..500 {
		drop(wayland.ask(offer));
	}
	wayland.it.program.sync().unwrap();
	let kept = open().saturating_sub(before);
	assert!(kept <= 40, "{kept} descriptors for pastes that nobody answers");
	// Once it answers, pasting works again.
	assert!(wait_until(|| {
		x11.serve(Answer::Data(b"late"));
		wayland.paste(offer, &x11, Answer::Data(b"late")) == b"late"
	}));
	shut_down(stop);
}
