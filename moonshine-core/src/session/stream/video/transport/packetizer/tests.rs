use crate::session::stream::video::pyrowave::EncodeTimes;
use crate::session::stream::video::pyrowave::FrameShape;
use aes_gcm::{
	Aes128Gcm, Key,
	aead::{AeadInOut, KeyInit, Nonce},
};

use super::plan::{
	MAX_DATA_SHARDS_WITHOUT_FEC, PacketLayout, block_fec_parameters, critical_layout, packet_layout,
	receiver_parity_shards,
};
use super::wire::VIDEO_FRAME_HEADER_SIZE;
use super::*;
use crate::session::keys::ActiveKeys;
use crate::session::stream::video::pyrowave_protocol::{PyroWaveDialect, record_critical_end};
use crate::session::stream::video::transport::fec_pool::fec_thread_pool;
use fec_rs::ReedSolomon;

/// A packetizer called with positional arguments, which can also flag PyroWave
/// records in a flat frame: the reference for [`prepare_pyrowave_mapped`].
struct TestPacketizer {
	packetizer: Packetizer,
	dialect: Option<PyroWaveDialect>,
}

impl std::ops::Deref for TestPacketizer {
	type Target = Packetizer;
	fn deref(&self) -> &Packetizer {
		&self.packetizer
	}
}

impl std::ops::DerefMut for TestPacketizer {
	fn deref_mut(&mut self) -> &mut Packetizer {
		&mut self.packetizer
	}
}

fn info(
	frame_type: FrameType,
	packet_size: usize,
	minimum_fec_packets: u32,
	fec_percentage: u8,
	frame_number: u32,
	rtp_timestamp: u32,
	processing_latency: u16,
) -> FrameInfo {
	FrameInfo {
		frame_type,
		frame_number,
		rtp_timestamp,
		processing_latency,
		packet_size,
		fec_percentage,
		minimum_fec_packets,
	}
}

impl TestPacketizer {
	fn new(encrypt: bool, keys: SessionKeysReceiver) -> Self {
		Self {
			packetizer: Packetizer::new(encrypt, keys),
			dialect: None,
		}
	}

	fn with_fec_pool(mut self, pool: Option<Arc<rayon::ThreadPool>>) -> Self {
		self.packetizer = self.packetizer.with_fec_pool(pool);
		self
	}

	fn set_pyrowave_dialect(&mut self, dialect: Option<PyroWaveDialect>) {
		self.dialect = dialect;
	}

	#[allow(clippy::too_many_arguments)]
	fn pack(
		&mut self,
		data: &[u8],
		frame_type: FrameType,
		packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence: &mut u32,
		rtp_timestamp: u32,
		latency: u16,
	) -> Result<ShardBatch, PacketizeError> {
		let frame = info(
			frame_type,
			packet_size,
			minimum_fec_packets,
			fec_percentage,
			frame_number,
			rtp_timestamp,
			latency,
		);
		if self.dialect != Some(PyroWaveDialect::RecordFramed) {
			return self.packetizer.packetize(data, frame, sequence);
		}
		let packetizer = &mut self.packetizer;
		packetizer.encryption.refresh()?;
		let payload_size = packet_size - NV_VIDEO_PACKET_SIZE;
		let mut starts = vec![false; (VIDEO_FRAME_HEADER_SIZE + data.len()).div_ceil(payload_size)];
		let critical_bytes =
			record_critical_end(data, payload_size, &mut starts).map_err(|()| PacketizeError::Records)?;
		let critical = u16::try_from((VIDEO_FRAME_HEADER_SIZE + critical_bytes).div_ceil(payload_size))
			.map_err(|_| PacketizeError::Records)?;
		let plan = FramePlan::new(
			frame,
			data.len(),
			packetizer.fec_layout,
			Some(critical_bytes),
			&mut packetizer.warnings,
		)?;
		let encrypt = packetizer.encryption.is_enabled();
		let mut prepared = PreparedFrame::write(plan, encrypt, &packetizer.shard_pool, sequence, |plan, writer| {
			writer.write_slice(&plan.header);
			writer.write_slice(data);
			Ok(())
		})?;
		prepared.first_shard()[PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].copy_from_slice(&critical.to_le_bytes());
		let (mut slot, mut starts) = (0, starts.into_iter());
		for block in prepared.plan.blocks() {
			prepared.shards.select_block(slot, block.shard_count());
			for (index, start) in starts.by_ref().take(block.data).enumerate() {
				prepared.shards.shard_mut(index)[NV_PACKET_OFFSET + 9] |= u8::from(start) << 7;
			}
			slot += block.shard_count();
		}
		packetizer.finish_prepared(prepared)
	}
}

#[test]
fn native_wire_v1_uses_the_ordinary_packetizer_byte_for_byte() {
	// Opaque bytes deliberately lack a codec header: the native packetizer
	// must not inspect them, add record metadata, or choose another framing.
	for encrypt in [false, true] {
		for fec in [0, 20] {
			let data: Vec<u8> = (0..32768).map(|i| (i * 131) as u8).collect();
			let mut ordinary = packetizer_with(encrypt);
			let mut native = packetizer_with(encrypt);
			native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
			let a = ordinary
				.pack(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
				.unwrap();
			let b = native
				.pack(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
				.unwrap();
			assert_eq!(a.as_bytes(), b.as_bytes());
			let mut records = packetizer();
			records.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
			assert!(
				records
					.pack(&data, FrameType::Key, 1392, 0, fec, 1, &mut 0, 42, 3)
					.is_err()
			);
		}
	}
}

#[test]
fn record_flags_follow_packet_boundaries_across_frames() {
	let mut p = packetizer();
	p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
	// The first record starts after both eight-byte headers. Vary the
	// record sizes so some span several packets, including across blocks.
	for words in [4, 13, 8, 5] {
		let mut frame = 0x80000000u32.to_le_bytes().to_vec();
		frame.extend_from_slice(&0u32.to_le_bytes());
		for _ in 0..1100 {
			frame.extend_from_slice(&((words as u32) << 16).to_le_bytes());
			frame.resize(frame.len() + words * 4 - 4, 0);
		}
		let batch = p.pack(&frame, FrameType::Key, 32, 0, 0, 1, &mut 0, 0, 0).unwrap();
		for (i, shard) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
			let expected = i == 0 || ((i - 1) * 16).is_multiple_of(words * 4);
			assert_eq!(
				shard[NV_PACKET_OFFSET + 9] & 0x80 != 0,
				expected,
				"packet {i}, {words} words"
			);
		}
	}
}

#[test]
fn record_metadata_survives_encryption_and_fec_loss() {
	let mut frame = Vec::new();
	frame.extend_from_slice(&(0x80000000u32 | 127 | (127 << 14)).to_le_bytes());
	frame.extend_from_slice(&32u32.to_le_bytes());
	for block in 0..32u32 {
		frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
		frame.extend_from_slice(&(block << 8).to_le_bytes());
	}
	for encrypt in [false, true] {
		let mut p = packetizer_with(encrypt);
		p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
		let batch = p.pack(&frame, FrameType::Key, 80, 0, 20, 1, &mut 0, 0, 0).unwrap();
		let prefix = if encrypt { ENC_PREFIX_SIZE } else { 0 };
		let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from([0; 16]));
		let mut plain: Vec<Vec<u8>> = batch
			.as_bytes()
			.chunks_exact(batch.shard_size())
			.map(|shard| {
				let mut data = shard[prefix..].to_vec();
				if encrypt {
					cipher
						.decrypt_inout_detached(
							shard[..12].try_into().unwrap(),
							b"",
							data.as_mut_slice().into(),
							shard[16..32].try_into().unwrap(),
						)
						.unwrap();
				}
				data
			})
			.collect();
		assert_eq!(
			u16::from_le_bytes(plain[0][PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].try_into().unwrap()),
			2
		);
		for data in &plain[..batch.data_shards()] {
			assert_ne!(data[NV_PACKET_OFFSET + 9] & 0x80, 0);
		}
		// Parity headers are patched on wire; reconstruct only the payload
		// region so header patching cannot invalidate the RS equation.
		let original: Vec<Vec<u8>> = plain.iter().map(|s| s[PAYLOAD_OFFSET..].to_vec()).collect();
		let mut missing: Vec<Option<Vec<u8>>> = plain.drain(..).map(|s| Some(s[PAYLOAD_OFFSET..].to_vec())).collect();
		missing[0] = None;
		ReedSolomon::new(batch.data_shards(), batch.parity_shards())
			.unwrap()
			.reconstruct(&mut missing)
			.unwrap();
		assert_eq!(missing[0].as_ref().unwrap(), &original[0]);
		let rebuilt: Vec<u8> = missing[..batch.data_shards()]
			.iter()
			.flat_map(|s| s.as_ref().unwrap().iter().copied())
			.collect();
		assert_eq!(&rebuilt[8..8 + frame.len()], &frame);
	}
}

#[test]
fn packets_match_pre_remediation_full_batch_fingerprints() {
	use sha2::{Digest, Sha256};
	for (size, fec, encrypted, expected) in [
		(
			16000,
			0,
			false,
			"24fca8220828eae880c558db63b96e043463b08ce92cd7db43dd3270c0a95efe",
		),
		(
			16000,
			0,
			true,
			"0f31da56ab9b73cbe302117e43787c3599ffd5834af0dfcd9c54110aff2369ce",
		),
		(
			128000,
			20,
			false,
			"d7720a61045e59aab7f95622ab6e00f9a046962d1b18d493e8966d946703a18b",
		),
		(
			128000,
			20,
			true,
			"a1b5e9efc41a2b2021aa45966487c761b7fdd6270cce6ad30b4deac741a17d71",
		),
		(
			512000,
			20,
			false,
			"cb8794f145bc0d74d42037abb7bdf35600bdbc1d9e1cd8b6de05a3e0b68f6a79",
		),
		(
			512000,
			20,
			true,
			"3f3beafce8394363690b2137490156224495c15fe177bbf6180163aded0279c5",
		),
		(
			2000000,
			0,
			false,
			"03d4f811e149c6cd8d6fb89edf00c56dba2ad7c81413d7d05e65bae52c9cb62e",
		),
		(
			2000000,
			0,
			true,
			"42de8946c2120735baf3d3c6abb92cc0fbc77109da77b724e84e53c654844d6b",
		),
	] {
		let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 97) as u8).collect();
		let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
		let keys = rx.clone();
		let mut packetizer = TestPacketizer::new(encrypted, rx);
		let first = packetizer
			.pack(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
			.unwrap();
		if encrypted {
			// The recorded baseline fixture is sample 20, after twenty nonce
			// reservations. Skip only counters, never re-encrypt with a reused IV.
			keys.borrow()
				.material()
				.nonces()
				.video
				.reserve(19 * first.shard_count() as u64)
				.unwrap();
		}
		let batch = packetizer
			.pack(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
			.unwrap();
		assert_eq!(hex::encode(Sha256::digest(batch.as_bytes())), expected);
	}
}

/// CPU-only, fixed-content transport baseline. Run alone with --ignored --nocapture.
#[test]
#[ignore]
fn transport_packetizer_measurements() {
	use sha2::{Digest, Sha256};
	for size in [16_000, 128_000, 512_000, 2_000_000] {
		for fec in [0, 20] {
			for encrypted in [false, true] {
				let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 97) as u8).collect();
				let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
				let mut packetizer = TestPacketizer::new(encrypted, rx);
				for sample in 0..120 {
					measurement_allocator::reset();
					let started = Instant::now();
					let batch = packetizer
						.pack(&data, FrameType::Key, 1024, 0, fec, 1, &mut 0, 123, 5)
						.unwrap();
					let ns = started.elapsed().as_nanos();
					let counts = measurement_allocator::counts();
					if sample >= 20 {
						println!(
							"packetizer,{size},{fec},{encrypted},{sample},{ns},{},{},{},{},{},{},{}",
							batch.as_bytes().len(),
							batch.fec_blocks(),
							hex::encode(Sha256::digest(batch.as_bytes())),
							counts[0],
							counts[1],
							counts[2],
							counts[3]
						);
					}
				}
			}
		}
	}
}

/// CPU-only cost of packetizing full-budget PyroWave 4K120 frames with
/// GameStream's and the extended FEC layout, on the stream's FEC pool.
/// Run alone with `--release --ignored --nocapture`.
#[test]
#[ignore]
fn pyrowave_high_bitrate_packetizer_measurements() {
	let pool = fec_thread_pool(0);
	println!("layout,mbps,encrypted,data_shards,parity_shards,blocks,fec_percent,p50_us,p99_us,max_us,allocations");
	for layout in [FecBlockLayout::GameStream, FecBlockLayout::Extended] {
		for mbps in [500usize, 800, 1000, 1150, 1300, 1500] {
			for encrypted in [false, true] {
				let bytes = mbps * 1_000_000 / (120 * 8);
				let data: Vec<u8> = (0..bytes).map(|i| (i * 31 + i / 97) as u8).collect();
				let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
				let mut packetizer = TestPacketizer::new(encrypted, rx).with_fec_pool(pool.clone());
				packetizer.set_fec_layout(layout);
				let mut times = Vec::new();
				let mut last = None;
				let mut allocations = 0;
				for sample in 0..140 {
					measurement_allocator::reset();
					let started = Instant::now();
					let batch = packetizer
						.pack(&data, FrameType::Key, 1392, 0, 20, sample, &mut 0, 0, 0)
						.unwrap();
					let elapsed = started.elapsed().as_micros() as u64;
					if sample >= 20 {
						times.push(elapsed);
						allocations = measurement_allocator::counts()[0];
					}
					last = Some(batch);
				}
				times.sort_unstable();
				let batch = last.unwrap();
				println!(
					"{layout:?},{mbps},{encrypted},{},{},{},{},{},{},{},{allocations}",
					batch.data_shards(),
					batch.parity_shards(),
					batch.fec_blocks(),
					batch.fec_percentage(),
					times[times.len() / 2],
					times[times.len() * 99 / 100],
					times[times.len() - 1],
				);
			}
		}
	}
}

/// `(iv, plaintext)` of one decrypted shard.
type DecryptedShard = ([u8; 12], Vec<u8>);

/// Decrypt every shard of `batch` with `key`.
fn decrypt_shards(batch: &ShardBatch, key: &[u8; 16]) -> Result<Vec<DecryptedShard>, ()> {
	let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(*key));
	batch
		.as_bytes()
		.chunks_exact(batch.shard_size())
		.map(|shard| {
			let iv: [u8; 12] = shard[..12].try_into().unwrap();
			let mut data = shard[ENC_PREFIX_SIZE..].to_vec();
			cipher
				.decrypt_inout_detached(
					&Nonce::<Aes128Gcm>::from(iv),
					b"",
					data.as_mut_slice().into(),
					<&aes_gcm::Tag>::try_from(&shard[16..32]).unwrap(),
				)
				.map_err(|_| ())?;
			Ok((iv, data))
		})
		.collect()
}

fn frame(byte: u8, len: usize) -> Vec<u8> {
	vec![byte; len]
}

#[test]
fn encrypted_epochs_never_emit_plaintext() {
	let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0x11; 16], 7));
	let mut encrypted = TestPacketizer::new(true, rx.clone());
	let mut plain = TestPacketizer::new(false, rx);
	let data = frame(0xab, 5000);
	let batch = encrypted
		.pack(&data, FrameType::Key, 1024, 0, 20, 1, &mut 0, 0, 0)
		.unwrap();
	let reference = plain.pack(&data, FrameType::Key, 1024, 0, 20, 1, &mut 0, 0, 0).unwrap();
	assert_eq!(batch.shard_size(), reference.shard_size() + ENC_PREFIX_SIZE);
	assert_eq!(batch.shard_count(), reference.shard_count());
	assert!(
		!batch.as_bytes().windows(32).any(|window| window == [0xab; 32]),
		"plaintext payload visible in an encrypted epoch"
	);
	let decrypted = decrypt_shards(&batch, &[0x11; 16]).unwrap();
	for ((iv, data), original) in decrypted
		.iter()
		.zip(reference.as_bytes().chunks_exact(reference.shard_size()))
	{
		assert_eq!(data.as_slice(), original);
		assert_eq!(iv[8..], [0, 0, 0, b'V'], "client-compatible IV format");
	}
	assert!(decrypt_shards(&batch, &[0x12; 16]).is_err());
}

/// Every IV emitted under a key across packetizer recreation, unchanged
/// resume, key-ID-only updates, interleaved packetizers and later reuse of
/// the key is unique, and every shard decrypts with the epoch's key.
#[test]
fn key_nonces_are_unique_across_packetizer_lifetimes_and_key_updates() {
	use crate::session::keys::{KeyLedger, RemoteInputKey, RemoteInputKeyId, SessionKeyData};
	use std::collections::HashSet;

	let first = [0x33; 16];
	let second = [0x44; 16];
	let mut ledger = KeyLedger::default();
	let mut publish = |key: [u8; 16], id: u32| {
		ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes(key),
			RemoteInputKeyId::new(id),
		))
	};
	let (tx, rx) = tokio::sync::watch::channel(publish(first, 1));
	let mut seen = HashSet::new();
	let mut record = |batch: ShardBatch, key: [u8; 16]| {
		for (iv, _) in decrypt_shards(&batch, &key).expect("shard encrypted under the epoch key") {
			assert!(seen.insert((key, iv)), "reused (key, nonce)");
		}
	};
	let mut frame_number = 0;
	let mut pack = |packetizer: &mut TestPacketizer| {
		frame_number += 1;
		packetizer
			.pack(
				&frame(frame_number as u8, 3000),
				FrameType::Key,
				512,
				1,
				20,
				frame_number,
				&mut 0,
				0,
				0,
			)
			.unwrap()
	};

	// A draining epoch and its replacement interleave under one key.
	let mut retired = TestPacketizer::new(true, rx.clone());
	let mut current = TestPacketizer::new(true, rx.clone());
	for _ in 0..3 {
		record(pack(&mut retired), first);
		record(pack(&mut current), first);
	}
	// Unchanged resume republishes the same key.
	tx.send_replace(publish(first, 1));
	record(pack(&mut current), first);
	// Mode/codec change recreates the packetizer.
	let mut recreated = TestPacketizer::new(true, rx.clone());
	record(pack(&mut recreated), first);
	record(pack(&mut retired), first);
	// Only the client key ID changes.
	tx.send_replace(publish(first, i32::MIN as u32));
	record(pack(&mut recreated), first);
	// Same key ID, different key: the cipher must switch.
	tx.send_replace(publish(second, i32::MIN as u32));
	let batch = pack(&mut recreated);
	assert!(
		decrypt_shards(&batch, &first).is_err(),
		"stale key after same-ID update"
	);
	record(batch, second);
	record(pack(&mut current), second);
	// A later epoch (or session) reusing the first key continues its nonces.
	tx.send_replace(publish(first, 1));
	let mut reused = TestPacketizer::new(true, rx);
	record(pack(&mut reused), first);
	record(pack(&mut current), first);
	assert!(seen.len() > 100);
}

#[test]
fn nonce_exhaustion_fails_before_reuse_without_emitting_shards() {
	use crate::session::keys::{KeyNonces, VIDEO_NONCE_END};

	let nonces = KeyNonces::for_test(VIDEO_NONCE_END - 10, 0);
	let (tx, rx) = tokio::sync::watch::channel(ActiveKeys::with_nonces([0x66; 16], 1, nonces.clone()));
	let mut packetizer = TestPacketizer::new(true, rx.clone());
	let batch = packetizer
		.pack(&frame(1, 16), FrameType::Key, 1024, 0, 0, 1, &mut 0, 0, 0)
		.unwrap();
	let (iv, _) = decrypt_shards(&batch, &[0x66; 16]).unwrap()[0];
	assert_eq!(u64::from_le_bytes(iv[..8].try_into().unwrap()), VIDEO_NONCE_END - 10);

	// Needs more counters than remain: nothing is emitted, nothing wraps.
	let mut sequence = 0;
	assert!(
		packetizer
			.pack(&frame(2, 20 * 1008), FrameType::Key, 1024, 0, 0, 2, &mut sequence, 0, 0)
			.is_err()
	);
	assert_eq!(nonces.video.high_water(), VIDEO_NONCE_END - 9);
	// The key is retired for this epoch, even for frames that would fit.
	assert!(
		packetizer
			.pack(&frame(3, 16), FrameType::Key, 1024, 0, 0, 3, &mut 0, 0, 0)
			.is_err()
	);
	// Another packetizer may use the remaining counters, but never past the end.
	let mut other = TestPacketizer::new(true, rx);
	let batch = other
		.pack(&frame(4, 8 * 1008), FrameType::Key, 1024, 0, 0, 4, &mut 0, 0, 0)
		.unwrap();
	assert_eq!(batch.shard_count(), 9);
	assert!(
		other
			.pack(&frame(5, 16), FrameType::Key, 1024, 0, 0, 5, &mut 0, 0, 0)
			.is_err()
	);
	assert_eq!(nonces.video.high_water(), VIDEO_NONCE_END);

	// A newly published key restores service.
	tx.send_replace(ActiveKeys::for_test([0x77; 16], 1));
	let batch = packetizer
		.pack(&frame(6, 16), FrameType::Key, 1024, 0, 0, 6, &mut 0, 0, 0)
		.unwrap();
	assert!(decrypt_shards(&batch, &[0x77; 16]).is_ok());
}

#[test]
fn ordinary_frames_keep_fec() {
	let layout = packet_layout(400, 20, 0, 4).unwrap();
	assert_eq!(layout.fec_percentage, 20);
	assert!(!layout.disable_fec);
	assert_eq!(layout.blocks, 2);
	assert_eq!(layout.data_shards_per_block, 200);
}

#[test]
fn oversized_frames_reduce_fec_instead_of_disabling_it() {
	let layout = packet_layout(934, 20, 0, 4).unwrap();
	assert_eq!(
		layout,
		PacketLayout {
			blocks: 4,
			data_shards_per_block: 234,
			fec_percentage: 8,
			disable_fec: false,
		}
	);
}

#[test]
fn frames_beyond_the_header_limit_are_rejected() {
	assert!(packet_layout(MAX_DATA_SHARDS_WITHOUT_FEC * 4 + 1, 20, 0, 4).is_err());
}

#[test]
fn extended_layout_keeps_the_requested_fec_beyond_four_blocks() {
	// 1392-byte packets at 120 FPS: data shards per frame at 1.15, 1.3,
	// 1.5 and 2 Gb/s; GameStream's four blocks protect at most 848 at 20%.
	for data_shards in [871, 985, 1136, 1515] {
		let gamestream = packet_layout(data_shards, 20, 0, 4).unwrap();
		assert!(gamestream.fec_percentage < 20 || gamestream.disable_fec);
		let extended = packet_layout(data_shards, 20, 0, FecBlockLayout::Extended.max_blocks()).unwrap();
		assert_eq!(extended.fec_percentage, 20);
		assert!(!extended.disable_fec);
		assert!(extended.blocks > 4 && extended.blocks <= 16);
		assert!(
			extended.data_shards_per_block + receiver_parity_shards(extended.data_shards_per_block, 20) <= MAX_SHARDS
		);
	}
	// The largest protected frame: 16 full blocks.
	assert_eq!(packet_layout(16 * 212, 20, 0, 16).unwrap().fec_percentage, 20);
	assert!(packet_layout(16 * 212 + 1, 20, 0, 16).unwrap().fec_percentage < 20);
	// Below five blocks the extended layout is byte-identical to GameStream's.
	for encrypt in [false, true] {
		let data: Vec<u8> = (0..800 * 1376).map(|i| (i * 7 + i / 13) as u8).collect();
		let mut gamestream = packetizer_with(encrypt);
		let mut extended = packetizer_with(encrypt);
		extended.set_fec_layout(FecBlockLayout::Extended);
		// Each test packetizer has its own key, so nonces match too.
		let a = gamestream
			.pack(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 7, 1)
			.unwrap();
		let b = extended
			.pack(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 7, 1)
			.unwrap();
		assert_eq!(a.fec_blocks(), 4);
		assert_eq!(a.as_bytes(), b.as_bytes());
	}
}

/// Data shards of every block of `batch`, recovered from the wire with
/// up to `lose` data shards missing per block, reassembled to the frame.
fn recover_extended_frame(batch: &ShardBatch, lose: impl Fn(usize, usize) -> bool) -> Result<Vec<u8>, ()> {
	let shards: Vec<&[u8]> = batch.as_bytes().chunks_exact(batch.shard_size()).collect();
	let mut frame = Vec::new();
	let mut index = 0;
	let mut block = 0;
	while index < shards.len() {
		let nv = &shards[index][NV_PACKET_OFFSET..];
		let fec_info = u32::from_le_bytes(nv[12..16].try_into().unwrap());
		let data = ((fec_info >> 22) & 0x3ff) as usize;
		let parity = receiver_parity_shards(data, ((fec_info >> 4) & 0xff) as u8);
		let byte = nv[11] as usize;
		assert_eq!((byte >> 4) & 3 | (byte & 3) << 2, block, "block index");
		assert_eq!(
			(byte >> 6) & 3 | ((byte >> 2) & 3) << 2,
			batch.fec_blocks() - 1,
			"last block"
		);
		let mut received: Vec<Option<Vec<u8>>> = shards[index..index + data + parity]
			.iter()
			.enumerate()
			.map(|(i, s)| (!lose(block, i)).then(|| s[PAYLOAD_OFFSET..].to_vec()))
			.collect();
		if parity > 0 {
			ReedSolomon::new(data, parity)
				.unwrap()
				.reconstruct(&mut received)
				.map_err(|_| ())?;
		}
		for shard in &received[..data] {
			frame.extend_from_slice(shard.as_ref().ok_or(())?);
		}
		index += data + parity;
		block += 1;
	}
	assert_eq!(block, batch.fec_blocks());
	Ok(frame)
}

#[test]
fn extended_blocks_recover_random_and_burst_loss_up_to_their_parity() {
	// 1.3 Gb/s at 120 FPS: 985 data shards in five blocks of 197 + 40.
	let data: Vec<u8> = (0..985 * 1376 - 8).map(|i| (i * 131 + i / 7) as u8).collect();
	let mut p = packetizer();
	p.set_fec_layout(FecBlockLayout::Extended);
	let batch = p.pack(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 0, 0).unwrap();
	assert_eq!((batch.fec_blocks(), batch.fec_percentage()), (5, 20));
	assert_eq!(batch.data_shards(), 985);
	assert_eq!(batch.parity_shards(), 5 * 40);
	let check = |frame: Vec<u8>| assert_eq!(&frame[8..8 + data.len()], &data[..]);
	check(recover_extended_frame(&batch, |_, _| false).unwrap());
	// A burst of exactly the parity count in every block.
	check(recover_extended_frame(&batch, |_, i| (50..90).contains(&i)).unwrap());
	// Scattered loss, data and parity alike, up to the parity count.
	check(recover_extended_frame(&batch, |block, i| (i * 7 + block) % 6 == 0 && i < 6 * 40).unwrap());
	// One more than the parity in a single block is unrecoverable.
	assert!(recover_extended_frame(&batch, |block, i| block == 3 && i < 41).is_err());
}

/// The client's reassembly test (`tests/pyrowave_extended_fec.c` in
/// Pyrolight's moonlight-common-c) feeds this exact frame through its
/// queue, Reed-Solomon recovery and depacketizer. Rewrite the fixture with
/// `MOONSHINE_UPDATE_FEC_FIXTURE=1` and copy it to the client.
#[test]
fn extended_fec_frame_matches_the_client_fixture() {
	// 24-byte packets keep the fixture small: 849 data shards, one more
	// than four 20%-protected blocks hold, so the frame needs five.
	let data: Vec<u8> = (0..849 * 8 - 8).map(|i| (i * 131 + i / 7) as u8).collect();
	let mut p = packetizer();
	p.set_fec_layout(FecBlockLayout::Extended);
	let batch = p.pack(&data, FrameType::Key, 24, 0, 20, 1, &mut 0, 9000, 3).unwrap();
	assert_eq!((batch.fec_blocks(), batch.fec_percentage()), (5, 20));
	let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol/pyrowave-extended-fec.bin");
	if std::env::var_os("MOONSHINE_UPDATE_FEC_FIXTURE").is_some() {
		std::fs::write(&path, batch.as_bytes()).unwrap();
	}
	assert_eq!(std::fs::read(&path).unwrap(), batch.as_bytes());
	assert_eq!(
		&recover_extended_frame(&batch, |_, i| i % 7 == 1).unwrap()[8..8 + data.len()],
		&data[..]
	);
}

/// A flat 128×128 record frame (its first 12 blocks are the coarse bands):
/// `coarse` records of 16 words, then `detail` records of 64 words.
fn record_frame(coarse: u32, detail: u32) -> Vec<u8> {
	let mut frame = (0x80000000u32 | 127 | (127 << 14)).to_le_bytes().to_vec();
	frame.extend_from_slice(&(coarse + detail).to_le_bytes());
	for block in 0..coarse + detail {
		let words: u32 = if block < coarse { 16 } else { 64 };
		frame.extend_from_slice(&(words << 16).to_le_bytes());
		frame.extend_from_slice(&(block << 8).to_le_bytes());
		frame.extend((8..words * 4).map(|i| (i * 7 + block * 13) as u8));
	}
	frame
}

/// Each block's data shards and wire percentage, from the first shard of each block.
fn block_shapes(batch: &ShardBatch) -> Vec<(usize, u8)> {
	let shards: Vec<&[u8]> = batch.as_bytes().chunks_exact(batch.shard_size()).collect();
	let (mut index, mut shapes) = (0, Vec::new());
	while index < shards.len() {
		let nv = &shards[index][NV_PACKET_OFFSET..];
		let fec_info = u32::from_le_bytes(nv[12..16].try_into().unwrap());
		let (data, percentage) = (((fec_info >> 22) & 0x3ff) as usize, ((fec_info >> 4) & 0xff) as u8);
		shapes.push((data, percentage));
		index += data + receiver_parity_shards(data, percentage);
	}
	shapes
}

#[test]
fn record_frames_beyond_uniform_fec_keep_parity_on_the_critical_prefix() {
	// 80-byte packets carry 64 bytes: the prefix (both 8-byte headers and 12
	// coarse records of 64 bytes) needs 13 shards, the frame 1093, more than
	// four uniform blocks protect at any percentage.
	let frame = record_frame(12, 270);
	let mut p = packetizer();
	p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
	let batch = p.pack(&frame, FrameType::Key, 80, 0, 20, 1, &mut 0, 0, 0).unwrap();
	assert_eq!(batch.data_shards(), 1093);
	assert_eq!(block_shapes(&batch), vec![(13, 20), (540, 0), (540, 0)]);
	assert_eq!(batch.parity_shards(), 3);
	assert_eq!(batch.fec_percentage(), 0, "the frame as a whole is not protected");
	let first = &batch.as_bytes()[..batch.shard_size()];
	assert_eq!(
		u16::from_le_bytes(first[PAYLOAD_OFFSET + 6..PAYLOAD_OFFSET + 8].try_into().unwrap()),
		13,
		"the critical packet count names exactly the protected block"
	);
	let check = |rebuilt: Vec<u8>| assert_eq!(&rebuilt[8..8 + frame.len()], &frame[..]);
	check(recover_extended_frame(&batch, |_, _| false).unwrap());
	// Up to the parity count of the prefix is recovered, data and parity alike.
	check(recover_extended_frame(&batch, |block, i| block == 0 && [0, 7, 14].contains(&i)).unwrap());
	assert!(recover_extended_frame(&batch, |block, i| block == 0 && i < 4).is_err());
	// Detail has no parity: its loss is the client's partial frame, not recovery.
	assert!(recover_extended_frame(&batch, |block, i| block == 1 && i == 0).is_err());
}

#[test]
fn record_frames_that_fit_uniform_fec_keep_it_on_every_block() {
	let frame = record_frame(12, 150);
	let mut p = packetizer();
	p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
	let batch = p.pack(&frame, FrameType::Key, 80, 0, 20, 1, &mut 0, 0, 0).unwrap();
	assert_eq!(batch.fec_percentage(), 20);
	assert!(block_shapes(&batch).iter().all(|&(_, percentage)| percentage == 20));
}

#[test]
fn only_record_frames_protect_a_critical_prefix() {
	// The same bytes outside record framing have no prefix to protect.
	let frame = record_frame(12, 270);
	for dialect in [None, Some(PyroWaveDialect::NativeWireV1)] {
		let mut p = packetizer();
		p.set_pyrowave_dialect(dialect);
		let batch = p.pack(&frame, FrameType::Key, 80, 0, 20, 1, &mut 0, 0, 0).unwrap();
		assert_eq!(batch.parity_shards(), 0, "{dialect:?}");
	}
}

#[test]
fn critical_layout_limits() {
	// Three detail blocks of 1023 shards at most.
	let at_limit = critical_layout(13 + 3 * MAX_DATA_SHARDS_WITHOUT_FEC, 13, 20, 0, 4).unwrap();
	assert_eq!(at_limit.count, 4);
	assert!(
		at_limit.blocks[1..4]
			.iter()
			.all(|block| block.data == MAX_DATA_SHARDS_WITHOUT_FEC)
	);
	assert!(critical_layout(14 + 3 * MAX_DATA_SHARDS_WITHOUT_FEC, 13, 20, 0, 4).is_none());
	// A prefix one Reed-Solomon block cannot protect keeps whatever parity fits.
	let large = critical_layout(2000, 250, 20, 0, 4).unwrap().blocks[0];
	assert_eq!((large.data, large.parity, large.percentage), (250, 5, 2));
	assert!(critical_layout(2000, 255, 20, 0, 4).is_none());
	// The client's minimum raises the prefix's parity.
	let minimum = critical_layout(1100, 4, 20, 2, 4).unwrap().blocks[0];
	assert_eq!(minimum.parity, 2);
	assert_eq!(receiver_parity_shards(4, minimum.percentage), 2);
	// Nothing to protect, or no detail after the prefix.
	assert!(critical_layout(1100, 0, 20, 0, 4).is_none());
	assert!(critical_layout(1100, 1100, 20, 0, 4).is_none());
	assert!(critical_layout(1100, 13, 0, 0, 4).is_none());
}

#[test]
fn zero_percentage_and_zero_minimum_disable_fec() {
	let layout = packet_layout(100, 0, 0, 4).unwrap();
	assert!(layout.disable_fec);
	assert_eq!(layout.fec_percentage, 0);
}

fn packetizer() -> TestPacketizer {
	packetizer_with(false)
}

fn packetizer_with(encrypt: bool) -> TestPacketizer {
	let (_tx, rx) = tokio::sync::watch::channel(ActiveKeys::for_test([0; 16], 0));
	TestPacketizer::new(encrypt, rx)
}

#[test]
fn packet_sequence_wraps_on_both_data_and_parity() {
	for start in [u32::MAX, u32::MAX - 1] {
		let mut sequence = start;
		let batch = packetizer()
			.pack(&[0x55; 16], FrameType::Key, 1392, 0, 20, 1, &mut sequence, 0, 0)
			.unwrap();
		assert_eq!((batch.data_shards(), batch.parity_shards()), (1, 1));
		assert_eq!(sequence, start.wrapping_add(2));
		for (i, shard) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
			assert_eq!(
				u16::from_be_bytes([shard[2], shard[3]]),
				start.wrapping_add(i as u32) as u16
			);
		}
	}
}

#[test]
fn emitted_metadata_reconstructs_the_actual_parity_count() {
	for percentage in [5, 10, 20, 25] {
		let mut packetizer = packetizer();
		let mut sequence = 0;
		let batch = packetizer
			.pack(
				&vec![0x55; 992],
				FrameType::Key,
				116,
				0,
				percentage,
				1,
				&mut sequence,
				0,
				0,
			)
			.unwrap();
		let first = &batch.as_bytes()[..batch.shard_size()];
		let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
		let data = ((fec_info >> 22) & 0x3ff) as usize;
		let wire_percentage = ((fec_info >> 4) & 0xff) as u8;
		let parity = batch.shard_count() - data;
		assert_eq!(batch.frame_number(), 1);
		assert_eq!(batch.encoded_size(), 992);
		assert_eq!(batch.data_shards(), data);
		assert_eq!(batch.parity_shards(), parity);
		assert_eq!(batch.fec_blocks(), 1);
		assert_eq!(wire_percentage, percentage);
		assert_eq!(parity, receiver_parity_shards(data, wire_percentage));
	}
}

#[test]
fn minimum_parity_metadata_is_receiver_symmetric_for_a_tiny_frame() {
	let mut packetizer = packetizer();
	let mut sequence = 0;
	let batch = packetizer
		.pack(&[0x55; 16], FrameType::Key, 116, 2, 20, 1, &mut sequence, 0, 0)
		.unwrap();
	let first = &batch.as_bytes()[..batch.shard_size()];
	let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
	let data = ((fec_info >> 22) & 0x3ff) as usize;
	let wire_percentage = ((fec_info >> 4) & 0xff) as u8;
	assert_eq!(data, 1);
	assert_eq!(batch.shard_count(), 3);
	assert_eq!(receiver_parity_shards(data, wire_percentage), 2);
}

#[test]
fn no_fec_packetization_is_continuous_across_gso_chunk_boundaries() {
	for data_shards in [46 * 6, 46 * 7, 46 * 7 + 1, 46 * 8 - 7, 46 * 8] {
		let encoded_size = data_shards * 1376 - VIDEO_FRAME_HEADER_SIZE;
		let mut packetizer = packetizer();
		let mut sequence = 0;
		let batch = packetizer
			.pack(
				&vec![0x55; encoded_size],
				FrameType::Key,
				1392,
				0,
				0,
				1,
				&mut sequence,
				0,
				0,
			)
			.unwrap();
		assert_eq!(batch.shard_size(), 1408);
		assert_eq!(batch.data_shards(), data_shards);
		assert_eq!(batch.parity_shards(), 0);
		assert_eq!(batch.shard_count(), data_shards);
	}
}

#[test]
fn reed_solomon_recovers_up_to_parity_count_including_bursts() {
	let data_shards = 50;
	let parity_shards = receiver_parity_shards(data_shards, 20);
	let encoder = ReedSolomon::new(data_shards, parity_shards).unwrap();
	let mut shards: Vec<Vec<u8>> = (0..data_shards + parity_shards)
		.map(|index| {
			if index < data_shards {
				(0..128).map(|byte| (index ^ byte) as u8).collect()
			} else {
				vec![0; 128]
			}
		})
		.collect();
	encoder.encode(&mut shards).unwrap();
	let original = shards.clone();

	let mut recoverable: Vec<Option<Vec<u8>>> = shards.iter().cloned().map(Some).collect();
	for shard in &mut recoverable[7..7 + parity_shards] {
		*shard = None;
	}
	encoder.reconstruct(&mut recoverable).unwrap();
	for index in 0..data_shards {
		assert_eq!(recoverable[index].as_ref().unwrap(), &original[index]);
	}

	let mut unrecoverable: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
	for shard in &mut unrecoverable[7..7 + parity_shards + 1] {
		*shard = None;
	}
	assert!(encoder.reconstruct(&mut unrecoverable).is_err());
}

#[test]
fn client_minimum_uses_a_receiver_representable_percentage() {
	for data in 1..=255 {
		for requested in [0, 1, 5, 10, 20, 25, 100, 254, 255] {
			for minimum in [0, 1, 2, 3, 10, 100, MAX_SHARDS - data, usize::MAX] {
				let expected = (requested..=u8::MAX)
					.map(|p| (p, receiver_parity_shards(data, p)))
					.find(|&(_, parity)| parity >= minimum && data + parity <= MAX_SHARDS);
				assert_eq!(
					block_fec_parameters(data, requested, minimum),
					expected,
					"data={data}, requested={requested}, minimum={minimum}"
				);
			}
		}
	}
}

#[test]
fn four_block_boundary_degrades_smoothly() {
	let before = packet_layout(848, 20, 0, 4).unwrap();
	let after = packet_layout(849, 20, 0, 4).unwrap();
	assert_eq!(before.blocks, 4);
	assert_eq!(before.fec_percentage, 20);
	assert_eq!(after.blocks, 4);
	assert!(after.fec_percentage > 0);
	assert!(after.fec_percentage <= 20);
}

#[test]
fn small_protected_frames_reuse_storage_without_allocating() {
	let mut packetizer = packetizer_with(false).with_fec_pool(fec_thread_pool(2));
	let data = vec![0x3a; 16_000];
	drop(
		packetizer
			.pack(&data, FrameType::Key, 1392, 0, 20, 1, &mut 0, 9, 1)
			.unwrap(),
	);
	measurement_allocator::reset();
	let batch = packetizer
		.pack(&data, FrameType::Key, 1392, 0, 20, 2, &mut 0, 9, 1)
		.unwrap();
	let allocations = measurement_allocator::counts()[0];
	assert!(batch.parity_shards() > 0);
	assert_eq!(allocations, 0);
}

#[test]
fn unzeroed_pooled_buffers_match_fresh_zeroed_output() {
	let data: Vec<u8> = (0..220_000).map(|i| ((i * 13) ^ (i >> 5)) as u8).collect();
	for encrypt in [false, true] {
		for fec_percent in [0u8, 20u8] {
			let mut fresh = packetizer_with(encrypt);
			let mut dirty = packetizer_with(encrypt);
			// Pre-seed the reused pool with non-zero bytes larger than the frame.
			dirty.shard_pool.lock().unwrap().push(vec![0xaa; 512 * 1024]);

			let mut seq_fresh = 100;
			let mut seq_dirty = 100;
			let expected = fresh
				.pack(
					&data,
					if fec_percent > 0 {
						FrameType::Key
					} else {
						FrameType::Predicted
					},
					1392,
					0,
					fec_percent,
					42,
					&mut seq_fresh,
					90,
					1,
				)
				.unwrap();
			let actual = dirty
				.pack(
					&data,
					if fec_percent > 0 {
						FrameType::Key
					} else {
						FrameType::Predicted
					},
					1392,
					0,
					fec_percent,
					42,
					&mut seq_dirty,
					90,
					1,
				)
				.unwrap();
			assert_eq!(seq_fresh, seq_dirty);
			if !encrypt {
				assert_eq!(actual.as_bytes(), expected.as_bytes());
			} else {
				// Every shard decrypts, and to the bytes a zeroed buffer gives:
				// no stale pool byte reaches the wire under encryption either.
				let fresh_plain = decrypt_shards(&expected, &[0; 16]).unwrap();
				let dirty_plain = decrypt_shards(&actual, &[0; 16]).unwrap();
				assert_eq!(fresh_plain.len(), dirty_plain.len());
				for ((_, fresh), (_, dirty)) in fresh_plain.iter().zip(&dirty_plain) {
					assert_eq!(fresh, dirty);
				}
			}
		}
	}
}

#[test]
fn unzeroed_pooled_buffers_match_fresh_output_for_records() {
	// A record frame (Nightjar's dialect) with undersized final shards.
	let mut frame = Vec::new();
	frame.extend_from_slice(&(0x80000000u32 | 127 | (127 << 14)).to_le_bytes());
	frame.extend_from_slice(&32u32.to_le_bytes());
	for block in 0..32u32 {
		frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
		frame.extend_from_slice(&(block << 8).to_le_bytes());
	}
	for encrypt in [false, true] {
		for fec in [0u8, 20] {
			let mut fresh = packetizer_with(encrypt);
			let mut dirty = packetizer_with(encrypt);
			for p in [&mut fresh, &mut dirty] {
				p.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
			}
			dirty.shard_pool.lock().unwrap().push(vec![0xaa; 64 * 1024]);
			let expected = fresh.pack(&frame, FrameType::Key, 80, 0, fec, 1, &mut 0, 0, 0).unwrap();
			let actual = dirty.pack(&frame, FrameType::Key, 80, 0, fec, 1, &mut 0, 0, 0).unwrap();
			if encrypt {
				let fresh_plain = decrypt_shards(&expected, &[0; 16]).unwrap();
				let dirty_plain = decrypt_shards(&actual, &[0; 16]).unwrap();
				assert_eq!(
					fresh_plain.iter().map(|(_, plain)| plain).collect::<Vec<_>>(),
					dirty_plain.iter().map(|(_, plain)| plain).collect::<Vec<_>>()
				);
			} else {
				assert_eq!(actual.as_bytes(), expected.as_bytes());
			}
		}
	}
}

#[test]
fn prepare_pyrowave_mapped_matches_packetize_byte_for_byte() {
	use crate::session::stream::video::format::ChromaFormat;
	use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};

	// Build a realistic scattered raw bitstream with varying block sizes and empty holes.
	let mut bitstream = Vec::new();
	let mut meta = Vec::new();
	let mut word_cursor = 4u32; // non-zero starting offset
	bitstream.resize(word_cursor as usize * 4, 0xaa);
	let block_word_counts = [
		0u32, 4, 17, 0, 9, 64, 3, 250, 0, 12, 81, 45, 0, 33, 199, 7, 16, 400, 2, 111,
	];
	for (i, &words) in block_word_counts.iter().enumerate() {
		if words == 0 {
			meta.push(RawBitstreamPacket {
				offset_u32: word_cursor,
				num_words: 0,
			});
			continue;
		}
		// Add a gap between blocks in the mapped buffer to ensure non-contiguous reads work.
		let gap_words = (i as u32 % 5) + 1;
		word_cursor += gap_words;
		bitstream.resize(word_cursor as usize * 4, 0x55);
		let offset_u32 = word_cursor;
		let w0: u32 = ((i as u32 * 0x1337) & 0xffff) | ((words & 0xfff) << 16) | (3u32 << 28);
		let w1: u32 = ((i as u32) & 0xff) | ((i as u32) << 8);
		bitstream.extend_from_slice(&w0.to_le_bytes());
		bitstream.extend_from_slice(&w1.to_le_bytes());
		for w in 2..words {
			let val = (i as u32).wrapping_mul(2654435761).wrapping_add(w);
			bitstream.extend_from_slice(&val.to_le_bytes());
		}
		word_cursor += words;
		meta.push(RawBitstreamPacket {
			offset_u32,
			num_words: words,
		});
	}

	let mapped = MappedPyroWaveFrame::from_raw(
		FrameShape {
			width: 3840,
			height: 2160,
			chroma: ChromaFormat::Yuv420,
			hdr: true,
			narrow_range: false,
		},
		&meta,
		&bitstream,
		EncodeTimes::default(),
	)
	.unwrap();
	let flat = mapped.to_vec();

	for dialect in [
		None,
		Some(PyroWaveDialect::NativeWireV1),
		Some(PyroWaveDialect::RecordFramed),
	] {
		for encrypt in [false, true] {
			for (packet_size, fec, layout) in [
				(32, 0, FecBlockLayout::GameStream),
				(80, 20, FecBlockLayout::GameStream),
				(1392, 1, FecBlockLayout::GameStream),
				(1392, 20, FecBlockLayout::Extended),
			] {
				let mut ref_p = packetizer_with(encrypt);
				ref_p.set_pyrowave_dialect(dialect);
				ref_p.set_fec_layout(layout);
				let mut ref_seq = u32::MAX - 5;
				let expected = ref_p
					.pack(&flat, FrameType::Key, packet_size, 0, fec, 77, &mut ref_seq, 9000, 12)
					.unwrap();

				let mut mapped_p = packetizer_with(encrypt);
				mapped_p.set_pyrowave_dialect(dialect);
				mapped_p.set_fec_layout(layout);
				let pool = mapped_p.shard_pool();
				let mut mapped_seq = u32::MAX - 5;
				let mut warn = FecWarnings::default();
				let prepared = prepare_pyrowave_mapped(
					&mapped,
					PyroWaveFraming {
						dialect,
						fec_layout: layout,
						encrypt,
					},
					info(FrameType::Key, packet_size, 0, fec, 77, 9000, 12),
					&pool,
					&mut mapped_seq,
					&mut warn,
				)
				.unwrap();
				let actual = mapped_p.finish_prepared(prepared).unwrap();

				assert_eq!(
					mapped_seq, ref_seq,
					"{dialect:?} encrypt={encrypt} pkt={packet_size} fec={fec}"
				);
				assert_eq!(
					actual.as_bytes(),
					expected.as_bytes(),
					"{dialect:?} encrypt={encrypt} pkt={packet_size} fec={fec}"
				);
				assert_eq!(actual.shard_size(), expected.shard_size());
				assert_eq!(actual.data_shards(), expected.data_shards());
				assert_eq!(actual.parity_shards(), expected.parity_shards());
				assert_eq!(actual.fec_blocks(), expected.fec_blocks());
				assert_eq!(actual.fec_percentage(), expected.fec_percentage());
			}
		}
	}

	// Also verify a blank frame (0 non-zero blocks) and an exact-multiple payload boundary.
	let blank_meta = [RawBitstreamPacket {
		offset_u32: 0,
		num_words: 0,
	}];
	let blank_mapped = MappedPyroWaveFrame::from_raw(
		FrameShape {
			width: 1920,
			height: 1080,
			chroma: ChromaFormat::Yuv420,
			hdr: false,
			narrow_range: false,
		},
		&blank_meta,
		&[0u8; 8],
		EncodeTimes::default(),
	)
	.unwrap();
	let blank_flat = blank_mapped.to_vec();
	for dialect in [Some(PyroWaveDialect::NativeWireV1), Some(PyroWaveDialect::RecordFramed)] {
		let mut ref_p = packetizer_with(false);
		ref_p.set_pyrowave_dialect(dialect);
		let mut ref_seq = 0;
		let expected = ref_p
			.pack(&blank_flat, FrameType::Key, 32, 0, 20, 1, &mut ref_seq, 0, 0)
			.unwrap();

		let mut mapped_p = packetizer_with(false);
		mapped_p.set_pyrowave_dialect(dialect);
		let pool = mapped_p.shard_pool();
		let mut mapped_seq = 0;
		let mut warn = FecWarnings::default();
		let prepared = prepare_pyrowave_mapped(
			&blank_mapped,
			PyroWaveFraming {
				dialect,
				fec_layout: FecBlockLayout::GameStream,
				encrypt: false,
			},
			info(FrameType::Key, 32, 0, 20, 1, 0, 0),
			&pool,
			&mut mapped_seq,
			&mut warn,
		)
		.unwrap();
		let actual = mapped_p.finish_prepared(prepared).unwrap();
		assert_eq!(mapped_seq, ref_seq);
		assert_eq!(actual.as_bytes(), expected.as_bytes());
	}
}

#[test]
fn mapped_record_frames_find_the_critical_prefix_from_metadata() {
	use crate::session::stream::video::format::ChromaFormat;
	use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};

	// 128×128: blocks 0..12 are coarse. Scattered blocks with gaps and an
	// empty coarse block, too large for any protected uniform layout.
	let (mut bitstream, mut meta) = (vec![0xaa; 16], Vec::new());
	for block in 0..282u32 {
		let words = match block {
			5 => 0,
			0..12 => 16,
			_ => 64,
		};
		if words == 0 {
			meta.push(RawBitstreamPacket {
				offset_u32: (bitstream.len() / 4) as u32,
				num_words: 0,
			});
			continue;
		}
		bitstream.resize(bitstream.len() + (block as usize % 3 + 1) * 4, 0x55);
		let offset_u32 = (bitstream.len() / 4) as u32;
		bitstream.extend_from_slice(&((words << 16) | (2u32 << 28)).to_le_bytes());
		bitstream.extend_from_slice(&(block << 8).to_le_bytes());
		bitstream.extend((8..words * 4).map(|i| (i * 7 + block * 13) as u8));
		meta.push(RawBitstreamPacket {
			offset_u32,
			num_words: words,
		});
	}
	let mapped = MappedPyroWaveFrame::from_raw(
		FrameShape {
			width: 128,
			height: 128,
			chroma: ChromaFormat::Yuv420,
			hdr: false,
			narrow_range: false,
		},
		&meta,
		&bitstream,
		EncodeTimes::default(),
	)
	.unwrap();
	let flat = mapped.to_vec();
	for encrypt in [false, true] {
		let mut reference = packetizer_with(encrypt);
		reference.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
		let expected = reference
			.pack(&flat, FrameType::Key, 80, 0, 20, 3, &mut 0, 9000, 1)
			.unwrap();
		let mut mapped_p = packetizer_with(encrypt);
		let pool = mapped_p.shard_pool();
		let prepared = prepare_pyrowave_mapped(
			&mapped,
			PyroWaveFraming {
				dialect: Some(PyroWaveDialect::RecordFramed),
				fec_layout: FecBlockLayout::GameStream,
				encrypt,
			},
			info(FrameType::Key, 80, 0, 20, 3, 9000, 1),
			&pool,
			&mut 0,
			&mut FecWarnings::default(),
		)
		.unwrap();
		let actual = mapped_p.finish_prepared(prepared).unwrap();
		assert_eq!(actual.as_bytes(), expected.as_bytes(), "encrypt={encrypt}");
		if !encrypt {
			// 8 + 8 + 11 coarse records of 64 bytes: 12 shards of 64 bytes.
			assert_eq!(block_shapes(&actual)[0], (12, 20));
			assert!(
				block_shapes(&actual)[1..]
					.iter()
					.all(|&(_, percentage)| percentage == 0)
			);
		}
	}
}

#[test]
fn prepare_pyrowave_mapped_native_wire_v1_uses_contiguous_gpu_payload() {
	use crate::session::stream::video::format::ChromaFormat;
	use crate::session::stream::video::pyrowave::{MappedPyroWaveFrame, RawBitstreamPacket};

	// Lay out non-zero blocks back-to-back from offset 0 in shuffled GPU
	// allocation order (so `bitstream[..total]` != `mapped.to_vec()`), plus
	// trailing unused buffer capacity.
	let block_word_counts = [
		4u32, 0, 17, 9, 0, 64, 3, 250, 12, 81, 0, 45, 33, 199, 7, 16, 400, 2, 111,
	];
	let alloc_order: Vec<usize> = (0..block_word_counts.len())
		.filter(|&i| block_word_counts[i] != 0)
		.rev()
		.collect();
	let mut offsets = vec![0u32; block_word_counts.len()];
	let mut bitstream = Vec::new();
	let mut word_cursor = 0u32;
	for block_idx in alloc_order {
		let words = block_word_counts[block_idx];
		offsets[block_idx] = word_cursor;
		let w0: u32 = ((block_idx as u32 * 0x1337) & 0xffff) | ((words & 0xfff) << 16) | (4u32 << 28);
		let w1: u32 = ((block_idx as u32) & 0xff) | ((block_idx as u32) << 8);
		bitstream.extend_from_slice(&w0.to_le_bytes());
		bitstream.extend_from_slice(&w1.to_le_bytes());
		for w in 2..words {
			let val = (block_idx as u32).wrapping_mul(2654435761).wrapping_add(w);
			bitstream.extend_from_slice(&val.to_le_bytes());
		}
		word_cursor += words;
	}
	let payload_bytes = word_cursor as usize * 4;
	bitstream.resize(payload_bytes + 512, 0xcc);

	let meta: Vec<RawBitstreamPacket> = block_word_counts
		.iter()
		.enumerate()
		.map(|(i, &words)| RawBitstreamPacket {
			offset_u32: offsets[i],
			num_words: words,
		})
		.collect();

	let mapped = MappedPyroWaveFrame::from_gpu_raw(
		FrameShape {
			width: 3840,
			height: 2160,
			chroma: ChromaFormat::Yuv420,
			hdr: true,
			narrow_range: false,
		},
		&meta,
		&bitstream,
		EncodeTimes::default(),
	)
	.unwrap();
	assert_eq!(mapped.contiguous_payload(), Some(&bitstream[..payload_bytes]));

	let mut contiguous_frame = Vec::with_capacity(8 + payload_bytes);
	contiguous_frame.extend_from_slice(mapped.header());
	contiguous_frame.extend_from_slice(&bitstream[..payload_bytes]);
	let meta_ordered_frame = mapped.to_vec();
	assert_ne!(contiguous_frame, meta_ordered_frame);

	for encrypt in [false, true] {
		for (packet_size, fec, layout) in [
			(32, 0, FecBlockLayout::GameStream),
			(80, 20, FecBlockLayout::GameStream),
			(1392, 1, FecBlockLayout::GameStream),
			(1392, 20, FecBlockLayout::Extended),
		] {
			// NativeWireV1 copies the contiguous GPU payload directly.
			let mut ref_native = packetizer_with(encrypt);
			ref_native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
			ref_native.set_fec_layout(layout);
			let mut ref_seq = 100;
			let expected_native = ref_native
				.pack(
					&contiguous_frame,
					FrameType::Key,
					packet_size,
					0,
					fec,
					42,
					&mut ref_seq,
					9000,
					7,
				)
				.unwrap();

			let mut mapped_native = packetizer_with(encrypt);
			mapped_native.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
			mapped_native.set_fec_layout(layout);
			let pool = mapped_native.shard_pool();
			let mut mapped_seq = 100;
			let mut warn = FecWarnings::default();
			let prepared = prepare_pyrowave_mapped(
				&mapped,
				PyroWaveFraming {
					dialect: Some(PyroWaveDialect::NativeWireV1),
					fec_layout: layout,
					encrypt,
				},
				info(FrameType::Key, packet_size, 0, fec, 42, 9000, 7),
				&pool,
				&mut mapped_seq,
				&mut warn,
			)
			.unwrap();
			let actual_native = mapped_native.finish_prepared(prepared).unwrap();
			assert_eq!(mapped_seq, ref_seq);
			assert_eq!(actual_native.as_bytes(), expected_native.as_bytes());

			// RecordFramed keeps meta order and record-start flags even on contiguous GPU frames.
			let mut ref_record = packetizer_with(encrypt);
			ref_record.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
			ref_record.set_fec_layout(layout);
			let mut ref_rec_seq = 100;
			let expected_record = ref_record
				.pack(
					&meta_ordered_frame,
					FrameType::Key,
					packet_size,
					0,
					fec,
					42,
					&mut ref_rec_seq,
					9000,
					7,
				)
				.unwrap();

			let mut mapped_record = packetizer_with(encrypt);
			mapped_record.set_pyrowave_dialect(Some(PyroWaveDialect::RecordFramed));
			mapped_record.set_fec_layout(layout);
			let rec_pool = mapped_record.shard_pool();
			let mut mapped_rec_seq = 100;
			let mut rec_warn = FecWarnings::default();
			let rec_prepared = prepare_pyrowave_mapped(
				&mapped,
				PyroWaveFraming {
					dialect: Some(PyroWaveDialect::RecordFramed),
					fec_layout: layout,
					encrypt,
				},
				info(FrameType::Key, packet_size, 0, fec, 42, 9000, 7),
				&rec_pool,
				&mut mapped_rec_seq,
				&mut rec_warn,
			)
			.unwrap();
			let actual_record = mapped_record.finish_prepared(rec_prepared).unwrap();
			assert_eq!(mapped_rec_seq, ref_rec_seq);
			assert_eq!(actual_record.as_bytes(), expected_record.as_bytes());
		}
	}

	// Verify blank GPU frame with exact shard-multiple payload size (16 + 8 = 24 bytes).
	let blank_meta = [RawBitstreamPacket {
		offset_u32: 0,
		num_words: 0,
	}];
	let blank_mapped = MappedPyroWaveFrame::from_gpu_raw(
		FrameShape {
			width: 1920,
			height: 1080,
			chroma: ChromaFormat::Yuv420,
			hdr: false,
			narrow_range: false,
		},
		&blank_meta,
		&[0u8; 8],
		EncodeTimes::default(),
	)
	.unwrap();
	assert_eq!(blank_mapped.contiguous_payload(), Some(&[][..]));
	let blank_flat = blank_mapped.to_vec();
	for packet_size in [32usize, 40, 1392] {
		let mut ref_p = packetizer_with(false);
		ref_p.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
		let mut ref_seq = 0;
		let expected = ref_p
			.pack(&blank_flat, FrameType::Key, packet_size, 0, 20, 1, &mut ref_seq, 0, 0)
			.unwrap();
		let mut mapped_p = packetizer_with(false);
		mapped_p.set_pyrowave_dialect(Some(PyroWaveDialect::NativeWireV1));
		let pool = mapped_p.shard_pool();
		let mut mapped_seq = 0;
		let mut warn = FecWarnings::default();
		let prepared = prepare_pyrowave_mapped(
			&blank_mapped,
			PyroWaveFraming {
				dialect: Some(PyroWaveDialect::NativeWireV1),
				fec_layout: FecBlockLayout::GameStream,
				encrypt: false,
			},
			info(FrameType::Key, packet_size, 0, 20, 1, 0, 0),
			&pool,
			&mut mapped_seq,
			&mut warn,
		)
		.unwrap();
		let actual = mapped_p.finish_prepared(prepared).unwrap();
		assert_eq!(mapped_seq, ref_seq);
		assert_eq!(actual.as_bytes(), expected.as_bytes());
	}
}
