//! Starts and stops XWayland and the processes of the session.

use std::sync::mpsc;

use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::wayland_server::{Client, DisplayHandle};
use smithay::xwayland::{X11Wm, XWayland};

use super::MoonshineCompositor;
use crate::session::compositor::x11_focus::X11Focus;
use crate::session::compositor::xwayland_process::OwnedChild;
use crate::session::compositor::{CompositorReady, StartError};
use crate::session::x11_display::HeldName;

/// The X displays that a session may take.
const DISPLAYS: std::ops::Range<u32> = 0..33;

/// The session's XWayland server and the compositor's connections to it.
pub(crate) struct XWaylandSession {
	pub wm: Option<X11Wm>,
	/// Set by `XwmHandler::disconnected` once Smithay's X11 event source has
	/// observed the WM connection close (XWayland exited) and removed itself.
	pub(in crate::session::compositor) wm_disconnected: bool,
	/// Process, Wayland client and event source. Full teardown terminates them
	/// explicitly; see [`MoonshineCompositor::terminate_xwayland`].
	pub(in crate::session::compositor) process: Option<OwnedChild>,
	client: Option<Client>,
	source: Option<RegistrationToken>,
	/// The display's abstract socket name, held while the server runs.
	name: Option<HeldName>,
	/// Tells the session thread the display number once XWayland is ready.
	ready_tx: Option<mpsc::SyncSender<CompositorReady>>,
	/// Connection for reading root window properties, used for Steam's focus
	/// control properties.
	pub focus: Option<X11Focus>,
	/// The root-window `PropertyNotify` source that watches those properties.
	focus_source: Option<RegistrationToken>,
}

impl XWaylandSession {
	pub(super) fn new(ready_tx: mpsc::SyncSender<CompositorReady>) -> Self {
		Self {
			wm: None,
			wm_disconnected: false,
			process: None,
			client: None,
			source: None,
			name: None,
			ready_tx: Some(ready_tx),
			focus: None,
			focus_source: None,
		}
	}

	/// Whether a connection to the X server broke. Without them there is no window management, so the
	/// session ends.
	pub(in crate::session::compositor) fn connection_lost(&self) -> bool {
		self.wm_disconnected || self.focus.as_ref().is_some_and(X11Focus::is_lost)
	}
}

/// A new, empty file at `path`, in the place of what was there. It is never opened: that could be a pipe
/// that nobody reads, or a link to another file.
fn new_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
	match std::fs::remove_file(path) {
		Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
		_ => {},
	}
	std::fs::File::options().write(true).create_new(true).open(path)
}

/// Whether Smithay can look at the lock file of `display` in `folder`. An application that shares the
/// host's `/tmp` may have left something else there, and opening a pipe would never return.
fn lock_file_can_be_read(folder: &std::path::Path, display: u32) -> bool {
	std::fs::symlink_metadata(folder.join(format!(".X{display}-lock"))).map_or(true, |found| found.is_file())
}

/// `start` with the first free display. It fails with `AddrInUse` for one that is not.
fn on_free_display<T>(
	locks: &std::path::Path,
	mut start: impl FnMut(u32) -> std::io::Result<T>,
) -> Result<T, StartError> {
	for display in DISPLAYS.filter(|display| lock_file_can_be_read(locks, *display)) {
		match start(display) {
			Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {},
			result => return result.map_err(|e| StartError::Other(format!("XWayland did not start: {e}"))),
		}
	}
	Err(StartError::NoDisplay)
}

/// Start XWayland on the first free display, whose abstract socket name the session holds: see
/// [`crate::session::x11_display`]. The server listens at the socket file only.
fn spawn_xwayland(display_handle: &DisplayHandle) -> Result<(HeldName, XWayland, Client), StartError> {
	// XWayland's output, for debugging.
	let log = |name: &str| {
		dirs::runtime_dir()
			.and_then(|runtime| new_file(&runtime.join(name)).ok())
			.map_or_else(std::process::Stdio::null, std::process::Stdio::from)
	};
	on_free_display(std::path::Path::new("/tmp"), |display| {
		let name = HeldName::take(display)?;
		let (xwayland, client) = XWayland::spawn(
			display_handle,
			display,
			std::env::var("MOONSHINE_WAYLAND_DEBUG")
				.ok()
				.map(|_| ("WAYLAND_DEBUG", "1")),
			// Emulate RandR so games can change resolution: without it Xwayland
			// accepts the request but the mode never changes, leaving games
			// stuck. Games launched through wlroots/gamescope get this flag.
			std::iter::once("-force-xrandr-emulation"),
			false,
			log("moonshine-xwayland-stdout.log"),
			log("moonshine-xwayland.log"),
			|_| (),
		)?;
		Ok((name, xwayland, client))
	})
}

impl MoonshineCompositor {
	/// Start the XWayland server so X11 applications can connect.
	///
	/// Spawns the XWayland process and registers it as a calloop
	/// event source. When XWayland signals readiness, the X11 window
	/// manager is started and DISPLAY is set for child processes.
	pub fn start_xwayland(&mut self) -> Result<(), StartError> {
		use smithay::wayland::compositor::CompositorHandler;
		use smithay::xwayland::XWaylandEvent;

		// Log key environment state before spawning.
		tracing::debug!(
			wayland_display = %self.wayland_display,
			xdg_runtime_dir = ?std::env::var("XDG_RUNTIME_DIR"),
			"Spawning XWayland"
		);

		// Smithay forks Xwayland from this thread; the before/after snapshot
		// identifies exactly that child so teardown can own its lifetime.
		let children_before = crate::session::compositor::xwayland_process::thread_children();
		let (name, xwayland, client) = spawn_xwayland(&self.display_handle)?;
		self.x11.name = Some(name);
		self.x11.process = match children_before.and_then(|before| OwnedChild::adopt_new_child(&before, "Xwayland")) {
			Ok(process) => Some(process),
			Err(error) => {
				// Teardown still closes every connection; it just cannot bound
				// or verify the process exit without a pidfd.
				tracing::warn!(%error, "Could not take ownership of the XWayland process; its exit cannot be verified");
				None
			},
		};
		self.x11.client = Some(client.clone());
		tracing::debug!(
			display_number = xwayland.display_number(),
			pid = self.x11.process.as_ref().map(|process| process.pid()),
			"XWayland process spawned, waiting for readiness."
		);

		let ret = self
			.handle
			.insert_source(xwayland, move |event, _, data: &mut MoonshineCompositor| match event {
				XWaylandEvent::Ready {
					x11_socket,
					display_number,
				} => {
					// Set the client compositor scale to 1.0 (no HiDPI scaling for XWayland).
					data.client_compositor_state(&client).set_client_scale(1.0);

					let wm = smithay::xwayland::X11Wm::start_wm(
						data.handle.clone(),
						&data.display_handle,
						x11_socket,
						client.clone(),
					)
					.expect("Failed to start X11 window manager.");

					tracing::debug!(display_number, "XWayland ready.");

					data.x11.wm = Some(wm);

					// Open an X11 connection to the XWayland display for
					// reading root window properties (Steam focus control).
					if data.x11.focus.is_none() {
						data.x11.focus = X11Focus::open(display_number);
						data.watch_steam_focus_control();
					}

					// Notify the session thread that XWayland is ready.
					if let Some(tx) = data.x11.ready_tx.take() {
						let _ = tx.send(CompositorReady {
							display: crate::session::capture::ApplicationDisplay {
								xdisplay: display_number,
								wayland_display: data.wayland_display.clone(),
							},
							capabilities: data.capabilities.clone(),
						});
					}
				},
				XWaylandEvent::Error => {
					tracing::error!("XWayland crashed on startup.");
				},
			});

		match ret {
			Ok(token) => self.x11.source = Some(token),
			Err(e) => tracing::error!("Failed to insert XWayland source into event loop: {e}"),
		}
		Ok(())
	}

	/// Take what XWayland sent, and answer it, while X11 events are handled.
	///
	/// Handling an event asks the X server several things and waits for the answers. XWayland answers each only after
	/// 5 ms while its Wayland socket is full, and it is full once some windows have come without anybody reading it.
	///
	/// Only where Smithay holds no lock, as in the callbacks for a window that is mapped, and not in
	/// `XwmHandler::xwm_state`: Smithay also calls that with a window locked, and a commit that is read
	/// then waits for that lock for good.
	pub(in crate::session::compositor) fn read_xwayland(&mut self) {
		let Some(client) = self.x11.client.as_ref().map(Client::id) else {
			return;
		};
		let Some(wayland) = self.wayland.take() else {
			return;
		};
		{
			let mut source = wayland.as_source_mut();
			// SAFETY: the Display stays owned by the dispatcher.
			let display = unsafe { source.get_mut() }.backend();
			// An error is that XWayland is gone, which the X11 connection tells, too.
			let _ = display.dispatch_single_client(self, client.clone());
			let _ = display.flush(Some(client));
		}
		self.wayland = Some(wayland);
	}

	/// Watch the root window for Steam focus-control changes.
	///
	/// Steam signals "the game is up, focus it" by reordering
	/// `GAMESCOPECTRL_BASELAYER_APPID` on the root window. Nothing else in the
	/// compositor wakes on that: `XwmHandler::property_notify` only fires for
	/// windows the XWM manages, and once a game is running and steady no window
	/// event triggers a re-evaluation. Without this source the handoff is read
	/// exactly once — while the Steam UI is still legitimately in front — and
	/// focus never moves to the game.
	fn watch_steam_focus_control(&mut self) {
		let Some(x11_focus) = self.x11.focus.as_ref() else {
			return;
		};
		if !x11_focus.watch_focus_control() {
			tracing::warn!(target: "focus", "Failed to select root PropertyNotify; Steam focus handoff will be missed");
			return;
		}
		let Some(fd) = x11_focus.connection_fd() else {
			tracing::warn!(target: "focus", "No X11 connection fd; Steam focus handoff will be missed");
			return;
		};

		// Safety: the fd belongs to `self.x11_focus`, which outlives this
		// source — `shutdown_session_processes` removes the source before
		// dropping `X11Focus` and closing the display.
		let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
		let source = calloop::generic::Generic::new(borrowed, calloop::Interest::READ, calloop::Mode::Level);
		match self.handle.insert_source(source, |_, _, state: &mut Self| {
			let events = state
				.x11
				.focus
				.as_ref()
				.map(|x11_focus| x11_focus.drain_events())
				.unwrap_or_default();
			if events.focus_control_changed {
				state.reevaluate_focus();
			}
			if events.keyboard_focus_lost {
				state.reclaim_keyboard_focus();
			}
			if events.active_window_changed {
				state.restore_active_window();
			}
			Ok(calloop::PostAction::Continue)
		}) {
			Ok(token) => {
				self.x11.focus_source = Some(token);
				tracing::debug!(target: "focus", fd, "Watching root window for Steam focus control changes");
			},
			Err(e) => {
				tracing::error!("Failed to insert X11 focus control source: {e}");
			},
		}
	}

	/// Release the session's own X11 helpers before XWayland is terminated.
	///
	/// Stops accepting Wayland clients and closes the focus-control X11
	/// connection. The X11 window manager stays alive: Smithay's X11 event
	/// source dispatches into it until it observes the WM connection close in
	/// [`Self::terminate_xwayland`].
	pub fn shutdown_session_processes(&mut self) {
		self.stats.gpu_timer.destroy(&mut self.renderer);
		if let Some(token) = self.wayland_socket_token.take() {
			self.handle.remove(token);
			tracing::debug!(wayland_display = %self.wayland_display, "Removed Wayland listening socket source");
		}

		// Remove the root-window PropertyNotify source before the connection
		// goes away: its fd is borrowed from `x11_focus`, so closing the
		// display first would leave a stale fd registered with the event loop.
		if let Some(token) = self.x11.focus_source.take() {
			self.handle.remove(token);
			tracing::debug!(target: "focus", "Removed X11 focus control source");
		}

		// Clear the X11 focus control connection so reevaluate_focus
		// can't read from a dead X11 display during cleanup.
		if self.x11.focus.take().is_some() {
			tracing::debug!("Cleared X11 focus control connection");
		}
	}

	/// Terminate the session-owned XWayland and release everything tied to it.
	///
	/// Dropping Smithay's handles is not sufficient: its X11 event source keeps
	/// a loop handle (a reference cycle that calloop never breaks), and
	/// `XWayland`'s drop only marks the Wayland client killed without closing
	/// its socket or signalling the process. This disconnects the client and
	/// closes its socket now, waits for the process with a bound (escalating
	/// to `SIGKILL` through its pidfd), lets the X11 source observe the closed
	/// WM connection and remove itself, and finally removes the XWayland
	/// source, which unlinks the display lock and listening sockets.
	///
	/// `close_client` must dispatch that one client so the Display runs its
	/// dead-client cleanup; `dispatch_loop` runs one bounded loop iteration.
	///
	/// Returns `Err` only if the process is provably still alive. The caller
	/// must not report the session stopped in that case.
	pub fn terminate_xwayland(
		&mut self,
		mut close_client: impl FnMut(&mut Self, smithay::reexports::wayland_server::backend::ClientId),
		mut dispatch_loop: impl FnMut(&mut Self, std::time::Duration),
	) -> Result<(), String> {
		const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
		const EXIT_AFTER_KILL: std::time::Duration = std::time::Duration::from_secs(1);
		const XWM_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

		if let Some(client) = self.x11.client.take() {
			self.display_handle.backend_handle().kill_client(
				client.id(),
				smithay::reexports::wayland_server::backend::DisconnectReason::ConnectionClosed,
			);
			// Killing only marks the client; cleanup closes its socket, which
			// is what makes Xwayland exit.
			close_client(self, client.id());
		}

		let result = match self.x11.process.as_ref() {
			Some(process) => match process.terminate(EXIT_GRACE, EXIT_AFTER_KILL) {
				Ok(crate::session::compositor::xwayland_process::Termination::Exited) => {
					tracing::debug!(pid = process.pid(), "XWayland exited");
					Ok(())
				},
				Ok(crate::session::compositor::xwayland_process::Termination::Killed) => {
					tracing::warn!(pid = process.pid(), "XWayland did not exit after disconnect; killed it");
					Ok(())
				},
				Err(error) => Err(format!(
					"XWayland (pid {}) could not be stopped: {error}",
					process.pid()
				)),
			},
			None => Ok(()),
		};

		// With the process gone the WM connection is closed: Smithay's event
		// thread exits and its channel source reports `Closed` and removes
		// itself, breaking its loop-handle cycle. Keep the WM alive until then;
		// queued X11 events are still dispatched into it.
		if result.is_ok() && self.x11.wm.is_some() {
			let deadline = std::time::Instant::now() + XWM_DRAIN;
			while !self.x11.wm_disconnected {
				let remaining = deadline.saturating_duration_since(std::time::Instant::now());
				if remaining.is_zero() {
					tracing::warn!("X11 window manager connection did not report closure");
					break;
				}
				dispatch_loop(self, remaining.min(std::time::Duration::from_millis(50)));
			}
		}
		if self.x11.wm.take().is_some() {
			tracing::debug!("Dropped X11 window manager");
		}
		// Drops Smithay's `XWayland`, releasing the X11 display lock file and
		// listening sockets with it.
		if let Some(token) = self.x11.source.take() {
			self.handle.remove(token);
		}
		if result.is_ok() {
			self.x11.process = None;
			self.x11.name = None;
		}
		result
	}
}

#[cfg(test)]
mod tests {
	use super::{DISPLAYS, StartError, new_file, on_free_display};
	use std::io::Write;
	use std::os::unix::fs::symlink;

	#[test]
	fn a_log_replaces_a_pipe_or_a_link_in_its_place() {
		let folder = tempfile::tempdir().unwrap();
		let (log, other) = (folder.path().join("log"), folder.path().join("other"));
		std::fs::write(&other, "keep").unwrap();
		symlink(&other, &log).unwrap();
		new_file(&log).unwrap().write_all(b"first").unwrap();
		assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
		assert_eq!(std::fs::read_to_string(&log).unwrap(), "first");

		std::fs::remove_file(&log).unwrap();
		assert!(
			std::process::Command::new("mkfifo")
				.arg(&log)
				.status()
				.unwrap()
				.success()
		);
		new_file(&log).unwrap();
		assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
	}

	/// Smithay would wait forever for a pipe, so such a display is not even tried.
	#[test]
	fn displays_that_are_all_taken_end_the_launch() {
		let folder = tempfile::tempdir().unwrap();
		let lock = |display: u32| folder.path().join(format!(".X{display}-lock"));
		let mut tried = Vec::new();
		let used = |display| {
			tried.push(display);
			Err::<(), _>(std::io::ErrorKind::AddrInUse.into())
		};
		std::fs::write(lock(1), "  12345678\n").unwrap();
		symlink("/dev/null", lock(2)).unwrap();
		assert_eq!(on_free_display(folder.path(), used), Err(StartError::NoDisplay));
		assert_eq!(tried, DISPLAYS.filter(|display| *display != 2).collect::<Vec<_>>());

		for display in DISPLAYS.filter(|display| *display > 2 || *display == 0) {
			symlink("/dev/null", lock(display)).unwrap();
		}
		assert_eq!(on_free_display(folder.path(), Ok), Ok(1));
		std::fs::remove_file(lock(1)).unwrap();
		symlink("/dev/null", lock(1)).unwrap();
		assert_eq!(on_free_display(folder.path(), Ok), Err(StartError::NoDisplay));

		let other = on_free_display(tempfile::tempdir().unwrap().path(), |_| {
			Err::<(), _>(std::io::ErrorKind::NotFound.into())
		});
		assert!(matches!(other, Err(StartError::Other(_))), "{other:?}");
	}
}
