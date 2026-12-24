//! Desktop Mode records the guard-owned sink through the user's PipeWire.
//! The guard journals and redirects desktop playback; this worker only receives
//! samples and passes them to the existing Opus packet clock. Audio failures
//! stop the session so cleanup restores the saved destinations.
//!
//! Periods enter a buffer bounded to [`packet_buffer::MAX_BUFFERED_PACKETS`]. Each packet tick
//! drains it, padding with silence when the desktop is quiet; excess packets
//! are dropped oldest first to prevent accumulated latency.
//!
//! With the microphone on, the same PipeWire connection also offers a
//! "Pyroshine client microphone" source node that plays the client's
//! microphone for as long as the session runs. It is not made the default
//! source: the desktop's own choice stays untouched (and nothing needs
//! restoring); applications select it like any other microphone. PipeWire
//! removes the node with the connection, also when the server dies.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;

use super::interval_timer::IntervalTimer;
use super::microphone::MicrophoneFeed;
use super::pipewire::{Connection, MicrophoneIdentity, MicrophoneSource};
use super::{AudioChannels, AudioFrame, AudioReconfigure, CAPTURE_SAMPLE_RATE};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;

mod capture;
mod packet_buffer;

use self::capture::Capture;
use self::packet_buffer::PacketBuffer;

/// How often the buffer's counters are logged.
const REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// The desktop audio capture of a Desktop Mode session, and what it needs from
/// the stream it serves.
pub(super) struct DesktopAudio {
	/// The desktop's PipeWire; its default one if `None`.
	pub remote: Option<String>,
	/// False streams silence (`[desktop] audio = false`).
	pub capture: bool,
	/// The sink to record; the default one if `None`.
	pub sink: Option<String>,
	pub channels: AudioChannels,
	pub packet_duration_ms: u32,
	pub generation: AuthorizationGeneration,
	pub frame_tx: super::AudioFrameSender,
	/// Frames the encoder is done with.
	pub frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	pub reconfigure_rx: crossbeam_channel::Receiver<AudioReconfigure>,
	/// The client's microphone, offered to the desktop as a source.
	pub microphone: Option<MicrophoneFeed>,
}

impl DesktopAudio {
	/// Start capturing on the `desktop-audio` thread.
	pub fn spawn(self, stop: ShutdownManager<SessionShutdownReason>) -> std::io::Result<()> {
		crate::session::negotiation::validate_audio_packet_duration(self.packet_duration_ms)
			.map_err(std::io::Error::other)?;
		// The session's audio source, like Game Mode's own server.
		let worker =
			WorkerGuard::register(&stop, SessionShutdownReason::AudioServerStopped).map_err(std::io::Error::other)?;
		std::thread::Builder::new()
			.name("desktop-audio".into())
			.spawn(move || {
				let _worker = worker;
				match DesktopAudioThread::open(self) {
					Ok(thread) => thread.run(&stop),
					Err(error) => tracing::error!(%error, "Desktop audio could not be captured"),
				}
			})?;
		Ok(())
	}

	fn packet_frames(&self) -> usize {
		packet_frames(self.packet_duration_ms)
	}

	fn packet_interval(&self) -> Duration {
		Duration::from_millis(u64::from(self.packet_duration_ms))
	}
}

fn packet_frames(packet_duration_ms: u32) -> usize {
	(CAPTURE_SAMPLE_RATE / (1000 / packet_duration_ms)) as usize
}

struct DesktopAudioThread {
	// Dropped before the connection they belong to.
	capture: Option<Capture>,
	_microphone: Option<MicrophoneSource>,
	pipewire: Option<Connection>,
	config: DesktopAudio,
	clock: IntervalTimer,
	/// Paces silence while nothing is captured.
	silence: PacketBuffer,
	spare: Option<AudioFrame>,
	/// The desktop played something since the start.
	heard: bool,
	epoch: Instant,
	last_report: Instant,
}

impl DesktopAudioThread {
	/// Fails when the desktop's audio was asked for and cannot be captured. A
	/// microphone that cannot be offered costs only the microphone.
	fn open(mut config: DesktopAudio) -> Result<Self, String> {
		let mut clock = IntervalTimer::new().map_err(|error| format!("no clock: {error}"))?;
		clock
			.set_interval(config.packet_interval())
			.map_err(|error| format!("no clock: {error}"))?;
		let microphone = config.microphone.take();
		let pipewire = if config.capture || microphone.is_some() {
			match Connection::connect(config.remote.take()) {
				Ok(pipewire) => Some(pipewire),
				Err(error) if config.capture => return Err(format!("cannot reach the desktop's PipeWire: {error}")),
				Err(error) => {
					tracing::warn!(%error, "The microphone is unavailable in Desktop Mode");
					None
				},
			}
		} else {
			None
		};
		let microphone = pipewire.as_ref().zip(microphone).and_then(|(pipewire, feed)| {
			let identity = MicrophoneIdentity {
				node_name: "pyroshine.microphone",
				priority: None,
			};
			MicrophoneSource::new(pipewire.core.clone(), identity, feed)
				.inspect(|_| tracing::info!("Offering the client's microphone as a PipeWire source"))
				.inspect_err(|error| tracing::warn!(%error, "The microphone is unavailable in Desktop Mode"))
				.ok()
		});
		let capture = match &pipewire {
			Some(pipewire) if config.capture => Some(
				Capture::new(
					pipewire.core.clone(),
					config.channels,
					config.packet_frames(),
					config.sink.as_deref(),
				)
				.map_err(|error| format!("cannot record the desktop's sound: {error}"))?,
			),
			_ => None,
		};
		if capture.is_some() {
			tracing::info!(
				channels = config.channels as u8,
				packet_duration_ms = config.packet_duration_ms,
				"Capturing the desktop's audio output"
			);
		}
		Ok(Self {
			capture,
			_microphone: microphone,
			pipewire,
			clock,
			silence: PacketBuffer::new(config.channels, config.packet_frames()),
			spare: None,
			heard: false,
			epoch: Instant::now(),
			last_report: Instant::now(),
			config,
		})
	}

	fn run(mut self, stop: &ShutdownManager<SessionShutdownReason>) {
		while !stop.is_shutdown_triggered() && !self.capture.as_ref().is_some_and(Capture::failed) {
			while let Ok(request) = self.config.reconfigure_rx.try_recv() {
				self.reconfigure(request);
			}
			for _ in 0..self.wait_for_ticks() {
				if !self.send_packet() {
					return;
				}
			}
			self.report();
		}
	}

	fn reconfigure(&mut self, request: AudioReconfigure) {
		let config = &mut self.config;
		if request.reconfigure_capture
			&& (request.channels != config.channels || request.packet_duration_ms != config.packet_duration_ms)
		{
			config.channels = request.channels;
			config.packet_duration_ms = request.packet_duration_ms;
			let _ = self.clock.set_interval(config.packet_interval());
			// A new format needs a new stream; PipeWire converts the sink's layout.
			drop(self.capture.take());
			self.capture = self.pipewire.as_ref().filter(|_| config.capture).and_then(|pipewire| {
				Capture::new(
					pipewire.core.clone(),
					config.channels,
					config.packet_frames(),
					config.sink.as_deref(),
				)
				.inspect_err(|error| tracing::warn!(%error, "Desktop audio reconfiguration failed; streaming silence"))
				.ok()
			});
			self.silence = PacketBuffer::new(config.channels, config.packet_frames());
			tracing::info!(
				channels = config.channels as u8,
				packet_duration_ms = config.packet_duration_ms,
				"Reconfigured desktop audio capture"
			);
		} else if let Some(capture) = &self.capture {
			// A new epoch starts without audio from the previous one.
			capture.buffer.borrow_mut().clear();
		}
		config.generation = request.generation;
		let _ = request.applied.send(Ok(()));
	}

	/// Serve PipeWire until packets are due, or for a short while.
	fn wait_for_ticks(&mut self) -> u64 {
		let readable = |fd| libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		};
		// poll ignores a negative descriptor.
		let mut fds = [
			readable(self.clock.as_raw_fd()),
			readable(self.pipewire.as_ref().map_or(-1, Connection::fd)),
		];
		// SAFETY: valid pollfd array for the call.
		let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 50) };
		if ready <= 0 {
			return 0;
		}
		if fds[1].revents & libc::POLLIN != 0
			&& let Some(pipewire) = &self.pipewire
		{
			pipewire.dispatch();
		}
		if fds[0].revents & libc::POLLIN == 0 {
			return 0;
		}
		self.clock.read().unwrap_or(1).max(1)
	}

	/// Hand one packet's samples to the encoder. False when the encoder is gone.
	fn send_packet(&mut self) -> bool {
		let mut frame = self
			.spare
			.take()
			.or_else(|| self.config.frame_recycle_rx.try_recv().ok())
			.unwrap_or_else(|| AudioFrame {
				buf: Vec::new(),
				generation: self.config.generation,
				capture_ts_ms: 0,
			});
		match &self.capture {
			Some(capture) => capture.buffer.borrow_mut().pop(&mut frame.buf),
			None => self.silence.pop(&mut frame.buf),
		}
		if !self.heard && frame.buf.iter().any(|&sample| sample != 0.0) {
			self.heard = true;
			let peak = frame.buf.iter().fold(0.0f32, |peak, &s| peak.max(s.abs()));
			tracing::info!(peak, "Desktop audio is playing");
		}
		frame.generation = self.config.generation;
		frame.capture_ts_ms = self.epoch.elapsed().as_millis() as u64;
		match self.config.frame_tx.try_send(frame) {
			Ok(()) => true,
			Err(crossbeam_channel::TrySendError::Full(frame)) => {
				self.spare = Some(frame);
				true
			},
			Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
		}
	}

	fn report(&mut self) {
		if self.last_report.elapsed() >= REPORT_INTERVAL
			&& let Some(capture) = &self.capture
		{
			let buffer = capture.buffer.borrow();
			tracing::debug!(
				dropped = buffer.dropped,
				underruns = buffer.underruns,
				"Desktop audio capture"
			);
			self.last_report = Instant::now();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn packets_hold_their_duration() {
		assert_eq!(packet_frames(5), 240);
		assert_eq!(packet_frames(10), 480);
	}
}
