//! Starts the compositor thread and reconfigures the running compositor.

use crate::session::SessionContext;
use crate::session::error::StreamError;
use async_shutdown::ShutdownManager;
use std::sync::mpsc;
// The shared capture contract this backend produces; submodules reach it as
// `super::super::frame` and `super::super::admission`.
use super::admission::{CaptureSender, capture_channel};
use crate::session::capture::clipboard::{Clipboard, ClipboardRequest, Copied};
use crate::session::capture::cursor::{CursorEndpoint, CursorView, SeparationId};
use crate::session::capture::input::CaptureInputEvent;
use crate::session::capture::phase_lock::PhaseLockUpdate;
use crate::session::capture::{ApplicationDisplay, CaptureCapabilities, CapturePacing, OutputMode};
use crate::session::display_luminance::DisplayLuminance;
use crate::session::display_scale::{DisplayScale, ScaleError, ScalePeer};
use crate::session::manager::SessionShutdownReason;

use super::config::CompositorConfig;
use super::event_loop::run_compositor;

/// Why the compositor could not start.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StartError {
	#[error("no X display number is free")]
	NoDisplay,
	#[error("{0}")]
	Other(String),
}

impl From<String> for StartError {
	fn from(message: String) -> Self {
		Self::Other(message)
	}
}

/// Runtime context derived from the client's session request.
pub(crate) struct CompositorContext {
	pub width: u32,
	pub height: u32,
	pub refresh_rate: u32,
	pub hdr: bool,
	/// How bright the client's HDR display is, when it knows.
	pub display_luminance: Option<DisplayLuminance>,
	pub output_luminance: Option<moonshine_management::dto::ResolvedLuminance>,
	pub auto_hdr: crate::session::auto_hdr::AutoHdrConfig,
	pub auto_hdr_game_executable: Option<String>,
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

pub(super) enum CompositorReconfigure {
	Mode {
		mode: OutputMode,
		applied: tokio::sync::oneshot::Sender<Result<bool, String>>,
	},
	Scale {
		peer: ScalePeer,
		percent: Option<u16>,
		applied: tokio::sync::oneshot::Sender<Result<DisplayScale, ScaleError>>,
	},
	ResetScale(tokio::sync::oneshot::Sender<()>),
}

/// What the session sends the compositor thread while it runs.
pub(super) struct CompositorRequests {
	pub(super) input: calloop::channel::Channel<CaptureInputEvent>,
	pub(super) phase_lock: calloop::channel::Channel<PhaseLockUpdate>,
	pub(super) separate_cursor: calloop::channel::Channel<Option<SeparationId>>,
	pub(super) clipboard: calloop::channel::Channel<ClipboardRequest>,
	pub(super) reconfigure: calloop::channel::Channel<CompositorReconfigure>,
}

/// Producer endpoints handed to the compositor thread at launch.
pub(super) struct CompositorOutputs {
	pub(super) frame_tx: CaptureSender,
	pub(super) ready_tx: mpsc::SyncSender<CompositorReady>,
	pub(super) cursor_tx: tokio::sync::watch::Sender<Option<CursorView>>,
	pub(super) copied_tx: tokio::sync::watch::Sender<Copied>,
	pub(super) foreground_tx: tokio::sync::watch::Sender<Option<crate::session::status::ForegroundApplication>>,
}

/// Unlaunched compositor — holds channel endpoints, can only be launched.
pub(crate) struct Compositor {
	config: CompositorConfig,
	context: CompositorContext,
	stop: ShutdownManager<SessionShutdownReason>,
	frame_tx: CaptureSender,
	cursor_tx: tokio::sync::watch::Sender<Option<CursorView>>,
	copied_tx: tokio::sync::watch::Sender<Copied>,
	foreground_tx: tokio::sync::watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	requests: CompositorRequests,
	reconfigure_tx: calloop::channel::Sender<CompositorReconfigure>,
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
			display_luminance: ctx.options.display_luminance,
			output_luminance: ctx.output_luminance,
			auto_hdr: ctx.application.auto_hdr,
			auto_hdr_game_executable: ctx.application.auto_hdr_game_executable.clone(),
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
		foreground_tx: tokio::sync::watch::Sender<Option<crate::session::status::ForegroundApplication>>,
	) -> (Self, crate::session::capture::CaptureEndpoints) {
		let (frame_tx, frames) = capture_channel();
		let (input, input_rx) = calloop::channel::channel();
		let (phase_lock, phase_lock_rx) = calloop::channel::channel();
		let (separate, separate_cursor) = calloop::channel::channel();
		let (cursor_tx, view) = tokio::sync::watch::channel(None);
		let (clipboard_tx, clipboard) = calloop::channel::channel();
		let (copied_tx, copied) = tokio::sync::watch::channel(Copied::default());
		let (reconfigure_tx, reconfigure_rx) = calloop::channel::channel();

		(
			Self {
				config,
				context,
				stop,
				frame_tx,
				cursor_tx,
				copied_tx,
				foreground_tx,
				requests: CompositorRequests {
					input: input_rx,
					phase_lock: phase_lock_rx,
					separate_cursor,
					clipboard,
					reconfigure: reconfigure_rx,
				},
				reconfigure_tx,
			},
			crate::session::capture::CaptureEndpoints {
				frames,
				input,
				phase_lock: Some(phase_lock),
				cursor: Some(CursorEndpoint { separate, view }),
				clipboard: Some(Clipboard {
					requests: clipboard_tx,
					copied,
				}),
			},
		)
	}

	/// Start the compositor thread and wait for its readiness. The error
	/// describes why it could not start, for the operator.
	pub fn launch(self) -> Result<LaunchedCompositor, StartError> {
		let Self {
			config,
			context,
			stop,
			frame_tx,
			cursor_tx,
			copied_tx,
			foreground_tx,
			requests,
			reconfigure_tx,
		} = self;

		// The launch output has no client epoch yet; PLAY applies its pacing.
		let requested = OutputMode {
			width: context.width,
			height: context.height,
			refresh_rate: context.refresh_rate,
			hdr: context.hdr,
			output_luminance: context.output_luminance,
			auto_hdr_output: None,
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
		let no_display = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let thread_no_display = no_display.clone();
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
					cursor_tx,
					copied_tx,
					foreground_tx,
				};
				run_compositor(config, context, outputs, requests, thread_scaling_fit, thread_stop).map_err(|error| {
					tracing::error!("Compositor failed: {error}");
					thread_no_display.store(error == StartError::NoDisplay, std::sync::atomic::Ordering::Release);
					error.to_string()
				})
			},
		)
		.map_err(|message| match no_display.load(std::sync::atomic::Ordering::Acquire) {
			true => StartError::NoDisplay,
			false => StartError::Other(message),
		})?;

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
	/// An unchanged fixed mode can keep its clock. Variable pacing is
	/// reapplied at PLAY so a new client generation starts with fresh flip
	/// state even when the output size, rate and HDR mode stay the same.
	pub async fn reconfigure(&mut self, mode: OutputMode) -> Result<bool, StreamError> {
		if mode == self.mode && mode.capture_pacing == CapturePacing::Fixed {
			tracing::debug!(?mode, "Reconnect keeps the live compositor output mode");
			return Ok(self.mode.hdr);
		}
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reconfigure_tx
			.send(CompositorReconfigure::Mode { mode, applied })
			.map_err(|_| StreamError::OutputMode)?;
		let hdr = waiting.await.map_err(|_| StreamError::OutputMode)?.map_err(|error| {
			tracing::warn!(%error, "Compositor reconfiguration failed");
			StreamError::OutputMode
		})?;
		self.mode = OutputMode { hdr, ..mode };
		Ok(hdr)
	}

	pub(crate) fn request_scale(
		&self,
		peer: ScalePeer,
		percent: Option<u16>,
	) -> Result<tokio::sync::oneshot::Receiver<Result<DisplayScale, ScaleError>>, ScaleError> {
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reconfigure_tx
			.send(CompositorReconfigure::Scale { peer, percent, applied })
			.map_err(|_| ScaleError::Stopped)?;
		Ok(waiting)
	}

	pub(crate) async fn reset_scale(&self) -> Result<(), StreamError> {
		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.reconfigure_tx
			.send(CompositorReconfigure::ResetScale(applied))
			.map_err(|_| StreamError::OutputMode)?;
		waiting.await.map_err(|_| StreamError::OutputMode)
	}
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
impl LaunchedCompositor {
	/// A handle whose requests arrive at the returned channel.
	fn for_test(mode: OutputMode) -> (Self, calloop::channel::Channel<CompositorReconfigure>) {
		let (reconfigure_tx, requests) = calloop::channel::channel();
		let compositor = Self {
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
		(compositor, requests)
	}

	/// An output in `mode` that takes no other.
	pub(crate) fn refusing_modes_for_test(mode: OutputMode) -> Self {
		Self::for_test(mode).0
	}
}

#[cfg(test)]
mod reconfigure_tests {
	use super::{CapturePacing, LaunchedCompositor, OutputMode};

	#[tokio::test]
	async fn identical_variable_mode_reaches_the_compositor_to_reset_pacing() {
		let mode = OutputMode {
			output_luminance: None,
			auto_hdr_output: None,
			width: 2880,
			height: 1920,
			refresh_rate: 120,
			hdr: false,
			capture_pacing: CapturePacing::Fixed,
		};
		let (mut compositor, requests) = LaunchedCompositor::for_test(mode);
		// A codec/bitrate/chroma-only reconnect keeps the output untouched.
		assert_eq!(compositor.reconfigure(mode).await, Ok(false));
		assert!(requests.try_recv().is_err());

		let responder = std::thread::spawn(move || {
			let mut applied = Vec::new();
			while let Ok(super::CompositorReconfigure::Mode { mode, applied: reply }) = requests.recv() {
				applied.push(mode);
				let _ = reply.send(Ok(mode.hdr));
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
			assert_eq!(compositor.reconfigure(change).await, Ok(change.hdr));
		}
		drop(compositor);
		let mut expected = changes.to_vec();
		expected.push(changes[3]);
		assert_eq!(responder.join().unwrap(), expected);
	}
}
