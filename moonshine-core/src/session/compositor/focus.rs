//! Window focus management for the Moonshine compositor.
//!
//! Two concerns are handled here:
//!
//! 1. **KeyboardFocusTarget** — A wrapper around `Window` that implements
//!    Smithay's `KeyboardTarget`, `IsAlive`, and `WaylandFocus` traits.
//!    This is the type used by Smithay's seat keyboard focus system.
//!
//! 2. **Focus priority ranking** — Gamescope-style logic for deciding which
//!    window should receive focus when multiple windows are present. See the
//!    module-level documentation for the full decision tree.

use std::borrow::Cow;

use bitflags::bitflags;
use smithay::backend::input::{InputTime, KeyState};
use smithay::desktop::{Window, WindowSurface};
use smithay::input::Seat;
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Serial};
use smithay::wayland::seat::WaylandFocus;

use crate::session::compositor::state::MoonshineCompositor;

// ============================================================================
// KeyboardFocusTarget — Smithay keyboard focus wrapper
// ============================================================================

/// Focus target for keyboard input. Wraps a `Window` and delegates keyboard
/// events to the underlying Wayland or X11 surface.
///
/// This was simplified from an enum (with `X11`, `Wayland`, and `ProxiedX11`
/// variants) to a newtype wrapper. The `ProxiedX11` variant was removed when
/// the proxy surface mechanism was eliminated — proxy surfaces were used to
/// route keyboard events through an intermediary X11 window, but the current
/// architecture routes keyboard input directly via `Window::underlying_surface()`
/// dispatch, making the proxy indirection unnecessary.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyboardFocusTarget(Window);

impl KeyboardFocusTarget {
	/// Get a reference to the inner Window.
	pub fn window(&self) -> &Window {
		&self.0
	}
}

impl IsAlive for KeyboardFocusTarget {
	#[inline]
	fn alive(&self) -> bool {
		self.0.alive()
	}
}

impl WaylandFocus for KeyboardFocusTarget {
	#[inline]
	fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
		self.0.wl_surface()
	}
}

impl From<Window> for KeyboardFocusTarget {
	#[inline]
	fn from(w: Window) -> Self {
		KeyboardFocusTarget(w)
	}
}

/// Delegate a `KeyboardTarget` method to the underlying Wayland or X11 surface.
///
/// Collapses four nearly-identical match arms (`enter`, `leave`, `key`,
/// `modifiers`) into a single macro invocation.
macro_rules! delegate_keyboard {
	($method:ident($($param:ident : $ty:ty),* $(,)?) -> $ret:ty) => {
		fn $method(&self, $($param: $ty),*) -> $ret {
			match self.0.underlying_surface() {
				WindowSurface::Wayland(w) => KeyboardTarget::$method(w.wl_surface(), $($param),*),
				WindowSurface::X11(s) => KeyboardTarget::$method(s, $($param),*),
			}
		}
	};
}

impl KeyboardTarget<MoonshineCompositor> for KeyboardFocusTarget {
	delegate_keyboard!(
		enter(
			seat: &Seat<MoonshineCompositor>,
			data: &mut MoonshineCompositor,
			keys: Vec<KeysymHandle<'_>>,
			serial: Serial,
		) -> ()
	);
	delegate_keyboard!(leave(seat: &Seat<MoonshineCompositor>, data: &mut MoonshineCompositor, serial: Serial) -> ());
	delegate_keyboard!(
		key(
			seat: &Seat<MoonshineCompositor>,
			data: &mut MoonshineCompositor,
			key: KeysymHandle<'_>,
			state: KeyState,
			serial: Serial,
			time: InputTime,
		) -> ()
	);
	delegate_keyboard!(
		modifiers(
			seat: &Seat<MoonshineCompositor>,
			data: &mut MoonshineCompositor,
			modifiers: ModifiersState,
			serial: Serial,
		) -> ()
	);
}

// ============================================================================
// Focus priority ranking — gamescope-style decision tree
// ============================================================================

/// Metadata collected about each window for focus priority decisions.
/// Mirrors the relevant fields from `steamcompmgr_win_t` in gamescope.
#[derive(Debug, Clone, Default)]
pub(crate) struct WindowMetadata {
	/// A window of Pyroshine's own (`session::console_choice`), which any other one is in front of.
	pub gives_way: bool,

	/// Application/game ID (0 = not a game). Mirrors `steamcompmgr_win_t::appID`.
	/// Gamescope detects this via _NET_WM_PID + walking `/proc/<pid>/cmdline`
	/// for "SteamLaunch AppId=N" in the parent process chain.
	pub app_id: u32,

	/// `STEAM_GAME` property: the app id the window belongs to (0 when unset).
	/// Mirrors `steamcompmgr_win_t::steamAppID`.
	pub steam_app_id: u32,

	/// `STEAM_LEGACY_BIG_PICTURE` property set. Mirrors
	/// `steamcompmgr_win_t::isSteamLegacyBigPicture`.
	pub steam_legacy_big_picture: bool,

	/// Raw `STEAM_OVERLAY` property: the window is a Steam overlay/notification
	/// before the interactive/notification split. Mirrors `steamcompmgr_win_t::isOverlay`.
	pub is_overlay: bool,

	/// `_WINE_HWND_STYLE`/`_WINE_HWND_EXSTYLE` were present.
	pub has_hwnd_style: bool,
	pub has_hwnd_style_ex: bool,

	/// X11 map_state == IsViewable.
	pub map_state_viewable: bool,

	/// X11 window c_class == InputOutput (false for InputOnly).
	pub class_input_output: bool,

	/// Set when the window was picked while it had no committed buffer, so the
	/// real presenting focus can lag until it draws. Gamescope:
	/// `steamcompmgr_win_t::outdatedInteractiveFocus`.
	pub outdated_interactive_focus: bool,

	/// X11 window ID of this window (None for Wayland-only windows).
	pub x11_window_id: Option<u32>,

	/// Owning client PID in the compositor's PID namespace, for `/proc` (0 when
	/// unknown).
	pub pid: u32,

	/// The same process's PID as it and Steam see it: in the application
	/// sandbox's PID namespace it differs from `pid`. Published to Steam in
	/// `GAMESCOPE_FOCUSABLE_WINDOWS`; 0 when unknown (then `pid` is published).
	pub steam_pid: u32,

	/// X11 window ID of the transient-for parent (None = no parent).
	pub transient_for: Option<u32>,

	/// Window has _NET_WM_STATE_SKIP_TASKBAR set.
	pub skip_taskbar: bool,

	/// Window has _NET_WM_STATE_SKIP_PAGER set.
	pub skip_pager: bool,

	/// Window type is _NET_WM_WINDOW_TYPE_DIALOG.
	pub is_dialog: bool,

	/// Window identified as a dropdown candidate (popup menu, etc.).
	pub maybe_a_dropdown: bool,

	/// Fixed requested size from min==max size hints (0 when unset).
	pub requested_width: u32,
	pub requested_height: u32,

	/// The size the client gave its window (when mapping it or in a
	/// `ConfigureRequest`) while that size exceeded the output. A window held
	/// at the output size keeps this size instead; see
	/// `fill_output_geometry`.
	pub size_above_output: Option<smithay::utils::Size<i32, smithay::utils::Logical>>,

	/// `_WINE_HWND_STYLE` bits (0 when unset).
	pub hwnd_style: u32,

	/// `_WINE_HWND_EXSTYLE` bits (0 when unset).
	pub hwnd_style_ex: u32,

	/// Monotonically increasing sequence number assigned at window map time.
	/// Used as a tiebreaker for game windows.
	pub map_sequence: u64,

	/// Window is override-redirect.
	pub override_redirect: bool,

	/// True if this window is an X11 window (vs native Wayland).
	pub is_x11: bool,

	/// Window geometry — used to detect 1x1 "useless" windows.
	pub geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,

	/// Whether the window is fullscreen.
	pub fullscreen: bool,

	/// Window opacity (0-255). Used to select the highest-opacity overlay.
	/// Gamescope: `win->opacity` — 0 = fully transparent, 255 = opaque.
	pub opacity: u32,

	/// STEAM_INPUT_FOCUS window property.
	/// 0 = normal (keyboard and pointer focus on same window).
	/// 2 = separate keyboard/pointer focus — keyboard stays on main window
	///     while pointer routes to overlay (used by Steam overlay).
	/// Gamescope: reads steamInputFocusAtom property.
	pub input_focus_mode: u32,

	/// Classification flags for overlay/tray/streaming windows.
	/// Packed into a single u8 — these 7 bools are set once during metadata
	/// construction and read only in `build_candidates` filtering.
	/// See `WindowFlags` for individual bit definitions.
	pub flags: WindowFlags,

	/// Monotonically increasing damage sequence counter, incremented on each
	/// surface commit for game windows (app_id != 0). Used to detect when
	/// a game window has drawn since the last focus change.
	pub damage_sequence: u64,
}

impl WindowMetadata {
	/// Take the application a window belongs to from newly read metadata.
	pub fn take_app(&mut self, new: &Self) {
		self.app_id = new.app_id;
		self.steam_app_id = new.steam_app_id;
		self.steam_legacy_big_picture = new.steam_legacy_big_picture;
	}

	pub fn accepts_pointer_input(&self) -> bool {
		self.opacity != 0 && !self.flags.contains(WindowFlags::NOTIFICATION)
	}

	pub fn excluded_from_primary_focus(&self) -> bool {
		self.flags.intersects(
			WindowFlags::OVERLAY
				| WindowFlags::NOTIFICATION
				| WindowFlags::EXTERNAL_OVERLAY
				| WindowFlags::SYS_TRAY_ICON,
		)
	}

	pub fn classify_steam_surface(&mut self, output_width: i32) {
		let old_flags = self.flags;
		let interactive = self.is_overlay && (self.geometry.size.w >= output_width || self.input_focus_mode != 0);
		self.flags.set(WindowFlags::OVERLAY, interactive);
		self.flags
			.set(WindowFlags::NOTIFICATION, self.is_overlay && !interactive);
		if self.flags != old_flags {
			tracing::debug!(xid = ?self.x11_window_id, geometry = ?self.geometry,
                steam_overlay = self.is_overlay, steam_input_focus = self.input_focus_mode,
                opacity = self.opacity, old_class = ?old_flags, new_class = ?self.flags,
                "Steam surface classification changed");
		}
	}

	/// The window's `GAMESCOPE_FOCUSED_WINDOW` identity: its X11 window ID, or
	/// a compositor-assigned ID for a native Wayland (XDG) window.
	///
	/// Gamescope gives XDG windows their own serial rather than an X11 ID. The
	/// native ID here is fixed for the window's mapped lifetime (its map
	/// sequence) and has bit 31 set, so it can never equal an X11 XID (XIDs fit
	/// in 29 bits) or name an unrelated X11 window.
	pub fn steam_window_id(&self) -> u32 {
		self.x11_window_id
			.unwrap_or(0x8000_0000 | (self.map_sequence as u32 & 0x7fff_ffff))
	}

	/// Returns `true` if this window has a game ID (non-zero appID).
	/// Gamescope: `win_has_game_id()`
	pub fn has_game_id(&self) -> bool {
		self.app_id != 0
	}

	/// Returns `true` if the window is override-redirect.
	/// Gamescope: `win_is_override_redirect()` — ignores 1x1 "useless" windows.
	pub fn is_override_redirect(&self) -> bool {
		self.override_redirect && !self.is_useless()
	}

	/// Returns `true` if the window is a system tray icon or 1x1 ("useless").
	pub fn is_useless(&self) -> bool {
		self.flags.contains(WindowFlags::SYS_TRAY_ICON) || (self.geometry.size.w == 1 && self.geometry.size.h == 1)
	}

	/// Returns `true` if the window is a dropdown candidate.
	pub fn is_dropdown(&self) -> bool {
		// Warframe (230410): positioned transient popups with skip flags.
		if self.app_id == 230410
			&& self.maybe_a_dropdown
			&& self.transient_for.is_some()
			&& (self.skip_pager || self.skip_taskbar)
		{
			return !self.is_useless();
		}
		// Antichamber (219890) splash screen.
		if self.app_id == 219890 {
			return false;
		}

		// WS_EX_CONTROLPARENT | WS_EX_LAYERED, excluding WS_EX_APPWINDOW.
		const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
		const WS_EX_APPWINDOW: u32 = 0x0004_0000;
		const WS_EX_LAYERED: u32 = 0x0008_0000;
		if self.has_hwnd_style_ex
			&& (self.hwnd_style_ex & (WS_EX_CONTROLPARENT | WS_EX_LAYERED)) == (WS_EX_CONTROLPARENT | WS_EX_LAYERED)
			&& self.hwnd_style_ex & WS_EX_APPWINDOW == 0
		{
			return true;
		}

		// Forza Horizon 4/5 background window.
		if (self.app_id == 1293830 || self.app_id == 1551360)
			&& self.maybe_a_dropdown
			&& self.requested_width == 0
			&& self.requested_height == 0
		{
			return false;
		}

		let valid_maybe_a_dropdown = self.maybe_a_dropdown
			&& ((!self.is_dialog || (self.transient_for.is_none() && self.skip_and_not_fullscreen()))
				&& (self.skip_pager || self.skip_taskbar));

		(valid_maybe_a_dropdown || self.is_override_redirect()) && !self.is_useless()
	}

	/// Returns `true` if the window is disabled (`WS_DISABLED`, 0x80000000).
	pub fn is_disabled(&self) -> bool {
		if !self.has_hwnd_style {
			return false;
		}
		self.hwnd_style & 0x8000_0000 != 0
	}

	/// Returns `true` if this is a Steam Big Picture window.
	/// Gamescope: detects STEAM_LEGACY_BIG_PICTURE property.
	pub fn is_steam_big_picture(&self) -> bool {
		self.app_id == crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID
	}

	/// Returns `true` if the window is Steam's own UI.
	/// Gamescope: `window_is_steam()` — legacy BPM flag or app id 769.
	pub fn is_steam(&self) -> bool {
		self.steam_legacy_big_picture || self.app_id == crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID
	}

	/// Returns `true` for Steam's own UI below its overlays: Big Picture and
	/// its windows, which a game that takes focus covers. Gamescope paints
	/// only the focus window and the layers above it, so the parts of the
	/// output a smaller game leaves are black rather than Steam's.
	pub fn is_steam_backdrop(&self) -> bool {
		self.is_steam()
			&& !self
				.flags
				.intersects(WindowFlags::OVERLAY | WindowFlags::NOTIFICATION | WindowFlags::EXTERNAL_OVERLAY)
	}

	/// Returns `true` if Steam's focus contract can identify this window.
	pub fn is_steam_controlled_candidate(&self) -> bool {
		self.has_game_id() || self.is_steam() || self.flags.contains(WindowFlags::STREAMING_CLIENT)
	}

	/// Returns `true` if the window should be held at the output size.
	///
	/// Only a window that actually went fullscreen is held at the output size;
	/// a windowed launcher (e.g. Rockstar Games Launcher at 1280x600) keeps its
	/// own size and is scaled by the compositor instead. Steam Big Picture
	/// counts even without the fullscreen state set. Dialogs, dropdowns, and
	/// overlay/notification windows keep their own size.
	pub fn should_fill_output(&self) -> bool {
		(self.fullscreen || self.is_steam_big_picture())
			&& self.has_game_id()
			&& self.transient_for.is_none()
			&& !self.is_dropdown()
			&& !self
				.flags
				.intersects(WindowFlags::OVERLAY | WindowFlags::NOTIFICATION | WindowFlags::EXTERNAL_OVERLAY)
	}

	/// Returns `true` if a window held at the output size keeps a larger size
	/// of its own, for the output to be fitted around it.
	///
	/// Only a game's size is a resolution it draws at. Steam creates Big
	/// Picture at 1280x800 on every screen and lays it out again at the size
	/// it is given, so keeping that size left bars beside Steam on a stream
	/// smaller than it on one axis (half a 1080p screen).
	pub fn keeps_size_above_output(&self) -> bool {
		self.should_fill_output() && !self.is_steam()
	}

	/// Returns `true` if the window has skipTaskbar AND skipPager but is not fullscreen.
	/// Gamescope: `win_skip_and_not_fullscreen()`
	pub fn skip_and_not_fullscreen(&self) -> bool {
		(self.skip_taskbar && self.skip_pager) && !self.fullscreen
	}
}

/// Steam's focus filter is meaningful only when at least one candidate is
/// represented in Steam's focus contract. Generic applications otherwise need
/// the compositor's normal focus ranking.
pub(crate) fn should_filter_to_steam<'a>(candidates: impl IntoIterator<Item = &'a WindowMetadata>) -> bool {
	candidates
		.into_iter()
		.any(WindowMetadata::is_steam_controlled_candidate)
}

bitflags! {
	/// Classification flags for overlay, tray, streaming, and VR windows.
	///
	/// These replace 7 individual bool fields on `WindowMetadata`, cutting the
	/// struct from 23 to ~16 fields and improving cache locality.
	/// Each flag corresponds to a gamescope `steamcompmgr_win_t` boolean field.
	#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
	pub struct WindowFlags: u8 {
		/// Interactive Steam overlay (full output width or STEAM_INPUT_FOCUS != 0).
		const OVERLAY = 1 << 0;
		/// Passive Steam overlay, with no interactive input request.
		const NOTIFICATION = 1 << 1;
		/// External overlay (GAMESCOPE_EXTERNAL_OVERLAY property).
		const EXTERNAL_OVERLAY = 1 << 2;
		/// Steam streaming client (STEAM_STREAMING_CLIENT property).
		const STREAMING_CLIENT = 1 << 3;
		/// Steam streaming client video (STEAM_STREAMING_CLIENT_VIDEO property).
		const STREAMING_CLIENT_VIDEO = 1 << 4;
		/// System tray icon (_NET_SYSTEM_TRAY_OPCODE client message).
		const SYS_TRAY_ICON = 1 << 5;
		/// VR overlay target (SteamGamescopeVROverlayTarget property).
		const VR_OVERLAY_TARGET = 1 << 6;

		/// Combined mask: all flags that cause a window to be skipped as a
		/// focus candidate in `build_candidates`.
		const SKIP_FOCUS = Self::OVERLAY.bits()
			| Self::NOTIFICATION.bits()
			| Self::EXTERNAL_OVERLAY.bits()
			| Self::STREAMING_CLIENT.bits()
			| Self::STREAMING_CLIENT_VIDEO.bits()
			| Self::SYS_TRAY_ICON.bits()
			| Self::VR_OVERLAY_TARGET.bits();
	}
}

/// Compute a priority key for a window. Higher tuple values mean higher focus
/// priority.
///
/// This replaces the old `window_priority_greater` comparison function. The old
/// approach returned `Ordering` via a cascading if-chain, but step 11
/// (transient-child promotion via direct parent-child check) violated
/// transitivity — which means `sort_by()` could produce unspecified behavior
/// (Rust's sort requires a strict total ordering).
///
/// The tuple approach guarantees a strict total ordering because tuple
/// comparison is inherently transitive.
///
/// Gamescope: `is_focus_priority_greater()` — cascading decision tree.
pub(crate) fn get_window_priority_key(
	w: &WindowMetadata,
) -> (bool, bool, bool, bool, bool, bool, bool, bool, bool, bool, u64, u64) {
	(
		!w.gives_way,                 // Applications over Pyroshine's own window
		w.has_game_id(),              // 1. Game windows over non-game
		!w.is_override_redirect(),    // 2. Non-override-redirect over override-redirect
		!w.is_useless(),              // 3. Non-1x1 over 1x1 (useless deprioritized)
		!w.is_dropdown(),             // 4. Non-dropdown over dropdown
		!w.is_disabled(),             // 5. Non-disabled over disabled
		!w.skip_and_not_fullscreen(), // 6. Non-skip-taskbar-pager over skip
		!w.is_dialog,                 // 7. Non-dialog over dialog (among dropdowns)
		!w.is_x11,                    // 8. XDG (non-X11) over X11
		w.transient_for.is_none(),    // 9. No transient parent over has parent (among dropdowns)
		w.map_sequence,               // 10. Later map_sequence for games (newer preferred)
		w.damage_sequence,            // 12. Most recent damage wins among games
	)
}

/// Returns `true` if the window is treated as its own "connector" under the
/// given strategy, in which case transient links are not followed for focus.
/// Gamescope: `win_treat_as_per_window()`.
pub(crate) fn win_treat_as_per_window(
	meta: &WindowMetadata,
	strategy: crate::session::compositor::VirtualConnectorStrategy,
) -> bool {
	use crate::session::compositor::VirtualConnectorStrategy;
	match strategy {
		VirtualConnectorStrategy::PerWindow => true,
		VirtualConnectorStrategy::PerAppId => meta.app_id == 0,
		VirtualConnectorStrategy::SingleApplication | VirtualConnectorStrategy::SteamControlled => false,
	}
}

/// Returns `true` if two windows belong to the same app (by app id or Steam
/// game id).
pub(crate) fn windows_share_app(a: &WindowMetadata, b: &WindowMetadata) -> bool {
	(a.app_id != 0 && a.app_id == b.app_id) || (a.steam_app_id != 0 && a.steam_app_id == b.steam_app_id)
}

/// Same-app override-redirect windows from another process are decorations
/// (e.g. a highlight overlay), not dropdowns.
pub(crate) fn is_same_app_override_decoration(candidate: &WindowMetadata, focus: &WindowMetadata) -> bool {
	if candidate.pid == focus.pid || !windows_share_app(candidate, focus) {
		return false;
	}
	// WS_EX_LAYERED | WS_EX_TRANSPARENT
	const WS_EX_LAYERED: u32 = 0x0008_0000;
	const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
	candidate.is_override_redirect()
		&& candidate.has_hwnd_style_ex
		&& (candidate.hwnd_style_ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)) == (WS_EX_LAYERED | WS_EX_TRANSPARENT)
}

/// Returns `true` if `override` is a valid override slot for `focus`.
pub(crate) fn is_good_override_candidate(override_meta: &WindowMetadata, focus: &WindowMetadata) -> bool {
	if override_meta.excluded_from_primary_focus() {
		return false;
	}
	let rect = override_meta.geometry;
	if is_same_app_override_decoration(override_meta, focus) {
		return false;
	}
	if override_meta.pid != focus.pid && !windows_share_app(override_meta, focus) {
		return false;
	}
	override_meta.x11_window_id != focus.x11_window_id
		&& (rect.loc.x + rect.size.w) > 0
		&& (rect.loc.y + rect.size.h) > 0
}

/// Classified special windows. Gamescope: the overlay, notification, external
/// overlay and input-focus picks of `DetermineAndApplyFocus()`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpecialWindows<W> {
	/// Interactive Steam overlay (highest opacity wins).
	pub overlay: Option<W>,
	/// Passive Steam notification (last in stacking order wins).
	pub notification: Option<W>,
	/// Non-Steam overlay (highest opacity wins).
	pub external_overlay: Option<W>,
	/// The last visible Steam overlay that requested input.
	pub input_focus: Option<W>,
}

impl<W> Default for SpecialWindows<W> {
	fn default() -> Self {
		Self {
			overlay: None,
			notification: None,
			external_overlay: None,
			input_focus: None,
		}
	}
}

/// Pick the special windows from already classified metadata, bottom to top.
///
/// A transparent (opacity 0) Steam surface holds no role: Steam hides a closed
/// overlay that way, so it can neither paint above the game nor keep input.
pub(crate) fn pick_special_windows<'a, W: Clone + 'a>(
	windows: impl IntoIterator<Item = (&'a W, &'a WindowMetadata)>,
) -> SpecialWindows<W> {
	let mut picked = SpecialWindows::default();
	let mut max_overlay_opacity = 0u32;
	let mut max_external_overlay_opacity = 0u32;
	for (window, meta) in windows {
		if meta.is_overlay && meta.opacity != 0 {
			let interactive = meta.flags.contains(WindowFlags::OVERLAY);
			if interactive && meta.opacity >= max_overlay_opacity {
				picked.overlay = Some(window.clone());
				max_overlay_opacity = meta.opacity;
			} else if !interactive {
				picked.notification = Some(window.clone());
			}
			if meta.input_focus_mode != 0 {
				picked.input_focus = Some(window.clone());
			}
		}
		if meta.flags.contains(WindowFlags::EXTERNAL_OVERLAY) && meta.opacity > max_external_overlay_opacity {
			picked.external_overlay = Some(window.clone());
			max_external_overlay_opacity = meta.opacity;
		}
	}
	picked
}

/// Keyboard and pointer targets for a focus pass.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InputTargets<W> {
	pub keyboard: W,
	pub pointer: W,
	/// `STEAM_INPUT_FOCUS` of the input focus window.
	pub mode: u32,
}

/// Route input between the focus window and an overlay requesting input.
///
/// The input focus is the overlay when one asks for input, else the focus
/// window; the pointer always follows it. Mode 2 keeps the keyboard on the
/// focus window. Gamescope: `DetermineAndApplyFocus()` input routing.
pub(crate) fn route_input<W: Clone>(focus: &W, focus_mode: u32, overlay: Option<(&W, u32)>) -> InputTargets<W> {
	let (input_focus, mode) = overlay.unwrap_or((focus, focus_mode));
	InputTargets {
		keyboard: if mode == 2 { focus.clone() } else { input_focus.clone() },
		pointer: input_focus.clone(),
		mode,
	}
}

/// The window published as `_NET_ACTIVE_WINDOW` for an X11 keyboard target.
///
/// Normally the keyboard window: Wine >= 10 treats `_NET_ACTIVE_WINDOW` as
/// its foreground window. While a Steam overlay holds the keyboard over an
/// X11 game (`STEAM_INPUT_FOCUS=1`), the game stays published instead. Under
/// gamescope's SteamOS session the game runs on its own Xwayland server
/// (`--xwayland-count 2`), so the overlay taking keyboard focus never changes
/// the game server's active window; on this compositor's single server the
/// change would deactivate the game, and a game that opens Steam's keyboard
/// whenever it is activated with a text field selected (Path of Exile 2)
/// asks for the keyboard again after every submit.
pub(crate) fn published_active_window(keyboard: u32, focus: Option<u32>, focus_app: u32) -> u32 {
	match focus {
		Some(game) if game != keyboard && focus_app != super::x11_focus::STEAM_BIG_PICTURE_APPID => game,
		_ => keyboard,
	}
}

/// Display a focus target belongs to, published by name in Steam's
/// `GAMESCOPE_*FOCUS_DISPLAY` properties. Gamescope: `get_win_display_name()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusDisplay {
	/// The XWayland display (`:N`).
	XWayland,
	/// The compositor's own Wayland display (`wayland-N`).
	Wayland,
}

impl FocusDisplay {
	pub fn of(meta: &WindowMetadata) -> Self {
		if meta.is_x11 { Self::XWayland } else { Self::Wayland }
	}
}

/// The Steam focus contract derived from one resolved focus pass.
/// Gamescope: the "Backchannel to Steam" block of `determine_and_apply_focus()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SteamFocusContract {
	/// `GAMESCOPE_FOCUSED_APP`: the app receiving input (the Steam overlay
	/// while it requests input).
	pub app: u32,
	/// `GAMESCOPE_FOCUSED_APP_GFX`: the app presented as the base layer.
	pub app_gfx: u32,
	/// `GAMESCOPE_FOCUSED_WINDOW`: the base-layer window.
	pub window: u32,
	/// `GAMESCOPE_FOCUS_DISPLAY`: display of the base-layer window.
	pub display: FocusDisplay,
	/// `GAMESCOPE_MOUSE_FOCUS_DISPLAY`: display of the pointer target.
	pub mouse_display: FocusDisplay,
	/// `GAMESCOPE_KEYBOARD_FOCUS_DISPLAY`: display of the keyboard target.
	pub keyboard_display: FocusDisplay,
}

/// Describe the final targets of a focus pass to Steam. Each display follows
/// its own target, so a native Wayland game below an XWayland Steam overlay
/// legitimately publishes different displays (`STEAM_INPUT_FOCUS=2` keeps the
/// keyboard on the game while the pointer is on the overlay).
pub(crate) fn steam_focus_contract(
	focus: &WindowMetadata,
	pointer: &WindowMetadata,
	keyboard: &WindowMetadata,
) -> SteamFocusContract {
	SteamFocusContract {
		app: pointer.app_id,
		app_gfx: focus.app_id,
		window: focus.steam_window_id(),
		display: FocusDisplay::of(focus),
		mouse_display: FocusDisplay::of(pointer),
		keyboard_display: FocusDisplay::of(keyboard),
	}
}

/// The `[window, app id, pid]` triplet a focus candidate contributes to
/// `GAMESCOPE_FOCUSABLE_WINDOWS`.
///
/// Gamescope lists XWayland windows only, but Steam hands the base layer to
/// a launched game (`GAMESCOPECTRL_BASELAYER_APPID`) only once one of the
/// game's windows appears here: without its entry a native Wayland game
/// stays behind Steam's UI. Native windows are therefore listed with their
/// compositor ID ([`WindowMetadata::steam_window_id`]) and Wayland client PID.
/// The PID is the one Steam knows the process by ([`WindowMetadata::steam_pid`]).
pub(crate) fn focusable_window(meta: &WindowMetadata) -> [u32; 3] {
	let pid = if meta.steam_pid != 0 { meta.steam_pid } else { meta.pid };
	[meta.steam_window_id(), meta.app_id, pid]
}

/// Whether a Wayland `xdg-activation` request may choose the focus window.
///
/// Steam names the base layer through `GAMESCOPECTRL_BASELAYER_*`; while it
/// does, it alone decides (gamescope has no activation override). Wine's
/// Wayland driver activates its window once at startup, and honoring that
/// stale request kept a native game above Steam's own UI after Steam moved
/// the base layer to itself.
pub(crate) fn activation_may_choose_focus(
	strategy: crate::session::compositor::VirtualConnectorStrategy,
	focus_control_window: Option<u32>,
	app_ids: &[u32],
) -> bool {
	strategy != crate::session::compositor::VirtualConnectorStrategy::SteamControlled
		|| (focus_control_window.is_none() && app_ids.is_empty())
}

/// Clear every role `window` holds in `roles` and `decorations`.
///
/// Unmap and destroy share this, so a window that disappears by either path
/// (including destruction without a prior unmap) can neither keep painting
/// above the game nor keep input. Idempotent; returns whether `window` held
/// any role.
pub(crate) fn forget_window<W: PartialEq>(window: &W, roles: &mut [&mut Option<W>], decorations: &mut Vec<W>) -> bool {
	let mut held = false;
	for role in roles.iter_mut() {
		if role.as_ref() == Some(window) {
			**role = None;
			held = true;
		}
	}
	let before = decorations.len();
	decorations.retain(|w| w != window);
	held || decorations.len() != before
}

/// Focus state for the compositor. Tracks whether focus needs reevaluation.
#[derive(Debug, Default)]
pub(crate) struct FocusState {
	/// Whether focus needs to be recalculated.
	dirty: bool,
	/// Wayland surface that requested activation via `xdg-activation`.
	requested_focus_surface: Option<WlSurface>,
}

impl FocusState {
	/// Mark focus as dirty — something focus-relevant has changed.
	/// Gamescope: `MakeFocusDirty()`
	pub fn mark_dirty(&mut self) {
		tracing::trace!(target: "focus", "FocusState marked dirty");
		self.dirty = true;
	}

	/// Mark focus as applied (clean) after focus has been set.
	pub fn apply(&mut self) {
		tracing::trace!(target: "focus", "FocusState applied (cleaned)");
		self.dirty = false;
	}

	/// Store an explicit focus request from an `xdg-activation` request.
	/// Replaces any previously pending surface request.
	pub fn set_requested_focus_surface(&mut self, surface: WlSurface) {
		tracing::debug!(target: "focus", surface_id = ?surface.id(), "xdg-activation: storing explicit focus request");
		self.requested_focus_surface = Some(surface);
		self.mark_dirty();
	}

	/// Peek at the pending `xdg-activation` focus request without consuming it.
	pub fn peek_requested_focus_surface(&self) -> Option<&WlSurface> {
		self.requested_focus_surface.as_ref()
	}

	/// Clear the pending `xdg-activation` focus request.
	pub fn clear_requested_focus_surface(&mut self) {
		self.requested_focus_surface = None;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn steam_notification_becomes_interactive_and_returns_to_render_only() {
		let mut meta = WindowMetadata {
			is_overlay: true,
			geometry: smithay::utils::Rectangle::from_size((300, 100).into()),
			..Default::default()
		};
		meta.classify_steam_surface(1920);
		assert!(meta.flags.contains(WindowFlags::NOTIFICATION));
		assert!(!meta.flags.contains(WindowFlags::OVERLAY));
		meta.input_focus_mode = 2;
		meta.classify_steam_surface(1920);
		assert!(meta.flags.contains(WindowFlags::OVERLAY));
		assert!(!meta.flags.contains(WindowFlags::NOTIFICATION));
		meta.input_focus_mode = 0;
		meta.classify_steam_surface(1920);
		assert!(meta.flags.contains(WindowFlags::NOTIFICATION));
		meta.is_overlay = false;
		meta.classify_steam_surface(1920);
		assert!(!meta.flags.intersects(WindowFlags::OVERLAY | WindowFlags::NOTIFICATION));
	}
	#[test]
	fn steam_full_width_classification_tracks_virtual_output_not_magic_pixels() {
		let mut meta = WindowMetadata {
			is_overlay: true,
			geometry: smithay::utils::Rectangle::from_size((800, 100).into()),
			..Default::default()
		};
		meta.classify_steam_surface(800);
		assert!(meta.flags.contains(WindowFlags::OVERLAY));
		meta.classify_steam_surface(1920);
		assert!(meta.flags.contains(WindowFlags::NOTIFICATION));
	}

	const GAME: u32 = 1;
	const OVERLAY: u32 = 2;

	fn game_meta() -> WindowMetadata {
		WindowMetadata {
			app_id: 12345,
			opacity: 255,
			x11_window_id: Some(GAME),
			geometry: smithay::utils::Rectangle::from_size((1920, 1080).into()),
			..Default::default()
		}
	}

	/// Steam's interactive overlay as it sits mapped but hidden over a game.
	fn hidden_overlay_meta() -> WindowMetadata {
		let mut meta = WindowMetadata {
			is_overlay: true,
			opacity: 0,
			x11_window_id: Some(OVERLAY),
			geometry: smithay::utils::Rectangle::from_size((1920, 1080).into()),
			..Default::default()
		};
		meta.classify_steam_surface(1920);
		meta
	}

	/// One focus pass over `[game, overlay]` stacked bottom to top.
	fn focus_pass(game: &WindowMetadata, overlay: Option<&WindowMetadata>) -> (SpecialWindows<u32>, InputTargets<u32>) {
		let windows = [(&GAME, game)].into_iter().chain(overlay.map(|meta| (&OVERLAY, meta)));
		let picked = pick_special_windows(windows);
		let overlay_input = picked
			.input_focus
			.as_ref()
			.map(|w| (w, overlay.map_or(0, |m| m.input_focus_mode)));
		let targets = route_input(&GAME, game.input_focus_mode, overlay_input);
		(picked, targets)
	}

	fn game_owns_input() -> InputTargets<u32> {
		InputTargets {
			keyboard: GAME,
			pointer: GAME,
			mode: 0,
		}
	}

	#[test]
	fn steam_overlay_open_and_close_returns_paint_and_input_to_the_game() {
		let game = game_meta();
		let mut overlay = hidden_overlay_meta();

		// Mapped but transparent: no role, the game owns all input.
		let (picked, targets) = focus_pass(&game, Some(&overlay));
		assert_eq!(picked, SpecialWindows::default());
		assert_eq!(targets, game_owns_input());

		for _ in 0..10 {
			// Open with STEAM_INPUT_FOCUS=2: painted above, pointer to the
			// overlay, keyboard stays on the game.
			overlay.opacity = 255;
			overlay.input_focus_mode = 2;
			overlay.classify_steam_surface(1920);
			let (picked, targets) = focus_pass(&game, Some(&overlay));
			assert_eq!(picked.overlay, Some(OVERLAY));
			assert_eq!(picked.input_focus, Some(OVERLAY));
			assert_eq!(
				targets,
				InputTargets {
					keyboard: GAME,
					pointer: OVERLAY,
					mode: 2
				}
			);

			// Mode 1 takes the keyboard too.
			overlay.input_focus_mode = 1;
			let (_, targets) = focus_pass(&game, Some(&overlay));
			assert_eq!(targets.keyboard, OVERLAY);

			// Back to mode 0: a full-width overlay still paints until hidden,
			// but no longer holds input.
			overlay.input_focus_mode = 0;
			overlay.classify_steam_surface(1920);
			let (picked, targets) = focus_pass(&game, Some(&overlay));
			assert_eq!(picked.overlay, Some(OVERLAY));
			assert_eq!(picked.input_focus, None);
			assert_eq!(targets, game_owns_input());

			// Closed (opacity 0): no paint, no input.
			overlay.opacity = 0;
			let (picked, targets) = focus_pass(&game, Some(&overlay));
			assert_eq!(picked, SpecialWindows::default());
			assert_eq!(targets, game_owns_input());
		}
	}

	#[test]
	fn overlay_that_disappears_without_hiding_releases_every_role() {
		let game = game_meta();
		let mut overlay = hidden_overlay_meta();
		overlay.opacity = 255;
		overlay.input_focus_mode = 1;
		overlay.classify_steam_surface(1920);
		let (picked, targets) = focus_pass(&game, Some(&overlay));

		// Compositor roles as left by the open overlay.
		let mut overlay_role = picked.overlay;
		let mut notification_role = picked.notification;
		let mut input_focus_role = picked.input_focus;
		let mut pointer_focus = Some(targets.pointer);
		let mut focused = Some(GAME);
		let mut decorations = vec![OVERLAY, 7];

		// Destroyed while still visible and holding input, with no unmap:
		// every reference goes at once, and a repeat is a no-op.
		for expected in [true, false] {
			let held = forget_window(
				&OVERLAY,
				&mut [
					&mut overlay_role,
					&mut notification_role,
					&mut input_focus_role,
					&mut pointer_focus,
					&mut focused,
				],
				&mut decorations,
			);
			assert_eq!(held, expected);
		}
		assert_eq!((overlay_role, input_focus_role, pointer_focus), (None, None, None));
		assert_eq!(focused, Some(GAME), "unrelated roles are kept");
		assert_eq!(decorations, vec![7]);

		// The next focus pass, without the window, routes everything to the game.
		let (picked, targets) = focus_pass(&game, None);
		assert_eq!(picked, SpecialWindows::default());
		assert_eq!(targets, game_owns_input());

		// A recreated overlay is classified afresh.
		let mut recreated = hidden_overlay_meta();
		recreated.opacity = 255;
		recreated.input_focus_mode = 2;
		recreated.classify_steam_surface(1920);
		let (picked, targets) = focus_pass(&game, Some(&recreated));
		assert_eq!(picked.overlay, Some(OVERLAY));
		assert_eq!(targets.keyboard, GAME);
		assert_eq!(targets.pointer, OVERLAY);
	}

	#[test]
	fn notification_and_external_overlay_hold_paint_roles_but_not_input() {
		let game = game_meta();
		let mut notification = WindowMetadata {
			is_overlay: true,
			opacity: 255,
			geometry: smithay::utils::Rectangle::from_size((300, 100).into()),
			..Default::default()
		};
		notification.classify_steam_surface(1920);
		let external = WindowMetadata {
			opacity: 128,
			flags: WindowFlags::EXTERNAL_OVERLAY,
			..Default::default()
		};
		let picked = pick_special_windows([(&GAME, &game), (&3, &notification), (&4, &external)]);
		assert_eq!(picked.notification, Some(3));
		assert_eq!(picked.external_overlay, Some(4));
		assert_eq!(picked.overlay, None);
		assert_eq!(picked.input_focus, None);
		assert_eq!(route_input(&GAME, 0, None), game_owns_input());

		notification.opacity = 0;
		let picked = pick_special_windows([(&GAME, &game), (&3, &notification)]);
		assert_eq!(picked.notification, None, "a hidden notification is not painted");
	}

	#[test]
	fn overlay_keyboard_keeps_the_x11_game_active() {
		const OVERLAY: u32 = 0x1c00035;
		const GAME_WINDOW: u32 = 0x2000003;
		// The Steam overlay holds the keyboard over a game: the game stays active.
		assert_eq!(
			published_active_window(OVERLAY, Some(GAME_WINDOW), 2694490),
			GAME_WINDOW
		);
		// The game holds the keyboard itself.
		assert_eq!(
			published_active_window(GAME_WINDOW, Some(GAME_WINDOW), 2694490),
			GAME_WINDOW
		);
		// A native Wayland game has no X11 window to keep active.
		assert_eq!(published_active_window(OVERLAY, None, 2694490), OVERLAY);
		// Below the Steam UI itself, the keyboard window is published.
		assert_eq!(published_active_window(OVERLAY, Some(GAME_WINDOW), 769), OVERLAY);
	}

	#[test]
	fn passive_notification_never_becomes_game_focus_or_dropdown() {
		let game = WindowMetadata {
			app_id: 12345,
			pid: 42,
			x11_window_id: Some(10),
			..Default::default()
		};
		let mut notification = WindowMetadata {
			app_id: 12345,
			pid: 42,
			x11_window_id: Some(11),
			is_overlay: true,
			opacity: 255,
			geometry: smithay::utils::Rectangle::from_size((300, 100).into()),
			..Default::default()
		};
		notification.classify_steam_surface(1920);
		assert!(notification.excluded_from_primary_focus());
		assert!(!notification.accepts_pointer_input());
		assert!(!game.excluded_from_primary_focus());
		assert!(!is_good_override_candidate(&notification, &game));
	}

	const STEAM_APP: u32 = crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID;
	const NATIVE_GAME_APP: u32 = 1371980;

	/// A native Wayland (XDG) game as `new_toplevel` records it.
	fn native_game_meta() -> WindowMetadata {
		WindowMetadata {
			app_id: NATIVE_GAME_APP,
			pid: 4242,
			opacity: 255,
			map_sequence: 3,
			geometry: smithay::utils::Rectangle::from_size((1920, 1080).into()),
			..Default::default()
		}
	}

	/// Steam's full-width XWayland overlay, open with `STEAM_INPUT_FOCUS=mode`.
	fn open_overlay_meta(mode: u32) -> WindowMetadata {
		let mut meta = hidden_overlay_meta();
		meta.app_id = STEAM_APP;
		meta.pid = 77;
		meta.is_x11 = true;
		meta.opacity = 255;
		meta.input_focus_mode = mode;
		meta.classify_steam_surface(1920);
		meta
	}

	/// The contract of one focus pass over `game` and an optional overlay.
	fn contract_for(game: &WindowMetadata, overlay: Option<&WindowMetadata>) -> SteamFocusContract {
		let (_, targets) = focus_pass(game, overlay);
		let meta = |w: u32| if w == GAME { game } else { overlay.unwrap() };
		steam_focus_contract(game, meta(targets.pointer), meta(targets.keyboard))
	}

	#[test]
	fn xwayland_game_contract_is_unchanged() {
		let game = WindowMetadata {
			is_x11: true,
			pid: 42,
			..game_meta()
		};
		assert_eq!(
			contract_for(&game, None),
			SteamFocusContract {
				app: 12345,
				app_gfx: 12345,
				window: GAME,
				display: FocusDisplay::XWayland,
				mouse_display: FocusDisplay::XWayland,
				keyboard_display: FocusDisplay::XWayland,
			}
		);
		assert_eq!(focusable_window(&game), [GAME, 12345, 42]);
	}

	#[test]
	fn native_game_contract_names_the_wayland_display_and_its_client() {
		let game = native_game_meta();
		let contract = contract_for(&game, None);
		assert_eq!(contract.app, NATIVE_GAME_APP);
		assert_eq!(contract.app_gfx, NATIVE_GAME_APP);
		assert_eq!(
			(contract.display, contract.mouse_display, contract.keyboard_display),
			(FocusDisplay::Wayland, FocusDisplay::Wayland, FocusDisplay::Wayland)
		);
		// A compositor ID that no X11 XID (29 bits) can equal, stable for the
		// window's mapped lifetime. Steam needs the native window listed, with
		// its client PID, before it hands the game the base layer.
		assert_eq!(contract.window, 0x8000_0003);
		assert_eq!(contract.window, native_game_meta().steam_window_id());
		assert_eq!(focusable_window(&game), [0x8000_0003, NATIVE_GAME_APP, 4242]);
	}

	/// In the application sandbox Steam and the game share a PID namespace of
	/// their own: Steam knows the game by its PID there, not the compositor's.
	#[test]
	fn focusable_window_names_the_pid_steam_knows() {
		let sandboxed = WindowMetadata {
			pid: 371_234,
			steam_pid: 4912,
			..native_game_meta()
		};
		assert_eq!(focusable_window(&sandboxed), [0x8000_0003, NATIVE_GAME_APP, 4912]);
		let unknown = WindowMetadata {
			steam_pid: 0,
			..sandboxed
		};
		assert_eq!(focusable_window(&unknown), [0x8000_0003, NATIVE_GAME_APP, 371_234]);
	}

	#[test]
	fn native_game_below_overlay_publishes_each_target_display() {
		let game = native_game_meta();

		// STEAM_INPUT_FOCUS=1: pointer and keyboard on the XWayland overlay,
		// graphics still the native game.
		let contract = contract_for(&game, Some(&open_overlay_meta(1)));
		assert_eq!((contract.app, contract.app_gfx), (STEAM_APP, NATIVE_GAME_APP));
		assert_eq!(contract.window, game.steam_window_id());
		assert_eq!(
			(contract.display, contract.mouse_display, contract.keyboard_display),
			(FocusDisplay::Wayland, FocusDisplay::XWayland, FocusDisplay::XWayland)
		);

		// STEAM_INPUT_FOCUS=2: the keyboard stays on the native game.
		let contract = contract_for(&game, Some(&open_overlay_meta(2)));
		assert_eq!((contract.app, contract.app_gfx), (STEAM_APP, NATIVE_GAME_APP));
		assert_eq!(
			(contract.display, contract.mouse_display, contract.keyboard_display),
			(FocusDisplay::Wayland, FocusDisplay::XWayland, FocusDisplay::Wayland)
		);
	}

	#[test]
	fn overlay_cycles_return_the_native_game_contract() {
		let game = native_game_meta();
		let closed = contract_for(&game, None);
		let mut overlay = open_overlay_meta(1);
		for _ in 0..10 {
			overlay.is_overlay = true;
			overlay.opacity = 255;
			overlay.input_focus_mode = 1;
			overlay.classify_steam_surface(1920);
			assert_eq!(contract_for(&game, Some(&overlay)).app, STEAM_APP);
			// Steam's controller settings: it clears STEAM_OVERLAY and names
			// itself as the base layer; the overlay holds no role any more.
			overlay.is_overlay = false;
			overlay.classify_steam_surface(1920);
			assert_eq!(contract_for(&game, Some(&overlay)), closed);
			// Hidden by opacity.
			overlay.is_overlay = true;
			overlay.opacity = 0;
			overlay.classify_steam_surface(1920);
			assert_eq!(contract_for(&game, Some(&overlay)), closed);
		}
	}

	#[test]
	fn steam_base_layer_control_overrides_wayland_activation() {
		use crate::session::compositor::VirtualConnectorStrategy::*;
		// Steam names its own UI (controller settings) or a game: it decides.
		assert!(!activation_may_choose_focus(
			SteamControlled,
			None,
			&[413091, 769, 1371980]
		));
		assert!(!activation_may_choose_focus(SteamControlled, Some(0x2000035), &[]));
		// Without Steam's control (a desktop session) activation still works.
		assert!(activation_may_choose_focus(SteamControlled, None, &[]));
		assert!(activation_may_choose_focus(SingleApplication, None, &[]));
		assert!(activation_may_choose_focus(PerWindow, None, &[769]));
	}

	fn make_meta(fields: &[(&str, &str)]) -> WindowMetadata {
		let mut m = WindowMetadata::default();
		for &(key, val) in fields {
			match key {
				"gives_way" => m.gives_way = val.parse().unwrap(),
				"app_id" => m.app_id = val.parse().unwrap(),
				"steam_app_id" => m.steam_app_id = val.parse().unwrap(),
				"steam_legacy_big_picture" => m.steam_legacy_big_picture = val.parse().unwrap(),
				"override_redirect" => m.override_redirect = val.parse().unwrap(),
				"maybe_a_dropdown" => m.maybe_a_dropdown = val.parse().unwrap(),
				"disabled" => {
					m.has_hwnd_style = true;
					m.hwnd_style = if val.parse().unwrap() { 0x8000_0000 } else { 0 };
				},
				"is_dialog" => m.is_dialog = val.parse().unwrap(),
				"is_x11" => m.is_x11 = val.parse().unwrap(),
				"skip_taskbar" => m.skip_taskbar = val.parse().unwrap(),
				"skip_pager" => m.skip_pager = val.parse().unwrap(),
				"fullscreen" => m.fullscreen = val.parse().unwrap(),
				"map_sequence" => m.map_sequence = val.parse().unwrap(),
				"damage_sequence" => m.damage_sequence = val.parse().unwrap(),
				"width" => m.geometry.size.w = val.parse().unwrap(),
				"height" => m.geometry.size.h = val.parse().unwrap(),
				_ => panic!("unknown field: {}", key),
			}
		}
		m
	}

	#[test]
	fn test_steam_big_picture_is_held_at_output_size_without_the_fullscreen_state() {
		assert!(make_meta(&[("app_id", "769")]).should_fill_output());
	}

	#[test]
	fn test_only_a_game_keeps_a_size_above_the_output() {
		assert!(make_meta(&[("app_id", "12345"), ("fullscreen", "true")]).keeps_size_above_output());
		assert!(!make_meta(&[("app_id", "12345")]).keeps_size_above_output());
		assert!(!make_meta(&[("app_id", "769")]).keeps_size_above_output());
		assert!(!make_meta(&[("app_id", "769"), ("fullscreen", "true")]).keeps_size_above_output());
	}

	#[test]
	fn test_a_windowed_game_keeps_its_own_size_until_fullscreen() {
		assert!(!make_meta(&[("app_id", "12345")]).should_fill_output());
		assert!(make_meta(&[("app_id", "12345"), ("fullscreen", "true")]).should_fill_output());
	}

	#[test]
	fn test_dialog_and_dropdown_are_not_held_at_output_size() {
		assert!(
			!make_meta(&[
				("app_id", "12345"),
				("override_redirect", "true"),
				("width", "100"),
				("height", "100"),
			])
			.should_fill_output()
		);
		let mut m = make_meta(&[("app_id", "12345")]);
		m.transient_for = Some(12345);
		assert!(!m.should_fill_output());
	}

	// ---- Priority key tests (T2) ----

	#[test]
	fn test_pyroshines_own_window_gives_way_to_every_other() {
		let own = make_meta(&[("gives_way", "true"), ("fullscreen", "true"), ("map_sequence", "9")]);
		for other in [
			&[
				("is_x11", "true"),
				("is_dialog", "true"),
				("width", "1"),
				("height", "1"),
			][..],
			&[("override_redirect", "true"), ("is_x11", "true")],
			&[("map_sequence", "10")],
		] {
			assert!(
				get_window_priority_key(&make_meta(other)) > get_window_priority_key(&own),
				"{other:?}"
			);
		}
	}

	#[test]
	fn test_game_wins_over_non_game() {
		let game = make_meta(&[("app_id", "12345")]);
		let non_game = make_meta(&[("app_id", "0")]);
		assert!(get_window_priority_key(&game) > get_window_priority_key(&non_game));
	}

	#[test]
	fn test_steam_filter_falls_back_for_generic_applications() {
		let generic_wayland = make_meta(&[("app_id", "0"), ("is_x11", "false")]);
		assert!(!should_filter_to_steam([&generic_wayland]));

		let steam_game = make_meta(&[("app_id", "12345")]);
		assert!(should_filter_to_steam([&generic_wayland, &steam_game]));
	}

	#[test]
	fn test_non_override_wins_over_override() {
		let normal = make_meta(&[("override_redirect", "false")]);
		let override_w = make_meta(&[("override_redirect", "true")]);
		assert!(get_window_priority_key(&normal) > get_window_priority_key(&override_w));
	}

	#[test]
	fn test_non_useless_wins_over_useless() {
		let normal = make_meta(&[("width", "100"), ("height", "100")]);
		let useless = make_meta(&[("width", "1"), ("height", "1")]);
		assert!(get_window_priority_key(&normal) > get_window_priority_key(&useless));
	}

	#[test]
	fn test_non_dropdown_wins_over_dropdown() {
		let normal = make_meta(&[("maybe_a_dropdown", "false")]);
		let dropdown = make_meta(&[
			("maybe_a_dropdown", "true"),
			("override_redirect", "true"),
			("width", "100"),
			("height", "100"),
		]);
		assert!(get_window_priority_key(&normal) > get_window_priority_key(&dropdown));
	}

	#[test]
	fn test_non_disabled_wins_over_disabled() {
		let normal = make_meta(&[("disabled", "false")]);
		let disabled = make_meta(&[("disabled", "true")]);
		assert!(get_window_priority_key(&normal) > get_window_priority_key(&disabled));
	}

	#[test]
	fn test_non_skip_wins_over_skip() {
		let normal = make_meta(&[("skip_taskbar", "false"), ("skip_pager", "false")]);
		let skip = make_meta(&[
			("skip_taskbar", "true"),
			("skip_pager", "true"),
			("fullscreen", "false"),
		]);
		assert!(get_window_priority_key(&normal) > get_window_priority_key(&skip));
	}

	#[test]
	fn test_identical_windows_equal() {
		let a = make_meta(&[("app_id", "123"), ("map_sequence", "5")]);
		let b = make_meta(&[("app_id", "123"), ("map_sequence", "5")]);
		assert_eq!(get_window_priority_key(&a), get_window_priority_key(&b));
	}

	#[test]
	fn test_transitivity() {
		// Build three windows where all have different priority levels.
		// A > B, B > C implies A > C.
		let a = make_meta(&[
			("app_id", "12345"),
			("override_redirect", "false"),
			("disabled", "false"),
			("width", "100"),
			("height", "100"),
		]);
		let b = make_meta(&[
			("app_id", "0"),
			("override_redirect", "false"),
			("disabled", "false"),
			("width", "100"),
			("height", "100"),
		]);
		let c = make_meta(&[
			("app_id", "0"),
			("override_redirect", "true"),
			("disabled", "false"),
			("width", "100"),
			("height", "100"),
		]);
		let ka = get_window_priority_key(&a);
		let kb = get_window_priority_key(&b);
		let kc = get_window_priority_key(&c);
		assert!(ka > kb, "A > B");
		assert!(kb > kc, "B > C");
		assert!(ka > kc, "A > C (transitivity)");
	}

	#[test]
	fn test_transitivity_chain_of_10() {
		// Generate 10 windows with monotonically decreasing priority and
		// verify all pairwise comparisons are transitive.
		let windows: Vec<WindowMetadata> = (0..10)
			.map(|i| WindowMetadata {
				map_sequence: 10 - i,
				app_id: 12345,
				..Default::default()
			})
			.collect();
		let keys: Vec<_> = windows.iter().map(get_window_priority_key).collect();

		// Verify strict total ordering: for all i < j, keys[i] >= keys[j]
		for i in 0..keys.len() {
			for j in (i + 1)..keys.len() {
				assert!(
					keys[i] >= keys[j],
					"keys[{}] {:?} should be >= keys[{}] {:?}",
					i,
					keys[i],
					j,
					keys[j]
				);
			}
		}
		// Verify transitivity: for all i < j < k, keys[i] >= keys[k]
		for i in 0..keys.len() {
			for j in (i + 1)..keys.len() {
				for k in (j + 1)..keys.len() {
					if keys[i] >= keys[j] && keys[j] >= keys[k] {
						assert!(keys[i] >= keys[k], "transitivity violated: i={} j={} k={}", i, j, k);
					}
				}
			}
		}
	}

	#[test]
	fn test_antisymmetry() {
		// For any two windows: if key(a) > key(b), then key(b) < key(a).
		let a = make_meta(&[("app_id", "12345")]);
		let b = make_meta(&[("app_id", "0")]);
		let ka = get_window_priority_key(&a);
		let kb = get_window_priority_key(&b);
		if ka > kb {
			assert!(kb < ka);
		}
		if kb > ka {
			assert!(ka < kb);
		}
		if ka == kb {
			assert!(kb == ka);
		}
	}

	#[test]
	fn test_map_sequence_tiebreaker_for_games() {
		let newer = make_meta(&[("app_id", "12345"), ("map_sequence", "10")]);
		let older = make_meta(&[("app_id", "12345"), ("map_sequence", "5")]);
		assert!(get_window_priority_key(&newer) > get_window_priority_key(&older));
	}

	#[test]
	fn test_damage_sequence_tiebreaker_for_games() {
		let recent = make_meta(&[("app_id", "12345"), ("damage_sequence", "100")]);
		let stale = make_meta(&[("app_id", "12345"), ("damage_sequence", "50")]);
		assert!(get_window_priority_key(&recent) > get_window_priority_key(&stale));
	}

	#[test]
	fn test_xdg_wins_over_x11() {
		let xdg = make_meta(&[("is_x11", "false")]);
		let x11 = make_meta(&[("is_x11", "true")]);
		assert!(get_window_priority_key(&xdg) > get_window_priority_key(&x11));
	}

	#[test]
	fn test_non_dialog_wins_over_dialog_among_dropdowns() {
		// Both are dropdowns (via override_redirect + non-1x1).
		let non_dialog = make_meta(&[
			("override_redirect", "true"),
			("is_dialog", "false"),
			("width", "100"),
			("height", "100"),
		]);
		let dialog = make_meta(&[
			("override_redirect", "true"),
			("is_dialog", "true"),
			("width", "100"),
			("height", "100"),
		]);
		assert!(get_window_priority_key(&non_dialog) > get_window_priority_key(&dialog));
	}

	#[test]
	fn test_windows_share_app_by_steam_game_id() {
		let a = make_meta(&[("app_id", "0"), ("steam_app_id", "12345")]);
		let b = make_meta(&[("app_id", "0"), ("steam_app_id", "12345")]);
		let c = make_meta(&[("app_id", "0"), ("steam_app_id", "999")]);
		assert!(windows_share_app(&a, &b));
		assert!(!windows_share_app(&a, &c));
	}

	#[test]
	fn test_legacy_big_picture_is_steam() {
		assert!(make_meta(&[("app_id", "0"), ("steam_legacy_big_picture", "true")]).is_steam());
		assert!(make_meta(&[("app_id", "769")]).is_steam());
		assert!(!make_meta(&[("app_id", "12345")]).is_steam());
	}

	#[test]
	fn test_one_by_one_override_is_not_override_redirect() {
		let one_by_one = make_meta(&[("override_redirect", "true"), ("width", "1"), ("height", "1")]);
		assert!(!one_by_one.is_override_redirect());
		let normal = make_meta(&[("override_redirect", "true"), ("width", "100"), ("height", "100")]);
		assert!(normal.is_override_redirect());
	}

	#[test]
	fn test_disabled_requires_the_wine_style_property() {
		// `hwnd_style` set without `has_hwnd_style` must not count as disabled.
		let m = WindowMetadata {
			hwnd_style: 0x8000_0000,
			..Default::default()
		};
		assert!(!m.is_disabled());
	}

	#[test]
	fn test_per_window_strategy_treats_every_window_as_its_own_connector() {
		use crate::session::compositor::VirtualConnectorStrategy;
		let m = make_meta(&[("app_id", "12345"), ("map_sequence", "7")]);
		assert!(win_treat_as_per_window(&m, VirtualConnectorStrategy::PerWindow));
		assert!(!win_treat_as_per_window(&m, VirtualConnectorStrategy::SteamControlled));
		assert!(!win_treat_as_per_window(
			&m,
			VirtualConnectorStrategy::SingleApplication
		));
	}
}
