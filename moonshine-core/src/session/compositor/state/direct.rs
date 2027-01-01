//! Direct export of the application's own buffer, without composition.

use crate::session::auto_hdr::{Expansion, Scene, SdrToHdr};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::compositor::capture::DirectReject;
use smithay::backend::allocator::Buffer;
use smithay::backend::renderer::BufferType;
use smithay::backend::renderer::utils::Buffer as ClientBuffer;
use smithay::desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Size};
use smithay::wayland::compositor;
use smithay::wayland::dmabuf;
use smithay::wayland::seat::WaylandFocus;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::MoonshineCompositor;
use super::buffers::{BUFFER_POOL_SIZE, HeldBuffer};
use super::output_scale::{renderer_view, surface_origin};
use crate::session::compositor::admission::{CaptureCredit, CaptureSendError, OverlayCaps};
use crate::session::compositor::capture::{SceneExtras, TreeLayer};
use crate::session::compositor::color_management::{ColorManagementState, ImageDescription};
use crate::session::compositor::frame::{CaptureOrigin, CapturePath, FrameOverlays, HdrMetadata};
use crate::session::compositor::scaling::UpscaleScaler;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::input::pointer::CursorImageStatus;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use std::time::Instant;

/// Client buffers the encoder reads in place.
pub(super) struct ScanoutBuffers {
	/// Client buffers held alive until the encoder signals their flag: the
	/// `wl_buffer`'s id (for `indices` cleanup) and the cloned Smithay `Buffer`
	/// that keeps it from being released.
	pub(super) held: Vec<(Arc<AtomicBool>, ObjectId, ClientBuffer)>,
	/// Recycled completion flags.
	pub(super) free_flags: Vec<Arc<AtomicBool>>,
	/// Stable buffer index per `wl_buffer`. Keying by ObjectId is robust against
	/// protocols that re-duplicate fds per commit (e.g. a Wayland client via
	/// vkd3d-proton), for which an fd would name a new buffer every frame.
	pub(super) indices: HashMap<ObjectId, usize>,
	/// Next index; starts above those of the capture slots.
	next_index: usize,
}

impl Default for ScanoutBuffers {
	fn default() -> Self {
		Self {
			held: Vec::new(),
			free_flags: Vec::new(),
			indices: HashMap::new(),
			next_index: BUFFER_POOL_SIZE,
		}
	}
}

impl ScanoutBuffers {
	fn index(&mut self, id: &ObjectId) -> usize {
		if let Some(index) = self.indices.get(id) {
			return *index;
		}
		let index = self.next_index;
		self.next_index += 1;
		self.indices.insert(id.clone(), index);
		index
	}

	/// Held buffers the encoder still reads.
	pub(super) fn busy(&self) -> usize {
		let busy = |(consumed, ..): &&(Arc<AtomicBool>, _, _)| !consumed.load(Ordering::Acquire);
		self.held.iter().filter(busy).count()
	}
}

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
	/// lock in `direct_export`.
	dmabuf_buffer: Option<ClientBuffer>,
	pub(super) color_space: FrameColorSpace,
	hdr_metadata: Option<HdrMetadata>,
	/// Expected DMA-BUF pixel dimensions (equals the output unless converter-side
	/// scaling fits a larger/smaller single-surface focus window).
	expected_size: Size<i32, Logical>,
	/// True when the encoder's converter must aspect-fit `expected_size` into the output.
	scaled: bool,
}

/// A client buffer ready to be handed to the encoder.
pub(super) struct DirectExport {
	source: DirectSource,
	buffer: ClientBuffer,
	dmabuf: Dmabuf,
	overlays: FrameOverlays,
	/// The client buffer of a DMA-BUF layer in `overlays`.
	overlay_hold: Option<HeldBuffer>,
	auto_hdr_scene: Option<Scene>,
}

impl MoonshineCompositor {
	/// One buffer must reproduce the complete scene, independently of focus.
	pub(super) fn direct_scanout_source(&self, cursor_visible: bool) -> Result<DirectSource, DirectReject> {
		self.direct_scene_eligibility(cursor_visible, self.focus.notification.is_some(), true)
	}

	/// The game window a direct export reads: the topmost visible window,
	/// skipping a Steam notification the encoder composites itself.
	fn direct_source_window(&self, skip_notification: bool) -> Option<&smithay::desktop::Window> {
		let skipped = self.focus.notification.as_ref().filter(|_| skip_notification);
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
		let base_extras = SceneExtras {
			cursor,
			steam_overlay: self.focus.overlay.is_some(),
			steam_notification: notification && self.focus.notification.is_some(),
			external_overlay: self.focus.external_overlay.is_some(),
			dropdown: self.focus.override_window.is_some(),
			decoration: !self.focus.decorations.is_empty() || self.focus.override_underlay.is_some(),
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
		let extras = SceneExtras {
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
			&& matches!(self.upscale_scaler, UpscaleScaler::Auto | UpscaleScaler::Fit);
		let expected_size = if output_scale.is_some() {
			if self.focus.window.as_ref() != Some(window) || surface_origin(&self.space, window) != Point::from((0, 0))
			{
				return Err(DirectReject::Scaling);
			}
			let Some(((sw, sh), _)) = self.window_source_size(window).filter(|&((w, h), _)| w > 0 && h > 0) else {
				return Err(DirectReject::Scaling);
			};
			Size::from((sw, sh))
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
		let color_space = color_description.map_or(FrameColorSpace::Srgb, ImageDescription::to_frame_color_space);
		if color_space == FrameColorSpace::Gamma22 || (!self.hdr && color_space.is_hdr()) {
			return Err(DirectReject::ForcedComposition);
		}
		let hdr_metadata = color_description
			.filter(|_| color_space.is_hdr())
			.and_then(|description| self.color_management.as_ref()?.hdr_metadata(description));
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
		expected_size: Size<i32, Logical>,
		output: Size<i32, Logical>,
		allow_viewport_scale: bool,
	) -> Result<(Option<ClientBuffer>, Option<ImageDescription>, Size<i32, Logical>), DirectReject> {
		let read_color = self.color_management.is_some();
		let mut top: Option<(
			Option<ClientBuffer>,
			Option<ImageDescription>,
			TreeLayer,
			Option<Size<i32, Logical>>,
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
				// and `direct_export`.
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
				let layer = TreeLayer {
					view,
					buffer_scale: data.buffer_scale(),
					transform: data.buffer_transform(),
					opaque,
					root: surface == root,
				};
				let buffer_size = data.buffer_size().map(|s| Size::from((s.w, s.h)));
				drop(data);
				let color_description = read_color
					.then(|| ColorManagementState::committed_description(states))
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
				self.stats.reported_tree.set(None);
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
					self.stats.reported_tree.set(None);
					return Ok((dmabuf_buffer.clone(), *color_description, buf));
				}
				if reason == DirectReject::SurfaceTree
					&& self.stats.enabled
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
					if self.stats.reported_tree.replace(Some(report)) != Some(report) {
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

	/// What to export when one client buffer, plus the layers the encoder
	/// composites late, reproduces the whole scene: no GLES blit then competes
	/// with the game on the graphics queue, and HDR content stays pixel-exact.
	/// Otherwise the first condition that ruled it out.
	///
	/// A visible `cursor` alone does not force composition when the consumer
	/// composites overlays itself: the scene without it must still be directly
	/// exportable and its image representable 1:1, or GLES draws it. The same
	/// holds for a Steam notification, the layer below the cursor.
	pub(super) fn direct_export(&mut self, cursor: Option<&CursorImageStatus>) -> Result<DirectExport, DirectReject> {
		let caps = self.frame_tx.overlay_caps();
		let (source, overlays, overlay_hold) = match self.direct_scanout_source(cursor.is_some()) {
			Ok(source) => (source, Default::default(), None),
			Err(DirectReject::Cursor | DirectReject::Notification) if caps != OverlayCaps::NONE => {
				let late = self.late_layers(cursor, caps)?;
				let (_, layers, _) = &late;
				if !caps.draws(layers) {
					let notification = [layers[0].clone(), None];
					return Err(if caps.draws(&notification) {
						DirectReject::Cursor
					} else {
						DirectReject::Notification
					});
				}
				late
			},
			Err(reason) => return Err(reason),
		};
		let Some(buffer) = source.dmabuf_buffer.clone() else {
			tracing::trace!("Direct scanout: no committed DMA-BUF buffer");
			return Err(DirectReject::NotDmabuf);
		};
		let Ok(dmabuf) = dmabuf::get_dmabuf(&buffer).cloned() else {
			tracing::trace!("Direct scanout: failed to get DMA-BUF from buffer");
			return Err(DirectReject::NotDmabuf);
		};
		// The encoders read single-BO RGB buffers (including multi-plane AMD DCC
		// modifiers backed by one BO) whose modifier their Vulkan device imports;
		// GLES composition converts anything else.
		if !self.buffers.importable(&dmabuf) {
			tracing::trace!(
				"Direct scanout: unsupported format {:?} ({} planes)",
				dmabuf.format(),
				dmabuf.num_planes(),
			);
			return Err(DirectReject::Format);
		}
		// The surface buffer must match the expected source extent (the output
		// dimensions for 1:1 direct export, or the focus window's exact source
		// size when converter-side aspect-fit scaling is active).
		let expected = (source.expected_size.w as u32, source.expected_size.h as u32);
		if (dmabuf.width(), dmabuf.height()) != expected {
			tracing::trace!(
				"Direct scanout: size mismatch (client {}x{} vs expected {}x{})",
				dmabuf.width(),
				dmabuf.height(),
				expected.0,
				expected.1,
			);
			return Err(DirectReject::Size);
		}
		let auto_hdr_scene = self.auto_hdr.observes_scene().then(|| Scene {
			primary: self.auto_hdr_primary(self.focus.window.as_ref().filter(|window| *window == &source.window)),
			source: source.color_space,
			mixed: false,
			inseparable_overlay: false,
		});
		let composition_required = if source.scaled {
			// Converter scaling and a GLES render do not sample the same
			// texels. Keep the existing GLES sampling for expanded scaled games.
			Some(DirectReject::AutoHdr)
		} else if !caps.contains(OverlayCaps::EXPANDED_SOURCE) {
			if overlays[0].is_some() {
				Some(DirectReject::Notification)
			} else {
				overlays[1].as_ref().map(|_| DirectReject::Cursor)
			}
		} else {
			None
		};
		if let (Some(reason), Some(scene)) = (composition_required, auto_hdr_scene)
			&& self
				.auto_hdr
				.decision(scene)
				.and_then(Expansion::conversion)
				.is_some_and(SdrToHdr::expands)
		{
			return Err(reason);
		}
		Ok(DirectExport {
			source,
			buffer,
			dmabuf,
			overlays,
			overlay_hold,
			auto_hdr_scene,
		})
	}

	/// Hand the client's own buffer to the encoder, and complete the frame for
	/// its client.
	pub(super) fn publish_directly(&mut self, export: DirectExport, credit: CaptureCredit, send_callbacks: bool) {
		let DirectExport {
			source,
			buffer,
			dmabuf,
			overlays,
			overlay_hold,
			auto_hdr_scene,
		} = export;
		let late_notification = overlays[0].is_some();
		let late_cursor = overlays[1].is_some();
		let sdr_to_hdr = auto_hdr_scene
			.and_then(|scene| {
				self.auto_hdr
					.observe(scene, source.color_space, late_notification || late_cursor)
			})
			.and_then(Expansion::conversion);
		let (path, path_name) = if late_notification || late_cursor {
			(CapturePath::DirectLate, "direct+late")
		} else {
			(CapturePath::Direct, "direct")
		};

		// The frame takes its own reference to the client's DMA-BUF; the held
		// wl_buffer below only defers the client's content reuse.
		let buffer_id = buffer.id();
		let index = self.scanout.index(&buffer_id);
		let consumed = self.scanout.free_flags.pop().unwrap_or_default();
		let mut frame = ExportedFrame::from_dmabuf(
			&dmabuf,
			index,
			consumed.clone(),
			source.color_space,
			source.hdr_metadata,
		);
		frame.scale_to_stream = source.scaled;
		frame.origin = CaptureOrigin {
			path,
			composition_reason: None,
			latch_to_capture: self.pacing.latch_to_capture(frame.created_at),
		};
		frame.overlays = overlays;
		frame.sdr_to_hdr = sdr_to_hdr;
		let source_time = self.pacing.source_time();
		frame.source_time = source_time;
		frame.unchanged = !self.screen_dirty;
		frame.vrr_capture = self.pacing.is_vrr();

		// Hold the client Buffer alive until the encoder finishes reading.
		self.scanout.held.push((consumed.clone(), buffer_id, buffer));
		// A DMA-BUF notification layer is read by the same GPU work.
		if let Some((id, buffer)) = overlay_hold {
			self.scanout.held.push((consumed.clone(), id, buffer));
		}

		let published = match self.frame_tx.try_send(frame, credit) {
			Ok(()) => {
				self.capture_published(Instant::now(), source_time);
				true
			},
			Err(error) => {
				if matches!(error, CaptureSendError::Disconnected) {
					tracing::debug!("Frame channel disconnected, compositor stopping.");
				}
				consumed.store(true, Ordering::Release);
				false
			},
		};

		if send_callbacks {
			self.let_clients_draw(Some(&source.window));
		}
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		take_presentation_feedback_surface_tree(
			&source.root,
			&mut feedback,
			|_, _| Some(self.output.clone()),
			|_, _| wp_presentation_feedback::Kind::empty(),
		);
		self.complete_presentation(feedback);

		self.stats.record_path(path_name);
		self.stats.exported_directly(published, late_notification, late_cursor);
	}
}
