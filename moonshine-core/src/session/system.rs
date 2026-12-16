//! The production [`SessionBackend`]: creates, changes and releases the capture
//! backend, the application and the media streams of a session.

use super::application::Application;
use super::application::ApplicationContext;
use super::application::SessionMode;
use super::capture::frame::HdrModeState;
use super::capture::{CaptureBackend, CapturePacing, CaptureSettings, CaptureSource, LiveCapture};
use super::failure::{SessionFailure, StopCauseSlot};
use super::inhibit::SleepInhibitor;
use super::lifecycle::StartLatch;
use super::manager::SessionShutdownReason;
use super::manager::{ResumePlan, SessionBackend, StartRequest};
use super::stream::audio::AudioStreamConfig;
use super::stream::control::ControlStreamConfig;
use super::stream::video::VideoStreamConfig;
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::audio::AudioSource;
use crate::session::stream::audio::AudioStream;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ControlStream;
use crate::session::stream::control::ControlStreamContext;
use crate::session::stream::video::FrameStats;
use crate::session::stream::video::VideoCodec;
use crate::session::stream::video::VideoStream;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::VideoStreamHandle;
use async_shutdown::ShutdownManager;
use std::time::Duration;
use tokio::sync::watch;

use super::context::SessionContext;
use super::unit::{application_unit_name, pulse_runtime_subdir};
use super::{application, application_environment, capture, failure, frame_limit, keys, status, stream};

/// Configuration and shared channels used to build production sessions.
///
/// This is the manager's production [`SessionBackend`]: it owns the slow,
/// resource-creating work for each transition while the manager owns state,
/// generations, cancellation and teardown ordering.
pub(crate) struct SystemSession {
	pub(crate) capture_settings: CaptureSettings,
	pub(crate) video_config: VideoStreamConfig,
	pub(crate) audio_config: AudioStreamConfig,
	pub(crate) control_config: ControlStreamConfig,
	pub(crate) address: String,
	pub(crate) stream_timeout: u64,
	pub(crate) inhibit_sleep: bool,
	pub(crate) stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
	/// Totals of the client's FEC reports, for management telemetry.
	pub(crate) counters: std::sync::Arc<stream::counters::StreamCounters>,
	pub(crate) presence_tx: std::sync::Arc<watch::Sender<status::ClientPresence>>,
	/// Shares the video UDP port with bandwidth calibration runs.
	pub(crate) video_port: crate::calibration::VideoPortArbiter,
	/// `[frame_limit]`, applied when an application launches.
	pub(crate) frame_limit: frame_limit::FrameLimitConfig,
	/// `[sandbox]`, for each application.
	pub(crate) sandbox: crate::sandbox::SandboxConfig,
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
		foreground_tx: watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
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
		// A calibration run may hold the video port; a session always wins.
		let _claim = self.video_port.release_for_session().await;
		InitializedSession::new(
			self.capture_settings.clone(),
			self.video_config.clone(),
			self.audio_config.clone(),
			self.control_config.clone(),
			self.address.clone(),
			context,
			stop,
			cause,
			self.stats_tx.clone(),
			self.counters.clone(),
			foreground_tx,
		)
		.await
	}

	async fn launch(
		&self,
		session: InitializedSession,
		launch_stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<LaunchedSession, SessionFailure> {
		session.launch(&self.frame_limit, &self.sandbox, launch_stop).await
	}

	async fn start(
		&self,
		mut session: LaunchedSession,
		request: StartRequest,
	) -> Result<(ActiveSession, Vec<StartLatch>), ()> {
		// RTSP ANNOUNCE is authoritative for the output mode. Apply it before
		// any stream exists, exactly as a reconnect does, or refuse the PLAY.
		session
			.apply_output_mode(&request.video, request.capture_pacing)
			.await?;
		// Acquire before consuming the session: nothing is owned yet if this
		// await is cancelled.
		let sleep_inhibitor = if self.inhibit_sleep {
			SleepInhibitor::acquire().await
		} else {
			None
		};
		session.start(
			self.video_config.clone(),
			self.stream_timeout,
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
	) -> impl Future<Output = Result<(), ()>> + Send + 'static {
		let video = video.then(|| session.video_handle.clone());
		let audio = audio.then(|| session.audio_handle.clone());
		async move {
			if let Some(handle) = video {
				handle.pause_for_reconfigure().await.map_err(|()| {
					tracing::warn!("Failed to pause the active video epoch for reconnect reconfiguration")
				})?;
			}
			if let Some(handle) = audio {
				handle.pause_for_reconfigure().await.map_err(|()| {
					tracing::warn!("Failed to pause the active audio epoch for reconnect reconfiguration")
				})?;
			}
			Ok(())
		}
	}

	async fn resume(&self, session: &mut ActiveSession, plan: ResumePlan) -> Result<(), ()> {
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

	async fn stop_application(&self, unit_name: &str) -> Result<(), crate::sandbox::StopError> {
		application::stop_application_unit(unit_name).await
	}

	fn desktop_lease(launched: &LaunchedSession) -> Option<String> {
		launched.capture.desktop_lease()
	}
	async fn verify_desktop_cleanup(&self) -> Result<(), ()> {
		let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
		loop {
			if tokio::task::spawn_blocking(crate::desktop::cleanup_complete)
				.await
				.map_err(|_| ())?
				.is_ok()
			{
				return Ok(());
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(());
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	}

	fn capture_details(launched: &LaunchedSession) -> Option<moonshine_management::dto::CaptureDetails> {
		Some(launched.capture.details())
	}
}

/// A stream socket could not be created. The common cause is another process
/// (often another streaming host such as Sunshine) holding its port.
fn stream_setup_failure(stream: &str, port: u16) -> SessionFailure {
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

/// Initialized session state — components created, capture and app not yet started.
pub(crate) struct InitializedSession {
	/// Game Mode: the compositor's input channel, for the sandbox's uinput relay.
	seat_input: Option<calloop::channel::Sender<capture::input::CaptureInputEvent>>,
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
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn new(
		capture_settings: CaptureSettings,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		address: String,
		context: SessionContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		counters: std::sync::Arc<stream::counters::StreamCounters>,
		foreground_tx: watch::Sender<Option<moonshine_management::dto::ForegroundApplication>>,
	) -> Result<Self, SessionFailure> {
		// Create HDR metadata watch channel.
		let (hdr_metadata_tx, hdr_metadata_rx) = watch::channel(HdrModeState::new(context.hdr));

		// Create the capture source, audio stream, video stream, and control stream.
		// The entry's mode selects the backend: Game Mode is the default.
		let backend = match context.application.mode {
			SessionMode::Game => CaptureBackend::Isolated,
			SessionMode::Desktop => CaptureBackend::Desktop,
		};
		let desktop_audio = capture_settings.desktop.audio;
		let (capture, endpoints) = CaptureSource::new(
			backend,
			capture_settings,
			&context,
			video_config.log_stats,
			stop.clone(),
			cause.clone(),
			foreground_tx,
		);
		let (audio_port, video_port, control_port) = (audio_config.port, video_config.port, control_config.port);
		let audio_source = match backend {
			CaptureBackend::Isolated => AudioSource::Pulse,
			CaptureBackend::Desktop => AudioSource::Desktop { capture: desktop_audio },
		};
		let audio = AudioStream::new(audio_config, address.clone(), audio_source, stop.clone())
			.await
			.map_err(|()| stream_setup_failure("audio", audio_port))?
			.with_counters(counters.clone());
		let video_stream = VideoStream::new(
			video_config.clone(),
			address.clone(),
			endpoints.frames,
			hdr_metadata_tx,
			stop.clone(),
			stats_tx,
			counters,
			cause.clone(),
		)
		.await
		.map_err(|()| stream_setup_failure("video", video_port))?;
		// Game Mode's pads go to the application's sandbox; Desktop Mode's to the desktop.
		let device_tag = context
			.application
			.mode
			.is_game()
			.then(|| crate::sandbox::device_tag(pulse_runtime_subdir()));
		let seat_input = context.application.mode.is_game().then(|| endpoints.input.clone());
		let control_stream = ControlStream::new(control_config, address, endpoints.input, device_tag, stop.clone())
			.map_err(|()| stream_setup_failure("control", control_port))?;

		Ok(Self {
			seat_input,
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
			seat_input,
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
				context,
				application: None,
				video_stream,
				capture,
				audio,
				control_stream,
				hdr_metadata_rx,
			});
		};
		let pulse_socket_path = audio.pulse_socket_path.clone();
		let extra_env = application_environment::snapshot(&context, capabilities.hdr());

		if launch_stop.is_shutdown_triggered() {
			return Err(SessionFailure::cancelled());
		}
		let application = launch_stop
			.wrap_cancel(Application::spawn(
				context.application.clone(),
				ApplicationContext {
					seat_input,
					unit_name: application_unit_name().to_string(),
					session_name: pulse_runtime_subdir().to_string(),
					sandbox: sandbox.clone(),
					pulse_socket_path,
					xdisplay: display.xdisplay,
					wayland_display: display.wayland_display.clone(),
					// Keep HDR-capable application paths enabled so a later reconnect can
					// switch SDR/HDR without relaunching the application.
					hdr: capabilities.hdr(),
					// Fixed for the application's lifetime: a resume at another frame
					// rate keeps the limit the launching stream set.
					frame_limit: frame_limit::resolve(
						frame_limit,
						&context.application.frame_limit,
						context.refresh_rate,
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
	) -> Result<(), ()> {
		self.capture.set_scaling_fit(video.format.codec != VideoCodec::PyroWave);
		let effective_hdr = self.capture.reconfigure(video.output_mode(capture_pacing)).await?;
		if !hdr_state_acceptable(video.format.hdr, effective_hdr, self.capture.capabilities().hdr()) {
			tracing::warn!(
				requested_hdr = video.format.hdr,
				effective_hdr,
				"Compositor could not apply the negotiated HDR mode; refusing PLAY"
			);
			return Err(());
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
		video_config: VideoStreamConfig,
		stream_timeout: u64,
		request: StartRequest,
		sleep_inhibitor: Option<SleepInhibitor>,
		presence_tx: std::sync::Arc<watch::Sender<status::ClientPresence>>,
	) -> Result<(ActiveSession, Vec<StartLatch>), ()> {
		let Self {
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
			stop,
		} = request;

		// Extract the watch receiver for streams.
		let keys_rx = context.keys.clone_rx().ok_or_else(|| {
			tracing::error!("Session keys not initialized");
		})?;

		// Start video stream — gated, returns VideoStreamHandle.
		let video_handle = video_stream
			.start(
				video_config,
				video_ctx.clone(),
				keys_rx.clone(),
				generation,
				authorization_rx.clone(),
				stop.clone(),
			)
			.map_err(|()| tracing::error!("Failed to start video stream"))?;

		// Start audio stream — gated, returns AudioStartHandle.
		let audio_trigger = audio
			.start(audio_ctx.clone(), keys_rx, generation, authorization_rx.clone())
			.map_err(|()| tracing::error!("Failed to start audio stream"))?;

		// Start latches for external triggering (e.g. bench binary).
		let latches = vec![video_handle.start_latch(), audio_trigger.start_latch()];
		let audio_handle_for_resume = audio_trigger.clone();

		// Keep a handle to the video stream so a resuming client can reset its
		// frame counters (see `ActiveSession::reset_video_stream`).
		let video_handle_for_resume = video_handle.clone();

		// Start control stream — receives both handles.
		let control_ctx = ControlStreamContext::new(&context, authorization_rx, presence_tx);
		control_stream.start(
			stream_timeout,
			control_ctx,
			video_handle,
			audio_trigger,
			hdr_metadata_rx,
		);

		Ok((
			ActiveSession {
				_application: application,
				capture,
				video_handle: video_handle_for_resume,
				audio_handle: audio_handle_for_resume,
				video_context: video_ctx,
				audio_context: audio_ctx,
				sleep_inhibitor,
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
	_application: Option<Application>,
	capture: LiveCapture,
	video_handle: VideoStreamHandle,
	audio_handle: stream::audio::AudioStartHandle,
	video_context: VideoStreamContext,
	audio_context: AudioStreamContext,
	/// Held while the session is active to keep the host awake; dropped on teardown.
	#[allow(dead_code)]
	sleep_inhibitor: Option<SleepInhibitor>,
}

impl ActiveSession {
	pub(crate) fn rate_control(&self) -> stream::video::rate::RateControl {
		self.video_handle.rate_control.clone()
	}

	/// Reset the video stream's frame counters and force an IDR for a resuming client.
	pub(crate) async fn reset_video_stream(&self, generation: AuthorizationGeneration) -> Result<(), ()> {
		self.video_handle.request_reset(generation).await
	}

	/// Apply a resuming client's capture pacing to the unchanged output.
	pub(crate) async fn apply_capture_pacing(&mut self, capture_pacing: CapturePacing) -> Result<(), ()> {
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
	) -> Result<(), ()> {
		self.capture
			.set_scaling_fit(context.format.codec != VideoCodec::PyroWave);
		let effective_hdr = self.capture.reconfigure(context.output_mode(capture_pacing)).await?;
		if !hdr_state_acceptable(context.format.hdr, effective_hdr, self.capture.capabilities().hdr()) {
			tracing::warn!(
				requested_hdr = context.format.hdr,
				effective_hdr,
				"Compositor could not apply the negotiated HDR mode"
			);
			return Err(());
		}
		self.video_handle.reconfigure(context.clone(), generation).await?;
		self.video_context = context;
		Ok(())
	}

	pub(crate) async fn reconfigure_audio(
		&mut self,
		context: AudioStreamContext,
		generation: AuthorizationGeneration,
		keys: keys::ActiveKeys,
	) -> Result<(), ()> {
		let reconfigure_capture = self.audio_context.packet_duration_ms != context.packet_duration_ms
			|| self.audio_context.audio_config.channels != context.audio_config.channels;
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
