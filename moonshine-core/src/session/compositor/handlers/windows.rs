//! Window lookup, metadata and removal.

use crate::session::compositor::focus::{WindowFlags, WindowMetadata};
use crate::session::compositor::state::MoonshineCompositor;
use smithay::desktop::Window;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::seat::WaylandFocus;
use smithay::xwayland::X11Surface;
// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

use super::app_id::{get_appid_from_pid, pid_in_own_namespace};

impl MoonshineCompositor {
	/// Find a `Window` by its Wayland surface.
	///
	/// Centralized helper to avoid copy-pasting the same
	/// `space.elements().find(|w| w.toplevel()...)` closure across
	/// `commit`, `toplevel_destroyed`, `fullscreen_request`,
	/// `unfullscreen_request`, and `app_id_changed`.
	pub(super) fn find_window_by_surface(&self, surface: &WlSurface) -> Option<Window> {
		self.space
			.elements()
			.find(|w| w.toplevel().map(|t| t.wl_surface() == surface).unwrap_or(false))
			.cloned()
	}

	/// Find a `Window` by its X11 surface.
	///
	/// X11 counterpart to [`Self::find_window_by_surface`].
	pub(super) fn find_window_by_x11_surface(&self, window: &X11Surface) -> Option<Window> {
		self.space
			.elements()
			.find(|w| w.x11_surface().map(|x| x == window).unwrap_or(false))
			.cloned()
	}

	/// Helper to read an X11 window property via `X11Focus`, returning a
	/// default value when X11 focus infrastructure is not available.
	///
	/// Replaces the repeated `if let Some(x11_focus) = &self.x11_focus { … } else { default }` pattern
	/// in `x11_surface_metadata`.
	pub(super) fn with_x11_focus<T: Default, F>(&self, f: F) -> T
	where
		F: FnOnce(&crate::session::compositor::x11_focus::X11Focus) -> T,
	{
		self.x11_focus.as_ref().map(f).unwrap_or_default()
	}

	/// Unregister a window from the compositor's focus tracking state.
	///
	/// Cleans up the transient children index and removes window metadata.
	/// Centralized here to avoid copy-pasting the same ~8-line cleanup
	/// block across `toplevel_destroyed`, `unmapped_window`, and
	/// `destroyed_window`.
	pub(super) fn unregister_window(&mut self, window: &Window) {
		if let Some(meta) = self.window_metadata.get(window)
			&& let Some(parent_id) = meta.transient_for
			&& let Some(children) = self.transient_children.get_mut(&parent_id)
		{
			children.retain(|w| w != window);
			if children.is_empty() {
				self.transient_children.remove(&parent_id);
			}
		}
		self.window_metadata.remove(window);
	}

	/// Remove an X11 window that left the scene from every compositor
	/// structure: the space, metadata, the transient index, the dropdown slot
	/// and every special-window, focus and decoration role.
	///
	/// Unmap and destroy both call this, so neither path can leave a stale
	/// overlay painted above the game (a metadata-less window would render as
	/// an opaque normal window) or holding pointer/keyboard routing. A role
	/// that outlived its space element is found by id. Idempotent.
	pub(super) fn retire_x11_window(&mut self, window_id: u32) {
		// Withdrawn (or destroyed): mapping again writes a fresh WM_STATE.
		self.iconic_windows.remove(&window_id);
		let is_window = |w: &Window| w.x11_surface().is_some_and(|x| x.window_id() == window_id);
		let elem = self.space.elements().find(|w| is_window(w)).cloned();
		let target = elem.clone().or_else(|| {
			[
				&self.overlay_window,
				&self.notification_window,
				&self.external_overlay_window,
				&self.input_focus_window,
				&self.pointer_focus_window,
				&self.override_window,
				&self.override_underlay_window,
				&self.focused_window,
			]
			.into_iter()
			.flatten()
			.chain(&self.decoration_windows)
			.find(|w| is_window(w))
			.cloned()
		});
		let was_focused = Some(window_id) == self.focused_x11_window;
		let Some(target) = target else {
			if was_focused {
				self.focused_x11_window = None;
				self.reevaluate_focus();
			}
			return;
		};

		// Focus returns to the parent when its focused transient child goes.
		let focused_is_transient_child = self.focused_x11_window.is_some_and(|fid| {
			self.space
				.elements()
				.find(|e| e.x11_surface().is_some_and(|x| x.window_id() == fid))
				.and_then(|e| self.window_metadata.get(e))
				.is_some_and(|m| m.transient_for == Some(window_id))
		});
		// Special windows can be referenced by pointer focus and the focusable
		// lists even when the focused window is unaffected.
		let is_special = self.window_metadata.get(&target).is_some_and(|m| {
			m.flags.intersects(
				WindowFlags::OVERLAY
					| WindowFlags::NOTIFICATION
					| WindowFlags::EXTERNAL_OVERLAY
					| WindowFlags::STREAMING_CLIENT
					| WindowFlags::STREAMING_CLIENT_VIDEO
					| WindowFlags::VR_OVERLAY_TARGET,
			)
		});

		if self.override_window.as_ref() == Some(&target) {
			self.clear_dropdowns();
		}
		self.unregister_window(&target);
		if elem.is_some() {
			self.space.unmap_elem(&target);
			self.screen_dirty = true;
		}
		let held_role = crate::session::compositor::focus::forget_window(
			&target,
			&mut [
				&mut self.overlay_window,
				&mut self.notification_window,
				&mut self.external_overlay_window,
				&mut self.input_focus_window,
				&mut self.pointer_focus_window,
				&mut self.override_window,
				&mut self.override_underlay_window,
				&mut self.focused_window,
			],
			&mut self.decoration_windows,
		);
		if held_role {
			self.steam_overlay_input_active = self.input_focus_window.is_some();
			self.overlay_dirty = true;
			self.screen_dirty = true;
		}
		tracing::debug!(
			target: "focus",
			window_id,
			in_scene = elem.is_some(),
			was_focused,
			is_special,
			held_role,
			"X11 window retired"
		);

		// Re-evaluate when the focus (or its transient child) went, when a
		// Wayland window had focus (so Smithay keyboard focus is re-validated),
		// or when the window held a special role: pointer focus, input routing
		// and the GAMESCOPE focusable lists must return to the game.
		if was_focused || focused_is_transient_child || self.focused_x11_window.is_none() || is_special || held_role {
			if was_focused || focused_is_transient_child {
				self.focused_x11_window = None;
				if let Some(keyboard) = self.seat.get_keyboard() {
					let serial = smithay::utils::SERIAL_COUNTER.next_serial();
					keyboard.set_focus(self, None, serial);
				}
			}
			self.reevaluate_focus();
		}
	}

	/// Check if an X11 window is transient-for (directly or transitively)
	/// the currently focused X11 window. Walks the transient-for chain
	/// upward to support nested popups (submenus, tooltips inside menus).
	pub(super) fn is_transient_of_focused(&self, window_id: u32) -> bool {
		let focused_id = match self.focused_x11_window {
			Some(id) => id,
			None => return false,
		};
		if window_id == focused_id {
			return true;
		}
		let mut current = window_id;
		let mut visited = std::collections::HashSet::new();
		visited.insert(current);
		for _ in 0..10 {
			let parent = self
				.window_metadata
				.iter()
				.find(|(_, m)| m.x11_window_id == Some(current))
				.and_then(|(_, m)| m.transient_for);
			match parent {
				Some(p) if p == focused_id => return true,
				Some(p) if visited.insert(p) => current = p,
				_ => break,
			}
		}
		false
	}

	/// Apply a fullscreen state change requested by an X11 client.
	///
	/// Smithay's `XwmHandler` defaults are no-ops, so without this
	/// `_NET_WM_STATE_FULLSCREEN` is never set and clients that wait for the
	/// transition stall. `reevaluate_focus` then applies the geometry.
	///
	/// Gamescope: `handle_net_wm_state()`
	pub(super) fn set_x11_fullscreen(&mut self, window: &X11Surface, fullscreen: bool) {
		if let Err(e) = window.set_fullscreen(fullscreen) {
			tracing::warn!("Failed to set X11 fullscreen state: {e}");
			return;
		}

		// Keep fullscreen metadata current for focus ranking without polling.
		// `skip_and_not_fullscreen()` reads this cached state.
		if let Some(elem) = self.find_window_by_x11_surface(window)
			&& let Some(meta) = self.window_metadata.get_mut(&elem)
		{
			meta.fullscreen = fullscreen;
		}

		self.reevaluate_focus();
	}

	/// Build WindowMetadata from an X11 surface for focus priority decisions.
	pub(super) fn x11_surface_metadata(&self, window: &smithay::xwayland::xwm::X11Surface) -> WindowMetadata {
		// Derive app_id from the client's PID + process tree lookup.
		// Gamescope: get_appid_from_pid() walks /proc/<pid>/cmdline
		// looking for "SteamLaunch AppId=N" in the parent process chain.
		let pid = self.with_x11_focus(|xf| xf.get_window_pid(window.window_id()));
		let steam_pid = if pid != 0 { pid_in_own_namespace(pid) } else { 0 };
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			pid,
			steam_pid,
			"x11_surface_metadata: client PID"
		);
		let mut app_id = if pid != 0 { get_appid_from_pid(pid) } else { 0 };

		// STEAM_GAME / STEAM_BIGPICTURE per-window properties.
		let steam_app_id = self.with_x11_focus(|xf| xf.get_steam_app_id(window.window_id()));
		let steam_legacy_big_picture = self.with_x11_focus(|xf| xf.is_steam_big_picture(window.window_id()));

		// Steam mode makes STEAM_GAME authoritative; otherwise every window is
		// its own app. Legacy Big Picture is Steam's own app id (769).
		if self.steam_mode {
			if steam_app_id != 0 {
				app_id = steam_app_id;
			}
		} else {
			app_id = window.window_id();
		}
		if steam_legacy_big_picture {
			app_id = crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID;
			tracing::debug!(
				target: "focus",
				window_id = window.window_id(),
				app_id,
				"x11_surface_metadata: STEAM_BIGPICTURE detected"
			);
		}
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			app_id,
			"x11_surface_metadata: final app_id"
		);

		// Read STEAM_INPUT_FOCUS from the window property.
		// Mode 0 = normal (keyboard and pointer focus on same window).
		// Mode 2 = separate keyboard/pointer focus — keyboard stays
		// on the main window while pointer routes to overlay (Steam overlay).
		// Gamescope: reads steamInputFocusAtom property.
		let input_focus_mode = self.with_x11_focus(|xf| xf.get_input_focus_mode(window.window_id()));

		// Read STEAM_OVERLAY. Gamescope splits overlay windows into the
		// interactive overlay (full root-window width or asking for input) and
		// notifications (everything else) at focus time.
		let is_overlay = self.with_x11_focus(|xf| xf.get_steam_overlay_value(window.window_id())) != 0;
		let mut flags = WindowFlags::empty();

		// External overlays, streaming clients, VR targets.
		let is_external_overlay = self.with_x11_focus(|xf| {
			let external = xf.is_gamescope_external_overlay(window.window_id());
			if external {
				flags.insert(WindowFlags::EXTERNAL_OVERLAY);
			}
			if xf.is_steam_streaming_client(window.window_id()) {
				flags.insert(WindowFlags::STREAMING_CLIENT);
			}
			if xf.is_steam_streaming_client_video(window.window_id()) {
				flags.insert(WindowFlags::STREAMING_CLIENT_VIDEO);
			}
			if xf.get_vr_overlay_target(window.window_id()) != 0 {
				flags.insert(WindowFlags::VR_OVERLAY_TARGET);
			}
			external
		});

		// Overlay windows are not apps: parts of the focus code don't expect an
		// app id on them.
		if is_external_overlay {
			app_id = 0;
		}

		// System tray icons (_NET_WM_WINDOW_TYPE_DOCK) are excluded from focus.
		if matches!(window.window_type(), Some(smithay::xwayland::xwm::WmWindowType::Dock)) {
			flags.insert(WindowFlags::SYS_TRAY_ICON);
		}

		// Read window opacity for overlay selection (highest opacity wins).
		// Gamescope: reads _NET_WM_WINDOW_OPACITY property.
		let opacity = self.with_x11_focus(|xf| xf.get_window_opacity(window.window_id()));

		// Wine window styles: `_WINE_HWND_STYLE` / `_WINE_HWND_EXSTYLE` (0 when
		// unset). `WS_DISABLED` (0x80000000) in the style bitmask marks a
		// disabled window.
		let (hwnd_style, hwnd_style_ex) = self.with_x11_focus(|xf| {
			(
				xf.get_window_style(window.window_id()),
				xf.get_window_style_ex(window.window_id()),
			)
		});

		// Detect dialog windows from _NET_WM_WINDOW_TYPE.
		let is_dialog = matches!(window.window_type(), Some(smithay::xwayland::xwm::WmWindowType::Dialog));

		let has_transient_parent = window.is_transient_for().is_some();

		// `maybe_a_dropdown` comes from the WM normal hints: the client gave a
		// program-specified position with static gravity at a non-negative
		// origin. `requested_width/height` come from fixed min==max size hints.
		let (maybe_a_dropdown, requested_width, requested_height) = match window.size_hints() {
			Some(hints) => {
				use smithay::reexports::x11rb::properties::WmSizeHintsSpecification;
				let positioned = matches!(
					hints.position,
					Some((WmSizeHintsSpecification::ProgramSpecified, x, y)) if x >= 0 && y >= 0
				);
				let static_gravity = hints.win_gravity.map(u32::from) == Some(10);
				let (requested_width, requested_height) = match (hints.min_size, hints.max_size) {
					(Some((min_w, min_h)), Some((max_w, max_h)))
						if min_w > 0 && min_h > 0 && max_w > 0 && max_h > 0 && max_w == min_w && max_h == min_h =>
					{
						(max_w as u32, max_h as u32)
					},
					_ => (0, 0),
				};
				(positioned && static_gravity, requested_width, requested_height)
			},
			None => (false, 0, 0),
		};

		// skipTaskbar/skipPager are read from _NET_WM_STATE in gamescope.
		// Read both flags in a single X11 roundtrip.
		// Fall back to heuristic if the property is unavailable.
		let (skip_taskbar, skip_pager) = self.with_x11_focus(|xf| xf.get_net_wm_state_skip_flags(window.window_id()));
		let skip_taskbar = skip_taskbar || (window.is_override_redirect() && has_transient_parent);
		let skip_pager = skip_pager || (window.is_override_redirect() && has_transient_parent);

		let mut metadata = WindowMetadata {
			app_id,
			steam_app_id,
			steam_legacy_big_picture,
			is_overlay,
			has_hwnd_style: hwnd_style != 0,
			has_hwnd_style_ex: hwnd_style_ex != 0,
			// Smithay's XWM only surfaces InputOutput windows, so every window
			// here has c_class == InputOutput (matching gamescope's skip).
			// A window only gets metadata when it is mapped into the space
			// (map requests and override-redirect mappings), which is the same
			// set gamescope's window list holds. Smithay's `is_mapped()` tracks
			// wl_surface association instead and is still false at map time.
			map_state_viewable: true,
			class_input_output: true,
			outdated_interactive_focus: false,
			x11_window_id: Some(window.window_id()),
			pid,
			steam_pid,
			transient_for: window.is_transient_for(),
			skip_taskbar,
			skip_pager,
			is_dialog,
			maybe_a_dropdown,
			requested_width,
			requested_height,
			// Set by `map_window_request` and `configure_request`.
			size_above_output: None,
			hwnd_style,
			hwnd_style_ex,
			map_sequence: 0, // assigned by caller
			override_redirect: window.is_override_redirect(),
			is_x11: true,
			geometry: window.geometry(),
			fullscreen: window.is_fullscreen(),
			opacity,
			input_focus_mode,
			flags,
			damage_sequence: 0, // assigned by caller for game windows
		};
		metadata.classify_steam_surface(self.output_rect().size.w);
		metadata
	}

	/// Classify overlay, notification, external overlay, and input-focus
	/// windows. Gamescope: `DetermineAndApplyFocus()` window classification.
	///
	/// The interactive overlay spans the full root width or asks for input; any
	/// other Steam overlay is a notification (last one in stacking order wins).
	/// Only the highest-opacity external overlay is kept. `input_focus_window`
	/// is the last overlay that asked for input.
	pub(super) fn classify_special_windows(&mut self, windows: &[Window]) {
		// Output resize/reconnection can change the full-width boundary, even
		// when Steam's own window properties did not change.
		let output_width = self.output_rect().size.w;
		for window in windows {
			if let Some(meta) = self.window_metadata.get_mut(window) {
				meta.classify_steam_surface(output_width);
			}
		}
		let picked = crate::session::compositor::focus::pick_special_windows(
			windows
				.iter()
				.filter_map(|window| self.window_metadata.get(window).map(|meta| (window, meta))),
		);

		let overlay_changed = self.overlay_window != picked.overlay
			|| self.notification_window != picked.notification
			|| self.external_overlay_window != picked.external_overlay;
		let input_changed = self.input_focus_window != picked.input_focus;
		if overlay_changed || input_changed {
			tracing::debug!(
				target: "focus",
				overlay = ?picked.overlay.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
				notification = ?picked.notification.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
				external_overlay = ?picked.external_overlay.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
				input_focus = ?picked.input_focus.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
				"Special window classification changed"
			);
		}
		self.overlay_window = picked.overlay;
		self.notification_window = picked.notification;
		self.external_overlay_window = picked.external_overlay;
		self.input_focus_window = picked.input_focus;
		self.steam_overlay_input_active = self.input_focus_window.is_some();
		if overlay_changed {
			self.overlay_dirty = true;
			self.screen_dirty = true;
		}
		if input_changed {
			self.focus_state.mark_dirty();
		}
	}

	/// Whether a window has a committed compositor-visible buffer.
	pub(super) fn window_has_buffer(&self, window: &Window) -> bool {
		let surface_has_buffer = |s: &WlSurface| {
			smithay::backend::renderer::utils::with_renderer_surface_state(s, |st| st.buffer().is_some())
				.unwrap_or(false)
		};
		window.wl_surface().is_some_and(|s| surface_has_buffer(&s))
	}
}
