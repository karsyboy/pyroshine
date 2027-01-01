use super::cipher::ControlCipher;
use super::cipher::control_nonce;
use super::cipher::decrypt_control;
use super::cipher::encode_client_control;
use super::cipher::encode_control;
use super::cipher::plaintext_control;
use super::protocol::CONTROL_HEADER_LENGTH;
use super::protocol::ControlMessage;
use super::protocol::ControlMessageType;
use super::protocol::ControlParseError;
use super::*;
use crate::crypto::decrypt;
use crate::session::capture::frame::HdrModeState;
use crate::session::capture::input::CaptureInputEvent;
use crate::session::keys::ActiveKeys;
use crate::session::manager::SessionShutdownReason;
use crate::session::status::ClientPresence;
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::control::input::InputHandler;
use crate::session::stream::video::VideoStreamHandle;
use async_shutdown::ShutdownManager;
use tokio::sync::watch;

const KEY: [u8; 16] = [3; 16];

/// The control port belongs to the session alone, and to the next one as soon as it stopped.
#[tokio::test]
async fn sessions_in_turn_have_the_control_port_to_themselves() {
	use crate::session::stream::test_support::{
		construct_on_fixed_port, fixed_udp_port, udp_port_can_be_taken, udp_port_open_here,
	};
	let port = fixed_udp_port();
	for cycle in 0..100 {
		let control = construct_on_fixed_port(port, async || {
			ControlStream::new(
				ControlStreamConfig {
					port,
					..Default::default()
				},
				"127.0.0.1".into(),
				calloop::channel::channel().0,
				ClientControls::default(),
				None,
				Vec::new(),
				ShutdownManager::new(),
			)
		})
		.await
		.unwrap_or_else(|e| panic!("cycle {cycle}: {e}"));
		assert!(!udp_port_can_be_taken(port), "cycle {cycle}");
		drop(control);
		assert!(!udp_port_open_here(port), "cycle {cycle}");
	}
}

/// Deterministic xorshift generator for bounded fuzz corpora.
struct Rng(u64);

impl Rng {
	fn next(&mut self) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0
	}

	fn bytes(&mut self, len: usize) -> Vec<u8> {
		(0..len).map(|_| self.next() as u8).collect()
	}
}

const KNOWN_TYPES: [u16; 24] = [
	0x0001, 0x0109, 0x010b, 0x010e, 0x0200, 0x0201, 0x0204, 0x0206, 0x0302, 0x0301, 0x0307, 0x5500, 0x5501, 0x5502,
	0x5503, 0x5509, 0x5530, 0x5510, 0x5536, 0x5537, 0x553d, 0x5540, 0x554b, 0x553e,
];

/// A client may wait for the answer to a message that DESCRIBE lists, so
/// nothing is listed that the control stream does not know.
#[test]
fn every_advertised_control_message_is_handled() {
	let everything = crate::extensions::SessionOffers {
		game_mode: true,
		cursor_in_video: false,
		qt_cursor: true,
		pause: true,
		launch_curtain: true,
		client_keyboard: true,
		clipboard: true,
		adaptive_bitrate: true,
	};
	let advertised = crate::extensions::control_messages(everything);
	assert!(!advertised.is_empty());
	for id in advertised {
		assert!(ControlMessageType::try_from(id).is_ok(), "{id:#06x}");
	}
}

fn input_data(event: &[u8]) -> Vec<u8> {
	let mut body = (event.len() as u32).to_be_bytes().to_vec();
	body.extend(event);
	plaintext_control(0x0206, &body)
}

/// Valid messages of every type with a fixed body layout.
fn fixtures() -> Vec<Vec<u8>> {
	let key_down = [0x03, 0, 0, 0, 0, 0x41, 0, 0, 0, 0];
	vec![
		plaintext_control(0x0200, &[]),
		plaintext_control(0x0302, &[]),
		plaintext_control(0x0307, &[]),
		plaintext_control(0x0301, &[0; 24]),
		plaintext_control(0x5502, &[0; 24]),
		plaintext_control(0x5538, &[1, 1, 0, 0]),
		plaintext_control(0x5532, &[1, 0, 0x80, 7, 0x38, 4, 0, 0, 0x60, 0xea, 0, 0]),
		plaintext_control(0x5547, &[&[1, 0, 1, 0][..], &[0; 18]].concat()),
		plaintext_control(0x0350, &[9, 0, 0, 0, 0, 0, 0, 0]),
		phase_lock_report(16_666_667, 1_500_000),
		plaintext_control(0x5510, &[1; 8]),
		plaintext_control(0x5536, &[1, 1, 0, 0]),
		plaintext_control(0x5537, &[1; 16]),
		plaintext_control(0x553d, &[1, 1, 0xe8, 0x03]),
		plaintext_control(0x5540, &[2, 1, 96, 0, 3]),
		plaintext_control(0x3000, &[1]),
		plaintext_control(0x5508, &[1, 1, 7, 0, 0, 0, 2, 0, 0, 0, b'h', b'i']),
		plaintext_control(0x554b, &[1, 1, 0, 0, 7, 0, 0, 0, 2]),
		plaintext_control(0x553e, b"\x01\x03\x02\x00\x00\x00\x00\x00de"),
		display_luminance(80_000),
		input_data(&key_down),
		encode_client_control(&KEY, 9, &input_data(&key_down)),
	]
}

/// Nightjar's report of a display of this peak, in 0.01 cd/m².
fn display_luminance(peak: u32) -> Vec<u8> {
	let mut body = vec![1, 1, 0, 0];
	body.extend([peak, 0, 500].into_iter().flat_map(u32::to_le_bytes));
	plaintext_control(0x5531, &body)
}

/// Nightjar's phase lock report: version 1, 30 frames, the period and lead,
/// no spread.
fn phase_lock_report(period_ns: u32, lead_ns: i32) -> Vec<u8> {
	let mut body = vec![1, 0, 30, 0];
	body.extend(period_ns.to_le_bytes());
	body.extend(lead_ns.to_le_bytes());
	body.extend(0u32.to_le_bytes());
	plaintext_control(0x5530, &body)
}

#[test]
fn phase_lock_reports_parse_and_unreadable_ones_are_kept_apart() {
	use crate::session::capture::phase_lock::{PhaseLockMessage, Report};
	assert!(matches!(
		ControlMessage::from_bytes(&phase_lock_report(16_666_667, -700_000)),
		Ok(ControlMessage::PhaseLockReport(Some(PhaseLockMessage::Report(
			Report {
				frames: 30,
				period_ns: 16_666_667,
				lead_ns: -700_000,
				spread_ns: 0,
			}
		))))
	));
	assert!(matches!(
		ControlMessage::from_bytes(&plaintext_control(
			0x5530,
			&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
		)),
		Ok(ControlMessage::PhaseLockReport(Some(PhaseLockMessage::Release)))
	));
	// A version this host does not read is not a parse error.
	let mut newer = phase_lock_report(16_666_667, 0);
	newer[CONTROL_HEADER_LENGTH] = 2;
	assert!(matches!(
		ControlMessage::from_bytes(&newer),
		Ok(ControlMessage::PhaseLockReport(None))
	));
}

/// Astra's reproduction (`06 02 00 00`) previously panicked while slicing.
#[test]
fn short_input_data_is_a_structured_error() {
	assert_eq!(
		ControlMessage::from_bytes(&[0x06, 0x02, 0, 0]).unwrap_err(),
		ControlParseError::Truncated { needed: 8, actual: 4 }
	);
}

#[test]
fn every_truncation_is_bounded() {
	for fixture in fixtures() {
		assert!(ControlMessage::from_bytes(&fixture).is_ok(), "fixture {fixture:02x?}");
		for len in 0..fixture.len() {
			// Raw prefix: the declared length no longer matches.
			assert!(ControlMessage::from_bytes(&fixture[..len]).is_err(), "prefix {len}");
			// Consistent header: exercise each type's own minimum layout.
			if len >= CONTROL_HEADER_LENGTH {
				let mut consistent = fixture[..len].to_vec();
				consistent[2..4].copy_from_slice(&((len - CONTROL_HEADER_LENGTH) as u16).to_le_bytes());
				let _ = ControlMessage::from_bytes(&consistent);
			}
		}
	}
	// Types whose layout requires a minimum body report truncation.
	for (message_type, minimum) in [(0x0001, 24), (0x0206, 4), (0x5502, 21), (0x5530, 16)] {
		for len in 0..minimum {
			assert!(matches!(
				ControlMessage::from_bytes(&plaintext_control(message_type, &vec![0; len])),
				Err(ControlParseError::Truncated { .. })
			));
		}
	}
	// Malformed invalidation ranges fall back to a full invalidation.
	assert!(matches!(
		ControlMessage::from_bytes(&plaintext_control(0x0301, &[1; 4])),
		Ok(ControlMessage::InvalidateReferenceFrames {
			first: 0,
			last: u32::MAX
		})
	));
}

#[test]
fn mismatched_lengths_are_rejected() {
	let mut message = plaintext_control(0x0200, &[0; 4]);
	message[2] = 5;
	assert_eq!(
		ControlMessage::from_bytes(&message).unwrap_err(),
		ControlParseError::LengthMismatch { declared: 5, actual: 4 }
	);
	message[2] = 3;
	assert!(ControlMessage::from_bytes(&message).is_err());
	// The inner input length must cover the event exactly.
	let mut input = input_data(&[0x03, 0, 0, 0, 0, 0x41, 0, 0, 0, 0]);
	input[7] += 1;
	assert!(matches!(
		ControlMessage::from_bytes(&input),
		Err(ControlParseError::LengthMismatch { .. })
	));
}

#[test]
fn unknown_types_are_ignorable() {
	assert!(matches!(
		ControlMessage::from_bytes(&plaintext_control(0x7777, &[1, 2, 3])),
		Ok(ControlMessage::Unknown(0x7777))
	));
	assert!(matches!(
		ControlMessage::from_decrypted(&plaintext_control(0x5504, &[])),
		Ok(ControlMessage::Unknown(0x5504))
	));
}

#[test]
fn nested_encrypted_envelope_is_rejected() {
	let inner = encode_client_control(&KEY, 1, &plaintext_control(0x0302, &[]));
	let outer = encode_client_control(&KEY, 2, &inner);
	let Ok(ControlMessage::Encrypted {
		sequence_number,
		tag,
		ciphertext,
	}) = ControlMessage::from_bytes(&outer)
	else {
		panic!("expected an envelope");
	};
	let decrypted = decrypt_control(&KEY, sequence_number, &tag, ciphertext).unwrap();
	assert_eq!(
		ControlMessage::from_decrypted(&decrypted).unwrap_err(),
		ControlParseError::NestedEncryption
	);
	// Host- and client-originated nonces differ, and so do keys.
	assert!(decrypt_control(&[4; 16], sequence_number, &tag, ciphertext).is_err());
	assert!(decrypt_control(&KEY[..15], sequence_number, &tag, ciphertext).is_err());
	let host = encode_control(&KEY, 2, &inner).unwrap();
	let Ok(ControlMessage::Encrypted { tag, ciphertext, .. }) = ControlMessage::from_bytes(&host) else {
		panic!("expected an envelope");
	};
	assert!(decrypt_control(&KEY, 2, &tag, ciphertext).is_err());
}

/// The loop makes its cipher before ANNOUNCE names the client's: it must follow.
#[test]
fn control_cipher_follows_the_clients_choice() {
	use crate::session::stream::cipher::SessionCipher;

	let keys = ActiveKeys::for_test(KEY, 77);
	let mut cipher = ControlCipher::from_keys(&keys);
	let payload = plaintext_control(0x0302, &[1, 2, 3, 4]);
	let stock = cipher.encrypt_host(42, &payload).unwrap().to_vec();
	assert!(keys.choose_ciphers(SessionCipher::ChaCha20Poly1305.into()));
	cipher.sync(&keys);
	let chosen = cipher.encrypt_host(42, &payload).unwrap().to_vec();
	assert_eq!((stock.len(), &stock[..8]), (chosen.len(), &chosen[..8]));
	assert_ne!(stock[8..], chosen[8..]);
	// A message under the other cipher is refused.
	let client = encode_client_control(&KEY, 7, &payload);
	let Ok(ControlMessage::Encrypted {
		sequence_number,
		tag,
		ciphertext,
	}) = ControlMessage::from_bytes(&client)
	else {
		panic!("expected encrypted client packet");
	};
	assert!(cipher.decrypt_client(sequence_number, &tag, ciphertext).is_err());
	assert!(
		ControlCipher::from_keys(&ActiveKeys::for_test(KEY, 77))
			.decrypt_client(sequence_number, &tag, ciphertext)
			.is_ok()
	);
}

#[test]
fn cached_control_cipher_matches_reference_reuses_buffers_and_rotates_keys() {
	use crate::session::keys::{KeyLedger, RemoteInputKey, RemoteInputKeyId, SessionKeyData};

	let mut ledger = KeyLedger::default();
	let keys1 = ledger.publish(SessionKeyData::new(
		RemoteInputKey::from_bytes(KEY),
		RemoteInputKeyId::new(1),
	));
	let mut cipher = ControlCipher::from_keys(&keys1);
	let payload = plaintext_control(0x0302, &[1, 2, 3, 4]);

	let expected_host = encode_control(&KEY, 42, &payload).unwrap();
	let actual_host = cipher.encrypt_host(42, &payload).unwrap().to_vec();
	assert_eq!(actual_host, expected_host);
	let tx_ptr = cipher.tx_buf.as_ptr();
	let _ = cipher.encrypt_host(43, &payload).unwrap();
	assert_eq!(
		cipher.tx_buf.as_ptr(),
		tx_ptr,
		"tx_buf should be reused without realloc"
	);

	let client_pkt = encode_client_control(&KEY, 7, &payload);
	let Ok(ControlMessage::Encrypted {
		sequence_number,
		tag,
		ciphertext,
	}) = ControlMessage::from_bytes(&client_pkt)
	else {
		panic!("expected encrypted client packet");
	};
	assert_eq!(
		cipher.decrypt_client(sequence_number, &tag, ciphertext).unwrap(),
		payload
	);
	let rx_ptr = cipher.rx_buf.as_ptr();
	assert_eq!(
		cipher.decrypt_client(sequence_number, &tag, ciphertext).unwrap(),
		payload
	);
	assert_eq!(
		cipher.rx_buf.as_ptr(),
		rx_ptr,
		"rx_buf should be reused without realloc"
	);

	// Key rotation updates the cached cipher on generation change.
	let key2 = [0x99u8; 16];
	let keys2 = ledger.publish(SessionKeyData::new(
		RemoteInputKey::from_bytes(key2),
		RemoteInputKeyId::new(2),
	));
	cipher.sync(&keys2);
	assert!(cipher.decrypt_client(sequence_number, &tag, ciphertext).is_err());
	let client_pkt2 = encode_client_control(&key2, 8, &payload);
	let Ok(ControlMessage::Encrypted {
		sequence_number,
		tag,
		ciphertext,
	}) = ControlMessage::from_bytes(&client_pkt2)
	else {
		panic!("expected encrypted client packet");
	};
	assert_eq!(
		cipher.decrypt_client(sequence_number, &tag, ciphertext).unwrap(),
		payload
	);
	assert_eq!(
		cipher.encrypt_host(9, &payload).unwrap(),
		encode_control(&key2, 9, &payload).unwrap().as_slice()
	);
}

#[test]
fn arbitrary_bytes_never_panic() {
	let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
	let fixtures = fixtures();
	for _ in 0..50_000 {
		let len = (rng.next() % 64) as usize;
		let mut buffer = rng.bytes(len);
		match rng.next() % 4 {
			// Bias towards known types with a consistent length field.
			0 | 1 if len >= 4 => {
				let message_type = KNOWN_TYPES[(rng.next() as usize) % KNOWN_TYPES.len()];
				buffer[..2].copy_from_slice(&message_type.to_le_bytes());
				buffer[2..4].copy_from_slice(&((len - 4) as u16).to_le_bytes());
			},
			// Mutate a valid fixture.
			2 => {
				buffer = fixtures[(rng.next() as usize) % fixtures.len()].clone();
				let index = (rng.next() as usize) % buffer.len();
				buffer[index] ^= rng.next() as u8 | 1;
			},
			_ => {},
		}
		let _ = ControlMessage::from_bytes(&buffer);
		let _ = ControlMessage::from_decrypted(&buffer);
		if let Ok(ControlMessage::InputData(event)) = ControlMessage::from_bytes(&buffer) {
			let _ = input::parse_input_event(event);
		}
	}
}

mod enet {
	use crate::session::capture::cursor::{CursorEndpoint, CursorImage, CursorShape, CursorView, SeparationId};
	use crate::session::display_luminance::DisplayLuminance;
	use crate::session::ids::AuthorizationGeneration;
	use std::net::{Ipv4Addr, SocketAddr};
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::sync::{Arc, Mutex};
	use std::time::{Duration, Instant};

	use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode, PeerId};

	use super::*;
	use crate::session::authorization::StreamAuthorization;
	use crate::session::keys::KeyLedger;
	use crate::session::pause::GamePause;
	use crate::session::status::ForegroundApplication;
	use crate::session::stream::video::transport::VideoPacketMessage;
	use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};

	const NEW_KEY: [u8; 16] = [5; 16];
	const CLIENT_IP: Ipv4Addr = Ipv4Addr::LOCALHOST;
	/// `[stream].timeout` for lifecycle tests, which must outlast it.
	const SHORT_TIMEOUT: u64 = 1;

	fn timeouts(count: f64) -> Duration {
		Duration::from_secs_f64(SHORT_TIMEOUT as f64 * count)
	}

	struct Client {
		host: Host,
		peer: PeerId,
		sequence: u32,
		connected: bool,
		disconnected: bool,
		received: Vec<Vec<u8>>,
	}

	impl Client {
		async fn connect(ip: Ipv4Addr, server: SocketAddr, data: u32) -> Self {
			let config = HostConfig {
				peer_count: 1,
				channel_limit: 0x20,
				..Default::default()
			};
			let mut host = Host::bind((ip, 0).into(), config).unwrap();
			let peer = host.connect(server, 0x20, data).unwrap();
			let mut client = Self {
				host,
				peer,
				sequence: 0,
				connected: false,
				disconnected: false,
				received: Vec::new(),
			};
			client.pump(Duration::from_millis(150)).await;
			// A slow runner may need longer.
			let deadline = Instant::now() + Duration::from_secs(5);
			while !client.connected && Instant::now() < deadline {
				client.pump(Duration::from_millis(20)).await;
			}
			assert!(client.connected, "ENet transport connects before authorization");
			client
		}

		async fn pump(&mut self, duration: Duration) {
			let deadline = Instant::now() + duration;
			while Instant::now() < deadline {
				match tokio::time::timeout(Duration::from_millis(5), self.host.recv()).await {
					Ok(Ok(Event::Connect { .. })) => self.connected = true,
					Ok(Ok(Event::Disconnect { .. })) => self.disconnected = true,
					Ok(Ok(Event::Receive { packet, .. })) => self.received.push(packet.data().to_vec()),
					_ => {},
				}
			}
		}

		/// Pump until the server's disconnect arrives, for at most `limit`, so
		/// a slow runner cannot fail the test while a lost disconnect still does.
		async fn pump_until_disconnected(&mut self, limit: Duration) {
			let deadline = Instant::now() + limit;
			while !self.disconnected && Instant::now() < deadline {
				self.pump(Duration::from_millis(20)).await;
			}
		}

		async fn send_raw(&mut self, bytes: &[u8]) {
			if let Some(peer) = self.host.peer_mut(self.peer) {
				let _ = peer.send(0, Packet::new(bytes, PacketMode::ReliableSequenced));
			}
			self.pump(Duration::from_millis(60)).await;
		}

		/// Send an encrypted message, returning the envelope for replay tests.
		async fn send(&mut self, key: &[u8], message: &[u8]) -> Vec<u8> {
			let envelope = encode_client_control(key, self.sequence, message);
			self.sequence += 1;
			self.send_raw(&envelope).await;
			envelope
		}

		/// Ping as a streaming Moonlight client does, for `duration`.
		async fn keep_alive(&mut self, key: &[u8], duration: Duration) {
			let deadline = Instant::now() + duration;
			while Instant::now() < deadline {
				self.send(key, &ping()).await;
				self.pump(Duration::from_millis(190)).await;
			}
		}

		/// A clean ENet disconnect, as when Moonlight ends the stream.
		async fn disconnect(&mut self) {
			self.host.disconnect(self.peer, 0);
			self.pump(Duration::from_millis(150)).await;
		}

		/// Decrypt host-originated control messages received so far.
		fn feedback(&self, key: &[u8]) -> Vec<Vec<u8>> {
			self.received
				.iter()
				.filter_map(|packet| match ControlMessage::from_bytes(packet) {
					Ok(ControlMessage::Encrypted {
						sequence_number,
						tag,
						ciphertext,
					}) => decrypt(ciphertext, key, &control_nonce(sequence_number, b'H'), &tag).ok(),
					_ => None,
				})
				.collect()
		}

		fn hdr_messages(&self, key: &[u8]) -> usize {
			self.hdr_peaks(key).len()
		}

		/// The mastering peak in each HDR mode message, in cd/m².
		fn hdr_peaks(&self, key: &[u8]) -> Vec<u16> {
			self.feedback(key)
				.iter()
				.filter(|message| message.starts_with(&0x010e_u16.to_le_bytes()))
				.map(|message| u16::from_le_bytes([message[21], message[22]]))
				.collect()
		}
	}

	fn key_down_a() -> Vec<u8> {
		input_data(&[0x03, 0, 0, 0, 0, 0x41, 0, 0, 0, 0])
	}

	fn ping() -> Vec<u8> {
		plaintext_control(0x0200, &[])
	}

	fn request_idr() -> Vec<u8> {
		plaintext_control(0x0302, &[])
	}

	fn start_b() -> Vec<u8> {
		plaintext_control(0x0307, &[])
	}

	/// A control worker started through [`ControlStream::start`], so it is
	/// supervised by a `WorkerGuard` exactly as in a session: if the loop ever
	/// exits, `stop` records `ControlStreamStopped` and the session manager's
	/// watchdog would tear the session (and its application) down.
	struct Server {
		addr: SocketAddr,
		stop: ShutdownManager<SessionShutdownReason>,
		authorization_tx: watch::Sender<StreamAuthorization>,
		keys_tx: watch::Sender<ActiveKeys>,
		ledger: KeyLedger,
		hdr_tx: watch::Sender<HdrModeState>,
		presses: Arc<AtomicUsize>,
		/// Keys released by each input reset.
		resets: Arc<Mutex<Vec<Vec<u32>>>>,
		/// The peaks of the client's displays, as told to the compositor.
		displays: Arc<Mutex<Vec<Option<u32>>>>,
		video_pauses: Arc<AtomicUsize>,
		audio_pauses: Arc<AtomicUsize>,
		idr: tokio::sync::broadcast::Receiver<()>,
		presence: watch::Receiver<ClientPresence>,
		/// The video stream's clock and frame counts.
		video: VideoStreamHandle,
		/// Whether the client draws the pointer, as told to the compositor.
		separations: calloop::channel::Channel<Option<SeparationId>>,
		cursor_tx: watch::Sender<Option<CursorView>>,
		pause: Arc<GamePause>,
		foreground_tx: watch::Sender<Option<ForegroundApplication>>,
		/// Display phase lock updates forwarded to the capture clock.
		phase_lock: Arc<Mutex<Vec<PhaseLockUpdate>>>,
		mode_requests: watch::Receiver<crate::session::live_mode::NewestRequest>,
		_rates: crate::session::stream::video::rate::RateReceiver,
	}

	impl Server {
		fn start(stream_timeout: u64) -> Self {
			Self::start_with(stream_timeout, true)
		}

		/// `video_alive: false` drops the video packet worker, so pausing video
		/// fails as it does when that subsystem has died.
		fn start_with(stream_timeout: u64, video_alive: bool) -> Self {
			Self::start_pausing(stream_timeout, video_alive, None)
		}

		fn start_pausing(stream_timeout: u64, video_alive: bool, pause_after_disconnect: Option<Duration>) -> Self {
			let mut authorization =
				StreamAuthorization::new(AuthorizationGeneration::new(1), CLIENT_IP.into()).unwrap();
			authorization.require_session_id();
			let (authorization_tx, authorization_rx) = watch::channel(authorization);
			let mut ledger = KeyLedger::default();
			let (keys_tx, keys_rx) = watch::channel(ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes(KEY),
				RemoteInputKeyId::new(1),
			)));

			// All addresses, as in a session.
			let socket = ControlSocket::bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
			let config = HostConfig {
				intercept: Some(crate::session::stream::control::roaming::is_roaming),
				peer_count: 16,
				channel_limit: 0x30,
				..Default::default()
			};
			let host = Host::from_socket(Arc::new(socket.clone()), config).unwrap();
			let addr = SocketAddr::new(CLIENT_IP.into(), host.local_addr().unwrap().port());
			let stop = ShutdownManager::new();
			let (input_tx, input_events) = calloop::channel::channel();
			let presses = Arc::new(AtomicUsize::new(0));
			let resets = Arc::new(Mutex::new(Vec::new()));
			let displays = Arc::new(Mutex::new(Vec::new()));
			tokio::spawn({
				let presses = presses.clone();
				let resets = resets.clone();
				let displays = displays.clone();
				let stop = stop.clone();
				async move {
					while !stop.is_shutdown_triggered() {
						while let Ok(event) = input_events.try_recv() {
							match event {
								CaptureInputEvent::KeyDown { keycode: 30 } => {
									presses.fetch_add(1, Ordering::SeqCst);
								},
								CaptureInputEvent::Reset { keys, ready, .. } => {
									resets.lock().unwrap().push(keys);
									ready.send(()).unwrap();
								},
								CaptureInputEvent::DisplayLuminance(display) => {
									displays.lock().unwrap().push(display.map(|display| display.peak));
								},
								_ => {},
							}
						}
						tokio::time::sleep(Duration::from_millis(1)).await;
					}
				}
			});
			let (phase_lock_tx, phase_lock_updates) = calloop::channel::channel();
			let phase_lock = Arc::new(Mutex::new(Vec::new()));
			tokio::spawn({
				let phase_lock = phase_lock.clone();
				let stop = stop.clone();
				async move {
					while !stop.is_shutdown_triggered() {
						while let Ok(update) = phase_lock_updates.try_recv() {
							phase_lock.lock().unwrap().push(update);
						}
						tokio::time::sleep(Duration::from_millis(1)).await;
					}
				}
			});
			let pause = Arc::new(GamePause::for_test());
			let (foreground_tx, foreground) = watch::channel(None);
			let (separate, separations) = calloop::channel::channel();
			let (cursor_tx, view) = watch::channel(None);
			let input_handler =
				InputHandler::new(input_tx, stop.clone(), Default::default(), None, Vec::new()).unwrap();
			let (mut video_handle, probe) = VideoStreamHandle::for_test();
			let (rate_control, rates) = crate::session::stream::video::rate::channel(AuthorizationGeneration::new(1));
			video_handle.rate_control = rate_control;
			let (mode_tx, mode_requests) = watch::channel(None);
			let video_pauses = Arc::new(AtomicUsize::new(0));
			let mut packet_rx = probe.packet_rx;
			if video_alive {
				tokio::spawn({
					let pauses = video_pauses.clone();
					async move {
						while let Some(message) = packet_rx.recv().await {
							if let VideoPacketMessage::Pause(ready) = message {
								pauses.fetch_add(1, Ordering::SeqCst);
								let _ = ready.send(());
							}
						}
					}
				});
			} else {
				packet_rx.close();
			}
			let (audio_trigger, audio_pauses) = AudioStartHandle::for_test();
			let (hdr_tx, hdr_rx) = watch::channel(HdrModeState::new(false));
			let presence_tx = Arc::new(watch::channel(ClientPresence::default()).0);
			let presence = presence_tx.subscribe();
			ControlStream {
				commands: Vec::new(),
				stop: stop.clone(),
				input_handler,
				host,
				socket,
				controls: ClientControls {
					phase_lock: Some(phase_lock_tx),
					cursor: Some(CursorEndpoint { separate, view }),
					pause_after_disconnect,
					clipboard: None,
					selection: None,
				},
			}
			.start(
				Duration::from_secs(stream_timeout),
				ControlStreamContext {
					keys_rx,
					authorization_rx,
					mover: crate::session::authorization::ClientMover::new(&authorization_tx),
					encryption_policy: Default::default(),
					presence: presence_tx,
					launch: LaunchProgress {
						selection: None,
						started: std::time::Instant::now(),
						foreground,
						steam_game: None,
					},
					mode_requests: Arc::new(mode_tx),
					game_mode: true,
					pause: Some(pause.clone()),
				},
				video_handle.clone(),
				audio_trigger,
				hdr_rx,
			);
			Self {
				addr,
				stop,
				authorization_tx,
				keys_tx,
				ledger,
				hdr_tx,
				presses,
				resets,
				displays,
				video_pauses,
				audio_pauses,
				idr: probe.idr_rx,
				presence,
				video: video_handle,
				separations,
				cursor_tx,
				pause,
				foreground_tx,
				phase_lock,
				mode_requests,
				_rates: rates,
			}
		}

		/// Phase lock updates forwarded since the last call.
		async fn phase_lock_updates(&self) -> Vec<PhaseLockUpdate> {
			// The collector polls every millisecond.
			tokio::time::sleep(Duration::from_millis(20)).await;
			std::mem::take(&mut *self.phase_lock.lock().unwrap())
		}

		/// Control ownership as last reported to session status.
		fn presence(&self) -> ClientPresence {
			*self.presence.borrow()
		}

		fn connect_data(&self) -> u32 {
			self.authorization_tx.borrow().control_connect_data()
		}

		/// Connect a peer with the current generation's connect data.
		async fn connect(&self) -> Client {
			Client::connect(CLIENT_IP, self.addr, self.connect_data()).await
		}

		/// An authenticated `/resume`: a new generation and key for the same
		/// session, published in the session manager's order.
		fn resume(&mut self, generation: AuthorizationGeneration, key: [u8; 16]) {
			self.resume_with_profile(generation, key, None);
		}

		fn resume_with_profile(
			&mut self,
			generation: AuthorizationGeneration,
			key: [u8; 16],
			profile: Option<moonshine_management::dto::ClientProfile>,
		) {
			let mut next = StreamAuthorization::new(generation, CLIENT_IP.into()).unwrap();
			next.require_session_id();
			let mut options = next.options().clone();
			options.settings.stream_profile = profile;
			self.authorization_tx.send_replace(next.with_options(options));
			self.keys_tx.send_replace(self.ledger.publish(SessionKeyData::new(
				RemoteInputKey::from_bytes(key),
				RemoteInputKeyId::new(generation.get() as u32),
			)));
		}

		/// The control worker is running and nothing has stopped the session.
		fn assert_alive(&self, context: &str) {
			assert_eq!(self.stop.shutdown_reason(), None, "{context}");
		}

		/// (video, audio) pause barriers acknowledged so far.
		fn pauses(&self) -> (usize, usize) {
			(
				self.video_pauses.load(Ordering::SeqCst),
				self.audio_pauses.load(Ordering::SeqCst),
			)
		}

		fn resets(&self) -> Vec<Vec<u32>> {
			self.resets.lock().unwrap().clone()
		}

		fn presses(&self) -> usize {
			self.presses.swap(0, Ordering::SeqCst)
		}

		fn idrs(&mut self) -> usize {
			std::iter::from_fn(|| self.idr.try_recv().ok()).count()
		}

		/// The user's `/cancel` (`SessionManager::stop_session`): the worker
		/// exits, completes and releases its ENet port.
		async fn cancel(self) {
			self.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			tokio::time::timeout(Duration::from_secs(5), self.stop.wait_shutdown_complete())
				.await
				.expect("control worker completes after an explicit stop");
			assert_eq!(self.stop.shutdown_reason(), Some(SessionShutdownReason::UserStopped));
			Host::bind(self.addr, HostConfig::default()).expect("control port released");
		}
	}

	/// ENet takes nothing from another address than the one it connected to, as C ENet does.
	#[tokio::test]
	async fn a_client_of_the_second_address_connects_and_hears_from_it() {
		let mut server = Server::start(60);
		server.addr.set_ip(Ipv4Addr::new(127, 0, 0, 2).into());
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		assert!(!client.received.is_empty(), "it hears of the picture's range");
		assert!(!client.disconnected);
		server.assert_alive("connected");
	}

	/// ENet's own patience is five seconds. A device that changes its network needs more.
	#[tokio::test]
	async fn a_client_without_network_for_some_seconds_plays_on() {
		let server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		// It neither hears nor says anything, not even that it received ENet's pings.
		tokio::time::sleep(Duration::from_secs(7)).await;
		assert!(server.presence().attached);
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		assert!(!client.disconnected);
		server.assert_alive("after the outage");
	}

	/// ENet answers before anybody proved anything, and an answer that cannot be sent must not end the session.
	#[tokio::test]
	async fn a_connection_request_to_everybody_does_not_end_the_session() {
		let server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		let mut stranger = Host::bind((CLIENT_IP, 0).into(), HostConfig::default()).unwrap();
		let everybody = SocketAddr::new(Ipv4Addr::new(127, 255, 255, 255).into(), server.addr.port());
		stranger.connect(everybody, 0x20, 5).unwrap();
		let answer = tokio::time::timeout(Duration::from_millis(100), stranger.recv()).await;
		assert!(answer.is_err(), "{answer:?}");
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		assert!(!client.disconnected);
		server.assert_alive("after the request of another");
	}

	#[tokio::test]
	async fn foundation_live_commands_follow_only_the_started_opted_in_peer() {
		use crate::session::live_mode::{DYNAMIC_PARAMETER, ModeChange, RESOLUTION_CHANGED, ResolutionNotice};
		use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference, ClientProfile};
		let mut server = Server::start(60);
		let packet = |words: &[u32]| {
			let body: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
			plaintext_control(DYNAMIC_PARAMETER, &body)
		};
		let resize = packet(&[0, 1280, 720]);
		let rate = packet(&[2, 8000]);
		let mut standard = server.connect().await;
		standard.send(&KEY, &start_b()).await;
		standard.send(&KEY, &resize).await;
		standard.send(&KEY, &rate).await;
		assert!(server.mode_requests.borrow().is_none());
		assert!(server.video.rate_control.status().is_none());
		standard.disconnect().await;

		let grant = server.authorization_tx.borrow().clone();
		let mut options = grant.options().clone();
		options.settings.stream_profile = Some(ClientProfile {
			family: ClientFamilyPreference::MacEnhanced,
			compatibility: ClientCompatibility::Foundation,
			..Default::default()
		});
		server.authorization_tx.send_replace(grant.with_options(options));
		let mut mac = server.connect().await;
		mac.sequence = standard.sequence;
		mac.send(&KEY, &resize).await;
		assert!(server.mode_requests.borrow().is_none(), "requires StartB");
		mac.send(&KEY, &start_b()).await;

		let mut other = server.connect().await;
		other.send(&KEY, &resize).await;
		assert!(
			server.mode_requests.borrow().is_none(),
			"the second peer cannot replace the owner"
		);

		mac.send(&KEY, &packet(&[0, 1024, 768])).await;
		mac.send(&KEY, &packet(&[1, 90f32.to_bits()])).await;
		mac.send(&KEY, &resize).await;
		mac.send(&KEY, &packet(&[9, 203f32.to_bits()])).await;
		mac.send(&KEY, &rate).await;
		let Some((generation, ModeChange::Foundation(mode))) = server.mode_requests.borrow().clone() else {
			panic!("missing Foundation mode");
		};
		assert_eq!(generation, AuthorizationGeneration::new(1));
		assert_eq!(mode.size, Some((1280, 720)));
		assert_eq!(mode.fps, Some(90));
		assert_eq!(server.video.rate_control.status().unwrap().requested_bps, 8_000_000);
		let (sent, waiting) = tokio::sync::oneshot::channel();
		mode.notices
			.send(ResolutionNotice {
				size: (1280, 720),
				sent: Some(sent),
			})
			.await
			.unwrap();
		mac.pump(Duration::from_millis(100)).await;
		waiting.await.unwrap();
		let confirmations: Vec<_> = mac
			.feedback(&KEY)
			.into_iter()
			.filter(|packet| packet.starts_with(&RESOLUTION_CHANGED.to_le_bytes()))
			.collect();
		assert_eq!(confirmations, [[0x07, 0x55, 8, 0, 0, 5, 0, 0, 0xd0, 2, 0, 0]]);
		assert!(
			other
				.feedback(&KEY)
				.iter()
				.all(|packet| !packet.starts_with(&RESOLUTION_CHANGED.to_le_bytes()))
		);

		mac.disconnect().await;
		assert!(mode.notices.is_closed(), "the result cannot go to a replacement peer");
		assert!(server.mode_requests.borrow().is_none(), "detach clears queued edits");
		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut next = server.connect().await;
		next.send(&NEW_KEY, &start_b()).await;
		next.send(&NEW_KEY, &resize).await;
		assert!(
			server.mode_requests.borrow().is_none(),
			"the next grant uses its own profile"
		);
		server.cancel().await;
	}

	/// The client pauses the game: it hears so, nothing it does reaches the
	/// paused game, what it held is released before, and playing goes on after a
	/// resume or for the next stream.
	#[tokio::test]
	async fn a_paused_game_gets_no_input_and_runs_for_the_next_stream() {
		let request = |id: u8, operation: u8| plaintext_control(0x554b, &[1, 1, 0, 0, id, 0, 0, 0, operation]);
		// The request id and the state of each report.
		let states = |client: &Client, key: &[u8]| -> Vec<(u8, u8)> {
			client
				.feedback(key)
				.iter()
				.filter(|message| message.starts_with(&0x554b_u16.to_le_bytes()))
				.map(|message| (message[8], message[12]))
				.collect()
		};
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.send(&KEY, &request(1, 1)).await;
		assert_eq!(states(&client, &KEY), [(1, 1)], "it runs");
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);

		client.send(&KEY, &request(2, 2)).await;
		client.pump(Duration::from_millis(50)).await;
		assert!(states(&client, &KEY).contains(&(2, 2)), "{:?}", states(&client, &KEY));
		assert_eq!(server.resets(), [vec![30]], "the held key is released first");
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 0, "the paused game gets nothing");
		assert!(server.pause.state().is_some());

		client.send(&KEY, &request(3, 3)).await;
		client.pump(Duration::from_millis(50)).await;
		assert!(states(&client, &KEY).contains(&(3, 1)));
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1, "it plays on");

		// Paused when the client leaves, and running for the next one.
		client.send(&KEY, &request(4, 2)).await;
		client.disconnect().await;
		assert!(server.pause.state().is_some(), "a pause outlasts its client");
		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut next = server.connect().await;
		next.send(&NEW_KEY, &start_b()).await;
		next.pump(Duration::from_millis(50)).await;
		assert_eq!(server.pause.state(), None);
		next.send(&NEW_KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		assert!(states(&next, &NEW_KEY).is_empty(), "it never asked");
		server.cancel().await;
	}

	/// A client that asked hears when the game's window is in front; one that did
	/// not hears nothing.
	#[tokio::test]
	async fn the_launch_curtain_follows_the_window_for_a_client_that_asked() {
		let mut server = Server::start(60);
		let mut next = StreamAuthorization::new(AuthorizationGeneration::new(2), CLIENT_IP.into())
			.unwrap()
			.with_options(crate::session::ClientOptions {
				launch_curtain: true,
				..Default::default()
			});
		next.require_session_id();
		server.authorization_tx.send_replace(next);
		let phases = |client: &Client, key: &[u8]| -> Vec<u8> {
			client
				.feedback(key)
				.iter()
				.filter(|message| message.starts_with(&0x5548_u16.to_le_bytes()))
				.map(|message| message[5])
				.collect()
		};
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.pump(Duration::from_millis(100)).await;
		assert_eq!(phases(&client, &KEY), [1], "starting");
		server.foreground_tx.send_replace(Some(ForegroundApplication {
			title: "Game".into(),
			steam: false,
			app_id: 0,
		}));
		client.pump(Duration::from_millis(700)).await;
		assert_eq!(phases(&client, &KEY).last(), Some(&5), "ready");
		let shown = |server: &Server| server.presence().curtain.map(|shown| shown.phase);
		assert_eq!(shown(&server), Some(super::super::CurtainPhase::Ready));

		// The player of the next stream wants to see the start.
		const LIFTING_KEY: [u8; 16] = [9; 16];
		server.foreground_tx.send_replace(None);
		let mut next = server.authorization_tx.borrow().clone();
		server.resume(AuthorizationGeneration::new(3), LIFTING_KEY);
		next = server
			.authorization_tx
			.borrow()
			.clone()
			.with_options(next.options().clone());
		server.authorization_tx.send_replace(next);
		let mut lifting = server.connect().await;
		lifting.send(&LIFTING_KEY, &start_b()).await;
		lifting.pump(Duration::from_millis(100)).await;
		assert_eq!(phases(&lifting, &LIFTING_KEY), [1]);
		server
			.authorization_tx
			.send_modify(|authorization| assert!(authorization.set_curtain_lifted(true)));
		lifting.pump(Duration::from_millis(2500)).await;
		assert_eq!(phases(&lifting, &LIFTING_KEY), [1, 6], "at once and only once");
		assert_eq!(shown(&server), Some(super::super::CurtainPhase::Dismissed));

		server.resume(AuthorizationGeneration::new(4), NEW_KEY);
		let mut plain = server.connect().await;
		plain.send(&NEW_KEY, &start_b()).await;
		plain.pump(Duration::from_millis(100)).await;
		assert!(phases(&plain, &NEW_KEY).is_empty());
		server.cancel().await;
	}

	#[tokio::test]
	async fn hlg_control_enables_hdr_without_pq_metadata() {
		let mut server = Server::start(60);
		server.hdr_tx.send_replace(HdrModeState::hlg());
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.pump(Duration::from_millis(100)).await;
		let messages = client.feedback(&KEY);
		let hlg = messages.iter().find(|msg| msg.starts_with(&[0x0e, 0x01])).unwrap();
		assert_eq!(hlg[4], 1);
		assert_eq!(hlg[5..], [0; 30]);

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		server.hdr_tx.send_replace(HdrModeState::new(true));
		let mut client = server.connect().await;
		client.send(&NEW_KEY, &start_b()).await;
		client.pump(Duration::from_millis(100)).await;
		let messages = client.feedback(&NEW_KEY);
		let pq = messages.iter().find(|msg| msg.starts_with(&[0x0e, 0x01])).unwrap();
		assert_eq!(pq[4], 1);
		assert!(pq[5..].iter().any(|byte| *byte != 0));
		server.cancel().await;
	}

	/// Every stream starts with the display of its own launch or resume; one that
	/// the client moves to replaces it, and a report without a peak does not.
	#[tokio::test]
	async fn each_client_shows_the_game_on_its_own_display() {
		let mut server = Server::start(60);
		let undeclared = |peak| HdrModeState {
			hlg: false,
			enabled: true,
			metadata: Some(
				DisplayLuminance {
					min: 0,
					peak,
					full_frame: 100,
				}
				.hdr_metadata(),
			),
		};
		// The last picture of another client.
		server.hdr_tx.send_replace(undeclared(1500));
		let mut next = StreamAuthorization::new(AuthorizationGeneration::new(2), CLIENT_IP.into())
			.unwrap()
			.with_options(crate::session::ClientOptions {
				display_luminance: DisplayLuminance::from_params(
					&mut [("rlHdrPeakNits".to_string(), "600".to_string())].into(),
				),
				..Default::default()
			});
		next.require_session_id();
		server.authorization_tx.send_replace(next);
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.pump(Duration::from_millis(50)).await;
		assert_eq!(client.hdr_peaks(&KEY), [600], "not the other client's");
		client.send(&KEY, &display_luminance(80_000)).await;
		client.send(&KEY, &display_luminance(0)).await;
		client.pump(Duration::from_millis(100)).await;
		assert_eq!(server.displays.lock().unwrap().last(), Some(&Some(800)));
		assert!(server.displays.lock().unwrap().contains(&Some(600)));
		// What the game declares itself wins.
		let mut declared = undeclared(1200);
		declared.metadata.as_mut().unwrap().assumed = false;
		server.hdr_tx.send_replace(declared);
		client.pump(Duration::from_millis(50)).await;
		assert_eq!(client.hdr_peaks(&KEY), [600, 1200]);
		server.hdr_tx.send_replace(undeclared(800));

		server.resume(AuthorizationGeneration::new(3), NEW_KEY);
		client.send(&KEY, &display_luminance(90_000)).await;
		let mut plain = server.connect().await;
		plain.send(&NEW_KEY, &start_b()).await;
		plain.pump(Duration::from_millis(100)).await;
		assert_eq!(server.displays.lock().unwrap().last(), Some(&None));
		assert_eq!(plain.hdr_peaks(&NEW_KEY), [1000]);
		server.cancel().await;
	}

	/// With `pause_after_disconnect_secs`, a game whose client stays away is
	/// paused, once it was away long enough and not while it streams.
	#[tokio::test]
	async fn an_abandoned_game_is_paused_until_the_next_stream() {
		let patience = Duration::from_millis(400);
		let mut server = Server::start_pausing(60, true, Some(patience));
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.pump(patience * 2).await;
		assert_eq!(server.pause.state(), None, "it is being played");

		// Back in time.
		client.disconnect().await;
		assert_eq!(server.pause.state(), None, "a short interruption pauses nothing");
		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut client = server.connect().await;
		client.send(&NEW_KEY, &start_b()).await;
		client.pump(patience * 2).await;
		assert_eq!(server.pause.state(), None, "the new stream ended the wait");

		client.disconnect().await;
		tokio::time::sleep(patience * 2).await;
		assert!(server.pause.state().is_some(), "nobody came back");

		// A client that resumes but starts no stream does not count.
		const THIRD_KEY: [u8; 16] = [9; 16];
		server.resume(AuthorizationGeneration::new(3), THIRD_KEY);
		tokio::time::sleep(patience * 2).await;
		assert!(server.pause.state().is_some());
		let mut client = server.connect().await;
		client.send(&THIRD_KEY, &start_b()).await;
		client.pump(patience * 2).await;
		assert_eq!(server.pause.state(), None);
		client.send(&THIRD_KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		server.cancel().await;
	}

	/// A client draws the pointer from its request until it stops or leaves; the
	/// compositor is told each time, and the next client starts without it.
	#[tokio::test]
	async fn the_pointer_is_separate_only_while_the_client_draws_it() {
		use moonshine_management::dto::ClientProfile;

		let draw = plaintext_control(0x5540, &[2, 1, 127, 0, 3]);
		let stop = plaintext_control(0x5540, &[2, 0, 0, 0, 0]);
		let kinds = |client: &Client, key: &[u8]| -> Vec<(u16, u8)> {
			client
				.feedback(key)
				.iter()
				.map(|message| (u16::from_le_bytes([message[0], message[1]]), message[5]))
				.filter(|(message_type, _)| [0x5541, 0x5542].contains(message_type))
				.collect()
		};
		let mut view = CursorView {
			separation: SeparationId::new(),
			shape: CursorShape::Default(None),
			visible: true,
			position: (1, 2),
			clip: None,
			warps: 0,
		};
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		server.cursor_tx.send_replace(Some(view.clone()));
		client.send(&KEY, &ping()).await;
		assert!(kinds(&client, &KEY).is_empty(), "it asked for nothing");
		assert!(server.separations.try_recv().is_err());

		server.cursor_tx.send_replace(None);
		client.send(&KEY, &draw).await;
		view.separation = server.separations.try_recv().unwrap().unwrap();
		assert!(kinds(&client, &KEY).is_empty(), "the frames may still show it");
		server.cursor_tx.send_replace(Some(view.clone()));
		client.pump(Duration::from_millis(100)).await;
		// The default pointer, then the state both ways, in any order.
		let mut sent = kinds(&client, &KEY);
		sent.sort_unstable();
		assert_eq!(sent, [(0x5541, 1), (0x5542, 1), (0x5542, 1)]);

		client.received.clear();
		client.send(&KEY, &draw).await;
		assert_eq!(kinds(&client, &KEY).len(), 3, "a new request gets everything again");
		client.send(&KEY, &stop).await;
		client.received.clear();
		assert_eq!(server.separations.try_recv(), Ok(Some(view.separation)));
		assert_eq!(server.separations.try_recv(), Ok(None));
		server
			.cursor_tx
			.send_modify(|view| view.as_mut().unwrap().position.0 = 9);
		client.pump(Duration::from_millis(100)).await;
		assert!(kinds(&client, &KEY).is_empty(), "it stopped");

		client.send(&KEY, &draw).await;
		let next_separation = server.separations.try_recv().unwrap().unwrap();
		assert_ne!(view.separation, next_separation);
		server.resume_with_profile(
			AuthorizationGeneration::new(2),
			NEW_KEY,
			Some(ClientProfile {
				cursor_in_video: true,
				..Default::default()
			}),
		);
		let mut next = server.connect().await;
		next.send(&NEW_KEY, &ping()).await;
		assert_eq!(
			server.separations.try_recv(),
			Ok(None),
			"the next client sees it in the frames"
		);
		server
			.cursor_tx
			.send_modify(|view| view.as_mut().unwrap().position.0 = 10);
		next.pump(Duration::from_millis(100)).await;
		assert!(kinds(&next, &NEW_KEY).is_empty());
		next.send(&NEW_KEY, &draw).await;
		assert!(
			server.separations.try_recv().is_err(),
			"the workaround keeps the cursor in the picture"
		);
		assert!(kinds(&next, &NEW_KEY).is_empty());

		next.disconnect().await;
		const THIRD_KEY: [u8; 16] = [9; 16];
		server.resume(AuthorizationGeneration::new(3), THIRD_KEY);
		let mut regular = server.connect().await;
		regular.send(&THIRD_KEY, &draw).await;
		assert!(matches!(server.separations.try_recv(), Ok(Some(_))));
		server.cancel().await;
	}

	#[tokio::test]
	async fn qt_cursor_is_opt_in_and_resets_at_disconnect_resume_and_hdr() {
		use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference, ClientProfile};

		let local = plaintext_control(0x5509, &[1, 1, 0, 0]);
		let video = plaintext_control(0x5509, &[1, 0, 0, 0]);
		let packets = |client: &Client, key: &[u8]| {
			client
				.feedback(key)
				.into_iter()
				.filter(|message| message.starts_with(&[9, 0x55]))
				.collect::<Vec<_>>()
		};
		let opt_in = |server: &Server, hdr, cursor_in_video| {
			let grant = server.authorization_tx.borrow().clone();
			let mut options = grant.options().clone();
			options.settings.stream_profile = Some(ClientProfile {
				family: ClientFamilyPreference::QtVPlus,
				compatibility: ClientCompatibility::Foundation,
				cursor_in_video,
				..Default::default()
			});
			let mut grant = grant.with_options(options);
			grant.record_qt_cursor_output(hdr);
			server.authorization_tx.send_replace(grant);
		};
		let mut view = CursorView {
			separation: SeparationId::new(),
			shape: CursorShape::Image(Arc::new(CursorImage::new(2, 1, (1, 0), vec![255; 8].into()).unwrap())),
			visible: true,
			position: (1, 2),
			clip: None,
			warps: 0,
		};
		let mut server = Server::start(60);
		server
			.authorization_tx
			.send_modify(|grant| grant.record_qt_cursor_output(false));
		let mut standard = server.connect().await;
		standard.send(&KEY, &local).await;
		assert!(packets(&standard, &KEY).is_empty());
		assert!(server.separations.try_recv().is_err());

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		opt_in(&server, false, false);
		let mut client = server.connect().await;
		// Model an old report before the compositor acknowledges separation.
		server.cursor_tx.send_replace(Some(view.clone()));
		client.send(&NEW_KEY, &local).await;
		view.separation = server.separations.try_recv().unwrap().unwrap();
		assert!(packets(&client, &NEW_KEY).is_empty());
		server.cursor_tx.send_replace(Some(view.clone()));
		client.pump(Duration::from_millis(100)).await;
		let initial = packets(&client, &NEW_KEY);
		assert_eq!(initial.len(), 1);
		assert_eq!(initial[0][5], 3);
		assert_eq!(initial[0][16..18], [1, 0]);

		client.received.clear();
		client.send(&NEW_KEY, &local).await;
		assert!(packets(&client, &NEW_KEY).is_empty());
		assert!(server.separations.try_recv().is_err());
		client.send(&NEW_KEY, &video).await;
		assert_eq!(server.separations.try_recv(), Ok(None));
		view.position.0 = 5;
		server.cursor_tx.send_replace(Some(view.clone()));
		client.pump(Duration::from_millis(100)).await;
		assert!(packets(&client, &NEW_KEY).is_empty());

		client.send(&NEW_KEY, &local).await;
		let restarted = server.separations.try_recv().unwrap().unwrap();
		server.cursor_tx.send_replace(Some(view.clone()));
		client.pump(Duration::from_millis(100)).await;
		assert!(
			packets(&client, &NEW_KEY).is_empty(),
			"a late old report belongs to the preceding separation"
		);
		view.separation = restarted;
		server.cursor_tx.send_replace(Some(view.clone()));
		client.pump(Duration::from_millis(100)).await;
		assert_eq!(packets(&client, &NEW_KEY), initial);
		client.disconnect().await;
		assert_eq!(server.separations.try_recv(), Ok(None));

		server.resume(AuthorizationGeneration::new(3), KEY);
		opt_in(&server, false, false);
		let mut same = server.connect().await;
		same.send(&KEY, &local).await;
		view.separation = server.separations.try_recv().unwrap().unwrap();
		server.cursor_tx.send_replace(Some(view));
		same.pump(Duration::from_millis(100)).await;
		assert_eq!(packets(&same, &KEY), initial);

		server.resume(AuthorizationGeneration::new(4), NEW_KEY);
		opt_in(&server, true, false);
		let mut hdr = server.connect().await;
		assert_eq!(server.separations.try_recv(), Ok(None));
		hdr.send(&NEW_KEY, &local).await;
		let hidden = packets(&hdr, &NEW_KEY);
		assert_eq!(hidden.len(), 1);
		assert_eq!(hidden[0][5], 0);
		assert!(server.separations.try_recv().is_err());

		server.resume(AuthorizationGeneration::new(5), KEY);
		opt_in(&server, false, true);
		let mut forced_video = server.connect().await;
		forced_video.send(&KEY, &local).await;
		assert!(packets(&forced_video, &KEY).is_empty());
		assert!(server.separations.try_recv().is_err());
		server.cancel().await;
	}

	/// An application animates its pointer faster than images may go: the client gets
	/// some of them, and the last one although nothing changes after it.
	#[tokio::test]
	async fn qt_cursor_images_are_limited_and_end_with_the_newest() {
		use moonshine_management::dto::{ClientFamilyPreference, ClientProfile};

		let server = Server::start(60);
		let grant = server.authorization_tx.borrow().clone();
		let mut options = grant.options().clone();
		options.settings.stream_profile = Some(ClientProfile {
			family: ClientFamilyPreference::QtVPlus,
			..Default::default()
		});
		let mut grant = grant.with_options(options);
		grant.record_qt_cursor_output(false);
		server.authorization_tx.send_replace(grant);
		let mut client = server.connect().await;
		client.send(&KEY, &plaintext_control(0x5509, &[1, 1, 0, 0])).await;
		let separation = server.separations.try_recv().unwrap().unwrap();

		let started = Instant::now();
		let mut newest = 0;
		for value in 0..60 {
			let image = CursorImage::new(2, 1, (0, 0), vec![value; 8].into()).unwrap();
			newest = image.id;
			server.cursor_tx.send_replace(Some(CursorView {
				separation,
				shape: CursorShape::Image(Arc::new(image)),
				visible: true,
				position: (1, 2),
				clip: None,
				warps: 0,
			}));
			client.pump(Duration::from_millis(5)).await;
		}
		client.pump(Duration::from_millis(200)).await;
		let most = started.elapsed().as_millis() / 33 + 1;
		let images: Vec<_> = client
			.feedback(&KEY)
			.into_iter()
			.filter(|message| message.starts_with(&[9, 0x55]))
			.collect();
		assert!(
			(2..=most).contains(&(images.len() as u128)),
			"{} of at most {most}",
			images.len()
		);
		assert_eq!(images.last().unwrap()[8..12], newest.to_le_bytes());
		server.cancel().await;
	}

	/// The statistics overlay: a client gets what it asked for, on the clock of
	/// the frames it receives, and the next client starts without any reports.
	#[tokio::test]
	async fn the_overlay_is_answered_per_client() {
		use crate::session::stream::video::transport::rtp_clock::RtpClock;

		const RATES: [u8; 4] = [1, 1, 0xF4, 0x01]; // every 500 ms
		let messages = |client: &Client, key: &[u8], message_type: u16| -> Vec<Vec<u8>> {
			client
				.feedback(key)
				.into_iter()
				.filter(|message| message.starts_with(&message_type.to_le_bytes()))
				.map(|message| message[4..].to_vec())
				.collect()
		};
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		let probe = plaintext_control(0x5510, &7u64.to_le_bytes());
		client.send(&KEY, &probe).await;
		assert!(messages(&client, &KEY, 0x5511).is_empty(), "no video, no clock");

		let _clock = RtpClock::new(server.video.telemetry().clock.clone());
		client.send(&KEY, &probe).await;
		let answers = messages(&client, &KEY, 0x5511);
		assert_eq!(answers.len(), 1);
		assert_eq!((answers[0].len(), &answers[0][..8]), (24, &7u64.to_le_bytes()[..]));

		client.send(&KEY, &plaintext_control(0x553d, &RATES)).await;
		server.video.telemetry().rates.captured();
		client.pump(Duration::from_millis(600)).await;
		let reports = messages(&client, &KEY, 0x553d);
		assert_eq!(reports.len(), 1);
		let captured = u32::from_le_bytes(reports[0][12..16].try_into().unwrap());
		assert!(
			(1_000..=2_000).contains(&captured),
			"one frame in half a second: {captured}"
		);

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut next = server.connect().await;
		next.send(&NEW_KEY, &ping()).await;
		next.pump(Duration::from_millis(700)).await;
		assert!(messages(&next, &NEW_KEY, 0x553d).is_empty(), "it asked for nothing");
		server.assert_alive("overlay messages");
		server.cancel().await;
	}

	/// Two-peer regression for SEC-002/BUG-001 over real loopback ENet:
	/// unauthorized, plaintext, wrong-key, replayed, malformed and stale peers
	/// cannot inject input, trigger recovery, take over feedback or end the
	/// session; the authenticated client keeps working throughout.
	#[tokio::test]
	async fn control_is_bound_to_the_authenticated_peer_and_generation() {
		let mut server = Server::start(60);
		let connect_data = server.connect_data();
		let request_idr = request_idr();

		// Another host, or the client's address with wrong connect data.
		let mut other_host = Client::connect(Ipv4Addr::new(127, 0, 0, 2), server.addr, connect_data).await;
		let mut wrong_data = Client::connect(CLIENT_IP, server.addr, connect_data ^ 1).await;
		// Rejected peers are told so, their slot is freed and later packets are ignored.
		for refused in [&mut other_host, &mut wrong_data] {
			refused.pump_until_disconnected(Duration::from_secs(5)).await;
			assert!(refused.disconnected, "it need not wait for its own timeout");
		}
		other_host.send(&KEY, &request_idr).await;
		wrong_data.send(&KEY, &request_idr).await;
		assert_eq!(server.idrs(), 0);

		// Same-address peers that know the connect data but not the key.
		let mut legit = server.connect().await;
		let mut plaintext = server.connect().await;
		let mut wrong_key = server.connect().await;
		let mut malformed = server.connect().await;
		plaintext.send_raw(&key_down_a()).await;
		plaintext.send_raw(&request_idr).await;
		wrong_key.send(&[9; 16], &key_down_a()).await;
		malformed.send_raw(&[0x06, 0x02, 0, 0]).await;
		legit.pump(Duration::from_millis(50)).await;
		// A rejected peer stays rejected even once it sends valid messages.
		plaintext.send(&KEY, &request_idr).await;
		assert_eq!(server.presses(), 0, "no injected input");
		assert_eq!(server.idrs(), 0, "no injected recovery");

		// The authenticated client is dispatched.
		legit.send(&KEY, &key_down_a()).await;
		let captured = legit.send(&KEY, &request_idr).await;
		assert_eq!(server.presses(), 1);
		assert_eq!(server.idrs(), 1);

		// Replays (through the client or another peer) and malformed packets
		// from the active client are dropped without ending the session.
		let mut replayer = server.connect().await;
		replayer.send_raw(&captured).await;
		legit.send_raw(&captured).await;
		legit.send_raw(&[0x06, 0x02, 0, 0]).await;
		legit.send_raw(&[0xff; 3]).await;
		assert_eq!(server.idrs(), 0, "replayed recovery request");
		replayer.send(&KEY, &request_idr).await;
		assert_eq!(server.idrs(), 0, "another peer cannot take over the active client");
		legit.send(&KEY, &request_idr).await;
		assert_eq!(server.idrs(), 1, "client still served after its malformed packets");
		server.assert_alive("rejected packets never stop the control worker");

		// Only the active client receives feedback.
		legit.send(&KEY, &start_b()).await;
		legit.pump(Duration::from_millis(50)).await;
		assert_eq!(legit.hdr_messages(&KEY), 1, "HDR mode feedback after StartB");
		for peer in [&other_host, &wrong_data, &plaintext, &wrong_key, &malformed, &replayer] {
			assert!(peer.received.is_empty());
		}

		// A resume replaces the generation and key: the previous client is
		// disconnected and cannot act, without pausing the new epoch.
		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		legit.pump_until_disconnected(Duration::from_secs(5)).await;
		assert!(legit.disconnected, "stale generation peer is disconnected");
		legit.send(&KEY, &request_idr).await;
		let mut stale = Client::connect(CLIENT_IP, server.addr, connect_data).await;
		stale.send(&KEY, &request_idr).await;
		stale.send(&NEW_KEY, &request_idr).await;
		assert_eq!(server.idrs(), 0);
		assert_eq!(server.pauses(), (0, 0));
		assert_eq!(server.resets(), vec![vec![30]], "replacement releases the old held key");

		let mut resumed = server.connect().await;
		resumed.send(&NEW_KEY, &key_down_a()).await;
		resumed.send(&NEW_KEY, &request_idr).await;
		assert_eq!(server.idrs(), 1);

		// The active client's disconnect pauses delivery for its resume.
		resumed.disconnect().await;
		assert_eq!(server.pauses(), (1, 1));
		assert_eq!(
			server.resets(),
			vec![vec![30], vec![30]],
			"active disconnect releases the new held key"
		);
		server.cancel().await;
	}

	/// The operator can take input away from a client while it streams: what it
	/// holds is released, later input is dropped, and the stream goes on.
	#[tokio::test]
	async fn permissions_apply_to_the_running_stream() {
		use moonshine_management::dto::ClientPermissions;
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);

		let set = |permissions| {
			server
				.authorization_tx
				.send_if_modified(|authorization| authorization.set_permissions(permissions));
		};
		set(ClientPermissions {
			keyboard: false,
			..ClientPermissions::ALL
		});
		client.pump(Duration::from_millis(50)).await;
		assert_eq!(server.resets(), vec![vec![30]], "the held key is released");
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 0);

		set(ClientPermissions::ALL);
		client.pump(Duration::from_millis(50)).await;
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		assert_eq!(server.resets().len(), 1, "gaining a permission releases nothing");

		client.send(&KEY, &request_idr()).await;
		assert_eq!(server.idrs(), 1);
		assert_eq!(server.pauses(), (0, 0));
		assert!(!client.disconnected);
		server.cancel().await;
	}

	/// An authenticated client's phase lock reports and release reach the
	/// capture clock; unreadable ones do not, and a detach releases the lock
	/// so the next client starts from the host's own timing.
	#[tokio::test]
	async fn phase_lock_reports_reach_the_capture_clock_and_detach_releases_it() {
		use crate::session::capture::phase_lock::Report;
		let server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &phase_lock_report(16_666_667, 4_000_000)).await;
		let mut garbage = phase_lock_report(16_666_667, 4_000_000);
		garbage[CONTROL_HEADER_LENGTH + 4..CONTROL_HEADER_LENGTH + 8].copy_from_slice(&1u32.to_le_bytes());
		client.send(&KEY, &garbage).await;
		client
			.send(
				&KEY,
				&plaintext_control(0x5530, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
			)
			.await;
		assert_eq!(
			server.phase_lock_updates().await,
			[
				PhaseLockUpdate::Report(Report {
					frames: 30,
					period_ns: 16_666_667,
					lead_ns: 4_000_000,
					spread_ns: 0,
				}),
				PhaseLockUpdate::Release,
			]
		);
		client.disconnect().await;
		assert_eq!(server.phase_lock_updates().await, [PhaseLockUpdate::Release]);
		server.cancel().await;
	}

	/// Client loss is not session loss: after a clean disconnect the control
	/// worker keeps the session detached for several stream timeouts without
	/// re-detaching, a `/resume` client takes over the same worker, its pings
	/// keep it beyond the timeout, and only an explicit cancel ends the worker.
	#[tokio::test]
	async fn clean_disconnect_detaches_and_outlives_the_stream_timeout() {
		let mut server = Server::start(SHORT_TIMEOUT);
		let mut client = server.connect().await;
		client.send(&KEY, &key_down_a()).await;
		client.send(&KEY, &request_idr()).await;
		assert_eq!((server.presses(), server.idrs()), (1, 1));

		client.disconnect().await;
		assert_eq!(server.resets(), vec![vec![30]], "held key released");
		assert_eq!(server.pauses(), (1, 1), "media to the old endpoints paused");

		tokio::time::sleep(timeouts(3.5)).await;
		server.assert_alive("a detached session outlives the stream timeout");
		assert_eq!(server.pauses(), (1, 1), "no repeated detach without a peer");
		assert_eq!(server.resets().len(), 1);

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut resumed = server.connect().await;
		resumed.send(&NEW_KEY, &key_down_a()).await;
		resumed.send(&NEW_KEY, &request_idr()).await;
		assert_eq!((server.presses(), server.idrs()), (1, 1), "resumed client is served");
		resumed.keep_alive(&NEW_KEY, timeouts(2.5)).await;
		resumed.send(&NEW_KEY, &request_idr()).await;
		assert_eq!(server.idrs(), 1, "pings keep the resumed client active");
		assert_eq!(server.pauses(), (1, 1));
		assert_eq!(server.resets().len(), 1);
		server.assert_alive("resumed session");
		server.cancel().await;
	}

	/// A client told to go is detached as if it had left, and cannot come back
	/// without another resume; the session goes on.
	#[tokio::test]
	async fn a_dismissed_client_leaves_the_session_running() {
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &start_b()).await;
		client.send(&KEY, &key_down_a()).await;
		assert!(server.authorization_tx.send_if_modified(StreamAuthorization::dismiss));
		client.pump(Duration::from_millis(50)).await;
		assert_eq!(server.resets(), vec![vec![30]], "held key released");
		assert_eq!(server.pauses(), (1, 1));
		let presence = *server.presence.borrow();
		assert!(!presence.attached && presence.was_attached);
		assert!(
			client
				.feedback(&KEY)
				.iter()
				.any(|message| message.starts_with(&0x0109_u16.to_le_bytes())),
			"told that it is over, so that it does not reconnect"
		);
		client.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1, "only the press before");
		assert!(!server.authorization_tx.borrow().admits_peer(CLIENT_IP.into()));
		server.assert_alive("the session goes on");

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut next = server.connect().await;
		next.send(&NEW_KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);
		server.cancel().await;
	}

	/// Session status reports media as flowing only while the peer that
	/// authenticated the current generation owns the control stream: a
	/// disconnect leaves a retained session, a resume awaits the new peer.
	/// A browser's generation (see `session::browser`) is owned by the browser at once: its
	/// commands drive input and the media, a new generation ends its stream, and a closed link
	/// detaches it like a disconnected peer.
	#[tokio::test]
	async fn a_browser_generation_is_owned_until_replaced_or_closed() {
		use crate::session::browser::{BrowserCommand, BrowserEndpoint, BrowserEvent};
		let server = Server::start(60);
		let (endpoint, mut link) = BrowserEndpoint::new();
		server.authorization_tx.send_replace(
			StreamAuthorization::new(AuthorizationGeneration::new(2), CLIENT_IP.into())
				.unwrap()
				.with_browser(Some(endpoint)),
		);
		let mut presence = server.presence.clone();
		tokio::time::timeout(
			Duration::from_secs(5),
			presence.wait_for(|presence| presence.generation == AuthorizationGeneration::new(2) && presence.attached),
		)
		.await
		.expect("the browser owns its generation without a network peer")
		.unwrap();

		link.commands.send(BrowserCommand::Start).await.unwrap();
		link.commands
			.send(BrowserCommand::Input(vec![0x03, 0, 0, 0, 0, 0x41, 0, 0, 0, 0]))
			.await
			.unwrap();
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while server.presses.load(Ordering::SeqCst) == 0 {
			assert!(std::time::Instant::now() < deadline, "the browser's key press arrived");
			tokio::time::sleep(Duration::from_millis(5)).await;
		}

		// A Moonlight /resume replaces the browser's generation and ends its stream.
		server
			.authorization_tx
			.send_replace(StreamAuthorization::new(AuthorizationGeneration::new(3), CLIENT_IP.into()).unwrap());
		let event = tokio::time::timeout(Duration::from_secs(5), link.events.recv())
			.await
			.expect("the browser learns that it lost the session");
		assert!(matches!(event, Some(BrowserEvent::Ended(_))), "{event:?}");
		tokio::time::timeout(
			Duration::from_secs(5),
			presence.wait_for(|presence| presence.generation == AuthorizationGeneration::new(3) && !presence.attached),
		)
		.await
		.expect("the new generation waits for its own client")
		.unwrap();
		server
			.stop
			.trigger_shutdown(SessionShutdownReason::UserStopped)
			.unwrap();
		server.stop.wait_shutdown_complete().await;
	}

	impl Server {
		/// A browser that owns generation 2.
		async fn browser(&self) -> crate::session::browser::BrowserLink {
			let (endpoint, link) = crate::session::browser::BrowserEndpoint::new();
			let generation = AuthorizationGeneration::new(2);
			let authorization = StreamAuthorization::new(generation, CLIENT_IP.into()).unwrap();
			self.authorization_tx
				.send_replace(authorization.with_browser(Some(endpoint)));
			let mut presence = self.presence.clone();
			presence
				.wait_for(|presence| presence.generation == generation && presence.attached)
				.await
				.unwrap();
			link
		}
	}

	/// Commands that come one after another do not wait for ENet's socket in between. The clock
	/// stands still while anything can run, so it shows only what the control loop waits for.
	#[tokio::test(start_paused = true)]
	async fn a_browsers_commands_are_served_as_they_come() {
		use crate::session::browser::BrowserCommand;
		let mut server = Server::start(60);
		let link = server.browser().await;
		for command in 0..20 {
			let sent = tokio::time::Instant::now();
			link.commands.send(BrowserCommand::RequestKeyFrame).await.unwrap();
			server.idr.recv().await.unwrap();
			assert_eq!(sent.elapsed(), Duration::ZERO, "command {command}");
		}
	}

	/// A browser that streams a paused application resumes it, and its input counts from then on.
	#[tokio::test]
	async fn a_browser_plays_an_application_that_was_paused() {
		use crate::session::browser::BrowserCommand;
		let server = Server::start(60);
		server.pause.pause().await.unwrap();
		let link = server.browser().await;
		link.commands.send(BrowserCommand::Start).await.unwrap();
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while server.presses() == 0 {
			assert!(std::time::Instant::now() < deadline, "no key press arrived");
			let press = vec![0x03, 0, 0, 0, 0, 0x41, 0, 0, 0, 0];
			link.commands.send(BrowserCommand::Input(press)).await.unwrap();
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		assert_eq!(server.pause.state(), None);
	}

	#[tokio::test]
	async fn a_closed_browser_link_detaches_the_session_for_resume() {
		use crate::session::browser::BrowserEndpoint;
		let server = Server::start(60);
		let (endpoint, link) = BrowserEndpoint::new();
		server.authorization_tx.send_replace(
			StreamAuthorization::new(AuthorizationGeneration::new(2), CLIENT_IP.into())
				.unwrap()
				.with_browser(Some(endpoint)),
		);
		let mut presence = server.presence.clone();
		tokio::time::timeout(
			Duration::from_secs(5),
			presence.wait_for(|presence| presence.generation == AuthorizationGeneration::new(2) && presence.attached),
		)
		.await
		.unwrap()
		.unwrap();
		drop(link);
		tokio::time::timeout(
			Duration::from_secs(5),
			presence.wait_for(|presence| {
				presence.generation == AuthorizationGeneration::new(2) && !presence.attached && presence.was_attached
			}),
		)
		.await
		.expect("the session reports that its client left")
		.unwrap();
		assert_eq!(
			server.video_pauses.load(Ordering::SeqCst),
			1,
			"video delivery paused for resume"
		);
		assert_eq!(
			server.audio_pauses.load(Ordering::SeqCst),
			1,
			"audio delivery paused for resume"
		);
		server
			.stop
			.trigger_shutdown(SessionShutdownReason::UserStopped)
			.unwrap();
		server.stop.wait_shutdown_complete().await;
	}

	#[tokio::test]
	async fn presence_reports_active_peer_ownership_per_generation() {
		let mut server = Server::start(60);
		let unattached = ClientPresence {
			generation: AuthorizationGeneration::new(1),
			attached: false,
			was_attached: false,
			..Default::default()
		};
		let mut started = server.presence.clone();
		tokio::time::timeout(
			Duration::from_secs(5),
			started.wait_for(|presence| presence.generation == AuthorizationGeneration::new(1)),
		)
		.await
		.expect("the control worker reports its generation")
		.unwrap();
		assert_eq!(server.presence(), unattached);

		let mut client = server.connect().await;
		client.pump(Duration::from_millis(50)).await;
		assert_eq!(server.presence(), unattached, "an ENet connection is not an owner");
		client.send(&KEY, &ping()).await;
		assert!(server.presence().attached, "authentication attaches the client");

		client.disconnect().await;
		client.pump(Duration::from_millis(50)).await;
		let left = server.presence();
		assert_eq!(
			left,
			ClientPresence {
				generation: AuthorizationGeneration::new(1),
				attached: false,
				was_attached: true,
				left_at: left.left_at,
				..Default::default()
			},
			"a disconnect retains a detached session"
		);
		assert!(left.left_at.is_some());

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut resumed = server.connect().await;
		resumed.pump(Duration::from_millis(50)).await;
		assert_eq!(
			server.presence(),
			ClientPresence {
				generation: AuthorizationGeneration::new(2),
				attached: false,
				was_attached: false,
				..Default::default()
			},
			"a resumed generation waits for its own client"
		);
		resumed.send(&NEW_KEY, &ping()).await;
		resumed.pump(Duration::from_millis(50)).await;
		assert_eq!(
			server.presence(),
			ClientPresence {
				generation: AuthorizationGeneration::new(2),
				attached: true,
				was_attached: true,
				..Default::default()
			}
		);

		let presence = server.presence.clone();
		server.cancel().await;
		assert!(!presence.borrow().attached, "a stopped control stream owns no client");
	}

	/// A client proves a new address with its launch key, and the connection,
	/// its input and its stream go on there. A copy of its request does not.
	#[tokio::test]
	async fn a_client_moves_to_the_address_it_proves() {
		use crate::session::stream::control::roaming::RoamingClient;
		let mut server = Server::start(60);
		let mut client = server.connect().await;
		client.send(&KEY, &ping()).await;
		assert!(server.presence().attached);
		while server.idr.try_recv().is_ok() {}
		server.authorization_tx.send_modify(|authorization| {
			authorization.require_session_id();
			authorization.record_media_encryption(true);
		});
		let generation = server.authorization_tx.borrow().generation();
		let address = |server: &Server| server.authorization_tx.borrow().client_ip();

		let bind = |ip: &'static str| tokio::net::UdpSocket::bind((ip, 0));
		let (moved, thief) = (bind("127.0.0.2").await.unwrap(), bind("127.0.0.9").await.unwrap());
		let mut answer = [0u8; 128];
		let within = Duration::from_millis(500);
		let mut roaming = RoamingClient::new(KEY);
		let probe = roaming.probe(7);
		moved.send_to(&probe, server.addr).await.unwrap();
		let (len, _) = tokio::time::timeout(within, moved.recv_from(&mut answer))
			.await
			.expect("a challenge")
			.unwrap();
		let challenge = roaming.challenge(&answer[..len], 7);
		assert_eq!(address(&server), CLIENT_IP, "a request alone moves nothing");

		let confirm = roaming.confirm(challenge);
		for datagram in [&probe, &confirm] {
			thief.send_to(datagram, server.addr).await.unwrap();
		}
		let stolen = tokio::time::timeout(Duration::from_millis(100), thief.recv_from(&mut answer)).await;
		assert!(stolen.is_err(), "copies get no answer");
		assert_eq!(address(&server), CLIENT_IP);

		let confirm = roaming.confirm(challenge);
		moved.send_to(&confirm, server.addr).await.unwrap();
		let mut migrated = false;
		let mut continued = false;
		let deadline = Instant::now() + Duration::from_secs(5);
		while !(migrated && continued) && Instant::now() < deadline {
			let Ok(received) = tokio::time::timeout(within, moved.recv_from(&mut answer)).await else {
				continue;
			};
			let datagram = &answer[..received.unwrap().0];
			if roaming.is_migrated(datagram, challenge) {
				migrated = true;
			} else {
				// ENet's own pings.
				continued = true;
			}
		}
		assert!(migrated && continued, "answered {migrated}, connection {continued}");
		assert_eq!(address(&server), Ipv4Addr::new(127, 0, 0, 2));
		assert_eq!(server.authorization_tx.borrow().generation(), generation);
		assert!(server.idr.try_recv().is_ok(), "a picture to start from");
		assert!(server.presence().attached);
		server.cancel().await;
	}

	/// Datagrams that only look like a roaming client's need no key. They must not
	/// keep a client that vanished attached.
	#[tokio::test]
	async fn a_flood_of_forged_requests_does_not_hold_a_silent_client() {
		let server = Server::start(SHORT_TIMEOUT);
		let mut client = server.connect().await;
		client.send(&KEY, &ping()).await;
		assert!(server.presence().attached);
		let anyone = tokio::net::UdpSocket::bind("127.0.0.9:0").await.unwrap();
		let mut forged = [0u8; 52];
		forged[..4].copy_from_slice(&[0x0f, 0xfe, 0x52, 0x4d]);
		let deadline = Instant::now() + timeouts(6.0);
		while server.presence().attached && Instant::now() < deadline {
			anyone.send_to(&forged, server.addr).await.unwrap();
			// ENet answers, but the client says nothing.
			client.pump(Duration::from_millis(5)).await;
		}
		assert!(!server.presence().attached);
		server.cancel().await;
	}

	/// A client that vanishes without an ENet disconnect (crash, suspend,
	/// network loss) is detached once its liveness deadline passes: input is
	/// released, media paused, feedback retired and the transport closed,
	/// while the worker and session stay alive and resumable.
	#[tokio::test]
	async fn silent_peer_is_detached_without_stopping_the_session() {
		let mut server = Server::start(SHORT_TIMEOUT);
		let mut client = server.connect().await;
		client.send(&KEY, &key_down_a()).await;
		client.send(&KEY, &start_b()).await;
		client.keep_alive(&KEY, timeouts(1.5)).await;
		assert_eq!(client.hdr_messages(&KEY), 1);
		assert_eq!(server.pauses(), (0, 0), "a pinging peer is not detached");
		assert!(server.resets().is_empty());

		// The client stops servicing its connection entirely.
		tokio::time::sleep(timeouts(2.0)).await;
		assert_eq!(server.resets(), vec![vec![30]], "held key released");
		assert_eq!(server.pauses(), (1, 1), "media to the old endpoints paused");
		server.assert_alive("peer timeout is a detach, not a session stop");

		// Feedback no longer reaches it, its transport was closed, and its
		// late messages neither reattach it nor act.
		server.hdr_tx.send_replace(HdrModeState::new(true));
		client.send(&KEY, &ping()).await;
		client.send(&KEY, &request_idr()).await;
		client.pump_until_disconnected(Duration::from_secs(5)).await;
		assert!(client.disconnected, "stale peer is disconnected");
		assert_eq!(client.hdr_messages(&KEY), 1, "no feedback to the retired peer");
		assert_eq!(server.idrs(), 0);

		tokio::time::sleep(timeouts(3.0)).await;
		server.assert_alive("detached session survives several timeouts");
		assert_eq!(server.pauses(), (1, 1), "the timeout does not repeat without a peer");
		assert_eq!(server.resets().len(), 1);

		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut resumed = server.connect().await;
		resumed.send(&NEW_KEY, &start_b()).await;
		resumed.send(&NEW_KEY, &request_idr()).await;
		resumed.pump(Duration::from_millis(50)).await;
		assert_eq!(server.idrs(), 1, "the retained session resumes");
		assert!(resumed.hdr_messages(&NEW_KEY) >= 1, "feedback reaches the new peer");
		server.cancel().await;
	}

	/// A previous peer's resume replacement, original deadline and late
	/// disconnect cannot reset, pause, detach or take feedback from the peer
	/// that replaced it; that peer is detached only by its own deadline.
	#[tokio::test]
	async fn stale_peer_cannot_detach_its_replacement() {
		let mut server = Server::start(SHORT_TIMEOUT);
		let mut old = server.connect().await;
		old.send(&KEY, &key_down_a()).await;
		assert_eq!(server.presses(), 1);

		// `/resume` before the old peer's deadline. The generation change
		// releases its key; the resume's ANNOUNCE pauses media, not control.
		server.resume(AuthorizationGeneration::new(2), NEW_KEY);
		let mut new = server.connect().await;
		new.send(&NEW_KEY, &key_down_a()).await;
		new.send(&NEW_KEY, &start_b()).await;
		assert_eq!(server.presses(), 1);
		assert_eq!(server.resets(), vec![vec![30]]);

		// The old deadline passes, then the old transport disconnects late.
		new.keep_alive(&NEW_KEY, timeouts(1.5)).await;
		// Bounded below `new`'s own liveness deadline, which is not serviced here.
		old.pump_until_disconnected(timeouts(0.5)).await;
		assert!(old.disconnected, "replaced peer is disconnected");
		old.send(&KEY, &ping()).await;
		new.keep_alive(&NEW_KEY, timeouts(1.5)).await;

		server.assert_alive("stale events never stop the session");
		assert_eq!(server.pauses(), (0, 0), "stale events never pause the replacement");
		assert_eq!(
			server.resets(),
			vec![vec![30]],
			"the replacement's held key is untouched"
		);
		new.send(&NEW_KEY, &request_idr()).await;
		assert_eq!(server.idrs(), 1, "the replacement is still the active peer");
		server.hdr_tx.send_replace(HdrModeState::new(true));
		new.pump(Duration::from_millis(100)).await;
		assert_eq!(new.hdr_messages(&NEW_KEY), 2, "the replacement keeps its feedback");
		assert_eq!(old.hdr_messages(&KEY), 0);

		// The replacement falling silent is detached by its own deadline.
		tokio::time::sleep(timeouts(2.0)).await;
		assert_eq!(server.pauses(), (1, 1));
		assert_eq!(server.resets(), vec![vec![30], vec![30]]);
		server.assert_alive("replacement timeout is a detach");
		server.cancel().await;
	}

	/// Supervision is not weakened: a detach that cannot complete because a
	/// session subsystem has died ends the worker, which stops the session
	/// with `ControlStreamStopped` for the manager's watchdog to tear down.
	#[tokio::test]
	async fn failed_detach_stops_the_session_as_a_control_failure() {
		let server = Server::start_with(SHORT_TIMEOUT, false);
		let mut client = server.connect().await;
		client.send(&KEY, &request_idr()).await;
		client.disconnect().await;
		let reason = tokio::time::timeout(Duration::from_secs(5), server.stop.wait_shutdown_triggered())
			.await
			.expect("the control worker exits");
		assert_eq!(reason, SessionShutdownReason::ControlStreamStopped);
		tokio::time::timeout(Duration::from_secs(5), server.stop.wait_shutdown_complete())
			.await
			.expect("the control worker completes");
	}
}

#[test]
fn parses_sunshine_frame_fec_status_in_network_byte_order() {
	let mut packet = vec![0u8; 28];
	packet[0..2].copy_from_slice(&(ControlMessageType::FrameFecStatus as u16).to_le_bytes());
	packet[2..4].copy_from_slice(&24u16.to_le_bytes());
	packet[4..8].copy_from_slice(&42u32.to_be_bytes());
	packet[8..10].copy_from_slice(&500u16.to_be_bytes());
	packet[10..12].copy_from_slice(&497u16.to_be_bytes());
	packet[12..14].copy_from_slice(&3u16.to_be_bytes());
	packet[14..16].copy_from_slice(&100u16.to_be_bytes());
	packet[16..18].copy_from_slice(&20u16.to_be_bytes());
	packet[18..20].copy_from_slice(&98u16.to_be_bytes());
	packet[20..22].copy_from_slice(&18u16.to_be_bytes());
	packet[22] = 20;
	packet[23] = 1;
	packet[24] = 2;

	let ControlMessage::FrameFecStatus(status) = ControlMessage::from_bytes(&packet).unwrap() else {
		panic!("wrong control message type");
	};
	assert_eq!(status.frame_index, 42);
	assert_eq!(status.highest_received_sequence_number, 500);
	assert_eq!(status.next_contiguous_sequence_number, 497);
	assert_eq!(status.missing_packets_before_highest, 3);
	assert_eq!(status.total_data_packets, 100);
	assert_eq!(status.total_parity_packets, 20);
	assert_eq!(status.received_data_packets, 98);
	assert_eq!(status.received_parity_packets, 18);
	assert_eq!(status.fec_percentage, 20);
	assert_eq!(status.block_index, 1);
	assert_eq!(status.block_count, 2);
}
