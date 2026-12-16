//! Captures one frame: exports the application's buffer or composites the scene.

use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::compositor::capture::DirectReject;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{AsRenderElements, Element, Id};
use smithay::backend::renderer::{Bind, Renderer};
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::wayland::compositor;
use smithay::wayland::seat::WaylandFocus;
use std::sync::atomic::Ordering;

use super::MoonshineCompositor;
use super::elements::{OutputRenderElements, SceneRenderList, SceneTransform, place_element, visible_hdr_source};
use super::pacing::capture_source_time;
use super::scene::{SceneLayers, hidden_behind_focus};

impl MoonshineCompositor {
	fn record_capture_path(&mut self, path: &'static str) {
		if self.capture_path != Some(path) {
			tracing::debug!(capture_path = path, "Capture path changed");
			self.capture_path = Some(path);
		}
	}

	/// Capture for a refresh tick (`send_callbacks`) or a deferred slot.
	pub(super) fn render_and_export(&mut self, send_callbacks: bool) {
		// The previous composited frame's callbacks precede this capture's.
		self.finish_deferred_presentation();
		let send_callbacks = self.callbacks_due(send_callbacks);
		if self.log_stats && self.gpu_timer.has_pending() {
			self.gpu_timer.poll(&mut self.renderer);
		}
		// Runs on the tick after the destroy request, once Smithay has dropped
		// the buffer's `Dmabuf`; only entries whose `Dmabuf` is gone are freed.
		if std::mem::take(&mut self.gles_cache_stale)
			&& let Err(error) = self.renderer.cleanup_texture_cache()
		{
			tracing::warn!(%error, "Failed to release destroyed client buffers from the GLES import cache");
		}
		self.retired_buffer_pools
			.retain(|pool| !pool.iter().all(|slot| slot.consumed.load(Ordering::Acquire)));
		self.release_idle_capture_slots();
		if self
			.color_management
			.as_mut()
			.is_some_and(|cm| cm.refresh_color_state())
		{
			self.damage_tracker = OutputDamageTracker::from_output(&self.output);
			self.screen_dirty = true;
		}
		// Keep the Steam overlay z-ordered above the game while it is open.
		// Must run before the static-screen early return so the raise/lower
		// is detected as soon as the overlay window commits a frame.
		self.update_overlay_z_order();

		// A held cursor whose hide outlasted the hold disappears now.
		if self.cursor.settle(std::time::Instant::now()) {
			tracing::debug!("Cursor hidden");
			self.screen_dirty = true;
		}

		if self.cursor.reset_dead_surface() {
			tracing::debug!(
				visible = self.cursor.visible(),
				"Cursor surface destroyed; using active fallback"
			);
			self.screen_dirty = true;
		}

		// Detect cursor-only movement as a screen change.
		if self.cursor_position != self.last_cursor_position {
			self.screen_dirty = true;
			self.last_cursor_position = self.cursor_position;
			// Moved since the last capture; this capture shows it now.
			self.content_changed_at = Some(std::time::Instant::now());
		}

		// A static scene can mean the producer is waiting for wl_buffer.release.
		// Release completed holds and flush them before deciding to skip capture.
		let tick = crate::session::compositor::capture::prepare_capture_recycling(
			&mut self.held_scanout_buffers,
			&mut self.scanout_buffer_map,
			&mut self.consumed_flag_pool,
			4,
			self.screen_dirty,
			self.last_frame_sent_at.elapsed(),
			|| {
				if let Err(e) = self.display_handle.flush_clients() {
					tracing::error!("Failed to flush scanout buffer releases: {e}");
				}
			},
		);
		if self.log_stats {
			self.released_scanout_buffers += tick.released as u64;
		}
		if self.log_stats && self.last_resource_summary.elapsed() >= std::time::Duration::from_secs(5) {
			let busy_pool_buffers = self
				.buffer_pool
				.iter()
				.flatten()
				.filter(|slot| !slot.consumed.load(Ordering::Acquire))
				.count();
			let allocated_pool_buffers = self.buffer_pool.iter().flatten().count();
			let busy_scanout_buffers = self
				.held_scanout_buffers
				.iter()
				.filter(|(consumed, _, _)| !consumed.load(Ordering::Acquire))
				.count();
			let estimated_gpu_ms = self.gpu_timer.estimated_total_ms(self.composited_frames);
			let elapsed_secs = self.last_resource_summary.elapsed().as_secs_f64();
			tracing::info!(
				capture_path = ?self.capture_path, busy_pool_buffers, allocated_pool_buffers, busy_scanout_buffers,
				compositor_gpu_timer_supported = self.gpu_timer.supported(),
				compositor_gpu_samples = self.gpu_timer.samples, compositor_gpu_disjoint_events = self.gpu_timer.disjoint,
				compositor_gpu_ms_per_composited_capture = self.gpu_timer.mean_ms_per_composited_capture(),
				compositor_gpu_ms_per_captured_frame = (self.captured_frames != 0).then(|| estimated_gpu_ms.map(|ms| ms / self.captured_frames as f64)).flatten(),
				compositor_gpu_ms_per_second = (self.captured_frames != 0).then(|| estimated_gpu_ms.map(|ms| ms / elapsed_secs)).flatten(),
				captured_frames = self.captured_frames, pre_render_rejected = self.pre_render_rejected,
				stale_after_render = self.stale_after_render, direct_export_frames = self.direct_frames,
				late_cursor_frames = self.late_cursor_frames,
				late_notification_frames = self.late_notification_frames,
				composited_frames = self.composited_frames, capture_requested = self.frame_tx.requested(), capture_occupied = self.frame_tx.occupied(),
				render_fence_wait_us_per_composited_capture = (self.composited_frames != 0).then(|| self.render_wait.as_micros() as u64 / self.composited_frames),
				render_fence_wait_max_us = self.render_wait_max.as_micros() as u64,
				render_fence_handoffs = self.render_fence_handoffs,
				screen_dirty = self.screen_dirty,
				last_capture_age_ms = self.last_frame_sent_at.elapsed().as_millis() as u64,
				held_scanout_buffers = self.held_scanout_buffers.len(),
				scanout_buffer_map = self.scanout_buffer_map.len(),
				retired_buffer_pools = self.retired_buffer_pools.len(),
				released_scanout_buffers = self.released_scanout_buffers,
				"Video capture resources"
			);
			let c = self.cadence.take_summary();
			tracing::info!(
				capture_pacing = self.capture_pacing.as_str(),
				captures = c.captures,
				capture_interval_min_us = c.interval_us[0],
				capture_interval_p50_us = c.interval_us[1],
				capture_interval_p95_us = c.interval_us[2],
				capture_interval_p99_us = c.interval_us[3],
				capture_interval_max_us = c.interval_us[4],
				capture_lateness_p50_us = c.lateness_us[0],
				capture_lateness_p99_us = c.lateness_us[1],
				capture_lateness_max_us = c.lateness_us[2],
				refresh_captures = c.refresh,
				deferred_slot_captures = c.deferred,
				presentation_captures = c.presentation,
				heartbeat_captures = c.heartbeat,
				pending_captures = c.pending,
				content_age_p50_us = c.content_age_us[0],
				content_age_p99_us = c.content_age_us[1],
				content_age_max_us = c.content_age_us[2],
				same_slot_captures = c.same_slot,
				captures_without_new_commit = c.commits[0],
				captures_with_one_commit = c.commits[1],
				captures_with_two_commits = c.commits[2],
				captures_with_three_plus_commits = c.commits[3],
				game_surface_commits = c.source_commit_count,
				captures_without_new_game_commit = c.source_commits[0],
				captures_with_one_game_commit = c.source_commits[1],
				captures_with_two_game_commits = c.source_commits[2],
				captures_with_three_plus_game_commits = c.source_commits[3],
				game_commit_phase_p05_us = c.source_commit_phase_us[0],
				game_commit_phase_p50_us = c.source_commit_phase_us[1],
				game_commit_phase_p95_us = c.source_commit_phase_us[2],
				deferred_slots = c.deferred_slots,
				superseded_slots = c.superseded_slots,
				expired_slots = c.expired_slots,
				limited_flips = c.limited_flips,
				pending_flips = c.pending_flips,
				"Video capture cadence"
			);
			let r = self.direct_rejections;
			tracing::info!(
				direct_reject_forced_composition = r[0],
				direct_reject_cursor = r[1],
				direct_reject_overlay = r[2],
				direct_reject_notification = r[3],
				direct_reject_external_overlay = r[4],
				direct_reject_dropdown = r[5],
				direct_reject_decoration = r[6],
				direct_reject_scaling = r[7],
				direct_reject_fractional_scale = r[8],
				direct_reject_output_origin = r[9],
				direct_reject_not_opaque = r[10],
				direct_reject_surface_tree = r[11],
				direct_reject_transform = r[12],
				direct_reject_crop = r[13],
				direct_reject_size = r[14],
				direct_reject_no_surface = r[15],
				direct_reject_not_dmabuf = r[16],
				direct_reject_format = r[17],
				"Video direct-export rejections"
			);
			self.gpu_timer.reset_window();
			self.render_wait = std::time::Duration::ZERO;
			self.render_wait_max = std::time::Duration::ZERO;
			self.render_fence_handoffs = 0;
			self.captured_frames = 0;
			self.pre_render_rejected = 0;
			self.stale_after_render = 0;
			self.direct_frames = 0;
			self.late_cursor_frames = 0;
			self.late_notification_frames = 0;
			self.composited_frames = 0;
			self.direct_rejections = [0; DirectReject::COUNT];
			self.last_resource_summary = std::time::Instant::now();
			self.released_scanout_buffers = 0;
		}
		// Preserve the one-second keepalive for an actually static screen.
		if !tick.render {
			if send_callbacks {
				self.service_uncaptured_frame();
			}
			return;
		}

		let Some(credit) = self.frame_tx.try_acquire() else {
			if send_callbacks {
				if self.capture_pacing == crate::session::capture::CapturePacing::Vrr {
					// Demand captures the newest scene once the consumer is
					// ready; the flip's frame callbacks are not withheld.
					self.vrr_capture_pending = true;
					if self.log_stats {
						self.pre_render_rejected += 1;
						self.cadence.pending_flips += 1;
					}
				} else {
					// The consumer may still accept this slot's content before
					// any client commits again; it never gets a second slot.
					self.capture_schedule
						.defer(self.capture_deadline, self.commit_generation);
					if self.log_stats {
						self.pre_render_rejected += 1;
						self.cadence.deferred_slots += 1;
					}
				}
				self.service_uncaptured_frame();
			}
			return;
		};
		let mut credit = Some(credit);

		// Try direct scanout: bypass compositor rendering when a single
		// fullscreen DMA-BUF surface covers the entire output. This avoids
		// the compositor's GLES blit, which otherwise competes with the
		// game on the gfx queue and inflates per-frame encode latency at
		// GPU saturation.
		//
		// Direct scanout bypasses GLES, so skip it while an actually-drawn
		// cursor (not client-hidden) needs compositing.
		//
		// A visible cursor alone does not force composition when the consumer
		// composites overlays itself (late composition): the scene without the
		// cursor must still be directly exportable and the cursor image must be
		// representable 1:1; otherwise GLES draws it as before.
		// The same holds for a Steam notification (a small window above the
		// game), composited as the layer below the cursor.
		let cursor_presented = self.cursor.presented(std::time::Instant::now()).cloned();
		let direct = match self.direct_scanout_source(cursor_presented.is_some()) {
			Ok(source) => Ok((source, Default::default(), None)),
			Err(DirectReject::Cursor | DirectReject::Notification)
				if self.frame_tx.overlay_caps() != crate::session::compositor::admission::OverlayCaps::NONE =>
			{
				let caps = self.frame_tx.overlay_caps();
				self.late_layers(cursor_presented.as_ref(), caps)
					.and_then(|(source, layers, hold)| {
						if caps.draws(&layers) {
							Ok((source, layers, hold))
						} else if layers[0]
							.as_ref()
							.is_some_and(|l| !caps.draws(&[Some(l.clone()), None]))
						{
							Err(DirectReject::Notification)
						} else {
							Err(DirectReject::Cursor)
						}
					})
			},
			Err(reason) => Err(reason),
		};
		let composition_reason = match direct {
			Err(reason) => reason,
			Ok((source, layers, hold)) => {
				let late_notification = layers[0].is_some();
				let late_cursor = layers[1].is_some();
				match self.try_direct_scanout(&mut credit, send_callbacks, source, layers, hold) {
					Ok(()) => {
						self.record_capture_path(if late_notification || late_cursor {
							"direct+late"
						} else {
							"direct"
						});
						if self.log_stats {
							self.late_cursor_frames += u64::from(late_cursor);
							self.late_notification_frames += u64::from(late_notification);
						}
						return;
					},
					Err(reason) => reason,
				}
			},
		};
		if self.log_stats {
			self.direct_rejections[composition_reason as usize] += 1;
		}

		let Some(idx) = self.acquire_capture_slot() else {
			// Every slot is still read by the encoder (or none could be
			// allocated): skip the frame rather than overwrite its content.
			if self.capture_pacing == crate::session::capture::CapturePacing::Vrr {
				self.vrr_capture_pending = true;
			}
			if send_callbacks {
				self.service_uncaptured_frame();
			}
			return;
		};

		self.record_capture_path("composited");

		let slot = self.buffer_pool[idx].as_mut().expect("acquired capture slot");
		// Mark the buffer as in-use before rendering.
		slot.consumed.store(false, Ordering::Release);
		slot.last_used = std::time::Instant::now();

		// Clone the consumed flag before the mutable borrow on the dmabuf
		// so we can signal the encoder later without conflicting borrows.
		let consumed = slot.consumed.clone();

		// Pre-build the ExportedFrame planes (fd duplication) BEFORE the
		// mutable borrow from renderer.bind(). This avoids a borrow
		// conflict: the framebuffer holds a mutable ref to the dmabuf,
		// and export_dmabuf would need an immutable ref to the same dmabuf.
		let source_surface = if self.hdr {
			self.focused_window
				.as_ref()
				.filter(|window| self.space.elements().any(|w| w == *window))
				.and_then(|window| window.wl_surface().map(|s| s.into_owned()))
		} else {
			None
		};
		let mut exported_frame = ExportedFrame::from_dmabuf(
			&self.buffer_pool[idx].as_ref().expect("acquired capture slot").dmabuf,
			idx,
			consumed.clone(),
			FrameColorSpace::Srgb,
			None,
		);

		// Composition must consume part of the capture-to-send pacing window.
		// Preserve this origin when created_at is updated after the fence wait.
		exported_frame.composition_started_at = Some(std::time::Instant::now());
		exported_frame.origin = crate::session::compositor::frame::CaptureOrigin {
			path: crate::session::compositor::frame::CapturePath::Composited,
			composition_reason: Some(composition_reason),
		};

		// Compute the output scaling before binding the framebuffer, which
		// borrows `self` mutably. Steam overlays and external overlays have
		// their own transforms; every other window shares the focus window's.
		let base_transform = self.compute_output_scale();
		let layer_transforms = [
			self.overlay_window.as_ref(),
			self.notification_window.as_ref(),
			self.external_overlay_window.as_ref(),
		]
		.map(|window| {
			let transform = window.and_then(|w| self.layer_output_scale(w));
			(window, transform)
		});
		let cursor_transform = self.input_output_scale();
		let has_transforms = base_transform.is_some()
			|| cursor_transform.is_some()
			|| layer_transforms.iter().any(|(_, transform)| transform.is_some());

		// Select the sampler filter only when it changes (linear by default).
		let filter = self.upscale_filter;
		if self.applied_upscale_filter != Some(filter) {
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

		// Cursor lifetime is handled before scanout/static-screen decisions.
		let cursor_status = self
			.cursor
			.presented(std::time::Instant::now())
			.cloned()
			.unwrap_or(CursorImageStatus::Hidden);

		if self.log_stats {
			self.gpu_timer.begin(&mut self.renderer);
		}
		// Bind the pre-allocated Dmabuf as a render target.
		let mut framebuffer = match self
			.renderer
			.bind(&mut self.buffer_pool[idx].as_mut().expect("acquired capture slot").dmabuf)
		{
			Ok(fb) => fb,
			Err(e) => {
				self.gpu_timer.end(&mut self.renderer);
				tracing::error!("Failed to bind Dmabuf for rendering: {e}");
				consumed.store(true, Ordering::Release);
				return;
			},
		};

		self.pointer_element.set_status(cursor_status.clone());

		let cursor_hotspot = if let CursorImageStatus::Surface(ref surface) = cursor_status {
			compositor::with_states(surface, |states| {
				states
					.data_map
					.get::<std::sync::Mutex<CursorImageAttributes>>()
					.and_then(|m| m.lock().ok())
					.map(|attrs| attrs.hotspot)
					.unwrap_or_else(|| (0, 0).into())
			})
		} else {
			(0, 0).into()
		};

		let scale = smithay::utils::Scale::from(self.output.current_scale().fractional_scale());
		let cursor_pos = self.cursor_position;
		let cursor_elements: Vec<OutputRenderElements> = self.pointer_element.render_elements(
			&mut self.renderer,
			(cursor_pos - cursor_hotspot.to_f64()).to_physical(scale).to_i32_round(),
			scale,
			1.0,
		);

		// Combine elements in front-to-back order: cursor first (on top), then space.
		// The cursor follows the transform of the window it points into.
		let layers = SceneLayers {
			decorations: &self.decoration_windows,
			upper: [
				self.override_underlay_window.as_ref(),
				self.override_window.as_ref(),
				self.overlay_window.as_ref(),
				self.notification_window.as_ref(),
				self.external_overlay_window.as_ref(),
			],
		};
		let game_focus = self
			.focused_window
			.as_ref()
			.filter(|focus| self.window_metadata.get(*focus).is_some_and(|m| !m.is_steam()));
		let opacity = |window: &smithay::desktop::Window| {
			let meta = self.window_metadata.get(window);
			if hidden_behind_focus(window, meta, game_focus, self.input_focus_window.as_ref()) {
				return 0.0;
			}
			meta.map(|m| m.opacity as f32 / 255.0).unwrap_or(1.0)
		};

		let mut elements = if has_transforms {
			let mut elements: Vec<(OutputRenderElements, Option<SceneTransform>)> =
				cursor_elements.into_iter().map(|e| (e, cursor_transform)).collect();
			Self::scene_render_elements(
				&mut self.renderer,
				&self.space,
				&self.output,
				layers,
				opacity,
				|e, window| {
					let transform = layer_transforms
						.iter()
						.find(|(layer, _)| *layer == Some(window))
						.map_or(base_transform, |(_, transform)| *transform);
					elements.push((OutputRenderElements::Space(e, None), transform));
				},
			);
			SceneRenderList::Scaled(elements)
		} else {
			let mut elements: Vec<OutputRenderElements> = cursor_elements;
			Self::scene_render_elements(
				&mut self.renderer,
				&self.space,
				&self.output,
				layers,
				opacity,
				|e, _| elements.push(OutputRenderElements::Space(e, None)),
			);
			SceneRenderList::Unscaled(elements)
		};

		// Only an HDR stream composes into PQ. An SDR stream converts a game's
		// HDR declaration back to sRGB here; direct export refuses that case
		// (`ForcedComposition`) because composition is the conversion.
		let hdr_source = source_surface.as_ref().filter(|_| self.hdr).and_then(|root| {
			let cm = self.color_management.as_ref()?;
			let hdr_surface = |id: &Id| cm.hdr_element_surface(id, root);
			let bounds = smithay::utils::Rectangle::from_size((self.width as i32, self.height as i32).into());
			match &elements {
				SceneRenderList::Unscaled(list) => visible_hdr_source(list.iter(), hdr_surface, scale, bounds),
				SceneRenderList::Scaled(list) => {
					let placed = list.iter().map(|(e, transform)| place_element(e, *transform, scale.x));
					visible_hdr_source(placed, hdr_surface, scale, bounds)
				},
			}
		});
		exported_frame.color_space = if hdr_source.is_some() {
			FrameColorSpace::Bt2020Pq
		} else {
			FrameColorSpace::Srgb
		};
		// A focus or stacking change can switch the shaders for untouched
		// surfaces without a new color declaration or any surface damage.
		if self.composition_color_space != exported_frame.color_space {
			self.buffer_last_rendered_at.fill(None);
			self.composition_color_space = exported_frame.color_space;
		}
		exported_frame.hdr_metadata = hdr_source
			.as_ref()
			.and_then(|s| self.color_management.as_ref()?.surface_hdr_metadata(s));
		elements.for_each_element_mut(|element| {
			let source = self
				.color_management
				.as_ref()
				.map(|cm| cm.element_encoding(element.id()))
				.unwrap_or(0);
			let program = self.color_shaders.program(source, exported_frame.color_space);
			match element {
				OutputRenderElements::Space(_, p) | OutputRenderElements::Pointer(_, p) => *p = program,
			}
		});

		if tracing::enabled!(tracing::Level::TRACE) {
			let num_space_elements = self.space.elements().count();
			tracing::trace!(
				num_space_elements,
				num_render_elements = elements.len(),
				"Rendering frame"
			);
		}

		// Compute the buffer age for partial damage tracking.
		// Age = number of render_output calls since this buffer was last rendered to.
		// `None` (first use) → 0 → full redraw (contents undefined).
		let buffer_age = self.buffer_last_rendered_at[idx]
			.map(|last| self.render_count - last)
			.unwrap_or(0);

		let render_result = match elements {
			SceneRenderList::Scaled(elements) => {
				let scaled: Vec<_> = elements
					.into_iter()
					.map(|(element, transform)| place_element(element, transform, scale.x))
					.collect();
				// The relocation wrapper does not offset damage regions, so redraw
				// the whole output while a scale/offset transform is active.
				self.damage_tracker.render_output(
					&mut self.renderer,
					&mut framebuffer,
					0,
					&scaled,
					[0.0, 0.0, 0.0, 1.0], // black clear color
				)
			},
			SceneRenderList::Unscaled(elements) => {
				self.damage_tracker.render_output(
					&mut self.renderer,
					&mut framebuffer,
					buffer_age,
					&elements,
					[0.0, 0.0, 0.0, 1.0], // black clear color
				)
			},
		};

		// Update the buffer's render count for future age calculations.
		self.buffer_last_rendered_at[idx] = Some(self.render_count);
		self.render_count += 1;

		let (sync, no_mode) = match &render_result {
			Ok(r) => (r.sync.clone(), false),
			Err(smithay::backend::renderer::damage::Error::OutputNoMode(_)) => {
				(smithay::backend::renderer::sync::SyncPoint::signaled(), true)
			},
			Err(e) => {
				drop(framebuffer);
				self.gpu_timer.end(&mut self.renderer);
				tracing::error!("Failed to render output: {e}; stopping capture");
				// A partial submission may still write this buffer.
				self.capture_failed = true;
				return;
			},
		};

		// Drop framebuffer before sending, to release the mutable borrow on dmabuf.
		drop(framebuffer);
		self.gpu_timer.end(&mut self.renderer);

		// The encoder must not read the buffer before the render completed
		// (`finish()` only flushes the GL commands). Hand it the render's
		// completion fence directly instead of polling `is_reached()` first
		// (a freshly flushed GPU frame is almost never signaled yet, so polling
		// burns an `eglClientWaitSync` syscall on every frame). Only a fence
		// that cannot be exported is still waited for here.
		let ready = if no_mode { None } else { sync.export() };
		if !no_mode && ready.is_none() {
			let wait_started = std::time::Instant::now();
			let waited = sync.wait();
			if self.log_stats {
				let wait = wait_started.elapsed();
				self.render_wait += wait;
				self.render_wait_max = self.render_wait_max.max(wait);
			}
			if let Err(e) = waited {
				tracing::error!("Failed to wait for render fence: {e}; stopping capture");
				// Never publish or recycle a buffer whose GPU completion is unknown.
				self.capture_failed = true;
				return;
			}
		} else if ready.is_some() && self.log_stats {
			self.render_fence_handoffs += 1;
		}

		// The ExportedFrame was built before renderer.bind() (borrow
		// workaround), so its timestamp predates the render submission.
		let mut exported_frame = exported_frame;
		exported_frame.created_at = std::time::Instant::now();
		let presentation_fence = ready.as_ref().and_then(|fence| fence.try_clone().ok());
		exported_frame.ready = ready;

		let mut published_at = None;
		// Send the pre-built frame to the encoder.
		// The rendering happened after export_dmabuf duplicated the fds,
		// but the fds reference the same DMA-BUF — the encoder will see
		// the freshly rendered content.
		let source_time = capture_source_time(
			self.capture_pacing,
			self.capture_deadline,
			self.content_changed_at,
			std::time::Instant::now(),
		);
		exported_frame.source_time = source_time;
		exported_frame.vrr_capture = self.capture_pacing == crate::session::capture::CapturePacing::Vrr;
		match self
			.frame_tx
			.try_send(exported_frame, credit.take().expect("capture credit"))
		{
			Err(crate::session::compositor::admission::CaptureSendError::Disconnected) => {
				consumed.store(true, Ordering::Release);
				tracing::debug!("Frame channel disconnected, compositor stopping.");
			},
			Err(crate::session::compositor::admission::CaptureSendError::Full) => {
				// Channel full (only possible during epoch reset) — release the
				// buffer. A render still pending is ordered before any later
				// render into the slot on this GL context.
				if self.log_stats {
					self.stale_after_render += 1;
				}
				consumed.store(true, Ordering::Release);
			},
			Ok(()) => {
				// Frame accepted — reset dirty tracking.
				if self.log_stats {
					self.captured_frames += 1;
					self.composited_frames += 1;
				}
				// Recorded after the last use of `render_result`, which
				// borrows the bound buffer.
				published_at = Some(std::time::Instant::now());
			},
		}

		// Native Wayland clients can wait for presentation feedback before
		// submitting again, even when their buffers are composited rather than scanned out.
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		if let Ok(result) = &render_result {
			for window in self.space.elements() {
				window.take_presentation_feedback(
					&mut feedback,
					|surface, _| {
						result
							.states
							.element_was_presented(surface)
							.then(|| self.output.clone())
					},
					|_, _| {
						smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty()
					},
				);
			}
		}
		// Frame callbacks and feedback go out once the render finished, as when
		// this thread waited for it: sent earlier, they let the client's next
		// frame reach the GPU ahead of this render and delay the capture.
		drop(render_result);
		match presentation_fence {
			Some(fence) => self.defer_presentation(fence, feedback, send_callbacks),
			None => self.present(feedback, send_callbacks),
		}
		if let Some(at) = published_at {
			self.capture_published(at, source_time);
		}
	}
}
