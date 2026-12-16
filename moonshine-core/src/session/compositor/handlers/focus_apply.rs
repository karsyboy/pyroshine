//! Applies a focus decision: stacking, activation, keyboard and pointer focus.

use smithay::backend::input::InputTime;
use smithay::desktop::Window;
use smithay::input::pointer::MotionEvent;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::seat::WaylandFocus;

use crate::session::compositor::focus::{
	InputTargets, KeyboardFocusTarget, WindowMetadata, published_active_window, route_input, steam_focus_contract,
};
use crate::session::compositor::state::MoonshineCompositor;
use crate::session::compositor::x11_focus::X11Focus;

/// X11 `RevertTo` modes of an input focus.
const REVERT_TO_NONE: i32 = 0;
const REVERT_TO_PARENT: i32 = 2;

impl MoonshineCompositor {
	/// Show `best` and route input to it, or to the overlay that asks for it.
	pub(super) fn apply_focus(&mut self, best: &Window) {
		let x11_window = best.x11_surface().map(|x11| x11.window_id());
		let previous_x11 = std::mem::replace(&mut self.focus.x11_window, x11_window);
		let previous = self.focus.window.replace(best.clone());
		// Focus changed if either the X11 window ID or the actual window changed.
		let window_changed =
			previous_x11 != x11_window || previous.as_ref().and_then(|w| w.wl_surface()) != best.wl_surface();
		if window_changed || self.foreground_tx.borrow().is_none() {
			self.refresh_foreground_application();
		}
		if window_changed {
			// When focus moves, all override windows are dismissed.
			self.clear_dropdowns();
		}

		let InputTargets {
			keyboard,
			pointer,
			mode,
		} = self.input_targets(best);
		if !window_changed && self.focus.pointer.as_ref() == Some(&pointer) && self.focus.input_mode == mode {
			self.focus.state.apply();
			return;
		}
		self.focus.pointer = Some(pointer.clone());
		// The input focus window is the pointer's target.
		self.raise_input_window(&pointer);
		let entered = self.focus_keyboard(&keyboard);
		self.focus_x11_keyboard(best, &keyboard, mode, entered);
		self.focus.input_mode = mode;

		// A window becoming the focus is taken out of an acknowledged iconic
		// state (see `minimize_request`); Wine restores the game on that
		// WM_STATE change. Never put a window back to iconic: some games
		// misbehave. Gamescope: `DetermineAndApplyFocus()` `set_wm_state`.
		if let Some(focused) = x11_window
			&& previous_x11 != x11_window
			&& let Some(x11_focus) = &self.x11.focus
		{
			x11_focus.set_wm_state_normal(focused);
			self.iconic_windows.remove(&focused);
		}
		self.enter_pointer(&pointer);
		self.focus.state.apply();
	}

	/// Where input goes while `best` is shown: to the last overlay that asked for
	/// input, else to `best`. Mode 2 keeps the keyboard on the game while the
	/// overlay takes pointer input. Gamescope: `DetermineAndApplyFocus()` input
	/// routing.
	///
	/// Steam's focus contract describes these final targets. Unchanged values are
	/// not rewritten (see [`X11Focus`]), so this publishes it on every pass.
	fn input_targets(&self, best: &Window) -> InputTargets<Window> {
		let unknown = WindowMetadata::default();
		let meta = |w: &Window| self.window_metadata.get(w).unwrap_or(&unknown);
		let targets = route_input(
			best,
			meta(best).input_focus_mode,
			self.focus
				.input
				.as_ref()
				.map(|overlay| (overlay, meta(overlay).input_focus_mode)),
		);
		if let Some(x11_focus) = &self.x11.focus {
			let contract = steam_focus_contract(meta(best), meta(&targets.pointer), meta(&targets.keyboard));
			x11_focus.set_focus_contract(&contract, &self.wayland_display);
		}
		targets
	}

	/// Raise the window that receives input. Gamescope does this on every focus
	/// pass (`inputFocus->Raise()`): a window regaining focus comes back above a
	/// previously raised window, and while the Steam overlay is up the input
	/// focus *is* the overlay, so it is kept above the game. Smithay's
	/// `map_element` always raises, so a game `configure_notify` would
	/// otherwise put the game back on top.
	fn raise_input_window(&mut self, window: &Window) {
		let on_top = self.space.elements().last() == Some(window);
		if !on_top && self.space.elements().any(|w| w == window) {
			self.space.raise_element(window, false);
			self.screen_dirty = true;
			tracing::debug!(
				target: "focus",
				x11_id = ?window.x11_surface().map(|x| x.window_id()),
				"Raised input focus window"
			);
		}
		// Raise it in the X stack too: Xwayland picks the window under the
		// pointer by X stacking, not by the scene. Left below a game mapped
		// after it, the Steam overlay never has the X pointer, and Chromium,
		// which counts as active only with the pointer over it while focus is
		// on Steam's toplevel, stops drawing `:focus` styles.
		if let Some(x11) = window.x11_surface()
			&& !x11.is_override_redirect()
			&& let Some(xwm) = self.x11.wm.as_mut()
			&& let Err(err) = xwm.raise_window(x11)
		{
			tracing::debug!(target: "focus", window_id = x11.window_id(), %err, "Failed to raise input focus window in the X stack");
		}
	}

	/// Activate `target` and give it the seat's keyboard. Entering an X11 window
	/// makes Smithay focus its toplevel. Returns whether the focus moved.
	fn focus_keyboard(&mut self, target: &Window) -> bool {
		let Some(keyboard) = self.seat.get_keyboard() else {
			set_window_activated(target, true);
			return false;
		};
		let current = keyboard.current_focus();
		let entered = current.as_ref().map(|focus| focus.window()) != Some(target);
		if entered && let Some(old) = &current {
			set_window_activated(old.window(), false);
		}
		set_window_activated(target, true);
		tracing::debug!(
			target: "focus",
			x11_id = ?target.x11_surface().map(|x| x.window_id()),
			wl_surface = ?target.wl_surface().map(|s| s.id()),
			"Setting keyboard focus"
		);
		let serial = SERIAL_COUNTER.next_serial();
		keyboard.set_focus(self, Some(KeyboardFocusTarget::from(target.clone())), serial);
		entered
	}

	/// Move the X server's input focus to the keyboard target, and publish
	/// `_NET_ACTIVE_WINDOW`.
	///
	/// Forcing XSetInputFocus is necessary for GloballyActive / WM_TAKE_FOCUS
	/// windows (WmHints { input: false }, e.g. HFW under Proton), where Smithay
	/// only sends WM_TAKE_FOCUS but never calls XSetInputFocus, so the game never
	/// receives FocusIn → WM_ACTIVATE.
	///
	/// `_NET_ACTIVE_WINDOW` tracks the real keyboard focus (wine >= 10 treats
	/// it as the foreground window), except that an X11 game stays active
	/// while the Steam overlay holds the keyboard over it.
	fn focus_x11_keyboard(&mut self, best: &Window, keyboard: &Window, mode: u32, entered: bool) {
		let Some(keyboard) = keyboard.x11_surface().map(|x11| x11.window_id()) else {
			self.focus.keyboard = None;
			self.focus.published_active = None;
			return;
		};
		let Some(x11_focus) = &self.x11.focus else {
			return;
		};
		if entered || self.focus.input_mode != mode || self.focus.keyboard != Some(keyboard) {
			// Watch before moving focus so this change is never mistaken
			// for a client taking focus (see `reclaim_keyboard_focus`).
			x11_focus.watch_keyboard_focus(keyboard);
			// A subwindow the client focused inside the target keeps focus.
			// Chromium in Steam's Big Picture toplevel is active (and draws
			// `:focus` styles such as the green Play button) only while
			// focus is inside its own window; with focus on the toplevel it
			// depends on the X pointer being over it. Gamescope restores
			// such a window too (`currentKeyboardFocusWindow`).
			let subwindow = self
				.focus
				.keyboard_subwindow
				.filter(|&(toplevel, _)| toplevel == keyboard)
				.map(|(_, subwindow)| subwindow)
				.or_else(|| x11_focus.get_input_focus())
				.filter(|&subwindow| x11_focus.is_subwindow_of(subwindow, keyboard));
			match subwindow {
				// Focus on a subwindow that goes returns to its toplevel.
				Some(subwindow) => x11_focus.set_input_focus_revert(subwindow, REVERT_TO_PARENT),
				None => x11_focus.set_input_focus_revert(keyboard, REVERT_TO_NONE),
			}
			self.focus.keyboard_subwindow = subwindow.map(|subwindow| (keyboard, subwindow));
			self.focus.keyboard = Some(keyboard);
			// A window that minimized itself when it lost keyboard focus
			// (Wine deactivating a fullscreen game while the Steam overlay
			// holds the keyboard) is restored as focus returns. Steam keeps
			// the focus window unchanged, so the restore for a new focus window
			// never runs, and Wine waits for WM_STATE before restoring.
			if self.iconic_windows.remove(&keyboard) {
				tracing::debug!(target: "focus", window_id = keyboard, "Keyboard focus returned; restoring iconic window");
				x11_focus.set_wm_state_normal(keyboard);
			}
		}
		// Checked on every pass: the result also depends on the focus
		// window, which can change while the overlay keeps the keyboard.
		let focus_app = self.window_metadata.get(best).map_or(0, |m| m.app_id);
		let active = published_active_window(keyboard, self.focus.x11_window, focus_app);
		if self.focus.published_active != Some(active) {
			tracing::debug!(target: "focus", active, keyboard, "Publishing _NET_ACTIVE_WINDOW");
			x11_focus.set_net_active_window(active);
			self.focus.published_active = Some(active);
		}
	}

	/// Send a motion event so that pointer focus moves to `target` now rather
	/// than when the user next moves the mouse.
	fn enter_pointer(&mut self, target: &Window) {
		let Some(surface) = target.wl_surface().map(|surface| surface.into_owned()) else {
			return;
		};
		// The window's origin in compositor space, not the cursor position:
		// Smithay computes the cursor within the surface as the difference, and
		// XWayland would otherwise deliver EnterNotify with event_x/y=0.
		let origin = self
			.space
			.element_geometry(target)
			.map(|g| g.loc.to_f64())
			.unwrap_or_default();
		tracing::debug!(
			target: "focus",
			surface_id = ?surface.id(),
			cursor = ?self.cursor_position,
			"apply_focus: sending initial pointer motion event"
		);
		let pointer = self.seat.get_pointer().expect("pointer should exist");
		let motion = MotionEvent {
			location: self.cursor_position,
			serial: SERIAL_COUNTER.next_serial(),
			time: InputTime::from_millis(self.clock.now().as_millis()),
		};
		pointer.motion(self, Some((surface, origin)), &motion);
		pointer.frame(self);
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
		let Some(desired) = self.focus.keyboard else {
			return;
		};
		let Some(x11_focus) = self.x11.focus.as_ref() else {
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
		let escaped = if X11Focus::is_no_window(actual) {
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
				self.focus.keyboard_subwindow = Some((desired, actual));
			}
			return;
		}
		tracing::debug!(target: "focus", desired, actual, "Keyboard focus taken by another window; reclaiming");
		x11_focus.set_input_focus_revert(desired, REVERT_TO_NONE);
		x11_focus.set_net_active_window(self.focus.published_active.unwrap_or(desired));
		x11_focus.flush();
	}

	/// Put the compositor's `_NET_ACTIVE_WINDOW` back after another client
	/// changed it. Smithay's XWM publishes every window that receives
	/// `FocusIn`, including the Steam overlay while it holds the keyboard over
	/// a game that must stay active (see `focus::published_active_window`).
	pub(in crate::session::compositor) fn restore_active_window(&mut self) {
		let (Some(want), Some(x11_focus)) = (self.focus.published_active, self.x11.focus.as_ref()) else {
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
