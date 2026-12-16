//! Direct export of the application's own buffer, without composition.

use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::compositor::capture::DirectReject;
use smithay::backend::allocator::Buffer;
use smithay::backend::renderer::BufferType;
use smithay::desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Monotonic, Point};
use smithay::wayland::compositor;
use smithay::wayland::dmabuf::{self};
use smithay::wayland::seat::WaylandFocus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::MoonshineCompositor;
use super::buffers::{HeldBuffer, dmabuf_is_importable};
use super::output_scale::{renderer_view, surface_origin};
use super::pacing::capture_source_time;
use super::presentation::presentation_refresh;

/// Selected once per capture. The root receives presentation feedback, but
/// Wine may present the pixels and their color description on a child.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SurfaceTreeReport {
	root: bool,
	offset: (i32, i32),
	dst: (i32, i32),
	buffer: Option<(i32, i32)>,
	expected: (i32, i32),
	opaque: bool,
}

pub(super) struct DirectSource {
	window: smithay::desktop::Window,
	root: WlSurface,
	/// Committed DMA-BUF `wl_buffer` captured under the surface-tree lock in
	/// `direct_source_surface`, avoiding a second `with_renderer_surface_state`
	/// lock in `try_direct_scanout`.
	dmabuf_buffer: Option<smithay::backend::renderer::utils::Buffer>,
	pub(super) color_space: FrameColorSpace,
	hdr_metadata: Option<crate::session::compositor::frame::HdrMetadata>,
	/// Expected DMA-BUF pixel dimensions (equals the output unless converter-side
	/// scaling fits a larger/smaller single-surface focus window).
	expected_size: smithay::utils::Size<i32, Logical>,
	/// True when the encoder's converter must aspect-fit `expected_size` into the output.
	scaled: bool,
}

impl MoonshineCompositor {
	/// One buffer must reproduce the complete scene, independently of focus.
	pub(super) fn direct_scanout_source(&self, cursor_visible: bool) -> Result<DirectSource, DirectReject> {
		self.direct_scene_eligibility(cursor_visible, self.notification_window.is_some(), true)
	}

	/// The game window a direct export reads: the topmost visible window,
	/// skipping a Steam notification the encoder composites itself.
	fn direct_source_window(&self, skip_notification: bool) -> Option<&smithay::desktop::Window> {
		let skipped = self.notification_window.as_ref().filter(|_| skip_notification);
		self.space
			.elements()
			.rfind(|w| Some(*w) != skipped && self.window_metadata.get(*w).is_none_or(|m| m.opacity != 0))
	}

	/// Eligibility of everything except (optionally) the cursor and a Steam
	/// notification. With either `false` the caller must reproduce that
	/// element itself (late composition). `allow_scaling` permits exporting a
	/// single scaled focus window directly when the active encoder's scaler
	/// matches the compositor's centered aspect-fit contract (conventional
	/// codecs only; never late-overlay frames).
	pub(super) fn direct_scene_eligibility(
		&self,
		cursor: bool,
		notification: bool,
		allow_scaling: bool,
	) -> Result<DirectSource, DirectReject> {
		// Reject cheap O(1) scene flags before walking the window's surface
		// tree in `compute_output_scale()`. Priority matches `SceneExtras::rejection`:
		// ForcedComposition, Cursor, Overlay, Notification, ExternalOverlay,
		// Dropdown and Decoration all precede Scaling and FractionalScale.
		let base_extras = crate::session::compositor::capture::SceneExtras {
			cursor,
			steam_overlay: self.overlay_window.is_some(),
			steam_notification: notification && self.notification_window.is_some(),
			external_overlay: self.external_overlay_window.is_some(),
			dropdown: self.override_window.is_some(),
			decoration: !self.decoration_windows.is_empty() || self.override_underlay_window.is_some(),
			scaling: false,
			fractional_scale: false,
		};
		if let Some(reason) = base_extras.rejection(self.capture_mode) {
			return Err(reason);
		}
		let output_scale = self.compute_output_scale();
		let scale_mismatch = self.output.current_scale().fractional_scale() != self.base_output_scale;
		let fractional_scale = self.output.current_scale().fractional_scale() != 1.0;
		let can_direct_scale = allow_scaling
			&& !scale_mismatch
			&& !fractional_scale
			&& output_scale.is_some_and(|(scale, origin)| {
				crate::session::compositor::capture::direct_scaling_contract_matches(
					self.encoder_scaling_fit.load(Ordering::Acquire),
					self.upscale_scaler,
					self.upscale_filter,
					self.global_scale,
					scale,
					origin,
				)
			});
		let extras = crate::session::compositor::capture::SceneExtras {
			// An output fitted to a game larger than the stream is reported as
			// scaling (the game's resolution), not as a configured scale.
			scaling: scale_mismatch || (output_scale.is_some() && !can_direct_scale),
			fractional_scale,
			..base_extras
		};
		if let Some(reason) = extras.rejection(self.capture_mode) {
			return Err(reason);
		}
		let Some(window) = self.direct_source_window(!notification) else {
			return Err(DirectReject::NoSurface);
		};
		if self
			.space
			.element_geometry(window)
			.is_none_or(|geo| geo.loc != Point::from((0, 0)))
		{
			return Err(DirectReject::OutputOrigin);
		}
		if self.window_metadata.get(window).is_some_and(|m| m.opacity != 255) {
			return Err(DirectReject::NotOpaque);
		}
		let output = self.output_rect().size;
		let allow_viewport_scale = allow_scaling
			&& !scale_mismatch
			&& !fractional_scale
			&& self.encoder_scaling_fit.load(Ordering::Acquire)
			&& self.upscale_filter == smithay::backend::renderer::TextureFilter::Linear
			&& (self.global_scale - 1.0).abs() < f64::EPSILON
			&& matches!(
				self.upscale_scaler,
				crate::session::compositor::scaling::UpscaleScaler::Auto
					| crate::session::compositor::scaling::UpscaleScaler::Fit
			);
		let expected_size = if output_scale.is_some() {
			if self.focused_window.as_ref() != Some(window)
				|| surface_origin(&self.space, window) != Point::from((0, 0))
			{
				return Err(DirectReject::Scaling);
			}
			let Some((sw, sh)) = self.window_source_size(window).filter(|&(w, h)| w > 0 && h > 0) else {
				return Err(DirectReject::Scaling);
			};
			smithay::utils::Size::from((sw, sh))
		} else {
			output
		};
		let Some(root) = window.wl_surface() else {
			return Err(DirectReject::NoSurface);
		};
		if smithay::desktop::PopupManager::popups_for_surface(&root)
			.next()
			.is_some()
		{
			return Err(DirectReject::SurfaceTree);
		}
		let (dmabuf_buffer, color_description, buffer_size) =
			self.direct_source_surface(&root, expected_size, output, allow_viewport_scale)?;
		let scaled = buffer_size != output;
		// Composition converts what the stream cannot carry as is: HDR into
		// an SDR output, and gamma 2.2 into the sRGB every SDR stream signals
		// (PyroWave's scaler has no gamma 2.2 input, and the conversion is
		// the compositor's shader either way). The exported surface's own
		// description counts: Wine declares it on the swapchain subsurface.
		let color_space = color_description.map_or(
			FrameColorSpace::Srgb,
			crate::session::compositor::color_management::ImageDescription::to_frame_color_space,
		);
		if color_space == FrameColorSpace::Gamma22 || (!self.hdr && color_space.is_hdr()) {
			return Err(DirectReject::ForcedComposition);
		}
		let hdr_metadata = color_description
			.filter(|_| color_space.is_hdr())
			.and_then(crate::session::compositor::color_management::ColorManagementState::description_hdr_metadata);
		Ok(DirectSource {
			window: window.clone(),
			root: root.into_owned(),
			dmabuf_buffer,
			color_space,
			hdr_metadata,
			expected_size: buffer_size,
			scaled,
		})
	}

	/// The surface of `root`'s tree whose buffer is the whole frame and its
	/// expected pixel extent (`expected_size` for 1:1 or output-scaled surfaces,
	/// or `buffer_size` when an uncropped `wp_viewport` preserves the exact
	/// `fit_viewport` rectangle; see [`crate::session::compositor::capture::direct_layer_rejection`]).
	#[allow(clippy::type_complexity)]
	fn direct_source_surface(
		&self,
		root: &WlSurface,
		expected_size: smithay::utils::Size<i32, Logical>,
		output: smithay::utils::Size<i32, Logical>,
		allow_viewport_scale: bool,
	) -> Result<
		(
			Option<smithay::backend::renderer::utils::Buffer>,
			Option<crate::session::compositor::color_management::ImageDescription>,
			smithay::utils::Size<i32, Logical>,
		),
		DirectReject,
	> {
		let read_color = self.color_management.is_some();
		let mut top: Option<(
			Option<smithay::backend::renderer::utils::Buffer>,
			Option<crate::session::compositor::color_management::ImageDescription>,
			crate::session::compositor::capture::TreeLayer,
			Option<smithay::utils::Size<i32, Logical>>,
		)> = None;
		// Upward traversal visits surfaces in drawing order, so the last
		// buffered surface is the topmost. Locations accumulate subsurface
		// positions like Smithay's own render-element traversal.
		compositor::with_surface_tree_upward(
			root,
			Point::<i32, Logical>::from((0, 0)),
			|_, states, location| match renderer_view(states) {
				Some(view) => compositor::TraversalAction::DoChildren(*location + view.offset),
				None => compositor::TraversalAction::SkipChildren,
			},
			|surface, states, location| {
				// Tree callbacks already hold the surface-state lock. Read
				// renderer data and color description directly instead of
				// re-entering `with_states` later in `direct_scene_eligibility`
				// and `try_direct_scanout`.
				let Some(data) = states
					.data_map
					.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
				else {
					return;
				};
				let data = data.lock().unwrap();
				let (Some(buffer), Some(mut view)) = (data.buffer(), data.view()) else {
					return;
				};
				let dmabuf_buffer = matches!(smithay::backend::renderer::buffer_type(buffer), Some(BufferType::Dma))
					.then(|| buffer.clone());
				view.offset += *location;
				// Smithay counts a buffer without alpha as fully opaque.
				let covered = smithay::utils::Rectangle::new((-view.offset.x, -view.offset.y).into(), expected_size);
				let opaque = data
					.opaque_regions()
					.is_some_and(|regions| regions.iter().any(|r| r.contains_rect(covered)));
				let layer = crate::session::compositor::capture::TreeLayer {
					view,
					buffer_scale: data.buffer_scale(),
					transform: data.buffer_transform(),
					opaque,
					root: surface == root,
				};
				let buffer_size = data.buffer_size().map(|s| smithay::utils::Size::from((s.w, s.h)));
				drop(data);
				let color_description = read_color
					.then(|| {
						crate::session::compositor::color_management::ColorManagementState::committed_description(
							states,
						)
					})
					.flatten();
				top = Some((dmabuf_buffer, color_description, layer, buffer_size));
			},
			|_, _, _| true,
		);
		match crate::session::compositor::capture::direct_layer_rejection(
			top.as_ref().map(|(_, _, layer, _)| *layer),
			expected_size,
		) {
			None => {
				self.surface_tree_report.set(None);
				let (dmabuf_buffer, color_description, _, _) = top.expect("an accepted layer exists");
				Ok((dmabuf_buffer, color_description, expected_size))
			},
			Some(reason) => {
				if allow_viewport_scale
					&& let Some((dmabuf_buffer, color_description, layer, buffer_size)) = &top
					&& layer.opaque
					&& let Some(buf) = crate::session::compositor::capture::viewport_scaled_buffer_size(
						layer.view,
						layer.buffer_scale,
						layer.transform,
						*buffer_size,
						expected_size,
						output,
					) {
					self.surface_tree_report.set(None);
					return Ok((dmabuf_buffer.clone(), *color_description, buf));
				}
				if reason == DirectReject::SurfaceTree
					&& self.log_stats
					&& let Some((_, _, layer, buffer_size)) = &top
				{
					let report = SurfaceTreeReport {
						root: layer.root,
						offset: (layer.view.offset.x, layer.view.offset.y),
						dst: (layer.view.dst.w, layer.view.dst.h),
						buffer: buffer_size.map(|s| (s.w, s.h)),
						expected: (expected_size.w, expected_size.h),
						opaque: layer.opaque,
					};
					if self.surface_tree_report.replace(Some(report)) != Some(report) {
						tracing::info!(
							root = layer.root,
							offset = ?(layer.view.offset.x, layer.view.offset.y),
							src = ?(layer.view.src.loc.x, layer.view.src.loc.y, layer.view.src.size.w, layer.view.src.size.h),
							dst = ?(layer.view.dst.w, layer.view.dst.h),
							buffer = ?buffer_size.map(|s| (s.w, s.h)),
							expected = ?(expected_size.w, expected_size.h),
							buffer_scale = layer.buffer_scale,
							opaque = layer.opaque,
							"Surface tree rejected for direct export"
						);
					}
				}
				Err(reason)
			},
		}
	}

	/// Attempt direct DMA-BUF scanout, bypassing compositor rendering.
	///
	/// Returns `Ok` if a frame was successfully exported directly from
	/// the client's DMA-BUF, skipping the GBM pool and GL compositing, or the
	/// condition that ruled it out.
	/// This preserves pixel-exact content (important for HDR/PQ) and
	/// reduces GPU usage and latency.
	pub(super) fn try_direct_scanout(
		&mut self,
		credit: &mut Option<crate::session::compositor::admission::CaptureCredit>,
		send_callbacks: bool,
		source: DirectSource,
		overlays: crate::session::compositor::frame::FrameOverlays,
		overlay_hold: Option<HeldBuffer>,
	) -> Result<(), DirectReject> {
		let DirectSource {
			window,
			root,
			dmabuf_buffer,
			color_space,
			hdr_metadata,
			expected_size,
			scaled,
		} = source;
		let Some(buffer) = dmabuf_buffer else {
			tracing::trace!("Direct scanout: no committed DMA-BUF buffer");
			return Err(DirectReject::NotDmabuf);
		};
		let Ok(client_dmabuf) = dmabuf::get_dmabuf(&buffer) else {
			tracing::trace!("Direct scanout: failed to get DMA-BUF from buffer");
			return Err(DirectReject::NotDmabuf);
		};
		let client_dmabuf = client_dmabuf.clone();
		// The encoders read single-BO RGB buffers (including multi-plane AMD DCC
		// modifiers backed by one BO) whose modifier their Vulkan device imports;
		// GLES composition converts anything else.
		if !dmabuf_is_importable(&self.importable, &client_dmabuf) {
			tracing::trace!(
				"Direct scanout: unsupported format {:?} ({} planes)",
				client_dmabuf.format(),
				client_dmabuf.num_planes(),
			);
			return Err(DirectReject::Format);
		}

		// The surface buffer must match the expected source extent (the output
		// dimensions for 1:1 direct export, or the focus window's exact source
		// size when converter-side aspect-fit scaling is active).
		let expected_width = expected_size.w as u32;
		let expected_height = expected_size.h as u32;
		if client_dmabuf.width() != expected_width || client_dmabuf.height() != expected_height {
			tracing::trace!(
				"Direct scanout: size mismatch (client {}x{} vs expected {}x{})",
				client_dmabuf.width(),
				client_dmabuf.height(),
				expected_width,
				expected_height,
			);
			return Err(DirectReject::Size);
		}

		// Assign a stable buffer index for the encoder's import cache, keyed
		// by the wl_buffer's ObjectId (stable across re-attaches of the same
		// buffer regardless of how the protocol handles fd duplication).
		let buffer_id = buffer.id();
		let buffer_index = *self.scanout_buffer_map.entry(buffer_id.clone()).or_insert_with(|| {
			let idx = self.scanout_next_index;
			self.scanout_next_index += 1;
			idx
		});

		let consumed = self
			.consumed_flag_pool
			.pop()
			.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

		// The frame takes its own reference to the client's DMA-BUF; the held
		// wl_buffer below only defers the client's content reuse.
		let mut exported_frame = ExportedFrame::from_dmabuf(
			&client_dmabuf,
			buffer_index,
			consumed.clone(),
			color_space,
			hdr_metadata,
		);
		exported_frame.scale_to_stream = scaled;
		exported_frame.origin = crate::session::compositor::frame::CaptureOrigin {
			path: if overlays.iter().any(Option::is_some) {
				crate::session::compositor::frame::CapturePath::DirectLate
			} else {
				crate::session::compositor::frame::CapturePath::Direct
			},
			composition_reason: None,
		};
		exported_frame.overlays = overlays;
		let source_time = capture_source_time(
			self.capture_pacing,
			self.capture_deadline,
			self.content_changed_at,
			std::time::Instant::now(),
		);
		exported_frame.source_time = source_time;
		exported_frame.vrr_capture = self.capture_pacing == crate::session::capture::CapturePacing::Vrr;

		// Hold the client Buffer alive until the encoder finishes reading.
		self.held_scanout_buffers.push((consumed.clone(), buffer_id, buffer));
		// A DMA-BUF notification layer is read by the same GPU work.
		if let Some((id, buffer)) = overlay_hold {
			self.held_scanout_buffers.push((consumed.clone(), id, buffer));
		}

		match self
			.frame_tx
			.try_send(exported_frame, credit.take().expect("capture credit"))
		{
			Err(crate::session::compositor::admission::CaptureSendError::Disconnected) => {
				consumed.store(true, Ordering::Release);
				tracing::debug!("Frame channel disconnected, compositor stopping.");
			},
			Err(crate::session::compositor::admission::CaptureSendError::Full) => {
				consumed.store(true, Ordering::Release);
			},
			Ok(()) => {
				if self.log_stats {
					self.captured_frames += 1;
					self.direct_frames += 1;
				}
				self.capture_published(std::time::Instant::now(), source_time);
			},
		}

		// Send frame callbacks to the client.
		if send_callbacks {
			window.send_frame(
				&self.output,
				self.clock.now(),
				Some(std::time::Duration::ZERO),
				|_, _| Some(self.output.clone()),
			);
		}

		// Drain and respond to wp_presentation_feedback callbacks.
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		take_presentation_feedback_surface_tree(
			&root,
			&mut feedback,
			|_, _| Some(self.output.clone()),
			|_, _| {
				smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty()
			},
		);
		let frame_period = self
			.output
			.preferred_mode()
			.map(|m| std::time::Duration::from_nanos(1_000_000_000_000u64 / m.refresh.max(1) as u64))
			.unwrap_or(std::time::Duration::from_millis(11));
		feedback.presented::<smithay::utils::Time<Monotonic>, Monotonic>(
			self.clock.now(),
			presentation_refresh(self.capture_pacing, frame_period),
			0,
			smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty(
			),
		);

		if let Err(e) = self.display_handle.flush_clients() {
			tracing::error!("Failed to flush clients after scanout: {e}");
		}

		Ok(())
	}
}
