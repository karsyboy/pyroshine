use std::path::Path;
use std::sync::Arc;

use async_shutdown::ShutdownManager;
#[cfg(test)]
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use self::desktop::DesktopAudio;
use self::encoder::{AudioEncoder, PacketLink};
use self::pipewire::{MixOutput, SessionAudio, SessionStream};
use crate::session::error::{StreamError, StreamSetupError, Worker};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartLatch, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::qos::{self, MediaClass};
use crate::session::stream::{MediaDemand, ReadableUdpSocket};
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

mod config;
mod delivery;
mod desktop;
mod encoder;
mod frame_queue;
mod headphones;
mod interval_timer;
mod listening;
mod microphone;
mod night;
pub(crate) mod pcm;
pub(crate) mod pipewire;
mod redundancy;
mod rtp;
mod speakers;

pub(crate) use self::config::{ALL_AUDIO_CONFIGS, OPUS_HIGH_SURROUND714, OPUS_SURROUND714};
pub use self::config::{
	AudioChannels, AudioConfig, AudioQuality, AudioStreamConfig, AudioStreamContext, OpusStreamConfig, SurroundParams,
	SurroundParamsError,
};
use self::delivery::PacketHandler;
use self::delivery::Unconnected;
pub(crate) use self::delivery::{AudioPacketMessage, DirectAudioTarget, DirectSendOutcome};
pub(crate) use self::frame_queue::{AudioFrame, AudioFrameReceiver, AudioFrameSender, audio_frame_channel};
pub(crate) use self::listening::ListeningSwitches;
pub use self::listening::{Listening, ListeningChoice};
pub use self::pcm::AudioCodec;
pub(crate) use self::pipewire::AudioSockets;
pub(crate) use self::redundancy::Repeats;

/// The sample rate of every capture, and of the encoder.
pub(crate) const CAPTURE_SAMPLE_RATE: u32 = 48_000;

/// Handle returned by `AudioStream::start` that gates the encoder and packet handler.
///
/// The encoder and packet handler are registered and spawned immediately, then
/// wait on a persistent [`StartLatch`] until `trigger()`. The audio source
/// runs from the start (it only mixes audio, no network impact).
#[derive(Clone)]
pub(crate) struct AudioStartHandle {
	start: StartLatch,
	packet_tx: mpsc::Sender<AudioPacketMessage>,
	encoder_reconfigure_tx: crossbeam_channel::Sender<AudioEncoderReconfigure>,
	source_reconfigure_tx: crossbeam_channel::Sender<AudioReconfigure>,
	/// The client may switch these during its stream.
	listening: Arc<ListeningSwitches>,
	unconnected: Arc<Unconnected>,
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
			source_reconfigure_tx: crossbeam_channel::unbounded().0,
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			unconnected: Default::default(),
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

/// What the audio source is told at each new epoch.
pub(crate) struct AudioReconfigure {
	generation: AuthorizationGeneration,
	/// The channels or the packet duration changed.
	reconfigure_capture: bool,
	channels: AudioChannels,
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

	/// The client's audio connection has not reached this host, although it is
	/// overdue: clients open it when their stream starts.
	pub(crate) fn unconnected(&self) -> bool {
		const OVERDUE: std::time::Duration = std::time::Duration::from_secs(5);
		self.unconnected.time().is_some_and(|waiting| waiting > OVERDUE)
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
			let (applied, waiting) = tokio::sync::oneshot::channel();
			self.source_reconfigure_tx
				.send(AudioReconfigure {
					generation,
					reconfigure_capture,
					channels: context.capture_channels(),
					packet_duration_ms: context.packet_duration_ms,
					applied,
				})
				.map_err(|_| STOPPED)?;
			waiting.await.map_err(|_| STOPPED)?.map_err(|error| {
				tracing::warn!(%error, "The audio source cannot use the new settings");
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
	/// The launched application plays into the session's own PipeWire (Game
	/// Mode), in this layout until the client negotiates its stream.
	Session { channels: AudioChannels },
	/// The desktop's default output, recorded through PipeWire (Desktop
	/// Mode); `capture: false` streams silence.
	Desktop { capture: bool },
}

/// The opened source.
enum Source {
	Session(SessionAudio),
	Desktop { capture: bool },
}

pub(crate) struct AudioStream {
	source: Source,
	pub(crate) desktop_sink: Option<String>,
	udp_socket: ReadableUdpSocket,
	/// The client's microphone; `None` when `[stream.audio] microphone` is off.
	microphone: Option<microphone::MicrophoneSocket>,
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

	/// Where the application finds the session's sound server; `None` in
	/// Desktop Mode.
	pub(crate) fn sockets(&self) -> Option<&AudioSockets> {
		match &self.source {
			Source::Session(server) => Some(server.sockets()),
			Source::Desktop { .. } => None,
		}
	}

	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		source: AudioSource,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, StreamSetupError> {
		// Its own per application unit: a benchmark beside the server must not
		// replace the server's sockets.
		let directory = dirs::runtime_dir()
			.ok_or(StreamSetupError::NoRuntimeDirectory)?
			.join(crate::session::session_runtime_subdir());
		Self::new_in(config, address, source, stop, &directory).await
	}

	/// [`Self::new`] with the session's sound server in `directory`. Tests use
	/// a private directory: the fixed production path may belong to a live session.
	async fn new_in(
		config: AudioStreamConfig,
		address: String,
		source: AudioSource,
		stop: ShutdownManager<SessionShutdownReason>,
		directory: &Path,
	) -> Result<Self, StreamSetupError> {
		let udp_socket = ReadableUdpSocket::bind((address.as_str(), config.port))
			.await
			.map_err(StreamSetupError::Socket)?;
		let microphone = bind_microphone(&config, &address).await;
		let source = match source {
			AudioSource::Desktop { capture } => Source::Desktop { capture },
			// Before the application launches: some look for a sound device only
			// when they start.
			AudioSource::Session { channels } => {
				let feed = microphone.as_ref().map(microphone::MicrophoneSocket::feed);
				let (directory, stop) = (directory.to_path_buf(), stop.clone());
				let server =
					tokio::task::spawn_blocking(move || SessionAudio::launch(&directory, channels, feed, stop))
						.await
						.map_err(|error| StreamSetupError::AudioSource(error.into()))??;
				Source::Session(server)
			},
		};
		Ok(Self {
			source,
			desktop_sink: None,
			udp_socket,
			microphone,
			stop,
			repeats: Default::default(),
			counters: Default::default(),
		})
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
		let direct = DirectAudioTarget::from_tokio(&self.udp_socket, authorization_rx.clone())
			.inspect_err(|e| tracing::warn!("Direct audio UDP clone failed, using channel fallback: {e}"))
			.ok()
			.map(Arc::new);
		let unconnected = direct.as_ref().map(|direct| direct.unconnected()).unwrap_or_default();
		let worker = WorkerGuard::register(&self.stop, SessionShutdownReason::AudioPacketHandlerStopped)?;
		PacketHandler {
			packets: packet_rx,
			socket: self.udp_socket,
			authorization: authorization_rx.clone(),
			generation,
			demand: demand.clone(),
			direct: direct.clone(),
		}
		.spawn(start.waiter(), self.stop.clone(), worker);

		// The microphone plays through the audio source below; receiving it
		// needs no start signal (the client sends only while it streams).
		let microphone_feed = self.microphone.as_ref().map(microphone::MicrophoneSocket::feed);
		if let Some(socket) = self.microphone {
			let _ = socket.spawn(keys_rx.clone(), authorization_rx, self.stop.clone());
		}

		// The audio source starts immediately: it has no network impact.
		let channels = context.capture_channels();
		let packet_duration_ms = context.packet_duration_ms;
		crate::session::negotiation::validate_audio_packet_duration(packet_duration_ms)
			.map_err(|error| StreamSetupError::AudioSource(error.into()))?;
		let (frame_tx, frame_rx) = audio_frame_channel(3);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let (source_reconfigure_tx, reconfigure_rx) = crossbeam_channel::unbounded();
		// A desktop's sound is taken from the PC's own server.
		let has_own_server = matches!(self.source, Source::Session(_));
		match self.source {
			// Its microphone exists since the server started.
			Source::Session(server) => server.stream(SessionStream {
				channels,
				packet_duration_ms,
				output: MixOutput {
					generation,
					frame_tx,
					frame_recycle_rx,
					demand: demand.clone(),
					counters: self.counters,
				},
				reconfigure_rx,
			})?,
			Source::Desktop { capture } => DesktopAudio {
				remote: crate::runtime::desktop_pipewire_remote(),
				capture,
				sink: self.desktop_sink,
				channels,
				packet_duration_ms,
				generation,
				frame_tx,
				frame_recycle_rx,
				reconfigure_rx,
				microphone: microphone_feed,
			}
			.spawn(self.stop.clone())
			.map_err(|error| StreamSetupError::AudioSource(error.into()))?,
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
			has_own_server,
			repeats: self.repeats,
		}
		.spawn(self.stop)?;

		Ok(AudioStartHandle {
			start,
			packet_tx,
			encoder_reconfigure_tx,
			source_reconfigure_tx,
			listening,
			unconnected,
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
			socket: ReadableUdpSocket::from_tokio(socket).unwrap(),
			authorization,
			generation: AuthorizationGeneration::new(1),
			demand: MediaDemand::new(),
			direct: None,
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

	/// TEST-001: the real audio owners — audio source, Opus encoder thread and
	/// UDP packet handler — through 100 sessions on one fixed port, alternating
	/// stereo/5.1/7.1/7.1.4, 5/10 ms packets, quality, encryption and no, single or
	/// duplicated `StartB`. Started cycles must deliver audio to the authorized
	/// endpoint; every completed stop must have released the port. The source is
	/// Desktop Mode's silence, which needs no sound server on the host.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn hundred_real_audio_sessions_release_a_fixed_port() {
		sessions_release_a_fixed_port(100, AudioSource::Desktop { capture: false }).await;
	}

	/// The same with the session's own PipeWire.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	#[ignore = "needs pipewire and WirePlumber 0.5: MOONSHINE_TEST_PIPEWIRE=1"]
	async fn real_game_mode_audio_sessions_release_a_fixed_port() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_PIPEWIRE").is_some(),
			"set MOONSHINE_TEST_PIPEWIRE=1"
		);
		let channels = AudioChannels::Stereo;
		sessions_release_a_fixed_port(12, AudioSource::Session { channels }).await;
	}

	async fn sessions_release_a_fixed_port(sessions: u32, source: AudioSource) {
		let runtime_dir = tempfile::tempdir().unwrap();
		use crate::session::stream::test_support::{construct_on_fixed_port, fixed_udp_port, udp_port_open_here};
		let port = fixed_udp_port();
		let mut ledger = crate::session::keys::KeyLedger::default();
		for cycle in 0..sessions {
			let stop = ShutdownManager::new();
			let audio = construct_on_fixed_port(port, async || {
				AudioStream::new_in(
					AudioStreamConfig {
						port,
						microphone: false,
						..Default::default()
					},
					"127.0.0.1".into(),
					source,
					stop.clone(),
					runtime_dir.path(),
				)
				.await
			})
			.await
			.unwrap_or_else(|e| panic!("cycle {cycle}: {e}"));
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
