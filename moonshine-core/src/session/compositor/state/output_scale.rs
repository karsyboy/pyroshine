//! How windows are scaled into the output, and input back into them.

use std::cell::Cell;

use smithay::backend::renderer::utils::{RendererSurfaceStateUserData, with_renderer_surface_state};
use smithay::desktop::Space;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::compositor;
use smithay::wayland::seat::WaylandFocus;

use super::MoonshineCompositor;
use super::elements::SceneTransform;

pub(super) struct RetainedFullscreenSubsurface {
	root: ObjectId,
	size: Size<i32, Logical>,
	settled: Cell<bool>,
}

pub(in crate::session::compositor) struct PointerSceneMapping {
	origin: Point<f64, Logical>,
	scene_per_output: (f64, f64),
	output_scale: f64,
	/// Bars beside a letterboxed picture, in output pixels.
	bars: Point<f64, Logical>,
}

impl PointerSceneMapping {
	/// The first and last position of the pointer: the part of the picture
	/// the output shows. The bars beside it belong to no application, so
	/// the pointer stops at the picture as it does at a monitor's edge.
	pub(in crate::session::compositor) fn bounds(
		&self,
		output: Size<i32, Logical>,
	) -> (Point<f64, Logical>, Point<f64, Logical>) {
		let last = Point::from((f64::from(output.w - 1), f64::from(output.h - 1)));
		(self.position(self.bars), self.position(last - self.bars))
	}

	pub(in crate::session::compositor) fn position(&self, point: Point<f64, Logical>) -> Point<f64, Logical> {
		self.origin + Point::from((point.x * self.scene_per_output.0, point.y * self.scene_per_output.1))
	}

	pub(in crate::session::compositor) fn relative_delta(&self, dx: i16, dy: i16) -> Point<f64, Logical> {
		Point::from((
			f64::from(dx) * self.scene_per_output.0 / self.output_scale,
			f64::from(dy) * self.scene_per_output.1 / self.output_scale,
		))
	}
}

impl MoonshineCompositor {
	/// Compute the scaling transform that fits the main window to the output.
	/// Returns the scale, the centering offset and the origin (the window's
	/// top-left in physical output coordinates).
	///
	/// `None` when no scaling is needed: no window to anchor to, or the window
	/// already fits the output (see [`Self::window_output_scale`]).
	pub(super) fn compute_output_scale(&self) -> Option<SceneTransform> {
		// The scaling base is the focus window; its dropdown is fitted with it.
		self.window_output_scale(self.focus.window.as_ref()?, self.focus.override_window.as_ref())
	}

	/// The transform a scene window is drawn with.
	///
	/// The Steam overlay and notification are scaled by their own size, not by
	/// the focus window's: they span the whole X screen, so fitting them with a
	/// smaller windowed game would enlarge them past the output and crop them.
	/// External overlays (MangoHud, OBS) are drawn unscaled. Everything else
	/// shares the focus window's transform. Gamescope: the `scaleW` and
	/// `NoScale` arguments of `paint_window` in `paint_all`.
	pub(super) fn layer_output_scale(&self, window: &smithay::desktop::Window) -> Option<SceneTransform> {
		if self.focus.overlay.as_ref() == Some(window) || self.focus.notification.as_ref() == Some(window) {
			self.window_output_scale(window, None)
		} else if self.focus.external_overlay.as_ref() == Some(window) {
			None
		} else {
			self.compute_output_scale()
		}
	}

	/// The transform of the window receiving pointer input, which absolute and
	/// relative pointer motion must invert, and which the cursor is drawn with.
	/// Gamescope: `focusedWindowScaleX/Y` follow the input focus window.
	pub(in crate::session::compositor) fn input_output_scale(&self) -> Option<SceneTransform> {
		match self.focus.pointer.as_ref() {
			Some(window) => self.layer_output_scale(window),
			None => self.compute_output_scale(),
		}
	}

	/// The transform that fits `window` (grown to include `fit`, if any) to
	/// the output; `None` when it already fits.
	///
	/// With Steam's default `AUTO` scaler only a window larger than the output
	/// is scaled, down to fit and centered, like a monitor showing a picture
	/// above its resolution. A smaller window is drawn 1:1 where it is, with
	/// the rest of the output black: scaling it up also scaled every popup the
	/// game focused (a 74x36 window zoomed the scene 52 times) and the game
	/// behind it. A scaler Steam publishes explicitly (`FIT`, `FILL`,
	/// `STRETCH`, `INTEGER`) still scales up as gamescope does.
	fn window_output_scale(
		&self,
		window: &smithay::desktop::Window,
		fit: Option<&smithay::desktop::Window>,
	) -> Option<SceneTransform> {
		if self.window_metadata.get(window).is_none_or(|m| m.is_useless()) {
			return None;
		}
		let out = self.output_rect();
		let mut geo_cache = None;
		// The scaling source is the committed buffer size when available rather
		// than the window geometry: a window can present a swapchain larger than
		// itself (e.g. borderless fullscreen at another resolution). Avoid
		// computing `window.geometry()` (`X11Surface::bbox` + surface lock) and
		// `surface_origin()` on the common unscaled 1:1 path.
		let ((mut source_w, mut source_h), retained_fullscreen) = match self.window_source_size(window) {
			Some(size) => size,
			None => {
				let geo = *geo_cache.insert(window.geometry());
				((geo.size.w, geo.size.h), false)
			},
		};

		let mut origin_cache = None;
		// Grow the source to include the override/dropdown window, so it stays
		// on-screen without pushing the scale below 1.
		if let Some(fit_geo) = fit.and_then(|fit| self.space.element_geometry(fit)) {
			let origin = *origin_cache.insert(surface_origin(&self.space, window));
			let fit_right = fit_geo.loc.x - origin.x + fit_geo.size.w;
			let fit_bottom = fit_geo.loc.y - origin.y + fit_geo.size.h;
			source_w = source_w.max(fit_right.clamp(0, out.size.w));
			source_h = source_h.max(fit_bottom.clamp(0, out.size.h));
		}

		let scale = crate::session::compositor::scaling::OutputScale::for_source(
			self.upscale_scaler,
			out.size.w as f64,
			out.size.h as f64,
			source_w as f64,
			source_h as f64,
			if retained_fullscreen { f64::MAX } else { 1.0 },
			self.global_scale,
		);
		let is_focus = self.focus.window.as_ref() == Some(window);
		if scale.is_identity() {
			if is_focus {
				self.stats.reported_scaling.set(None);
			}
			return None;
		}
		let geo = geo_cache.unwrap_or_else(|| window.geometry());
		let origin = origin_cache.unwrap_or_else(|| surface_origin(&self.space, window));
		// A scaled focus window keeps every frame composited (`scaling`);
		// record the sizes behind it once per change, without debug logging.
		let report = [(source_w, source_h), (geo.size.w, geo.size.h), (out.size.w, out.size.h)];
		if is_focus && self.stats.reported_scaling.replace(Some(report)) != Some(report) {
			tracing::info!(
				source = ?report[0],
				geometry = ?report[1],
				output = ?report[2],
				dropdown = fit.is_some(),
				x11 = window.x11_surface().is_some(),
				"Scaling the focus window to the output"
			);
		}

		let output_scale = smithay::utils::Scale::from(self.output.current_scale().fractional_scale());
		let origin = (origin - out.loc).to_physical_precise_round(output_scale);
		tracing::debug!(
			target: "focus",
			base_x11 = ?window.x11_surface().map(|x| x.window_id()),
			base_size = ?(geo.size.w, geo.size.h),
			base_loc = ?(origin.x, origin.y),
			output = ?(out.size.w, out.size.h),
			scale_x = scale.scale_x,
			scale_y = scale.scale_y,
			offset_x = scale.offset_x,
			offset_y = scale.offset_y,
			"applying output scale"
		);
		Some((scale, origin))
	}

	/// Use the same inverse transform for pointer motion and the visible bounds.
	pub(in crate::session::compositor) fn pointer_scene_mapping(&self) -> PointerSceneMapping {
		let output_scale = self.output.current_scale().fractional_scale();
		let (origin, scene_per_output, bars) = match self.input_output_scale() {
			Some((scale, origin)) => {
				let origin = origin.to_f64().to_logical(output_scale);
				let scene_per_output = (1.0 / scale.scale_x, 1.0 / scale.scale_y);
				let offset = Point::from((scale.offset_x * scene_per_output.0, scale.offset_y * scene_per_output.1));
				let bars = Point::from((scale.offset_x.max(0.0), scale.offset_y.max(0.0)));
				(origin - offset, scene_per_output, bars)
			},
			None => (Point::from((0.0, 0.0)), (1.0, 1.0), Point::default()),
		};
		PointerSceneMapping {
			origin,
			scene_per_output,
			output_scale,
			bars,
		}
	}

	/// Project a scene point into output coordinates.
	pub(in crate::session::compositor) fn scene_to_output(&self, point: Point<f64, Logical>) -> Point<f64, Logical> {
		let Some((scale, origin)) = self.input_output_scale() else {
			return point;
		};
		let origin = origin
			.to_f64()
			.to_logical(self.output.current_scale().fractional_scale());
		Point::from((
			(point.x - origin.x) * scale.scale_x + scale.offset_x,
			(point.y - origin.y) * scale.scale_y + scale.offset_y,
		))
	}

	/// Rendered logical size of the window and whether its previous
	/// fullscreen picture may be enlarged while an output resize is pending.
	pub(super) fn window_source_size(&self, window: &smithay::desktop::Window) -> Option<((i32, i32), bool)> {
		let root = window.wl_surface()?;
		let source = Self::surface_source_size(&root)?;
		let output = self.output_rect().size;
		let retained = self
			.retained_fullscreen_subsurface
			.as_ref()
			.filter(|old| !old.settled.get() && old.size != output && root.id() == old.root);
		// During a resize, Wine can keep its shell buffer at the
		// old size after its swapchain already fills the new window. Before
		// the configure arrives, keep fitting the previous fullscreen picture.
		if window.toplevel().is_some() && (retained.is_some() || source.0 > output.w || source.1 > output.h) {
			let geometry = window.geometry();
			let previous = retained.map(|old| old.size);
			let fills_configured_window =
				geometry.loc == Point::from((0, 0)) && (geometry.size == output || previous == Some(geometry.size));
			if fills_configured_window && let Some(size) = fullscreen_subsurface(&root, output, previous) {
				if let Some(old) = retained
					&& size == output
					&& geometry.size == output
				{
					old.settled.set(true);
				}
				return Some(((size.w, size.h), size != output));
			}
			if !fills_configured_window && let Some(old) = retained {
				old.settled.set(true);
			}
		}
		Some((source, false))
	}

	pub(super) fn retain_fullscreen_subsurface(&self) -> Option<RetainedFullscreenSubsurface> {
		let window = self.focus.window.as_ref()?;
		let toplevel = window.toplevel()?;
		let root = toplevel.wl_surface();
		let geometry = window.geometry();
		let output = self.output_rect().size;
		let root_id = root.id();
		let previous = self
			.retained_fullscreen_subsurface
			.as_ref()
			.filter(|old| !old.settled.get() && old.root == root_id)
			.map(|old| old.size);
		if geometry.loc != Point::from((0, 0)) || (geometry.size != output && previous != Some(geometry.size)) {
			return None;
		}
		let size = fullscreen_subsurface(root, output, previous)?;
		Some(RetainedFullscreenSubsurface {
			root: root_id,
			size,
			settled: Cell::new(false),
		})
	}

	/// The logical destination size Smithay renders for a `wl_surface`.
	///
	/// A viewport can make this differ from the attached buffer's logical size.
	/// Scaling the composed scene from the buffer size would apply that viewport
	/// transform twice, causing fractional-scale clients to appear blurred or
	/// cropped. Fall back to the buffer size only before a surface view exists.
	pub(in crate::session::compositor) fn surface_source_size(surface: &WlSurface) -> Option<(i32, i32)> {
		with_renderer_surface_state(surface, |st| {
			select_surface_source_size(
				st.surface_size().map(|s| (s.w, s.h)),
				st.buffer_size().map(|s| (s.w, s.h)),
			)
		})
		.flatten()
	}
}

/// Where `window`'s root surface is drawn in the scene: its place in the
/// space, less the offset of its geometry inside the surface (as Smithay's
/// own space rendering places it). X11 windows sit where the X server has
/// them, so a window Wine placed away from the origin is drawn where pointer
/// input finds it.
pub(super) fn surface_origin(
	space: &Space<smithay::desktop::Window>,
	window: &smithay::desktop::Window,
) -> Point<i32, Logical> {
	space.element_location(window).unwrap_or_default() - window.geometry().loc
}

/// Inspect the topmost buffered layer only. A subsurface at the root's
/// origin that opaquely covers the current or previous output hides the root
/// there even if the root's retained buffer is opaque.
fn fullscreen_subsurface(
	root: &WlSurface,
	output: Size<i32, Logical>,
	previous: Option<Size<i32, Logical>>,
) -> Option<Size<i32, Logical>> {
	let fills = Cell::new(None);
	compositor::with_surface_tree_downward(
		root,
		Point::from((0, 0)),
		|_, states, parent| {
			if fills.get().is_some() {
				return compositor::TraversalAction::Break;
			}
			match renderer_view(states) {
				Some(view) => compositor::TraversalAction::DoChildren(*parent + view.offset),
				None => compositor::TraversalAction::SkipChildren,
			}
		},
		|surface, states, parent| {
			let Some(state) = states.data_map.get::<RendererSurfaceStateUserData>() else {
				return;
			};
			let state = state.lock().unwrap();
			let Some(view) = state.view() else { return };
			let covers_output = surface != root
				&& *parent + view.offset == Point::from((0, 0))
				&& (view.dst == output || previous == Some(view.dst))
				&& state.opaque_regions().is_some_and(|regions| {
					regions
						.iter()
						.any(|region| region.contains_rect(Rectangle::from_size(view.dst)))
				});
			fills.set(Some(covers_output.then_some(view.dst)));
		},
		|_, _, _| fills.get().is_none(),
	);
	fills.get().flatten()
}

fn select_surface_source_size(surface_size: Option<(i32, i32)>, buffer_size: Option<(i32, i32)>) -> Option<(i32, i32)> {
	surface_size.or(buffer_size)
}

/// The renderer's view of a surface, read inside a surface-tree traversal.
pub(super) fn renderer_view(
	states: &compositor::SurfaceData,
) -> Option<smithay::backend::renderer::utils::SurfaceView> {
	states
		.data_map
		.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()?
		.lock()
		.unwrap()
		.view()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn viewport_destination_wins_over_buffer_size() {
		assert_eq!(
			select_surface_source_size(Some((2880, 1920)), Some((4320, 2880))),
			Some((2880, 1920))
		);
	}

	#[test]
	fn buffer_size_is_used_before_surface_view_exists() {
		assert_eq!(select_surface_source_size(None, Some((1280, 720))), Some((1280, 720)));
	}
}
