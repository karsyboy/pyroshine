//! Captures one frame: exports the application's buffer, or composites the
//! scene when that is not possible.

use std::os::fd::OwnedFd;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Instant;

use smithay::backend::renderer::damage::Error as DamageError;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Element, Id, RenderElementStates};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Renderer};
use smithay::desktop::Window;
use smithay::desktop::space::SpaceRenderElements;
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Physical, Rectangle, Scale};
use smithay::wayland::compositor;
use smithay::wayland::seat::WaylandFocus;

use super::MoonshineCompositor;
use super::elements::{OutputRenderElements, SceneRenderList, SceneTransform, place_element, visible_hdr_source};
use super::scene::{SceneLayers, hidden_behind_focus};
use crate::session::auto_hdr::{Expansion, Scene, SdrToHdr};
use crate::session::capture::admission::OverlayCaps;
use crate::session::compositor::admission::{CaptureCredit, CaptureSendError};
use crate::session::compositor::capture::{DirectReject, prepare_capture_recycling};
use crate::session::compositor::frame::{CaptureOrigin, CapturePath, ExportedFrame, FrameColorSpace, FrameOverlays};
use crate::session::compositor::gl_context;

const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
/// Completion flags kept for reuse.
const SPARE_FLAGS: usize = 4;

/// The frame could not be rendered and must not be published.
struct NotRendered;

#[derive(Default)]
struct SceneObservation {
	has_primary: bool,
	other_base: bool,
	window_overlay: bool,
	notification: Option<usize>,
	cursor_count: usize,
	hdr_overlay: bool,
	covered: bool,
}

impl MoonshineCompositor {
	/// Capture for a refresh tick (`send_callbacks`) or a deferred slot.
	pub(super) fn render_and_export(&mut self, send_callbacks: bool) {
		self.capture(send_callbacks);
		self.housekeeping();
	}

	/// Work no capture waits for, done after it (or after a tick without one).
	fn housekeeping(&mut self) {
		if self.stats.enabled && self.stats.gpu_timer.has_pending() {
			self.stats.gpu_timer.poll(&mut self.renderer);
		}
		// Runs on the tick after the destroy request, once Smithay has dropped
		// the buffer's `Dmabuf`; only entries whose `Dmabuf` is gone are freed.
		if std::mem::take(&mut self.gles_cache_stale)
			&& let Err(error) = self.renderer.cleanup_texture_cache()
		{
			tracing::warn!(%error, "Failed to release destroyed client buffers from the GLES import cache");
		}
		self.gles_cache_stale |= self.buffers.release_unused();
		self.report_capture_stats();
	}

	fn capture(&mut self, send_callbacks: bool) {
		// The previous composited frame's callbacks precede this capture's.
		self.finish_deferred_presentation();
		let send_callbacks = self.callbacks_due(send_callbacks);
		if send_callbacks {
			// Held callbacks the timer did not get to belong to the last slot.
			self.send_held_callbacks();
			self.pacing.judge_game_frame();
			self.send_cursor_callbacks();
		}
		self.refresh_scene();
		let wanted = self.recycle_scanout_buffers() && !self.pacing.game_frame_imminent(Instant::now());

		// Preserve the one-second keepalive for an actually static screen.
		let credit = if wanted {
			self.capture_credit(send_callbacks)
		} else {
			None
		};
		let Some(credit) = credit else {
			if send_callbacks {
				self.service_uncaptured_frame();
			}
			return;
		};
		// Cursor lifetime is handled before scanout/static-screen decisions.
		let cursor = self
			.cursor
			.presented(Instant::now())
			.filter(|_| !self.client_cursor.separate())
			.cloned();
		match self.direct_export(cursor.as_ref()) {
			Ok(export) => self.publish_directly(export, credit, send_callbacks),
			Err(reason) => {
				self.stats.direct_rejection(reason);
				self.composite(
					cursor.unwrap_or(CursorImageStatus::Hidden),
					reason,
					credit,
					send_callbacks,
				);
			},
		}
	}

	/// Bring everything that can change without a surface commit up to date.
	fn refresh_scene(&mut self) {
		if self
			.color_management
			.as_mut()
			.is_some_and(|cm| cm.refresh_color_state())
		{
			self.redraw_output();
		}
		// Keep the Steam overlay z-ordered above the game while it is open.
		// Must run before the static-screen decision so the raise/lower
		// is detected as soon as the overlay window commits a frame.
		self.update_overlay_z_order();

		// A held cursor whose hide outlasted the hold disappears now.
		if self.cursor.settle(Instant::now()) {
			tracing::debug!("Cursor hidden");
			self.cursor_changed();
		}
		if self.cursor.reset_dead_surface() {
			tracing::debug!(
				visible = self.cursor.visible(),
				"Cursor surface destroyed; using active fallback"
			);
			self.cursor_changed();
		}
		// Detect cursor-only movement as a screen change.
		if self.cursor_position != self.last_cursor_position {
			self.last_cursor_position = self.cursor_position;
			if !self.client_cursor.separate() {
				self.screen_dirty = true;
				// Moved since the last capture; this capture shows it now.
				self.pacing.content_changed_at = Some(Instant::now());
			}
		}
	}

	/// Release the client buffers the encoder has read, and decide whether this
	/// tick captures. A static scene can mean the producer is waiting for
	/// `wl_buffer.release`, so releases are flushed before capture is skipped.
	fn recycle_scanout_buffers(&mut self) -> bool {
		let tick = prepare_capture_recycling(
			&mut self.scanout.held,
			&mut self.scanout.indices,
			&mut self.scanout.free_flags,
			SPARE_FLAGS,
			self.screen_dirty,
			self.last_frame_sent_at.elapsed(),
			|| {
				if let Err(e) = self.display_handle.flush_clients() {
					tracing::error!("Failed to flush scanout buffer releases: {e}");
				}
			},
		);
		self.stats.released_buffers(tick.released);
		tick.render
	}

	/// The consumer's admission of one capture. Without it, a refresh tick leaves
	/// its slot open for the consumer to complete.
	fn capture_credit(&mut self, refresh_tick: bool) -> Option<CaptureCredit> {
		let credit = self.frame_tx.try_acquire();
		if credit.is_some() || !refresh_tick {
			return credit;
		}
		self.stats.rejected_before_render();
		self.pacing.defer_capture();
		None
	}

	/// Render the scene into a capture buffer and publish it.
	fn composite(
		&mut self,
		cursor: CursorImageStatus,
		reason: DirectReject,
		credit: CaptureCredit,
		send_callbacks: bool,
	) {
		let Some(idx) = self.buffers.acquire() else {
			// Every slot is still read by the encoder (or none could be
			// allocated): skip the frame rather than overwrite its content.
			if self.pacing.is_vrr() {
				self.pacing.flip_pending = true;
			}
			if send_callbacks {
				self.service_uncaptured_frame();
			}
			return;
		};
		self.stats.record_path("composited");
		// Composition must consume part of the capture-to-send pacing window, so
		// this origin is kept although `created_at` is set after the render.
		let composition_started_at = Instant::now();

		self.apply_upscale_filter();
		if self.stats.enabled {
			self.stats.gpu_timer.begin(&mut self.renderer);
		}
		let scale = Scale::from(self.output.current_scale().fractional_scale());
		let observe = self.auto_hdr.observes_scene();
		let observed_cursor = observe.then(|| cursor.clone());
		let (mut elements, scene) = self.scene_elements(cursor, scale, observe);
		let hdr_source = (self.hdr || observe)
			.then(|| self.visible_hdr_surface(&elements, scale))
			.flatten();
		let color_space = if self.hdr && hdr_source.is_some() {
			FrameColorSpace::Bt2020Pq
		} else {
			FrameColorSpace::Srgb
		};
		let mut overlays = FrameOverlays::default();
		let mut overlay_hold = None;
		let mut sdr_to_hdr = None;
		if let Some(scene) = scene {
			let source = hdr_source
				.as_ref()
				.and_then(|surface| {
					self.color_management
						.as_ref()
						.map(|colors| colors.surface_color_space(surface))
				})
				.unwrap_or_default();
			let primary = self.auto_hdr_primary(self.focus.window.as_ref().filter(|_| scene.has_primary));
			let mut base = Scene {
				primary,
				source,
				mixed: scene.other_base || scene.hdr_overlay,
				inseparable_overlay: scene.window_overlay,
			};
			let has_layers = scene.notification.is_some() || scene.cursor_count != 0;
			let caps = self.frame_tx.overlay_caps();
			if has_layers
				&& caps.contains(OverlayCaps::EXPANDED_SOURCE)
				&& self
					.auto_hdr
					.decision(base)
					.and_then(Expansion::conversion)
					.is_some_and(SdrToHdr::expands)
			{
				if scene.notification.is_some()
					&& let Ok(Some((layer, hold))) = self.notification_overlay()
				{
					overlays[0] = Some(layer);
					overlay_hold = hold;
				}
				if scene.cursor_count != 0 && self.input_output_scale().is_none() {
					overlays[1] = observed_cursor.as_ref().and_then(|cursor| self.cursor_overlay(cursor));
				}
			}
			base.inseparable_overlay |= (scene.notification.is_some() && overlays[0].is_none())
				|| (scene.cursor_count != 0 && overlays[1].is_none())
				|| !caps.draws(&overlays);
			sdr_to_hdr = self
				.auto_hdr
				.observe(base, color_space, scene.window_overlay || has_layers)
				.and_then(Expansion::conversion);
			if sdr_to_hdr.is_some_and(SdrToHdr::expands) {
				let notification = scene.notification.filter(|_| overlays[0].is_some());
				let cursor_count = if overlays[1].is_some() { scene.cursor_count } else { 0 };
				match &mut elements {
					SceneRenderList::Unscaled(list) => {
						if let Some(index) = notification {
							list.remove(index);
						}
						list.drain(..cursor_count);
					},
					SceneRenderList::Scaled(list) => {
						if let Some(index) = notification {
							list.remove(index);
						}
						list.drain(..cursor_count);
					},
				}
			} else {
				overlays = FrameOverlays::default();
				overlay_hold = None;
			}
		}
		self.convert_colors(&mut elements, color_space);
		let drawn = self.draw(idx, elements, scale);
		// A lost context can fail at any call, or at none.
		if self.stop_if_gpu_was_reset() {
			return;
		}
		self.stats.gpu_timer.end(&mut self.renderer);
		let Ok((sync, states)) = drawn else {
			return;
		};
		let Ok(ready) = self.render_completion(sync) else {
			return;
		};

		let slot = self.buffers.slots[idx].as_ref().expect("acquired capture slot");
		let consumed = slot.consumed.clone();
		let hdr_metadata = hdr_source
			.filter(|_| self.hdr)
			.as_ref()
			.and_then(|s| self.color_management.as_ref()?.surface_hdr_metadata(s));
		let mut frame = ExportedFrame::from_dmabuf(&slot.dmabuf, idx, consumed.clone(), color_space, hdr_metadata);
		frame.sdr_to_hdr = sdr_to_hdr;
		let late_notification = overlays[0].is_some();
		frame.overlays = overlays;
		// The GLES fence covers the base. The converter reads the notification
		// under the same consumption flag as that base.
		if let Some((id, buffer)) = overlay_hold {
			self.scanout.held.push((consumed.clone(), id, buffer));
		}
		frame.composition_started_at = Some(composition_started_at);
		frame.origin = CaptureOrigin {
			path: CapturePath::Composited,
			composition_reason: Some(reason),
			latch_to_capture: self.pacing.latch_to_capture(frame.created_at),
		};
		let presentation_fence = ready.as_ref().and_then(|fence| fence.try_clone().ok());
		frame.ready = ready;
		let source_time = self.pacing.source_time();
		frame.source_time = source_time;
		frame.unchanged = !self.screen_dirty;
		frame.vrr_capture = self.pacing.is_vrr();

		let published = match self.frame_tx.try_send(frame, credit) {
			Ok(()) => {
				self.stats.composited();
				Some(Instant::now())
			},
			Err(error) => {
				match error {
					CaptureSendError::Disconnected => {
						tracing::debug!("Frame channel disconnected, compositor stopping.")
					},
					// Only possible during an epoch reset. A render still pending is
					// ordered before any later render into the slot on this context.
					CaptureSendError::Full => self.stats.stale_after_render(),
				}
				consumed.store(true, Ordering::Release);
				None
			},
		};

		let feedback = self.composited_feedback(states.as_ref(), late_notification);
		// Frame callbacks and feedback go out once the render finished, as when
		// this thread waited for it: sent earlier, they let the client's next
		// frame reach the GPU ahead of this render and delay the capture.
		match presentation_fence {
			Some(fence) => self.defer_presentation(fence, feedback, send_callbacks),
			None => self.present(feedback, send_callbacks),
		}
		if let Some(at) = published {
			self.capture_published(at, source_time);
		}
	}

	/// Select the sampler filter only when it changes (linear by default).
	fn apply_upscale_filter(&mut self) {
		let filter = self.upscale_filter;
		if self.applied_upscale_filter == Some(filter) {
			return;
		}
		let mut applied = true;
		if let Err(e) = self.renderer.upscale_filter(filter) {
			tracing::debug!("Failed to set upscale filter: {e}");
			applied = false;
		}
		if let Err(e) = self.renderer.downscale_filter(filter) {
			tracing::debug!("Failed to set downscale filter: {e}");
			applied = false;
		}
		if applied {
			self.applied_upscale_filter = Some(filter);
		}
	}

	/// The cursor at its pointer position, as drawn by GLES.
	fn cursor_elements(&mut self, cursor: CursorImageStatus, scale: Scale<f64>) -> Vec<OutputRenderElements> {
		let hotspot = match &cursor {
			CursorImageStatus::Surface(surface) => compositor::with_states(surface, |states| {
				states
					.data_map
					.get::<Mutex<CursorImageAttributes>>()
					.and_then(|m| m.lock().ok())
					.map_or_else(|| (0, 0).into(), |attrs| attrs.hotspot)
			}),
			_ => (0, 0).into(),
		};
		self.pointer_element.set_status(cursor);
		let location = (self.cursor_position - hotspot.to_f64())
			.to_physical(scale)
			.to_i32_round();
		self.pointer_element
			.render_elements(&mut self.renderer, location, scale, 1.0)
	}

	/// Everything visible, in front-to-back order: the cursor, then the windows.
	fn scene_elements(
		&mut self,
		cursor: CursorImageStatus,
		scale: Scale<f64>,
		observe: bool,
	) -> (SceneRenderList, Option<SceneObservation>) {
		// Steam overlays and external overlays have their own transforms; every
		// other window shares the focus window's, and the cursor follows the
		// transform of the window it points into.
		let base_transform = self.compute_output_scale();
		let layer_transforms = [
			self.focus.overlay.as_ref(),
			self.focus.notification.as_ref(),
			self.focus.external_overlay.as_ref(),
		]
		.map(|window| window.and_then(|w| self.layer_output_scale(w)));
		let cursor_transform = self.input_output_scale();
		let has_transforms =
			base_transform.is_some() || cursor_transform.is_some() || layer_transforms.iter().any(Option::is_some);

		let cursor_elements = self.cursor_elements(cursor, scale);
		let focus = &self.focus;
		let layers = SceneLayers {
			decorations: &focus.decorations,
			upper: [
				focus.override_underlay.as_ref(),
				focus.override_window.as_ref(),
				focus.overlay.as_ref(),
				focus.notification.as_ref(),
				focus.external_overlay.as_ref(),
			],
		};
		let game_focus = focus
			.window
			.as_ref()
			.filter(|focus| self.window_metadata.get(*focus).is_some_and(|m| !m.is_steam()));
		let opacity = |window: &Window| {
			let meta = self.window_metadata.get(window);
			if hidden_behind_focus(window, meta, game_focus, focus.input.as_ref()) {
				return 0.0;
			}
			meta.map_or(1.0, |m| m.opacity as f32 / 255.0)
		};

		let mut scene = observe.then(|| SceneObservation {
			cursor_count: cursor_elements.len(),
			..Default::default()
		});
		let colors = self.color_management.as_ref();
		let bounds = Rectangle::from_size((self.width as i32, self.height as i32).into());
		let mut observe_element =
			|element: &SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>,
			 window: &Window,
			 transform,
			 index| {
				let Some(scene) = scene.as_mut().filter(|scene| !scene.covered) else {
					return;
				};
				let element = place_element(element, transform, scale.x);
				let geometry = element.geometry(scale);
				if element.alpha() == 0.0 || geometry.is_empty() || !geometry.overlaps(bounds) {
					return;
				}
				if focus.window.as_ref() == Some(window) {
					scene.has_primary = true;
				} else if layers.upper.contains(&Some(window)) || layers.decorations.contains(window) {
					scene.hdr_overlay |= colors.is_some_and(|colors| colors.element_color_space(element.id()).is_hdr());
					if focus.notification.as_ref() == Some(window) {
						// Inspect the game beneath the notification; this element may
						// be lifted out of the GLES draw. More than one needs GLES.
						scene.window_overlay |= scene.notification.replace(index).is_some();
						return;
					}
					scene.window_overlay = true;
				} else {
					scene.other_base = true;
				}
				scene.covered = element
					.opaque_regions(scale)
					.iter()
					.any(|region| Rectangle::new(region.loc + geometry.loc, region.size).contains_rect(bounds));
			};

		if !has_transforms {
			let mut elements = cursor_elements;
			Self::scene_render_elements(
				&mut self.renderer,
				&self.space,
				&self.output,
				layers,
				opacity,
				|e, window| {
					observe_element(&e, window, None, elements.len());
					elements.push(OutputRenderElements::Space(e, None));
				},
			);
			return (SceneRenderList::Unscaled(elements), scene);
		}
		let transform_of = |window: &Window| -> Option<SceneTransform> {
			let layers = [&focus.overlay, &focus.notification, &focus.external_overlay];
			match layers.iter().position(|layer| layer.as_ref() == Some(window)) {
				Some(layer) => layer_transforms[layer],
				None => base_transform,
			}
		};
		let mut elements: Vec<_> = cursor_elements.into_iter().map(|e| (e, cursor_transform)).collect();
		Self::scene_render_elements(
			&mut self.renderer,
			&self.space,
			&self.output,
			layers,
			opacity,
			|e, window| {
				let transform = transform_of(window);
				observe_element(&e, window, transform, elements.len());
				elements.push((OutputRenderElements::Space(e, None), transform));
			},
		);
		(SceneRenderList::Scaled(elements), scene)
	}

	/// The focused application's surface with an HDR description that is visible
	/// in `elements`, if the stream is HDR.
	///
	/// Only an HDR stream composes into PQ. An SDR stream converts a game's
	/// HDR declaration back to sRGB here; direct export refuses that case
	/// (`ForcedComposition`) because composition is the conversion.
	fn visible_hdr_surface(&self, elements: &SceneRenderList, scale: Scale<f64>) -> Option<WlSurface> {
		let window = self.focus.window.as_ref()?;
		if !self.space.elements().any(|w| w == window) {
			return None;
		}
		let root = window.wl_surface()?.into_owned();
		let colors = self.color_management.as_ref()?;
		let hdr_surface = |id: &Id| colors.hdr_element_surface(id, &root);
		let bounds: Rectangle<i32, Physical> = Rectangle::from_size((self.width as i32, self.height as i32).into());
		match elements {
			SceneRenderList::Unscaled(list) => visible_hdr_source(list.iter(), hdr_surface, scale, bounds),
			SceneRenderList::Scaled(list) => {
				let placed = list.iter().map(|(e, transform)| place_element(e, *transform, scale.x));
				visible_hdr_source(placed, hdr_surface, scale, bounds)
			},
		}
	}

	/// Draw every element with the shader that converts it to `target`.
	fn convert_colors(&mut self, elements: &mut SceneRenderList, target: FrameColorSpace) {
		// A focus or stacking change can switch the shaders for untouched
		// surfaces without a new color declaration or any surface damage.
		if self.composition_color_space != target {
			self.buffers.invalidate_contents();
			self.composition_color_space = target;
		}
		elements.for_each_element_mut(|element| {
			let description = self
				.color_management
				.as_ref()
				.and_then(|cm| cm.element_description(element.id()));
			let shader = self.color_shaders.program(description, target);
			match element {
				OutputRenderElements::Space(_, program) | OutputRenderElements::Pointer(_, program) => {
					*program = shader
				},
			}
		});
	}

	/// Submit the render of `elements` into capture slot `idx`. Returns its sync
	/// point and which elements were presented (`None` if the output has no mode
	/// and nothing was drawn).
	fn draw(
		&mut self,
		idx: usize,
		elements: SceneRenderList,
		scale: Scale<f64>,
	) -> Result<(SyncPoint, Option<RenderElementStates>), NotRendered> {
		tracing::trace!(
			num_space_elements = self.space.elements().count(),
			num_render_elements = elements.len(),
			"Rendering frame"
		);
		let age = self.buffers.age(idx);
		let slot = self.buffers.slots[idx].as_mut().expect("acquired capture slot");
		let mut framebuffer = match self.renderer.bind(&mut slot.dmabuf) {
			Ok(framebuffer) => framebuffer,
			Err(e) => {
				tracing::error!("Failed to bind Dmabuf for rendering: {e}");
				slot.consumed.store(true, Ordering::Release);
				return Err(NotRendered);
			},
		};
		let result = match elements {
			SceneRenderList::Scaled(elements) => {
				let placed: Vec<_> = elements
					.into_iter()
					.map(|(element, transform)| place_element(element, transform, scale.x))
					.collect();
				// The relocation wrapper does not offset damage regions, so redraw
				// the whole output while a scale/offset transform is active.
				self.damage_tracker
					.render_output(&mut self.renderer, &mut framebuffer, 0, &placed, BLACK)
			},
			SceneRenderList::Unscaled(elements) => {
				self.damage_tracker
					.render_output(&mut self.renderer, &mut framebuffer, age, &elements, BLACK)
			},
		};
		let drawn = match result {
			Ok(result) => Ok((result.sync, Some(result.states))),
			Err(DamageError::OutputNoMode(_)) => Ok((SyncPoint::signaled(), None)),
			Err(e) => {
				tracing::error!("Failed to render output: {e}; stopping capture");
				// A partial submission may still write this buffer.
				self.capture_failed = true;
				Err(NotRendered)
			},
		};
		drop(framebuffer);
		self.buffers.rendered(idx);
		drawn
	}

	fn stop_if_gpu_was_reset(&mut self) -> bool {
		let lost = gl_context::lost(&mut self.renderer);
		if let Some(why) = lost {
			tracing::error!("The GPU was reset: {why}; stopping the session");
			self.capture_failed = true;
		}
		lost.is_some()
	}

	/// The fence after which the encoder may read the render's buffer, or `None`
	/// if it already may.
	///
	/// `finish()` only flushes the GL commands. The completion fence is handed
	/// over instead of polling `is_reached()` first: a freshly flushed GPU frame
	/// is almost never signaled yet, so polling burns an `eglClientWaitSync`
	/// syscall on every frame. Only a fence that cannot be exported is waited
	/// for here.
	fn render_completion(&mut self, sync: SyncPoint) -> Result<Option<OwnedFd>, NotRendered> {
		if !sync.contains_fence() {
			return Ok(None);
		}
		if let Some(fence) = sync.export() {
			self.stats.handed_over_fence();
			return Ok(Some(fence));
		}
		let started = Instant::now();
		let waited = sync.wait();
		self.stats.waited_for_render(started.elapsed());
		waited.map(|()| None).map_err(|e| {
			tracing::error!("Failed to wait for render fence: {e}; stopping capture");
			// Never publish or recycle a buffer whose GPU completion is unknown.
			self.capture_failed = true;
			NotRendered
		})
	}

	/// The presentation feedback of every surface the render presented.
	///
	/// Native Wayland clients can wait for it before submitting again, even when
	/// their buffers are composited rather than scanned out.
	fn composited_feedback(
		&self,
		states: Option<&RenderElementStates>,
		late_notification: bool,
	) -> OutputPresentationFeedback {
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		let Some(states) = states else {
			return feedback;
		};
		for window in self.space.elements() {
			window.take_presentation_feedback(
				&mut feedback,
				|surface, _| {
					(states.element_was_presented(surface)
						|| (late_notification && self.focus.notification.as_ref() == Some(window)))
					.then(|| self.output.clone())
				},
				|_, _| wp_presentation_feedback::Kind::empty(),
			);
		}
		feedback
	}
}
