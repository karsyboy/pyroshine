use std::net::IpAddr;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use manager::SessionShutdownReason;
use tokio::sync::watch;

use crate::session::stream::audio::AudioChannels;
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

use self::application::Application;
use self::application::ApplicationConfig;
use self::application::ApplicationContext;
use self::application::SessionMode;
use self::capture::frame::HdrModeState;
use self::capture::{CaptureBackend, CapturePacing, CaptureSettings, CaptureSource, LiveCapture};
use self::failure::{SessionFailure, StopCauseSlot};
use self::inhibit::SleepInhibitor;
use self::lifecycle::StartLatch;
use self::manager::{ResumePlan, SessionBackend, StartRequest};
use self::stream::audio::AudioStreamConfig;
use self::stream::control::ControlStreamConfig;
use self::stream::video::VideoStreamConfig;

pub mod application;
mod application_environment;
pub mod authorization;
pub mod browser;
pub(crate) mod capture;
pub mod compositor;
pub mod failure;
pub mod frame_limit;
pub mod inhibit;
pub mod keys;
pub(crate) mod lifecycle;
pub mod manager;
pub(crate) mod negotiation;
pub(crate) mod status;
pub(crate) mod steam_game;
pub(crate) mod steam_instance;
pub mod stream;

/// Timeout in seconds for the HTTP launch endpoint to wait for the session to launch.
///
/// The launch itself is owned by the session manager, not the HTTP request:
/// when this expires the handler stops the session, which cancels the launch
/// and awaits its registered sandbox lifecycle. This is the aggregate launch
/// wait for HTTP/browser, not the per-command or early-exit timeout.
pub(crate) const APP_LAUNCH_HTTP_TIMEOUT_SECS: u64 = 60;

/// Fixed name of the application's transient user-systemd unit. Only one
/// session exists at a time, and a replacement cannot launch until the previous
/// session's teardown has stopped this unit.
const APPLICATION_UNIT_NAME: &str = "moonshine-session.service";

/// The unit name a process uses when `MOONSHINE_APPLICATION_UNIT` is unset;
/// see [`use_default_application_unit`].
static DEFAULT_UNIT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Make `name` this process's application unit when `MOONSHINE_APPLICATION_UNIT`
/// does not name one. A second session manager on the account (the benchmark)
/// calls this before its first session: starting a session stops a leftover
/// unit of the same name and replaces the PulseAudio socket, which would end a
/// live server's session. Returns false (and changes nothing) for an invalid
/// name, or once the name is in use.
pub fn use_default_application_unit(name: &'static str) -> bool {
	valid_application_unit_name(name) && DEFAULT_UNIT.set(name).is_ok()
}

/// The application unit name: `moonshine-session.service`, the process's
/// default (see [`use_default_application_unit`]), or
/// `MOONSHINE_APPLICATION_UNIT` for a benchmark or test instance that must not
/// replace a live service's session on the same account. An invalid override
/// is ignored with a warning.
pub fn application_unit_name() -> &'static str {
	static NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
	NAME.get_or_init(|| {
		let default = *DEFAULT_UNIT.get_or_init(|| APPLICATION_UNIT_NAME);
		match std::env::var("MOONSHINE_APPLICATION_UNIT") {
			Ok(name) if valid_application_unit_name(&name) => Box::leak(name.into_boxed_str()),
			Ok(name) => {
				tracing::warn!(name, "Ignoring invalid MOONSHINE_APPLICATION_UNIT");
				default
			},
			Err(_) => default,
		}
	})
}

/// Whether this process's application lifecycle (see [`application_unit_name`]) is still owned,
/// including preparation, teardown and failed cleanup.
pub fn application_running() -> bool {
	crate::sandbox::is_running(application_unit_name())
}

/// The `$XDG_RUNTIME_DIR` subdirectory of the sessions' PulseAudio socket:
/// `moonshine` for the server's unit, else the application unit's stem, so a
/// benchmark or test instance does not replace the server's socket.
pub fn pulse_runtime_subdir() -> &'static str {
	pulse_subdir_for(application_unit_name())
}

fn pulse_subdir_for(unit: &str) -> &str {
	if unit == APPLICATION_UNIT_NAME {
		return "moonshine";
	}
	unit.strip_suffix(".service").unwrap_or(unit)
}

fn valid_application_unit_name(name: &str) -> bool {
	name.strip_suffix(".service").is_some_and(|stem| {
		!stem.is_empty()
			&& stem.len() <= 200
			&& stem
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
	})
}

pub use self::capture::portal::probe as desktop_probe;
pub use self::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};

pub(crate) type SessionKeysReceiver = watch::Receiver<keys::ActiveKeys>;
pub(crate) type SessionKeysSender = watch::Sender<keys::ActiveKeys>;
pub(crate) type AuthorizationReceiver = watch::Receiver<authorization::StreamAuthorization>;

/// Session keys — validated keys from launch, then the manager-published watch.
#[derive(Clone, Debug)]
pub enum SessionKeys {
	Keys(SessionKeyData),
	Rx(SessionKeysReceiver),
}

impl SessionKeys {
	pub(crate) fn clone_rx(&self) -> Option<SessionKeysReceiver> {
		match self {
			Self::Rx(rx) => Some(rx.clone()),
			_ => None,
		}
	}
}

/// Additional metadata from the original application launch, used only for
/// the application environment. It never participates in stream negotiation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchMetadata {
	/// Catalog key, empty for an application launched without a catalog.
	pub application_key: String,
	/// Catalog source (`manual` or the scanner kind); empty for local tools.
	pub application_source: String,
	/// Launcher-native ID, empty for manual applications and local tools.
	pub application_native_id: String,
	/// Operator-assigned name of the authenticated client, if available.
	pub client_name: String,
	/// Requested gamepad mask, in Sunshine's signed 32-bit representation.
	pub gcmap: i32,
	/// Client requests only: these do not enable host audio or game optimization.
	pub host_audio: bool,
	pub enable_sops: bool,
	/// Original opaque surround parameters, not used to configure audio.
	pub surround_params: String,
	/// Original browser HDR preference before capability-based negotiation.
	/// Other launch paths use `SessionContext::hdr_mode` (or `hdr`).
	pub requested_hdr: Option<bool>,
}

impl LaunchMetadata {
	/// Copy identity from the same immutable catalog entry as the application.
	pub(crate) fn set_application(&mut self, entry: &crate::app_scanner::CatalogEntry) {
		use crate::app_scanner::Origin;
		self.application_key.clone_from(&entry.key);
		match &entry.origin {
			Origin::Manual { .. } => {
				self.application_source = "manual".into();
				self.application_native_id.clear();
			},
			Origin::Discovered { kind, native_id, .. } => {
				self.application_source = kind.id().into();
				self.application_native_id.clone_from(native_id);
			},
		}
	}
}

/// Context for a session.
///
/// This is created at launch time and contains all the information about the session
/// that is needed to start the compositor, application, and streams.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SessionContext {
	/// Application to launch.
	pub application: ApplicationConfig,

	/// ID of the application as reported to the client.
	pub application_id: i32,

	/// Application and client metadata captured at the original launch.
	pub launch_metadata: LaunchMetadata,

	/// Resolution of the video stream (width, height).
	pub resolution: (u32, u32),

	/// Refresh rate of the video stream (in Hz).
	pub refresh_rate: u32,

	/// Encryption keys for encoding traffic.
	pub keys: SessionKeys,

	/// Audio channel count (2, 6, or 8).
	pub audio_channels: AudioChannels,

	/// Audio channel mask.
	pub audio_channel_mask: u32,

	/// If true, the compositor will be launched with HDR support.
	pub hdr: bool,

	/// The launch's `hdrMode`, when it sent one. Moonlight clients send
	/// `hdrMode=1` for HDR and nothing otherwise; an explicit `hdrMode=0` is how
	/// Sunshine-family clients (Nightjar) ask for 10-bit SDR alongside an
	/// ANNOUNCE `dynamicRangeMode=1`, which alone means 10-bit (see `rtsp`).
	pub hdr_mode: Option<bool>,

	/// Address of the paired client that authenticated the original launch.
	/// The current launch/resume client is owned by `StreamAuthorization`;
	/// this launch metadata does not change when the retained session resumes.
	pub client_ip: IpAddr,
	/// Verified TLS certificate fingerprint for per-client desktop preferences.
	/// Absent for local tools; never derived from a request's uniqueid or IP.
	pub client_identity: Option<String>,

	/// The launching client asked for VRR presentation (`clientVrrRequested`).
	/// Carried by its authorization generation, like a resume's request.
	pub vrr_requested: bool,

	/// The browser that launched the session from the web interface, instead of a network
	/// client (see `session::browser`). Carried by its authorization generation.
	pub browser: Option<std::sync::Arc<browser::BrowserEndpoint>>,
}

/// Session-level values carried by the authenticated HTTP `/resume` request.
/// RTSP ANNOUNCE remains authoritative for encoded stream properties; these
/// values are retained to drive and diagnose compositor/capture changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResumeRequest {
	pub client_identity: Option<String>,
	pub resolution: Option<(u32, u32)>,
	pub refresh_rate: Option<u32>,
	pub hdr: Option<bool>,
	pub audio_channels: Option<AudioChannels>,
	pub audio_channel_mask: Option<u32>,
	/// `clientVrrRequested`; absent means not requested by this client.
	pub vrr_requested: bool,
	/// A browser resumes the session from the web interface.
	pub browser: Option<std::sync::Arc<browser::BrowserEndpoint>>,
}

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
	pub(crate) async fn reset_video_stream(&self, generation: u64) -> Result<(), ()> {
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
		generation: u64,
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
		generation: u64,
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

#[cfg(test)]
mod unit_name_tests {
	#[test]
	fn application_unit_override_must_be_a_plain_service_name() {
		for name in ["moonshine-session.service", "moonshine-bench_2.service"] {
			assert!(super::valid_application_unit_name(name), "{name}");
		}
		for name in [
			".service",
			"moonshine-session",
			"a/b.service",
			"x y.service",
			"unit.socket",
			"",
		] {
			assert!(!super::valid_application_unit_name(name), "{name}");
		}
	}
	#[test]
	fn other_units_get_their_own_pulse_directory() {
		assert_eq!(super::pulse_subdir_for("moonshine-session.service"), "moonshine");
		assert_eq!(super::pulse_subdir_for("moonshine-bench.service"), "moonshine-bench");
	}
}
