//! Audio settings, and the Opus layouts clients can negotiate.

use super::pulse_server::CAPTURE_SAMPLE_RATE;
use serde::{Deserialize, Serialize};
use strum_macros::Display;

use super::dolby::{CHUNK_BYTES, CHUNK_PAYLOAD_BYTES, DOLBY_PACKET_MS, DolbyFraming, dolby_payload_bytes};
use super::encoder;
use super::listening::Listening;
use super::pcm::{AudioCodec, PcmFraming};
use super::redundancy::{self, Repeater, Repeats};
use crate::session::stream::cipher::TAG_LEN;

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

	/// Streams start with night mode: quiet sounds come up and loud ones go down.
	pub night_mode: bool,

	/// Stereo streams start with headphone surround: the application plays in
	/// 7.1, which is rendered for headphones.
	pub headphone_surround: bool,

	/// Offer clients a microphone stream (Apollo's microphone passthrough)
	/// and play it to applications as the session's microphone.
	pub microphone: bool,

	/// Port to receive the client's microphone on (UDP).
	pub microphone_port: u16,
}

impl AudioStreamConfig {
	/// How streams start unless their client chose otherwise.
	pub(crate) fn listening(&self) -> Listening {
		Listening {
			night_mode: self.night_mode,
			headphone_surround: self.headphone_surround,
		}
	}
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			quality: AudioQuality::default(),
			opus_complexity: 10,
			night_mode: false,
			headphone_surround: false,
			microphone: true,
			microphone_port: 48001,
		}
	}
}

/// Opus bitrate level for the layouts every Moonlight client decodes.
///
/// Stereo and the normal-quality surround layouts keep their stream mapping at
/// every level; Opus packets describe their own size, so any client decodes a
/// higher bitrate without negotiating it, and the host's setting chooses it. The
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
			(AudioChannels::Surround714, Self::Standard) => OPUS_SURROUND714.bitrate,
			(AudioChannels::Surround714, Self::High) => 850_000,
			(AudioChannels::Surround714, Self::Maximum) => 1_056_000,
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
	/// 7.1 with four height speakers, for clients that list it.
	Surround714 = 12,
}

impl From<u8> for AudioChannels {
	fn from(value: u8) -> Self {
		match value {
			6 => Self::Surround51,
			8 => Self::Surround71,
			12 => Self::Surround714,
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
	pub mapping: [u8; 12],
	pub bitrate: u32,
}

/// Pre-defined Opus stream configurations matching Sunshine's behavior.
pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0, 0, 0, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0, 0, 0, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3, 0, 0, 0, 0],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0],
	bitrate: 2_048_000,
};

/// 7.1.4: the pairs of 7.1, with center and LFE as one, and the four heights mono.
pub(crate) const OPUS_SURROUND714: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround714,
	streams: 8,
	coupled_streams: 4,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
	bitrate: 600_000,
};

/// A mono stream per channel, at 176 kbit/s each: more would not fit Moonlight's
/// packets, and the encoder would then starve the last channels.
pub(crate) const OPUS_HIGH_SURROUND714: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround714,
	streams: 12,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
	bitrate: 2_112_000,
};

impl OpusStreamConfig {
	/// `channels,streams,coupled streams,mapping...`: the form that also carries
	/// channel numbers above 9.
	pub(crate) fn comma_params(&self) -> String {
		[self.channels as u8, self.streams, self.coupled_streams]
			.iter()
			.chain(&self.mapping[..self.channels as usize])
			.map(u8::to_string)
			.collect::<Vec<_>>()
			.join(",")
	}
}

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
			opus_complexity: 10,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

/// Why a client's `surroundParams` cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurroundParamsError {
	/// Not only ASCII digits, or a length that does not match the channel count.
	Format,
	/// A channel count other than 2, 6 or 8.
	Channels(u8),
	/// Stream and coupled stream counts that Opus multistream cannot use.
	StreamLayout { streams: u8, coupled_streams: u8 },
	/// A mapping index outside the coded channels, or a coded channel left unmapped.
	Mapping,
}

impl std::fmt::Display for SurroundParamsError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Format => write!(f, "not a channel count, stream counts and mapping in digits"),
			Self::Channels(count) => write!(f, "unsupported channel count {count}"),
			Self::StreamLayout {
				streams,
				coupled_streams,
			} => write!(
				f,
				"invalid Opus stream layout: {streams} streams, {coupled_streams} coupled"
			),
			Self::Mapping => write!(f, "invalid channel mapping"),
		}
	}
}

impl std::error::Error for SurroundParamsError {}

/// A client's Opus multistream layout, from the Sunshine launch/resume parameter
/// `surroundParams`: `<channels><streams><coupled streams><mapping>`, one ASCII
/// digit each (`642014523` is 5.1 with 4 streams, 2 coupled, mapping
/// `[0, 1, 4, 5, 2, 3]`). Some decoders (LG webOS) need their own layout; the
/// host then encodes with it and advertises it in DESCRIBE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurroundParams {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 12],
}

impl SurroundParams {
	/// Parse and strictly validate a `surroundParams` value.
	pub fn parse(raw: &str) -> Result<Self, SurroundParamsError> {
		let bytes = raw.as_bytes();
		if bytes.len() < 3 || !bytes.iter().all(u8::is_ascii_digit) {
			return Err(SurroundParamsError::Format);
		}
		let digit = |index: usize| bytes[index] - b'0';
		let channels = match digit(0) {
			2 => AudioChannels::Stereo,
			6 => AudioChannels::Surround51,
			8 => AudioChannels::Surround71,
			other => return Err(SurroundParamsError::Channels(other)),
		};
		let channel_count = channels as usize;
		if bytes.len() != 3 + channel_count {
			return Err(SurroundParamsError::Format);
		}
		let (streams, coupled_streams) = (digit(1), digit(2));
		// Each coupled stream codes two channels, each other stream one.
		let coded_channels = streams + coupled_streams;
		if streams == 0 || coupled_streams > streams || usize::from(coded_channels) > channel_count {
			return Err(SurroundParamsError::StreamLayout {
				streams,
				coupled_streams,
			});
		}
		let mut mapping = [0u8; 12];
		let mut seen: u16 = 0;
		for (slot, index) in mapping.iter_mut().zip(3..bytes.len()) {
			let coded = digit(index);
			if coded >= coded_channels {
				return Err(SurroundParamsError::Mapping);
			}
			*slot = coded;
			seen |= 1 << coded;
		}
		if seen != (1u16 << coded_channels) - 1 {
			return Err(SurroundParamsError::Mapping);
		}
		Ok(Self {
			channels,
			streams,
			coupled_streams,
			mapping,
		})
	}
}

impl AudioConfig {
	/// Encode with the client's own layout when it is for this channel count.
	/// The bitrate stays the one of the selected layout and quality.
	pub fn with_surround_params(mut self, params: Option<SurroundParams>) -> Self {
		if let Some(params) = params
			&& params.channels == self.channels
		{
			self.stream_config.streams = params.streams;
			self.stream_config.coupled_streams = params.coupled_streams;
			self.stream_config.mapping = params.mapping;
		}
		self
	}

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
			(AudioChannels::Surround714, false) => OPUS_SURROUND714,
			(AudioChannels::Surround714, true) => OPUS_HIGH_SURROUND714,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			quality: AudioQuality::default(),
			opus_complexity: 10,
			stream_config,
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioStreamContext {
	/// Audio captured at a time, in milliseconds: an Opus packet's.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
	/// How the client's stream starts for its listener.
	pub listening: Listening,
	/// The client wants to hear the sound on the PC too (Game Mode).
	pub sound_on_pc: bool,
	/// What the client picked to receive.
	pub codec: AudioCodec,
	/// The client takes packets twice while it loses some.
	pub redundancy: bool,
}

impl AudioStreamContext {
	/// The channels the application plays in.
	pub(crate) fn capture_channels(&self) -> AudioChannels {
		match self.audio_config.channels {
			AudioChannels::Stereo if self.listening.headphone_surround => AudioChannels::Surround71,
			channels => channels,
		}
	}

	/// The audio in each packet, in microseconds.
	pub(crate) fn packet_us(&self) -> u32 {
		match self.codec {
			AudioCodec::Opus => self.packet_duration_ms * 1000,
			AudioCodec::Dolby { .. } => DOLBY_PACKET_MS * 1000,
			AudioCodec::Pcm(framing) => framing.packet_us(self.audio_config.channels),
		}
	}

	/// How much the RTP timestamp grows with each complete audio frame.
	pub(super) fn timestamp_step(&self) -> u32 {
		match self.codec {
			AudioCodec::Opus => self.packet_duration_ms,
			AudioCodec::Dolby { .. } => DOLBY_PACKET_MS,
			AudioCodec::Pcm(framing) => framing.timestamp_step(self.audio_config.channels),
		}
	}

	/// The bitrate of the sound itself, as it is encoded.
	pub fn encoded_bitrate(&self) -> u32 {
		match self.codec {
			AudioCodec::Opus => self.opus_bitrate(),
			AudioCodec::Dolby { bitrate, .. } => bitrate,
			AudioCodec::Pcm(_) => PcmFraming::bitrate(self.audio_config.channels),
		}
	}

	/// What the sound takes of the client's bitrate: for Opus its nominal bitrate,
	/// as Sunshine counts it, and for other codecs the wire rate with parity.
	pub(crate) fn reserved_bitrate(&self) -> u32 {
		match self.codec {
			AudioCodec::Opus => self.audio_config.stream_config.bitrate,
			AudioCodec::Pcm(_) | AudioCodec::Dolby { .. } => {
				u32::try_from(self.wire_bitrate(false) * 3 / 2).unwrap_or(u32::MAX)
			},
		}
	}

	/// What sending each data packet once takes. `authenticated`: encrypted packets carry a tag.
	fn wire_bitrate(&self, authenticated: bool) -> u64 {
		let payload = match self.codec {
			AudioCodec::Opus => self.opus_bitrate() as usize * self.packet_duration_ms as usize / 8000,
			AudioCodec::Pcm(framing) => framing.payload_bytes(self.audio_config.channels),
			AudioCodec::Dolby {
				framing: DolbyFraming::Rubylight,
				..
			} => CHUNK_PAYLOAD_BYTES,
			AudioCodec::Dolby { bitrate, .. } => dolby_payload_bytes(bitrate),
		};
		let payload = match (self.encrypt_audio, authenticated) {
			(false, _) => payload,
			(true, false) => (payload / 16 + 1) * 16,
			(true, true) => payload + TAG_LEN,
		};
		redundancy::wire_bitrate(payload, self.packet_us()) * self.packets_per_audio_frame() as u64
	}

	fn packets_per_audio_frame(&self) -> usize {
		match self.codec {
			AudioCodec::Dolby {
				bitrate,
				framing: DolbyFraming::Rubylight,
				..
			} => dolby_payload_bytes(bitrate).div_ceil(CHUNK_BYTES),
			_ => 1,
		}
	}

	/// The sender's memory for repeats, for a client that takes them.
	pub(super) fn repeater(&self, repeats: &Repeats, authenticated: bool) -> Option<Repeater> {
		repeats.begin_epoch(self.redundancy.then(|| self.wire_bitrate(authenticated)));
		self.redundancy.then(|| {
			// Repeat a chunk with the next syncframe's burst, outside the loss that hit its own burst.
			Repeater::with_minimum_distance(self.packet_us(), self.packets_per_audio_frame())
		})
	}

	/// The Opus bitrate the encoder uses for this context.
	pub fn opus_bitrate(&self) -> u32 {
		encoder::opus_bitrate(&self.audio_config.stream_config, self.packet_duration_ms)
	}

	/// The capture and encoding sample rate; every layout uses 48 kHz.
	pub fn sample_rate_hz(&self) -> u32 {
		CAPTURE_SAMPLE_RATE
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn surround_params_parse_the_documented_layouts() {
		let webos = SurroundParams::parse("642014523").unwrap();
		assert_eq!(webos.channels, AudioChannels::Surround51);
		assert_eq!((webos.streams, webos.coupled_streams), (4, 2));
		assert_eq!(webos.mapping[..8], [0, 1, 4, 5, 2, 3, 0, 0]);

		let stereo = SurroundParams::parse("21101").unwrap();
		assert_eq!(stereo.channels, AudioChannels::Stereo);
		assert_eq!(&stereo.mapping[..2], &[0, 1]);

		let surround71 = SurroundParams::parse("85301456723").unwrap();
		assert_eq!(surround71.channels, AudioChannels::Surround71);
		assert_eq!((surround71.streams, surround71.coupled_streams), (5, 3));
		assert_eq!(surround71.mapping[..8], [0, 1, 4, 5, 6, 7, 2, 3]);
	}

	#[test]
	fn seven_one_four_is_described_in_the_comma_form() {
		assert_eq!(OPUS_SURROUND714.comma_params(), "12,8,4,0,1,2,3,4,5,6,7,8,9,10,11");
		assert_eq!(
			OPUS_HIGH_SURROUND714.comma_params(),
			"12,12,0,0,1,2,3,4,5,6,7,8,9,10,11"
		);
	}

	#[test]
	fn malformed_surround_params_are_refused() {
		for raw in ["", "64", "64201452", "6420145230", "64201452x", "642-14523"] {
			assert_eq!(SurroundParams::parse(raw), Err(SurroundParamsError::Format), "{raw}");
		}
		assert_eq!(SurroundParams::parse("4220123"), Err(SurroundParamsError::Channels(4)));
		for raw in ["600000000", "623012345", "654012345"] {
			assert!(
				matches!(
					SurroundParams::parse(raw),
					Err(SurroundParamsError::StreamLayout { .. })
				),
				"{raw}"
			);
		}
		// An index outside the coded channels, and a duplicate that leaves one unmapped.
		assert_eq!(SurroundParams::parse("642014526"), Err(SurroundParamsError::Mapping));
		assert_eq!(SurroundParams::parse("642014423"), Err(SurroundParamsError::Mapping));
	}

	#[test]
	fn the_client_layout_replaces_only_a_layout_of_its_channel_count() {
		let webos = SurroundParams::parse("642014523").ok();
		let config = AudioConfig::from_channels(AudioChannels::Surround51, 0x3f, true).with_surround_params(webos);
		assert!(config.high_quality);
		assert_eq!(
			(config.stream_config.streams, config.stream_config.coupled_streams),
			(4, 2)
		);
		assert_eq!(config.stream_config.mapping[..8], [0, 1, 4, 5, 2, 3, 0, 0]);
		assert_eq!(config.stream_config.bitrate, OPUS_HIGH_SURROUND51.bitrate);
		// libopus accepts it with the high-quality bitrate, as the encoder sets it.
		let mut encoder = opus::MSEncoder::new(
			CAPTURE_SAMPLE_RATE,
			config.stream_config.streams,
			config.stream_config.coupled_streams,
			&config.stream_config.mapping[..config.stream_config.channels as usize],
			opus::Application::LowDelay,
		)
		.unwrap();
		encoder.set_vbr(false).unwrap();
		encoder
			.set_bitrate(opus::Bitrate::Bits(config.stream_config.bitrate as i32))
			.unwrap();

		let stereo = AudioConfig::from_channels(AudioChannels::Stereo, 0x3, true).with_surround_params(webos);
		assert_eq!(stereo.stream_config, OPUS_HIGH_STEREO);
		let normal = AudioConfig::from_channels(AudioChannels::Surround51, 0x3f, false).with_surround_params(None);
		assert_eq!(normal.stream_config, OPUS_SURROUND51);
	}

	/// What a packet's protection adds counts for the repeats: AES-CBC pads to whole blocks, and an
	/// authenticated packet has a tag. For PCM both are 16 bytes.
	#[test]
	fn encryption_counts_for_the_bitrate_on_the_wire() {
		let mut context = AudioStreamContext {
			packet_duration_ms: 5,
			..Default::default()
		};
		context.audio_config.stream_config.bitrate = 96_000;
		// 60 bytes and 12 of header, 200 times a second.
		assert_eq!(context.wire_bitrate(true), 72 * 8 * 200);
		context.encrypt_audio = true;
		assert_eq!(context.wire_bitrate(false), 76 * 8 * 200);
		assert_eq!(context.wire_bitrate(true), 88 * 8 * 200);
		for channels in [
			AudioChannels::Stereo,
			AudioChannels::Surround51,
			AudioChannels::Surround71,
			AudioChannels::Surround714,
		] {
			for framing in [PcmFraming::Milliseconds, PcmFraming::Frames] {
				context.codec = AudioCodec::Pcm(framing);
				context.audio_config.channels = channels;
				assert_eq!(context.wire_bitrate(true), context.wire_bitrate(false));
			}
		}
	}
}
