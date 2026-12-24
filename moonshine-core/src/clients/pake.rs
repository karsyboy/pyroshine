//! Pairing over a SPAKE2 exchange of the PIN, which Nightjar prefers to Moonlight's.
//!
//! Moonlight's pairing encrypts with a key made from the PIN, so whoever records
//! it can try all 10,000 PINs later, and somebody in between can do that while it
//! runs. Here each run lets the other side test one PIN, and the result depends on
//! the certificates that both sides see in TLS: with certificates of its own in
//! between, the right PIN is no use either.
//!
//! 1. The client sends its message (role A) over HTTPS and waits.
//! 2. The operator enters the PIN, as for any request.
//! 3. The host answers with its message (role B) and its proof of the key.
//! 4. The client checks that and sends its own proof. If it is right, the
//!    certificate that it used is paired.
//!
//! A proof is the HMAC-SHA256, under the exchange's key, of a label and the SHA-256
//! of both certificates (Rubylight's `spake2.rs`).

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use aws_lc_rs::hmac;
use moonshine_management::dto::PairingOutcome;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::{ClientManager, PairingError, PairingEvent, PendingClient, random};

/// `PairingPakeVersion` in `/serverinfo`.
pub(crate) const VERSION: u32 = 1;
/// A side byte and a compressed point.
pub(crate) const MESSAGE_LEN: usize = 33;
pub(crate) const PROOF_LEN: usize = 32;

/// How long the client has for its proof once the host answered.
const ANSWERED_FOR: Duration = Duration::from_secs(60);
/// Answers without a right proof within [`MEMORY`], whatever the client. Each one
/// tested a PIN. That it was wrong the host cannot see: the client just stays away.
const MAX_ANSWERS: usize = 5;
const MEMORY: Duration = Duration::from_secs(5 * 60);

const HOST_LABEL: &[u8] = b"rubylight-pair-host-v1";
const CLIENT_LABEL: &[u8] = b"rubylight-pair-client-v1";

/// The SHA-256 of a certificate.
pub(crate) type Fingerprint = [u8; 32];
type Proof = Zeroizing<[u8; PROOF_LEN]>;

/// What a pending client has when it pairs this way.
pub(crate) struct Request {
	/// The ID that it calls itself; its key among the pending clients differs.
	pub(super) unique_id: String,
	pub(super) certificate: Fingerprint,
	message: [u8; MESSAGE_LEN],
	/// Once it was entered, until the host answers.
	pub(super) pin: Option<Zeroizing<String>>,
	/// Once the host answered.
	answered: Option<Answered>,
}

struct Answered {
	exchange: String,
	expected: Proof,
}

impl Request {
	pub(crate) fn new(unique_id: String, certificate: Fingerprint, message: [u8; MESSAGE_LEN]) -> Self {
		Self {
			unique_id,
			certificate,
			message,
			pin: None,
			answered: None,
		}
	}

	/// Its key among the pending clients. Every Moonlight client has the same ID, and
	/// anybody can claim one, so another client's request must not replace this one.
	pub(crate) fn key(&self) -> String {
		format!("{}/{}", self.unique_id, hex::encode(&self.certificate[..8]))
	}

	/// The PIN was entered.
	pub(super) fn approved(&self) -> bool {
		self.pin.is_some() || self.answered.is_some()
	}
}

/// The host's answer to a client.
pub(crate) struct Answer {
	/// Names the exchange in the client's next request.
	pub exchange: String,
	pub message: Vec<u8>,
	pub proof: [u8; PROOF_LEN],
}

/// When the host answered without getting a right proof.
#[derive(Default)]
pub(crate) struct Answers(Mutex<Vec<Instant>>);

impl Answers {
	fn recent(&self, now: Instant) -> std::sync::MutexGuard<'_, Vec<Instant>> {
		let mut answers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		answers.retain(|answer| now.saturating_duration_since(*answer) < MEMORY);
		answers
	}

	fn exhausted(&self, now: Instant) -> bool {
		self.recent(now).len() >= MAX_ANSWERS
	}

	/// Count one more, if it is allowed.
	fn count(&self, now: Instant) -> bool {
		let mut answers = self.recent(now);
		let allowed = answers.len() < MAX_ANSWERS;
		if allowed {
			answers.push(now);
		}
		allowed
	}

	fn forget(&self) {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).clear();
	}
}

fn proof(key: &[u8], label: &[u8], client: &Fingerprint, host: &Fingerprint) -> Proof {
	let mut context = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, key));
	for part in [label, client, host] {
		context.update(part);
	}
	let mut proof = Proof::default();
	proof.copy_from_slice(context.sign().as_ref());
	proof
}

/// Answer `message` of the client with the certificate `client`, for `pin`. Also
/// returns the proof that the client then has to send.
fn answer(
	pin: &str,
	client: &Fingerprint,
	host: &Fingerprint,
	message: &[u8; MESSAGE_LEN],
) -> Result<(Answer, Proof), PairingError> {
	let (exchange, own) = Spake2::<Ed25519Group>::start_b(
		&Password::new(pin.as_bytes()),
		&Identity::new(client),
		&Identity::new(host),
	);
	let key = Zeroizing::new(exchange.finish(message).map_err(|_| PairingError::Malformed)?);
	let answer = Answer {
		exchange: hex::encode(random::<16>()?),
		message: own,
		proof: *proof(&key, HOST_LABEL, client, host),
	};
	Ok((answer, proof(&key, CLIENT_LABEL, client, host)))
}

impl ClientManager {
	/// Whether so many exchanges failed lately that no other one starts now.
	pub(crate) fn pake_exhausted(&self) -> bool {
		self.pake_answers.exhausted(Instant::now())
	}

	/// Answer the client whose request `id` got its PIN. `approval` names that request.
	pub(crate) fn pake_answer(&self, id: &str, approval: &str) -> Result<Answer, PairingError> {
		let host = self
			.host_fingerprint()
			.and_then(|fingerprint| hex::decode(fingerprint).ok()?.try_into().ok())
			.ok_or_else(|| PairingError::Crypto("cannot read the server certificate".into()))?;
		let now = Instant::now();
		let mut inner = self.current()?;
		let client = Self::step(&mut inner, id, Some(approval))?;
		let request = client.pake.as_mut().ok_or(PairingError::NotPending)?;
		let pin = request.pin.take().ok_or(PairingError::NotApproved)?;
		// Counted before the client gets to test the PIN.
		if !self.pake_answers.count(now) {
			return Err(PairingError::Exhausted);
		}
		let (answer, expected) = answer(&pin, &request.certificate, &host, &request.message)?;
		request.answered = Some(Answered {
			exchange: answer.exchange.clone(),
			expected,
		});
		client.deadline = client.deadline.min(now + ANSWERED_FOR);
		Ok(answer)
	}

	/// Check the proof of the client with the certificate `certificate`, and pair it.
	/// The exchange is over either way.
	pub(crate) fn pake_finish(
		&self,
		exchange: &str,
		certificate: &Fingerprint,
		sent: &[u8],
	) -> Result<(), PairingError> {
		let mut inner = self.current()?;
		let answered = |client: &PendingClient| {
			let request = client.pake.as_ref()?;
			let answered = request.answered.as_ref()?;
			(answered.exchange == exchange).then_some(())
		};
		let id = inner
			.values()
			.find(|client| answered(client).is_some())
			.map(|client| client.id.clone())
			.ok_or(PairingError::NotPending)?;
		let client = inner.remove(&id).ok_or(PairingError::NotPending)?;
		let result = self.check_pake(&client, certificate, sent);
		self.finished(client, result)
	}

	fn check_pake(&self, client: &PendingClient, certificate: &Fingerprint, sent: &[u8]) -> Result<(), PairingError> {
		let request = client.pake.as_ref().ok_or(PairingError::NotPending)?;
		let answered = request.answered.as_ref().ok_or(PairingError::NotApproved)?;
		if request.certificate != *certificate {
			return Err(PairingError::WrongProof);
		}
		aws_lc_rs::constant_time::verify_slices_are_equal(answered.expected.as_slice(), sent)
			.map_err(|_| PairingError::WrongProof)?;
		self.trust(client, request.unique_id.clone(), hex::encode(certificate))?;
		// Whoever has the PIN was not guessing.
		self.pake_answers.forget();
		Ok(())
	}

	/// Report how the pairing of `client`, which is no longer pending, ended.
	pub(super) fn finished(&self, client: PendingClient, result: Result<(), PairingError>) -> Result<(), PairingError> {
		self.emit(PairingEvent::Resolved {
			client_id: client.id,
			approval: client.approval,
			outcome: if result.is_ok() {
				PairingOutcome::Paired
			} else {
				PairingOutcome::Failed
			},
		});
		if result.is_ok() {
			self.emit(PairingEvent::TrustChanged);
		}
		result
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	/// The client's side, written from Rubylight's description of it.
	pub(crate) struct Client {
		exchange: Spake2<Ed25519Group>,
		pub(crate) message: Vec<u8>,
		client: Fingerprint,
		host: Fingerprint,
	}

	impl Client {
		pub(crate) fn new(pin: &str, client: Fingerprint, host: Fingerprint) -> Self {
			let password = Password::new(pin.as_bytes());
			let (exchange, message) =
				Spake2::<Ed25519Group>::start_a(&password, &Identity::new(&client), &Identity::new(&host));
			Self {
				exchange,
				message,
				client,
				host,
			}
		}

		/// Its proof, if the host's is right.
		pub(crate) fn finish(self, message: &[u8], host_proof: &[u8]) -> Option<Vec<u8>> {
			let key = self.exchange.finish(message).ok()?;
			let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
			let text = |label: &str| [label.as_bytes(), &self.client, &self.host].concat();
			hmac::verify(&key, &text("rubylight-pair-host-v1"), host_proof).ok()?;
			Some(hmac::sign(&key, &text("rubylight-pair-client-v1")).as_ref().to_vec())
		}
	}

	const CLIENT: Fingerprint = [1; 32];
	const HOST: Fingerprint = [2; 32];
	const OTHER: Fingerprint = [3; 32];

	/// Whether each side takes the other's proof.
	fn run(client: Client, pin: &str, seen: Fingerprint) -> (bool, bool) {
		let message = client.message.as_slice().try_into().unwrap();
		let (answer, expected) = answer(pin, &seen, &HOST, message).unwrap();
		match client.finish(&answer.message, &answer.proof) {
			Some(proof) => (true, proof == expected.as_slice()),
			None => (false, false),
		}
	}

	#[test]
	fn both_sides_need_the_pin_and_each_others_certificate() {
		assert_eq!(run(Client::new("1234", CLIENT, HOST), "1234", CLIENT), (true, true));
		assert!(!run(Client::new("0000", CLIENT, HOST), "1234", CLIENT).0);
		// Somebody in between shows certificates of its own.
		assert!(!run(Client::new("1234", CLIENT, OTHER), "1234", CLIENT).0);
		assert!(!run(Client::new("1234", CLIENT, HOST), "1234", OTHER).0);
	}

	#[test]
	fn the_hosts_proof_is_not_the_clients() {
		let client = Client::new("1234", CLIENT, HOST);
		let message = client.message.as_slice().try_into().unwrap();
		let (first, expected) = answer("1234", &CLIENT, &HOST, message).unwrap();
		assert_ne!(first.proof, *expected);
		let (second, _) = answer("1234", &CLIENT, &HOST, message).unwrap();
		assert_ne!(first.message, second.message, "every answer is a new one");
		assert_ne!(first.exchange, second.exchange);
	}

	#[test]
	fn messages_that_are_none_are_refused() {
		let reflected =
			Spake2::<Ed25519Group>::start_b(&Password::new(b"1234"), &Identity::new(&CLIENT), &Identity::new(&HOST));
		let from_role_b: [u8; MESSAGE_LEN] = reflected.1.try_into().unwrap();
		for message in [[0; MESSAGE_LEN], [0xff; MESSAGE_LEN], from_role_b] {
			let answered = answer("1234", &CLIENT, &HOST, &message);
			assert!(matches!(answered, Err(PairingError::Malformed)), "{message:?}");
		}
	}

	#[test]
	fn only_so_many_pins_can_be_tested() {
		let answers = Answers::default();
		let start = Instant::now();
		for second in 0..MAX_ANSWERS as u64 {
			assert!(answers.count(start + Duration::from_secs(second)));
		}
		let later = start + Duration::from_secs(60);
		assert!(answers.exhausted(later) && !answers.count(later));
		// One at a time, as the old ones are forgotten.
		let next = start + MEMORY;
		assert!(answers.count(next) && !answers.count(next));
		answers.forget();
		assert!(!answers.exhausted(next));
	}
}
