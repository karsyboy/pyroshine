//! Reads and writes the window properties Steam and its games use.

use libc::{c_long as libc_c_long, c_ulong as libc_c_ulong};
use std::ffi::{CString, c_int, c_void};

use super::X11Focus;
use super::xlib::{Atom, Window, XA_CARDINAL, XDisplay, silent_x11_error, with_xlib};

/// X11 focus control manager.
///
/// Opens a connection to the XWayland display and reads root window
/// properties to determine Steam's focus control preferences. Also
/// provides per-window property access for app_id detection and
/// input focus mode detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RootProperty {
	Cardinals(Vec<u32>),
	Text(String),
	Deleted,
}

#[derive(Default)]
pub(super) struct RootProperties(std::cell::RefCell<std::collections::HashMap<Atom, RootProperty>>);

impl RootProperties {
	pub(super) fn changed(&self, atom: Atom, desired: RootProperty) -> bool {
		let mut cached = self.0.borrow_mut();
		if cached.get(&atom) == Some(&desired) {
			return false;
		}
		cached.insert(atom, desired);
		true
	}
}

/// Cached X11 atom IDs — interned once at construction time.
pub(super) struct CachedAtoms {
	pub(super) net_wm_pid: Atom,
	pub(super) net_wm_state: Atom,
	pub(super) net_wm_state_skip_taskbar: Atom,
	pub(super) net_wm_state_skip_pager: Atom,
	pub(super) net_wm_window_opacity: Atom,
	pub(super) steam_input_focus: Atom,
	pub(super) steam_overlay: Atom,
	pub(super) steam_streaming_client: Atom,
	pub(super) steam_streaming_client_video: Atom,
	pub(super) steam_legacy_big_picture: Atom,
	pub(super) steam_game: Atom,
	pub(super) steam_gamescope_vroverlay_target: Atom,
	pub(super) gamescope_external_overlay: Atom,
	pub(super) gamescopectrl_baselayer_window: Atom,
	pub(super) gamescopectrl_baselayer_appid: Atom,
	pub(super) gamescope_upscale_scaler: Atom,
	pub(super) gamescope_scaling_filter: Atom,
	pub(super) steam_screen_scale: Atom,
	pub(super) steam_screen_magnification: Atom,
	pub(super) wine_hwnd_style: Atom,
	pub(super) wine_hwnd_style_ex: Atom,
	pub(super) gamescope_focused_app: Atom,
	pub(super) gamescope_focusable_apps: Atom,
	pub(super) gamescope_focusable_windows: Atom,
	pub(super) gamescope_focused_app_gfx: Atom,
	pub(super) gamescope_focused_window: Atom,
	pub(super) gamescope_focus_display: Atom,
	pub(super) gamescope_mouse_focus_display: Atom,
	pub(super) gamescope_keyboard_focus_display: Atom,
	pub(super) net_active_window: Atom,
	pub(super) wm_state: Atom,
	utf8_string: Atom,
}

impl CachedAtoms {
	pub(super) fn intern_all(dpy: *mut XDisplay) -> Option<Self> {
		with_xlib(|loaded| {
			let intern = loaded.xinternatom?;
			unsafe {
				let intern_one = |name: &[u8]| -> Option<Atom> {
					let cstr = CString::new(name).ok()?;
					Some(intern(dpy, cstr.as_ptr(), 0))
				};
				Some(Self {
					net_wm_pid: intern_one(b"_NET_WM_PID")?,
					net_wm_state: intern_one(b"_NET_WM_STATE")?,
					net_wm_state_skip_taskbar: intern_one(b"_NET_WM_STATE_SKIP_TASKBAR")?,
					net_wm_state_skip_pager: intern_one(b"_NET_WM_STATE_SKIP_PAGER")?,
					net_wm_window_opacity: intern_one(b"_NET_WM_WINDOW_OPACITY")?,
					steam_input_focus: intern_one(b"STEAM_INPUT_FOCUS")?,
					steam_overlay: intern_one(b"STEAM_OVERLAY")?,
					steam_streaming_client: intern_one(b"STEAM_STREAMING_CLIENT")?,
					steam_streaming_client_video: intern_one(b"STEAM_STREAMING_CLIENT_VIDEO")?,
					steam_legacy_big_picture: intern_one(b"STEAM_BIGPICTURE")?,
					steam_game: intern_one(b"STEAM_GAME")?,
					steam_gamescope_vroverlay_target: intern_one(b"STEAM_GAMESCOPE_VROVERLAY_TARGET")?,
					gamescope_external_overlay: intern_one(b"GAMESCOPE_EXTERNAL_OVERLAY")?,
					gamescopectrl_baselayer_window: intern_one(b"GAMESCOPECTRL_BASELAYER_WINDOW")?,
					gamescopectrl_baselayer_appid: intern_one(b"GAMESCOPECTRL_BASELAYER_APPID")?,
					gamescope_upscale_scaler: intern_one(b"GAMESCOPE_UPSCALE_SCALER")?,
					gamescope_scaling_filter: intern_one(b"GAMESCOPE_SCALING_FILTER")?,
					steam_screen_scale: intern_one(b"STEAM_SCREEN_SCALE")?,
					steam_screen_magnification: intern_one(b"STEAM_SCREEN_MAGNIFICATION")?,
					wine_hwnd_style: intern_one(b"_WINE_HWND_STYLE")?,
					wine_hwnd_style_ex: intern_one(b"_WINE_HWND_EXSTYLE")?,
					gamescope_focused_app: intern_one(b"GAMESCOPE_FOCUSED_APP")?,
					gamescope_focusable_apps: intern_one(b"GAMESCOPE_FOCUSABLE_APPS")?,
					gamescope_focusable_windows: intern_one(b"GAMESCOPE_FOCUSABLE_WINDOWS")?,
					gamescope_focused_app_gfx: intern_one(b"GAMESCOPE_FOCUSED_APP_GFX")?,
					gamescope_focused_window: intern_one(b"GAMESCOPE_FOCUSED_WINDOW")?,
					gamescope_focus_display: intern_one(b"GAMESCOPE_FOCUS_DISPLAY")?,
					gamescope_mouse_focus_display: intern_one(b"GAMESCOPE_MOUSE_FOCUS_DISPLAY")?,
					gamescope_keyboard_focus_display: intern_one(b"GAMESCOPE_KEYBOARD_FOCUS_DISPLAY")?,
					net_active_window: intern_one(b"_NET_ACTIVE_WINDOW")?,
					wm_state: intern_one(b"WM_STATE")?,
					utf8_string: intern_one(b"UTF8_STRING")?,
				})
			}
		})
	}
}

impl X11Focus {
	/// Read a single CARDINAL (format-32) window property by pre-interned atom.
	///
	/// Centralizes the ~15-line pattern of: get property → validate format →
	/// read bytes → free → restore error handler. Uses cached atom IDs to
	/// avoid repeated `XInternAtom` calls.
	/// Returns the u32 value if the property is set, or `default_val` otherwise.
	pub(super) fn read_cardinal_prop_by_atom(&self, window_id: Window, atom: Atom, default_val: u32) -> u32 {
		self.read_prop32_by_atom(window_id, atom, XA_CARDINAL, default_val)
	}

	/// Read a single format-32 property of type `req_type` (see
	/// [`Self::read_cardinal_prop_by_atom`]).
	pub(super) fn read_prop32_by_atom(&self, window_id: Window, atom: Atom, req_type: Atom, default_val: u32) -> u32 {
		if self.dpy.is_null() {
			return default_val;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let get_prop = loaded.xgetwindowproperty?;
			let free = loaded.xfree?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				let mut actual_type: Atom = 0;
				let mut actual_format: c_int = 0;
				let mut nitems: libc_c_ulong = 0;
				let mut bytes_after: libc_c_ulong = 0;
				let mut prop: *mut u8 = std::ptr::null_mut();
				let result = get_prop(
					self.dpy,
					window_id,
					atom,
					0,
					1,
					0,
					req_type,
					&mut actual_type,
					&mut actual_format,
					&mut nitems,
					&mut bytes_after,
					&mut prop,
				);
				// format-32 data is an array of native-endian C `long` (8 bytes
				// on LP64). Cast to *const libc_c_long and read the low 32 bits.
				let value = if result == 0 && !prop.is_null() && nitems > 0 && actual_format == 32 {
					*(prop as *const libc_c_long) as u32
				} else {
					default_val
				};
				if !prop.is_null() {
					free(prop as *mut c_void);
				}
				seterr(prev);
				Some(value)
			}
		})
		.unwrap_or(default_val)
	}

	/// Read a variable-length CARDINAL (format-32) array from a window property.
	///
	/// Returns a Vec of u32 values. Empty vec if the property is not set.
	pub(super) fn read_cardinal_array_prop(&self, window_id: Window, atom: Atom, max_items: libc_c_ulong) -> Vec<u32> {
		if self.dpy.is_null() {
			return Vec::new();
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let get_prop = loaded.xgetwindowproperty?;
			let free = loaded.xfree?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				let mut actual_type: Atom = 0;
				let mut actual_format: c_int = 0;
				let mut nitems: libc_c_ulong = 0;
				let mut bytes_after: libc_c_ulong = 0;
				let mut prop: *mut u8 = std::ptr::null_mut();
				let result = get_prop(
					self.dpy,
					window_id,
					atom,
					0,
					max_items,
					0,
					0 as Atom, // Any type
					&mut actual_type,
					&mut actual_format,
					&mut nitems,
					&mut bytes_after,
					&mut prop,
				);
				let values = if result == 0 && !prop.is_null() && nitems > 0 && actual_format == 32 {
					let count = (nitems as usize).min(max_items as usize);
					let longs = std::slice::from_raw_parts(prop as *const libc_c_long, count);
					longs.iter().map(|&v| v as u32).collect()
				} else {
					Vec::new()
				};
				if !prop.is_null() {
					free(prop as *mut c_void);
				}
				seterr(prev);
				Some(values)
			}
		})
		.unwrap_or_default()
	}

	/// Write a format-32 property of the given type with native `long` values.
	pub(super) fn write_atom_prop(&self, window_id: Window, atom: Atom, type_atom: Atom, values: &[libc_c_long]) {
		if self.dpy.is_null() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let change = loaded.xchangeproperty?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				change(
					self.dpy,
					window_id,
					atom,
					type_atom,
					32,
					0,
					values.as_ptr() as *const c_void,
					values.len() as c_int,
				);
				seterr(prev);
			}
			Some(())
		});
	}

	/// Write a single CARDINAL (format-32) value to a window property.
	///
	/// Gamescope: writes GAMESCOPE_FOCUSED_APP, GAMESCOPE_FOCUSABLE_APPS,
	/// and GAMESCOPE_FOCUSABLE_WINDOWS to the root window so Steam knows
	/// which window/app is focused and which are focusable (controller routing).
	pub(super) fn write_cardinal_prop(&self, window_id: Window, atom: Atom, value: u32) {
		if !self.root_property_changed(window_id, atom, RootProperty::Cardinals(vec![value])) {
			return;
		}
		if self.dpy.is_null() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let change = loaded.xchangeproperty?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				// PropModeReplace = 0; Format = 32; type = CARDINAL; data = value
				// XChangeProperty with format=32 expects native C `long`
				// elements.  On LP64 (64-bit) `long` is 8 bytes but `u32`
				// is 4 bytes, so we must convert to native `long` to avoid
				// reading garbage past the value.
				let value_long = value as libc_c_long;
				change(
					self.dpy,
					window_id,
					atom,
					XA_CARDINAL,
					32,
					0,
					&value_long as *const libc_c_long as *const c_void,
					1,
				);
				seterr(prev);
			}
			Some(())
		});
	}

	/// Write a UTF-8 string property to a window (format 8).
	pub(super) fn write_utf8_prop(&self, window_id: Window, atom: Atom, value: &str) {
		if !self.root_property_changed(window_id, atom, RootProperty::Text(value.to_owned())) {
			return;
		}
		if self.dpy.is_null() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let change = loaded.xchangeproperty?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				// PropModeReplace = 0; Format = 8; type = UTF8_STRING
				change(
					self.dpy,
					window_id,
					atom,
					self.atoms.utf8_string,
					8,
					0,
					value.as_ptr() as *const c_void,
					value.len() as c_int,
				);
				seterr(prev);
			}
			Some(())
		});
	}

	/// Write an array of CARDINAL (format-32) values to a window property.
	fn write_cardinal_array(&self, window_id: Window, atom: Atom, values: &[u32]) {
		if !self.root_property_changed(window_id, atom, RootProperty::Cardinals(values.to_vec())) {
			return;
		}
		if self.dpy.is_null() || values.is_empty() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let change = loaded.xchangeproperty?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				// PropModeReplace = 0; Format = 32; type = CARDINAL
				// XChangeProperty with format=32 expects native C `long`
				// elements.  On LP64 (64-bit) `long` is 8 bytes but `u32`
				// is 4 bytes, so we must convert to native `long` to avoid
				// writing past each 4-byte value and corrupting the payload.
				let longs: Vec<libc_c_long> = values.iter().map(|&v| v as libc_c_long).collect();
				change(
					self.dpy,
					window_id,
					atom,
					XA_CARDINAL,
					32,
					0,
					longs.as_ptr() as *const c_void,
					values.len() as c_int,
				);
				seterr(prev);
			}
			Some(())
		});
	}

	/// Delete a window property.
	pub(super) fn delete_property(&self, window_id: Window, atom: Atom) {
		if !self.root_property_changed(window_id, atom, RootProperty::Deleted) {
			return;
		}
		if self.dpy.is_null() {
			return;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let delete = loaded.xdeleteproperty?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				delete(self.dpy, window_id, atom);
				seterr(prev);
			}
			Some(())
		});
	}

	fn root_property_changed(&self, window: Window, atom: Atom, desired: RootProperty) -> bool {
		if window != self.root {
			return true;
		}
		self.root_properties.changed(atom, desired)
	}

	/// Write a list property of the root window; an empty list removes it.
	pub(super) fn set_root_list(&self, atom: Atom, values: &[u32]) {
		if atom == 0 {
			return;
		}
		if values.is_empty() {
			self.delete_property(self.root, atom);
		} else {
			self.write_cardinal_array(self.root, atom, values);
		}
	}
}
