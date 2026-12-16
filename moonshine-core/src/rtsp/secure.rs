//! Sunshine/Moonlight encrypted RTSP framing. The wire header is a big-endian
//! flagged ciphertext length, big-endian sequence number, and 16-byte GCM tag.
//! Nonces encode the same sequence little-endian, followed by six zero bytes
//! and CR (client) or HR (host). This is not TLS and must not be auto-detected:
//! the authenticated HTTPS launch/resume selected the transport for this epoch.
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::crypto;
use crate::session::keys::ActiveKeys;

use super::framing::{MAX_RTSP_BODY_BYTES, MAX_RTSP_HEADER_BYTES, RtspRequestError, RtspRequestFramer};

const ENCRYPTED: u32 = 0x8000_0000;
const HEADER_BYTES: usize = 24;
const MAX_PAYLOAD: usize = MAX_RTSP_HEADER_BYTES + MAX_RTSP_BODY_BYTES;

fn nonce(sequence: u32, direction: u8) -> [u8; 12] {
	let mut iv = [0; 12];
	iv[..4].copy_from_slice(&sequence.to_le_bytes());
	iv[10] = direction;
	iv[11] = b'R';
	iv
}

fn io_error(error: std::io::Error) -> RtspRequestError {
	RtspRequestError::Io(error.kind())
}

pub(super) async fn read<R: AsyncRead + Unpin>(reader: &mut R, keys: &ActiveKeys) -> Result<Vec<u8>, RtspRequestError> {
	let mut header = [0; HEADER_BYTES];
	reader.read_exact(&mut header).await.map_err(io_error)?;
	let type_and_len = u32::from_be_bytes(header[..4].try_into().unwrap());
	let len = (type_and_len & !ENCRYPTED) as usize;
	if type_and_len & ENCRYPTED == 0 || len == 0 || len > MAX_PAYLOAD {
		return Err(RtspRequestError::InvalidEncryptedFrame);
	}
	let sequence = u32::from_be_bytes(header[4..8].try_into().unwrap());
	if sequence == 0 {
		return Err(RtspRequestError::InvalidEncryptedFrame);
	}
	let mut ciphertext = vec![0; len];
	reader.read_exact(&mut ciphertext).await.map_err(io_error)?;
	let plaintext = crypto::decrypt(&ciphertext, keys.key().as_bytes(), &nonce(sequence, b'C'), &header[8..])
		.map_err(|_| RtspRequestError::AuthenticationFailed)?;

	// Authenticate before advancing the replay watermark. Retain the same
	// bounded plaintext parser and require exactly one complete RTSP request.
	keys.material()
		.nonces()
		.rtsp_client
		.accept(u64::from(sequence))
		.map_err(|_| RtspRequestError::Replay)?;
	let expected = plaintext.len();
	let request = RtspRequestFramer::default()
		.push(&plaintext)?
		.ok_or(RtspRequestError::Incomplete)?;
	if request.len() != expected {
		return Err(RtspRequestError::InvalidEncryptedFrame);
	}
	Ok(request)
}

pub(super) fn seal(plaintext: &[u8], keys: &ActiveKeys) -> Result<Vec<u8>, RtspRequestError> {
	if plaintext.is_empty() || plaintext.len() > MAX_PAYLOAD {
		return Err(RtspRequestError::InvalidEncryptedFrame);
	}
	// Never reset this sequence on a reconnect, concurrent request or a key-ID
	// change. The existing key ledger owns it for the AES key bytes.
	let sequence = keys
		.material()
		.nonces()
		.rtsp_host
		.reserve(1)
		.map_err(|_| RtspRequestError::NonceExhausted)?;
	let sequence = u32::try_from(sequence).map_err(|_| RtspRequestError::NonceExhausted)?;
	seal_with_sequence(plaintext, keys.key().as_bytes(), sequence, b'H')
}

fn seal_with_sequence(plaintext: &[u8], key: &[u8], sequence: u32, direction: u8) -> Result<Vec<u8>, RtspRequestError> {
	let mut tag = [0; 16];
	let ciphertext = crypto::encrypt(plaintext, key, &nonce(sequence, direction), &mut tag)
		.map_err(|_| RtspRequestError::AuthenticationFailed)?;
	let mut frame = Vec::with_capacity(HEADER_BYTES + ciphertext.len());
	frame.extend_from_slice(&(ENCRYPTED | ciphertext.len() as u32).to_be_bytes());
	frame.extend_from_slice(&sequence.to_be_bytes());
	frame.extend_from_slice(&tag);
	frame.extend_from_slice(&ciphertext);
	Ok(frame)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::keys::KeyLedger;
	use crate::session::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};

	const REQUEST: &[u8] = b"OPTIONS rtsp://127.0.0.1:48010 RTSP/1.0\r\nCSeq: 1\r\n\r\n";
	const RESPONSE: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n";
	// Independent AES-GCM fixtures generated with Python cryptography's AESGCM
	// and Moonlight's header and nonce byte order, not with the Rust helpers.
	const CLIENT_FRAME: &str = "8000003400000001dc7dbfad3c27f203ca6c4bed0376a5df6fd04d0dd889165134c4e32bb5d68e37d122f997d19162460767d3217c3b50fa05f83b090d7dd3c991cad78a0b7076e7b03fe50b";
	const HOST_FRAME: &str =
		"8000001c000000012ebaeab3df404fe904bad5e31d76406cee677ad09b6c79b314a0b9963a43e60a289e075a7549d4e2005857ed";

	fn key_data() -> SessionKeyData {
		SessionKeyData::new(RemoteInputKey::from_bytes([0x11; 16]), RemoteInputKeyId::new(1))
	}

	#[tokio::test]
	async fn independent_wire_vectors_and_replay_rejection() {
		let mut ledger = KeyLedger::default();
		let data = key_data().with_rtsp_encryption(true);
		ledger.reserve_rtsp_key(&data).unwrap();
		let keys = ledger.publish(data);
		let client_frame = hex::decode(CLIENT_FRAME).unwrap();
		assert_eq!(read(&mut client_frame.as_slice(), &keys).await.unwrap(), REQUEST);
		assert_eq!(hex::encode(seal(RESPONSE, &keys).unwrap()), HOST_FRAME);
		assert_eq!(
			read(&mut client_frame.as_slice(), &keys).await,
			Err(RtspRequestError::Replay)
		);
		// A second handshake cannot reserve or publish the same key, even
		// before eviction. Replies within the admitted handshake stay monotonic.
		let reused = key_data().with_rtsp_encryption(true);
		assert!(ledger.reserve_rtsp_key(&reused).is_err());
		assert!(ledger.publish_admitted(reused).is_err());
		assert_eq!(&seal(RESPONSE, &keys).unwrap()[4..8], &2u32.to_be_bytes());
	}

	#[tokio::test]
	async fn invalid_tags_do_not_advance_the_replay_watermark() {
		let keys = KeyLedger::default().publish(key_data());
		let mut invalid = hex::decode(CLIENT_FRAME).unwrap();
		invalid[8] ^= 1;
		assert_eq!(
			read(&mut invalid.as_slice(), &keys).await,
			Err(RtspRequestError::AuthenticationFailed)
		);
		let valid = hex::decode(CLIENT_FRAME).unwrap();
		assert_eq!(read(&mut valid.as_slice(), &keys).await.unwrap(), REQUEST);
		let wrong_direction = hex::decode(HOST_FRAME).unwrap();
		assert_eq!(
			read(&mut wrong_direction.as_slice(), &keys).await,
			Err(RtspRequestError::AuthenticationFailed)
		);
	}

	#[tokio::test]
	async fn plaintext_oversized_truncated_and_multiple_requests_are_rejected() {
		let keys = KeyLedger::default().publish(key_data());
		let mut plaintext = REQUEST;
		assert_eq!(
			read(&mut plaintext, &keys).await,
			Err(RtspRequestError::InvalidEncryptedFrame)
		);
		let mut header = [0; HEADER_BYTES];
		header[..4].copy_from_slice(&(ENCRYPTED | (MAX_PAYLOAD as u32 + 1)).to_be_bytes());
		assert_eq!(
			read(&mut header.as_slice(), &keys).await,
			Err(RtspRequestError::InvalidEncryptedFrame)
		);
		let valid = hex::decode(CLIENT_FRAME).unwrap();
		assert!(read(&mut &valid[..valid.len() - 1], &keys).await.is_err());
		let two = [REQUEST, REQUEST].concat();
		let frame = seal_with_sequence(&two, keys.key().as_bytes(), 2, b'C').unwrap();
		assert_eq!(
			read(&mut frame.as_slice(), &keys).await,
			Err(RtspRequestError::InvalidEncryptedFrame)
		);
	}

	#[tokio::test]
	async fn encrypted_listener_accepts_only_authenticated_requests() {
		use crate::ingress::Ingress;
		use crate::rtsp::{MAX_RTSP_CONNECTIONS, RtspLimits, RtspServer};
		use crate::session::manager::SessionManager;
		use crate::session::stream::encryption::EncryptionPolicy;
		use async_shutdown::ShutdownManager;
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		use tokio::net::{TcpListener, TcpStream};

		let shutdown = ShutdownManager::new();
		let manager = SessionManager::for_test(shutdown.clone());
		manager
			.authorize_encrypted_rtsp_for_test("127.0.0.1".parse().unwrap(), key_data())
			.await;
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let mut server = RtspServer::for_test(manager, RtspLimits::default());
		server.encryption_policy = EncryptionPolicy::new(2, 2);
		let ingress = Ingress::new("rtsp-encrypted-test", MAX_RTSP_CONNECTIONS, shutdown.clone());
		let cancel = shutdown.clone();
		tokio::spawn(async move { cancel.wrap_cancel(server.serve_listener(listener, ingress)).await });

		async fn exchange(address: std::net::SocketAddr, request: &[u8]) -> Vec<u8> {
			let mut stream = TcpStream::connect(address).await.unwrap();
			stream.write_all(request).await.unwrap();
			let mut response = Vec::new();
			let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read_to_end(&mut response))
				.await
				.unwrap();
			response
		}

		let frame = hex::decode(CLIENT_FRAME).unwrap();
		let response = exchange(address, &frame).await;
		assert!(response.len() > HEADER_BYTES);
		assert_eq!(&response[4..8], &1u32.to_be_bytes());
		let decoded = crypto::decrypt(
			&response[HEADER_BYTES..],
			&[0x11; 16],
			&nonce(1, b'H'),
			&response[8..HEADER_BYTES],
		)
		.unwrap();
		assert!(decoded.starts_with(b"RTSP/1.0 200 "));
		assert!(exchange(address, REQUEST).await.is_empty());
		assert!(exchange(address, &frame).await.is_empty());
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}
}
