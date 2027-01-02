//! The visible windows, in stacking order.

use smithay::backend::input::InputTime;
use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::Space;
use smithay::desktop::space::SpaceRenderElements;
use smithay::input::pointer::CursorImageStatus;
use smithay::output::Output;
use smithay::utils::Point;

use crate::session::auto_hdr::{self, AutoHdrConfig, AutoHdrMode, ClientPermission, Expansion, Primary, Scene};
use crate::session::capture::frame::FrameColorSpace;
use crate::session::stream::video::NegotiatedVideoFormat;

use super::MoonshineCompositor;
use super::output_scale::surface_origin;

/// Visual layers in back-to-front order; independent of input targets.
#[derive(Clone, Copy)]
pub(super) struct SceneLayers<'a> {
	pub(super) decorations: &'a [smithay::desktop::Window],
	pub(super) upper: [Option<&'a smithay::desktop::Window>; 5],
}

impl MoonshineCompositor {
	/// Render the actual compositor scene in classified stacking order.
	pub(super) fn scene_render_elements(
		renderer: &mut GlesRenderer,
		space: &Space<smithay::desktop::Window>,
		output: &Output,
		layers: SceneLayers<'_>,
		opacity: impl Fn(&smithay::desktop::Window) -> f32,
		mut render_element: impl FnMut(
			SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>,
			&smithay::desktop::Window,
		),
	) {
		let output_scale = output.current_scale().fractional_scale();
		let scale = smithay::utils::Scale::from(output_scale);
		let Some(output_geo) = space.output_geometry(output) else {
			return;
		};

		let mut render_window = |window: &smithay::desktop::Window| {
			let alpha = opacity(window);
			if alpha == 0.0 {
				return;
			}
			let location = (surface_origin(space, window) - output_geo.loc).to_physical_precise_round(scale);

			for e in window
				.render_elements::<SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>>(
					renderer, location, scale, alpha,
				) {
				render_element(e, window);
			}
		};

		// Preserve space order for ordinary windows, then paint classified
		// layers. Dropdowns and Steam surfaces must remain above decorations.
		let has_classified = !layers.decorations.is_empty() || layers.upper.iter().any(|w| w.is_some());
		if !has_classified {
			for window in space.elements().rev() {
				render_window(window);
			}
			return;
		}

		let mut paint_order: Vec<&smithay::desktop::Window> = space.elements().collect();
		let mut ordinary_len = paint_order.len();
		for window in layers.decorations.iter().chain(layers.upper.into_iter().flatten()) {
			if let Some(index) = paint_order[..ordinary_len]
				.iter()
				.position(|candidate| *candidate == window)
			{
				// Keep one copy of a classified window at the end of the space order.
				let window = paint_order.remove(index);
				ordinary_len -= 1;
				while let Some(index) = paint_order[..ordinary_len]
					.iter()
					.position(|candidate| *candidate == window)
				{
					paint_order.remove(index);
					ordinary_len -= 1;
				}
				paint_order.push(window);
			}
		}

		// Render elements are front to back (the topmost comes first).
		for window in paint_order.into_iter().rev() {
			render_window(window);
		}
	}

	/// Visual stacking consumes classified state and never changes input focus.
	pub(super) fn update_overlay_z_order(&mut self) {
		if !self.overlay_dirty {
			return;
		}
		self.overlay_dirty = false;
		// Restore the primary scene below all classified compositor overlays.
		if let Some(window) = &self.focus.window {
			self.space.raise_element(window, false);
		}
		for window in [
			self.focus.overlay.clone(),
			self.focus.notification.clone(),
			self.focus.external_overlay.clone(),
		]
		.into_iter()
		.flatten()
		{
			if self.space.elements().any(|w| w == &window) {
				self.space.raise_element(&window, false);
			}
		}
		self.screen_dirty = true;
	}

	pub(crate) fn set_cursor_image(&mut self, image: CursorImageStatus) {
		let changed = self.cursor.image != image;
		let was_visible = self.cursor.visible();
		self.cursor
			.request_image(image, std::time::Instant::now(), self.refresh_interval());
		if changed || was_visible != self.cursor.visible() {
			tracing::debug!(image = ?self.cursor.image, was_visible, visible = self.cursor.visible(), "Cursor state changed");
		}
		self.cursor_changed();
	}

	/// Clear all dropdown/override windows.
	///
	/// Gamescope: `wlserver_clear_dropdowns()` — clears all dropdown surfaces
	/// when focus changes. This ensures dropdowns don't persist across focus
	/// changes and don't interfere with the new focus window.
	pub fn clear_dropdowns(&mut self) {
		if let Some(override_win) = self.focus.override_window.take() {
			self.focus.state.mark_dirty();
			// Unmap the override window from the space so stale menus/tooltips
			// are no longer rendered or receive input.
			self.space.unmap_elem(&override_win);
			// Clean up metadata and transient children index.
			if let Some(meta) = self.window_metadata.get(&override_win)
				&& let Some(parent_id) = meta.transient_for
				&& let Some(children) = self.transient_children.get_mut(&parent_id)
			{
				children.retain(|w| *w != override_win);
				if children.is_empty() {
					self.transient_children.remove(&parent_id);
				}
			}
			self.window_metadata.remove(&override_win);
		}
		tracing::debug!(target: "focus", "Cleared dropdown/override windows");
	}

	/// Register a dropdown/override window.
	///
	/// Gamescope: `wlserver_notify_dropdown()` — registers a dropdown surface
	/// with its position. This is called when a new dropdown/menu/tooltip
	/// window is mapped and is a transient child of the focused window.
	///
	/// Also walks transient children to find nested dropdowns (e.g., submenu).
	///
	/// Returns `true` if the dropdown was successfully registered, `false`
	/// if it was rejected (e.g., conflicts with notification/external overlay).
	#[must_use = "dropdown registration result indicates success or rejection"]
	pub fn notify_dropdown(&mut self, window: smithay::desktop::Window, x: i32, y: i32) -> bool {
		// Don't register dropdown if it conflicts with notification or
		// external overlay windows. Gamescope keeps these separate.
		if self.window_metadata.get(&window).is_some_and(|m| {
			m.flags.intersects(
				crate::session::compositor::focus::WindowFlags::NOTIFICATION
					| crate::session::compositor::focus::WindowFlags::OVERLAY
					| crate::session::compositor::focus::WindowFlags::EXTERNAL_OVERLAY,
			)
		}) {
			tracing::debug!(
				target: "focus",
				window_id = window.x11_surface().map(|x| x.window_id()),
				"Rejecting dropdown: conflicts with notification window"
			);
			return false;
		}
		if self.focus.external_overlay.as_ref() == Some(&window) {
			tracing::debug!(
				target: "focus",
				window_id = window.x11_surface().map(|x| x.window_id()),
				"Rejecting dropdown: conflicts with external overlay window"
			);
			return false;
		}

		self.focus.override_window = Some(window.clone());
		self.focus.state.mark_dirty();

		// Send a synthetic pointer motion to establish pointer focus on the
		// dropdown so that subsequent MouseButtonDown/Up are delivered there
		// instead of the previously focused surface.
		if let Some(x11) = window.x11_surface()
			&& let Some(wl_surface) = x11.wl_surface()
		{
			let window_loc = Point::from((x as f64, y as f64));
			let pointer = self.seat.get_pointer().expect("pointer should exist");
			let serial = smithay::utils::SERIAL_COUNTER.next_serial();
			tracing::debug!(
				target: "focus",
				surface_id = ?wl_surface,
				"notify_dropdown: sending initial pointer motion event to dropdown"
			);
			pointer.motion(
				self,
				Some((wl_surface.clone(), window_loc)),
				&smithay::input::pointer::MotionEvent {
					location: self.cursor_position,
					serial,
					time: InputTime::from_millis(self.clock.now().as_millis()),
				},
			);
			pointer.frame(self);
		}

		tracing::debug!(
			target: "focus",
			window_id = window.x11_surface().map(|x| x.window_id()),
			x,
			y,
			"Registered dropdown/override window"
		);

		true
	}

	/// Whether `window` is Steam's own UI behind a focused game; see
	/// [`hidden_behind_focus`].
	pub(crate) fn hides_behind_focus(&self, window: &smithay::desktop::Window) -> bool {
		let game_focus = self
			.focus
			.window
			.as_ref()
			.filter(|focus| self.window_metadata.get(*focus).is_some_and(|m| !m.is_steam()));
		hidden_behind_focus(
			window,
			self.window_metadata.get(window),
			game_focus,
			self.focus.input.as_ref(),
		)
	}
}

/// Whether `window` (with metadata `meta`) is Steam's own UI behind
/// `game_focus`, a focused window that is not Steam's (see
/// [`crate::session::compositor::focus::WindowMetadata::is_steam_backdrop`]): neither drawn nor
/// given pointer input, so a game smaller than the output is surrounded by
/// black that does not click through to Steam. Steam's window that takes
/// input over the game (`input_focus`) stays.
pub(super) fn hidden_behind_focus(
	window: &smithay::desktop::Window,
	meta: Option<&crate::session::compositor::focus::WindowMetadata>,
	game_focus: Option<&smithay::desktop::Window>,
	input_focus: Option<&smithay::desktop::Window>,
) -> bool {
	game_focus.is_some_and(|focus| focus != window)
		&& input_focus != Some(window)
		&& meta.is_some_and(|m| m.is_steam_backdrop())
}

/// Diagnostics belong to this compositor and the applied output mode. Only
/// opt-in applications inspect their scene, and only transitions are logged.
pub(in crate::session::compositor) struct AutoHdrDiagnostics {
	/// Whether TrueHDR can be tried now. Asked for each client epoch, because the runtime can
	/// be downloaded and removed while the server runs.
	find_true_hdr: Box<dyn Fn() -> bool>,
	has_true_hdr: bool,
	base_config: AutoHdrConfig,
	config: AutoHdrConfig,
	output: Option<(NegotiatedVideoFormat, ClientPermission)>,
	last: Option<(Scene, FrameColorSpace, bool, Expansion)>,
}

impl AutoHdrDiagnostics {
	pub(super) fn new(config: AutoHdrConfig, find_true_hdr: Box<dyn Fn() -> bool>) -> Self {
		Self {
			find_true_hdr,
			has_true_hdr: false,
			base_config: config,
			config,
			output: None,
			last: None,
		}
	}

	pub(in crate::session::compositor) fn configure(
		&mut self,
		output: Option<(NegotiatedVideoFormat, ClientPermission)>,
	) -> bool {
		let previously_observed = self.observes_scene();
		let had_true_hdr = std::mem::replace(&mut self.has_true_hdr, output.is_some() && (self.find_true_hdr)());
		if self.output != output {
			self.config = self.base_config;
			if let Some((_, ClientPermission::AllowWithTuning(tuning))) = output {
				let candidate = self.config.with_overrides(AutoHdrConfig::from_tuning(tuning));
				match candidate.validate("client Auto HDR override") {
					Ok(()) => self.config = candidate,
					Err(error) => tracing::warn!(%error, "Using application Auto HDR settings"),
				}
			}
			self.output = output;
			self.last = None;
			if self.config.auto_hdr_mode.unwrap_or_default() == AutoHdrMode::Off
				&& let Some((
					format,
					ClientPermission::Allow | ClientPermission::AllowWithTuning(_) | ClientPermission::Veto,
				)) = output
			{
				tracing::debug!(target: "moonshine_core::auto_hdr", ?format, decision = "off", "Auto HDR decision");
			}
			return previously_observed || self.observes_scene();
		}
		self.has_true_hdr != had_true_hdr && self.observes_scene()
	}

	pub(super) fn observes_scene(&self) -> bool {
		let Some((format, permission)) = self.output else {
			return false;
		};
		match self.config.auto_hdr_mode.unwrap_or_default() {
			AutoHdrMode::Off => false,
			AutoHdrMode::Auto => {
				// Skip per-frame scene inspection for clients that cannot use the default effect.
				format.hdr
					&& matches!(
						permission,
						ClientPermission::Allow | ClientPermission::AllowWithTuning(_)
					)
			},
			AutoHdrMode::ExplicitSdr => true,
		}
	}

	pub(super) fn decision(&self, scene: Scene) -> Option<Expansion> {
		let (negotiated, permission) = self.output?;
		Some(auto_hdr::decide(
			self.config,
			permission,
			negotiated,
			scene,
			self.has_true_hdr,
		))
	}

	pub(super) fn observe(&mut self, scene: Scene, capture: FrameColorSpace, overlay: bool) -> Option<Expansion> {
		let (negotiated, permission) = self.output?;
		let decision = auto_hdr::decide(self.config, permission, negotiated, scene, self.has_true_hdr);
		let current = Some((scene, capture, overlay, decision));
		if self.last != current {
			self.last = current;
			tracing::debug!(
				target: "moonshine_core::auto_hdr", ?scene, ?capture, ?negotiated, ?permission, overlay, ?decision,
				"Auto HDR decision"
			);
		}
		Some(decision)
	}
}

impl MoonshineCompositor {
	pub(super) fn auto_hdr_primary(&self, window: Option<&smithay::desktop::Window>) -> Primary {
		let Some(window) = window else { return Primary::Missing };
		let meta = self.window_metadata.get(window);
		match meta {
			Some(meta) if meta.is_steam() => Primary::Launcher,
			Some(meta) if meta.excluded_from_primary_focus() => Primary::Missing,
			Some(meta) if meta.has_game_id() || meta.steam_app_id != 0 || meta.auto_hdr_game_process => Primary::Game,
			_ => Primary::Unidentified,
		}
	}
}

#[cfg(test)]
mod auto_hdr_tests {
	use super::*;
	use crate::session::auto_hdr::{Exclusion, SdrToHdr};
	use crate::session::stream::video::{ChromaFormat, ColorRange, VideoCodec};

	#[test]
	fn auto_hdr_client_tuning_is_scoped_to_the_current_output() {
		use moonshine_management::dto::AutoHdrTuning;
		let global = AutoHdrConfig {
			auto_hdr_mode: Some(AutoHdrMode::Auto),
			auto_hdr_peak_nits: Some(750),
			..Default::default()
		};
		let application = AutoHdrConfig {
			auto_hdr_mode: Some(AutoHdrMode::ExplicitSdr),
			auto_hdr_sdr_white_nits: Some(100),
			..Default::default()
		};
		let mut diagnostics = AutoHdrDiagnostics::new(global.with_overrides(application), Box::new(|| false));
		let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
		let scene = Scene {
			primary: Primary::Unidentified,
			source: FrameColorSpace::Srgb,
			mixed: false,
			inseparable_overlay: false,
		};
		let check = |diagnostics: &AutoHdrDiagnostics, peak| match diagnostics.decision(scene) {
			Some(Expansion::Convert(SdrToHdr::VulkanItm(parameters))) => {
				assert_eq!(parameters.peak_nits, peak);
				assert_eq!(parameters.sdr_white_nits, 100);
			},
			decision => panic!("expected expansion, got {decision:?}"),
		};
		for (client, expected) in [
			(
				ClientPermission::AllowWithTuning(AutoHdrTuning {
					peak_nits: Some(195),
					..Default::default()
				}),
				195,
			),
			(
				ClientPermission::AllowWithTuning(AutoHdrTuning {
					middle_gray_nits: Some(150),
					..Default::default()
				}),
				750,
			),
			(ClientPermission::Allow, 750),
		] {
			diagnostics.configure(Some((format, client)));
			check(&diagnostics, expected);
		}
		diagnostics.configure(Some((format, ClientPermission::Veto)));
		assert_eq!(
			diagnostics.decision(scene),
			Some(Expansion::Excluded(Exclusion::DeviceVeto))
		);
	}

	#[test]
	fn a_runtime_that_comes_or_goes_counts_from_the_next_client_epoch() {
		use std::{cell::Cell, rc::Rc};
		let installed = Rc::new(Cell::new(false));
		let find = installed.clone();
		let mut diagnostics =
			AutoHdrDiagnostics::new(AutoHdrConfig::game_mode_defaults(), Box::new(move || find.get()));
		let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
		let output = Some((format, ClientPermission::Allow));
		let scene = Scene {
			primary: Primary::Game,
			source: FrameColorSpace::Srgb,
			mixed: false,
			inseparable_overlay: false,
		};
		let uses_true_hdr = |diagnostics: &AutoHdrDiagnostics| {
			matches!(
				diagnostics.decision(scene),
				Some(Expansion::Convert(SdrToHdr::TrueHdr { fallback: true, .. }))
			)
		};
		diagnostics.configure(output);
		installed.set(true);
		assert!(!uses_true_hdr(&diagnostics), "the running stream goes on as it was");
		assert!(diagnostics.configure(output), "the same client again");
		assert!(uses_true_hdr(&diagnostics));
		assert!(!diagnostics.configure(output), "nothing changed");
		installed.set(false);
		assert!(diagnostics.configure(output));
		assert!(!uses_true_hdr(&diagnostics));
	}

	#[test]
	fn auto_hdr_scene_transitions_follow_the_current_output() {
		let mut diagnostics = AutoHdrDiagnostics::new(
			AutoHdrConfig {
				auto_hdr_mode: Some(AutoHdrMode::ExplicitSdr),
				..Default::default()
			},
			Box::new(|| false),
		);
		let format = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
		let sdr = Scene {
			primary: Primary::Game,
			source: FrameColorSpace::Srgb,
			mixed: false,
			inseparable_overlay: false,
		};
		let launcher = Scene {
			primary: Primary::Launcher,
			..sdr
		};
		let pq = Scene {
			source: FrameColorSpace::Bt2020Pq,
			..sdr
		};
		diagnostics.observe(sdr, sdr.source, false);
		assert!(diagnostics.last.is_none());

		let output = Some((format, ClientPermission::Allow));
		diagnostics.configure(output);
		for (scene, overlay, excluded) in [
			(launcher, false, Some(Exclusion::Launcher)),
			(sdr, false, None),
			(sdr, true, None),
			(pq, true, Some(Exclusion::NativeHdr)),
			(launcher, false, Some(Exclusion::Launcher)),
		] {
			diagnostics.observe(scene, scene.source, overlay);
			let (observed, capture, observed_overlay, decision) = diagnostics.last.unwrap();
			assert_eq!((observed, capture, observed_overlay), (scene, scene.source, overlay));
			match excluded {
				Some(reason) => assert_eq!(decision, Expansion::Excluded(reason)),
				None => assert!(matches!(decision, Expansion::Convert(SdrToHdr::VulkanItm(_)))),
			}
		}

		diagnostics.configure(output);
		assert!(diagnostics.last.is_some());
		diagnostics.configure(Some((format, ClientPermission::Veto)));
		assert!(diagnostics.last.is_none());
		diagnostics.observe(sdr, sdr.source, false);
		assert_eq!(diagnostics.last.unwrap().3, Expansion::Excluded(Exclusion::DeviceVeto));
		diagnostics.configure(None);
		assert!(diagnostics.last.is_none());
	}
}
