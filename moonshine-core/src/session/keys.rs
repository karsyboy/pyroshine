//! Session encryption keys and key-scoped AES-GCM nonce ownership.
//!
//! An authenticated `/launch` or `/resume` carries `rikey` (the AES-128 key the
//! client generated for this stream) and `rikeyid` (a 32-bit value the client
//! also uses as the audio IV prefix). Both are validated here, at the
//! authenticated boundary, before any session state changes.
//!
//! Every AES-GCM nonce the host emits is allocated from a [`KeyNonces`] owned by
//! the *key bytes*, never by a packetizer, encoder epoch or control task. A
//! `KeyLedger` in the session manager hands out the same sequences whenever
//! the same key reappears (unchanged resume, key-ID-only change, reconfigure,
//! or a later launch that reuses a key), so recreating any stream object
//! cannot restart a counter for a key that already used it. The client-supplied
//! key ID never participates in change detection: each publication receives a
//! server-owned [`KeyMaterial::generation`]. Encrypted RTSP additionally
//! requires a single-use admission for the client-originated nonce sequence;
//! its fingerprint survives eviction from the host nonce ledger.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use sha2::{Digest, Sha256};

use crate::session::stream::cipher::{SessionCipher, SessionCiphers};

/// AES-128 key length. Moonlight's `remoteInputAesKey` is a fixed 16-byte array
/// sent as 32 hex digits.
pub const REMOTE_INPUT_KEY_LEN: usize = 16;

/// Why a launch/resume key parameter was rejected. Messages never echo key bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
	/// `rikey` is not hexadecimal.
	InvalidHex,
	/// `rikey` does not decode to exactly [`REMOTE_INPUT_KEY_LEN`] bytes.
	InvalidLength(usize),
	/// `rikeyid` is not a 32-bit decimal value.
	InvalidKeyId,
}

impl fmt::Display for KeyError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidHex => write!(f, "'rikey' is not valid hexadecimal"),
			Self::InvalidLength(len) => {
				write!(f, "'rikey' must be {REMOTE_INPUT_KEY_LEN} bytes, got {len}")
			},
			Self::InvalidKeyId => write!(f, "'rikeyid' must be a 32-bit decimal integer"),
		}
	}
}

/// A validated AES-128 session key.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteInputKey([u8; REMOTE_INPUT_KEY_LEN]);

impl RemoteInputKey {
	pub const fn from_bytes(bytes: [u8; REMOTE_INPUT_KEY_LEN]) -> Self {
		Self(bytes)
	}

	/// Parse `rikey`: exactly 32 hexadecimal digits.
	pub fn from_hex(value: &str) -> Result<Self, KeyError> {
		let bytes = hex::decode(value).map_err(|error| match error {
			hex::FromHexError::OddLength => KeyError::InvalidLength(value.len() / 2),
			_ => KeyError::InvalidHex,
		})?;
		let len = bytes.len();
		bytes.try_into().map(Self).map_err(|_| KeyError::InvalidLength(len))
	}

	pub fn as_bytes(&self) -> &[u8; REMOTE_INPUT_KEY_LEN] {
		&self.0
	}

	fn fingerprint(&self) -> [u8; 32] {
		let mut hasher = Sha256::new();
		hasher.update(b"moonshine key-scoped nonce ledger v1");
		hasher.update(self.0);
		hasher.finalize().into()
	}
}

impl fmt::Debug for RemoteInputKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("RemoteInputKey(<redacted>)")
	}
}

/// The client's 32-bit `rikeyid`.
///
/// Moonlight formats it as a signed `int`; other clients may format the same
/// 32 bits unsigned. Both spellings are accepted and normalized, matching the
/// client's `BE32(avRiKeyId + sequence)` audio IV arithmetic. Values outside
/// either 32-bit range are rejected rather than truncated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteInputKeyId(u32);

impl RemoteInputKeyId {
	pub const fn new(value: u32) -> Self {
		Self(value)
	}

	pub fn parse(value: &str) -> Result<Self, KeyError> {
		let value: i64 = value.parse().map_err(|_| KeyError::InvalidKeyId)?;
		if (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&value) {
			Ok(Self(value as u32))
		} else {
			Err(KeyError::InvalidKeyId)
		}
	}

	pub const fn get(self) -> u32 {
		self.0
	}
}

/// Validated key parameters from an authenticated launch/resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionKeyData {
	pub key: RemoteInputKey,
	pub key_id: RemoteInputKeyId,
	/// Encrypted RTSP was negotiated at the authenticated HTTP boundary.
	pub(crate) rtsp_encrypted: bool,
}

impl SessionKeyData {
	pub fn new(key: RemoteInputKey, key_id: RemoteInputKeyId) -> Self {
		Self {
			key,
			key_id,
			rtsp_encrypted: false,
		}
	}

	pub(crate) fn with_rtsp_encryption(mut self, enabled: bool) -> Self {
		self.rtsp_encrypted = enabled;
		self
	}

	/// Validate the `rikey`/`rikeyid` pair of a launch/resume request.
	pub fn from_params(rikey: &str, rikeyid: &str) -> Result<Self, KeyError> {
		Ok(Self::new(
			RemoteInputKey::from_hex(rikey)?,
			RemoteInputKeyId::parse(rikeyid)?,
		))
	}
}

/// A nonce counter was exhausted; the key must not encrypt anything further.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonceExhausted;

/// Monotonic, never-wrapping allocator for one nonce counter field of one key.
///
/// Allocation is a single lock-free `fetch_update` per reservation, so the
/// video hot path reserves a whole FEC block of nonces at once and contends
/// only with other users of the same key.
#[derive(Debug)]
pub struct NonceSequence {
	next: AtomicU64,
	/// Exclusive upper bound: the size of the counter field in the wire nonce.
	end: u64,
}

impl NonceSequence {
	fn new(start: u64, end: u64) -> Self {
		Self {
			next: AtomicU64::new(start.min(end)),
			end,
		}
	}

	/// Reserve `count` consecutive counters and return the first. A reservation
	/// that would reach `end` fails without handing anything out; counters
	/// never wrap and are never handed out twice.
	pub fn reserve(&self, count: u64) -> Result<u64, NonceExhausted> {
		self.next
			.try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
				next.checked_add(count).filter(|&after| after <= self.end)
			})
			.map_err(|_| NonceExhausted)
	}

	/// First counter not yet handed out.
	pub fn high_water(&self) -> u64 {
		self.next.load(Ordering::Acquire)
	}

	/// Accept a strictly increasing authenticated peer counter without wrap.
	/// Call only after authenticating the incoming message.
	pub(crate) fn accept(&self, sequence: u64) -> Result<(), NonceExhausted> {
		self.next
			.try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
				(sequence >= next && sequence < self.end).then(|| sequence + 1)
			})
			.map(|_| ())
			.map_err(|_| NonceExhausted)
	}
}

/// Video GCM IVs carry a 64-bit little-endian counter in bytes 0..8 (byte 11 = 'V').
pub const VIDEO_NONCE_END: u64 = u64::MAX;
/// Host control GCM IVs carry the 32-bit envelope sequence number (bytes 10..12 = "HC").
pub const CONTROL_NONCE_END: u64 = 1 << 32;
/// An authenticated audio or microphone packet carries a 32-bit round and a 16-bit sequence number.
const AUDIO_ROUNDS_END: u64 = 1 << 32;
const MICROPHONE_NONCE_END: u64 = 1 << 48;

/// All host-originated AES-GCM nonce spaces of one key. Direction bytes in
/// the wire IVs keep these spaces (and the client's) disjoint.
#[derive(Debug)]
pub struct KeyNonces {
	pub video: NonceSequence,
	pub control: NonceSequence,
	pub(crate) rtsp_host: NonceSequence,
	pub(crate) rtsp_client: NonceSequence,
	/// Of the key derived for roaming (`stream::control::roaming`).
	pub(crate) roaming_host: NonceSequence,
	pub(crate) roaming_client: NonceSequence,
	/// Of the key derived for authenticated audio: the upper 32 bits of a packet's counter. Each
	/// value stands for all 65,536 sequence numbers.
	pub(crate) audio_rounds: NonceSequence,
	/// Of the key derived for the client's authenticated microphone packets.
	pub(crate) microphone_client: NonceSequence,
}

impl KeyNonces {
	fn starting_at(floor: NonceFloor) -> Self {
		Self {
			video: NonceSequence::new(floor.video, VIDEO_NONCE_END),
			control: NonceSequence::new(floor.control, CONTROL_NONCE_END),
			// RTSP uses separate HR/CR domains and a 32-bit wire counter.
			rtsp_host: NonceSequence::new(floor.rtsp_host.max(1), CONTROL_NONCE_END),
			// Moonlight starts the client sequence at 1 for a fresh handshake.
			// Admission prevents a second encrypted handshake with an old key.
			rtsp_client: NonceSequence::new(1, CONTROL_NONCE_END),
			// A client goes on where its last connection with the key stopped.
			roaming_host: NonceSequence::new(floor.roaming_host.max(1), CONTROL_NONCE_END),
			roaming_client: NonceSequence::new(1, CONTROL_NONCE_END),
			audio_rounds: NonceSequence::new(floor.audio_rounds, AUDIO_ROUNDS_END),
			microphone_client: NonceSequence::new(0, MICROPHONE_NONCE_END),
		}
	}

	#[cfg(test)]
	pub(crate) fn for_test(video_start: u64, control_start: u64) -> Arc<Self> {
		Arc::new(Self::starting_at(NonceFloor {
			video: video_start,
			control: control_start,
			..NonceFloor::default()
		}))
	}
}

/// A published key: validated bytes, a server-owned generation and the
/// key-scoped nonce owner. Consumers compare `generation`, never the key ID.
pub struct KeyMaterial {
	key: RemoteInputKey,
	generation: u64,
	nonces: Arc<KeyNonces>,
}

impl KeyMaterial {
	pub fn key(&self) -> &RemoteInputKey {
		&self.key
	}

	pub fn generation(&self) -> u64 {
		self.generation
	}

	pub fn nonces(&self) -> &Arc<KeyNonces> {
		&self.nonces
	}
}

impl fmt::Debug for KeyMaterial {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("KeyMaterial")
			.field("generation", &self.generation)
			.finish_non_exhaustive()
	}
}

/// The key state watched by the audio, video and control workers.
#[derive(Clone, Debug)]
pub struct ActiveKeys {
	material: Arc<KeyMaterial>,
	key_id: RemoteInputKeyId,
	pub(crate) rtsp_encrypted: bool,
	/// The ciphers its client picked, once it did.
	ciphers: Arc<OnceLock<SessionCiphers>>,
}

impl ActiveKeys {
	/// The cipher of the video and control streams.
	pub(crate) fn cipher(&self) -> SessionCipher {
		self.ciphers.get().copied().unwrap_or_default().stream
	}

	/// Whether audio and microphone packets are authenticated.
	pub(crate) fn audio_aead(&self) -> bool {
		self.ciphers.get().is_some_and(|ciphers| ciphers.audio_aead)
	}

	/// Take the client's choice. False if it chose another one for these keys before: the streams
	/// may use that already.
	pub(crate) fn choose_ciphers(&self, ciphers: SessionCiphers) -> bool {
		*self.ciphers.get_or_init(|| ciphers) == ciphers
	}

	pub fn material(&self) -> &Arc<KeyMaterial> {
		&self.material
	}

	pub fn key(&self) -> &RemoteInputKey {
		&self.material.key
	}

	pub fn key_id(&self) -> RemoteInputKeyId {
		self.key_id
	}

	/// Keys for tests and tools that run without a session manager. Each call
	/// gets independent nonce sequences, so callers must use distinct keys.
	#[cfg(test)]
	pub(crate) fn for_test(key: [u8; REMOTE_INPUT_KEY_LEN], key_id: u32) -> Self {
		KeyLedger::default().publish(SessionKeyData::new(
			RemoteInputKey::from_bytes(key),
			RemoteInputKeyId::new(key_id),
		))
	}

	/// Keys sharing injected nonce sequences (e.g. near exhaustion), published
	/// under a fresh generation.
	#[cfg(test)]
	pub(crate) fn with_nonces(key: [u8; REMOTE_INPUT_KEY_LEN], key_id: u32, nonces: Arc<KeyNonces>) -> Self {
		static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1 << 40);
		Self {
			material: Arc::new(KeyMaterial {
				key: RemoteInputKey::from_bytes(key),
				generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
				nonces,
			}),
			key_id: RemoteInputKeyId::new(key_id),
			rtsp_encrypted: false,
			ciphers: Default::default(),
		}
	}
}

#[derive(Clone, Copy, Debug, Default)]
struct NonceFloor {
	video: u64,
	control: u64,
	rtsp_host: u64,
	roaming_host: u64,
	audio_rounds: u64,
}

/// Retained key fingerprints. Each distinct key adds one small entry; past this
/// bound, entries no longer referenced by any published key are folded into
/// the floor below.
const MAX_LEDGER_ENTRIES: usize = 4096;

// Unlike host nonce allocation, the peer's counter starts at 1 for each
// encrypted RTSP handshake. A global eviction floor would reject fresh keys.
// Keep an exact history of the most recent admissions instead. Past the
// bound the oldest fingerprint is dropped: refusing new keys instead would
// let one paired client lock every client out of encrypted RTSP (mandatory
// WAN sessions included) until a restart. Dropping a fingerprint only
// matters if a client reuses a random key tens of thousands of handshakes
// later; if that key is still live, its shared client counter still rejects
// the replayed sequence numbers.
const MAX_RTSP_KEY_HISTORY: usize = 65_536;

/// Why a key for encrypted RTSP was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RtspKeyError {
	#[error("the key was already used")]
	Reused,
	#[error("the key was not admitted first")]
	NotReserved,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RtspKeyAdmission {
	Reserved,
	Published,
}

/// Process-lifetime owner of nonce sequences, keyed by a one-way fingerprint
/// of the key (key bytes are not retained after a session ends).
#[derive(Default)]
pub(crate) struct KeyLedger {
	sequences: HashMap<[u8; 32], Arc<KeyNonces>>,
	/// Encrypted RTSP admissions are single-use within the most recent
	/// [`MAX_RTSP_KEY_HISTORY`] admissions, even after their nonce sequences
	/// are evicted. No key bytes are stored.
	rtsp_history: HashMap<[u8; 32], RtspKeyAdmission>,
	/// Admission order of `rtsp_history`, oldest first.
	rtsp_order: VecDeque<[u8; 32]>,
	/// Start for keys not in the ledger: at least the high-water mark of every
	/// evicted entry, so a key returning after eviction still cannot reuse a
	/// counter (any start value is valid on the wire).
	floor: NonceFloor,
	next_generation: u64,
}

impl KeyLedger {
	/// Reserve a fresh key at the authenticated HTTP boundary, before any
	/// session replacement or rekey. This reservation is deliberately not
	/// rolled back on failure: a new attempt must supply a new key. Legacy
	/// plaintext RTSP does not use this history or consume its capacity.
	pub(crate) fn reserve_rtsp_key(&mut self, keys: &SessionKeyData) -> Result<(), RtspKeyError> {
		if !keys.rtsp_encrypted {
			return Ok(());
		}
		let fingerprint = keys.key.fingerprint();
		if self.rtsp_history.contains_key(&fingerprint) {
			return Err(RtspKeyError::Reused);
		}
		while self.rtsp_history.len() >= MAX_RTSP_KEY_HISTORY {
			let Some(oldest) = self.rtsp_order.pop_front() else {
				break;
			};
			self.rtsp_history.remove(&oldest);
		}
		self.rtsp_history.insert(fingerprint, RtspKeyAdmission::Reserved);
		self.rtsp_order.push_back(fingerprint);
		Ok(())
	}

	/// Publish validated keys, sharing host nonce sequences with every earlier
	/// use of the same key bytes. An encrypted RTSP admission is consumed
	/// exactly once, so even an internal caller cannot reset the peer counter
	/// by publishing a previously admitted key again.
	pub(crate) fn publish_admitted(&mut self, keys: SessionKeyData) -> Result<ActiveKeys, RtspKeyError> {
		let fingerprint = keys.key.fingerprint();
		if keys.rtsp_encrypted {
			let admission = self
				.rtsp_history
				.get_mut(&fingerprint)
				.ok_or(RtspKeyError::NotReserved)?;
			if *admission == RtspKeyAdmission::Published {
				return Err(RtspKeyError::Reused);
			}
			*admission = RtspKeyAdmission::Published;
		}
		if !self.sequences.contains_key(&fingerprint) && self.sequences.len() >= MAX_LEDGER_ENTRIES {
			self.evict_unused();
		}
		let floor = self.floor;
		let nonces = self
			.sequences
			.entry(fingerprint)
			.or_insert_with(|| Arc::new(KeyNonces::starting_at(floor)))
			.clone();
		self.next_generation += 1;
		Ok(ActiveKeys {
			material: Arc::new(KeyMaterial {
				key: keys.key,
				generation: self.next_generation,
				nonces,
			}),
			key_id: keys.key_id,
			rtsp_encrypted: keys.rtsp_encrypted,
			ciphers: Default::default(),
		})
	}

	#[cfg(test)]
	pub(crate) fn publish(&mut self, keys: SessionKeyData) -> ActiveKeys {
		self.publish_admitted(keys).unwrap()
	}

	fn evict_unused(&mut self) {
		let floor = &mut self.floor;
		self.sequences.retain(|_, nonces| {
			if Arc::strong_count(nonces) > 1 {
				return true;
			}
			floor.video = floor.video.max(nonces.video.high_water());
			floor.control = floor.control.max(nonces.control.high_water());
			floor.rtsp_host = floor.rtsp_host.max(nonces.rtsp_host.high_water());
			floor.roaming_host = floor.roaming_host.max(nonces.roaming_host.high_water());
			floor.audio_rounds = floor.audio_rounds.max(nonces.audio_rounds.high_water());
			false
		});
	}

	#[cfg(test)]
	fn len(&self) -> usize {
		self.sequences.len()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn key_shape_is_exactly_sixteen_bytes_of_hex() {
		assert!(RemoteInputKey::from_hex(&"ab".repeat(16)).is_ok());
		assert!(RemoteInputKey::from_hex(&"AB".repeat(16)).is_ok());
		for (value, error) in [
			(String::new(), KeyError::InvalidLength(0)),
			("ab".repeat(15), KeyError::InvalidLength(15)),
			("ab".repeat(17), KeyError::InvalidLength(17)),
			("abc".to_string(), KeyError::InvalidLength(1)),
			("zz".repeat(16), KeyError::InvalidHex),
			(format!("{} ", "ab".repeat(16)), KeyError::InvalidLength(16)),
		] {
			assert_eq!(RemoteInputKey::from_hex(&value), Err(error), "{value:?}");
		}
		assert_eq!(
			RemoteInputKey::from_hex(&format!("{}g", "a".repeat(31))),
			Err(KeyError::InvalidHex)
		);
	}

	#[test]
	fn key_ids_accept_signed_and_unsigned_32_bit_forms() {
		for (value, expected) in [
			("0", 0),
			("1", 1),
			("-1", u32::MAX),
			("2147483647", i32::MAX as u32),
			("-2147483648", i32::MIN as u32),
			("4294967295", u32::MAX),
			("2147483648", 1 << 31),
		] {
			assert_eq!(RemoteInputKeyId::parse(value).unwrap().get(), expected, "{value}");
		}
		for value in [
			"",
			"x",
			"1.5",
			"4294967296",
			"-2147483649",
			"9223372036854775807",
			"-9223372036854775808",
			"99999999999999999999",
		] {
			assert_eq!(RemoteInputKeyId::parse(value), Err(KeyError::InvalidKeyId), "{value}");
		}
	}

	#[test]
	fn debug_output_redacts_keys() {
		let keys = SessionKeyData::from_params(&"7f".repeat(16), "5").unwrap();
		let rendered = format!("{keys:?} {:?}", KeyLedger::default().publish(keys.clone()));
		assert!(!rendered.contains("127"), "{rendered}");
		assert!(!rendered.to_lowercase().contains("7f7f"), "{rendered}");
	}

	#[test]
	fn same_key_shares_nonces_across_publications_and_key_ids() {
		let mut ledger = KeyLedger::default();
		let key = RemoteInputKey::from_bytes([1; 16]);
		let first = ledger.publish(SessionKeyData::new(key.clone(), RemoteInputKeyId::new(1)));
		let same_id = ledger.publish(SessionKeyData::new(key.clone(), RemoteInputKeyId::new(1)));
		let new_id = ledger.publish(SessionKeyData::new(key, RemoteInputKeyId::new(i32::MIN as u32)));
		let other = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([2; 16]),
			RemoteInputKeyId::new(1),
		));

		// Generations are server-owned and distinct for every publication.
		let generations = [&first, &same_id, &new_id, &other].map(|keys| keys.material().generation());
		assert!(generations.windows(2).all(|pair| pair[0] < pair[1]));

		assert!(Arc::ptr_eq(first.material().nonces(), same_id.material().nonces()));
		assert!(Arc::ptr_eq(first.material().nonces(), new_id.material().nonces()));
		assert!(!Arc::ptr_eq(first.material().nonces(), other.material().nonces()));
		assert_eq!(first.material().nonces().video.reserve(10), Ok(0));
		assert_eq!(new_id.material().nonces().video.reserve(1), Ok(10));
		assert_eq!(other.material().nonces().video.reserve(1), Ok(0));
	}

	#[test]
	fn exhaustion_fails_before_reuse_and_is_sticky() {
		let sequence = NonceSequence::new(VIDEO_NONCE_END - 3, VIDEO_NONCE_END);
		assert_eq!(sequence.reserve(2), Ok(VIDEO_NONCE_END - 3));
		assert_eq!(sequence.reserve(2), Err(NonceExhausted), "would hand out END");
		assert_eq!(sequence.reserve(1), Ok(VIDEO_NONCE_END - 1));
		assert_eq!(sequence.reserve(1), Err(NonceExhausted));
		assert_eq!(sequence.reserve(0), Ok(VIDEO_NONCE_END));
		assert_eq!(sequence.reserve(u64::MAX), Err(NonceExhausted), "no wrapping add");

		let control = NonceSequence::new(CONTROL_NONCE_END - 1, CONTROL_NONCE_END);
		assert_eq!(control.reserve(1), Ok(u64::from(u32::MAX)));
		assert_eq!(control.reserve(1), Err(NonceExhausted));
	}

	#[test]
	fn concurrent_reservations_are_disjoint() {
		let nonces = KeyNonces::for_test(0, 0);
		let threads: Vec<_> = (0..4)
			.map(|_| {
				let nonces = nonces.clone();
				std::thread::spawn(move || (0..1000).map(|_| nonces.video.reserve(3).unwrap()).collect::<Vec<_>>())
			})
			.collect();
		let mut starts: Vec<u64> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
		starts.sort_unstable();
		assert!(starts.windows(2).all(|pair| pair[1] - pair[0] == 3));
		assert_eq!(nonces.video.high_water(), 12_000);
	}

	#[test]
	fn evicted_keys_resume_above_their_previous_high_water() {
		let mut ledger = KeyLedger::default();
		let reused = RemoteInputKey::from_bytes([0xaa; 16]);
		let first = ledger.publish(SessionKeyData::new(reused.clone(), RemoteInputKeyId::new(0)));
		first.material().nonces().video.reserve(500).unwrap();
		first.material().nonces().control.reserve(7).unwrap();
		first.material().nonces().rtsp_host.reserve(9).unwrap();
		drop(first);

		// A still-published key is never evicted.
		let live = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([0xbb; 16]),
			RemoteInputKeyId::new(0),
		));
		for index in 0..MAX_LEDGER_ENTRIES as u32 {
			let mut bytes = [0u8; 16];
			bytes[..4].copy_from_slice(&index.to_le_bytes());
			bytes[15] = 0x55;
			ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes(bytes),
				RemoteInputKeyId::new(0),
			));
		}
		assert!(ledger.len() <= MAX_LEDGER_ENTRIES);
		let again = ledger.publish(SessionKeyData::new(reused, RemoteInputKeyId::new(0)));
		assert!(again.material().nonces().video.reserve(1).unwrap() >= 500);
		assert!(again.material().nonces().control.reserve(1).unwrap() >= 7);
		assert!(again.material().nonces().rtsp_host.reserve(1).unwrap() >= 10);
		let live_again = ledger.publish(SessionKeyData::new(
			RemoteInputKey::from_bytes([0xbb; 16]),
			RemoteInputKeyId::new(0),
		));
		assert!(Arc::ptr_eq(live.material().nonces(), live_again.material().nonces()));
	}

	#[test]
	fn encrypted_rtsp_key_history_survives_eviction_without_affecting_fresh_keys() {
		let mut ledger = KeyLedger::default();
		let data = SessionKeyData::new(RemoteInputKey::from_bytes([0x42; 16]), RemoteInputKeyId::new(1))
			.with_rtsp_encryption(true);
		ledger.reserve_rtsp_key(&data).unwrap();
		let active = ledger.publish(data.clone());
		active.material().nonces().rtsp_client.accept(7).unwrap();
		active.material().nonces().rtsp_host.reserve(9).unwrap();
		drop(active);
		// A key ID change does not make the AES key fresh.
		let mut reused = data.clone();
		reused.key_id = RemoteInputKeyId::new(2);
		assert_eq!(ledger.reserve_rtsp_key(&reused), Err(RtspKeyError::Reused));
		assert!(matches!(
			ledger.publish_admitted(reused.clone()),
			Err(RtspKeyError::Reused)
		));
		ledger.evict_unused();
		assert_eq!(ledger.len(), 0);
		assert_eq!(ledger.reserve_rtsp_key(&reused), Err(RtspKeyError::Reused));
		// Neither the HTTPS boundary nor an internal publisher can admit a
		// second encrypted handshake after the counter state was evicted.
		assert!(matches!(
			ledger.publish_admitted(reused.clone()),
			Err(RtspKeyError::Reused)
		));
		// Plaintext RTSP remains compatible with existing key reuse; it does
		// not make a previously admitted encrypted key fresh again.
		let legacy = ledger.publish(reused.clone().with_rtsp_encryption(false));
		assert!(legacy.material().nonces().rtsp_host.reserve(1).unwrap() >= 10);
		assert_eq!(ledger.reserve_rtsp_key(&reused), Err(RtspKeyError::Reused));
		let fresh = SessionKeyData::new(RemoteInputKey::from_bytes([0x43; 16]), RemoteInputKeyId::new(1))
			.with_rtsp_encryption(true);
		assert!(matches!(
			ledger.publish_admitted(fresh.clone()),
			Err(RtspKeyError::NotReserved)
		));
		ledger.reserve_rtsp_key(&fresh).unwrap();
		let fresh = ledger.publish(fresh);
		assert!(fresh.material().nonces().rtsp_client.accept(1).is_ok());
	}

	#[test]
	fn encrypted_rtsp_history_drops_the_oldest_admission_at_capacity() {
		let key = |index: u64| {
			let mut bytes = [0; 16];
			bytes[..8].copy_from_slice(&index.to_le_bytes());
			SessionKeyData::new(RemoteInputKey::from_bytes(bytes), RemoteInputKeyId::new(0)).with_rtsp_encryption(true)
		};
		let mut ledger = KeyLedger::default();
		// The oldest admission is live: its client counter already advanced.
		ledger.reserve_rtsp_key(&key(0)).unwrap();
		let live = ledger.publish(key(0));
		live.material().nonces().rtsp_client.accept(3).unwrap();
		for index in 1..MAX_RTSP_KEY_HISTORY as u64 {
			ledger.reserve_rtsp_key(&key(index)).unwrap();
		}
		// A full history never locks out fresh keys; it forgets the oldest.
		ledger.reserve_rtsp_key(&key(u64::MAX)).unwrap();
		assert_eq!(ledger.rtsp_history.len(), MAX_RTSP_KEY_HISTORY);
		assert_eq!(ledger.rtsp_order.len(), MAX_RTSP_KEY_HISTORY);
		assert_eq!(ledger.reserve_rtsp_key(&key(1)), Err(RtspKeyError::Reused));
		// The forgotten live key can be admitted again, but shares the live
		// nonce sequences, so a replayed handshake from sequence 1 still fails.
		ledger.reserve_rtsp_key(&key(0)).unwrap();
		let again = ledger.publish(key(0));
		assert!(Arc::ptr_eq(live.material().nonces(), again.material().nonces()));
		assert!(again.material().nonces().rtsp_client.accept(1).is_err());
		// Legacy sessions never enter the history.
		let legacy = SessionKeyData::new(RemoteInputKey::from_bytes([0xff; 16]), RemoteInputKeyId::new(0));
		assert!(ledger.reserve_rtsp_key(&legacy).is_ok());
		assert!(!ledger.publish(legacy).rtsp_encrypted);
		assert_eq!(ledger.rtsp_history.len(), MAX_RTSP_KEY_HISTORY);
	}
}
