//! Encodes captured audio with Opus or as PCM, on its own thread.

use std::sync::Arc;
use std::time::Duration;

use async_shutdown::ShutdownManager;
use crossbeam_channel::{RecvTimeoutError, TryRecvError};
use tokio::sync::mpsc;

use super::listening::Listener;
use super::pcm::{AudioCodec, PcmPacketizer};
use super::pulse_server::AudioFrame;
use super::redundancy::{Repeater, Repeats};
use super::rtp::{MAX_OPUS_PAYLOAD_SIZE, NR_PARITY_SHARDS, RtpPacketizer, audio_iv};
use super::speakers::{self, Speakers};
use super::{
	AudioEncoderReconfigure, AudioFrameReceiver, AudioPacketMessage, AudioStreamContext, DirectAudioTarget,
	DirectSendOutcome, ListeningSwitches, OpusStreamConfig,
};
use crate::crypto::encrypt_cbc_in_place;
use crate::session::error::StreamSetupError;
use crate::session::ids::AuthorizationGeneration;
use crate::session::keys::ActiveKeys;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::cipher::{MediaAead, MediaStream};

/// Empty frames handed to the audio source when encoding starts.
const SEED_FRAMES: usize = 3;

/// What the encoder needs from the stream it serves.
pub(super) struct AudioEncoder {
	pub sample_rate: u32,
	pub context: AudioStreamContext,
	pub generation: AuthorizationGeneration,
	/// The keys published with `generation`. Not read from the session's watch
	/// later: a newer resume may have published others by then, and its PLAY
	/// reconfigures the encoder with its own.
	pub keys: ActiveKeys,
	pub frames: AudioFrameReceiver,
	/// Returns encoded frames to the audio source.
	pub recycle: crossbeam_channel::Sender<AudioFrame>,
	pub packets: PacketLink,
	pub reconfigure: crossbeam_channel::Receiver<AudioEncoderReconfigure>,
	/// Nothing is encoded before the client's `StartB`.
	pub start: StartWaiter,
	/// Whether a client wants encoded audio.
	pub demand: MediaDemand,
	pub listening: Arc<ListeningSwitches>,
	/// Applications play into the session's own sound server, not the PC's.
	pub has_own_server: bool,
	/// When to send packets twice.
	pub repeats: Arc<Repeats>,
}

/// Makes the packets' payloads.
enum Payloads {
	/// One for each captured frame.
	Opus(opus::MSEncoder),
	/// Of a fixed size, whatever the frames'.
	Pcm(PcmPacketizer),
}

impl Payloads {
	fn new(sample_rate: u32, context: &AudioStreamContext) -> Result<Self, StreamSetupError> {
		Ok(match context.codec {
			AudioCodec::Opus => Self::Opus(create_encoder(sample_rate, context)?),
			AudioCodec::Pcm(framing) => Self::Pcm(PcmPacketizer::new(framing, context.audio_config.channels)),
		})
	}
}

/// Where encoded packets go.
pub(super) struct PacketLink {
	/// The packet handler, which also orders epochs.
	pub handler: mpsc::Sender<AudioPacketMessage>,
	/// Sends straight from the encoder thread when the endpoint allows it.
	pub direct: Option<Arc<DirectAudioTarget>>,
}

impl PacketLink {
	/// False when the packet handler is gone.
	fn send(&self, generation: AuthorizationGeneration, bytes: &[u8]) -> bool {
		if let Some(direct) = &self.direct {
			match direct.try_send(generation, bytes) {
				DirectSendOutcome::Sent | DirectSendOutcome::Drop => return true,
				DirectSendOutcome::FallbackChannel => direct.note_queued(),
			}
		}
		let sent = self
			.handler
			.blocking_send(AudioPacketMessage::Packet {
				generation,
				data: bytes.to_vec(),
			})
			.is_ok();
		if !sent && let Some(direct) = &self.direct {
			direct.note_drained();
		}
		sent
	}

	/// Tell the packet handler that `generation` starts, and wait until it did.
	fn begin_epoch(&self, generation: AuthorizationGeneration, qos: bool) -> Result<(), StreamSetupError> {
		let (ready, waiting) = tokio::sync::oneshot::channel();
		self.handler
			.blocking_send(AudioPacketMessage::BeginEpoch { generation, qos, ready })
			.map_err(|_| StreamSetupError::PacketHandlerEnded)?;
		waiting
			.blocking_recv()
			.map_err(|_| StreamSetupError::PacketHandlerEnded)
	}
}

impl AudioEncoder {
	fn aead(&self) -> Option<MediaAead> {
		(self.context.encrypt_audio && self.keys.audio_aead()).then(|| MediaAead::new(MediaStream::Audio, &self.keys))
	}

	/// Start the encoder thread. It ends with the session; a thread that ends
	/// on its own stops the session.
	pub fn spawn(self, stop: ShutdownManager<SessionShutdownReason>) -> Result<(), StreamSetupError> {
		let stream_config = &self.context.audio_config.stream_config;
		tracing::debug!(
			sample_rate = self.sample_rate,
			channels = stream_config.channels as u8,
			streams = stream_config.streams,
			coupled_streams = stream_config.coupled_streams,
			complexity = self.context.audio_config.opus_complexity,
			codec = %self.context.codec,
			redundancy = self.context.redundancy,
			"Starting audio encoder"
		);
		let payloads = Payloads::new(self.sample_rate, &self.context)?;
		let worker = WorkerGuard::register(&stop, SessionShutdownReason::AudioEncoderStopped)?;
		let thread = EncoderThread {
			payloads,
			rtp: RtpPacketizer::new(self.context.timestamp_step()),
			repeater: self.context.repeater(&self.repeats),
			encrypt: self.context.encrypt_audio,
			aead: self.aead(),
			listener: Listener::new(self.listening.clone(), &self.context),
			speakers: None,
			link: self,
			stop,
		};
		std::thread::Builder::new()
			.name("audio-encode".to_string())
			.spawn(move || {
				let _worker = worker;
				thread.run();
				tracing::debug!("Audio encoder stopped.");
			})
			.map_err(|source| StreamSetupError::Thread {
				name: "audio encoder",
				source,
			})?;
		Ok(())
	}
}

/// The Opus bitrate actually encoded: the configured bitrate, capped by what
/// fits Moonlight's audio packets at the negotiated duration.
pub(super) fn opus_bitrate(stream_config: &OpusStreamConfig, packet_duration_ms: u32) -> u32 {
	stream_config
		.bitrate
		.min((MAX_OPUS_PAYLOAD_SIZE as u32 * 8 * 1000) / packet_duration_ms.max(1))
}

fn create_encoder(sample_rate: u32, context: &AudioStreamContext) -> Result<opus::MSEncoder, StreamSetupError> {
	let stream_config = &context.audio_config.stream_config;
	let failed = |step| move |source| StreamSetupError::Opus { step, source };
	let mut encoder = opus::MSEncoder::new(
		sample_rate,
		stream_config.streams,
		stream_config.coupled_streams,
		&stream_config.mapping[..stream_config.channels as usize],
		opus::Application::LowDelay,
	)
	.map_err(failed("create"))?;
	encoder
		.set_complexity(context.audio_config.opus_complexity)
		.map_err(failed("set the complexity of"))?;
	encoder
		.set_vbr(false)
		.map_err(failed("disable the variable bitrate of"))?;
	encoder
		.set_bitrate(opus::Bitrate::Bits(
			opus_bitrate(stream_config, context.packet_duration_ms) as i32,
		))
		.map_err(failed("set the bitrate of"))?;
	Ok(encoder)
}

struct EncoderThread {
	payloads: Payloads,
	rtp: RtpPacketizer,
	repeater: Option<Repeater>,
	encrypt: bool,
	/// Seals the packets of a client that wants them authenticated.
	aead: Option<MediaAead>,
	listener: Listener,
	speakers: Option<Speakers>,
	link: AudioEncoder,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl EncoderThread {
	fn run(mut self) {
		if !self.wait_for_start() {
			return;
		}
		self.follow_speakers(&self.link.context.clone());
		for _ in 0..SEED_FRAMES {
			self.recycle(Vec::new());
		}
		while let Some(mut frame) = self.next_frame() {
			let delivered = self.encode(&mut frame.buf);
			self.recycle(frame.buf);
			if !delivered {
				tracing::debug!("The audio packet handler ended.");
				return;
			}
		}
	}

	/// Serve reconfigurations until the client starts the stream: a reconnect
	/// may negotiate with a session whose client never sent `StartB`.
	fn wait_for_start(&mut self) -> bool {
		while !self.stop.is_shutdown_triggered() {
			if self.link.start.is_open() {
				return true;
			}
			match self.link.reconfigure.recv_timeout(Duration::from_millis(5)) {
				Ok(command) => {
					if !self.reconfigure(command) {
						return false;
					}
				},
				Err(RecvTimeoutError::Timeout) => {},
				Err(RecvTimeoutError::Disconnected) => return false,
			}
		}
		tracing::debug!("Audio encoder stopped before start signal.");
		false
	}

	/// The next frame to encode; `None` when the encoder is done.
	fn next_frame(&mut self) -> Option<AudioFrame> {
		while !self.stop.is_shutdown_triggered() {
			match self.link.reconfigure.try_recv() {
				Ok(command) => {
					if !self.reconfigure(command) {
						return None;
					}
					continue;
				},
				Err(TryRecvError::Empty) => {},
				Err(TryRecvError::Disconnected) => return None,
			}
			// Wait directly on the single frame channel (no crossbeam `select!`
			// registration/unregistration every 5 ms).
			match self.link.frames.recv_timeout(Duration::from_millis(25)) {
				Ok(frame) if frame.generation == self.link.generation && self.link.demand.wanted() => {
					return Some(frame);
				},
				// While no client receives audio (PERF-001), the PCM is
				// returned unencoded; Pulse keeps serving the application.
				Ok(frame) => self.recycle(frame.buf),
				Err(RecvTimeoutError::Timeout) => {},
				Err(RecvTimeoutError::Disconnected) => {
					tracing::debug!("The audio source ended.");
					return None;
				},
			}
		}
		None
	}

	fn recycle(&self, buf: Vec<f32>) {
		let _ = self.link.recycle.try_send(AudioFrame {
			buf,
			capture_ts_ms: 0,
			generation: self.link.generation,
		});
	}

	/// Start the epoch of `command`. False if the encoder cannot go on.
	fn reconfigure(&mut self, command: AudioEncoderReconfigure) -> bool {
		let result = self.begin_epoch(command.context, command.generation, command.keys);
		let applied = result.is_ok();
		let _ = command.applied.send(result);
		applied
	}

	/// Play on the PC as `context` asks, without a gap when nothing changes.
	fn follow_speakers(&mut self, context: &AudioStreamContext) {
		let channels = context.capture_channels() as u8;
		if !(context.sound_on_pc && self.link.has_own_server) {
			self.speakers = None;
		} else if self.speakers.as_ref().map(Speakers::channels) != Some(channels) {
			self.speakers = Some(Speakers::start(channels, speakers::desktop_server()));
		}
	}

	fn begin_epoch(
		&mut self,
		context: AudioStreamContext,
		generation: AuthorizationGeneration,
		keys: ActiveKeys,
	) -> Result<(), StreamSetupError> {
		self.payloads = Payloads::new(self.link.sample_rate, &context)?;
		self.rtp = RtpPacketizer::new(context.timestamp_step());
		self.repeater = context.repeater(&self.link.repeats);
		self.encrypt = context.encrypt_audio;
		self.listener = Listener::new(self.link.listening.clone(), &context);
		self.follow_speakers(&context);
		self.link.generation = generation;
		self.link.keys = keys;
		while let Ok(stale) = self.link.frames.try_recv() {
			self.recycle(stale.buf);
		}
		let qos = context.qos;
		self.link.context = context;
		self.aead = self.link.aead();
		self.link.packets.begin_epoch(generation, qos)
	}

	/// Encode one frame and send its packets. False when the packet handler is
	/// gone.
	fn encode(&mut self, captured: &mut [f32]) -> bool {
		if let Some(speakers) = &self.speakers {
			speakers.play(captured);
		}
		let pcm = self.listener.process(captured);
		match &mut self.payloads {
			Payloads::Opus(opus) => match opus.encode_float(pcm, &mut self.rtp.payload()[..MAX_OPUS_PAYLOAD_SIZE]) {
				Ok(encoded) => self.send_packet(encoded),
				Err(error) => {
					tracing::warn!("Failed to encode audio: {error}");
					if let Err(error) = opus.reset_state() {
						tracing::warn!("Failed to reset Opus encoder state: {error}");
					}
					true
				},
			},
			Payloads::Pcm(packetizer) => {
				packetizer.push(pcm);
				while let Payloads::Pcm(packetizer) = &mut self.payloads
					&& let Some(payload_len) = packetizer.next_packet(self.rtp.payload())
				{
					if !self.send_packet(payload_len) {
						return false;
					}
				}
				true
			},
		}
	}

	/// Send the packet whose payload is ready, an earlier one again if the client
	/// loses packets, and the repair packets of a block that is now complete.
	fn send_packet(&mut self, payload_len: usize) -> bool {
		let payload_len = if let Some(aead) = &self.aead {
			// Every epoch and every round of the sequence number counts on where the key stopped.
			if self.rtp.sequence_number() == 0 {
				let nonces = self.link.keys.material().nonces();
				let Ok(round) = nonces.audio_rounds.reserve(1) else {
					tracing::warn!("The key of the audio stream is used up");
					return true;
				};
				self.rtp.begin_round(round as u32);
			}
			let (header, counter, payload) = self.rtp.unsealed();
			let Some(sealed) = aead.seal(counter, &header, payload, payload_len) else {
				tracing::warn!("Failed to encrypt audio");
				return true;
			};
			sealed
		} else if self.encrypt {
			let iv = audio_iv(self.link.keys.key_id(), self.rtp.sequence_number());
			let key = self.link.keys.key();
			match encrypt_cbc_in_place(self.rtp.payload(), payload_len, key.as_bytes(), &iv) {
				Ok(encrypted) => encrypted,
				Err(error) => {
					tracing::warn!("Failed to encrypt audio: {error}");
					return true;
				},
			}
		} else {
			payload_len
		};
		let (packets, generation) = (&self.link.packets, self.link.generation);
		let packet = self.rtp.finish(payload_len);
		if !packets.send(generation, packet) {
			return false;
		}
		if let Some(repeater) = &mut self.repeater
			&& let Some(repeat) = repeater.sent(packet, &self.link.repeats)
			&& !packets.send(generation, repeat)
		{
			return false;
		}
		(0..NR_PARITY_SHARDS).all(|index| {
			self.rtp
				.repair(index)
				.is_none_or(|repair| packets.send(generation, repair))
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::crypto::encrypt_cbc;
	use crate::session::keys::RemoteInputKeyId;
	use crate::session::stream::audio::config::OPUS_HIGH_STEREO;
	use crate::session::stream::audio::rtp::{AUDIO_PARITY, MAX_PACKET_SIZE, MAX_SHARD_SIZE};

	#[test]
	fn configured_opus_complexities_encode_audio_frames() {
		for complexity in [0, 6, 10] {
			let mut context = AudioStreamContext {
				packet_duration_ms: 10,
				..Default::default()
			};
			context.audio_config.stream_config = OPUS_HIGH_STEREO.clone();
			context.audio_config.opus_complexity = complexity;
			let mut encoder = create_encoder(48_000, &context).unwrap();
			assert_eq!(encoder.get_complexity().unwrap(), complexity);
			let pcm = vec![0.0f32; 480];
			let mut encoded = [0u8; MAX_OPUS_PAYLOAD_SIZE];
			assert!(encoder.encode_float(&pcm, &mut encoded).unwrap() > 0);
		}
	}

	/// No counter is used twice under a key, however often its client reconnects, and the repair
	/// packets name the round that a lost packet's header has.
	#[tokio::test]
	async fn authenticated_packets_never_repeat_a_counter() {
		use crate::session::keys::{KeyLedger, RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		use crate::session::stream::cipher::{SessionCipher, SessionCiphers};
		let stop = ShutdownManager::new();
		let start = crate::session::lifecycle::StartLatch::new();
		let mut ledger = KeyLedger::default();
		let mut publish = || {
			let keys = ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes([1; 16]),
				RemoteInputKeyId::new(77),
			));
			keys.choose_ciphers(SessionCiphers {
				stream: SessionCipher::Aes128Gcm,
				audio_aead: true,
			});
			keys
		};
		let (frames, frame_rx) = super::super::audio_frame_channel(16);
		let (recycle, _recycled) = crossbeam_channel::bounded(16);
		let (packets, mut packet_rx) = mpsc::channel(32);
		let (commands, command_rx) = crossbeam_channel::unbounded();
		let context = AudioStreamContext {
			packet_duration_ms: 5,
			encrypt_audio: true,
			..Default::default()
		};
		let keys = publish();
		let aead = MediaAead::new(MediaStream::Audio, &keys);
		AudioEncoder {
			sample_rate: 48_000,
			context: context.clone(),
			generation: AuthorizationGeneration::new(1),
			keys,
			frames: frame_rx,
			recycle,
			packets: PacketLink {
				handler: packets,
				direct: None,
			},
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: Default::default(),
			reconfigure: command_rx,
			start: start.waiter(),
			demand: crate::session::stream::MediaDemand::new(),
		}
		.spawn(stop.clone())
		.unwrap();
		start.open();
		for epoch in 0..2u64 {
			let generation = AuthorizationGeneration::new(epoch + 1);
			if epoch > 0 {
				let (applied, done) = tokio::sync::oneshot::channel();
				commands
					.send(AudioEncoderReconfigure {
						context: context.clone(),
						generation,
						keys: publish(),
						applied,
					})
					.unwrap();
				let begun = packet_rx.recv().await;
				let Some(AudioPacketMessage::BeginEpoch { ready, .. }) = begun else {
					panic!("expected the epoch");
				};
				ready.send(()).unwrap();
				done.await.unwrap().unwrap();
			}
			for index in 0..6u64 {
				if index < 4 {
					let frame = AudioFrame {
						buf: vec![0.5; 480],
						capture_ts_ms: 0,
						generation,
					};
					frames.send(frame).unwrap();
				}
				let packet = tokio::time::timeout(std::time::Duration::from_secs(5), packet_rx.recv()).await;
				let Some(AudioPacketMessage::Packet { data, .. }) = packet.unwrap() else {
					panic!("expected a packet");
				};
				if index < 4 {
					let round = u32::from_be_bytes(data[8..12].try_into().unwrap());
					assert_eq!(u64::from(round), epoch, "each connection has a round of its own");
					let opened = aead.open(epoch << 16 | index, &data[..12], &data[12..]);
					assert!(opened.is_some_and(|opus| !opus.is_empty()), "{epoch} {index}");
				} else {
					assert_eq!(data[20..24], (epoch as u32).to_be_bytes(), "the block's round");
				}
			}
		}
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
	}

	/// Review 2026-10-05 PERF-001: while no client receives audio, PCM is
	/// recycled without being encoded; encoding resumes with demand.
	#[tokio::test]
	async fn no_encoding_without_media_demand() {
		use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		use std::time::Duration;
		let stop = ShutdownManager::new();
		let start = crate::session::lifecycle::StartLatch::new();
		let keys = crate::session::keys::KeyLedger::default().publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([1; 16]),
			RemoteInputKeyId::new(1),
		));
		let (_keys_tx, keys_rx) = tokio::sync::watch::channel(keys);
		let (frames, frame_rx) = super::super::audio_frame_channel(16);
		let (recycle, recycled) = crossbeam_channel::bounded(16);
		let (packets, mut packet_rx) = mpsc::channel(32);
		let (_commands, command_rx) = crossbeam_channel::unbounded();
		let demand = crate::session::stream::MediaDemand::new();
		demand.set(false);
		AudioEncoder {
			sample_rate: 48_000,
			context: AudioStreamContext {
				packet_duration_ms: 5,
				..Default::default()
			},
			generation: AuthorizationGeneration::new(1),
			keys: keys_rx.borrow().clone(),
			frames: frame_rx,
			recycle,
			packets: PacketLink {
				handler: packets,
				direct: None,
			},
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: Default::default(),
			reconfigure: command_rx,
			start: start.waiter(),
			demand: demand.clone(),
		}
		.spawn(stop.clone())
		.unwrap();
		start.open();
		let frame = || AudioFrame {
			buf: vec![0.5; 240],
			capture_ts_ms: 0,
			generation: AuthorizationGeneration::new(1),
		};
		for _ in 0..4 {
			frames.send(frame()).unwrap();
		}
		assert!(
			tokio::time::timeout(Duration::from_millis(200), packet_rx.recv())
				.await
				.is_err()
		);
		// The frames went back to the Pulse server (three pre-seeded plus four).
		let returned =
			tokio::task::spawn_blocking(move || (0..7).all(|_| recycled.recv_timeout(Duration::from_secs(1)).is_ok()))
				.await
				.unwrap();
		assert!(returned);
		demand.set(true);
		frames.send(frame()).unwrap();
		assert!(matches!(
			tokio::time::timeout(Duration::from_secs(2), packet_rx.recv()).await,
			Ok(Some(AudioPacketMessage::Packet {
				generation: AuthorizationGeneration::FIRST,
				..
			}))
		));
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(5), stop.wait_shutdown_complete())
			.await
			.unwrap();
	}

	/// Review 2026-10-05 STAB-002: a reconnect can reconfigure audio before
	/// the first `StartB`. The encoder applies it and activates the epoch for
	/// the PLAY's generation, but encodes nothing until `StartB`.
	#[tokio::test]
	async fn reconfiguration_is_served_before_start() {
		const SECOND: AuthorizationGeneration = AuthorizationGeneration::new(2);
		use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		use std::time::Duration;
		let stop = ShutdownManager::new();
		let start = crate::session::lifecycle::StartLatch::new();
		let mut ledger = crate::session::keys::KeyLedger::default();
		let initial = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([1; 16]),
			RemoteInputKeyId::new(1),
		));
		let (_keys_tx, keys_rx) = tokio::sync::watch::channel(initial);
		let (frames, frame_rx) = super::super::audio_frame_channel(16);
		let (recycle, _recycle_rx) = crossbeam_channel::bounded(16);
		let (packets, mut packet_rx) = mpsc::channel(32);
		let (commands, command_rx) = crossbeam_channel::unbounded();
		let context = AudioStreamContext {
			packet_duration_ms: 5,
			..Default::default()
		};
		AudioEncoder {
			sample_rate: 48_000,
			context: context.clone(),
			generation: AuthorizationGeneration::new(1),
			keys: keys_rx.borrow().clone(),
			frames: frame_rx,
			recycle,
			packets: PacketLink {
				handler: packets,
				direct: None,
			},
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: Default::default(),
			reconfigure: command_rx,
			start: start.waiter(),
			demand: crate::session::stream::MediaDemand::new(),
		}
		.spawn(stop.clone())
		.unwrap();
		let resumed = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([2; 16]),
			RemoteInputKeyId::new(2),
		));
		let (applied, waiting) = tokio::sync::oneshot::channel();
		commands
			.send(AudioEncoderReconfigure {
				generation: AuthorizationGeneration::new(2),
				keys: resumed,
				context: context.clone(),
				applied,
			})
			.unwrap();
		let Some(AudioPacketMessage::BeginEpoch {
			generation: SECOND,
			ready,
			..
		}) = tokio::time::timeout(Duration::from_secs(5), packet_rx.recv())
			.await
			.expect("reconfiguration before StartB must activate its epoch")
		else {
			panic!("expected the generation 2 epoch activation");
		};
		ready.send(()).unwrap();
		waiting.await.unwrap().unwrap();
		frames
			.send(AudioFrame {
				buf: vec![0.5; 240],
				capture_ts_ms: 0,
				generation: AuthorizationGeneration::new(2),
			})
			.unwrap();
		assert!(
			tokio::time::timeout(Duration::from_millis(100), packet_rx.recv())
				.await
				.is_err(),
			"no audio is encoded before StartB"
		);
		start.open();
		let Some(AudioPacketMessage::Packet { generation: SECOND, .. }) =
			tokio::time::timeout(Duration::from_secs(5), packet_rx.recv())
				.await
				.unwrap()
		else {
			panic!("expected a generation 2 packet after StartB");
		};
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(Duration::from_secs(5), stop.wait_shutdown_complete())
			.await
			.unwrap();
	}

	#[tokio::test]
	async fn reconnect_resets_encoder_keys_pcm_sequence_and_fec_together() {
		use crate::session::stream::audio::{AudioChannels, AudioConfig};
		use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		let stop = ShutdownManager::new();
		let start = crate::session::lifecycle::StartLatch::new();
		let mut ledger = crate::session::keys::KeyLedger::default();
		let initial = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([1; 16]),
			RemoteInputKeyId::new(1),
		));
		let (keys_tx, keys_rx) = tokio::sync::watch::channel(initial.clone());
		let (frames, frame_rx) = super::super::audio_frame_channel(16);
		let (recycle, _recycle_rx) = crossbeam_channel::bounded(16);
		let (packets, mut packet_rx) = mpsc::channel(32);
		let (commands, command_rx) = crossbeam_channel::unbounded();
		let mut context = AudioStreamContext {
			packet_duration_ms: 5,
			encrypt_audio: true,
			listening: Default::default(),
			sound_on_pc: false,
			..Default::default()
		};
		AudioEncoder {
			sample_rate: 48_000,
			context: context.clone(),
			generation: AuthorizationGeneration::new(1),
			keys: keys_rx.borrow().clone(),
			frames: frame_rx,
			recycle,
			packets: PacketLink {
				handler: packets,
				direct: None,
			},
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: Default::default(),
			reconfigure: command_rx,
			start: start.waiter(),
			demand: crate::session::stream::MediaDemand::new(),
		}
		.spawn(stop.clone())
		.unwrap();
		start.open();
		// Leave a partial old FEC group. A live key update must not rekey it.
		frames
			.send(AudioFrame {
				buf: vec![0.8; 480],
				capture_ts_ms: 0,
				generation: AuthorizationGeneration::new(1),
			})
			.unwrap();
		let _ = tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
			.await
			.unwrap()
			.unwrap();
		// Updating the shared key alone cannot split the current FEC group.
		keys_tx.send_replace(ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([9; 16]),
			RemoteInputKeyId::new(9),
		)));
		frames
			.send(AudioFrame {
				buf: vec![0.8; 480],
				capture_ts_ms: 0,
				generation: AuthorizationGeneration::new(1),
			})
			.unwrap();
		let AudioPacketMessage::Packet { data, .. } =
			tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
				.await
				.unwrap()
				.unwrap()
		else {
			panic!("expected old-epoch packet");
		};
		let mut reference = create_encoder(48_000, &context).unwrap();
		let mut encoded = vec![0; MAX_SHARD_SIZE];
		reference.encode_float(&vec![0.8; 480], &mut encoded).unwrap();
		let size = reference.encode_float(&vec![0.8; 480], &mut encoded).unwrap();
		assert_eq!(
			&data[12..],
			encrypt_cbc(
				&encoded[..size],
				initial.key().as_bytes(),
				&audio_iv(initial.key_id(), 1)
			)
			.unwrap()
		);
		for (index, (channels, quality, duration)) in [
			(AudioChannels::Stereo, true, 5), // unchanged resume with the same key
			(AudioChannels::Stereo, true, 5), // unchanged resume + rekey
			(AudioChannels::Stereo, false, 10),
			(AudioChannels::Surround51, true, 5),
			(AudioChannels::Surround71, true, 10),
			(AudioChannels::Surround714, false, 5),
			(AudioChannels::Stereo, true, 5),
		]
		.into_iter()
		.enumerate()
		{
			let generation = index as u64 + 2;
			context.packet_duration_ms = duration;
			context.audio_config = AudioConfig::from_channels(channels, 0, quality);
			let keys = if index == 0 {
				initial.clone()
			} else {
				ledger.publish(SessionKeyData::new(
					RemoteInputKey::from_bytes([generation as u8; 16]),
					RemoteInputKeyId::new(generation as u32),
				))
			};
			keys_tx.send_replace(keys.clone());
			let (applied, waiting) = tokio::sync::oneshot::channel();
			commands
				.send(AudioEncoderReconfigure {
					generation: AuthorizationGeneration::new(generation),
					keys: keys.clone(),
					context: context.clone(),
					applied,
				})
				.unwrap();
			loop {
				let message = tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
					.await
					.unwrap()
					.unwrap();
				if let AudioPacketMessage::BeginEpoch {
					generation: actual,
					ready,
					..
				} = message
				{
					assert_eq!(actual, AuthorizationGeneration::new(generation));
					ready.send(()).unwrap();
					break;
				}
			}
			waiting.await.unwrap().unwrap();
			// Late old PCM has the wrong size and a recognizable nonzero pattern.
			frames
				.send(AudioFrame {
					buf: vec![0.8; 480],
					capture_ts_ms: 0,
					generation: AuthorizationGeneration::new(generation - 1),
				})
				.unwrap();
			let samples = vec![0.0; 48 * duration as usize * channels as usize];
			let mut reference = create_encoder(48_000, &context).unwrap();
			let mut encoded = vec![0; MAX_SHARD_SIZE];
			let mut block = Vec::new();
			for sequence in 0..4u16 {
				frames
					.send(AudioFrame {
						buf: samples.clone(),
						capture_ts_ms: 0,
						generation: AuthorizationGeneration::new(generation),
					})
					.unwrap();
				let AudioPacketMessage::Packet {
					generation: actual,
					data,
				} = tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
					.await
					.unwrap()
					.unwrap()
				else {
					panic!("expected data");
				};
				assert_eq!(actual, AuthorizationGeneration::new(generation));
				assert!(data.len() <= MAX_PACKET_SIZE);
				assert_eq!(data[1], 97);
				assert_eq!(u16::from_be_bytes(data[2..4].try_into().unwrap()), sequence);
				let size = reference.encode_float(&samples, &mut encoded).unwrap();
				assert_eq!(
					&data[12..],
					encrypt_cbc(
						&encoded[..size],
						keys.key().as_bytes(),
						&audio_iv(keys.key_id(), sequence)
					)
					.unwrap()
				);
				block.push(data);
			}
			let mut reference = fec_rs::ReedSolomon::new(4, 2).unwrap();
			reference.set_parity_matrix(AUDIO_PARITY.as_flattened()).unwrap();
			block.resize(6, vec![0; block[0].len()]);
			reference.encode(&mut block).unwrap();
			for parity in 0..2u8 {
				let AudioPacketMessage::Packet {
					generation: actual,
					data,
				} = tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
					.await
					.unwrap()
					.unwrap()
				else {
					panic!("expected parity");
				};
				assert_eq!(actual, AuthorizationGeneration::new(generation));
				assert!(data.len() <= MAX_PACKET_SIZE);
				assert_eq!(data[1], 127);
				assert_eq!(data[12], parity);
				let row = &block[4 + parity as usize];
				assert_eq!(data[0], row[0]);
				assert_eq!(&data[2..12], &[0, 4 + parity, 0, 0, 0, 0, 0, 0, 0, 0]);
				assert_eq!(data[13], 97);
				assert_eq!(&data[14..24], &[0; 10]); // base sequence, timestamp and SSRC restart
				assert_eq!(&data[24..], &row[12..]);
			}
		}
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		drop(frames);
		drop(commands);
		stop.wait_shutdown_complete().await;
	}

	/// PCM leaves as it was captured, in packets of its own size, with parity,
	/// and twice while the client loses packets.
	#[tokio::test]
	async fn pcm_is_sent_unchanged_and_repeated_on_loss() {
		use crate::session::stream::audio::pcm::PcmFraming;
		use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
		const GENERATION: AuthorizationGeneration = AuthorizationGeneration::FIRST;
		let stop = ShutdownManager::new();
		let start = crate::session::lifecycle::StartLatch::new();
		let keys = crate::session::keys::KeyLedger::default().publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([1; 16]),
			RemoteInputKeyId::new(1),
		));
		let (frames, frame_rx) = super::super::audio_frame_channel(16);
		let (packets, mut packet_rx) = mpsc::channel(64);
		let (_commands, command_rx) = crossbeam_channel::unbounded();
		let repeats = Arc::new(Repeats::default());
		AudioEncoder {
			sample_rate: 48_000,
			context: AudioStreamContext {
				packet_duration_ms: 5,
				codec: AudioCodec::Pcm(PcmFraming::Frames),
				..Default::default()
			}
			.with_redundancy(20_000_000),
			generation: GENERATION,
			keys,
			frames: frame_rx,
			recycle: crossbeam_channel::bounded(16).0,
			packets: PacketLink {
				handler: packets,
				direct: None,
			},
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: repeats.clone(),
			reconfigure: command_rx,
			start: start.waiter(),
			demand: MediaDemand::new(),
		}
		.spawn(stop.clone())
		.unwrap();
		start.open();
		// Five frames of 240 make four packets of 300, and complete a block.
		let captured: Vec<i16> = (0..2400).map(|n| n as i16 * 13).collect();
		let play = || {
			for frame in captured.chunks(480) {
				frames
					.send(AudioFrame {
						buf: frame.iter().map(|sample| f32::from(*sample) / 32768.0).collect(),
						capture_ts_ms: 0,
						generation: GENERATION,
					})
					.unwrap();
			}
		};
		let mut receive = async |count: usize| {
			let mut received = Vec::new();
			while received.len() < count {
				match tokio::time::timeout(Duration::from_secs(2), packet_rx.recv()).await {
					Ok(Some(AudioPacketMessage::Packet { data, .. })) => received.push(data),
					_ => panic!("{} of {count} packets", received.len()),
				}
			}
			assert!(
				tokio::time::timeout(Duration::from_millis(50), packet_rx.recv())
					.await
					.is_err(),
				"no more"
			);
			received
		};
		let sequence = |packet: &[u8]| u16::from_be_bytes([packet[2], packet[3]]);
		play();
		let clean = receive(6).await;
		let samples: Vec<i16> = clean[..4]
			.iter()
			.flat_map(|packet| packet[12..].as_chunks::<2>().0)
			.map(|sample| i16::from_le_bytes(*sample))
			.collect();
		assert_eq!(samples, captured);
		for (n, packet) in clean[..4].iter().enumerate() {
			assert_eq!((packet[1], packet.len()), (97, 1212));
			assert_eq!(
				packet[4..8],
				(n as u32 * 300).to_be_bytes(),
				"the timestamp counts frames"
			);
		}
		assert!(clean[4..].iter().all(|packet| packet[1] == 127));

		repeats.report(0.1, std::time::Instant::now());
		play();
		let lossy = receive(10).await;
		let data: Vec<u16> = (lossy.iter())
			.filter(|packet| packet[1] == 97)
			.map(|packet| sequence(packet))
			.collect();
		assert_eq!(data, [4, 3, 5, 4, 6, 5, 7, 6], "each packet goes again with the next");
		assert_eq!(lossy[1], clean[3]);
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		stop.wait_shutdown_complete().await;
	}

	/// Every quality level keeps the negotiated layout, the standard level keeps
	/// the GameStream bitrates, levels only raise the bitrate, and every
	/// configuration encodes noise into Moonlight's 1400-byte packets at its
	/// requested bitrate (no clamp) at both packet durations.
	#[test]
	fn quality_levels_raise_bitrate_within_the_packet_limit() {
		use crate::session::stream::audio::{AudioChannels, AudioConfig, AudioQuality};
		let levels = [AudioQuality::Standard, AudioQuality::High, AudioQuality::Maximum];
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			for high_quality in [false, true] {
				let base = AudioConfig::from_channels(channels, 0, high_quality);
				let mut previous = 0;
				for quality in levels {
					let config = base.clone().with_quality(quality);
					let stream = &config.stream_config;
					assert_eq!(
						(stream.streams, stream.coupled_streams, stream.mapping),
						(
							base.stream_config.streams,
							base.stream_config.coupled_streams,
							base.stream_config.mapping
						),
						"{channels:?} {quality:?}: the layout is negotiated, not chosen by quality"
					);
					if quality == AudioQuality::Standard || high_quality {
						assert_eq!(stream.bitrate, base.stream_config.bitrate, "{channels:?} {quality:?}");
					}
					assert!(stream.bitrate >= previous, "{channels:?} {quality:?}");
					previous = stream.bitrate;

					for duration in [5u32, 10] {
						let cap = (MAX_OPUS_PAYLOAD_SIZE as u32 * 8 * 1000) / duration;
						// The high-quality surround layouts are clamped at 10 ms, as before.
						if !(high_quality && channels != AudioChannels::Stereo) {
							assert!(stream.bitrate <= cap, "{channels:?} {quality:?} {duration} ms");
						}
						let mut context = AudioStreamContext {
							packet_duration_ms: duration,
							..Default::default()
						};
						context.audio_config.stream_config = stream.clone();
						context.audio_config.opus_complexity = 10;
						let mut encoder = create_encoder(48_000, &context).unwrap();
						let samples = 48 * duration as usize * channels as usize;
						let mut seed = 0x2545_f491u32;
						let noise: Vec<f32> = (0..samples)
							.map(|_| {
								seed ^= seed << 13;
								seed ^= seed >> 17;
								seed ^= seed << 5;
								seed as f32 / u32::MAX as f32 * 2.0 - 1.0
							})
							.collect();
						let mut encoded = vec![0u8; MAX_OPUS_PAYLOAD_SIZE];
						let size = encoder.encode_float(&noise, &mut encoded).unwrap();
						assert!(size <= MAX_OPUS_PAYLOAD_SIZE, "{channels:?} {quality:?} {duration} ms");
					}
				}
			}
		}
		assert_eq!(
			AudioConfig::from_channels(AudioChannels::Stereo, 0x3, false)
				.with_quality(AudioQuality::Standard)
				.stream_config
				.bitrate,
			96_000
		);
	}

	#[test]
	fn audio_iv_matches_the_client_for_extreme_key_ids() {
		// moonlight-common-c: `BE32(avRiKeyId + rtp->sequenceNumber)` in uint32.
		for (key_id, sequence, expected) in [
			(0u32, 0u16, 0u32),
			(1, 1, 2),
			(u32::MAX, 1, 0),
			(u32::MAX, u16::MAX, u32::from(u16::MAX) - 1),
			(i32::MIN as u32, u16::MAX, (i32::MIN as u32) + u32::from(u16::MAX)),
			(i32::MAX as u32, 1, 1 << 31),
		] {
			let iv = audio_iv(RemoteInputKeyId::new(key_id), sequence);
			assert_eq!(iv[..4], expected.to_be_bytes(), "{key_id} + {sequence}");
			assert_eq!(iv[4..], [0; 12]);
		}
	}

	#[tokio::test]
	async fn direct_udp_target_sends_without_channel_and_respects_pause_and_generation() {
		use crate::session::authorization::StreamAuthorization;
		use std::time::Duration;

		let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let client_addr = client.local_addr().unwrap();
		let auth = StreamAuthorization::new(AuthorizationGeneration::new(1), "127.0.0.1".parse().unwrap()).unwrap();
		let (auth_tx, auth_rx) = tokio::sync::watch::channel(auth);
		let target = DirectAudioTarget::from_tokio(&server, auth_rx).unwrap();

		// Nothing is overdue before the stream starts, and then only until the
		// client's connection comes.
		target.publish(false, false, AuthorizationGeneration::new(1), None);
		assert_eq!(target.unconnected().time(), None);
		target.publish(true, false, AuthorizationGeneration::new(1), None);
		let waiting = target.unconnected().time().unwrap();
		target.publish(true, false, AuthorizationGeneration::new(1), None);
		assert!(target.unconnected().time().unwrap() >= waiting, "the wait goes on");

		// Before publish, datagrams are dropped without waking the channel.
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"early"),
			DirectSendOutcome::Drop
		);

		// Once published for the active generation, datagrams go straight out over UDP.
		target.publish(
			true,
			false,
			AuthorizationGeneration::new(1),
			Some((AuthorizationGeneration::new(1), client_addr)),
		);
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"direct-audio"),
			DirectSendOutcome::Sent
		);
		assert_eq!(target.unconnected().time(), None);
		let mut buf = [0u8; 32];
		let (len, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&buf[..len], b"direct-audio");

		// A client that proved another address is not reached at the old one.
		use crate::session::stream::encryption::EncryptionPolicy;
		auth_tx.send_modify(|authorization| {
			authorization.require_session_id();
			authorization.record_media_encryption(true);
		});
		let mover = crate::session::authorization::ClientMover::new(&auth_tx);
		for (address, outcome) in [
			("127.0.0.3", DirectSendOutcome::Drop),
			("127.0.0.1", DirectSendOutcome::Sent),
		] {
			assert!(mover.move_client(
				AuthorizationGeneration::new(1),
				address.parse().unwrap(),
				EncryptionPolicy::new(0, 0)
			));
			assert_eq!(target.try_send(AuthorizationGeneration::new(1), b"moved"), outcome);
		}

		// Pause clears the target immediately.
		target.publish(true, true, AuthorizationGeneration::new(1), None);
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"paused"),
			DirectSendOutcome::Drop
		);

		// Re-publishing then rotating authorization generation suppresses stale packets.
		target.publish(
			true,
			false,
			AuthorizationGeneration::new(1),
			Some((AuthorizationGeneration::new(1), client_addr)),
		);
		let auth2 = StreamAuthorization::new(AuthorizationGeneration::new(2), "127.0.0.1".parse().unwrap()).unwrap();
		auth_tx.send_replace(auth2);
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"stale"),
			DirectSendOutcome::Drop
		);
	}
}
