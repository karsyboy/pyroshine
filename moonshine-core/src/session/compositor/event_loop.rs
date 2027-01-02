//! The compositor thread: its event sources, its loop and its teardown.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use smithay::reexports::calloop::channel::{self, Channel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::ping::PingSource;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Dispatcher, EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::wayland_server::Display;

use super::capture;
use super::config::{BenchPointer, CompositorConfig, VrrCapture};
use super::graphics::Graphics;
use super::handle::{CompositorContext, CompositorOutputs, CompositorReconfigure, CompositorRequests, StartError};
use super::input::{drain_pending_text, process_input};
use super::state::MoonshineCompositor;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::phase_lock::PhaseLockUpdate;
use crate::session::capture::{CapturePacing, OutputMode};
use crate::session::manager::SessionShutdownReason;

pub(super) type WaylandDispatcher =
	Dispatcher<'static, Generic<Display<MoonshineCompositor>, std::io::Error>, MoonshineCompositor>;

/// Main compositor loop running on a dedicated thread.
pub(super) fn run_compositor(
	config: CompositorConfig,
	context: CompositorContext,
	mut outputs: CompositorOutputs,
	requests: CompositorRequests,
	scaling_fit: Arc<AtomicBool>,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<(), StartError> {
	let capture_demand = outputs.frame_tx.take_demand_source();
	let graphics = Graphics::open(&config.gpu, config.hdr)?;
	outputs.frame_tx.set_context(graphics.capture_context.clone());

	let mut event_loop: EventLoop<MoonshineCompositor> =
		EventLoop::try_new().map_err(|e| format!("Failed to create event loop: {e}"))?;
	let handle = event_loop.handle();
	let display =
		Display::<MoonshineCompositor>::new().map_err(|e| format!("Failed to create Wayland display: {e}"))?;
	let mut state = MoonshineCompositor::new(
		&display,
		handle.clone(),
		graphics,
		&config,
		&context,
		outputs,
		scaling_fit,
	)?;
	let display = serve_clients(&handle, display)?;
	state.wayland = Some(display.clone());

	// Sources that only serve a live session. Teardown removes them before
	// it dispatches the loop to terminate XWayland.
	let refresh_rate = Arc::new(AtomicU32::new(context.refresh_rate.max(1)));
	let mut session_sources = vec![
		receive_input(&handle, requests.input)?,
		apply_reconfigurations(&handle, requests.reconfigure, config.vrr_capture, refresh_rate.clone())?,
		follow_phase_lock(&handle, requests.phase_lock, refresh_rate.clone())?,
		separate_cursor(&handle, requests.separate_cursor)?,
		serve_clipboard(&handle, requests.clipboard)?,
		start_refresh_timer(&handle, &mut state, refresh_rate, config.bench_pointer)?,
	];
	if let Some(demand) = capture_demand {
		session_sources.push(complete_captures_on_demand(&handle, demand)?);
	}
	drop(handle);

	tracing::info!(
		"Compositor started: {}x{} @ {}Hz, output scale {}",
		context.width,
		context.height,
		context.refresh_rate,
		context.output_scale
	);
	if let Err(error) = state.start_xwayland() {
		tear_down(event_loop, state, display, session_sources);
		return Err(error);
	}

	tracing::debug!(
		shutdown_triggered = stop.is_shutdown_triggered(),
		"Entering compositor event loop"
	);
	while !stop.is_shutdown_triggered() {
		// Without a timeout, dispatch blocks until the next source fires (frame
		// timer, input channel, or Wayland client event). A hard timeout like
		// 16ms would compete with the frame timer cadence.
		event_loop
			.dispatch(None, &mut state)
			.map_err(|e| format!("Event loop dispatch error: {e}"))?;
		state.report_cursor();
		if state.x11.connection_lost() {
			tracing::error!(
				"The session's X server ended, or a program closed Pyroshine's connection to it; stopping the session"
			);
			let _ = stop.trigger_shutdown(SessionShutdownReason::CompositorStopped);
		}
		if state.capture_failed {
			let _ = stop.trigger_shutdown(SessionShutdownReason::CompositorStopped);
		}
	}
	tear_down(event_loop, state, display, session_sources);
	tracing::info!("Compositor stopped.");
	Ok(())
}

/// Dispatch client messages (including XWayland's protocol handshake) whenever
/// data arrives on the Wayland socket, not only after the frame timer fires.
///
/// The returned dispatcher keeps the Display reachable outside the loop:
/// teardown must run client cleanup after killing XWayland.
fn serve_clients(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	display: Display<MoonshineCompositor>,
) -> Result<WaylandDispatcher, String> {
	let dispatcher = Dispatcher::new(
		Generic::new(display, Interest::READ, Mode::Level),
		|_, display, state: &mut MoonshineCompositor| {
			// Not again from within (`MoonshineCompositor::read_xwayland`).
			let display_of_state = state.wayland.take();
			// SAFETY: the Display is dropped only after the loop stops.
			dispatch_wayland_clients(unsafe { display.get_mut() }, state);
			state.wayland = display_of_state;
			Ok(PostAction::Continue)
		},
	);
	handle
		.register_dispatcher(dispatcher.clone())
		.map_err(|e| format!("Failed to insert Wayland display source: {e}"))?;
	Ok(dispatcher)
}

/// Input from the control stream and the session's uinput proxy.
fn receive_input(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	input_rx: Channel<CaptureInputEvent>,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(input_rx, |event, _, state: &mut MoonshineCompositor| {
			if let channel::Event::Msg(input_event) = event {
				process_input(input_event, state);
				// Flush queued Wayland events (pointer enter/motion/button, keyboard
				// key, etc.) to the client immediately. Without this the events sit
				// in the outgoing buffer until the next Display dispatch cycle.
				let _ = state.display_handle.flush_clients();
			}
		})
		.map_err(|e| format!("Failed to insert input channel: {e}"))
}

/// Display phase lock reports from the control stream steer the refresh timer.
fn follow_phase_lock(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	updates: Channel<PhaseLockUpdate>,
	refresh_rate: Arc<AtomicU32>,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(updates, move |event, _, state: &mut MoonshineCompositor| {
			if let channel::Event::Msg(update) = event {
				state.follow_phase_lock(update, nominal_interval(&refresh_rate), Instant::now());
			}
		})
		.map_err(|e| format!("Failed to insert phase lock channel: {e}"))
}

/// A client starts or stops drawing the pointer itself.
fn separate_cursor(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	requests: Channel<Option<crate::session::capture::cursor::SeparationId>>,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(requests, |event, _, state: &mut MoonshineCompositor| {
			if let channel::Event::Msg(separate) = event {
				state.separate_cursor(separate);
			}
		})
		.map_err(|e| format!("Failed to insert cursor channel: {e}"))
}

/// The client copied something, or takes what an application copied.
fn serve_clipboard(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	requests: Channel<crate::session::capture::clipboard::ClipboardRequest>,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(requests, |event, _, state: &mut MoonshineCompositor| {
			if let channel::Event::Msg(request) = event {
				state.serve_clipboard(request);
			}
		})
		.map_err(|e| format!("Failed to insert clipboard channel: {e}"))
}

/// The refresh timer's own interval at the negotiated rate.
fn nominal_interval(refresh_rate: &AtomicU32) -> Duration {
	Duration::from_nanos(1_000_000_000 / u64::from(refresh_rate.load(Ordering::Acquire).max(1)))
}

/// Apply the output mode of each new client epoch.
fn apply_reconfigurations(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	requests: Channel<CompositorReconfigure>,
	vrr_capture: VrrCapture,
	current_refresh_rate: Arc<AtomicU32>,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(requests, move |event, _, state: &mut MoonshineCompositor| {
			let channel::Event::Msg(request) = event else {
				return;
			};
			let (mode, applied) = match request {
				CompositorReconfigure::Mode { mode, applied } => (mode, applied),
				CompositorReconfigure::Scale { peer, percent, applied } => {
					if !applied.is_closed() {
						let result = peer
							.apply(percent.is_some(), || state.remote_display_scale(percent))
							.and_then(|result| result);
						let _ = applied.send(result);
					}
					return;
				},
				CompositorReconfigure::ResetScale(applied) => {
					state.reset_remote_display_scale();
					let _ = applied.send(());
					return;
				},
			};
			let OutputMode {
				width,
				height,
				refresh_rate,
				hdr,
				output_luminance,
				auto_hdr_output,
				capture_pacing,
			} = mode;
			// A pacing-only change (another client, or VRR toggled) keeps
			// the output, its damage tracking and the clients' wl_output.
			let result = if state.output_mode_matches(width, height, refresh_rate, hdr) {
				Ok(())
			} else {
				state.reconfigure_output(width, height, refresh_rate, hdr)
			};
			if result.is_ok() {
				if state.auto_hdr.configure(auto_hdr_output) {
					state.redraw_output();
				}
				if let Some(cm) = &mut state.color_management {
					cm.reconfigure(state.hdr, output_luminance);
				}
				current_refresh_rate.store(refresh_rate.max(1), Ordering::Release);
				state.set_capture_pacing(match vrr_capture {
					VrrCapture::Auto => capture_pacing,
					VrrCapture::Off => CapturePacing::Fixed,
				});
			}
			let effective_hdr = result.map(|()| state.hdr);
			let _ = applied.send(effective_hdr);
		})
		.map_err(|e| format!("Failed to insert compositor reconfiguration channel: {e}"))
}

/// The refresh timer is the only capture clock: each deadline offers one
/// capture, taken before that slot's frame callbacks (see
/// [`capture::CaptureSchedule`]). Consumer demand only completes a slot the
/// tick deferred, so neither demand nor reconnects can start another phase.
fn start_refresh_timer(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	state: &mut MoonshineCompositor,
	refresh_rate: Arc<AtomicU32>,
	bench_pointer: Option<BenchPointer>,
) -> Result<RegistrationToken, String> {
	state.pacing.next_refresh_at = Instant::now() + nominal_interval(&refresh_rate);
	let mut ticks = 0u32;
	// Absolute deadlines, so that render time inside the callback doesn't drift
	// the cadence. `ToDuration` would add the interval *after* the callback
	// returns, producing ~58 Hz instead of 60 Hz.
	handle
		.insert_source(
			Timer::from_deadline(state.pacing.next_refresh_at),
			move |deadline, _metadata, state: &mut MoonshineCompositor| {
				// Type a bounded batch of any clipboard text queued since the last tick.
				drain_pending_text(state);
				if let Some(pointer) = bench_pointer {
					move_bench_pointer(state, pointer, ticks);
					ticks = ticks.wrapping_add(1);
				}
				if state.pacing.mode == CapturePacing::Vrr {
					// Presentation-driven capture: commits open flips; this timer
					// only services an output that stayed idle for an interval.
					return TimeoutAction::ToInstant(state.vrr_heartbeat(Instant::now()));
				}
				state.refresh_tick(deadline);
				// Schedule the next frame relative to the ideal wall-clock
				// target, not relative to "now". This absorbs render-time
				// jitter and keeps a steady cadence. Display phase lock
				// stretches or shortens the interval to follow the client.
				let now = Instant::now();
				let interval = state.phase_locked_interval(nominal_interval(&refresh_rate), now);
				state.pacing.next_refresh_at =
					capture::next_refresh_deadline(state.pacing.next_refresh_at, now, interval);
				TimeoutAction::ToInstant(state.pacing.next_refresh_at)
			},
		)
		.map_err(|e| format!("Failed to insert frame timer: {e}"))
}

fn move_bench_pointer(state: &mut MoonshineCompositor, pointer: BenchPointer, tick: u32) {
	if pointer == BenchPointer::Static && tick != 0 {
		return;
	}
	let angle = f64::from(tick) * 0.05;
	process_input(
		CaptureInputEvent::MouseMoveAbsolute {
			x: (16384.0 + 8000.0 * angle.cos()) as i16,
			y: (16384.0 + 8000.0 * angle.sin()) as i16,
			screen_width: i16::MAX,
			screen_height: i16::MAX,
		},
		state,
	);
}

/// Coalesced consumer demand. Without a deferred slot this is a no-op; the next
/// refresh tick samples admission itself.
fn complete_captures_on_demand(
	handle: &LoopHandle<'static, MoonshineCompositor>,
	demand: PingSource,
) -> Result<RegistrationToken, String> {
	handle
		.insert_source(demand, |_, _, state: &mut MoonshineCompositor| {
			state.complete_deferred_capture();
		})
		.map_err(|e| format!("Failed to register capture demand wakeup: {e}"))
}

/// Stop rendering and input, end XWayland and release everything the loop owns.
///
/// The manager stopped the application before it stopped the compositor.
/// XWayland is terminated explicitly: neither Smithay's drop behavior nor
/// `-terminate` ends the process while the loop still holds its connections.
fn tear_down(
	mut event_loop: EventLoop<'static, MoonshineCompositor>,
	mut state: MoonshineCompositor,
	display: WaylandDispatcher,
	session_sources: Vec<RegistrationToken>,
) {
	// Teardown dispatches XWayland itself, and drops the display at a known point.
	state.wayland = None;
	state.shutdown_session_processes();
	for token in session_sources {
		event_loop.handle().remove(token);
	}
	let xwayland = state.terminate_xwayland(
		|state, client| {
			let mut source = display.as_source_mut();
			// SAFETY: the Display stays owned by the dispatcher; no dispatch
			// of the loop is running.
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
		if let Some(process) = state.x11.process.as_ref() {
			while !matches!(process.wait_exit(Duration::from_secs(5)), Ok(true)) {
				tracing::error!(pid = process.pid(), "Session XWayland is still alive");
			}
		}
	}

	// Drop everything the loop owns now rather than at an unspecified point,
	// and detect any remaining reference cycle that would keep the Display,
	// its client sockets or GPU resources alive past session completion.
	let loop_handle = event_loop.handle().downgrade();
	drop(state);
	drop(display);
	drop(event_loop);
	if !loop_handle.expired() {
		tracing::error!("Compositor event loop leaked after teardown; session resources may outlive the session");
	}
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
