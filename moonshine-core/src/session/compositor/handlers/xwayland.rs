//! X11 windows: surface association and the window manager.

use std::os::fd::OwnedFd;

use crate::session::compositor::focus::{KeyboardFocusTarget, WindowFlags, WindowMetadata};
use crate::session::compositor::state::MoonshineCompositor;
use smithay::backend::input::InputTime;
use smithay::desktop::Window;
use smithay::input::pointer::MotionEvent;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Rectangle, Size};
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XwmHandler};

use super::geometry::{exceeds, fills};

// -- XWayland Shell Handler --

impl XWaylandShellHandler for MoonshineCompositor {
	fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
		&mut self.xwayland_shell_state
	}

	fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, surface: X11Surface) {
		tracing::debug!(
			window_id = surface.window_id(),
			wl_surface = ?wl_surface.id(),
			title = ?surface.title(),
			class = ?surface.class(),
			"X11 surface associated with wl_surface"
		);

		// Re-apply keyboard focus now that the wl_surface is available.
		//
		// When apply_focus() first ran (at X11 map-request time) the wl_surface
		// didn't exist yet, so Smithay couldn't send wl_keyboard.enter to the
		// game's surface.  For GloballyActive windows (WmHints { input: false },
		// WM_TAKE_FOCUS protocol — e.g. HFW under Proton) Smithay also does NOT
		// call XSetInputFocus; instead it sends a WM_TAKE_FOCUS ClientMessage
		// and waits for the client to call XSetInputFocus itself.  The game may
		// ignore that early WM_TAKE_FOCUS because it arrives before the window
		// is fully initialised.
		//
		// By forcing a leave→enter cycle here (clear focus, then re-apply) we
		// deliver a second WM_TAKE_FOCUS and a proper wl_keyboard.enter to the
		// game's actual wl_surface, matching the behaviour of the main branch's
		// ProxiedX11 → direct-Window focus transition that happened in the old
		// surface_associated handler.
		//
		// Only do this if the surface belongs to the currently focused window.
		let focused_id = self.focus.x11_window;
		if let Some(focused_id) = focused_id {
			if surface.window_id() != focused_id {
				return;
			}

			let focused_window = self
				.space
				.elements()
				.find(|w| w.x11_surface().is_some_and(|x| x.window_id() == focused_id))
				.cloned();

			if let Some(focused_window) = focused_window {
				tracing::debug!(
					target: "focus",
					window_id = focused_id,
					wl_surface = ?wl_surface.id(),
					"surface_associated: re-applying keyboard focus now that wl_surface is available"
				);

				if let Some(keyboard) = self.seat.get_keyboard() {
					// Clear focus first so the subsequent set_focus is seen as a
					// change (not "unchanged"), guaranteeing enter() is called and
					// WM_TAKE_FOCUS + wl_keyboard.enter are delivered.
					let serial = smithay::utils::SERIAL_COUNTER.next_serial();
					keyboard.set_focus(self, None, serial);
					let serial = smithay::utils::SERIAL_COUNTER.next_serial();
					keyboard.set_focus(self, Some(KeyboardFocusTarget::from(focused_window.clone())), serial);
				}

				// For GloballyActive windows (WmHints { input: false }, TakeFocus
				// protocol — e.g. HFW under Proton), Smithay's enter() only sends
				// WM_TAKE_FOCUS and never calls XSetInputFocus.  Wine may not
				// respond to WM_TAKE_FOCUS reliably at this stage, so we call
				// XSetInputFocus directly via our Xlib connection, mirroring
				// gamescope's sync_x11_focus().  This generates a direct FocusIn
				// event that Wine translates to WM_ACTIVATE, triggering audio
				// and cursor initialisation without requiring a click.
				if let Some(ref x11_focus) = self.x11.focus {
					x11_focus.set_input_focus(focused_id);
				}

				// Also establish pointer focus now that the surface exists.
				// surface_loc is the window's origin in compositor space (0,0
				// for fullscreen windows), not the cursor position.
				let window_loc = self
					.space
					.element_geometry(&focused_window)
					.map(|g| g.loc.to_f64())
					.unwrap_or_default();
				let pointer = self.seat.get_pointer().expect("pointer should exist");
				let serial = smithay::utils::SERIAL_COUNTER.next_serial();
				tracing::debug!(
					target: "focus",
					surface_id = ?wl_surface.id(),
					cursor = ?self.cursor_position,
					?window_loc,
					"surface_associated: sending initial pointer motion event"
				);
				pointer.motion(
					self,
					Some((wl_surface.clone(), window_loc)),
					&MotionEvent {
						location: self.cursor_position,
						serial,
						time: InputTime::from_millis(self.clock.now().as_millis()),
					},
				);
				pointer.frame(self);
			}
		}
	}
}

// -- XWM Handler (X11 Window Manager) --

impl MoonshineCompositor {
	/// Read a mapped window's metadata again, and let `update` take the fields
	/// the changed property stands for. Sequence numbers stay as they are.
	fn refresh_x11_metadata(&mut self, window: &X11Surface, update: impl FnOnce(&mut WindowMetadata, WindowMetadata)) {
		if let Some(elem) = self.find_window_by_x11_surface(window) {
			let refreshed = self.x11_surface_metadata(window);
			if let Some(meta) = self.window_metadata.get_mut(&elem) {
				update(meta, refreshed);
			}
		}
	}

	/// Move a window to its new parent's children.
	fn transient_parent_changed(&mut self, window: &X11Surface) {
		let Some(elem) = self.find_window_by_x11_surface(window) else {
			return;
		};
		let mut parents = (None, None);
		self.refresh_x11_metadata(window, |meta, new| {
			parents = (meta.transient_for, new.transient_for);
			meta.transient_for = new.transient_for;
			meta.skip_taskbar = new.skip_taskbar;
			meta.skip_pager = new.skip_pager;
			meta.maybe_a_dropdown = new.maybe_a_dropdown;
		});
		let (old_parent, new_parent) = parents;
		if let Some(old_parent) = old_parent
			&& let Some(children) = self.transient_children.get_mut(&old_parent)
		{
			children.retain(|window| *window != elem);
			if children.is_empty() {
				self.transient_children.remove(&old_parent);
			}
		}
		if let Some(new_parent) = new_parent {
			self.transient_children.entry(new_parent).or_default().push(elem);
		}
	}

	/// Steam overlay properties drive classification and z-order: mark them
	/// dirty so update_overlay_z_order runs this frame instead of polling.
	///
	/// Steam sets these after map; refresh just this window so focus doesn't
	/// have to re-read every window. `atom` is `None` for the opacity.
	fn overlay_property_changed(&mut self, window: &X11Surface, atom: Option<u32>) {
		if let Some(elem) = self.find_window_by_x11_surface(window) {
			let window_id = window.window_id();
			let (is_overlay, opacity, input_focus_mode) = self.with_x11_focus(|xf| {
				(
					xf.get_steam_overlay_value(window_id) != 0,
					xf.get_window_opacity(window_id),
					xf.get_input_focus_mode(window_id),
				)
			});
			let external = self
				.x11
				.focus
				.as_ref()
				.filter(|xf| atom.is_some_and(|atom| xf.is_external_overlay_property(atom)))
				.map(|xf| xf.is_gamescope_external_overlay(window_id));
			// External overlays have no app id; one that stops being one gets it back.
			let app_id = match external {
				Some(false) => Some(self.x11_surface_metadata(window).app_id),
				Some(true) => Some(0),
				None => None,
			};
			let output_width = self.output_rect().size.w;
			if let Some(meta) = self.window_metadata.get_mut(&elem) {
				meta.is_overlay = is_overlay;
				meta.geometry = window.geometry();
				meta.opacity = opacity;
				meta.input_focus_mode = input_focus_mode;
				if let (Some(external), Some(app_id)) = (external, app_id) {
					let old_flags = meta.flags;
					meta.flags.set(WindowFlags::EXTERNAL_OVERLAY, external);
					meta.app_id = app_id;
					if old_flags != meta.flags {
						tracing::debug!(
							xid = window_id,
							geometry = ?meta.geometry,
							opacity,
							old_class = ?old_flags,
							new_class = ?meta.flags,
							"External overlay classification changed"
						);
					}
				}
				meta.classify_steam_surface(output_width);
			}
		}
		self.overlay_dirty = true;
		self.screen_dirty = true;
		self.reevaluate_focus();
	}
}

impl XwmHandler for MoonshineCompositor {
	fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
		self.x11.wm.as_mut().expect("XWayland WM not initialized")
	}

	// Every application of the session may paste what another one copied.
	fn allow_selection_access(&mut self, _xwm: XwmId, selection: SelectionTarget) -> bool {
		selection == SelectionTarget::Clipboard
	}

	fn send_selection(&mut self, _xwm: XwmId, _selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
		self.paste_to_x11(mime_type, fd);
	}

	fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
		if selection == SelectionTarget::Clipboard {
			self.x11_copied(mime_types);
		}
	}

	fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
		if selection == SelectionTarget::Clipboard {
			self.x11_copy_gone();
		}
	}

	fn disconnected(&mut self, _xwm: XwmId) {
		// Smithay's X11 event source has seen the WM connection close and is
		// removing itself; session teardown waits for this before dropping
		// the WM (see `terminate_xwayland`).
		self.x11.wm_disconnected = true;
		tracing::debug!("X11 window manager connection closed");
	}

	fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
		match property {
			WmWindowProperty::Title | WmWindowProperty::Class => {
				if self.focus.window.as_ref().and_then(Window::x11_surface) == Some(&window) {
					self.refresh_foreground_application();
				}
			},
			WmWindowProperty::Other(atom) => {
				let Some(focus) = &self.x11.focus else {
					return;
				};
				if focus.is_app_id_property(atom) {
					self.refresh_x11_metadata(&window, |meta, new| meta.take_app(&new));
					self.reevaluate_focus();
					self.refresh_foreground_application();
				} else if focus.is_overlay_property(atom) {
					self.overlay_property_changed(&window, Some(atom));
				}
			},
			// Smithay reports `_NET_WM_WINDOW_OPACITY` apart from the STEAM_*
			// atoms; Steam hides overlays and notifications through either.
			WmWindowProperty::Opacity => self.overlay_property_changed(&window, None),
			// Only re-evaluate focus for properties that affect focus ranking, as
			// gamescope does. Any other Steam property is read by
			// `reevaluate_focus` itself.
			WmWindowProperty::Pid => {
				self.refresh_x11_metadata(&window, |meta, new| {
					meta.pid = new.pid;
					meta.steam_pid = new.steam_pid;
					meta.take_app(&new);
				});
				self.reevaluate_focus();
			},
			WmWindowProperty::Hints => {
				self.refresh_x11_metadata(&window, |meta, new| {
					meta.hwnd_style = new.hwnd_style;
					meta.hwnd_style_ex = new.hwnd_style_ex;
				});
				self.reevaluate_focus();
			},
			WmWindowProperty::WindowType => {
				self.refresh_x11_metadata(&window, |meta, new| {
					meta.is_dialog = new.is_dialog;
					meta.maybe_a_dropdown = new.maybe_a_dropdown;
				});
				self.reevaluate_focus();
			},
			WmWindowProperty::TransientFor => {
				self.transient_parent_changed(&window);
				self.reevaluate_focus();
			},
			_ => {},
		}
	}

	fn active_window_request(
		&mut self,
		_xwm: XwmId,
		window: X11Surface,
		_timestamp: u32,
		_currently_active_window: Option<X11Surface>,
	) {
		// `_NET_ACTIVE_WINDOW` only raises the window; focus is chosen by our
		// own selection (`pick_best_candidate`).
		let window_id = window.window_id();
		if let Some(w) = self.find_window_by_x11_surface(&window) {
			if self
				.window_metadata
				.get(&w)
				.is_some_and(|m| m.flags.contains(WindowFlags::NOTIFICATION))
			{
				return;
			}
			self.space.raise_element(&w, false);
		}
		tracing::debug!(target: "focus", window_id, "_NET_ACTIVE_WINDOW: raised window");
	}

	fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			title = ?window.title(),
			class = ?window.class(),
			"New X11 window"
		);
	}

	fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			title = ?window.title(),
			class = ?window.class(),
			"New X11 override-redirect window"
		);
	}

	fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
		self.read_xwayland();
		tracing::debug!(
			target: "focus",
			title = ?window.title(),
			class = ?window.class(),
			override_redirect = window.is_override_redirect(),
			wl_surface = ?window.wl_surface(),
			"X11 window map request"
		);

		// Grant the map request. The window keeps the geometry the client
		// asked for; `enforce_output_geometry` holds the focused game window
		// (fullscreen or Steam BPM) at the output size once focus is applied.
		if let Err(e) = window.set_mapped(true) {
			tracing::error!("Failed to set X11 window mapped: {e}");
			return;
		}
		let win = Window::new_x11_window(window.clone());
		self.space.map_element(win.clone(), (0, 0), true);

		// Store metadata for focus priority decisions.
		let mut meta = self.x11_surface_metadata(&window);
		let size = window.geometry().size;
		meta.size_above_output = exceeds(size, self.stream_output_size()).then_some(size);

		// Set map_sequence and damage_sequence for game windows.
		self.map_sequence_counter += 1;
		meta.map_sequence = self.map_sequence_counter;
		// Only mark dirty on window MAP to avoid focus jumping.
		if meta.has_game_id() {
			meta.damage_sequence = self.damage_sequence_counter;
			// If this is a game window being mapped, check if it should
			// take focus from the current focused window.
			if let Some(focused_id) = self.focus.x11_window {
				// Only trigger focus dirty if this game window has a higher
				// damage sequence than the focused window, indicating it's
				// "newer" and should potentially take focus.
				if let Some(focused_meta) = self
					.window_metadata
					.values()
					.find(|m| m.x11_window_id == Some(focused_id))
					&& meta.damage_sequence > focused_meta.damage_sequence
				{
					self.focus.state.mark_dirty();
				}
			}
		} else {
			meta.damage_sequence = 0;
		}

		// Register transient children index (read transient_for before moving meta).
		let parent_id = meta.transient_for;
		self.window_metadata.insert(win.clone(), meta);

		if let Some(parent_id) = parent_id {
			self.transient_children.entry(parent_id).or_default().push(win.clone());
		}

		// Re-evaluate focus based on priority ranking.
		self.reevaluate_focus();
	}

	fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
		self.read_xwayland();
		tracing::debug!(
			target: "focus",
			title = ?window.title(),
			class = ?window.class(),
			geometry = ?window.geometry(),
			"X11 override-redirect window mapped"
		);
		let location = window.geometry().loc;
		let win = Window::new_x11_window(window.clone());
		// Map with activate=false so the game window keeps
		// _NET_WM_STATE_FOCUSED.  Wine uses that property to determine
		// the foreground window and only delivers input to it.
		self.space.map_element(win.clone(), location, false);

		// Store metadata for focus priority decisions (override-redirect
		// windows like dropdowns/menus are tracked but deprioritized).
		let meta = self.x11_surface_metadata(&window);
		let parent_id = meta.transient_for;
		let is_dropdown = meta.is_dropdown();

		// Insert metadata BEFORE calling is_transient_of_focused so that
		// the transient chain lookup can find this window's parent entry.
		self.window_metadata.insert(win.clone(), meta);

		let is_focused_child = self.is_transient_of_focused(window.window_id());

		// Register transient children index.
		if let Some(parent_id) = parent_id {
			self.transient_children.entry(parent_id).or_default().push(win.clone());
		}

		// Track as override window if it's a transient child of the
		// currently focused window. Override windows (dropdowns, menus,
		// tooltips) appear on top while the primary focus remains on
		// the main game window. Gamescope: `wlserver_notify_dropdown()`.
		if is_focused_child && is_dropdown {
			// Re-read metadata from map.
			let meta = self.window_metadata.get(&win).expect("metadata was just inserted");

			// Validate the dropdown is on-screen (Task 3.1).
			let output_size = self.output_rect().size;
			let geo = &meta.geometry;
			let on_screen = geo.loc.x + geo.size.w > 0
				&& geo.loc.x < output_size.w
				&& geo.loc.y + geo.size.h > 0
				&& geo.loc.y < output_size.h;
			if !on_screen {
				tracing::debug!(
					target: "focus",
					window_id = win.x11_surface().map(|x| x.window_id()),
					"Rejecting dropdown: off-screen"
				);
				return;
			}

			// Ensure notification/external-overlay classification is up to date
			// before notify_dropdown checks for conflicts with those windows.
			let windows: Vec<_> = self.space.elements().cloned().collect();
			self.classify_special_windows(&windows);

			// Register the dropdown with the compositor state.
			// This checks for conflicts with notification/external overlay windows.
			// Do NOT give keyboard focus to the dropdown — keyboard focus
			// stays on the previously focused window (keyboard focus
			// persistence). Gamescope keeps keyboard focus on the main game
			// window while dropdowns only receive pointer events.
			let _ = self.notify_dropdown(win.clone(), location.x, location.y);
		} else if !is_dropdown {
			// Non-dropdown override-redirect windows (STEAM_OVERLAY,
			// notifications, external overlays) also need focus
			// reevaluation so they can become overlay_window or update
			// pointer/keyboard routing immediately.
			self.reevaluate_focus();
		}
	}

	fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			override_redirect = window.is_override_redirect(),
			"X11 window unmapped"
		);
		self.retire_x11_window(window.window_id());
		if !window.is_override_redirect() {
			let _ = window.set_mapped(false);
		}
	}

	fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(target: "focus", window_id = window.window_id(), "X11 window destroyed");
		// Usually already retired by its unmap; a window destroyed while still
		// mapped (or whose unmap was not observed) is retired here the same way.
		self.retire_x11_window(window.window_id());
	}

	fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
		// Wine iconifies a fullscreen game that loses activation (for example
		// when the Steam overlay takes keyboard focus) with WM_CHANGE_STATE and
		// then waits for the WM to update WM_STATE before any further state
		// change, including the restore. Left unanswered, the game stays
		// minimized and stops presenting for good. Acknowledge the state like
		// gamescope without unmapping: the window keeps its place in the scene
		// and focus ranking. `apply_focus` marks it Normal again when it
		// becomes the focus or regains keyboard focus, and Wine restores it.
		tracing::debug!(target: "focus", window_id = window.window_id(), "WM_CHANGE_STATE iconic acknowledged");
		if let Some(x11_focus) = &self.x11.focus {
			x11_focus.set_wm_state_iconic(window.window_id());
			x11_focus.flush();
			self.iconic_windows.insert(window.window_id());
		}
	}

	fn configure_request(
		&mut self,
		_xwm: XwmId,
		window: X11Surface,
		x: Option<i32>,
		y: Option<i32>,
		w: Option<u32>,
		h: Option<u32>,
		_reorder: Option<Reorder>,
	) {
		// Keep primary XWayland windows at the virtual output geometry, or at a
		// requested size above the stream's (`fit_output_to_game`). Capture
		// sizing still comes from their actual committed buffers; content that
		// does not match the output is scaled by the compositor.
		let elem = self.find_window_by_x11_surface(&window);
		if let Some(elem) = elem.filter(|e| self.window_metadata.get(e).is_some_and(|m| m.should_fill_output())) {
			let current = window.geometry().size;
			let requested = Size::from((w.map_or(current.w, |w| w as i32), h.map_or(current.h, |h| h as i32)));
			// A request to fill the output as it is (Wine maximizing again to
			// a screen grown for this game) keeps the recorded size: recording
			// it would grow the screen once more, and Wine would follow.
			let fills_output = fills(requested, self.output_rect().size);
			let above = exceeds(requested, self.stream_output_size()).then_some(requested);
			let changed = !fills_output
				&& self
					.window_metadata
					.get_mut(&elem)
					.is_some_and(|meta| std::mem::replace(&mut meta.size_above_output, above) != above);
			if changed {
				// Fit the output to (or back from) the new size if this is
				// the focus window, before answering with its geometry.
				self.reevaluate_focus();
			}
			let geo = self.fill_output_geometry(&elem);
			let _ = window.configure(geo);
			return;
		}

		// Grant the request, position included, as a desktop window manager
		// would: Wine centers a game set to a resolution below the screen's
		// itself, and the scene is drawn as the X server places each window.
		// Answering with `geometry()` (relative to the window, so at 0,0)
		// moved every window that resized itself to the screen's corner.
		// `enforce_output_geometry` corrects a game window that resizes itself
		// away from the output.
		let mut geo = Rectangle::new(window.last_configure().loc, window.geometry().size);
		if let Some(x) = x {
			geo.loc.x = x;
		}
		if let Some(y) = y {
			geo.loc.y = y;
		}
		if let Some(w) = w {
			geo.size.w = w as i32;
		}
		if let Some(h) = h {
			geo.size.h = h as i32;
		}
		let _ = window.configure(geo);
	}

	fn configure_notify(
		&mut self,
		_xwm: XwmId,
		window: X11Surface,
		geometry: Rectangle<i32, Logical>,
		_above: Option<u32>,
	) {
		// Update position in space and refresh geometry metadata.
		let Some(elem) = self.find_window_by_x11_surface(&window) else {
			return;
		};
		self.space.map_element(elem.clone(), geometry.loc, false);

		let output_width = self.output_rect().size.w;
		if let Some(meta) = self.window_metadata.get_mut(&elem) {
			meta.geometry = geometry;
			meta.classify_steam_surface(output_width);
		}
		self.overlay_dirty = true;
		self.screen_dirty = true;
		self.reevaluate_focus();
	}

	fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			title = ?window.title(),
			"X11 fullscreen request"
		);
		self.set_x11_fullscreen(&window, true);
	}

	fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
		tracing::debug!(
			target: "focus",
			window_id = window.window_id(),
			title = ?window.title(),
			"X11 unfullscreen request"
		);
		self.set_x11_fullscreen(&window, false);
	}

	fn resize_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32, _resize_edge: ResizeEdge) {
		// Interactive resize not needed for headless compositor.
	}

	fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {
		// Interactive move not needed for headless compositor.
	}
}
