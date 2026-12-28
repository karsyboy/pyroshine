//! Starts and stops XWayland and the processes of the session.

use std::sync::mpsc;

use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::wayland_server::Client;
use smithay::xwayland::X11Wm;

use super::MoonshineCompositor;
use crate::session::compositor::CompositorReady;
use crate::session::compositor::x11_focus::X11Focus;
use crate::session::compositor::xwayland_process::OwnedChild;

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

impl MoonshineCompositor {
	/// Start the XWayland server so X11 applications can connect.
	///
	/// Spawns the XWayland process and registers it as a calloop
	/// event source. When XWayland signals readiness, the X11 window
	/// manager is started and DISPLAY is set for child processes.
	pub fn start_xwayland(&mut self) {
		use smithay::wayland::compositor::CompositorHandler;
		use smithay::xwayland::{XWayland, XWaylandEvent};

		// Log XWayland stderr to a file for debugging.
		let log_dir = std::env::temp_dir().join("moonshine");
		let _ = std::fs::create_dir_all(&log_dir);
		let xwayland_log_stderr = std::fs::File::create(log_dir.join("xwayland.log"))
			.map(std::process::Stdio::from)
			.unwrap_or_else(|_| std::process::Stdio::null());
		let xwayland_log_stdout = std::fs::File::create(log_dir.join("xwayland_stdout.log"))
			.map(std::process::Stdio::from)
			.unwrap_or_else(|_| std::process::Stdio::null());

		// Log key environment state before spawning.
		tracing::debug!(
			wayland_display = %self.wayland_display,
			xdg_runtime_dir = ?std::env::var("XDG_RUNTIME_DIR"),
			"Spawning XWayland"
		);

		// Smithay forks Xwayland from this thread; the before/after snapshot
		// identifies exactly that child so teardown can own its lifetime.
		let children_before = crate::session::compositor::xwayland_process::thread_children();
		let (xwayland, client) = match XWayland::spawn(
			&self.display_handle,
			None,
			std::env::var("MOONSHINE_WAYLAND_DEBUG")
				.ok()
				.map(|_| ("WAYLAND_DEBUG", "1")),
			// Emulate RandR so games can change resolution: without it Xwayland
			// accepts the request but the mode never changes, leaving games
			// stuck. Games launched through wlroots/gamescope get this flag.
			std::iter::once("-force-xrandr-emulation"),
			true,
			xwayland_log_stdout,
			xwayland_log_stderr,
			|_| (),
		) {
			Ok(result) => result,
			Err(e) => {
				tracing::error!("Failed to spawn XWayland: {e}");
				return;
			},
		};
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
		}
		result
	}
}
