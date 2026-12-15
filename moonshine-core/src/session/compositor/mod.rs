//! Embedded headless Smithay compositor: the isolated Game Mode capture
//! backend.
//!
//! The compositor owns everything unique to an isolated session: the Wayland
//! display, XWayland, application surfaces, the virtual output, scene, focus
//! and input injection. It produces frames for the shared capture contract in
//! `session::capture`: client DMA-BUFs exported directly, or the
//! scene rendered into GBM-backed DMA-BUFs.

mod capture;
mod color_management;
mod color_render;
mod cursor;
mod focus;
mod foreground;
mod gpu_timing;
mod handlers;
pub(crate) mod input;
mod input_method;
mod scaling;
mod state;
mod x11_focus;
mod xwayland_process;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::{Capability, GlesRenderer};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::utils::Transform;

use crate::session::SessionContext;
// The shared capture contract this backend produces; submodules reach it as
// `super::frame` and `super::admission`.
use crate::session::capture::{ApplicationDisplay, CaptureCapabilities, CapturePacing, OutputMode};
use crate::session::capture::{admission, frame};
use crate::session::manager::SessionShutdownReason;

use self::admission::{CaptureSender, capture_channel};
pub(crate) use self::capture::DirectReject;
use self::state::MoonshineCompositor;
use crate::session::capture::input::CaptureInputEvent;

/// How long [`KeyboardConfig::resolve`] waits for systemd-localed.
const LOCALED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The layout when none is configured and the host's cannot be read.
const FALLBACK_LAYOUT: &str = "us";

/// Keyboard configuration for the compositor's XKB state.
///
/// An empty `layout` (the default) uses the host's X11 keymap, as `localectl`
/// shows it, for each stream.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct KeyboardConfig {
	/// XKB layout, for example `us` or `de`; empty for the host's.
	pub layout: String,
	/// XKB variant; empty for the host's when `layout` is empty.
	pub variant: String,
	/// XKB model; empty for the host's when `layout` is empty.
	pub model: String,
	/// XKB options; unset for the host's when `layout` is empty.
	pub options: Option<String>,
}

/// The host's X11 keymap, from `org.freedesktop.locale1`.
#[derive(Debug, Default, Clone, PartialEq)]
struct HostKeymap {
	layout: String,
	variant: String,
	model: String,
	options: String,
}

impl KeyboardConfig {
	/// The keymap for a stream.
	///
	/// A configured `layout` is used as it is. Without one, the host's X11
	/// keymap is read from systemd-localed (the service behind `localectl`),
	/// because a systemd service has no desktop environment to ask. Its
	/// variant, model and options fill in the fields the configuration leaves
	/// empty. When it cannot be read, or has no layout, the layout is `us`.
	pub(crate) fn resolve(&self) -> Self {
		if !self.layout.is_empty() {
			return self.clone();
		}
		// The compositor thread is synchronous; a stuck bus must not hold the
		// stream's start beyond the timeout.
		let (tx, rx) = std::sync::mpsc::channel();
		let spawned = std::thread::Builder::new()
			.name("localed-keymap".into())
			.spawn(move || {
				let _ = tx.send(host_keymap());
			});
		let host = match spawned
			.map_err(zbus::Error::from)
			.map(|_| rx.recv_timeout(LOCALED_TIMEOUT))
		{
			Ok(Ok(Ok(host))) => Some(host),
			Ok(Ok(Err(e))) | Err(e) => {
				tracing::warn!("Failed to read the host's keyboard layout from systemd-localed: {e}");
				None
			},
			Ok(Err(_)) => {
				tracing::warn!("Timed out reading the host's keyboard layout from systemd-localed.");
				None
			},
		};
		let resolved = self.with_host_keymap(host.as_ref());
		tracing::info!(
			layout = resolved.layout,
			variant = resolved.variant,
			model = resolved.model,
			options = resolved.options.as_deref().unwrap_or_default(),
			"Using the host's keyboard layout (no layout configured)."
		);
		resolved
	}

	/// This configuration with its empty fields filled in from `host`, or as
	/// it is when it configures a layout.
	fn with_host_keymap(&self, host: Option<&HostKeymap>) -> Self {
		if !self.layout.is_empty() {
			return self.clone();
		}
		let Some(host) = host.filter(|host| !host.layout.is_empty()) else {
			return Self {
				layout: FALLBACK_LAYOUT.to_string(),
				..self.clone()
			};
		};
		let or_host = |configured: &str, host: &str| if configured.is_empty() { host } else { configured }.to_string();
		Self {
			layout: host.layout.clone(),
			variant: or_host(&self.variant, &host.variant),
			model: or_host(&self.model, &host.model),
			options: self
				.options
				.clone()
				.or_else(|| (!host.options.is_empty()).then(|| host.options.clone())),
		}
	}
}

/// Read the host's X11 keymap from systemd-localed.
fn host_keymap() -> zbus::Result<HostKeymap> {
	let connection = zbus::blocking::Connection::system()?;
	let proxy = zbus::blocking::Proxy::new(
		&connection,
		"org.freedesktop.locale1",
		"/org/freedesktop/locale1",
		"org.freedesktop.locale1",
	)?;
	Ok(HostKeymap {
		layout: proxy.get_property("X11Layout")?,
		variant: proxy.get_property("X11Variant")?,
		model: proxy.get_property("X11Model")?,
		options: proxy.get_property("X11Options")?,
	})
}

/// How focus is split between windows. Mirrors gamescope's
/// `VirtualConnectorStrategy` (`backend_virtual_connector_strategy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualConnectorStrategy {
	/// One focus across the whole output; the highest-priority window wins.
	#[default]
	SingleApplication,
	/// Steam names the focus window/app-id list.
	SteamControlled,
	/// One focus per app id.
	PerAppId,
	/// One focus per window.
	PerWindow,
}

impl VirtualConnectorStrategy {
	/// Strategies that only ever drive a single output/connector.
	pub fn is_single_output(self) -> bool {
		matches!(self, Self::SingleApplication | Self::SteamControlled)
	}
}

/// Select complete-scene capture; auto preserves the zero-copy fast path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
	#[default]
	Auto,
	Composited,
}

/// Whether presentation-driven capture may be used for clients that request
/// VRR presentation (Pyrolight and Moonlight forks send `clientVrrRequested`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrrCapture {
	/// Follow the client's request; fixed refresh pacing otherwise.
	#[default]
	Auto,
	/// Always capture on the fixed refresh clock.
	Off,
}

/// Benchmark-only synthetic pointer, injected through the normal input path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchPointer {
	/// One absolute motion at the output centre activates the cursor.
	Static,
	/// Absolute motion on every refresh tick along a fixed circle.
	Moving,
}

/// Configuration for the embedded headless compositor.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CompositorConfig {
	/// Optional GPU device identifier for compositor rendering.
	pub gpu: Option<String>,
	/// Automatic direct export, or forced composition for compatibility diagnosis.
	pub capture_mode: CaptureMode,

	/// Presentation-driven capture for clients that request VRR presentation.
	pub vrr_capture: VrrCapture,

	/// Whether to enable HDR mode in the compositor if the client supports it.
	pub hdr: bool,

	/// Steam integration mode, equivalent to gamescope's `-e`. Promotes the
	/// connector strategy to [`VirtualConnectorStrategy::SteamControlled`] and
	/// enables Steam's window filtering.
	pub steam_mode: bool,

	/// Focus split strategy, equivalent to gamescope's
	/// `backend_virtual_connector_strategy`. Only meaningful without
	/// `steam_mode`/multiple outputs.
	pub virtual_connector_strategy: VirtualConnectorStrategy,

	/// Keyboard configuration for the compositor's XKB state.
	pub keyboard: KeyboardConfig,

	/// Frame callbacks per second while no client receives the stream, to
	/// slow a game nobody watches. `0` (default) keeps the stream's rate.
	pub detached_frame_rate: u32,

	/// Benchmark diagnostic: emulate client pointer use so cursor capture
	/// paths can be measured without a Moonlight control stream.
	#[serde(skip)]
	pub bench_pointer: Option<BenchPointer>,
}

impl Default for CompositorConfig {
	fn default() -> Self {
		Self {
			gpu: None,
			capture_mode: CaptureMode::Auto,
			vrr_capture: VrrCapture::Auto,
			hdr: true,
			steam_mode: true,
			virtual_connector_strategy: VirtualConnectorStrategy::SingleApplication,
			keyboard: KeyboardConfig::default(),
			detached_frame_rate: 0,
			bench_pointer: None,
		}
	}
}

/// Runtime context derived from the client's session request.
pub(crate) struct CompositorContext {
	pub width: u32,
	pub height: u32,
	pub refresh_rate: u32,
	pub hdr: bool,
	pub output_scale: f64,
	pub log_stats: bool,
}

/// Sent from the compositor thread once XWayland is ready.
pub(crate) struct CompositorReady {
	pub display: ApplicationDisplay,
	pub capabilities: CaptureCapabilities,
}

/// How long the compositor may take from thread start to XWayland readiness.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct CompositorReconfigure {
	mode: OutputMode,
	applied: tokio::sync::oneshot::Sender<Result<bool, String>>,
}

/// Producer endpoints handed to the compositor thread at launch.
struct CompositorOutputs {
	frame_tx: CaptureSender,
	ready_tx: mpsc::SyncSender<CompositorReady>,
	foreground_tx: tokio::sync::watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
}

/// Unlaunched compositor — holds channel endpoints, can only be launched.
pub(crate) struct Compositor {
	config: CompositorConfig,
	context: CompositorContext,
	stop: ShutdownManager<SessionShutdownReason>,
	frame_tx: CaptureSender,
	foreground_tx: tokio::sync::watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
	input_rx: calloop::channel::Channel<CaptureInputEvent>,
	reconfigure_tx: calloop::channel::Sender<CompositorReconfigure>,
	reconfigure_rx: calloop::channel::Channel<CompositorReconfigure>,
}

/// Launched compositor — can be queried, cannot be launched again.
pub(crate) struct LaunchedCompositor {
	ready: CompositorReady,
	reconfigure_tx: calloop::channel::Sender<CompositorReconfigure>,
	/// Whether the active encoder aspect-fits scaled sources (`InputConverter`),
	/// rather than stretching them (PyroWave).
	scaling_fit: std::sync::Arc<std::sync::atomic::AtomicBool>,
	/// The applied output mode, with the effective (not requested) HDR state.
	mode: OutputMode,
}

impl CompositorContext {
	pub fn from_session(ctx: &SessionContext, log_stats: bool) -> Self {
		let output_scale = sanitize_output_scale(ctx.application.output_scale);
		if ctx.application.output_scale.is_some_and(|scale| scale != output_scale) {
			tracing::warn!(
				scale = ctx.application.output_scale,
				"Invalid application output scale; using 1.0"
			);
		}
		Self {
			width: ctx.resolution.0,
			height: ctx.resolution.1,
			refresh_rate: ctx.refresh_rate,
			hdr: ctx.hdr,
			output_scale,
			log_stats,
		}
	}
}

fn sanitize_output_scale(scale: Option<f64>) -> f64 {
	match scale {
		Some(scale) if scale.is_finite() && (0.25..=8.0).contains(&scale) => scale,
		_ => 1.0,
	}
}

impl Compositor {
	pub fn new(
		config: CompositorConfig,
		context: CompositorContext,
		stop: ShutdownManager<SessionShutdownReason>,
		foreground_tx: tokio::sync::watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
	) -> (Self, crate::session::capture::CaptureEndpoints) {
		let (frame_tx, frames) = capture_channel();
		let (input, input_rx) = calloop::channel::channel();
		let (reconfigure_tx, reconfigure_rx) = calloop::channel::channel();

		(
			Self {
				config,
				context,
				stop,
				frame_tx,
				foreground_tx,
				input_rx,
				reconfigure_tx,
				reconfigure_rx,
			},
			crate::session::capture::CaptureEndpoints { frames, input },
		)
	}

	/// Start the compositor thread and wait for its readiness. The error
	/// describes why it could not start, for the operator.
	pub fn launch(self) -> Result<LaunchedCompositor, String> {
		let Self {
			config,
			context,
			stop,
			frame_tx,
			foreground_tx,
			input_rx,
			reconfigure_tx,
			reconfigure_rx,
		} = self;

		// The launch output has no client epoch yet; PLAY applies its pacing.
		let requested = OutputMode {
			width: context.width,
			height: context.height,
			refresh_rate: context.refresh_rate,
			hdr: context.hdr,
			capture_pacing: CapturePacing::Fixed,
		};
		// The capture device outlives the compositor thread, EGL thread-local
		// destructors included, whichever stream thread drops it last; see
		// `start_capture_thread`. Session completion then also implies the
		// compositor state (buffer pools, client buffers, Xwayland) is gone.
		let capture_context = frame_tx.context_hold();
		let scaling_fit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let thread_scaling_fit = scaling_fit.clone();
		let thread_stop = stop.clone();
		let ready = crate::session::capture::start_capture_thread(
			"compositor",
			&stop,
			SessionShutdownReason::CompositorStopped,
			capture_context,
			READY_TIMEOUT,
			move |ready_tx| {
				let outputs = CompositorOutputs {
					frame_tx,
					ready_tx,
					foreground_tx,
				};
				run_compositor(
					config,
					context,
					outputs,
					input_rx,
					reconfigure_rx,
					thread_scaling_fit,
					thread_stop,
				)
				.inspect_err(|e| tracing::error!("Compositor failed: {e}"))
			},
		)?;

		// Mirrors the launch-time format selection: HDR only when capable.
		let mode = OutputMode {
			hdr: requested.hdr && ready.capabilities.hdr(),
			..requested
		};
		Ok(LaunchedCompositor {
			ready,
			reconfigure_tx,
			scaling_fit,
			mode,
		})
	}
}

impl LaunchedCompositor {
	pub fn ready(&self) -> &CompositorReady {
		&self.ready
	}

	pub(crate) fn set_scaling_fit(&self, fit: bool) {
		self.scaling_fit.store(fit, std::sync::atomic::Ordering::Release);
	}
	/// Apply `mode` to the live output and return the effective HDR state.
	///
	/// An unchanged mode is not sent to the compositor: resetting the output,
	/// its damage tracking or the clients' advertised wl_output state for a
	/// media-only reconnect (codec, bitrate, chroma, FEC, ...) has no purpose.
	pub async fn reconfigure(&mut self, mode: OutputMode) -> Result<bool, ()> {
		if mode == self.mode {
			tracing::debug!(?mode, "Reconnect keeps the live compositor output mode");
			return Ok(self.mode.hdr);
		}
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reconfigure_tx
			.send(CompositorReconfigure { mode, applied })
			.map_err(|_| ())?;
		let hdr = waiting
			.await
			.map_err(|_| ())?
			.map_err(|error| tracing::warn!(%error, "Compositor reconfiguration failed"))?;
		self.mode = OutputMode { hdr, ..mode };
		Ok(hdr)
	}
}

/// Main compositor loop running on a dedicated thread.
fn run_compositor(
	config: CompositorConfig,
	context: CompositorContext,
	outputs: CompositorOutputs,
	input_rx: calloop::channel::Channel<CaptureInputEvent>,
	reconfigure_rx: calloop::channel::Channel<CompositorReconfigure>,
	scaling_fit: std::sync::Arc<std::sync::atomic::AtomicBool>,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	let CompositorOutputs {
		mut frame_tx,
		ready_tx,
		foreground_tx,
	} = outputs;
	let capture_demand = frame_tx.take_demand_source();

	// Open a render node (no DRM master required for headless operation).
	let render_node = find_render_node(&config.gpu)?;
	tracing::debug!("Using render node: {}", render_node.display());

	// Open the render node.
	// Must use read-write access: DRM render nodes require O_RDWR for
	// GPU buffer mapping (amdgpu_bo_cpu_map fails with EACCES otherwise).
	let render_fd_alloc = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.open(&render_node)
		.map_err(|e| format!("Failed to open render node {}: {e}", render_node.display()))?;

	// Resolve against the actual opened device before publishing readiness or
	// launching an application. Clones retain this GPU across stream epochs.
	let capture_context = crate::gpu::capture_context(&render_fd_alloc)?;
	let importable = crate::gpu::ImportableModifiers::query(&capture_context);
	frame_tx.set_context(capture_context);

	// Clone the file handle for the EGL display's GBM device.
	// GbmDevice takes ownership of the file, so we need a separate handle.
	let render_fd_egl = render_fd_alloc
		.try_clone()
		.map_err(|e| format!("Failed to clone render node handle: {e}"))?;

	// Initialize GBM.
	let gbm_device_alloc =
		GbmDevice::new(render_fd_alloc).map_err(|e| format!("Failed to create GBM device for allocator: {e}"))?;
	let gbm_allocator = GbmAllocator::new(gbm_device_alloc, GbmBufferFlags::RENDERING);

	// Initialize EGL + GLES renderer.
	let gbm_device_egl =
		GbmDevice::new(render_fd_egl).map_err(|e| format!("Failed to create GBM device for EGL: {e}"))?;
	let egl_display =
		unsafe { EGLDisplay::new(gbm_device_egl) }.map_err(|e| format!("Failed to create EGL display: {e}"))?;
	let egl_context = match EGLContext::new_with_priority(&egl_display, ContextPriority::High) {
		Ok(context) => context,
		Err(err) => {
			tracing::debug!("High-priority EGL context unavailable ({err}); falling back to default priority");
			EGLContext::new(&egl_display).map_err(|e| format!("Failed to create EGL context: {e}"))?
		},
	};

	// Use all supported capabilities except per-texture Fencing.
	// Moonshine renders with a single non-shared EGL context and the
	// frame-level EGLFence (ExportFence) already ensures all GPU work is
	// complete before the DMA-BUF is handed to Vulkan.  Per-texture read
	// fences are redundant here and DMA-BUF implicit sync protects client
	// buffer reuse.  Removing them saves ~3% compositor-thread CPU
	// (TextureSync::update_read overhead).
	let capabilities = unsafe { GlesRenderer::supported_capabilities(&egl_context) }
		.map_err(|e| format!("Failed to query renderer capabilities: {e}"))?;
	let capabilities = capabilities.into_iter().filter(|c| *c != Capability::Fencing);
	let mut renderer = unsafe { GlesRenderer::with_capabilities(egl_context, capabilities) }
		.map_err(|e| format!("Failed to create GLES renderer: {e}"))?;

	// Query the EGL display for formats that can be used as render targets.
	let render_formats = renderer.egl_context().dmabuf_render_formats();
	tracing::debug!("Supported DMA-BUF render formats: {}", render_formats.iter().count());

	// Select preferred render format based on HDR mode.
	// HDR: prefer FP16 > 10-bit > 8-bit ABGR. FP16 is required for scRGB
	// (EXTENDED_SRGB_LINEAR) content whose HDR highlights carry values > 1.0 that a
	// 10-bit UNORM render buffer would clamp at composite time; it also holds
	// BT.2020+PQ content (values in [0,1]) losslessly for the passthrough path.
	// SDR: prefer 8-bit ABGR/XBGR to match Vulkan WSI and avoid GL R↔B channel swaps.
	// Vulkan WSI on Wayland defaults to XBGR/ABGR formats, so using ARGB causes
	// GL to incorrectly swap red/blue channels during blit operations.
	// Capture buffers are rendered by GLES and read by the encoders' Vulkan
	// device, so only modifiers both support are usable (see
	// `gpu::ImportableModifiers`).
	let select_format = |preferred_fourccs: &[Fourcc]| {
		preferred_fourccs.iter().find_map(|&fourcc| {
			let modifiers: Vec<Modifier> = render_formats
				.iter()
				.filter(|f| f.code == fourcc && importable.contains(fourcc as u32, u64::from(f.modifier)))
				.map(|f| f.modifier)
				.collect();
			if modifiers.is_empty() {
				None
			} else {
				Some((fourcc, modifiers))
			}
		})
	};
	let sdr_render_format = select_format(&[Fourcc::Abgr8888, Fourcc::Xbgr8888, Fourcc::Argb8888, Fourcc::Xrgb8888])
		.ok_or_else(|| {
			format!(
				"No 8-bit RGB DMA-BUF format is both renderable by EGL and importable by Vulkan \
				 ({} EGL render formats, {} Vulkan-importable format modifiers)",
				render_formats.iter().count(),
				importable.len()
			)
		})?;
	let hdr_render_format = config
		.hdr
		.then(|| select_format(&[Fourcc::Abgr16161616f, Fourcc::Abgr2101010]))
		.flatten();
	let hdr_capable = hdr_render_format.is_some();
	let hdr = context.hdr && hdr_capable;
	let capabilities = CaptureCapabilities {
		backend: crate::session::capture::CaptureBackend::Isolated,
		render_node: render_node.clone(),
		sdr_format: sdr_render_format.0,
		hdr_format: hdr_render_format.as_ref().map(|(fourcc, _)| *fourcc),
		presentation_pacing: config.vrr_capture == VrrCapture::Auto,
	};
	let (render_fourcc, render_modifiers) = if hdr {
		hdr_render_format.clone().expect("HDR capability checked")
	} else {
		sdr_render_format.clone()
	};

	tracing::debug!(
		"Selected render format: {:?} with {} modifier(s)",
		render_fourcc,
		render_modifiers.len()
	);

	if config.hdr && context.hdr && !hdr {
		tracing::warn!(
			"HDR requested but no HDR-capable format available (using {:?}), falling back to SDR",
			render_fourcc
		);
	}

	// Create the calloop event loop.
	let mut event_loop: EventLoop<MoonshineCompositor> =
		EventLoop::try_new().map_err(|e| format!("Failed to create event loop: {e}"))?;

	// Create the Wayland display.
	let display = smithay::reexports::wayland_server::Display::<MoonshineCompositor>::new()
		.map_err(|e| format!("Failed to create Wayland display: {e}"))?;
	let display_handle = display.handle();

	// Create a virtual output.
	let mode = Mode {
		size: (context.width as i32, context.height as i32).into(),
		refresh: (context.refresh_rate * 1000) as i32,
	};

	// Synthesize plausible physical dimensions so games that check the
	// display's physical size (e.g. Ghost of Tsushima) see a valid monitor
	// instead of a 0x0mm virtual output. Approximate a 27" display at
	// the configured resolution's aspect ratio, but fall back to 16:9 if
	// the configured dimensions are invalid.
	let diag_mm = 686.0_f64; // 27 inches in mm
	let aspect = if context.width == 0 || context.height == 0 {
		16.0_f64 / 9.0_f64
	} else {
		context.width as f64 / context.height as f64
	};
	let h_mm = ((diag_mm / (1.0 + aspect * aspect).sqrt()) as i32).max(1);
	let w_mm = ((h_mm as f64 * aspect) as i32).max(1);

	let output = Output::new(
		"moonshine-virtual".to_string(),
		PhysicalProperties {
			size: (w_mm, h_mm).into(),
			subpixel: Subpixel::Unknown,
			make: "Moonshine".into(),
			model: "Virtual Output".into(),
			serial_number: "".into(),
		},
	);
	output.change_current_state(
		Some(mode),
		Some(Transform::Normal),
		Some(Scale::Fractional(context.output_scale)),
		Some((0, 0).into()),
	);
	output.set_preferred(mode);

	// Create the damage tracker for this output.
	let damage_tracker = OutputDamageTracker::from_output(&output);

	// Compile scene color transforms once; direct export never invokes them.
	let color_shaders = color_render::ColorShaders::new(&mut renderer)
		.map_err(|e| format!("Failed to compile scene color shaders: {e}"))?;

	// Build the compositor state.
	let (mut state, display) = MoonshineCompositor::new(
		display,
		display_handle.clone(),
		event_loop.handle(),
		output,
		damage_tracker,
		gbm_allocator,
		renderer,
		color_shaders,
		frame_tx,
		foreground_tx,
		context.width,
		context.height,
		render_fourcc,
		render_modifiers,
		sdr_render_format,
		hdr_render_format,
		importable,
		ready_tx,
		&render_node,
		hdr,
		capabilities,
		config.steam_mode,
		config.virtual_connector_strategy,
		config.keyboard.resolve(),
		config.capture_mode,
		context.log_stats,
	)?;
	state.detached_frame_rate = config.detached_frame_rate;
	state.encoder_scaling_fit = scaling_fit;

	// Insert the Wayland display as a calloop event source so client
	// messages (including XWayland's protocol handshake) are dispatched
	// whenever data arrives on the Wayland socket, not only after the
	// frame timer fires. A dispatcher keeps the Display reachable outside
	// the loop: teardown must run client cleanup after killing XWayland.
	let display_dispatcher = calloop::Dispatcher::new(
		calloop::generic::Generic::new(display, calloop::Interest::READ, calloop::Mode::Level),
		|_, display, state: &mut MoonshineCompositor| {
			// Safety: the Display is dropped only after the loop stops.
			dispatch_wayland_clients(unsafe { display.get_mut() }, state);
			Ok(calloop::PostAction::Continue)
		},
	);
	event_loop
		.handle()
		.register_dispatcher(display_dispatcher.clone())
		.map_err(|e| format!("Failed to insert Wayland display source: {e}"))?;

	// Sources that only serve a live session. Teardown removes them before
	// it dispatches the loop to terminate XWayland.
	let mut session_sources = Vec::new();

	// Register the input channel from the control stream and the session uinput proxy.
	let token = event_loop
		.handle()
		.insert_source(input_rx, |event, _, state: &mut MoonshineCompositor| {
			if let calloop::channel::Event::Msg(input_event) = event {
				input::process_input(input_event, state);
				// Flush queued Wayland events (pointer enter/motion/button, keyboard
				// key, etc.) to the client immediately. Without this the events sit
				// in the outgoing buffer until the next Display dispatch cycle.
				let _ = state.display_handle.flush_clients();
			}
		})
		.map_err(|e| format!("Failed to insert input channel: {e}"))?;
	session_sources.push(token);

	let refresh_rate = Arc::new(AtomicU32::new(context.refresh_rate.max(1)));
	let reconfigured_refresh_rate = refresh_rate.clone();
	let vrr_capture = config.vrr_capture;
	let token = event_loop
		.handle()
		.insert_source(reconfigure_rx, move |event, _, state: &mut MoonshineCompositor| {
			if let calloop::channel::Event::Msg(request) = event {
				let OutputMode {
					width,
					height,
					refresh_rate,
					hdr,
					capture_pacing,
				} = request.mode;
				// A pacing-only change (another client, or VRR toggled) keeps
				// the output, its damage tracking and the clients' wl_output.
				let result = if state.output_mode_matches(width, height, refresh_rate, hdr) {
					Ok(())
				} else {
					state.reconfigure_output(width, height, refresh_rate, hdr)
				};
				if result.is_ok() {
					reconfigured_refresh_rate.store(refresh_rate.max(1), Ordering::Release);
					state.set_capture_pacing(match vrr_capture {
						VrrCapture::Auto => capture_pacing,
						VrrCapture::Off => CapturePacing::Fixed,
					});
				}
				let effective_hdr = result.map(|()| state.hdr);
				let _ = request.applied.send(effective_hdr);
			}
		})
		.map_err(|e| format!("Failed to insert compositor reconfiguration channel: {e}"))?;
	session_sources.push(token);

	// Set up the frame timer.
	// Use Instant-based absolute scheduling so that render time inside
	// the callback doesn't drift the cadence. `ToDuration` would add the
	// interval *after* the callback returns, progressively skewing the
	// actual period and producing ~58 Hz instead of 60 Hz.
	let bench_pointer = config.bench_pointer;
	let mut bench_pointer_ticks = 0u32;
	let frame_nanos: u64 = 1_000_000_000u64 / u64::from(context.refresh_rate.max(1));
	let frame_interval = std::time::Duration::from_nanos(frame_nanos);
	// The refresh timer is the only capture clock: each deadline offers one
	// capture, taken before that slot's frame callbacks (see
	// `capture::CaptureSchedule`). Consumer demand only completes a slot the
	// tick deferred, so neither demand nor reconnects can start another phase.
	state.next_refresh_at = std::time::Instant::now() + frame_interval;
	let timer = smithay::reexports::calloop::timer::Timer::from_deadline(state.next_refresh_at);
	let token = event_loop
		.handle()
		.insert_source(timer, move |deadline, _metadata, state: &mut MoonshineCompositor| {
			// Type a bounded batch of any clipboard text queued since the last tick.
			input::drain_pending_text(state);
			if let Some(mode) = bench_pointer {
				if mode == BenchPointer::Moving || bench_pointer_ticks == 0 {
					let angle = f64::from(bench_pointer_ticks) * 0.05;
					let (x, y) = (16384.0 + 8000.0 * angle.cos(), 16384.0 + 8000.0 * angle.sin());
					input::process_input(
						CaptureInputEvent::MouseMoveAbsolute {
							x: x as i16,
							y: y as i16,
							screen_width: i16::MAX,
							screen_height: i16::MAX,
						},
						state,
					);
				}
				bench_pointer_ticks = bench_pointer_ticks.wrapping_add(1);
			}
			if state.capture_pacing == CapturePacing::Vrr {
				// Presentation-driven capture: commits open flips; this timer
				// only services an output that stayed idle for an interval.
				let next = state.vrr_heartbeat(std::time::Instant::now());
				return smithay::reexports::calloop::timer::TimeoutAction::ToInstant(next);
			}
			state.refresh_tick(deadline);
			// Schedule the next frame relative to the ideal wall-clock
			// target, not relative to "now". This absorbs render-time
			// jitter and keeps a steady cadence.
			let interval = std::time::Duration::from_nanos(
				1_000_000_000u64 / u64::from(refresh_rate.load(Ordering::Acquire).max(1)),
			);
			state.next_refresh_at =
				capture::next_refresh_deadline(state.next_refresh_at, std::time::Instant::now(), interval);
			smithay::reexports::calloop::timer::TimeoutAction::ToInstant(state.next_refresh_at)
		})
		.map_err(|e| format!("Failed to insert frame timer: {e}"))?;
	session_sources.push(token);

	if let Some(demand) = capture_demand {
		// Coalesced consumer demand. Without a deferred slot this is a no-op;
		// the next refresh tick samples admission itself.
		let token = event_loop
			.handle()
			.insert_source(demand, |_, _, state: &mut MoonshineCompositor| {
				state.complete_deferred_capture();
			})
			.map_err(|e| format!("Failed to register capture demand wakeup: {e}"))?;
		session_sources.push(token);
	}

	tracing::info!(
		"Compositor started: {}x{} @ {}Hz, output scale {}",
		context.width,
		context.height,
		context.refresh_rate,
		context.output_scale
	);

	// Run the event loop.
	// Use `None` as timeout so dispatch blocks until the next calloop
	// source fires (frame timer, input channel, or Wayland client event).
	// A hard timeout like 16ms would compete with the frame timer cadence.
	state.start_xwayland();

	tracing::debug!(
		shutdown_triggered = stop.is_shutdown_triggered(),
		"Entering compositor event loop"
	);

	while !stop.is_shutdown_triggered() {
		event_loop
			.dispatch(None, &mut state)
			.map_err(|e| format!("Event loop dispatch error: {e}"))?;
		if state.capture_failed {
			let _ = stop.trigger_shutdown(SessionShutdownReason::CompositorStopped);
		}
	}

	// The manager stopped the application before triggering this stop. Close
	// the session's own X11 helpers, stop rendering and input, then terminate
	// XWayland explicitly: neither Smithay's drop behavior nor `-terminate`
	// ends the process while the loop still holds its connections.
	state.shutdown_session_processes();
	for token in session_sources {
		event_loop.handle().remove(token);
	}
	let xwayland = state.terminate_xwayland(
		|state, client| {
			// Safety: the Display stays owned by the dispatcher; no dispatch
			// of the loop is running.
			let mut source = display_dispatcher.as_source_mut();
			let display = unsafe { source.get_mut() };
			// `dispatch_clients` only cleans up dead clients when some client
			// is readable; dispatching the killed client always does, closing
			// its socket now rather than whenever the Display is dropped. The
			// result is an error for a killed client, as expected.
			let _ = display.backend().dispatch_single_client(state, client);
			let _ = display.flush_clients();
		},
		|state, timeout| {
			if let Err(error) = event_loop.dispatch(Some(timeout), state) {
				tracing::warn!(%error, "Event loop dispatch failed during compositor teardown");
			}
		},
	);
	if let Err(error) = xwayland {
		// Holding the worker guard keeps the session in `Stopping`: the
		// manager's teardown deadline then fails terminally instead of
		// reporting `Idle` while a session process is alive.
		tracing::error!(%error, "Session XWayland survived teardown; holding session completion");
		if let Some(process) = state.xwayland_process.as_ref() {
			while !matches!(process.wait_exit(std::time::Duration::from_secs(5)), Ok(true)) {
				tracing::error!(pid = process.pid(), "Session XWayland is still alive");
			}
		}
	}

	// Drop everything the loop owns now rather than at an unspecified point,
	// and detect any remaining reference cycle that would keep the Display,
	// its client sockets or GPU resources alive past session completion.
	let loop_handle = event_loop.handle().downgrade();
	drop(state);
	drop(display_dispatcher);
	drop(event_loop);
	if !loop_handle.expired() {
		tracing::error!("Compositor event loop leaked after teardown; session resources may outlive the session");
	}

	tracing::info!("Compositor stopped.");
	Ok(())
}

/// Dispatch and flush Wayland clients, including client cleanup for killed
/// or disconnected clients (which is what closes their sockets).
fn dispatch_wayland_clients(
	display: &mut smithay::reexports::wayland_server::Display<MoonshineCompositor>,
	state: &mut MoonshineCompositor,
) {
	if let Err(e) = display.dispatch_clients(state) {
		tracing::error!("Failed to dispatch Wayland clients: {e}");
	}

	// Send deferred wp_image_description_info_v1 destructor events.
	for info in state.deferred_info_done.drain(..) {
		info.done();
	}

	// Flush pending events back to clients. Without this, responses (e.g.
	// wl_registry.global, wl_callback.done) remain buffered and are never
	// sent, causing XWayland's initial roundtrip to block indefinitely.
	if let Err(e) = display.flush_clients() {
		tracing::error!("Failed to flush Wayland clients: {e}");
	}
}

/// Find the appropriate DRM render node.
///
/// Delegates to the shared implementation in the healthcheck module.
fn find_render_node(gpu_config: &Option<String>) -> Result<std::path::PathBuf, String> {
	crate::healthcheck::find_render_node(gpu_config)
}

#[cfg(test)]
mod tests {
	use super::sanitize_output_scale;

	#[test]
	fn output_scale_accepts_fractional_values() {
		assert_eq!(sanitize_output_scale(Some(1.5)), 1.5);
		assert_eq!(sanitize_output_scale(Some(2.0)), 2.0);
	}

	#[test]
	fn output_scale_defaults_or_rejects_invalid_values() {
		assert_eq!(sanitize_output_scale(None), 1.0);
		assert_eq!(sanitize_output_scale(Some(0.0)), 1.0);
		assert_eq!(sanitize_output_scale(Some(f64::NAN)), 1.0);
		assert_eq!(sanitize_output_scale(Some(9.0)), 1.0);
	}
}

#[cfg(test)]
mod reconfigure_tests {
	use super::{CapturePacing, CompositorReady, LaunchedCompositor, OutputMode};

	#[tokio::test]
	async fn only_output_mode_changes_reach_the_live_compositor() {
		let (reconfigure_tx, requests) = calloop::channel::channel();
		let mode = OutputMode {
			width: 2880,
			height: 1920,
			refresh_rate: 120,
			hdr: false,
			capture_pacing: CapturePacing::Fixed,
		};
		let mut compositor = LaunchedCompositor {
			ready: CompositorReady {
				display: crate::session::capture::ApplicationDisplay {
					xdisplay: 0,
					wayland_display: String::new(),
				},
				capabilities: crate::session::capture::CaptureCapabilities {
					backend: crate::session::capture::CaptureBackend::Isolated,
					render_node: std::path::PathBuf::new(),
					sdr_format: smithay::backend::allocator::Fourcc::Abgr8888,
					hdr_format: Some(smithay::backend::allocator::Fourcc::Abgr16161616f),
					presentation_pacing: true,
				},
			},
			reconfigure_tx,
			scaling_fit: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
			mode,
		};
		// A codec/bitrate/chroma-only reconnect keeps the output untouched.
		assert_eq!(compositor.reconfigure(mode).await, Ok(false));
		assert!(requests.try_recv().is_err());

		let responder = std::thread::spawn(move || {
			let mut applied = Vec::new();
			while let Ok(request) = requests.recv() {
				applied.push(request.mode);
				let _ = request.applied.send(Ok(request.mode.hdr));
			}
			applied
		});
		let changes = [
			OutputMode {
				width: 1920,
				height: 1080,
				..mode
			},
			OutputMode {
				refresh_rate: 60,
				..mode
			},
			OutputMode { hdr: true, ..mode },
			// A client asking for VRR presentation changes only capture pacing.
			OutputMode {
				capture_pacing: CapturePacing::Vrr,
				hdr: true,
				..mode
			},
		];
		for change in changes {
			assert_eq!(compositor.reconfigure(change).await, Ok(change.hdr));
			// Repeating the now-applied mode is again a no-op.
			assert_eq!(compositor.reconfigure(change).await, Ok(change.hdr));
		}
		drop(compositor);
		assert_eq!(responder.join().unwrap(), changes);
	}
}

#[cfg(test)]
mod xwayland_tests {
	use super::{Compositor, CompositorConfig, CompositorContext};
	use crate::session::manager::SessionShutdownReason;
	use x11rb::connection::Connection;
	use x11rb::protocol::xproto::{
		AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
	};
	use x11rb::wrapper::ConnectionExt as _;

	const WIDTH: u16 = 1280;
	const HEIGHT: u16 = 720;

	/// The compositor in Steam mode, as the service runs it.
	fn launch() -> (
		async_shutdown::ShutdownManager<SessionShutdownReason>,
		crate::session::capture::CaptureEndpoints,
		super::LaunchedCompositor,
	) {
		let (stop, handles, launched, _) = launch_with_foreground();
		(stop, handles, launched)
	}

	fn launch_with_foreground() -> (
		async_shutdown::ShutdownManager<SessionShutdownReason>,
		crate::session::capture::CaptureEndpoints,
		super::LaunchedCompositor,
		tokio::sync::watch::Receiver<Option<moonshine_management::dto::ForegroundApplication>>,
	) {
		let stop = async_shutdown::ShutdownManager::new();
		let (foreground_tx, foreground) = tokio::sync::watch::channel(None);
		let (compositor, handles) = Compositor::new(
			CompositorConfig {
				steam_mode: true,
				..Default::default()
			},
			CompositorContext {
				width: WIDTH.into(),
				height: HEIGHT.into(),
				refresh_rate: 60,
				hdr: false,
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground_tx,
		);
		let launched = compositor.launch().expect("compositor launch");
		(stop, handles, launched, foreground)
	}

	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn foreground_follows_primary_focus_titles_and_window_lifetime() {
		let (stop, _handles, launched, mut foreground) = launch_with_foreground();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let set_title = |window, title: &str| {
			conn.change_property8(
				PropMode::REPLACE,
				window,
				AtomEnum::WM_NAME,
				AtomEnum::STRING,
				title.as_bytes(),
			)
			.unwrap();
			conn.flush().unwrap();
		};
		let observed = foreground.clone();
		let title_is = |title: &str| observed.borrow().as_ref().is_some_and(|app| app.title == title);
		let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
		set_title(steam, "Steam");
		assert!(wait_until(|| title_is("Steam")));
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
		set_title(game, "Grim Dawn");
		assert!(wait_until(|| title_is("Grim Dawn")));
		set_title(game, "Grim Dawn - Running");
		assert!(wait_until(|| title_is("Grim Dawn - Running")));
		// Small Steam overlay = passive notification; full-width = interactive.
		let overlay = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769), (b"STEAM_OVERLAY", 1)]);
		set_title(overlay, "Steam helper");
		conn.configure_window(overlay, &x11rb::protocol::xproto::ConfigureWindowAux::new().width(200))
			.unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
		assert!(title_is("Grim Dawn - Running"));
		foreground.borrow_and_update();
		set_cardinal(&conn, overlay, b"STEAM_INPUT_FOCUS", 1);
		assert!(wait_until(
			|| conn.get_input_focus().unwrap().reply().unwrap().focus == overlay
		));
		assert!(title_is("Grim Dawn - Running"));
		assert!(!foreground.has_changed().unwrap());
		conn.destroy_window(overlay).unwrap();
		conn.destroy_window(game).unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| title_is("Steam")));
		conn.destroy_window(steam).unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| foreground.borrow().is_none()));
		drop(conn);
		shut_down(stop);
	}

	fn shut_down(stop: async_shutdown::ShutdownManager<SessionShutdownReason>) {
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap()
			.block_on(async {
				tokio::time::timeout(std::time::Duration::from_secs(10), stop.wait_shutdown_complete())
					.await
					.expect("compositor teardown")
			});
	}

	fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		while std::time::Instant::now() < deadline {
			if condition() {
				return true;
			}
			std::thread::sleep(std::time::Duration::from_millis(20));
		}
		false
	}

	/// An output point and its color.
	type PointColor = ((i32, i32), [u8; 3]);

	/// Reads pixels of captured frames back on the CPU, through a renderer of
	/// its own. Test-only: production frames stay on the GPU.
	struct FrameReader {
		renderer: smithay::backend::renderer::gles::GlesRenderer,
	}

	impl FrameReader {
		fn new() -> Self {
			use smithay::backend::egl::{EGLContext, EGLDisplay};
			let path = super::find_render_node(&None).unwrap();
			let fd = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
			let device = smithay::backend::allocator::gbm::GbmDevice::new(fd).unwrap();
			// SAFETY: the EGL display owns its GBM device and outlives the
			// renderer, which owns a reference to it; the test uses it on one
			// thread.
			let display = unsafe { EGLDisplay::new(device) }.unwrap();
			let context = EGLContext::new(&display).unwrap();
			// SAFETY: as above.
			let renderer = unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.unwrap();
			Self { renderer }
		}

		/// The RGB of each output point of the next captured frame, waiting
		/// up to a second for one; `None` without a frame.
		fn next(
			&mut self,
			frames: &crate::session::capture::admission::CaptureReceiver,
			points: &[(i32, i32)],
		) -> Option<Vec<[u8; 3]>> {
			use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
			use smithay::backend::allocator::{Fourcc, Modifier};
			use smithay::backend::renderer::{Bind, ExportMem};
			let frame = frames.recv_timeout(std::time::Duration::from_secs(1)).ok()?;
			let mut builder = Dmabuf::builder(
				(frame.width as i32, frame.height as i32),
				Fourcc::try_from(frame.format).unwrap(),
				Modifier::from(frame.modifier),
				DmabufFlags::empty(),
			);
			for plane in frame.planes() {
				builder.add_plane(plane.fd.try_clone_to_owned().unwrap(), plane.offset, plane.stride);
			}
			let mut dmabuf = builder.build().unwrap();
			let colors = {
				let fb = self.renderer.bind(&mut dmabuf).unwrap();
				points
					.iter()
					.map(|&(x, y)| {
						let mapping = self
							.renderer
							.copy_framebuffer(
								&fb,
								smithay::utils::Rectangle::new((x, y).into(), (1, 1).into()),
								Fourcc::Abgr8888,
							)
							.unwrap();
						let bytes = self.renderer.map_texture(&mapping).unwrap();
						[bytes[0], bytes[1], bytes[2]]
					})
					.collect()
			};
			frame.consumed.store(true, std::sync::atomic::Ordering::Release);
			Some(colors)
		}

		/// Wait until the captured output shows `expected` at every point.
		fn shows(
			&mut self,
			frames: &crate::session::capture::admission::CaptureReceiver,
			expected: &[PointColor],
		) -> Result<(), Vec<PointColor>> {
			let points: Vec<_> = expected.iter().map(|(point, _)| *point).collect();
			let mut last = Vec::new();
			let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
			while std::time::Instant::now() < deadline {
				let Some(colors) = self.next(frames, &points) else {
					continue;
				};
				let close = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 8);
				if expected.iter().zip(&colors).all(|((_, want), got)| close(*want, *got)) {
					return Ok(());
				}
				last = points.iter().copied().zip(colors).collect();
			}
			Err(last)
		}
	}

	fn cardinal(conn: &impl Connection, window: u32, name: &[u8]) -> Option<u32> {
		let atom = conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
		let reply = conn
			.get_property(false, window, atom, AtomEnum::ANY, 0, 1)
			.unwrap()
			.reply()
			.ok()?;
		reply.value32().and_then(|mut values| values.next())
	}

	fn set_cardinal(conn: &impl Connection, window: u32, name: &[u8], value: u32) {
		let atom = conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
		conn.change_property32(PropMode::REPLACE, window, atom, AtomEnum::CARDINAL, &[value])
			.unwrap();
		conn.flush().unwrap();
	}

	fn map_fullscreen(conn: &impl Connection, root: u32, properties: &[(&[u8], u32)]) -> u32 {
		let window = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			window,
			root,
			0,
			0,
			WIDTH,
			HEIGHT,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0),
		)
		.unwrap();
		for (name, value) in properties {
			set_cardinal(conn, window, name, *value);
		}
		conn.map_window(window).unwrap();
		conn.flush().unwrap();
		window
	}

	/// The display the sandboxed helper connects to; unset outside that test.
	const SANDBOXED_DISPLAY: &str = "MOONSHINE_TEST_SANDBOXED_DISPLAY";

	/// A game in the application sandbox: a client in a PID namespace of its
	/// own (as bwrap gives Steam and its games) whose `_NET_WM_PID` is its PID
	/// there, below a process launched as Steam launches games. Its window must
	/// be listed for Steam under that game, with the PID Steam knows it by.
	/// Steam's window switcher (Battle.net, then World of Warcraft) lists only
	/// those windows; reading `/proc` at the namespace PID found no game, so
	/// none were listed.
	#[test]
	#[ignore = "needs a GPU render node, Xwayland and unprivileged user namespaces"]
	fn sandboxed_window_is_focusable_under_its_steam_app() {
		use std::io::BufRead as _;
		let (stop, _handles, launched) = launch();
		let display = format!(":{}", launched.ready().display.xdisplay);
		// The helper's command line carries Steam's launch marker, like the
		// reaper above a game; its own PID namespace makes it PID 1 there.
		let mut helper = std::process::Command::new("unshare")
			.args(["--user", "--map-current-user", "--pid", "--fork", "--"])
			.arg(std::env::current_exe().unwrap())
			// libtest names a test by its path without the crate.
			.arg(format!(
				"{}::sandboxed_window_helper",
				module_path!().split_once("::").unwrap().1
			))
			.args(["SteamLaunch", "AppId=4242"])
			.args(["--exact", "--ignored", "--nocapture", "--test-threads=1"])
			.env(SANDBOXED_DISPLAY, &display)
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::piped())
			.spawn()
			.expect("unshare");
		let mut output = std::io::BufReader::new(helper.stdout.take().unwrap())
			.lines()
			.map_while(Result::ok);
		let (window, pid) = output
			.by_ref()
			.find_map(|line| {
				// libtest prints "test <name> ... " on the same line first.
				let (_, rest) = line.split_once("sandboxed window ")?;
				let (window, pid) = rest.split_once(" pid ")?;
				Some((window.parse::<u32>().ok()?, pid.parse::<u32>().ok()?))
			})
			.expect("the helper's window");
		assert_eq!(pid, 1, "the helper runs in a PID namespace of its own");

		let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let atom = conn
			.intern_atom(false, b"GAMESCOPE_FOCUSABLE_WINDOWS")
			.unwrap()
			.reply()
			.unwrap()
			.atom;
		let focusable = || -> Vec<u32> {
			conn.get_property(false, root, atom, AtomEnum::ANY, 0, 1024)
				.unwrap()
				.reply()
				.ok()
				.and_then(|reply| reply.value32().map(Iterator::collect))
				.unwrap_or_default()
		};
		let listed = wait_until(|| focusable().chunks(3).any(|entry| entry == [window, 4242, pid]));
		assert!(listed, "GAMESCOPE_FOCUSABLE_WINDOWS = {:?}", focusable());

		// Read the helper's output to its end: libtest reports there as it exits.
		drop(helper.stdin.take());
		output.for_each(drop);
		assert!(helper.wait().unwrap().success());
		drop(conn);
		shut_down(stop);
	}

	/// Run by `sandboxed_window_is_focusable_under_its_steam_app` inside its PID
	/// namespace; returns at once anywhere else.
	#[test]
	#[ignore = "helper of sandboxed_window_is_focusable_under_its_steam_app"]
	fn sandboxed_window_helper() {
		let Ok(display) = std::env::var(SANDBOXED_DISPLAY) else {
			return;
		};
		let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let pid = std::process::id();
		let window = map_fullscreen(&conn, root, &[(b"_NET_WM_PID", pid)]);
		// Flushed at once: the test reads it while this keeps running.
		let mut out = std::io::stdout().lock();
		std::io::Write::write_all(&mut out, format!("sandboxed window {window} pid {pid}\n").as_bytes()).unwrap();
		std::io::Write::flush(&mut out).unwrap();
		drop(out);
		// Keep the window until the test closes stdin.
		let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
		drop(conn);
	}

	/// The Grim Dawn sequence observed on hardware: the Steam overlay takes
	/// keyboard focus (`STEAM_INPUT_FOCUS=1`), the deactivated Wine game asks
	/// to be iconic, and Steam hides the overlay again without changing the
	/// focus window. The game must be made normal again when it regains
	/// keyboard focus, or Wine never restores it.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn game_restored_when_steam_clears_its_overlay_properties() {
		// What Steam did on hardware when Grim Dawn's overlay closed.
		overlay_close_restores_minimized_game(|conn, overlay| {
			set_cardinal(conn, overlay, b"STEAM_INPUT_FOCUS", 0);
			set_cardinal(conn, overlay, b"STEAM_OVERLAY", 0);
		});
	}

	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn game_restored_when_steam_hides_its_overlay_by_opacity() {
		overlay_close_restores_minimized_game(|conn, overlay| {
			set_cardinal(conn, overlay, b"_NET_WM_WINDOW_OPACITY", 0);
		});
	}

	fn overlay_close_restores_minimized_game(close: impl Fn(&x11rb::rust_connection::RustConnection, u32)) {
		const GAME_APP: u32 = 219990;
		const STEAM_APP: u32 = 769;
		let (stop, _handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let active = |conn: &x11rb::rust_connection::RustConnection| cardinal(conn, root, b"_NET_ACTIVE_WINDOW");

		// Steam's focus contract names the game first, as in the live session.
		let baselayer = conn
			.intern_atom(false, b"GAMESCOPECTRL_BASELAYER_APPID")
			.unwrap()
			.reply()
			.unwrap()
			.atom;
		conn.change_property32(
			PropMode::REPLACE,
			root,
			baselayer,
			AtomEnum::CARDINAL,
			&[GAME_APP, STEAM_APP],
		)
		.unwrap();
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		assert!(
			wait_until(|| active(&conn) == Some(game)),
			"the game never became active"
		);

		let overlay = map_fullscreen(
			&conn,
			root,
			&[
				(b"STEAM_GAME", STEAM_APP),
				(b"STEAM_OVERLAY", 1),
				(b"STEAM_INPUT_FOCUS", 1),
			],
		);
		let input_focus =
			|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
		assert!(
			wait_until(|| input_focus(&conn) == overlay),
			"the overlay never took keyboard focus"
		);

		// XIconifyWindow: WM_CHANGE_STATE IconicState to the root window.
		let change_state = conn
			.intern_atom(false, b"WM_CHANGE_STATE")
			.unwrap()
			.reply()
			.unwrap()
			.atom;
		conn.send_event(
			false,
			root,
			EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
			ClientMessageEvent::new(32, game, change_state, [3u32, 0, 0, 0, 0]),
		)
		.unwrap();
		conn.flush().unwrap();
		assert!(
			wait_until(|| cardinal(&conn, game, b"WM_STATE") == Some(3)),
			"the iconic request was not acknowledged"
		);

		close(&conn, overlay);
		let returned = wait_until(|| input_focus(&conn) == game);
		assert!(
			returned,
			"keyboard focus did not return: active={:?} game={game:#x} overlay={overlay:#x} opacity={:?}",
			active(&conn),
			cardinal(&conn, overlay, b"_NET_WM_WINDOW_OPACITY")
		);
		assert!(
			wait_until(|| cardinal(&conn, game, b"WM_STATE") == Some(1)),
			"the game stayed iconic after the overlay closed"
		);

		drop(conn);
		shut_down(stop);
	}

	/// Seen on hardware after the Steam overlay closed: Steam's CEF window
	/// focuses itself while the game is the compositor's keyboard focus. The
	/// compositor must take focus back (as gamescope does), or the game is
	/// deactivated and a fullscreen Wine game minimizes again.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn keyboard_focus_taken_by_steam_is_reclaimed() {
		const GAME_APP: u32 = 219990;
		const STEAM_APP: u32 = 769;
		let (stop, _handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let baselayer = conn
			.intern_atom(false, b"GAMESCOPECTRL_BASELAYER_APPID")
			.unwrap()
			.reply()
			.unwrap()
			.atom;
		conn.change_property32(
			PropMode::REPLACE,
			root,
			baselayer,
			AtomEnum::CARDINAL,
			&[GAME_APP, STEAM_APP],
		)
		.unwrap();
		let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", STEAM_APP)]);
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		let input_focus =
			|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
		assert!(
			wait_until(|| input_focus(&conn) == game),
			"the game never received focus"
		);

		for _ in 0..3 {
			conn.set_input_focus(x11rb::protocol::xproto::InputFocus::NONE, steam, x11rb::CURRENT_TIME)
				.unwrap();
			conn.flush().unwrap();
			assert!(
				wait_until(|| input_focus(&conn) == game),
				"focus stayed on the window that took it: {:#x}",
				input_focus(&conn)
			);
			assert_eq!(cardinal(&conn, root, b"_NET_ACTIVE_WINDOW"), Some(game));
		}

		// Focus dropped to None is taken back too.
		conn.set_input_focus(
			x11rb::protocol::xproto::InputFocus::NONE,
			x11rb::NONE,
			x11rb::CURRENT_TIME,
		)
		.unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| input_focus(&conn) == game), "focus stayed on None");

		drop(conn);
		shut_down(stop);
	}

	/// Steam's Big Picture window is a Steam-owned toplevel with Chromium's
	/// browser window embedded as a child from another X client. Chromium
	/// counts as active, and draws `:focus` styles such as the green Play
	/// button, while X focus is inside its own window; with focus on the
	/// toplevel it is active only while the X pointer is over it. Seen on
	/// hardware: the browser focused itself while the overlay was up over a
	/// game, then exiting the game from the overlay moved focus back to the
	/// toplevel. Gamescope keeps a focused subwindow of the focus target.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn steam_browser_subwindow_keeps_focus_when_overlay_closes() {
		const GAME_APP: u32 = 219990;
		let (stop, _handles, launched) = launch();
		let display = format!(":{}", launched.ready().display.xdisplay);
		let (conn, screen_num) = x11rb::connect(Some(&display)).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let input_focus =
			|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;

		let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
		// Chromium runs its own X connection, like steamwebhelper.
		let (browser_conn, _) = x11rb::connect(Some(&display)).unwrap();
		let browser = map_child(&browser_conn, steam);
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		assert!(
			wait_until(|| input_focus(&conn) == game),
			"the game never received focus"
		);

		// Guide: Big Picture becomes the interactive overlay over the game and
		// Chromium focuses its browser window.
		set_cardinal(&conn, steam, b"STEAM_OVERLAY", 1);
		set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 1);
		assert!(
			wait_until(|| input_focus(&conn) == steam),
			"the overlay never took focus"
		);
		browser_conn
			.set_input_focus(
				x11rb::protocol::xproto::InputFocus::PARENT,
				browser,
				x11rb::CURRENT_TIME,
			)
			.unwrap();
		browser_conn.flush().unwrap();
		assert!(wait_until(|| input_focus(&conn) == browser));

		// "Exit game": the game goes and Steam returns to Big Picture.
		conn.destroy_window(game).unwrap();
		set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 0);
		set_cardinal(&conn, steam, b"STEAM_OVERLAY", 0);
		assert!(wait_until(
			|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(steam)
		));
		std::thread::sleep(std::time::Duration::from_millis(300));
		assert_eq!(
			input_focus(&conn),
			browser,
			"focus moved from the browser to {:#x} (toplevel {steam:#x})",
			input_focus(&conn)
		);

		drop(browser_conn);
		drop(conn);
		shut_down(stop);
	}

	/// Xwayland picks the window under the pointer by X stacking order, not by
	/// the compositor's scene. While the Steam overlay is the input focus over
	/// a game mapped after it, the X pointer must be over the overlay, or
	/// Chromium in it sees the pointer leave and stops drawing focus styles.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn input_focus_window_is_raised_in_the_x_stack() {
		const GAME_APP: u32 = 219990;
		let (stop, _handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let input_focus =
			|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
		// The root child holding a client window: Smithay reparents into frames.
		let frame = |window| conn.query_tree(window).unwrap().reply().unwrap().parent;
		let under_pointer = || conn.query_pointer(root).unwrap().reply().unwrap().child;

		let steam = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		assert!(
			wait_until(|| input_focus(&conn) == game),
			"the game never received focus"
		);
		assert!(wait_until(|| under_pointer() == frame(game)));

		set_cardinal(&conn, steam, b"STEAM_OVERLAY", 1);
		set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 1);
		assert!(
			wait_until(|| input_focus(&conn) == steam),
			"the overlay never took focus"
		);
		assert!(
			wait_until(|| under_pointer() == frame(steam)),
			"the pointer is over {:#x}, not the overlay's frame {:#x}",
			under_pointer(),
			frame(steam)
		);

		// Closing the overlay puts the game back on top.
		set_cardinal(&conn, steam, b"STEAM_INPUT_FOCUS", 0);
		set_cardinal(&conn, steam, b"STEAM_OVERLAY", 0);
		assert!(wait_until(|| input_focus(&conn) == game));
		assert!(wait_until(|| under_pointer() == frame(game)));

		drop(conn);
		shut_down(stop);
	}

	/// A windowed game larger than the output is fitted to it, but the Steam
	/// overlay spans the X screen and is drawn with its own transform (as in
	/// gamescope). Pointer input must follow the overlay's transform while it
	/// has input focus, or clicks miss and the overlay looks cropped.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn steam_overlay_over_a_fitted_game_keeps_its_own_scale() {
		const GAME_APP: u32 = 219990;
		let (stop, handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let input_focus =
			|conn: &x11rb::rust_connection::RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
		let pointer = || {
			let reply = conn.query_pointer(root).unwrap().reply().unwrap();
			(reply.root_x, reply.root_y)
		};
		let move_to = |x: i16, y: i16| {
			handles
				.input
				.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
					x,
					y,
					screen_width: WIDTH as i16,
					screen_height: HEIGHT as i16,
				})
				.unwrap();
		};
		// An absolute move is mapped through the transform in effect when the
		// compositor processes it, and the pointer is not mapped again when the
		// transform changes. The transform follows the focus window's committed
		// buffer, which can land after X input focus moves (the game takes focus
		// on its first, full-size buffer; its 1920x1080 one comes later), so
		// the move is resent until it lands. A wrong transform never lands it.
		let moves_to = |output: (i16, i16), scene: (i16, i16)| {
			wait_until(|| {
				move_to(output.0, output.1);
				pointer() == scene
			})
		};

		// 1920x1080 on 1280x720 is fitted at 2/3.
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		conn.configure_window(
			game,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(1920)
				.height(1080),
		)
		.unwrap();
		conn.flush().unwrap();
		assert!(
			wait_until(|| input_focus(&conn) == game),
			"the game never received focus"
		);
		assert!(
			moves_to((400, 300), (600, 450)),
			"output (400, 300) maps to {:?} in the game's scaled scene, not (600, 450)",
			pointer()
		);

		let overlay = map_fullscreen(
			&conn,
			root,
			&[(b"STEAM_GAME", 769), (b"STEAM_OVERLAY", 1), (b"STEAM_INPUT_FOCUS", 1)],
		);
		assert!(
			wait_until(|| input_focus(&conn) == overlay),
			"the overlay never took focus"
		);
		assert!(
			moves_to((1200, 700), (1200, 700)),
			"output (1200, 700) maps to {:?} under the full-size overlay, not 1:1",
			pointer()
		);

		// Closing the overlay restores the game's transform.
		set_cardinal(&conn, overlay, b"STEAM_INPUT_FOCUS", 0);
		set_cardinal(&conn, overlay, b"STEAM_OVERLAY", 0);
		conn.unmap_window(overlay).unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| input_focus(&conn) == game));
		assert!(
			moves_to((400, 300), (600, 450)),
			"the game's transform did not return: {:?}",
			pointer()
		);

		drop(conn);
		shut_down(stop);
	}

	/// A windowed game is shown like a monitor shows it: at its own size,
	/// where it placed itself (Wine centers a window set below the screen's
	/// resolution), with black around it instead of Steam's UI, which takes no
	/// clicks there. Only a game larger than the output is scaled, down to fit
	/// around its own place in the scene. The scene was drawn at each window's
	/// own origin while input used its place, every resize moved the window
	/// to the screen's corner, and a smaller game was scaled up (so were the
	/// small popups it focused, cropping the game behind them).
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn windowed_game_is_shown_at_its_size_and_place() {
		const GAME_APP: u32 = 219990;
		let (stop, handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let pointer = || {
			let reply = conn.query_pointer(root).unwrap().reply().unwrap();
			(reply.root_x, reply.root_y)
		};
		let move_to = |x: i16, y: i16| {
			handles
				.input
				.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
					x,
					y,
					screen_width: WIDTH as i16,
					screen_height: HEIGHT as i16,
				})
				.unwrap();
		};
		// The transform follows the game's committed buffer, which can land
		// after focus moves, so the move is resent until it lands.
		let moves_to = |output: (i16, i16), scene: (i16, i16)| {
			wait_until(|| {
				move_to(output.0, output.1);
				pointer() == scene
			})
		};
		let position = |window| {
			let reply = conn.translate_coordinates(window, root, 0, 0).unwrap().reply().unwrap();
			(reply.dst_x, reply.dst_y)
		};
		let configure = |window, aux: &x11rb::protocol::xproto::ConfigureWindowAux| {
			conn.configure_window(window, aux).unwrap();
			conn.flush().unwrap();
		};

		const RED: [u8; 3] = [255, 0, 0];
		const WHITE: [u8; 3] = [255, 255, 255];
		const BLACK: [u8; 3] = [0, 0, 0];
		let mut reader = FrameReader::new();

		// Steam's UI in white.
		let steam = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			steam,
			root,
			0,
			0,
			WIDTH,
			HEIGHT,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0xffffff),
		)
		.unwrap();
		set_cardinal(&conn, steam, b"STEAM_GAME", 769);
		conn.map_window(steam).unwrap();
		conn.flush().unwrap();
		assert!(wait_until(
			|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(steam)
		));
		// Sample points avoid the cursor, drawn at the output's center.
		assert_eq!(reader.shows(&handles.frames, &[((600, 330), WHITE)]), Ok(()));

		// A red game, created at the corner, then centered by itself, as
		// Wine does.
		let game = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			game,
			root,
			0,
			0,
			640,
			360,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0xff0000),
		)
		.unwrap();
		set_cardinal(&conn, game, b"STEAM_GAME", GAME_APP);
		conn.map_window(game).unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
		configure(game, &x11rb::protocol::xproto::ConfigureWindowAux::new().x(320).y(180));
		assert!(
			wait_until(|| position(game) == (320, 180)),
			"the game was placed at {:?}, not where it asked",
			position(game)
		);
		// Drawn 1:1 where it is, with black (not Steam) around it.
		assert_eq!(
			reader.shows(
				&handles.frames,
				&[
					((330, 190), RED),
					((600, 330), RED),
					((950, 530), RED),
					((310, 170), BLACK),
					((970, 550), BLACK),
					((100, 100), BLACK),
					((1270, 710), BLACK),
				]
			),
			Ok(())
		);

		// 1:1, not fitted up: output points are the game's own.
		assert!(
			moves_to((400, 250), (400, 250)),
			"output (400, 250) maps to {:?}, not 1:1 onto the game",
			pointer()
		);
		assert!(
			moves_to((955, 535), (955, 535)),
			"output (955, 535) maps to {:?}, not 1:1 near the game's corner",
			pointer()
		);
		// Outside the game is black: Steam's window there takes no input.
		move_to(100, 100);
		std::thread::sleep(std::time::Duration::from_millis(300));
		assert_ne!(
			pointer(),
			(100, 100),
			"the pointer reached Steam's window behind the game"
		);

		// Larger than the output at (100, 50): scaled down by 2/3 around its
		// place, so its top-left is the output's.
		configure(
			game,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(1920)
				.height(1080)
				.x(100)
				.y(50),
		);
		assert!(
			moves_to((300, 300), (550, 500)),
			"output (300, 300) maps to {:?}, not the game's (450, 450) at root (550, 500)",
			pointer()
		);
		assert_eq!(position(game), (100, 50));
		assert_eq!(
			reader.shows(&handles.frames, &[((2, 2), RED), ((640, 600), RED), ((1277, 717), RED)]),
			Ok(())
		);

		drop(conn);
		shut_down(stop);
	}

	/// Map a full-size child of `parent`, like a browser embedded in its window.
	fn map_child(conn: &impl Connection, parent: u32) -> u32 {
		let window = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			window,
			parent,
			0,
			0,
			WIDTH,
			HEIGHT,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0),
		)
		.unwrap();
		conn.map_window(window).unwrap();
		conn.flush().unwrap();
		window
	}

	/// A resuming client with another resolution reconfigures the live output.
	/// Windows held at the output size must follow it, or the application keeps
	/// rendering at the previous client's resolution and is scaled into the
	/// stream; a windowed application keeps its own size.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn live_output_reconfiguration_resizes_windows_held_at_output_size() {
		let (stop, _handles, mut launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let size = |window| {
			let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
			(geometry.width, geometry.height)
		};
		let big_picture = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 769)]);
		let windowed = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
		conn.configure_window(
			windowed,
			&x11rb::protocol::xproto::ConfigureWindowAux::new()
				.width(640)
				.height(480),
		)
		.unwrap();
		conn.flush().unwrap();
		assert!(wait_until(|| size(windowed) == (640, 480)));
		assert_eq!(size(big_picture), (WIDTH, HEIGHT));

		let effective_hdr = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(launched.reconfigure(super::OutputMode {
				width: 1920,
				height: 1080,
				refresh_rate: 60,
				hdr: false,
				capture_pacing: super::CapturePacing::Fixed,
			}))
			.expect("live reconfiguration");
		assert!(!effective_hdr);
		assert!(
			wait_until(|| size(big_picture) == (1920, 1080)),
			"Big Picture kept {:?} after the output became 1920x1080",
			size(big_picture)
		);
		assert_eq!(size(windowed), (640, 480));

		drop(conn);
		shut_down(stop);
	}

	/// Ask the window manager to make `window` fullscreen (`_NET_WM_STATE`).
	fn request_fullscreen(conn: &impl Connection, root: u32, window: u32) {
		let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
		let (state, fullscreen) = (atom(b"_NET_WM_STATE"), atom(b"_NET_WM_STATE_FULLSCREEN"));
		conn.send_event(
			false,
			root,
			EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
			ClientMessageEvent::new(32, window, state, [1u32, fullscreen, 0, 1, 0]),
		)
		.unwrap();
		conn.flush().unwrap();
	}

	/// A fullscreen game set to a resolution above the stream's (its settings
	/// remember another client's) must keep that size and be fitted into the
	/// stream. Holding its window at the output size showed only the top-left
	/// part of each frame, so the settings needed to fix it were out of view,
	/// and every part of the fitted game must stay reachable by the pointer.
	/// A game set below the stream keeps filling the output.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn fullscreen_game_above_the_stream_resolution_is_fitted_not_cropped() {
		const GAME_APP: u32 = 219990;
		let (stop, handles, mut launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let size = |window| {
			let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
			(geometry.width, geometry.height)
		};
		let pointer = || {
			let reply = conn.query_pointer(root).unwrap().reply().unwrap();
			(reply.root_x, reply.root_y)
		};
		let move_to = |x: i16, y: i16, (screen_width, screen_height)| {
			handles
				.input
				.send(crate::session::capture::input::CaptureInputEvent::MouseMoveAbsolute {
					x,
					y,
					screen_width,
					screen_height,
				})
				.unwrap();
		};
		// An absolute move is mapped through the transform in effect when the
		// compositor processes it, and that transform follows the game's
		// committed buffer, which lands after its resize. A move sent in
		// between is mapped by the previous size and not mapped again, so
		// moves are resent until they land; a wrong transform never lands.
		let stream = (WIDTH as i16, HEIGHT as i16);
		let moves_to = |screen, output: (i16, i16), scene: (i16, i16)| {
			wait_until(|| {
				move_to(output.0, output.1, screen);
				pointer() == scene
			})
		};
		let resize = |window, width: u32, height: u32| {
			conn.configure_window(
				window,
				&x11rb::protocol::xproto::ConfigureWindowAux::new()
					.width(width)
					.height(height),
			)
			.unwrap();
			conn.flush().unwrap();
		};

		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		request_fullscreen(&conn, root, game);
		assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));

		// 2560x1440 on the 1280x720 stream: kept, and fitted at 0.5.
		resize(game, 2560, 1440);
		assert!(
			wait_until(|| size(game) == (2560, 1440)),
			"the game was held at {:?} instead of its own 2560x1440",
			size(game)
		);
		std::thread::sleep(std::time::Duration::from_millis(200));
		assert_eq!(size(game), (2560, 1440), "the game was resized after focus settled");
		assert!(
			moves_to(stream, (640, 360), (1280, 720)),
			"output (640, 360) maps to {:?}, not the game's center (1280, 720)",
			pointer()
		);
		assert!(
			moves_to(stream, (1270, 710), (2540, 1420)),
			"output (1270, 710) maps to {:?}, not (2540, 1420) near the game's corner",
			pointer()
		);

		assert_eq!(size(root), (2560, 1440), "Xwayland's screen does not cover the game");

		// A wider aspect than the stream's: the screen keeps the stream's
		// aspect, and the game is centered in it.
		resize(game, 2560, 1080);
		assert!(wait_until(|| size(game) == (2560, 1080)));
		// Root coordinates: Smithay's XWM reparents the window into a frame.
		let position = || {
			let reply = conn.translate_coordinates(game, root, 0, 0).unwrap().reply().unwrap();
			(reply.dst_x, reply.dst_y)
		};
		assert!(
			wait_until(|| position() == (0, 180)),
			"the game was placed at {:?}",
			position()
		);
		assert_eq!(size(root), (2560, 1440));

		// Settings changed back below the stream: the output size again.
		resize(game, 640, 480);
		assert!(
			wait_until(|| size(game) == (WIDTH, HEIGHT)),
			"a smaller game was left at {:?}",
			size(game)
		);
		assert!(
			wait_until(|| size(root) == (WIDTH, HEIGHT)),
			"Xwayland's screen stayed at {:?}",
			size(root)
		);
		assert!(
			moves_to(stream, (1270, 710), (1270, 710)),
			"input stayed scaled: {:?}",
			pointer()
		);
		conn.destroy_window(game).unwrap();
		conn.flush().unwrap();

		// A game whose window is created above the stream size.
		let game = conn.generate_id().unwrap();
		conn.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			game,
			root,
			0,
			0,
			1920,
			1080,
			0,
			WindowClass::INPUT_OUTPUT,
			x11rb::COPY_FROM_PARENT,
			&CreateWindowAux::new().background_pixel(0),
		)
		.unwrap();
		set_cardinal(&conn, game, b"STEAM_GAME", GAME_APP);
		conn.map_window(game).unwrap();
		conn.flush().unwrap();
		request_fullscreen(&conn, root, game);
		assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));
		assert!(
			wait_until(|| size(root) == (1920, 1080)),
			"Xwayland's screen is {:?} for a 1920x1080 game",
			size(root)
		);
		assert_eq!(size(game), (1920, 1080));

		// A client resuming at the game's resolution streams it 1:1; the
		// recorded size is dropped, so the game then follows the output.
		let reconfigure = |launched: &mut super::LaunchedCompositor, width, height| {
			tokio::runtime::Builder::new_current_thread()
				.build()
				.unwrap()
				.block_on(launched.reconfigure(super::OutputMode {
					width,
					height,
					refresh_rate: 60,
					hdr: false,
					capture_pacing: super::CapturePacing::Fixed,
				}))
				.expect("live reconfiguration");
		};
		reconfigure(&mut launched, 1920, 1080);
		assert!(
			wait_until(|| size(root) == (1920, 1080) && size(game) == (1920, 1080)),
			"screen {:?} and game {:?} at the game's resolution",
			size(root),
			size(game)
		);
		assert!(
			moves_to((1920, 1080), (1270, 710), (1270, 710)),
			"input stayed scaled at the game's resolution: {:?}",
			pointer()
		);
		// A client still reporting 720p coordinates should be normalized once.
		assert!(moves_to(stream, (640, 360), (960, 540)));
		reconfigure(&mut launched, 1280, 720);
		assert!(
			wait_until(|| size(root) == (WIDTH, HEIGHT) && size(game) == (WIDTH, HEIGHT)),
			"screen {:?} and game {:?} did not follow the output",
			size(root),
			size(game)
		);

		drop(conn);
		shut_down(stop);
	}

	/// A maximized Wine window overhangs the screen by its frame on every side,
	/// as on Windows (2886x1926 for World of Warcraft on a 2880x1920 stream).
	/// That is not a resolution above the stream: the window stays at the
	/// output size (and exportable) and the screen does not grow. Once a game
	/// above the stream has grown the screen, Wine maximizing it again to the
	/// grown screen plus its frame must not grow the screen further.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn maximized_window_frame_overhang_keeps_the_stream_size() {
		const GAME_APP: u32 = 219990;
		let (stop, _handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let size = |window| {
			let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
			(geometry.width, geometry.height)
		};
		let resize = |window, width: u32, height: u32| {
			conn.configure_window(
				window,
				&x11rb::protocol::xproto::ConfigureWindowAux::new()
					.width(width)
					.height(height),
			)
			.unwrap();
			conn.flush().unwrap();
		};
		let settle = || std::thread::sleep(std::time::Duration::from_millis(300));

		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", GAME_APP)]);
		request_fullscreen(&conn, root, game);
		assert!(wait_until(|| cardinal(&conn, root, b"_NET_ACTIVE_WINDOW") == Some(game)));

		resize(game, u32::from(WIDTH) + 6, u32::from(HEIGHT) + 6);
		settle();
		assert_eq!(size(root), (WIDTH, HEIGHT), "a frame overhang grew the screen");
		assert_eq!(size(game), (WIDTH, HEIGHT), "a frame overhang was kept");

		// A real resolution above the stream grows the screen once...
		resize(game, 2560, 1440);
		assert!(wait_until(|| size(root) == (2560, 1440) && size(game) == (2560, 1440)));
		// ...and maximizing to it plus a frame keeps it there.
		resize(game, 2566, 1446);
		settle();
		assert_eq!(size(root), (2560, 1440), "the screen grew again for a frame overhang");
		assert_eq!(size(game), (2560, 1440));

		drop(conn);
		shut_down(stop);
	}

	/// A focus target destroyed while the compositor selects its events yields
	/// an asynchronous BadWindow. It must be ignored: Xlib's default handler
	/// exits the process, which took the whole server down on hardware.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn x11_errors_on_destroyed_focus_windows_are_not_fatal() {
		let (stop, _handles, launched) = launch();
		let display = launched.ready().display.xdisplay;
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{display}"))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let focus = super::x11_focus::X11Focus::open(display).expect("X11 focus connection");
		for _ in 0..5 {
			let window = map_fullscreen(&conn, root, &[]);
			conn.destroy_window(window).unwrap();
			conn.sync().unwrap();
			// Selecting events on, then reading through, a destroyed window.
			focus.watch_keyboard_focus(window);
			focus.flush();
			let _ = focus.get_input_focus();
			let _ = focus.drain_events();
		}
		drop(focus);
		drop(conn);
		shut_down(stop);
	}

	/// GPU memory of this process's DRM clients (every `drm-total-*` region,
	/// once per client), or `None` when the driver reports no memory keys.
	fn drm_memory_bytes() -> Option<u64> {
		let mut clients = std::collections::HashMap::new();
		for entry in std::fs::read_dir("/proc/self/fdinfo").ok()?.flatten() {
			let Ok(text) = std::fs::read_to_string(entry.path()) else {
				continue;
			};
			let Some(id) = text.lines().find_map(|line| line.strip_prefix("drm-client-id:")) else {
				continue;
			};
			let total = text
				.lines()
				.filter_map(|line| line.strip_prefix("drm-total-"))
				.filter_map(|rest| {
					let mut fields = rest.split_once(':')?.1.split_whitespace();
					let value: u64 = fields.next()?.parse().ok()?;
					Some(
						value
							* match fields.next() {
								Some("KiB") => 1 << 10,
								Some("MiB") => 1 << 20,
								Some("GiB") => 1 << 30,
								_ => 1,
							},
					)
				})
				.reduce(|a, b| a + b);
			if let Some(total) = total {
				clients.insert(id.trim().to_owned(), total);
			}
		}
		(!clients.is_empty()).then(|| clients.values().sum())
	}

	/// A client's destroyed DMA-BUF `wl_buffer` must not stay alive in the
	/// GLES import cache while every frame is exported directly (nothing is
	/// rendered, so the renderer never cleans its cache by itself). Games
	/// recreate swapchains at startup and on mode changes; at 4K that retained
	/// hundreds of MiB of the game's VRAM for the whole session.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn destroyed_client_dmabufs_release_their_memory() {
		use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
		use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier, dmabuf::AsDmabuf};
		use wayland_client::protocol::{wl_buffer, wl_registry};
		use wayland_protocols::wp::linux_dmabuf::zv1::client::{
			zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
			zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
		};

		#[derive(Default)]
		struct Client {
			dmabuf: Option<ZwpLinuxDmabufV1>,
		}
		impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
			fn event(
				state: &mut Self,
				registry: &wl_registry::WlRegistry,
				event: wl_registry::Event,
				_: &(),
				_: &wayland_client::Connection,
				qh: &wayland_client::QueueHandle<Self>,
			) {
				if let wl_registry::Event::Global {
					name,
					interface,
					version,
				} = event
					&& interface == "zwp_linux_dmabuf_v1"
				{
					state.dmabuf = Some(registry.bind(name, version.min(3), qh, ()));
				}
			}
		}
		wayland_client::delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
		wayland_client::delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);
		wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);

		let (stop, _handles, launched) = launch();
		let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		let wayland =
			wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
		let mut queue = wayland.new_event_queue();
		let qh = queue.handle();
		wayland.display().get_registry(&qh, ());
		let mut client = Client::default();
		queue.roundtrip(&mut client).unwrap();
		let linux_dmabuf = client.dmabuf.clone().expect("zwp_linux_dmabuf_v1 is advertised");

		let Some(baseline) = drm_memory_bytes() else {
			eprintln!("skipped: this driver reports no DRM fdinfo memory");
			shut_down(stop);
			return;
		};
		// Large enough to stand out from driver noise.
		const SIZE: u32 = 4096;
		const BYTES: u64 = SIZE as u64 * SIZE as u64 * 4;
		let node = super::find_render_node(&None).unwrap();
		let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
		let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
		let buffer = allocator
			.create_buffer(SIZE, SIZE, Fourcc::Argb8888, &[Modifier::Linear])
			.unwrap();
		let dmabuf = buffer.export().unwrap();
		let params = linux_dmabuf.create_params(&qh, ());
		let modifier: u64 = dmabuf.format().modifier.into();
		for (index, ((handle, offset), stride)) in
			dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).enumerate()
		{
			params.add(
				handle,
				index as u32,
				offset,
				stride,
				(modifier >> 32) as u32,
				modifier as u32,
			);
		}
		let wl_buffer = params.create_immed(
			SIZE as i32,
			SIZE as i32,
			Fourcc::Argb8888 as u32,
			zwp_linux_buffer_params_v1::Flags::empty(),
			&qh,
			(),
		);
		queue.roundtrip(&mut client).unwrap();
		assert!(
			drm_memory_bytes().unwrap() >= baseline + BYTES,
			"the client buffer is allocated and imported"
		);

		wl_buffer.destroy();
		params.destroy();
		queue.roundtrip(&mut client).unwrap();
		drop(dmabuf);
		drop(buffer);
		drop(allocator);
		assert!(
			wait_until(|| drm_memory_bytes().unwrap() < baseline + BYTES / 4),
			"the compositor still holds the destroyed client buffer: {} MiB above baseline",
			drm_memory_bytes().unwrap().saturating_sub(baseline) >> 20
		);
		shut_down(stop);
	}

	/// Wine's Wayland driver presents a game as a toplevel holding a
	/// transparent ARGB placeholder (no opaque region) with the swapchain on a
	/// desynchronized subsurface above it. The swapchain fills the output and
	/// has no alpha channel, so it is the frame: exported directly rather than
	/// composited for `transparent`/`subsurfaces`.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn wine_wayland_swapchain_subsurface_is_exported_directly() {
		use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
		use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier, dmabuf::AsDmabuf};
		use std::os::fd::{AsFd, FromRawFd, OwnedFd};
		use wayland_client::protocol::{
			wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
		};
		use wayland_protocols::wp::linux_dmabuf::zv1::client::{
			zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
			zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
		};
		use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

		#[derive(Default)]
		struct Client {
			globals: Vec<(u32, String, u32)>,
			configure: Option<u32>,
		}
		impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
			fn event(
				state: &mut Self,
				_: &wl_registry::WlRegistry,
				event: wl_registry::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let wl_registry::Event::Global {
					name,
					interface,
					version,
				} = event
				{
					state.globals.push((name, interface, version));
				}
			}
		}
		impl wayland_client::Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
			fn event(
				_: &mut Self,
				base: &xdg_wm_base::XdgWmBase,
				event: xdg_wm_base::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let xdg_wm_base::Event::Ping { serial } = event {
					base.pong(serial);
				}
			}
		}
		impl wayland_client::Dispatch<xdg_surface::XdgSurface, ()> for Client {
			fn event(
				state: &mut Self,
				_: &xdg_surface::XdgSurface,
				event: xdg_surface::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let xdg_surface::Event::Configure { serial } = event {
					state.configure = Some(serial);
				}
			}
		}
		wayland_client::delegate_noop!(Client: ignore wl_compositor::WlCompositor);
		wayland_client::delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
		wayland_client::delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
		wayland_client::delegate_noop!(Client: ignore wl_surface::WlSurface);
		wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
		wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
		wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);
		wayland_client::delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
		wayland_client::delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
		wayland_client::delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);

		let stop = async_shutdown::ShutdownManager::new();
		let (foreground, _) = tokio::sync::watch::channel(None);
		let (compositor, handles) = Compositor::new(
			CompositorConfig::default(),
			CompositorContext {
				width: WIDTH.into(),
				height: HEIGHT.into(),
				refresh_rate: 60,
				hdr: false,
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground,
		);
		let launched = compositor.launch().expect("compositor launch");
		let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		let wayland =
			wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
		let mut queue = wayland.new_event_queue();
		let qh = queue.handle();
		let registry = wayland.display().get_registry(&qh, ());
		let mut client = Client::default();
		queue.roundtrip(&mut client).unwrap();
		let bind = |interface: &str, max: u32| {
			let (name, _, version) = client
				.globals
				.iter()
				.find(|(_, name, _)| name == interface)
				.unwrap_or_else(|| panic!("{interface} is advertised"));
			(*name, (*version).min(max))
		};
		let (name, version) = bind("wl_compositor", 4);
		let wl_compositor: wl_compositor::WlCompositor = registry.bind(name, version, &qh, ());
		let (name, version) = bind("wl_subcompositor", 1);
		let subcompositor: wl_subcompositor::WlSubcompositor = registry.bind(name, version, &qh, ());
		let (name, version) = bind("wl_shm", 1);
		let shm: wl_shm::WlShm = registry.bind(name, version, &qh, ());
		let (name, version) = bind("xdg_wm_base", 1);
		let wm_base: xdg_wm_base::XdgWmBase = registry.bind(name, version, &qh, ());
		let (name, version) = bind("zwp_linux_dmabuf_v1", 3);
		let linux_dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, version, &qh, ());

		let (width, height) = (i32::from(WIDTH), i32::from(HEIGHT));
		let toplevel_surface = wl_compositor.create_surface(&qh, ());
		let xdg_surface = wm_base.get_xdg_surface(&toplevel_surface, &qh, ());
		let toplevel = xdg_surface.get_toplevel(&qh, ());
		toplevel_surface.commit();
		while client.configure.is_none() {
			queue.blocking_dispatch(&mut client).unwrap();
		}
		xdg_surface.ack_configure(client.configure.take().unwrap());
		xdg_surface.set_window_geometry(0, 0, width, height);

		// The placeholder: zero-filled (transparent) ARGB8888 shared memory.
		let size = width * height * 4;
		// SAFETY: memfd_create takes a NUL-terminated name and returns a new
		// descriptor that the OwnedFd takes over.
		let memfd = unsafe {
			let fd = libc::memfd_create(c"placeholder".as_ptr(), libc::MFD_CLOEXEC);
			assert!(fd >= 0);
			OwnedFd::from_raw_fd(fd)
		};
		std::fs::File::from(memfd.try_clone().unwrap())
			.set_len(size as u64)
			.unwrap();
		let pool = shm.create_pool(memfd.as_fd(), size, &qh, ());
		let placeholder = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &qh, ());
		toplevel_surface.attach(Some(&placeholder), 0, 0);
		toplevel_surface.damage_buffer(0, 0, width, height);
		toplevel_surface.commit();

		// The swapchain: an opaque-format DMA-BUF on a desynchronized subsurface,
		// with a modifier the encoders import, as a client following the
		// compositor's DMA-BUF feedback picks. A LINEAR buffer is not one on
		// every GPU: on an RTX 3080 it was composited for its format.
		let node = super::find_render_node(&None).unwrap();
		let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
		let importable = crate::gpu::ImportableModifiers::query(&crate::gpu::capture_context(&file).unwrap());
		let modifiers: Vec<Modifier> = importable
			.modifiers(Fourcc::Xrgb8888 as u32)
			.into_iter()
			.map(Modifier::from)
			.collect();
		assert!(!modifiers.is_empty(), "the encoders import no XRGB8888 modifier");
		let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
		let buffer = allocator
			.create_buffer(WIDTH.into(), HEIGHT.into(), Fourcc::Xrgb8888, &modifiers)
			.unwrap();
		let dmabuf = buffer.export().unwrap();
		let params = linux_dmabuf.create_params(&qh, ());
		let modifier: u64 = dmabuf.format().modifier.into();
		for (index, ((handle, offset), stride)) in
			dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).enumerate()
		{
			params.add(
				handle,
				index as u32,
				offset,
				stride,
				(modifier >> 32) as u32,
				modifier as u32,
			);
		}
		let swapchain = params.create_immed(
			width,
			height,
			Fourcc::Xrgb8888 as u32,
			zwp_linux_buffer_params_v1::Flags::empty(),
			&qh,
			(),
		);
		let game_surface = wl_compositor.create_surface(&qh, ());
		let subsurface = subcompositor.get_subsurface(&game_surface, &toplevel_surface, &qh, ());
		subsurface.set_desync();
		subsurface.set_position(0, 0);
		subsurface.place_above(&toplevel_surface);
		toplevel_surface.commit();

		let mut origins = Vec::new();
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		while std::time::Instant::now() < deadline {
			// Fresh swapchain content each round, like a running game.
			game_surface.attach(Some(&swapchain), 0, 0);
			game_surface.damage_buffer(0, 0, width, height);
			game_surface.commit();
			queue.roundtrip(&mut client).unwrap();
			if let Ok(frame) = handles.frames.recv_timeout(std::time::Duration::from_millis(100)) {
				frame.consumed.store(true, std::sync::atomic::Ordering::Release);
				let origin = frame.origin;
				drop(frame);
				origins.push(origin);
				if origin.path == crate::session::capture::frame::CapturePath::Direct {
					break;
				}
			}
		}
		assert_eq!(
			origins.last().map(|origin| origin.path),
			Some(crate::session::capture::frame::CapturePath::Direct),
			"the swapchain subsurface ({:?}) was not exported directly: {origins:?}",
			dmabuf.format()
		);

		drop((toplevel, subsurface, placeholder, pool, swapchain, params));
		drop(wayland);
		drop(dmabuf);
		drop(buffer);
		drop(allocator);
		shut_down(stop);
	}

	/// A native toplevel that keeps its own size (a windowed app under Wine's
	/// Wayland driver, which ignores a configure size without
	/// maximized/fullscreen/tiled/resizing state) must not be answered with a
	/// configure on every commit, while one that ignored only the initial size
	/// (wlroots' wayland backend) still adopts the output size.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn toplevel_ignoring_the_configure_size_gets_bounded_configures() {
		use std::os::fd::AsFd;
		use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface};
		use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

		#[derive(Default)]
		struct Client {
			compositor: Option<wl_compositor::WlCompositor>,
			shm: Option<wl_shm::WlShm>,
			wm_base: Option<xdg_wm_base::XdgWmBase>,
			configures: usize,
			proposed: (i32, i32),
			unacked: Option<u32>,
		}
		impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
			fn event(
				state: &mut Self,
				registry: &wl_registry::WlRegistry,
				event: wl_registry::Event,
				_: &(),
				_: &wayland_client::Connection,
				qh: &wayland_client::QueueHandle<Self>,
			) {
				if let wl_registry::Event::Global { name, interface, .. } = event {
					match interface.as_str() {
						"wl_compositor" => state.compositor = Some(registry.bind(name, 4, qh, ())),
						"wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
						"xdg_wm_base" => state.wm_base = Some(registry.bind(name, 1, qh, ())),
						_ => {},
					}
				}
			}
		}
		impl wayland_client::Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
			fn event(
				_: &mut Self,
				wm_base: &xdg_wm_base::XdgWmBase,
				event: xdg_wm_base::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let xdg_wm_base::Event::Ping { serial } = event {
					wm_base.pong(serial);
				}
			}
		}
		impl wayland_client::Dispatch<xdg_surface::XdgSurface, ()> for Client {
			fn event(
				state: &mut Self,
				_: &xdg_surface::XdgSurface,
				event: xdg_surface::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let xdg_surface::Event::Configure { serial } = event {
					state.configures += 1;
					state.unacked = Some(serial);
				}
			}
		}
		impl wayland_client::Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
			fn event(
				state: &mut Self,
				_: &xdg_toplevel::XdgToplevel,
				event: xdg_toplevel::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let xdg_toplevel::Event::Configure { width, height, .. } = event
					&& width > 0
					&& height > 0
				{
					state.proposed = (width, height);
				}
			}
		}
		wayland_client::delegate_noop!(Client: ignore wl_compositor::WlCompositor);
		wayland_client::delegate_noop!(Client: ignore wl_surface::WlSurface);
		wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
		wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
		wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);

		const OWN: (i32, i32) = (1000, 600);
		const COMMITS: usize = 100;
		// Initial configure, the one answer to a mismatch, and a few
		// focus/activation changes; the old storm sent one per commit.
		const MAX_CONFIGURES: usize = 6;

		let (stop, _handles, launched) = launch();
		let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		// Returns the configures received and the size of the last commit.
		let run = |adopt_after_first: bool| -> (usize, (i32, i32)) {
			let wayland =
				wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(&socket).unwrap())
					.unwrap();
			let mut queue = wayland.new_event_queue();
			let qh = queue.handle();
			wayland.display().get_registry(&qh, ());
			let mut client = Client::default();
			queue.roundtrip(&mut client).unwrap();
			let surface = client
				.compositor
				.as_ref()
				.expect("wl_compositor")
				.create_surface(&qh, ());
			let xdg = client
				.wm_base
				.as_ref()
				.expect("xdg_wm_base")
				.get_xdg_surface(&surface, &qh, ());
			let _toplevel = xdg.get_toplevel(&qh, ());
			surface.commit();
			queue.roundtrip(&mut client).unwrap();

			let bytes = i32::from(WIDTH).max(OWN.0) * i32::from(HEIGHT).max(OWN.1) * 4;
			let file = tempfile::tempfile().unwrap();
			file.set_len(bytes as u64).unwrap();
			let pool = client
				.shm
				.as_ref()
				.expect("wl_shm")
				.create_pool(file.as_fd(), bytes, &qh, ());
			let mut buffer: Option<(wl_buffer::WlBuffer, (i32, i32))> = None;
			let mut drawn = OWN;
			for _ in 0..COMMITS {
				if let Some(serial) = client.unacked.take() {
					xdg.ack_configure(serial);
				}
				drawn = if adopt_after_first && client.configures > 1 {
					client.proposed
				} else {
					OWN
				};
				if buffer.as_ref().is_none_or(|(_, size)| *size != drawn) {
					let next = pool.create_buffer(0, drawn.0, drawn.1, drawn.0 * 4, wl_shm::Format::Argb8888, &qh, ());
					buffer = Some((next, drawn));
				}
				surface.attach(buffer.as_ref().map(|(b, _)| b), 0, 0);
				surface.damage(0, 0, drawn.0, drawn.1);
				surface.commit();
				queue.roundtrip(&mut client).unwrap();
			}
			(client.configures, drawn)
		};

		let (configures, drawn) = run(false);
		assert_eq!(drawn, OWN);
		assert!(
			configures <= MAX_CONFIGURES,
			"{configures} configures over {COMMITS} commits for a client that keeps its own size"
		);
		let (configures, drawn) = run(true);
		assert_eq!(
			drawn,
			(i32::from(WIDTH), i32::from(HEIGHT)),
			"a client that dropped the initial size adopts the output size"
		);
		assert!(configures <= MAX_CONFIGURES, "{configures} configures");
		shut_down(stop);
	}

	#[allow(dead_code, unused_imports, non_upper_case_globals, clippy::all)]
	mod input_method_client {
		use wayland_client;
		use wayland_client::protocol::*;
		pub mod __interfaces {
			use wayland_client::backend as wayland_backend;
			use wayland_client::protocol::__interfaces::*;
			wayland_scanner::generate_interfaces!("protocols/gamescope-input-method.xml");
		}
		use self::__interfaces::*;
		wayland_scanner::generate_client_code!("protocols/gamescope-input-method.xml");
	}

	/// Steam's on-screen keyboard commits text through the gamescope input
	/// method. It must arrive as key presses of the seat's keymap without
	/// a single `MappingNotify`, which makes Wine rebuild its keyboard tables
	/// (the per-key game stutter of Steam's XTest fallback).
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn steam_input_method_types_without_keymap_changes() {
		use input_method_client::gamescope_input_method::{self as ime, GamescopeInputMethod};
		use input_method_client::gamescope_input_method_manager::GamescopeInputMethodManager;
		use wayland_client::protocol::{wl_registry, wl_seat};
		use x11rb::protocol::Event;
		use x11rb::protocol::xproto::ChangeWindowAttributesAux;

		#[derive(Default)]
		struct Client {
			manager: Option<GamescopeInputMethodManager>,
			seat: Option<wl_seat::WlSeat>,
			serial: Option<u32>,
		}
		impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Client {
			fn event(
				state: &mut Self,
				registry: &wl_registry::WlRegistry,
				event: wl_registry::Event,
				_: &(),
				_: &wayland_client::Connection,
				qh: &wayland_client::QueueHandle<Self>,
			) {
				if let wl_registry::Event::Global {
					name,
					interface,
					version,
				} = event
				{
					match interface.as_str() {
						"gamescope_input_method_manager" => {
							state.manager = Some(registry.bind(name, version.min(2), qh, ()));
						},
						"wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
						_ => {},
					}
				}
			}
		}
		impl wayland_client::Dispatch<GamescopeInputMethod, ()> for Client {
			fn event(
				state: &mut Self,
				_: &GamescopeInputMethod,
				event: ime::Event,
				_: &(),
				_: &wayland_client::Connection,
				_: &wayland_client::QueueHandle<Self>,
			) {
				if let ime::Event::Done { serial } = event {
					state.serial = Some(serial);
				}
			}
		}
		wayland_client::delegate_noop!(Client: ignore wl_seat::WlSeat);
		wayland_client::delegate_noop!(Client: ignore GamescopeInputMethodManager);

		let (stop, handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
		conn.change_window_attributes(game, &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS))
			.unwrap();
		conn.flush().unwrap();
		assert!(wait_until(
			|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
		));

		let socket = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		let wayland =
			wayland_client::Connection::from_socket(std::os::unix::net::UnixStream::connect(socket).unwrap()).unwrap();
		let mut queue = wayland.new_event_queue();
		let qh = queue.handle();
		wayland.display().get_registry(&qh, ());
		let mut client = Client::default();
		queue.roundtrip(&mut client).unwrap();
		let manager = client
			.manager
			.clone()
			.expect("gamescope_input_method_manager is advertised");
		let input_method = manager.create_input_method(client.seat.as_ref().unwrap(), &qh, ());
		queue.roundtrip(&mut client).unwrap();
		let serial = client.serial.expect("done serial");
		// Xwayland remaps its core keyboard once, on the first key it receives
		// from any source. Type one ordinary key first; only the commit is measured.
		let drain = |millis: u64| {
			let until = std::time::Instant::now() + std::time::Duration::from_millis(millis);
			while std::time::Instant::now() < until {
				if conn.poll_for_event().unwrap().is_none() {
					std::thread::sleep(std::time::Duration::from_millis(10));
				}
			}
		};
		for event in [
			crate::session::capture::input::CaptureInputEvent::KeyDown { keycode: 2 },
			crate::session::capture::input::CaptureInputEvent::KeyUp { keycode: 2 },
		] {
			handles.input.send(event).unwrap();
		}
		drain(500);
		input_method.set_string("aZ".into());
		input_method.set_action(ime::Action::DeleteLeft);
		input_method.commit(serial);
		queue.roundtrip(&mut client).unwrap();

		let min_keycode = conn.setup().min_keycode;
		let max_keycode = conn.setup().max_keycode;
		let mapping = conn
			.get_keyboard_mapping(min_keycode, max_keycode - min_keycode + 1)
			.unwrap()
			.reply()
			.unwrap();
		let keysym = |keycode: u8, shifted: bool| {
			let per = usize::from(mapping.keysyms_per_keycode);
			mapping.keysyms[usize::from(keycode - min_keycode) * per + usize::from(shifted)]
		};
		let mut typed = Vec::new();
		let mut mapping_notifies = 0;
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
		// X keycode of Shift_L (evdev 42 + 8), pressed around the capital.
		const SHIFT: u8 = 50;
		while std::time::Instant::now() < deadline && typed.len() < 3 {
			match conn.poll_for_event().unwrap() {
				Some(Event::KeyPress(press)) if press.detail == SHIFT => {},
				Some(Event::KeyPress(press)) => {
					let shifted = u16::from(press.state) & u16::from(x11rb::protocol::xproto::KeyButMask::SHIFT) != 0;
					typed.push(keysym(press.detail, shifted));
				},
				Some(Event::MappingNotify(_)) => mapping_notifies += 1,
				Some(_) => {},
				None => std::thread::sleep(std::time::Duration::from_millis(10)),
			}
		}
		// a, Z (Shift held), BackSpace.
		assert_eq!(typed, [0x61, 0x5a, 0xff08], "typed keysyms");
		assert_eq!(mapping_notifies, 0, "the input method must not change the keymap");
		drop(input_method);
		drop(conn);
		shut_down(stop);
	}

	/// A keyboard/mouse a sandboxed remapper creates through the uinput proxy
	/// reaches the focused window through the seat. A key the remapper and the
	/// client both hold stays down until the last of them lets go, and
	/// removing the device releases what it held.
	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn sandbox_keyboard_and_pointer_reach_the_focused_window() {
		use crate::session::capture::input::{
			CaptureInputEvent, SandboxInputEvent, SandboxInputMessage, SandboxInputQueue,
		};
		use x11rb::protocol::Event;
		use x11rb::protocol::xproto::{AutoRepeatMode, ChangeKeyboardControlAux, ChangeWindowAttributesAux};

		// X keycode of evdev KEY_W (17 + 8).
		const W: u8 = 25;
		let (stop, handles, launched) = launch();
		let (conn, screen_num) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let root = conn.setup().roots[screen_num].root;
		// The test reads the X key state while W is held: no autorepeat.
		conn.change_keyboard_control(&ChangeKeyboardControlAux::new().auto_repeat_mode(AutoRepeatMode::OFF))
			.unwrap();
		let game = map_fullscreen(&conn, root, &[(b"STEAM_GAME", 219990)]);
		conn.change_window_attributes(
			game,
			&ChangeWindowAttributesAux::new()
				.event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION),
		)
		.unwrap();
		conn.flush().unwrap();
		assert!(wait_until(
			|| conn.get_input_focus().unwrap().reply().unwrap().focus == game
		));
		let w_down = || {
			let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
			keys[usize::from(W / 8)] & (1 << (W % 8)) != 0
		};
		let queue = SandboxInputQueue::default();
		let deliver = |message| {
			if queue.push(message) {
				handles
					.input
					.send(CaptureInputEvent::SandboxInputReady(queue.clone()))
					.unwrap();
			}
		};

		deliver(SandboxInputMessage::Frame {
			device: 1,
			events: vec![
				SandboxInputEvent::Key {
					code: 17,
					pressed: true,
				},
				SandboxInputEvent::Relative { dx: 40, dy: 20 },
				SandboxInputEvent::Button {
					code: 0x110,
					pressed: true,
				},
				SandboxInputEvent::Button {
					code: 0x110,
					pressed: false,
				},
				SandboxInputEvent::Scroll {
					horizontal: false,
					amount: -120,
				},
			],
		});
		let (mut pressed, mut motion, mut buttons) = (Vec::new(), false, Vec::new());
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
		while std::time::Instant::now() < deadline && !(pressed.contains(&W) && motion && buttons.len() >= 2) {
			match conn.poll_for_event().unwrap() {
				Some(Event::KeyPress(press)) => pressed.push(press.detail),
				Some(Event::MotionNotify(_)) => motion = true,
				Some(Event::ButtonPress(press)) => buttons.push(press.detail),
				Some(_) => {},
				None => std::thread::sleep(std::time::Duration::from_millis(10)),
			}
		}
		assert!(
			pressed.contains(&W),
			"the sandbox key press reaches the window: {pressed:?}"
		);
		assert!(motion, "relative motion reaches the window");
		// Left button, then scroll down (X button 5).
		assert_eq!(buttons, [1, 5], "button and wheel reach the window");
		assert!(wait_until(w_down));

		// The client presses and releases the same key: the sandbox still holds it.
		handles.input.send(CaptureInputEvent::KeyDown { keycode: 17 }).unwrap();
		handles.input.send(CaptureInputEvent::KeyUp { keycode: 17 }).unwrap();
		std::thread::sleep(std::time::Duration::from_millis(300));
		assert!(w_down(), "a key still held by the sandbox device stays down");

		// The remapper goes away (killed, device destroyed): its key is released.
		deliver(SandboxInputMessage::Removed { device: 1 });
		assert!(wait_until(|| !w_down()), "removing the device releases its key");
		drop(conn);
		shut_down(stop);
	}
}

#[cfg(test)]
mod keyboard_tests {
	use super::{HostKeymap, KeyboardConfig};

	fn host() -> HostKeymap {
		HostKeymap {
			layout: "de".to_string(),
			variant: "nodeadkeys".to_string(),
			model: "pc105".to_string(),
			options: "caps:escape".to_string(),
		}
	}

	#[test]
	fn a_configured_layout_ignores_the_host() {
		let config = KeyboardConfig {
			layout: "fr".to_string(),
			..KeyboardConfig::default()
		};
		assert_eq!(config.with_host_keymap(Some(&host())), config);
	}

	#[test]
	fn an_empty_layout_takes_the_host_keymap() {
		let resolved = KeyboardConfig::default().with_host_keymap(Some(&host()));
		assert_eq!(
			resolved,
			KeyboardConfig {
				layout: "de".to_string(),
				variant: "nodeadkeys".to_string(),
				model: "pc105".to_string(),
				options: Some("caps:escape".to_string()),
			}
		);
	}

	#[test]
	fn configured_fields_win_over_the_host() {
		let config = KeyboardConfig {
			variant: "neo".to_string(),
			options: Some(String::new()),
			..KeyboardConfig::default()
		};
		let resolved = config.with_host_keymap(Some(&host()));
		assert_eq!(resolved.layout, "de");
		assert_eq!(resolved.variant, "neo");
		assert_eq!(resolved.options, Some(String::new()));
	}

	#[test]
	fn no_host_layout_falls_back_to_us() {
		assert_eq!(KeyboardConfig::default().with_host_keymap(None).layout, "us");
		let empty = HostKeymap::default();
		assert_eq!(KeyboardConfig::default().with_host_keymap(Some(&empty)).layout, "us");
	}
}
