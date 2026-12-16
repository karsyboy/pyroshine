//! AES-GCM envelope of the control stream.

#[cfg(test)]
use crate::crypto::{decrypt, encrypt};
use crate::session::keys::ActiveKeys;
use aes_gcm::{
	Aes128Gcm, Key,
	aead::{AeadInOut, KeyInit, Nonce, Tag},
};

use super::protocol::{CONTROL_HEADER_LENGTH, ControlMessageType};

pub(super) const ENCRYPTION_TAG_LENGTH: usize = 16;

/// AES-GCM nonce of a control message: little-endian sequence number, then a
/// direction marker (`'C'` client-originated, `'H'` host-originated) and `'C'`
/// for the control stream, so neither direction can reuse the other's nonce.
pub(super) fn control_nonce(sequence_number: u32, origin: u8) -> [u8; 12] {
	let mut nonce = [0u8; 12];
	nonce[0..4].copy_from_slice(&sequence_number.to_le_bytes());
	nonce[10] = origin;
	nonce[11] = b'C';
	nonce
}

/// The AES-128-GCM cipher and scratch buffers of one control stream loop, so
/// input and feedback packets neither expand the key nor allocate.
/// Re-keyed when the authorization generation changes.
pub(in crate::session::stream) struct ControlCipher {
	generation: u64,
	cipher: Box<Aes128Gcm>,
	pub(super) rx_buf: Vec<u8>,
	pub(super) tx_buf: Vec<u8>,
}

impl ControlCipher {
	pub(super) fn from_keys(keys: &ActiveKeys) -> Self {
		let material = keys.material();
		Self {
			generation: material.generation(),
			cipher: Box::new(Aes128Gcm::new(&Key::<Aes128Gcm>::from(*material.key().as_bytes()))),
			rx_buf: Vec::with_capacity(256),
			tx_buf: Vec::with_capacity(256),
		}
	}

	pub(super) fn sync(&mut self, keys: &ActiveKeys) {
		let material = keys.material();
		if material.generation() != self.generation {
			self.generation = material.generation();
			*self.cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(*material.key().as_bytes()));
		}
	}

	pub(in crate::session::stream) fn decrypt_client(
		&mut self,
		sequence_number: u32,
		tag: &[u8; 16],
		ciphertext: &[u8],
	) -> Result<&[u8], ()> {
		self.rx_buf.clear();
		self.rx_buf.extend_from_slice(ciphertext);
		let nonce = Nonce::<Aes128Gcm>::from(control_nonce(sequence_number, b'C'));
		let tag: &Tag<Aes128Gcm> = tag.into();
		self.cipher
			.decrypt_inout_detached(&nonce, b"", self.rx_buf.as_mut_slice().into(), tag)
			.map_err(|_| ())?;
		Ok(&self.rx_buf)
	}

	pub(super) fn encrypt_host(&mut self, sequence_number: u32, payload: &[u8]) -> Result<&[u8], ()> {
		if payload.is_empty() {
			tracing::warn!("Failed to encrypt control data.");
			return Err(());
		}
		let length = u16::try_from(4 + ENCRYPTION_TAG_LENGTH + payload.len())
			.map_err(|_| tracing::warn!("Control message is too large to encrypt"))?;
		let payload_offset = CONTROL_HEADER_LENGTH + 4 + ENCRYPTION_TAG_LENGTH;
		self.tx_buf.clear();
		self.tx_buf.reserve(payload_offset + payload.len());
		self.tx_buf
			.extend_from_slice(&(ControlMessageType::Encrypted as u16).to_le_bytes());
		self.tx_buf.extend_from_slice(&length.to_le_bytes());
		self.tx_buf.extend_from_slice(&sequence_number.to_le_bytes());
		self.tx_buf.extend_from_slice(&[0u8; ENCRYPTION_TAG_LENGTH]);
		self.tx_buf.extend_from_slice(payload);

		let nonce = Nonce::<Aes128Gcm>::from(control_nonce(sequence_number, b'H'));
		let tag = self
			.cipher
			.encrypt_inout_detached(&nonce, b"", (&mut self.tx_buf[payload_offset..]).into())
			.map_err(|e| tracing::warn!("Failed to encrypt control data: {e}"))?;
		self.tx_buf[CONTROL_HEADER_LENGTH + 4..payload_offset].copy_from_slice(&tag);
		Ok(&self.tx_buf)
	}
}

/// Authenticate and decrypt a client-originated control envelope.
#[cfg(test)]
pub(super) fn decrypt_control(
	key: &[u8],
	sequence_number: u32,
	tag: &[u8; 16],
	ciphertext: &[u8],
) -> Result<Vec<u8>, ()> {
	// Check before the AES-GCM key conversion, which panics on other lengths.
	if key.len() != 16 {
		return Err(());
	}
	decrypt(ciphertext, key, &control_nonce(sequence_number, b'C'), tag).map_err(|_| ())
}

#[cfg(test)]
fn encode_control_envelope(key: &[u8], sequence_number: u32, origin: u8, payload: &[u8]) -> Result<Vec<u8>, ()> {
	if key.len() != 16 {
		tracing::warn!("Key length has {} bytes, but expected {} bytes.", key.len(), 16);
		return Err(());
	}

	let mut tag = [0u8; ENCRYPTION_TAG_LENGTH];
	let ciphertext = encrypt(payload, key, &control_nonce(sequence_number, origin), &mut tag)
		.map_err(|e| tracing::warn!("Failed to encrypt control data: {e}"))?;
	if ciphertext.is_empty() {
		tracing::warn!("Failed to encrypt control data.");
		return Err(());
	}
	let length = u16::try_from(4 + ENCRYPTION_TAG_LENGTH + ciphertext.len())
		.map_err(|_| tracing::warn!("Control message is too large to encrypt"))?;

	let mut buffer = Vec::with_capacity(CONTROL_HEADER_LENGTH + usize::from(length));
	buffer.extend((ControlMessageType::Encrypted as u16).to_le_bytes());
	buffer.extend(length.to_le_bytes());
	buffer.extend(sequence_number.to_le_bytes());
	buffer.extend(tag);
	buffer.extend(ciphertext);
	Ok(buffer)
}

/// Encrypt a host-originated control message.
#[cfg(test)]
pub(super) fn encode_control(key: &[u8], sequence_number: u32, payload: &[u8]) -> Result<Vec<u8>, ()> {
	encode_control_envelope(key, sequence_number, b'H', payload)
}

/// Build a plaintext V2 control message (test fixtures).
#[cfg(test)]
pub(super) fn plaintext_control(message_type: u16, body: &[u8]) -> Vec<u8> {
	let mut message = message_type.to_le_bytes().to_vec();
	message.extend((body.len() as u16).to_le_bytes());
	message.extend(body);
	message
}

/// Encrypt a control message as a Moonlight client does (test fixtures).
#[cfg(test)]
pub(super) fn encode_client_control(key: &[u8], sequence_number: u32, payload: &[u8]) -> Vec<u8> {
	encode_control_envelope(key, sequence_number, b'C', payload).unwrap()
}
