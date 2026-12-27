//! When captures of a real client happen.
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use smithay::backend::allocator::gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier, dmabuf::AsDmabuf};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
	zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
	zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::{BenchPointer, Compositor, CompositorConfig, CompositorContext, LaunchedCompositor};
use crate::session::capture::{CaptureEndpoints, CapturePacing, OutputMode};
use crate::session::manager::SessionShutdownReason;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

struct Session {
	stop: async_shutdown::ShutdownManager<SessionShutdownReason>,
	capture: CaptureEndpoints,
	launched: LaunchedCompositor,
}

impl Session {
	fn launch(refresh_rate: u32, config: CompositorConfig) -> Self {
		let stop = async_shutdown::ShutdownManager::new();
		let (foreground, _) = tokio::sync::watch::channel(None);
		let (compositor, capture) = Compositor::new(
			config,
			CompositorContext {
				width: WIDTH,
				height: HEIGHT,
				refresh_rate,
				hdr: false,
				display_luminance: None,
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground,
		);
		let launched = compositor.launch().expect("compositor launch");
		Self {
			stop,
			capture,
			launched,
		}
	}

	/// Capture with the application's presentation, as for a client with VRR.
	fn use_vrr(&mut self, refresh_rate: u32) {
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(self.launched.reconfigure(OutputMode {
				width: WIDTH,
				height: HEIGHT,
				refresh_rate,
				hdr: false,
				capture_pacing: CapturePacing::Vrr,
			}))
			.expect("VRR pacing");
	}

	/// Wait up to `timeout` for a capture and let the compositor reuse its buffer.
	fn capture(&self, timeout: Duration) -> Option<Instant> {
		let frame = self.capture.frames.recv_timeout(timeout).ok()?;
		frame.consumed.store(true, std::sync::atomic::Ordering::Release);
		Some(Instant::now())
	}

	fn shut_down(self) {
		let _ = self.stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap()
			.block_on(async {
				tokio::time::timeout(Duration::from_secs(10), self.stop.wait_shutdown_complete())
					.await
					.expect("compositor teardown")
			});
	}
}

#[derive(Default)]
struct Events {
	globals: Vec<(u32, String, u32)>,
	configure: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
	fn event(
		state: &mut Self,
		_: &wl_registry::WlRegistry,
		event: wl_registry::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_registry::Event::Global {
			name,
			interface,
			version,
		} = event
		{
			state.globals.push((name, interface, version));
		}
	}
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Events {
	fn event(
		_: &mut Self,
		base: &xdg_wm_base::XdgWmBase,
		event: xdg_wm_base::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_wm_base::Event::Ping { serial } = event {
			base.pong(serial);
		}
	}
}
impl Dispatch<xdg_surface::XdgSurface, ()> for Events {
	fn event(
		state: &mut Self,
		_: &xdg_surface::XdgSurface,
		event: xdg_surface::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_surface::Event::Configure { serial } = event {
			state.configure = Some(serial);
		}
	}
}
delegate_noop!(Events: ignore wl_compositor::WlCompositor);
delegate_noop!(Events: ignore wl_surface::WlSurface);
delegate_noop!(Events: ignore wl_buffer::WlBuffer);
delegate_noop!(Events: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Events: ignore ZwpLinuxDmabufV1);
delegate_noop!(Events: ignore ZwpLinuxBufferParamsV1);

/// A fullscreen game whose frames are exported directly.
struct Game {
	queue: EventQueue<Events>,
	events: Events,
	surface: wl_surface::WlSurface,
	buffers: Vec<wl_buffer::WlBuffer>,
	_window: (xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel),
	_memory: Vec<GbmBuffer>,
}

impl Game {
	fn start(session: &Session, buffers: usize) -> Self {
		let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
			.join(&session.launched.ready().display.wayland_display);
		let connection = Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
		let mut queue = connection.new_event_queue();
		let qh = queue.handle();
		let registry = connection.display().get_registry(&qh, ());
		let mut events = Events::default();
		queue.roundtrip(&mut events).unwrap();
		let global = |interface: &str| {
			let found = events.globals.iter().find(|(_, name, _)| name == interface);
			found.unwrap_or_else(|| panic!("{interface} is advertised")).0
		};
		let compositor: wl_compositor::WlCompositor = registry.bind(global("wl_compositor"), 4, &qh, ());
		let shell: xdg_wm_base::XdgWmBase = registry.bind(global("xdg_wm_base"), 1, &qh, ());
		let linux_dmabuf: ZwpLinuxDmabufV1 = registry.bind(global("zwp_linux_dmabuf_v1"), 3, &qh, ());

		let surface = compositor.create_surface(&qh, ());
		let xdg_surface = shell.get_xdg_surface(&surface, &qh, ());
		let toplevel = xdg_surface.get_toplevel(&qh, ());
		toplevel.set_fullscreen(None);
		surface.commit();
		while events.configure.is_none() {
			queue.blocking_dispatch(&mut events).unwrap();
		}
		xdg_surface.ack_configure(events.configure.take().unwrap());

		let node = crate::healthcheck::find_render_node(&None).unwrap();
		let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
		let modifiers: Vec<Modifier> =
			crate::gpu::ImportableModifiers::query(&crate::gpu::capture_context(&file).unwrap())
				.modifiers(Fourcc::Xrgb8888 as u32)
				.into_iter()
				.map(Modifier::from)
				.collect();
		let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
		let memory: Vec<GbmBuffer> = (0..buffers)
			.map(|_| {
				allocator
					.create_buffer(WIDTH, HEIGHT, Fourcc::Xrgb8888, &modifiers)
					.unwrap()
			})
			.collect();
		let buffers = memory
			.iter()
			.map(|buffer| {
				let dmabuf = buffer.export().unwrap();
				let params = linux_dmabuf.create_params(&qh, ());
				let modifier: u64 = dmabuf.format().modifier.into();
				for (plane, ((handle, offset), stride)) in
					dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).enumerate()
				{
					params.add(
						handle.as_fd(),
						plane as u32,
						offset,
						stride,
						(modifier >> 32) as u32,
						modifier as u32,
					);
				}
				params.create_immed(
					WIDTH as i32,
					HEIGHT as i32,
					Fourcc::Xrgb8888 as u32,
					zwp_linux_buffer_params_v1::Flags::empty(),
					&qh,
					(),
				)
			})
			.collect();
		Self {
			queue,
			events,
			surface,
			buffers,
			_window: (xdg_surface, toplevel),
			_memory: memory,
		}
	}

	/// Present buffer `index`.
	fn present(&mut self, index: usize) {
		self.surface.attach(Some(&self.buffers[index]), 0, 0);
		self.surface.damage_buffer(0, 0, WIDTH as i32, HEIGHT as i32);
		self.surface.commit();
		self.queue.roundtrip(&mut self.events).unwrap();
	}
}

/// Under VRR pacing the heartbeat comes one stream interval after a flip, and a
/// moving cursor makes it capture. For a game a little slower than the stream it
/// must leave the capture to the game's frame that is about to come.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_moving_cursor_adds_no_captures_between_the_frames_of_a_slower_game() {
	const RATE: u32 = 30;
	let mut session = Session::launch(
		RATE,
		CompositorConfig {
			bench_pointer: Some(BenchPointer::Moving),
			..Default::default()
		},
	);
	session.use_vrr(RATE);
	let mut game = Game::start(&session, 3);
	// 25 FPS on a 30 FPS stream: each frame 6.7 ms after the heartbeat.
	let period = Duration::from_millis(40);
	let mut next = Instant::now();
	let mut play = |frames: usize| {
		let mut captures = 0;
		for frame in 0..frames {
			game.present(frame % 3);
			next += period;
			while let Some(left) = next
				.checked_duration_since(Instant::now())
				.filter(|left| !left.is_zero())
			{
				captures += usize::from(session.capture(left).is_some());
			}
		}
		captures
	};
	play(10);
	let captures = play(50);
	eprintln!("{captures} captures of 50 game frames");
	assert!((45..=60).contains(&captures), "{captures} captures of 50 game frames");
	// Without the game the cursor is captured at the stream's rate again.
	let start = Instant::now();
	let mut captures = 0;
	while start.elapsed() < Duration::from_secs(1) {
		captures += usize::from(session.capture(Duration::from_millis(100)).is_some());
	}
	assert!(captures >= 20, "{captures} captures of the cursor in a second");
	session.shut_down();
}
