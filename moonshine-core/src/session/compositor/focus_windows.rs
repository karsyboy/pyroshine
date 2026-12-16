//! Which windows are shown and which receive input, as the focus selection
//! decided. Mirrors gamescope's `focus_t`.

use smithay::desktop::Window;

use super::focus::FocusState;

#[derive(Default)]
pub(crate) struct FocusWindows {
	/// The presented application window (X11 or Wayland). Keyboard and pointer
	/// targets may separately follow an interactive overlay. Kept to deactivate
	/// the old window when focus changes, especially between Wayland windows,
	/// which have no X11 id.
	pub window: Option<Window>,
	/// X11 window id of `window`.
	pub x11_window: Option<u32>,

	/// Active override window (dropdown, menu, tooltip), raised above the
	/// application while the primary focus stays on it.
	/// Gamescope: `steamcompmgr_win_t::overrideWindow`.
	pub override_window: Option<Window>,
	/// Previous override kept painted under a nested popup so it does not blink
	/// out. Gamescope: `focus_t::overrideUnderlayWindow`.
	pub override_underlay: Option<Window>,
	/// Same-app decoration windows painted above the focus window.
	/// Gamescope: `focus_t::decorationWindows`.
	pub decorations: Vec<Window>,

	/// The interactive Steam overlay. Gamescope: `focus_t::overlayWindow`.
	pub overlay: Option<Window>,
	/// The passive Steam notification. Gamescope: `focus_t::notificationWindow`.
	pub notification: Option<Window>,
	/// A non-Steam overlay (Discord, OBS).
	/// Gamescope: `focus_t::externalOverlayWindow`.
	pub external_overlay: Option<Window>,

	/// Where pointer events go; differs from the keyboard's target when an
	/// overlay has `inputFocusMode != 0`. Gamescope: `focus_t::inputFocusWindow`.
	pub pointer: Option<Window>,
	/// The window that receives X input focus, separate from the presented one.
	pub input: Option<Window>,
	/// `STEAM_INPUT_FOCUS` of the input focus window last applied.
	pub input_mode: u32,
	/// X11 window last focused by the X server (gamescope's
	/// `currentKeyboardFocusWindow`).
	pub keyboard: Option<u32>,
	/// A subwindow the client focused inside `keyboard`, as `(toplevel,
	/// subwindow)`, such as Chromium's browser window inside Steam's Big Picture
	/// toplevel. Restored when the compositor focuses that toplevel again.
	pub keyboard_subwindow: Option<(u32, u32)>,
	/// The X11 window published as `_NET_ACTIVE_WINDOW` (see
	/// `focus::published_active_window`), restored whenever another client
	/// rewrites it. `None` while the keyboard is on a Wayland surface.
	pub published_active: Option<u32>,

	/// Whether the decision has to be made again.
	/// Gamescope: `focus_t::ulCurrentFocusSerial` and `MakeFocusDirty()`.
	pub state: FocusState,
}
