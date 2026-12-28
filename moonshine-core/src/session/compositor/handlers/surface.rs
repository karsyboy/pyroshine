//! Surface commits and client buffers.

use crate::session::compositor::state::{ClientState, MoonshineCompositor};
use smithay::backend::allocator::Buffer;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::ImportDma;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::delegate_dispatch2;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState, is_sync_subsurface};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::xwayland_shell::{XWAYLAND_SHELL_ROLE, XWaylandShellCachedState};
use smithay::xwayland::XWaylandClientData;

use std::sync::OnceLock;

use super::geometry::{centered_location, output_size_nudge_due};
use super::limits;

// -- Buffer Handler --

impl BufferHandler for MoonshineCompositor {
	fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {
		self.gles_cache_stale = true;
	}
}

// -- SHM Handler --

impl ShmHandler for MoonshineCompositor {
	fn shm_state(&self) -> &ShmState {
		&self.shm_state
	}
}

// -- Compositor Handler --

// xwayland_surface_v1.set_serial is a one-time request per wl_surface.
// Smithay 0ff0098 copies it into current state but also leaves it pending,
// registering another destruction hook on every subsequent buffer commit.
// Keep the applied serial for X11Relatable even when a later commit merges
// an empty pending state. The XWM's lookup for a late X11 message stays intact.
pub(super) struct XWaylandSerial(u64);

fn finish_xwayland_serial(
	cache: &mut smithay::wayland::compositor::CachedState<XWaylandShellCachedState>,
	data: &smithay::utils::user_data::UserDataMap,
) {
	if let Some(serial) = cache.current().serial {
		data.get_or_insert(|| XWaylandSerial(serial));
		// A blocked commit can still be waiting for its buffer fence.
		if cache.pending().serial == Some(serial) {
			cache.pending().serial = None;
		}
	} else if let Some(serial) = data.get::<XWaylandSerial>() {
		cache.current().serial = Some(serial.0);
	}
}

/// Whether this commit applies a new or removed buffer anywhere in the
/// surface tree (including synchronized subsurfaces applied with their
/// parent). Must run before `on_commit_buffer_handler` consumes the buffers.
fn surface_tree_buffer_changed(surface: &WlSurface) -> bool {
	use smithay::wayland::compositor::{SurfaceAttributes, TraversalAction, with_surface_tree_upward};
	let changed = std::cell::Cell::new(false);
	with_surface_tree_upward(
		surface,
		(),
		|_, _, _| TraversalAction::DoChildren(()),
		|_, states, _| {
			if states
				.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.buffer
				.is_some()
			{
				changed.set(true);
			}
		},
		|_, _, _| !changed.get(),
	);
	changed.get()
}

/// Apply a commit only once the GPU has finished writing its new DMA-BUF.
///
/// Wayland clients commit right after submitting rendering, before the GPU
/// executes it. Latching such a buffer immediately makes every consumer wait
/// on its implicit fence: GLES composition stalls the compositor thread and
/// direct export stalls the encoder until the frame finishes rendering. A
/// GPU-bound game keeps one or two frames queued, so the stream ran at a
/// fraction of the refresh rate. The blocker defers this surface's commit
/// (and its frame callbacks) until the buffer is readable, so captures always
/// latch the newest *completed* frame — the behavior of Smithay's Anvil,
/// Mutter and KWin. `MOONSHINE_DISABLE_READY_LATCH=1` restores immediate
/// latching for diagnosis.
fn latch_when_ready(surface: &WlSurface) {
	use smithay::wayland::compositor::{
		BufferAssignment, SurfaceAttributes, add_blocker, add_pre_commit_hook, with_states,
	};
	static DISABLED: OnceLock<bool> = OnceLock::new();
	if *DISABLED.get_or_init(|| std::env::var_os("MOONSHINE_DISABLE_READY_LATCH").is_some_and(|v| v == "1")) {
		return;
	}
	add_pre_commit_hook::<MoonshineCompositor, _>(surface, |state, _display, surface| {
		let dmabuf = with_states(surface, |data| {
			data.cached_state
				.get::<SurfaceAttributes>()
				.pending()
				.buffer
				.as_ref()
				.and_then(|assignment| match assignment {
					BufferAssignment::NewBuffer(buffer) => smithay::wayland::dmabuf::get_dmabuf(buffer).cloned().ok(),
					_ => None,
				})
		});
		let Some(dmabuf) = dmabuf else {
			return;
		};
		// An already-signalled buffer yields a source that fires immediately.
		let Ok((blocker, source)) = dmabuf.generate_blocker(smithay::reexports::calloop::Interest::READ) else {
			return;
		};
		let Some(client) = surface.client() else {
			return;
		};
		let registered = state.handle.insert_source(source, move |_, _, state| {
			let display = state.display_handle.clone();
			state.client_compositor_state(&client).blocker_cleared(state, &display);
			Ok(())
		});
		if registered.is_ok() {
			add_blocker(surface, blocker);
		}
	});
}

impl CompositorHandler for MoonshineCompositor {
	fn compositor_state(&mut self) -> &mut CompositorState {
		&mut self.compositor_state
	}

	fn client_compositor_state<'a>(
		&self,
		client: &'a smithay::reexports::wayland_server::Client,
	) -> &'a CompositorClientState {
		// XWayland clients use XWaylandClientData; regular Wayland
		// clients use our ClientState. Try both.
		if let Some(state) = client.get_data::<ClientState>() {
			return &state.compositor_state;
		}
		if let Some(state) = client.get_data::<XWaylandClientData>() {
			return &state.compositor_state;
		}
		unreachable!("Client has neither ClientState nor XWaylandClientData");
	}

	fn new_surface(&mut self, surface: &WlSurface) {
		if self.surfaces.admit(surface) {
			latch_when_ready(surface);
			limits::bound_opaque_region::<Self>(surface);
		}
	}

	fn new_subsurface(&mut self, surface: &WlSurface, _parent: &WlSurface) {
		limits::admit_subsurface(surface);
	}

	fn commit(&mut self, surface: &WlSurface) {
		smithay::wayland::compositor::with_states(surface, |states| {
			if states.role == Some(XWAYLAND_SHELL_ROLE) {
				finish_xwayland_serial(
					&mut states.cached_state.get::<XWaylandShellCachedState>(),
					&states.data_map,
				);
			}
		});

		// Mark the screen as dirty so the next timer tick renders and sends a frame.
		// A pointer that the client draws is in no frame.
		let in_frames = !self.is_separate_cursor(surface);
		if in_frames {
			self.screen_dirty = true;
			self.pacing.commit_generation = self.pacing.commit_generation.wrapping_add(1);
		}
		// Commits are applied once their buffer is readable (`latch_when_ready`),
		// so this is the moment new content became presentable. Only a new (or
		// removed) buffer is new content: frame-callback-only or subsurface
		// state commits must not open a VRR flip of the old scene.
		let new_content = in_frames && !is_sync_subsurface(surface) && surface_tree_buffer_changed(surface);
		if new_content {
			self.note_content_change(std::time::Instant::now());
		}
		// The application's frames may arrive on a desynchronized subsurface
		// (Wine's swapchain) rather than on the shell surface itself.
		if let Some(focus) = self.focus.window.as_ref().and_then(|window| window.wl_surface())
			&& (&*focus == surface
				|| (!is_sync_subsurface(surface) && smithay::wayland::compositor::get_parent(surface).is_some() && {
					let mut root = surface.clone();
					while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
						root = parent;
					}
					root == *focus
				})) {
			self.note_source_commit();
			if new_content {
				self.pacing.game_latched(std::time::Instant::now());
				self.frame_tx.note_source_frame();
			}
		}

		// Whether this surface already had a buffer before this commit, to
		// detect its first presentation below.
		let had_buffer =
			smithay::backend::renderer::utils::with_renderer_surface_state(surface, |st| st.buffer().is_some())
				.unwrap_or(false);

		// Initialize RendererSurfaceState for this surface so that
		// space_render_elements can produce render elements from the
		// attached buffer. Without this call surfaces appear bufferless
		// and the rendered frame is always blank.
		on_commit_buffer_handler::<Self>(surface);

		// Ensure the surface is not a pending sync subsurface.
		if is_sync_subsurface(surface) {
			return;
		}

		// Re-evaluate focus when a window presents its first buffer, or the
		// focus-ready gate would exclude it forever (keyboard goes nowhere).
		if !had_buffer
			&& smithay::backend::renderer::utils::with_renderer_surface_state(surface, |st| st.buffer().is_some())
				.unwrap_or(false)
			&& (self
				.space
				.elements()
				.any(|w| w.wl_surface().is_some_and(|s| &*s == surface)))
		{
			self.reevaluate_focus();
		}

		// If the surface is a toplevel, refresh the space.
		if let Some(window) = self.find_window_by_surface(surface) {
			window.on_commit();

			// wlroots' wayland backend drops the size from the initial
			// configure (output not enabled yet); re-send it once the client
			// has settled on another size so nested compositors adopt the
			// session size. Only once per mismatched size: Wine's Wayland
			// driver ignores a size without maximized/fullscreen/tiled/resizing
			// state but acks and commits, so re-sending on every commit loops.
			let output_size = self.output_rect().size;
			if let Some(toplevel) = window.toplevel()
				&& output_size_nudge_due(toplevel, window.geometry().size, output_size)
			{
				toplevel.with_pending_state(|state| {
					state.size = Some(output_size);
				});
				toplevel.send_configure();
			}

			// A native toplevel cannot place itself, so one that keeps a size
			// below the output (a windowed Wine game or dialog) is centered,
			// as Wine centers an X11 one, with black around it. Remapping
			// raises it, so only a changed place is mapped.
			let size = window.geometry().size;
			if !size.is_empty() && window.toplevel().is_some_and(|toplevel| toplevel.parent().is_none()) {
				let location = centered_location(size, self.output_rect());
				if self.space.element_location(&window) != Some(location) {
					self.space.map_element(window.clone(), location, false);
					self.overlay_dirty = true;
					self.focus.state.mark_dirty();
				}
			}

			// Damage sequence tracking (Task 2.1):
			// Increment damage_sequence for game windows (app_id != 0).
			// Only trigger focus dirty on window MAP, not on every commit,
			// to avoid focus jumping. We check if this window was just mapped
			// by comparing against the focused window's damage_sequence.
			if let Some(meta) = self.window_metadata.get_mut(&window) {
				if meta.has_game_id() {
					self.damage_sequence_counter += 1;
					meta.damage_sequence = self.damage_sequence_counter;
				}
				// The window we wanted to focus has now drawn: re-run focus so
				// the present can switch to it.
				if meta.outdated_interactive_focus {
					meta.outdated_interactive_focus = false;
					self.focus.state.mark_dirty();
				}
			}
		}

		// Handle popup commits.
		self.popups_commit(surface);
	}

	fn destroyed(&mut self, surface: &WlSurface) {
		tracing::debug!(surface_id = ?surface.id(), "surface destroyed");
		self.surfaces.destroyed();
		self.popups.cleanup();
		self.screen_dirty = true;
		if self.cursor.surface_destroyed(surface) {
			tracing::debug!(
				visible = self.cursor.visible(),
				"Cursor surface destroyed; using active fallback"
			);
		}
		if let Some(cm) = &mut self.color_management {
			cm.surface_destroyed(surface);
		}
	}
}

impl MoonshineCompositor {
	fn popups_commit(&mut self, surface: &WlSurface) {
		self.popups.commit(surface);
		if let Some(smithay::desktop::PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
			&& !popup.is_initial_configure_sent()
		{
			let _ = popup.send_configure();
		}
	}
}

delegate_dispatch2!(MoonshineCompositor);

// -- DMA-BUF Handler --

impl DmabufHandler for MoonshineCompositor {
	fn dmabuf_state(&mut self) -> &mut DmabufState {
		&mut self.dmabuf_state
	}

	fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
		let format = dmabuf.format();
		tracing::debug!(
			client_fourcc = format!("0x{:08X} ({:?})", format.code as u32, format.code),
			num_planes = dmabuf.num_planes(),
			render_format = ?self.capture_format(),
			"Client DMA-BUF import"
		);
		if self.renderer.import_dmabuf(&dmabuf, None).is_ok() {
			tracing::debug!("DMA-BUF import successful");
			let _ = notifier.successful::<MoonshineCompositor>();
		} else {
			tracing::warn!("DMA-BUF import failed");
			notifier.failed();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn xwayland_serial_is_consumed_once_and_stays_available_for_window_matching() {
		use smithay::reexports::wayland_server::Display;
		use smithay::wayland::compositor::{Cacheable, CachedState};

		let display = Display::<()>::new().unwrap();
		let handle = display.handle();
		for serial in [1, u64::MAX] {
			let data = smithay::utils::user_data::UserDataMap::new();
			let mut cache = CachedState::<smithay::wayland::xwayland_shell::XWaylandShellCachedState>::default();
			cache.pending().serial = Some(serial);
			// An older commit finishes while the one carrying the serial is blocked.
			finish_xwayland_serial(&mut cache, &data);
			assert_eq!(cache.pending().serial, Some(serial));
			assert_eq!(cache.current().serial, None);
			let mut requests = 0;
			for _ in 0..10_000 {
				if cache.pending().serial.is_some() {
					requests += 1;
				}
				let committed = cache.pending().commit(&handle);
				committed.merge_into(cache.current(), &handle);
				finish_xwayland_serial(&mut cache, &data);
				assert_eq!(cache.current().serial, Some(serial));
			}
			assert_eq!(requests, 1);
		}
	}
}
