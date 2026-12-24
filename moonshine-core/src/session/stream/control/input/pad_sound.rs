//! The sound of a DualSense that the client has on USB or Bluetooth: the actuators'
//! waveform, the pad's speaker (or headset) and its microphone.
//!
//! A game plays them in one of two ways, and both end here:
//!
//! - on the pad's sound card, which each such pad gets in the session's PipeWire
//!   ([`crate::session::stream::audio::pipewire::pad_card`]);
//! - in the output reports that Bluetooth pads take ([`super::virtual_pad`]), as
//!   GE-Proton does for a pad without a sound card.
//!
//! The client gets message [`HAPTICS_MESSAGE`] for the actuators, in blocks of 1 ms
//! so that an effect does not wait for its block to fill, and [`SPEAKER_MESSAGE`]
//! for the speaker, each with a 12-byte header and 16-bit stereo samples at 48 kHz.
//! Its microphone comes in the same form ([`MICROPHONE_MESSAGE`]), in blocks of up to
//! 5 ms. A silent stream sends nothing, so that the pad goes back to its ordinary
//! rumble. Based on Moonshine's.
//!
//! Like the pad, all this outlives its client. The next one starts without any of
//! it, until it announces a pad that plays sound.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::ownership::FeedbackRoute;
use crate::session::stream::audio::pipewire::SampleRing;
use crate::session::stream::control::feedback::PadSoundCommand;

pub(crate) const HAPTICS_MESSAGE: u16 = 0x5601;
pub(crate) const SPEAKER_MESSAGE: u16 = 0x5533;
pub(crate) const MICROPHONE_MESSAGE: u16 = 0x5534;
/// What the client's pad has open (operation 1), the pad's volumes (2), and the
/// host's answer to the former (3).
pub(crate) const CONTROL_MESSAGE: u16 = 0x5535;

/// The client's flags in [`CONTROL_MESSAGE`]: it plays the speaker, it records.
const PLAYS: u8 = 1;
const RECORDS: u8 = 2;

/// Stereo frames in a block of the microphone, at most.
pub(crate) const MICROPHONE_BLOCK: usize = 240;
/// Stereo frames in a block for the actuators: 1 ms.
pub(crate) const HAPTICS_BLOCK: usize = 48;
/// Stereo frames in a block for the speaker: 2.5 ms. ENet does not split these
/// messages, and Moonlight's packets have at most 900 bytes: 5 ms do not fit.
const SPEAKER_BLOCK: usize = 120;
const HEADER_BYTES: usize = 12;
/// The frames of silence that end a stream, before it stops sending: 20 ms.
const SILENT_FRAMES: usize = 960;
/// How long the client's report of its pad holds. It sends one each second.
const STATUS_HOLDS: Duration = Duration::from_secs(4);

/// Where the pads' sound cards go, and whether they have a microphone.
#[derive(Clone, Debug)]
pub(crate) struct PadSoundConfig {
	/// The session's PipeWire.
	pub socket: PathBuf,
	pub microphone: bool,
}

/// One frame of a stream: left and right.
pub(crate) type Frame = [i16; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
	Haptics,
	Speaker,
}

/// The state of a stream to the client.
#[derive(Default)]
struct Blocks {
	sequence: u32,
	pending: Vec<Frame>,
	/// Frames of silence since the last sound.
	silent: usize,
}

impl Blocks {
	/// Add frames, and `send` the bodies of the messages that are full, of `size`
	/// frames each.
	fn push(&mut self, pad: u8, size: usize, frames: &[Frame], mut send: impl FnMut(Vec<u8>)) {
		self.pending.extend_from_slice(frames);
		let whole = self.pending.len() / size * size;
		for block in self.pending[..whole].chunks_exact(size) {
			if block.iter().all(|frame| *frame == [0, 0]) {
				self.silent = self.silent.saturating_add(size);
			} else {
				self.silent = 0;
			}
			if self.silent > SILENT_FRAMES {
				continue;
			}
			let mut body = Vec::with_capacity(HEADER_BYTES + size * 4);
			// Version 1, and format 1: 48 kHz, 16-bit, stereo.
			body.extend([1, 1]);
			body.extend(u16::from(pad).to_le_bytes());
			body.extend(self.sequence.to_le_bytes());
			body.extend((size as u16).to_le_bytes());
			body.extend([0, 0]);
			body.extend(block.as_flattened().iter().flat_map(|sample| sample.to_le_bytes()));
			self.sequence = self.sequence.wrapping_add(1);
			send(body);
		}
		self.pending.drain(..whole);
	}
}

/// The sound of one of the client's pads.
pub(crate) struct PadSound {
	/// The client's number for the pad.
	pad: u8,
	/// The client's pad plays the actuators' waveform now.
	haptics: AtomicBool,
	microphone_offered: bool,
	route: FeedbackRoute,
	/// The streams of the actuators and the speaker.
	streams: [Mutex<Blocks>; 2],
	/// What the client's pad has open, and when it said so.
	status: Mutex<Option<(u8, Instant)>>,
	microphone: Mutex<SampleRing>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PadSound {
	pub fn new(pad: u8, microphone: bool, route: FeedbackRoute) -> Self {
		Self {
			pad,
			haptics: AtomicBool::new(false),
			microphone_offered: microphone,
			route,
			streams: Default::default(),
			status: Default::default(),
			microphone: Mutex::new(SampleRing::new(2, MICROPHONE_BLOCK * 2, MICROPHONE_BLOCK * 6)),
		}
	}

	/// A pad whose client has it, and what that client gets.
	#[cfg(test)]
	pub fn owned(pad: u8, microphone: bool) -> (Self, tokio::sync::mpsc::Receiver<super::FeedbackCommand>) {
		let (owner, client) = tokio::sync::mpsc::channel(64);
		let route = FeedbackRoute::new(pad, false, Default::default());
		route.claim(&owner);
		(Self::new(pad, microphone, route), client)
	}

	/// Whether the client's pad plays the actuators' waveform.
	pub fn set_haptics(&self, plays: bool) {
		self.haptics.store(plays, Ordering::Relaxed);
	}

	/// The pad's client is gone.
	pub fn forget_client(&self) {
		self.set_haptics(false);
		*lock(&self.status) = None;
		lock(&self.microphone).clear();
	}

	/// Whether the card has a microphone.
	pub fn has_microphone(&self) -> bool {
		self.microphone_offered
	}

	/// The game plays `frames` on `stream`.
	pub fn play(&self, stream: Stream, frames: &[Frame]) {
		let (kind, size, wanted) = match stream {
			Stream::Haptics => (HAPTICS_MESSAGE, HAPTICS_BLOCK, self.haptics.load(Ordering::Relaxed)),
			Stream::Speaker => (SPEAKER_MESSAGE, SPEAKER_BLOCK, self.has_open(PLAYS)),
		};
		if wanted {
			lock(&self.streams[stream as usize]).push(self.pad, size, frames, |body| self.send(kind, body));
		}
	}

	/// The game set the pad's volumes, sound route or microphone light: the two flag
	/// bytes of its output report, then the headphone, speaker and microphone
	/// volumes, the route, the light and the mute bits.
	pub fn control(&self, fields: [u8; 8]) {
		if self.has_open(PLAYS | RECORDS) {
			self.send_control(2, &fields);
		}
	}

	/// The client's report of what its pad has open. The host answers what it takes.
	pub fn set_status(&self, flags: u8) {
		let before = lock(&self.status).replace((flags, Instant::now()));
		let accepted = PLAYS | if self.microphone_offered { flags & RECORDS } else { 0 };
		if before.map(|(before, _)| before) != Some(flags) {
			tracing::debug!(
				pad = self.pad,
				flags,
				accepted,
				"The sound that the client's controller has"
			);
		}
		self.send_control(3, &[accepted, 0, 0, 0]);
	}

	fn send_control(&self, operation: u8, fields: &[u8]) {
		let mut body = vec![1, operation, self.pad, 0];
		body.extend(fields);
		self.send(CONTROL_MESSAGE, body);
	}

	fn send(&self, kind: u16, body: Vec<u8>) {
		self.route.deliver_sound(PadSoundCommand { kind, body });
	}

	/// The pad's microphone, from the client.
	pub fn record(&self, samples: &[f32]) {
		if self.microphone_offered {
			lock(&self.microphone).push(samples);
		}
	}

	/// Fill `out` with the pad's microphone, for the game.
	pub fn read_microphone(&self, out: &mut [f32]) {
		lock(&self.microphone).pop(out);
	}

	fn has_open(&self, flags: u8) -> bool {
		lock(&self.status).is_some_and(|(open, at)| open & flags != 0 && at.elapsed() < STATUS_HOLDS)
	}
}

/// What a client says about a pad's sound.
#[derive(Debug, PartialEq)]
pub(crate) enum PadSoundMessage {
	Status { pad: u8, flags: u8 },
	Microphone { pad: u8, samples: Vec<f32> },
}

impl PadSoundMessage {
	pub fn decode(kind: u16, body: &[u8]) -> Option<Self> {
		let pad = u8::try_from(u16::from_le_bytes([*body.get(2)?, *body.get(3)?]))
			.ok()
			.filter(|pad| *pad < 16)?;
		match (kind, body) {
			(CONTROL_MESSAGE, [1, 1, _, _, flags @ 0..16, 0, 0, 0]) => Some(Self::Status { pad, flags: *flags }),
			(MICROPHONE_MESSAGE, [1, 1, _, _, _, _, _, _, low, high, 0, 0, samples @ ..]) => {
				let frames = usize::from(u16::from_le_bytes([*low, *high]));
				let valid = (1..=MICROPHONE_BLOCK).contains(&frames) && samples.len() == frames * 4;
				valid.then(|| Self::Microphone {
					pad,
					samples: (samples.as_chunks::<2>().0.iter())
						.map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0)
						.collect(),
				})
			},
			_ => None,
		}
	}

	/// What a client without the permission for a microphone may say.
	pub fn without_microphone(self) -> Option<Self> {
		match self {
			Self::Status { pad, flags } => Some(Self::Status {
				pad,
				flags: flags & !RECORDS,
			}),
			Self::Microphone { .. } => None,
		}
	}

	pub fn pad(&self) -> u8 {
		match self {
			Self::Status { pad, .. } | Self::Microphone { pad, .. } => *pad,
		}
	}
}

#[cfg(test)]
mod tests {
	use tokio::sync::mpsc;

	use super::*;
	use crate::session::stream::control::FeedbackCommand;

	type Client = mpsc::Receiver<FeedbackCommand>;

	fn next(client: &mut Client) -> Option<(u16, Vec<u8>)> {
		match client.try_recv().ok()? {
			FeedbackCommand::PadSound(PadSoundCommand { kind, body }) => Some((kind, body)),
			other => panic!("{other:?}"),
		}
	}

	#[test]
	fn sound_goes_out_in_blocks_and_silence_ends_it() {
		let (sound, mut client) = PadSound::owned(3, false);
		sound.play(Stream::Haptics, &[[258, -1]; 240]);
		assert!(next(&mut client).is_none());
		sound.set_haptics(true);
		sound.play(Stream::Haptics, &[[258, -1]; 60]);
		let (kind, body) = next(&mut client).unwrap();
		assert_eq!((kind, body.len()), (0x5601, 204));
		assert_eq!(body[..16], [1, 1, 3, 0, 0, 0, 0, 0, 48, 0, 0, 0, 2, 1, 0xff, 0xff]);
		assert!(next(&mut client).is_none());
		sound.play(Stream::Haptics, &[[0, 0]; 36]);
		assert_eq!(next(&mut client).unwrap().1[4], 1);
		// 20 ms of silence end the stream.
		sound.play(Stream::Haptics, &[[0, 0]; 48 * 50]);
		assert_eq!(std::iter::from_fn(|| next(&mut client)).count(), 20);
	}

	#[test]
	fn the_speaker_plays_while_the_client_has_it_open() {
		let (sound, mut client) = PadSound::owned(1, true);
		sound.play(Stream::Speaker, &[[1, 1]; 240]);
		sound.play(Stream::Haptics, &[[1, 1]; 240]);
		assert!(next(&mut client).is_none());
		sound.set_status(3);
		assert_eq!(next(&mut client), Some((0x5535, vec![1, 3, 1, 0, 3, 0, 0, 0])));
		sound.play(Stream::Speaker, &[[1, 1]; 240]);
		for _ in 0..2 {
			let (kind, body) = next(&mut client).unwrap();
			assert_eq!((kind, body.len()), (0x5533, 492));
		}
		sound.control([0x20, 0, 0, 100, 0, 0, 0, 0]);
		assert_eq!(
			next(&mut client),
			Some((0x5535, vec![1, 2, 1, 0, 0x20, 0, 0, 100, 0, 0, 0, 0]))
		);
	}

	/// The pad outlives its client; nothing of its sound may.
	#[test]
	fn the_next_client_gets_nothing_it_did_not_ask_for() {
		let (sound, mut first) = PadSound::owned(0, true);
		sound.set_haptics(true);
		sound.set_status(3);
		sound.record(&[0.5; MICROPHONE_BLOCK * 4]);
		next(&mut first).unwrap();
		sound.forget_client();
		sound.route.revoke();
		let (owner, mut second) = mpsc::channel(64);
		sound.route.claim(&owner);
		sound.play(Stream::Haptics, &[[1, 1]; 240]);
		sound.play(Stream::Speaker, &[[1, 1]; 240]);
		sound.control([0x20, 0, 0, 100, 0, 0, 0, 0]);
		assert!(next(&mut first).is_none() && next(&mut second).is_none());
		let mut recorded = [1.0; 8];
		sound.read_microphone(&mut recorded);
		assert_eq!(recorded, [0.0; 8]);
	}

	#[test]
	fn the_clients_messages_are_checked() {
		let status = PadSoundMessage::decode(0x5535, &[1, 1, 2, 0, 5, 0, 0, 0]);
		assert_eq!(status, Some(PadSoundMessage::Status { pad: 2, flags: 5 }));
		assert_eq!(PadSoundMessage::decode(0x5535, &[1, 1, 16, 0, 5, 0, 0, 0]), None);
		assert_eq!(PadSoundMessage::decode(0x5535, &[1, 1, 2, 0, 16, 0, 0, 0]), None);
		let message = [1, 1, 2, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0, 0x40, 0, 0xc0];
		let microphone = PadSoundMessage::decode(0x5534, &message).unwrap();
		assert_eq!(
			microphone,
			PadSoundMessage::Microphone {
				pad: 2,
				samples: vec![0.5, -0.5]
			}
		);
		assert_eq!(PadSoundMessage::decode(0x5534, &message[..15]), None);

		// Without the permission for a microphone.
		assert_eq!(microphone.without_microphone(), None);
		let status = PadSoundMessage::Status { pad: 2, flags: 3 }.without_microphone();
		assert_eq!(status, Some(PadSoundMessage::Status { pad: 2, flags: 1 }));
	}
}
