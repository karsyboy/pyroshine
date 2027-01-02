//! What this host offers a client in DESCRIBE.

use crate::extensions::{SessionOffers, describe_lines, hdr_format_offers};
use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR, CODEC_PYROWAVE_MASK};
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::{ALL_AUDIO_CONFIGS, OPUS_HIGH_SURROUND714, OPUS_SURROUND714, SurroundParams};
use crate::session::stream::encryption::EncryptionMode;
use crate::session::stream::video::{
	packed_chroma,
	pyrowave_protocol::{BITSTREAM_ID, foundation},
};
use std::net::IpAddr;

use super::RtspServer;

#[repr(u8)]
pub(super) enum ServerCapabilities {
	PenTouchEvents = 0x01,
	ControllerTouchEvents = 0x02,
}

#[repr(u8)]
pub(super) enum EncryptionFlags {
	ControlV2 = 0x01,
	Video = 0x02,
	Audio = 0x04,
	/// Apollo's microphone stream; it is always encrypted.
	Microphone = 0x08,
}

impl RtspServer {
	fn capabilities(&self, offers: SessionOffers) -> u8 {
		let mut flags = ServerCapabilities::PenTouchEvents as u8 | ServerCapabilities::ControllerTouchEvents as u8;
		if offers.game_mode && offers.qt_cursor {
			flags |= crate::session::stream::control::qt_cursor::FEATURE;
		}
		flags
	}

	pub(super) fn encryption_flags_supported(&self, mode: EncryptionMode) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8 | EncryptionFlags::Audio as u8;
		if mode != EncryptionMode::Never {
			flags |= EncryptionFlags::Video as u8;
		}
		if self.audio_config.microphone {
			flags |= EncryptionFlags::Microphone as u8;
		}
		flags
	}

	fn encryption_flags_requested(mode: EncryptionMode) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8;
		if mode == EncryptionMode::Mandatory {
			flags |= EncryptionFlags::Video as u8 | EncryptionFlags::Audio as u8;
		}
		flags
	}

	/// Description for a loopback (LAN policy) peer. Real requests use
	/// [`Self::description_for`] with the authorized peer.
	#[cfg(test)]
	pub(super) fn description(&self) -> String {
		self.description_for(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
	}

	#[cfg(test)]
	pub(super) fn description_for(&self, peer: IpAddr) -> String {
		self.description_for_codecs(peer, self.supported_codecs, None, SessionOffers::default())
	}

	/// The SDP description; `surround_params` replaces the standard layouts of
	/// its channel count with the client's own (see [`SurroundParams`]).
	pub(super) fn description_for_codecs(
		&self,
		peer: IpAddr,
		supported_codecs: u32,
		surround_params: Option<SurroundParams>,
		offers: SessionOffers,
	) -> String {
		let mode = self.encryption_policy.mode_for(peer);
		// This is a very simple SDP description, the minimal that Moonlight requires.
		let mut result = String::new();

		result.push_str(&format!(
			"a=x-ss-general.featureFlags:{}\r\n",
			self.capabilities(offers)
		));
		result.push_str(&format!(
			"a=x-ss-general.encryptionSupported:{}\r\n",
			self.encryption_flags_supported(mode)
		));
		result.push_str(&format!(
			"a=x-ss-general.encryptionRequested:{}\r\n",
			Self::encryption_flags_requested(mode)
		));
		result.push_str(&describe_lines(offers));
		let packed_modes = self.packed_chroma.mask(supported_codecs);
		if offers.game_mode && packed_modes != 0 {
			result.push_str(&format!(
				"a={}:{}\r\na={}:{packed_modes}\r\n",
				packed_chroma::VERSION_ATTRIBUTE,
				packed_chroma::VERSION,
				packed_chroma::MODES_ATTRIBUTE,
			));
		}
		result.push_str("sprop-parameter-sets=AAAAAU\r\n");
		result.push_str("a=x-nv-video[0].refPicInvalidation:1\r\n");
		result.push_str("a=rtpmap:98 AV1/90000\r\n");
		result.push_str("a=fmtp:96 packetization-mode=1\r\n");
		if supported_codecs & CODEC_PYROWAVE_MASK != 0 {
			// Nightjar takes PyroWave from these two lines; the profiles name the
			// modes the startup probe passed.
			result.push_str("a=rtpmap:99 PYROWAVE/90000\r\n");
			result.push_str(&format!(
				"a=x-ss-pyrowave.bitstream:{BITSTREAM_ID}\r\na=x-ss-pyrowave.profiles:{}\r\n",
				pyrowave_profiles(supported_codecs)
			));
		}

		if offers.game_mode {
			result.push_str(&foundation::describe(supported_codecs));
			if let Some(formats) = hdr_format_offers(supported_codecs) {
				result.push_str(&format!("a=x-rl-video.hdrFormats:{formats}\r\n"));
			}
		}

		// Emit surround-params for each Opus configuration.
		// Moonlight selects the appropriate config at ANNOUNCE based on channel count and quality.
		// Values are packed as single digits with no separators, matching moonlight-common-c's
		// parseOpusConfigFromParamString() which reads one digit character at a time.
		for (i, config) in ALL_AUDIO_CONFIGS.iter().enumerate() {
			// ANNOUNCE encodes with the client's layout for both qualities of its
			// channel count (`AudioConfig::with_surround_params`).
			let (streams, coupled_streams, mut mapping) = match surround_params {
				Some(client) if client.channels == config.channels => {
					(client.streams, client.coupled_streams, client.mapping)
				},
				_ => (config.streams, config.coupled_streams, config.mapping),
			};
			// GFE advertises an incorrect mapping for normal quality surround configurations,
			// rotating LFE (index 3) to the end. Moonlight undoes this rotation after parsing.
			// We must apply the same rotation for normal quality 5.1 and 7.1 configs.
			let is_normal_surround = i == 2 || i == 4; // SURROUND51 or SURROUND71
			if is_normal_surround && config.channels >= AudioChannels::Surround51 {
				mapping[3..config.channels as usize].rotate_left(1);
			}

			let mut params = format!("{}{}{}", config.channels as usize, streams, coupled_streams);
			for &m in mapping.iter().take(config.channels as usize) {
				params.push_str(&format!("{}", m));
			}
			result.push_str(&format!("a=fmtp:97 surround-params={}\r\n", params));
		}
		// 7.1.4 has channel numbers above 9, so its values are separated by commas,
		// as other hosts and clients with 7.1.4 write them. moonlight-common-c looks
		// for the lines that start with its own channel count (6 or 8) and skips these.
		for config in [OPUS_SURROUND714, OPUS_HIGH_SURROUND714] {
			result.push_str(&format!("a=fmtp:97 surround-params={}\r\n", config.comma_params()));
		}
		// Apollo's microphone offer: the mono Opus rtpmap is what clients look
		// for, after the `m=audio` line naming the port. Clients without
		// microphone support ignore these lines and the encryption bit.
		if self.audio_config.microphone {
			result.push_str(&format!(
				"m=audio {} RTP/AVP 96\r\na=rtpmap:96 opus/48000/1\r\na=fmtp:96 minptime=10;useinbandfec=1\r\n",
				self.audio_config.microphone_port
			));
		}

		result
	}
}

pub(crate) fn pyrowave_profiles(capabilities: u32) -> String {
	let mut profiles = Vec::new();
	for (bit, sdr, hdr) in [
		(CODEC_PYROWAVE, "420-sdr8", "420-hdr10"),
		(CODEC_PYROWAVE_444, "444-sdr8", "444-hdr10"),
	] {
		if capabilities & bit != 0 {
			profiles.push(sdr);
			if capabilities & CODEC_PYROWAVE_HDR != 0 {
				profiles.push(hdr);
			}
		}
	}
	profiles.join(" ")
}
