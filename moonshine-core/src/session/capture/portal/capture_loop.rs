//! The capture thread: what it keeps alive and its event loop.

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use calloop::generic::Generic;
use calloop::ping::PingSource;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, PostAction, channel};
use pipewire as pw;
use smithay::backend::allocator::Fourcc;

use super::config::{CapturedOutput, Consent, DesktopReady, DesktopVideoCapabilities, PortalCaptureConfig};
use super::connection::Connection;
use super::dbus::{PortalError, PortalSession};
use super::desktop::DesktopSession;
use super::failure::{capture_failure, failed, insert_error, portal_failure};
use super::input::{DesktopInput, OutputGeometry};
use super::negotiate::open_stream;
use super::setup::{CONSENT_TIMEOUT, PortalSetup, capture_render_node, setup};
use super::stream::{CaptureStream, OfferedFormat, StreamFormat, StreamOptions};
use super::watcher::{WatchEvent, spawn_watcher};
use super::{Live, ModeChange, Takeover, device, input, readiness, stream, sync};
use crate::desktop::{Client, Mode, Target};
use crate::session::capture::admission::CaptureSender;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::{CaptureBackend, CaptureCapabilities};
use crate::session::failure::{SessionFailure, StopCause, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;

/// How long the compositor may take to negotiate the stream format.
pub(super) const FORMAT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the desktop may take to offer the input devices.
const INPUT_TIMEOUT: Duration = Duration::from_secs(3);
/// How often buffers are returned and the capture is checked without events.
const HOUSEKEEPING: Duration = Duration::from_millis(100);

/// What the session and the capture thread exchange.
pub(super) struct CaptureIo {
	pub frames: CaptureSender,
	pub input: channel::Channel<CaptureInputEvent>,
	pub modes: channel::Channel<ModeChange>,
	pub live: Arc<Live>,
	pub stop: ShutdownManager<SessionShutdownReason>,
	/// Receives why the capture ended, if it ends the session.
	pub cause: StopCauseSlot,
}

/// Capture the desktop until the session stops. The desktop is restored before
/// this returns.
pub(super) fn run(
	config: PortalCaptureConfig,
	mut io: CaptureIo,
	ready_tx: mpsc::SyncSender<DesktopReady>,
) -> Result<(), SessionFailure> {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(failed("Cannot start the portal client"))?;
	let desktop_kind = OnceLock::new();
	let setup = runtime.block_on(async {
		io.stop
			.wrap_cancel(tokio::time::timeout(CONSENT_TIMEOUT, setup(&config, &desktop_kind)))
			.await
	});
	let PortalSetup {
		desktop,
		session,
		consent,
	} = match setup {
		// The session stopped while the portal was asking: nothing was
		// handed over yet; dropping the futures closed the connection.
		Err(_) => return Ok(()),
		Ok(Err(_)) => return Err(portal_failure(&PortalError::TimedOut, desktop_kind.get().copied())),
		Ok(Ok(setup)) => setup?,
	};
	let result = (|| {
		let gpu = CaptureGpu::open(&config, &desktop, &mut io.frames)?;
		if io.stop.is_shutdown_triggered() {
			return Ok(());
		}
		let mode = Mode {
			width: config.resolution.0,
			height: config.resolution.1,
			refresh_millihertz: config.refresh_rate.saturating_mul(1000),
		};
		let (guard, target) = Client::prepare(mode, config.desktop.audio, config.client_identity.clone())
			.map_err(|e| capture_failure("desktop_prepare_failed", e))?;
		let result = Capture {
			config: &config,
			desktop: &desktop,
			session: session.as_ref(),
			consent,
			guard: guard.clone(),
			runtime: &runtime,
		}
		.run(io, target, gpu, &ready_tx);
		if let Err(error) = guard.restore() {
			// A logout can stop the guard after it has already finished recovery.
			if crate::desktop::cleanup_complete().is_err() {
				return Err(capture_failure("desktop_recovery_required", error));
			}
			tracing::info!(%error, "Desktop recovery already complete despite failed guard restore reply");
		}
		result
	})();
	runtime.block_on(async {
		if let Some(session) = session {
			let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
		}
	});
	result
}

/// A desktop the guard took over, before its capture runs.
struct Capture<'a> {
	config: &'a PortalCaptureConfig,
	desktop: &'a DesktopSession,
	session: Option<&'a PortalSession>,
	runtime: &'a tokio::runtime::Runtime,
	consent: Consent,
	guard: Client,
}

impl Capture<'_> {
	fn run(
		self,
		io: CaptureIo,
		target: Target,
		gpu: CaptureGpu,
		ready_tx: &mpsc::SyncSender<DesktopReady>,
	) -> Result<(), SessionFailure> {
		let CaptureIo {
			mut frames,
			input: input_rx,
			modes,
			live,
			stop,
			cause,
		} = io;
		// Recheck feedback after Prepare, before linking the PipeWire stream.
		let current = capture_render_node(self.config, self.desktop)?;
		let number = device::device_number(&gpu.render_node);
		if number.is_none() || number != device::device_number(&current) {
			return Err(capture_failure(
				"desktop_gpu_mismatch",
				"The desktop GPU changed during preparation",
			));
		}
		let demand = frames.take_demand_source();
		let connection = Connection::open().map_err(|e| capture_failure("desktop_capture_failed", e))?;
		let readiness = readiness::Readiness::new().map_err(|e| capture_failure("desktop_capture_failed", e))?;
		let options = StreamOptions {
			readiness,
			diagnostics: self.config.diagnostics,
			sync_device: (!self.config.implicit_sync)
				.then(|| sync::SyncDevice::probe(gpu.device.as_fd()))
				.flatten(),
			request_driven: false,
		};
		let (stream, format) = open_stream(&connection, &target, &gpu.offered, frames, options, &stop)
			.map_err(|e| capture_failure("desktop_capture_unsupported", e))?;

		// Once the stream is ready, connect and dispatch EIS without leaving its handshake idle.
		let eis = if let Some(session) = self.session {
			let connected = self.runtime.block_on(async {
				stop.wrap_cancel(tokio::time::timeout(Duration::from_secs(2), session.connect_to_eis()))
					.await
			});
			match connected {
				Err(_) => return Ok(()),
				Ok(Err(_)) => {
					return Err(capture_failure(
						"desktop_input_unavailable",
						"Connecting to EIS timed out",
					));
				},
				Ok(Ok(result)) => Some(result.map_err(|e| portal_failure(&e, Some(self.desktop.kind)))?),
			}
		} else {
			None
		};
		let mut input = match eis {
			Some(fd) => DesktopInput::eis(fd, geometry(&target)).map_err(failed("Cannot use the input connection"))?,
			None => DesktopInput::none(geometry(&target)),
		};
		wait_input_devices(&connection, &mut input, &stop)
			.map_err(|e| capture_failure("desktop_input_unavailable", e))?;
		if format.color.color_space().is_none_or(|color| color.is_hdr()) {
			return Err(capture_failure(
				"desktop_hdr_unsupported",
				"The prepared virtual output is not SDR",
			));
		}
		let takeover = Takeover {
			mode: target.mode,
			committed: !self.config.defer_takeover,
		};
		let target = if takeover.committed {
			let target = self
				.guard
				.commit(&target.id)
				.map_err(|e| capture_failure("desktop_commit_failed", e))?;
			input.set_output(geometry(&target));
			wait_input(&connection, &mut input, &stop).map_err(|e| capture_failure("desktop_input_unavailable", e))?;
			target
		} else {
			target
		};
		*live.takeover.lock().unwrap_or_else(|e| e.into_inner()) = takeover;
		*live.size.lock().unwrap_or_else(|e| e.into_inner()) = (format.width, format.height);
		input.set_view(live.view.clone());
		input.set_suspended(!takeover.committed);
		stream.observe_output(target.observed_mode);
		stream.set_active(takeover.committed);
		*live.diagnostics.lock().unwrap_or_else(|e| e.into_inner()) = Some(stream.report());

		let ready = self.ready(gpu.render_node, gpu.video, &format, &input);
		// Watch the portal session and the desktop lock from a helper thread.
		let (watch_tx, watcher_rx) = channel::channel();
		let (watch_done, watch_done_rx) = tokio::sync::oneshot::channel();
		let watcher = spawn_watcher(
			self.session.map(|s| (s.connection().clone(), s.handle().into())),
			self.desktop.session_id.clone(),
			watch_tx,
			watch_done_rx,
		)
		.map_err(failed("Cannot start the portal watcher"))?;
		let result = CaptureLoop {
			stream,
			input,
			input_readiness: input::Readiness::default(),
			takeover,
			live,
			format,
			ended: None,
			locked: false,
			stats_at: Instant::now(),
			stats_sent: 0,
			offered: gpu.offered,
			guard: self.guard,
			target,
			retired: Vec::new(),
			connection,
			stop,
			cause,
		}
		.run(
			Sources {
				modes,
				input: input_rx,
				demand,
				watcher: watcher_rx,
			},
			ready,
			ready_tx,
		);
		let _ = watch_done.send(());
		let _ = watcher.join();
		result
	}

	/// What the session learns about the running capture. The managed output is always SDR.
	fn ready(
		&self,
		render_node: PathBuf,
		video: Option<DesktopVideoCapabilities>,
		format: &StreamFormat,
		input: &DesktopInput,
	) -> DesktopReady {
		DesktopReady {
			video,
			capabilities: CaptureCapabilities {
				backend: CaptureBackend::Desktop,
				render_node,
				sdr_format: Fourcc::try_from(format.fourcc).unwrap_or(Fourcc::Xrgb8888),
				hdr_format: None,
				presentation_pacing: false,
			},
			desktop: self.desktop.clone(),
			output: CapturedOutput {
				width: format.width,
				height: format.height,
				refresh_millihertz: format
					.framerate
					.or(format.max_framerate)
					.map(|rate| (u64::from(rate.num) * 1000 / u64::from(rate.denom.max(1))) as u32),
				logical_position: (!self.config.defer_takeover).then_some((0, 0)),
				logical_size: (!self.config.defer_takeover).then_some((format.width as i32, format.height as i32)),
			},
			input: input.transport(),
			consent: self.consent,
			lease: self.guard.lease.clone(),
		}
	}
}

/// The GPU the frames live on, verified like the isolated backend's.
struct CaptureGpu {
	render_node: PathBuf,
	device: File,
	video: Option<DesktopVideoCapabilities>,
	/// What it can import.
	offered: Vec<OfferedFormat>,
}

impl CaptureGpu {
	/// Open the desktop's GPU, and make `frames` use it.
	fn open(
		config: &PortalCaptureConfig,
		desktop: &DesktopSession,
		frames: &mut CaptureSender,
	) -> Result<Self, SessionFailure> {
		let render_node = capture_render_node(config, desktop)?;
		let device = File::options().read(true).write(true).open(&render_node).map_err(|e| {
			capture_failure(
				"desktop_capture_failed",
				format!("Cannot open the desktop's GPU {}: {e}.", render_node.display()),
			)
		})?;
		let context =
			crate::gpu::capture_context(&device).map_err(|error| capture_failure("desktop_capture_failed", error))?;
		let video = config
			.conversion_queue
			.map(|queue| {
				let report = crate::healthcheck::probe_desktop_video(&context, queue, config.desktop.encoder)
					.map_err(|error| capture_failure("desktop_encoder_unavailable", error))?;
				tracing::info!(
					render_node = %render_node.display(),
					encoder = ?config.desktop.encoder,
					supported_codecs = report.supported_codecs,
					profiles = ?crate::healthcheck::codec_profile_labels(report.supported_codecs),
					"Desktop video capabilities probed"
				);
				Ok::<_, SessionFailure>(DesktopVideoCapabilities {
					supported_codecs: report.supported_codecs,
					gpu_name: report.gpu_name,
					encoder: config.desktop.encoder,
					encoder_table: report.gpu.encoder_table(),
				})
			})
			.transpose()?;
		let importable = crate::gpu::ImportableModifiers::query(&context);
		frames.set_context(context);
		Ok(Self {
			render_node,
			device,
			video,
			offered: stream::offered_formats(|fourcc| importable.modifiers(fourcc)),
		})
	}
}

/// What the event loop watches besides the stream, PipeWire and the input.
struct Sources {
	modes: channel::Channel<ModeChange>,
	input: channel::Channel<CaptureInputEvent>,
	/// The encoder wants a frame.
	demand: Option<PingSource>,
	watcher: channel::Channel<WatchEvent>,
}

/// The running capture: the state of the thread's event loop.
struct CaptureLoop {
	stream: CaptureStream,
	input: DesktopInput,
	input_readiness: input::Readiness,
	live: Arc<Live>,
	/// Loop-owned state; mirrored to Live only after a successful commit.
	takeover: Takeover,
	format: StreamFormat,
	/// Why the capture ended; the loop exits once set.
	ended: Option<SessionFailure>,
	locked: bool,
	stats_at: Instant,
	stats_sent: u64,
	offered: Vec<OfferedFormat>,
	guard: Client,
	target: Target,
	/// Replaced streams whose buffers the encoder may still read, and their targets.
	retired: Vec<(CaptureStream, String)>,
	/// Dropped after the streams on it.
	connection: Connection,
	stop: ShutdownManager<SessionShutdownReason>,
	cause: StopCauseSlot,
}

impl CaptureLoop {
	/// Run the PipeWire loop without blocking and check the stream.
	fn pump(&mut self) {
		self.connection.iterate(pw::loop_::Timeout::None);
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

	/// No encoder reads a captured buffer any more.
	fn drained(&self) -> bool {
		self.stream.drained() && self.retired.iter().all(|(stream, _)| stream.drained())
	}

	fn report(&self) {
		let mut diagnostics = self.live.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
		if diagnostics.is_some() {
			*diagnostics = Some(self.stream.report());
		}
	}

	fn check_input(&mut self) {
		let committed = self.takeover.committed;
		// The prepared output may not yet be at the origin or have its final
		// scale. Check authorized devices, but never forward input to it yet.
		let ready = if committed {
			self.input.ready()
		} else {
			self.input.authorized_devices()
		};
		self.input.set_suspended(!committed || !ready);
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
		if let Some(error) = self.connection.error() {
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

	fn reconfigure(&mut self, mode: Mode) -> Result<(), String> {
		if self.stop.is_shutdown_triggered() || self.ended.is_some() || self.locked {
			return Err("Session is stopping or desktop is unavailable".into());
		}
		let takeover = self.takeover;
		if !takeover.needs_apply(mode) {
			return Ok(());
		}
		if !takeover.committed && takeover.mode == mode {
			// The first PLAY confirms the prepared mode. Only now change the
			// display/audio topology and verify the final input region.
			let target = self.guard.commit(&self.target.id)?;
			self.input.set_output(geometry(&target));
			wait_input(&self.connection, &mut self.input, &self.stop)?;
			self.stream.observe_output(target.observed_mode);
			self.target = target;
			self.finish_takeover(mode);
			return Ok(());
		}
		let target = self.guard.replacement(mode)?;
		let (replacement, format) = open_stream(
			&self.connection,
			&target,
			&self.offered,
			self.stream.replacement_sender(),
			StreamOptions {
				readiness: self.stream.readiness(),
				sync_device: self.stream.sync_device(),
				request_driven: self.stream.request_driven(),
				diagnostics: self
					.live
					.diagnostics
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.as_ref()
					.is_some_and(|d| d.timings_enabled),
			},
			&self.stop,
		)?;
		if format.color.color_space().is_none_or(|color| color.is_hdr()) {
			return Err("Replacement virtual output is not SDR".into());
		}
		self.stream.set_active(false);
		let deadline = Instant::now() + FORMAT_TIMEOUT;
		while !self.drained() {
			self.connection.iterate(pw::loop_::Timeout::None);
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
		self.connection.roundtrip(&self.stop)?;
		let target = self.guard.commit(&target.id)?;
		self.input.set_output(geometry(&target));
		wait_input(&self.connection, &mut self.input, &self.stop)?;
		let format = replacement
			.with_status(|s| s.format)
			.ok_or("Replacement stream has no format")?;
		if format.color.color_space().is_none_or(|color| color.is_hdr()) {
			return Err("Replacement virtual output is not SDR".into());
		}
		replacement.observe_output(target.observed_mode);
		let previous = std::mem::replace(&mut self.stream, replacement);
		self.retired.push((previous, self.target.id.clone()));
		self.target = target;
		self.format = format;
		self.stats_sent = 0;
		self.stats_at = Instant::now();
		self.finish_takeover(mode);
		Ok(())
	}

	fn finish_takeover(&mut self, mode: Mode) {
		*self.live.size.lock().unwrap_or_else(|e| e.into_inner()) = (mode.width, mode.height);
		self.takeover = Takeover { mode, committed: true };
		*self.live.takeover.lock().unwrap_or_else(|e| e.into_inner()) = self.takeover;
		self.input_readiness = input::Readiness::default();
		self.input.set_suspended(false);
		self.stream.set_active(true);
		tracing::info!(?mode, "Desktop takeover committed");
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

	/// Watch everything the capture reacts to.
	fn insert_sources(&self, handle: &LoopHandle<'_, Self>, sources: Sources) -> Result<(), SessionFailure> {
		let readable = |fd: BorrowedFd<'_>| Ok(Generic::new(dup(fd)?, Interest::READ, calloop::Mode::Level));
		handle
			.insert_source(readable(self.stream.readiness().fd())?, |_, _, state| {
				state.stream.service();
				state.check_stream();
				Ok(PostAction::Continue)
			})
			.map_err(insert_error)?;
		handle
			.insert_source(readable(self.connection.fd())?, |_, _, state| {
				state.pump();
				Ok(PostAction::Continue)
			})
			.map_err(insert_error)?;
		if let Some(fd) = self.input.eis_fd() {
			handle
				.insert_source(readable(fd)?, |_, _, state| match state.input.dispatch() {
					Ok(()) => {
						state.check_input();
						Ok(PostAction::Continue)
					},
					Err(error) => {
						state.ended = Some(capture_failure("desktop_input_lost", error));
						Ok(PostAction::Remove)
					},
				})
				.map_err(insert_error)?;
		}
		handle
			.insert_source(sources.modes, |event, _, state| {
				if let channel::Event::Msg(change) = event {
					// The managed output is always SDR.
					let result = state.reconfigure(change.mode).map(|()| false);
					let _ = change.done.send(result.map_err(|error| {
						state.ended = Some(capture_failure("desktop_reconfigure_failed", error));
					}));
				}
			})
			.map_err(insert_error)?;
		handle
			.insert_source(sources.input, |event, _, state| {
				if let channel::Event::Msg(event) = event {
					state.input.handle(event);
				}
			})
			.map_err(insert_error)?;
		if let Some(demand) = sources.demand {
			handle
				.insert_source(demand, |_, _, state| state.stream.service())
				.map_err(insert_error)?;
		}
		handle
			.insert_source(sources.watcher, |event, _, state| {
				if let channel::Event::Msg(event) = event {
					state.desktop_changed(event);
				}
			})
			.map_err(insert_error)?;
		handle
			.insert_source(Timer::from_duration(HOUSEKEEPING), |_, _, state| {
				// Return consumed buffers even without new demand.
				state.stream.service();
				state.check_stream();
				state.check_input();
				state.log_stats();
				state.report();
				TimeoutAction::ToDuration(HOUSEKEEPING)
			})
			.map_err(insert_error)?;
		Ok(())
	}

	fn desktop_changed(&mut self, event: WatchEvent) {
		match event {
			WatchEvent::Closed => {
				self.ended.get_or_insert_with(|| {
					SessionFailure::new(
						"desktop_capture_stopped",
						"Screen sharing was stopped on the host desktop.",
					)
				});
			},
			WatchEvent::Locked(locked) => {
				self.locked = locked;
				if locked {
					self.ended = Some(capture_failure(
						"desktop_locked",
						"The host desktop was locked; restoring displays",
					));
				}
			},
		}
	}

	/// Serve the capture until the session stops or the capture ends, and
	/// return why it ended. `ready` is sent once every source is watched.
	fn run(
		mut self,
		sources: Sources,
		ready: DesktopReady,
		ready_tx: &mpsc::SyncSender<DesktopReady>,
	) -> Result<(), SessionFailure> {
		let mut event_loop = EventLoop::try_new().map_err(failed("Cannot create the event loop"))?;
		self.insert_sources(&event_loop.handle(), sources)?;
		tracing::info!(
			desktop = ready.desktop.kind.as_str(),
			width = self.format.width,
			height = self.format.height,
			render_node = %ready.capabilities.render_node.display(),
			input = self.input.transport().as_str(),
			sync_mode = %self.stream.report().sync_mode,
			takeover_committed = self.takeover.committed,
			"Desktop capture ready"
		);
		if ready_tx.send(ready).is_err() {
			return Ok(());
		}
		while !self.stop.is_shutdown_triggered() && self.ended.is_none() {
			let paint = self.stream.request_driven().then(|| self.stream.schedule_after());
			if let Err(error) = dispatch(&mut event_loop, &mut self, paint, |state| state.stream.service()) {
				self.ended = Some(failed("Event loop failed")(error));
			}
		}
		// Record the capture failure before waking the encoder to release its buffers.
		let failure = self.ended.take().filter(|_| !self.stop.is_shutdown_triggered());
		if let Some(ended) = &failure {
			self.cause.record(StopCause {
				detail: ended.message.clone(),
				hint: ended.hint.clone(),
				unexpected: ended.code != "desktop_capture_stopped",
				reported: false,
			});
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::DesktopCaptureStopped);
		}
		self.release();
		failure.map_or(Ok(()), Err)
	}

	/// Release everything held before the devices and the stream go away.
	fn release(&mut self) {
		self.input.shutdown();
		self.stream.set_active(false);
		// Do not return a producer buffer while an encoder can still read it.
		while !self.drained() {
			self.pump();
			std::thread::sleep(Duration::from_millis(2));
		}
		self.pump();
		self.report();
	}
}

/// Wait for events, but for no longer than until the next requested paint is due (`paint`), then
/// serve that. Each event can change when it is due: a paint that the desktop asked for early
/// waits for its time, not for another event.
fn dispatch<S>(
	event_loop: &mut EventLoop<'_, S>,
	state: &mut S,
	paint: Option<Duration>,
	serve: impl FnOnce(&mut S),
) -> calloop::Result<()> {
	let wait = paint.map_or(HOUSEKEEPING, |paint| paint.min(HOUSEKEEPING));
	event_loop.dispatch(Some(wait), state)?;
	if paint.is_some() {
		serve(state);
	}
	Ok(())
}

fn dup(fd: BorrowedFd<'_>) -> Result<OwnedFd, SessionFailure> {
	fd.try_clone_to_owned().map_err(failed("Cannot duplicate a descriptor"))
}

fn geometry(target: &Target) -> OutputGeometry {
	OutputGeometry {
		width: target.mode.width,
		height: target.mode.height,
		logical_position: Some((0, 0)),
		logical_size: Some((target.mode.width as i32, target.mode.height as i32)),
		mapping_id: None,
		follow_scale: true,
	}
}

/// Wait until the input devices map to the virtual output.
fn wait_input(
	connection: &Connection,
	input: &mut DesktopInput,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	if wait_for_input(connection, input, stop, DesktopInput::ready)? {
		return Ok(());
	}
	Err("Remote input devices did not become ready for the virtual output".into())
}

/// Wait until the desktop granted a keyboard and a pointer.
fn wait_input_devices(
	connection: &Connection,
	input: &mut DesktopInput,
	stop: &ShutdownManager<SessionShutdownReason>,
) -> Result<(), String> {
	if wait_for_input(connection, input, stop, DesktopInput::authorized_devices)? {
		return Ok(());
	}
	Err("Authorized keyboard and pointer devices are unavailable; physical displays remain enabled".into())
}

fn wait_for_input(
	connection: &Connection,
	input: &mut DesktopInput,
	stop: &ShutdownManager<SessionShutdownReason>,
	done: impl Fn(&DesktopInput) -> bool,
) -> Result<bool, String> {
	let deadline = Instant::now() + INPUT_TIMEOUT;
	loop {
		connection.iterate(pw::loop_::Timeout::None);
		input.dispatch()?;
		if done(input) {
			return Ok(true);
		}
		if stop.is_shutdown_triggered() || Instant::now() >= deadline {
			return Ok(false);
		}
		std::thread::sleep(Duration::from_millis(5));
	}
}

#[cfg(test)]
mod tests {
	use super::super::pacer::Pacer;
	use super::*;

	/// The desktop asks for its next paint soon after the last one, and nothing else happens. The
	/// paint starts when its interval is over, not at the loop's next event.
	#[test]
	fn a_paint_requested_early_starts_when_it_is_due() {
		const INTERVAL: Duration = Duration::from_millis(20);
		let mut event_loop = EventLoop::<Pacer>::try_new().unwrap();
		let (request, requests) = calloop::ping::make_ping().unwrap();
		event_loop
			.handle()
			.insert_source(requests, |_, _, pacer: &mut Pacer| pacer.request())
			.unwrap();
		let mut pacer = Pacer::new(INTERVAL);
		pacer.live(true);
		let painted = Instant::now();
		assert!(pacer.trigger(painted, true));
		pacer.paint(painted);
		pacer.done();
		request.ping();
		while pacer.triggers == 1 {
			let paint = Some(pacer.wait(Instant::now()));
			dispatch(&mut event_loop, &mut pacer, paint, |pacer| {
				pacer.trigger(Instant::now(), true);
			})
			.unwrap();
		}
		let waited = painted.elapsed();
		assert!((INTERVAL..HOUSEKEEPING).contains(&waited), "{waited:?}");
	}
}
