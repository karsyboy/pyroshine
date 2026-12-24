//! Encryption of video shards.

use std::sync::Arc;

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce as AwsNonce};
use rayon::prelude::*;

use super::PacketizeError;
use super::wire::ENC_PREFIX_SIZE;
use crate::session::SessionKeysReceiver;
use crate::session::keys::KeyNonces;
use crate::session::stream::cipher::SessionCipher;
use crate::session::stream::video::transport::shard_batch::ShardBuf;

/// Minimum shards in a frame to parallelize encryption across `fec_pool`.
/// Below this (~88 KiB), serial AWS-LC VAES/AES-NI finishes faster than a
/// thread-pool wakeup.
const PARALLEL_ENCRYPT_MIN_SHARDS: usize = 64;
/// Shards per Rayon encryption task (~44 KiB at 1392-byte packets).
const PARALLEL_ENCRYPT_CHUNK_SHARDS: usize = 32;

/// Video encryption for one packetizer epoch.
///
/// An epoch that negotiated encryption emits no shards at all once its key is
/// used up; it never degrades to plaintext.
pub(super) struct VideoEncryption {
	/// `None` is only ever the negotiated plaintext mode.
	keys: Option<EpochKey>,
}

struct EpochKey {
	/// Where a new key is published, read before every frame.
	source: SessionKeysReceiver,
	/// Server-owned generation of the published key (not the client key ID), and
	/// the cipher its client picked. A running epoch sees a resume's key before
	/// the client's ANNOUNCE picks the cipher, and may go on under both.
	made_for: (u64, SessionCipher),
	/// `None` once the key's nonce space is exhausted: nothing more may be
	/// encrypted with it. Boxed: the expanded key schedule is large.
	cipher: Option<Box<LessSafeKey>>,
	/// Nonces belong to the key, not to this packetizer: a recreated or
	/// concurrently draining packetizer for the same key shares them.
	nonces: Arc<KeyNonces>,
}

impl EpochKey {
	fn current(source: SessionKeysReceiver) -> Self {
		let (made_for, cipher, nonces) = {
			let keys = source.borrow();
			let made_for = (keys.material().generation(), keys.cipher());
			(
				made_for,
				Box::new(made_for.1.key(&keys)),
				keys.material().nonces().clone(),
			)
		};
		Self {
			source,
			made_for,
			cipher: Some(cipher),
			nonces,
		}
	}

	fn is_current(&self) -> bool {
		let keys = self.source.borrow();
		self.made_for == (keys.material().generation(), keys.cipher())
	}
}

impl VideoEncryption {
	pub(super) fn new(encrypt: bool, source: SessionKeysReceiver) -> Self {
		Self {
			keys: encrypt.then(|| EpochKey::current(source)),
		}
	}

	pub(super) fn is_enabled(&self) -> bool {
		self.keys.is_some()
	}

	/// Switch to a newly published key or picked cipher. Fails while the current one is used up.
	pub(super) fn refresh(&mut self) -> Result<(), PacketizeError> {
		let Some(key) = &mut self.keys else {
			return Ok(());
		};
		if !key.is_current() {
			*key = EpochKey::current(key.source.clone());
			tracing::debug!("Video encryption key updated");
		}
		match key.cipher {
			Some(_) => Ok(()),
			None => Err(PacketizeError::NoncesExhausted),
		}
	}

	/// Encrypt the frame's `count` shards in place, if the stream is encrypted.
	pub(super) fn seal(
		&mut self,
		shards: &mut ShardBuf,
		count: usize,
		frame_number: u32,
		pool: Option<&rayon::ThreadPool>,
	) -> Result<(), PacketizeError> {
		let Some(key) = &mut self.keys else {
			return Ok(());
		};
		// Reserve counters for the whole frame up front so exhaustion is
		// detected before any IV could repeat or partial work is done.
		let Ok(first_counter) = key.nonces.video.reserve(count as u64) else {
			tracing::error!("Video encryption nonce space exhausted; refusing to send further video");
			key.cipher = None;
			return Err(PacketizeError::NoncesExhausted);
		};
		let cipher = key.cipher.as_deref().ok_or(PacketizeError::NoncesExhausted)?;
		let frame_number = frame_number.to_le_bytes();
		let (storage, stride, prefix) = shards.raw_parts_mut();
		debug_assert_eq!(prefix, ENC_PREFIX_SIZE);
		debug_assert_eq!(storage.len(), count * stride);
		let seal_chunk = |(index, chunk): (usize, &mut [u8])| {
			let first = first_counter + (index * PARALLEL_ENCRYPT_CHUNK_SHARDS) as u64;
			chunk
				.chunks_exact_mut(stride)
				.zip(first..)
				.try_for_each(|(slot, counter)| encrypt_shard_slot(cipher, counter, frame_number, slot))
		};
		let chunk_bytes = PARALLEL_ENCRYPT_CHUNK_SHARDS * stride;
		match pool {
			Some(pool) if count >= PARALLEL_ENCRYPT_MIN_SHARDS && pool.current_num_threads() > 1 => {
				pool.install(|| storage.par_chunks_mut(chunk_bytes).enumerate().try_for_each(seal_chunk))
			},
			_ => storage.chunks_mut(chunk_bytes).enumerate().try_for_each(seal_chunk),
		}
	}
}

#[inline]
fn encrypt_shard_slot(
	cipher: &LessSafeKey,
	counter: u64,
	frame_number_le: [u8; 4],
	slot: &mut [u8],
) -> Result<(), PacketizeError> {
	// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
	let mut iv = [0u8; 12];
	iv[..8].copy_from_slice(&counter.to_le_bytes());
	iv[11] = b'V';

	let (prefix, shard_data) = slot.split_at_mut(ENC_PREFIX_SIZE);
	let tag = cipher
		.seal_in_place_separate_tag(AwsNonce::assume_unique_for_key(iv), Aad::empty(), shard_data)
		.map_err(|_| PacketizeError::Encryption)?;

	// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
	prefix[..12].copy_from_slice(&iv);
	prefix[12..16].copy_from_slice(&frame_number_le);
	prefix[16..32].copy_from_slice(tag.as_ref());
	Ok(())
}
