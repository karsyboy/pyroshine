use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aes_gcm::{
	Aes128Gcm, Key,
	aead::{AeadInOut, KeyInit, Nonce, Tag},
};
use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode, PeerState};

use self::input::gamepad::GamepadConfig;
use self::{feedback::FeedbackCommand, input::InputHandler};
#[cfg(test)]
use crate::crypto::{decrypt, encrypt};
use crate::session::SessionContext;
use crate::session::browser::{BrowserCommand, BrowserEndpoint, BrowserEvent};
use crate::session::capture::frame::{Hdr10Metadata, HdrModeState};
use crate::session::capture::input::CaptureInputEvent;
use crate::session::keys::ActiveKeys;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;
use crate::session::status::ClientPresence;
use crate::session::stream::audio::AudioStartHandle;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::transport::fec::FrameFecStatus;
use crate::session::{AuthorizationReceiver, SessionKeysReceiver};

mod feedback;
pub(crate) mod input;
mod peers;

use self::peers::ControlPeers;

/// Configuration for the control stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlStreamConfig {
	/// Port to use for streaming control data.
	pub port: u16,

	/// Configuration for gamepad input remapping (e.g. hold-to-Home).
	pub gamepad: GamepadConfig,
}

impl Default for ControlStreamConfig {
	fn default() -> Self {
		Self {
			port: 47999,
			gamepad: GamepadConfig::default(),
		}
	}
}

const ENCRYPTION_TAG_LENGTH: usize = 16;
/// Control message header: little-endian type and body length.
const CONTROL_HEADER_LENGTH: usize = 4;
/// Encrypted envelope body: sequence number, tag and an encrypted message header.
const MINIMUM_ENCRYPTED_BODY_LENGTH: usize = 4 + ENCRYPTION_TAG_LENGTH + CONTROL_HEADER_LENGTH;

#[repr(u16)]
enum ControlMessageType {
	Encrypted = 0x0001,
	TerminationExtended = 0x0109,
	RumbleData = 0x010b,
	HdrMode = 0x010e,
	Ping = 0x0200,
	LossStats = 0x0201,
	FrameStats = 0x0204,
	InputData = 0x0206,
	RequestIdrFrame = 0x0302,
	InvalidateReferenceFrames = 0x0301,
	StartB = 0x0307,
	RumbleTriggers = 0x5500,
	SetMotionEvent = 0x5501,
	FrameFecStatus = 0x5502,
	SetTriggerEffect = 0x5503,
}

impl TryFrom<u16> for ControlMessageType {
	type Error = ();

	fn try_from(v: u16) -> Result<Self, Self::Error> {
		match v {
			x if x == Self::Encrypted as u16 => Ok(Self::Encrypted),
			x if x == Self::TerminationExtended as u16 => Ok(Self::TerminationExtended),
			x if x == Self::RumbleData as u16 => Ok(Self::RumbleData),
			x if x == Self::HdrMode as u16 => Ok(Self::HdrMode),
			x if x == Self::Ping as u16 => Ok(Self::Ping),
			x if x == Self::LossStats as u16 => Ok(Self::LossStats),
			x if x == Self::FrameStats as u16 => Ok(Self::FrameStats),
			x if x == Self::InputData as u16 => Ok(Self::InputData),
			x if x == Self::RequestIdrFrame as u16 => Ok(Self::RequestIdrFrame),
			x if x == Self::InvalidateReferenceFrames as u16 => Ok(Self::InvalidateReferenceFrames),
			x if x == Self::StartB as u16 => Ok(Self::StartB),
			x if x == Self::RumbleTriggers as u16 => Ok(Self::RumbleTriggers),
			x if x == Self::SetMotionEvent as u16 => Ok(Self::SetMotionEvent),
			x if x == Self::FrameFecStatus as u16 => Ok(Self::FrameFecStatus),
			x if x == Self::SetTriggerEffect as u16 => Ok(Self::SetTriggerEffect),
			_ => Err(()),
		}
	}
}

/// Why bytes are not a well-formed control message. Parsing is total: every
/// byte sequence yields a message or one of these errors, never a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ControlParseError {
	/// Fewer bytes than the message type's fixed layout requires.
	Truncated { needed: usize, actual: usize },
	/// A declared length disagrees with the bytes present.
	LengthMismatch { declared: usize, actual: usize },
	/// An encrypted envelope inside a decrypted envelope. Envelopes are client
	/// data, not an internal invariant, so this is a protocol error.
	NestedEncryption,
}

#[derive(Debug)]
enum ControlMessage<'a> {
	Encrypted {
		sequence_number: u32,
		tag: [u8; ENCRYPTION_TAG_LENGTH],
		ciphertext: &'a [u8],
	},
	TerminationExtended,
	RumbleData,
	HdrMode,
	Ping,
	LossStats,
	FrameStats,
	InputData(&'a [u8]),
	RequestIdrFrame,
	InvalidateReferenceFrames {
		first: u32,
		last: u32,
	},
	StartB,
	RumbleTriggers,
	SetMotionEvent,
	FrameFecStatus(FrameFecStatus),
	SetTriggerEffect,
	/// A type this server does not implement. Newer clients may send extension
	/// messages; they are ignored rather than treated as errors.
	Unknown(u16),
}

/// Read `N` bytes at `offset`, or report the length the layout needs.
fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], ControlParseError> {
	bytes
		.get(offset..offset + N)
		.and_then(|field| field.try_into().ok())
		.ok_or(ControlParseError::Truncated {
			needed: offset + N,
			actual: bytes.len(),
		})
}

fn require_body(body: &[u8], needed: usize) -> Result<(), ControlParseError> {
	if body.len() < needed {
		return Err(ControlParseError::Truncated {
			needed: CONTROL_HEADER_LENGTH + needed,
			actual: CONTROL_HEADER_LENGTH + body.len(),
		});
	}
	Ok(())
}

impl<'a> ControlMessage<'a> {
	/// Parse one control message (V2 framing: type, length, body).
	fn from_bytes(buffer: &'a [u8]) -> Result<Self, ControlParseError> {
		let message_type = u16::from_le_bytes(field(buffer, 0)?);
		let length = usize::from(u16::from_le_bytes(field(buffer, 2)?));
		let body = &buffer[CONTROL_HEADER_LENGTH..];
		if length != body.len() {
			return Err(ControlParseError::LengthMismatch {
				declared: length,
				actual: body.len(),
			});
		}

		let Ok(message_type) = ControlMessageType::try_from(message_type) else {
			return Ok(Self::Unknown(message_type));
		};
		match message_type {
			ControlMessageType::Encrypted => {
				require_body(body, MINIMUM_ENCRYPTED_BODY_LENGTH)?;
				Ok(Self::Encrypted {
					sequence_number: u32::from_le_bytes(field(buffer, CONTROL_HEADER_LENGTH)?),
					tag: field(buffer, CONTROL_HEADER_LENGTH + 4)?,
					ciphertext: &body[4 + ENCRYPTION_TAG_LENGTH..],
				})
			},
			ControlMessageType::Ping => Ok(Self::Ping),
			ControlMessageType::TerminationExtended => Ok(Self::TerminationExtended),
			ControlMessageType::RumbleData => Ok(Self::RumbleData),
			ControlMessageType::LossStats => Ok(Self::LossStats),
			ControlMessageType::FrameStats => Ok(Self::FrameStats),
			ControlMessageType::InputData => {
				// Big-endian length of the input event, excluding the length itself.
				let length = u32::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH)?) as usize;
				let event = &body[4..];
				if length != event.len() {
					return Err(ControlParseError::LengthMismatch {
						declared: length,
						actual: event.len(),
					});
				}
				Ok(Self::InputData(event))
			},
			ControlMessageType::InvalidateReferenceFrames => {
				// Body, little-endian: firstFrameIndex(4), reserved1(4),
				// lastFrameIndex(4), reserved2[3](12). The client asks the host
				// to stop referencing frames in [first, last]. If the body is
				// malformed, invalidate from frame 0 so the encoder safely falls
				// back to a full IDR.
				let (first, last) = match (
					field::<4>(buffer, CONTROL_HEADER_LENGTH),
					field::<4>(buffer, CONTROL_HEADER_LENGTH + 8),
				) {
					(Ok(first), Ok(last)) => (u32::from_le_bytes(first), u32::from_le_bytes(last)),
					_ => (0, u32::MAX),
				};
				Ok(Self::InvalidateReferenceFrames { first, last })
			},
			ControlMessageType::RequestIdrFrame => Ok(Self::RequestIdrFrame),
			ControlMessageType::StartB => Ok(Self::StartB),
			ControlMessageType::HdrMode => Ok(Self::HdrMode),
			ControlMessageType::RumbleTriggers => Ok(Self::RumbleTriggers),
			ControlMessageType::SetMotionEvent => Ok(Self::SetMotionEvent),
			ControlMessageType::FrameFecStatus => {
				// Moonlight sends the packed structure in network byte order. The
				// C structure may include trailing padding, which is intentionally
				// ignored here.
				require_body(body, 21)?;
				Ok(Self::FrameFecStatus(FrameFecStatus {
					frame_index: u32::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH)?),
					highest_received_sequence_number: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 4)?),
					next_contiguous_sequence_number: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 6)?),
					missing_packets_before_highest: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 8)?),
					total_data_packets: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 10)?),
					total_parity_packets: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 12)?),
					received_data_packets: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 14)?),
					received_parity_packets: u16::from_be_bytes(field(buffer, CONTROL_HEADER_LENGTH + 16)?),
					fec_percentage: body[18],
					block_index: body[19],
					block_count: body[20],
					..Default::default()
				}))
			},
			ControlMessageType::SetTriggerEffect => Ok(Self::SetTriggerEffect),
		}
	}

	/// Parse the plaintext of an authenticated envelope.
	fn from_decrypted(buffer: &'a [u8]) -> Result<Self, ControlParseError> {
		match Self::from_bytes(buffer)? {
			Self::Encrypted { .. } => Err(ControlParseError::NestedEncryption),
			message => Ok(message),
		}
	}
}

/// AES-GCM nonce of a control message: little-endian sequence number, then a
/// direction marker (`'C'` client-originated, `'H'` host-originated) and `'C'`
/// for the control stream, so neither direction can reuse the other's nonce.
fn control_nonce(sequence_number: u32, origin: u8) -> [u8; 12] {
	let mut nonce = [0u8; 12];
	nonce[0..4].copy_from_slice(&sequence_number.to_le_bytes());
	nonce[10] = origin;
	nonce[11] = b'C';
	nonce
}

/// The AES-128-GCM cipher and scratch buffers of one control stream loop, so
/// input and feedback packets neither expand the key nor allocate.
/// Re-keyed when the authorization generation changes.
pub(super) struct ControlCipher {
	generation: u64,
	cipher: Box<Aes128Gcm>,
	rx_buf: Vec<u8>,
	tx_buf: Vec<u8>,
}

impl ControlCipher {
	fn from_keys(keys: &ActiveKeys) -> Self {
		let material = keys.material();
		Self {
			generation: material.generation(),
			cipher: Box::new(Aes128Gcm::new(&Key::<Aes128Gcm>::from(*material.key().as_bytes()))),
			rx_buf: Vec::with_capacity(256),
			tx_buf: Vec::with_capacity(256),
		}
	}

	fn sync(&mut self, keys: &ActiveKeys) {
		let material = keys.material();
		if material.generation() != self.generation {
			self.generation = material.generation();
			*self.cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(*material.key().as_bytes()));
		}
	}

	pub(super) fn decrypt_client(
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

	fn encrypt_host(&mut self, sequence_number: u32, payload: &[u8]) -> Result<&[u8], ()> {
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
fn decrypt_control(key: &[u8], sequence_number: u32, tag: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, ()> {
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
fn encode_control(key: &[u8], sequence_number: u32, payload: &[u8]) -> Result<Vec<u8>, ()> {
	encode_control_envelope(key, sequence_number, b'H', payload)
}

/// Build a plaintext V2 control message (test fixtures).
#[cfg(test)]
fn plaintext_control(message_type: u16, body: &[u8]) -> Vec<u8> {
	let mut message = message_type.to_le_bytes().to_vec();
	message.extend((body.len() as u16).to_le_bytes());
	message.extend(body);
	message
}

/// Encrypt a control message as a Moonlight client does (test fixtures).
#[cfg(test)]
fn encode_client_control(key: &[u8], sequence_number: u32, payload: &[u8]) -> Vec<u8> {
	encode_control_envelope(key, sequence_number, b'C', payload).unwrap()
}

/// Context passed to the control stream from Session.
#[derive(Clone)]
pub(crate) struct ControlStreamContext {
	pub keys_rx: SessionKeysReceiver,
	/// Authorized client and generation; peers are bound to it (see `peers`).
	pub authorization_rx: AuthorizationReceiver,
	/// Where active-peer ownership is reported for session status.
	pub presence: Arc<watch::Sender<ClientPresence>>,
}

impl ControlStreamContext {
	/// Create the control stream's key context. HDR state is delivered through
	/// the live metadata watch so it can change between reconnect epochs.
	pub fn new(
		ctx: &SessionContext,
		authorization_rx: AuthorizationReceiver,
		presence: Arc<watch::Sender<ClientPresence>>,
	) -> Self {
		Self {
			keys_rx: ctx.keys.clone_rx().expect("session keys not initialized"),
			authorization_rx,
			presence,
		}
	}
}

/// Report active-peer ownership to session status. Only a change publishes;
/// otherwise this is a few integer comparisons per service pass, and nothing
/// waits on the receiver.
fn publish_presence(
	tx: &watch::Sender<ClientPresence>,
	peers: &ControlPeers,
	browser: &Option<BrowserControl>,
	last: &mut ClientPresence,
) {
	let generation = peers.generation();
	let attached = peers.active().is_some() || browser.is_some();
	let was_attached = attached || (generation == last.generation && last.was_attached);
	let next = ClientPresence {
		generation,
		attached,
		was_attached,
	};
	if next != *last {
		*last = next;
		tx.send_replace(next);
	}
}

pub(crate) struct ControlStream {
	stop: ShutdownManager<SessionShutdownReason>,
	input_handler: InputHandler,
	host: Host,
}

impl ControlStream {
	pub fn new(
		config: ControlStreamConfig,
		address: String,
		input_tx: calloop::channel::Sender<CaptureInputEvent>,
		device_tag: Option<String>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		let input_handler = InputHandler::new(
			input_tx,
			stop_session_manager.clone(),
			config.gamepad.clone(),
			device_tag,
		)?;

		let socket_address = SocketAddr::new(
			address
				.parse()
				.map_err(|e| tracing::warn!("Failed to parse address ({}): {e}", address))?,
			config.port,
		);

		// One client owns a session at a time, and refused peers are dropped at
		// once (`disconnect_now`), so 16 slots cover reconnect overlap. ENet
		// scans every slot on each service call.
		let host_config = HostConfig {
			address: Some(socket_address),
			peer_count: 16,
			channel_limit: 0x30,
			..Default::default()
		};

		let host = Host::new(host_config).map_err(|e| tracing::error!("Failed to create enet host: {e}"))?;

		tracing::debug!("Listening for control messages on {:?}", socket_address);

		Ok(Self {
			stop: stop_session_manager,
			input_handler,
			host,
		})
	}

	pub fn start(
		self,
		stream_timeout: u64,
		context: ControlStreamContext,
		video_handle: VideoStreamHandle,
		audio_trigger: AudioStartHandle,
		hdr_metadata_rx: watch::Receiver<HdrModeState>,
	) {
		let Self {
			stop: stop_session_manager,
			input_handler,
			host,
		} = self;

		// Registered before spawning so a stop that races the first poll still
		// waits for the ENet host to be released.
		let Ok(worker) = WorkerGuard::register(&stop_session_manager, SessionShutdownReason::ControlStreamStopped)
		else {
			return;
		};
		tokio::spawn(async move {
			let _worker = worker;
			run_control_loop(
				stream_timeout,
				host,
				video_handle,
				audio_trigger,
				context,
				input_handler,
				stop_session_manager,
				hdr_metadata_rx,
			)
			.await;
		});
	}
}

/// Build the payload for an HDR mode control message (type 0x010e).
///
/// Format matches Sunshine's `control_hdr_mode_t`:
/// - u16 LE: message type (0x010e)
/// - u16 LE: payload length (1 + 30 = 31 bytes for metadata)
/// - u8: enabled (1 = HDR on, 0 = HDR off)
/// - SS_HDR_METADATA: 30 bytes (15 x u16 LE fields: display primaries,
///   white point, luminance, content light levels, padding). Populated
///   from the provided metadata, or zeroed when `metadata` is `None`.
fn build_hdr_mode_payload(enabled: bool, metadata: Option<&Hdr10Metadata>) -> Vec<u8> {
	let metadata_size = 30u16; // SS_HDR_METADATA: 15 x u16 fields
	let payload_len = 1 + metadata_size; // enabled byte + metadata
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::HdrMode as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.push(if enabled { 1 } else { 0 });

	if let Some(m) = metadata {
		// Display primaries (RGB order).
		for &(x, y) in &m.mastering.display_primaries {
			buf.extend(x.to_le_bytes());
			buf.extend(y.to_le_bytes());
		}
		// White point.
		buf.extend(m.mastering.white_point.0.to_le_bytes());
		buf.extend(m.mastering.white_point.1.to_le_bytes());
		// Max display luminance (convert from 0.0001 cd/m² to nits).
		buf.extend(((m.mastering.max_luminance / 10000).min(u16::MAX as u32) as u16).to_le_bytes());
		// Min display luminance (0.0001 cd/m² maps to 1/10000th nit).
		buf.extend((m.mastering.min_luminance.min(u16::MAX as u32) as u16).to_le_bytes());
		// Content light levels (direct copy, already in nits).
		buf.extend(m.max_cll.to_le_bytes());
		buf.extend(m.max_fall.to_le_bytes());
		// maxFullFrameLuminance (not available from Wayland protocol).
		buf.extend(0u16.to_le_bytes());
		// Padding.
		buf.extend([0u8; 4]);
	} else {
		buf.extend(std::iter::repeat_n(0u8, metadata_size as usize));
	}

	buf
}

/// Build the payload for a termination extended control message.
///
/// The encrypted protocol uses V2 framing: `type(u16 LE) + length(u16 LE) + data`.
/// The client strips the length field after decryption (V2 → V1 conversion) and
/// then reads a 4-byte big-endian error code. Known NVST_DISCONN values are mapped
/// to client-side error constants (e.g. `0x80030023` → graceful termination).
fn build_termination_payload(error_code: u32) -> Vec<u8> {
	let payload_len = 4u16; // 4 bytes for error code.
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::TerminationExtended as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.extend(error_code.to_be_bytes());
	buf
}

/// Send an encrypted control packet to the connected peer if it exists and is connected.
/// Encrypt and send a host-originated message. Its envelope sequence number
/// is the GCM nonce counter, so it is allocated from the key's control nonce
/// sequence: it never restarts for a key that was used before (resume with the
/// same key, a new control task, or a later session reusing the key).
fn send_to_peer(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	keys: &ActiveKeys,
	cipher: &mut ControlCipher,
	payload: &[u8],
	label: &str,
) {
	let Ok(sequence_number) = keys.material().nonces().control.reserve(1) else {
		tracing::error!("Control encryption nonce space exhausted; not sending {label}");
		return;
	};
	cipher.sync(keys);
	// `CONTROL_NONCE_END` bounds the sequence to the 32-bit envelope field.
	let sequence_number = sequence_number as u32;
	if let Ok(packet) = cipher.encrypt_host(sequence_number, payload)
		&& let Some(peer) = host.peer_mut(peer_id)
		&& peer.state() == PeerState::Connected
	{
		let _ = peer
			.send(0, Packet::new(packet, PacketMode::ReliableSequenced))
			.map_err(|e| tracing::warn!("Failed to send {label} to peer: {e}"));
	}
}

/// Build and send an HDR mode control message, then advance `sequence_number`.
fn send_hdr_state(
	host: &mut Host,
	peer_id: tokio_enet::PeerId,
	state: &HdrModeState,
	keys: &ActiveKeys,
	cipher: &mut ControlCipher,
	label: &str,
) {
	// Same values as the bitstream metadata of the frame (see
	// `Hdr10Metadata::for_stream`).
	let metadata = state
		.enabled
		.then(|| Hdr10Metadata::for_stream(state.metadata.as_ref()));
	let payload = build_hdr_mode_payload(state.enabled, metadata.as_ref());
	send_to_peer(host, peer_id, keys, cipher, &payload, label);
	tracing::debug!("Sent HDR mode ({label}) to client: enabled={}", state.enabled);
}

/// Disconnect peers of a replaced launch/resume generation.
///
/// The previous client is disconnected gracefully so a still-running Moonlight
/// instance learns that another resume took over. Unauthorized peers are
/// instead reset immediately, which frees their slot without waiting for an
/// acknowledgement they control.
async fn adopt_current_generation(
	host: &mut Host,
	peers: &mut ControlPeers,
	browser: &mut Option<BrowserControl>,
	authorization_rx: &mut AuthorizationReceiver,
	input: &mut InputHandler,
	feedback_tx: &mut mpsc::Sender<FeedbackCommand>,
	feedback_rx: &mut mpsc::Receiver<FeedbackCommand>,
) -> Result<(), ()> {
	let (generation, endpoint) = {
		let authorization = authorization_rx.borrow_and_update();
		(authorization.generation(), authorization.browser().cloned())
	};
	if generation == peers.generation() {
		return Ok(());
	}
	let had_owner = peers.active().is_some() || browser.is_some();
	if let Some(previous) = browser.take() {
		tracing::info!("Another client took over the session from the browser");
		previous
			.endpoint
			.send_event(BrowserEvent::Ended("Another device took over the stream.".to_string()));
	}
	// A browser's generation is owned by the browser from the start: the web interface
	// authenticated it, and there is no network peer to wait for.
	*browser = endpoint.and_then(BrowserControl::adopt);
	let stale_peers = peers.begin_generation(generation);
	(*feedback_tx, *feedback_rx) = mpsc::channel(10);
	if had_owner {
		input.reset().await?;
	}
	let mut disconnected = false;
	for peer_id in stale_peers {
		tracing::info!(%peer_id, "Disconnecting control peer of a replaced launch/resume generation");
		if let Some(peer) = host.peer_mut(peer_id) {
			peer.disconnect(0);
			disconnected = true;
		}
	}
	if disconnected {
		let _ = host.flush().await;
	}
	Ok(())
}

/// Detach the session from its retired active peer: release the input it
/// holds, drop feedback queued for it and stop high-bitrate traffic to its UDP
/// endpoints. The application, compositor and stream workers are retained;
/// `/resume` + ANNOUNCE/PLAY activate the next media epochs for a new peer.
///
/// Shared by a clean ENet disconnect and a liveness timeout so that client loss
/// always leaves the same resumable state. Call it only after `ControlPeers`
/// has retired the peer, so a stale peer's event can never detach its
/// replacement. An error means a session subsystem is gone and is fatal.
async fn detach_active_peer(
	input: &mut InputHandler,
	audio: &AudioStartHandle,
	video: &VideoStreamHandle,
	feedback_tx: &mut mpsc::Sender<FeedbackCommand>,
	feedback_rx: &mut mpsc::Receiver<FeedbackCommand>,
) -> Result<(), ()> {
	(*feedback_tx, *feedback_rx) = mpsc::channel(10);
	input.reset().await?;
	audio.pause_for_reconfigure().await?;
	video.pause_for_reconfigure().await
}

/// How long the control loop waits for a browser's command before it polls ENet.
const BROWSER_ENET_POLL: Duration = Duration::from_millis(5);

/// Browser commands handled before ENet is polled again.
const BROWSER_COMMAND_BATCH: usize = 64;

/// The browser that owns the current generation (see `session::browser`).
struct BrowserControl {
	endpoint: Arc<BrowserEndpoint>,
	commands: mpsc::Receiver<BrowserCommand>,
}

impl BrowserControl {
	/// Take over `endpoint`'s commands; `None` when another control loop took them.
	fn adopt(endpoint: Arc<BrowserEndpoint>) -> Option<Self> {
		let commands = endpoint.take_commands()?;
		tracing::info!("A browser owns the session");
		Some(Self { endpoint, commands })
	}

	/// Wait up to [`BROWSER_ENET_POLL`] for a command, then take what else is queued, up to
	/// [`BROWSER_COMMAND_BATCH`] so that ENet is still polled during an input burst. Also returns
	/// whether the browser's link closed (after the returned commands).
	async fn next_commands(&mut self) -> (Vec<BrowserCommand>, bool) {
		let first = tokio::select! {
			command = self.commands.recv() => command,
			() = tokio::time::sleep(BROWSER_ENET_POLL) => return (Vec::new(), false),
		};
		let Some(first) = first else {
			return (Vec::new(), true);
		};
		let mut commands = vec![first];
		while commands.len() < BROWSER_COMMAND_BATCH {
			match self.commands.try_recv() {
				Ok(command) => commands.push(command),
				Err(mpsc::error::TryRecvError::Empty) => break,
				Err(mpsc::error::TryRecvError::Disconnected) => return (commands, true),
			}
		}
		(commands, false)
	}
}

/// Dispatch a browser's command like the active peer's control message.
async fn handle_browser_command(
	command: BrowserCommand,
	input: &mut InputHandler,
	video: &VideoStreamHandle,
	audio: &AudioStartHandle,
	audio_triggered: &mut bool,
	feedback_tx: &mpsc::Sender<FeedbackCommand>,
) {
	match command {
		BrowserCommand::Start => {
			video.trigger();
			if !*audio_triggered {
				audio.trigger();
				*audio_triggered = true;
			}
		},
		BrowserCommand::Input(event) => {
			let _ = input.handle_raw_input(&event, feedback_tx).await;
		},
		BrowserCommand::RequestKeyFrame => video.request_idr_frame(),
		BrowserCommand::InvalidateReferenceFrames { first, last } => video.invalidate_reference_frames(first, last),
	}
}

#[allow(clippy::too_many_arguments)]
async fn run_control_loop(
	stream_timeout: u64,
	mut host: Host,
	video_handle: VideoStreamHandle,
	audio_trigger: AudioStartHandle,
	context: ControlStreamContext,
	mut input_handler: InputHandler,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	mut hdr_metadata_rx: watch::Receiver<HdrModeState>,
) {
	// The caller's `WorkerGuard` stops the session when this loop exits and
	// holds completion until the ENet host has been dropped. The loop therefore
	// ends only on session shutdown or a genuine control failure: losing the
	// client (disconnect or liveness timeout) detaches the session instead.

	// Create a channel over which we can receive feedback messages to send to the connected client.
	let (mut feedback_tx, mut feedback_rx) = mpsc::channel::<FeedbackCommand>(10);

	let mut send_hdr_mode = false;
	let mut audio_triggered = false;
	// Only the peer that authenticated the current generation is dispatched
	// to and receives feedback.
	let mut authorization_rx = context.authorization_rx.clone();
	let mut peers = ControlPeers::new(
		authorization_rx.borrow_and_update().generation(),
		Duration::from_secs(stream_timeout),
	);
	let mut browser = authorization_rx
		.borrow()
		.browser()
		.cloned()
		.and_then(BrowserControl::adopt);
	let mut presence = ClientPresence {
		generation: peers.generation(),
		..Default::default()
	};
	context.presence.send_replace(presence);
	let mut cipher = ControlCipher::from_keys(&context.keys_rx.borrow());

	while !stop_session_manager.is_shutdown_triggered() {
		if authorization_rx.has_changed().unwrap_or(false)
			&& adopt_current_generation(
				&mut host,
				&mut peers,
				&mut browser,
				&mut authorization_rx,
				&mut input_handler,
				&mut feedback_tx,
				&mut feedback_rx,
			)
			.await
			.is_err()
		{
			break;
		}
		// Reports the previous pass's outcome; every pass reaches this point,
		// including those that ended in `continue`.
		publish_presence(&context.presence, &peers, &browser, &mut presence);

		// Forward all queued feedback (bounded by the channel), so producers that
		// coalesce on a full channel catch up within one pass.
		let mut sent_outgoing = false;
		while let Ok(command) = feedback_rx.try_recv() {
			if let Some(browser) = &browser {
				browser.endpoint.send_event(BrowserEvent::Feedback(command.as_packet()));
				continue;
			}
			let Some(peer_id) = peers.active() else {
				continue;
			};
			tracing::debug!("Sending control feedback command: {command:?}");
			let payload = command.as_packet();
			let keys = context.keys_rx.borrow().clone();
			send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
			sent_outgoing = true;
		}
		if sent_outgoing {
			let _ = host.flush().await;
		}

		// A browser's commands must not wait for the ENet poll. While a browser owns the session,
		// ENet only serves connections to refuse, so it is polled between commands.
		let service_timeout = if let Some(control) = browser.as_mut() {
			let (commands, left) = control.next_commands().await;
			for command in commands {
				handle_browser_command(
					command,
					&mut input_handler,
					&video_handle,
					&audio_trigger,
					&mut audio_triggered,
					&feedback_tx,
				)
				.await;
			}
			if left {
				tracing::info!("The browser left; paused media delivery and released input for resume");
				browser = None;
				if detach_active_peer(
					&mut input_handler,
					&audio_trigger,
					&video_handle,
					&mut feedback_tx,
					&mut feedback_rx,
				)
				.await
				.is_err()
				{
					break;
				}
			}
			Duration::from_millis(1)
		} else if peers.active().is_some() {
			// Feedback, authorization, HDR metadata and shutdown all wake the
			// `select!` below immediately, so ENet only needs periodic service
			// for keepalive pings (500 ms) and reliable retransmits.
			Duration::from_millis(100)
		} else {
			// No active peer to send feedback/HDR updates to; incoming UDP
			// connections still wake `recv_from` immediately.
			Duration::from_millis(250)
		};

		let event = if browser.is_some() {
			host.service(service_timeout)
				.await
				.map_err(|e| tracing::error!("Failure in enet host: {e}"))
		} else {
			// `Host::service` takes commands off the peer's queue and numbers the reliable ones
			// before it awaits the socket send; dropping it there (another `select!` arm winning
			// while the send is blocked) would lose a numbered command and stall the client's
			// reliable channel. A zero timeout runs ENet's timeouts, pings, retransmits and sends
			// to completion without reading the socket, so the raced call starts in the
			// cancel-safe `recv_from` and later sends only what a received datagram adds
			// (acknowledgements, and retransmits, which ENet spaces at least 5 s apart).
			match host.service(Duration::ZERO).await {
				Ok(None) => tokio::select! {
					biased;
					_ = stop_session_manager.wait_shutdown_triggered() => break,
					Ok(()) = authorization_rx.changed() => {
						if adopt_current_generation(
							&mut host,
							&mut peers,
							&mut browser,
							&mut authorization_rx,
							&mut input_handler,
							&mut feedback_tx,
							&mut feedback_rx,
						)
						.await
						.is_err()
						{
							break;
						}
						continue;
					},
					Some(command) = feedback_rx.recv() => {
						if let Some(peer_id) = peers.active() {
							let keys = context.keys_rx.borrow().clone();
							tracing::debug!("Sending control feedback command: {command:?}");
							let payload = command.as_packet();
							send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
							while let Ok(more) = feedback_rx.try_recv() {
								tracing::debug!("Sending control feedback command: {more:?}");
								let payload = more.as_packet();
								send_to_peer(&mut host, peer_id, &keys, &mut cipher, &payload, "feedback");
							}
							let _ = host.flush().await;
						}
						continue;
					},
					Ok(()) = hdr_metadata_rx.changed(), if peers.active().is_some() => {
						if let Some(peer_id) = peers.active() {
							let state = hdr_metadata_rx.borrow_and_update().clone();
							let keys = context.keys_rx.borrow().clone();
							send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "metadata update");
							let _ = host.flush().await;
						}
						continue;
					},
					res = host.service(service_timeout) => {
						res.map_err(|e| tracing::error!("Failure in enet host: {e}"))
					}
				},
				ready => ready.map_err(|e| tracing::error!("Failure in enet host: {e}")),
			}
		};
		// A launch/resume may have completed while servicing; never attribute an
		// event from a replaced generation's peer to the new one.
		if authorization_rx.has_changed().unwrap_or(false)
			&& adopt_current_generation(
				&mut host,
				&mut peers,
				&mut browser,
				&mut authorization_rx,
				&mut input_handler,
				&mut feedback_tx,
				&mut feedback_rx,
			)
			.await
			.is_err()
		{
			break;
		}

		match event {
			Ok(Some(Event::Connect { peer_id, data })) => {
				let from = host.peer(peer_id).map(|peer| peer.address());
				if !peers.connect(peer_id, from, data, &authorization_rx.borrow()) {
					tracing::warn!(
						?from,
						"Rejected control connection that is not authorized for the current session"
					);
					host.disconnect_now(peer_id, 0);
				}
			},
			Ok(Some(Event::Disconnect { peer_id, .. })) => {
				// Peers of a replaced generation (or an already expired owner) were
				// already forgotten, so an old client disconnecting after resume
				// cannot detach the new epoch.
				if peers.disconnect(peer_id) {
					if detach_active_peer(
						&mut input_handler,
						&audio_trigger,
						&video_handle,
						&mut feedback_tx,
						&mut feedback_rx,
					)
					.await
					.is_err()
					{
						break;
					}
					tracing::info!("Control peer disconnected; paused media delivery and released input for resume");
				}
			},
			Ok(Some(Event::Receive {
				peer_id, ref packet, ..
			})) => {
				{
					let keys = context.keys_rx.borrow();
					cipher.sync(&keys);
				}
				let authenticated = peers.authenticate_with(peer_id, packet.data(), &mut cipher);
				let decrypted = match authenticated {
					Ok(decrypted) => decrypted,
					// The authenticated client keeps its session; a bad packet is dropped.
					Err(rejection) if peers.active() == Some(peer_id) => {
						tracing::debug!(?rejection, "Dropping control packet from the active peer");
						continue;
					},
					Err(rejection) => {
						tracing::warn!(%peer_id, ?rejection, "Disconnecting unauthenticated control peer");
						peers.disconnect(peer_id);
						host.disconnect_now(peer_id, 0);
						continue;
					},
				};
				let control_message = match ControlMessage::from_decrypted(decrypted) {
					Ok(control_message) => control_message,
					Err(error) => {
						tracing::debug!(?error, "Dropping malformed decrypted control message");
						continue;
					},
				};
				tracing::trace!("Decrypted control message: {control_message:?}");

				match control_message {
					ControlMessage::RequestIdrFrame => {
						video_handle.counters().record_idr_request();
						video_handle.request_idr_frame();
					},
					ControlMessage::InvalidateReferenceFrames { first, last } => {
						video_handle.counters().record_reference_invalidation();
						video_handle.invalidate_reference_frames(first, last);
					},
					ControlMessage::StartB => {
						video_handle.trigger();
						if !audio_triggered {
							audio_trigger.trigger();
							audio_triggered = true;
						}
						send_hdr_mode = true;
					},
					ControlMessage::Ping => {
						peers.keep_alive(peer_id, std::time::Instant::now());
						if let Some(peer) = host.peer(peer_id) {
							video_handle.counters().record_rtt(peer.round_trip_time());
						}
					},
					ControlMessage::InputData(event) => {
						let _ = input_handler.handle_raw_input(event, &feedback_tx).await;
					},
					ControlMessage::HdrMode => {
						tracing::info!("Received HdrMode toggle from client");
					},
					ControlMessage::FrameFecStatus(status) => {
						video_handle.report_fec_status(status);
					},
					ControlMessage::Unknown(message_type) => {
						tracing::trace!("Ignoring unsupported control message type {message_type:#06x}");
					},
					skipped_message => {
						tracing::trace!("Skipped control message: {skipped_message:?}");
					},
				};
			},
			Ok(None) => {
				// Checked only once ENet has no pending event, so a ping that
				// already arrived is credited before its sender can be expired.
				// A detached session has no deadline, so this never repeats
				// against an absent peer.
				if let Some(peer_id) = peers.take_expired(std::time::Instant::now()) {
					tracing::info!(
						%peer_id,
						timeout_secs = stream_timeout,
						"Control peer sent no ping within the stream timeout; detaching it and retaining the session for resume"
					);
					// Graceful, so a client that was merely suspended learns the
					// stream detached; its eventual disconnect event is no longer
					// attributed to anyone.
					if let Some(peer) = host.peer_mut(peer_id) {
						peer.disconnect(0);
					}
					if detach_active_peer(
						&mut input_handler,
						&audio_trigger,
						&video_handle,
						&mut feedback_tx,
						&mut feedback_rx,
					)
					.await
					.is_err()
					{
						break;
					}
				}
			},
			Err(_) => break,
		}

		// Send HDR mode notification after the host.service() match to avoid double mutable borrow.
		let mut sent_hdr = false;
		if send_hdr_mode {
			send_hdr_mode = false;
			if let Some(peer_id) = peers.active() {
				let state = hdr_metadata_rx.borrow_and_update().clone();
				let keys = context.keys_rx.borrow().clone();
				tracing::info!("Informing client: HDR session");
				send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "initial");
				sent_hdr = true;
			}
		}

		// Check for HDR metadata updates from the video pipeline.
		if hdr_metadata_rx.has_changed().unwrap_or(false)
			&& let Some(peer_id) = peers.active()
		{
			let state = hdr_metadata_rx.borrow_and_update().clone();
			let keys = context.keys_rx.borrow().clone();
			send_hdr_state(&mut host, peer_id, &state, &keys, &mut cipher, "metadata update");
			sent_hdr = true;
		}
		if sent_hdr {
			let _ = host.flush().await;
		}
	}

	tracing::debug!("Control stream stopped.");
	context.presence.send_modify(|presence| presence.attached = false);
	if let Some(browser) = browser {
		browser
			.endpoint
			.send_event(BrowserEvent::Ended("The session ended.".to_string()));
	}

	// Notify the client of graceful termination before closing the connection.
	// NVST_DISCONN_SERVER_TERMINATED_CLOSED (0x80030023) is recognized by the
	// client as a graceful shutdown so it does not display an error.
	let termination_payload = build_termination_payload(0x80030023);
	if let Some(peer_id) = peers.active() {
		let keys = context.keys_rx.borrow().clone();
		send_to_peer(
			&mut host,
			peer_id,
			&keys,
			&mut cipher,
			&termination_payload,
			"termination",
		);
	}
	let _ = host.flush().await;

	// Explicitly drop the ENet host before the delay shutdown token
	// to ensure the socket is released before wait_shutdown_complete
	// returns. Without this, the next session's control stream may
	// fail to bind to the same port.
	drop(host);
}

#[cfg(test)]
mod tests {
	use super::*;

	const KEY: [u8; 16] = [3; 16];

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

	const KNOWN_TYPES: [u16; 15] = [
		0x0001, 0x0109, 0x010b, 0x010e, 0x0200, 0x0201, 0x0204, 0x0206, 0x0302, 0x0301, 0x0307, 0x5500, 0x5501, 0x5502,
		0x5503,
	];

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
			input_data(&key_down),
			encode_client_control(&KEY, 9, &input_data(&key_down)),
		]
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
		for (message_type, minimum) in [(0x0001, 24), (0x0206, 4), (0x5502, 21)] {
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
		use std::net::{IpAddr, Ipv4Addr, SocketAddr};
		use std::sync::atomic::{AtomicUsize, Ordering};
		use std::sync::{Arc, Mutex};
		use std::time::{Duration, Instant};

		use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode, PeerId};

		use super::*;
		use crate::session::authorization::StreamAuthorization;
		use crate::session::keys::KeyLedger;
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
				let mut host = Host::new(HostConfig {
					address: Some(SocketAddr::new(IpAddr::V4(ip), 0)),
					peer_count: 1,
					channel_limit: 0x20,
					..Default::default()
				})
				.unwrap();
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
				assert!(client.connected, "ENet transport connects before authorization");
				client
			}

			async fn pump(&mut self, duration: Duration) {
				let deadline = Instant::now() + duration;
				while Instant::now() < deadline {
					match self.host.service(Duration::from_millis(5)).await {
						Ok(Some(Event::Connect { .. })) => self.connected = true,
						Ok(Some(Event::Disconnect { .. })) => self.disconnected = true,
						Ok(Some(Event::Receive { packet, .. })) => self.received.push(packet.data().to_vec()),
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
				if let Some(peer) = self.host.peer_mut(self.peer) {
					peer.disconnect(0);
				}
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
				self.feedback(key)
					.iter()
					.filter(|message| message.starts_with(&0x010e_u16.to_le_bytes()))
					.count()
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
			video_pauses: Arc<AtomicUsize>,
			audio_pauses: Arc<AtomicUsize>,
			idr: tokio::sync::broadcast::Receiver<()>,
			presence: watch::Receiver<ClientPresence>,
		}

		impl Server {
			fn start(stream_timeout: u64) -> Self {
				Self::start_with(stream_timeout, true)
			}

			/// `video_alive: false` drops the video packet worker, so pausing video
			/// fails as it does when that subsystem has died.
			fn start_with(stream_timeout: u64, video_alive: bool) -> Self {
				let mut authorization = StreamAuthorization::new(1, CLIENT_IP.into()).unwrap();
				authorization.require_session_id();
				let (authorization_tx, authorization_rx) = watch::channel(authorization);
				let mut ledger = KeyLedger::default();
				let (keys_tx, keys_rx) = watch::channel(ledger.publish(SessionKeyData::new(
					RemoteInputKey::from_bytes(KEY),
					RemoteInputKeyId::new(1),
				)));

				let host = Host::new(HostConfig {
					address: Some(SocketAddr::new(CLIENT_IP.into(), 0)),
					peer_count: 16,
					channel_limit: 0x30,
					..Default::default()
				})
				.unwrap();
				let addr = host.local_addr().unwrap();
				let stop = ShutdownManager::new();
				let (input_tx, input_events) = calloop::channel::channel();
				let presses = Arc::new(AtomicUsize::new(0));
				let resets = Arc::new(Mutex::new(Vec::new()));
				tokio::spawn({
					let presses = presses.clone();
					let resets = resets.clone();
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
									_ => {},
								}
							}
							tokio::time::sleep(Duration::from_millis(1)).await;
						}
					}
				});
				let input_handler = InputHandler::new(input_tx, stop.clone(), Default::default(), None).unwrap();
				let (video_handle, probe) = VideoStreamHandle::for_test();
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
					stop: stop.clone(),
					input_handler,
					host,
				}
				.start(
					stream_timeout,
					ControlStreamContext {
						keys_rx,
						authorization_rx,
						presence: presence_tx,
					},
					video_handle,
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
					video_pauses,
					audio_pauses,
					idr: probe.idr_rx,
					presence,
				}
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
			fn resume(&mut self, generation: u64, key: [u8; 16]) {
				let mut next = StreamAuthorization::new(generation, CLIENT_IP.into()).unwrap();
				next.require_session_id();
				self.authorization_tx.send_replace(next);
				self.keys_tx.send_replace(self.ledger.publish(SessionKeyData::new(
					RemoteInputKey::from_bytes(key),
					RemoteInputKeyId::new(generation as u32),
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
				Host::new(HostConfig {
					address: Some(self.addr),
					..Default::default()
				})
				.expect("control port released");
			}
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
			// Rejected peers are reset server-side: their slot is freed and later
			// packets are ignored (tokio-enet does not notify the remote).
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
			server.resume(2, NEW_KEY);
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

			server.resume(2, NEW_KEY);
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
				StreamAuthorization::new(2, CLIENT_IP.into())
					.unwrap()
					.with_browser(Some(endpoint)),
			);
			let mut presence = server.presence.clone();
			tokio::time::timeout(
				Duration::from_secs(5),
				presence.wait_for(|presence| presence.generation == 2 && presence.attached),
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
				.send_replace(StreamAuthorization::new(3, CLIENT_IP.into()).unwrap());
			let event = tokio::time::timeout(Duration::from_secs(5), link.events.recv())
				.await
				.expect("the browser learns that it lost the session");
			assert!(matches!(event, Some(BrowserEvent::Ended(_))), "{event:?}");
			tokio::time::timeout(
				Duration::from_secs(5),
				presence.wait_for(|presence| presence.generation == 3 && !presence.attached),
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

		#[tokio::test]
		async fn a_closed_browser_link_detaches_the_session_for_resume() {
			use crate::session::browser::BrowserEndpoint;
			let server = Server::start(60);
			let (endpoint, link) = BrowserEndpoint::new();
			server.authorization_tx.send_replace(
				StreamAuthorization::new(2, CLIENT_IP.into())
					.unwrap()
					.with_browser(Some(endpoint)),
			);
			let mut presence = server.presence.clone();
			tokio::time::timeout(
				Duration::from_secs(5),
				presence.wait_for(|presence| presence.generation == 2 && presence.attached),
			)
			.await
			.unwrap()
			.unwrap();
			drop(link);
			tokio::time::timeout(
				Duration::from_secs(5),
				presence.wait_for(|presence| presence.generation == 2 && !presence.attached && presence.was_attached),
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
				generation: 1,
				attached: false,
				was_attached: false,
			};
			let mut started = server.presence.clone();
			tokio::time::timeout(
				Duration::from_secs(5),
				started.wait_for(|presence| presence.generation == 1),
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
			assert_eq!(
				server.presence(),
				ClientPresence {
					generation: 1,
					attached: false,
					was_attached: true,
				},
				"a disconnect retains a detached session"
			);

			server.resume(2, NEW_KEY);
			let mut resumed = server.connect().await;
			resumed.pump(Duration::from_millis(50)).await;
			assert_eq!(
				server.presence(),
				ClientPresence {
					generation: 2,
					attached: false,
					was_attached: false,
				},
				"a resumed generation waits for its own client"
			);
			resumed.send(&NEW_KEY, &ping()).await;
			resumed.pump(Duration::from_millis(50)).await;
			assert_eq!(
				server.presence(),
				ClientPresence {
					generation: 2,
					attached: true,
					was_attached: true,
				}
			);

			let presence = server.presence.clone();
			server.cancel().await;
			assert!(!presence.borrow().attached, "a stopped control stream owns no client");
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

			server.resume(2, NEW_KEY);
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
			server.resume(2, NEW_KEY);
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
}
