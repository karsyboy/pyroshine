//! Control messages on the wire: types, parsing and host payloads.

use crate::session::capture::frame::Hdr10Metadata;
use crate::session::capture::phase_lock::{self, PhaseLockMessage};
use crate::session::display_luminance::{self, DisplayLuminance};
use crate::session::live_mode::ModeRequest;
use crate::session::stream::video::adaptation::arrivals::{self, ArrivalReport};
use crate::session::stream::video::pipeline_rates;
use crate::session::stream::video::transport::fec::{FrameFecStatus, LossReport};

use super::cipher::ENCRYPTION_TAG_LENGTH;
use super::clipboard;
use super::cursor::{self, CursorRequest};
use super::input::pad_sound::{self, PadSoundMessage};
use super::keyboard_layout;
use super::network;
use super::overlay::{self, ClockProbe, ReportRequest};
use super::pause::{self, PauseRequest};
use super::pc_commands;
use super::{screen_change, text_field};
use crate::session::capture::input::KeyboardLayout;

/// Control message header: little-endian type and body length.
pub(super) const CONTROL_HEADER_LENGTH: usize = 4;

/// Encrypted envelope body: sequence number, tag and an encrypted message header.
const MINIMUM_ENCRYPTED_BODY_LENGTH: usize = 4 + ENCRYPTION_TAG_LENGTH + CONTROL_HEADER_LENGTH;

#[repr(u16)]
pub(super) enum ControlMessageType {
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
	/// The client decoded a frame marked for it.
	FrameDecoded = 0x0350,
	RumbleTriggers = 0x5500,
	SetMotionEvent = 0x5501,
	FrameFecStatus = 0x5502,
	SetTriggerEffect = 0x5503,
	/// Nightjar's display phase lock report (`a=x-rl-control` in DESCRIBE).
	PhaseLockReport = phase_lock::REPORT_MESSAGE_TYPE,
	LossReport = LossReport::MESSAGE_TYPE,
	ArrivalReport = arrivals::MESSAGE_TYPE,
	ModeRequest = ModeRequest::MESSAGE_TYPE,
	LinkNotices = network::NOTICE_MESSAGE_TYPE,
	/// Questions for the client's statistics overlay (see `overlay`).
	CaptureClock = overlay::CAPTURE_CLOCK_REQUEST,
	ClockSync = overlay::CLOCK_SYNC,
	HostTiming = overlay::HOST_TIMING,
	PipelineRates = pipeline_rates::MESSAGE_TYPE,
	/// The client draws the pointer itself (see `cursor`).
	CursorRequest = cursor::REQUEST,
	/// The client pauses or resumes the game (see `pause`).
	PauseRequest = pause::MESSAGE_TYPE,
	KeyboardLayout = keyboard_layout::MESSAGE_TYPE,
	/// The client wants to know which text field has the focus (see `text_field`).
	TextFields = text_field::MESSAGE_TYPE,
	/// A foldable plays on its other screen (see `screen_change`).
	ScreenChange = screen_change::MESSAGE_TYPE,
	/// The picture moved to another display.
	DisplayLuminance = display_luminance::MESSAGE_TYPE,
	/// The client runs a command of the configuration (see `pc_commands`).
	PcCommand = pc_commands::MESSAGE_TYPE,
	/// The client copied something (see `clipboard`).
	Clipboard = clipboard::MESSAGE_TYPE,
	/// The client plugs in or unplugs a USB device (see `crate::usb`).
	Usb = crate::usb::message::MESSAGE,
	/// A controller's microphone and what sound it has (see `input::pad_sound`).
	PadMicrophone = pad_sound::MICROPHONE_MESSAGE,
	PadSoundControl = pad_sound::CONTROL_MESSAGE,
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
			x if x == Self::FrameDecoded as u16 => Ok(Self::FrameDecoded),
			x if x == Self::RumbleTriggers as u16 => Ok(Self::RumbleTriggers),
			x if x == Self::SetMotionEvent as u16 => Ok(Self::SetMotionEvent),
			x if x == Self::FrameFecStatus as u16 => Ok(Self::FrameFecStatus),
			x if x == Self::SetTriggerEffect as u16 => Ok(Self::SetTriggerEffect),
			x if x == Self::PhaseLockReport as u16 => Ok(Self::PhaseLockReport),
			x if x == Self::LossReport as u16 => Ok(Self::LossReport),
			x if x == Self::ArrivalReport as u16 => Ok(Self::ArrivalReport),
			x if x == Self::ModeRequest as u16 => Ok(Self::ModeRequest),
			x if x == Self::LinkNotices as u16 => Ok(Self::LinkNotices),
			x if x == Self::CaptureClock as u16 => Ok(Self::CaptureClock),
			x if x == Self::ClockSync as u16 => Ok(Self::ClockSync),
			x if x == Self::HostTiming as u16 => Ok(Self::HostTiming),
			x if x == Self::PipelineRates as u16 => Ok(Self::PipelineRates),
			x if x == Self::CursorRequest as u16 => Ok(Self::CursorRequest),
			x if x == Self::PauseRequest as u16 => Ok(Self::PauseRequest),
			x if x == Self::KeyboardLayout as u16 => Ok(Self::KeyboardLayout),
			x if x == Self::DisplayLuminance as u16 => Ok(Self::DisplayLuminance),
			x if x == Self::ScreenChange as u16 => Ok(Self::ScreenChange),
			x if x == Self::TextFields as u16 => Ok(Self::TextFields),
			x if x == Self::PcCommand as u16 => Ok(Self::PcCommand),
			x if x == Self::Clipboard as u16 => Ok(Self::Clipboard),
			x if x == Self::Usb as u16 => Ok(Self::Usb),
			x if x == Self::PadMicrophone as u16 => Ok(Self::PadMicrophone),
			x if x == Self::PadSoundControl as u16 => Ok(Self::PadSoundControl),
			_ => Err(()),
		}
	}
}

/// Why bytes are not a well-formed control message. Parsing is total: every
/// byte sequence yields a message or one of these errors, never a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::session::stream) enum ControlParseError {
	/// Fewer bytes than the message type's fixed layout requires.
	Truncated { needed: usize, actual: usize },
	/// A declared length disagrees with the bytes present.
	LengthMismatch { declared: usize, actual: usize },
	/// An encrypted envelope inside a decrypted envelope. Envelopes are client
	/// data, not an internal invariant, so this is a protocol error.
	NestedEncryption,
}

#[derive(Debug)]
pub(super) enum ControlMessage<'a> {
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
	/// Its number in the client's epoch.
	FrameDecoded(u32),
	RumbleTriggers,
	SetMotionEvent,
	FrameFecStatus(FrameFecStatus),
	SetTriggerEffect,
	/// A display phase lock report, `None` for a version this host does not
	/// read or implausible values.
	PhaseLockReport(Option<PhaseLockMessage>),
	LossReport(Option<LossReport>),
	ArrivalReport(Option<ArrivalReport>),
	ModeRequest(Option<ModeRequest>),
	/// The client wants to hear when the bitrate follows the network, or not.
	LinkNotices(Option<bool>),
	/// Clock probes and report requests of the client's overlay, `None` when
	/// this host does not read them.
	ClockProbe(Option<ClockProbe>),
	ReportRequest(Option<ReportRequest>),
	CursorRequest(Option<CursorRequest>),
	PauseRequest(Option<PauseRequest>),
	/// `None` for one that changes nothing here.
	KeyboardLayout(Option<KeyboardLayout>),
	ScreenChange(&'a [u8]),
	/// Whether to send them; `None` for a request that is not valid.
	TextFields(Option<bool>),
	/// `None` for one that says nothing about an HDR display.
	DisplayLuminance(Option<DisplayLuminance>),
	/// The place of a command.
	PcCommand(Option<usize>),
	Clipboard(Option<clipboard::Frame>),
	Usb(&'a [u8]),
	PadSound(Option<PadSoundMessage>),
	/// A type this server does not implement. Newer clients may send extension
	/// messages; they are ignored rather than treated as errors.
	Unknown(u16),
}

/// Read `N` bytes at `offset`, or report the length the layout needs.
pub(super) fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], ControlParseError> {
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
	pub(super) fn from_bytes(buffer: &'a [u8]) -> Result<Self, ControlParseError> {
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
			ControlMessageType::FrameDecoded => Ok(Self::FrameDecoded(u32::from_le_bytes(field(
				buffer,
				CONTROL_HEADER_LENGTH,
			)?))),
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
			ControlMessageType::PhaseLockReport => {
				require_body(body, phase_lock::REPORT_BYTES)?;
				Ok(Self::PhaseLockReport(PhaseLockMessage::decode(body)))
			},
			ControlMessageType::LossReport => Ok(Self::LossReport(LossReport::decode(body))),
			ControlMessageType::ModeRequest => Ok(Self::ModeRequest(ModeRequest::decode(body))),
			ControlMessageType::ArrivalReport => Ok(Self::ArrivalReport(ArrivalReport::parse(body))),
			ControlMessageType::LinkNotices => Ok(Self::LinkNotices(network::decode_request(body))),
			ControlMessageType::CaptureClock => Ok(Self::ClockProbe(ClockProbe::decode_capture(body))),
			ControlMessageType::ClockSync => Ok(Self::ClockProbe(ClockProbe::decode_sync(body))),
			ControlMessageType::HostTiming => Ok(Self::ReportRequest(ReportRequest::decode_host_timing(body))),
			ControlMessageType::PipelineRates => Ok(Self::ReportRequest(ReportRequest::decode_rates(body))),
			ControlMessageType::CursorRequest => Ok(Self::CursorRequest(CursorRequest::decode(body))),
			ControlMessageType::PauseRequest => Ok(Self::PauseRequest(PauseRequest::decode(body))),
			ControlMessageType::ScreenChange => Ok(Self::ScreenChange(body)),
			ControlMessageType::TextFields => Ok(Self::TextFields(text_field::decode_request(body))),
			ControlMessageType::KeyboardLayout => Ok(Self::KeyboardLayout(keyboard_layout::decode(body))),
			ControlMessageType::DisplayLuminance => Ok(Self::DisplayLuminance(DisplayLuminance::from_message(body))),
			ControlMessageType::PcCommand => Ok(Self::PcCommand(pc_commands::decode(body))),
			ControlMessageType::Clipboard => Ok(Self::Clipboard(clipboard::Frame::decode(body))),
			ControlMessageType::Usb => Ok(Self::Usb(body)),
			kind @ (ControlMessageType::PadMicrophone | ControlMessageType::PadSoundControl) => {
				Ok(Self::PadSound(PadSoundMessage::decode(kind as u16, body)))
			},
		}
	}

	/// Parse the plaintext of an authenticated envelope.
	pub(super) fn from_decrypted(buffer: &'a [u8]) -> Result<Self, ControlParseError> {
		match Self::from_bytes(buffer)? {
			Self::Encrypted { .. } => Err(ControlParseError::NestedEncryption),
			message => Ok(message),
		}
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
pub(super) fn build_hdr_mode_payload(enabled: bool, metadata: Option<&Hdr10Metadata>) -> Vec<u8> {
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
pub(super) fn build_termination_payload(error_code: u32) -> Vec<u8> {
	let payload_len = 4u16; // 4 bytes for error code.
	let mut buf = Vec::with_capacity(4 + payload_len as usize);
	buf.extend((ControlMessageType::TerminationExtended as u16).to_le_bytes());
	buf.extend(payload_len.to_le_bytes());
	buf.extend(error_code.to_be_bytes());
	buf
}
