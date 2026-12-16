//! Audio settings, and the Opus layouts clients can negotiate.

use super::pulse_server::CAPTURE_SAMPLE_RATE;
use serde::{Deserialize, Serialize};
use strum_macros::Display;

use super::encoder;

/// Configuration for the audio stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioStreamConfig {
	/// Port to use for streaming audio data.
	pub port: u16,

	/// Audio quality for clients that do not request one.
	pub quality: AudioQuality,

	/// Opus encoder complexity, from 0 (lowest CPU use) to 10 (highest quality).
	pub opus_complexity: i32,

	/// Offer clients a microphone stream (Apollo's microphone passthrough)
	/// and play it to applications as the session's microphone.
	pub microphone: bool,

	/// Port to receive the client's microphone on (UDP).
	pub microphone_port: u16,
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			quality: AudioQuality::default(),
			opus_complexity: 10,
			microphone: true,
			microphone_port: 48001,
		}
	}
}

/// Opus bitrate level for the layouts every Moonlight client decodes.
///
/// Stereo and the normal-quality surround layouts keep their stream mapping at
/// every level; Opus packets describe their own size, so any client decodes a
/// higher bitrate without negotiating it. Pyrolight requests a level with
/// `x-moonshine-audio.quality` (the wire value is the variant index). The
/// high-quality surround layouts already use their maximum bitrate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioQuality {
	/// The GameStream bitrates: 96 kbit/s stereo.
	#[default]
	Standard,
	/// 256 kbit/s stereo, about twice the surround bitrate.
	High,
	/// 512 kbit/s stereo, about three times the surround bitrate.
	Maximum,
}

impl AudioQuality {
	/// The highest level, advertised in RTSP DESCRIBE.
	pub(crate) const MAX: Self = Self::Maximum;

	/// The `x-moonshine-audio.quality` wire value.
	pub(crate) fn level(self) -> u32 {
		self as u32
	}

	/// A requested wire level; levels above the highest known one (from a newer
	/// client) select the highest.
	pub(crate) fn from_level(level: u32) -> Self {
		match level {
			0 => Self::Standard,
			1 => Self::High,
			_ => Self::Maximum,
		}
	}

	/// Opus bitrate of a stereo or normal-quality surround layout.
	fn bitrate(self, channels: AudioChannels) -> u32 {
		match (channels, self) {
			(AudioChannels::Stereo, Self::Standard) => OPUS_STEREO.bitrate,
			(AudioChannels::Stereo, Self::High) => 256_000,
			(AudioChannels::Stereo, Self::Maximum) => OPUS_HIGH_STEREO.bitrate,
			(AudioChannels::Surround51, Self::Standard) => OPUS_SURROUND51.bitrate,
			(AudioChannels::Surround51, Self::High) => 512_000,
			(AudioChannels::Surround51, Self::Maximum) => 768_000,
			(AudioChannels::Surround71, Self::Standard) => OPUS_SURROUND71.bitrate,
			(AudioChannels::Surround71, Self::High) => 768_000,
			(AudioChannels::Surround71, Self::Maximum) => 1_024_000,
		}
	}
}

/// Number of audio channels requested by the client.
#[derive(Clone, Copy, Debug, Default, Display, PartialEq, Eq, PartialOrd)]
pub enum AudioChannels {
	#[default]
	Stereo = 2,
	Surround51 = 6,
	Surround71 = 8,
}

impl From<u8> for AudioChannels {
	fn from(value: u8) -> Self {
		match value {
			6 => Self::Surround51,
			8 => Self::Surround71,
			_ => Self::Stereo,
		}
	}
}

/// Opus multistream configuration for a specific channel layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusStreamConfig {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 8],
	pub bitrate: u32,
}

/// Pre-defined Opus stream configurations matching Sunshine's behavior.
pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7],
	bitrate: 2_048_000,
};

/// All standard configurations, ordered for RTSP DESCRIBE emission.
pub(crate) const ALL_AUDIO_CONFIGS: [&OpusStreamConfig; 6] = [
	&OPUS_STEREO,
	&OPUS_HIGH_STEREO,
	&OPUS_SURROUND51,
	&OPUS_HIGH_SURROUND51,
	&OPUS_SURROUND71,
	&OPUS_HIGH_SURROUND71,
];

/// Audio configuration negotiated between client and server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioConfig {
	pub channels: AudioChannels,
	pub channel_mask: u32,
	/// GameStream high-quality mode (`x-nv-audio.surround.AudioQuality`). For
	/// surround it selects a different stream layout, which the client must
	/// decode, so only the client can request it.
	pub high_quality: bool,
	/// Bitrate level of a stereo or normal-quality surround layout.
	pub quality: AudioQuality,
	/// Whether the client requested `quality`; otherwise it is the host default.
	pub quality_requested: bool,
	/// Configured Opus encoder complexity.
	pub opus_complexity: i32,
	pub stream_config: OpusStreamConfig,
}

impl Default for AudioConfig {
	fn default() -> Self {
		Self {
			channels: AudioChannels::default(),
			channel_mask: 0x3,
			high_quality: true,
			quality: AudioQuality::default(),
			quality_requested: false,
			opus_complexity: 10,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

impl AudioConfig {
	/// Apply a bitrate level. The high-quality layouts already use their
	/// maximum bitrate (512 kbit/s for stereo) and are not lowered.
	pub fn with_quality(mut self, quality: AudioQuality) -> Self {
		self.quality = quality;
		if !self.high_quality {
			self.stream_config.bitrate = quality.bitrate(self.channels);
		}
		self
	}

	/// Select the appropriate OpusStreamConfig based on channel count and quality.
	pub fn from_channels(channels: AudioChannels, channel_mask: u32, high_quality: bool) -> Self {
		let stream_config = match (channels, high_quality) {
			(AudioChannels::Surround51, false) => OPUS_SURROUND51,
			(AudioChannels::Surround51, true) => OPUS_HIGH_SURROUND51,
			(AudioChannels::Surround71, false) => OPUS_SURROUND71,
			(AudioChannels::Surround71, true) => OPUS_HIGH_SURROUND71,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			quality: AudioQuality::default(),
			quality_requested: false,
			opus_complexity: 10,
			stream_config,
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioStreamContext {
	/// Duration of each audio packet in milliseconds, typically 20ms for Opus.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
}

impl AudioStreamContext {
	/// The Opus bitrate the encoder uses for this context.
	pub fn opus_bitrate(&self) -> u32 {
		encoder::opus_bitrate(&self.audio_config.stream_config, self.packet_duration_ms)
	}

	/// The capture and encoding sample rate; every layout uses 48 kHz.
	pub fn sample_rate_hz(&self) -> u32 {
		CAPTURE_SAMPLE_RATE
	}
}
