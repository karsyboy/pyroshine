//! Compositor state and Smithay protocol handler implementations.
//!
//! `MoonshineCompositor` is the central state struct for the headless compositor.
//! All Smithay `delegate_*!` macros target this struct.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use smithay::reexports::wayland_server::Resource;
use smithay::wayland::seat::WaylandFocus;

use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::GbmAllocator;
use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement, RescaleRenderElement};
use smithay::backend::renderer::element::{AsRenderElements, Element, Id, RenderElement};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions, with_renderer_surface_state};
use smithay::backend::renderer::{Bind, BufferType, ImportDma, Renderer};
use smithay::desktop::space::SpaceRenderElements;
use smithay::desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree};
use std::collections::HashMap;

use smithay::backend::input::InputTime;
use smithay::desktop::Space;
use smithay::input::keyboard::XkbConfig;
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait};
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode, Output};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Clock, IsAlive, Logical, Monotonic, Point};
use smithay::wayland::compositor;
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{self, DmabufFeedbackBuilder, DmabufGlobal, DmabufState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::presentation::Refresh;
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
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::compositor::cursor::{self, PointerElement, PointerRenderElement};

/// Most GBM buffers composited capture uses. Conventional encoders may retain
/// multiple submitted buffers; PyroWave admits only one capture at a time.
/// This pool is buffer lifetime storage, not a frame delivery queue.
///
/// Slots are allocated when composition needs them and released after
/// [`CAPTURE_SLOT_IDLE`] unused: a directly exported game never renders into
/// them, and at 4K three slots are 96 MiB (SDR) or 192 MiB (FP16 HDR).
const BUFFER_POOL_SIZE: usize = 3;

/// How long an unused capture slot keeps its GBM buffer.
const CAPTURE_SLOT_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// Visual layers in back-to-front order; independent of input targets.
struct SceneLayers<'a> {
	decorations: &'a [smithay::desktop::Window],
	upper: [Option<&'a smithay::desktop::Window>; 5],
}

/// Selected once per capture. The root receives presentation feedback, but
/// Wine may present the pixels and their color description on a child.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SurfaceTreeReport {
	root: bool,
	offset: (i32, i32),
	dst: (i32, i32),
	buffer: Option<(i32, i32)>,
	expected: (i32, i32),
	opaque: bool,
}

struct DirectSource {
	window: smithay::desktop::Window,
	root: WlSurface,
	/// Committed DMA-BUF `wl_buffer` captured under the surface-tree lock in
	/// `direct_source_surface`, avoiding a second `with_renderer_surface_state`
	/// lock in `try_direct_scanout`.
	dmabuf_buffer: Option<smithay::backend::renderer::utils::Buffer>,
	color_space: FrameColorSpace,
	hdr_metadata: Option<super::frame::HdrMetadata>,
	/// Expected DMA-BUF pixel dimensions (equals the output unless converter-side
	/// scaling fits a larger/smaller single-surface focus window).
	expected_size: smithay::utils::Size<i32, Logical>,
	/// True when the encoder's converter must aspect-fit `expected_size` into the output.
	scaled: bool,
}

/// Whether throttled frame callbacks are due `elapsed` after the last ones, at
/// `rate` per second on a refresh grid of `refresh`. Ticks land on the grid,
/// so half an interval of early arrival is allowed; otherwise a rate dividing
/// the stream rate would skip an extra tick.
fn detached_callbacks_due(elapsed: std::time::Duration, rate: u32, refresh: std::time::Duration) -> bool {
	elapsed >= std::time::Duration::from_secs_f64(1.0 / f64::from(rate.max(1))).saturating_sub(refresh / 2)
}

/// Frame callbacks and presentation feedback of a composited capture whose
/// render is still running (see `MoonshineCompositor::defer_presentation`).
struct DeferredPresentation {
	feedback: OutputPresentationFeedback,
	send_callbacks: bool,
	/// The fence source; `None` once it removed itself.
	token: Option<RegistrationToken>,
}

/// A GBM buffer slot in the compositor's buffer pool.
pub(crate) struct GbmBufferSlot {
	/// The exported DMA-BUF. Frames exported from this slot hold their own
	/// references, so retiring or dropping the pool never closes their fds.
	dmabuf: Dmabuf,
	/// Shared with the encoder — `true` means the encoder is done reading
	/// and the compositor may render into this buffer again.
	consumed: Arc<AtomicBool>,
	/// Last composition into this slot, for idle release.
	last_used: std::time::Instant,
}

/// Allocate one capture slot. Every slot is checked: the encoders must import
/// what GLES renders into.
fn allocate_capture_slot(
	allocator: &mut GbmAllocator<std::fs::File>,
	importable: &crate::gpu::ImportableModifiers,
	(width, height): (u32, u32),
	fourcc: Fourcc,
	modifiers: &[Modifier],
) -> Result<GbmBufferSlot, String> {
	let buffer = allocator
		.create_buffer(width, height, fourcc, modifiers)
		.map_err(|error| format!("failed to allocate a {width}x{height} GBM capture buffer: {error}"))?;
	let dmabuf = buffer
		.export()
		.map_err(|error| format!("failed to export a GBM capture buffer: {error}"))?;
	require_importable(importable, &dmabuf)?;
	Ok(GbmBufferSlot {
		dmabuf,
		consumed: Arc::new(AtomicBool::new(true)),
		last_used: std::time::Instant::now(),
	})
}

/// A client buffer kept until the encoder's GPU reads finished.
type HeldBuffer = (
	smithay::reexports::wayland_server::backend::ObjectId,
	smithay::backend::renderer::utils::Buffer,
);

// Combined render element type for compositing space + cursor elements.
// We use GlesRenderer concretely (no generics) to avoid complex trait bound issues.
pub(crate) enum OutputRenderElements {
	Space(
		SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>,
		Option<GlesTexProgram>,
	),
	Pointer(PointerRenderElement<GlesRenderer>, Option<GlesTexProgram>),
}

impl Element for OutputRenderElements {
	fn id(&self) -> &Id {
		match self {
			Self::Space(e, _) => e.id(),
			Self::Pointer(e, _) => e.id(),
		}
	}

	fn current_commit(&self) -> CommitCounter {
		match self {
			Self::Space(e, _) => e.current_commit(),
			Self::Pointer(e, _) => e.current_commit(),
		}
	}

	fn geometry(&self, scale: smithay::utils::Scale<f64>) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.geometry(scale),
			Self::Pointer(e, _) => e.geometry(scale),
		}
	}

	fn src(&self) -> smithay::utils::Rectangle<f64, smithay::utils::Buffer> {
		match self {
			Self::Space(e, _) => e.src(),
			Self::Pointer(e, _) => e.src(),
		}
	}

	fn location(&self, scale: smithay::utils::Scale<f64>) -> smithay::utils::Point<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.location(scale),
			Self::Pointer(e, _) => e.location(scale),
		}
	}

	fn transform(&self) -> smithay::utils::Transform {
		match self {
			Self::Space(e, _) => e.transform(),
			Self::Pointer(e, _) => e.transform(),
		}
	}

	fn damage_since(
		&self,
		scale: smithay::utils::Scale<f64>,
		commit: Option<CommitCounter>,
	) -> DamageSet<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.damage_since(scale, commit),
			Self::Pointer(e, _) => e.damage_since(scale, commit),
		}
	}

	fn opaque_regions(&self, scale: smithay::utils::Scale<f64>) -> OpaqueRegions<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.opaque_regions(scale),
			Self::Pointer(e, _) => e.opaque_regions(scale),
		}
	}

	fn alpha(&self) -> f32 {
		match self {
			Self::Space(e, _) => e.alpha(),
			Self::Pointer(e, _) => e.alpha(),
		}
	}

	fn kind(&self) -> smithay::backend::renderer::element::Kind {
		match self {
			Self::Space(e, _) => e.kind(),
			Self::Pointer(e, _) => e.kind(),
		}
	}
}

impl RenderElement<GlesRenderer> for OutputRenderElements {
	fn draw(
		&self,
		frame: &mut GlesFrame<'_, '_>,
		src: smithay::utils::Rectangle<f64, smithay::utils::Buffer>,
		dst: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
		damage: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
		opaque_regions: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
		cache: Option<&smithay::utils::user_data::UserDataMap>,
	) -> Result<(), GlesError> {
		let program = match self {
			Self::Space(_, p) | Self::Pointer(_, p) => p,
		};
		if let Some(program) = program {
			frame.override_default_tex_program(program.clone(), Vec::new());
		}
		let result = match self {
			Self::Space(e, _) => e.draw(frame, src, dst, damage, opaque_regions, cache),
			Self::Pointer(e, _) => e.draw(frame, src, dst, damage, opaque_regions, cache),
		};
		frame.clear_tex_program_override();
		result
	}

	fn underlying_storage(
		&self,
		renderer: &mut GlesRenderer,
	) -> Option<smithay::backend::renderer::element::UnderlyingStorage<'_>> {
		match self {
			Self::Space(e, _) => e.underlying_storage(renderer),
			Self::Pointer(e, _) => e.underlying_storage(renderer),
		}
	}
}

impl From<SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>> for OutputRenderElements {
	fn from(e: SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>) -> Self {
		Self::Space(e, None)
	}
}

impl From<PointerRenderElement<GlesRenderer>> for OutputRenderElements {
	fn from(e: PointerRenderElement<GlesRenderer>) -> Self {
		Self::Pointer(e, None)
	}
}

/// An output scaling transform: the scale and centering offset, and the
/// origin (the scaled window's top-left in physical output coordinates).
type SceneTransform = (
	super::scaling::OutputScale,
	smithay::utils::Point<i32, smithay::utils::Physical>,
);

/// Apply the same physical placement to borrowed elements for HDR visibility
/// and to owned elements for the draw.
fn place_element<E: Element>(
	element: E,
	transform: Option<SceneTransform>,
	output_scale: f64,
) -> RelocateRenderElement<RescaleRenderElement<E>> {
	let Some((scale, origin)) = transform else {
		let rescaled = RescaleRenderElement::from_element(element, (0, 0).into(), 1.0);
		return RelocateRenderElement::from_element(rescaled, (0, 0), Relocate::Relative);
	};
	let center = Point::<i32, smithay::utils::Physical>::from((
		(scale.offset_x * output_scale).round() as i32,
		(scale.offset_y * output_scale).round() as i32,
	));
	let rescaled = RescaleRenderElement::from_element(element, origin, (scale.scale_x, scale.scale_y));
	RelocateRenderElement::from_element(rescaled, center - origin, Relocate::Relative)
}

/// A fullscreen opaque foreground hides the primary application's HDR surfaces.
fn visible_hdr_source<T>(
	elements: impl Iterator<Item = impl Element>,
	hdr_surface: impl Fn(&Id) -> Option<T>,
	scale: smithay::utils::Scale<f64>,
	bounds: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
) -> Option<T> {
	for element in elements {
		let geometry = element.geometry(scale);
		if element.alpha() == 0.0 || geometry.is_empty() || !geometry.overlaps(bounds) {
			continue;
		}
		if let Some(surface) = hdr_surface(element.id()) {
			return Some(surface);
		}
		if element
			.opaque_regions(scale)
			.iter()
			.any(|region| smithay::utils::Rectangle::new(region.loc + geometry.loc, region.size).contains_rect(bounds))
		{
			break;
		}
	}
	None
}

enum SceneRenderList {
	Unscaled(Vec<OutputRenderElements>),
	Scaled(Vec<(OutputRenderElements, Option<SceneTransform>)>),
}

impl SceneRenderList {
	fn for_each_element_mut(&mut self, f: impl FnMut(&mut OutputRenderElements)) {
		match self {
			Self::Unscaled(list) => list.iter_mut().for_each(f),
			Self::Scaled(list) => list.iter_mut().map(|(e, _)| e).for_each(f),
		}
	}

	fn len(&self) -> usize {
		match self {
			Self::Unscaled(list) => list.len(),
			Self::Scaled(list) => list.len(),
		}
	}
}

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
	pub(super) foreground_tx: tokio::sync::watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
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

/// The `wp_linux_dmabuf_v1` feedback: every format EGL can sample, with the
/// ones the encoders can also import directly (see [`directly_exportable`])
/// first, in a preference tranche.
///
/// Without the preference, a client may choose any EGL format. NVIDIA's
/// allocators choose a compressed block-linear modifier (`0x0300000000e08014`)
/// that NVIDIA's Vulkan driver cannot import, so every frame of such a client
/// is composited (`DirectReject::Format`): measured on an RTX 3080, about
/// 1.4 ms of capture delay and 0.25 ms of compositor GPU time per 720p frame.
///
/// The tranche is flagged `scanout` because direct export is this
/// compositor's scanout: the buffer goes to the encoder unchanged. The flag
/// also matters for X11 games: Xwayland reports only scanout tranches to DRI3
/// clients as the window's modifiers, so a sampling-only preference reaches
/// native Wayland clients but not Xwayland ones (GL or Vulkan, including
/// Proton/DXVK). The other formats stay available after it, and a buffer the
/// encoders cannot import is still composited.
fn dmabuf_feedback(
	render_node: libc::dev_t,
	formats: &smithay::backend::allocator::format::FormatSet,
	importable: &crate::gpu::ImportableModifiers,
) -> std::io::Result<dmabuf::DmabufFeedback> {
	use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
	let preferred = directly_exportable(formats.iter().copied(), importable);
	tracing::debug!(
		preferred = preferred.len(),
		total = formats.iter().count(),
		"DMA-BUF feedback prefers formats the encoders import"
	);
	let mut feedback = DmabufFeedbackBuilder::new(render_node, formats.iter().copied());
	if !preferred.is_empty() {
		feedback = feedback.add_preference_tranche(render_node, TrancheFlags::Scanout, preferred, 3..=6);
	}
	feedback.build()
}

/// The `formats` the encoders' Vulkan device imports, in their order.
fn directly_exportable(
	formats: impl IntoIterator<Item = smithay::backend::allocator::Format>,
	importable: &crate::gpu::ImportableModifiers,
) -> Vec<smithay::backend::allocator::Format> {
	formats
		.into_iter()
		.filter(|format| importable.contains(format.code as u32, u64::from(format.modifier)))
		.collect()
}

/// Whether `dmabuf` matches an importable `(fourcc, modifier, plane_count)`
/// entry and (for multi-plane modifiers such as AMD DCC) backs every plane
/// with the same underlying DMA-BUF memory object.
fn dmabuf_is_importable(importable: &crate::gpu::ImportableModifiers, dmabuf: &Dmabuf) -> bool {
	let format = dmabuf.format();
	let Some(expected_planes) = importable.plane_count(format.code as u32, format.modifier.into()) else {
		return false;
	};
	if dmabuf.num_planes() != expected_planes as usize {
		return false;
	}
	if expected_planes > 1 {
		let mut handles = dmabuf.handles();
		let Some(first) = handles.next() else {
			return false;
		};
		if handles.any(|fd| !crate::session::stream::video::dmabuf::same_buffer(first, fd)) {
			return false;
		}
	}
	true
}

/// GBM may substitute a modifier it was not asked for (NVIDIA's GBM answers a
/// linear-only request with an implicit-modifier buffer). The encoders cannot
/// import such a capture buffer, so reject setup before publishing any frames.
fn require_importable(importable: &crate::gpu::ImportableModifiers, dmabuf: &Dmabuf) -> Result<(), String> {
	let format = dmabuf.format();
	if !dmabuf_is_importable(importable, dmabuf) {
		return Err(format!(
			"GBM allocated a capture buffer ({format:?}, {} planes) that the encoders' Vulkan device cannot import",
			dmabuf.num_planes()
		));
	}
	Ok(())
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
		foreground_tx: tokio::sync::watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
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

	/// Render the actual compositor scene in classified stacking order.
	fn scene_render_elements(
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

	/// Compute the scaling transform that fits the main window to the output.
	/// Returns the scale, the centering offset and the origin (the window's
	/// top-left in physical output coordinates).
	///
	/// `None` when no scaling is needed: no window to anchor to, or the window
	/// already fits the output (see [`Self::window_output_scale`]).
	fn compute_output_scale(&self) -> Option<SceneTransform> {
		// The scaling base is the focus window; its dropdown is fitted with it.
		self.window_output_scale(self.focused_window.as_ref()?, self.override_window.as_ref())
	}

	/// The transform a scene window is drawn with.
	///
	/// The Steam overlay and notification are scaled by their own size, not by
	/// the focus window's: they span the whole X screen, so fitting them with a
	/// smaller windowed game would enlarge them past the output and crop them.
	/// External overlays (MangoHud, OBS) are drawn unscaled. Everything else
	/// shares the focus window's transform. Gamescope: the `scaleW` and
	/// `NoScale` arguments of `paint_window` in `paint_all`.
	fn layer_output_scale(&self, window: &smithay::desktop::Window) -> Option<SceneTransform> {
		if self.overlay_window.as_ref() == Some(window) || self.notification_window.as_ref() == Some(window) {
			self.window_output_scale(window, None)
		} else if self.external_overlay_window.as_ref() == Some(window) {
			None
		} else {
			self.compute_output_scale()
		}
	}

	/// The transform of the window receiving pointer input, which absolute and
	/// relative pointer motion must invert, and which the cursor is drawn with.
	/// Gamescope: `focusedWindowScaleX/Y` follow the input focus window.
	fn input_output_scale(&self) -> Option<SceneTransform> {
		match self.pointer_focus_window.as_ref() {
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
		let (mut source_w, mut source_h) = match self.window_source_size(window) {
			Some(size) => size,
			None => {
				let geo = *geo_cache.insert(window.geometry());
				(geo.size.w, geo.size.h)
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

		let scale = super::scaling::OutputScale::for_source(
			self.upscale_scaler,
			out.size.w as f64,
			out.size.h as f64,
			source_w as f64,
			source_h as f64,
			1.0,
			self.global_scale,
		);
		let is_focus = self.focused_window.as_ref() == Some(window);
		if scale.is_identity() {
			if is_focus {
				self.scaling_report.set(None);
			}
			return None;
		}
		let geo = geo_cache.unwrap_or_else(|| window.geometry());
		let origin = origin_cache.unwrap_or_else(|| surface_origin(&self.space, window));
		// A scaled focus window keeps every frame composited (`scaling`);
		// record the sizes behind it once per change, without debug logging.
		let report = [(source_w, source_h), (geo.size.w, geo.size.h), (out.size.w, out.size.h)];
		if is_focus && self.scaling_report.replace(Some(report)) != Some(report) {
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

	/// Map an output-space point into the compositor's scene space, inverting
	/// the output scaling transform.
	///
	/// Absolute pointer input arrives in output coordinates; the scene is what
	/// windows (and hit-testing) live in, so it must be un-transformed.
	pub fn output_to_scene(
		&self,
		point: smithay::utils::Point<f64, smithay::utils::Logical>,
	) -> smithay::utils::Point<f64, smithay::utils::Logical> {
		let Some((scale, origin)) = self.input_output_scale() else {
			return point;
		};
		// The origin is in physical output pixels; the offset and `point` are
		// logical.
		let origin = origin
			.to_f64()
			.to_logical(self.output.current_scale().fractional_scale());
		smithay::utils::Point::from((
			(point.x - scale.offset_x) / scale.scale_x + origin.x,
			(point.y - scale.offset_y) / scale.scale_y + origin.y,
		))
	}

	/// Scene-space per output-pixel ratio for relative input, inverting the
	/// output scaling (`1.0` per axis when no scaling is active).
	pub fn scene_input_ratio(&self) -> (f64, f64) {
		let output_scale = self.output.current_scale().fractional_scale();
		match self.input_output_scale() {
			Some((scale, _)) => (
				1.0 / (output_scale * scale.scale_x),
				1.0 / (output_scale * scale.scale_y),
			),
			None => (1.0 / output_scale, 1.0 / output_scale),
		}
	}

	/// Rendered logical size of the window's content, if any.
	///
	fn window_source_size(&self, window: &smithay::desktop::Window) -> Option<(i32, i32)> {
		window.wl_surface().as_deref().and_then(Self::surface_source_size)
	}

	/// The logical destination size Smithay renders for a `wl_surface`.
	///
	/// A viewport can make this differ from the attached buffer's logical size.
	/// Scaling the composed scene from the buffer size would apply that viewport
	/// transform twice, causing fractional-scale clients to appear blurred or
	/// cropped. Fall back to the buffer size only before a surface view exists.
	fn surface_source_size(surface: &WlSurface) -> Option<(i32, i32)> {
		with_renderer_surface_state(surface, |st| {
			select_surface_source_size(
				st.surface_size().map(|s| (s.w, s.h)),
				st.buffer_size().map(|s| (s.w, s.h)),
			)
		})
		.flatten()
	}

	/// Visual stacking consumes classified state and never changes input focus.
	fn update_overlay_z_order(&mut self) {
		if !self.overlay_dirty {
			return;
		}
		self.overlay_dirty = false;
		// Restore the primary scene below all classified compositor overlays.
		if let Some(window) = &self.focused_window {
			self.space.raise_element(window, false);
		}
		for window in [
			self.overlay_window.clone(),
			self.notification_window.clone(),
			self.external_overlay_window.clone(),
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
		self.screen_dirty = true;
	}

	/// One refresh interval of the virtual output.
	fn refresh_interval(&self) -> std::time::Duration {
		refresh_interval_for(self.output.current_mode())
	}

	fn record_capture_path(&mut self, path: &'static str) {
		if self.capture_path != Some(path) {
			tracing::debug!(capture_path = path, "Capture path changed");
			self.capture_path = Some(path);
		}
	}

	/// One buffer must reproduce the complete scene, independently of focus.
	fn direct_scanout_source(&self, cursor_visible: bool) -> Result<DirectSource, DirectReject> {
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
	fn direct_scene_eligibility(
		&self,
		cursor: bool,
		notification: bool,
		allow_scaling: bool,
	) -> Result<DirectSource, DirectReject> {
		// Reject cheap O(1) scene flags before walking the window's surface
		// tree in `compute_output_scale()`. Priority matches `SceneExtras::rejection`:
		// ForcedComposition, Cursor, Overlay, Notification, ExternalOverlay,
		// Dropdown and Decoration all precede Scaling and FractionalScale.
		let base_extras = super::capture::SceneExtras {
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
				super::capture::direct_scaling_contract_matches(
					self.encoder_scaling_fit.load(Ordering::Acquire),
					self.upscale_scaler,
					self.upscale_filter,
					self.global_scale,
					scale,
					origin,
				)
			});
		let extras = super::capture::SceneExtras {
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
				super::scaling::UpscaleScaler::Auto | super::scaling::UpscaleScaler::Fit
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
			super::color_management::ImageDescription::to_frame_color_space,
		);
		if color_space == FrameColorSpace::Gamma22 || (!self.hdr && color_space.is_hdr()) {
			return Err(DirectReject::ForcedComposition);
		}
		let hdr_metadata = color_description
			.filter(|_| color_space.is_hdr())
			.and_then(super::color_management::ColorManagementState::description_hdr_metadata);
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
	/// `fit_viewport` rectangle; see [`super::capture::direct_layer_rejection`]).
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
			Option<super::color_management::ImageDescription>,
			smithay::utils::Size<i32, Logical>,
		),
		DirectReject,
	> {
		let read_color = self.color_management.is_some();
		let mut top: Option<(
			Option<smithay::backend::renderer::utils::Buffer>,
			Option<super::color_management::ImageDescription>,
			super::capture::TreeLayer,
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
				let layer = super::capture::TreeLayer {
					view,
					buffer_scale: data.buffer_scale(),
					transform: data.buffer_transform(),
					opaque,
					root: surface == root,
				};
				let buffer_size = data.buffer_size().map(|s| smithay::utils::Size::from((s.w, s.h)));
				drop(data);
				let color_description = read_color
					.then(|| super::color_management::ColorManagementState::committed_description(states))
					.flatten();
				top = Some((dmabuf_buffer, color_description, layer, buffer_size));
			},
			|_, _, _| true,
		);
		match super::capture::direct_layer_rejection(top.as_ref().map(|(_, _, layer, _)| *layer), expected_size) {
			None => {
				self.surface_tree_report.set(None);
				let (dmabuf_buffer, color_description, _, _) = top.expect("an accepted layer exists");
				Ok((dmabuf_buffer, color_description, expected_size))
			},
			Some(reason) => {
				if allow_viewport_scale
					&& let Some((dmabuf_buffer, color_description, layer, buffer_size)) = &top
					&& layer.opaque
					&& let Some(buf) = super::capture::viewport_scaled_buffer_size(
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

	/// The visible cursor as a late-composition overlay, positioned exactly
	/// where `render_and_export` would draw it. `None` when GLES composition
	/// is needed to reproduce it (scaled, transformed, cropped, DMA-BUF or
	/// multi-surface cursors). Callers have already excluded output scaling.
	fn cursor_overlay(&mut self, presented: &CursorImageStatus) -> Option<super::frame::FrameOverlay> {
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
				let (commit, hotspot, offset, miss_buffer) = compositor::with_states(surface, |states| {
					if read_color
						&& super::color_management::ColorManagementState::committed_description(states)
							.map(super::color_management::ImageDescription::to_frame_color_space)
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
						let image = Arc::new(super::frame::OverlayImage {
							generation: cursor::next_overlay_generation(),
							width,
							height,
							format: super::frame::OverlayFormat::Bgra8,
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
		Some(super::frame::FrameOverlay {
			content: super::frame::OverlayContent::Pixels(image),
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
	fn notification_overlay(&mut self) -> Result<Option<(super::frame::FrameOverlay, Option<HeldBuffer>)>, ()> {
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
			let layer = super::frame::FrameOverlay {
				content: super::frame::OverlayContent::Dmabuf {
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
				let image = Arc::new(super::frame::OverlayImage {
					generation: cursor::next_overlay_generation(),
					width,
					height,
					format: super::frame::OverlayFormat::Bgra8,
					pixels,
				});
				self.notification_pixels = Some((id, commit, image.clone()));
				image
			},
		};
		let layer = super::frame::FrameOverlay {
			content: super::frame::OverlayContent::Pixels(image),
			x,
			y,
			opacity,
		};
		Ok(Some((layer, None)))
	}

	/// Layers the encoder must composite so the frame equals full composition,
	/// bottom to top, plus a client buffer to hold. Requires the rest of the
	/// scene to be directly exportable.
	fn late_layers(
		&mut self,
		cursor_presented: Option<&CursorImageStatus>,
		caps: super::admission::OverlayCaps,
	) -> Result<(DirectSource, super::frame::FrameOverlays, Option<HeldBuffer>), DirectReject> {
		let source = self.direct_scene_eligibility(false, false, false)?;
		if !super::capture::late_layers_blend_over(source.color_space, caps) {
			return Err(if cursor_presented.is_some() {
				DirectReject::Cursor
			} else {
				DirectReject::Notification
			});
		}
		let mut layers: super::frame::FrameOverlays = Default::default();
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

	/// Service producer lifecycle on a refresh tick that publishes no capture.
	/// Frame callbacks allow the game to commit its newest buffer. Presentation
	/// feedback for skipped commits is discarded, never reported as displayed.
	fn service_uncaptured_frame(&mut self) {
		let mut feedback = OutputPresentationFeedback::new(&self.output);
		for window in self.space.elements() {
			window.send_frame(
				&self.output,
				self.clock.now(),
				Some(std::time::Duration::ZERO),
				|_, _| Some(self.output.clone()),
			);
			window.take_presentation_feedback(
				&mut feedback,
				|_, _| Some(self.output.clone()),
				|_, _| {
					smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::empty()
				},
			);
		}
		// Dropping feedback sends wp_presentation_feedback.discarded.
		drop(feedback);
		if let Err(error) = self.display_handle.flush_clients() {
			tracing::error!(%error, "Failed to flush uncaptured frame callbacks");
		}
	}

	/// Refresh tick for `deadline`: the only capture clock and the only source
	/// of frame callbacks. A capture, when admitted, precedes the callbacks.
	pub fn refresh_tick(&mut self, deadline: std::time::Instant) {
		if self.capture_schedule.begin_tick() && self.log_stats {
			self.cadence.expired_slots += 1;
		}
		self.capture_deadline = deadline;
		self.capture_trigger = super::capture::CaptureTrigger::Refresh;
		self.render_and_export(true);
	}

	/// Switch capture pacing for the next client epoch. Deferred slots, pending
	/// flips and limiter phase belong to the previous pacing and are dropped.
	pub(crate) fn set_capture_pacing(&mut self, pacing: crate::session::capture::CapturePacing) {
		if pacing == self.capture_pacing {
			return;
		}
		self.capture_pacing = pacing;
		self.capture_schedule.begin_tick();
		self.flip_limiter.set_interval(self.refresh_interval());
		self.last_flip_at = None;
		self.flip_requested_at = None;
		self.vrr_capture_pending = false;
		if let Some(timer) = self.flip_timer.take() {
			self.handle.remove(timer);
		}
		// Whatever is on screen now is the first content of the new pacing.
		self.screen_dirty = true;
		tracing::info!(capture_pacing = pacing.as_str(), "Capture pacing changed");
	}

	/// Content changed at `at` (a latched commit). Under VRR pacing this asks
	/// for a flip as soon as the limiter allows; fixed pacing waits for the tick.
	pub(super) fn note_content_change(&mut self, at: std::time::Instant) {
		self.content_changed_at = Some(self.content_changed_at.map_or(at, |previous| previous.max(at)));
		if self.capture_pacing != crate::session::capture::CapturePacing::Vrr {
			return;
		}
		self.flip_requested_at.get_or_insert(at);
		if self.flip_scheduled || self.flip_timer.is_some() {
			// Coalesced into the flip already scheduled.
			return;
		}
		self.flip_scheduled = true;
		// Run after the current dispatch, so every commit of this batch of
		// client requests is latched before the scene is captured.
		self.handle.insert_idle(|state| {
			state.flip_scheduled = false;
			state.vrr_flip(super::capture::CaptureTrigger::Presentation);
		});
	}

	/// VRR pacing: a flip is one capture opportunity followed by frame
	/// callbacks, like a variable-refresh panel showing a new frame. The
	/// limiter keeps the average at or below the negotiated rate.
	fn vrr_flip(&mut self, trigger: super::capture::CaptureTrigger) {
		if self.capture_pacing != crate::session::capture::CapturePacing::Vrr {
			self.flip_requested_at = None;
			return;
		}
		let now = std::time::Instant::now();
		// The heartbeat runs only after a quiet interval, so it never needs the
		// limiter; counting it would hold back the source's next real frame.
		let due = if trigger == super::capture::CaptureTrigger::Heartbeat {
			now
		} else {
			self.flip_limiter.next_delivery(now)
		};
		if due > now {
			if self.flip_timer.is_none() {
				if self.log_stats {
					self.cadence.limited_flips += 1;
				}
				let timer = smithay::reexports::calloop::timer::Timer::from_deadline(due);
				match self.handle.insert_source(timer, move |_, _, state: &mut Self| {
					state.flip_timer = None;
					// The source outpaces the rate: its content is sampled at
					// this flip, so the flip, not the latch, is the content time.
					state.content_changed_at = None;
					state.vrr_flip(trigger);
					smithay::reexports::calloop::timer::TimeoutAction::Drop
				}) {
					Ok(token) => self.flip_timer = Some(token),
					Err(error) => {
						// The idle heartbeat still services the output.
						tracing::warn!(%error, "Failed to arm the VRR flip timer");
					},
				}
			}
			return;
		}
		if trigger != super::capture::CaptureTrigger::Heartbeat {
			self.flip_limiter.delivered(now);
		}
		self.last_flip_at = Some(now);
		self.capture_deadline = self.flip_requested_at.take().unwrap_or(now);
		self.capture_trigger = trigger;
		self.render_and_export(true);
	}

	/// VRR pacing heartbeat from the refresh timer. Returns the next deadline.
	/// It flips only after a full refresh interval without one, servicing
	/// cursor movement, keepalive captures and idle frame callbacks without
	/// forming a second capture grid next to the source's own cadence.
	pub fn vrr_heartbeat(&mut self, now: std::time::Instant) -> std::time::Instant {
		let interval = self.refresh_interval();
		if self.flip_limiter.interval() != interval {
			self.flip_limiter.set_interval(interval);
		}
		if let Some(last) = self.last_flip_at
			&& last + interval > now
		{
			self.next_refresh_at = last + interval;
			return self.next_refresh_at;
		}
		if self.flip_timer.is_none() && !self.flip_scheduled {
			self.flip_requested_at.get_or_insert(now);
			self.vrr_flip(super::capture::CaptureTrigger::Heartbeat);
		}
		self.next_refresh_at = self.last_flip_at.map_or(now, |last| last.max(now)) + interval;
		self.next_refresh_at
	}

	/// Consumer demand: complete this refresh slot's deferred capture, if the
	/// scene still holds the content of the slot's deadline. Demand never
	/// opens a slot, sends frame callbacks or resolves presentation feedback.
	///
	/// Under VRR pacing, demand completes a flip that found no credit with the
	/// newest scene: the content is source-timed, so a later capture moves
	/// only its transmit time, never its timestamp.
	pub fn complete_deferred_capture(&mut self) {
		if self.capture_pacing == crate::session::capture::CapturePacing::Vrr {
			if self.vrr_capture_pending {
				self.capture_trigger = super::capture::CaptureTrigger::Pending;
				self.capture_deadline = std::time::Instant::now();
				self.render_and_export(false);
			}
			return;
		}
		match self.capture_schedule.demand(self.commit_generation) {
			super::capture::DemandOpportunity::None => {},
			super::capture::DemandOpportunity::Superseded => {
				if self.log_stats {
					self.cadence.superseded_slots += 1;
				}
			},
			super::capture::DemandOpportunity::Capture(slot) => {
				self.capture_deadline = slot.deadline;
				self.capture_trigger = super::capture::CaptureTrigger::DeferredSlot;
				self.render_and_export(false);
			},
		}
	}

	/// Diagnostics for a commit of the focused application surface.
	pub(super) fn note_source_commit(&mut self) {
		self.source_commit_generation = self.source_commit_generation.wrapping_add(1);
		if !self.log_stats {
			return;
		}
		let interval = std::time::Duration::from_nanos(
			1_000_000_000_000 / self.output.current_mode().map_or(60_000, |mode| mode.refresh.max(1)) as u64,
		);
		let now = std::time::Instant::now();
		// `next_refresh_at` is the upcoming tick unless that tick is overdue.
		let last_deadline = if self.next_refresh_at > now {
			self.next_refresh_at.checked_sub(interval).unwrap_or(now)
		} else {
			self.next_refresh_at
		};
		self.cadence
			.record_source_commit(now.saturating_duration_since(last_deadline));
	}

	/// Bookkeeping for a frame accepted by the consumer.
	fn capture_published(&mut self, now: std::time::Instant, source_time: std::time::Instant) {
		self.screen_dirty = false;
		self.last_frame_sent_at = now;
		self.capture_schedule.captured();
		self.vrr_capture_pending = false;
		self.content_changed_at = None;
		let trigger = self.capture_trigger;
		self.cadence.record(
			now,
			self.capture_deadline,
			source_time,
			trigger,
			self.commit_generation,
			self.source_commit_generation,
		);
		tracing::trace!(
			?trigger,
			lateness_us = now.saturating_duration_since(self.capture_deadline).as_micros() as u64,
			commit_generation = self.commit_generation,
			"Capture published"
		);
	}

	/// Whether this capture opportunity sends frame callbacks. With
	/// `detached_frame_rate` set and no client receiving the stream, they go
	/// out at that rate instead, so a game paced by them (most, through FIFO
	/// presentation) renders less while nobody watches; buffer releases, input
	/// and the capture grid are unaffected, so a returning client gets the
	/// stream rate on the next tick.
	fn callbacks_due(&mut self, requested: bool) -> bool {
		let throttled = self.detached_frame_rate != 0 && !self.frame_tx.delivering();
		if throttled != self.callbacks_throttled {
			self.callbacks_throttled = throttled;
			if throttled {
				tracing::info!(
					frame_rate = self.detached_frame_rate,
					"No client receives the stream; slowing frame callbacks"
				);
			} else {
				tracing::info!("A client receives the stream again; frame callbacks at the stream rate");
			}
		}
		if !requested || !throttled {
			return requested;
		}
		let now = std::time::Instant::now();
		if !detached_callbacks_due(
			now.duration_since(self.last_detached_callbacks),
			self.detached_frame_rate,
			self.refresh_interval(),
		) {
			return false;
		}
		self.last_detached_callbacks = now;
		true
	}

	/// The lowest free capture slot, allocating one if every allocated slot is
	/// still read by the encoder. Reusing the lowest slot keeps damage-tracked
	/// redraws small and lets the others fall idle and be released.
	fn acquire_capture_slot(&mut self) -> Option<usize> {
		if let Some(idx) = self
			.buffer_pool
			.iter()
			.position(|slot| slot.as_ref().is_some_and(|slot| slot.consumed.load(Ordering::Acquire)))
		{
			return Some(idx);
		}
		let Some(idx) = self.buffer_pool.iter().position(Option::is_none) else {
			tracing::trace!("Every capture buffer is still in use by the encoder, skipping frame");
			return None;
		};
		match allocate_capture_slot(
			&mut self.allocator,
			&self.importable,
			(self.width, self.height),
			self.render_fourcc,
			&self.render_modifiers,
		) {
			Ok(slot) => {
				tracing::debug!(slot = idx, "Allocated a GBM capture buffer");
				self.buffer_pool[idx] = Some(slot);
				self.buffer_last_rendered_at[idx] = None;
				self.capture_slot_failed = false;
				Some(idx)
			},
			Err(error) => {
				if !std::mem::replace(&mut self.capture_slot_failed, true) {
					tracing::warn!(%error, "Skipping composited captures until a capture buffer can be allocated");
				}
				None
			},
		}
	}

	/// Free capture slots unused for [`CAPTURE_SLOT_IDLE`]. Frames already
	/// exported from a slot hold their own reference to its DMA-BUF.
	fn release_idle_capture_slots(&mut self) {
		let now = std::time::Instant::now();
		for (idx, entry) in self.buffer_pool.iter_mut().enumerate() {
			if entry.as_ref().is_some_and(|slot| {
				slot.consumed.load(Ordering::Acquire) && now.duration_since(slot.last_used) >= CAPTURE_SLOT_IDLE
			}) {
				*entry = None;
				self.buffer_last_rendered_at[idx] = None;
				self.gles_cache_stale = true;
				tracing::debug!(slot = idx, "Released an idle GBM capture buffer");
			}
		}
	}

	/// Capture for a refresh tick (`send_callbacks`) or a deferred slot.
	fn render_and_export(&mut self, send_callbacks: bool) {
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
		let tick = super::capture::prepare_capture_recycling(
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
				if self.frame_tx.overlay_caps() != super::admission::OverlayCaps::NONE =>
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
		exported_frame.origin = super::frame::CaptureOrigin {
			path: super::frame::CapturePath::Composited,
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
			Err(super::admission::CaptureSendError::Disconnected) => {
				consumed.store(true, Ordering::Release);
				tracing::debug!("Frame channel disconnected, compositor stopping.");
			},
			Err(super::admission::CaptureSendError::Full) => {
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

	/// Send frame callbacks (on a refresh tick) and presentation feedback for
	/// the frame just composited, and flush them to clients.
	fn present(&mut self, mut feedback: OutputPresentationFeedback, send_callbacks: bool) {
		if send_callbacks {
			self.space.elements().for_each(|window| {
				window.send_frame(
					&self.output,
					self.clock.now(),
					Some(std::time::Duration::ZERO),
					|_, _| Some(self.output.clone()),
				);
			});
		}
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
		// Flush the frame callbacks (and any other pending events) to
		// clients immediately. Without this, the wl_callback.done events
		// sit in the outgoing buffer until the next Wayland socket
		// activity (e.g. mouse movement), starving the client's present
		// loop.
		if let Err(e) = self.display_handle.flush_clients() {
			tracing::error!("Failed to flush clients after render: {e}");
		}
	}

	/// [`Self::present`] once `fence` (the render's `sync_file`) signals,
	/// without blocking this thread; the next capture attempt presents it
	/// first if the render is still running then.
	fn defer_presentation(
		&mut self,
		fence: std::os::fd::OwnedFd,
		feedback: OutputPresentationFeedback,
		send_callbacks: bool,
	) {
		self.finish_deferred_presentation();
		let source = smithay::reexports::calloop::generic::Generic::new(
			fence,
			smithay::reexports::calloop::Interest::READ,
			smithay::reexports::calloop::Mode::OneShot,
		);
		match self.handle.insert_source(source, |_, _, state: &mut Self| {
			// The source removes itself.
			if let Some(pending) = state.deferred_presentation.as_mut() {
				pending.token = None;
			}
			state.finish_deferred_presentation();
			Ok(smithay::reexports::calloop::PostAction::Remove)
		}) {
			Ok(token) => {
				self.deferred_presentation = Some(DeferredPresentation {
					feedback,
					send_callbacks,
					token: Some(token),
				});
			},
			Err(error) => {
				tracing::warn!(%error, "Cannot watch the render fence; presenting now");
				self.present(feedback, send_callbacks);
			},
		}
	}

	/// Present a deferred frame now (its fence signaled, or a newer capture
	/// is due).
	fn finish_deferred_presentation(&mut self) {
		let Some(pending) = self.deferred_presentation.take() else {
			return;
		};
		if let Some(token) = pending.token {
			self.handle.remove(token);
		}
		self.present(pending.feedback, pending.send_callbacks);
	}

	/// Attempt direct DMA-BUF scanout, bypassing compositor rendering.
	///
	/// Returns `Ok` if a frame was successfully exported directly from
	/// the client's DMA-BUF, skipping the GBM pool and GL compositing, or the
	/// condition that ruled it out.
	/// This preserves pixel-exact content (important for HDR/PQ) and
	/// reduces GPU usage and latency.
	fn try_direct_scanout(
		&mut self,
		credit: &mut Option<super::admission::CaptureCredit>,
		send_callbacks: bool,
		source: DirectSource,
		overlays: super::frame::FrameOverlays,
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
		exported_frame.origin = super::frame::CaptureOrigin {
			path: if overlays.iter().any(Option::is_some) {
				super::frame::CapturePath::DirectLate
			} else {
				super::frame::CapturePath::Direct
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
			Err(super::admission::CaptureSendError::Disconnected) => {
				consumed.store(true, Ordering::Release);
				tracing::debug!("Frame channel disconnected, compositor stopping.");
			},
			Err(super::admission::CaptureSendError::Full) => {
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

	/// Clear all dropdown/override windows.
	///
	/// Gamescope: `wlserver_clear_dropdowns()` — clears all dropdown surfaces
	/// when focus changes. This ensures dropdowns don't persist across focus
	/// changes and don't interfere with the new focus window.
	pub fn clear_dropdowns(&mut self) {
		if let Some(override_win) = self.override_window.take() {
			self.focus_state.mark_dirty();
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
				super::focus::WindowFlags::NOTIFICATION
					| super::focus::WindowFlags::OVERLAY
					| super::focus::WindowFlags::EXTERNAL_OVERLAY,
			)
		}) {
			tracing::debug!(
				target: "focus",
				window_id = window.x11_surface().map(|x| x.window_id()),
				"Rejecting dropdown: conflicts with notification window"
			);
			return false;
		}
		if self.external_overlay_window.as_ref() == Some(&window) {
			tracing::debug!(
				target: "focus",
				window_id = window.x11_surface().map(|x| x.window_id()),
				"Rejecting dropdown: conflicts with external overlay window"
			);
			return false;
		}

		self.override_window = Some(window.clone());
		self.focus_state.mark_dirty();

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

	/// Start the XWayland server so X11 applications can connect.
	///
	/// Spawns the XWayland process and registers it as a calloop
	/// event source. When XWayland signals readiness, the X11 window
	/// manager is started and DISPLAY is set for child processes.
	pub fn start_xwayland(&mut self) {
		use smithay::wayland::compositor::CompositorHandler;
		use smithay::xwayland::{XWayland, XWaylandEvent};

		// Log XWayland stderr to a file for debugging.
		let log_dir = std::env::temp_dir().join("moonshine");
		let _ = std::fs::create_dir_all(&log_dir);
		let xwayland_log_stderr = std::fs::File::create(log_dir.join("xwayland.log"))
			.map(std::process::Stdio::from)
			.unwrap_or_else(|_| std::process::Stdio::null());
		let xwayland_log_stdout = std::fs::File::create(log_dir.join("xwayland_stdout.log"))
			.map(std::process::Stdio::from)
			.unwrap_or_else(|_| std::process::Stdio::null());

		// Log key environment state before spawning.
		tracing::debug!(
			wayland_display = %self.wayland_display,
			xdg_runtime_dir = ?std::env::var("XDG_RUNTIME_DIR"),
			"Spawning XWayland"
		);

		// Smithay forks Xwayland from this thread; the before/after snapshot
		// identifies exactly that child so teardown can own its lifetime.
		let children_before = super::xwayland_process::thread_children();
		let (xwayland, client) = match XWayland::spawn(
			&self.display_handle,
			None,
			std::env::var("MOONSHINE_WAYLAND_DEBUG")
				.ok()
				.map(|_| ("WAYLAND_DEBUG", "1")),
			// Emulate RandR so games can change resolution: without it Xwayland
			// accepts the request but the mode never changes, leaving games
			// stuck. Games launched through wlroots/gamescope get this flag.
			std::iter::once("-force-xrandr-emulation"),
			true,
			xwayland_log_stdout,
			xwayland_log_stderr,
			|_| (),
		) {
			Ok(result) => result,
			Err(e) => {
				tracing::error!("Failed to spawn XWayland: {e}");
				return;
			},
		};
		self.xwayland_process = match children_before
			.and_then(|before| super::xwayland_process::OwnedChild::adopt_new_child(&before, "Xwayland"))
		{
			Ok(process) => Some(process),
			Err(error) => {
				// Teardown still closes every connection; it just cannot bound
				// or verify the process exit without a pidfd.
				tracing::warn!(%error, "Could not take ownership of the XWayland process; its exit cannot be verified");
				None
			},
		};
		self.xwayland_client = Some(client.clone());
		tracing::debug!(
			display_number = xwayland.display_number(),
			pid = self.xwayland_process.as_ref().map(|process| process.pid()),
			"XWayland process spawned, waiting for readiness."
		);

		let ret = self
			.handle
			.insert_source(xwayland, move |event, _, data: &mut MoonshineCompositor| match event {
				XWaylandEvent::Ready {
					x11_socket,
					display_number,
				} => {
					// Set the client compositor scale to 1.0 (no HiDPI scaling for XWayland).
					data.client_compositor_state(&client).set_client_scale(1.0);

					let wm = smithay::xwayland::X11Wm::start_wm(
						data.handle.clone(),
						&data.display_handle,
						x11_socket,
						client.clone(),
					)
					.expect("Failed to start X11 window manager.");

					tracing::debug!(display_number, "XWayland ready.");

					data.xwm = Some(wm);
					data.xdisplay = Some(display_number);

					// Open an X11 connection to the XWayland display for
					// reading root window properties (Steam focus control).
					if data.x11_focus.is_none() {
						data.x11_focus = super::x11_focus::X11Focus::open(display_number);
						data.watch_steam_focus_control();
					}

					// Notify the session thread that XWayland is ready.
					if let Some(tx) = data.xdisplay_tx.take() {
						let _ = tx.send(super::CompositorReady {
							display: crate::session::capture::ApplicationDisplay {
								xdisplay: display_number,
								wayland_display: data.wayland_display.clone(),
							},
							capabilities: data.capabilities.clone(),
						});
					}
				},
				XWaylandEvent::Error => {
					tracing::error!("XWayland crashed on startup.");
				},
			});

		match ret {
			Ok(token) => self.xwayland_token = Some(token),
			Err(e) => tracing::error!("Failed to insert XWayland source into event loop: {e}"),
		}
	}

	/// Watch the root window for Steam focus-control changes.
	///
	/// Steam signals "the game is up, focus it" by reordering
	/// `GAMESCOPECTRL_BASELAYER_APPID` on the root window. Nothing else in the
	/// compositor wakes on that: `XwmHandler::property_notify` only fires for
	/// windows the XWM manages, and once a game is running and steady no window
	/// event triggers a re-evaluation. Without this source the handoff is read
	/// exactly once — while the Steam UI is still legitimately in front — and
	/// focus never moves to the game.
	fn watch_steam_focus_control(&mut self) {
		let Some(x11_focus) = self.x11_focus.as_ref() else {
			return;
		};
		if !x11_focus.watch_focus_control() {
			tracing::warn!(target: "focus", "Failed to select root PropertyNotify; Steam focus handoff will be missed");
			return;
		}
		let Some(fd) = x11_focus.connection_fd() else {
			tracing::warn!(target: "focus", "No X11 connection fd; Steam focus handoff will be missed");
			return;
		};

		// Safety: the fd belongs to `self.x11_focus`, which outlives this
		// source — `shutdown_session_processes` removes the source before
		// dropping `X11Focus` and closing the display.
		let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
		let source = calloop::generic::Generic::new(borrowed, calloop::Interest::READ, calloop::Mode::Level);
		match self.handle.insert_source(source, |_, _, state: &mut Self| {
			let events = state
				.x11_focus
				.as_ref()
				.map(|x11_focus| x11_focus.drain_events())
				.unwrap_or_default();
			if events.focus_control_changed {
				state.reevaluate_focus();
			}
			if events.keyboard_focus_lost {
				state.reclaim_keyboard_focus();
			}
			if events.active_window_changed {
				state.restore_active_window();
			}
			Ok(calloop::PostAction::Continue)
		}) {
			Ok(token) => {
				self.x11_focus_token = Some(token);
				tracing::debug!(target: "focus", fd, "Watching root window for Steam focus control changes");
			},
			Err(e) => {
				tracing::error!("Failed to insert X11 focus control source: {e}");
			},
		}
	}

	/// Release the session's own X11 helpers before XWayland is terminated.
	///
	/// Stops accepting Wayland clients and closes the focus-control X11
	/// connection. The X11 window manager stays alive: Smithay's X11 event
	/// source dispatches into it until it observes the WM connection close in
	/// [`Self::terminate_xwayland`].
	pub fn shutdown_session_processes(&mut self) {
		self.gpu_timer.destroy(&mut self.renderer);
		if let Some(token) = self.wayland_socket_token.take() {
			self.handle.remove(token);
			tracing::debug!(wayland_display = %self.wayland_display, "Removed Wayland listening socket source");
		}

		// Remove the root-window PropertyNotify source before the connection
		// goes away: its fd is borrowed from `x11_focus`, so closing the
		// display first would leave a stale fd registered with the event loop.
		if let Some(token) = self.x11_focus_token.take() {
			self.handle.remove(token);
			tracing::debug!(target: "focus", "Removed X11 focus control source");
		}

		// Clear the X11 focus control connection so reevaluate_focus
		// can't read from a dead X11 display during cleanup.
		if self.x11_focus.take().is_some() {
			tracing::debug!("Cleared X11 focus control connection");
		}
	}

	/// Terminate the session-owned XWayland and release everything tied to it.
	///
	/// Dropping Smithay's handles is not sufficient: its X11 event source keeps
	/// a loop handle (a reference cycle that calloop never breaks), and
	/// `XWayland`'s drop only marks the Wayland client killed without closing
	/// its socket or signalling the process. This disconnects the client and
	/// closes its socket now, waits for the process with a bound (escalating
	/// to `SIGKILL` through its pidfd), lets the X11 source observe the closed
	/// WM connection and remove itself, and finally removes the XWayland
	/// source, which unlinks the display lock and listening sockets.
	///
	/// `close_client` must dispatch that one client so the Display runs its
	/// dead-client cleanup; `dispatch_loop` runs one bounded loop iteration.
	///
	/// Returns `Err` only if the process is provably still alive. The caller
	/// must not report the session stopped in that case.
	pub fn terminate_xwayland(
		&mut self,
		mut close_client: impl FnMut(&mut Self, smithay::reexports::wayland_server::backend::ClientId),
		mut dispatch_loop: impl FnMut(&mut Self, std::time::Duration),
	) -> Result<(), String> {
		const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
		const EXIT_AFTER_KILL: std::time::Duration = std::time::Duration::from_secs(1);
		const XWM_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

		if let Some(client) = self.xwayland_client.take() {
			self.display_handle.backend_handle().kill_client(
				client.id(),
				smithay::reexports::wayland_server::backend::DisconnectReason::ConnectionClosed,
			);
			// Killing only marks the client; cleanup closes its socket, which
			// is what makes Xwayland exit.
			close_client(self, client.id());
		}

		let result = match self.xwayland_process.as_ref() {
			Some(process) => match process.terminate(EXIT_GRACE, EXIT_AFTER_KILL) {
				Ok(super::xwayland_process::Termination::Exited) => {
					tracing::debug!(pid = process.pid(), "XWayland exited");
					Ok(())
				},
				Ok(super::xwayland_process::Termination::Killed) => {
					tracing::warn!(pid = process.pid(), "XWayland did not exit after disconnect; killed it");
					Ok(())
				},
				Err(error) => Err(format!(
					"XWayland (pid {}) could not be stopped: {error}",
					process.pid()
				)),
			},
			None => Ok(()),
		};

		// With the process gone the WM connection is closed: Smithay's event
		// thread exits and its channel source reports `Closed` and removes
		// itself, breaking its loop-handle cycle. Keep the WM alive until then;
		// queued X11 events are still dispatched into it.
		if result.is_ok() && self.xwm.is_some() {
			let deadline = std::time::Instant::now() + XWM_DRAIN;
			while !self.xwm_disconnected {
				let remaining = deadline.saturating_duration_since(std::time::Instant::now());
				if remaining.is_zero() {
					tracing::warn!("X11 window manager connection did not report closure");
					break;
				}
				dispatch_loop(self, remaining.min(std::time::Duration::from_millis(50)));
			}
		}
		if self.xwm.take().is_some() {
			tracing::debug!("Dropped X11 window manager");
		}
		// Drops Smithay's `XWayland`, releasing the X11 display lock file and
		// listening sockets with it.
		if let Some(token) = self.xwayland_token.take() {
			self.handle.remove(token);
		}
		if result.is_ok() {
			self.xwayland_process = None;
		}
		result
	}
}

/// Content time of a capture, carried to the RTP timeline. Fixed pacing
/// samples the scene as of its refresh deadline; VRR pacing uses the latch
/// time of the newest captured content (or `now` for a cursor or keepalive
/// capture), never later than the capture itself.
fn capture_source_time(
	pacing: crate::session::capture::CapturePacing,
	deadline: std::time::Instant,
	content_changed_at: Option<std::time::Instant>,
	now: std::time::Instant,
) -> std::time::Instant {
	match pacing {
		crate::session::capture::CapturePacing::Fixed => deadline,
		crate::session::capture::CapturePacing::Vrr => content_changed_at.map_or(now, |at| at.min(now)),
	}
}

/// Refresh reported in presentation feedback: a fixed period, or under VRR
/// pacing the minimum period of a variable-refresh output.
fn presentation_refresh(pacing: crate::session::capture::CapturePacing, period: std::time::Duration) -> Refresh {
	match pacing {
		crate::session::capture::CapturePacing::Fixed => Refresh::Fixed(period),
		crate::session::capture::CapturePacing::Vrr => Refresh::Variable(period),
	}
}

/// One refresh interval of an output mode (millihertz), 60 Hz when unset.
fn refresh_interval_for(mode: Option<Mode>) -> std::time::Duration {
	std::time::Duration::from_nanos(1_000_000_000_000 / mode.map_or(60_000, |mode| mode.refresh.max(1)) as u64)
}

impl MoonshineCompositor {
	/// Whether `window` is Steam's own UI behind a focused game; see
	/// [`hidden_behind_focus`].
	pub(crate) fn hides_behind_focus(&self, window: &smithay::desktop::Window) -> bool {
		let game_focus = self
			.focused_window
			.as_ref()
			.filter(|focus| self.window_metadata.get(*focus).is_some_and(|m| !m.is_steam()));
		hidden_behind_focus(
			window,
			self.window_metadata.get(window),
			game_focus,
			self.input_focus_window.as_ref(),
		)
	}
}

/// Whether `window` (with metadata `meta`) is Steam's own UI behind
/// `game_focus`, a focused window that is not Steam's (see
/// [`super::focus::WindowMetadata::is_steam_backdrop`]): neither drawn nor
/// given pointer input, so a game smaller than the output is surrounded by
/// black that does not click through to Steam. Steam's window that takes
/// input over the game (`input_focus`) stays.
fn hidden_behind_focus(
	window: &smithay::desktop::Window,
	meta: Option<&super::focus::WindowMetadata>,
	game_focus: Option<&smithay::desktop::Window>,
	input_focus: Option<&smithay::desktop::Window>,
) -> bool {
	game_focus.is_some_and(|focus| focus != window)
		&& input_focus != Some(window)
		&& meta.is_some_and(|m| m.is_steam_backdrop())
}

/// Where `window`'s root surface is drawn in the scene: its place in the
/// space, less the offset of its geometry inside the surface (as Smithay's
/// own space rendering places it). X11 windows sit where the X server has
/// them, so a window Wine placed away from the origin is drawn where pointer
/// input finds it.
fn surface_origin(space: &Space<smithay::desktop::Window>, window: &smithay::desktop::Window) -> Point<i32, Logical> {
	space.element_location(window).unwrap_or_default() - window.geometry().loc
}

fn select_surface_source_size(surface_size: Option<(i32, i32)>, buffer_size: Option<(i32, i32)>) -> Option<(i32, i32)> {
	surface_size.or(buffer_size)
}

/// The renderer's view of a surface, read inside a surface-tree traversal.
fn renderer_view(states: &compositor::SurfaceData) -> Option<smithay::backend::renderer::utils::SurfaceView> {
	states
		.data_map
		.get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()?
		.lock()
		.unwrap()
		.view()
}

#[cfg(test)]
mod tests {
	#[test]
	fn letterboxed_sdr_foreground_leaves_the_hdr_background_visible() {
		use super::super::scaling::{OutputScale, UpscaleScaler};
		use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
		use smithay::backend::renderer::element::{Element, Id, Kind};
		use smithay::utils::Rectangle;

		let layer = |size| {
			let buffer = SolidColorBuffer::new(size, [1.0; 4]);
			SolidColorRenderElement::from_buffer(&buffer, (0, 0), 1.0, 1.0, Kind::Unspecified)
		};
		let foreground = layer((2560, 1080));
		let game = layer((1920, 1080));
		let bounds = Rectangle::from_size((1920, 1080).into());
		let hdr = |id: &Id| (id == game.id()).then_some(());
		let visible = |transform| {
			let layers = [
				super::place_element(&foreground, transform, 1.0),
				super::place_element(&game, None, 1.0),
			];
			super::visible_hdr_source(layers.iter(), hdr, 1.0.into(), bounds).is_some()
		};
		assert!(!visible(None));
		let fit = OutputScale::for_source(UpscaleScaler::Fit, 1920.0, 1080.0, 2560.0, 1080.0, 1.0, 1.0);
		assert!(visible(Some((fit, (0, 0).into()))));
	}

	#[test]
	fn detached_callbacks_follow_the_configured_rate_on_the_refresh_grid() {
		use std::time::Duration;
		let ms = |v: f64| Duration::from_secs_f64(v / 1000.0);
		let tick = ms(1000.0 / 60.0);
		// 30 FPS on a 60 Hz grid: every second tick, even if it lands early.
		assert!(!super::detached_callbacks_due(tick, 30, tick));
		assert!(super::detached_callbacks_due(ms(33.2), 30, tick));
		// 10 FPS on a 120 Hz grid: every twelfth tick.
		let tick = ms(1000.0 / 120.0);
		assert!(!super::detached_callbacks_due(tick * 11, 10, tick));
		assert!(super::detached_callbacks_due(tick * 12, 10, tick));
		// A rate at or above the stream rate never withholds a tick.
		assert!(super::detached_callbacks_due(tick, 240, tick));
	}

	use super::{directly_exportable, require_importable, select_surface_source_size};

	/// Found on an RTX 3080 (2026-10-13): clients picked NVIDIA's compressed
	/// block-linear modifier, which EGL renders but Vulkan cannot import, and
	/// were composited every frame. Only importable pairs are preferred.
	#[test]
	fn only_formats_the_encoders_import_are_preferred() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::{Format, Fourcc, Modifier};
		const COMPRESSED_BLOCK_LINEAR: u64 = 0x0300_0000_00e0_8014;
		const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6014;
		let format = |code, modifier: u64| Format {
			code,
			modifier: Modifier::from(modifier),
		};
		let egl = [
			format(Fourcc::Xrgb8888, COMPRESSED_BLOCK_LINEAR),
			format(Fourcc::Xrgb8888, BLOCK_LINEAR),
			format(Fourcc::Xrgb8888, u64::from(Modifier::Linear)),
			format(Fourcc::Abgr2101010, COMPRESSED_BLOCK_LINEAR),
			format(Fourcc::Abgr2101010, BLOCK_LINEAR),
			format(Fourcc::Nv12, u64::from(Modifier::Linear)),
		];
		let importable = ImportableModifiers::from_pairs(vec![
			(Fourcc::Xrgb8888 as u32, BLOCK_LINEAR),
			(Fourcc::Xrgb8888 as u32, u64::from(Modifier::Linear)),
			(Fourcc::Abgr2101010 as u32, BLOCK_LINEAR),
		]);
		assert_eq!(
			directly_exportable(egl, &importable),
			[
				format(Fourcc::Xrgb8888, BLOCK_LINEAR),
				format(Fourcc::Xrgb8888, u64::from(Modifier::Linear)),
				format(Fourcc::Abgr2101010, BLOCK_LINEAR),
			]
		);
		assert!(directly_exportable(egl, &ImportableModifiers::default()).is_empty());
	}

	#[test]
	fn capture_allocation_rejects_substituted_modifiers_and_extra_planes() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
		use smithay::backend::allocator::{Fourcc, Modifier};
		let importable = ImportableModifiers::from_pairs(vec![(Fourcc::Xrgb8888 as u32, 0)]);
		let buffer = |modifier, planes| {
			let mut builder = Dmabuf::builder((64, 64), Fourcc::Xrgb8888, modifier, DmabufFlags::empty());
			for _ in 0..planes {
				let fd: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
				assert!(builder.add_plane(fd, 0, 256));
			}
			builder.build().unwrap()
		};
		assert!(require_importable(&importable, &buffer(Modifier::Linear, 1)).is_ok());
		let substituted = require_importable(&importable, &buffer(Modifier::Invalid, 1)).unwrap_err();
		assert!(substituted.contains("cannot import"), "{substituted}");
		assert!(require_importable(&importable, &buffer(Modifier::Linear, 2)).is_err());
	}

	#[test]
	fn multi_plane_modifier_accepts_single_bo_and_rejects_multi_bo_or_wrong_count() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
		use smithay::backend::allocator::{Fourcc, Modifier};
		const AMD_DCC_MOD: u64 = 0x0200_0000_0000_1803;
		let importable = ImportableModifiers::from_entries(vec![
			(Fourcc::Xrgb8888 as u32, u64::from(Modifier::Linear), 1),
			(Fourcc::Xrgb8888 as u32, AMD_DCC_MOD, 2),
		]);
		// Desktop Mode PipeWire queries keep single-plane modifiers only.
		assert_eq!(importable.modifiers(Fourcc::Xrgb8888 as u32), vec![0]);
		assert_eq!(importable.plane_count(Fourcc::Xrgb8888 as u32, AMD_DCC_MOD), Some(2));

		// Two planes backed by the same BO (duped fd) are accepted.
		let shared = tempfile::tempfile().unwrap();
		let duped: std::os::fd::OwnedFd = shared.try_clone().unwrap().into();
		let shared: std::os::fd::OwnedFd = shared.into();
		let mut single_bo = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(single_bo.add_plane(shared, 0, 256));
		assert!(single_bo.add_plane(duped, 16384, 64));
		assert!(require_importable(&importable, &single_bo.build().unwrap()).is_ok());

		// Two planes backed by distinct BOs are rejected.
		let fd_a: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let fd_b: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let mut multi_bo = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(multi_bo.add_plane(fd_a, 0, 256));
		assert!(multi_bo.add_plane(fd_b, 16384, 64));
		assert!(require_importable(&importable, &multi_bo.build().unwrap()).is_err());

		// Wrong plane count for the modifier (1 instead of 2) is rejected.
		let fd_c: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let mut too_few = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(too_few.add_plane(fd_c, 0, 256));
		assert!(require_importable(&importable, &too_few.build().unwrap()).is_err());
	}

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
