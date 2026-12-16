use crate::session::ids::AuthorizationGeneration;
use std::sync::Arc;

use async_shutdown::ShutdownManager;
use fec_rs::galois;
use tokio::sync::mpsc;

use crate::crypto::encrypt_cbc_in_place;
use crate::session::SessionKeysReceiver;
use crate::session::keys::RemoteInputKeyId;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;

use crate::session::stream::audio::pulse_server::AudioFrame;
use crate::session::stream::audio::{
	AudioEncoderReconfigure, AudioPacketMessage, AudioStreamContext, DirectAudioTarget, DirectSendOutcome,
	OpusStreamConfig,
};

const NR_DATA_SHARDS: usize = 4;
const NR_PARITY_SHARDS: usize = 2;
// Moonlight's fixed OpenFEC rows from RtpAudioQueue.c, distinct from video FEC.
// https://github.com/moonlight-stream/moonlight-common-c/blob/5de4a5b85a28d8d639482a1a105c3a06eb67a2fd/src/RtpAudioQueue.c#L57
const AUDIO_PARITY: [[u8; NR_DATA_SHARDS]; NR_PARITY_SHARDS] = [[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]];
// Moonlight AudioStream.c receives at most 1400 bytes, including RTP/FEC.
const MAX_PACKET_SIZE: usize = 1400;
const RTP_HEADER_SIZE: usize = 12;
const FEC_HEADER_SIZE: usize = 12;
const MAX_SHARD_SIZE: usize = MAX_PACKET_SIZE - FEC_HEADER_SIZE;
const MAX_OPUS_PAYLOAD_SIZE: usize = MAX_SHARD_SIZE - RTP_HEADER_SIZE - 16;

/// Moonlight's audio FEC reconstructs timestamps by adding the negotiated
/// packet duration (in milliseconds) for each successive RTP sequence number.
/// A wall-clock timestamp makes packets in one FEC block disagree on their base
/// timestamp, which defeats recovery (upstream moonshine 70ed9d3/e85815d).
#[derive(Debug)]
struct AudioRtpClock {
	next_timestamp_ms: u32,
	packet_duration_ms: u32,
}

impl AudioRtpClock {
	fn new(packet_duration_ms: u32) -> Self {
		// Negotiation only accepts 5 or 10 ms; fall back to Pulse's 5 ms default.
		let packet_duration_ms = match packet_duration_ms {
			5 | 10 => packet_duration_ms,
			_ => 5,
		};
		Self {
			next_timestamp_ms: 0,
			packet_duration_ms,
		}
	}

	fn next_timestamp(&mut self) -> u32 {
		let timestamp = self.next_timestamp_ms;
		self.next_timestamp_ms = timestamp.wrapping_add(self.packet_duration_ms);
		timestamp
	}
}

/// Accumulate each data packet before handing it to the sender. The first
/// packet of a block overwrites both rows, including after a sequence wrap.
fn update_parity(parity: &mut [[u8; MAX_SHARD_SIZE]; NR_PARITY_SHARDS], column: usize, packet: &[u8]) {
	for (row, coefficients) in parity.iter_mut().zip(AUDIO_PARITY) {
		let output = &mut row[..packet.len()];
		if column == 0 {
			galois::mul_slice(coefficients[column], packet, output);
		} else {
			galois::mul_slice_xor(coefficients[column], packet, output);
		}
	}
}

pub(crate) struct AudioEncoder {}

impl AudioEncoder {
	#[cfg(test)]
	#[allow(clippy::too_many_arguments)]
	pub fn spawn(
		sample_rate: u32,
		context: AudioStreamContext,
		frame_rx: super::AudioFrameReceiver,
		frame_recycle_tx: crossbeam_channel::Sender<AudioFrame>,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<AudioPacketMessage>,
		stop: ShutdownManager<SessionShutdownReason>,
		start: StartWaiter,
		reconfigure_rx: crossbeam_channel::Receiver<AudioEncoderReconfigure>,
		generation: AuthorizationGeneration,
		demand: crate::session::stream::MediaDemand,
	) -> Result<(), ()> {
		Self::spawn_with_direct(
			sample_rate,
			context,
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			packet_tx,
			stop,
			start,
			reconfigure_rx,
			generation,
			demand,
			None,
		)
	}

	#[allow(clippy::too_many_arguments)]
	pub fn spawn_with_direct(
		sample_rate: u32,
		context: AudioStreamContext,
		frame_rx: super::AudioFrameReceiver,
		frame_recycle_tx: crossbeam_channel::Sender<AudioFrame>,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<AudioPacketMessage>,
		stop: ShutdownManager<SessionShutdownReason>,
		start: StartWaiter,
		reconfigure_rx: crossbeam_channel::Receiver<AudioEncoderReconfigure>,
		generation: AuthorizationGeneration,
		demand: crate::session::stream::MediaDemand,
		direct_target: Option<Arc<DirectAudioTarget>>,
	) -> Result<(), ()> {
		let stream_config = &context.audio_config.stream_config;
		tracing::debug!("Starting audio encoder.");
		tracing::debug!(
			"Creating audio encoder with sample rate {}, {} channels ({} streams, {} coupled), Opus complexity {}.",
			sample_rate,
			stream_config.channels,
			stream_config.streams,
			stream_config.coupled_streams,
			context.audio_config.opus_complexity,
		);

		let encoder = create_encoder(
			sample_rate,
			stream_config,
			context.packet_duration_ms,
			context.audio_config.opus_complexity,
		)?;

		let inner = AudioEncoderInner {};
		let worker = WorkerGuard::register(&stop, SessionShutdownReason::AudioEncoderStopped)?;
		std::thread::Builder::new()
			.name("audio-encode".to_string())
			.spawn(move || {
				let _worker = worker;
				inner.run(
					sample_rate,
					context.packet_duration_ms,
					frame_rx,
					frame_recycle_tx,
					encoder,
					keys_rx,
					context.encrypt_audio,
					packet_tx,
					stop,
					start,
					reconfigure_rx,
					generation,
					demand,
					direct_target,
				)
			})
			.map_err(|e| tracing::error!("Failed to start audio encode thread: {e}"))?;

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

fn create_encoder(
	sample_rate: u32,
	stream_config: &OpusStreamConfig,
	packet_duration_ms: u32,
	opus_complexity: i32,
) -> Result<opus::MSEncoder, ()> {
	let mut encoder = opus::MSEncoder::new(
		sample_rate,
		stream_config.streams,
		stream_config.coupled_streams,
		&stream_config.mapping[..stream_config.channels as usize],
		opus::Application::LowDelay,
	)
	.map_err(|e| tracing::warn!("Failed to create audio encoder: {e}"))?;
	encoder.set_complexity(opus_complexity).map_err(|e| {
		tracing::warn!(
			complexity = opus_complexity,
			"Failed to set Opus encoder complexity: {e}"
		)
	})?;
	encoder
		.set_vbr(false)
		.map_err(|e| tracing::warn!("Failed to disable variable bitrate: {e}"))?;
	encoder
		.set_bitrate(opus::Bitrate::Bits(
			opus_bitrate(stream_config, packet_duration_ms) as i32
		))
		.map_err(|e| tracing::warn!("Failed to set audio bitrate: {e}"))?;
	Ok(encoder)
}

/// GameStream audio AES-CBC IV: big-endian `rikeyid + RTP sequence number`,
/// zero-padded. The client computes this sum in wrapping 32-bit arithmetic, so
/// any accepted key ID (including those near `u32::MAX`) must wrap here too.
pub(super) fn audio_iv(key_id: RemoteInputKeyId, sequence_number: u16) -> [u8; 16] {
	let mut iv = [0u8; 16];
	iv[..4].copy_from_slice(&key_id.get().wrapping_add(u32::from(sequence_number)).to_be_bytes());
	iv
}

struct AudioEncoderInner {}

impl AudioEncoderInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		self,
		sample_rate: u32,
		packet_duration_ms: u32,
		frame_rx: super::AudioFrameReceiver,
		frame_recycle_tx: crossbeam_channel::Sender<AudioFrame>,
		mut encoder: opus::MSEncoder,
		keys_rx: SessionKeysReceiver,
		mut encrypt: bool,
		packet_tx: mpsc::Sender<AudioPacketMessage>,
		stop: ShutdownManager<SessionShutdownReason>,
		start: StartWaiter,
		reconfigure_rx: crossbeam_channel::Receiver<AudioEncoderReconfigure>,
		mut generation: AuthorizationGeneration,
		demand: crate::session::stream::MediaDemand,
		direct_target: Option<Arc<DirectAudioTarget>>,
	) {
		// The keys published with the starting generation. Captured now rather
		// than at `StartB`, which may arrive after a newer resume published other
		// keys; that resume's PLAY then reconfigures with its own snapshot.
		let mut keys = keys_rx.borrow().clone();
		// Reconfiguration is served before `StartB` (a reconnect may negotiate
		// with a session whose client never sent it); encoding is not.
		let mut started = false;
		let mut sequence_number = 0u16;
		let mut rtp_clock = AudioRtpClock::new(packet_duration_ms);

		let mut parity = [[0u8; MAX_SHARD_SIZE]; NR_PARITY_SHARDS];
		let mut base_timestamp = 0u32;
		// Opus writes into the RTP payload, leaving a full block for CBC padding.
		let mut packet = [0u8; MAX_SHARD_SIZE];
		let mut repair_buf = [0u8; MAX_PACKET_SIZE];

		let send_packet = |generation: AuthorizationGeneration, bytes: &[u8]| -> bool {
			if let Some(direct) = &direct_target {
				match direct.try_send(generation, bytes) {
					DirectSendOutcome::Sent | DirectSendOutcome::Drop => return true,
					DirectSendOutcome::FallbackChannel => {
						direct.note_queued();
					},
				}
			}
			let sent = packet_tx
				.blocking_send(AudioPacketMessage::Packet {
					generation,
					data: bytes.to_vec(),
				})
				.is_ok();
			if !sent && let Some(direct) = &direct_target {
				direct.note_drained();
			}
			sent
		};

		while !stop.is_shutdown_triggered() {
			let frame = loop {
				if !started && start.is_open() {
					started = true;
					rtp_clock = AudioRtpClock::new(rtp_clock.packet_duration_ms);
					// Pre-seed the recycling pipeline with empty frames.
					for _ in 0..3 {
						let _ = frame_recycle_tx.send(AudioFrame {
							buf: Vec::new(),
							capture_ts_ms: 0,
							generation,
						});
					}
				}

				let pending_reconfigure = if !started {
					match reconfigure_rx.recv_timeout(std::time::Duration::from_millis(5)) {
						Ok(command) => Some(command),
						Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
							if stop.is_shutdown_triggered() {
								tracing::debug!("Audio encoder stopped before start signal.");
								return;
							}
							continue;
						},
						Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
					}
				} else {
					match reconfigure_rx.try_recv() {
						Ok(command) => Some(command),
						Err(crossbeam_channel::TryRecvError::Empty) => None,
						Err(crossbeam_channel::TryRecvError::Disconnected) => return,
					}
				};

				if let Some(command) = pending_reconfigure {
					match create_encoder(
						sample_rate,
						&command.context.audio_config.stream_config,
						command.context.packet_duration_ms,
						command.context.audio_config.opus_complexity,
					) {
						Ok(reconfigured) => encoder = reconfigured,
						Err(()) => {
							let _ = command.applied.send(Err(()));
							return;
						},
					}
					encrypt = command.context.encrypt_audio;
					generation = command.generation;
					keys = command.keys;
					sequence_number = 0;
					rtp_clock = AudioRtpClock::new(command.context.packet_duration_ms);
					parity.fill([0; MAX_SHARD_SIZE]);
					while let Ok(stale) = frame_rx.try_recv() {
						let _ = frame_recycle_tx.try_send(AudioFrame {
							buf: stale.buf,
							capture_ts_ms: 0,
							generation,
						});
					}
					let (ready, waiting) = tokio::sync::oneshot::channel();
					if packet_tx
						.blocking_send(AudioPacketMessage::BeginEpoch {
							generation,
							qos: command.context.qos,
							ready,
						})
						.is_err()
						|| waiting.blocking_recv().is_err()
					{
						let _ = command.applied.send(Err(()));
						return;
					}
					let _ = command.applied.send(Ok(()));
					continue;
				}

				// Steady state: wait directly on the single frame channel (no
				// crossbeam `select!` registration/unregistration every 5 ms).
				match frame_rx.recv_timeout(std::time::Duration::from_millis(25)) {
					Ok(frame) => {
						// While no client receives audio (PERF-001), the PCM is
						// returned unencoded; Pulse keeps serving the application.
						if frame.generation == generation && demand.wanted() {
							break frame;
						}
						let _ = frame_recycle_tx.try_send(frame);
					},
					Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
						if stop.is_shutdown_triggered() {
							return;
						}
					},
					Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
						tracing::debug!("PulseServer channel closed.");
						return;
					},
				}
			};

			let (rtp, payload) = packet.split_at_mut(RTP_HEADER_SIZE);
			let encoded_size = match encoder.encode_float(&frame.buf, &mut payload[..MAX_OPUS_PAYLOAD_SIZE]) {
				Ok(encoded_size) => encoded_size,
				Err(e) => {
					tracing::warn!("Failed to encode audio: {e}");
					let _ = encoder
						.reset_state()
						.map_err(|e| tracing::warn!("Failed to reset Opus encoder state: {e}"));
					// Return the frame for recycling even on error.
					let _ = frame_recycle_tx.try_send(AudioFrame {
						buf: frame.buf,
						capture_ts_ms: 0,
						generation,
					});
					continue;
				},
			};

			let payload_len = if encrypt {
				let iv = audio_iv(keys.key_id(), sequence_number);
				match encrypt_cbc_in_place(payload, encoded_size, keys.key().as_bytes(), &iv) {
					Ok(size) => size,
					Err(e) => {
						tracing::warn!("Failed to encrypt audio: {e}");
						let _ = frame_recycle_tx.try_send(AudioFrame {
							buf: frame.buf,
							capture_ts_ms: 0,
							generation,
						});
						continue;
					},
				}
			} else {
				encoded_size
			};

			// Advance the timestamp and sequence together only for completed packets.
			let timestamp = rtp_clock.next_timestamp();
			let column = sequence_number as usize % NR_DATA_SHARDS;
			if column == 0 {
				base_timestamp = timestamp;
			}
			rtp[0] = 0x80;
			rtp[1] = 97;
			rtp[2..4].copy_from_slice(&sequence_number.to_be_bytes());
			rtp[4..8].copy_from_slice(&timestamp.to_be_bytes());
			// SSRC stays zero. Protect exactly the transmitted bytes, including RTP.
			let data = &packet[..RTP_HEADER_SIZE + payload_len];
			update_parity(&mut parity, column, data);
			sequence_number = sequence_number.wrapping_add(1);

			if !send_packet(generation, data) {
				tracing::debug!("Failed to send packet over channel, channel is likely closed.");
				break;
			}

			if column == NR_DATA_SHARDS - 1 {
				let base_sequence = sequence_number.wrapping_sub(NR_DATA_SHARDS as u16);
				let payload_tail_len = data.len() - RTP_HEADER_SIZE;
				let repair_len = 24 + payload_tail_len;
				let mut send_failed = false;
				for (index, row) in parity.iter().enumerate() {
					// Keep the parity-coded first RTP byte. The remaining fields
					// describe the repair packet and the block it protects.
					repair_buf[0] = row[0];
					repair_buf[1] = 127;
					repair_buf[2..4].copy_from_slice(&sequence_number.wrapping_add(index as u16).to_be_bytes());
					repair_buf[4..12].fill(0); // timestamp, SSRC
					repair_buf[12] = index as u8;
					repair_buf[13] = 97;
					repair_buf[14..16].copy_from_slice(&base_sequence.to_be_bytes());
					repair_buf[16..20].copy_from_slice(&base_timestamp.to_be_bytes());
					repair_buf[20..24].fill(0); // SSRC
					repair_buf[24..repair_len].copy_from_slice(&row[RTP_HEADER_SIZE..data.len()]);

					if !send_packet(generation, &repair_buf[..repair_len]) {
						tracing::debug!("Failed to send packet over channel, channel is likely closed.");
						send_failed = true;
						break;
					}
				}
				if send_failed {
					break;
				}
			}

			// Return the empty frame for recycling.
			let _ = frame_recycle_tx.try_send(AudioFrame {
				buf: frame.buf,
				capture_ts_ms: 0,
				generation,
			});
		}

		tracing::debug!("Audio encoder stopped.");
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::crypto::encrypt_cbc;
	use crate::session::stream::audio::config::OPUS_HIGH_STEREO;

	#[test]
	fn configured_opus_complexities_encode_audio_frames() {
		for complexity in [0, 6, 10] {
			let stream = &OPUS_HIGH_STEREO;
			let mut encoder = create_encoder(48_000, stream, 10, complexity).unwrap();
			assert_eq!(encoder.get_complexity().unwrap(), complexity);
			let pcm = vec![0.0f32; 480];
			let mut encoded = [0u8; MAX_OPUS_PAYLOAD_SIZE];
			assert!(encoder.encode_float(&pcm, &mut encoded).unwrap() > 0);
		}
	}

	#[test]
	fn incremental_audio_parity_matches_moonlight_matrix_across_blocks() {
		let mut reference = fec_rs::ReedSolomon::new(4, 2).unwrap();
		reference
			.set_parity_matrix(&[0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c])
			.unwrap();
		let mut parity = [[0xbd; MAX_SHARD_SIZE]; NR_PARITY_SHARDS];
		for len in [MAX_SHARD_SIZE, 137, 92, MAX_SHARD_SIZE] {
			let mut block: Vec<Vec<u8>> = (0..6)
				.map(|index| (0..len).map(|i| (index * 37 + i * 5 + len) as u8).collect())
				.collect();
			for (column, data) in block.iter().take(4).enumerate() {
				update_parity(&mut parity, column, data);
			}
			reference.encode(&mut block).unwrap();
			for (row, expected) in parity.iter().zip(&block[4..]) {
				assert_eq!(&row[..len], expected);
			}
		}
	}

	#[test]
	fn timestamps_match_moonlight_audio_fec_block_layout() {
		for duration_ms in [5, 10] {
			let mut clock = AudioRtpClock::new(duration_ms);
			for block in 0..3u32 {
				let timestamps: [u32; NR_DATA_SHARDS] = std::array::from_fn(|_| clock.next_timestamp());
				let base = block * NR_DATA_SHARDS as u32 * duration_ms;
				for (index, timestamp) in timestamps.into_iter().enumerate() {
					assert_eq!(timestamp, base + index as u32 * duration_ms);
				}
			}
		}
	}

	#[test]
	fn timestamps_wrap_without_overflow() {
		let mut clock = AudioRtpClock {
			next_timestamp_ms: u32::MAX - 4,
			packet_duration_ms: 5,
		};
		assert_eq!(clock.next_timestamp(), u32::MAX - 4);
		assert_eq!(clock.next_timestamp(), 0);
		assert_eq!(clock.next_timestamp(), 5);
	}

	#[test]
	fn unsupported_packet_duration_falls_back_to_five_ms() {
		let mut clock = AudioRtpClock::new(0);
		assert_eq!(clock.next_timestamp(), 0);
		assert_eq!(clock.next_timestamp(), 5);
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
		AudioEncoder::spawn(
			48_000,
			AudioStreamContext {
				packet_duration_ms: 5,
				..Default::default()
			},
			frame_rx,
			recycle,
			keys_rx,
			packets,
			stop.clone(),
			start.waiter(),
			command_rx,
			AuthorizationGeneration::new(1),
			demand.clone(),
		)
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
		AudioEncoder::spawn(
			48_000,
			context.clone(),
			frame_rx,
			recycle,
			keys_rx,
			packets,
			stop.clone(),
			start.waiter(),
			command_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
		)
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
			..Default::default()
		};
		AudioEncoder::spawn(
			48_000,
			context.clone(),
			frame_rx,
			recycle,
			keys_rx,
			packets,
			stop.clone(),
			start.waiter(),
			command_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
		)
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
		let mut reference = create_encoder(
			48_000,
			&context.audio_config.stream_config,
			context.packet_duration_ms,
			context.audio_config.opus_complexity,
		)
		.unwrap();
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
			let mut reference = create_encoder(
				48_000,
				&context.audio_config.stream_config,
				context.packet_duration_ms,
				context.audio_config.opus_complexity,
			)
			.unwrap();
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
						let mut encoder = create_encoder(48_000, stream, duration, 10).unwrap();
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
		let mut buf = [0u8; 32];
		let (len, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&buf[..len], b"direct-audio");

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
