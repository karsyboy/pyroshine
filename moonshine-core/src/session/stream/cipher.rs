//! The ciphers a client may pick for its stream, an extension that Nightjar defines.
//!
//! The host offers them as a mask, in `/serverinfo` (`SessionCiphers`) and in DESCRIBE
//! (`a=x-rl-cipher`): 1 AES-128-GCM, 2 ChaCha20-Poly1305, 4 authenticated audio and microphone
//! packets. A client picks in ANNOUNCE:
//!
//! - `x-rl-cipher.choice`: 0, 1 or nothing keeps AES-128-GCM, 2 takes ChaCha20-Poly1305 for video
//!   and control. That is faster on devices without AES instructions. Packets keep their layout,
//!   nonces and (empty) associated data.
//! - `x-rl-audio.aead:1`: audio (when it is encrypted) and the microphone use the same cipher
//!   instead of Moonlight's AES-128-CBC, which notices no change to a packet. Each has a key of its
//!   own. The nonce is the key id and the packet's 64-bit counter, both big-endian: the sequence
//!   number, and above it a 32-bit count of its rounds, which the header carries. The header is the
//!   associated data and the tag follows the ciphertext.
//!
//! The choice belongs to one launch or resume and is made once
//! ([`crate::session::keys::ActiveKeys::choose_ciphers`]). A resume's key is in use before its
//! client's ANNOUNCE, with AES-128-GCM, so the streams follow the choice when it comes. Based on
//! Moonshine's (d4d425a1).

use aws_lc_rs::aead::{AES_128_GCM, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::hkdf::{HKDF_SHA256, Prk, Salt};

use crate::session::keys::ActiveKeys;

const AES_128_GCM_BIT: u8 = 1;
const CHACHA20_POLY1305_BIT: u8 = 2;
const AUDIO_AEAD_BIT: u8 = 4;
/// What this host offers.
pub(crate) const OFFERED: u8 = AES_128_GCM_BIT | CHACHA20_POLY1305_BIT | AUDIO_AEAD_BIT;
/// The ANNOUNCE attribute with the client's choice.
pub(crate) const CHOICE_ATTRIBUTE: &str = "x-rl-cipher.choice";
/// The ANNOUNCE attribute that asks for authenticated audio and microphone packets.
pub(crate) const AUDIO_AEAD_ATTRIBUTE: &str = "x-rl-audio.aead";
/// Bytes of the tag after an authenticated audio or microphone packet.
pub(in crate::session::stream) const TAG_LEN: usize = 16;

/// The HKDF info of the ChaCha20-Poly1305 key.
const CHACHA20_KEY_INFO: &[u8] = b"rubylight chacha20-poly1305 v1";

/// What a client picked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionCiphers {
	pub stream: SessionCipher,
	/// Audio and microphone packets are authenticated, with the same cipher.
	pub audio_aead: bool,
}

impl SessionCiphers {
	/// Reads the values of [`CHOICE_ATTRIBUTE`] and [`AUDIO_AEAD_ATTRIBUTE`]. The client does not
	/// wait for an answer, so anything that is not offered is an error.
	pub(crate) fn negotiate(choice: Option<&str>, audio_aead: Option<&str>) -> Result<Self, &'static str> {
		Ok(Self {
			stream: SessionCipher::from_choice(choice).ok_or("Unsupported session cipher")?,
			audio_aead: match audio_aead {
				None | Some("0") => false,
				Some("1") => true,
				Some(_) => return Err("Unsupported audio encryption"),
			},
		})
	}
}

impl From<SessionCipher> for SessionCiphers {
	fn from(stream: SessionCipher) -> Self {
		Self {
			stream,
			audio_aead: false,
		}
	}
}

/// The cipher of a client's video and control streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionCipher {
	#[default]
	Aes128Gcm,
	ChaCha20Poly1305,
}

impl SessionCipher {
	/// The cipher of a choice; `None` for one that is not offered.
	fn from_choice(choice: Option<&str>) -> Option<Self> {
		match choice.map_or(Some(0), |choice| choice.trim().parse::<u8>().ok())? {
			0 | AES_128_GCM_BIT => Some(Self::Aes128Gcm),
			CHACHA20_POLY1305_BIT => Some(Self::ChaCha20Poly1305),
			_ => None,
		}
	}

	/// The key of the video and control streams: the launch key itself, or for ChaCha20-Poly1305
	/// one derived from it with the key id (big-endian) as salt.
	///
	/// Both take their nonces from the launch key's counters (`KeyNonces`), whatever the cipher
	/// and the key id, so a derived key never sees one twice either.
	pub(in crate::session::stream) fn key(self, keys: &ActiveKeys) -> LessSafeKey {
		let launch_key = keys.key().as_bytes();
		let unbound = match self {
			// Launch keys were validated to be 16 bytes at the HTTP boundary.
			Self::Aes128Gcm => UnboundKey::new(&AES_128_GCM, launch_key).expect("a 16-byte AES-128 key"),
			Self::ChaCha20Poly1305 => Salt::new(HKDF_SHA256, &keys.key_id().get().to_be_bytes())
				.extract(launch_key)
				.expand(&[CHACHA20_KEY_INFO], &CHACHA20_POLY1305)
				.expect("one HKDF block is a valid length")
				.into(),
		};
		LessSafeKey::new(unbound)
	}
}

/// A stream with authenticated packets and a key of its own.
#[derive(Clone, Copy, Debug)]
pub(in crate::session::stream) enum MediaStream {
	Audio,
	Microphone,
}

/// Seals or opens the packets of a [`MediaStream`].
///
/// The caller must never seal two packets with the same counter under one launch key: the counters
/// come from `KeyNonces`.
pub(in crate::session::stream) struct MediaAead {
	key: Box<LessSafeKey>,
	key_id: [u8; 4],
}

impl MediaAead {
	pub fn new(stream: MediaStream, keys: &ActiveKeys) -> Self {
		let label: &[u8] = match stream {
			MediaStream::Audio => b"rl-audio-aead-v1",
			MediaStream::Microphone => b"rl-mic-aead-v1",
		};
		let key_id = keys.key_id().get().to_be_bytes();
		// The launch key itself is the pseudorandom key, filled up with zeros.
		let mut launch_key = [0; 32];
		launch_key[..16].copy_from_slice(keys.key().as_bytes());
		let algorithm = match keys.cipher() {
			SessionCipher::Aes128Gcm => &AES_128_GCM,
			SessionCipher::ChaCha20Poly1305 => &CHACHA20_POLY1305,
		};
		let key: UnboundKey = Prk::new_less_safe(HKDF_SHA256, &launch_key)
			.expand(&[label, &key_id], algorithm)
			.expect("one HKDF block is a valid length")
			.into();
		Self {
			key: Box::new(LessSafeKey::new(key)),
			key_id,
		}
	}

	fn nonce(&self, counter: u64) -> Nonce {
		let mut nonce = [0; 12];
		nonce[..4].copy_from_slice(&self.key_id);
		nonce[4..].copy_from_slice(&counter.to_be_bytes());
		Nonce::assume_unique_for_key(nonce)
	}

	/// Encrypt the first `len` bytes of `buffer` and put the tag behind them. Returns the length with
	/// it; `None` if it does not fit.
	pub fn seal(&self, counter: u64, header: &[u8], buffer: &mut [u8], len: usize) -> Option<usize> {
		let (data, rest) = buffer.split_at_mut_checked(len)?;
		let place = rest.get_mut(..TAG_LEN)?;
		let tag = self
			.key
			.seal_in_place_separate_tag(self.nonce(counter), Aad::from(header), data)
			.ok()?;
		place.copy_from_slice(tag.as_ref());
		Some(len + TAG_LEN)
	}

	/// Decrypt `sealed`, with its tag, into `opened`. `None` if anything was changed; `opened` then
	/// holds nothing of use.
	pub fn open(&self, counter: u64, header: &[u8], sealed: &[u8], opened: &mut Vec<u8>) -> Option<()> {
		let (data, tag) = sealed.split_last_chunk::<TAG_LEN>()?;
		opened.resize(data.len(), 0);
		self.key
			.open_separate_gather(self.nonce(counter), Aad::from(header), data, tag, opened)
			.ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_offered_ciphers_can_be_picked() {
		for choice in [None, Some("0"), Some("1"), Some(" 1 ")] {
			assert_eq!(SessionCipher::from_choice(choice), Some(SessionCipher::Aes128Gcm));
		}
		assert_eq!(
			SessionCipher::from_choice(Some("2")),
			Some(SessionCipher::ChaCha20Poly1305)
		);
		for choice in ["3", "4", "6", "258", "", "-1", "chacha"] {
			assert_eq!(SessionCipher::from_choice(Some(choice)), None, "{choice:?}");
		}
	}

	#[test]
	fn a_choice_is_made_once_for_a_key() {
		let keys = ActiveKeys::for_test([7; 16], 1);
		assert_eq!(keys.cipher(), SessionCipher::Aes128Gcm);
		// Every worker that holds these keys sees it.
		let worker = keys.clone();
		assert!(keys.choose_ciphers(SessionCipher::ChaCha20Poly1305.into()));
		assert_eq!(worker.cipher(), SessionCipher::ChaCha20Poly1305);
		assert!(worker.choose_ciphers(SessionCipher::ChaCha20Poly1305.into()));
		assert!(!worker.choose_ciphers(SessionCipher::Aes128Gcm.into()));
		assert!(!worker.choose_ciphers(SessionCiphers {
			stream: SessionCipher::ChaCha20Poly1305,
			audio_aead: true
		}));
		assert_eq!(keys.cipher(), SessionCipher::ChaCha20Poly1305);
	}

	#[test]
	fn audio_encryption_is_as_asked_or_refused() {
		for (value, expected) in [(None, false), (Some("0"), false), (Some("1"), true)] {
			assert_eq!(SessionCiphers::negotiate(None, value).unwrap().audio_aead, expected);
		}
		for value in ["2", "true", ""] {
			assert!(SessionCiphers::negotiate(None, Some(value)).is_err(), "{value:?}");
		}
	}

	/// Expected bytes from Nightjar 8.1.1's own code (`aead_media.rs`); upstream Moonshine has the
	/// same ones from Python's `hmac` and `cryptography`.
	#[test]
	fn audio_packets_follow_the_choice_and_authenticate_their_header() {
		let launch_key = std::array::from_fn(|index| index as u8 + 7);
		let header = [0x80, 97, 0, 1, 0, 0, 0, 5, 0, 0, 0, 0];
		let microphone_header = hex::decode("01610100d20400007856341200000000").unwrap();
		for (cipher, expected, microphone_expected) in [
			(
				SessionCipher::Aes128Gcm,
				"1dd7dbfce846ee0c94b279a93c7a599e16e61b42",
				"45998294a6d1d35b1dec31ba5ddfab0fd05b682c",
			),
			(
				SessionCipher::ChaCha20Poly1305,
				"282cc7fe4d9ee439cbcd04f15855c94e96bded83",
				"ec68ec48b9b736c25e8fb00311be706118eb198f",
			),
		] {
			let keys = ActiveKeys::for_test(launch_key, 77);
			keys.choose_ciphers(cipher.into());
			let aead = MediaAead::new(MediaStream::Audio, &keys);
			let mut buffer = [0; 4 + TAG_LEN];
			assert_eq!(aead.seal(1, &header, &mut buffer[..19], 4), None, "no room for the tag");
			buffer[..4].copy_from_slice(b"opus");
			assert_eq!(aead.seal(1, &header, &mut buffer, 4), Some(20));
			assert_eq!(hex::encode(buffer), expected, "{cipher:?}");
			let mut opened = vec![0xff; 100];
			assert!(aead.open(1, &header, &buffer, &mut opened).is_some());
			assert_eq!(opened, b"opus");

			let mut other_header = header;
			other_header[7] = 6;
			assert!(aead.open(1, &other_header, &buffer, &mut opened).is_none());
			assert!(aead.open(2, &header, &buffer, &mut opened).is_none());
			assert!(aead.open(1, &header, &buffer[..15], &mut opened).is_none());
			assert!(aead.open(1, &header, &buffer[..19], &mut opened).is_none());
			let microphone = MediaAead::new(MediaStream::Microphone, &keys);
			assert!(microphone.open(1, &header, &buffer, &mut opened).is_none());
			let sealed = hex::decode(microphone_expected).unwrap();
			assert!(microphone.open(1, &microphone_header, &sealed, &mut opened).is_some());
			assert_eq!(opened, b"opus");
			for index in 0..buffer.len() {
				let mut changed = buffer;
				changed[index] ^= 1;
				assert!(aead.open(1, &header, &changed, &mut opened).is_none(), "byte {index}");
			}
		}
	}

	/// Expected bytes from Nightjar 8.1.1's own code and from Node's `crypto`, for the launch key
	/// 07..16 with id 77.
	#[test]
	fn the_chacha20_key_is_derived_from_the_launch_key_and_its_id() {
		let launch_key = std::array::from_fn(|index| index as u8 + 7);
		let sealed = |cipher: SessionCipher, key_id| {
			let mut data = *b"moonlight";
			let tag = cipher
				.key(&ActiveKeys::for_test(launch_key, key_id))
				.seal_in_place_separate_tag(Nonce::assume_unique_for_key([9; 12]), Aad::empty(), &mut data)
				.unwrap();
			(hex::encode(data), hex::encode(tag))
		};
		assert_eq!(
			sealed(SessionCipher::ChaCha20Poly1305, 77),
			(CHACHA20.0.into(), CHACHA20.1.into())
		);
		assert_eq!(sealed(SessionCipher::Aes128Gcm, 77), (AES.0.into(), AES.1.into()));
		// The id is part of the derived key only.
		assert_ne!(
			sealed(SessionCipher::ChaCha20Poly1305, 78),
			sealed(SessionCipher::ChaCha20Poly1305, 77)
		);
		assert_eq!(
			sealed(SessionCipher::Aes128Gcm, 78),
			sealed(SessionCipher::Aes128Gcm, 77)
		);
	}
	const CHACHA20: (&str, &str) = ("b2909ccbc3afc52e83", "09efebb120cf96160ebd90661d212328");
	const AES: (&str, &str) = ("84194bc8601ddd647e", "c0066de9815ae4172329bf603ee59ea7");
}
