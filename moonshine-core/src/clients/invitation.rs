//! Pairing from a link or QR code: a secret that the operator shows and a client
//! proves once, instead of a PIN that the operator types.
//!
//! The client pairs as usual and adds `otpauth`, the SHA-256 of the PIN, its salt
//! and the passphrase (Apollo's one-time PIN, Rubylight's `rubylight://pair` link).
//! Everything but the link travels unencrypted, so both parts are long: with a
//! short PIN, someone in between could keep the proof, put in their own
//! certificate and guess the PIN.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use moonshine_management::dto::ClientDevice;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::{PairingError, random};

pub(crate) const LIFETIME: Duration = Duration::from_secs(3 * 60);
const MAX_WRONG: u8 = 3;
/// What `register_pin` takes at most.
const PIN_DIGITS: usize = 16;

struct Invitation {
	pin: String,
	passphrase: String,
	expires: Instant,
	wrong: u8,
	device: Option<ClientDevice>,
}

/// What a link carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Secret {
	pub pin: String,
	pub passphrase: String,
}

/// The invitation that waits, if any.
#[derive(Default)]
pub(crate) struct Invitations(Mutex<Option<Invitation>>);

impl Invitations {
	/// A new invitation, which replaces the one that waits.
	pub(super) fn create(&self, now: Instant, device: Option<ClientDevice>) -> Result<Secret, PairingError> {
		// A tenth of a byte's values would favor some digits: leave them out.
		let mut pin = String::new();
		while pin.len() < PIN_DIGITS {
			let digits = random::<32>()?.into_iter().filter(|byte| *byte < 250);
			pin.extend(
				digits
					.take(PIN_DIGITS - pin.len())
					.map(|byte| char::from(b'0' + byte % 10)),
			);
		}
		let secret = Secret {
			pin,
			passphrase: hex::encode(random::<16>()?),
		};
		*self.current() = Some(Invitation {
			pin: secret.pin.clone(),
			passphrase: secret.passphrase.clone(),
			expires: now + LIFETIME,
			wrong: 0,
			device,
		});
		Ok(secret)
	}

	pub(super) fn cancel(&self) {
		*self.current() = None;
	}

	/// The PIN and the device selected by the operator, if `proof` shows that the client with `salt` has the link. The
	/// invitation is used up then, and after a few wrong proofs.
	pub(super) fn redeem(&self, salt: &[u8], proof: &str, now: Instant) -> Option<(String, Option<ClientDevice>)> {
		let mut current = self.current();
		let invitation = current.as_mut().filter(|invitation| now < invitation.expires)?;
		let expected = proof_of(&invitation.pin, salt, &invitation.passphrase);
		let proof = proof.to_ascii_uppercase();
		if aws_lc_rs::constant_time::verify_slices_are_equal(expected.as_bytes(), proof.as_bytes()).is_ok() {
			return current.take().map(|invitation| (invitation.pin, invitation.device));
		}
		invitation.wrong += 1;
		if invitation.wrong >= MAX_WRONG {
			tracing::warn!("The pairing link stops working after {MAX_WRONG} wrong attempts");
			*current = None;
		}
		None
	}

	fn current(&self) -> std::sync::MutexGuard<'_, Option<Invitation>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

fn proof_of(pin: &str, salt: &[u8], passphrase: &str) -> String {
	let text = format!("{pin}{}{passphrase}", hex::encode_upper(salt));
	hex::encode_upper(Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	pub(crate) fn proof(secret: &Secret, salt: &[u8]) -> String {
		proof_of(&secret.pin, salt, &secret.passphrase)
	}

	#[test]
	fn the_proof_is_the_one_clients_send() {
		// From Nightjar's test of the same function.
		let expected = hex::encode_upper(Sha256::digest(b"1234000102030405060708090A0B0C0D0E0Fsecret"));
		let salt: Vec<u8> = (0..16).collect();
		assert_eq!(proof_of("1234", &salt, "secret"), expected);
	}

	#[test]
	fn an_invitation_works_once_and_not_for_long() {
		let invitations = Invitations::default();
		let now = Instant::now();
		let salt = [7; 16];
		assert_eq!(invitations.redeem(&salt, "", now), None);
		let first = invitations.create(now, None).unwrap();
		assert!(first.pin.len() == 16 && first.pin.bytes().all(|digit| digit.is_ascii_digit()));
		let second = invitations.create(now, Some(ClientDevice::Tv)).unwrap();
		assert_ne!(first, second);
		assert_eq!(invitations.redeem(&salt, &proof(&first, &salt), now), None, "replaced");
		assert_eq!(
			invitations.redeem(&[8; 16], &proof(&second, &salt), now),
			None,
			"another salt"
		);
		let lower = proof(&second, &salt).to_ascii_lowercase();
		assert_eq!(
			invitations.redeem(&salt, &lower, now),
			Some((second.pin.clone(), Some(ClientDevice::Tv)))
		);
		assert_eq!(invitations.redeem(&salt, &lower, now), None, "used");

		let guessed = invitations.create(now, None).unwrap();
		for _ in 0..MAX_WRONG {
			assert_eq!(invitations.redeem(&salt, "00", now), None);
		}
		assert_eq!(invitations.redeem(&salt, &proof(&guessed, &salt), now), None);
		let late = invitations.create(now, None).unwrap();
		assert_eq!(invitations.redeem(&salt, &proof(&late, &salt), now + LIFETIME), None);
		let stopped = invitations.create(now, None).unwrap();
		invitations.cancel();
		assert_eq!(invitations.redeem(&salt, &proof(&stopped, &salt), now), None);
	}
}
