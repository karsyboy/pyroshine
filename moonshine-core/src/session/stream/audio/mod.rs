use crate::session::error::{StreamError, Worker};
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::audio::pulse_server::PulseServerConfig;
use std::collections::VecDeque;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use strum_macros::Display;
#[cfg(test)]
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::session::authorization::MediaStream;
use crate::session::lifecycle::{StartLatch, StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::ReadableUdpSocket;
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

use self::encoder::AudioEncoder;
use self::pulse_server::{AudioFrame, CAPTURE_SAMPLE_RATE, PulseServer};

/// Bounded `AudioFrame` queue backed by a plain `Mutex` + `Condvar` (no
/// `crossbeam_channel` spin-backoff / `sched_yield` loop). At 200 Hz (5 ms
/// audio ticks), `audio-encode` sleeps directly in futex wait between frames
/// instead of spinning in `Backoff::snooze` and contending on scheduler locks.
struct AudioFrameQueueInner {
	buf: VecDeque<AudioFrame>,
	capacity: usize,
	senders: usize,
	receivers: usize,
	recv_waiters: usize,
	send_waiters: usize,
}

pub(crate) struct AudioFrameSender {
	shared: Arc<(Mutex<AudioFrameQueueInner>, Condvar)>,
}

pub(crate) struct AudioFrameReceiver {
	shared: Arc<(Mutex<AudioFrameQueueInner>, Condvar)>,
}

pub(crate) fn audio_frame_channel(capacity: usize) -> (AudioFrameSender, AudioFrameReceiver) {
	let shared = Arc::new((
		Mutex::new(AudioFrameQueueInner {
			buf: VecDeque::with_capacity(capacity),
			capacity,
			senders: 1,
			receivers: 1,
			recv_waiters: 0,
			send_waiters: 0,
		}),
		Condvar::new(),
	));
	(
		AudioFrameSender {
			shared: Arc::clone(&shared),
		},
		AudioFrameReceiver { shared },
	)
}

impl Clone for AudioFrameSender {
	fn clone(&self) -> Self {
		self.shared.0.lock().unwrap().senders += 1;
		Self {
			shared: Arc::clone(&self.shared),
		}
	}
}

impl Drop for AudioFrameSender {
	fn drop(&mut self) {
		let notify = {
			let mut inner = self.shared.0.lock().unwrap();
			inner.senders -= 1;
			inner.senders == 0
		};
		if notify {
			self.shared.1.notify_all();
		}
	}
}

impl Clone for AudioFrameReceiver {
	fn clone(&self) -> Self {
		self.shared.0.lock().unwrap().receivers += 1;
		Self {
			shared: Arc::clone(&self.shared),
		}
	}
}

impl Drop for AudioFrameReceiver {
	fn drop(&mut self) {
		let notify = {
			let mut inner = self.shared.0.lock().unwrap();
			inner.receivers -= 1;
			inner.receivers == 0
		};
		if notify {
			self.shared.1.notify_all();
		}
	}
}

impl AudioFrameSender {
	pub(crate) fn try_send(&self, frame: AudioFrame) -> Result<(), crossbeam_channel::TrySendError<AudioFrame>> {
		let mut inner = self.shared.0.lock().unwrap();
		if inner.receivers == 0 {
			return Err(crossbeam_channel::TrySendError::Disconnected(frame));
		}
		if inner.buf.len() >= inner.capacity {
			return Err(crossbeam_channel::TrySendError::Full(frame));
		}
		inner.buf.push_back(frame);
		let wake = inner.recv_waiters > 0;
		drop(inner);
		if wake {
			self.shared.1.notify_one();
		}
		Ok(())
	}

	#[cfg(test)]
	pub(crate) fn send(&self, frame: AudioFrame) -> Result<(), crossbeam_channel::SendError<AudioFrame>> {
		let mut inner = self.shared.0.lock().unwrap();
		loop {
			if inner.receivers == 0 {
				return Err(crossbeam_channel::SendError(frame));
			}
			if inner.buf.len() < inner.capacity {
				inner.buf.push_back(frame);
				let wake = inner.recv_waiters > 0;
				drop(inner);
				if wake {
					self.shared.1.notify_one();
				}
				return Ok(());
			}
			inner.send_waiters += 1;
			inner = self.shared.1.wait(inner).unwrap();
			inner.send_waiters -= 1;
		}
	}
}

impl AudioFrameReceiver {
	pub(crate) fn try_recv(&self) -> Result<AudioFrame, crossbeam_channel::TryRecvError> {
		let mut inner = self.shared.0.lock().unwrap();
		if let Some(frame) = inner.buf.pop_front() {
			let wake = inner.send_waiters > 0;
			drop(inner);
			if wake {
				self.shared.1.notify_one();
			}
			return Ok(frame);
		}
		if inner.senders == 0 {
			Err(crossbeam_channel::TryRecvError::Disconnected)
		} else {
			Err(crossbeam_channel::TryRecvError::Empty)
		}
	}

	pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<AudioFrame, crossbeam_channel::RecvTimeoutError> {
		let mut inner = self.shared.0.lock().unwrap();
		if let Some(frame) = inner.buf.pop_front() {
			let wake = inner.send_waiters > 0;
			drop(inner);
			if wake {
				self.shared.1.notify_one();
			}
			return Ok(frame);
		}
		if inner.senders == 0 {
			return Err(crossbeam_channel::RecvTimeoutError::Disconnected);
		}
		let deadline = Instant::now() + timeout;
		loop {
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return Err(crossbeam_channel::RecvTimeoutError::Timeout);
			}
			inner.recv_waiters += 1;
			let (mut next, _) = self.shared.1.wait_timeout(inner, remaining).unwrap();
			next.recv_waiters -= 1;
			inner = next;
			if let Some(frame) = inner.buf.pop_front() {
				let wake = inner.send_waiters > 0;
				drop(inner);
				if wake {
					self.shared.1.notify_one();
				}
				return Ok(frame);
			}
			if inner.senders == 0 {
				return Err(crossbeam_channel::RecvTimeoutError::Disconnected);
			}
		}
	}
}

mod buffer;
mod desktop;
mod encoder;
mod interval_timer;
mod microphone;
mod pulse_server;

/// Configuration for the audio stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioStreamConfig {
	/// Port to use for streaming audio data.
	pub port: u16,

	/// Audio quality for clients that do not request one.
	pub quality: AudioQuality,

	/// Opus encoder complexity, from 0 (lowest CPU use) to 10 (highest quality).
	pub opus_complexity: i32,

	/// Offer clients a microphone stream (Apollo's microphone passthrough)
	/// and play it to applications as the session's microphone.
	pub microphone: bool,

	/// Port to receive the client's microphone on (UDP).
	pub microphone_port: u16,
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			quality: AudioQuality::default(),
			opus_complexity: 10,
			microphone: true,
			microphone_port: 48001,
		}
	}
}

/// Opus bitrate level for the layouts every Moonlight client decodes.
///
/// Stereo and the normal-quality surround layouts keep their stream mapping at
/// every level; Opus packets describe their own size, so any client decodes a
/// higher bitrate without negotiating it. Pyrolight requests a level with
/// `x-moonshine-audio.quality` (the wire value is the variant index). The
/// high-quality surround layouts already use their maximum bitrate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioQuality {
	/// The GameStream bitrates: 96 kbit/s stereo.
	#[default]
	Standard,
	/// 256 kbit/s stereo, about twice the surround bitrate.
	High,
	/// 512 kbit/s stereo, about three times the surround bitrate.
	Maximum,
}

impl AudioQuality {
	/// The highest level, advertised in RTSP DESCRIBE.
	pub(crate) const MAX: Self = Self::Maximum;

	/// The `x-moonshine-audio.quality` wire value.
	pub(crate) fn level(self) -> u32 {
		self as u32
	}

	/// A requested wire level; levels above the highest known one (from a newer
	/// client) select the highest.
	pub(crate) fn from_level(level: u32) -> Self {
		match level {
			0 => Self::Standard,
			1 => Self::High,
			_ => Self::Maximum,
		}
	}

	/// Opus bitrate of a stereo or normal-quality surround layout.
	fn bitrate(self, channels: AudioChannels) -> u32 {
		match (channels, self) {
			(AudioChannels::Stereo, Self::Standard) => OPUS_STEREO.bitrate,
			(AudioChannels::Stereo, Self::High) => 256_000,
			(AudioChannels::Stereo, Self::Maximum) => OPUS_HIGH_STEREO.bitrate,
			(AudioChannels::Surround51, Self::Standard) => OPUS_SURROUND51.bitrate,
			(AudioChannels::Surround51, Self::High) => 512_000,
			(AudioChannels::Surround51, Self::Maximum) => 768_000,
			(AudioChannels::Surround71, Self::Standard) => OPUS_SURROUND71.bitrate,
			(AudioChannels::Surround71, Self::High) => 768_000,
			(AudioChannels::Surround71, Self::Maximum) => 1_024_000,
		}
	}
}

/// Number of audio channels requested by the client.
#[derive(Clone, Copy, Debug, Default, Display, PartialEq, Eq, PartialOrd)]
pub enum AudioChannels {
	#[default]
	Stereo = 2,
	Surround51 = 6,
	Surround71 = 8,
}

impl From<u8> for AudioChannels {
	fn from(value: u8) -> Self {
		match value {
			6 => Self::Surround51,
			8 => Self::Surround71,
			_ => Self::Stereo,
		}
	}
}

/// Opus multistream configuration for a specific channel layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusStreamConfig {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 8],
	pub bitrate: u32,
}

/// Pre-defined Opus stream configurations matching Sunshine's behavior.
pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7],
	bitrate: 2_048_000,
};

/// All standard configurations, ordered for RTSP DESCRIBE emission.
pub(crate) const ALL_AUDIO_CONFIGS: [&OpusStreamConfig; 6] = [
	&OPUS_STEREO,
	&OPUS_HIGH_STEREO,
	&OPUS_SURROUND51,
	&OPUS_HIGH_SURROUND51,
	&OPUS_SURROUND71,
	&OPUS_HIGH_SURROUND71,
];

/// Audio configuration negotiated between client and server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioConfig {
	pub channels: AudioChannels,
	pub channel_mask: u32,
	/// GameStream high-quality mode (`x-nv-audio.surround.AudioQuality`). For
	/// surround it selects a different stream layout, which the client must
	/// decode, so only the client can request it.
	pub high_quality: bool,
	/// Bitrate level of a stereo or normal-quality surround layout.
	pub quality: AudioQuality,
	/// Whether the client requested `quality`; otherwise it is the host default.
	pub quality_requested: bool,
	/// Configured Opus encoder complexity.
	pub opus_complexity: i32,
	pub stream_config: OpusStreamConfig,
}

impl Default for AudioConfig {
	fn default() -> Self {
		Self {
			channels: AudioChannels::default(),
			channel_mask: 0x3,
			high_quality: true,
			quality: AudioQuality::default(),
			quality_requested: false,
			opus_complexity: 10,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

impl AudioConfig {
	/// Apply a bitrate level. The high-quality layouts already use their
	/// maximum bitrate (512 kbit/s for stereo) and are not lowered.
	pub fn with_quality(mut self, quality: AudioQuality) -> Self {
		self.quality = quality;
		if !self.high_quality {
			self.stream_config.bitrate = quality.bitrate(self.channels);
		}
		self
	}

	/// Select the appropriate OpusStreamConfig based on channel count and quality.
	pub fn from_channels(channels: AudioChannels, channel_mask: u32, high_quality: bool) -> Self {
		let stream_config = match (channels, high_quality) {
			(AudioChannels::Surround51, false) => OPUS_SURROUND51,
			(AudioChannels::Surround51, true) => OPUS_HIGH_SURROUND51,
			(AudioChannels::Surround71, false) => OPUS_SURROUND71,
			(AudioChannels::Surround71, true) => OPUS_HIGH_SURROUND71,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			quality: AudioQuality::default(),
			quality_requested: false,
			opus_complexity: 10,
			stream_config,
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioStreamContext {
	/// Duration of each audio packet in milliseconds, typically 20ms for Opus.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
}

impl AudioStreamContext {
	/// The Opus bitrate the encoder uses for this context.
	pub fn opus_bitrate(&self) -> u32 {
		encoder::opus_bitrate(&self.audio_config.stream_config, self.packet_duration_ms)
	}

	/// The capture and encoding sample rate; every layout uses 48 kHz.
	pub fn sample_rate_hz(&self) -> u32 {
		CAPTURE_SAMPLE_RATE
	}
}

/// Handle returned by `AudioStream::start` that gates the encoder and packet handler.
///
/// The encoder and packet handler are registered and spawned immediately, then
/// wait on a persistent [`StartLatch`] until `trigger()`. PulseServer starts
/// immediately (it just mixes audio, no network impact).
#[derive(Clone)]
pub(crate) struct AudioStartHandle {
	start: StartLatch,
	packet_tx: mpsc::Sender<AudioPacketMessage>,
	encoder_reconfigure_tx: crossbeam_channel::Sender<AudioEncoderReconfigure>,
	pulse_reconfigure_tx: crossbeam_channel::Sender<PulseReconfigure>,
}

#[cfg(test)]
impl AudioStartHandle {
	/// A handle not connected to an encoder, for control-stream tests, and the
	/// number of pause barriers it has acknowledged.
	pub(crate) fn for_test() -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
		let (packet_tx, mut packet_rx) = mpsc::channel(4);
		let pauses = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		tokio::spawn({
			let pauses = pauses.clone();
			async move {
				while let Some(message) = packet_rx.recv().await {
					if let AudioPacketMessage::Pause(ready) = message {
						pauses.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
						let _ = ready.send(());
					}
				}
			}
		});
		let handle = Self {
			start: StartLatch::new(),
			packet_tx,
			encoder_reconfigure_tx: crossbeam_channel::unbounded().0,
			pulse_reconfigure_tx: crossbeam_channel::unbounded().0,
		};
		(handle, pauses)
	}
}

pub(crate) struct AudioEncoderReconfigure {
	generation: AuthorizationGeneration,
	keys: crate::session::keys::ActiveKeys,
	context: AudioStreamContext,
	applied: tokio::sync::oneshot::Sender<Result<(), ()>>,
}

pub(crate) struct PulseReconfigure {
	generation: AuthorizationGeneration,
	reconfigure_capture: bool,
	channels: u8,
	packet_duration_ms: u32,
	applied: tokio::sync::oneshot::Sender<Result<(), String>>,
}

/// Direct UDP send target shared between the audio packet handler (which owns
/// PING discovery, pause barriers and QoS) and `audio-encode`, so encoded audio
/// datagrams go straight out from the encoder thread without per-packet `Vec`
/// allocations or Tokio worker wakeups.
pub(crate) struct DirectAudioTarget {
	socket: std::net::UdpSocket,
	authorization: AuthorizationReceiver,
	endpoint: std::sync::Mutex<Option<(AuthorizationGeneration, std::net::SocketAddr)>>,
	active_generation: std::sync::atomic::AtomicU64,
	/// Packets queued onto the async fallback channel (e.g. after `WouldBlock`)
	/// that have not yet been drained by the packet handler. While non-zero,
	/// subsequent packets also route through the channel to preserve send order.
	queued_backlog: std::sync::atomic::AtomicUsize,
	/// When a send error was last logged. A dead route fails every packet
	/// (about 250 a second with FEC), so failures are logged at most every
	/// [`SEND_ERROR_LOG_INTERVAL`].
	last_send_error: std::sync::Mutex<Option<Instant>>,
}

const SEND_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectSendOutcome {
	/// Delivered straight to the client UDP socket.
	Sent,
	/// Not deliverable (paused, pre-PING, or stale generation) and not a browser session.
	Drop,
	/// Hand off to the async packet handler (browser WebTransport or rare `WouldBlock`).
	FallbackChannel,
}

impl DirectAudioTarget {
	pub(crate) fn from_tokio(
		socket: &impl std::os::fd::AsFd,
		authorization: AuthorizationReceiver,
	) -> std::io::Result<Self> {
		let owned = socket.as_fd().try_clone_to_owned()?;
		let std_socket = std::net::UdpSocket::from(owned);
		Ok(Self {
			socket: std_socket,
			authorization,
			endpoint: std::sync::Mutex::new(None),
			active_generation: std::sync::atomic::AtomicU64::new(0),
			queued_backlog: std::sync::atomic::AtomicUsize::new(0),
			last_send_error: std::sync::Mutex::new(None),
		})
	}

	pub(crate) fn note_queued(&self) {
		self.queued_backlog.fetch_add(1, std::sync::atomic::Ordering::Release);
	}

	pub(crate) fn note_drained(&self) {
		let mut current = self.queued_backlog.load(std::sync::atomic::Ordering::Acquire);
		while current > 0 {
			match self.queued_backlog.compare_exchange_weak(
				current,
				current - 1,
				std::sync::atomic::Ordering::AcqRel,
				std::sync::atomic::Ordering::Acquire,
			) {
				Ok(_) => break,
				Err(observed) => current = observed,
			}
		}
	}

	pub(crate) fn publish(
		&self,
		started: bool,
		paused: bool,
		active_generation: AuthorizationGeneration,
		client_address: Option<(AuthorizationGeneration, std::net::SocketAddr)>,
	) {
		if started
			&& !paused
			&& let Some((discovered, addr)) = client_address
			&& discovered == active_generation
		{
			*self.endpoint.lock().unwrap() = Some((active_generation, addr));
			self.active_generation
				.store(active_generation.get(), std::sync::atomic::Ordering::Release);
		} else {
			self.active_generation.store(0, std::sync::atomic::Ordering::Release);
			*self.endpoint.lock().unwrap() = None;
		}
	}

	pub(crate) fn try_send(&self, generation: AuthorizationGeneration, data: &[u8]) -> DirectSendOutcome {
		{
			let auth = self.authorization.borrow();
			if auth.generation() != generation {
				return DirectSendOutcome::Drop;
			}
			if auth.browser().is_some() {
				return DirectSendOutcome::FallbackChannel;
			}
		}
		if self.active_generation.load(std::sync::atomic::Ordering::Acquire) != generation.get() {
			return DirectSendOutcome::Drop;
		}
		if self.queued_backlog.load(std::sync::atomic::Ordering::Acquire) > 0 {
			return DirectSendOutcome::FallbackChannel;
		}
		// Hold the endpoint lock across the non-blocking `send_to` so
		// `publish(..., paused = true, ...)` cannot acknowledge Pause until any
		// in-flight direct send to the old endpoint has completed.
		let endpoint = self.endpoint.lock().unwrap();
		let Some((endpoint_gen, addr)) = *endpoint else {
			return DirectSendOutcome::Drop;
		};
		if endpoint_gen != generation {
			return DirectSendOutcome::Drop;
		}
		match self.socket.send_to(data, addr) {
			Ok(_) => DirectSendOutcome::Sent,
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
				drop(endpoint);
				DirectSendOutcome::FallbackChannel
			},
			Err(e) => {
				drop(endpoint);
				let mut last = self.last_send_error.lock().unwrap();
				if last.is_none_or(|last| last.elapsed() >= SEND_ERROR_LOG_INTERVAL) {
					*last = Some(Instant::now());
					tracing::warn!("Failed to send packet to client: {e}");
				}
				DirectSendOutcome::Sent
			},
		}
	}
}

pub(crate) enum AudioPacketMessage {
	Packet {
		generation: AuthorizationGeneration,
		data: Vec<u8>,
	},
	Pause(tokio::sync::oneshot::Sender<()>),
	BeginEpoch {
		generation: AuthorizationGeneration,
		qos: bool,
		ready: tokio::sync::oneshot::Sender<()>,
	},
}

const STOPPED: StreamError = StreamError::WorkerStopped(Worker::Audio);

impl AudioStartHandle {
	/// Signal the encoder and packet handler to begin processing.
	/// Idempotent: a duplicate `StartB` has no further effect.
	pub fn trigger(&self) {
		if !self.start.open() {
			tracing::debug!("Ignoring duplicate audio start signal");
		}
	}

	/// The stream's start latch, for external triggering (e.g. bench binary).
	pub(crate) fn start_latch(&self) -> StartLatch {
		self.start.clone()
	}

	pub async fn pause_for_reconfigure(&self) -> Result<(), StreamError> {
		let (ready, waiting) = tokio::sync::oneshot::channel();
		self.packet_tx
			.send(AudioPacketMessage::Pause(ready))
			.await
			.map_err(|_| STOPPED)?;
		waiting.await.map_err(|_| STOPPED)
	}

	/// Reconfigure capture and encoding for the epoch of `generation`, using
	/// the keys the manager snapshotted with it. Both come from one PLAY
	/// transaction; neither is re-read from a watch that a newer `/resume` may
	/// already have changed.
	pub async fn reconfigure(
		&self,
		context: AudioStreamContext,
		reconfigure_capture: bool,
		generation: AuthorizationGeneration,
		keys: crate::session::keys::ActiveKeys,
	) -> Result<(), StreamError> {
		{
			let (pulse_applied, pulse_waiting) = tokio::sync::oneshot::channel();
			self.pulse_reconfigure_tx
				.send(PulseReconfigure {
					generation,
					reconfigure_capture,
					channels: context.audio_config.channels as u8,
					packet_duration_ms: context.packet_duration_ms,
					applied: pulse_applied,
				})
				.map_err(|_| STOPPED)?;
			pulse_waiting.await.map_err(|_| STOPPED)?.map_err(|error| {
				tracing::warn!(%error, "PulseAudio capture reconfiguration failed");
				StreamError::Start(Worker::Audio)
			})?;
		}

		let (applied, waiting) = tokio::sync::oneshot::channel();
		self.encoder_reconfigure_tx
			.send(AudioEncoderReconfigure {
				generation,
				keys,
				context,
				applied,
			})
			.map_err(|_| STOPPED)?;
		match waiting.await {
			Ok(Ok(())) => Ok(()),
			// The encoder logged why it refused the new context.
			Ok(Err(())) => Err(StreamError::Start(Worker::Audio)),
			Err(_) => Err(STOPPED),
		}
	}
}

/// Where a session's audio comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioSource {
	/// The launched application plays into the session's own
	/// PulseAudio-compatible server (Game Mode).
	Pulse,
	/// The desktop's default output, recorded through PipeWire (Desktop
	/// Mode); `capture: false` streams silence.
	Desktop { capture: bool },
}

pub(crate) struct AudioStream {
	/// The Pulse server's socket; `None` for desktop audio.
	pulse_socket: Option<UnixListener>,
	pub pulse_socket_path: PathBuf,
	pub(crate) desktop_sink: Option<String>,
	udp_socket: ReadableUdpSocket,
	/// The client's microphone; `None` when `[stream.audio] microphone` is off.
	microphone: Option<microphone::MicrophoneSocket>,
	source: AudioSource,
	stop: ShutdownManager<SessionShutdownReason>,
	/// Counts audio underruns for management telemetry.
	counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
}

impl AudioStream {
	/// Count this stream's audio underruns in `counters`.
	pub(crate) fn with_counters(
		mut self,
		counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
	) -> Self {
		self.counters = counters;
		self
	}

	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		source: AudioSource,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		if let AudioSource::Desktop { .. } = source {
			let udp_socket = ReadableUdpSocket::bind((address.as_str(), config.port))
				.await
				.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;
			let microphone = bind_microphone(&config, &address).await;
			return Ok(AudioStream {
				pulse_socket: None,
				pulse_socket_path: PathBuf::new(),
				desktop_sink: None,
				udp_socket,
				microphone,
				source,
				stop,
				counters: Default::default(),
			});
		}
		let pulse_socket_dir = dirs::runtime_dir()
			.ok_or_else(|| tracing::error!("Failed to get runtime directory for PulseAudio socket"))?
			// Its own per application unit: a benchmark beside the server must
			// not replace the server's socket.
			.join(crate::session::pulse_runtime_subdir())
			.join("pulse");
		Self::new_in(config, address, stop, &pulse_socket_dir).await
	}

	/// [`Self::new`] with the PulseAudio socket in `pulse_socket_dir`. Tests use
	/// a private directory: the fixed production path may belong to a live session.
	async fn new_in(
		config: AudioStreamConfig,
		address: String,
		stop: ShutdownManager<SessionShutdownReason>,
		pulse_socket_dir: &std::path::Path,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing audio stream.");

		let udp_socket = ReadableUdpSocket::bind((address.as_str(), config.port))
			.await
			.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;
		let microphone = bind_microphone(&config, &address).await;

		// Create the socket directory for the PulseAudio server.
		std::fs::create_dir_all(pulse_socket_dir)
			.map_err(|e| tracing::error!("Failed to create pulse socket directory: {e}"))?;
		let pulse_socket_path = pulse_socket_dir.join("native");

		// Remove any stale socket file from a previous session.
		let _ = std::fs::remove_file(&pulse_socket_path);

		// Bind the PulseAudio socket before launching the application so that
		// the app can connect as soon as it starts.
		let pulse_socket = UnixListener::bind(&pulse_socket_path)
			.map_err(|e| tracing::error!("Failed to bind PulseAudio socket: {e}"))?;

		tracing::debug!("Listening for audio messages on {}", pulse_socket_path.display());

		Ok(AudioStream {
			pulse_socket: Some(pulse_socket),
			pulse_socket_path,
			desktop_sink: None,
			udp_socket,
			microphone,
			source: AudioSource::Pulse,
			stop,
			counters: Default::default(),
		})
	}

	pub fn start(
		self,
		context: AudioStreamContext,
		keys_rx: SessionKeysReceiver,
		generation: AuthorizationGeneration,
		authorization_rx: AuthorizationReceiver,
	) -> Result<AudioStartHandle, ()> {
		// Apply QoS to UDP socket.
		crate::session::stream::qos::apply(
			&self.udp_socket,
			crate::session::stream::qos::MediaClass::Audio,
			context.qos,
		);

		// Persistent gate for encoder and packet handler.
		let start = StartLatch::new();

		// Create packet channel and spawn handler — registered now, gated behind the latch.
		let (packet_tx, packet_rx) = mpsc::channel::<AudioPacketMessage>(16);
		let demand = crate::session::stream::MediaDemand::new();
		let direct_target = DirectAudioTarget::from_tokio(&self.udp_socket, authorization_rx.clone())
			.inspect_err(|e| tracing::warn!("Direct audio UDP clone failed, using channel fallback: {e}"))
			.ok()
			.map(std::sync::Arc::new);
		let worker = WorkerGuard::register(&self.stop, SessionShutdownReason::AudioPacketHandlerStopped)?;
		spawn_handle_audio_packets_with_direct(
			packet_rx,
			self.udp_socket,
			authorization_rx.clone(),
			generation,
			demand.clone(),
			start.waiter(),
			self.stop.clone(),
			worker,
			direct_target.clone(),
		);

		// The microphone plays through the audio source below; receiving it
		// needs no start signal (the client sends only while it streams).
		let microphone_feed = self.microphone.as_ref().map(microphone::MicrophoneSocket::feed);
		if let Some(microphone) = self.microphone {
			let _ = microphone.spawn(keys_rx.clone(), authorization_rx.clone(), self.stop.clone());
		}

		// Create frame channels for PulseServer and encoder communication.
		let (frame_tx, frame_rx) = audio_frame_channel(3);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);

		// Spawn the audio source immediately (no gating — no network impact).
		let (pulse_reconfigure_tx, pulse_reconfigure_rx) = crossbeam_channel::unbounded();
		match (self.source, self.pulse_socket) {
			(AudioSource::Pulse, Some(pulse_socket)) => PulseServer::spawn(
				pulse_socket,
				PulseServerConfig {
					channels: context.audio_config.channels as u8,
					packet_duration_ms: context.packet_duration_ms,
					frame_tx,
					frame_recycle_rx,
					reconfigure_rx: pulse_reconfigure_rx,
					generation,
					demand: demand.clone(),
					microphone: microphone_feed,
					counters: self.counters.clone(),
				},
				self.stop.clone(),
			)
			.map_err(|e| tracing::error!("Failed to create PulseServer: {e}"))?,
			(AudioSource::Desktop { capture }, _) => desktop::DesktopAudio::spawn(
				capture,
				self.desktop_sink,
				context.audio_config.channels as u8,
				context.packet_duration_ms,
				frame_tx,
				frame_recycle_rx,
				self.stop.clone(),
				pulse_reconfigure_rx,
				generation,
				microphone_feed,
			)
			.map_err(|e| tracing::error!("Failed to start desktop audio: {e}"))?,
			(AudioSource::Pulse, None) => {
				tracing::error!("The PulseAudio socket is missing");
				return Err(());
			},
		}

		// Spawn audio encoder — registered now, gated behind the latch.
		let (encoder_reconfigure_tx, encoder_reconfigure_rx) = crossbeam_channel::unbounded();
		AudioEncoder::spawn_with_direct(
			CAPTURE_SAMPLE_RATE,
			context.clone(),
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			packet_tx.clone(),
			self.stop.clone(),
			start.waiter(),
			encoder_reconfigure_rx,
			generation,
			demand,
			direct_target,
		)?;

		Ok(AudioStartHandle {
			start,
			packet_tx,
			encoder_reconfigure_tx,
			pulse_reconfigure_tx,
		})
	}
}

/// The microphone socket, when the microphone is on. A port that cannot be
/// bound costs only the microphone: clients that set it up get no audio from it.
async fn bind_microphone(config: &AudioStreamConfig, address: &str) -> Option<microphone::MicrophoneSocket> {
	if !config.microphone {
		return None;
	}
	microphone::MicrophoneSocket::bind(address, config.microphone_port)
		.await
		.inspect_err(|error| {
			tracing::warn!(
				port = config.microphone_port,
				%error,
				"Cannot open the microphone port; the microphone is off for this session"
			)
		})
		.ok()
}

/// `worker` was registered by the caller before spawning, so a stop before
/// `StartB` still waits for this task to drop its socket.
///
/// Lifecycle commands (pause, epoch activation) and endpoint discovery are
/// served from the start, so a reconnect can negotiate with workers that never
/// received `StartB`. Packets are sent only after `StartB`, to the endpoint the
/// active generation discovered, while that generation is still current.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn spawn_handle_audio_packets(
	packet_rx: mpsc::Receiver<AudioPacketMessage>,
	socket: UdpSocket,
	authorization: AuthorizationReceiver,
	initial_generation: AuthorizationGeneration,
	demand: crate::session::stream::MediaDemand,
	start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	worker: WorkerGuard,
) {
	spawn_handle_audio_packets_with_direct(
		packet_rx,
		ReadableUdpSocket::from_tokio(socket).unwrap(),
		authorization,
		initial_generation,
		demand,
		start,
		stop,
		worker,
		None,
	);
}

#[allow(clippy::too_many_arguments)]
fn spawn_handle_audio_packets_with_direct(
	packet_rx: mpsc::Receiver<AudioPacketMessage>,
	socket: ReadableUdpSocket,
	authorization: AuthorizationReceiver,
	initial_generation: AuthorizationGeneration,
	demand: crate::session::stream::MediaDemand,
	start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	worker: WorkerGuard,
	direct_target: Option<std::sync::Arc<DirectAudioTarget>>,
) {
	tokio::spawn(async move {
		// Declared first so it is released after the socket, cloned direct-target
		// socket, and channel below.
		let _worker = worker;
		let socket = socket;
		let direct_target = direct_target;
		let mut packet_rx = packet_rx;
		if stop.is_shutdown_triggered() {
			tracing::debug!("Audio packet handler stopped before start signal.");
			return;
		}
		let start = start.wait(&stop);
		tokio::pin!(start);
		let mut started = false;

		let mut buf = [0; 1024];
		let mut client_address = None;
		let mut paused = false;
		let mut active_generation = initial_generation;
		let publish_direct =
			|started: bool, paused: bool, active_generation: AuthorizationGeneration, client_address| {
				if let Some(target) = &direct_target {
					target.publish(started, paused, active_generation, client_address);
				}
			};

		while !stop.is_shutdown_triggered() {
			tokio::select! {
				result = &mut start, if !started => {
					if result.is_err() {
						tracing::debug!("Audio packet handler stopped before start signal.");
						break;
					}
					started = true;
					publish_direct(started, paused, active_generation, client_address);
				},
				message = stop.wrap_cancel(packet_rx.recv()) => {
					match message {
						Ok(Some(AudioPacketMessage::Pause(ready))) => {
							if !paused { client_address = None; }
							paused = true;
							demand.set(false);
							publish_direct(started, paused, active_generation, client_address);
							let _ = ready.send(());
						},
						Ok(Some(AudioPacketMessage::BeginEpoch { generation, qos, ready })) => {
							active_generation = generation;
							paused = false;
							demand.set(true);
							crate::session::stream::qos::apply(&socket, crate::session::stream::qos::MediaClass::Audio, qos);
							publish_direct(started, paused, active_generation, client_address);
							let _ = ready.send(());
						},
						Ok(Some(AudioPacketMessage::Packet { generation, data: packet })) => {
							let deliverable = started && !paused && generation == active_generation;
							let browser = {
								let current = authorization.borrow();
								(deliverable && generation == current.generation()).then(|| current.browser().cloned()).flatten()
							};
							if let Some(browser) = browser {
								// A browser gets the Opus data packets of its unencrypted context;
								// it conceals a lost packet instead of using audio FEC.
								if let Some(opus) = crate::session::browser::audio_payload(&packet) {
									browser.send_audio(opus.to_vec());
								}
							} else if let Some((_, client_address)) = client_address.filter(|(discovered, _)| started && !paused && *discovered == generation && generation == active_generation && generation == authorization.borrow().generation())
								&& let Err(e) = stop.wrap_cancel(socket.send_to(packet.as_slice(), client_address)).await.unwrap_or(Ok(0)) {
									tracing::warn!("Failed to send packet to client: {e}");
								}
							if let Some(target) = &direct_target {
								target.note_drained();
							}
						},
						_ => {
							tracing::debug!("Audio packet channel closed.");
							break;
						},
					}
				},

				message = stop.wrap_cancel(socket.recv_from(&mut buf)) => {
					let (len, address) = match message {
						Ok(Ok((len, address))) => (len, address),
						Ok(Err(e)) => {
							tracing::warn!("Failed to receive message: {e}");
							break;
						},
						Err(_) => break,
					};

					// Only the current launch/resume generation may (re)discover the
					// destination; the source port may change (NAT, client sockets).
					if authorization.borrow().admits_media_ping(MediaStream::Audio, address, &buf[..len]) {
						tracing::trace!("Received audio stream PING message from {address}.");
						client_address = Some((authorization.borrow().generation(), address));
						publish_direct(started, paused, active_generation, client_address);
					} else {
						tracing::debug!(%address, len, "Ignoring unauthorized audio endpoint discovery datagram");
					}
				},
			}
		}

		publish_direct(false, true, active_generation, None);
		tracing::debug!("Audio packet stream stopped.");
	});
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use tokio::sync::watch;

	use super::*;
	use crate::session::authorization::StreamAuthorization;

	async fn receives(socket: &UdpSocket, expected: &[u8]) -> bool {
		let mut buf = [0u8; 64];
		match tokio::time::timeout(Duration::from_millis(200), socket.recv_from(&mut buf)).await {
			Ok(Ok((len, _))) => &buf[..len] == expected,
			_ => false,
		}
	}

	fn worker(stop: &ShutdownManager<SessionShutdownReason>) -> WorkerGuard {
		WorkerGuard::register(stop, SessionShutdownReason::AudioPacketHandlerStopped).unwrap()
	}

	#[tokio::test]
	async fn paused_audio_requires_ordered_activation_and_current_endpoint() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let start = StartLatch::new();
		let (tx, rx) = mpsc::channel(4);
		let mut auth = StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
		auth.require_session_id();
		let (auth_tx, auth_rx) = watch::channel(auth.clone());
		spawn_handle_audio_packets(
			rx,
			socket,
			auth_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			start.waiter(),
			stop.clone(),
			worker(&stop),
		);
		start.open();
		let old = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let new = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let ping = |auth: &StreamAuthorization| {
			let mut p = auth.ping_payload(MediaStream::Audio).as_bytes().to_vec();
			p.extend(1u32.to_be_bytes());
			p
		};
		old.send_to(&ping(&auth), server).await.unwrap();
		tokio::time::sleep(Duration::from_millis(20)).await;
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![1],
		})
		.await
		.unwrap();
		assert!(receives(&old, &[1]).await);
		let pause = || async {
			let (ready, waiting) = tokio::sync::oneshot::channel();
			tx.send(AudioPacketMessage::Pause(ready)).await.unwrap();
			waiting.await.unwrap();
		};
		pause().await;
		let mut next = StreamAuthorization::new(AuthorizationGeneration::new(2), "127.0.0.1".parse().unwrap()).unwrap();
		next.require_session_id();
		auth_tx.send_replace(next.clone());
		new.send_to(&ping(&next), server).await.unwrap();
		tokio::time::sleep(Duration::from_millis(20)).await;
		pause().await; // duplicate must retain discovery without activating it
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![2],
		})
		.await
		.unwrap();
		assert!(!receives(&new, &[2]).await);
		assert!(!receives(&old, &[2]).await);
		let (ready, waiting) = tokio::sync::oneshot::channel();
		tx.send(AudioPacketMessage::BeginEpoch {
			generation: AuthorizationGeneration::new(2),
			qos: false,
			ready,
		})
		.await
		.unwrap();
		waiting.await.unwrap();
		// Delayed old producer work and old PINGs cannot cross activation.
		old.send_to(&ping(&auth), server).await.unwrap();
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![3],
		})
		.await
		.unwrap();
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(2),
			data: vec![4],
		})
		.await
		.unwrap();
		assert!(receives(&new, &[4]).await);
		assert!(!receives(&old, &[4]).await);
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		stop.wait_shutdown_complete().await;
	}

	/// Review 2026-10-05 STAB-002: like video, the audio packet handler must
	/// acknowledge a reconnect pause before the first `StartB`, without
	/// opening the latch or sending media.
	#[tokio::test]
	async fn pause_is_acknowledged_before_start() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let (mut handle, _pauses) = AudioStartHandle::for_test();
		let (tx, rx) = mpsc::channel(4);
		handle.packet_tx = tx.clone();
		let authorization =
			StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
		let (_authorization_tx, authorization_rx) = watch::channel(authorization.clone());
		spawn_handle_audio_packets(
			rx,
			socket,
			authorization_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			handle.start.waiter(),
			stop.clone(),
			worker(&stop),
		);
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let mut ping = authorization.ping_payload(MediaStream::Audio).as_bytes().to_vec();
		ping.extend(1u32.to_be_bytes());
		client.send_to(&ping, server).await.unwrap();
		let paused = tokio::time::timeout(Duration::from_secs(5), handle.pause_for_reconfigure()).await;
		assert!(
			matches!(paused, Ok(Ok(()))),
			"review 2026-10-05 STAB-002: audio pause was not acknowledged before StartB ({paused:?})"
		);
		assert!(!handle.start.is_open(), "pausing must not open the media latch");
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![0xab; 8],
		})
		.await
		.unwrap();
		assert!(!receives(&client, &[0xab; 8]).await, "no media before StartB");
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
			.await
			.unwrap();
	}

	/// STAB-001: audio has the same pre-start ownership contract as video.
	#[tokio::test]
	async fn stop_before_start_releases_the_audio_socket_before_completion() {
		for flavor_yield in [false, true] {
			let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
			let id = crate::session::stream::test_support::SocketId::of(&socket);
			let stop = ShutdownManager::new();
			let start = StartLatch::new();
			let (_tx, rx) = mpsc::channel(4);
			let authorization =
				StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
			let (_authorization_tx, authorization_rx) = watch::channel(authorization);
			spawn_handle_audio_packets(
				rx,
				socket,
				authorization_rx,
				AuthorizationGeneration::new(1),
				crate::session::stream::MediaDemand::new(),
				start.waiter(),
				stop.clone(),
				worker(&stop),
			);
			if flavor_yield {
				tokio::task::yield_now().await;
			}
			stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
				.await
				.unwrap();
			assert!(!id.is_open(), "completed shutdown must imply the audio port is free");
			start.open();
		}
	}

	/// STAB-001: video and audio share one `StartB`; both observe an opening
	/// that precedes their first poll.
	#[tokio::test(flavor = "current_thread")]
	async fn start_before_first_poll_is_not_lost() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let start = StartLatch::new();
		let (tx, rx) = mpsc::channel(4);
		let authorization =
			StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
		let (_authorization_tx, authorization_rx) = watch::channel(authorization.clone());
		spawn_handle_audio_packets(
			rx,
			socket,
			authorization_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			start.waiter(),
			stop.clone(),
			worker(&stop),
		);
		start.open();
		start.open();
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let mut ping = authorization.ping_payload(MediaStream::Audio).as_bytes().to_vec();
		ping.extend(1u32.to_be_bytes());
		let mut delivered = false;
		for _ in 0..20 {
			client.send_to(&ping, server).await.unwrap();
			tx.send(AudioPacketMessage::Packet {
				generation: AuthorizationGeneration::new(1),
				data: vec![0xdd; 32],
			})
			.await
			.unwrap();
			if receives(&client, &[0xdd; 32]).await {
				delivered = true;
				break;
			}
		}
		assert!(delivered);
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(1), stop.wait_shutdown_complete())
			.await
			.unwrap();
	}

	/// TEST-001: the real audio owners — Pulse server, Opus encoder thread and
	/// UDP packet handler — through 100 sessions on one fixed port, alternating
	/// stereo/5.1/7.1, 5/10 ms packets, quality, encryption and no, single or
	/// duplicated `StartB`. Started cycles must deliver audio to the authorized
	/// endpoint; every completed stop must have released the port.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn hundred_real_audio_sessions_release_a_fixed_port() {
		let pulse_dir = tempfile::tempdir().unwrap();
		use crate::session::stream::test_support::{construct_on_fixed_port, fixed_udp_port, udp_port_open_here};
		let port = fixed_udp_port();
		let mut ledger = crate::session::keys::KeyLedger::default();
		for cycle in 0..100u32 {
			let stop = ShutdownManager::new();
			let audio = construct_on_fixed_port(port, async || {
				AudioStream::new_in(
					AudioStreamConfig {
						port,
						microphone: false,
						..Default::default()
					},
					"127.0.0.1".into(),
					stop.clone(),
					pulse_dir.path(),
				)
				.await
			})
			.await
			.unwrap_or_else(|e| panic!("cycle {cycle}: {e}"));
			let (channels, mask) = [
				(AudioChannels::Stereo, 0x3),
				(AudioChannels::Surround51, 0x3f),
				(AudioChannels::Surround71, 0x63f),
			][cycle as usize % 3];
			let context = AudioStreamContext {
				packet_duration_ms: if (cycle / 3) % 2 == 0 { 5 } else { 10 },
				qos: false,
				audio_config: AudioConfig::from_channels(channels, mask, cycle % 2 == 0),
				encrypt_audio: cycle % 4 < 2,
			};
			let keys = ledger.publish(crate::session::SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([cycle as u8; 16]),
				crate::session::RemoteInputKeyId::new(cycle),
			));
			let authorization = StreamAuthorization::new(
				AuthorizationGeneration::new(u64::from(cycle) + 1),
				"127.0.0.1".parse().unwrap(),
			)
			.unwrap();
			let (_keys_tx, keys_rx) = watch::channel(keys);
			let (_authorization_tx, authorization_rx) = watch::channel(authorization.clone());
			let handle = audio
				.start(context, keys_rx, authorization.generation(), authorization_rx)
				.unwrap();
			let starts = cycle % 3;
			for _ in 0..starts {
				handle.trigger();
			}
			if starts > 0 {
				let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
				let mut ping = authorization.ping_payload(MediaStream::Audio).as_bytes().to_vec();
				ping.extend(1u32.to_be_bytes());
				let mut buf = [0u8; 1500];
				let mut delivered = false;
				for _ in 0..25 {
					client.send_to(&ping, ("127.0.0.1", port)).await.unwrap();
					if let Ok(Ok((len, _))) =
						tokio::time::timeout(Duration::from_millis(200), client.recv_from(&mut buf)).await
					{
						// An RTP version-2 audio packet with a payload.
						delivered = len > 12 && buf[0] >> 6 == 2;
						break;
					}
				}
				assert!(delivered, "cycle {cycle}: started audio must reach the endpoint");
			}
			stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			tokio::time::timeout(Duration::from_secs(5), stop.wait_shutdown_complete())
				.await
				.unwrap_or_else(|_| panic!("cycle {cycle}: audio owners did not complete"));
			assert!(
				!udp_port_open_here(port),
				"cycle {cycle}: completed stop must release the port"
			);
			drop(handle);
		}
	}

	/// Audio endpoint discovery accepts only the authorized client: a legacy
	/// PING from another host cannot redirect the stream.
	#[tokio::test]
	async fn endpoint_discovery_rejects_unauthorized_hosts() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let start = StartLatch::new();
		let (tx, rx) = mpsc::channel(4);
		let authorization =
			StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
		let (_authorization_tx, authorization_rx) = watch::channel(authorization.clone());
		spawn_handle_audio_packets(
			rx,
			socket,
			authorization_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			start.waiter(),
			stop.clone(),
			worker(&stop),
		);
		start.open();

		let attacker = UdpSocket::bind("127.0.0.2:0").await.unwrap();
		attacker.send_to(b"PING", server).await.unwrap();
		tokio::time::sleep(Duration::from_millis(20)).await;
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![0xaa; 32],
		})
		.await
		.unwrap();
		assert!(!receives(&attacker, &[0xaa; 32]).await);

		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let mut ping = authorization.ping_payload(MediaStream::Audio).as_bytes().to_vec();
		ping.extend(1u32.to_be_bytes());
		client.send_to(&ping, server).await.unwrap();
		tokio::time::sleep(Duration::from_millis(20)).await;
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![0xbb; 32],
		})
		.await
		.unwrap();
		assert!(receives(&client, &[0xbb; 32]).await);

		attacker.send_to(&ping, server).await.unwrap();
		tokio::time::sleep(Duration::from_millis(20)).await;
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![0xcc; 32],
		})
		.await
		.unwrap();
		assert!(receives(&client, &[0xcc; 32]).await);
		assert!(!receives(&attacker, &[0xcc; 32]).await);
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	}
}
