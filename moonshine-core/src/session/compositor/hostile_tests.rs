//! Programs that try to end the server through its compositor. None may do more than end its own session.

use std::collections::HashMap;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use x11rb::connection::Connection as _;
use x11rb::protocol::res::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;

use super::handlers::limits::{MAX_NESTED, MAX_OPAQUE_RECTANGLES, MAX_SURFACES};
use super::xwayland_tests::{launch, shut_down, wait_until};
use crate::session::manager::SessionShutdownReason;

/// A Wayland client that sends whatever it is told to.
pub(super) struct Program {
	stream: UnixStream,
	next: u32,
	registry: u32,
	globals: HashMap<String, (u32, u32)>,
	unread: Vec<u8>,
	/// The number in the last event 0 of each object.
	pub(super) told: HashMap<u32, u32>,
	/// The descriptors that came with events.
	pub(super) given: Vec<OwnedFd>,
}

#[derive(Clone, Copy)]
pub(super) enum Arg<'a> {
	Int(i32),
	Uint(u32),
	Text(&'a str),
}
use Arg::{Int, Text, Uint};

const DISPLAY: u32 = 1;

pub(super) fn message(object: u32, opcode: u16, args: &[Arg<'_>]) -> Vec<u8> {
	let mut body = Vec::new();
	for arg in args {
		match arg {
			Int(value) => body.extend(value.to_ne_bytes()),
			Uint(value) => body.extend(value.to_ne_bytes()),
			Text(text) => {
				body.extend((text.len() as u32 + 1).to_ne_bytes());
				body.extend(text.as_bytes());
				body.resize(body.len() + 4 - text.len() % 4, 0);
			},
		}
	}
	let size = body.len() as u32 + 8;
	let mut message = object.to_ne_bytes().to_vec();
	message.extend((size << 16 | u32::from(opcode)).to_ne_bytes());
	message.extend(body);
	message
}

impl Program {
	pub(super) fn socket(launched: &super::LaunchedCompositor) -> UnixStream {
		let socket = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		UnixStream::connect(socket).unwrap()
	}

	pub(super) fn over(stream: UnixStream) -> Self {
		stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
		stream.set_write_timeout(Some(Duration::from_secs(20))).unwrap();
		let mut program = Self {
			stream,
			next: 2,
			registry: 2,
			globals: HashMap::new(),
			unread: Vec::new(),
			told: HashMap::new(),
			given: Vec::new(),
		};
		let registry = program.id();
		program.send(&message(DISPLAY, 1, &[Uint(registry)]));
		program.sync().unwrap();
		program
	}

	fn id(&mut self) -> u32 {
		self.next += 1;
		self.next - 1
	}

	/// False once the server has closed the connection.
	pub(super) fn send(&mut self, bytes: &[u8]) -> bool {
		self.stream.write_all(bytes).is_ok()
	}

	pub(super) fn bind(&mut self, global: &str) -> u32 {
		let (name, version) = self.globals[global];
		let id = self.id();
		self.send(&message(
			self.registry,
			0,
			&[Uint(name), Text(global), Uint(version), Uint(id)],
		));
		id
	}

	/// A request whose first argument is a new object.
	pub(super) fn create(&mut self, object: u32, opcode: u16, args: &[Arg<'_>]) -> u32 {
		let id = self.id();
		let mut all = vec![Uint(id)];
		all.extend(args);
		self.send(&message(object, opcode, &all));
		id
	}

	/// Wait until the server has done all of the above. `Err` is why it closed the connection.
	pub(super) fn sync(&mut self) -> Result<(), String> {
		let callback = self.id();
		self.send(&message(DISPLAY, 0, &[Uint(callback)]));
		let mut part = [0; 65536];
		loop {
			while self.unread.len() >= 8 {
				let word = |at: usize| u32::from_ne_bytes(self.unread[at..at + 4].try_into().unwrap());
				let (object, opcode, size) = (word(0), word(4) & 0xffff, (word(4) >> 16) as usize);
				if self.unread.len() < size {
					break;
				}
				let event: Vec<u8> = self.unread.drain(..size).skip(8).collect();
				let word = |at: usize| u32::from_ne_bytes(event[at..at + 4].try_into().unwrap());
				let text = |at: usize| String::from_utf8_lossy(&event[at + 4..at + 3 + word(at) as usize]).into_owned();
				match (object, opcode) {
					(DISPLAY, 0) => return Err(format!("object {} code {}: {}", word(0), word(4), text(8))),
					(object, 0) if object == self.registry => {
						self.globals.insert(text(4), (word(0), word(event.len() - 4)));
					},
					(object, _) if object == callback => return Ok(()),
					(object, 0) if event.len() >= 4 => {
						self.told.insert(object, word(0));
					},
					_ => {},
				}
			}
			match self.read(&mut part) {
				Ok(0) => return Err("closed".into()),
				Ok(read) => self.unread.extend(&part[..read]),
				Err(error) => return Err(error.to_string()),
			}
		}
	}

	fn read(&mut self, part: &mut [u8]) -> std::io::Result<usize> {
		use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
		let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(28))];
		let mut control = RecvAncillaryBuffer::new(&mut space);
		let read = recvmsg(
			&self.stream,
			&mut [std::io::IoSliceMut::new(part)],
			&mut control,
			RecvFlags::CMSG_CLOEXEC,
		)?;
		for message in control.drain() {
			if let RecvAncillaryMessage::ScmRights(fds) = message {
				self.given.extend(fds);
			}
		}
		Ok(read.bytes)
	}

	/// Send a descriptor with a request.
	pub(super) fn send_with(&mut self, bytes: &[u8], fd: std::os::fd::BorrowedFd<'_>) {
		use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
		let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
		let mut control = SendAncillaryBuffer::new(&mut space);
		let fds = [fd];
		assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
		let sent = sendmsg(
			&self.stream,
			&[std::io::IoSlice::new(bytes)],
			&mut control,
			SendFlags::empty(),
		);
		assert_eq!(sent.unwrap(), bytes.len());
	}

	/// A black `wl_shm` buffer without transparency.
	fn picture(&mut self, shm: u32, (width, height): (i32, i32)) -> u32 {
		use std::os::fd::AsFd;
		let file = tempfile::tempfile().unwrap();
		let size = width * height * 4;
		file.set_len(size as u64).unwrap();
		let pool = self.id();
		self.send_with(&message(shm, 0, &[Uint(pool), Int(size)]), file.as_fd());
		self.create(pool, 0, &[Int(0), Int(width), Int(height), Int(width * 4), Uint(1)])
	}
}

/// The globals that the attacks need, and what they do with them.
pub(super) struct Attack {
	pub(super) program: Program,
	compositor: u32,
	subcompositor: u32,
	shell: u32,
	positioner: u32,
}

impl Attack {
	pub(super) fn new(mut program: Program) -> Self {
		let compositor = program.bind("wl_compositor");
		let subcompositor = program.bind("wl_subcompositor");
		let shell = program.bind("xdg_wm_base");
		let positioner = program.create(shell, 1, &[]);
		program.send(&message(positioner, 1, &[Int(10), Int(10)]));
		program.send(&message(positioner, 2, &[Int(0), Int(0), Int(10), Int(10)]));
		program.sync().unwrap();
		Self {
			program,
			compositor,
			subcompositor,
			shell,
			positioner,
		}
	}

	fn surface(&mut self) -> u32 {
		self.program.create(self.compositor, 0, &[])
	}

	/// An `xdg_surface` without a role.
	fn shell_surface(&mut self) -> u32 {
		let surface = self.surface();
		self.program.create(self.shell, 2, &[Uint(surface)])
	}

	fn nest(&mut self, child: u32, parent: u32) {
		self.program.create(self.subcompositor, 1, &[Uint(child), Uint(parent)]);
	}

	fn popup(&mut self, shell_surface: u32, parent: u32) -> u32 {
		let positioner = self.positioner;
		self.program.create(shell_surface, 2, &[Uint(parent), Uint(positioner)])
	}

	fn commit(&mut self, surface: u32) {
		self.program.send(&message(surface, 6, &[]));
	}

	/// A window with a picture, which gets the keyboard and is under the pointer.
	pub(super) fn window(&mut self) {
		let shm = self.program.bind("wl_shm");
		let window = self.surface();
		let shell_surface = self.program.create(self.shell, 2, &[Uint(window)]);
		self.program.create(shell_surface, 1, &[]);
		self.commit(window);
		self.program.sync().unwrap();
		let serial = self.program.told[&shell_surface];
		self.program.send(&message(shell_surface, 4, &[Uint(serial)]));
		let picture = self.program.picture(shm, (512, 512));
		self.program.send(&message(window, 1, &[Uint(picture), Int(0), Int(0)]));
		self.commit(window);
		self.program.sync().unwrap();
	}

	/// `count` surfaces in each other, made from the outermost in or from the innermost out.
	fn nested_surfaces(&mut self, count: usize, inwards: bool) {
		let mut last = self.surface();
		let first = last;
		for _ in 1..count {
			let next = self.surface();
			if inwards {
				self.nest(next, last);
			} else {
				self.nest(last, next);
			}
			last = next;
		}
		self.commit(first);
		self.commit(last);
	}

	fn surfaces(&mut self, count: usize) {
		for _ in 0..count {
			self.surface();
		}
	}

	/// A surface with an opaque region of `count` rectangles.
	fn outline(&mut self, count: usize) {
		let surface = self.surface();
		let region = self.program.create(self.compositor, 1, &[]);
		for at in 0..count as i32 {
			self.program
				.send(&message(region, 1, &[Int(2 * at), Int(0), Int(1), Int(1)]));
		}
		self.program.send(&message(surface, 4, &[Uint(region)]));
		self.commit(surface);
	}

	fn nested_popups(&mut self, count: usize) {
		let mut last = self.shell_surface();
		self.program.create(last, 1, &[]);
		for _ in 0..count {
			let next = self.shell_surface();
			self.popup(next, last);
			last = next;
		}
	}

	/// Each is a popup before the surface that it is on becomes one.
	fn popups_inside_out(&mut self, count: usize) {
		let mut last = self.shell_surface();
		for _ in 0..count {
			let next = self.shell_surface();
			self.popup(last, next);
			last = next;
		}
	}

	/// Each popup is opened on the one before, which then moves to the window: none is ever nested deep. Without `close`
	/// the surface becomes a second popup there and stays the first.
	fn popups_that_move(&mut self, count: usize, close: bool) {
		let window = self.shell_surface();
		self.program.create(window, 1, &[]);
		let mut last = window;
		let mut popup = None;
		for at in 0..count {
			if let Some(popup) = popup.filter(|_| at >= MAX_NESTED) {
				if close {
					self.program.send(&message(popup, 0, &[]));
				}
				self.popup(last, window);
			}
			let next = self.shell_surface();
			popup = Some(self.popup(next, last));
			last = next;
		}
	}

	/// The lower one goes first, which the protocol does not allow, but no other popup is opened in between.
	fn popups_closed_from_below(&mut self) {
		let window = self.shell_surface();
		self.program.create(window, 1, &[]);
		for _ in 0..3 {
			let (one, other) = (self.shell_surface(), self.shell_surface());
			let (lower, upper) = (self.popup(one, window), self.popup(other, one));
			self.program.send(&message(lower, 0, &[]));
			self.program.send(&message(upper, 0, &[]));
		}
	}

	fn popup_on_itself(&mut self) {
		let popup = self.shell_surface();
		self.popup(popup, popup);
	}

	/// The first is on the second before that is a popup.
	fn popups_on_each_other(&mut self) {
		let (one, other) = (self.shell_surface(), self.shell_surface());
		self.popup(one, other);
		self.popup(other, one);
	}
}

/// What each attack does, and what its program is told when it is disconnected. `None`: it may stay.
type Case = (&'static str, Option<&'static str>, fn(&mut Attack));

const NESTED: Option<&str> = Some("More than 64 surfaces in each other");
const ON_EACH_OTHER: Option<&str> = Some("More than 64 popups on each other, or one on itself");

const CASES: [Case; 16] = [
	("surfaces in each other", None, |it| {
		it.nested_surfaces(MAX_NESTED, true)
	}),
	("surfaces in each other, inside out", None, |it| {
		it.nested_surfaces(MAX_NESTED, false)
	}),
	("popups on each other", None, |it| it.nested_popups(MAX_NESTED)),
	("one surface too many in each other", NESTED, |it| {
		it.nested_surfaces(MAX_NESTED + 1, true)
	}),
	("one surface too many in each other, inside out", NESTED, |it| {
		it.nested_surfaces(MAX_NESTED + 1, false)
	}),
	("one popup too many on each other", ON_EACH_OTHER, |it| {
		it.nested_popups(MAX_NESTED + 1)
	}),
	("a popup on itself", ON_EACH_OTHER, Attack::popup_on_itself),
	("popups in a circle", ON_EACH_OTHER, Attack::popups_on_each_other),
	("many popups on each other, inside out", None, |it| {
		it.popups_inside_out(1000)
	}),
	("popups that move", None, |it| it.popups_that_move(3000, true)),
	(
		"popups that are two at once",
		Some("The surface is an open popup already"),
		|it| it.popups_that_move(MAX_NESTED + 1, false),
	),
	("popups closed from below", None, Attack::popups_closed_from_below),
	("an outline in pieces", None, |it| it.outline(2 * MAX_OPAQUE_RECTANGLES)),
	("many surfaces", None, |it| it.surfaces(MAX_SURFACES * 3 / 4)),
	("many surfaces, after the others are gone", None, |it| {
		it.surfaces(MAX_SURFACES * 3 / 4)
	}),
	("too many surfaces", Some("More than 8192 surfaces"), |it| {
		it.surfaces(MAX_SURFACES + 1)
	}),
];

/// Each attack with a connection of its own. Another program is served all the time.
fn attack_with(mut connect: impl FnMut() -> UnixStream) {
	let mut bystander = Program::over(connect());
	for (name, told, attack) in CASES {
		let mut attacker = Attack::new(Program::over(connect()));
		attack(&mut attacker);
		let answer = attacker.program.sync();
		match told {
			None => assert_eq!(answer, Ok(()), "{name}"),
			Some(told) => {
				let error = answer.expect_err(name);
				assert!(error.ends_with(told), "{name}: {error}");
			},
		}
		drop(attacker);
		bystander
			.sync()
			.unwrap_or_else(|error| panic!("{name}: another program is not served: {error}"));
	}
}

/// Smithay with the compositor's limits, but without a GPU.
mod without_gpu {
	use super::super::handlers::limits;
	use super::*;
	use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
	use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
	use smithay::reexports::wayland_server::{Client, Display, backend::ClientData};
	use smithay::utils::Serial;
	use smithay::wayland::compositor::{
		CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes, with_states,
	};
	use smithay::wayland::shell::xdg::{
		PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
	};
	use std::sync::Arc;

	struct Server {
		compositor: CompositorState,
		shell: XdgShellState,
		popups: smithay::desktop::PopupManager,
		surfaces: limits::Surfaces,
	}

	#[derive(Default)]
	struct Peer(CompositorClientState);
	impl ClientData for Peer {}

	impl CompositorHandler for Server {
		fn compositor_state(&mut self) -> &mut CompositorState {
			&mut self.compositor
		}
		fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
			&client.get_data::<Peer>().unwrap().0
		}
		fn new_surface(&mut self, surface: &WlSurface) {
			self.surfaces.admit(surface);
			limits::bound_opaque_region::<Self>(surface);
		}
		fn new_subsurface(&mut self, surface: &WlSurface, _: &WlSurface) {
			limits::admit_subsurface(surface);
		}
		fn commit(&mut self, surface: &WlSurface) {
			let opaque = with_states(surface, |states| {
				let mut attributes = states.cached_state.get::<SurfaceAttributes>();
				attributes
					.current()
					.opaque_region
					.as_ref()
					.map(|region| region.rects.len())
			});
			assert!(opaque.is_none_or(|pieces| pieces <= MAX_OPAQUE_RECTANGLES));
			// What the compositor does with every tree, by recursion.
			smithay::backend::renderer::utils::on_commit_buffer_handler::<Self>(surface);
			self.popups.commit(surface);
		}
		fn destroyed(&mut self, _: &WlSurface) {
			self.surfaces.destroyed();
			self.popups.cleanup();
		}
	}

	impl XdgShellHandler for Server {
		fn xdg_shell_state(&mut self) -> &mut XdgShellState {
			&mut self.shell
		}
		fn new_toplevel(&mut self, _: ToplevelSurface) {}
		fn new_popup(&mut self, surface: PopupSurface, _: PositionerState) {
			if limits::admit_popup(&mut self.popups, &surface) {
				let _ = self.popups.track_popup(smithay::desktop::PopupKind::Xdg(surface));
			}
		}
		fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}
		fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
	}

	smithay::delegate_dispatch2!(Server);

	#[test]
	fn a_program_that_goes_too_far_is_disconnected_and_the_others_are_served() {
		let mut display = Display::<Server>::new().unwrap();
		let mut handle = display.handle();
		let (stop, stopped) = std::sync::mpsc::channel::<()>();
		let mut server = Server {
			compositor: CompositorState::new_v6::<Server>(&handle),
			shell: XdgShellState::new::<Server>(&handle),
			popups: Default::default(),
			surfaces: Default::default(),
		};
		// The default stack of a thread: the limits have to be enough.
		let thread = std::thread::spawn(move || {
			while let Err(std::sync::mpsc::TryRecvError::Empty) = stopped.try_recv() {
				display.dispatch_clients(&mut server).unwrap();
				display.flush_clients().unwrap();
				std::thread::sleep(Duration::from_micros(200));
			}
		});
		attack_with(move || {
			let (theirs, ours) = UnixStream::pair().unwrap();
			handle.insert_client(ours, Arc::new(Peer::default())).unwrap();
			theirs
		});
		drop(stop);
		thread.join().unwrap();
	}
}

#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_wayland_program_cannot_end_the_compositor() {
	let (stop, _handles, launched) = launch();
	attack_with(|| Program::socket(&launched));
	let mut it = Attack::new(Program::over(Program::socket(&launched)));
	let window = it.shell_surface();
	// Toolkits hide a window by closing it, and show it by making the same surface one again.
	for _ in 0..3 {
		let shown = it.program.create(window, 1, &[]);
		it.program.send(&message(shown, 0, &[]));
	}
	it.program.create(window, 1, &[]);
	it.program.sync().unwrap();
	it.program.create(window, 1, &[]);
	let error = it.program.sync().unwrap_err();
	assert!(error.ends_with("The surface is a window already"), "{error}");
	assert!(!stop.is_shutdown_triggered(), "{:?}", stop.shutdown_reason());
	shut_down(stop);
}

/// The server's connections to its X server, for the window manager and for Steam's focus.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_lost_x_connection_ends_the_session_alone() {
	for connection in 0..2 {
		let (stop, _handles, launched) = launch();
		let (conn, _) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let own = conn.setup().resource_id_base;
		let clients = conn.res_query_clients().unwrap().reply().unwrap().clients;
		let servers: Vec<u32> = clients
			.iter()
			.map(|client| client.resource_base)
			.filter(|base| ![0, own].contains(base))
			.collect();
		assert_eq!(servers.len(), 2, "{servers:x?}");
		// Any resource names its client; which ones there are is Xlib's and Smithay's matter.
		for resource in 0..64 {
			let _ = conn.kill_client(servers[connection] + resource).unwrap().check();
		}
		assert!(
			wait_until(|| stop.is_shutdown_triggered()),
			"connection {connection}: the session goes on without its X server"
		);
		assert_eq!(stop.shutdown_reason(), Some(SessionShutdownReason::CompositorStopped));
		drop(conn);
		shut_down(stop);
	}
}

/// One session follows another in the same process, and two overlap while one is replaced.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn compositors_work_at_once_and_after_each_other() {
	for _ in 0..2 {
		let both = std::thread::scope(|scope| {
			let both = [(); 2].map(|()| scope.spawn(launch));
			both.map(|one| one.join().unwrap())
		});
		// One after the other: NVIDIA's driver may not end two at the same moment.
		for (stop, _handles, launched) in both {
			let mut it = Attack::new(Program::over(Program::socket(&launched)));
			it.window();
			assert!(!stop.is_shutdown_triggered(), "{:?}", stop.shutdown_reason());
			shut_down(stop);
		}
	}
}

/// Steam or Wine can open many windows at once. XWayland answered the window manager only slowly then, and with 60 the
/// session stood still for more than five seconds. They need a color: XWayland sends nothing for one without a picture.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn many_x11_windows_at_once_do_not_hold_up_the_session() {
	use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
	const WINDOWS: u32 = 200;
	let (stop, _handles, launched) = launch();
	let (conn, screen) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen].root;
	let mut other = Program::over(Program::socket(&launched));
	let started = std::time::Instant::now();
	for _ in 0..WINDOWS {
		let window = conn.generate_id().unwrap();
		conn.create_window(
			0,
			window,
			root,
			0,
			0,
			50,
			50,
			0,
			WindowClass::INPUT_OUTPUT,
			0,
			&CreateWindowAux::new().background_pixel(0x00ff_00ff),
		)
		.unwrap();
		conn.map_window(window).unwrap();
	}
	conn.sync().unwrap();
	// All of them are mapped once the window manager says so.
	let listed = || {
		let atom = conn
			.intern_atom(false, b"_NET_CLIENT_LIST")
			.unwrap()
			.reply()
			.unwrap()
			.atom;
		let property = conn.get_property(false, root, atom, 33u32, 0, 4096).unwrap();
		property.reply().unwrap().value_len
	};
	assert!(wait_until(|| listed() == WINDOWS), "after {:?}", started.elapsed());
	other.sync().unwrap();
	assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
	assert!(!stop.is_shutdown_triggered());
	shut_down(stop);
}

/// XWayland can crash, too.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn an_x_server_that_ends_takes_the_session_alone_with_it() {
	let (stop, _handles, _launched) = launch();
	let name = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
	let servers: Vec<i32> = std::fs::read_dir("/proc/self/task")
		.unwrap()
		.filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("children")).ok())
		.flat_map(|children| children.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
		.filter(|pid| name(pid).trim() == "Xwayland")
		.map(|pid| pid.parse().unwrap())
		.collect();
	assert_eq!(servers.len(), 1);
	// SAFETY: signals a child of this process that the compositor has not reaped.
	unsafe { libc::kill(servers[0], libc::SIGKILL) };
	assert!(wait_until(|| stop.is_shutdown_triggered()));
	assert_eq!(stop.shutdown_reason(), Some(SessionShutdownReason::CompositorStopped));
	shut_down(stop);
}

/// A pointer image has any size its program names, and the client that draws the pointer gets a copy.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_vast_pointer_is_not_copied() {
	use crate::session::capture::cursor::CursorShape;
	use crate::session::capture::input::CaptureInputEvent;

	let (stop, handles, launched) = launch();
	let cursor = handles.cursor.as_ref().unwrap();
	cursor
		.separate
		.send(Some(crate::session::capture::cursor::SeparationId::new()))
		.unwrap();
	let mut it = Attack::new(Program::over(Program::socket(&launched)));
	let shm = it.program.bind("wl_shm");
	let viewporter = it.program.bind("wp_viewporter");
	let seat = it.program.bind("wl_seat");
	let pointer = it.program.create(seat, 0, &[]);

	it.window();
	assert!(wait_until(|| {
		for (dx, dy) in [(1, 1), (-1, -1)] {
			handles
				.input
				.send(CaptureInputEvent::MouseMoveRelative { dx, dy })
				.unwrap();
		}
		it.program.sync().unwrap();
		it.program.told.contains_key(&pointer)
	}));
	let entered = it.program.told[&pointer];

	let image = it.surface();
	it.program
		.send(&message(pointer, 0, &[Uint(entered), Uint(image), Int(0), Int(0)]));
	let view = it.program.create(viewporter, 1, &[Uint(image)]);
	let mut show = |from: (i32, i32), to: (i32, i32)| {
		let picture = it.program.picture(shm, from);
		it.program.send(&message(view, 2, &[Int(to.0), Int(to.1)]));
		it.program.send(&message(image, 1, &[Uint(picture), Int(0), Int(0)]));
		it.program
			.send(&message(image, 2, &[Int(0), Int(0), Int(from.0), Int(from.1)]));
		it.commit(image);
		it.program.sync().unwrap();
	};
	// The shape of a visible pointer.
	let shape = || {
		let view = cursor.view.borrow();
		view.as_ref().filter(|view| view.visible).map(|view| view.shape.clone())
	};
	const PIXELS: i32 = 2048 * 2048;
	for (from, to) in [
		// 160 GB if it were copied.
		((16, 16), (200_000, 200_000)),
		// Few pixels, but each of the one is made of a row or column of the other.
		((1, PIXELS), (PIXELS, 1)),
		((2048, 2048), (PIXELS, 1)),
		((1, PIXELS), (64, 64)),
	] {
		show((16, 16), (32, 32));
		assert!(wait_until(|| matches!(shape(), Some(CursorShape::Image(_)))));
		show(from, to);
		assert!(
			wait_until(|| matches!(shape(), Some(CursorShape::Default(_)))),
			"{from:?} shown at {to:?}"
		);
	}
	it.program.sync().unwrap();
	assert!(!stop.is_shutdown_triggered());
	shut_down(stop);
}
