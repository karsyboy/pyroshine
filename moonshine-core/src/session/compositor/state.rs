//! Compositor state and Smithay protocol handler implementations.
//!
//! `MoonshineCompositor` is the central state struct for the headless compositor.
//! All Smithay `delegate_*!` macros target this struct.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use smithay::backend::allocator::gbm::GbmAllocator;
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::renderer::ImportDma;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::CommitCounter;
use std::collections::HashMap;

use smithay::desktop::Space;
use smithay::input::keyboard::XkbConfig;
use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait};
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode, Output};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Clock, Logical, Monotonic, Point};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::tablet_manager::TabletManagerState;
use smithay::wayland::xdg_activation::XdgActivationState;
use smithay::wayland::xwayland_shell::XWaylandShellState;
use smithay::xwayland::X11Wm;

use super::KeyboardConfig;
use super::capture::DirectReject;
use crate::session::capture::frame::FrameColorSpace;
use crate::session::compositor::cursor::{self, PointerElement};

mod buffers;
mod direct;
mod elements;
mod export;
mod output_scale;
mod overlays;
mod pacing;
mod presentation;
mod processes;
mod scene;

pub(crate) use self::buffers::GbmBufferSlot;
use self::buffers::{BUFFER_POOL_SIZE, allocate_capture_slot, dmabuf_feedback};
use self::direct::SurfaceTreeReport;
use self::pacing::refresh_interval_for;
use self::presentation::DeferredPresentation;

/// Central compositor state for Moonshine's headless compositor.
///
/// Runs on a dedicated calloop thread. All Smithay delegate_*! macros
/// target this struct. No physical display — frames are rendered to
/// GBM buffers and exported to the video encoder.
#[allow(dead_code)]
pub(crate) struct MoonshineCompositor {
	// -- Wayland plumbing --
	pub display_handle: DisplayHandle,
	pub compositor_state: CompositorState,
	pub shm_state: ShmState,
	pub xdg_shell_state: XdgShellState,
	pub seat_state: SeatState<Self>,
	pub output_manager_state: OutputManagerState,
	pub data_device_state: DataDeviceState,
	/// Wayland `xdg-activation` state, the Wayland analog of X11's
	/// `_NET_ACTIVE_WINDOW`: clients request focus through it.
	pub activation_state: XdgActivationState,
	/// Solid-color buffers used by nested compositors such as KWin.
	pub single_pixel_buffer_state: SinglePixelBufferState,

	// -- Rendering --
	pub output: Output,
	pub damage_tracker: OutputDamageTracker,
	pub allocator: GbmAllocator<std::fs::File>,
	pub renderer: GlesRenderer,
	color_shaders: super::color_render::ColorShaders,

	// -- DMA-BUF --
	pub dmabuf_state: DmabufState,
	pub dmabuf_global: DmabufGlobal,

	// -- Frame relay to encoder --
	pub frame_tx: super::admission::CaptureSender,
	pub(super) capture_failed: bool,
	/// Deadline of the refresh slot being serviced. The refresh timer is the
	/// only capture clock: callbacks and capture opportunities share it.
	pub(super) next_refresh_at: std::time::Instant,
	/// Refresh deadline sampled by the capture currently being attempted.
	capture_deadline: std::time::Instant,
	capture_schedule: super::capture::CaptureSchedule,
	cadence: super::capture::CaptureCadence,
	/// Incremented by every client surface commit. A deferred slot may only be
	/// completed while it is unchanged, i.e. before any client answers the
	/// slot's frame callbacks with newer content.
	pub(super) commit_generation: u64,
	/// Commits of the focused application surface, for cadence
	/// diagnostics only.
	pub(super) source_commit_generation: u64,
	/// Fixed refresh-slot capture, or presentation-driven capture for a client
	/// that requested VRR presentation (see [`crate::session::capture::CapturePacing`]).
	pub(super) capture_pacing: crate::session::capture::CapturePacing,
	/// The trigger of the capture currently being attempted.
	capture_trigger: super::capture::CaptureTrigger,
	/// VRR pacing: limits flips (capture opportunity plus frame callbacks) to
	/// the negotiated rate.
	flip_limiter: super::capture::PresentationLimiter,
	/// VRR pacing: last flip, the reference for the idle heartbeat.
	pub(super) last_flip_at: Option<std::time::Instant>,
	/// VRR pacing: an idle callback will run the requested flip.
	flip_scheduled: bool,
	/// VRR pacing: a flip postponed by the limiter is waiting on this timer.
	flip_timer: Option<smithay::reexports::calloop::RegistrationToken>,
	/// VRR pacing: when the oldest unserved flip was requested.
	flip_requested_at: Option<std::time::Instant>,
	/// VRR pacing: a flip had no consumer credit; demand captures the newest scene.
	vrr_capture_pending: bool,
	/// Latch time of the newest content change not yet captured. VRR captures
	/// are stamped with it, so the RTP timeline follows the source cadence.
	content_changed_at: Option<std::time::Instant>,

	// -- Input --
	pub seat: Seat<Self>,
	pub(super) input_sources: super::input::InputSources,
	/// Clipboard text queued by `TypeText` events, typed in bounded batches on
	/// successive frame ticks. See [`crate::session::compositor::input`].
	pub pending_text: String,
	/// Steam's on-screen keyboard text (gamescope input-method protocol).
	pub input_method: super::input_method::InputMethodState,

	// -- Cursor --
	pub cursor_position: Point<f64, Logical>,
	pub cursor: super::cursor::CursorState,
	pub pointer_element: PointerElement,
	/// The default cursor's texels for late composition.
	default_cursor_overlay: Arc<super::frame::OverlayImage>,
	/// Last client cursor buffer copied for late composition, keyed by its
	/// surface and commit so unchanged cursors are not copied again.
	client_cursor_overlay: Option<(
		smithay::reexports::wayland_server::backend::ObjectId,
		CommitCounter,
		Arc<super::frame::OverlayImage>,
	)>,
	late_cursor_frames: u64,
	/// Last `wl_shm` notification copied for late composition.
	notification_pixels: Option<(
		smithay::reexports::wayland_server::backend::ObjectId,
		CommitCounter,
		Arc<super::frame::OverlayImage>,
	)>,
	late_notification_frames: u64,
    pub capture_mode: super::CaptureMode,
    capture_path: Option<&'static str>,
	last_resource_summary: std::time::Instant,
	pub(super) log_stats: bool,
	released_scanout_buffers: u64,
	captured_frames: u64,
	pre_render_rejected: u64,
	stale_after_render: u64,
	direct_frames: u64,
	composited_frames: u64,
	/// CPU time this thread spent waiting for composited renders to complete
	/// (review 2026-10-05 PERF-003): total and longest in the window.
	render_wait: std::time::Duration,
	render_wait_max: std::time::Duration,
	/// Composited captures handed over with their render fence instead of
	/// waiting for it on this thread, in the window.
	render_fence_handoffs: u64,
	/// Presentation of a handed-over capture, waiting for its render fence.
	deferred_presentation: Option<DeferredPresentation>,
	/// `[compositor] detached_frame_rate`; `0` disables the throttle.
	pub(super) detached_frame_rate: u32,
	/// When frame callbacks last went out while throttled.
	last_detached_callbacks: std::time::Instant,
	/// Frame callbacks are currently throttled (logged on change).
	callbacks_throttled: bool,
	/// A client `wl_buffer` or a capture slot was dropped since the last tick.
	/// The GLES renderer keeps every imported or bound DMA-BUF (and so its GPU
	/// memory) until its caches are cleaned, which it otherwise only does after
	/// rendering; direct export never renders, so the tick cleans them instead.
	pub(super) gles_cache_stale: bool,
	/// The last capture slot allocation failed; logged once per failure run.
	capture_slot_failed: bool,
	direct_rejections: [u64; DirectReject::COUNT],
	gpu_timer: super::gpu_timing::GpuTimer,
	/// Last GLES texture filter applied to `renderer`, to skip redundant per-frame calls.
	applied_upscale_filter: Option<smithay::backend::renderer::TextureFilter>,
	pub pen_tablet_descriptor: TabletDescriptor,
	pub active_pen_tool_kind: Option<u8>,
	pub pen_buttons: u8,

	// -- Desktop --
	pub space: Space<smithay::desktop::Window>,
    pub popups: smithay::desktop::PopupManager,
	pub clock: Clock<Monotonic>,

	// -- Lifecycle --
	pub handle: LoopHandle<'static, Self>,

	// -- Frame dimensions --
	pub width: u32,
	pub height: u32,
	/// Cached logical output rectangle (`space.output_geometry(&output)`),
	/// refreshed whenever the output mode or scale changes.
	pub(super) cached_output_rect: smithay::utils::Rectangle<i32, Logical>,

	// -- Render format --
	pub render_fourcc: Fourcc,
	pub render_modifiers: Vec<Modifier>,
	sdr_render_format: (Fourcc, Vec<Modifier>),
	hdr_render_format: Option<(Fourcc, Vec<Modifier>)>,
	/// Client DMA-BUFs the encoders can read in place (direct export, layers).
	importable: crate::gpu::ImportableModifiers,

	// -- Buffer pool --
	/// Capture slots at fixed indices (damage tracking keys on the index);
	/// `None` until composition needs the slot.
	pub(crate) buffer_pool: [Option<GbmBufferSlot>; BUFFER_POOL_SIZE],
	/// Pools retired by a live resolution change. They remain alive until the
	/// encoder releases every exported DMA-BUF from the old stream epoch.
	retired_buffer_pools: Vec<Vec<GbmBufferSlot>>,
	/// Per-buffer render count for damage tracking.  `None` means the buffer
	/// has never been rendered to yet (age = 0 → full redraw).
	pub buffer_last_rendered_at: [Option<usize>; BUFFER_POOL_SIZE],
	/// The target transfer function is part of every composited pixel.
	composition_color_space: FrameColorSpace,
	/// Monotonically increasing render counter.
	pub render_count: usize,

	// -- Static screen detection --
	/// Set to `true` whenever visible content changes (surface commit, cursor
	/// move). Cleared after a frame is sent. When false and a frame was sent
	/// less than 1 second ago, rendering is skipped to save GPU/CPU/bandwidth.
	pub screen_dirty: bool,
	/// Timestamp of the last frame that was actually sent to the encoder.
	pub last_frame_sent_at: std::time::Instant,
	/// Set when a STEAM_OVERLAY property-notify arrives, so the overlay z-order
	/// is re-evaluated immediately (see update_overlay_z_order).
	pub overlay_dirty: bool,
	/// Cached cursor position from the last sent frame, to detect cursor-only
	/// changes without a surface commit.
	pub last_cursor_position: Point<f64, Logical>,

	// -- Steam overlay z-order --
	/// True while Steam requests interactive overlay input.
	pub steam_overlay_input_active: bool,

	// -- Extended protocols --
	pub viewporter_state: smithay::wayland::viewporter::ViewporterState,

	// -- HDR / Color Management --
	/// Color management protocol state (wp_color_management_v1).
	/// Present when HDR mode is active.
	pub color_management: Option<super::color_management::ColorManagementState>,

	/// Deferred destructor events for wp_image_description_info_v1.
	///
	/// The `done()` event is a destructor that removes the object from
	/// wayland-backend's map. Sending it inside a `Dispatch::request`
	/// handler would panic because the backend tries to set user_data on
	/// the (now-deleted) child object after the handler returns. We
	/// collect them here and drain them right after `dispatch_clients`.
	pub deferred_info_done: Vec<smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1>,

	// -- XWayland --
	pub xwayland_shell_state: XWaylandShellState,
	pub xwm: Option<X11Wm>,
	/// Set by `XwmHandler::disconnected` once Smithay's X11 event source has
	/// observed the WM connection close (XWayland exited) and removed itself.
	pub(super) xwm_disconnected: bool,
	/// Session-owned XWayland process, Wayland client and event source. Full
	/// teardown terminates them explicitly; see [`Self::terminate_xwayland`].
	pub(super) xwayland_process: Option<super::xwayland_process::OwnedChild>,
	pub(super) xwayland_client: Option<smithay::reexports::wayland_server::Client>,
	pub(super) xwayland_token: Option<RegistrationToken>,
	pub xdisplay: Option<u32>,
	/// Channel to notify the session thread of the XWayland display number
	/// once it becomes ready.
	pub xdisplay_tx: Option<mpsc::SyncSender<super::CompositorReady>>,
	/// Registration token for the compositor's Wayland listening socket.
	pub wayland_socket_token: Option<RegistrationToken>,
	/// Registration token for the root-window `PropertyNotify` source that
	/// watches Steam's focus control properties.
	pub x11_focus_token: Option<RegistrationToken>,
	/// Name of the compositor's Wayland socket in XDG_RUNTIME_DIR.
	pub wayland_display: String,

	/// Whether HDR mode is active for this session.
	pub hdr: bool,
	/// Reported with readiness; `hdr()` says whether HDR can be switched on.
	pub capabilities: crate::session::capture::CaptureCapabilities,

	/// Steam integration mode (gamescope's `-e`). Promotes the connector
	/// strategy to `SteamControlled` and enables Steam window filtering.
	pub steam_mode: bool,

	/// Focus split strategy (gamescope's `backend_virtual_connector_strategy`).
	pub virtual_connector_strategy: super::VirtualConnectorStrategy,

	/// X11 window ID of the currently focused window (from Smithay's keyboard focus).
	pub focused_x11_window: Option<u32>,

	/// Primary application window selected by compositor focus (X11 or Wayland).
	/// Keyboard/pointer targets may separately follow an interactive overlay.
	/// Used to properly deactivate the old window when focus changes,
	/// especially for Wayland→Wayland transitions where focused_x11_window
	/// would be None for both old and new.
	pub focused_window: Option<smithay::desktop::Window>,
	pub(super) foreground_tx: tokio::sync::watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	/// Scaling mode used to fit the focused window to the output.
	pub upscale_scaler: super::scaling::UpscaleScaler,
	/// Texture filter used when scaling.
	pub upscale_filter: smithay::backend::renderer::TextureFilter,
	/// Overscan × magnification scale (`STEAM_SCREEN_SCALE` ×
	/// `STEAM_SCREEN_MAGNIFICATION`), normally 1.0.
	pub global_scale: f64,
	/// The application's configured output scale. The current scale drops
	/// below it while a focused game is larger than the stream (see
	/// `fit_output_to_game`), and returns to it afterwards.
	pub(crate) base_output_scale: f64,
	/// The last focus-window size mismatch logged as output scaling
	/// (source, window geometry, output), so each change is logged once.
	scaling_report: std::cell::Cell<Option<[(i32, i32); 3]>>,
	/// Last logged `DirectReject::SurfaceTree` geometry (once per change when `log_stats`).
	surface_tree_report: std::cell::Cell<Option<SurfaceTreeReport>>,

	/// Currently active override window (dropdown, menu, tooltip).
	/// Override windows are visually raised and may receive keyboard input
	/// while the primary focus remains on the main game window.
	/// Gamescope: `steamcompmgr_win_t::overrideWindow`
	pub override_window: Option<smithay::desktop::Window>,

	/// Previous override kept painted under a nested popup so it does not blink
	/// out. Gamescope: `focus_t::overrideUnderlayWindow`.
	pub override_underlay_window: Option<smithay::desktop::Window>,

	/// Same-app decoration windows painted above the focus window.
	/// Gamescope: `focus_t::decorationWindows`.
	pub decoration_windows: Vec<smithay::desktop::Window>,

	/// Currently classified interactive Steam overlay window.
	/// Gamescope: `focus_t::overlayWindow` — the main Steam overlay window.
	pub overlay_window: Option<smithay::desktop::Window>,

	/// Currently classified passive Steam notification window.
	/// Gamescope: `focus_t::notificationWindow` — small Steam notification popups.
	pub notification_window: Option<smithay::desktop::Window>,

	/// Currently active external overlay window (e.g., Discord, OBS).
	/// Gamescope: `focus_t::externalOverlayWindow` — non-Steam overlays.
	pub external_overlay_window: Option<smithay::desktop::Window>,

	/// Pointer focus window — where mouse/pointer events are routed.
	/// Separate from keyboard focus when an overlay has `inputFocusMode != 0`.
	/// Gamescope: `focus_t::inputFocusWindow` — where pointer/mouse events go.
	pub pointer_focus_window: Option<smithay::desktop::Window>,

	/// Window that currently receives X input focus (gamescope's
	/// `focus_t::inputFocusWindow`), separate from the presented focus.
	pub input_focus_window: Option<smithay::desktop::Window>,

	/// X11 window ID last focused by the X server (gamescope's
	/// `currentKeyboardFocusWindow`).
	pub current_keyboard_focus_window: Option<u32>,

	/// X11 window the compositor publishes as `_NET_ACTIVE_WINDOW` (see
	/// `focus::published_active_window`), restored whenever another client
	/// rewrites it. `None` while the keyboard is on a Wayland surface.
	pub published_active_window: Option<u32>,

	/// A subwindow the client focused inside `current_keyboard_focus_window`,
	/// as `(toplevel, subwindow)`, such as Chromium's browser window inside
	/// Steam's Big Picture toplevel. Restored when the compositor focuses that
	/// toplevel again. Gamescope keeps this in `currentKeyboardFocusWindow`.
	pub keyboard_subwindow: Option<(u32, u32)>,

	/// X11 windows whose `WM_CHANGE_STATE` iconic request was acknowledged
	/// and that are still iconic; see `XwmHandler::minimize_request`.
	pub(super) iconic_windows: std::collections::HashSet<u32>,

	/// `STEAM_INPUT_FOCUS` of the input focus window last applied.
	pub input_focus_mode: u32,

	/// Monotonically increasing damage sequence counter. Incremented on each
	/// surface commit for game windows (app_id != 0). Used to detect when
	/// a game window has drawn since the last focus change.
	pub damage_sequence_counter: u64,

	/// Monotonically increasing map sequence counter. Incremented each time
	/// a window is mapped. Used as a tiebreaker in focus priority ranking
	/// (step 10: later-mapped game windows win over earlier ones).
	pub map_sequence_counter: u64,

	/// X11 window ID of the last window that had keyboard focus.
	/// Used for keyboard focus persistence — when a dropdown opens, keyboard
	/// focus stays on this window rather than moving to the dropdown.
	/// Gamescope: tracks keyboard focus separately from primary focus.
	pub last_keyboard_focus_window: Option<u32>,

	/// X11 connection to the XWayland display for reading root window
	/// properties. Used to read Steam's focus control properties.
	pub x11_focus: Option<super::x11_focus::X11Focus>,

	/// Focus dirty-tracking state. Tracks whether focus has changed since
	/// the last time it was applied, avoiding unnecessary recalculation.
	/// Gamescope: `focus_t::ulCurrentFocusSerial` + `MakeFocusDirty()`.
	pub focus_state: super::focus::FocusState,

	/// Metadata for each window, used for focus priority decisions.
	/// Mirrors the fields from `steamcompmgr_win_t` in gamescope.
	pub window_metadata: std::collections::HashMap<smithay::desktop::Window, super::focus::WindowMetadata>,

	/// Maps parent X11 window ID → list of transient child Windows.
	/// Updated at map/unmap time for O(1) child lookup.
	pub transient_children: std::collections::HashMap<u32, Vec<smithay::desktop::Window>>,

	// -- Direct scanout --
	/// Client buffers held alive during direct scanout until the encoder
	/// signals `consumed`. Each entry pairs a consumed flag, the wl_buffer
	/// ObjectId (for `scanout_buffer_map` cleanup), and the cloned Smithay
	/// `Buffer` (keeps wl_buffer from being released).
	held_scanout_buffers: Vec<(
		Arc<AtomicBool>,
		smithay::reexports::wayland_server::backend::ObjectId,
		smithay::backend::renderer::utils::Buffer,
	)>,
	/// Recycled `Arc<AtomicBool>` completion flags for direct scanout frames.
	consumed_flag_pool: Vec<Arc<AtomicBool>>,
	/// Maps wl_buffer ObjectIds to stable buffer indices for pixelforge's
	/// dmabuf import cache. Keying by ObjectId is robust against protocols
	/// that re-duplicate fds per commit (e.g. a Wayland client via
	/// vkd3d-proton); fd-keying produces fresh indices each frame and
	/// effectively bypasses the cache. Indices start at `BUFFER_POOL_SIZE`
	/// to avoid collisions with the GBM pool.
	scanout_buffer_map:
		std::collections::HashMap<smithay::reexports::wayland_server::backend::ObjectId, usize>,
	/// Next available scanout buffer index.
	scanout_next_index: usize,
	/// Last logged direct-scanout buffer parameters (fourcc, modifier,
	/// num_planes, width, height). NVIDIA's Wayland WSI wraps a new
	/// `wl_buffer` (and thus a new buffer index) every frame, so imports are
	/// only logged when these parameters change rather than per buffer.
	last_scanout_buffer_desc: Option<(u32, u64, usize, u32, u32)>,
	/// True when the active encoder aspect-fits scaled sources (`InputConverter`
	/// for conventional codecs); false for PyroWave, which stretches.
	pub(super) encoder_scaling_fit: Arc<AtomicBool>,
}

/// Client state required by Smithay's compositor.
pub(crate) struct ClientState {
	pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
	fn initialized(&self, _client_id: smithay::reexports::wayland_server::backend::ClientId) {}

	fn disconnected(
		&self,
		_client_id: smithay::reexports::wayland_server::backend::ClientId,
		_reason: smithay::reexports::wayland_server::backend::DisconnectReason,
	) {
	}
}

impl MoonshineCompositor {
	/// Whether the live output already has this mode.
	pub(crate) fn output_mode_matches(&self, width: u32, height: u32, refresh_rate: u32, hdr: bool) -> bool {
		self.width == width
			&& self.height == height
			&& self.hdr == hdr
			&& self
				.output
				.current_mode()
				.is_some_and(|mode| mode.refresh == (refresh_rate * 1000) as i32)
	}

	/// Apply a client-requested output mode without replacing the compositor or
	/// disconnecting the launched application.
	pub(crate) fn reconfigure_output(
		&mut self,
		width: u32,
		height: u32,
		refresh_rate: u32,
		hdr: bool,
	) -> Result<(), String> {
		if width == 0 || height == 0 || refresh_rate == 0 {
			return Err("output dimensions and refresh rate must be non-zero".to_string());
		}
		if hdr && !self.capabilities.hdr() {
			return Err("HDR was requested but the live compositor is not HDR capable".to_string());
		}

		let (desired_fourcc, desired_modifiers) = if hdr {
			self.hdr_render_format
				.clone()
				.ok_or_else(|| "HDR render format is unavailable".to_string())?
		} else {
			self.sdr_render_format.clone()
		};
		if self.width != width || self.height != height || self.render_fourcc != desired_fourcc {
			// One slot proves the new mode is importable before it is applied;
			// composition allocates the others when it needs them.
			let first = allocate_capture_slot(
				&mut self.allocator,
				&self.importable,
				(width, height),
				desired_fourcc,
				&desired_modifiers,
			)?;
			let retired = std::mem::replace(&mut self.buffer_pool, [Some(first), None, None]);
			let retired: Vec<_> = retired.into_iter().flatten().collect();
			if !retired.is_empty() {
				self.retired_buffer_pools.push(retired);
			}
			self.width = width;
			self.height = height;
			self.render_fourcc = desired_fourcc;
			self.render_modifiers = desired_modifiers;
			self.buffer_last_rendered_at = [None; BUFFER_POOL_SIZE];
			self.scanout_buffer_map.clear();
			self.last_scanout_buffer_desc = None;
		}

		self.hdr = hdr;
		let mode = Mode {
			size: (width as i32, height as i32).into(),
			refresh: (refresh_rate * 1000) as i32,
		};
		self.output.change_current_state(Some(mode), None, None, None);
		self.output.set_preferred(mode);
		self.refresh_output_rect();
		// The previous limiter phase belongs to the old rate.
		self.flip_limiter.set_interval(self.refresh_interval());
		if let Some(color_management) = self.color_management.as_mut() {
			color_management.reconfigure(hdr);
		}

		self.damage_tracker = OutputDamageTracker::from_output(&self.output);
		self.screen_dirty = true;
		self.resize_windows_to_output();
		tracing::info!(width, height, refresh_rate, hdr, "Reconfigured live compositor output");
		Ok(())
	}

	/// Create a new compositor state.
	#[allow(clippy::too_many_arguments)]
	pub(super) fn new(
		display: Display<Self>,
		display_handle: DisplayHandle,
		handle: LoopHandle<'static, Self>,
		output: Output,
		damage_tracker: OutputDamageTracker,
		mut allocator: GbmAllocator<std::fs::File>,
		renderer: GlesRenderer,
		color_shaders: super::color_render::ColorShaders,
		frame_tx: super::admission::CaptureSender,
		foreground_tx: tokio::sync::watch::Sender<Option<crate::session::status::ForegroundApplication>>,
		width: u32,
		height: u32,
		render_fourcc: Fourcc,
		render_modifiers: Vec<Modifier>,
		sdr_render_format: (Fourcc, Vec<Modifier>),
		hdr_render_format: Option<(Fourcc, Vec<Modifier>)>,
		importable: crate::gpu::ImportableModifiers,
		xdisplay_tx: mpsc::SyncSender<super::CompositorReady>,
		render_node: &std::path::Path,
		hdr: bool,
		capabilities: crate::session::capture::CaptureCapabilities,
		steam_mode: bool,
		virtual_connector_strategy: super::VirtualConnectorStrategy,
		keyboard_config: KeyboardConfig,
		capture_mode: super::CaptureMode,
		log_stats: bool,
	) -> Result<(Self, Display<Self>), String> {
		let compositor_state = CompositorState::new_v6::<Self>(&display_handle);
		let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
		let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
		let mut seat_state = SeatState::new();
		let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
		let base_output_scale = output.current_scale().fractional_scale();
		let data_device_state = DataDeviceState::new::<Self>(&display_handle);
		let activation_state = XdgActivationState::new::<Self>(&display_handle);
		let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&display_handle);
		let xwayland_shell_state = XWaylandShellState::new::<Self>(&display_handle);
		RelativePointerManagerState::new::<Self>(&display_handle);
		PointerConstraintsState::new::<Self>(&display_handle);
		TabletManagerState::new::<Self>(&display_handle);
		let viewporter_state = smithay::wayland::viewporter::ViewporterState::new::<Self>(&display_handle);
		smithay::wayland::presentation::PresentationState::new::<Self>(&display_handle, 1);
		let clock = Clock::new();

		let mut xkb_config = XkbConfig::default();

		if !keyboard_config.layout.is_empty() {
			xkb_config.layout = &keyboard_config.layout;
		}

		if !keyboard_config.variant.is_empty() {
			xkb_config.variant = &keyboard_config.variant;
		}

		if !keyboard_config.model.is_empty() {
			xkb_config.model = &keyboard_config.model;
		}

		if let Some(options) = keyboard_config.options.clone().filter(|options| !options.is_empty()) {
			xkb_config.options = Some(options);
		}

		let mut space = Space::default();

		// Create the input devices exposed to streamed applications.
		let mut seat = seat_state.new_wl_seat(&display_handle, "moonshine");
		seat.add_keyboard(xkb_config, 200, 25)
			.expect("Failed to add keyboard to seat");
		seat.add_pointer();
		seat.add_touch();
		let pen_tablet_descriptor = TabletDescriptor {
			name: "Moonlight Pen".to_owned(),
			usb_id: None,
			syspath: None,
		};
		seat.tablet_seat().add_tablet(&pen_tablet_descriptor);

		// Create the Wayland socket for clients to connect.
		let socket_source = ListeningSocketSource::new_auto().expect("Failed to create Wayland listening socket");
		let socket_name = socket_source.socket_name().to_os_string();
		let wayland_display = socket_name.to_string_lossy().into_owned();
		tracing::debug!("Wayland socket: {:?}", socket_name);

		let hdr_active = hdr;

		// Register the socket source with the event loop.
		let mut display_handle_clone = display_handle.clone();
		let wayland_socket_token = handle
			.insert_source(socket_source, move |client_stream, _, _state| {
				tracing::debug!("New Wayland client connected");
				if let Err(e) = display_handle_clone.insert_client(
					client_stream,
					std::sync::Arc::new(ClientState {
						compositor_state: CompositorClientState::default(),
					}),
				) {
					tracing::error!("Failed to insert client: {e}");
				}
			})
			.expect("Failed to register socket source");

		// Create the output global so clients can see it.
		let _output_global = output.create_global::<Self>(&display_handle);

		// Map the output in the space so that space_render_elements()
		// knows the output geometry and can associate mapped windows
		// with it. Without this, no render elements are produced.
		space.map_output(&output, (0, 0));
		let cached_output_rect = space
			.output_geometry(&output)
			.unwrap_or_else(|| smithay::utils::Rectangle::new((0, 0).into(), (width as i32, height as i32).into()));
		let logical_output_size = cached_output_rect.size;
		let initial_cursor_position =
			Point::from((logical_output_size.w as f64 / 2.0, logical_output_size.h as f64 / 2.0));

		// Advertise wp_linux_dmabuf_v1 (version 6 with device feedback) so
		// Vulkan WSI and other GPU clients can create DMA-BUF-backed
		// wl_buffer objects. NVIDIA's Vulkan WSI requires the feedback
		// protocol to know which device to allocate on.
		let dmabuf_formats = renderer.dmabuf_formats();

		let render_node_dev = std::fs::metadata(render_node)
			.map(|m| {
				use std::os::unix::fs::MetadataExt;
				m.rdev()
			})
			.expect("Failed to get render node device id");
		let default_feedback =
			dmabuf_feedback(render_node_dev, &dmabuf_formats, &importable).expect("Failed to build DmabufFeedback");

		let mut dmabuf_state = DmabufState::new();
		let dmabuf_global =
			dmabuf_state.create_global_with_default_feedback::<Self>(&display_handle, &default_feedback);

		// Load the default xcursor and build a PointerElement with it.
		let (cursor_buffer, default_cursor_overlay) = cursor::load_default_cursor();
		let mut pointer_element = PointerElement::default();
		pointer_element.set_buffer(cursor_buffer);

		let initial_refresh_interval = refresh_interval_for(output.current_mode());

		// One capture slot proves at startup that the encoders import what GLES
		// renders; composition allocates the rest on demand.
		let first_slot = allocate_capture_slot(
			&mut allocator,
			&importable,
			(width, height),
			render_fourcc,
			&render_modifiers,
		)?;
		let buffer_pool = [Some(first_slot), None, None];
		tracing::debug!("Allocated the first GBM capture buffer.");

		// Native color descriptions remain available for SDR sessions too.
		let color_management = Some(super::color_management::ColorManagementState::new(&display_handle, hdr));
		let input_method = super::input_method::InputMethodState::new(&display_handle);

		Ok((
			Self {
				display_handle,
				compositor_state,
				shm_state,
				xdg_shell_state,
				seat_state,
				output_manager_state,
				data_device_state,
				activation_state,
				single_pixel_buffer_state,
				output,
				damage_tracker,
				allocator,
				renderer,
				color_shaders,
				dmabuf_state,
				dmabuf_global,
				frame_tx,
				capture_failed: false,
				next_refresh_at: std::time::Instant::now(),
				capture_deadline: std::time::Instant::now(),
				capture_schedule: Default::default(),
				cadence: super::capture::CaptureCadence::new(log_stats),
				commit_generation: 0,
				source_commit_generation: 0,
				capture_pacing: crate::session::capture::CapturePacing::Fixed,
				capture_trigger: super::capture::CaptureTrigger::Refresh,
				flip_limiter: super::capture::PresentationLimiter::new(initial_refresh_interval),
				last_flip_at: None,
				flip_scheduled: false,
				flip_timer: None,
				flip_requested_at: None,
				vrr_capture_pending: false,
				content_changed_at: None,
				seat,
				input_sources: Default::default(),
				pending_text: String::new(),
				input_method,
				cursor_position: initial_cursor_position,
				cursor: Default::default(),
				pointer_element,
				default_cursor_overlay,
				client_cursor_overlay: None,
				late_cursor_frames: 0,
				notification_pixels: None,
				late_notification_frames: 0,
				capture_mode,
				capture_path: None,
				last_resource_summary: std::time::Instant::now(),
				log_stats,
				released_scanout_buffers: 0,
				captured_frames: 0,
				pre_render_rejected: 0,
				stale_after_render: 0,
				direct_frames: 0,
				composited_frames: 0,
				render_wait: std::time::Duration::ZERO,
				render_wait_max: std::time::Duration::ZERO,
				render_fence_handoffs: 0,
				deferred_presentation: None,
				detached_frame_rate: 0,
				last_detached_callbacks: std::time::Instant::now(),
				callbacks_throttled: false,
				gles_cache_stale: false,
				capture_slot_failed: false,
				direct_rejections: [0; DirectReject::COUNT],
				gpu_timer: super::gpu_timing::GpuTimer::default(),
				applied_upscale_filter: None,
				pen_tablet_descriptor,
				active_pen_tool_kind: None,
				pen_buttons: 0,
				space,
				popups: Default::default(),
				clock,
				handle,
				width,
				height,
				cached_output_rect,
				render_fourcc,
				render_modifiers,
				sdr_render_format,
				hdr_render_format,
				importable,
				buffer_pool,
				retired_buffer_pools: Vec::new(),
				buffer_last_rendered_at: [None; BUFFER_POOL_SIZE],
				composition_color_space: FrameColorSpace::Srgb,
				render_count: 0,
				screen_dirty: true,
				last_frame_sent_at: std::time::Instant::now(),
				overlay_dirty: true,
				last_cursor_position: initial_cursor_position,
				steam_overlay_input_active: false,
				viewporter_state,
				color_management,
				deferred_info_done: Vec::new(),
				xwayland_shell_state,
				xwm: None,
				xwm_disconnected: false,
				xwayland_process: None,
				xwayland_client: None,
				xwayland_token: None,
				xdisplay: None,
				xdisplay_tx: Some(xdisplay_tx),
				wayland_socket_token: Some(wayland_socket_token),
				wayland_display,
				hdr: hdr_active,
				capabilities,
				steam_mode,
				virtual_connector_strategy,
				focused_x11_window: None,
				focused_window: None,
				foreground_tx,
				upscale_scaler: super::scaling::UpscaleScaler::from_env(),
				upscale_filter: smithay::backend::renderer::TextureFilter::Linear,
				global_scale: 1.0,
				base_output_scale,
				scaling_report: std::cell::Cell::new(None),
				surface_tree_report: std::cell::Cell::new(None),
				override_window: None,
				override_underlay_window: None,
				decoration_windows: Vec::new(),
				overlay_window: None,
				notification_window: None,
				external_overlay_window: None,
				pointer_focus_window: None,
				input_focus_window: None,
				current_keyboard_focus_window: None,
				published_active_window: None,
				keyboard_subwindow: None,
				iconic_windows: Default::default(),
				input_focus_mode: 0,
				damage_sequence_counter: 0,
				map_sequence_counter: 0,
				last_keyboard_focus_window: None,
				x11_focus: None,
				x11_focus_token: None,
				focus_state: super::focus::FocusState::default(),
				window_metadata: HashMap::new(),
				transient_children: std::collections::HashMap::new(),
				held_scanout_buffers: Vec::new(),
				consumed_flag_pool: Vec::new(),
				scanout_buffer_map: std::collections::HashMap::new(),
				scanout_next_index: BUFFER_POOL_SIZE,
				last_scanout_buffer_desc: None,
				encoder_scaling_fit: Arc::new(AtomicBool::new(false)),
			},
			display,
		))
	}
}
