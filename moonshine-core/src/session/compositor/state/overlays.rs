//! Layers the encoder composites late: the cursor and Steam's notifications.

use std::sync::{Arc, Mutex};

use smithay::backend::allocator::{Buffer, Fourcc};
use smithay::backend::renderer::utils::{
	Buffer as ClientBuffer, CommitCounter, RendererSurfaceState, RendererSurfaceStateUserData,
	with_renderer_surface_state,
};
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Physical, Point, Transform};
use smithay::wayland::compositor::{self, TraversalAction};
use smithay::wayland::seat::WaylandFocus;

use super::MoonshineCompositor;
use super::buffers::HeldBuffer;
use super::direct::DirectSource;
use super::output_scale::surface_origin;
use crate::session::compositor::capture::DirectReject;
use crate::session::compositor::color_management::{ColorManagementState, ImageDescription};
use crate::session::compositor::cursor;
use crate::session::compositor::frame::{
	FrameColorSpace, FrameOverlay, FrameOverlays, OverlayContent, OverlayFormat, OverlayImage,
};

/// Only GLES composition reproduces the layer.
pub(super) struct NeedsGles;

/// Pixels copied once per content change for the encoder's late composition,
/// keyed by the surface they came from and its commit.
pub(super) struct LateLayerCache {
	/// The default cursor's texels.
	default_cursor: Arc<OverlayImage>,
	/// The client's cursor buffer.
	client_cursor: Option<SurfacePixels>,
	/// The `wl_shm` Steam notification.
	notification: Option<SurfacePixels>,
}

/// A point in a surface's own coordinates.
type SurfacePoint = Point<i32, Logical>;

type SurfacePixels = (ObjectId, CommitCounter, Arc<OverlayImage>);

impl LateLayerCache {
	pub(super) fn new(default_cursor: Arc<OverlayImage>) -> Self {
		Self {
			default_cursor,
			client_cursor: None,
			notification: None,
		}
	}
}

/// Copy a `wl_shm` buffer for the encoder; `None` for formats only GLES reads.
fn copy_pixels(buffer: &ClientBuffer) -> Option<Arc<OverlayImage>> {
	let (width, height, pixels) = smithay::wayland::shm::with_buffer_contents(buffer, |ptr, len, data| {
		cursor::shm_overlay_pixels(ptr, len, &data)
	})
	.ok()
	.flatten()?;
	Some(Arc::new(OverlayImage {
		generation: cursor::next_overlay_generation(),
		width,
		height,
		format: OverlayFormat::Bgra8,
		pixels,
	}))
}

/// Whether a subsurface of `surface` shows content of its own.
fn has_subsurface_content(surface: &WlSurface) -> bool {
	let mut content = false;
	compositor::with_surface_tree_downward(
		surface,
		(),
		|_, _, &()| TraversalAction::DoChildren(()),
		|child, states, &()| {
			content |= child != surface
				&& states
					.data_map
					.get::<RendererSurfaceStateUserData>()
					.is_some_and(|state| state.lock().unwrap().buffer().is_some());
		},
		|_, _, &()| true,
	);
	content
}

/// Where the 1:1 texels of a surface go, relative to it. `None` for a scaled,
/// transformed or cropped surface, which needs the GLES sampler.
fn unscaled_offset(state: &RendererSurfaceState) -> Option<Point<i32, Logical>> {
	let (view, size) = (state.view()?, state.buffer_size()?);
	(state.buffer_scale() == 1
		&& state.buffer_transform() == Transform::Normal
		&& view.src.loc == (0.0, 0.0).into()
		&& view.src.size == size.to_f64()
		&& view.dst == size)
		.then_some(view.offset)
}

impl MoonshineCompositor {
	/// The visible cursor as a late-composition overlay, positioned exactly
	/// where GLES composition would draw it. `None` when that is needed to
	/// reproduce it (scaled, transformed, cropped, DMA-BUF or multi-surface
	/// cursors). Callers have already excluded output scaling.
	pub(super) fn cursor_overlay(&mut self, presented: &CursorImageStatus) -> Option<FrameOverlay> {
		if self.output.current_scale().fractional_scale() != 1.0 {
			return None;
		}
		let (image, hotspot, offset) = match presented {
			CursorImageStatus::Hidden => return None,
			// The GLES path draws named cursors at the pointer, without a hotspot.
			CursorImageStatus::Named(_) => (
				self.late_layers.default_cursor.clone(),
				Point::default(),
				Point::default(),
			),
			CursorImageStatus::Surface(surface) => self.client_cursor(surface)?,
		};
		let location = (self.cursor_position - hotspot.to_f64())
			.to_physical(1.0)
			.to_i32_round::<i32>();
		Some(FrameOverlay {
			content: OverlayContent::Pixels(image),
			x: location.x + offset.x,
			y: location.y + offset.y,
			opacity: 1.0,
		})
	}

	/// The image, hotspot and offset of a cursor the client draws itself.
	fn client_cursor(&mut self, surface: &WlSurface) -> Option<(Arc<OverlayImage>, SurfacePoint, SurfacePoint)> {
		if !surface.alive() || has_subsurface_content(surface) {
			return None;
		}
		let id = surface.id();
		let read_color = self.color_management.is_some();
		let cache = &mut self.late_layers.client_cursor;
		let cached = cache
			.as_ref()
			.filter(|(cached_id, _, _)| *cached_id == id)
			.map(|(_, commit, _)| *commit);
		// Read color space, hotspot, and renderer surface state in one
		// `with_states` lock, cloning the client buffer only on a cache miss.
		let (commit, hotspot, offset, changed) = compositor::with_states(surface, |states| {
			let color_space = read_color
				.then(|| ColorManagementState::committed_description(states))
				.flatten()
				.map_or(FrameColorSpace::Srgb, ImageDescription::to_frame_color_space);
			if color_space != FrameColorSpace::Srgb {
				return None;
			}
			let hotspot = states
				.data_map
				.get::<Mutex<CursorImageAttributes>>()
				.and_then(|m| m.lock().ok())
				.map_or_else(Point::default, |attrs| attrs.hotspot);
			let state = states.data_map.get::<RendererSurfaceStateUserData>()?.lock().unwrap();
			let buffer = state.buffer()?;
			let offset = unscaled_offset(&state)?;
			let commit = state.current_commit();
			let changed = (cached != Some(commit)).then(|| buffer.clone());
			Some((commit, hotspot, offset, changed))
		})?;
		if let Some(buffer) = changed {
			*cache = Some((id, commit, copy_pixels(&buffer)?));
		}
		let (_, _, image) = cache.as_ref()?;
		Some((image.clone(), hotspot, offset))
	}

	/// The Steam notification as a late-composition layer, drawn where and
	/// how `scene_render_elements` would: at the window's
	/// position, scaled by its window opacity. `Ok(None)` when GLES would draw
	/// nothing; `Err` when only GLES can reproduce it (scaled, transformed,
	/// cropped, multi-surface, multi-plane or unsupported formats). A DMA-BUF
	/// layer also returns the client buffer to hold until the encoder read it.
	pub(super) fn notification_overlay(&mut self) -> Result<Option<(FrameOverlay, Option<HeldBuffer>)>, NeedsGles> {
		let Some(window) = self.focus.notification.as_ref() else {
			return Ok(None);
		};
		let opacity = self
			.window_metadata
			.get(window)
			.map_or(1.0, |m| m.opacity as f32 / 255.0);
		if opacity == 0.0 || !self.space.elements().any(|w| w == window) {
			return Ok(None);
		}
		if self.output.current_scale().fractional_scale() != 1.0 || self.layer_output_scale(window).is_some() {
			return Err(NeedsGles);
		}
		let output = self.space.output_geometry(&self.output).ok_or(NeedsGles)?;
		let location: Point<i32, Physical> =
			(surface_origin(&self.space, window) - output.loc).to_physical_precise_round(1.0);
		let Some(surface) = window.wl_surface().map(|s| s.into_owned()) else {
			return Ok(None);
		};
		// Late overlay APIs describe SDR layers only; use the compositor's
		// color-aware texture draw for an HDR-declared notification.
		let hdr = self
			.color_management
			.as_ref()
			.is_some_and(|cm| cm.surface_color_space(&surface) != FrameColorSpace::Srgb);
		if hdr
			|| has_subsurface_content(&surface)
			|| smithay::desktop::PopupManager::popups_for_surface(&surface)
				.next()
				.is_some()
		{
			return Err(NeedsGles);
		}
		let attached = with_renderer_surface_state(&surface, |state| {
			Some((state.buffer()?.clone(), state.current_commit(), unscaled_offset(state)))
		})
		.flatten();
		let Some((buffer, commit, offset)) = attached else {
			// No committed buffer: GLES draws nothing either.
			return Ok(None);
		};
		let offset = offset.ok_or(NeedsGles)?;
		let layer = |content| FrameOverlay {
			content,
			x: location.x + offset.x,
			y: location.y + offset.y,
			opacity,
		};
		if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(&buffer) {
			let opaque = match dmabuf.format().code {
				Fourcc::Argb8888 | Fourcc::Abgr8888 => false,
				Fourcc::Xrgb8888 | Fourcc::Xbgr8888 => true,
				_ => return Err(NeedsGles),
			};
			if !self.buffers.importable(dmabuf) {
				return Err(NeedsGles);
			}
			let content = OverlayContent::Dmabuf {
				dmabuf: dmabuf.clone(),
				opaque,
			};
			return Ok(Some((layer(content), Some((buffer.id(), buffer)))));
		}
		let id = surface.id();
		let image = match &self.late_layers.notification {
			Some((cached_id, cached_commit, image)) if *cached_id == id && *cached_commit == commit => image.clone(),
			_ => {
				let image = copy_pixels(&buffer).ok_or(NeedsGles)?;
				self.late_layers.notification = Some((id, commit, image.clone()));
				image
			},
		};
		Ok(Some((layer(OverlayContent::Pixels(image)), None)))
	}

	/// Layers the encoder must composite so the frame equals full composition,
	/// bottom to top, plus a client buffer to hold. Requires the rest of the
	/// scene to be directly exportable.
	pub(super) fn late_layers(
		&mut self,
		cursor_presented: Option<&CursorImageStatus>,
		caps: crate::session::compositor::admission::OverlayCaps,
	) -> Result<(DirectSource, FrameOverlays, Option<HeldBuffer>), DirectReject> {
		let source = self.direct_scene_eligibility(false, false, false)?;
		if !crate::session::compositor::capture::late_layers_blend_over(source.color_space, caps) {
			return Err(if cursor_presented.is_some() {
				DirectReject::Cursor
			} else {
				DirectReject::Notification
			});
		}
		let mut layers: FrameOverlays = Default::default();
		let mut hold = None;
		if let Some((layer, held)) = self
			.notification_overlay()
			.map_err(|NeedsGles| DirectReject::Notification)?
		{
			layers[0] = Some(layer);
			hold = held;
		}
		if let Some(presented) = cursor_presented {
			layers[1] = Some(self.cursor_overlay(presented).ok_or(DirectReject::Cursor)?);
		}
		Ok((source, layers, hold))
	}
}
