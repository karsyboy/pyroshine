//! Compositor initialization and its event loop, on the compositor thread.

use async_shutdown::ShutdownManager;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::{Capability, GlesRenderer};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::utils::Transform;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
// The shared capture contract this backend produces; submodules reach it as
// `super::super::frame` and `super::super::admission`.
use super::state::MoonshineCompositor;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::{CaptureCapabilities, CapturePacing, OutputMode};
use crate::session::manager::SessionShutdownReason;

use super::config::{BenchPointer, CompositorConfig, VrrCapture};
use super::handle::{CompositorContext, CompositorOutputs, CompositorReconfigure};
use super::{capture, color_render, input};

/// Main compositor loop running on a dedicated thread.
pub(super) fn run_compositor(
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
pub(super) fn find_render_node(gpu_config: &Option<String>) -> Result<std::path::PathBuf, String> {
	crate::healthcheck::find_render_node(gpu_config)
}
