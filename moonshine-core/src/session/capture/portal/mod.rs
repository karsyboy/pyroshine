//! Managed Desktop Mode capture. The desktop guard owns native outputs,
//! topology and audio routing; this worker receives their PipeWire DMA-BUFs
//! directly and routes input through a separately authorized portal session.

pub(crate) mod dbus;
pub(crate) mod desktop;
pub(crate) mod device;
pub(crate) mod input;
mod ledger;
pub mod metrics;
mod pacer;
pub mod probe;
pub(crate) mod readiness;
pub(crate) mod stream;
pub(crate) mod sync;
pub(crate) mod token;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_shutdown::ShutdownManager;

use super::admission::{CaptureReceiver, CaptureSender, capture_channel};
use super::input::CaptureInputEvent;
use super::{CaptureEndpoints, OutputMode};
use crate::session::error::StreamError;
use crate::session::failure::{SessionFailure, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;

mod capture_loop;
mod config;
mod connection;
mod failure;
mod negotiate;
mod setup;
mod watcher;

use self::capture_loop::{CaptureIo, run};
pub use self::config::DesktopConfig;
pub(crate) use self::config::{Consent, DesktopReady, DesktopVideoCapabilities, PortalCaptureConfig};
#[cfg(test)]
pub(crate) use self::connection::Connection;
use self::failure::{FailureSlot, capture_failure};
#[cfg(test)]
pub(crate) use self::negotiate::wait_format;

/// Readiness deadline of the capture thread: consent, then the stream.
const READY_TIMEOUT: Duration = Duration::from_secs(55);

/// State the capture thread shares with the session for reconfiguration.
#[derive(Debug)]
struct Live {
	/// Current captured size; follows output mode changes.
	size: Mutex<(u32, u32)>,
	/// How the stream presents the output, for input mapping.
	view: Arc<input::StreamView>,
	takeover: Mutex<Takeover>,
	changes: calloop::channel::Sender<ModeChange>,
	diagnostics: Mutex<Option<metrics::CaptureReport>>,
}

/// A matching output mode is not a no-op until the guard has committed it.
#[derive(Debug, Clone, Copy)]
struct Takeover {
	mode: crate::desktop::Mode,
	committed: bool,
}

impl Takeover {
	fn needs_apply(self, mode: crate::desktop::Mode) -> bool {
		!self.committed || self.mode != mode
	}
}

#[derive(Debug)]
struct ModeChange {
	mode: crate::desktop::Mode,
	done: tokio::sync::oneshot::Sender<Result<bool, ()>>,
}

/// Desktop Mode before it runs.
pub(crate) struct PortalCapture {
	config: PortalCaptureConfig,
	stop: ShutdownManager<SessionShutdownReason>,
	cause: StopCauseSlot,
	frame_tx: CaptureSender,
	input_rx: calloop::channel::Channel<CaptureInputEvent>,
}

/// A running Desktop Mode capture.
pub(crate) struct LaunchedPortal {
	ready: DesktopReady,
	live: Arc<Live>,
	/// The encoder letterboxes a scaled output (conventional codecs); PyroWave
	/// stretches it.
	fit: bool,
}

impl PortalCapture {
	pub(crate) fn new(
		config: PortalCaptureConfig,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
	) -> (Self, CaptureEndpoints) {
		let (frame_tx, frames): (CaptureSender, CaptureReceiver) = capture_channel();
		let (input, input_rx) = calloop::channel::channel();
		(
			Self {
				config,
				stop,
				cause,
				frame_tx,
				input_rx,
			},
			CaptureEndpoints {
				frames,
				input,
				phase_lock: None,
				cursor: None,
				clipboard: None,
			},
		)
	}

	/// Start the portal session and the stream; blocks until frames flow or
	/// the start failed (including an unanswered consent dialog).
	pub(crate) fn launch(self) -> Result<LaunchedPortal, SessionFailure> {
		let Self {
			config,
			stop,
			cause,
			frame_tx,
			input_rx,
		} = self;
		let failure: FailureSlot = Arc::default();
		let (changes, mode_rx) = calloop::channel::channel();
		let live = Arc::new(Live {
			size: Mutex::new((0, 0)),
			view: Arc::default(),
			takeover: Mutex::new(Takeover {
				mode: crate::desktop::Mode {
					width: config.resolution.0,
					height: config.resolution.1,
					refresh_millihertz: config.refresh_rate.saturating_mul(1000),
				},
				committed: false,
			}),
			changes,
			diagnostics: Mutex::new(None),
		});
		let thread_failure = failure.clone();
		let thread_live = live.clone();
		let thread_stop = stop.clone();
		let hold = frame_tx.context_hold();
		let ready = super::start_capture_thread(
			"desktop-capture",
			&stop,
			SessionShutdownReason::DesktopCaptureStopped,
			hold,
			READY_TIMEOUT,
			move |ready_tx| {
				let io = CaptureIo {
					frames: frame_tx,
					input: input_rx,
					modes: mode_rx,
					live: thread_live,
					stop: thread_stop,
					cause,
				};
				run(config, io, ready_tx).map_err(|failure| {
					tracing::error!(code = failure.code, "Desktop capture failed: {}", failure.message);
					let message = failure.message.clone();
					let _ = thread_failure.set(failure);
					message
				})
			},
		)
		.map_err(|message| {
			failure.get().cloned().unwrap_or_else(|| {
				capture_failure(
					"desktop_capture_failed",
					format!("Desktop capture could not start: {message}."),
				)
			})
		})?;
		Ok(LaunchedPortal { ready, live, fit: true })
	}
}

impl LaunchedPortal {
	pub(crate) fn diagnostics(&self) -> Option<metrics::CaptureReport> {
		self.live.diagnostics.lock().unwrap_or_else(|e| e.into_inner()).clone()
	}
	pub(crate) fn ready(&self) -> &DesktopReady {
		&self.ready
	}

	/// Whether the stream's encoder keeps the output's aspect ratio when it
	/// scales it; set before [`Self::reconfigure`] for each negotiated stream.
	pub(crate) fn set_scaling_fit(&mut self, fit: bool) {
		self.fit = fit;
		self.live.view.set_fit(fit);
	}

	/// Reconfigure the owned native output, never simulate a mode with scaling.
	/// The managed output is always SDR, so a request for HDR yields SDR (the
	/// returned effective state) rather than failing the stream.
	pub(crate) async fn reconfigure(&mut self, mode: OutputMode) -> Result<bool, StreamError> {
		let mode = crate::desktop::Mode {
			width: mode.width,
			height: mode.height,
			refresh_millihertz: mode.refresh_rate.saturating_mul(1000),
		};
		// Set the negotiated input mapping even for a same-mode PLAY.
		self.live.view.set(mode.width, mode.height, self.fit);
		if !self
			.live
			.takeover
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.needs_apply(mode)
		{
			return Ok(false);
		}
		let (done, waiting) = tokio::sync::oneshot::channel();
		self.live
			.changes
			.send(ModeChange { mode, done })
			.map_err(|_| StreamError::OutputMode)?;
		match tokio::time::timeout(Duration::from_secs(20), waiting).await {
			Ok(Ok(Ok(hdr))) => Ok(hdr),
			// Refused, abandoned or not answered in time.
			_ => Err(StreamError::OutputMode),
		}
	}
}

#[cfg(test)]
mod takeover_tests {
	use super::*;
	use std::time::Instant;

	/// Uses real portal input, native output takeover and PipeWire capture.
	/// Sends no keyboard, pointer or touch events.
	#[test]
	#[ignore = "requires explicit desktop takeover opt-in, a saved input grant and an unlocked KDE desktop"]
	fn managed_takeover_keeps_input_across_output_changes() {
		assert_eq!(std::env::var("MOONSHINE_TEST_TAKEOVER").as_deref(), Ok("1"));
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let path = token::default_path().expect("Input token directory");
		assert!(token::load(&path).is_some(), "Authorize remote input before this test");
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let cause = StopCauseSlot::default();
		let (capture, endpoints) = PortalCapture::new(
			PortalCaptureConfig {
				desktop: DesktopConfig {
					enabled: true,
					input: true,
					audio: false,
					..Default::default()
				},
				conversion_queue: None,
				defer_takeover: true,
				client_identity: None,
				restore_token: Some(path),
				resolution: (2880, 1920),
				diagnostics: true,
				implicit_sync: false,
				refresh_rate: 60,
			},
			stop.clone(),
			cause.clone(),
		);
		let mut launched = capture.launch();
		let result = match &mut launched {
			Ok(launched) => (|| -> Result<(), String> {
				let status = crate::desktop::status()?;
				if status.phase != "preparing" {
					return Err(format!(
						"Expected prepared output before first PLAY, got {}",
						status.phase
					));
				}
				// Even an unchanged initial mode must commit the prepared output.
				runtime
					.block_on(launched.reconfigure(OutputMode {
						output_luminance: None,
						auto_hdr_output: None,
						width: 2880,
						height: 1920,
						refresh_rate: 60,
						hdr: false,
						capture_pacing: super::super::CapturePacing::Fixed,
					}))
					.map_err(|_| "First PLAY did not commit the prepared desktop")?;
				if crate::desktop::status()?.phase != "active" {
					return Err("First PLAY did not activate the guard".into());
				}
				let start = Instant::now();
				let mut frames = 0;
				while start.elapsed() < Duration::from_secs(5) && !stop.is_shutdown_triggered() {
					if let Ok(mut frame) = endpoints.frames.recv_timeout_if(Duration::from_millis(100), true) {
						frame.consumed.store(true, std::sync::atomic::Ordering::Release);
						drop(frame.capture_credit.take());
						frames += 1;
					}
				}
				eprintln!(
					"desktop-takeover: {frames} frames across {:.2}s",
					start.elapsed().as_secs_f64()
				);
				if stop.is_shutdown_triggered() {
					return Err(format!("Capture stopped during takeover: {:?}", cause.get()));
				}
				if frames == 0 {
					return Err("No capture frames arrived".into());
				}
				// Same-mode reconnect retains the producer but resets admission.
				// Stop requesting captures long enough for outstanding buffers to
				// drain, then require pixels without input or another output change.
				for cycle in 0..12 {
					std::thread::sleep(Duration::from_millis(250));
					let report = launched.diagnostics().ok_or("Capture diagnostics missing")?;
					if !report.request_driven && report.pending != 1 {
						return Err(format!("Paused producer lost its latest picture: {report:?}"));
					}
					endpoints.frames.reset();
					let resumed_at = Instant::now();
					let mut frame = endpoints
						.frames
						.recv_timeout_if(Duration::from_millis(500), true)
						.map_err(|e| format!("Same-mode reconnect {cycle} produced no frame: {e}"))?;
					eprintln!(
						"desktop-reconnect: cycle={cycle} first_frame_us={}",
						resumed_at.elapsed().as_micros()
					);
					frame.consumed.store(true, std::sync::atomic::Ordering::Release);
					drop(frame.capture_credit.take());
				}
				// Simulate a consumer holding a read across replacement. The old
				// stream must wait for consumption before its producer can retire.
				for (width, height, refresh_rate) in [(2880, 1920, 120), (1920, 1080, 60), (1920, 1080, 60)] {
					let mut held = endpoints
						.frames
						.recv_timeout_if(Duration::from_secs(2), true)
						.map_err(|e| e.to_string())?;
					let consumed = held.consumed.clone();
					drop(held.capture_credit.take());
					let release = std::thread::spawn(move || {
						std::thread::sleep(Duration::from_millis(100));
						consumed.store(true, std::sync::atomic::Ordering::Release);
					});
					let configured = runtime.block_on(launched.reconfigure(OutputMode {
						output_luminance: None,
						auto_hdr_output: None,
						width,
						height,
						refresh_rate,
						hdr: false,
						capture_pacing: super::super::CapturePacing::Fixed,
					}));
					release.join().map_err(|_| "Reader release panicked")?;
					configured.map_err(|_| "Desktop replacement failed")?;
					drop(held);
					let mut frame = endpoints
						.frames
						.recv_timeout_if(Duration::from_secs(2), true)
						.map_err(|e| e.to_string())?;
					let dimensions = (frame.width, frame.height);
					frame.consumed.store(true, std::sync::atomic::Ordering::Release);
					drop(frame.capture_credit.take());
					if dimensions != (width, height) {
						return Err(format!("Replacement published stale geometry: {dimensions:?}"));
					}
				}
				Ok(())
			})(),
			Err(error) => Err(error.client_message()),
		};
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		drop(launched);
		drop(endpoints);
		let deadline = Instant::now() + Duration::from_secs(15);
		while !stop.is_shutdown_completed() && Instant::now() < deadline {
			std::thread::sleep(Duration::from_millis(20));
		}
		assert!(stop.is_shutdown_completed(), "Capture worker cleanup did not complete");
		assert_eq!(crate::desktop::cleanup_complete(), Ok(()));
		assert_eq!(
			result,
			Ok(()),
			"Capture failure: {:?}; stop: {:?}",
			cause.get(),
			stop.shutdown_reason()
		);
	}
}
