//! X11 property reading for Steam focus control.
//!
//! Reads `GAMESCOPECTRL_BASELAYER_WINDOW` and
//! `GAMESCOPECTRL_BASELAYER_APPID` from the XWayland root window.
//! Also reads per-window properties like `_NET_WM_PID` (for app_id detection),
//! `STEAM_INPUT_FOCUS` (for separating keyboard/pointer focus),
//! `STEAM_OVERLAY` (for overlay window classification),
//! `STEAM_STREAMING_CLIENT` (for skipping streaming client windows),
//! `STEAM_STREAMING_CLIENT_VIDEO` (for skipping streaming video windows),
//! and `STEAM_GAMESCOPE_VROVERLAY_TARGET` (for skipping VR overlay targets).
//!
//! Uses dlsym to load X11 at runtime — no link-time dependency.

use std::ffi::{CString, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use libc::c_long as libc_c_long;

mod properties;
mod windows;
mod xlib;

use self::properties::{CachedAtoms, RootProperties};
use self::xlib::{
	FOCUS_CHANGE_MASK, FOCUS_OUT, LOADED_XLIB, POINTER_ROOT, PROPERTY_CHANGE_MASK, PROPERTY_NOTIFY, Window,
	X_EVENT_LONGS, XA_WINDOW, XDisplay, XFocusChangeEvent, XPropertyEvent, load_xlib, nonfatal_x11_error,
	note_lost_connection, returning_io_error, silent_x11_error, with_xlib,
};

/// Steam app ID — distinct from X11 window IDs to prevent type confusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AppId(pub u32);

/// What a drain of this connection's queued X11 events found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct X11Events {
	/// Steam changed `GAMESCOPECTRL_BASELAYER_*` on the root window.
	pub focus_control_changed: bool,
	/// The watched keyboard focus window received `FocusOut`: focus moved
	/// away from it or from a window inside it.
	pub keyboard_focus_lost: bool,
	/// `_NET_ACTIVE_WINDOW` changed on the root window. Smithay's XWM rewrites
	/// it on every `FocusIn`, so the compositor's choice is restored after.
	pub active_window_changed: bool,
}

// ---------------------------------------------------------------------------
// Focus control data
// ---------------------------------------------------------------------------

/// Focus control information read from X11 root window properties.
///
/// Set by Steam via `GAMESCOPECTRL_BASELAYER_WINDOW` and
/// `GAMESCOPECTRL_BASELAYER_APPID` root properties.
#[derive(Debug, Clone, Default)]
pub(crate) struct FocusControl {
	/// X11 window ID that Steam wants focused.
	pub window: Option<u32>,
	/// App IDs that Steam wants focused.
	pub app_ids: Vec<AppId>,
}

pub(crate) struct X11Focus {
	root_properties: RootProperties,
	/// Not to be used once `lost` is set.
	dpy: *mut XDisplay,
	fd: std::os::fd::RawFd,
	/// Set by Xlib when the connection breaks. At an address of its own, which Xlib has.
	lost: Box<AtomicBool>,
	/// Root window of the default screen — obtained once via XDefaultRootWindow.
	root: Window,
	/// Display name (`:N`) — written to GAMESCOPE_FOCUS_DISPLAY etc.
	display_name: String,
	/// Pre-interned atom IDs — cached once at construction time to avoid
	/// repeated `XInternAtom` calls on every property read.
	atoms: CachedAtoms,
	/// Window whose `FocusOut` events this connection selects: the
	/// compositor's chosen X keyboard focus (0 when none).
	watched_keyboard_focus: std::cell::Cell<Window>,
}

/// Steam's own app id (its BPM/overlay/steamwebhelper windows).
pub const STEAM_BIG_PICTURE_APPID: u32 = 769;

impl X11Focus {
	/// Open an X11 connection to the XWayland display `:N`.
	pub fn open(display_number: u32) -> Option<Self> {
		load_xlib();
		let open_fn = with_xlib(|loaded| loaded.xopendisplay)?;
		let display_name = CString::new(format!(":{}", display_number)).ok()?;
		let dpy = unsafe { open_fn(display_name.as_ptr()) };
		if dpy.is_null() {
			tracing::warn!(target: "focus", "XOpenDisplay(:{}) failed", display_number);
			return None;
		}
		// Before any request: asynchronous errors must never reach Xlib's
		// default handler, which exits the process.
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			unsafe { seterr(Some(nonfatal_x11_error)) };
			Some(())
		});
		// Nor may a lost connection. No program runs yet that could have closed it.
		let lost = Box::new(AtomicBool::new(false));
		let survives_loss = with_xlib(|loaded| {
			let set_handler = loaded.xsetioerrorhandler?;
			let set_exit_handler = loaded.xsetioerrorexithandler?;
			// SAFETY: the flag stays at its address until `drop`, after which nobody uses the connection.
			unsafe {
				set_exit_handler(dpy, note_lost_connection, std::ptr::from_ref(&*lost) as *mut c_void);
				set_handler(Some(returning_io_error));
			}
			Some(())
		});
		if survives_loss.is_none() {
			tracing::warn!(
				"This libX11 is older than 1.7: Pyroshine ends if the session's X server does, or if a program closes \
				 its connection"
			);
		}
		let atoms = CachedAtoms::intern_all(dpy)?;

		// Get the root window — needed for root property reads.
		let root = with_xlib(|loaded| loaded.xdefaultrootwindow.map(|f| unsafe { f(dpy) })).unwrap_or(0);
		if root == 0 {
			tracing::warn!(target: "focus", "XDefaultRootWindow returned 0");
			return None;
		}
		let fd = with_xlib(|loaded| loaded.xconnectionnumber.map(|f| unsafe { f(dpy) }))?;

		let x11_focus = Self {
			root_properties: Default::default(),
			dpy,
			fd,
			lost,
			root,
			atoms,
			display_name: format!(":{}", display_number),
			watched_keyboard_focus: std::cell::Cell::new(0),
		};

		tracing::debug!(target: "focus", "Opened X11 connection to :{}", display_number);
		Some(x11_focus)
	}

	/// File descriptor of this X11 connection, for event-loop registration.
	pub fn connection_fd(&self) -> Option<std::os::fd::RawFd> {
		(!self.is_lost() && self.fd >= 0).then_some(self.fd)
	}

	/// Whether the connection broke. Nothing here uses it any more then; the event loop ends the session.
	pub fn is_lost(&self) -> bool {
		self.lost.load(Ordering::Acquire)
	}

	/// Ask the server to deliver `PropertyNotify` events for the root window.
	///
	/// Steam hands focus to a launched game by rewriting
	/// `GAMESCOPECTRL_BASELAYER_APPID` on the root window, moving the game's app
	/// ID ahead of its own 769 once the game is running. That property lives on
	/// the root, which is not a window Smithay's XWM manages, so its changes
	/// never reach `XwmHandler::property_notify`. Without this subscription
	/// nothing re-runs focus selection in steady state, and focus stays on the
	/// Steam UI for the rest of the session: the game renders, but Steam keeps
	/// the gamepad.
	///
	/// `PropertyChangeMask` is not an exclusive mask (unlike
	/// `SubstructureRedirectMask`), so selecting it here does not disturb the
	/// XWM's own connection to the same server.
	pub fn watch_focus_control(&self) -> bool {
		if self.is_lost() {
			return false;
		}
		with_xlib(|loaded| {
			let select = loaded.xselectinput?;
			let flush = loaded.xflush?;
			unsafe {
				select(self.dpy, self.root, PROPERTY_CHANGE_MASK);
				if !self.is_lost() {
					flush(self.dpy);
				}
			}
			Some(())
		})
		.is_some()
	}

	/// Drain queued X11 events, reporting Steam focus-control changes and loss
	/// of the watched keyboard focus.
	///
	/// The queue is always drained fully, even once a match is found, so
	/// nothing is left behind to wake the event loop again.
	pub fn drain_events(&self) -> X11Events {
		if self.is_lost() {
			return X11Events::default();
		}
		with_xlib(|loaded| {
			let pending = loaded.xpending?;
			let next = loaded.xnextevent?;
			let mut events = X11Events::default();
			let mut event = [0 as libc_c_long; X_EVENT_LONGS];
			unsafe {
				while !self.is_lost() && pending(self.dpy) > 0 {
					next(self.dpy, event.as_mut_ptr() as *mut c_void);
					// Every XEvent variant starts with the event type.
					match *(event.as_ptr() as *const c_int) {
						PROPERTY_NOTIFY => {
							let property = &*(event.as_ptr() as *const XPropertyEvent);
							if property.window == self.root
								&& (property.atom == self.atoms.gamescopectrl_baselayer_appid
									|| property.atom == self.atoms.gamescopectrl_baselayer_window)
							{
								tracing::debug!(
									target: "focus",
									atom = property.atom,
									"Steam focus control changed on root window"
								);
								events.focus_control_changed = true;
							}
							if property.window == self.root && property.atom == self.atoms.net_active_window {
								events.active_window_changed = true;
							}
						},
						FOCUS_OUT => {
							let focus = &*(event.as_ptr() as *const XFocusChangeEvent);
							// Events still queued for a previously watched window
							// describe focus changes the compositor made itself.
							if focus.window != 0 && focus.window == self.watched_keyboard_focus.get() {
								events.keyboard_focus_lost = true;
							}
						},
						_ => {},
					}
				}
			}
			Some(events)
		})
		.unwrap_or_default()
	}

	/// Select `FocusOut` on `window`, the compositor's chosen keyboard focus,
	/// and stop watching the previous one. Call before moving X focus there so
	/// the compositor's own focus change is never reported as an escape.
	pub fn watch_keyboard_focus(&self, window: u32) {
		let window = window as Window;
		let previous = self.watched_keyboard_focus.replace(window);
		if self.is_lost() || previous == window {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let select = loaded.xselectinput?;
			unsafe {
				// The previous window may be gone; BadWindow is expected then.
				let prev = seterr(Some(silent_x11_error));
				if previous != 0 {
					select(self.dpy, previous, 0);
				}
				if window != 0 && !self.is_lost() {
					select(self.dpy, window, FOCUS_CHANGE_MASK);
				}
				seterr(prev);
			}
			Some(())
		});
	}

	/// The X server's current input focus: `Some(0)` for `None` and
	/// `Some(1)` for `PointerRoot` (see [`Self::is_no_window`]).
	pub fn get_input_focus(&self) -> Option<u32> {
		if self.is_lost() {
			return None;
		}
		with_xlib(|loaded| {
			let get_focus = loaded.xgetinputfocus?;
			let mut focus: Window = 0;
			let mut revert: c_int = 0;
			unsafe { get_focus(self.dpy, &mut focus, &mut revert) };
			(!self.is_lost()).then_some(focus as u32)
		})
	}

	/// Whether an input focus value is X's `None` or `PointerRoot`.
	pub fn is_no_window(window: u32) -> bool {
		window == 0 || window as Window == POINTER_ROOT
	}

	/// Whether `window` is a live subwindow of `toplevel` (not `toplevel`
	/// itself), such as Chromium's browser window inside Steam's Big Picture.
	pub fn is_subwindow_of(&self, window: u32, toplevel: u32) -> bool {
		window != toplevel && !Self::is_no_window(window) && self.get_ancestor_chain(window).contains(&toplevel)
	}

	/// Read all focus control data at once.
	///
	/// Directly call `XSetInputFocus` on the given X11 window.
	///
	/// Equivalent to gamescope's `sync_x11_focus()` — sets input focus
	/// unconditionally, bypassing the WM_TAKE_FOCUS protocol. Necessary for
	/// GloballyActive windows (WmHints { input: false }, e.g. HFW under
	/// Proton) where Smithay only sends WM_TAKE_FOCUS but never calls
	/// XSetInputFocus, so the game never receives FocusIn → WM_ACTIVATE.
	pub fn set_input_focus(&self, window_id: u32) {
		self.set_input_focus_revert(window_id, 1);
	}

	/// `XSetInputFocus` with an explicit revert mode. Gamescope uses
	/// `RevertToNone` for toplevel targets so a focused subwindow reverts to
	/// its parent rather than stranding focus.
	pub fn set_input_focus_revert(&self, window_id: u32, revert_mode: i32) {
		if self.is_lost() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let set_focus = loaded.xsetinputfocus?;
			let flush = loaded.xflush?;
			unsafe {
				// Install a silent error handler before XSetInputFocus.
				// A destroyed window will cause BadWindow/BadMatch; without
				// a handler that terminates the process via the default handler.
				let prev = seterr(Some(silent_x11_error));
				set_focus(self.dpy, window_id as Window, revert_mode, 0);
				if !self.is_lost() {
					flush(self.dpy);
				}
				seterr(prev);
			}
			tracing::debug!(target: "focus", window_id, revert_mode, "set_input_focus: XSetInputFocus called");
			Some(())
		});
	}

	/// Publish `_NET_ACTIVE_WINDOW` on the root window. Wine >= 10 treats it as
	/// the foreground window (see `focus::published_active_window`).
	pub fn set_net_active_window(&self, window_id: u32) {
		self.write_atom_prop(
			self.root,
			self.atoms.net_active_window,
			XA_WINDOW,
			&[window_id as libc_c_long],
		);
	}

	/// The root window's `_NET_ACTIVE_WINDOW`, `0` when unset or `None`.
	pub fn net_active_window(&self) -> u32 {
		self.read_prop32_by_atom(self.root, self.atoms.net_active_window, XA_WINDOW, 0)
	}

	/// Set `WM_STATE` to `ICCCM_NORMAL_STATE` (1). Gamescope: `set_wm_state()`.
	pub fn set_wm_state_normal(&self, window_id: u32) {
		self.write_atom_prop(window_id as Window, self.atoms.wm_state, self.atoms.wm_state, &[1, 0]);
	}

	/// Set `WM_STATE` to `ICCCM_ICONIC_STATE` (3), acknowledging a client's
	/// `WM_CHANGE_STATE` request. Gamescope: `handle_wm_change_state()`.
	pub fn set_wm_state_iconic(&self, window_id: u32) {
		self.write_atom_prop(window_id as Window, self.atoms.wm_state, self.atoms.wm_state, &[3, 0]);
	}

	/// Read all focus control data at once.
	///
	/// Returns `None` if the X11 display connection is broken or invalid.
	/// Uses a silent error handler to suppress BadWindow errors when
	/// the X11 connection is dead (Xwayland crashed).
	pub fn read_focus_control(&self) -> Option<FocusControl> {
		if self.is_lost() {
			return None;
		}
		// Verify X11 library is loaded.
		LOADED_XLIB.get()?;
		let window_val = self.read_cardinal_prop_by_atom(self.root, self.atoms.gamescopectrl_baselayer_window, 0);
		let window = if window_val != 0 { Some(window_val) } else { None };
		let app_ids = self.read_cardinal_array_prop(self.root, self.atoms.gamescopectrl_baselayer_appid, 1024);
		let app_ids: Vec<AppId> = app_ids.into_iter().map(AppId).collect();
		Some(FocusControl { window, app_ids })
	}

	/// Return `window_id` followed by its X11 ancestors, stopping at (and
	/// excluding) the root window.
	///
	/// Smithay's XWM reparents clients into frame windows, so the root's child
	/// is a frame the compositor does not render. Walking the chain lets the
	/// caller pick the ancestor it actually manages.
	pub fn get_ancestor_chain(&self, window_id: u32) -> Vec<u32> {
		let mut chain = Vec::new();
		if self.is_lost() || window_id == 0 {
			return chain;
		}
		with_xlib(|loaded| {
			let query_tree = loaded.xquerytree?;
			let free = loaded.xfree?;
			let seterr = loaded.xseterrorhandler?;
			unsafe {
				// A window can be destroyed between steps (or before the walk),
				// which makes XQueryTree raise BadWindow. Suppress it like the
				// property readers do, otherwise Xlib's default handler aborts.
				let prev = seterr(Some(silent_x11_error));
				let mut current = window_id as Window;
				loop {
					let mut root: Window = 0;
					let mut parent: Window = 0;
					let mut children: *mut Window = std::ptr::null_mut();
					let mut nchildren: u32 = 0;
					if query_tree(self.dpy, current, &mut root, &mut parent, &mut children, &mut nchildren) == 0 {
						if !children.is_null() {
							free(children as *mut c_void);
						}
						break;
					}
					if !children.is_null() {
						free(children as *mut c_void);
					}
					chain.push(current as u32);
					if parent == root || parent == 0 {
						break;
					}
					current = parent;
				}
				seterr(prev);
			}
			Some(())
		});
		chain
	}

	/// Read the `GAMESCOPE_UPSCALE_SCALER` atom from the root window.
	///
	/// Returns `None` when the property is not set.
	pub fn get_upscale_scaler(&self) -> Option<u32> {
		if self.is_lost() {
			return None;
		}
		let value = self.read_cardinal_prop_by_atom(self.root, self.atoms.gamescope_upscale_scaler, u32::MAX);
		if value == u32::MAX { None } else { Some(value) }
	}

	/// Read the `GAMESCOPE_SCALING_FILTER` atom from the root window.
	///
	/// Returns `None` when the property is not set.
	pub fn get_scaling_filter(&self) -> Option<u32> {
		if self.is_lost() {
			return None;
		}
		let value = self.read_cardinal_prop_by_atom(self.root, self.atoms.gamescope_scaling_filter, u32::MAX);
		if value == u32::MAX { None } else { Some(value) }
	}

	/// The overscan × magnification scale, normally 1.0.
	///
	/// `STEAM_SCREEN_SCALE` and `STEAM_SCREEN_MAGNIFICATION` are full-scale at
	/// `0xFFFFFFFF` and `0xFFFF` respectively.
	pub fn get_global_scale(&self) -> f64 {
		if self.is_lost() {
			return 1.0;
		}
		const FULL_SCALE: u32 = u32::MAX;
		const FULL_ZOOM: u32 = 0xFFFF;
		let overscan = self.read_cardinal_prop_by_atom(self.root, self.atoms.steam_screen_scale, FULL_SCALE) as f64
			/ FULL_SCALE as f64;
		let zoom = self.read_cardinal_prop_by_atom(self.root, self.atoms.steam_screen_magnification, FULL_ZOOM) as f64
			/ FULL_ZOOM as f64;
		overscan * zoom
	}

	/// Send buffered property writes. Native Wayland focus never calls
	/// `XSetInputFocus`, so without this Steam can miss focus-contract updates.
	pub fn flush(&self) {
		if self.is_lost() {
			return;
		}
		with_xlib(|loaded| {
			let flush = loaded.xflush?;
			unsafe { flush(self.dpy) };
			Some(())
		});
	}

	/// Clear GAMESCOPE_FOCUSED_APP from the root window.
	pub fn clear_focused_app(&self) {
		if self.atoms.gamescope_focused_app == 0 {
			return;
		}
		self.delete_property(self.root, self.atoms.gamescope_focused_app);
		self.delete_property(self.root, self.atoms.gamescope_focused_app_gfx);
		self.delete_property(self.root, self.atoms.gamescope_focused_window);
	}

	/// Write the gamescope focus contract (FOCUSED_APP/GFX/WINDOW + displays)
	/// so Steam's controller routing targets the focused window.
	/// `wayland_display` names the compositor's display for native targets.
	pub fn set_focus_contract(&self, contract: &super::focus::SteamFocusContract, wayland_display: &str) {
		self.set_focused_app_split(contract.app, contract.app_gfx);
		if contract.window != 0 {
			self.write_cardinal_prop(self.root, self.atoms.gamescope_focused_window, contract.window);
		} else {
			self.delete_property(self.root, self.atoms.gamescope_focused_window);
		}
		let name = |display| match display {
			super::focus::FocusDisplay::XWayland => self.display_name.as_str(),
			super::focus::FocusDisplay::Wayland => wayland_display,
		};
		self.write_utf8_prop(self.root, self.atoms.gamescope_focus_display, name(contract.display));
		self.write_utf8_prop(
			self.root,
			self.atoms.gamescope_mouse_focus_display,
			name(contract.mouse_display),
		);
		self.write_utf8_prop(
			self.root,
			self.atoms.gamescope_keyboard_focus_display,
			name(contract.keyboard_display),
		);
	}

	/// Write GAMESCOPE_FOCUSED_APP and FOCUSED_APP_GFX with potentially
	/// different values (used when the overlay is raised: input goes to
	/// the overlay, rendering stays on the game).
	pub fn set_focused_app_split(&self, input_app_id: u32, gfx_app_id: u32) {
		if input_app_id != 0 {
			self.write_cardinal_prop(self.root, self.atoms.gamescope_focused_app, input_app_id);
		} else {
			self.delete_property(self.root, self.atoms.gamescope_focused_app);
		}
		if gfx_app_id != 0 {
			self.write_cardinal_prop(self.root, self.atoms.gamescope_focused_app_gfx, gfx_app_id);
		} else {
			self.delete_property(self.root, self.atoms.gamescope_focused_app_gfx);
		}
	}

	/// Write the list of focusable app IDs to GAMESCOPE_FOCUSABLE_APPS on the root window.
	///
	/// Gamescope: `set_focusable_apps()` — tells Steam which app IDs are
	/// focusable, used for controller routing and gamepad navigation.
	pub fn set_focusable_apps(&self, app_ids: &[u32]) {
		self.set_root_list(self.atoms.gamescope_focusable_apps, app_ids);
	}

	/// Write the list of focusable X11 window triplets to GAMESCOPE_FOCUSABLE_WINDOWS on the root window.
	///
	/// Each triplet is [window_id, app_id, pid] — 3 u32 values per window.
	/// Gamescope: `set_focusable_windows()` — tells Steam which X11 window IDs
	/// are focusable, used for controller routing.
	pub fn set_focusable_windows(&self, triplets: &[[u32; 3]]) {
		self.set_root_list(self.atoms.gamescope_focusable_windows, triplets.as_flattened());
	}
}

impl Drop for X11Focus {
	fn drop(&mut self) {
		if self.is_lost() {
			// `XCloseDisplay` would talk to the server. What Xlib allocated for the connection stays.
			// SAFETY: nobody uses the connection any more, so its descriptor is only closed here.
			unsafe { libc::close(self.fd) };
			return;
		}
		// load_xlib() was already called in open() — OnceLock ensures it stays loaded.
		let close_fn = with_xlib(|loaded| loaded.xclosedisplay);
		if let Some(close_fn) = close_fn {
			unsafe {
				close_fn(self.dpy);
			}
		}
	}
}

#[cfg(test)]
mod property_diff_tests {
	use super::*;
	use crate::session::compositor::x11_focus::properties::RootProperty;
	use crate::session::compositor::x11_focus::xlib::Atom;
	#[test]
	fn notification_lifecycle_does_not_rewrite_unchanged_focus_contract() {
		let cache = RootProperties::default();
		// App, gfx app, window, focusable apps, and focusable window triplets.
		let contract = [
			RootProperty::Cardinals(vec![12345]),
			RootProperty::Cardinals(vec![12345]),
			RootProperty::Cardinals(vec![10]),
			RootProperty::Cardinals(vec![12345]),
			RootProperty::Cardinals(vec![10, 12345, 42]),
		];
		for (i, desired) in contract.iter().enumerate() {
			assert!(cache.changed(i as Atom, desired.clone()));
		}
		for _notification_phase in ["map", "update", "unmap"] {
			for (i, desired) in contract.iter().enumerate() {
				assert!(!cache.changed(i as Atom, desired.clone()));
			}
		}
		// Interactive overlay changes only input app; closing restores the game.
		assert!(cache.changed(0, RootProperty::Cardinals(vec![769])));
		assert!(!cache.changed(1, contract[1].clone()));
		assert!(cache.changed(0, contract[0].clone()));
		assert!(cache.changed(3, RootProperty::Deleted));
		assert!(!cache.changed(3, RootProperty::Deleted));
		assert!(cache.changed(3, contract[3].clone()));
	}
}
