//! The selection's window: a plain Wayland client of the session's own compositor, on a thread.
//!
//! The compositor does with it what it does with any fullscreen window without HDR. It gives it no
//! priority: once the application has a window, that is in front, and this one goes
//! (`WindowMetadata::gives_way`).

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
	wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
	wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::icons::Icons;
use super::picture;
use super::screen::{Screen, View};
use super::text::Text;
use super::{Action, Answer, ProfileSelection};

/// How the compositor knows the window, together with its process.
pub(crate) const APP_ID: &str = "io.github.karsyboy.Pyroshine.Profiles";

/// More than any stream has on one side.
const LONGEST: u32 = 16_384;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Show `selection` in the compositor that listens at `socket`, until the application has a window
/// or the compositor ends. If the window fails, the player leaves the selection.
pub(crate) fn open(selection: Arc<ProfileSelection>, socket: PathBuf) -> std::io::Result<()> {
	let show = move || {
		let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| show(selection.clone(), &socket)));
		selection.window_closed();
		match shown {
			Ok(Ok(())) => return,
			Ok(Err(error)) => tracing::warn!(%error, "The selection of a profile ended"),
			Err(_) => tracing::error!("The selection of a profile failed"),
		}
		// Without it nobody can choose. After the compositor ended this changes nothing.
		selection.reply(Answer::Leave);
	};
	std::thread::Builder::new().name("profile-choice".into()).spawn(show)?;
	Ok(())
}

struct Shown {
	surface: wl_surface::WlSurface,
	viewport: wp_viewport::WpViewport,
	screen: Screen,
	/// The window's size as the compositor gives it, and the output's in pixels. They differ if the
	/// application has an output scale.
	size: (u32, u32),
	pixels: (u32, u32),
	configured: bool,
	/// Where the pointer is, in pixels.
	pointer: (f32, f32),
	/// The first finger, and where it is. Others do nothing.
	finger: Option<(i32, (f32, f32))>,
	/// Something else is in front, or the window is to close.
	covered: bool,
	answers: Vec<Answer>,
	pictures: Vec<Picture>,
}

/// A buffer that the compositor may still be reading.
struct Picture {
	file: File,
	buffer: wl_buffer::WlBuffer,
	size: (u32, u32),
	busy: bool,
}

fn show(selection: Arc<ProfileSelection>, socket: &std::path::Path) -> Result<(), Failure> {
	let connection = Connection::from_socket(UnixStream::connect(socket)?)?;
	let (globals, mut queue) = registry_queue_init::<Shown>(&connection)?;
	let handle = queue.handle();
	let compositor: wl_compositor::WlCompositor = globals.bind(&handle, 4..=6, ())?;
	let shm: wl_shm::WlShm = globals.bind(&handle, 1..=1, ())?;
	let shell: xdg_wm_base::XdgWmBase = globals.bind(&handle, 1..=6, ())?;
	let viewporter: wp_viewporter::WpViewporter = globals.bind(&handle, 1..=1, ())?;
	let _seat: wl_seat::WlSeat = globals.bind(&handle, 1..=5, ())?;
	let _output: wl_output::WlOutput = globals.bind(&handle, 1..=4, ())?;

	let surface = compositor.create_surface(&handle, ());
	let viewport = viewporter.get_viewport(&surface, &handle, ());
	let window = shell.get_xdg_surface(&surface, &handle, ());
	let toplevel = window.get_toplevel(&handle, ());
	toplevel.set_app_id(APP_ID.into());
	toplevel.set_fullscreen(None);
	surface.commit();

	let names = selection.choices.iter().map(|choice| choice.name.as_str());
	let mut text = Text::new(names.chain([selection.title.as_str()]));
	let mut icons = Icons::read(&selection.choices, &selection.icons);
	let mut shown = Shown {
		surface,
		viewport,
		screen: Screen::new(selection.clone(), Instant::now()),
		size: (0, 0),
		pixels: (0, 0),
		configured: false,
		pointer: (0.0, 0.0),
		finger: None,
		covered: false,
		answers: Vec::new(),
		pictures: Vec::new(),
	};
	loop {
		queue.dispatch_pending(&mut shown)?;
		let now = Instant::now();
		for message in selection.messages() {
			shown.answers.extend(shown.screen.hear(message, now));
		}
		shown.answers.extend(shown.screen.tick(now));
		for answer in shown.answers.drain(..) {
			selection.reply(answer);
			if answer == Answer::Nobody {
				// Once is enough. The session ends now.
				return Ok(());
			}
		}
		if shown.covered && shown.screen.view == View::Starting {
			tracing::debug!("The application has a window; the selection of a profile closes");
			return Ok(());
		}
		shown.draw(&shm, &handle, &mut text, &mut icons)?;
		if !wait(&connection, &queue, &selection, shown.screen.next_tick(now))? {
			return Ok(());
		}
	}
}

/// Until the compositor or the session says something, or `time` passed. False once the compositor is
/// gone.
fn wait(
	connection: &Connection,
	queue: &wayland_client::EventQueue<Shown>,
	selection: &ProfileSelection,
	time: Option<std::time::Duration>,
) -> Result<bool, Failure> {
	if connection.flush().is_err() {
		return Ok(false);
	}
	// `None`: there are events already.
	let Some(read) = queue.prepare_read() else {
		return Ok(true);
	};
	let (server, wake) = (read.connection_fd(), selection.wake());
	let mut files = [PollFd::new(&server, PollFlags::IN), PollFd::new(&wake, PollFlags::IN)];
	let time = time.map(|time| rustix::event::Timespec {
		tv_sec: time.as_secs() as i64,
		tv_nsec: time.subsec_nanos().into(),
	});
	match poll(&mut files, time.as_ref()) {
		Ok(_) | Err(rustix::io::Errno::INTR) => {},
		Err(error) => return Err(error.into()),
	}
	if !files[0].revents().is_empty() {
		match read.read() {
			Err(WaylandError::Io(error)) if error.kind() != std::io::ErrorKind::WouldBlock => return Ok(false),
			Err(WaylandError::Io(_)) | Ok(_) => {},
			Err(error) => return Err(error.into()),
		}
	}
	Ok(true)
}

impl Shown {
	fn draw(
		&mut self,
		shm: &wl_shm::WlShm,
		handle: &QueueHandle<Self>,
		text: &mut Text,
		icons: &mut Icons,
	) -> std::io::Result<()> {
		if !self.configured || self.size.0 == 0 || self.size.1 == 0 {
			return Ok(());
		}
		let limited = |(width, height): (u32, u32)| (width.min(LONGEST), height.min(LONGEST));
		// The output's own pixels, so that nothing is scaled.
		let pixels = limited(if self.pixels.0 == 0 || self.pixels.1 == 0 {
			self.size
		} else {
			self.pixels
		});
		let layout = &self.screen.layout;
		if (layout.width, layout.height) != (pixels.0 as f32, pixels.1 as f32) {
			self.screen.resize(pixels.0, pixels.1);
		}
		if !self.screen.changed {
			return Ok(());
		}
		self.pictures.retain(|picture| picture.busy || picture.size == pixels);
		let free = self.pictures.iter().position(|picture| !picture.busy);
		let index = match free {
			Some(index) => index,
			// The next one that comes back.
			None if self.pictures.iter().filter(|picture| picture.size == pixels).count() >= 2 => return Ok(()),
			None => {
				self.pictures.push(Picture::new(shm, handle, pixels)?);
				self.pictures.len() - 1
			},
		};
		let picture = &mut self.pictures[index];
		picture
			.file
			.write_all_at(&picture::draw(&self.screen, text, icons).pixels, 0)?;
		picture.busy = true;
		self.screen.changed = false;
		self.surface.attach(Some(&picture.buffer), 0, 0);
		self.viewport.set_destination(self.size.0 as i32, self.size.1 as i32);
		self.surface.damage_buffer(0, 0, pixels.0 as i32, pixels.1 as i32);
		self.surface.commit();
		Ok(())
	}

	/// The pixel at a place in the window.
	fn pixel(&self, x: f64, y: f64) -> (f32, f32) {
		let scale = |at: f64, pixels: f32, size: u32| at as f32 * pixels / size.max(1) as f32;
		let layout = &self.screen.layout;
		(
			scale(x, layout.width, self.size.0),
			scale(y, layout.height, self.size.1),
		)
	}

	fn act(&mut self, action: Action) {
		self.answers.extend(self.screen.act(action, Instant::now()));
	}
}

impl Picture {
	fn new(shm: &wl_shm::WlShm, handle: &QueueHandle<Shown>, (width, height): (u32, u32)) -> std::io::Result<Self> {
		let file: File = rustix::fs::memfd_create("profile-choice", rustix::fs::MemfdFlags::CLOEXEC)?.into();
		let bytes = u64::from(width) * u64::from(height) * 4;
		file.set_len(bytes)?;
		let length = i32::try_from(bytes).map_err(std::io::Error::other)?;
		let pool = shm.create_pool(file.as_fd(), length, handle, ());
		let (width, height) = (width as i32, height as i32);
		let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, handle, ());
		pool.destroy();
		Ok(Self {
			file,
			buffer,
			size: (width as u32, height as u32),
			busy: false,
		})
	}
}

impl Drop for Picture {
	fn drop(&mut self) {
		self.buffer.destroy();
	}
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Shown {
	fn event(
		_: &mut Self,
		_: &wl_registry::WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

delegate_noop!(Shown: ignore wl_compositor::WlCompositor);
delegate_noop!(Shown: ignore wl_shm::WlShm);
delegate_noop!(Shown: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Shown: ignore wl_surface::WlSurface);
delegate_noop!(Shown: ignore wp_viewport::WpViewport);
delegate_noop!(Shown: ignore wp_viewporter::WpViewporter);

impl Dispatch<wl_buffer::WlBuffer, ()> for Shown {
	fn event(
		shown: &mut Self,
		buffer: &wl_buffer::WlBuffer,
		event: wl_buffer::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_buffer::Event::Release = event
			&& let Some(picture) = shown.pictures.iter_mut().find(|picture| picture.buffer == *buffer)
		{
			picture.busy = false;
		}
	}
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Shown {
	fn event(
		_: &mut Self,
		shell: &xdg_wm_base::XdgWmBase,
		event: xdg_wm_base::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_wm_base::Event::Ping { serial } = event {
			shell.pong(serial);
		}
	}
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Shown {
	fn event(
		shown: &mut Self,
		window: &xdg_surface::XdgSurface,
		event: xdg_surface::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_surface::Event::Configure { serial } = event {
			window.ack_configure(serial);
			// The picture may be the same, but it goes with this size now.
			shown.configured = true;
			shown.screen.changed = true;
		}
	}
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Shown {
	fn event(
		shown: &mut Self,
		_: &xdg_toplevel::XdgToplevel,
		event: xdg_toplevel::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_toplevel::Event::Configure { width, height, .. } = event
			&& width > 0
			&& height > 0
		{
			shown.size = (width as u32, height as u32);
		}
	}
}

impl Dispatch<wl_output::WlOutput, ()> for Shown {
	fn event(
		shown: &mut Self,
		_: &wl_output::WlOutput,
		event: wl_output::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_output::Event::Mode {
			flags: WEnum::Value(flags),
			width,
			height,
			..
		} = event
			&& flags.contains(wl_output::Mode::Current)
			&& width > 0
			&& height > 0
		{
			shown.pixels = (width as u32, height as u32);
		}
	}
}

impl Dispatch<wl_seat::WlSeat, ()> for Shown {
	fn event(
		_: &mut Self,
		seat: &wl_seat::WlSeat,
		event: wl_seat::Event,
		(): &(),
		_: &Connection,
		handle: &QueueHandle<Self>,
	) {
		if let wl_seat::Event::Capabilities {
			capabilities: WEnum::Value(capabilities),
		} = event
		{
			if capabilities.contains(wl_seat::Capability::Keyboard) {
				seat.get_keyboard(handle, ());
			}
			if capabilities.contains(wl_seat::Capability::Pointer) {
				seat.get_pointer(handle, ());
			}
			if capabilities.contains(wl_seat::Capability::Touch) {
				seat.get_touch(handle, ());
			}
		}
	}
}

/// What a key does, by its place on the keyboard: these are the same in every layout.
fn key_action(key: u32) -> Option<Action> {
	Some(match key {
		// Escape.
		1 => Action::Back,
		// Enter, also that of the number block, and Space.
		28 | 96 | 57 => Action::Confirm,
		103 => Action::Up,
		105 => Action::Left,
		106 => Action::Right,
		108 => Action::Down,
		// For a PIN: the digits above the letters, 1 to 9 and then 0, and those of the number block.
		2..=10 => Action::Digit((key - 1) as u8),
		11 | 82 => Action::Digit(0),
		79..=81 => Action::Digit((key - 78) as u8),
		75..=77 => Action::Digit((key - 71) as u8),
		71..=73 => Action::Digit((key - 64) as u8),
		// Backspace and Delete.
		14 | 111 => Action::Delete,
		_ => return None,
	})
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Shown {
	fn event(
		shown: &mut Self,
		_: &wl_keyboard::WlKeyboard,
		event: wl_keyboard::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_keyboard::Event::Key {
				key,
				state: WEnum::Value(wl_keyboard::KeyState::Pressed),
				..
			} => {
				if let Some(action) = key_action(key) {
					shown.act(action);
				}
			},
			wl_keyboard::Event::Enter { .. } => shown.covered = false,
			wl_keyboard::Event::Leave { .. } => shown.covered = true,
			_ => {},
		}
	}
}

impl Dispatch<wl_pointer::WlPointer, ()> for Shown {
	fn event(
		shown: &mut Self,
		_: &wl_pointer::WlPointer,
		event: wl_pointer::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		/// The left button.
		const LEFT: u32 = 0x110;
		let now = Instant::now();
		match event {
			// Where the pointer is when the selection opens is no choice.
			wl_pointer::Event::Enter {
				surface_x, surface_y, ..
			} => shown.pointer = shown.pixel(surface_x, surface_y),
			wl_pointer::Event::Motion {
				surface_x, surface_y, ..
			} => {
				let at = shown.pixel(surface_x, surface_y);
				if at != shown.pointer {
					shown.pointer = at;
					shown.screen.hover(at, now);
				}
			},
			wl_pointer::Event::Button {
				button: LEFT,
				state: WEnum::Value(state),
				..
			} => match state {
				wl_pointer::ButtonState::Pressed => shown.screen.press(shown.pointer, now),
				_ => shown.answers.extend(shown.screen.release(shown.pointer, now)),
			},
			_ => {},
		}
	}
}

impl Dispatch<wl_touch::WlTouch, ()> for Shown {
	fn event(
		shown: &mut Self,
		_: &wl_touch::WlTouch,
		event: wl_touch::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let now = Instant::now();
		match event {
			wl_touch::Event::Down { id, x, y, .. } if shown.finger.is_none() => {
				let at = shown.pixel(x, y);
				shown.finger = Some((id, at));
				shown.screen.press(at, now);
			},
			wl_touch::Event::Motion { id, x, y, .. } if shown.finger.is_some_and(|finger| finger.0 == id) => {
				shown.finger = Some((id, shown.pixel(x, y)));
			},
			wl_touch::Event::Up { id, .. } => {
				if let Some((_, at)) = shown.finger.take_if(|finger| finger.0 == id) {
					shown.answers.extend(shown.screen.release(at, now));
				}
			},
			wl_touch::Event::Cancel => shown.finger = None,
			_ => {},
		}
	}
}
