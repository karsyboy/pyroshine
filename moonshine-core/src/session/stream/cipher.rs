//! The ciphers a client may pick for its stream, an extension that Nightjar defines.
//!
//! The host offers them as a mask, in `/serverinfo` (`SessionCiphers`) and in DESCRIBE
//! (`a=x-rl-cipher`): 1 AES-128-GCM, 2 ChaCha20-Poly1305. A client picks with
//! `x-rl-cipher.choice` in ANNOUNCE: 0, 1 or nothing keeps AES-128-GCM, 2 takes
//! ChaCha20-Poly1305 for video and control. That is faster on devices without AES instructions.
//! Packets keep their layout, nonces and (empty) associated data.
//!
//! The choice belongs to one launch or resume and is made once
//! ([`crate::session::keys::ActiveKeys::choose_cipher`]). A resume's key is in use before its
//! client's ANNOUNCE, with AES-128-GCM, so the streams follow the choice when it comes. Based on
//! Moonshine's (d4d425a1).

use aws_lc_rs::aead::{AES_128_GCM, CHACHA20_POLY1305, LessSafeKey, UnboundKey};
use aws_lc_rs::hkdf::{HKDF_SHA256, Salt};

use crate::session::keys::ActiveKeys;

const AES_128_GCM_BIT: u8 = 1;
const CHACHA20_POLY1305_BIT: u8 = 2;
/// What this host offers.
pub(crate) const OFFERED: u8 = AES_128_GCM_BIT | CHACHA20_POLY1305_BIT;
/// The ANNOUNCE attribute with the client's choice.
pub(crate) const CHOICE_ATTRIBUTE: &str = "x-rl-cipher.choice";

/// The HKDF info of the ChaCha20-Poly1305 key.
const CHACHA20_KEY_INFO: &[u8] = b"rubylight chacha20-poly1305 v1";

/// The cipher of a client's video and control streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionCipher {
	#[default]
	Aes128Gcm,
	ChaCha20Poly1305,
}

impl SessionCipher {
	/// The cipher of a choice; `None` for one that is not offered.
	pub(crate) fn from_choice(choice: Option<&str>) -> Option<Self> {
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

#[cfg(test)]
mod tests {
	use aws_lc_rs::aead::{Aad, Nonce};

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
		assert!(keys.choose_cipher(SessionCipher::ChaCha20Poly1305));
		assert_eq!(worker.cipher(), SessionCipher::ChaCha20Poly1305);
		assert!(worker.choose_cipher(SessionCipher::ChaCha20Poly1305));
		assert!(!worker.choose_cipher(SessionCipher::Aes128Gcm));
		assert_eq!(keys.cipher(), SessionCipher::ChaCha20Poly1305);
	}

	/// Expected bytes from Node's `crypto`, for the launch key 07..16 with id 77.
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
