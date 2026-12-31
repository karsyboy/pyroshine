use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_shutdown::ShutdownManager;
#[cfg(test)]
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use self::desktop::DesktopAudio;
use self::encoder::{AudioEncoder, PacketLink};
use self::pulse_server::{CAPTURE_SAMPLE_RATE, PulseServer, PulseServerConfig};
use crate::session::error::{StreamError, StreamSetupError, Worker};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartLatch, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
#[cfg(test)]
use crate::session::stream::ReadableUdpSocket;
use crate::session::stream::port_socket::PortSocket;
use crate::session::stream::qos::{self, MediaClass};
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

mod buffer;
mod config;
mod delivery;
mod desktop;
pub(crate) mod dolby;
mod encoder;
mod frame_queue;
mod headphones;
mod interval_timer;
mod listening;
mod microphone;
mod night;
pub(crate) mod pcm;
mod pulse_server;
mod redundancy;
mod rtp;
mod speakers;

pub(crate) use self::config::{ALL_AUDIO_CONFIGS, OPUS_HIGH_SURROUND714, OPUS_SURROUND714};
pub use self::config::{
	AudioChannels, AudioConfig, AudioQuality, AudioStreamConfig, AudioStreamContext, OpusStreamConfig, SurroundParams,
};
use self::delivery::PacketHandler;
pub(crate) use self::delivery::{AudioPacketMessage, AudioWait, DirectAudioTarget, DirectSendOutcome};
pub(crate) use self::frame_queue::{AudioFrameReceiver, AudioFrameSender, audio_frame_channel};
#[cfg(test)]
pub(crate) use self::listening::Listening;
pub use self::listening::ListeningChoice;
pub(crate) use self::listening::ListeningSwitches;
pub use self::pcm::AudioCodec;
pub(crate) use self::redundancy::Repeats;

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
	/// The client may switch these during its stream.
	listening: Arc<ListeningSwitches>,
	wait: AudioWait,
}

#[cfg(test)]
impl AudioStartHandle {
	/// A handle not connected to an encoder, for control-stream tests, and the
	/// number of pause barriers it has acknowledged.
	pub(crate) fn for_test() -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
		let (packet_tx, mut packet_rx) = mpsc::channel(4);
		let pauses = Arc::new(std::sync::atomic::AtomicUsize::new(0));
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
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			wait: Default::default(),
		};
		(handle, pauses)
	}
}

pub(crate) struct AudioEncoderReconfigure {
	generation: AuthorizationGeneration,
	keys: crate::session::keys::ActiveKeys,
	context: AudioStreamContext,
	applied: tokio::sync::oneshot::Sender<Result<(), StreamSetupError>>,
}

pub(crate) struct PulseReconfigure {
	generation: AuthorizationGeneration,
	reconfigure_capture: bool,
	channels: u8,
	packet_duration_ms: u32,
	applied: tokio::sync::oneshot::Sender<Result<(), String>>,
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

	pub(crate) fn listening(&self) -> &Arc<ListeningSwitches> {
		&self.listening
	}

	/// The client's audio connection has not reached this host, although it is overdue.
	pub(crate) fn unconnected(&self) -> bool {
		self.wait.overdue()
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
					channels: context.capture_channels() as u8,
					packet_duration_ms: context.packet_duration_ms,
					applied: pulse_applied,
				})
				.map_err(|_| STOPPED)?;
			pulse_waiting.await.map_err(|_| STOPPED)?.map_err(|error| {
				tracing::warn!(%error, "PulseAudio capture reconfiguration failed");
				StreamError::Start(Worker::Audio)
			})?;
		}

		self.listening.start(&context);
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
			Ok(Err(error)) => {
				tracing::warn!(%error, "The audio encoder cannot use the new settings");
				Err(StreamError::Start(Worker::Audio))
			},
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
	udp_socket: PortSocket,
	/// The client's microphone; `None` when `[stream.audio] microphone` is off.
	microphone: Option<microphone::MicrophoneSocket>,
	source: AudioSource,
	stop: ShutdownManager<SessionShutdownReason>,
	/// When to send packets twice.
	repeats: Arc<Repeats>,
	/// Counts audio underruns for management telemetry.
	counters: Arc<crate::session::stream::counters::StreamCounters>,
}

impl AudioStream {
	/// Count this stream's audio underruns in `counters`.
	pub(crate) fn with_counters(mut self, counters: Arc<crate::session::stream::counters::StreamCounters>) -> Self {
		self.counters = counters;
		self
	}

	/// Send packets twice when `repeats` says so, to clients that take it.
	pub(crate) fn with_repeats(mut self, repeats: Arc<Repeats>) -> Self {
		self.repeats = repeats;
		self
	}

	/// `runtime_folder` is the session's own, where the sound server's socket goes. `None` with
	/// [`AudioSource::Desktop`].
	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		source: AudioSource,
		runtime_folder: Option<&Path>,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, StreamSetupError> {
		let pulse_socket_dir = runtime_folder.map(|folder| folder.join("pulse"));
		Self::open(&config, &address, source, pulse_socket_dir.as_deref(), stop).await
	}

	async fn open(
		config: &AudioStreamConfig,
		address: &str,
		source: AudioSource,
		pulse_socket_dir: Option<&Path>,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, StreamSetupError> {
		let udp_socket = PortSocket::bind((address, config.port))
			.await
			.map_err(StreamSetupError::Socket)?;
		let microphone = bind_microphone(config, address).await;
		let mut stream = AudioStream {
			pulse_socket: None,
			pulse_socket_path: PathBuf::new(),
			desktop_sink: None,
			udp_socket,
			microphone,
			source,
			stop,
			repeats: Default::default(),
			counters: Default::default(),
		};
		if let Some(directory) = pulse_socket_dir {
			// Bound before the application launches, so that it can connect as
			// soon as it starts.
			let (socket, path) = bind_pulse_socket(directory).map_err(StreamSetupError::PulseSocket)?;
			tracing::debug!("Listening for audio messages on {}", path.display());
			stream.pulse_socket = Some(socket);
			stream.pulse_socket_path = path;
		}
		Ok(stream)
	}

	pub fn start(
		self,
		context: AudioStreamContext,
		keys_rx: SessionKeysReceiver,
		generation: AuthorizationGeneration,
		authorization_rx: AuthorizationReceiver,
	) -> Result<AudioStartHandle, StreamSetupError> {
		qos::apply(&self.udp_socket, MediaClass::Audio, context.qos);

		// The encoder and packet handler are registered now, and gated behind the latch.
		let start = StartLatch::new();
		let demand = MediaDemand::new();
		let (packet_tx, packet_rx) = mpsc::channel::<AudioPacketMessage>(16);
		let direct = DirectAudioTarget::new(&self.udp_socket, authorization_rx.clone())
			.inspect_err(|e| tracing::warn!("Direct audio UDP clone failed, using channel fallback: {e}"))
			.ok()
			.map(Arc::new);
		let wait = AudioWait::default();
		let worker = WorkerGuard::register(&self.stop, SessionShutdownReason::AudioPacketHandlerStopped)?;
		PacketHandler {
			packets: packet_rx,
			socket: self.udp_socket,
			authorization: authorization_rx.clone(),
			generation,
			demand: demand.clone(),
			direct: direct.clone(),
			wait: wait.clone(),
		}
		.spawn(start.waiter(), self.stop.clone(), worker);

		// The microphone plays through the audio source below; receiving it
		// needs no start signal (the client sends only while it streams).
		let microphone = self.microphone.as_ref().map(microphone::MicrophoneSocket::feed);
		if let Some(socket) = self.microphone {
			let _ = socket.spawn(keys_rx.clone(), authorization_rx, self.stop.clone());
		}

		// The audio source starts immediately: it has no network impact.
		let channels = context.capture_channels() as u8;
		let packet_duration_ms = context.packet_duration_ms;
		let (frame_tx, frame_rx) = audio_frame_channel(3);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let (pulse_reconfigure_tx, reconfigure_rx) = crossbeam_channel::unbounded();
		match (self.source, self.pulse_socket) {
			(AudioSource::Pulse, Some(socket)) => PulseServer::spawn(
				socket,
				PulseServerConfig {
					channels,
					packet_duration_ms,
					frame_tx,
					frame_recycle_rx,
					reconfigure_rx,
					generation,
					demand: demand.clone(),
					microphone,
					counters: self.counters,
				},
				self.stop.clone(),
			)
			.map_err(StreamSetupError::AudioSource)?,
			(AudioSource::Desktop { capture }, _) => DesktopAudio {
				capture,
				sink: self.desktop_sink,
				channels,
				packet_duration_ms,
				generation,
				frame_tx,
				frame_recycle_rx,
				reconfigure_rx,
				microphone,
			}
			.spawn(self.stop.clone())
			.map_err(|error| StreamSetupError::AudioSource(error.into()))?,
			(AudioSource::Pulse, None) => {
				return Err(StreamSetupError::AudioSource("its socket is missing".into()));
			},
		}

		let (encoder_reconfigure_tx, reconfigure) = crossbeam_channel::unbounded();
		let listening = Arc::new(ListeningSwitches::new(&context));
		AudioEncoder {
			sample_rate: CAPTURE_SAMPLE_RATE,
			context,
			generation,
			keys: keys_rx.borrow().clone(),
			frames: frame_rx,
			recycle: frame_recycle_tx,
			packets: PacketLink {
				handler: packet_tx.clone(),
				direct,
			},
			reconfigure,
			start: start.waiter(),
			demand,
			listening: listening.clone(),
			// A desktop's sound is taken from the PC's own server.
			has_own_server: matches!(self.source, AudioSource::Pulse),
			repeats: self.repeats,
		}
		.spawn(self.stop)?;

		Ok(AudioStartHandle {
			start,
			packet_tx,
			encoder_reconfigure_tx,
			pulse_reconfigure_tx,
			listening,
			wait,
		})
	}
}

fn bind_pulse_socket(directory: &Path) -> std::io::Result<(UnixListener, PathBuf)> {
	std::fs::create_dir(directory)?;
	let path = directory.join("native");
	Ok((UnixListener::bind(&path)?, path))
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

#[cfg(test)]
mod tests {
	use crate::session::authorization::MediaStream;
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

	fn handler(
		packets: mpsc::Receiver<AudioPacketMessage>,
		socket: UdpSocket,
		authorization: AuthorizationReceiver,
	) -> PacketHandler {
		PacketHandler {
			packets,
			socket: PortSocket::new(ReadableUdpSocket::from_tokio(socket).unwrap()).unwrap(),
			authorization,
			generation: AuthorizationGeneration::new(1),
			demand: MediaDemand::new(),
			direct: None,
			wait: Default::default(),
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
		handler(rx, socket, auth_rx).spawn(start.waiter(), stop.clone(), worker(&stop));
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

		// The client proves another address and comes back: nothing goes to the
		// old one meanwhile.
		use crate::session::stream::encryption::EncryptionPolicy;
		auth_tx.send_modify(|authorization| authorization.record_media_encryption(true));
		let mover = crate::session::authorization::ClientMover::new(&auth_tx);
		assert!(mover.move_client(
			AuthorizationGeneration::new(1),
			"127.0.0.3".parse().unwrap(),
			EncryptionPolicy::new(0, 0)
		));
		tx.send(AudioPacketMessage::Packet {
			generation: AuthorizationGeneration::new(1),
			data: vec![9],
		})
		.await
		.unwrap();
		assert!(!receives(&old, &[9]).await);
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

	/// The Stream Doctor's `sound_not_connected`: only while a stream runs, and
	/// anew for every client and reconnect.
	#[tokio::test]
	async fn a_missing_audio_connection_is_overdue_until_its_first_ping() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let server = socket.local_addr().unwrap();
		let stop = ShutdownManager::new();
		let start = StartLatch::new();
		let (tx, rx) = mpsc::channel(4);
		// Each has a ping of its own.
		let clients = [1, 2, 3].map(|generation| {
			StreamAuthorization::new(AuthorizationGeneration::new(generation), "127.0.0.1".parse().unwrap()).unwrap()
		});
		let [first, second, third] = &clients;
		let (auth_tx, auth_rx) = watch::channel(first.clone());
		let handler = handler(rx, socket, auth_rx);
		let wait = handler.wait.clone();
		handler.spawn(start.waiter(), stop.clone(), worker(&stop));
		let becomes = async |overdue: bool, when: &str| {
			for _ in 0..200 {
				if wait.overdue_at(std::time::Instant::now() + Duration::from_secs(6)) == overdue {
					return;
				}
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			panic!("{when}: overdue should be {overdue}");
		};
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let ping = async |authorization: &StreamAuthorization| {
			let mut ping = authorization.ping_payload(MediaStream::Audio).as_bytes().to_vec();
			ping.extend(1u32.to_be_bytes());
			client.send_to(&ping, server).await.unwrap();
		};
		let pause = async || {
			let (ready, waiting) = tokio::sync::oneshot::channel();
			tx.send(AudioPacketMessage::Pause(ready)).await.unwrap();
			waiting.await.unwrap();
		};
		let begin = async |authorization: &StreamAuthorization| {
			let (ready, waiting) = tokio::sync::oneshot::channel();
			let begin = AudioPacketMessage::BeginEpoch {
				generation: authorization.generation(),
				qos: false,
				ready,
			};
			tx.send(begin).await.unwrap();
			waiting.await.unwrap();
		};

		becomes(false, "before the start").await;
		start.open();
		becomes(true, "without a ping").await;
		assert!(!wait.overdue(), "a stream that just started");
		ping(first).await;
		becomes(false, "after the ping").await;

		// The client left, and comes back without its audio connection.
		pause().await;
		becomes(false, "paused").await;
		auth_tx.send_replace(second.clone());
		begin(second).await;
		becomes(true, "reconnected without a ping").await;
		assert!(!wait.overdue(), "a stream that just started again");
		// This one's ping comes before its stream starts.
		pause().await;
		auth_tx.send_replace(third.clone());
		ping(third).await;
		tokio::time::sleep(Duration::from_millis(50)).await;
		begin(third).await;
		becomes(false, "reconnected").await;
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
		handler(rx, socket, authorization_rx).spawn(handle.start.waiter(), stop.clone(), worker(&stop));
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
			handler(rx, socket, authorization_rx).spawn(start.waiter(), stop.clone(), worker(&stop));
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
		handler(rx, socket, authorization_rx).spawn(start.waiter(), stop.clone(), worker(&stop));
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
	/// stereo/5.1/7.1/7.1.4, 5/10 ms packets, quality, encryption and no, single or
	/// duplicated `StartB`. Started cycles must deliver audio to the authorized
	/// endpoint; every completed stop must have released the port.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn hundred_real_audio_sessions_release_a_fixed_port() {
		use crate::session::stream::test_support::{
			construct_on_fixed_port, fixed_udp_port, udp_port_can_be_taken, udp_port_open_here,
		};
		let port = fixed_udp_port();
		let mut ledger = crate::session::keys::KeyLedger::default();
		for cycle in 0..100u32 {
			let stop = ShutdownManager::new();
			let folder = tempfile::tempdir().unwrap();
			let audio = construct_on_fixed_port(port, async || {
				AudioStream::new(
					AudioStreamConfig {
						port,
						microphone: false,
						..Default::default()
					},
					"127.0.0.1".into(),
					AudioSource::Pulse,
					Some(folder.path()),
					stop.clone(),
				)
				.await
			})
			.await
			.unwrap_or_else(|e| panic!("cycle {cycle}: {e}"));
			assert!(cycle > 0 || !udp_port_can_be_taken(port));
			let (channels, mask) = [
				(AudioChannels::Stereo, 0x3),
				(AudioChannels::Surround51, 0x3f),
				(AudioChannels::Surround71, 0x63f),
				(AudioChannels::Surround714, 0x2d63f),
			][cycle as usize % 4];
			let context = AudioStreamContext {
				packet_duration_ms: if (cycle / 3) % 2 == 0 { 5 } else { 10 },
				qos: false,
				audio_config: AudioConfig::from_channels(channels, mask, cycle % 2 == 0),
				encrypt_audio: cycle % 4 < 2,
				listening: Default::default(),
				sound_on_pc: false,
				..Default::default()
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

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn extended_audio_loopback_changes_codec_and_layout_on_resume() {
		use self::dolby::{CHUNK_BYTES, CHUNK_HEADER_BYTES, CHUNK_PAYLOAD_BYTES, DolbyCodec, DolbyFraming};
		use self::pcm::PcmFraming;
		use crate::crypto::decrypt_cbc;
		use crate::session::keys::{KeyLedger, RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		use crate::session::stream::test_support::{construct_on_fixed_port, fixed_udp_port};

		let stop = ShutdownManager::new();
		let folder = tempfile::tempdir().unwrap();
		let port = fixed_udp_port();
		let audio = construct_on_fixed_port(port, async || {
			AudioStream::new(
				AudioStreamConfig {
					port,
					microphone: false,
					..Default::default()
				},
				"127.0.0.1".into(),
				AudioSource::Pulse,
				Some(folder.path()),
				stop.clone(),
			)
			.await
		})
		.await
		.unwrap();
		let server = ("127.0.0.1", port);
		let sequence = |data: &[u8]| u16::from_be_bytes(data[2..4].try_into().unwrap());
		let timestamp = |data: &[u8]| u32::from_be_bytes(data[4..8].try_into().unwrap());
		let mut context = AudioStreamContext {
			packet_duration_ms: 5,
			encrypt_audio: true,
			codec: AudioCodec::Pcm(PcmFraming::Foundation),
			audio_config: AudioConfig::from_channels(AudioChannels::Surround51, 0x3f, true),
			..Default::default()
		};
		let authorize = |epoch| {
			let mut auth =
				StreamAuthorization::new(AuthorizationGeneration::new(epoch), "127.0.0.1".parse().unwrap()).unwrap();
			auth.require_session_id();
			auth
		};
		let mut ledger = KeyLedger::default();
		let mut keys_for = |epoch| {
			ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes([epoch as u8; 16]),
				RemoteInputKeyId::new(epoch),
			))
		};
		let mut auth = authorize(1);
		let mut keys = keys_for(1);
		let (authorizations, auth_rx) = watch::channel(auth.clone());
		let (_keys, keys_rx) = watch::channel(keys.clone());
		let handle = audio
			.start(context.clone(), keys_rx, auth.generation(), auth_rx)
			.unwrap();
		let mut cases = vec![(context.codec, AudioChannels::Surround51, 2880, 5)];
		for (codec, bitrate, channels, framing) in [
			(
				DolbyCodec::Ac3,
				640_000,
				AudioChannels::Surround51,
				DolbyFraming::Foundation,
			),
			(
				DolbyCodec::Eac3,
				384_000,
				AudioChannels::Stereo,
				DolbyFraming::Foundation,
			),
			(
				DolbyCodec::Ac3,
				640_000,
				AudioChannels::Surround51,
				DolbyFraming::Rubylight,
			),
			(
				DolbyCodec::Eac3,
				256_000,
				AudioChannels::Stereo,
				DolbyFraming::Rubylight,
			),
			(
				DolbyCodec::Eac3,
				768_000,
				AudioChannels::Surround51,
				DolbyFraming::Rubylight,
			),
			(
				DolbyCodec::Eac3,
				768_000,
				AudioChannels::Surround51,
				DolbyFraming::Rubylight,
			),
		] {
			if dolby::available(codec) {
				cases.push((
					AudioCodec::Dolby {
						codec,
						bitrate,
						framing,
					},
					channels,
					(bitrate / 250) as usize,
					32,
				));
			}
		}
		cases.push((AudioCodec::Opus, AudioChannels::Surround714, 0, 5));
		for (index, (codec, channels, payload_len, step)) in cases.into_iter().enumerate() {
			let rubylight = matches!(
				codec,
				AudioCodec::Dolby {
					framing: DolbyFraming::Rubylight,
					..
				}
			);
			let chunks = if rubylight {
				payload_len.div_ceil(CHUNK_BYTES)
			} else {
				1
			};

			let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
			if index == 0 {
				handle.trigger();
			} else {
				let epoch = index as u32 + 1;
				handle.pause_for_reconfigure().await.unwrap();
				auth = authorize(u64::from(epoch));
				keys = keys_for(epoch);
				let changed_layout = context.audio_config.channels != channels;
				context.codec = codec;
				context.audio_config = AudioConfig::from_channels(channels, 0, true);
				authorizations.send_replace(auth.clone());
				handle
					.reconfigure(context.clone(), changed_layout, auth.generation(), keys.clone())
					.await
					.unwrap();
			}
			let mut ping = auth.ping_payload(MediaStream::Audio).as_bytes().to_vec();
			ping.extend(1u32.to_be_bytes());
			client.send_to(&ping, server).await.unwrap();
			tokio::time::timeout(Duration::from_secs(3), async {
				let mut block = Vec::new();
				let mut buf = [0; 4096];
				while block.len() < 5 {
					let size = client.recv(&mut buf).await.unwrap();
					let packet = &buf[..size];
					if block.is_empty() && (packet[1] != 97 || sequence(packet) % 4 != 0) {
						continue;
					}
					block.push(packet.to_vec());
				}
				let base = sequence(&block[0]);
				let padded = block[0].len() - 12;
				for (index, packet) in block[..4].iter().enumerate() {
					assert_eq!((packet[1], packet.len()), (97, 12 + padded), "{codec}");
					assert_eq!(sequence(packet), base + index as u16);
					assert_eq!(timestamp(packet), u32::from(base + index as u16) / chunks as u32 * step);
				}
				let repair = &block[4];
				assert_eq!((repair[1], repair.len()), (127, 24 + padded));
				assert_eq!(repair[12], 0);
				assert_eq!(&repair[14..16], &base.to_be_bytes());
				assert_eq!(&repair[16..20], &timestamp(&block[0]).to_be_bytes());

				let mut shards: Vec<Option<Vec<u8>>> =
					block[..4].iter().map(|packet| Some(packet[12..].to_vec())).collect();
				shards.extend([Some(repair[24..].to_vec()), None]);
				let lost = shards[1].take().unwrap();
				let mut fec = fec_rs::ReedSolomon::new(4, 2).unwrap();
				fec.set_parity_matrix(rtp::AUDIO_PARITY.as_flattened()).unwrap();
				fec.reconstruct(&mut shards).unwrap();
				let recovered = shards[1].as_deref().unwrap();
				assert_eq!(recovered, lost);
				for (index, shard) in shards.iter().take(4).enumerate() {
					let seq = base + index as u16;
					let payload = decrypt_cbc(
						shard.as_deref().unwrap(),
						keys.key().as_bytes(),
						&rtp::audio_iv(keys.key_id(), seq),
					)
					.unwrap();
					if rubylight {
						assert_eq!(payload.len(), CHUNK_PAYLOAD_BYTES);
						let chunk = usize::from(seq) % chunks;
						let first = chunk == 0;
						let last = chunk + 1 == chunks;
						let frame = seq / chunks as u16;
						let [low, high] = frame.to_le_bytes();
						assert_eq!(
							payload[..CHUNK_HEADER_BYTES],
							[1, u8::from(first) | (u8::from(last) << 1), low, high]
						);
						if first {
							assert_eq!(payload[CHUNK_HEADER_BYTES..][..2], [0x0b, 0x77]);
						}
						if last {
							let tail = CHUNK_HEADER_BYTES + payload_len - chunk * CHUNK_BYTES;
							assert!(payload[tail..].iter().all(|&byte| byte == 0));
						}
					} else {
						if payload_len != 0 {
							assert_eq!(payload.len(), payload_len, "{codec}");
						}
						match codec {
							AudioCodec::Pcm(_) => assert!(payload.iter().all(|&sample| sample == 0)),
							AudioCodec::Dolby { .. } => assert_eq!(&payload[..2], &[0x0b, 0x77]),
							AudioCodec::Opus => assert!(!payload.is_empty()),
						}
					}
				}
			})
			.await
			.unwrap_or_else(|_| panic!("missing audio or FEC for {codec}"));
		}
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(3), stop.wait_shutdown_complete())
			.await
			.unwrap();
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
		handler(rx, socket, authorization_rx).spawn(start.waiter(), stop.clone(), worker(&stop));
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
