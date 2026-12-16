//! Layers the encoder composites late: the cursor and Steam's notifications.

use crate::session::capture::frame::FrameColorSpace;
use crate::session::compositor::capture::DirectReject;
use crate::session::compositor::cursor::{self};
use smithay::backend::allocator::{Buffer, Fourcc};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{IsAlive, Point};
use smithay::wayland::compositor;
use smithay::wayland::seat::WaylandFocus;
use std::sync::Arc;

use super::MoonshineCompositor;
use super::buffers::{HeldBuffer, dmabuf_is_importable};
use super::direct::DirectSource;
use super::output_scale::surface_origin;

impl MoonshineCompositor {
	/// The visible cursor as a late-composition overlay, positioned exactly
	/// where `render_and_export` would draw it. `None` when GLES composition
	/// is needed to reproduce it (scaled, transformed, cropped, DMA-BUF or
	/// multi-surface cursors). Callers have already excluded output scaling.
	fn cursor_overlay(
		&mut self,
		presented: &CursorImageStatus,
	) -> Option<crate::session::compositor::frame::FrameOverlay> {
		if self.output.current_scale().fractional_scale() != 1.0 {
			return None;
		}
		let (image, hotspot, offset) = match presented {
			CursorImageStatus::Hidden => return None,
			// The GLES path draws named cursors at the pointer, without a hotspot.
			CursorImageStatus::Named(_) => (self.default_cursor_overlay.clone(), (0, 0).into(), (0, 0).into()),
			CursorImageStatus::Surface(surface) => {
				if !surface.alive() {
					return None;
				}
				let mut extra_content = false;
				compositor::with_surface_tree_downward(
					surface,
					(),
					|_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
					|child, states, &()| {
						if child != surface
							&& states
								.data_map
								.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
								.is_some_and(|state| state.lock().unwrap().buffer().is_some())
						{
							extra_content = true;
						}
					},
					|_, _, &()| true,
				);
				if extra_content {
					return None;
				}
				let id = surface.id();
				let read_color = self.color_management.is_some();
				let cached_hit = self
					.client_cursor_overlay
					.as_ref()
					.filter(|(cached_id, _, _)| *cached_id == id)
					.map(|(_, cached_commit, _)| *cached_commit);
				// Read color space, hotspot, and renderer surface state in one
				// `with_states` lock, cloning the client buffer only on a cache miss.
				let (commit, hotspot, offset, miss_buffer) =
					compositor::with_states(surface, |states| {
						if read_color
						&& crate::session::compositor::color_management::ColorManagementState::committed_description(states)
							.map(crate::session::compositor::color_management::ImageDescription::to_frame_color_space)
							.unwrap_or(FrameColorSpace::Srgb)
							!= FrameColorSpace::Srgb
					{
						return None;
					}
						let hotspot = states
							.data_map
							.get::<std::sync::Mutex<CursorImageAttributes>>()
							.and_then(|m| m.lock().ok())
							.map(|attrs| attrs.hotspot)
							.unwrap_or_else(|| (0, 0).into());
						let renderer_state = states
							.data_map
							.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()?
							.lock()
							.unwrap();
						let view = renderer_state.view()?;
						let buffer = renderer_state.buffer()?;
						let size = renderer_state.buffer_size()?;
						// 1:1 texels only: a scaled, transformed or cropped cursor
						// needs the GLES sampler to match composition.
						if renderer_state.buffer_scale() != 1
							|| renderer_state.buffer_transform() != smithay::utils::Transform::Normal
							|| view.src.loc != (0.0, 0.0).into()
							|| view.src.size != size.to_f64()
							|| view.dst != size
						{
							return None;
						}
						let commit = renderer_state.current_commit();
						let miss_buffer = (cached_hit != Some(commit)).then(|| buffer.clone());
						Some((commit, hotspot, view.offset, miss_buffer))
					})?;
				let image = match miss_buffer {
					None => self
						.client_cursor_overlay
						.as_ref()
						.expect("cached_hit matched commit")
						.2
						.clone(),
					Some(buffer) => {
						let (width, height, pixels) =
							smithay::wayland::shm::with_buffer_contents(&buffer, |ptr, len, data| {
								cursor::shm_overlay_pixels(ptr, len, &data)
							})
							.ok()
							.flatten()?;
						let image = Arc::new(crate::session::compositor::frame::OverlayImage {
							generation: cursor::next_overlay_generation(),
							width,
							height,
							format: crate::session::compositor::frame::OverlayFormat::Bgra8,
							pixels,
						});
						self.client_cursor_overlay = Some((id, commit, image.clone()));
						image
					},
				};
				(image, hotspot, offset)
			},
		};
		let location = (self.cursor_position - hotspot.to_f64())
			.to_physical(1.0)
			.to_i32_round::<i32>();
		Some(crate::session::compositor::frame::FrameOverlay {
			content: crate::session::compositor::frame::OverlayContent::Pixels(image),
			x: location.x + offset.x,
			y: location.y + offset.y,
			opacity: 1.0,
		})
	}

	/// The Steam notification as a late-composition layer, drawn where and
	/// how `scene_render_elements` would: at the window's
	/// position, scaled by its window opacity. `Ok(None)` when GLES would draw
	/// nothing; `Err` when only GLES can reproduce it (scaled, transformed,
	/// cropped, multi-surface, multi-plane or unsupported formats). A DMA-BUF
	/// layer also returns the client buffer to hold until the encoder read it.
	fn notification_overlay(
		&mut self,
	) -> Result<Option<(crate::session::compositor::frame::FrameOverlay, Option<HeldBuffer>)>, ()> {
		let Some(window) = self.notification_window.as_ref() else {
			return Ok(None);
		};
		let opacity = self
			.window_metadata
			.get(window)
			.map(|m| m.opacity as f32 / 255.0)
			.unwrap_or(1.0);
		if opacity == 0.0 || !self.space.elements().any(|w| w == window) {
			return Ok(None);
		}
		if self.layer_output_scale(window).is_some() {
			return Err(());
		}
		let Some(output_geo) = self.space.output_geometry(&self.output) else {
			return Err(());
		};
		let location: Point<i32, smithay::utils::Physical> =
			(surface_origin(&self.space, window) - output_geo.loc).to_physical_precise_round(1.0);
		let Some(surface) = window.wl_surface().map(|s| s.into_owned()) else {
			return Ok(None);
		};
		if self
			.color_management
			.as_ref()
			.is_some_and(|cm| cm.surface_color_space(&surface) != FrameColorSpace::Srgb)
		{
			// Late overlay APIs describe SDR layers only; use the compositor's
			// color-aware texture draw for an HDR-declared notification.
			return Err(());
		}
		let mut extra_content = false;
		compositor::with_surface_tree_downward(
			&surface,
			(),
			|_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
			|child, states, &()| {
				if child != &surface
					&& states
						.data_map
						.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
						.is_some_and(|state| state.lock().unwrap().buffer().is_some())
				{
					extra_content = true;
				}
			},
			|_, _, &()| true,
		);
		if extra_content {
			return Err(());
		}
		let attached = with_renderer_surface_state(&surface, |state| {
			let buffer = state.buffer()?.clone();
			let view = state.view();
			let size = state.buffer_size();
			// 1:1 texels only, like the cursor.
			let representable = view.zip(size).is_some_and(|(view, size)| {
				state.buffer_scale() == 1
					&& state.buffer_transform() == smithay::utils::Transform::Normal
					&& view.src.loc == (0.0, 0.0).into()
					&& view.src.size == size.to_f64()
					&& view.dst == size
			});
			Some((buffer, state.current_commit(), view.map(|v| v.offset), representable))
		})
		.flatten();
		let Some((buffer, commit, offset, representable)) = attached else {
			// No committed buffer: GLES draws nothing either.
			return Ok(None);
		};
		let offset = offset.filter(|_| representable).ok_or(())?;
		let (x, y) = (location.x + offset.x, location.y + offset.y);
		if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(&buffer) {
			let opaque = match dmabuf.format().code {
				Fourcc::Argb8888 | Fourcc::Abgr8888 => false,
				Fourcc::Xrgb8888 | Fourcc::Xbgr8888 => true,
				_ => return Err(()),
			};
			if !dmabuf_is_importable(&self.importable, dmabuf) {
				return Err(());
			}
			let layer = crate::session::compositor::frame::FrameOverlay {
				content: crate::session::compositor::frame::OverlayContent::Dmabuf {
					dmabuf: dmabuf.clone(),
					opaque,
				},
				x,
				y,
				opacity,
			};
			return Ok(Some((layer, Some((buffer.id(), buffer)))));
		}
		let id = surface.id();
		let image = match &self.notification_pixels {
			Some((cached_id, cached_commit, image)) if *cached_id == id && *cached_commit == commit => image.clone(),
			_ => {
				let (width, height, pixels) = smithay::wayland::shm::with_buffer_contents(&buffer, |ptr, len, data| {
					cursor::shm_overlay_pixels(ptr, len, &data)
				})
				.ok()
				.flatten()
				.ok_or(())?;
				let image = Arc::new(crate::session::compositor::frame::OverlayImage {
					generation: cursor::next_overlay_generation(),
					width,
					height,
					format: crate::session::compositor::frame::OverlayFormat::Bgra8,
					pixels,
				});
				self.notification_pixels = Some((id, commit, image.clone()));
				image
			},
		};
		let layer = crate::session::compositor::frame::FrameOverlay {
			content: crate::session::compositor::frame::OverlayContent::Pixels(image),
			x,
			y,
			opacity,
		};
		Ok(Some((layer, None)))
	}

	/// Layers the encoder must composite so the frame equals full composition,
	/// bottom to top, plus a client buffer to hold. Requires the rest of the
	/// scene to be directly exportable.
	pub(super) fn late_layers(
		&mut self,
		cursor_presented: Option<&CursorImageStatus>,
		caps: crate::session::compositor::admission::OverlayCaps,
	) -> Result<
		(
			DirectSource,
			crate::session::compositor::frame::FrameOverlays,
			Option<HeldBuffer>,
		),
		DirectReject,
	> {
		let source = self.direct_scene_eligibility(false, false, false)?;
		if !crate::session::compositor::capture::late_layers_blend_over(source.color_space, caps) {
			return Err(if cursor_presented.is_some() {
				DirectReject::Cursor
			} else {
				DirectReject::Notification
			});
		}
		let mut layers: crate::session::compositor::frame::FrameOverlays = Default::default();
		let mut hold = None;
		if let Some((layer, held)) = self.notification_overlay().map_err(|()| DirectReject::Notification)? {
			layers[0] = Some(layer);
			hold = held;
		}
		if let Some(presented) = cursor_presented {
			layers[1] = Some(self.cursor_overlay(presented).ok_or(DirectReject::Cursor)?);
		}
		Ok((source, layers, hold))
	}
}
