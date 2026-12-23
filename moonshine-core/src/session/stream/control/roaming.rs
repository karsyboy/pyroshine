//! Client roaming (`a=x-rl-roaming:1`): a client whose address changed proves the new one, and
//! its stream goes on there without a new connection.
//!
//! The datagrams share the control port with ENet and start with a magic that no ENet peer has.
//! The client sends a PROBE from its new address. The host answers with a CHALLENGE that only the
//! holder of the launch key can read, and the client returns it in a CONFIRM from the same
//! address. Only then does the stream move, and the host answers MIGRATED. A PROBE alone proves
//! nothing about its source: it may be a copy sent from elsewhere.
//!
//! Nothing that fails a check is answered, so the port is no reflector: an answer is as long as
//! the authenticated datagram it answers, and media goes to a proven address only.
//!
//! Ported from Moonshine's nightjar branch.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use aes::cipher::BlockCipherEncrypt;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes128Gcm, Key, Nonce, Tag};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};

use crate::session::keys::KeyMaterial;

/// Read as an ENet header, a peer id that no host has.
const MAGIC: [u8; 4] = [0x0f, 0xfe, 0x52, 0x4d];
/// The wire format, also in DESCRIBE.
pub(crate) const VERSION: u8 = 1;
const DATAGRAM_BYTES: usize = 52;
/// The bytes before the tag: authenticated, not encrypted.
const HEADER_BYTES: usize = 20;

const PROBE: u8 = 1;
const CHALLENGE: u8 = 2;
const CONFIRM: u8 = 3;
const MIGRATED: u8 = 4;

const CLIENT_TO_HOST: u8 = 1;
const HOST_TO_CLIENT: u8 = 2;

/// How long a new address may take to confirm.
const CANDIDATE_LIFETIME: Duration = Duration::from_secs(3);
const PROBES_PER_SECOND: u32 = 10;
/// The least time between two moves.
const MOVE_INTERVAL: Duration = Duration::from_secs(1);

pub(super) fn is_roaming(datagram: &[u8]) -> bool {
	datagram.len() == DATAGRAM_BYTES && datagram.starts_with(&MAGIC)
}

/// What one launch key gives both sides.
struct Keys {
	cipher: Aes128Gcm,
	/// Sent in the clear to name the session.
	session_tag: [u8; 8],
}

impl Keys {
	fn derive(launch_key: [u8; 16]) -> Self {
		let aes = aes::Aes128::new(&launch_key.into());
		let block = |label: &[u8; 13]| -> [u8; 16] {
			let mut block = [0u8; 16];
			block[..label.len()].copy_from_slice(label);
			let mut block = block.into();
			aes.encrypt_block(&mut block);
			block.into()
		};
		let [session_tag @ .., _, _, _, _, _, _, _, _] = block(b"RLROAM-TAG-v1");
		Self {
			cipher: Aes128Gcm::new(&Key::<Aes128Gcm>::from(block(b"RLROAM-KEY-v1"))),
			session_tag,
		}
	}

	/// Unique under one key: `seq` never repeats for a sender.
	fn nonce(kind: u8, direction: u8, seq: u32) -> Nonce<aes_gcm::aead::consts::U12> {
		let mut nonce = [0u8; 12];
		nonce[0] = kind;
		nonce[1] = direction;
		nonce[4..8].copy_from_slice(&seq.to_le_bytes());
		nonce.into()
	}

	fn seal(&self, kind: u8, direction: u8, seq: u32, mut payload: [u8; 16]) -> Option<Vec<u8>> {
		let mut datagram = Vec::with_capacity(DATAGRAM_BYTES);
		datagram.extend(MAGIC);
		datagram.extend([VERSION, kind, 0, 0]);
		datagram.extend(self.session_tag);
		datagram.extend(seq.to_le_bytes());
		let nonce = Self::nonce(kind, direction, seq);
		let tag = self
			.cipher
			.encrypt_inout_detached(&nonce, &datagram, payload.as_mut_slice().into())
			.ok()?;
		datagram.extend_from_slice(&tag);
		datagram.extend(payload);
		Some(datagram)
	}

	/// The kind, sequence number and payload of a datagram that `direction`'s
	/// sender sealed for this session.
	fn open(&self, datagram: &[u8], direction: u8) -> Option<(u8, u32, [u8; 16])> {
		if !is_roaming(datagram) {
			return None;
		}
		let (header, rest) = datagram.split_first_chunk::<HEADER_BYTES>()?;
		let (tag, ciphertext) = rest.split_first_chunk::<16>()?;
		let kind = header[5];
		let seq = u32::from_le_bytes(*header.last_chunk()?);
		if header[4] != VERSION
			|| !(PROBE..=MIGRATED).contains(&kind)
			|| header[6..8] != [0, 0]
			|| header[8..16] != self.session_tag
			|| seq == 0
		{
			return None;
		}
		let mut payload: [u8; 16] = ciphertext.try_into().ok()?;
		let tag: Tag<aes_gcm::aead::consts::U16> = (*tag).into();
		self.cipher
			.decrypt_inout_detached(
				&Self::nonce(kind, direction, seq),
				header,
				payload.as_mut_slice().into(),
				&tag,
			)
			.ok()?;
		Some((kind, seq, payload))
	}
}

fn words(payload: [u8; 16]) -> (u64, u64) {
	let both = u128::from_le_bytes(payload);
	(both as u64, (both >> 64) as u64)
}

fn payload(first: u64, second: u64) -> [u8; 16] {
	(u128::from(second) << 64 | u128::from(first)).to_le_bytes()
}

/// An address that sent a PROBE and has not confirmed yet.
struct Candidate {
	address: SocketAddr,
	nonce: u64,
	challenge: u64,
	until: Instant,
}

/// What to do for a roaming datagram.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
	/// Send this back to its source.
	Reply(Vec<u8>),
	/// Move the stream to the source, then send this there.
	Move(Vec<u8>),
	/// The stream may not go there. Said once per address, never to the client.
	Refused,
}

/// The state under one published launch key. Its sequence numbers belong to the
/// key itself ([`crate::session::keys::KeyNonces`]), so that none is used twice.
struct Session {
	generation: u64,
	keys: Keys,
	candidate: Option<Candidate>,
	/// The last move's address and challenge, whose CONFIRM may come again.
	moved: Option<(SocketAddr, u64)>,
	refused: Option<SocketAddr>,
}

impl Session {
	fn sealed(&self, material: &KeyMaterial, kind: u8, payload: [u8; 16]) -> Option<Vec<u8>> {
		let seq = material.nonces().roaming_host.reserve(1).ok()?;
		self.keys.seal(kind, HOST_TO_CLIENT, u32::try_from(seq).ok()?, payload)
	}
}

/// The host's side.
#[derive(Default)]
pub(super) struct Roaming {
	session: Option<Session>,
	last_move: Option<Instant>,
	/// The start of the current second of PROBEs, and how many came in it.
	probes: Option<(Instant, u32)>,
}

impl Roaming {
	/// Follow a datagram from `source`. The session's client is at `current` and `material` is
	/// its launch key; `may_move` says whether its stream may go to an address. `None` for a datagram
	/// that gets no answer.
	pub(super) fn handle(
		&mut self,
		material: &KeyMaterial,
		datagram: &[u8],
		source: SocketAddr,
		current: SocketAddr,
		may_move: impl FnOnce(SocketAddr) -> bool,
		now: Instant,
	) -> Option<Action> {
		if self
			.session
			.as_ref()
			.is_none_or(|session| session.generation != material.generation())
		{
			self.session = Some(Session {
				generation: material.generation(),
				keys: Keys::derive(*material.key().as_bytes()),
				candidate: None,
				moved: None,
				refused: None,
			});
		}
		let session = self.session.as_mut()?;
		let (kind, seq, content) = session.keys.open(datagram, CLIENT_TO_HOST)?;
		let client_seq = &material.nonces().roaming_client;
		if u64::from(seq) < client_seq.high_water() {
			return None;
		}
		let (first, second) = words(content);
		match kind {
			// The client's nonce and its flags, none of which matters here.
			PROBE if second >> 32 == 0 => {
				client_seq.accept(seq.into()).ok()?;
				let (since, count) = self
					.probes
					.filter(|(since, _)| now.saturating_duration_since(*since) < Duration::from_secs(1))
					.unwrap_or((now, 0));
				self.probes = Some((since, count + 1));
				if count >= PROBES_PER_SECOND {
					return None;
				}
				let pending = session.candidate.as_ref().filter(|candidate| {
					candidate.address == source && candidate.nonce == first && now < candidate.until
				});
				let challenge = if let Some(candidate) = pending {
					// The client may be confirming it already.
					candidate.challenge
				} else {
					let challenge = random()?;
					// From where it is, there is nothing to move.
					if source != current {
						if !may_move(source) {
							let known = session.refused.replace(source) == Some(source);
							return (!known).then_some(Action::Refused);
						}
						session.candidate = Some(Candidate {
							address: source,
							nonce: first,
							challenge,
							until: now + CANDIDATE_LIFETIME,
						});
					}
					challenge
				};
				session
					.sealed(material, CHALLENGE, payload(first, challenge))
					.map(Action::Reply)
			},
			// Its number counts only from the address it is for: a copy sent from elsewhere
			// must not make the client's own one look like a replay.
			CONFIRM if second == 0 => {
				if session.moved == Some((source, first)) && source == current {
					client_seq.accept(seq.into()).ok()?;
					return session.sealed(material, MIGRATED, payload(first, 0)).map(Action::Reply);
				}
				session.candidate.take_if(|candidate| {
					candidate.address == source
						&& candidate.challenge == first
						&& now < candidate.until
						&& self
							.last_move
							.is_none_or(|at| now.saturating_duration_since(at) >= MOVE_INTERVAL)
				})?;
				client_seq.accept(seq.into()).ok()?;
				session.moved = Some((source, first));
				self.last_move = Some(now);
				session.sealed(material, MIGRATED, payload(first, 0)).map(Action::Move)
			},
			_ => None,
		}
	}
}

fn random() -> Option<u64> {
	let mut bytes = [0u8; 8];
	SystemRandom::new().fill(&mut bytes).ok()?;
	Some(u64::from_le_bytes(bytes))
}

/// The client's side, for tests.
#[cfg(test)]
pub(super) struct RoamingClient {
	keys: Keys,
	seq: u32,
}

#[cfg(test)]
impl RoamingClient {
	pub(super) fn new(launch_key: [u8; 16]) -> Self {
		Self {
			keys: Keys::derive(launch_key),
			seq: 0,
		}
	}

	fn sealed(&mut self, kind: u8, first: u64, second: u64) -> Vec<u8> {
		self.seq += 1;
		self.keys
			.seal(kind, CLIENT_TO_HOST, self.seq, payload(first, second))
			.unwrap()
	}

	pub(super) fn probe(&mut self, nonce: u64) -> Vec<u8> {
		self.sealed(PROBE, nonce, 1)
	}

	pub(super) fn confirm(&mut self, challenge: u64) -> Vec<u8> {
		self.sealed(CONFIRM, challenge, 0)
	}

	/// The challenge that answers a PROBE of `nonce`.
	pub(super) fn challenge(&self, answer: &[u8], nonce: u64) -> u64 {
		let (kind, _, content) = self.keys.open(answer, HOST_TO_CLIENT).unwrap();
		assert_eq!((kind, words(content).0), (CHALLENGE, nonce));
		words(content).1
	}

	pub(super) fn is_migrated(&self, answer: &[u8], challenge: u64) -> bool {
		self.keys
			.open(answer, HOST_TO_CLIENT)
			.is_some_and(|(kind, _, content)| kind == MIGRATED && words(content) == (challenge, 0))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::keys::ActiveKeys;

	const LAUNCH_KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
	const NONCE: u64 = 0x0123_4567_89ab_cdef;

	/// The known answers of the specification (`client-roaming.md` in Nightjar's documentation).
	#[test]
	fn the_known_answers_match() {
		const CHALLENGED: u64 = 0xfedc_ba98_7654_3210;
		let keys = Keys::derive(LAUNCH_KEY);
		for (kind, direction, seq, content, expected) in [
			(
				PROBE,
				CLIENT_TO_HOST,
				1,
				payload(NONCE, 1),
				"0ffe524d0101000052d89ae18eeb023201000000275f7b4c17bd8fa9b0467587697c1a022c64e82c54fdbd5b9645a4373c755ab8",
			),
			(
				CHALLENGE,
				HOST_TO_CLIENT,
				1,
				payload(NONCE, CHALLENGED),
				"0ffe524d0102000052d89ae18eeb0232010000002954b77944af32c4e11d538346b6a81ec5035975a9ad5739a4f02740e81f59e9",
			),
			(
				CONFIRM,
				CLIENT_TO_HOST,
				2,
				payload(CHALLENGED, 0),
				"0ffe524d0103000052d89ae18eeb02320200000049a23e8d3d0ab0db81e9b7c106334d238d38b827e46b1abf7a143a1063a29d9c",
			),
			(
				MIGRATED,
				HOST_TO_CLIENT,
				2,
				payload(CHALLENGED, 0),
				"0ffe524d0104000052d89ae18eeb0232020000007e1ab6560eb57e87dd9d21d46c85fb7430202c7441ef5e9e4cbe141ac2ee8d80",
			),
		] {
			let datagram = keys.seal(kind, direction, seq, content).unwrap();
			assert_eq!(hex::encode(&datagram), expected);
			assert_eq!(keys.open(&datagram, direction), Some((kind, seq, content)));
			// Its own direction only: the host's answers are no requests.
			assert_eq!(keys.open(&datagram, 3 - direction), None);
		}
	}

	fn at(address: &str) -> SocketAddr {
		address.parse().unwrap()
	}

	struct Exchange {
		keys: ActiveKeys,
		roaming: Roaming,
		client: RoamingClient,
		now: Instant,
	}

	impl Exchange {
		fn new() -> Self {
			Self {
				keys: ActiveKeys::for_test(LAUNCH_KEY, 1),
				roaming: Roaming::default(),
				client: RoamingClient::new(LAUNCH_KEY),
				now: Instant::now(),
			}
		}

		fn send(&mut self, datagram: &[u8], source: SocketAddr, current: SocketAddr) -> Option<Action> {
			self.roaming
				.handle(self.keys.material(), datagram, source, current, |_| true, self.now)
		}

		fn probe(&mut self, source: SocketAddr, current: SocketAddr) -> Option<u64> {
			let probe = self.client.probe(NONCE);
			match self.send(&probe, source, current)? {
				Action::Reply(answer) => Some(self.client.challenge(&answer, NONCE)),
				other => panic!("a probe was answered with {other:?}"),
			}
		}

		fn confirm(&mut self, challenge: u64, source: SocketAddr, current: SocketAddr) -> Option<Action> {
			let confirm = self.client.confirm(challenge);
			self.send(&confirm, source, current)
		}
	}

	#[test]
	fn only_an_answered_challenge_moves_the_stream() {
		let (old, new, other) = (at("10.0.0.2:5000"), at("192.168.1.9:6000"), at("192.168.1.9:6001"));
		let mut exchange = Exchange::new();
		let challenge = exchange.probe(new, old).unwrap();
		// Probes on their way do not replace what the client confirms.
		assert_eq!(exchange.probe(new, old), Some(challenge));
		assert_eq!(exchange.confirm(challenge ^ 1, new, old), None);
		// A copy that arrives first from elsewhere moves nothing, nor does it
		// take the client's own one away.
		let confirm = exchange.client.confirm(challenge);
		assert_eq!(exchange.send(&confirm, other, old), None);
		let Some(Action::Move(answer)) = exchange.send(&confirm, new, old) else {
			panic!("not moved");
		};
		assert!(exchange.client.is_migrated(&answer, challenge));
		// The answer was lost: say it again, without another move.
		assert!(matches!(exchange.confirm(challenge, new, new), Some(Action::Reply(_))));
		// Probing from where the stream is moves nothing.
		let idle = exchange.probe(new, new).unwrap();
		assert_eq!(exchange.confirm(idle, new, new), None);
	}

	#[test]
	fn replayed_and_foreign_datagrams_get_no_answer() {
		let (old, new) = (at("10.0.0.2:5000"), at("192.168.1.9:6000"));
		let mut exchange = Exchange::new();
		let probe = exchange.client.probe(NONCE);
		let mut forged = probe.clone();
		forged[40] ^= 1;
		assert_eq!(exchange.send(&forged, new, old), None);
		let foreign = RoamingClient::new([9; 16]).probe(NONCE);
		assert_eq!(exchange.send(&foreign, new, old), None);
		assert!(exchange.send(&probe, new, old).is_some());
		// A copy, from anywhere.
		assert_eq!(exchange.send(&probe, new, old), None);
		assert_eq!(exchange.send(&probe, at("203.0.113.5:1"), old), None);
	}

	/// AES-GCM must not see a number twice under one key, also when a later
	/// connection has the same key.
	#[test]
	fn a_key_that_comes_back_goes_on_with_its_numbers() {
		let (old, new) = (at("10.0.0.2:5000"), at("192.168.1.9:6000"));
		let mut exchange = Exchange::new();
		let first = exchange.client.probe(NONCE);
		let seq = |answer: Option<Action>| match answer {
			Some(Action::Reply(answer)) => u32::from_le_bytes(answer[16..20].try_into().unwrap()),
			other => panic!("{other:?}"),
		};
		assert_eq!(seq(exchange.send(&first, new, old)), 1);
		exchange.roaming = Roaming::default();
		assert_eq!(exchange.send(&first, new, old), None, "an old request");
		let second = exchange.client.probe(NONCE);
		assert_eq!(seq(exchange.send(&second, new, old)), 2);
	}

	#[test]
	fn an_address_that_the_stream_may_not_go_to_is_not_challenged() {
		let mut exchange = Exchange::new();
		for expected in [Some(Action::Refused), None] {
			let probe = exchange.client.probe(NONCE);
			let refused = exchange.roaming.handle(
				exchange.keys.material(),
				&probe,
				at("203.0.113.5:1"),
				at("192.168.1.9:6000"),
				|_| false,
				exchange.now,
			);
			assert_eq!(refused, expected);
		}
		assert!(exchange.roaming.session.unwrap().candidate.is_none());
	}

	#[test]
	fn probes_moves_and_challenges_are_bounded_in_time() {
		let (old, new, next) = (at("10.0.0.2:5000"), at("192.168.1.9:6000"), at("192.168.1.9:7000"));
		let mut exchange = Exchange::new();
		let challenge = exchange.probe(new, old).unwrap();
		exchange.now += CANDIDATE_LIFETIME;
		assert_eq!(exchange.confirm(challenge, new, old), None, "too late");

		let challenge = exchange.probe(new, old).unwrap();
		assert!(matches!(exchange.confirm(challenge, new, old), Some(Action::Move(_))));
		let challenge = exchange.probe(next, new).unwrap();
		assert_eq!(exchange.confirm(challenge, next, new), None, "too soon");
		exchange.now += MOVE_INTERVAL;
		assert!(matches!(exchange.confirm(challenge, next, new), Some(Action::Move(_))));

		exchange.now += Duration::from_secs(1);
		let answered = (0..15).filter(|_| exchange.probe(old, next).is_some()).count();
		assert_eq!(answered, PROBES_PER_SECOND as usize);
	}

	/// Whatever arrives, only this session's client gets an answer.
	#[test]
	fn mutated_datagrams_never_move_the_stream() {
		let (old, new) = (at("10.0.0.2:5000"), at("192.168.1.9:6000"));
		let mut fuzz = crate::test_fuzz::Mutator::new("roaming");
		let mut exchange = Exchange::new();
		let corpus = [exchange.client.probe(NONCE), exchange.client.confirm(5)];
		for _ in 0..crate::test_fuzz::iterations(20_000) {
			let datagram = fuzz.mutate(&corpus);
			if !corpus.contains(&datagram) {
				assert_eq!(exchange.send(&datagram, new, old), None, "{datagram:02x?}");
			}
		}
	}
}
