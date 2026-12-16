//! Chooses the window that is shown and the one that receives input.

use crate::session::compositor::focus::{WindowFlags, WindowMetadata, get_window_priority_key};
use crate::session::compositor::state::MoonshineCompositor;
use smithay::desktop::Window;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::seat::WaylandFocus;
// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

impl MoonshineCompositor {
	/// Defer to the Steam UI only while `requested` hasn't presented yet.
	fn defer_focus_to_steam_ui(&self, requested: &Window) -> bool {
		let current_is_steam_ui = self
			.focused_x11_window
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
		use crate::session::compositor::VirtualConnectorStrategy;

		let steam_controlled = self.e_strategy() == VirtualConnectorStrategy::SteamControlled;
		let mut candidates = Vec::new();
		for window in windows {
			let Some(meta) = self.window_metadata.get(window) else {
				continue;
			};

			if meta.excluded_from_primary_focus() {
				continue;
			}

			// Skip VR overlay targets (forwarded overlays are disabled).
			if meta.flags.contains(WindowFlags::VR_OVERLAY_TARGET) {
				continue;
			}

			// Skip the streaming client video window.
			if meta.flags.contains(WindowFlags::STREAMING_CLIENT_VIDEO) {
				continue;
			}

			// A viewable InputOutput window with non-zero opacity (or the
			// streaming client) is a candidate.
			if meta.map_state_viewable
				&& meta.class_input_output
				&& (meta.opacity > 0 || meta.flags.contains(WindowFlags::STREAMING_CLIENT))
			{
				candidates.push(window.clone());
			}
		}

		// Steam's focus contract cannot name ordinary applications. Preserve
		// Steam's filtering when a game/UI/client candidate is present, but fall
		// back to normal compositor focus when the session contains only generic
		// Wayland or X11 windows.
		let filter_to_steam = steam_controlled
			&& crate::session::compositor::focus::should_filter_to_steam(
				candidates.iter().filter_map(|window| self.window_metadata.get(window)),
			);
		if filter_to_steam {
			candidates.retain(|window| {
				self.window_metadata
					.get(window)
					.is_some_and(WindowMetadata::is_steam_controlled_candidate)
			});
		}

		// Highest priority first (`is_focus_priority_greater`, stable sort).
		candidates.sort_by_key(|w| {
			std::cmp::Reverse(
				self.window_metadata
					.get(w)
					.map(get_window_priority_key)
					.unwrap_or_default(),
			)
		});
		candidates
	}

	/// Pick the focus window and its override (dropdown) window.
	///
	/// Gamescope: `pick_primary_focus_and_override()` — Steam names the focus
	/// window (exact window, then app-id list in order), otherwise the
	/// highest-priority candidate wins. Transient links are followed and the
	/// override slot is resolved. On a single output `global_focus` is always
	/// false, so a picked window is committed even before it has a buffer; it is
	/// only flagged `outdated_interactive_focus` in that case.
	///
	/// `xdg-activation` is a Wayland concept with no gamescope equivalent: an
	/// explicit request that names a candidate takes precedence.
	fn pick_primary_focus_and_override(
		&mut self,
		candidates: &[Window],
		focus_control_window: Option<u32>,
		app_ids: &[u32],
		global_focus: bool,
		virtual_key: u64,
		strategy: crate::session::compositor::VirtualConnectorStrategy,
	) -> (Option<Window>, Option<Window>, bool) {
		use crate::session::compositor::{VirtualConnectorStrategy, focus};

		let mut focus: Option<Window> = None;
		let mut local_game_focused = false;

		// Wayland `xdg-activation` request (moonshine-only), unless Steam names
		// the base layer: a request it overrides is dropped, not deferred.
		if !focus::activation_may_choose_focus(strategy, focus_control_window, app_ids)
			&& self.focus_state.peek_requested_focus_surface().is_some()
		{
			tracing::debug!(target: "focus", "xdg-activation: Steam controls focus; dropping request");
			self.focus_state.clear_requested_focus_surface();
		}
		if let Some(requested_surface) = self.focus_state.peek_requested_focus_surface().cloned() {
			if let Some(w) = candidates
				.iter()
				.find(|w| w.wl_surface().is_some_and(|s| *s == requested_surface))
			{
				if !self.defer_focus_to_steam_ui(w) {
					tracing::debug!(
						target: "focus",
						surface_id = ?requested_surface.id(),
						"xdg-activation: honoring explicit focus request"
					);
					focus = Some(w.clone());
				}
			} else if !self
				.space
				.elements()
				.any(|w| w.wl_surface().is_some_and(|s| *s == requested_surface))
			{
				tracing::debug!(
					target: "focus",
					surface_id = ?requested_surface.id(),
					"xdg-activation: requested surface gone, clearing request"
				);
				self.focus_state.clear_requested_focus_surface();
			}
		}

		let controlled_focus = strategy != VirtualConnectorStrategy::SingleApplication
			|| focus_control_window.is_some()
			|| !app_ids.is_empty();

		if focus.is_none() && controlled_focus {
			if strategy == VirtualConnectorStrategy::SteamControlled {
				if let Some(target) = focus_control_window
					&& let Some(w) = candidates.iter().find(|w| {
						self.window_metadata
							.get(w)
							.is_some_and(|m| m.steam_window_id() == target)
					}) {
					focus = Some(w.clone());
					local_game_focused = true;
				}

				if focus.is_none() {
					'steam: for appid in app_ids {
						for window in candidates {
							if self.window_metadata.get(window).is_some_and(|m| m.app_id == *appid) {
								focus = Some(window.clone());
								local_game_focused = true;
								break 'steam;
							}
						}
					}
				}
			} else {
				for window in candidates {
					let key = self
						.window_metadata
						.get(window)
						.map(|m| focus::virtual_connector_key(m, strategy))
						.unwrap_or(0);
					if key == virtual_key {
						focus = Some(window.clone());
						local_game_focused = true;
						break;
					}
				}
			}
		}

		if focus.is_none()
			&& (!global_focus || !controlled_focus)
			&& let Some(first) = candidates.first()
		{
			focus = Some(first.clone());
			local_game_focused = self.window_metadata.get(first).is_some_and(|m| m.app_id != 0);
		}

		// Follow transient links from the focus window unless Steam named it or
		// the strategy treats the window as its own connector.
		if focus_control_window.is_none()
			&& let Some(f) = focus.as_ref()
			&& f.x11_surface().is_some()
			&& !self
				.window_metadata
				.get(f)
				.is_some_and(|m| focus::win_treat_as_per_window(m, strategy))
		{
			let mut visited = std::collections::HashSet::new();
			while let Some(cur) = focus.clone() {
				let Some(cur_id) = cur.x11_surface().map(|x| x.window_id()) else {
					break;
				};
				if !visited.insert(cur_id) {
					break;
				}
				let next = candidates
					.iter()
					.find(|w| {
						self.window_metadata.get(*w).is_some_and(|m| {
							w.x11_surface().is_some_and(|x| x.window_id() != cur_id)
								&& m.transient_for == Some(cur_id)
								&& !m.is_dropdown()
						})
					})
					.cloned();
				match next {
					Some(next) => focus = Some(next),
					None => break,
				}
			}
		}

		let mut override_focus: Option<Window> = None;

		if focus.as_ref().is_some_and(|f| f.x11_surface().is_some())
			&& let Some(f) = focus.as_ref()
		{
			if !app_ids.is_empty() {
				override_focus = candidates
					.iter()
					.find(|w| {
						self.window_metadata.get(*w).is_some_and(|m| {
							let Some(fm) = self.window_metadata.get(f) else {
								return false;
							};
							m.is_override_redirect()
								&& focus::is_good_override_candidate(m, fm)
								&& m.app_id == fm.app_id
						})
					})
					.cloned();
			} else if !candidates.is_empty() {
				override_focus = candidates
					.iter()
					.find(|w| {
						self.window_metadata.get(*w).is_some_and(|m| {
							let Some(fm) = self.window_metadata.get(f) else {
								return false;
							};
							m.is_override_redirect() && focus::is_good_override_candidate(m, fm)
						})
					})
					.cloned();
			}
			self.resolve_transient_overrides(candidates, Some(f), &mut override_focus, false);
		}

		// A window without a committed buffer still becomes the focus target on a
		// single output; flag it so the real present can lag until it draws.
		if let Some(f) = focus.as_ref()
			&& !self.window_has_buffer(f)
			&& let Some(meta) = self.window_metadata.get_mut(f)
		{
			meta.outdated_interactive_focus = true;
		}

		if override_focus.is_none()
			&& let Some(f) = focus.as_ref()
			&& let Some(fm) = self.window_metadata.get(f).cloned()
		{
			if controlled_focus {
				'fake: for appid in app_ids {
					for window in candidates {
						let accepts = self.window_metadata.get(window).is_some_and(|m| {
							m.app_id == *appid
								&& m.is_dropdown()
								&& focus::is_good_override_candidate(m, &fm)
								&& m.app_id == fm.app_id
						});
						if accepts {
							override_focus = Some(window.clone());
							break 'fake;
						}
					}
				}
			} else {
				for window in candidates {
					let accepts = self
						.window_metadata
						.get(window)
						.is_some_and(|m| m.is_dropdown() && focus::is_good_override_candidate(m, &fm));
					if accepts {
						override_focus = Some(window.clone());
						break;
					}
				}
			}
			self.resolve_transient_overrides(candidates, Some(f), &mut override_focus, true);
		}

		let committed = focus.as_ref().is_some_and(|f| self.window_has_buffer(f));
		let out_focus = if committed || !global_focus { focus } else { None };

		(out_focus, override_focus, local_game_focused)
	}

	/// Follow transient links from `focus` (or the current override) to find
	/// override-redirect/dropdown override windows.
	/// Gamescope: `resolveTransientOverrides` in `pick_primary_focus_and_override`.
	///
	/// Unlike gamescope this tracks visited windows, so a transient cycle can
	/// never hang the focus pass.
	fn resolve_transient_overrides(
		&self,
		candidates: &[Window],
		focus: Option<&Window>,
		override_focus: &mut Option<Window>,
		maybe: bool,
	) {
		let Some(focus_id) = focus.and_then(|f| f.x11_surface().map(|x| x.window_id())) else {
			return;
		};
		let mut visited = std::collections::HashSet::new();
		loop {
			let override_id = override_focus
				.as_ref()
				.and_then(|w| w.x11_surface().map(|x| x.window_id()));
			let mut found = false;
			for candidate in candidates {
				let Some(meta) = self.window_metadata.get(candidate) else {
					continue;
				};
				let Some(cid) = candidate.x11_surface().map(|x| x.window_id()) else {
					continue;
				};
				let is_dropdown = if maybe {
					meta.is_dropdown()
				} else {
					meta.is_override_redirect()
				};
				let parent_matches = match override_id {
					Some(oid) => meta.transient_for == Some(oid),
					None => meta.transient_for == Some(focus_id),
				};
				if override_id != Some(cid) && cid != focus_id && parent_matches && is_dropdown {
					if !visited.insert(cid) {
						continue;
					}
					*override_focus = Some(candidate.clone());
					found = true;
					break;
				}
			}
			if !found {
				break;
			}
		}
	}

	/// Same-app decoration windows painted above the focus window.
	/// Gamescope: `pick_decoration_windows()`.
	fn pick_decoration_windows(&self, focus: Option<&Window>) -> Vec<Window> {
		use crate::session::compositor::focus;
		let Some(focus) = focus else {
			return Vec::new();
		};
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
					|| self.override_window.as_ref() == Some(*w)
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

	/// The effective connector strategy. Moonshine has a single Xwayland
	/// (`index 0`) and a single output, so the configured strategy wins;
	/// Steam mode promotes `SingleApplication` to `SteamControlled`.
	/// Gamescope: `DetermineAndApplyFocus()` strategy selection + `-e`.
	fn e_strategy(&self) -> crate::session::compositor::VirtualConnectorStrategy {
		use crate::session::compositor::VirtualConnectorStrategy;
		if self.steam_mode && self.virtual_connector_strategy == VirtualConnectorStrategy::SingleApplication {
			VirtualConnectorStrategy::SteamControlled
		} else {
			self.virtual_connector_strategy
		}
	}

	/// Keep the previous override painted under a nested popup so a dialog does
	/// not blink out. Gamescope: `carry_override_underlay()`.
	fn carry_override_underlay(
		&self,
		focus: Option<&Window>,
		previous_override: Option<&Window>,
		previous_underlay: Option<&Window>,
	) -> Option<Window> {
		let mut underlay = previous_underlay.cloned();

		if let (Some(focus), Some(override_window), Some(previous_override)) =
			(focus, self.override_window.as_ref(), previous_override)
			&& override_window != previous_override
			&& previous_override != focus
		{
			let carries = match (
				self.window_metadata.get(previous_override),
				self.window_metadata.get(focus),
			) {
				(Some(pm), Some(fm)) => {
					pm.pid == fm.pid && crate::session::compositor::focus::is_good_override_candidate(pm, fm)
				},
				_ => false,
			};
			if carries {
				underlay = Some(previous_override.clone());
			}
		}

		if let Some(u) = underlay.as_ref() {
			let keep = match (self.override_window.as_ref(), self.window_metadata.get(u), focus) {
				(None, _, _) => false,
				(Some(ow), _, _) if ow == u => true,
				(_, Some(um), Some(f)) => {
					u.x11_surface().is_some()
						&& um.map_state_viewable
						&& self
							.window_metadata
							.get(f)
							.is_some_and(|fm| crate::session::compositor::focus::is_good_override_candidate(um, fm))
				},
				_ => false,
			};
			if !keep {
				underlay = None;
			}
		}

		underlay
	}

	/// Re-evaluate focus based on priority ranking.
	///
	/// Gamescope: `determine_and_apply_focus()` — picks the highest-priority
	/// window from the candidate list and sets keyboard focus.
	///
	/// Decomposed into steps for clarity:
	/// 1. Use metadata cached by map/property/configure events
	/// 2. `classify_special_windows()` — overlay/notification/etc. classification
	/// 3. `build_candidates()` — filter and collect candidate windows
	/// 4. Steam control override + priority sort
	/// 5. `enforce_fullscreen_geometry()` — hold the winner at the output size
	/// 6. `apply_focus()` — set keyboard/pointer focus, activation
	pub fn reevaluate_focus(&mut self) {
		self.reevaluate_focus_inner();
		// The focus-contract setters only buffer; send them together.
		if let Some(xf) = &self.x11_focus {
			xf.flush();
		}
	}

	fn reevaluate_focus_inner(&mut self) {
		// Mark focus as dirty before recalculating.
		self.focus_state.mark_dirty();

		// Step 1: Metadata is cached by map/property/configure events.

		// Step 2: Classify overlay/notification/external overlay windows.
		let windows: Vec<_> = self.space.elements().cloned().collect();
		self.classify_special_windows(&windows);

		// Step 3: Build candidate list.
		let candidates = self.build_candidates(&windows);

		// Write focusable apps and windows so Steam knows which apps/windows
		// are focusable (controller routing). Gamescope: writes
		// GAMESCOPE_FOCUSABLE_APPS and GAMESCOPE_FOCUSABLE_WINDOWS to the root
		// window so Steam can route controller input to the correct app.
		// GAMESCOPE_FOCUSABLE_WINDOWS uses [window_id, app_id, pid] triplets
		// (see `focus::focusable_window` for native Wayland windows).
		// When the overlay is raised, BPM (769) is excluded — it's the active
		// overlay, not a focusable target.
		if let Some(ref x11_focus) = self.x11_focus {
			let steam_overlay_input_active = self.steam_overlay_input_active;
			let is_focusable = |aid: u32| {
				aid != 0
					&& (!steam_overlay_input_active
						|| aid != crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID)
			};
			let focusable_app_ids: Vec<u32> = candidates
				.iter()
				.filter_map(|w| self.window_metadata.get(w).map(|m| m.app_id))
				.filter(|&aid| is_focusable(aid))
				.collect();
			let focusable_triplets: Vec<[u32; 3]> = candidates
				.iter()
				.filter_map(|w| self.window_metadata.get(w))
				.filter(|meta| is_focusable(meta.app_id))
				.map(crate::session::compositor::focus::focusable_window)
				.collect();
			if !focusable_app_ids.is_empty() {
				x11_focus.set_focusable_apps(&focusable_app_ids);
			} else {
				x11_focus.clear_focusable_apps();
			}
			if !focusable_triplets.is_empty() {
				x11_focus.set_focusable_windows(&focusable_triplets);
			} else {
				x11_focus.clear_focusable_windows();
			}
		}

		// Handle no candidates — clear old focus.
		if candidates.is_empty() {
			crate::session::compositor::foreground::publish(&self.foreground_tx, None);
			tracing::debug!(
				target: "focus",
				space_windows = windows.len(),
				"No focus candidates; clearing focus"
			);
			if self.focused_x11_window.is_some() {
				self.focused_x11_window = None;
			}
			// Always clear keyboard focus when there are no candidates,
			// even if the last focused window was a Wayland window
			// (focused_x11_window == None). Without this, Smithay keyboard
			// focus can remain on a dead Wayland surface.
			if let Some(keyboard) = self.seat.get_keyboard() {
				let serial = smithay::utils::SERIAL_COUNTER.next_serial();
				keyboard.set_focus(self, None, serial);
			}
			if let Some(ref x11_focus) = self.x11_focus {
				x11_focus.clear_focused_app();
			}
			self.focus_state.apply();
			return;
		}
		tracing::debug!(
			target: "focus",
			candidate_count = candidates.len(),
			candidates = ?candidates.iter().map(|w| (
				self.window_metadata.get(w).map(|m| m.app_id),
				w.x11_surface().map(|x| x.window_id()),
			)).collect::<Vec<_>>(),
			"Focus candidates"
		);

		// Refresh the scaling settings Steam publishes on the root window.
		let scaler = self.x11_focus.as_ref().and_then(|xf| xf.get_upscale_scaler());
		if let Some(value) = scaler {
			self.upscale_scaler = crate::session::compositor::scaling::UpscaleScaler::from_atom_value(value);
		}
		let filter = self.x11_focus.as_ref().and_then(|xf| xf.get_scaling_filter());
		if let Some(value) = filter {
			self.upscale_filter = crate::session::compositor::scaling::filter_from_atom_value(value);
		}
		let global_scale = self.x11_focus.as_ref().map(|xf| xf.get_global_scale());
		if let Some(value) = global_scale {
			self.global_scale = value;
		}

		// Step 4: Pick the focus window and its override (dropdown) window.
		let focus_control = self.x11_focus.as_ref().and_then(|xf| xf.read_focus_control());
		let focus_control_window = focus_control.as_ref().and_then(|f| f.window);
		let app_ids: Vec<u32> = focus_control
			.as_ref()
			.map(|f| f.app_ids.iter().map(|a| a.0).collect())
			.unwrap_or_default();
		let strategy = self.e_strategy();
		// Single output: the connector key is unused on the Steam/single-app paths.
		let virtual_key = 0u64;

		let previous_override = self.override_window.clone();
		let previous_underlay = self.override_underlay_window.clone();

		let (focus, override_window, local_game_focused) = self.pick_primary_focus_and_override(
			&candidates,
			focus_control_window,
			&app_ids,
			false,
			virtual_key,
			strategy,
		);
		self.override_window = override_window;
		tracing::debug!(
			target: "focus",
			focus_control_window = ?focus_control_window,
			app_ids = ?app_ids,
			strategy = ?strategy,
			focus = ?focus.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
			override = ?self.override_window.as_ref().and_then(|w| w.x11_surface().map(|x| x.window_id())),
			local_game_focused,
			"Focus selection"
		);

		let Some(best) = focus else {
			crate::session::compositor::foreground::publish(&self.foreground_tx, None);
			self.focus_state.apply();
			return;
		};

		self.decoration_windows = self.pick_decoration_windows(Some(&best));
		self.override_underlay_window =
			self.carry_override_underlay(Some(&best), previous_override.as_ref(), previous_underlay.as_ref());

		// Step 5: Hold the focused game window at the output size, growing the
		// output first when the game is larger than the stream.
		self.fit_output_to_game(&best);
		self.enforce_output_geometry(&best);

		// Step 6: Apply focus (keyboard/pointer target, activation, Smithay seat).
		self.apply_focus(&best);
	}
}
