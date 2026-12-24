//! The production [`SessionBackend`]: creates, changes and releases the capture
//! backend, the application and the media streams of a session.

use super::application::Application;
use super::application::ApplicationContext;
use super::application::SessionMode;
use super::capture::frame::HdrModeState;
use super::capture::{CaptureBackend, CapturePacing, CaptureSettings, CaptureSource, LiveCapture};
use super::error::{StreamError, StreamSetupError, Worker};
use super::failure::{SessionFailure, StopCauseSlot};
use super::inhibit::SleepInhibitor;
use super::lifecycle::StartLatch;
use super::manager::{ModePlan, ResumePlan, SessionBackend, SessionManagerConfig, SessionShutdownReason, StartRequest};
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioSource;
use crate::session::stream::audio::AudioStream;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::audio::pipewire::AudioServerError;
use crate::session::stream::control::ClientControls;
use crate::session::stream::control::ControlStream;
use crate::session::stream::control::ControlStreamContext;
use crate::session::stream::control::input::pad_sound::PadSoundConfig;
use crate::session::stream::encryption::EncryptionPolicy;
use crate::session::stream::video::FrameStats;
use crate::session::stream::video::VideoCodec;
use crate::session::stream::video::VideoStream;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::VideoStreamIo;
use async_shutdown::ShutdownManager;
use std::time::Duration;
use tokio::sync::watch;

use super::context::SessionContext;
use super::unit::{application_unit_name, session_runtime_subdir};
use super::{application, application_environment, capture, failure, frame_limit, keys, status, stream};

/// Configuration and shared channels used to build production sessions.
///
/// This is the manager's production [`SessionBackend`]: it owns the slow,
/// resource-creating work for each transition while the manager owns state,
/// generations, cancellation and teardown ordering.
pub(crate) struct SystemSession {
	pub(crate) config: SessionManagerConfig,
	pub(crate) stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
	/// Totals of the client's FEC reports, for management telemetry.
	pub(crate) counters: std::sync::Arc<stream::counters::StreamCounters>,
	pub(crate) presence_tx: std::sync::Arc<watch::Sender<status::ClientPresence>>,
}

impl SessionBackend for SystemSession {
	type Initialized = InitializedSession;
	type Launched = LaunchedSession;
	type Active = ActiveSession;

	async fn initialize(
		&self,
		context: SessionContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
		foreground_tx: watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	) -> Result<InitializedSession, SessionFailure> {
		if context.application.mode == SessionMode::Desktop && crate::desktop::recovery_pending() {
			let result = tokio::task::spawn_blocking(crate::desktop::status).await;
			if !matches!(result,Ok(Ok(ref status)) if status.phase == "idle") {
				return Err(SessionFailure::new(
					"desktop_recovery_required",
					"Restore the previous desktop configuration before starting Desktop Mode.",
				)
				.with_hint("Use Restore Desktop in the dashboard or run pyroshine desktop restore."));
			}
		}
		InitializedSession::new(self, context, stop, cause, foreground_tx).await
	}

	async fn launch(
		&self,
		session: InitializedSession,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<LaunchedSession, SessionFailure> {
		session
			.launch(&self.config.frame_limit, &self.config.sandbox, launch_stop)
			.await
	}

	async fn start(
		&self,
		mut session: LaunchedSession,
		request: StartRequest,
	) -> Result<(ActiveSession, Vec<StartLatch>), StreamError> {
		// RTSP ANNOUNCE is authoritative for the output mode. Apply it before
		// any stream exists, exactly as a reconnect does, or refuse the PLAY.
		session
			.apply_output_mode(&request.video, request.capture_pacing)
			.await?;
		// Acquire before consuming the session: nothing is owned yet if this
		// await is cancelled.
		let sleep_inhibitor = if self.config.inhibit_sleep {
			SleepInhibitor::acquire().await
		} else {
			None
		};
		session.start(
			self.config.stream_timeout,
			self.config.encryption_policy,
			request,
			sleep_inhibitor,
			self.presence_tx.clone(),
		)
	}

	fn pause(
		&self,
		session: &ActiveSession,
		video: bool,
		audio: bool,
	) -> impl Future<Output = Result<(), StreamError>> + Send + 'static {
		let video = video.then(|| session.video_handle.clone());
		let audio = audio.then(|| session.audio_handle.clone());
		async move {
			if let Some(handle) = video {
				handle.pause_for_reconfigure().await.inspect_err(
					|error| tracing::warn!(%error, "Failed to pause the active video epoch for reconnect reconfiguration"),
				)?;
			}
			if let Some(handle) = audio {
				handle.pause_for_reconfigure().await.inspect_err(
					|error| tracing::warn!(%error, "Failed to pause the active audio epoch for reconnect reconfiguration"),
				)?;
			}
			Ok(())
		}
	}

	async fn resume(&self, session: &mut ActiveSession, plan: ResumePlan) -> Result<(), StreamError> {
		match plan.video {
			Some(context) => {
				session
					.reconfigure_video(context, plan.capture_pacing, plan.generation)
					.await?
			},
			None => {
				session.apply_capture_pacing(plan.capture_pacing).await?;
				session.reset_video_stream(plan.generation).await?
			},
		}
		session
			.reconfigure_audio(plan.audio, plan.generation, plan.keys)
			.await?;
		Ok(())
	}

	async fn change_mode(&self, session: &mut ActiveSession, plan: ModePlan) -> Result<bool, StreamError> {
		session.change_mode(plan).await
	}

	async fn stop_application(&self, unit_name: &str) -> Result<(), crate::sandbox::StopError> {
		application::stop_application_unit(unit_name).await
	}

	fn desktop_codec_mask(launched: &LaunchedSession) -> Option<u32> {
		launched.capture.desktop_video().map(|video| video.supported_codecs)
	}

	fn desktop_video(launched: &LaunchedSession) -> Option<capture::portal::DesktopVideoCapabilities> {
		launched.capture.desktop_video().cloned()
	}

	fn desktop_lease(launched: &LaunchedSession) -> Option<String> {
		launched.capture.desktop_lease()
	}
	async fn desktop_restored(&self) -> bool {
		let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
		loop {
			match tokio::task::spawn_blocking(crate::desktop::cleanup_complete).await {
				Ok(Ok(())) => return true,
				Ok(Err(_)) if tokio::time::Instant::now() < deadline => {},
				_ => return false,
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	}

	fn capture_details(launched: &LaunchedSession) -> Option<crate::session::capture::CaptureDetails> {
		Some(launched.capture.details())
	}
}

/// A stream socket could not be created. The common cause is another process
/// (often another streaming host such as Sunshine) holding its port.
fn stream_setup_failure(stream: &str, port: u16, error: &StreamSetupError) -> SessionFailure {
	tracing::error!(stream, port, %error, "Cannot set up a stream");
	SessionFailure::new(
		"stream_setup_failed",
		format!("Pyroshine could not open the {stream} stream on UDP port {port}."),
	)
	.with_hint(format!(
		"Make sure no other program (for example another streaming server) uses UDP port {port}, \
		 or change the port in the configuration. {}",
		failure::SEE_SERVICE_LOG
	))
}

/// The session's own PipeWire could not be started.
fn audio_server_failure(error: &AudioServerError) -> SessionFailure {
	tracing::error!(%error, "Cannot start the session's sound server");
	SessionFailure::new(
		"audio_server_failed",
		"Pyroshine could not start the sound server of the session.",
	)
	.with_hint(format!(
		"Install PipeWire and WirePlumber 0.5 or newer; the health check says what is missing. {}",
		failure::SEE_SERVICE_LOG
	))
}

/// The layout the application finds until its client negotiated one: what that
/// client's stream will most likely have.
fn launch_audio_layout(context: &SessionContext, config: &AudioStreamConfig) -> AudioChannels {
	context
		.options
		.listening_or(config.listening())
		.capture_channels(context.audio_channels)
}

fn start_failure(worker: Worker, error: &StreamSetupError) -> StreamError {
	tracing::error!(%worker, %error, "Cannot start a stream");
	StreamError::Start(worker)
}

/// Initialized session state — components created, capture and app not yet started.
pub(crate) struct InitializedSession {
	clipboard: Option<capture::clipboard::Clipboard>,
	/// Game Mode: the compositor's input channel, for the sandbox's uinput relay.
	seat_input: Option<calloop::channel::Sender<capture::input::CaptureInputEvent>>,
	/// Names the session's input devices.
	device_name: String,
	context: SessionContext,
	capture: CaptureSource,
	audio_stream: AudioStream,
	video_stream: VideoStream,
	control_stream: ControlStream,
	hdr_metadata_rx: watch::Receiver<HdrModeState>,
	stop: ShutdownManager<SessionShutdownReason>,
	cause: StopCauseSlot,
}

impl InitializedSession {
	/// Bind the stream sockets and prepare the capture backend.
	async fn new(
		backend: &SystemSession,
		context: SessionContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
		foreground_tx: watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	) -> Result<Self, SessionFailure> {
		let config = &backend.config;
		// Desktop Mode's virtual output is SDR even when the client requests Main10 HDR.
		let (hdr_metadata_tx, hdr_metadata_rx) =
			watch::channel(HdrModeState::new(context.hdr && context.application.mode.is_game()));

		// Create the capture source, audio stream, video stream, and control stream.
		// The entry's mode selects the backend: Game Mode is the default.
		let capture_backend = match context.application.mode {
			SessionMode::Game => CaptureBackend::Isolated,
			SessionMode::Desktop => CaptureBackend::Desktop,
		};
		let (capture, endpoints) = CaptureSource::new(
			capture_backend,
			CaptureSettings {
				conversion_queue: config.video.conversion_queue,
				compositor: config.compositor.clone(),
				desktop: config.desktop.clone(),
			},
			&context,
			config.video.log_stats,
			stop.clone(),
			cause.clone(),
			foreground_tx,
		);
		let audio_source = match capture_backend {
			CaptureBackend::Isolated => AudioSource::Session {
				channels: launch_audio_layout(&context, &config.audio),
			},
			CaptureBackend::Desktop => AudioSource::Desktop {
				capture: config.desktop.audio,
			},
		};
		let audio = AudioStream::new(config.audio.clone(), config.address.clone(), audio_source, stop.clone())
			.await
			.map_err(|error| match error {
				StreamSetupError::AudioServer(error) => audio_server_failure(&error),
				error => stream_setup_failure("audio", config.audio.port, &error),
			})?
			.with_counters(backend.counters.clone());
		let video_stream = VideoStream::new(
			config.video.clone(),
			config.encoder_table.clone(),
			&config.address,
			VideoStreamIo {
				frames: endpoints.frames,
				hdr_metadata: hdr_metadata_tx,
				stats: backend.stats_tx.clone(),
				counters: backend.counters.clone(),
				stop_cause: cause.clone(),
			},
		)
		.await
		.map_err(|error| stream_setup_failure("video", config.video.port, &error))?;
		// Game Mode's pads go to the application's sandbox; Desktop Mode's to the desktop.
		let device_name = crate::sandbox::unique_device_name(session_runtime_subdir());
		let device_tag = context
			.application
			.mode
			.is_game()
			.then(|| crate::sandbox::device_tag(&device_name));
		let seat_input = context.application.mode.is_game().then(|| endpoints.input.clone());
		let mut control = config.control.clone();
		context.application.apply_gamepad_settings(&mut control.gamepad);
		control.gamepad.client_choice = context.options.gamepad;
		// The session's own sound server; Desktop Mode has none.
		control.gamepad.sound = audio.sockets().map(|sockets| PadSoundConfig {
			socket: sockets.pipewire.clone(),
			microphone: config.audio.microphone,
		});
		// Desktop Mode starts no application that looks for them.
		let controllers = if context.application.mode.is_game() {
			context.options.controllers.clone()
		} else {
			Vec::new()
		};
		let control_stream = ControlStream::new(
			control,
			config.address.clone(),
			endpoints.input,
			ClientControls {
				phase_lock: endpoints.phase_lock,
				cursor: endpoints.cursor,
				pause_after_disconnect: config.pause_after_disconnect,
				clipboard: endpoints.clipboard.clone(),
				text_field: endpoints.text_field,
				usb: Some(config.usb.clone()),
			},
			device_tag,
			controllers,
			stop.clone(),
		)
		.map_err(|error| stream_setup_failure("control", config.control.port, &error))?;

		Ok(Self {
			clipboard: endpoints.clipboard,
			seat_input,
			device_name,
			context,
			capture,
			audio_stream: audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
			stop,
			cause,
		})
	}

	/// Launch the session — starts capture and the application, but does not start streams.
	///
	/// The manager records the application unit before calling this, so a
	/// cancellation after systemd accepted the unit is still cleaned up.
	pub(crate) async fn launch(
		self,
		frame_limit: &frame_limit::FrameLimitConfig,
		sandbox: &crate::sandbox::SandboxConfig,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<LaunchedSession, SessionFailure> {
		let Self {
			clipboard,
			seat_input,
			device_name,
			context,
			capture,
			audio_stream: mut audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
			stop,
			cause,
		} = self;

		// Waiting for capture readiness blocks; keep it off the runtime workers.
		// No application or host command is owned yet, so a cancelled launch can
		// stop waiting here: it drops the result, and the capture thread exits on
		// the session stop that follows the launch handback.
		let capture = launch_stop
			.wrap_cancel(tokio::task::spawn_blocking(move || capture.launch()))
			.await
			.map_err(|_| SessionFailure::cancelled())?
			.map_err(|e| {
				tracing::error!("Capture launch task failed: {e}");
				SessionFailure::see_log("capture_start_failed", "The capture backend failed to start.")
			})??;
		audio.desktop_sink = capture
			.desktop_lease()
			.map(|lease| format!("moonshine.desktop.{lease}"));
		let capabilities = capture.capabilities();
		tracing::info!(
			backend = capabilities.backend.as_str(),
			render_node = %capabilities.render_node.display(),
			sdr_format = ?capabilities.sdr_format,
			hdr_format = ?capabilities.hdr_format,
			presentation_pacing = capabilities.presentation_pacing,
			"Capture ready"
		);
		// Desktop Mode streams what already runs: no application is launched.
		let Some(display) = capture.application_display() else {
			return Ok(LaunchedSession {
				clipboard,
				context,
				application: None,
				video_stream,
				capture,
				audio,
				control_stream,
				hdr_metadata_rx,
			});
		};
		let sockets = audio.sockets().cloned().ok_or_else(|| {
			tracing::error!("An application was to be launched without a sound server");
			SessionFailure::see_log("internal_error", "The session has no sound server.")
		})?;
		let limits = context.application.stream_limits;
		let hdr = capabilities.hdr() && limits.allows_hdr();
		let extra_env = application_environment::snapshot(&context, hdr);

		if launch_stop.is_shutdown_triggered() {
			return Err(SessionFailure::cancelled());
		}
		let application = launch_stop
			.wrap_cancel(Application::spawn(
				context.application.clone(),
				ApplicationContext {
					seat_input,
					unit_name: application_unit_name().to_string(),
					session_name: session_runtime_subdir().to_string(),
					device_name,
					sandbox: sandbox.clone(),
					audio: sockets,
					xdisplay: display.xdisplay,
					wayland_display: display.wayland_display.clone(),
					// Keep HDR-capable application paths enabled so a later reconnect can
					// switch SDR/HDR without relaunching the application.
					hdr,
					// Fixed for the application's lifetime: a resume at another frame
					// rate keeps the limit the launching stream set.
					frame_limit: frame_limit::resolve(
						&frame_limit.for_client(context.options.settings.frame_limit),
						&context.application.frame_limit,
						context.refresh_rate,
						limits.stream_max_fps,
					),
					extra_env,
				},
				stop,
				cause,
			))
			.await;
		let application = match application {
			Ok(result) => result?,
			Err(_) => {
				// Dropping Application::spawn requests cancellation of its registered owner.
				// Await it *here*, while capture, audio and control are still owned by this
				// future. The manager joins the sticky result again before allowing Idle.
				let _ = application::stop_application_unit(application_unit_name()).await;
				return Err(SessionFailure::cancelled());
			},
		};

		Ok(LaunchedSession {
			clipboard,
			context,
			application: Some(application),
			video_stream,
			capture,
			audio,
			control_stream,
			hdr_metadata_rx,
		})
	}
}

/// Launched session state — capture and app running, waiting for RTSP negotiation.
pub(crate) struct LaunchedSession {
	clipboard: Option<capture::clipboard::Clipboard>,
	context: SessionContext,
	/// The launched application; `None` in Desktop Mode.
	application: Option<Application>,
	video_stream: VideoStream,
	capture: LiveCapture,
	audio: AudioStream,
	control_stream: ControlStream,
	hdr_metadata_rx: watch::Receiver<HdrModeState>,
}

impl LaunchedSession {
	/// Apply the negotiated output mode to the running capture backend (a
	/// no-op when it matches the launch mode) and verify the effective HDR state.
	pub(crate) async fn apply_output_mode(
		&mut self,
		video: &VideoStreamContext,
		capture_pacing: CapturePacing,
	) -> Result<(), StreamError> {
		self.capture.validate_video(video.format)?;
		self.capture.set_scaling_fit(video.format.codec != VideoCodec::PyroWave);
		let output = video.output_mode(capture_pacing);
		let effective_hdr = self.capture.reconfigure(output).await?;
		if !hdr_state_acceptable(output.hdr, effective_hdr, self.capture.capabilities().hdr()) {
			tracing::warn!(
				requested_hdr = output.hdr,
				effective_hdr,
				"Compositor could not apply the negotiated HDR mode; refusing PLAY"
			);
			return Err(StreamError::HdrMode);
		}
		Ok(())
	}

	/// Spawn every stream worker. Each worker is registered with the session
	/// before it is spawned and waits on its stream's start latch.
	///
	/// Synchronous by design: once this consumes the session, no await point
	/// can drop half-started streams.
	pub(crate) fn start(
		self,
		stream_timeout: Duration,
		encryption_policy: EncryptionPolicy,
		request: StartRequest,
		sleep_inhibitor: Option<SleepInhibitor>,
		presence_tx: std::sync::Arc<watch::Sender<status::ClientPresence>>,
	) -> Result<(ActiveSession, Vec<StartLatch>), StreamError> {
		let Self {
			clipboard,
			context,
			capture,
			application,
			audio,
			video_stream,
			control_stream,
			hdr_metadata_rx,
		} = self;
		let StartRequest {
			video: video_ctx,
			audio: audio_ctx,
			// Applied with the output mode before this point.
			capture_pacing: _,
			generation,
			authorization_rx,
			mover,
			launch,
			mode_requests,
			pause,
			stop,
		} = request;

		// Extract the watch receiver for streams.
		let keys_rx = context.keys.clone_rx().ok_or_else(|| {
			tracing::error!("Session keys not initialized");
			StreamError::Start(Worker::Video)
		})?;

		// Start video stream — gated, returns VideoStreamHandle.
		let video_stream = video_stream.with_desktop_video(capture.desktop_video());
		let video_handle = video_stream
			.start(
				video_ctx.clone(),
				keys_rx.clone(),
				generation,
				authorization_rx.clone(),
				stop.clone(),
			)
			.map_err(|error| start_failure(Worker::Video, &error))?;

		// Start audio stream — gated, returns AudioStartHandle.
		let audio_trigger = audio
			.with_repeats(video_handle.audio_repeats().clone())
			.start(audio_ctx.clone(), keys_rx, generation, authorization_rx.clone())
			.map_err(|error| start_failure(Worker::Audio, &error))?;

		// Start latches for external triggering (e.g. bench binary).
		let latches = vec![video_handle.start_latch(), audio_trigger.start_latch()];
		let audio_handle_for_resume = audio_trigger.clone();

		// Keep a handle to the video stream so a resuming client can reset its
		// frame counters (see `ActiveSession::reset_video_stream`).
		let video_handle_for_resume = video_handle.clone();

		// Start control stream — receives both handles.
		let input_trouble = control_stream.input_trouble();
		let control_ctx = ControlStreamContext {
			keys_rx: context.keys.clone_rx().expect("session keys not initialized"),
			authorization_rx,
			mover,
			encryption_policy,
			presence: presence_tx,
			launch,
			mode_requests,
			pause,
		};
		control_stream.start(
			stream_timeout,
			control_ctx,
			video_handle,
			audio_trigger,
			hdr_metadata_rx,
		);

		Ok((
			ActiveSession {
				clipboard,
				_application: application,
				capture,
				video_handle: video_handle_for_resume,
				audio_handle: audio_handle_for_resume,
				video_context: video_ctx,
				audio_context: audio_ctx,
				input_trouble,
				_sleep_inhibitor: sleep_inhibitor,
			},
			latches,
		))
	}
}

/// Active session state — streams are active.
///
/// The authoritative session context (as reported to HTTP/RTSP) lives in the
/// manager's session record; this keeps only what reconfiguration consumes.
pub(crate) struct ActiveSession {
	clipboard: Option<capture::clipboard::Clipboard>,
	_application: Option<Application>,
	capture: LiveCapture,
	video_handle: VideoStreamHandle,
	audio_handle: stream::audio::AudioStartHandle,
	video_context: VideoStreamContext,
	audio_context: AudioStreamContext,
	input_trouble: std::sync::Arc<stream::control::InputTrouble>,
	/// Held while the session is active to keep the host awake; dropped on teardown.
	/// Held: dropping it lets the host suspend again.
	_sleep_inhibitor: Option<SleepInhibitor>,
}

impl ActiveSession {
	pub(crate) fn rate_control(&self) -> stream::video::rate::RateControl {
		self.video_handle.rate_control.clone()
	}

	pub(crate) fn listening(&self) -> std::sync::Arc<stream::audio::ListeningSwitches> {
		self.audio_handle.listening().clone()
	}

	/// What is wrong with the stream now, by Stream Doctor's names, the most
	/// disruptive first.
	pub(crate) fn problems(&self) -> Vec<&'static str> {
		[
			(self.audio_handle.unconnected(), "sound_not_connected"),
			(self.input_trouble.pads_fail(), "controller_driver"),
			(self.input_trouble.input_refused(), "input_not_allowed"),
		]
		.into_iter()
		.filter_map(|(wrong, problem)| wrong.then_some(problem))
		.collect()
	}

	pub(crate) fn clipboard(&self) -> Option<capture::clipboard::Clipboard> {
		self.clipboard.clone()
	}

	pub(crate) fn telemetry(&self) -> &stream::video::ClientTelemetry {
		self.video_handle.telemetry()
	}

	/// Reset the video stream's frame counters and force an IDR for a resuming client.
	pub(crate) async fn reset_video_stream(&self, generation: AuthorizationGeneration) -> Result<(), StreamError> {
		self.video_handle.request_reset(generation).await
	}

	/// Apply a resuming client's capture pacing to the unchanged output.
	pub(crate) async fn apply_capture_pacing(&mut self, capture_pacing: CapturePacing) -> Result<(), StreamError> {
		self.capture
			.reconfigure(self.video_context.output_mode(capture_pacing))
			.await
			.map(|_| ())
	}

	pub(crate) async fn reconfigure_video(
		&mut self,
		context: VideoStreamContext,
		capture_pacing: CapturePacing,
		generation: AuthorizationGeneration,
	) -> Result<(), StreamError> {
		self.capture.validate_video(context.format)?;
		self.capture
			.set_scaling_fit(context.format.codec != VideoCodec::PyroWave);
		let output = context.output_mode(capture_pacing);
		let effective_hdr = self.capture.reconfigure(output).await?;
		if !hdr_state_acceptable(output.hdr, effective_hdr, self.capture.capabilities().hdr()) {
			tracing::warn!(
				requested_hdr = output.hdr,
				effective_hdr,
				"Compositor could not apply the negotiated HDR mode"
			);
			return Err(StreamError::HdrMode);
		}
		self.video_handle.reconfigure(context.clone(), generation).await?;
		self.video_context = context;
		Ok(())
	}

	/// The encoder goes first: without one for the new mode nothing changes.
	/// Until the output follows, its pictures are scaled.
	async fn change_mode(&mut self, plan: ModePlan) -> Result<bool, StreamError> {
		let ModePlan {
			video,
			capture_pacing,
			generation,
		} = plan;
		if !self.video_handle.change_mode(video.clone(), generation).await? {
			return Ok(false);
		}
		if let Err(error) = self.capture.reconfigure(video.output_mode(capture_pacing)).await {
			tracing::warn!(%error, "The output keeps its mode; the picture is scaled to the client's");
		}
		self.video_context = video;
		Ok(true)
	}

	pub(crate) async fn reconfigure_audio(
		&mut self,
		context: AudioStreamContext,
		generation: AuthorizationGeneration,
		keys: keys::ActiveKeys,
	) -> Result<(), StreamError> {
		let reconfigure_capture = self.audio_context.packet_duration_ms != context.packet_duration_ms
			|| self.audio_context.capture_channels() != context.capture_channels();
		self.audio_handle
			.reconfigure(context.clone(), reconfigure_capture, generation, keys)
			.await?;
		self.audio_context = context;
		Ok(())
	}
}

/// Whether a stream may run with the capture's effective HDR state.
///
/// A backend that can never produce HDR (Desktop Mode's SDR virtual output)
/// falls back to SDR content inside a negotiated HDR format, since the client
/// already set up its decoder for it: conventional encoders tag those frames
/// BT.709 and tell the client HDR is off, and PyroWave maps them into its HDR10
/// wire format. A backend that can produce HDR but did not apply it is an error.
fn hdr_state_acceptable(requested: bool, effective: bool, capture_supports_hdr: bool) -> bool {
	requested == effective || (requested && !capture_supports_hdr)
}

#[cfg(test)]
mod hdr_fallback_tests {
	#[test]
	fn only_sdr_only_backends_fall_back_from_hdr() {
		use super::hdr_state_acceptable as ok;
		assert!(ok(true, true, true));
		assert!(ok(false, false, false));
		assert!(ok(true, false, false), "Desktop Mode streams SDR for an HDR client");
		assert!(!ok(true, false, true), "an HDR-capable compositor must apply HDR");
		assert!(!ok(false, true, true));
	}
}
