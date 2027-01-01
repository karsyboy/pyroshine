//! Encodes captured audio on its own thread.

use std::sync::Arc;
use std::time::Duration;
#[cfg(foundation_dolby)]
use std::time::Instant;

use async_shutdown::ShutdownManager;
use crossbeam_channel::{RecvTimeoutError, TryRecvError};
use tokio::sync::mpsc;

#[cfg(foundation_dolby)]
use super::dolby::{
	CHUNK_BYTES, CHUNK_PAYLOAD_BYTES, DOLBY_PACKET_MS, DolbyEncoder, DolbyFraming, dolby_payload_bytes, write_chunk,
};
use super::listening::Listener;
use super::pcm::{AudioCodec, PcmPacker};
use super::pulse_server::AudioFrame;
use super::redundancy::{Repeater, Repeats};
use super::rtp::{MAX_OPUS_PAYLOAD_SIZE, NR_PARITY_SHARDS, RtpPacketizer, audio_iv};
use super::speakers::Speakers;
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

/// Makes the payloads of a stream's packets.
enum Payloads {
	/// One for each captured frame.
	Opus(opus::MSEncoder),
	/// Of a size of their own, across the frames.
	Pcm(PcmPacker),
	#[cfg(foundation_dolby)]
	Dolby(DolbyEncoder, Option<RubylightChunks>, DolbyFailures),
}

impl Payloads {
	fn new(sample_rate: u32, context: &AudioStreamContext) -> Result<Self, StreamSetupError> {
		Ok(match context.codec {
			AudioCodec::Opus => Self::Opus(create_encoder(sample_rate, context)?),
			AudioCodec::Pcm(framing) => Self::Pcm(PcmPacker::new(framing, context.audio_config.channels)),
			#[cfg(foundation_dolby)]
			AudioCodec::Dolby {
				codec,
				bitrate,
				framing,
			} => Self::Dolby(
				DolbyEncoder::new(codec, context.audio_config.channels, bitrate)
					.map_err(|code| StreamSetupError::Dolby { codec, code })?,
				(framing == DolbyFraming::Rubylight).then(|| RubylightChunks::new(bitrate)),
				DolbyFailures::default(),
			),
			#[cfg(not(foundation_dolby))]
			AudioCodec::Dolby { codec, .. } => return Err(StreamSetupError::DolbyUnavailable(codec)),
		})
	}
}

/// How a client's packets are encrypted.
enum Encryption {
	Off,
	/// Moonlight's AES-128-CBC.
	Cbc,
	/// Authenticated, for a client that asked for it.
	Aead(MediaAead),
}

/// Turns the payloads of one client epoch into packets and sends them.
struct PacketWriter {
	rtp: RtpPacketizer,
	encryption: Encryption,
	repeater: Option<Repeater>,
}

impl PacketWriter {
	fn new(context: &AudioStreamContext, keys: &ActiveKeys, repeats: &Repeats) -> Self {
		let encryption = match (context.encrypt_audio, keys.audio_aead()) {
			(false, _) => Encryption::Off,
			(true, false) => Encryption::Cbc,
			(true, true) => Encryption::Aead(MediaAead::new(MediaStream::Audio, keys)),
		};
		Self {
			rtp: RtpPacketizer::new(context.timestamp_step()),
			encryption,
			repeater: context.repeater(repeats, keys.audio_aead()),
		}
	}

	/// Encrypt the first `payload_len` bytes of the packetizer's payload in place. Returns the
	/// length to send, or `None` if the packet cannot be.
	fn protect(&mut self, payload_len: usize, keys: &ActiveKeys) -> Option<usize> {
		match &self.encryption {
			Encryption::Off => Some(payload_len),
			Encryption::Cbc => {
				let iv = audio_iv(keys.key_id(), self.rtp.sequence_number());
				encrypt_cbc_in_place(self.rtp.payload(), payload_len, keys.key().as_bytes(), &iv)
					.map_err(|error| tracing::warn!("Failed to encrypt audio: {error}"))
					.ok()
			},
			Encryption::Aead(aead) => {
				// The sequence number starts again with every epoch and after 65,536 packets. Each
				// time it gets the key's next round, so no counter is used twice under a key.
				if self.rtp.sequence_number() == 0 {
					let round = keys.material().nonces().audio_rounds.reserve(1);
					let round = round.map_err(|_| tracing::warn!("The audio key is used up")).ok()?;
					self.rtp.begin_round(round as u32);
				}
				let (header, counter, payload) = self.rtp.unsealed();
				let sealed = aead.seal(counter, &header, payload, payload_len);
				if sealed.is_none() {
					tracing::warn!("Failed to encrypt audio");
				}
				sealed
			},
		}
	}

	/// Send the packet whose payload is the first `payload_len` bytes of the
	/// packetizer's: before it the repeat that is due, if the client loses
	/// packets, and after it the repair packets of a block it completes. False
	/// when the packet handler is gone.
	fn send(&mut self, payload_len: usize, link: &AudioEncoder) -> bool {
		self.send_packet(payload_len, true, link)
	}

	fn send_packet(&mut self, payload_len: usize, ends_audio_frame: bool, link: &AudioEncoder) -> bool {
		let Some(payload_len) = self.protect(payload_len, &link.keys) else {
			return true;
		};
		let send = |packet: &[u8]| link.packets.send(link.generation, packet);
		let packet = self.rtp.finish(payload_len, ends_audio_frame);
		if let Some(repeater) = &mut self.repeater
			&& let Some(repeat) = repeater.replace(packet, &link.repeats)
			&& !send(repeat)
		{
			return false;
		}
		send(packet) && (0..NR_PARITY_SHARDS).all(|index| self.rtp.repair(index).is_none_or(send))
	}
}

/// One encoded syncframe and its index. The index and RTP clock belong to the same epoch.
#[cfg(foundation_dolby)]
struct RubylightChunks {
	frame: Box<[u8]>,
	index: u16,
}

#[cfg(foundation_dolby)]
impl RubylightChunks {
	fn new(bitrate: u32) -> Self {
		Self {
			frame: vec![0; dolby_payload_bytes(bitrate)].into_boxed_slice(),
			index: 0,
		}
	}

	fn send_frame(&mut self, writer: &mut PacketWriter, link: &AudioEncoder) -> bool {
		let mut pieces = self.frame.chunks(CHUNK_BYTES).peekable();
		let mut first = true;
		while let Some(piece) = pieces.next() {
			let last = pieces.peek().is_none();
			let payload = &mut writer.rtp.payload()[..CHUNK_PAYLOAD_BYTES];
			write_chunk(payload, piece, self.index, first, last);
			if !writer.send_packet(CHUNK_PAYLOAD_BYTES, last, link) {
				return false;
			}
			first = false;
		}
		self.index = self.index.wrapping_add(1);
		true
	}
}

/// Failed Dolby frames, each of which is left out of the stream.
#[cfg(foundation_dolby)]
#[derive(Default)]
struct DolbyFailures {
	in_a_row: u32,
	logged: Option<Instant>,
}

#[cfg(foundation_dolby)]
impl DolbyFailures {
	/// Without one good frame for about a second, the encoder is broken.
	const LIMIT: u32 = 1000 / DOLBY_PACKET_MS;
	const LOG_INTERVAL: Duration = Duration::from_secs(10);

	/// Count a failed frame. False when the encoder cannot go on.
	fn tolerate(&mut self, codec: AudioCodec, code: i32, now: Instant) -> bool {
		self.in_a_row += 1;
		if self.in_a_row >= Self::LIMIT {
			tracing::error!(%codec, code, "FFmpeg audio encoding keeps failing");
			return false;
		}
		if self
			.logged
			.is_none_or(|logged| now.duration_since(logged) >= Self::LOG_INTERVAL)
		{
			self.logged = Some(now);
			tracing::warn!(%codec, code, "FFmpeg failed to encode audio; leaving the frame out");
		}
		true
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
			writer: PacketWriter::new(&self.context, &self.keys, &self.repeats),
			listener: Listener::new(self.listening.clone(), &self.context),
			speakers: None,
			link: self,
			stop,
		};
		std::thread::Builder::new()
			.name("audio-encode".to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early();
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
	writer: PacketWriter,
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
			self.speakers = Some(Speakers::start(channels, crate::runtime::desktop_sound_socket()));
		}
	}

	fn begin_epoch(
		&mut self,
		context: AudioStreamContext,
		generation: AuthorizationGeneration,
		keys: ActiveKeys,
	) -> Result<(), StreamSetupError> {
		self.payloads = Payloads::new(self.link.sample_rate, &context)?;
		self.writer = PacketWriter::new(&context, &keys, &self.link.repeats);
		self.listener = Listener::new(self.link.listening.clone(), &context);
		self.follow_speakers(&context);
		self.link.generation = generation;
		self.link.keys = keys;
		while let Ok(stale) = self.link.frames.try_recv() {
			self.recycle(stale.buf);
		}
		let qos = context.qos;
		self.link.context = context;
		self.link.packets.begin_epoch(generation, qos)
	}

	/// Encode one frame and send the packets it completes. False when the worker must stop.
	fn encode(&mut self, captured: &mut [f32]) -> bool {
		if let Some(speakers) = &self.speakers {
			speakers.play(captured);
		}
		let mut samples = self.listener.process(captured);
		match &mut self.payloads {
			Payloads::Opus(opus) => {
				let payload = &mut self.writer.rtp.payload()[..MAX_OPUS_PAYLOAD_SIZE];
				match opus.encode_float(samples, payload) {
					Ok(payload_len) => self.writer.send(payload_len, &self.link),
					Err(error) => {
						tracing::warn!("Failed to encode audio: {error}");
						if let Err(error) = opus.reset_state() {
							tracing::warn!("Failed to reset Opus encoder state: {error}");
						}
						true
					},
				}
			},
			#[cfg(foundation_dolby)]
			Payloads::Dolby(encoder, chunks, failures) => loop {
				let payload = match chunks {
					Some(chunks) => &mut chunks.frame,
					None => self.writer.rtp.payload(),
				};
				match encoder.fill(&mut samples, payload) {
					Ok(Some(len)) => {
						failures.in_a_row = 0;
						let sent = match chunks {
							Some(chunks) => chunks.send_frame(&mut self.writer, &self.link),
							None => self.writer.send(len, &self.link),
						};
						if !sent {
							return false;
						}
					},
					Ok(None) => return true,
					Err(code) => {
						if !failures.tolerate(self.link.context.codec, code, Instant::now()) {
							return false;
						}
						encoder.reset();
					},
				}
			},
			Payloads::Pcm(packer) => {
				while let Some(payload_len) = packer.fill(&mut samples, self.writer.rtp.payload()) {
					if !self.writer.send(payload_len, &self.link) {
						return false;
					}
				}
				true
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::crypto::encrypt_cbc;
	use crate::session::keys::RemoteInputKeyId;
	use crate::session::stream::audio::config::OPUS_HIGH_STEREO;
	use crate::session::stream::audio::rtp::{AUDIO_PARITY, LEGACY_MAX_PACKET_SIZE, MAX_SHARD_SIZE};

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

	use crate::session::keys::{KeyLedger, RemoteInputKey, SessionKeyData};
	use crate::session::stream::cipher::{SessionCipher, SessionCiphers, TAG_LEN};

	/// The same launch key each time, whose client wants authenticated audio.
	fn authenticated_keys(ledger: &mut KeyLedger, stream: SessionCipher, key_id: u32) -> ActiveKeys {
		let keys = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([1; 16]),
			RemoteInputKeyId::new(key_id),
		));
		assert!(keys.choose_ciphers(SessionCiphers {
			stream,
			audio_aead: true,
		}));
		keys
	}

	/// An encoder whose thread does not run, for a [`PacketWriter`], and what that sends.
	fn unstarted(
		context: &AudioStreamContext,
		keys: &ActiveKeys,
		repeats: &Arc<Repeats>,
	) -> (AudioEncoder, mpsc::Receiver<AudioPacketMessage>) {
		let (handler, sent) = mpsc::channel(64);
		let encoder = AudioEncoder {
			sample_rate: 48_000,
			context: context.clone(),
			generation: AuthorizationGeneration::FIRST,
			keys: keys.clone(),
			frames: super::super::audio_frame_channel(1).1,
			recycle: crossbeam_channel::bounded(1).0,
			packets: PacketLink { handler, direct: None },
			listening: Arc::new(ListeningSwitches::new(&Default::default())),
			has_own_server: false,
			repeats: repeats.clone(),
			reconfigure: crossbeam_channel::bounded(1).1,
			start: crate::session::lifecycle::StartLatch::new().waiter(),
			demand: MediaDemand::new(),
		};
		(encoder, sent)
	}

	/// The packets that `writer` sends for a payload of `len` bytes of `fill`.
	fn send(
		writer: &mut PacketWriter,
		(link, sent): &mut (AudioEncoder, mpsc::Receiver<AudioPacketMessage>),
		len: usize,
		fill: u8,
	) -> Vec<Vec<u8>> {
		writer.rtp.payload()[..len].fill(fill);
		assert!(writer.send(len, link));
		std::iter::from_fn(|| match sent.try_recv() {
			Ok(AudioPacketMessage::Packet { data, .. }) => Some(data),
			_ => None,
		})
		.collect()
	}

	/// The counter that an authenticated packet carries.
	fn counter(packet: &[u8]) -> u64 {
		let round = u32::from_be_bytes(packet[8..12].try_into().unwrap());
		u64::from(round) << 16 | u64::from(u16::from_be_bytes([packet[2], packet[3]]))
	}

	/// Reconnects with the same key and another key id, another cipher or neither, and a sequence
	/// number that starts again, never bring a counter back.
	#[test]
	fn no_counter_is_used_twice_under_a_key() {
		let context = AudioStreamContext {
			packet_duration_ms: 5,
			encrypt_audio: true,
			..Default::default()
		};
		let mut ledger = KeyLedger::default();
		let mut used = std::collections::HashSet::new();
		let mut opened = Vec::new();
		for (cipher, key_id, packets, rounds) in [
			(SessionCipher::Aes128Gcm, 77, 65_536 + 8, vec![0, 1]),
			(SessionCipher::Aes128Gcm, 77, 8, vec![2]),
			(SessionCipher::ChaCha20Poly1305, 77, 8, vec![3]),
			(SessionCipher::ChaCha20Poly1305, 78, 8, vec![4]),
		] {
			let keys = authenticated_keys(&mut ledger, cipher, key_id);
			let aead = MediaAead::new(MediaStream::Audio, &keys);
			let mut link = unstarted(&context, &keys, &Default::default());
			let mut writer = PacketWriter::new(&context, &keys, &Default::default());
			let mut seen = Vec::new();
			for n in 0..packets {
				let sent = send(&mut writer, &mut link, 20, n as u8);
				let packet = &sent[0];
				let counter = counter(packet);
				assert!(used.insert(counter), "{counter:#x} again");
				assert_eq!(counter as u16, n as u16);
				let round = (counter >> 16) as u32;
				if seen.last() != Some(&round) {
					seen.push(round);
				}
				aead.open(counter, &packet[..12], &packet[12..], &mut opened).unwrap();
				assert_eq!(opened, [n as u8; 20]);
				assert_eq!(sent.len(), if n % 4 == 3 { 3 } else { 1 });
				for repair in &sent[1..] {
					assert_eq!(repair[20..24], round.to_be_bytes(), "the block's round");
				}
			}
			assert_eq!(seen, rounds);
		}
	}

	/// The largest packets of every codec and layout keep Moonlight's limit with their tag. A repeat
	/// is the same datagram, and from any four of a block's six packets a client gets back the
	/// others exactly, header included, so that they authenticate.
	#[test]
	fn authenticated_packets_fit_and_can_be_repeated_and_repaired() {
		use crate::session::stream::audio::AudioChannels;
		use crate::session::stream::audio::pcm::PcmFraming;
		use fec_rs::ReedSolomon;
		let mut cases = vec![(AudioCodec::Opus, AudioChannels::Stereo, MAX_OPUS_PAYLOAD_SIZE)];
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			for framing in [PcmFraming::Milliseconds, PcmFraming::Frames] {
				cases.push((AudioCodec::Pcm(framing), channels, framing.payload_bytes(channels)));
			}
		}
		let mut codec = ReedSolomon::new(4, 2).unwrap();
		codec.set_parity_matrix(AUDIO_PARITY.as_flattened()).unwrap();
		for (index, (audio_codec, channels, len)) in cases.into_iter().enumerate() {
			let mut context = AudioStreamContext {
				packet_duration_ms: 5,
				encrypt_audio: true,
				codec: audio_codec,
				redundancy: true,
				..Default::default()
			};
			context.audio_config.channels = channels;
			let cipher = [SessionCipher::Aes128Gcm, SessionCipher::ChaCha20Poly1305][index % 2];
			let keys = authenticated_keys(&mut KeyLedger::default(), cipher, 77);
			// A later round than the first, whose number is not zero.
			keys.material().nonces().audio_rounds.reserve(5).unwrap();
			let repeats = Arc::new(Repeats::default());
			repeats.fit_into(1_000_000_000);
			let mut link = unstarted(&context, &keys, &repeats);
			let mut writer = PacketWriter::new(&context, &keys, &repeats);
			repeats.report(1.0, std::time::Instant::now());
			let (mut data, mut again, mut parity) = (Vec::new(), Vec::new(), Vec::new());
			for n in 0..12 {
				for packet in send(&mut writer, &mut link, len, n) {
					assert!(packet.len() <= LEGACY_MAX_PACKET_SIZE, "{audio_codec} {channels}");
					if packet[1] == 127 {
						parity.push(packet);
					} else if data.contains(&packet) {
						again.push(packet);
					} else {
						assert_eq!(packet.len(), 12 + len + TAG_LEN);
						assert_eq!(counter(&packet) >> 16, 5);
						data.push(packet);
					}
				}
			}
			assert_eq!((data.len(), parity.len()), (12, 6));
			assert!(again.len() >= 7 && again[..] == data[..again.len()], "in their order");

			let (block, repair) = (&data[4..8], &parity[2..4]);
			let mut shards: Vec<Option<Vec<u8>>> = (block.iter().map(|packet| &packet[12..]))
				.chain(repair.iter().map(|packet| &packet[24..]))
				.map(|shard| Some(shard.to_vec()))
				.collect();
			(shards[1], shards[2]) = (None, None);
			codec.reconstruct(&mut shards).unwrap();
			for n in [1, 2] {
				// The header as Nightjar rebuilds it from a repair packet.
				let base = u16::from_be_bytes([repair[0][14], repair[0][15]]);
				let timestamp = u32::from_be_bytes(repair[0][16..20].try_into().unwrap());
				let mut packet = vec![0x80, repair[0][13]];
				packet.extend((base + n as u16).to_be_bytes());
				packet.extend((timestamp + n as u32 * context.timestamp_step()).to_be_bytes());
				packet.extend(&repair[0][20..24]);
				packet.extend(shards[n].as_ref().unwrap());
				assert_eq!(packet, block[n], "{audio_codec} {channels}");
			}
		}
	}

	/// A Dolby stream on an encoder thread that does not run, where FFmpeg has the codec.
	#[cfg(foundation_dolby)]
	fn dolby_thread() -> Option<(EncoderThread, mpsc::Receiver<AudioPacketMessage>)> {
		use crate::session::stream::audio::dolby::{self, DolbyCodec};
		if !dolby::available(DolbyCodec::Ac3) {
			return None;
		}
		let context = AudioStreamContext {
			packet_duration_ms: DOLBY_PACKET_MS,
			codec: AudioCodec::Dolby {
				codec: DolbyCodec::Ac3,
				bitrate: DOLBY_BITRATE,
				framing: DolbyFraming::Foundation,
			},
			..Default::default()
		};
		let keys = authenticated_keys(&mut KeyLedger::default(), SessionCipher::Aes128Gcm, 77);
		let (link, sent) = unstarted(&context, &keys, &Default::default());
		let thread = EncoderThread {
			payloads: Payloads::new(48_000, &context).unwrap(),
			writer: PacketWriter::new(&context, &keys, &Default::default()),
			listener: Listener::new(link.listening.clone(), &context),
			speakers: None,
			link,
			stop: ShutdownManager::new(),
		};
		Some((thread, sent))
	}

	#[cfg(foundation_dolby)]
	const DOLBY_BITRATE: u32 = 192_000;

	/// Encode one Dolby frame, which fails unless `good`: whether the encoder goes on, and
	/// whether it sent the frame.
	#[cfg(foundation_dolby)]
	fn encode_dolby(
		(thread, sent): &mut (EncoderThread, mpsc::Receiver<AudioPacketMessage>),
		good: bool,
	) -> (bool, bool) {
		let Payloads::Dolby(encoder, ..) = &mut thread.payloads else {
			unreachable!();
		};
		encoder.expect_payload(dolby_payload_bytes(DOLBY_BITRATE) - usize::from(!good));
		let goes_on = thread.encode(&mut [0.25; 1536 * 2]);
		let packets = std::iter::from_fn(|| sent.try_recv().ok()).count();
		(goes_on, packets > 0)
	}

	#[cfg(foundation_dolby)]
	#[test]
	fn a_failed_dolby_frame_is_left_out_and_only_lasting_failure_ends_the_stream() {
		let Some(mut stream) = dolby_thread() else { return };
		for good in [true, false, true, false, false, true] {
			assert_eq!(encode_dolby(&mut stream, good), (true, good));
		}
		for _ in 1..DolbyFailures::LIMIT {
			assert_eq!(encode_dolby(&mut stream, false), (true, false));
		}
		assert_eq!(encode_dolby(&mut stream, false), (false, false));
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
			frames.try_send(frame()).unwrap();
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
		frames.try_send(frame()).unwrap();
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
			.try_send(AudioFrame {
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
			.try_send(AudioFrame {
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
			.try_send(AudioFrame {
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
				.try_send(AudioFrame {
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
					.try_send(AudioFrame {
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
				assert!(data.len() <= LEGACY_MAX_PACKET_SIZE);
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
				assert!(data.len() <= LEGACY_MAX_PACKET_SIZE);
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
		repeats.fit_into(20_000_000);
		AudioEncoder {
			sample_rate: 48_000,
			context: AudioStreamContext {
				packet_duration_ms: 5,
				codec: AudioCodec::Pcm(PcmFraming::Frames),
				redundancy: true,
				..Default::default()
			},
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
					.try_send(AudioFrame {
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
		assert_eq!(
			data,
			[3, 4, 4, 5, 5, 6, 6, 7],
			"each packet goes again just before the next"
		);
		assert_eq!(lossy[0], clean[3], "as it was");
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

	/// A tone for each channel comes out of the client's decoder on its own channel,
	/// in every layout, quality and packet duration, and no channel is starved.
	#[test]
	fn every_channel_keeps_its_place_through_opus() {
		use crate::session::stream::audio::{AudioChannels, AudioConfig};
		let hz = |channel: usize| 400.0 + 200.0 * channel as f64;
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			for (high_quality, packet_duration_ms) in [(false, 5), (false, 10), (true, 5), (true, 10)] {
				let count = channels as usize;
				let context = AudioStreamContext {
					packet_duration_ms,
					audio_config: AudioConfig::from_channels(channels, 0, high_quality),
					..Default::default()
				};
				let layout = &context.audio_config.stream_config;
				let mapping = &layout.mapping[..count];
				let mut decoder =
					opus::MSDecoder::new(48_000, layout.streams, layout.coupled_streams, mapping).unwrap();
				let mut encoder = create_encoder(48_000, &context).unwrap();
				let frames = 48 * packet_duration_ms as usize;
				let mut encoded = [0; MAX_OPUS_PAYLOAD_SIZE];
				let mut heard = vec![0f32; 48_000 * count];
				for (n, out) in heard.chunks_mut(frames * count).enumerate() {
					let sound: Vec<f32> = (0..frames * count)
						.map(|i| {
							let at = (n * frames + i / count) as f64 / 48_000.0;
							(at * hz(i % count) * std::f64::consts::TAU).sin() as f32 * 0.25
						})
						.collect();
					let size = encoder.encode_float(&sound, &mut encoded).unwrap();
					decoder.decode_float(&encoded[..size], out, false).unwrap();
				}
				// The level of `tone` on `channel`, in the last half second.
				let level = |channel: usize, tone: usize| {
					let (mut sine, mut cosine) = (0f64, 0f64);
					for frame in 24_000..48_000 {
						let sample = f64::from(heard[frame * count + channel]);
						let (s, c) = (frame as f64 / 48_000.0 * hz(tone) * std::f64::consts::TAU).sin_cos();
						sine += sample * s;
						cosine += sample * c;
					}
					sine.hypot(cosine) / 12_000.0
				};
				for channel in 0..count {
					let own = level(channel, channel);
					let others = (0..count)
						.filter(|tone| *tone != channel)
						.map(|tone| level(channel, tone));
					let loudest = others.fold(0.0, f64::max);
					assert!(
						(0.2..0.3).contains(&own) && loudest < 0.03,
						"{channels:?} high_quality={high_quality} {packet_duration_ms} ms, channel {channel}: {own} {loudest}"
					);
				}
			}
		}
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
		let server = crate::session::stream::ReadableUdpSocket::from_tokio(server).unwrap();
		let server = crate::session::stream::port_socket::PortSocket::new(server).unwrap();
		let target = DirectAudioTarget::new(&server, auth_rx).unwrap();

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
			None,
		);
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"direct-audio"),
			DirectSendOutcome::Sent
		);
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
		target.publish(true, true, AuthorizationGeneration::new(1), None, None);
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
			None,
		);
		let auth2 = StreamAuthorization::new(AuthorizationGeneration::new(2), "127.0.0.1".parse().unwrap()).unwrap();
		auth_tx.send_replace(auth2);
		assert_eq!(
			target.try_send(AuthorizationGeneration::new(1), b"stale"),
			DirectSendOutcome::Drop
		);
	}
}
