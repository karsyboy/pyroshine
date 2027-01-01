//! Compositor state and Smithay protocol handler implementations.
//!
//! `MoonshineCompositor` is the central state struct for the headless compositor.
//! All Smithay `delegate_*!` macros target this struct.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{ImportDma, TextureFilter};
use smithay::desktop::{PopupManager, Space, Window};
use smithay::input::tablet::TabletSeatTrait;
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1;
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::{BindError, Display, DisplayHandle};
use smithay::utils::{Clock, Logical, Monotonic, Point, Rectangle, Transform};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{DmabufFeedback, DmabufGlobal, DmabufState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::tablet_manager::TabletManagerState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xdg_activation::XdgActivationState;
use smithay::wayland::xwayland_shell::XWaylandShellState;

use super::KeyboardConfig;
use super::client_cursor::ClientCursor;
use super::clipboard::SessionClipboard;
use super::color_management::ColorManagementState;
use super::color_render::ColorShaders;
use super::config::CompositorConfig;
use super::cursor::{self, CursorState, PointerElement};
use super::focus::WindowMetadata;
use super::focus_windows::FocusWindows;
use super::graphics::Graphics;
use super::handle::{CompositorContext, CompositorOutputs};
use super::keyboard::SessionKeymap;
use super::scaling::UpscaleScaler;
use crate::session::capture::CaptureCapabilities;
use crate::session::capture::frame::FrameColorSpace;
use crate::session::status::ForegroundApplication;

mod buffers;
mod callback_delay;
mod direct;
mod elements;
mod export;
mod output_scale;
pub(super) use output_scale::PointerSceneMapping;
mod overlays;
mod pacing;
mod presentation;
mod processes;
mod scene;
mod stats;

use self::buffers::{CaptureBuffers, dmabuf_feedback};
use self::direct::ScanoutBuffers;
use self::overlays::LateLayerCache;
use self::pacing::{CapturePacer, refresh_interval_for};
use self::presentation::DeferredPresentation;
use self::processes::XWaylandSession;
use self::stats::CaptureStats;

/// Central compositor state for Moonshine's headless compositor.
///
/// Runs on a dedicated calloop thread; every Smithay `delegate_*!` macro targets
/// this struct. There is no physical display: frames are rendered to GBM buffers
/// or exported from the client's, and handed to the video encoder.
pub(crate) struct MoonshineCompositor {
	// -- Wayland plumbing --
	pub display_handle: DisplayHandle,
	pub handle: LoopHandle<'static, Self>,
	pub clock: Clock<Monotonic>,
	pub compositor_state: CompositorState,
	pub shm_state: ShmState,
	pub dmabuf_state: DmabufState,
	pub xdg_shell_state: XdgShellState,
	pub xwayland_shell_state: XWaylandShellState,
	pub seat_state: SeatState<Self>,
	pub data_device_state: DataDeviceState,
	/// Wayland `xdg-activation` state, the Wayland analog of X11's
	/// `_NET_ACTIVE_WINDOW`: clients request focus through it.
	pub activation_state: XdgActivationState,
	/// Color management protocol state (wp_color_management_v1).
	pub color_management: Option<ColorManagementState>,
	/// Deferred destructor events for wp_image_description_info_v1.
	///
	/// The `done()` event is a destructor that removes the object from
	/// wayland-backend's map. Sending it inside a `Dispatch::request`
	/// handler would panic because the backend tries to set user_data on
	/// the (now-deleted) child object after the handler returns. We
	/// collect them here and drain them right after `dispatch_clients`.
	pub deferred_info_done: Vec<WpImageDescriptionInfoV1>,
	_globals: HeldGlobals,
	/// Registration token for the compositor's Wayland listening socket.
	wayland_socket_token: Option<RegistrationToken>,
	/// Name of the compositor's Wayland socket in XDG_RUNTIME_DIR.
	pub wayland_display: String,

	// -- Output --
	pub output: Output,
	pub width: u32,
	pub height: u32,
	/// Whether the output is in HDR mode.
	pub hdr: bool,
	/// Cached logical output rectangle (`space.output_geometry(&output)`),
	/// refreshed whenever the output mode or scale changes.
	pub(super) cached_output_rect: Rectangle<i32, Logical>,
	/// The previous fullscreen swapchain while its toplevel's configure is in flight.
	retained_fullscreen_subsurface: Option<output_scale::RetainedFullscreenSubsurface>,
	/// The application's configured output scale. The current scale drops
	/// below it while a focused game is larger than the stream (see
	/// `fit_output_to_game`), and returns to it afterwards.
	pub(crate) base_output_scale: f64,
	pub(super) configured_output_scale: f64,
	/// Reported with readiness; `hdr()` says whether HDR can be switched on.
	capabilities: CaptureCapabilities,

	// -- Rendering --
	pub renderer: GlesRenderer,
	damage_tracker: OutputDamageTracker,
	color_shaders: ColorShaders,
	/// The target transfer function is part of every composited pixel.
	composition_color_space: FrameColorSpace,
	pub(super) auto_hdr: scene::AutoHdrDiagnostics,
	pub(super) auto_hdr_game_executable: Option<String>,
	/// Scaling mode used to fit the focused window to the output.
	pub upscale_scaler: UpscaleScaler,
	/// Texture filter used when scaling.
	pub upscale_filter: TextureFilter,
	/// Last texture filter applied to `renderer`, to skip redundant per-frame calls.
	applied_upscale_filter: Option<TextureFilter>,
	/// Overscan × magnification scale (`STEAM_SCREEN_SCALE` ×
	/// `STEAM_SCREEN_MAGNIFICATION`), normally 1.0.
	pub global_scale: f64,
	/// True when the active encoder aspect-fits scaled sources (`InputConverter`
	/// for conventional codecs); false for PyroWave, which stretches.
	encoder_scaling_fit: Arc<AtomicBool>,
	/// A client `wl_buffer` or a capture slot was dropped since the last tick.
	/// The GLES renderer keeps every imported or bound DMA-BUF (and so its GPU
	/// memory) until its caches are cleaned, which it otherwise only does after
	/// rendering; direct export never renders, so the tick cleans them instead.
	pub(super) gles_cache_stale: bool,

	// -- Capture --
	pub frame_tx: super::admission::CaptureSender,
	/// The GPU state of a capture is unknown; the event loop stops the session.
	pub(super) capture_failed: bool,
	capture_mode: super::CaptureMode,
	pub(super) pacing: CapturePacer,
	buffers: CaptureBuffers,
	scanout: ScanoutBuffers,
	late_layers: LateLayerCache,
	/// Presentation of a handed-over capture, waiting for its render fence.
	deferred_presentation: Option<DeferredPresentation>,
	pub(super) stats: CaptureStats,
	/// Set whenever visible content changes (surface commit, cursor move) and
	/// cleared after a frame is sent. While it is clear and a frame was sent less
	/// than a second ago, capture is skipped to save GPU, CPU and bandwidth.
	pub screen_dirty: bool,
	/// When a frame was last sent to the encoder.
	last_frame_sent_at: Instant,
	/// Cursor position of the last sent frame, to detect cursor-only changes
	/// without a surface commit.
	last_cursor_position: Point<f64, Logical>,

	// -- Input --
	pub seat: Seat<Self>,
	pub(super) input_sources: super::input::InputSources,
	pub(super) pen: super::input::PenState,
	/// Clipboard text queued by `TypeText` events, typed in bounded batches on
	/// successive frame ticks. See [`crate::session::compositor::input`].
	pub pending_text: String,
	/// Steam's on-screen keyboard text (gamescope input-method protocol).
	pub input_method: super::input_method::InputMethodState,
	pub cursor_position: Point<f64, Logical>,
	pub cursor: CursorState,
	/// The pointer for a client that draws it itself.
	pub(super) client_cursor: ClientCursor,
	pub(super) clipboard: SessionClipboard,
	pub(super) keymap: SessionKeymap,
	pub pointer_element: PointerElement,

	// -- Windows and focus --
	pub space: Space<Window>,
	pub popups: PopupManager,
	pub(super) surfaces: super::handlers::limits::Surfaces,
	/// The Wayland server, except while it is being dispatched.
	pub(super) wayland: Option<super::event_loop::WaylandDispatcher>,
	/// Metadata for each window, used for focus priority decisions.
	/// Mirrors the fields from `steamcompmgr_win_t` in gamescope.
	pub window_metadata: HashMap<Window, WindowMetadata>,
	/// Maps parent X11 window ID → list of transient child Windows.
	/// Updated at map/unmap time for O(1) child lookup.
	pub transient_children: HashMap<u32, Vec<Window>>,
	/// X11 windows whose `WM_CHANGE_STATE` iconic request was acknowledged
	/// and that are still iconic; see `XwmHandler::minimize_request`.
	pub(super) iconic_windows: HashSet<u32>,
	pub focus: FocusWindows,
	pub(super) foreground_tx: tokio::sync::watch::Sender<Option<ForegroundApplication>>,
	/// Steam integration mode (gamescope's `-e`). Promotes the connector
	/// strategy to `SteamControlled` and enables Steam window filtering.
	pub steam_mode: bool,
	/// Set when a STEAM_OVERLAY property-notify arrives, so the overlay z-order
	/// is re-evaluated immediately (see update_overlay_z_order).
	pub overlay_dirty: bool,
	/// True while Steam requests interactive overlay input.
	pub steam_overlay_input_active: bool,
	/// Incremented by each commit of a game window (app_id != 0), to detect that
	/// a game has drawn since the last focus change.
	pub damage_sequence_counter: u64,
	/// Incremented by each mapped window: in focus priority ranking (step 10),
	/// later-mapped game windows win over earlier ones.
	pub map_sequence_counter: u64,

	// -- XWayland --
	pub x11: XWaylandSession,
}

/// Globals whose state nothing reads; held for as long as they are advertised.
struct HeldGlobals {
	_output_manager: OutputManagerState,
	/// Solid-color buffers used by nested compositors such as KWin.
	_single_pixel_buffer: SinglePixelBufferState,
	_viewporter: ViewporterState,
	_dmabuf: DmabufGlobal,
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

	/// The pixel format composited captures have.
	pub(super) fn capture_format(&self) -> Fourcc {
		self.buffers.format()
	}

	/// Composite the whole output again, in its current mode and scale.
	pub(super) fn redraw_output(&mut self) {
		self.damage_tracker = OutputDamageTracker::from_output(&self.output);
		self.screen_dirty = true;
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
		let resizing = (width, height) != (self.width, self.height);
		let retained = resizing.then(|| self.retain_fullscreen_subsurface()).flatten();
		if self.buffers.reconfigure((width, height), hdr)? {
			self.width = width;
			self.height = height;
			self.scanout.indices.clear();
		}
		if resizing {
			self.retained_fullscreen_subsurface = retained;
		}
		self.hdr = hdr;
		let mode = output_mode(width, height, refresh_rate);
		self.output.change_current_state(Some(mode), None, None, None);
		self.output.set_preferred(mode);
		self.refresh_output_rect();
		// The previous limiter phase belongs to the old rate.
		let interval = self.refresh_interval();
		self.pacing.limiter.set_interval(interval);

		self.redraw_output();
		self.resize_windows_to_output();
		tracing::info!(width, height, refresh_rate, hdr, "Reconfigured live compositor output");
		Ok(())
	}

	/// Create the compositor and its Wayland globals on `display`, presenting to a
	/// new virtual output of the mode in `context`. Connects no client yet.
	pub(super) fn new(
		display: &Display<Self>,
		handle: LoopHandle<'static, Self>,
		graphics: Graphics,
		config: &CompositorConfig,
		context: &CompositorContext,
		outputs: CompositorOutputs,
		encoder_scaling_fit: Arc<AtomicBool>,
	) -> Result<Self, String> {
		let display_handle = display.handle();
		let capabilities = graphics.capabilities(config.vrr_capture.enabled());
		let hdr = context.hdr && capabilities.hdr();
		if config.hdr && context.hdr && !hdr {
			tracing::warn!(
				"HDR requested but no HDR-capable format available (using {:?}), falling back to SDR",
				graphics.formats.sdr.0
			);
		}
		let (width, height) = (context.width, context.height);
		let output = virtual_output(width, height, context.refresh_rate, context.output_scale);
		let true_hdr_available = graphics.capture_context.device_properties().vendor_id == 0x10de
			&& crate::session::stream::video::convert::true_hdr_is_bundled();
		let feedback = client_buffer_feedback(&graphics)?;
		// One capture slot proves at startup that the encoders import what GLES
		// renders; composition allocates the rest on demand.
		let buffers = CaptureBuffers::new(graphics.allocator, graphics.formats, (width, height), hdr)?;

		let mut dmabuf_state = DmabufState::new();
		// Advertise wp_linux_dmabuf_v1 (version 6 with device feedback) so
		// Vulkan WSI and other GPU clients can create DMA-BUF-backed
		// wl_buffer objects. NVIDIA's Vulkan WSI requires the feedback
		// protocol to know which device to allocate on.
		let dmabuf_global = dmabuf_state.create_global_with_default_feedback::<Self>(&display_handle, &feedback);
		let globals = HeldGlobals {
			_output_manager: OutputManagerState::new_with_xdg_output::<Self>(&display_handle),
			_single_pixel_buffer: SinglePixelBufferState::new::<Self>(&display_handle),
			_viewporter: ViewporterState::new::<Self>(&display_handle),
			_dmabuf: dmabuf_global,
		};
		RelativePointerManagerState::new::<Self>(&display_handle);
		PointerConstraintsState::new::<Self>(&display_handle);
		TabletManagerState::new::<Self>(&display_handle);
		PresentationState::new::<Self>(&display_handle, 1);
		// Clients see the output through this global.
		output.create_global::<Self>(&display_handle);

		let mut seat_state = SeatState::new();
		let keymap = SessionKeymap::new(&config.keyboard);
		let (seat, pen) = create_seat(&mut seat_state, &display_handle, keymap.current());
		let (wayland_display, wayland_socket_token) = listen(&handle, display_handle.clone());

		// Map the output in the space so that space_render_elements()
		// knows the output geometry and can associate mapped windows
		// with it. Without this, no render elements are produced.
		let mut space = Space::default();
		space.map_output(&output, (0, 0));
		let cached_output_rect = space
			.output_geometry(&output)
			.unwrap_or_else(|| Rectangle::new((0, 0).into(), (width as i32, height as i32).into()));
		let cursor_position = Point::from((
			cached_output_rect.size.w as f64 / 2.0,
			cached_output_rect.size.h as f64 / 2.0,
		));

		let (cursor_buffer, default_cursor) = cursor::load_default_cursor();
		let mut pointer_element = PointerElement::default();
		pointer_element.set_buffer(cursor_buffer);

		Ok(Self {
			compositor_state: CompositorState::new_v6::<Self>(&display_handle),
			shm_state: ShmState::new::<Self>(&display_handle, vec![]),
			dmabuf_state,
			xdg_shell_state: XdgShellState::new::<Self>(&display_handle),
			xwayland_shell_state: XWaylandShellState::new::<Self>(&display_handle),
			seat_state,
			data_device_state: DataDeviceState::new::<Self>(&display_handle),
			activation_state: XdgActivationState::new::<Self>(&display_handle),
			// Native color descriptions remain available for SDR sessions too.
			color_management: Some(ColorManagementState::new(
				&display_handle,
				hdr,
				context.display_luminance,
				context.output_luminance,
			)),
			deferred_info_done: Vec::new(),
			_globals: globals,
			wayland_socket_token: Some(wayland_socket_token),
			wayland_display,

			width,
			height,
			hdr,
			cached_output_rect,
			retained_fullscreen_subsurface: None,
			base_output_scale: output.current_scale().fractional_scale(),
			configured_output_scale: output.current_scale().fractional_scale(),
			capabilities,

			renderer: graphics.renderer,
			damage_tracker: OutputDamageTracker::from_output(&output),
			color_shaders: graphics.color_shaders,
			composition_color_space: FrameColorSpace::Srgb,
			auto_hdr: scene::AutoHdrDiagnostics::new(
				crate::session::auto_hdr::AutoHdrConfig::game_mode_defaults()
					.with_overrides(config.auto_hdr)
					.with_overrides(context.auto_hdr),
				true_hdr_available,
			),
			auto_hdr_game_executable: context.auto_hdr_game_executable.clone(),
			upscale_scaler: UpscaleScaler::default(),
			upscale_filter: TextureFilter::Linear,
			applied_upscale_filter: None,
			global_scale: 1.0,
			encoder_scaling_fit,
			gles_cache_stale: false,

			frame_tx: outputs.frame_tx,
			capture_failed: false,
			capture_mode: config.capture_mode,
			pacing: CapturePacer::new(
				refresh_interval_for(output.current_mode()),
				config.detached_frame_rate,
				config.late_frame_callbacks,
				context.log_stats,
			),
			buffers,
			scanout: ScanoutBuffers::default(),
			late_layers: LateLayerCache::new(default_cursor.clone()),
			deferred_presentation: None,
			stats: CaptureStats::new(context.log_stats),
			screen_dirty: true,
			last_frame_sent_at: Instant::now(),
			last_cursor_position: cursor_position,

			seat,
			input_sources: Default::default(),
			pen,
			pending_text: String::new(),
			input_method: super::input_method::InputMethodState::new(&display_handle),
			cursor_position,
			cursor: Default::default(),
			client_cursor: ClientCursor::new(outputs.cursor_tx, &default_cursor),
			clipboard: SessionClipboard::new(outputs.copied_tx),
			keymap,
			pointer_element,

			space,
			popups: Default::default(),
			surfaces: Default::default(),
			wayland: None,
			window_metadata: HashMap::new(),
			transient_children: HashMap::new(),
			iconic_windows: HashSet::new(),
			focus: FocusWindows::default(),
			foreground_tx: outputs.foreground_tx,
			steam_mode: config.steam_mode,
			overlay_dirty: true,
			steam_overlay_input_active: false,
			damage_sequence_counter: 0,
			map_sequence_counter: 0,

			x11: XWaylandSession::new(outputs.ready_tx),

			output,
			clock: Clock::new(),
			handle,
			display_handle,
		})
	}
}

fn output_mode(width: u32, height: u32, refresh_rate: u32) -> Mode {
	Mode {
		size: (width as i32, height as i32).into(),
		refresh: (refresh_rate * 1000) as i32,
	}
}

/// The virtual monitor clients see.
fn virtual_output(width: u32, height: u32, refresh_rate: u32, scale: f64) -> Output {
	// Synthesize plausible physical dimensions so games that check the
	// display's physical size (e.g. Ghost of Tsushima) see a valid monitor
	// instead of a 0x0mm virtual output. Approximate a 27" display at
	// the configured resolution's aspect ratio, but fall back to 16:9 if
	// the configured dimensions are invalid.
	const DIAGONAL_MM: f64 = 686.0;
	let aspect = if width == 0 || height == 0 {
		16.0 / 9.0
	} else {
		width as f64 / height as f64
	};
	let height_mm = ((DIAGONAL_MM / (1.0 + aspect * aspect).sqrt()) as i32).max(1);
	let width_mm = ((height_mm as f64 * aspect) as i32).max(1);
	let output = Output::new(
		"moonshine-virtual".to_string(),
		PhysicalProperties {
			size: (width_mm, height_mm).into(),
			subpixel: Subpixel::Unknown,
			make: "Moonshine".into(),
			model: "Virtual Output".into(),
			serial_number: "".into(),
		},
	);
	let mode = output_mode(width, height, refresh_rate);
	output.change_current_state(
		Some(mode),
		Some(Transform::Normal),
		Some(Scale::Fractional(scale)),
		Some((0, 0).into()),
	);
	output.set_preferred(mode);
	output
}

/// The formats and device advertised to clients that allocate their own buffers.
fn client_buffer_feedback(graphics: &Graphics) -> Result<DmabufFeedback, String> {
	use std::os::unix::fs::MetadataExt;
	let device = std::fs::metadata(&graphics.render_node)
		.map_err(|e| format!("Failed to get the render node's device id: {e}"))?
		.rdev();
	dmabuf_feedback(
		device,
		&graphics.renderer.dmabuf_formats(),
		&graphics.formats.importable,
	)
	.map_err(|e| format!("Failed to build the DMA-BUF feedback: {e}"))
}

/// Create the input devices exposed to streamed applications.
fn create_seat(
	seat_state: &mut SeatState<MoonshineCompositor>,
	display_handle: &DisplayHandle,
	keyboard: &KeyboardConfig,
) -> (Seat<MoonshineCompositor>, super::input::PenState) {
	let mut seat = seat_state.new_wl_seat(display_handle, "moonshine");
	seat.add_keyboard(keyboard.xkb(), 200, 25)
		.expect("Failed to add keyboard to seat");
	seat.add_pointer();
	seat.add_touch();
	let pen = super::input::PenState::new();
	// `add_tablet` would keep it from applications.
	seat.tablet_seat().add_wp_tablet(display_handle, &pen.tablet);
	(seat, pen)
}

/// Bind the first free one of `wayland-1` to `wayland-32`. (`wayland-0` is what clients try that were
/// told none.)
///
/// Smithay's own search ends at a lock file that cannot be opened. A sandbox shows its application the
/// lock file of its session, for compositors that it starts, and the application can take away
/// everybody's right to open it. That must not keep the next session from starting.
fn first_free_name<T>(mut bind: impl FnMut(&str) -> Result<T, BindError>) -> Result<T, BindError> {
	let mut failure = BindError::AlreadyInUse;
	for number in 1..33 {
		match bind(&format!("wayland-{number}")) {
			Err(error @ (BindError::AlreadyInUse | BindError::PermissionDenied)) => failure = error,
			result => return result,
		}
	}
	Err(failure)
}

/// Accept Wayland clients on a new socket; returns its name and event source.
fn listen(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	mut display_handle: DisplayHandle,
) -> (String, RegistrationToken) {
	let source = first_free_name(ListeningSocketSource::with_name).expect("Failed to create Wayland listening socket");
	let name = source.socket_name().to_string_lossy().into_owned();
	tracing::debug!("Wayland socket: {name:?}");
	let token = handle
		.insert_source(source, move |client_stream, _, _state| {
			tracing::debug!("New Wayland client connected");
			let client = Arc::new(ClientState {
				compositor_state: CompositorClientState::default(),
			});
			if let Err(e) = display_handle.insert_client(client_stream, client) {
				tracing::error!("Failed to insert client: {e}");
			}
		})
		.expect("Failed to register socket source");
	(name, token)
}

#[cfg(test)]
mod socket_tests {
	use super::{BindError, first_free_name};
	use smithay::reexports::wayland_server::ListeningSocket;

	#[test]
	fn a_lock_file_that_an_application_closed_does_not_stop_the_next_session() {
		use std::os::unix::fs::PermissionsExt;
		let runtime = tempfile::tempdir().unwrap();
		let bind = |name: &str| ListeningSocket::bind_absolute(runtime.path().join(name));
		let first = first_free_name(bind).unwrap();
		let lock = runtime.path().join("wayland-1.lock");
		std::fs::set_permissions(&lock, PermissionsExt::from_mode(0o000)).unwrap();
		let second = first_free_name(bind).unwrap();
		assert!(runtime.path().join("wayland-2").exists());
		drop((first, second));
		assert!(!lock.exists(), "a session removes its files");
		drop(first_free_name(bind).unwrap());

		let mut tried = 0;
		let none = first_free_name::<()>(|_| {
			tried += 1;
			Err(BindError::PermissionDenied)
		});
		assert!(matches!(none, Err(BindError::PermissionDenied)));
		assert_eq!(tried, 32);
	}
}
