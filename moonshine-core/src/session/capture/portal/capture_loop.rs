//! The capture thread: its event loop and what it keeps alive.

use super::dbus::{PortalError, PortalSession};
use super::desktop::DesktopSession;
use super::input::{DesktopInput, OutputGeometry};
use super::stream::{CaptureStream, StreamFormat};
use crate::session::capture::admission::CaptureSender;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::{CaptureBackend, CaptureCapabilities};
use crate::session::failure::{SessionFailure, StopCause, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;
use async_shutdown::ShutdownManager;
use calloop::{EventLoop, Interest, Mode, PostAction};
use pipewire as pw;
use smithay::backend::allocator::Fourcc;
use std::os::fd::OwnedFd;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::config::{CapturedOutput, Consent, DesktopReady, PortalCaptureConfig};
use super::failure::{capture_failure, insert_error, portal_failure};
use super::setup::{CONSENT_TIMEOUT, PortalSetup, capture_render_node, setup};
use super::watcher::{WatchEvent, spawn_watcher};
use super::{Live, ModeChange, input, pacer, readiness, stream, sync};

/// How long the compositor may take to negotiate the stream format.
const FORMAT_TIMEOUT: Duration = Duration::from_secs(5);

/// Loop state of the capture thread.
pub(super) struct State {
	mainloop: pw::main_loop::MainLoopRc,
	stream: CaptureStream,
	input: DesktopInput,
	input_readiness: input::Readiness,
	live: Arc<Live>,
	format: StreamFormat,
	/// Why the capture ended; the loop exits once set.
	ended: Option<SessionFailure>,
	locked: bool,
	stats_at: Instant,
	stats_sent: u64,
	core: pw::core::CoreRc,
	core_error: std::rc::Rc<std::cell::RefCell<Option<String>>>,
	offered: Vec<stream::OfferedFormat>,
	guard: crate::desktop::Client,
	target: crate::desktop::Target,
	retired: Vec<(CaptureStream, String)>,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl State {
	/// Run the PipeWire loop without blocking and check the stream.
	fn pump(&mut self) {
		self.mainloop.loop_().iterate(pw::loop_::Timeout::None);
		self.stream.service();
		self.check_stream();
		for (stream, _) in &self.retired {
			stream.service();
		}
		let mut index = 0;
		while index < self.retired.len() {
			if self.retired[index].0.drained() {
				let (_, id) = self.retired.remove(index);
				if let Err(error) = self.guard.retire(&id) {
					self.ended = Some(capture_failure("desktop_retire_failed", error));
				}
			} else {
				index += 1;
			}
		}
	}

	fn check_input(&mut self) {
		let ready = self.input.ready();
		self.input.set_suspended(!ready);
		if self.input_readiness.expired(ready, Instant::now()) {
			self.ended.get_or_insert_with(|| {
				capture_failure(
					"desktop_input_lost",
					"Remote input devices did not become ready for the virtual output within 3 seconds",
				)
			});
		}
	}

	fn check_stream(&mut self) {
		if let Some(error) = self.core_error.borrow().clone() {
			self.ended = Some(capture_failure("desktop_capture_lost", error));
			return;
		}
		let (format, failure) = self
			.stream
			.with_status(|status| (status.format, status.failure.clone()));
		if let Some(failure) = failure {
			self.ended.get_or_insert_with(|| {
				capture_failure("desktop_capture_lost", format!("The desktop capture ended: {failure}."))
			});
			return;
		}
		if let Some(format) = format
			&& format != self.format
		{
			self.ended = Some(capture_failure(
				"desktop_capture_changed",
				"The compositor changed the managed capture format unexpectedly; restoring displays",
			));
		}
	}

	fn reconfigure(&mut self, mode: crate::desktop::Mode) -> Result<bool, String> {
		if self.stop.is_shutdown_triggered() {
			return Err("Session is stopping".into());
		}
		let target = self.guard.replacement(mode)?;
		let (replacement, _) = open_stream(
			&self.core,
			&target,
			self.offered.clone(),
			self.stream.replacement_sender(),
			StreamOptions {
				mainloop: self.mainloop.clone(),
				readiness: self.stream.readiness(),
				sync_device: self.stream.sync_device(),
				diagnostics: self
					.live
					.diagnostics
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.as_ref()
					.is_some_and(|d| d.timings_enabled),
			},
			self.stop.clone(),
		)?;
		self.stream.set_active(false);
		let deadline = Instant::now() + FORMAT_TIMEOUT;
		while !self.stream.drained() || self.retired.iter().any(|(s, _)| !s.drained()) {
			self.mainloop.loop_().iterate(pw::loop_::Timeout::None);
			self.stream.service();
			for (stream, _) in &self.retired {
				stream.service();
			}
			if self.stop.is_shutdown_triggered() || Instant::now() >= deadline {
				return Err("Old desktop capture buffers did not drain before replacement".into());
			}
			std::thread::sleep(Duration::from_millis(2));
		}
		// KWin closes old producer nodes during commit. Disconnect the drained
		// consumer first, and flush that destruction before the native owner is
		// retired, so late node/port updates cannot address a removed resource.
		self.stream.disconnect_drained()?;
		pipewire_roundtrip(&self.mainloop, &self.core, &self.stop)?;
		let target = self.guard.commit(&target.id)?;
		self.input.set_output(geometry(&target));
		wait_input(&self.mainloop, &mut self.input, self.stop.clone())?;
		let format = replacement
			.with_status(|s| s.format)
			.ok_or("Replacement stream has no format")?;
		replacement.observe_output(target.observed_mode);
		let previous = std::mem::replace(&mut self.stream, replacement);
		self.retired.push((previous, self.target.id.clone()));
		self.target = target;
		self.format = format;
		self.stats_sent = 0;
		self.stats_at = Instant::now();
		*self.live.size.lock().unwrap_or_else(|e| e.into_inner()) = (mode.width, mode.height);
		*self.live.mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
		self.live.view.set(mode.width, mode.height, true);
		self.stream.set_active(true);
		Ok(false)
	}

	fn log_stats(&mut self) {
		let elapsed = self.stats_at.elapsed();
		if elapsed < Duration::from_secs(10) {
			return;
		}
		let (sent, skipped, last, processed, received, held) = self.stream.with_status(|status| {
			(
				status.sent,
				status.skipped,
				status.last_frame,
				status.processed,
				status.received,
				status.held,
			)
		});
		tracing::debug!(
			fps = (sent - self.stats_sent) as f64 / elapsed.as_secs_f64(),
			skipped,
			processed,
			received,
			held,
			idle_ms = last.map(|last| last.elapsed().as_millis() as u64),
			locked = self.locked,
			"Desktop capture statistics"
		);
		self.stats_at = Instant::now();
		self.stats_sent = sent;
	}
}

fn dup(fd: std::os::fd::BorrowedFd<'_>) -> Result<OwnedFd, SessionFailure> {
	fd.try_clone_to_owned()
		.map_err(|e| capture_failure("desktop_capture_failed", format!("Cannot duplicate a descriptor: {e}.")))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
	config: PortalCaptureConfig,
	frame_tx: CaptureSender,
	input_rx: calloop::channel::Channel<CaptureInputEvent>,
	ready_tx: mpsc::SyncSender<DesktopReady>,
	live: Arc<Live>,
	stop: ShutdownManager<SessionShutdownReason>,
	cause: StopCauseSlot,
	mode_rx: calloop::channel::Channel<ModeChange>,
) -> Result<(), SessionFailure> {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(|e| {
			capture_failure(
				"desktop_capture_failed",
				format!("Cannot start the portal client: {e}."),
			)
		})?;
	let desktop_kind = OnceLock::new();
	let setup = runtime.block_on(async {
		stop.wrap_cancel(tokio::time::timeout(CONSENT_TIMEOUT, setup(&config, &desktop_kind)))
			.await
	});
	let PortalSetup {
		desktop,
		session,
		eis,
		consent,
	} = match setup {
		// The session stopped while the portal was asking: nothing was
		// handed over yet; dropping the futures closed the connection.
		Err(_) => return Ok(()),
		Ok(Err(_)) => return Err(portal_failure(&PortalError::TimedOut, desktop_kind.get().copied())),
		Ok(Ok(setup)) => setup?,
	};
	let mode = crate::desktop::Mode {
		width: config.resolution.0,
		height: config.resolution.1,
		refresh_millihertz: config.refresh_rate.saturating_mul(1000),
	};
	let (guard, target) = crate::desktop::Client::prepare(mode, config.desktop.audio, config.client_identity.clone())
		.map_err(|e| capture_failure("desktop_prepare_failed", e))?;
	let result = capture(
		&config,
		frame_tx,
		input_rx,
		ready_tx,
		&live,
		&stop,
		&cause,
		&desktop,
		session.as_ref(),
		eis,
		consent,
		guard.clone(),
		target,
		mode_rx,
	);
	let restored = guard.restore();
	runtime.block_on(async {
		if let Some(session) = session {
			let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
		}
	});
	if let Err(error) = restored {
		return Err(capture_failure("desktop_recovery_required", error));
	}

	result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn capture(
	config: &PortalCaptureConfig,
	mut frame_tx: CaptureSender,
	input_rx: calloop::channel::Channel<CaptureInputEvent>,
	ready_tx: mpsc::SyncSender<DesktopReady>,
	live: &Arc<Live>,
	stop: &ShutdownManager<SessionShutdownReason>,
	cause: &StopCauseSlot,
	desktop: &DesktopSession,
	session: Option<&PortalSession>,
	eis: Option<OwnedFd>,
	consent: Consent,
	guard: crate::desktop::Client,
	target: crate::desktop::Target,
	mode_rx: calloop::channel::Channel<ModeChange>,
) -> Result<(), SessionFailure> {
	// The GPU the frames live on, verified like the isolated backend's.
	let render_node = capture_render_node(config, desktop)?;
	let render_file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.open(&render_node)
		.map_err(|e| {
			capture_failure(
				"desktop_capture_failed",
				format!("Cannot open the desktop's GPU {}: {e}.", render_node.display()),
			)
		})?;
	let capture_context =
		crate::gpu::capture_context(&render_file).map_err(|error| capture_failure("desktop_capture_failed", error))?;
	let importable = crate::gpu::ImportableModifiers::query(&capture_context);
	frame_tx.set_context(capture_context);
	let offered = stream::offered_formats(|fourcc| importable.modifiers(fourcc));
	let demand = frame_tx.take_demand_source();

	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None)
		.map_err(|e| capture_failure("desktop_capture_failed", format!("Cannot start PipeWire: {e}.")))?;
	let context = pw::context::ContextRc::new(&mainloop, None)
		.map_err(|e| capture_failure("desktop_capture_failed", format!("Cannot start PipeWire: {e}.")))?;
	let remote = crate::runtime::desktop_pipewire_remote();
	tracing::debug!(?remote, "Connecting desktop capture to PipeWire");
	let remote = remote.map(|remote| pw::properties::properties! { "remote.name" => remote });
	let core = context.connect_rc(remote).map_err(|e| {
		capture_failure(
			"desktop_capture_failed",
			format!("Cannot connect to the desktop's PipeWire: {e}."),
		)
	})?;
	let core_error: std::rc::Rc<std::cell::RefCell<Option<String>>> = Default::default();
	let core_error_slot = core_error.clone();
	let _core_listener = core
		.add_listener_local()
		.error(move |id, _, result, message| {
			if id == pw::core::PW_ID_CORE {
				core_error_slot
					.borrow_mut()
					.get_or_insert_with(|| format!("PipeWire error {result}: {message}"));
			}
		})
		.register();
	let readiness = readiness::Readiness::new().map_err(|e| capture_failure("desktop_capture_failed", e))?;
	let (stream, format) = open_stream(
		&core,
		&target,
		offered.clone(),
		frame_tx,
		StreamOptions {
			mainloop: mainloop.clone(),
			readiness: readiness.clone(),
			diagnostics: config.diagnostics,
			sync_device: (!config.implicit_sync)
				.then(|| sync::SyncDevice::probe(std::os::fd::AsFd::as_fd(&render_file)))
				.flatten(),
		},
		stop.clone(),
	)
	.map_err(|e| capture_failure("desktop_capture_unsupported", e))?;
	let output_geometry = geometry(&target);

	let mut input = match eis {
		Some(fd) => DesktopInput::eis(fd, output_geometry.clone()).map_err(|e| {
			capture_failure(
				"desktop_capture_failed",
				format!("Cannot use the input connection: {e}."),
			)
		})?,
		None => DesktopInput::none(output_geometry.clone()),
	};
	wait_input_devices(&mainloop, &mut input, stop.clone())
		.map_err(|e| capture_failure("desktop_input_unavailable", e))?;
	if format.color.color_space().is_none_or(|color| color.is_hdr()) {
		return Err(capture_failure(
			"desktop_hdr_unsupported",
			"The prepared virtual output is not SDR",
		));
	}
	let target = guard
		.commit(&target.id)
		.map_err(|e| capture_failure("desktop_commit_failed", e))?;
	input.set_output(geometry(&target));
	*live.size.lock().unwrap_or_else(|e| e.into_inner()) = (format.width, format.height);
	wait_input(&mainloop, &mut input, stop.clone()).map_err(|e| capture_failure("desktop_input_unavailable", e))?;
	input.set_view(live.view.clone());
	let color = format.color.color_space().expect("checked at negotiation");
	let hdr = color.is_hdr();
	if hdr {
		return Err(capture_failure(
			"desktop_hdr_unsupported",
			"Managed Desktop Mode requires an SDR virtual output",
		));
	}
	stream.observe_output(target.observed_mode);
	stream.set_active(true);
	*live.diagnostics.lock().unwrap_or_else(|e| e.into_inner()) = Some(stream.report());
	let fourcc = Fourcc::try_from(format.fourcc).unwrap_or(Fourcc::Xrgb8888);
	let ready = DesktopReady {
		capabilities: CaptureCapabilities {
			backend: CaptureBackend::Desktop,
			render_node: render_node.clone(),
			sdr_format: fourcc,
			hdr_format: hdr.then_some(fourcc),
			presentation_pacing: false,
		},
		desktop: desktop.clone(),
		output: CapturedOutput {
			width: format.width,
			height: format.height,
			refresh_millihertz: format
				.framerate
				.or(format.max_framerate)
				.map(|rate| (u64::from(rate.num) * 1000 / u64::from(rate.denom.max(1))) as u32),
			logical_position: Some((0, 0)),
			logical_size: Some((format.width as i32, format.height as i32)),
		},
		input: input.transport(),
		consent,
		lease: guard.lease.clone(),
	};

	// Watch the portal session and the desktop lock from a helper thread.
	let (watch_tx, watch_rx) = calloop::channel::channel();
	let (watch_done, watch_done_rx) = tokio::sync::oneshot::channel();
	let watcher = spawn_watcher(
		session.map(|s| (s.connection().clone(), s.handle().into())),
		desktop.session_id.clone(),
		watch_tx,
		watch_done_rx,
	)
	.map_err(|e| {
		capture_failure(
			"desktop_capture_failed",
			format!("Cannot start the portal watcher: {e}."),
		)
	})?;

	let result = (|| {
		let mut event_loop: EventLoop<State> = EventLoop::try_new()
			.map_err(|e| capture_failure("desktop_capture_failed", format!("Cannot create the event loop: {e}.")))?;
		let handle = event_loop.handle();
		handle
			.insert_source(
				calloop::generic::Generic::new(dup(readiness.fd())?, Interest::READ, Mode::Level),
				|_, _, state: &mut State| {
					state.stream.service();
					state.check_stream();
					Ok(PostAction::Continue)
				},
			)
			.map_err(insert_error)?;
		if stream.request_driven() {
			handle
				.insert_source(calloop::timer::Timer::immediate(), |_, _, state: &mut State| {
					state.stream.service();
					calloop::timer::TimeoutAction::ToDuration(state.stream.schedule_after())
				})
				.map_err(insert_error)?;
		}
		let pipewire_fd = dup(mainloop.loop_().fd())?;
		handle
			.insert_source(
				calloop::generic::Generic::new(pipewire_fd, Interest::READ, Mode::Level),
				|_, _, state: &mut State| {
					state.pump();
					Ok(PostAction::Continue)
				},
			)
			.map_err(insert_error)?;
		if let Some(fd) = input.eis_fd() {
			let fd = dup(fd)?;
			handle
				.insert_source(
					calloop::generic::Generic::new(fd, Interest::READ, Mode::Level),
					|_, _, state: &mut State| match state.input.dispatch() {
						Ok(()) => {
							state.check_input();
							Ok(PostAction::Continue)
						},
						Err(error) => {
							state.ended = Some(capture_failure("desktop_input_lost", error));
							Ok(PostAction::Remove)
						},
					},
				)
				.map_err(insert_error)?;
		}
		handle
			.insert_source(mode_rx, |event, _, state: &mut State| {
				if let calloop::channel::Event::Msg(change) = event {
					match state.reconfigure(change.mode) {
						Ok(hdr) => {
							let _ = change.done.send(Ok(hdr));
						},
						Err(error) => {
							state.ended = Some(capture_failure("desktop_reconfigure_failed", error));
							let _ = change.done.send(Err(()));
						},
					}
				}
			})
			.map_err(insert_error)?;
		handle
			.insert_source(input_rx, |event, _, state: &mut State| {
				if let calloop::channel::Event::Msg(event) = event {
					state.input.handle(event);
				}
			})
			.map_err(insert_error)?;
		if let Some(demand) = demand {
			handle
				.insert_source(demand, |_, _, state: &mut State| state.stream.service())
				.map_err(insert_error)?;
		}
		handle
			.insert_source(watch_rx, |event, _, state: &mut State| match event {
				calloop::channel::Event::Msg(WatchEvent::Closed) => {
					state.ended.get_or_insert_with(|| {
						SessionFailure::new(
							"desktop_capture_stopped",
							"Screen sharing was stopped on the host desktop.",
						)
					});
				},
				calloop::channel::Event::Msg(WatchEvent::Locked(locked)) => {
					state.locked = locked;
					if locked {
						state.ended = Some(capture_failure(
							"desktop_locked",
							"The host desktop was locked; restoring displays",
						));
					}
				},
				calloop::channel::Event::Closed => {},
			})
			.map_err(insert_error)?;
		handle
			.insert_source(
				calloop::timer::Timer::from_duration(Duration::from_millis(100)),
				|_, _, state: &mut State| {
					// Return consumed buffers even without new demand.
					state.stream.service();
					state.check_stream();
					state.check_input();
					state.log_stats();
					let mut diagnostics = state.live.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
					if diagnostics.is_some() {
						*diagnostics = Some(state.stream.report());
					}
					calloop::timer::TimeoutAction::ToDuration(Duration::from_millis(100))
				},
			)
			.map_err(insert_error)?;

		let mut state = State {
			mainloop: mainloop.clone(),
			stream,
			input,
			input_readiness: input::Readiness::default(),
			live: live.clone(),
			format,
			ended: None,
			locked: false,
			stats_at: Instant::now(),
			stats_sent: 0,
			core: core.clone(),
			core_error: core_error.clone(),
			offered,
			guard: guard.clone(),
			target,
			retired: Vec::new(),
			stop: stop.clone(),
		};
		tracing::info!(
			desktop = desktop.kind.as_str(),
			width = format.width,
			height = format.height,
			render_node = %render_node.display(),
			input = state.input.transport().as_str(),
			hdr,
			"Desktop capture ready"
		);
		if ready_tx.send(ready).is_err() {
			return Ok(());
		}
		while !stop.is_shutdown_triggered() && state.ended.is_none() {
			if let Err(error) = event_loop.dispatch(Some(Duration::from_millis(100)), &mut state) {
				state.ended = Some(capture_failure(
					"desktop_capture_failed",
					format!("Event loop failed: {error}."),
				));
			}
		}
		// Release everything held before the devices and the stream go away.
		state.input.shutdown();
		state.stream.set_active(false);
		// Do not return a producer buffer while an encoder can still read it.
		while !state.stream.drained() || state.retired.iter().any(|(s, _)| !s.drained()) {
			state.pump();
			std::thread::sleep(Duration::from_millis(2));
		}
		state.pump();
		{
			let mut diagnostics = state.live.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
			if diagnostics.is_some() {
				*diagnostics = Some(state.stream.report());
			}
		}
		match state.ended.take() {
			Some(ended) if !stop.is_shutdown_triggered() => {
				// Recorded before this thread's exit stops the session.
				cause.record(StopCause {
					detail: ended.message.clone(),
					hint: ended.hint.clone(),
					unexpected: ended.code != "desktop_capture_stopped",
					reported: false,
				});
				Err(ended)
			},
			_ => Ok(()),
		}
	})();
	let _ = watch_done.send(());
	let _ = watcher.join();
	result
}

pub(super) fn geometry(target: &crate::desktop::Target) -> OutputGeometry {
	OutputGeometry {
		width: target.mode.width,
		height: target.mode.height,
		logical_position: Some((0, 0)),
		logical_size: Some((target.mode.width as i32, target.mode.height as i32)),
		mapping_id: None,
		follow_scale: true,
	}
}

pub(super) struct StreamOptions {
	mainloop: pw::main_loop::MainLoopRc,
	readiness: std::rc::Rc<readiness::Readiness>,
	sync_device: Option<std::rc::Rc<sync::SyncDevice>>,
	diagnostics: bool,
}

fn pipewire_roundtrip(
	mainloop: &pw::main_loop::MainLoopRc,
	core: &pw::core::CoreRc,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	let done = std::rc::Rc::new(std::cell::Cell::new(false));
	let sequence = core.sync(0).map_err(|e| e.to_string())?;
	let received = done.clone();
	let _listener = core
		.add_listener_local()
		.done(move |id, seq| {
			if id == pw::core::PW_ID_CORE && seq == sequence {
				received.set(true);
			}
		})
		.register();
	let deadline = Instant::now() + FORMAT_TIMEOUT;
	while !done.get() {
		if stop.is_shutdown_triggered() || Instant::now() >= deadline {
			return Err("PipeWire did not acknowledge capture disconnection before replacement".into());
		}
		mainloop
			.loop_()
			.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
	}
	Ok(())
}

/// Resolve the node ID in this connection's registry. `target.object` takes
/// object.serial (or node.name), not the registry's numeric global ID.
/// Do not start a stream that the session manager might link to another node.
fn resolve_capture_target(
	core: &pw::core::CoreRc,
	mainloop: &pw::main_loop::MainLoopRc,
	target: &crate::desktop::Target,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<crate::desktop::Target, String> {
	use std::{cell::RefCell, rc::Rc};
	let registry = core.get_registry_rc().map_err(|e| e.to_string())?;
	let found = Rc::new(RefCell::new(None));
	let id = target.node_id;
	let _listener = registry
		.add_listener_local()
		.global({
			let found = found.clone();
			move |global| {
				if global.id == id && global.type_ == pw::types::ObjectType::Node {
					let serial = global
						.props
						.and_then(|props| props.get("object.serial"))
						.and_then(|value| value.parse::<u64>().ok());
					let name = global.props.and_then(|props| props.get("node.name")).map(str::to_owned);
					*found.borrow_mut() = Some((serial, name));
				}
			}
		})
		.global_remove({
			let found = found.clone();
			move |removed| {
				if removed == id {
					*found.borrow_mut() = None;
				}
			}
		})
		.register();
	let deadline = Instant::now() + FORMAT_TIMEOUT;
	loop {
		if stop.is_shutdown_triggered() {
			return Err("Desktop setup was cancelled".into());
		}
		if let Some((Some(serial), name)) = found.borrow().as_ref() {
			if target.serial.is_some_and(|expected| expected != *serial) {
				return Err(format!("PipeWire node {id} changed identity before capture"));
			}
			let mut resolved = target.clone();
			resolved.serial = Some(*serial);
			tracing::debug!(node_id = id, object_serial = *serial, node_name = ?name, "Resolved desktop PipeWire capture target");
			return Ok(resolved);
		}
		if Instant::now() >= deadline {
			return Err(format!(
				"PipeWire node {id} with an object.serial is not visible on the desktop capture connection"
			));
		}
		mainloop
			.loop_()
			.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(10)));
	}
}

fn open_stream(
	core: &pw::core::CoreRc,
	target: &crate::desktop::Target,
	offered: Vec<stream::OfferedFormat>,
	sender: CaptureSender,
	options: StreamOptions,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<(CaptureStream, StreamFormat), String> {
	let resolved = resolve_capture_target(core, &options.mainloop, target, &stop)?;
	let target = &resolved;
	let request_driven = pacer::probe(core, &options.mainloop, target.node_id, &stop);
	let candidate = CaptureStream::connect(
		core,
		target,
		offered.clone(),
		sender,
		options.readiness.clone(),
		options.diagnostics,
		options.sync_device.clone(),
		request_driven,
	)?;
	match wait_format(&options.mainloop, &candidate, target, stop.clone()) {
		Ok(format) => Ok((candidate, format)),
		Err(error) if options.sync_device.is_some() && !stop.is_shutdown_triggered() => {
			tracing::warn!(%error, "Reopening capture with implicit synchronization before desktop commit");
			let sender = candidate.replacement_sender();
			drop(candidate);
			let resolved = resolve_capture_target(core, &options.mainloop, target, &stop)?;
			let stream = CaptureStream::connect(
				core,
				&resolved,
				offered,
				sender,
				options.readiness,
				options.diagnostics,
				None,
				request_driven,
			)?;
			let format = wait_format(&options.mainloop, &stream, target, stop)?;
			Ok((stream, format))
		},
		Err(error) => Err(error),
	}
}

pub(crate) fn wait_format(
	mainloop: &pw::main_loop::MainLoopRc,
	stream: &CaptureStream,
	target: &crate::desktop::Target,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<StreamFormat, String> {
	let deadline = Instant::now() + FORMAT_TIMEOUT;
	loop {
		if stop.is_shutdown_triggered() {
			return Err("Desktop setup was cancelled".into());
		}
		mainloop
			.loop_()
			.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(10)));
		stream.service();
		let (format, failure) = stream.with_status(|s| (s.format, s.failure.clone()));
		if let Some(error) = failure {
			return Err(error);
		}
		if let Some(format) = format {
			let rate = format
				.framerate
				.or(format.max_framerate)
				.map(|r| u64::from(r.num) * 1000 / u64::from(r.denom.max(1)))
				.unwrap_or(0);
			if (format.width, format.height) != (target.mode.width, target.mode.height)
				|| rate.abs_diff(u64::from(target.mode.refresh_millihertz)) > 100
			{
				// Native output acknowledgement and PipeWire renegotiation are
				// asynchronous. In particular, KWin first reports its initial
				// 60 Hz format even after the requested mode has been applied.
				// Keep dispatching until the matching format or the deadline.
				if Instant::now() >= deadline {
					return Err(format!(
						"The desktop negotiated {}x{} at {} mHz instead of {}x{} at {} mHz",
						format.width,
						format.height,
						rate,
						target.mode.width,
						target.mode.height,
						target.mode.refresh_millihertz
					));
				}
				continue;
			}
			if format.color.color_space().is_none_or(|color| color.is_hdr()) {
				return Err("Managed Desktop Mode requires an SDR virtual output".into());
			}
			if stream.validate_frame()? {
				return Ok(format);
			}
		}
		if Instant::now() >= deadline {
			return Err("The desktop did not produce an importable frame within 5 seconds".into());
		}
	}
}

fn wait_input(
	mainloop: &pw::main_loop::MainLoopRc,
	input: &mut DesktopInput,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	let deadline = Instant::now() + Duration::from_secs(3);
	loop {
		mainloop.loop_().iterate(pw::loop_::Timeout::None);
		input.dispatch()?;
		if input.ready() {
			return Ok(());
		}
		if stop.is_shutdown_triggered() || Instant::now() >= deadline {
			return Err("Remote input devices did not become ready for the virtual output".into());
		}
		std::thread::sleep(Duration::from_millis(5));
	}
}

fn wait_input_devices(
	mainloop: &pw::main_loop::MainLoopRc,
	input: &mut DesktopInput,
	stop: ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	let deadline = Instant::now() + Duration::from_secs(3);
	loop {
		mainloop.loop_().iterate(pw::loop_::Timeout::None);
		input.dispatch()?;
		if input.authorized_devices() {
			return Ok(());
		}
		if stop.is_shutdown_triggered() || Instant::now() >= deadline {
			return Err(
				"Authorized keyboard and pointer devices are unavailable; physical displays remain enabled".into(),
			);
		}
		std::thread::sleep(Duration::from_millis(5));
	}
}
