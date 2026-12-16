//! What the properties of a window say about it.

use libc::{c_long as libc_c_long, c_ulong as libc_c_ulong};
use std::ffi::{c_int, c_void};

use super::X11Focus;
use super::xlib::{
	Atom, Window, XA_CARDINAL, XLIB_SUCCESS, XRES_CLIENT_ID_PID_MASK, XResClientIdSpec, XResClientIdValue, load_xres,
	silent_x11_error, with_xlib, with_xres,
};

impl X11Focus {
	/// Read the PID for the client owning an X11 window.
	/// Returns the PID if available, 0 otherwise.
	///
	/// Primary: read `_NET_WM_PID` window property (ECD spec).
	/// Fallback: use `XResQueryClientIds` to query X server directly
	/// for the PID of the client that owns this window resource.
	/// Gamescope: `get_win_pid()` — uses XResQueryClientIds only.
	///
	/// The PID is in the compositor's PID namespace, so `/proc/<pid>` names the
	/// client. The X server knows it from the client's socket (XRes), as
	/// gamescope asks; `_NET_WM_PID` is only the fallback: it is the number the
	/// client calls itself, and in the application sandbox's PID namespace that
	/// names another process here, or none.
	pub fn get_window_pid(&self, window_id: u32) -> u32 {
		let pid = self.get_window_pid_xres(window_id as Window);
		if pid != 0 {
			return pid;
		}
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.net_wm_pid, 0)
	}

	/// XRes fallback: query X server for the PID of the client owning a window.
	///
	/// Uses XResQueryClientIds with XRES_CLIENT_ID_PID_MASK to ask the X server
	/// directly which client (by PID) owns the given window resource.
	/// This bypasses the need for the client to set _NET_WM_PID.
	fn get_window_pid_xres(&self, window_id: Window) -> u32 {
		if self.dpy.is_null() {
			return 0;
		}
		load_xres();
		with_xres(|loaded| {
			let query = loaded.xresqueryclientids?;
			let get_pid = loaded.xresgetclientpid?;
			let destroy = loaded.xresclientidsdestroy?;
			unsafe {
				let spec = XResClientIdSpec {
					client: window_id as libc_c_ulong,
					mask: XRES_CLIENT_ID_PID_MASK,
					_padding: 0,
				};
				let mut num_ids: libc_c_long = 0;
				let mut client_ids: *mut XResClientIdValue = std::ptr::null_mut();

				let status = query(self.dpy, 1, &spec, &mut num_ids, &mut client_ids);

				let pid = if status == XLIB_SUCCESS && num_ids > 0 && !client_ids.is_null() {
					let pid = get_pid(&*client_ids) as u32;
					destroy(num_ids, client_ids);
					pid
				} else {
					if !client_ids.is_null() {
						destroy(num_ids, client_ids);
					}
					0
				};

				Some(pid)
			}
		})
		.unwrap_or(0)
	}

	/// Read the STEAM_INPUT_FOCUS window property.
	/// Returns 0 if not set.
	///
	/// Gamescope: reads `steamInputFocusAtom` property.
	/// Mode 0 = normal (keyboard and pointer focus on same window).
	/// Mode 2 = separate keyboard/pointer focus — keyboard stays
	/// on the main window while pointer/input routes to the overlay
	/// (used by Steam overlay when active).
	pub fn get_input_focus_mode(&self, window_id: u32) -> u32 {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_input_focus, 0)
	}

	/// Read the raw STEAM_OVERLAY window property value.
	/// Returns the value (0 = not a Steam window, non-zero = Steam window).
	pub fn get_steam_overlay_value(&self, window_id: u32) -> u32 {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_overlay, 0)
	}

	pub fn is_app_id_property(&self, atom: u32) -> bool {
		[self.atoms.steam_game, self.atoms.steam_legacy_big_picture].contains(&(atom as Atom))
	}

	pub fn is_external_overlay_property(&self, atom: u32) -> bool {
		self.atoms.gamescope_external_overlay == atom as Atom
	}

	pub fn is_overlay_property(&self, atom: u32) -> bool {
		[
			self.atoms.steam_overlay,
			self.atoms.steam_input_focus,
			self.atoms.net_wm_window_opacity,
			self.atoms.gamescope_external_overlay,
		]
		.contains(&(atom as Atom))
	}

	/// Read the _NET_WM_WINDOW_OPACITY property from an X11 window.
	/// Returns a value 0-255 where 255 is fully opaque.
	///
	/// _NET_WM_WINDOW_OPACITY is a 32-bit value (0 = transparent,
	/// 0xFFFFFFFF = opaque). We scale it to 0-255.
	pub fn get_window_opacity(&self, window_id: u32) -> u32 {
		// Read the raw 32-bit value via the shared helper, then scale.
		let raw = self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.net_wm_window_opacity, 0xFFFFFFFF);
		if raw == 0 {
			0
		} else {
			// Use u64 to avoid overflow: raw * 255 can exceed u32::MAX when
			// raw is close to 0xFFFFFFFF (e.g. 0xFFFFFFFF * 255 = 0xFEFFFFFF01).
			((raw as u64 * 255) / 0xFFFFFFFF) as u32
		}
	}

	/// Read the STEAM_STREAMING_CLIENT window property.
	/// Returns true if the window is a Steam Streaming Client window.
	///
	/// Gamescope: reads `steamStreamingClientAtom` property.
	/// Streaming client windows are skipped from focus candidates.
	pub fn is_steam_streaming_client(&self, window_id: u32) -> bool {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_streaming_client, 0) != 0
	}

	/// Read the STEAM_STREAMING_CLIENT_VIDEO window property.
	/// Returns true if the window is a Steam Streaming Client Video window.
	///
	/// Gamescope: reads `steamStreamingClientVideoAtom` property.
	/// Streaming client video windows are skipped from focus candidates.
	pub fn is_steam_streaming_client_video(&self, window_id: u32) -> bool {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_streaming_client_video, 0) != 0
	}

	/// Read the GAMESCOPE_EXTERNAL_OVERLAY window property.
	/// Returns true if the window is an external overlay (e.g., Discord, mangoapp, OBS).
	///
	/// Gamescope: reads `externalOverlayAtom` property (GAMESCOPE_EXTERNAL_OVERLAY).
	/// External applications set this property to tell gamescope they are overlays.
	/// When set, gamescope also forces appID = 0 so the window is deprioritized.
	pub fn is_gamescope_external_overlay(&self, window_id: u32) -> bool {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.gamescope_external_overlay, 0) != 0
	}

	/// Read the STEAM_GAMESCOPE_VROVERLAY_TARGET window property.
	/// Returns the VR overlay handle (u64) if set, 0 otherwise.
	///
	/// Gamescope: reads `steamGamescopeVROverlayTarget` property.
	/// Windows with a non-zero VR overlay target are skipped from focus candidates.
	pub fn get_vr_overlay_target(&self, window_id: u32) -> u64 {
		if self.dpy.is_null() {
			return 0;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let get_prop = loaded.xgetwindowproperty?;
			let free = loaded.xfree?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				let atom = self.atoms.steam_gamescope_vroverlay_target;
				let mut actual_type: Atom = 0;
				let mut actual_format: c_int = 0;
				let mut nitems: libc_c_ulong = 0;
				let mut bytes_after: libc_c_ulong = 0;
				let mut prop: *mut u8 = std::ptr::null_mut();
				// Read 8 bytes for a 64-bit value (format 32, 2 items)
				let result = get_prop(
					self.dpy,
					window_id as Window,
					atom,
					0,
					2,
					0,
					XA_CARDINAL,
					&mut actual_type,
					&mut actual_format,
					&mut nitems,
					&mut bytes_after,
					&mut prop,
				);
				// format-32 VR overlay target is stored as two consecutive
				// native-endian C `long` values forming a 64-bit handle.
				let vr_target = if result == 0 && !prop.is_null() && nitems >= 2 && actual_format == 32 {
					let longs = std::slice::from_raw_parts(prop as *const libc_c_long, 2);
					(longs[1] as u64) << 32 | (longs[0] as u64)
				} else {
					0
				};
				if !prop.is_null() {
					free(prop as *mut c_void);
				}
				seterr(prev);
				Some(vr_target)
			}
		})
		.unwrap_or(0)
	}

	/// Read the `STEAM_BIGPICTURE` window property.
	/// Returns true if the window is a Steam Big Picture Mode window.
	///
	/// Gamescope: reads `steamAtom` (`STEAM_BIGPICTURE`).
	/// Steam Big Picture windows get app_id = 769.
	pub fn is_steam_big_picture(&self, window_id: u32) -> bool {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_legacy_big_picture, 0) != 0
	}

	/// Read the `STEAM_GAME` window property: the Steam app id the window
	/// belongs to (0 when unset). Gamescope: `steamAppID`.
	pub fn get_steam_app_id(&self, window_id: u32) -> u32 {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.steam_game, 0)
	}

	/// Read the `_WINE_HWND_STYLE` window property.
	/// Returns the window style bits if set, 0 otherwise.
	///
	/// `WS_DISABLED` (0x80000000) indicates a disabled window.
	pub fn get_window_style(&self, window_id: u32) -> u32 {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.wine_hwnd_style, 0)
	}

	/// Read the `_WINE_HWND_EXSTYLE` window property.
	/// Returns the extended style bits if set, 0 otherwise.
	pub fn get_window_style_ex(&self, window_id: u32) -> u32 {
		self.read_cardinal_prop_by_atom(window_id as Window, self.atoms.wine_hwnd_style_ex, 0)
	}

	pub fn get_net_wm_state(&self, window: u32) -> Option<Vec<Atom>> {
		if self.dpy.is_null() {
			return None;
		}
		with_xlib(|loaded| {
			let seterr = loaded.xseterrorhandler?;
			let get_prop = loaded.xgetwindowproperty?;
			let free = loaded.xfree?;
			unsafe {
				let prev = seterr(Some(silent_x11_error));
				let atom_net_wm_state = self.atoms.net_wm_state;
				if atom_net_wm_state == 0 {
					seterr(prev);
					return None;
				}
				let mut type_out: Atom = 0;
				let mut format_out: c_int = 0;
				let mut nitems_out: libc_c_ulong = 0;
				let mut bytes_after_out: libc_c_ulong = 0;
				let mut prop_ptr: *mut u8 = std::ptr::null_mut();
				let result = get_prop(
					self.dpy,
					window as Window,
					atom_net_wm_state,
					0,
					1024,
					0,
					4, // XA_ATOM
					&mut type_out,
					&mut format_out,
					&mut nitems_out,
					&mut bytes_after_out,
					&mut prop_ptr,
				);
				if result != 0 || prop_ptr.is_null() || nitems_out == 0 || format_out != 32 {
					if !prop_ptr.is_null() {
						free(prop_ptr as *mut c_void);
					}
					seterr(prev);
					return None;
				}
				debug_assert!(
					nitems_out <= 1024,
					"XGetWindowProperty returned more atoms than requested"
				);
				// format-32 data is an array of native-endian C `long`.
				// Cast to *const libc_c_long and truncate each element to u32
				// (the low 32 bits contain the Atom value on both ILP32 and LP64).
				let longs = std::slice::from_raw_parts(prop_ptr as *const libc_c_long, nitems_out as usize);
				let atoms: Vec<Atom> = longs.iter().map(|&v| v as Atom).collect();
				free(prop_ptr as *mut c_void);
				seterr(prev);
				Some(atoms)
			}
		})
	}

	/// Read `_NET_WM_STATE` once and check for both SKIP_TASKBAR and SKIP_PAGER
	/// atoms in a single X11 roundtrip. Replaces the old separate
	/// `has_net_wm_state_skip_taskbar()` / `has_net_wm_state_skip_pager()` calls
	/// that each did their own `XGetWindowProperty`.
	pub fn get_net_wm_state_skip_flags(&self, window: u32) -> (bool, bool) {
		let atom_skip_taskbar = self.atoms.net_wm_state_skip_taskbar;
		let atom_skip_pager = self.atoms.net_wm_state_skip_pager;
		if atom_skip_taskbar == 0 && atom_skip_pager == 0 {
			return (false, false);
		}
		self.get_net_wm_state(window)
			.map(|atoms: Vec<Atom>| {
				(
					atom_skip_taskbar != 0 && atoms.contains(&atom_skip_taskbar),
					atom_skip_pager != 0 && atoms.contains(&atom_skip_pager),
				)
			})
			.unwrap_or((false, false))
	}
}
