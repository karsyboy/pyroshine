//! Applies a focus decision: stacking, activation and keyboard focus.

use crate::session::compositor::focus::{KeyboardFocusTarget, WindowMetadata};
use crate::session::compositor::state::MoonshineCompositor;
use smithay::backend::input::InputTime;
use smithay::desktop::Window;
use smithay::input::pointer::MotionEvent;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::seat::WaylandFocus;
// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

impl MoonshineCompositor {
	/// Apply the selected focus window: set keyboard/pointer targets,
	/// XDG activation state, and Smithay keyboard focus.
	pub(super) fn apply_focus(&mut self, best: &Window) {
		// Clear override window when primary focus changes.
		// Gamescope: `wlserver_clear_dropdowns()` — when focus moves,
		// all override windows are dismissed.
		let old_focused_x11 = self.focused_x11_window;
		let old_focused_window = self.focused_window.clone();

		if let Some(x11) = best.x11_surface() {
			self.focused_x11_window = Some(x11.window_id());
		} else {
			// Wayland-native window: clear X11 focus tracking so stale X11
			// window IDs don't linger and mislead subsequent focus evaluations.
			self.focused_x11_window = None;
		}
		self.focused_window = Some(best.clone());

		// Focus changed if either the X11 window ID or the actual window changed.
		let focus_changed = old_focused_x11 != self.focused_x11_window
			|| old_focused_window.as_ref().and_then(|w| w.wl_surface()) != best.wl_surface();
		let foreground_missing = self.foreground_tx.borrow().is_none();
		if focus_changed || foreground_missing {
			self.refresh_foreground_application();
		}
		if focus_changed {
			self.clear_dropdowns();
		}

		// Input focus: the last overlay that asked for input, else the focus
		// window. Mode 2 keeps keyboard on the game while the overlay takes
		// pointer input. Gamescope: `DetermineAndApplyFocus()` input routing.
		let mode_of = |window: &Window| self.window_metadata.get(window).map_or(0, |m| m.input_focus_mode);
		let targets = crate::session::compositor::focus::route_input(
			best,
			mode_of(best),
			self.input_focus_window
				.as_ref()
				.map(|overlay| (overlay, mode_of(overlay))),
		);
		// Steam's focus contract describes these final targets. Unchanged
		// values are not rewritten (see `X11Focus`), so this runs every pass.
		if let Some(xf) = &self.x11_focus {
			let unknown = WindowMetadata::default();
			let meta = |w: &Window| self.window_metadata.get(w).unwrap_or(&unknown);
			let contract = crate::session::compositor::focus::steam_focus_contract(
				meta(best),
				meta(&targets.pointer),
				meta(&targets.keyboard),
			);
			xf.set_focus_contract(&contract, &self.wayland_display);
		}

		let input_focus = targets.pointer.clone();
		let input_focus_mode = targets.mode;
		let keyboard_target: Option<Window> = Some(targets.keyboard);

		// Pointer focus follows inputFocus — the overlay when it asks for input.
		let pointer_target: Option<Window> = Some(targets.pointer);
		if !focus_changed && self.pointer_focus_window == pointer_target && self.input_focus_mode == input_focus_mode {
			self.focus_state.apply();
			return;
		}
		self.pointer_focus_window = pointer_target.clone();

		// Raise the input focus window. Gamescope does this on every focus pass
		// (`inputFocus->Raise()`): a window regaining focus comes back above a
		// previously raised window, and while the Steam overlay is up the input
		// focus *is* the overlay, so it is kept above the game. Smithay's
		// `map_element` always raises, so a game `configure_notify` would
		// otherwise put the game back on top.
		let on_top = self.space.elements().last() == Some(&input_focus);
		if !on_top && self.space.elements().any(|w| w == &input_focus) {
			self.space.raise_element(&input_focus, false);
			self.screen_dirty = true;
			tracing::debug!(
				target: "focus",
				x11_id = ?input_focus.x11_surface().map(|x| x.window_id()),
				"Raised input focus window"
			);
		}
		// Raise it in the X stack too: Xwayland picks the window under the
		// pointer by X stacking, not by the scene. Left below a game mapped
		// after it, the Steam overlay never has the X pointer, and Chromium,
		// which counts as active only with the pointer over it while focus is
		// on Steam's toplevel, stops drawing `:focus` styles.
		if let Some(x11) = input_focus.x11_surface()
			&& !x11.is_override_redirect()
			&& let Some(xwm) = self.xwm.as_mut()
			&& let Err(err) = xwm.raise_window(x11)
		{
			tracing::debug!(target: "focus", window_id = x11.window_id(), %err, "Failed to raise input focus window in the X stack");
		}

		if let Some(old_target) = self.seat.get_keyboard().and_then(|k| k.current_focus())
			&& keyboard_target.as_ref() != Some(old_target.window())
		{
			set_window_activated(old_target.window(), false);
		}
		if let Some(target) = &keyboard_target {
			set_window_activated(target, true);
		}

		// Keyboard focus persistence.
		let primary_focus_changed = old_focused_x11 != self.focused_x11_window;
		if primary_focus_changed && let Some(x11) = keyboard_target.as_ref().and_then(|w| w.x11_surface()) {
			self.last_keyboard_focus_window = Some(x11.window_id());
		}

		// Set keyboard focus via Smithay seat. Entering an X11 window makes
		// Smithay focus its toplevel.
		let mut keyboard_entered = false;
		if let Some(keyboard) = self.seat.get_keyboard() {
			keyboard_entered = keyboard.current_focus().as_ref().map(|f| f.window()) != keyboard_target.as_ref();
			let serial = smithay::utils::SERIAL_COUNTER.next_serial();
			if let Some(ref target) = keyboard_target {
				tracing::debug!(
					target: "focus",
					x11_id = ?target.x11_surface().map(|x| x.window_id()),
					wl_surface = ?target.wl_surface().map(|s| s.id()),
					"Setting keyboard focus"
				);
				keyboard.set_focus(self, Some(KeyboardFocusTarget::from(target.clone())), serial);
			}
		}

		// Force XSetInputFocus for X11 windows — necessary for GloballyActive
		// / WM_TAKE_FOCUS windows (WmHints { input: false }, e.g. HFW under
		// Proton) where Smithay only sends WM_TAKE_FOCUS but never calls
		// XSetInputFocus, so the game never receives FocusIn → WM_ACTIVATE.
		//
		// `_NET_ACTIVE_WINDOW` tracks the real keyboard focus (wine >= 10 treats
		// it as the foreground window), except that an X11 game stays active
		// while the Steam overlay holds the keyboard over it; a window
		// regaining focus is pulled back to the normal WM state.
		let keyboard_focus_id = keyboard_target
			.as_ref()
			.and_then(|w| w.x11_surface())
			.map(|x| x.window_id());
		let input_changed =
			self.input_focus_mode != input_focus_mode || self.current_keyboard_focus_window != keyboard_focus_id;
		if let Some(ref x11_focus) = self.x11_focus
			&& let Some(kid) = keyboard_focus_id
		{
			if input_changed || keyboard_entered {
				// Watch before moving focus so this change is never mistaken
				// for a client taking focus (see `reclaim_keyboard_focus`).
				x11_focus.watch_keyboard_focus(kid);
				// A subwindow the client focused inside the target keeps focus.
				// Chromium in Steam's Big Picture toplevel is active (and draws
				// `:focus` styles such as the green Play button) only while
				// focus is inside its own window; with focus on the toplevel it
				// depends on the X pointer being over it. Gamescope restores
				// such a window too (`currentKeyboardFocusWindow`).
				let subwindow = self
					.keyboard_subwindow
					.filter(|&(toplevel, _)| toplevel == kid)
					.map(|(_, subwindow)| subwindow)
					.or_else(|| x11_focus.get_input_focus())
					.filter(|&subwindow| x11_focus.is_subwindow_of(subwindow, kid));
				if let Some(subwindow) = subwindow {
					// RevertToParent: focus on a subwindow that goes returns to
					// its toplevel rather than to None.
					x11_focus.set_input_focus_revert(subwindow, 2);
				} else {
					x11_focus.set_input_focus_revert(kid, 0);
				}
				self.keyboard_subwindow = subwindow.map(|subwindow| (kid, subwindow));
				self.current_keyboard_focus_window = Some(kid);
				// A window that minimized itself when it lost keyboard focus
				// (Wine deactivating a fullscreen game while the Steam overlay
				// holds the keyboard) is restored as focus returns. Steam keeps
				// the focus window unchanged, so the focus-change restore below
				// never runs, and Wine waits for WM_STATE before restoring.
				if self.iconic_windows.remove(&kid) {
					tracing::debug!(target: "focus", window_id = kid, "Keyboard focus returned; restoring iconic window");
					x11_focus.set_wm_state_normal(kid);
				}
			}
			// Checked on every pass: the result also depends on the focus
			// window, which can change while the overlay keeps the keyboard.
			let focus_app = self.window_metadata.get(best).map_or(0, |m| m.app_id);
			let active = crate::session::compositor::focus::published_active_window(
				kid,
				best.x11_surface().map(|x| x.window_id()),
				focus_app,
			);
			if self.published_active_window != Some(active) {
				tracing::debug!(target: "focus", active, keyboard = kid, "Publishing _NET_ACTIVE_WINDOW");
				x11_focus.set_net_active_window(active);
				self.published_active_window = Some(active);
			}
		} else if keyboard_focus_id.is_none() {
			self.current_keyboard_focus_window = None;
			self.published_active_window = None;
		}
		self.input_focus_mode = input_focus_mode;
		// A window becoming the focus is taken out of an acknowledged iconic
		// state (see `minimize_request`); Wine restores the game on that
		// WM_STATE change. Never put a window back to iconic: some games
		// misbehave. Gamescope: `DetermineAndApplyFocus()` `set_wm_state`.
		if let Some(focused) = self.focused_x11_window
			&& old_focused_x11 != self.focused_x11_window
			&& let Some(ref x11_focus) = self.x11_focus
		{
			x11_focus.set_wm_state_normal(focused);
			self.iconic_windows.remove(&focused);
		}

		// Send initial pointer motion event to the pointer focus window to establish
		// pointer focus so that subsequent mouse events are delivered there.
		// Use pointer_target (not keyboard_target) — when input_focus_mode != 0
		// the overlay gets pointer events while the game gets keyboard events.
		//
		// surface_loc is the window's origin in compositor space (from space
		// geometry), NOT the cursor position. Smithay computes cursor-within-
		// surface as (event.location - surface_loc), so using cursor_position
		// as surface_loc would always report the cursor at (0,0) inside the
		// window and cause XWayland to deliver EnterNotify with event_x/y=0.
		if let Some(ref target) = pointer_target {
			if let Some(x11) = target.x11_surface() {
				if let Some(wl_surface) = x11.wl_surface() {
					let window_loc = self
						.space
						.element_geometry(target)
						.map(|g| g.loc.to_f64())
						.unwrap_or_default();
					let pointer = self.seat.get_pointer().expect("pointer should exist");
					let serial = smithay::utils::SERIAL_COUNTER.next_serial();
					tracing::debug!(
						target: "focus",
						surface_id = ?wl_surface.id(),
						cursor = ?self.cursor_position,
						"apply_focus: sending initial pointer motion event"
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
			} else if target.wl_surface().is_some() {
				// For Wayland targets, establish pointer focus by sending a
				// motion event. Without this, pointer focus stays on the
				// previous surface until the user moves the mouse.
				let window_loc = self
					.space
					.element_geometry(target)
					.map(|g| g.loc.to_f64())
					.unwrap_or_default();
				let pointer = self.seat.get_pointer().expect("pointer should exist");
				let serial = smithay::utils::SERIAL_COUNTER.next_serial();
				tracing::debug!(
					target: "focus",
					surface_id = ?target.wl_surface().as_ref().map(|s| s.id()),
					cursor = ?self.cursor_position,
					"apply_focus: sending initial pointer motion event for Wayland"
				);
				if let Some(surface_cow) = target.wl_surface() {
					let wl_surface = surface_cow.as_ref().clone();
					pointer.motion(
						self,
						Some((wl_surface, window_loc)),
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

		// Mark focus as applied.
		self.focus_state.apply();
	}

	/// Take X keyboard focus back when a client moved it away from the
	/// compositor's chosen window to another toplevel, or dropped it to `None`.
	///
	/// Steam's CEF windows focus themselves (for example right after its
	/// overlay closes). Smithay's XWM then publishes them as
	/// `_NET_ACTIVE_WINDOW`, which Wine treats as losing the foreground: the
	/// game deactivates and a fullscreen one minimizes again. Focus moving to a
	/// window inside the chosen one (a Wine or CEF child) is kept. Gamescope:
	/// the `FocusOut` handling in `steamcompmgr`'s X event loop.
	pub(in crate::session::compositor) fn reclaim_keyboard_focus(&mut self) {
		let Some(desired) = self.current_keyboard_focus_window else {
			return;
		};
		let Some(x11_focus) = self.x11_focus.as_ref() else {
			return;
		};
		// A window that left the scene is handled by its unmap/destroy.
		if !self
			.space
			.elements()
			.any(|w| w.x11_surface().is_some_and(|x| x.window_id() == desired))
		{
			return;
		}
		let Some(actual) = x11_focus.get_input_focus() else {
			return;
		};
		if actual == desired {
			return;
		}
		let escaped = if crate::session::compositor::x11_focus::X11Focus::is_no_window(actual) {
			true
		} else {
			let chain = x11_focus.get_ancestor_chain(actual);
			// Inside the chosen window: a Wine/CEF child keeps focus.
			!chain.contains(&desired)
				&& chain.iter().any(|id| {
					self.space
						.elements()
						.any(|w| w.x11_surface().is_some_and(|x| x.window_id() == *id))
				})
		};
		if !escaped {
			// Remembered so that focusing this toplevel again restores it.
			if x11_focus.is_subwindow_of(actual, desired) {
				self.keyboard_subwindow = Some((desired, actual));
			}
			return;
		}
		tracing::debug!(target: "focus", desired, actual, "Keyboard focus taken by another window; reclaiming");
		x11_focus.set_input_focus_revert(desired, 0);
		x11_focus.set_net_active_window(self.published_active_window.unwrap_or(desired));
		x11_focus.flush();
	}

	/// Put the compositor's `_NET_ACTIVE_WINDOW` back after another client
	/// changed it. Smithay's XWM publishes every window that receives
	/// `FocusIn`, including the Steam overlay while it holds the keyboard over
	/// a game that must stay active (see `focus::published_active_window`).
	pub(in crate::session::compositor) fn restore_active_window(&mut self) {
		let (Some(want), Some(x11_focus)) = (self.published_active_window, self.x11_focus.as_ref()) else {
			return;
		};
		let actual = x11_focus.net_active_window();
		if actual == want {
			return;
		}
		tracing::debug!(target: "focus", want, actual, "_NET_ACTIVE_WINDOW changed by another client; restoring");
		x11_focus.set_net_active_window(want);
		x11_focus.flush();
	}
}

/// Set a window's activated state and deliver it. Smithay only stages the
/// XDG `activated` state, so a native toplevel would otherwise learn it with
/// whatever configure happens to follow; X11 windows apply it directly.
fn set_window_activated(window: &Window, activated: bool) {
	if window.set_activated(activated)
		&& let Some(toplevel) = window.toplevel()
		&& toplevel.is_initial_configure_sent()
	{
		toplevel.send_pending_configure();
	}
}
