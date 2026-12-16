//! Chooses the window that is shown and the one that receives input.

use std::cmp::Reverse;
use std::collections::HashSet;

use smithay::desktop::Window;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::seat::WaylandFocus;

use crate::session::compositor::VirtualConnectorStrategy;
use crate::session::compositor::focus::{
	self, WindowFlags, WindowMetadata, focusable_window, get_window_priority_key, is_good_override_candidate,
};
use crate::session::compositor::foreground;
use crate::session::compositor::scaling::{UpscaleScaler, filter_from_atom_value};
use crate::session::compositor::state::MoonshineCompositor;
use crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID;

/// What Steam asks to have focused, through root window properties.
struct SteamFocus {
	window: Option<u32>,
	/// In order of preference.
	app_ids: Vec<u32>,
}

/// The chosen focus window, and the popup drawn over it.
struct Selection {
	focus: Window,
	override_window: Option<Window>,
}

fn x11_id(window: &Window) -> Option<u32> {
	window.x11_surface().map(|x11| x11.window_id())
}

impl MoonshineCompositor {
	/// Defer to the Steam UI only while `requested` hasn't presented yet.
	fn defer_focus_to_steam_ui(&self, requested: &Window) -> bool {
		let current_is_steam_ui = self
			.focus
			.x11_window
			.and_then(|fid| {
				self.space
					.elements()
					.find(|we| we.x11_surface().is_some_and(|x| x.window_id() == fid))
			})
			.and_then(|fw| self.window_metadata.get(fw))
			.is_some_and(|m| m.is_steam());
		current_is_steam_ui && !self.window_has_buffer(requested)
	}

	/// Build the list of focus candidates.
	///
	/// Gamescope: `GetPossibleFocusWindows()` — skips system tray icons,
	/// overlays, external overlays, VR overlay targets, and the streaming
	/// client video window; under Steam control only game, Steam UI, and
	/// streaming-client windows qualify; finally requires a viewable
	/// InputOutput window with non-zero opacity.
	fn build_candidates(&self, windows: &[Window]) -> Vec<Window> {
		let qualifies = |meta: &WindowMetadata| {
			!meta.excluded_from_primary_focus()
				&& !meta
					.flags
					.intersects(WindowFlags::VR_OVERLAY_TARGET | WindowFlags::STREAMING_CLIENT_VIDEO)
				&& meta.map_state_viewable
				&& meta.class_input_output
				&& (meta.opacity > 0 || meta.flags.contains(WindowFlags::STREAMING_CLIENT))
		};
		let mut candidates: Vec<(&Window, &WindowMetadata)> = windows
			.iter()
			.filter_map(|window| Some((window, self.window_metadata.get(window)?)))
			.filter(|(_, meta)| qualifies(meta))
			.collect();

		// Steam's focus contract cannot name ordinary applications. Preserve
		// Steam's filtering when a game/UI/client candidate is present, but fall
		// back to normal compositor focus when the session contains only generic
		// Wayland or X11 windows.
		if self.effective_strategy() == VirtualConnectorStrategy::SteamControlled
			&& focus::should_filter_to_steam(candidates.iter().map(|(_, meta)| *meta))
		{
			candidates.retain(|(_, meta)| meta.is_steam_controlled_candidate());
		}

		// Highest priority first (`is_focus_priority_greater`, stable sort).
		candidates.sort_by_key(|(_, meta)| Reverse(get_window_priority_key(meta)));
		candidates.into_iter().map(|(window, _)| window.clone()).collect()
	}

	/// Pick the focus window and its override (dropdown) window.
	///
	/// Gamescope: `pick_primary_focus_and_override()` — Steam names the focus
	/// window (exact window, then app-id list in order), otherwise the
	/// highest-priority candidate wins. Transient links are followed and the
	/// override slot is resolved. With a single output, a picked window is
	/// committed even before it has a buffer, and only flagged
	/// `outdated_interactive_focus` until it draws.
	///
	/// `xdg-activation` is a Wayland concept with no gamescope equivalent: an
	/// explicit request that names a candidate takes precedence.
	fn select_focus(&mut self, candidates: &[Window], steam: &SteamFocus) -> Option<Selection> {
		let strategy = self.effective_strategy();
		let requested = self.activation_request(candidates, steam, strategy);
		let mut focus = requested
			.or_else(|| self.steam_choice(candidates, steam, strategy))
			.or_else(|| candidates.first().cloned())?;
		// Follow transient links from the focus window unless Steam named it or
		// the strategy treats the window as its own connector.
		if steam.window.is_none()
			&& !self
				.window_metadata
				.get(&focus)
				.is_some_and(|m| focus::win_treat_as_per_window(m, strategy))
		{
			focus = self.deepest_transient(candidates, focus);
		}

		if !self.window_has_buffer(&focus)
			&& let Some(meta) = self.window_metadata.get_mut(&focus)
		{
			meta.outdated_interactive_focus = true;
		}
		let controlled = strategy != VirtualConnectorStrategy::SingleApplication
			|| steam.window.is_some()
			|| !steam.app_ids.is_empty();
		let override_window = self
			.override_redirect_popup(candidates, &focus, steam)
			.or_else(|| self.dropdown(candidates, &focus, controlled.then_some(steam)));
		Some(Selection { focus, override_window })
	}

	/// The window a Wayland client asked to activate, unless Steam names the base
	/// layer: a request it overrides is dropped, not deferred.
	fn activation_request(
		&mut self,
		candidates: &[Window],
		steam: &SteamFocus,
		strategy: VirtualConnectorStrategy,
	) -> Option<Window> {
		let requested = self.focus.state.peek_requested_focus_surface()?.clone();
		if !focus::activation_may_choose_focus(strategy, steam.window, &steam.app_ids) {
			tracing::debug!(target: "focus", "xdg-activation: Steam controls focus; dropping request");
			self.focus.state.clear_requested_focus_surface();
			return None;
		}
		let shows_request = |w: &&Window| w.wl_surface().is_some_and(|s| *s == requested);
		if let Some(window) = candidates.iter().find(shows_request) {
			if self.defer_focus_to_steam_ui(window) {
				return None;
			}
			tracing::debug!(
				target: "focus",
				surface_id = ?requested.id(),
				"xdg-activation: honoring explicit focus request"
			);
			return Some(window.clone());
		}
		if !self.space.elements().any(|w| shows_request(&w)) {
			tracing::debug!(
				target: "focus",
				surface_id = ?requested.id(),
				"xdg-activation: requested surface gone, clearing request"
			);
			self.focus.state.clear_requested_focus_surface();
		}
		None
	}

	/// The window Steam names, or the first one of the applications it lists.
	fn steam_choice(
		&self,
		candidates: &[Window],
		steam: &SteamFocus,
		strategy: VirtualConnectorStrategy,
	) -> Option<Window> {
		if strategy != VirtualConnectorStrategy::SteamControlled {
			return None;
		}
		let find = |matches: &dyn Fn(&WindowMetadata) -> bool| {
			candidates
				.iter()
				.find(|w| self.window_metadata.get(*w).is_some_and(matches))
		};
		let named = steam
			.window
			.and_then(|target| find(&|meta| meta.steam_window_id() == target));
		named
			.or_else(|| {
				steam
					.app_ids
					.iter()
					.find_map(|app_id| find(&|meta| meta.app_id == *app_id))
			})
			.cloned()
	}

	/// Follow transient links (dialogs of dialogs) from an X11 window.
	fn deepest_transient(&self, candidates: &[Window], mut window: Window) -> Window {
		let mut visited = HashSet::new();
		while let Some(id) = x11_id(&window).filter(|id| visited.insert(*id)) {
			let child = candidates.iter().find(|w| {
				x11_id(w).is_some_and(|other| other != id)
					&& self
						.window_metadata
						.get(*w)
						.is_some_and(|m| m.transient_for == Some(id) && !m.is_dropdown())
			});
			match child {
				Some(child) => window = child.clone(),
				None => break,
			}
		}
		window
	}

	/// The override-redirect window to draw over an X11 `focus`. While Steam
	/// lists applications, it must belong to the same one.
	fn override_redirect_popup(&self, candidates: &[Window], focus: &Window, steam: &SteamFocus) -> Option<Window> {
		x11_id(focus)?;
		let direct = self.window_metadata.get(focus).and_then(|focus_meta| {
			candidates.iter().find(|w| {
				self.window_metadata.get(*w).is_some_and(|m| {
					m.is_override_redirect()
						&& is_good_override_candidate(m, focus_meta)
						&& (steam.app_ids.is_empty() || m.app_id == focus_meta.app_id)
				})
			})
		});
		self.nested_override(candidates, focus, direct, WindowMetadata::is_override_redirect)
	}

	/// The dropdown to draw over `focus` when no override-redirect window is.
	/// Under Steam's control its application must be one Steam lists.
	fn dropdown(&self, candidates: &[Window], focus: &Window, steam: Option<&SteamFocus>) -> Option<Window> {
		let focus_meta = self.window_metadata.get(focus)?;
		let listed = steam.is_none_or(|steam| steam.app_ids.contains(&focus_meta.app_id));
		let direct = candidates.iter().filter(|_| listed).find(|w| {
			self.window_metadata.get(*w).is_some_and(|m| {
				m.is_dropdown()
					&& is_good_override_candidate(m, focus_meta)
					&& (steam.is_none() || m.app_id == focus_meta.app_id)
			})
		});
		self.nested_override(candidates, focus, direct, WindowMetadata::is_dropdown)
	}

	/// Follow transient links from `focus`, or from the popup already found for
	/// it, to the innermost popup.
	/// Gamescope: `resolveTransientOverrides` in `pick_primary_focus_and_override`.
	///
	/// Unlike gamescope this tracks visited windows, so a transient cycle can
	/// never hang the focus pass.
	fn nested_override<'a>(
		&self,
		candidates: &'a [Window],
		focus: &Window,
		mut found: Option<&'a Window>,
		is_popup: impl Fn(&WindowMetadata) -> bool,
	) -> Option<Window> {
		let Some(focus_id) = x11_id(focus) else {
			return found.cloned();
		};
		let mut visited = HashSet::new();
		loop {
			let current = found.and_then(x11_id);
			let nested = candidates
				.iter()
				.filter_map(|w| Some((w, x11_id(w)?, self.window_metadata.get(w)?)))
				.find(|(_, id, meta)| {
					*id != focus_id
						&& current != Some(*id)
						&& meta.transient_for == Some(current.unwrap_or(focus_id))
						&& is_popup(meta)
						&& visited.insert(*id)
				});
			match nested {
				Some((window, ..)) => found = Some(window),
				None => return found.cloned(),
			}
		}
	}

	/// Same-app decoration windows painted above the focus window.
	/// Gamescope: `pick_decoration_windows()`.
	fn pick_decoration_windows(&self, focus: &Window) -> Vec<Window> {
		if focus.x11_surface().is_none() {
			return Vec::new();
		}
		let Some(focus_meta) = self.window_metadata.get(focus) else {
			return Vec::new();
		};

		let mut decorations: Vec<Window> = self
			.space
			.elements()
			.filter(|w| {
				let Some(meta) = self.window_metadata.get(*w) else {
					return false;
				};
				if !focus::is_same_app_override_decoration(meta, focus_meta)
					|| self.focus.override_window.as_ref() == Some(*w)
				{
					return false;
				}
				if meta
					.flags
					.intersects(WindowFlags::OVERLAY | WindowFlags::EXTERNAL_OVERLAY)
				{
					return false;
				}
				if !meta.map_state_viewable || !meta.class_input_output || meta.opacity == 0 {
					return false;
				}
				let rect = meta.geometry;
				rect.loc.x + rect.size.w > 0 && rect.loc.y + rect.size.h > 0
			})
			.cloned()
			.collect();

		// `space.elements()` runs bottom to top; decorations paint top to bottom.
		decorations.reverse();
		decorations
	}

	/// The configured connector strategy; Steam mode promotes
	/// `SingleApplication` to `SteamControlled`.
	/// Gamescope: `DetermineAndApplyFocus()` strategy selection + `-e`.
	fn effective_strategy(&self) -> VirtualConnectorStrategy {
		if self.steam_mode && self.virtual_connector_strategy == VirtualConnectorStrategy::SingleApplication {
			VirtualConnectorStrategy::SteamControlled
		} else {
			self.virtual_connector_strategy
		}
	}

	/// Keep the previous override painted under a nested popup so a dialog does
	/// not blink out. Gamescope: `carry_override_underlay()`.
	fn carry_override_underlay(&self, focus: &Window, previous_override: Option<&Window>) -> Option<Window> {
		// Without an override there is nothing to paint under.
		let current = self.focus.override_window.as_ref()?;
		let focus_meta = self.window_metadata.get(focus);
		let replaced = previous_override.filter(|previous| {
			*previous != current
				&& *previous != focus
				&& self
					.window_metadata
					.get(*previous)
					.zip(focus_meta)
					.is_some_and(|(meta, focus_meta)| {
						meta.pid == focus_meta.pid && is_good_override_candidate(meta, focus_meta)
					})
		});
		let underlay = replaced.or(self.focus.override_underlay.as_ref())?;
		let still_shown = self
			.window_metadata
			.get(underlay)
			.zip(focus_meta)
			.is_some_and(|(meta, focus_meta)| {
				underlay.x11_surface().is_some()
					&& meta.map_state_viewable
					&& is_good_override_candidate(meta, focus_meta)
			});
		(underlay == current || still_shown).then(|| underlay.clone())
	}

	/// Re-evaluate focus based on priority ranking.
	///
	/// Gamescope: `determine_and_apply_focus()` — picks the highest-priority
	/// window from the candidate list and sets keyboard focus. Window metadata is
	/// cached by map, property and configure events.
	pub fn reevaluate_focus(&mut self) {
		self.determine_and_apply_focus();
		// The focus-contract setters only buffer; send them together.
		if let Some(xf) = &self.x11.focus {
			xf.flush();
		}
	}

	fn determine_and_apply_focus(&mut self) {
		self.focus.state.mark_dirty();
		let windows: Vec<_> = self.space.elements().cloned().collect();
		self.classify_special_windows(&windows);
		let candidates = self.build_candidates(&windows);
		self.publish_focusable(&candidates);
		if candidates.is_empty() {
			tracing::debug!(
				target: "focus",
				space_windows = windows.len(),
				"No focus candidates; clearing focus"
			);
			self.clear_focus();
			return;
		}
		tracing::debug!(
			target: "focus",
			candidate_count = candidates.len(),
			candidates = ?candidates.iter().map(|w| (
				self.window_metadata.get(w).map(|m| m.app_id),
				x11_id(w),
			)).collect::<Vec<_>>(),
			"Focus candidates"
		);
		self.read_steam_scaling();

		let control = self
			.x11
			.focus
			.as_ref()
			.and_then(|xf| xf.read_focus_control())
			.unwrap_or_default();
		let steam = SteamFocus {
			window: control.window,
			app_ids: control.app_ids.iter().map(|app_id| app_id.0).collect(),
		};
		let selection = self.select_focus(&candidates, &steam);
		tracing::debug!(
			target: "focus",
			focus_control_window = ?steam.window,
			app_ids = ?steam.app_ids,
			strategy = ?self.effective_strategy(),
			focus = ?selection.as_ref().and_then(|s| x11_id(&s.focus)),
			override = ?selection.as_ref().and_then(|s| x11_id(s.override_window.as_ref()?)),
			"Focus selection"
		);
		let Some(Selection { focus, override_window }) = selection else {
			return;
		};
		let previous_override = std::mem::replace(&mut self.focus.override_window, override_window);
		self.focus.decorations = self.pick_decoration_windows(&focus);
		self.focus.override_underlay = self.carry_override_underlay(&focus, previous_override.as_ref());

		// Hold the focused game window at the output size, growing the output
		// first when the game is larger than the stream.
		self.fit_output_to_game(&focus);
		self.enforce_output_geometry(&focus);
		self.apply_focus(&focus);
	}

	/// Tell Steam which apps and windows are focusable, for controller routing.
	/// `GAMESCOPE_FOCUSABLE_WINDOWS` uses [window_id, app_id, pid] triplets (see
	/// `focus::focusable_window` for native Wayland windows). While the overlay is
	/// raised, Big Picture is excluded: it is the active overlay, not a focusable
	/// target.
	fn publish_focusable(&self, candidates: &[Window]) {
		let Some(x11_focus) = &self.x11.focus else {
			return;
		};
		let focusable: Vec<&WindowMetadata> = candidates
			.iter()
			.filter_map(|w| self.window_metadata.get(w))
			.filter(|meta| {
				meta.app_id != 0 && !(self.steam_overlay_input_active && meta.app_id == STEAM_BIG_PICTURE_APPID)
			})
			.collect();
		let app_ids: Vec<u32> = focusable.iter().map(|meta| meta.app_id).collect();
		let triplets: Vec<[u32; 3]> = focusable.into_iter().map(focusable_window).collect();
		x11_focus.set_focusable_apps(&app_ids);
		x11_focus.set_focusable_windows(&triplets);
	}

	/// No window can be focused.
	fn clear_focus(&mut self) {
		foreground::publish(&self.foreground_tx, None);
		self.focus.x11_window = None;
		// Also after a Wayland window, which has no X11 id: keyboard focus
		// would otherwise remain on a dead surface.
		if let Some(keyboard) = self.seat.get_keyboard() {
			let serial = smithay::utils::SERIAL_COUNTER.next_serial();
			keyboard.set_focus(self, None, serial);
		}
		if let Some(x11_focus) = &self.x11.focus {
			x11_focus.clear_focused_app();
		}
		self.focus.state.apply();
	}

	/// Refresh the scaling settings Steam publishes on the root window.
	fn read_steam_scaling(&mut self) {
		let Some(x11_focus) = &self.x11.focus else {
			return;
		};
		if let Some(value) = x11_focus.get_upscale_scaler() {
			self.upscale_scaler = UpscaleScaler::from_atom_value(value);
		}
		if let Some(value) = x11_focus.get_scaling_filter() {
			self.upscale_filter = filter_from_atom_value(value);
		}
		self.global_scale = x11_focus.get_global_scale();
	}
}
