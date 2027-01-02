use super::{Compositor, CompositorConfig, CompositorContext};
use crate::session::manager::SessionShutdownReason;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
	AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

const WIDTH: u16 = 1280;
const HEIGHT: u16 = 720;

/// The compositor in Steam mode, as the service runs it.
pub(super) fn launch() -> (
	async_shutdown::ShutdownManager<SessionShutdownReason>,
	crate::session::capture::CaptureEndpoints,
	super::LaunchedCompositor,
) {
	launch_at(WIDTH.into(), HEIGHT.into())
}

/// [`launch`] with a stream of `width`x`height`.
fn launch_at(
	width: u32,
	height: u32,
) -> (
	async_shutdown::ShutdownManager<SessionShutdownReason>,
	crate::session::capture::CaptureEndpoints,
	super::LaunchedCompositor,
) {
	let (stop, handles, launched, _) = launch_with_foreground(width, height);
	(stop, handles, launched)
}

type Launched = (
	async_shutdown::ShutdownManager<SessionShutdownReason>,
	crate::session::capture::CaptureEndpoints,
	super::LaunchedCompositor,
	tokio::sync::watch::Receiver<Option<crate::session::status::ForegroundApplication>>,
);

fn launch_with_foreground(width: u32, height: u32) -> Launched {
	launch_configured(
		width,
		height,
		CompositorConfig {
			steam_mode: true,
			..Default::default()
		},
	)
}

fn launch_configured(width: u32, height: u32, config: CompositorConfig) -> Launched {
	launch_in(width, height, false, config)
}

fn launch_in(width: u32, height: u32, hdr: bool, config: CompositorConfig) -> Launched {
	let stop = async_shutdown::ShutdownManager::new();
	let (foreground_tx, foreground) = tokio::sync::watch::channel(None);
	let (compositor, handles) = Compositor::new(
		config,
		CompositorContext {
			width,
			height,
			refresh_rate: 60,
			hdr,
			display_luminance: None,
			output_luminance: None,
			auto_hdr_game_executable: None,
			auto_hdr: Default::default(),
			output_scale: 1.0,
			log_stats: false,
		},
		stop.clone(),
		foreground_tx,
	);
	let launched = compositor.launch().expect("compositor launch");
	(stop, handles, launched, foreground)
}

#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn foreground_follows_primary_focus_titles_and_window_lifetime() {
	let (stop, _handles, launched, mut foreground) = launch_with_foreground(WIDTH.into(), HEIGHT.into());
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let set_title = |window, title: &str| {
		conn.change_property8(
			PropMode::REPLACE,
			window,
			AtomEnum::WM_NAME,
			AtomEnum::STRING,
			title.as_bytes(),
		)
		.unwrap();
		conn.flush().unwrap();
	};
	let observed = foreground.clone();
	let title_is = |title: &str| observed.borrow().as_ref().is_some_and(|app| app.title == title);
	let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
	set_title(steam, "Steam");
	assert!(wait_until(|| title_is("Steam")));
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	set_title(game, "Grim Dawn");
	assert!(wait_until(|| title_is("Grim Dawn")));
	set_title(game, "Grim Dawn - Running");
	assert!(wait_until(|| title_is("Grim Dawn - Running")));
	// Small Steam overlay = passive notification; full-width = interactive.
	let overlay = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769), (b"STEAM_OVERLAY", 1)]);
	set_title(overlay, "Steam helper");
	conn.configure_window(overlay, &x11rb::protocol::xproto::ConfigureWindowAux::new().width(200))
		.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
	assert!(title_is("Grim Dawn - Running"));
	foreground.borrow_and_update();
	set_cardinal(&conn, overlay, b"STEAM_INPUT_FOCUS", 1);
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == overlay
	));
	assert!(title_is("Grim Dawn - Running"));
	assert!(!foreground.has_changed().unwrap());
	conn.destroy_window(overlay).unwrap();
	conn.destroy_window(game).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| title_is("Steam")));
	conn.destroy_window(steam).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| foreground.borrow().is_none()));
	drop(conn);
	shut_down(stop);
}

/// The file is what a sandbox shows or hides; the abstract name is there for every program.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn x_clients_find_the_server_at_its_file_only() {
	use crate::session::x11_display::HeldName;
	use std::os::linux::net::SocketAddrExt;
	use std::os::unix::net::{SocketAddr, UnixStream};
	let (stop, _handles, launched) = launch();
	let display = launched.ready().display.xdisplay;
	let path = format!("/tmp/.X11-unix/X{display}");
	let error = UnixStream::connect_addr(&SocketAddr::from_abstract_name(&path).unwrap()).unwrap_err();
	assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
	assert!(HeldName::take(display).is_err(), "the session holds the name");
	UnixStream::connect(&path).unwrap();
	x11rb::connect(Some(&format!(":{display}"))).unwrap();
	shut_down(stop);
	assert!(HeldName::take(display).is_ok(), "the next session can have the display");
}

pub(super) fn shut_down(stop: async_shutdown::ShutdownManager<SessionShutdownReason>) {
	let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
	tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap()
		.block_on(async {
			tokio::time::timeout(std::time::Duration::from_secs(10), stop.wait_shutdown_complete())
				.await
				.expect("compositor teardown")
		});
}

pub(super) fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
	while std::time::Instant::now() < deadline {
		if condition() {
			return true;
		}
		std::thread::sleep(std::time::Duration::from_millis(20));
	}
	false
}

/// An output point and its color.
type PointColor = ((i32, i32), [u8; 3]);

/// Reads pixels of captured frames back on the CPU, through a renderer of
/// its own. Test-only: production frames stay on the GPU.
struct FrameReader {
	renderer: smithay::backend::renderer::gles::GlesRenderer,
}

impl FrameReader {
	fn new() -> Self {
		use smithay::backend::egl::EGLDisplay;
		let path = crate::healthcheck::find_render_node(&None).unwrap();
		let fd = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
		let device = smithay::backend::allocator::gbm::GbmDevice::new(fd).unwrap();
		// SAFETY: the EGL display owns its GBM device and outlives the
		// renderer, which owns a reference to it; the test uses it on one
		// thread.
		let display = unsafe { EGLDisplay::new(device) }.unwrap();
		let context = crate::egl::context(&display, None).unwrap();
		// SAFETY: as above.
		let renderer = unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.unwrap();
		Self { renderer }
	}

	/// The RGB of each output point of the next captured frame, waiting
	/// up to a second for one; `None` without a frame.
	fn next(
		&mut self,
		frames: &crate::session::capture::admission::CaptureReceiver,
		points: &[(i32, i32)],
		extent: Option<(u32, u32)>,
	) -> Option<Vec<[u8; 3]>> {
		use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
		use smithay::backend::allocator::{Fourcc, Modifier};
		use smithay::backend::renderer::{Bind, ExportMem};
		let mut frame = frames.recv_timeout(std::time::Duration::from_secs(1)).ok()?;
		if extent.is_some_and(|extent| extent != (frame.width, frame.height)) {
			frame.consumed.store(true, std::sync::atomic::Ordering::Release);
			return None;
		}
		frame.wait_ready(std::time::Duration::from_secs(1)).unwrap();
		let mut builder = Dmabuf::builder(
			(frame.width as i32, frame.height as i32),
			Fourcc::try_from(frame.format).unwrap(),
			Modifier::from(frame.modifier),
			DmabufFlags::empty(),
		);
		for plane in frame.planes() {
			builder.add_plane(plane.fd.try_clone_to_owned().unwrap(), plane.offset, plane.stride);
		}
		let mut dmabuf = builder.build().unwrap();
		let read_as = match Fourcc::try_from(frame.format).unwrap() {
			Fourcc::Abgr16161616f | Fourcc::Xbgr16161616f => Fourcc::Abgr16161616f,
			Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 | Fourcc::Argb2101010 | Fourcc::Xrgb2101010 => {
				Fourcc::Abgr2101010
			},
			_ => Fourcc::Abgr8888,
		};
		let colors = {
			let fb = self.renderer.bind(&mut dmabuf).unwrap();
			points
				.iter()
				.map(|&(x, y)| {
					let mapping = self
						.renderer
						.copy_framebuffer(
							&fb,
							// Smithay's mapping has four bytes for each pixel, whatever the format.
							smithay::utils::Rectangle::new((x, y).into(), (2, 1).into()),
							read_as,
						)
						.unwrap();
					let bytes = self.renderer.map_texture(&mapping).unwrap();
					match read_as {
						Fourcc::Abgr16161616f => std::array::from_fn(|channel| {
							let half = u16::from_le_bytes([bytes[channel * 2], bytes[channel * 2 + 1]]);
							let (exponent, fraction) = (i32::from(half >> 10 & 31), f32::from(half & 1023) / 1024.0);
							let value = match exponent {
								0 => fraction * 2_f32.powi(-14),
								_ => (1.0 + fraction) * 2_f32.powi(exponent - 15),
							};
							(value * 255.0).round() as u8
						}),
						Fourcc::Abgr2101010 => {
							let pixel = u32::from_le_bytes(bytes[..4].try_into().unwrap());
							// The upper eight bits of each.
							[2, 12, 22].map(|shift| (pixel >> shift) as u8)
						},
						_ => [bytes[0], bytes[1], bytes[2]],
					}
				})
				.collect()
		};
		frame.consumed.store(true, std::sync::atomic::Ordering::Release);
		Some(colors)
	}

	/// Wait until the captured output shows `expected` at every point.
	fn shows(
		&mut self,
		frames: &crate::session::capture::admission::CaptureReceiver,
		expected: &[PointColor],
	) -> Result<(), Vec<PointColor>> {
		self.shows_at(frames, None, expected)
	}

	fn shows_at(
		&mut self,
		frames: &crate::session::capture::admission::CaptureReceiver,
		extent: Option<(u32, u32)>,
		expected: &[PointColor],
	) -> Result<(), Vec<PointColor>> {
		let points: Vec<_> = expected.iter().map(|(point, _)| *point).collect();
		let mut last = Vec::new();
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		while std::time::Instant::now() < deadline {
			let Some(colors) = self.next(frames, &points, extent) else {
				continue;
			};
			let close = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 8);
			if expected.iter().zip(&colors).all(|((_, want), got)| close(*want, *got)) {
				return Ok(());
			}
			last = points.iter().copied().zip(colors).collect();
		}
		Err(last)
	}
}

fn cardinal(conn: &impl Connection, window: u32, name: &[u8]) -> Option<u32> {
	let atom = conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
	let reply = conn
		.get_property(false, window, atom, AtomEnum::ANY, 0, 1)
		.unwrap()
		.reply()
		.ok()?;
	reply.value32().and_then(|mut values| values.next())
}

fn set_cardinal(conn: &impl Connection, window: u32, name: &[u8], value: u32) {
	let atom = conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
	conn.change_property32(PropMode::REPLACE, window, atom, AtomEnum::CARDINAL, &[value])
		.unwrap();
	conn.flush().unwrap();
}

fn map_fullscreen(conn: &impl Connection, root: u32, properties: &[(&[u8], u32)]) -> u32 {
	let window = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		window,
		root,
		0,
		0,
		WIDTH,
		HEIGHT,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0),
	)
	.unwrap();
	for (name, value) in properties {
		set_cardinal(conn, window, name, *value);
	}
	conn.map_window(window).unwrap();
	conn.flush().unwrap();
	window
}

/// The display the sandboxed helper connects to; unset outside that test.
const SANDBOXED_DISPLAY: &str = "MOONSHINE_TEST_SANDBOXED_DISPLAY";

/// A game in the application sandbox: a client in a PID namespace of its
/// own (as bwrap gives Steam and its games) whose `_NET_WM_PID` is its PID
/// there, below a process launched as Steam launches games. Its window must
/// be listed for Steam under that game, with the PID Steam knows it by.
/// Steam's window switcher (Battle.net, then World of Warcraft) lists only
/// those windows; reading `/proc` at the namespace PID found no game, so
/// none were listed.
#[test]
#[ignore = "needs a GPU render node, Xwayland and unprivileged user namespaces"]
fn sandboxed_window_is_focusable_under_its_steam_app() {
	use std::io::BufRead as _;
	let (stop, _handles, launched) = launch();
	let display = format!(":{}", launched.ready().display.xdisplay);
	// The helper's command line carries Steam's launch marker, like the
	// reaper above a game; its own PID namespace makes it PID 1 there.
	let mut helper = std::process::Command::new("unshare")
		.args(["--user", "--map-current-user", "--pid", "--fork", "--"])
		.arg(std::env::current_exe().unwrap())
		// libtest names a test by its path without the crate.
		.arg(format!(
			"{}::sandboxed_window_helper",
			module_path!().split_once("::").unwrap().1
		))
		.args(["SteamLaunch", "AppId=4242"])
		.args(["--exact", "--ignored", "--nocapture", "--test-threads=1"])
		.env(SANDBOXED_DISPLAY, &display)
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::piped())
		.spawn()
		.expect("unshare");
	let mut output = std::io::BufReader::new(helper.stdout.take().unwrap())
		.lines()
		.map_while(Result::ok);
	let (window, pid) = output
		.by_ref()
		.find_map(|line| {
			// libtest prints "test <name> ... " on the same line first.
			let (_, rest) = line.split_once("sandboxed window ")?;
			let (window, pid) = rest.split_once(" pid ")?;
			Some((window.parse::<u32>().ok()?, pid.parse::<u32>().ok()?))
		})
		.expect("the helper's window");
	assert_eq!(pid, 1, "the helper runs in a PID namespace of its own");

	let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let atom = conn
		.intern_atom(false, b"GAMESCOPE_FOCUSABLE_WINDOWS")
		.unwrap()
		.reply()
		.unwrap()
		.atom;
	let focusable = || -> Vec<u32> {
		conn.get_property(false, root, atom, AtomEnum::ANY, 0, 1024)
			.unwrap()
			.reply()
			.ok()
			.and_then(|reply| reply.value32().map(Iterator::collect))
			.unwrap_or_default()
	};
	let listed = wait_until(|| focusable().chunks(3).any(|entry| entry == [window, 4242, pid]));
	assert!(listed, "GAMESCOPE_FOCUSABLE_WINDOWS = {:?}", focusable());

	// Read the helper's output to its end: libtest reports there as it exits.
	drop(helper.stdin.take());
	output.for_each(drop);
	assert!(helper.wait().unwrap().success());
	drop(conn);
	shut_down(stop);
}

/// Run by `sandboxed_window_is_focusable_under_its_steam_app` inside its PID
/// namespace; returns at once anywhere else.
#[test]
#[ignore = "helper of sandboxed_window_is_focusable_under_its_steam_app"]
fn sandboxed_window_helper() {
	let Ok(display) = std::env::var(SANDBOXED_DISPLAY) else {
		return;
	};
	let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let pid = std::process::id();
	let window = map_fullscreen(&conn, root, &[(b"_NET_WM_PID", pid)]);
	// Flushed at once: the test reads it while this keeps running.
	let mut out = std::io::stdout().lock();
	std::io::Write::write_all(&mut out, format!("sandboxed window {window} pid {pid}\n").as_bytes()).unwrap();
	std::io::Write::flush(&mut out).unwrap();
	drop(out);
	// Keep the window until the test closes stdin.
	let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
	drop(conn);
}

/// The Grim Dawn sequence observed on hardware: the Steam overlay takes
/// keyboard focus (`STEAM_INPUT_FOCUS=1`), the deactivated Wine game asks
/// to be iconic, and Steam hides the overlay again without changing the
/// focus window. The game must be made normal again when it regains
/// keyboard focus, or Wine never restores it.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn game_restored_when_steam_clears_its_overlay_properties() {
	// What Steam did on hardware when Grim Dawn's overlay closed.
	overlay_close_restores_minimized_game(|conn, overlay| {
		set_cardinal(conn, overlay, b"STEAM_INPUT_FOCUS", 0);
		set_cardinal(conn, overlay, b"STEAM_OVERLAY", 0);
	});
}

#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn game_restored_when_steam_hides_its_overlay_by_opacity() {
	overlay_close_restores_minimized_game(|conn, overlay| {
		set_cardinal(conn, overlay, b"_NET_WM_WINDOW_OPACITY", 0);
	});
}

fn overlay_close_restores_minimized_game(close: impl Fn(&x11rb::rust_connection::RustConnection, u32)) {
	const GAME_APP: u32 = 219990;
	const STEAM_APP: u32 = 769;
	let (stop, _handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let active = |conn: &x11rb::rust_connection::RustConnection| cardinal(conn, root, b"_NET_ACTIVE_WINDOW");

	// Steam's focus contract names the game first, as in the live session.
	let baselayer = conn
		.intern_atom(false, b"GAMESCOPECTRL_BASELAYER_APPID")
		.unwrap()
		.reply()
		.unwrap()
		.atom;
	conn.change_property32(
		PropMode::REPLACE,
		root,
		baselayer,
		AtomEnum::CARDINAL,
		&[GAME_APP, STEAM_APP],
	)
	.unwrap();
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	assert!(
		wait_until(|| active(&conn) == Some(game)),
		"the game never became active"
	);

	let overlay = map_fullscreen(
		&conn,
		root,
		&[
			(b"STEAM_GAME", STEAM_APP),
			(b"STEAM_OVERLAY", 1),
			(b"STEAM_INPUT_FOCUS", 1),
		],
	);
	let input_focus =
		|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
	assert!(
		wait_until(|| input_focus(&conn) == overlay),
		"the overlay never took keyboard focus"
	);

	// XIconifyWindow: WM_CHANGE_STATE IconicState to the root window.
	let change_state = conn
		.intern_atom(false, b"WM_CHANGE_STATE")
		.unwrap()
		.reply()
		.unwrap()
		.atom;
	conn.send_event(
		false,
		root,
		EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
		ClientMessageEvent::new(32, game, change_state, [3u32, 0, 0, 0, 0]),
	)
	.unwrap();
	conn.flush().unwrap();
	assert!(
		wait_until(|| cardinal(&conn, game, b"WM_STATE") == Some(3)),
		"the iconic request was not acknowledged"
	);

	close(&conn, overlay);
	let returned = wait_until(|| input_focus(&conn) == game);
	assert!(
		returned,
		"keyboard focus did not return: active={:?} game={game:#x} overlay={overlay:#x} opacity={:?}",
		active(&conn),
		cardinal(&conn, overlay, b"_NET_WM_WINDOW_OPACITY")
	);
	assert!(
		wait_until(|| cardinal(&conn, game, b"WM_STATE") == Some(1)),
		"the game stayed iconic after the overlay closed"
	);

	drop(conn);
	shut_down(stop);
}

/// Seen on hardware after the Steam overlay closed: Steam's CEF window
/// focuses itself while the game is the compositor's keyboard focus. The
/// compositor must take focus back (as gamescope does), or the game is
/// deactivated and a fullscreen Wine game minimizes again.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn keyboard_focus_taken_by_steam_is_reclaimed() {
	const GAME_APP: u32 = 219990;
	const STEAM_APP: u32 = 769;
	let (stop, _handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let baselayer = conn
		.intern_atom(false, b"GAMESCOPECTRL_BASELAYER_APPID")
		.unwrap()
		.reply()
		.unwrap()
		.atom;
	conn.change_property32(
		PropMode::REPLACE,
		root,
		baselayer,
		AtomEnum::CARDINAL,
		&[GAME_APP, STEAM_APP],
	)
	.unwrap();
	let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", STEAM_APP)]);
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	let input_focus =
		|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
	assert!(
		wait_until(|| input_focus(&conn) == game),
		"the game never received focus"
	);

	for _ in 0..3 {
		conn.set_input_focus(x11rb::protocol::xproto::InputFocus::NONE, steam, x11rb::CURRENT_TIME)
			.unwrap();
		conn.flush().unwrap();
		assert!(
			wait_until(|| input_focus(&conn) == game),
			"focus stayed on the window that took it: {:#x}",
			input_focus(&conn)
		);
		assert_eq!(cardinal(&conn, root, b"_NET_ACTIVE_WINDOW"), Some(game));
	}

	// Focus dropped to None is taken back too.
	conn.set_input_focus(
		x11rb::protocol::xproto::InputFocus::NONE,
		x11rb::NONE,
		x11rb::CURRENT_TIME,
	)
	.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| input_focus(&conn) == game), "focus stayed on None");

	drop(conn);
	shut_down(stop);
}

/// Steam's Big Picture window is a Steam-owned toplevel with Chromium's
/// browser window embedded as a child from another X client. Chromium
/// counts as active, and draws `:focus` styles such as the green Play
/// button, while X focus is inside its own window; with focus on the
/// toplevel it is active only while the X pointer is over it. Seen on
/// hardware: the browser focused itself while the overlay was up over a
/// game, then exiting the game from the overlay moved focus back to the
/// toplevel. Gamescope keeps a focused subwindow of the focus target.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn steam_browser_subwindow_keeps_focus_when_overlay_closes() {
	const GAME_APP: u32 = 219990;
	let (stop, _handles, launched) = launch();
	let display = format!(":{}", launched.ready().display.xdisplay);
	let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let input_focus =
		|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;

	let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
	// Chromium runs its own X connection, like steamwebhelper.
	let (browser_conn, _) = x11rb::connect(Some(&display)).unwrap();
	let browser = map_child(&browser_conn, steam);
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	assert!(
		wait_until(|| input_focus(&conn) == game),
		"the game never received focus"
	);

	// Guide: Big Picture becomes the interactive overlay over the game and
	// Chromium focuses its browser window.
	set_cardinal(&conn, steam, b"STEAM_OVERLAY", 1);
	set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 1);
	assert!(
		wait_until(|| input_focus(&conn) == steam),
		"the overlay never took focus"
	);
	browser_conn
		.set_input_focus(
			x11rb::protocol::xproto::InputFocus::PARENT,
			browser,
			x11rb::CURRENT_TIME,
		)
		.unwrap();
	browser_conn.flush().unwrap();
	assert!(wait_until(|| input_focus(&conn) == browser));

	// "Exit game": the game goes and Steam returns to Big Picture.
	conn.destroy_window(game).unwrap();
	set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 0);
	set_cardinal(&conn, steam, b"STEAM_OVERLAY", 0);
	assert!(wait_until(
		|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(steam)
	));
	std::thread::sleep(std::time::Duration::from_millis(300));
	assert_eq!(
		input_focus(&conn),
		browser,
		"focus moved from the browser to {:#x} (toplevel {steam:#x})",
		input_focus(&conn)
	);

	drop(browser_conn);
	drop(conn);
	shut_down(stop);
}

/// Xwayland picks the window under the pointer by X stacking order, not by
/// the compositor's scene. While the Steam overlay is the input focus over
/// a game mapped after it, the X pointer must be over the overlay, or
/// Chromium in it sees the pointer leave and stops drawing focus styles.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn input_focus_window_is_raised_in_the_x_stack() {
	const GAME_APP: u32 = 219990;
	let (stop, _handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let input_focus =
		|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
	// The root child holding a client window: Smithay reparents into frames.
	let frame = |window| conn.query_tree(window).unwrap().reply().unwrap().parent;
	let under_pointer = || conn.query_pointer(root).unwrap().reply().unwrap().child;

	let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	assert!(
		wait_until(|| input_focus(&conn) == game),
		"the game never received focus"
	);
	assert!(wait_until(|| under_pointer() == frame(game)));

	set_cardinal(&conn, steam, b"STEAM_OVERLAY", 1);
	set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 1);
	assert!(
		wait_until(|| input_focus(&conn) == steam),
		"the overlay never took focus"
	);
	assert!(
		wait_until(|| under_pointer() == frame(steam)),
		"the pointer is over {:#x}, not the overlay's frame {:#x}",
		under_pointer(),
		frame(steam)
	);

	// Closing the overlay puts the game back on top.
	set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 0);
	set_cardinal(&conn, steam, b"STEAM_OVERLAY", 0);
	assert!(wait_until(|| input_focus(&conn) == game));
	assert!(wait_until(|| under_pointer() == frame(game)));

	drop(conn);
	shut_down(stop);
}

/// A windowed game larger than the output is fitted to it, but the Steam
/// overlay spans the X screen and is drawn with its own transform (as in
/// gamescope). Pointer input must follow the overlay's transform while it
/// has input focus, or clicks miss and the overlay looks cropped.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn steam_overlay_over_a_fitted_game_keeps_its_own_scale() {
	const GAME_APP: u32 = 219990;
	let (stop, handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let input_focus =
		|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
	let pointer = || {
		let reply = conn.query_pointer(root).unwrap().reply().unwrap();
		(reply.root_x, reply.root_y)
	};
	let move_to = |x: i16, y: i16| {
		handles
			.input
			.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
				x,
				y,
				screen_width: WIDTH as i16,
				screen_height: HEIGHT as i16,
			})
			.unwrap();
	};
	// An absolute move is mapped through the transform in effect when the
	// compositor processes it, and the pointer is not mapped again when the
	// transform changes. The transform follows the focus window's committed
	// buffer, which can land after X input focus moves (the game takes focus
	// on its first, full-size buffer; its 1920x1080 one comes later), so
	// the move is resent until it lands. A wrong transform never lands it.
	let moves_to = |output: (i16, i16), scene: (i16, i16)| {
		wait_until(|| {
			move_to(output.0, output.1);
			pointer() == scene
		})
	};

	// 1920x1080 on 1280x720 is fitted at 2/3.
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	conn.configure_window(
		game,
		&x11rb::protocol::xproto::ConfigureWindowAux::new()
			.width(1920)
			.height(1080),
	)
	.unwrap();
	conn.flush().unwrap();
	assert!(
		wait_until(|| input_focus(&conn) == game),
		"the game never received focus"
	);
	assert!(
		moves_to((400, 300), (600, 450)),
		"output (400, 300) maps to {:?} in the game's scaled scene, not (600, 450)",
		pointer()
	);

	let overlay = map_fullscreen(
		&conn,
		root,
		&[(b"STEAM_GAME", 769), (b"STEAM_OVERLAY", 1), (b"STEAM_INPUT_FOCUS", 1)],
	);
	assert!(
		wait_until(|| input_focus(&conn) == overlay),
		"the overlay never took focus"
	);
	assert!(
		moves_to((1200, 700), (1200, 700)),
		"output (1200, 700) maps to {:?} under the full-size overlay, not 1:1",
		pointer()
	);

	// Closing the overlay restores the game's transform.
	set_cardinal(&conn, overlay, b"STEAM_INPUT_FOCUS", 0);
	set_cardinal(&conn, overlay, b"STEAM_OVERLAY", 0);
	conn.unmap_window(overlay).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| input_focus(&conn) == game));
	assert!(
		moves_to((400, 300), (600, 450)),
		"the game's transform did not return: {:?}",
		pointer()
	);

	drop(conn);
	shut_down(stop);
}

/// A windowed game is shown like a monitor shows it: at its own size,
/// where it placed itself (Wine centers a window set below the screen's
/// resolution), with black around it instead of Steam's UI, which takes no
/// clicks there. Only a game larger than the output is scaled, down to fit
/// around its own place in the scene. The scene was drawn at each window's
/// own origin while input used its place, every resize moved the window
/// to the screen's corner, and a smaller game was scaled up (so were the
/// small popups it focused, cropping the game behind them).
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn windowed_game_is_shown_at_its_size_and_place() {
	const GAME_APP: u32 = 219990;
	let (stop, handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let pointer = || {
		let reply = conn.query_pointer(root).unwrap().reply().unwrap();
		(reply.root_x, reply.root_y)
	};
	let move_to = |x: i16, y: i16| {
		handles
			.input
			.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
				x,
				y,
				screen_width: WIDTH as i16,
				screen_height: HEIGHT as i16,
			})
			.unwrap();
	};
	// The transform follows the game's committed buffer, which can land
	// after focus moves, so the move is resent until it lands.
	let moves_to = |output: (i16, i16), scene: (i16, i16)| {
		wait_until(|| {
			move_to(output.0, output.1);
			pointer() == scene
		})
	};
	let position = |window| {
		let reply = conn.translate_coordinates(window, root, 0, 0).unwrap().reply().unwrap();
		(reply.dst_x, reply.dst_y)
	};
	let configure = |window, aux: &x11rb::protocol::xproto::ConfigureWindowAux| {
		conn.configure_window(window, aux).unwrap();
		conn.flush().unwrap();
	};

	const RED: [u8; 3] = [255, 0, 0];
	const WHITE: [u8; 3] = [255, 255, 255];
	const BLACK: [u8; 3] = [0, 0, 0];
	let mut reader = FrameReader::new();

	// Steam's UI in white.
	let steam = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		steam,
		root,
		0,
		0,
		WIDTH,
		HEIGHT,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0xffffff),
	)
	.unwrap();
	set_cardinal(&conn, steam, b"STEAM_GAME", 769);
	conn.map_window(steam).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(
		|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(steam)
	));
	// Sample points avoid the cursor, drawn at the output's center.
	assert_eq!(reader.shows(&handles.frames, &[((600, 330), WHITE)]), Ok(()));

	// A red game, created at the corner, then centered by itself, as
	// Wine does.
	let game = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		game,
		root,
		0,
		0,
		640,
		360,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0xff0000),
	)
	.unwrap();
	set_cardinal(&conn, game, b"STEAM_GAME", GAME_APP);
	conn.map_window(game).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
	configure(game, &x11rb::protocol::xproto::ConfigureWindowAux::new().x(320).y(180));
	assert!(
		wait_until(|| position(game) == (320, 180)),
		"the game was placed at {:?}, not where it asked",
		position(game)
	);
	// Drawn 1:1 where it is, with black (not Steam) around it.
	assert_eq!(
		reader.shows(
			&handles.frames,
			&[
				((330, 190), RED),
				((600, 330), RED),
				((950, 530), RED),
				((310, 170), BLACK),
				((970, 550), BLACK),
				((100, 100), BLACK),
				((1270, 710), BLACK),
			]
		),
		Ok(())
	);

	// 1:1, not fitted up: output points are the game's own.
	assert!(
		moves_to((400, 250), (400, 250)),
		"output (400, 250) maps to {:?}, not 1:1 onto the game",
		pointer()
	);
	assert!(
		moves_to((955, 535), (955, 535)),
		"output (955, 535) maps to {:?}, not 1:1 near the game's corner",
		pointer()
	);
	// Outside the game is black: Steam's window there takes no input.
	move_to(100, 100);
	std::thread::sleep(std::time::Duration::from_millis(300));
	assert_ne!(
		pointer(),
		(100, 100),
		"the pointer reached Steam's window behind the game"
	);

	// Larger than the output at (100, 50): scaled down by 2/3 around its
	// place, so its top-left is the output's.
	configure(
		game,
		&x11rb::protocol::xproto::ConfigureWindowAux::new()
			.width(1920)
			.height(1080)
			.x(100)
			.y(50),
	);
	assert!(
		moves_to((300, 300), (550, 500)),
		"output (300, 300) maps to {:?}, not the game's (450, 450) at root (550, 500)",
		pointer()
	);
	assert_eq!(position(game), (100, 50));
	assert_eq!(
		reader.shows(&handles.frames, &[((2, 2), RED), ((640, 600), RED), ((1277, 717), RED)]),
		Ok(())
	);

	drop(conn);
	shut_down(stop);
}

/// Map a full-size child of `parent`, like a browser embedded in its window.
fn map_child(conn: &impl Connection, parent: u32) -> u32 {
	let window = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		window,
		parent,
		0,
		0,
		WIDTH,
		HEIGHT,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0),
	)
	.unwrap();
	conn.map_window(window).unwrap();
	conn.flush().unwrap();
	window
}

/// A resuming client with another resolution reconfigures the live output.
/// Windows held at the output size must follow it, or the application keeps
/// rendering at the previous client's resolution and is scaled into the
/// stream; a windowed application keeps its own size.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn live_output_reconfiguration_resizes_windows_held_at_output_size() {
	let (stop, handles, mut launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let size = |window| {
		let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
		(geometry.width, geometry.height)
	};
	let big_picture = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
	let windowed = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	conn.configure_window(
		windowed,
		&x11rb::protocol::xproto::ConfigureWindowAux::new()
			.width(640)
			.height(480),
	)
	.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(|| size(windowed) == (640, 480)));
	assert_eq!(size(big_picture), (WIDTH, HEIGHT));

	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let effective_hdr = runtime
		.block_on(launched.reconfigure(crate::session::capture::OutputMode {
			output_luminance: None,
			auto_hdr_output: None,
			width: 1920,
			height: 1080,
			refresh_rate: 60,
			hdr: false,
			capture_pacing: crate::session::capture::CapturePacing::Fixed,
		}))
		.expect("live reconfiguration");
	assert!(!effective_hdr);
	assert!(
		wait_until(|| size(big_picture) == (1920, 1080)),
		"Big Picture kept {:?} after the output became 1920x1080",
		size(big_picture)
	);
	assert_eq!(size(windowed), (640, 480));

	use crate::session::authorization::StreamAuthorization;
	use crate::session::display_scale::{ScaleError, ScalePeer};
	use crate::session::ids::AuthorizationGeneration;
	use crate::session::status::ClientPresence;
	let generation = AuthorizationGeneration::new(1);
	let grant = StreamAuthorization::new(generation, "127.0.0.1".parse().unwrap()).unwrap();
	let (_auth, authorization) = tokio::sync::watch::channel(grant);
	let (presence_tx, presence) = tokio::sync::watch::channel(ClientPresence {
		generation,
		attached: true,
		..Default::default()
	});
	let scale = |percent| {
		launched
			.request_scale(
				ScalePeer {
					authorization: authorization.clone(),
					presence: presence.clone(),
					generation,
				},
				percent,
			)
			.unwrap()
			.blocking_recv()
			.unwrap()
	};
	let cursor = handles.cursor.as_ref().unwrap();
	cursor
		.separate
		.send(Some(crate::session::capture::cursor::SeparationId::new()))
		.unwrap();
	let move_to = |x, y| {
		handles
			.input
			.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
				x,
				y,
				screen_width: 1920,
				screen_height: 1080,
			})
			.unwrap();
	};
	let on_picture = |x: u16, y: u16| {
		cursor
			.view
			.borrow()
			.as_ref()
			.is_some_and(|view| view.position.0.abs_diff(x) < 100 && view.position.1.abs_diff(y) < 100)
	};
	move_to(192, 108);
	assert!(wait_until(|| on_picture(6554, 6554)));
	move_to(960, 540);
	assert!(wait_until(|| on_picture(32768, 32768)));

	let applied = scale(Some(150)).unwrap();
	assert_eq!(
		(applied.previous, applied.current, applied.recommended),
		(100, 150, 100)
	);
	assert!(wait_until(|| size(big_picture) == (1280, 720)));
	assert_eq!(size(windowed), (640, 480));
	// The rendered pointer stays at the center without a new client motion.
	assert!(on_picture(32768, 32768));

	// The client still sends positions in the stream's 1920x1080 space.
	move_to(1125, 585);
	assert!(wait_until(|| on_picture(38400, 35500)));

	assert_eq!(scale(Some(151)), Err(ScaleError::Unsupported));
	presence_tx.send_modify(|peer| peer.attached = false);
	assert_eq!(scale(Some(200)), Err(ScaleError::NoStream));
	assert_eq!(scale(None).unwrap().current, 150);
	runtime.block_on(launched.reset_scale()).unwrap();
	assert!(wait_until(|| size(big_picture) == (1920, 1080)));

	drop(conn);
	shut_down(stop);
}

/// Ask the window manager to make `window` fullscreen (`_NET_WM_STATE`).
fn request_fullscreen(conn: &impl Connection, root: u32, window: u32) {
	let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
	let (state, fullscreen) = (atom(b"_NET_WM_STATE"), atom(b"_NET_WM_STATE_FULLSCREEN"));
	conn.send_event(
		false,
		root,
		EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
		ClientMessageEvent::new(32, window, state, [1u32, fullscreen, 0, 1, 0]),
	)
	.unwrap();
	conn.flush().unwrap();
}

/// A fullscreen game set to a resolution above the stream's (its settings
/// remember another client's) must keep that size and be fitted into the
/// stream. Holding its window at the output size showed only the top-left
/// part of each frame, so the settings needed to fix it were out of view,
/// and every part of the fitted game must stay reachable by the pointer.
/// A game set below the stream keeps filling the output.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn fullscreen_game_above_the_stream_resolution_is_fitted_not_cropped() {
	const GAME_APP: u32 = 219990;
	let (stop, handles, mut launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let size = |window| {
		let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
		(geometry.width, geometry.height)
	};
	let pointer = || {
		let reply = conn.query_pointer(root).unwrap().reply().unwrap();
		(reply.root_x, reply.root_y)
	};
	let move_to = |x: i16, y: i16, (screen_width, screen_height)| {
		handles
			.input
			.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
				x,
				y,
				screen_width,
				screen_height,
			})
			.unwrap();
	};
	// An absolute move is mapped through the transform in effect when the
	// compositor processes it, and that transform follows the game's
	// committed buffer, which lands after its resize. A move sent in
	// between is mapped by the previous size and not mapped again, so
	// moves are resent until they land; a wrong transform never lands.
	let stream = (WIDTH as i16, HEIGHT as i16);
	let moves_to = |screen, output: (i16, i16), scene: (i16, i16)| {
		wait_until(|| {
			move_to(output.0, output.1, screen);
			pointer() == scene
		})
	};
	let resize = |window, width: u32, height: u32| {
		conn.configure_window(
			window,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(width)
				.height(height),
		)
		.unwrap();
		conn.flush().unwrap();
	};

	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	request_fullscreen(&conn, root, game);
	assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));

	// 2560x1440 on the 1280x720 stream: kept, and fitted at 0.5.
	resize(game, 2560, 1440);
	assert!(
		wait_until(|| size(game) == (2560, 1440)),
		"the game was held at {:?} instead of its own 2560x1440",
		size(game)
	);
	std::thread::sleep(std::time::Duration::from_millis(200));
	assert_eq!(size(game), (2560, 1440), "the game was resized after focus settled");
	assert!(
		moves_to(stream, (640, 360), (1280, 720)),
		"output (640, 360) maps to {:?}, not the game's center (1280, 720)",
		pointer()
	);
	assert!(
		moves_to(stream, (1270, 710), (2540, 1420)),
		"output (1270, 710) maps to {:?}, not (2540, 1420) near the game's corner",
		pointer()
	);

	assert_eq!(size(root), (2560, 1440), "Xwayland's screen does not cover the game");

	// A wider aspect than the stream's: the screen keeps the stream's
	// aspect, and the game is centered in it.
	resize(game, 2560, 1080);
	assert!(wait_until(|| size(game) == (2560, 1080)));
	// Root coordinates: Smithay's XWM reparents the window into a frame.
	let position = || {
		let reply = conn.translate_coordinates(game, root, 0, 0).unwrap().reply().unwrap();
		(reply.dst_x, reply.dst_y)
	};
	assert!(
		wait_until(|| position() == (0, 180)),
		"the game was placed at {:?}",
		position()
	);
	assert_eq!(size(root), (2560, 1440));

	// Settings changed back below the stream: the output size again.
	resize(game, 640, 480);
	assert!(
		wait_until(|| size(game) == (WIDTH, HEIGHT)),
		"a smaller game was left at {:?}",
		size(game)
	);
	assert!(
		wait_until(|| size(root) == (WIDTH, HEIGHT)),
		"Xwayland's screen stayed at {:?}",
		size(root)
	);
	assert!(
		moves_to(stream, (1270, 710), (1270, 710)),
		"input stayed scaled: {:?}",
		pointer()
	);
	conn.destroy_window(game).unwrap();
	conn.flush().unwrap();

	// A game whose window is created above the stream size.
	let game = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		game,
		root,
		0,
		0,
		1920,
		1080,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0),
	)
	.unwrap();
	set_cardinal(&conn, game, b"STEAM_GAME", GAME_APP);
	conn.map_window(game).unwrap();
	conn.flush().unwrap();
	request_fullscreen(&conn, root, game);
	assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
	assert!(
		wait_until(|| size(root) == (1920, 1080)),
		"Xwayland's screen is {:?} for a 1920x1080 game",
		size(root)
	);
	assert_eq!(size(game), (1920, 1080));

	// A client resuming at the game's resolution streams it 1:1; the
	// recorded size is dropped, so the game then follows the output.
	let reconfigure = |launched: &mut super::LaunchedCompositor, width, height| {
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(launched.reconfigure(crate::session::capture::OutputMode {
				output_luminance: None,
				auto_hdr_output: None,
				width,
				height,
				refresh_rate: 60,
				hdr: false,
				capture_pacing: crate::session::capture::CapturePacing::Fixed,
			}))
			.expect("live reconfiguration");
	};
	reconfigure(&mut launched, 1920, 1080);
	assert!(
		wait_until(|| size(root) == (1920, 1080) && size(game) == (1920, 1080)),
		"screen {:?} and game {:?} at the game's resolution",
		size(root),
		size(game)
	);
	assert!(
		moves_to((1920, 1080), (1270, 710), (1270, 710)),
		"input stayed scaled at the game's resolution: {:?}",
		pointer()
	);
	// A client still reporting 720p coordinates should be normalized once.
	assert!(moves_to(stream, (640, 360), (960, 540)));
	reconfigure(&mut launched, 1280, 720);
	assert!(
		wait_until(|| size(root) == (WIDTH, HEIGHT) && size(game) == (WIDTH, HEIGHT)),
		"screen {:?} and game {:?} did not follow the output",
		size(root),
		size(game)
	);

	drop(conn);
	shut_down(stop);
}

/// Steam creates its Big Picture window at 1280x800, whatever the screen is,
/// and follows the size it is given. That default exceeds half a 1080p screen
/// on one axis, so treating it as a game's own resolution grew the output
/// around it and left bars beside Steam. Steam must fill the stream at every
/// size: from the start, after its own requests, and when a client resumes.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn big_picture_created_above_the_stream_size_fills_the_stream() {
	const STEAM_DEFAULT: (u16, u16) = (1280, 800);
	// Side by side, top and bottom, and a 16:9 size below Steam's default.
	for stream in [(960u16, 1080u16), (1920, 540), (1280, 720)] {
		let (stop, _handles, mut launched) = launch_at(stream.0.into(), stream.1.into());
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;

		let steam = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			steam,
			root,
			0,
			0,
			STEAM_DEFAULT.0,
			STEAM_DEFAULT.1,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0),
		)
		.unwrap();
		set_cardinal(&conn, steam, b"STEAM_GAME", 769);
		conn.map_window(steam).unwrap();
		conn.flush().unwrap();
		request_fullscreen(&conn, root, steam);
		assert!(wait_until(
			|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(steam)
		));

		// The screen's size, and Steam's size and place on it.
		let layout = || {
			let size = |window| {
				let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
				(geometry.width, geometry.height)
			};
			let place = conn.translate_coordinates(steam, root, 0, 0).unwrap().reply().unwrap();
			(size(root), size(steam), (place.dst_x, place.dst_y))
		};
		let fills = |stream| wait_until(|| layout() == (stream, stream, (0, 0)));
		let settle = || std::thread::sleep(std::time::Duration::from_millis(300));

		assert!(fills(stream), "at start on {stream:?}: {:?}", layout());
		conn.configure_window(
			steam,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(u32::from(STEAM_DEFAULT.0))
				.height(u32::from(STEAM_DEFAULT.1)),
		)
		.unwrap();
		conn.flush().unwrap();
		settle();
		assert!(fills(stream), "after its request on {stream:?}: {:?}", layout());

		// A client resuming full screen, then split again.
		for resumed in [(1920u16, 1080u16), stream] {
			tokio::runtime::Builder::new_current_thread()
				.build()
				.unwrap()
				.block_on(launched.reconfigure(crate::session::capture::OutputMode {
					width: resumed.0.into(),
					height: resumed.1.into(),
					refresh_rate: 60,
					hdr: false,
					output_luminance: None,
					auto_hdr_output: Default::default(),
					capture_pacing: crate::session::capture::CapturePacing::Fixed,
				}))
				.expect("live reconfiguration");
			assert!(fills(resumed), "resumed at {resumed:?}: {:?}", layout());
		}

		drop(conn);
		shut_down(stop);
	}
}

/// A maximized Wine window overhangs the screen by its frame on every side,
/// as on Windows (2886x1926 for World of Warcraft on a 2880x1920 stream).
/// That is not a resolution above the stream: the window stays at the
/// output size (and exportable) and the screen does not grow. Once a game
/// above the stream has grown the screen, Wine maximizing it again to the
/// grown screen plus its frame must not grow the screen further.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn maximized_window_frame_overhang_keeps_the_stream_size() {
	const GAME_APP: u32 = 219990;
	let (stop, _handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let size = |window| {
		let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
		(geometry.width, geometry.height)
	};
	let resize = |window, width: u32, height: u32| {
		conn.configure_window(
			window,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(width)
				.height(height),
		)
		.unwrap();
		conn.flush().unwrap();
	};
	let settle = || std::thread::sleep(std::time::Duration::from_millis(300));

	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
	request_fullscreen(&conn, root, game);
	assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));

	resize(game, u32::from(WIDTH) + 6, u32::from(HEIGHT) + 6);
	settle();
	assert_eq!(size(root), (WIDTH, HEIGHT), "a frame overhang grew the screen");
	assert_eq!(size(game), (WIDTH, HEIGHT), "a frame overhang was kept");

	// A real resolution above the stream grows the screen once...
	resize(game, 2560, 1440);
	assert!(wait_until(|| size(root) == (2560, 1440) && size(game) == (2560, 1440)));
	// ...and maximizing to it plus a frame keeps it there.
	resize(game, 2566, 1446);
	settle();
	assert_eq!(size(root), (2560, 1440), "the screen grew again for a frame overhang");
	assert_eq!(size(game), (2560, 1440));

	drop(conn);
	shut_down(stop);
}

/// A focus target destroyed while the compositor selects its events yields
/// an asynchronous BadWindow. It must be ignored: Xlib's default handler
/// exits the process, which took the whole server down on hardware.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn x11_errors_on_destroyed_focus_windows_are_not_fatal() {
	let (stop, _handles, launched) = launch();
	let display = launched.ready().display.xdisplay;
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{display}"))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let focus = super::x11_focus::X11Focus::open(display).expect("X11 focus connection");
	for _ in 0..5 {
		let window = map_fullscreen(&conn, root, &[]);
		conn.destroy_window(window).unwrap();
		conn.sync().unwrap();
		// Selecting events on, then reading through, a destroyed window.
		focus.watch_keyboard_focus(window);
		focus.flush();
		let _ = focus.get_input_focus();
		let _ = focus.drain_events();
	}
	drop(focus);
	drop(conn);
	shut_down(stop);
}

/// GPU memory of this process's DRM clients (every `drm-total-*` region,
/// once per client), or `None` when the driver reports no memory keys.
fn drm_memory_bytes() -> Option<u64> {
	let mut clients = std::collections::HashMap::new();
	for entry in std::fs::read_dir("/proc/self/fdinfo").ok()?.flatten() {
		let Ok(text) = std::fs::read_to_string(entry.path()) else {
			continue;
		};
		let Some(id) = text.lines().find_map(|line| line.strip_prefix("drm-client-id:")) else {
			continue;
		};
		let total = text
			.lines()
			.filter_map(|line| line.strip_prefix("drm-total-"))
			.filter_map(|rest| {
				let mut fields = rest.split_once(':')?.1.split_whitespace();
				let value: u64 = fields.next()?.parse().ok()?;
				Some(
					value
						* match fields.next() {
							Some("KiB") => 1 << 10,
							Some("MiB") => 1 << 20,
							Some("GiB") => 1 << 30,
							_ => 1,
						},
				)
			})
			.reduce(|a, b| a + b);
		if let Some(total) = total {
			clients.insert(id.trim().to_owned(), total);
		}
	}
	(!clients.is_empty()).then(|| clients.values().sum())
}

/// A client's destroyed DMA-BUF `wl_buffer` must not stay alive in the
/// GLES import cache while every frame is exported directly (nothing is
/// rendered, so the renderer never cleans its cache by itself). Games
/// recreate swapchains at startup and on mode changes; at 4K that retained
/// hundreds of MiB of the game's VRAM for the whole session.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn destroyed_client_dmabufs_release_their_memory() {
	use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
	use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier, dmabuf::AsDmabuf};
	use wayland_client::protocol::{wl_buffer, wl_registry};
	use wayland_protocols::wp::linux_dmabuf::zv1::client::{
		zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
		zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
	};

	#[derive(Default)]
	struct Client {
		dmabuf: Option<ZwpLinuxDmabufV1>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
		fn event(
			state: &mut Self,
			registry: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &wayland_client::Connection,
			qh: &wayland_client::QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global {
				name,
				interface,
				version,
			} = event
				&& interface == "zwp_linux_dmabuf_v1"
			{
				state.dmabuf = Some(registry.bind(name, version.min(3), qh, ()));
			}
		}
	}
	wayland_client::delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
	wayland_client::delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);
	wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);

	let (stop, _handles, launched) = launch();
	let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
		.join(&launched.ready().display.wayland_display);
	let wayland =
		wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
	let mut queue = wayland.new_event_queue();
	let qh = queue.handle();
	wayland.display().get_registry(&qh, ());
	let mut client = Client::default();
	queue.roundtrip(&mut client).unwrap();
	let linux_dmabuf = client.dmabuf.clone().expect("zwp_linux_dmabuf_v1 is advertised");

	let Some(baseline) = drm_memory_bytes() else {
		eprintln!("skipped: this driver reports no DRM fdinfo memory");
		shut_down(stop);
		return;
	};
	// Large enough to stand out from driver noise.
	const SIZE: u32 = 4096;
	const BYTES: u64 = SIZE as u64 * SIZE as u64 * 4;
	let node = crate::healthcheck::find_render_node(&None).unwrap();
	let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
	let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
	let buffer = allocator
		.create_buffer(SIZE, SIZE, Fourcc::Argb8888, &[Modifier::Linear])
		.unwrap();
	let dmabuf = buffer.export().unwrap();
	let params = linux_dmabuf.create_params(&qh, ());
	let modifier: u64 = dmabuf.format().modifier.into();
	for (index, ((handle, offset), stride)) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).enumerate()
	{
		params.add(
			handle,
			index as u32,
			offset,
			stride,
			(modifier >> 32) as u32,
			modifier as u32,
		);
	}
	let wl_buffer = params.create_immed(
		SIZE as i32,
		SIZE as i32,
		Fourcc::Argb8888 as u32,
		zwp_linux_buffer_params_v1::Flags::empty(),
		&qh,
		(),
	);
	queue.roundtrip(&mut client).unwrap();
	assert!(
		drm_memory_bytes().unwrap() >= baseline + BYTES,
		"the client buffer is allocated and imported"
	);

	wl_buffer.destroy();
	params.destroy();
	queue.roundtrip(&mut client).unwrap();
	drop(dmabuf);
	drop(buffer);
	drop(allocator);
	assert!(
		wait_until(|| drm_memory_bytes().unwrap() < baseline + BYTES / 4),
		"the compositor still holds the destroyed client buffer: {} MiB above baseline",
		drm_memory_bytes().unwrap().saturating_sub(baseline) >> 20
	);
	shut_down(stop);
}

/// Wine's Wayland driver presents a game as a toplevel holding a
/// transparent ARGB placeholder (no opaque region) with the swapchain on a
/// desynchronized subsurface above it. The swapchain fills the output and
/// has no alpha channel, so it is the frame: exported directly rather than
/// composited for `transparent`/`subsurfaces`.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn wine_wayland_swapchain_subsurface_is_exported_directly() {
	wine_wayland_swapchain_subsurface(super::CaptureMode::Auto, false);
}

#[test]
#[ignore = "needs a GPU render node with HDR capture support and Xwayland"]
fn auto_hdr_wine_swapchain_keeps_the_curve_across_capture_paths() {
	wine_wayland_swapchain_subsurface(super::CaptureMode::Auto, true);
	wine_wayland_swapchain_subsurface(super::CaptureMode::Composited, true);
}

fn wine_wayland_swapchain_subsurface(capture_mode: super::CaptureMode, hdr: bool) {
	use crate::session::auto_hdr::{AutoHdrConfig, AutoHdrMode, ClientPermission, SdrToHdr};
	use crate::session::capture::{
		CapturePacing, OutputMode,
		admission::OverlayCaps,
		frame::{CapturePath, FrameColorSpace},
		input::CaptureInputEvent,
	};
	use crate::session::stream::video::{ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};
	use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
	use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier, dmabuf::AsDmabuf};
	use std::os::fd::{AsFd, FromRawFd, OwnedFd};
	use std::sync::atomic::Ordering;
	use std::time::{Duration, Instant};
	use wayland_client::protocol::{
		wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
	};
	use wayland_protocols::wp::linux_dmabuf::zv1::client::{
		zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
		zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
	};
	use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

	#[derive(Default)]
	struct Client {
		globals: Vec<(u32, String, u32)>,
		configure: Option<u32>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
		fn event(
			state: &mut Self,
			_: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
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
	impl wayland_client::Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
		fn event(
			_: &mut Self,
			base: &xdg_wm_base::XdgWmBase,
			event: xdg_wm_base::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let xdg_wm_base::Event::Ping { serial } = event {
				base.pong(serial);
			}
		}
	}
	impl wayland_client::Dispatch<xdg_surface::XdgSurface, ()> for Client {
		fn event(
			state: &mut Self,
			_: &xdg_surface::XdgSurface,
			event: xdg_surface::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let xdg_surface::Event::Configure { serial } = event {
				state.configure = Some(serial);
			}
		}
	}
	wayland_client::delegate_noop!(Client: ignore wl_compositor::WlCompositor);
	wayland_client::delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
	wayland_client::delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
	wayland_client::delegate_noop!(Client: ignore wl_surface::WlSurface);
	wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
	wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
	wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);
	wayland_client::delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
	wayland_client::delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
	wayland_client::delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);

	let stop = async_shutdown::ShutdownManager::new();
	let (foreground, _) = tokio::sync::watch::channel(None);
	let (compositor, handles) = Compositor::new(
		CompositorConfig {
			capture_mode,
			..Default::default()
		},
		CompositorContext {
			width: WIDTH.into(),
			height: HEIGHT.into(),
			refresh_rate: 60,
			hdr,
			display_luminance: None,
			output_luminance: None,
			auto_hdr_game_executable: None,
			auto_hdr: AutoHdrConfig {
				auto_hdr_mode: Some(AutoHdrMode::ExplicitSdr),
				..Default::default()
			},
			output_scale: 1.0,
			log_stats: false,
		},
		stop.clone(),
		foreground,
	);
	let mut launched = compositor.launch().expect("compositor launch");
	let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	let mut output = OutputMode {
		width: WIDTH.into(),
		height: HEIGHT.into(),
		refresh_rate: 60,
		hdr,
		output_luminance: None,
		auto_hdr_output: hdr.then_some((format, ClientPermission::Allow)),
		capture_pacing: CapturePacing::Fixed,
	};
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	if hdr {
		assert!(runtime.block_on(launched.reconfigure(output)).unwrap());
		handles
			.frames
			.set_overlay_caps(OverlayCaps::PIXELS.union(OverlayCaps::EXPANDED_SOURCE));
	}
	let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
		.join(&launched.ready().display.wayland_display);
	let wayland =
		wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
	let mut queue = wayland.new_event_queue();
	let qh = queue.handle();
	let registry = wayland.display().get_registry(&qh, ());
	let mut client = Client::default();
	queue.roundtrip(&mut client).unwrap();
	let bind = |interface: &str, max: u32| {
		let (name, _, version) = client
			.globals
			.iter()
			.find(|(_, name, _)| name == interface)
			.unwrap_or_else(|| panic!("{interface} is advertised"));
		(*name, (*version).min(max))
	};
	let (name, version) = bind("wl_compositor", 4);
	let wl_compositor: wl_compositor::WlCompositor = registry.bind(name, version, &qh, ());
	let (name, version) = bind("wl_subcompositor", 1);
	let subcompositor: wl_subcompositor::WlSubcompositor = registry.bind(name, version, &qh, ());
	let (name, version) = bind("wl_shm", 1);
	let shm: wl_shm::WlShm = registry.bind(name, version, &qh, ());
	let (name, version) = bind("xdg_wm_base", 1);
	let wm_base: xdg_wm_base::XdgWmBase = registry.bind(name, version, &qh, ());
	let (name, version) = bind("zwp_linux_dmabuf_v1", 3);
	let linux_dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, version, &qh, ());

	let (width, height) = (i32::from(WIDTH), i32::from(HEIGHT));
	let toplevel_surface = wl_compositor.create_surface(&qh, ());
	let xdg_surface = wm_base.get_xdg_surface(&toplevel_surface, &qh, ());
	let toplevel = xdg_surface.get_toplevel(&qh, ());
	toplevel_surface.commit();
	while client.configure.is_none() {
		queue.blocking_dispatch(&mut client).unwrap();
	}
	xdg_surface.ack_configure(client.configure.take().unwrap());
	xdg_surface.set_window_geometry(0, 0, width, height);

	// The placeholder: zero-filled (transparent) ARGB8888 shared memory.
	let size = width * height * 4;
	// SAFETY: memfd_create takes a NUL-terminated name and returns a new
	// descriptor that the OwnedFd takes over.
	let memfd = unsafe {
		let fd = libc::memfd_create(c"placeholder".as_ptr(), libc::MFD_CLOEXEC);
		assert!(fd >= 0);
		OwnedFd::from_raw_fd(fd)
	};
	std::fs::File::from(memfd.try_clone().unwrap())
		.set_len(size as u64)
		.unwrap();
	let pool = shm.create_pool(memfd.as_fd(), size, &qh, ());
	let placeholder = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &qh, ());
	toplevel_surface.attach(Some(&placeholder), 0, 0);
	toplevel_surface.damage_buffer(0, 0, width, height);
	toplevel_surface.commit();

	// The swapchain: an opaque-format DMA-BUF on a desynchronized subsurface,
	// with a modifier the encoders import, as a client following the
	// compositor's DMA-BUF feedback picks. A LINEAR buffer is not one on
	// every GPU: on an RTX 3080 it was composited for its format.
	let node = crate::healthcheck::find_render_node(&None).unwrap();
	let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
	let importable = crate::gpu::ImportableModifiers::query(&crate::gpu::capture_context(&file).unwrap());
	let modifiers: Vec<Modifier> = importable
		.modifiers(Fourcc::Xrgb8888 as u32)
		.into_iter()
		.map(Modifier::from)
		.collect();
	assert!(!modifiers.is_empty(), "the encoders import no XRGB8888 modifier");
	let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
	let buffer = allocator
		.create_buffer(WIDTH.into(), HEIGHT.into(), Fourcc::Xrgb8888, &modifiers)
		.unwrap();
	let dmabuf = buffer.export().unwrap();
	let params = linux_dmabuf.create_params(&qh, ());
	let modifier: u64 = dmabuf.format().modifier.into();
	for (index, ((handle, offset), stride)) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).enumerate()
	{
		params.add(
			handle,
			index as u32,
			offset,
			stride,
			(modifier >> 32) as u32,
			modifier as u32,
		);
	}
	let swapchain = params.create_immed(
		width,
		height,
		Fourcc::Xrgb8888 as u32,
		zwp_linux_buffer_params_v1::Flags::empty(),
		&qh,
		(),
	);
	let game_surface = wl_compositor.create_surface(&qh, ());
	let subsurface = subcompositor.get_subsurface(&game_surface, &toplevel_surface, &qh, ());
	subsurface.set_desync();
	subsurface.set_position(0, 0);
	subsurface.place_above(&toplevel_surface);
	toplevel_surface.commit();

	let plain = if capture_mode == super::CaptureMode::Auto {
		CapturePath::Direct
	} else {
		CapturePath::Composited
	};
	let parameters = AutoHdrConfig::default().parameters();
	let itm = hdr.then_some(SdrToHdr::VulkanItm(parameters));
	let mut await_frame = |path, conversion, late_cursor| {
		let mut last = None;
		let deadline = Instant::now() + Duration::from_secs(5);
		while Instant::now() < deadline {
			game_surface.attach(Some(&swapchain), 0, 0);
			game_surface.damage_buffer(0, 0, width, height);
			game_surface.commit();
			queue.roundtrip(&mut client).unwrap();
			if let Ok(mut frame) = handles.frames.recv_timeout(Duration::from_millis(100)) {
				frame.wait_ready(Duration::from_secs(1)).unwrap();
				frame.consumed.store(true, Ordering::Release);
				last = Some((frame.origin, frame.sdr_to_hdr, frame.overlays[1].is_some()));
				if (frame.origin.path, frame.sdr_to_hdr, frame.overlays[1].is_some()) == (path, conversion, late_cursor)
				{
					assert_eq!(frame.color_space, FrameColorSpace::Srgb);
					assert_eq!(frame.hdr_metadata, None);
					return;
				}
			}
		}
		panic!(
			"expected {path:?} {conversion:?} cursor={late_cursor}; last {last:?}, format {:?}",
			dmabuf.format()
		);
	};
	await_frame(plain, itm, false);
	if hdr {
		handles
			.input
			.send(CaptureInputEvent::MouseMoveAbsolute {
				x: WIDTH as i16 / 2,
				y: HEIGHT as i16 / 2,
				screen_width: WIDTH as i16,
				screen_height: HEIGHT as i16,
			})
			.unwrap();
		let late = if plain == CapturePath::Direct {
			CapturePath::DirectLate
		} else {
			plain
		};
		await_frame(late, itm, true);

		// The compositor must keep PQ at the configured reference white
		// when the visible cursor cannot be blended by the converter.
		handles.frames.set_overlay_caps(OverlayCaps::NONE);
		await_frame(
			CapturePath::Composited,
			Some(SdrToHdr::ReferenceWhite(parameters.sdr_white_nits)),
			false,
		);

		output.hdr = false;
		output.auto_hdr_output = None;
		assert!(!runtime.block_on(launched.reconfigure(output)).unwrap());
		handles.frames.reset();
		await_frame(CapturePath::Composited, None, false);
	}

	drop((toplevel, subsurface, placeholder, pool, swapchain, params));
	drop(wayland);
	drop(dmabuf);
	drop(buffer);
	drop(allocator);
	shut_down(stop);
}

mod native_toplevel_client {
	use wayland_client::protocol::{
		wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor,
		wl_subsurface, wl_surface,
	};
	use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
	use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

	#[derive(Default)]
	pub(super) struct Client {
		pub(super) compositor: Option<wl_compositor::WlCompositor>,
		pub(super) subcompositor: Option<wl_subcompositor::WlSubcompositor>,
		pub(super) viewporter: Option<wp_viewporter::WpViewporter>,
		pub(super) seat: Option<wl_seat::WlSeat>,
		pub(super) pointer_surface: Option<wl_surface::WlSurface>,
		pub(super) pointer_position: (f64, f64),
		pub(super) shm: Option<wl_shm::WlShm>,
		pub(super) wm_base: Option<xdg_wm_base::XdgWmBase>,
		pub(super) configures: usize,
		pub(super) proposed: (i32, i32),
		pub(super) unacked: Option<u32>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
		fn event(
			state: &mut Self,
			registry: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &wayland_client::Connection,
			qh: &wayland_client::QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global { name, interface, .. } = event {
				match interface.as_str() {
					"wl_compositor" => state.compositor = Some(registry.bind(name, 4, qh, ())),
					"wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
					"wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
					"wl_seat" => state.seat = Some(registry.bind(name, 5, qh, ())),
					"wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
					"xdg_wm_base" => state.wm_base = Some(registry.bind(name, 1, qh, ())),
					_ => {},
				}
			}
		}
	}
	impl wayland_client::Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
		fn event(
			_: &mut Self,
			wm_base: &xdg_wm_base::XdgWmBase,
			event: xdg_wm_base::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let xdg_wm_base::Event::Ping { serial } = event {
				wm_base.pong(serial);
			}
		}
	}
	impl wayland_client::Dispatch<xdg_surface::XdgSurface, ()> for Client {
		fn event(
			state: &mut Self,
			_: &xdg_surface::XdgSurface,
			event: xdg_surface::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let xdg_surface::Event::Configure { serial } = event {
				state.configures += 1;
				state.unacked = Some(serial);
			}
		}
	}
	impl wayland_client::Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
		fn event(
			state: &mut Self,
			_: &xdg_toplevel::XdgToplevel,
			event: xdg_toplevel::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let xdg_toplevel::Event::Configure { width, height, .. } = event
				&& width > 0
				&& height > 0
			{
				state.proposed = (width, height);
			}
		}
	}
	impl wayland_client::Dispatch<wl_pointer::WlPointer, ()> for Client {
		fn event(
			state: &mut Self,
			_: &wl_pointer::WlPointer,
			event: wl_pointer::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			match event {
				wl_pointer::Event::Enter {
					surface,
					surface_x,
					surface_y,
					..
				} => {
					state.pointer_surface = Some(surface);
					state.pointer_position = (surface_x, surface_y);
				},
				wl_pointer::Event::Motion {
					surface_x, surface_y, ..
				} => {
					state.pointer_position = (surface_x, surface_y);
				},
				wl_pointer::Event::Leave { .. } => state.pointer_surface = None,
				_ => {},
			}
		}
	}
	wayland_client::delegate_noop!(Client: ignore wl_seat::WlSeat);
	wayland_client::delegate_noop!(Client: ignore wl_compositor::WlCompositor);
	wayland_client::delegate_noop!(Client: ignore wl_surface::WlSurface);
	wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
	wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
	wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);
	wayland_client::delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
	wayland_client::delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
	wayland_client::delegate_noop!(Client: ignore wp_viewporter::WpViewporter);
	wayland_client::delegate_noop!(Client: ignore wp_viewport::WpViewport);
}

/// A native toplevel that keeps its own size (a windowed app under Wine's
/// Wayland driver, which ignores a configure size without
/// maximized/fullscreen/tiled/resizing state) must not be answered with a
/// configure on every commit, while one that ignored only the initial size
/// (wlroots' wayland backend) still adopts the output size.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn toplevel_ignoring_the_configure_size_gets_bounded_configures() {
	use std::os::fd::AsFd;
	use wayland_client::protocol::{wl_buffer, wl_shm};

	use native_toplevel_client::Client;

	const OWN: (i32, i32) = (1000, 600);
	const COMMITS: usize = 100;
	// Initial configure, the one answer to a mismatch, and a few
	// focus/activation changes; the old storm sent one per commit.
	const MAX_CONFIGURES: usize = 6;

	let (stop, _handles, launched) = launch();
	let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
		.join(&launched.ready().display.wayland_display);
	// Returns the configures received and the size of the last commit.
	let run = |adopt_after_first: bool| -> (usize, (i32, i32)) {
		let wayland =
			wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(&socket).unwrap()).unwrap();
		let mut queue = wayland.new_event_queue();
		let qh = queue.handle();
		wayland.display().get_registry(&qh, ());
		let mut client = Client::default();
		queue.roundtrip(&mut client).unwrap();
		let surface = client
			.compositor
			.as_ref()
			.expect("wl_compositor")
			.create_surface(&qh, ());
		let xdg = client
			.wm_base
			.as_ref()
			.expect("xdg_wm_base")
			.get_xdg_surface(&surface, &qh, ());
		let _toplevel = xdg.get_toplevel(&qh, ());
		surface.commit();
		queue.roundtrip(&mut client).unwrap();

		let bytes = i32::from(WIDTH).max(OWN.0) * i32::from(HEIGHT).max(OWN.1) * 4;
		let file = tempfile::tempfile().unwrap();
		file.set_len(bytes as u64).unwrap();
		let pool = client
			.shm
			.as_ref()
			.expect("wl_shm")
			.create_pool(file.as_fd(), bytes, &qh, ());
		let mut buffer: Option<(wl_buffer::WlBuffer, (i32, i32))> = None;
		let mut drawn = OWN;
		for _ in 0..COMMITS {
			if let Some(serial) = client.unacked.take() {
				xdg.ack_configure(serial);
			}
			drawn = if adopt_after_first && client.configures > 1 {
				client.proposed
			} else {
				OWN
			};
			if buffer.as_ref().is_none_or(|(_, size)| *size != drawn) {
				let next = pool.create_buffer(0, drawn.0, drawn.1, drawn.0 * 4, wl_shm::Format::Argb8888, &qh, ());
				buffer = Some((next, drawn));
			}
			surface.attach(buffer.as_ref().map(|(b, _)| b), 0, 0);
			surface.damage(0, 0, drawn.0, drawn.1);
			surface.commit();
			queue.roundtrip(&mut client).unwrap();
		}
		(client.configures, drawn)
	};

	let (configures, drawn) = run(false);
	assert_eq!(drawn, OWN);
	assert!(
		configures <= MAX_CONFIGURES,
		"{configures} configures over {COMMITS} commits for a client that keeps its own size"
	);
	let (configures, drawn) = run(true);
	assert_eq!(
		drawn,
		(i32::from(WIDTH), i32::from(HEIGHT)),
		"a client that dropped the initial size adopts the output size"
	);
	assert!(configures <= MAX_CONFIGURES, "{configures} configures");
	shut_down(stop);
}

/// A mode change can configure a smaller window while its committed buffer
/// still has the old extent. The picture fills the output whether it still
/// fills that buffer or a subsurface already fills the configured bounds.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn native_toplevel_resize_preserves_the_edges_of_a_retained_buffer() {
	check_native_live_resize(&[(1920, 1080), (1536, 864), (1280, 720), (1920, 1080)]);
	check_native_live_resize(&[(1920, 1200), (1536, 960), (1230, 768), (1152, 720), (1920, 1200)]);
}

fn check_native_live_resize(modes: &[(i32, i32)]) {
	use std::io::Write;
	use std::os::fd::AsFd;
	use wayland_client::protocol::wl_shm;

	use crate::session::capture::input::CaptureInputEvent;
	use crate::session::capture::{CapturePacing, OutputMode};
	use native_toplevel_client::Client;

	let (source_width, source_height) = modes[0];
	const COLORS: [[u8; 3]; 4] = [[224, 32, 32], [32, 224, 32], [32, 32, 224], [224, 224, 32]];
	let (stop, handles, mut launched) = launch_at(source_width as u32, source_height as u32);
	let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
		.join(&launched.ready().display.wayland_display);
	let wayland =
		wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
	let mut queue = wayland.new_event_queue();
	let qh = queue.handle();
	wayland.display().get_registry(&qh, ());
	let mut client = Client::default();
	queue.roundtrip(&mut client).unwrap();
	let _pointer = client.seat.as_ref().unwrap().get_pointer(&qh, ());
	let surface = client.compositor.as_ref().unwrap().create_surface(&qh, ());
	let xdg = client.wm_base.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
	let _toplevel = xdg.get_toplevel(&qh, ());
	surface.commit();
	queue.roundtrip(&mut client).unwrap();

	let mut pattern = Vec::new();
	for y in 0..source_height {
		for x in 0..source_width {
			let [r, g, b] = COLORS[2 * usize::from(y >= source_height / 2) + usize::from(x >= source_width / 2)];
			pattern.extend_from_slice(&u32::from_be_bytes([255, r, g, b]).to_ne_bytes());
		}
	}
	let mut file = tempfile::tempfile().unwrap();
	file.write_all(&pattern).unwrap();
	file.write_all(&vec![0xff; pattern.len()]).unwrap();
	file.set_len((pattern.len() * 3) as u64).unwrap();
	let pool = client
		.shm
		.as_ref()
		.unwrap()
		.create_pool(file.as_fd(), (pattern.len() * 3) as i32, &qh, ());
	let buffer = pool.create_buffer(
		0,
		source_width,
		source_height,
		source_width * 4,
		wl_shm::Format::Xrgb8888,
		&qh,
		(),
	);

	let placeholder = pool.create_buffer(
		(pattern.len() * 2) as i32,
		source_width,
		source_height,
		source_width * 4,
		wl_shm::Format::Argb8888,
		&qh,
		(),
	);
	let backdrop = pool.create_buffer(
		pattern.len() as i32,
		source_width,
		source_height,
		source_width * 4,
		wl_shm::Format::Xrgb8888,
		&qh,
		(),
	);

	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap();
	let mut reader = FrameReader::new();
	for shell in [None, Some(&placeholder), Some(&backdrop)] {
		let layered = shell.is_some();
		let subsurface = layered.then(|| {
			let child = client.compositor.as_ref().unwrap().create_surface(&qh, ());
			let role = client
				.subcompositor
				.as_ref()
				.unwrap()
				.get_subsurface(&child, &surface, &qh, ());
			let viewport = client.viewporter.as_ref().unwrap().get_viewport(&child, &qh, ());
			(child, viewport, role)
		});
		for (step, (width, height)) in modes.iter().copied().enumerate() {
			let points = [(8, 8), (width - 9, 8), (8, height - 9), (width - 9, height - 9)];
			let expected = points.into_iter().zip(COLORS).collect::<Vec<_>>();
			let extent = (width as u32, height as u32);
			runtime
				.block_on(launched.reconfigure(OutputMode {
					width: width as u32,
					height: height as u32,
					refresh_rate: 60,
					hdr: false,
					capture_pacing: CapturePacing::Fixed,
					auto_hdr_output: Default::default(),
					output_luminance: None,
				}))
				.unwrap();
			if layered && step > 0 {
				assert_eq!(
					reader.shows_at(&handles.frames, Some(extent), &expected),
					Ok(()),
					"awaiting configure at {width}x{height}"
				);
			}
			queue.roundtrip(&mut client).unwrap();
			assert_eq!(client.proposed, (width, height));
			if let Some(serial) = client.unacked.take() {
				xdg.ack_configure(serial);
			}
			xdg.set_window_geometry(0, 0, width, height);
			if let Some((child, viewport, _)) = &subsurface {
				if step > 0 {
					surface.commit();
					queue.roundtrip(&mut client).unwrap();
					assert_eq!(
						reader.shows_at(&handles.frames, Some(extent), &expected),
						Ok(()),
						"awaiting subsurface at {width}x{height}"
					);
				}
				viewport.set_destination(width, height);
				child.attach(Some(&buffer), 0, 0);
				child.damage_buffer(0, 0, source_width, source_height);
				child.commit();
				surface.attach(shell, 0, 0);
			} else {
				surface.attach(Some(&buffer), 0, 0);
			}
			surface.damage_buffer(0, 0, source_width, source_height);
			surface.commit();
			queue.roundtrip(&mut client).unwrap();
			assert_eq!(
				reader.shows_at(&handles.frames, Some(extent), &expected),
				Ok(()),
				"subsurface={layered} {width}x{height}"
			);
			if width * source_height == height * source_width {
				let edges = [(0, 0), (width - 1, 0), (0, height - 1), (width - 1, height - 1)];
				let expected = edges.into_iter().zip(COLORS).collect::<Vec<_>>();
				assert_eq!(
					reader.shows_at(&handles.frames, Some(extent), &expected),
					Ok(()),
					"{width}x{height} edges"
				);
			}
			let target = subsurface.as_ref().map_or(&surface, |(child, _, _)| child);
			let expected_position = |x, y| {
				if layered {
					(f64::from(x), f64::from(y))
				} else {
					let scale =
						(f64::from(width) / f64::from(source_width)).min(f64::from(height) / f64::from(source_height));
					(
						(f64::from(x) - (f64::from(width) - f64::from(source_width) * scale) / 2.0) / scale,
						(f64::from(y) - (f64::from(height) - f64::from(source_height) * scale) / 2.0) / scale,
					)
				}
			};
			let mut check_pointer = |event: &dyn Fn() -> CaptureInputEvent, (expected_x, expected_y): (f64, f64)| {
				assert!(
					wait_until(|| {
						handles.input.send(event()).unwrap();
						queue.roundtrip(&mut client).unwrap();
						client.pointer_surface.as_ref() == Some(target)
							&& (client.pointer_position.0 - expected_x).abs() <= 1.0
							&& (client.pointer_position.1 - expected_y).abs() <= 1.0
					}),
					"subsurface={layered} {width}x{height}: pointer={:?}, expected ({expected_x}, {expected_y})",
					client.pointer_position
				);
			};
			// Also where rounding leaves a bar beside a retained picture.
			check_pointer(
				&|| CaptureInputEvent::MouseMoveAbsolute {
					x: 0,
					y: 0,
					screen_width: width as i16,
					screen_height: height as i16,
				},
				(0.0, 0.0),
			);
			let (x, y) = (width * 9 / 10, height * 9 / 10);
			check_pointer(
				&|| CaptureInputEvent::MouseMoveAbsolute {
					x: x as i16,
					y: y as i16,
					screen_width: width as i16,
					screen_height: height as i16,
				},
				expected_position(x, y),
			);
			check_pointer(
				&|| CaptureInputEvent::MouseMoveRelative { dx: 500, dy: 500 },
				expected_position(width - 1, height - 1),
			);
		}
		if let Some((child, viewport, role)) = subsurface {
			viewport.destroy();
			role.destroy();
			child.destroy();
			surface.commit();
			queue.roundtrip(&mut client).unwrap();
		}
	}

	drop(wayland);
	shut_down(stop);
}

#[allow(dead_code, unused_imports, non_upper_case_globals, clippy::all)]
mod input_method_client {
	use wayland_client;
	use wayland_client::protocol::*;
	pub mod __interfaces {
		use wayland_client::backend as wayland_backend;
		use wayland_client::protocol::__interfaces::*;
		wayland_scanner::generate_interfaces!("protocols/gamescope-input-method.xml");
	}
	use self::__interfaces::*;
	wayland_scanner::generate_client_code!("protocols/gamescope-input-method.xml");
}

/// Steam's on-screen keyboard commits text through the gamescope input
/// method. It must arrive as key presses of the seat's keymap without
/// a single `MappingNotify`, which makes Wine rebuild its keyboard tables
/// (the per-key game stutter of Steam's XTest fallback).
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn steam_input_method_types_without_keymap_changes() {
	use input_method_client::gamescope_input_method::{self as ime, GamescopeInputMethod};
	use input_method_client::gamescope_input_method_manager::GamescopeInputMethodManager;
	use wayland_client::protocol::{wl_registry, wl_seat};
	use x11rb::protocol::Event;
	use x11rb::protocol::xproto::ChangeWindowAttributesAux;

	#[derive(Default)]
	struct Client {
		manager: Option<GamescopeInputMethodManager>,
		seat: Option<wl_seat::WlSeat>,
		serial: Option<u32>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
		fn event(
			state: &mut Self,
			registry: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &wayland_client::Connection,
			qh: &wayland_client::QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global {
				name,
				interface,
				version,
			} = event
			{
				match interface.as_str() {
					"gamescope_input_method_manager" => {
						state.manager = Some(registry.bind(name, version.min(2), qh, ()));
					},
					"wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
					_ => {},
				}
			}
		}
	}
	impl wayland_client::Dispatch<GamescopeInputMethod, ()> for Client {
		fn event(
			state: &mut Self,
			_: &GamescopeInputMethod,
			event: ime::Event,
			_: &(),
			_: &wayland_client::Connection,
			_: &wayland_client::QueueHandle<Self>,
		) {
			if let ime::Event::Done { serial } = event {
				state.serial = Some(serial);
			}
		}
	}
	wayland_client::delegate_noop!(Client: ignore wl_seat::WlSeat);
	wayland_client::delegate_noop!(Client: ignore GamescopeInputMethodManager);

	let (stop, handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	conn.change_window_attributes(game, &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS))
		.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
	));

	let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
		.join(&launched.ready().display.wayland_display);
	let wayland =
		wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
	let mut queue = wayland.new_event_queue();
	let qh = queue.handle();
	wayland.display().get_registry(&qh, ());
	let mut client = Client::default();
	queue.roundtrip(&mut client).unwrap();
	let manager = client
		.manager
		.clone()
		.expect("gamescope_input_method_manager is advertised");
	let input_method = manager.create_input_method(client.seat.as_ref().unwrap(), &qh, ());
	queue.roundtrip(&mut client).unwrap();
	let serial = client.serial.expect("done serial");
	// Xwayland remaps its core keyboard once, on the first key it receives
	// from any source. Type one ordinary key first; only the commit is measured.
	let drain = |millis: u64| {
		let until = std::time::Instant::now() + std::time::Duration::from_millis(millis);
		while std::time::Instant::now() < until {
			if conn.poll_for_event().unwrap().is_none() {
				std::thread::sleep(std::time::Duration::from_millis(10));
			}
		}
	};
	for event in [
		crate::session::capture::input::CaptureInputEvent::KeyDown { keycode: 2 },
		crate::session::capture::input::CaptureInputEvent::KeyUp { keycode: 2 },
	] {
		handles.input.send(event).unwrap();
	}
	drain(500);
	input_method.set_string("aZ".into());
	input_method.set_action(ime::Action::DeleteLeft);
	input_method.commit(serial);
	queue.roundtrip(&mut client).unwrap();

	let min_keycode = conn.setup().min_keycode;
	let max_keycode = conn.setup().max_keycode;
	let mapping = conn
		.get_keyboard_mapping(min_keycode, max_keycode - min_keycode + 1)
		.unwrap()
		.reply()
		.unwrap();
	let keysym = |keycode: u8, shifted: bool| {
		let per = usize::from(mapping.keysyms_per_keycode);
		mapping.keysyms[usize::from(keycode - min_keycode) * per + usize::from(shifted)]
	};
	let mut typed = Vec::new();
	let mut mapping_notifies = 0;
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
	// X keycode of Shift_L (evdev 42 + 8), pressed around the capital.
	const SHIFT: u8 = 50;
	while std::time::Instant::now() < deadline && typed.len() < 3 {
		match conn.poll_for_event().unwrap() {
			Some(Event::KeyPress(press)) if press.detail == SHIFT => {},
			Some(Event::KeyPress(press)) => {
				let shifted = u16::from(press.state) & u16::from(x11rb::protocol::xproto::KeyButMask::SHIFT) != 0;
				typed.push(keysym(press.detail, shifted));
			},
			Some(Event::MappingNotify(_)) => mapping_notifies += 1,
			Some(_) => {},
			None => std::thread::sleep(std::time::Duration::from_millis(10)),
		}
	}
	// a, Z (Shift held), BackSpace.
	assert_eq!(typed, [0x61, 0x5a, 0xff08], "typed keysyms");
	assert_eq!(mapping_notifies, 0, "the input method must not change the keymap");
	drop(input_method);
	drop(conn);
	shut_down(stop);
}

/// A pen draws in X programs: a stroke is one press, and its roll is an axis of
/// the tablet.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_pen_and_its_barrel_roll_reach_applications() {
	use crate::session::capture::input::CaptureInputEvent;
	use x11rb::protocol::Event;
	use x11rb::protocol::xinput::{ConnectionExt as _, Device, DeviceClassData};
	use x11rb::protocol::xproto::ChangeWindowAttributesAux;

	/// XWayland's axis for the rotation, in steps of a fifth of a degree.
	const ROTATION_AXIS: u16 = 5;
	let (stop, handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
	));
	conn.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
	let buttons = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
	conn.change_window_attributes(game, &ChangeWindowAttributesAux::new().event_mask(buttons))
		.unwrap();
	conn.flush().unwrap();
	let draw = |event_kind: u8, x: f32, barrel_roll: Option<u16>| {
		handles
			.input
			.send(CaptureInputEvent::Pen {
				event_kind,
				tool_kind: 1,
				buttons: 0,
				x,
				y: 0.5,
				pressure_or_distance: 0.5,
				rotation: 0,
				tilt: 10,
				barrel_roll,
			})
			.unwrap();
	};
	// The stylus' rotation in steps.
	let rotation = || {
		let devices = conn.xinput_xi_query_device(Device::ALL).unwrap().reply().unwrap().infos;
		devices
			.iter()
			.filter(|device| String::from_utf8_lossy(&device.name).contains("stylus"))
			.flat_map(|device| &device.classes)
			.find_map(|class| match &class.data {
				DeviceClassData::Valuator(axis) if axis.number == ROTATION_AXIS => Some(axis.value.integral),
				_ => None,
			})
	};
	draw(1, 0.4, Some(0));
	draw(3, 0.5, Some(0));
	assert!(wait_until(|| rotation().is_some()));
	std::thread::sleep(std::time::Duration::from_millis(100));
	let neutral = rotation().unwrap();
	// XWayland rounds.
	let turned = |steps: i32| (steps.abs() - 90 * 5).abs() <= 1;
	draw(3, 0.6, Some(90));
	assert!(
		wait_until(|| turned(rotation().unwrap() - neutral)),
		"{neutral} -> {:?}",
		rotation()
	);
	// A pen that stops telling it keeps the last.
	draw(3, 0.7, None);
	std::thread::sleep(std::time::Duration::from_millis(100));
	assert!(turned(rotation().unwrap() - neutral));

	draw(2, 0.7, None);
	draw(1, 0.3, None);
	draw(2, 0.3, None);
	std::thread::sleep(std::time::Duration::from_millis(100));
	conn.get_input_focus().unwrap().reply().unwrap();
	let strokes: Vec<bool> = std::iter::from_fn(|| conn.poll_for_event().unwrap())
		.filter_map(|event| match event {
			Event::ButtonPress(_) => Some(true),
			Event::ButtonRelease(_) => Some(false),
			_ => None,
		})
		.collect();
	assert_eq!(strokes, [true, false, true, false]);
	drop(conn);
	shut_down(stop);
}

/// With `layout = "client"`, X programs (Wine among them) see the layout of the
/// client's keyboard, are told once per change, and get the host's back.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn the_keymap_follows_the_clients_keyboard() {
	use crate::session::capture::input::{CaptureInputEvent, KeyboardLayout};
	use x11rb::protocol::Event;
	use x11rb::protocol::xproto::ChangeWindowAttributesAux;

	// X keycode of evdev KEY_Y (21 + 8).
	const Y: u8 = 29;
	let config = CompositorConfig {
		steam_mode: true,
		keyboard: super::KeyboardConfig {
			layout: "client".into(),
			..Default::default()
		},
		..Default::default()
	};
	let (stop, handles, launched, _) = launch_configured(WIDTH.into(), HEIGHT.into(), config);
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	conn.change_window_attributes(game, &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS))
		.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
	));
	let keysym = || conn.get_keyboard_mapping(Y, 1).unwrap().reply().unwrap().keysyms[0];
	let changes = || {
		conn.get_input_focus().unwrap().reply().unwrap();
		std::iter::from_fn(|| conn.poll_for_event().unwrap())
			.filter(|event| matches!(event, Event::MappingNotify(_)))
			.count()
	};
	let send = |layout: Option<KeyboardLayout>| handles.input.send(CaptureInputEvent::KeyboardLayout(layout)).unwrap();
	// Which one that is depends on the host; the two below differ from each other.
	let own = keysym();
	let (de, us) = (KeyboardLayout::new("de", ""), KeyboardLayout::new("us", ""));
	send(Some(de.clone()));
	assert!(wait_until(|| keysym() == u32::from(b'z')));
	send(Some(us));
	assert!(wait_until(|| keysym() == u32::from(b'y')));
	send(Some(KeyboardLayout::new("nosuchlayout", "")));
	send(Some(de.clone()));
	assert!(
		wait_until(|| keysym() == u32::from(b'z')),
		"an unknown layout does no harm"
	);
	std::thread::sleep(std::time::Duration::from_millis(100));
	changes();
	send(Some(de));
	std::thread::sleep(std::time::Duration::from_millis(100));
	assert_eq!(changes(), 0, "the same layout again");
	send(None);
	assert!(wait_until(|| keysym() == own));
	drop(conn);
	shut_down(stop);
}

/// A keyboard/mouse a sandboxed remapper creates through the uinput proxy
/// reaches the focused window through the seat. A key the remapper and the
/// client both hold stays down until the last of them lets go, and
/// removing the device releases what it held.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn sandbox_keyboard_and_pointer_reach_the_focused_window() {
	use crate::session::capture::input::{
		CaptureInputEvent, SandboxInputEvent, SandboxInputMessage, SandboxInputQueue,
	};
	use x11rb::protocol::Event;
	use x11rb::protocol::xproto::{AutoRepeatMode, ChangeKeyboardControlAux, ChangeWindowAttributesAux};

	// X keycode of evdev KEY_W (17 + 8).
	const W: u8 = 25;
	let (stop, handles, launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	// The test reads the X key state while W is held: no autorepeat.
	conn.change_keyboard_control(&ChangeKeyboardControlAux::new().auto_repeat_mode(AutoRepeatMode::OFF))
		.unwrap();
	let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
	conn.change_window_attributes(
		game,
		&ChangeWindowAttributesAux::new()
			.event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION),
	)
	.unwrap();
	conn.flush().unwrap();
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
	));
	let w_down = || {
		let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
		keys[usize::from(W / 8)] & (1 << (W % 8)) != 0
	};
	let queue = SandboxInputQueue::default();
	let deliver = |message| {
		if queue.push(message) {
			handles
				.input
				.send(CaptureInputEvent::SandboxInputReady(queue.clone()))
				.unwrap();
		}
	};

	deliver(SandboxInputMessage::Frame {
		device: 1,
		events: vec![
			SandboxInputEvent::Key {
				code: 17,
				pressed: true,
			},
			SandboxInputEvent::Relative { dx: 40, dy: 20 },
			SandboxInputEvent::Button {
				code: 0x110,
				pressed: true,
			},
			SandboxInputEvent::Button {
				code: 0x110,
				pressed: false,
			},
			SandboxInputEvent::Scroll {
				horizontal: false,
				amount: -120,
			},
		],
	});
	let (mut pressed, mut motion, mut buttons) = (Vec::new(), false, Vec::new());
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
	while std::time::Instant::now() < deadline && !(pressed.contains(&W) && motion && buttons.len() >= 2) {
		match conn.poll_for_event().unwrap() {
			Some(Event::KeyPress(press)) => pressed.push(press.detail),
			Some(Event::MotionNotify(_)) => motion = true,
			Some(Event::ButtonPress(press)) => buttons.push(press.detail),
			Some(_) => {},
			None => std::thread::sleep(std::time::Duration::from_millis(10)),
		}
	}
	assert!(
		pressed.contains(&W),
		"the sandbox key press reaches the window: {pressed:?}"
	);
	assert!(motion, "relative motion reaches the window");
	// Left button, then scroll down (X button 5).
	assert_eq!(buttons, [1, 5], "button and wheel reach the window");
	assert!(wait_until(w_down));

	// The client presses and releases the same key: the sandbox still holds it.
	handles.input.send(CaptureInputEvent::KeyDown { keycode: 17 }).unwrap();
	handles.input.send(CaptureInputEvent::KeyUp { keycode: 17 }).unwrap();
	std::thread::sleep(std::time::Duration::from_millis(300));
	assert!(w_down(), "a key still held by the sandbox device stays down");

	// The remapper goes away (killed, device destroyed): its key is released.
	deliver(SandboxInputMessage::Removed { device: 1 });
	assert!(wait_until(|| !w_down()), "removing the device releases its key");
	drop(conn);
	shut_down(stop);
}

/// The pointer as a client that draws it gets it: out of the frames, with the
/// application's image, hidden when the application hides it, confined where it
/// is grabbed, and counted when the application puts it back.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_client_that_draws_the_pointer_follows_the_application() {
	use crate::session::capture::cursor::{CursorShape, CursorView};
	use crate::session::capture::input::CaptureInputEvent;
	use x11rb::protocol::xproto::{ChangeWindowAttributesAux, GrabMode};

	let (stop, handles, mut launched) = launch();
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	// A windowed game, placed by itself after mapping, as Wine does.
	let (left, top, width, height) = (200u16, 100u16, 640u16, 400u16);
	let game = conn.generate_id().unwrap();
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		game,
		root,
		0,
		0,
		width,
		height,
		0,
		WindowClass::INPUT_OUTPUT,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().background_pixel(0),
	)
	.unwrap();
	set_cardinal(&conn, game, b"STEAM_GAME", 219990);
	conn.map_window(game).unwrap();
	let place = x11rb::protocol::xproto::ConfigureWindowAux::new()
		.x(i32::from(left))
		.y(i32::from(top));
	conn.configure_window(game, &place).unwrap();
	conn.flush().unwrap();
	assert!(wait_until(
		|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
	));
	// A 16x16 red square with its hotspot at (3, 5), and the empty image that
	// Wine hides the pointer with.
	let cursor = |visible: bool| {
		let pixmap = conn.generate_id().unwrap();
		conn.create_pixmap(1, pixmap, root, 16, 16).unwrap();
		let gc = conn.generate_id().unwrap();
		conn.create_gc(
			gc,
			pixmap,
			&x11rb::protocol::xproto::CreateGCAux::new().foreground(u32::from(visible)),
		)
		.unwrap();
		let whole = x11rb::protocol::xproto::Rectangle {
			x: 0,
			y: 0,
			width: 16,
			height: 16,
		};
		conn.poly_fill_rectangle(pixmap, gc, &[whole]).unwrap();
		let cursor = conn.generate_id().unwrap();
		conn.create_cursor(cursor, pixmap, pixmap, u16::MAX, 0, 0, 0, 0, 0, 3, 5)
			.unwrap();
		cursor
	};
	let (red, empty) = (cursor(true), cursor(false));
	let show = |cursor| {
		conn.change_window_attributes(game, &ChangeWindowAttributesAux::new().cursor(cursor))
			.unwrap();
		conn.flush().unwrap();
	};
	let endpoint = handles.cursor.as_ref().expect("Game Mode separates its pointer");
	let view = || endpoint.view.borrow().clone();
	let move_to = |x: i16, y: i16| {
		let (screen_width, screen_height) = (WIDTH as i16, HEIGHT as i16);
		let event = CaptureInputEvent::MouseMoveAbsolute {
			x,
			y,
			screen_width,
			screen_height,
		};
		handles.input.send(event).unwrap();
	};
	let normalized = |at: u16, length: u16| (u32::from(at) * 65535).div_ceil(u32::from(length) - 1) as u16;
	let near = |a: u16, b: u16| a.abs_diff(b) <= 60;
	show(red);
	move_to(640, 360);
	// XWayland sends a new image only once the previous one's frame callback
	// came, so this also needs the pointer's surface to get callbacks.
	FrameReader::new()
		.shows(&handles.frames, &[((642, 360), [255, 0, 0])])
		.unwrap_or_else(|colors| panic!("the frames show another pointer: {colors:?}"));
	assert_eq!(view(), None, "nobody asked");

	endpoint
		.separate
		.send(Some(crate::session::capture::cursor::SeparationId::new()))
		.unwrap();
	let shows_red = |view: Option<CursorView>| {
		view.is_some_and(|view| {
			let CursorShape::Image(image) = &view.shape else {
				return false;
			};
			view.visible
				&& (image.width, image.height, image.hotspot) == (16, 16, (3, 5))
				&& image.rgba.starts_with(&[255, 0, 0, 255])
				&& near(view.position.0, normalized(640, WIDTH))
				&& near(view.position.1, normalized(360, HEIGHT))
				&& view.clip.is_none()
		})
	};
	assert!(wait_until(|| shows_red(view())), "{:?}", view());
	// The window is black; the pointer would be red at this point.
	FrameReader::new()
		.shows(&handles.frames, &[((642, 360), [0, 0, 0])])
		.unwrap_or_else(|colors| panic!("the frames still show the pointer: {colors:?}"));

	// The game keeps the pointer inside its window.
	let grab = conn
		.grab_pointer(
			true,
			game,
			EventMask::POINTER_MOTION,
			GrabMode::ASYNC,
			GrabMode::ASYNC,
			game,
			x11rb::NONE,
			x11rb::CURRENT_TIME,
		)
		.unwrap()
		.reply()
		.unwrap();
	assert_eq!(grab.status, x11rb::protocol::xproto::GrabStatus::SUCCESS);
	let area = [
		normalized(left, WIDTH),
		normalized(top, HEIGHT),
		normalized(left + width - 1, WIDTH),
		normalized(top + height - 1, HEIGHT),
	];
	let confined = |view: Option<CursorView>| {
		view.and_then(|view| view.clip)
			.is_some_and(|clip| clip.iter().zip(area).all(|(edge, expected)| near(*edge, expected)))
	};
	assert!(
		wait_until(|| confined(view())),
		"{area:?}, {:?}",
		view().map(|view| view.clip)
	);
	conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
	conn.flush().unwrap();
	assert!(
		wait_until(|| view().is_some_and(|view| view.clip.is_none())),
		"{:?}",
		view()
	);

	// Hidden, then put back in the middle as a game does with mouse look.
	show(empty);
	assert!(wait_until(|| view().is_some_and(|view| !view.visible)), "{:?}", view());
	let warps = view().unwrap().warps;
	for _ in 0..3 {
		conn.warp_pointer(x11rb::NONE, game, 0, 0, 0, 0, 320, 200).unwrap();
		conn.flush().unwrap();
		std::thread::sleep(std::time::Duration::from_millis(50));
	}
	assert!(
		wait_until(|| view().is_some_and(|view| view.warps > warps)),
		"{:?}",
		view()
	);
	show(red);
	assert!(wait_until(|| view().is_some_and(|view| view.visible)), "{:?}", view());

	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap();
	let mut resize = |width, height| {
		runtime
			.block_on(launched.reconfigure(crate::session::capture::OutputMode {
				width,
				height,
				refresh_rate: 60,
				hdr: false,
				capture_pacing: crate::session::capture::CapturePacing::Fixed,
				auto_hdr_output: Default::default(),
				output_luminance: None,
			}))
			.unwrap();
	};
	let cursor_size = || match view()?.shape {
		CursorShape::Image(image) => Some((image.width, image.height)),
		CursorShape::Default(_) => None,
	};
	resize(960, 540);
	assert!(wait_until(|| cursor_size() == Some((12, 12))), "{:?}", cursor_size());
	resize(WIDTH.into(), HEIGHT.into());
	assert!(wait_until(|| cursor_size() == Some((16, 16))), "{:?}", cursor_size());

	endpoint.separate.send(None).unwrap();
	assert!(wait_until(|| view().is_none()));
	move_to(640, 360);
	FrameReader::new()
		.shows(&handles.frames, &[((642, 360), [255, 0, 0])])
		.unwrap_or_else(|colors| panic!("the frames show the pointer again: {colors:?}"));
	drop(conn);
	shut_down(stop);
}

/// The window in which the player chooses a profile (`session::profile_choice`): what it shows, that the
/// client's input reaches it, that it follows the stream's size, and that every other window is in
/// front of it.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn the_selection_of_a_profile_is_seen_steered_and_gives_way() {
	use crate::session::capture::input::CaptureInputEvent;
	use crate::session::profile_choice::tests::selection;
	use crate::session::profile_choice::{Answer, open};
	const SELECTED: [u8; 3] = [0x33, 0x3d, 0x54];
	const OTHER: [u8; 3] = [0x22, 0x29, 0x38];
	let (stop, handles, mut launched, foreground) = launch_with_foreground(WIDTH.into(), HEIGHT.into());
	let runtime = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
	let selection = selection(&["Alex", "Sam"]);
	open(
		selection.clone(),
		runtime.join(&launched.ready().display.wayland_display),
	)
	.unwrap();
	let mut reader = FrameReader::new();
	let send = |event| handles.input.send(event).unwrap();
	let answer = || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		let wait = async { tokio::time::timeout(std::time::Duration::from_secs(5), selection.answer()).await };
		runtime.block_on(wait).expect("an answer")
	};
	// In the lower corner of each card, beside its text.
	let (alex, sam) = ((390, 505), (680, 505));
	assert_eq!(reader.shows(&handles.frames, &[(alex, SELECTED), (sam, OTHER)]), Ok(()));
	assert!(foreground.borrow().is_none(), "it is no application");

	for keycode in [106, 28] {
		send(CaptureInputEvent::KeyDown { keycode });
		send(CaptureInputEvent::KeyUp { keycode });
	}
	assert_eq!(answer(), Answer::Profile(1, None));
	selection.failed(&crate::session::failure::SessionFailure::new(
		"test",
		"It did not start.",
	));
	let color = |reader: &mut FrameReader| reader.next(&handles.frames, &[alex], None).map(|colors| colors[0]);
	assert!(
		wait_until(|| color(&mut reader).is_some_and(|color| color != OTHER && color != SELECTED)),
		"the reason takes the place of the cards"
	);
	send(CaptureInputEvent::KeyDown { keycode: 28 });
	send(CaptureInputEvent::KeyUp { keycode: 28 });
	assert_eq!(reader.shows(&handles.frames, &[(alex, OTHER), (sam, SELECTED)]), Ok(()));

	// The client's picture gets another size.
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(launched.reconfigure(crate::session::capture::OutputMode {
			output_luminance: None,
			auto_hdr_output: None,
			width: 1920,
			height: 1080,
			refresh_rate: 60,
			hdr: false,
			capture_pacing: crate::session::capture::CapturePacing::Fixed,
		}))
		.unwrap();
	let larger = |(x, y): (i32, i32)| (x * 3 / 2, y * 3 / 2);
	assert_eq!(
		reader.shows(&handles.frames, &[(larger(alex), OTHER), (larger(sam), SELECTED)]),
		Ok(())
	);

	// A window of something else is in front, whatever it is, and the selection waits behind it.
	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let window = map_fullscreen(&conn, root, &[]);
	assert_eq!(reader.shows(&handles.frames, &[((660, 300), [0; 3])]), Ok(()));
	conn.destroy_window(window).unwrap();
	conn.flush().unwrap();
	assert_eq!(reader.shows(&handles.frames, &[(larger(sam), SELECTED)]), Ok(()));

	// The left half is Alex's side of the picture.
	send(CaptureInputEvent::TouchDown {
		slot: 0,
		x: 0.4,
		y: 0.6,
	});
	send(CaptureInputEvent::TouchUp { slot: 0 });
	assert_eq!(answer(), Answer::Profile(0, None));
	selection.starting();
	let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
	assert!(
		wait_until(|| std::sync::Arc::strong_count(&selection) == 1),
		"it closes once the application has a window"
	);
	conn.destroy_window(steam).unwrap();
	drop(conn);
	shut_down(stop);
}

/// In an HDR stream the selection looks as any other window without HDR does.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn the_selection_of_a_profile_is_sdr_in_an_hdr_stream() {
	use crate::session::profile_choice::open;
	use crate::session::profile_choice::tests::selection;
	const SELECTED: [u8; 3] = [0x33, 0x3d, 0x54];
	let config = CompositorConfig {
		steam_mode: true,
		hdr: true,
		..Default::default()
	};
	let (stop, handles, launched, _) = launch_in(WIDTH.into(), HEIGHT.into(), true, config);
	assert!(launched.ready().capabilities.hdr(), "this GPU has no HDR to test");
	let runtime = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
	let socket = runtime.join(&launched.ready().display.wayland_display);
	open(selection(&["Alex", "Sam"]), socket).unwrap();
	let mut reader = FrameReader::new();
	let card = (390, 505);
	let mut color = || reader.next(&handles.frames, &[card], None).map(|colors| colors[0]);
	let mut own = [0; 3];
	assert!(wait_until(|| {
		own = color().unwrap_or_default();
		own != [0; 3]
	}));

	let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
	let root = conn.setup().roots[screen_num].root;
	let window = map_fullscreen(&conn, root, &[]);
	let [red, green, blue] = SELECTED.map(u32::from);
	let pixel =
		x11rb::protocol::xproto::ChangeWindowAttributesAux::new().background_pixel(red << 16 | green << 8 | blue);
	conn.change_window_attributes(window, &pixel).unwrap();
	let mut other = own;
	// Black first, until it is drawn again in its color.
	assert!(wait_until(|| color().is_some_and(|color| color == [0; 3])));
	conn.clear_area(false, window, 0, 0, 0, 0).unwrap();
	conn.flush().unwrap();
	let same = wait_until(|| {
		other = color().unwrap_or(other);
		other.iter().zip(own).all(|(other, own)| other.abs_diff(own) <= 3)
	});
	assert!(same, "{other:?} and {own:?}");
	drop(conn);
	shut_down(stop);
}
