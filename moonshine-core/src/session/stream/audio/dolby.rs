//! AC-3 and E-AC-3 encoding shared by Foundation and Rubylight.

use std::fmt;
use std::sync::LazyLock;

use super::AudioChannels;

pub(crate) const DOLBY_PACKET_MS: u32 = 32;
pub(super) const CHUNK_BYTES: usize = 1024;
pub(super) const CHUNK_HEADER_BYTES: usize = 4;
pub(super) const CHUNK_PAYLOAD_BYTES: usize = CHUNK_HEADER_BYTES + CHUNK_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DolbyFraming {
	/// One syncframe per packet, as in Moonlight Enhanced.
	Foundation,
	/// Padded, numbered fragments sharing their syncframe's RTP timestamp.
	Rubylight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DolbyCodec {
	Ac3,
	Eac3,
}

impl fmt::Display for DolbyCodec {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Ac3 => "AC-3",
			Self::Eac3 => "E-AC-3",
		})
	}
}

impl DolbyCodec {
	pub(crate) fn rubylight_bit(self) -> u8 {
		match self {
			Self::Ac3 => 4,
			Self::Eac3 => 8,
		}
	}

	pub(crate) fn from_rubylight_bit(bit: u8) -> Option<Self> {
		[Self::Ac3, Self::Eac3]
			.into_iter()
			.find(|codec| codec.rubylight_bit() == bit)
	}

	pub(crate) fn rubylight_bitrate(self, channels: AudioChannels) -> u32 {
		match (self, channels) {
			(Self::Ac3, AudioChannels::Stereo) => 192_000,
			(Self::Ac3, _) => 640_000,
			(Self::Eac3, AudioChannels::Stereo) => 256_000,
			(Self::Eac3, _) => 768_000,
		}
	}

	pub(crate) fn foundation_bitrate(self, requested: u32, channels: AudioChannels) -> u32 {
		let bitrate = if requested == 0 {
			match channels {
				AudioChannels::Stereo => 192_000,
				_ => 448_000,
			}
		} else {
			requested
		};
		let (minimum, maximum) = (
			if channels == AudioChannels::Stereo { 96 } else { 192 },
			match self {
				Self::Ac3 => 640,
				Self::Eac3 => 384,
			},
		);
		// At 48 kHz these rates produce a fixed syncframe size for both
		// encoders. FFmpeg can alternate sizes at other E-AC-3 bitrates.
		const RATES: [u32; 13] = [96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
		let kbps = (bitrate / 1000).clamp(minimum, maximum);
		RATES[RATES.partition_point(|rate| *rate <= kbps) - 1] * 1000
	}
}

pub(super) fn dolby_payload_bytes(bitrate: u32) -> usize {
	(bitrate * DOLBY_PACKET_MS / 8000) as usize
}

#[cfg(foundation_dolby)]
mod encoder;
#[cfg(foundation_dolby)]
pub(super) use encoder::DolbyEncoder;

/// The bits of the codecs that this host encodes. Finding out loads FFmpeg, so
/// [`probe`] does it when the server starts and not while a client waits.
static CODECS: LazyLock<u8> = LazyLock::new(|| {
	#[cfg(foundation_dolby)]
	{
		let codecs = [DolbyCodec::Ac3, DolbyCodec::Eac3]
			.into_iter()
			.filter(|codec| encoder::available(*codec))
			.fold(0, |mask, codec| mask | codec.rubylight_bit());
		if codecs == 0 {
			tracing::info!(
				library = encoder::library(),
				"AC-3 and E-AC-3 audio is not offered: cannot use the FFmpeg library this build needs"
			);
		}
		codecs
	}
	#[cfg(not(foundation_dolby))]
	{
		tracing::info!("AC-3 and E-AC-3 audio is not offered: Pyroshine was built without FFmpeg");
		0
	}
});

pub(crate) fn probe() {
	LazyLock::force(&CODECS);
}

pub(crate) fn available(codec: DolbyCodec) -> bool {
	rubylight_codecs() & codec.rubylight_bit() != 0
}

/// Rubylight v1 uses first/last flags, a little-endian frame index and zero padding.
#[cfg(foundation_dolby)]
pub(super) fn write_chunk(payload: &mut [u8], piece: &[u8], index: u16, first: bool, last: bool) {
	let [low, high] = index.to_le_bytes();
	payload[..CHUNK_HEADER_BYTES].copy_from_slice(&[1, u8::from(first) | (u8::from(last) << 1), low, high]);
	payload[CHUNK_HEADER_BYTES..CHUNK_HEADER_BYTES + piece.len()].copy_from_slice(piece);
	payload[CHUNK_HEADER_BYTES + piece.len()..CHUNK_PAYLOAD_BYTES].fill(0);
}

pub(crate) fn rubylight_codecs() -> u8 {
	*CODECS
}
