//! What this host offers a client in DESCRIBE.

use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR, CODEC_PYROWAVE_MASK};
use crate::session::stream::audio::ALL_AUDIO_CONFIGS;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioQuality;
use crate::session::stream::encryption::EncryptionMode;
use crate::session::stream::video::PYROWAVE_BITSTREAM_FORMAT;
use crate::session::stream::video::pyrowave_protocol::{
	ANNOUNCE_FORMAT_ATTRIBUTE, BITSTREAM_ID, FEC_BLOCKS_ATTRIBUTE, FecBlockLayout, LINK_MBPS_ATTRIBUTE, LINK_MBPS_OFFER,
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
	fn capabilities(&self) -> u8 {
		ServerCapabilities::PenTouchEvents as u8 | ServerCapabilities::ControllerTouchEvents as u8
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

	pub(super) fn description_for(&self, peer: IpAddr) -> String {
		let mode = self.encryption_policy.mode_for(peer);
		// This is a very simple SDP description, the minimal that Moonlight requires.
		// TODO: Fill this based on server settings.
		// TODO: Use:
		//       "a=x-ss-general.featureFlags: <FEATURE FLAGS>"
		//       "x-nv-video[0].refPicInvalidation=1"
		//       "a=rtpmap:98 AV1/90000" (For AV1 support)
		//       "a=fmtp:97 surround-params=<SURROUND PARAMS>"
		//       "<AUDIO STREAM MAPPING>"
		let mut result = String::new();

		result.push_str(&format!("a=x-ss-general.featureFlags:{}\r\n", self.capabilities()));
		result.push_str(&format!(
			"a=x-ss-general.encryptionSupported:{}\r\n",
			self.encryption_flags_supported(mode)
		));
		result.push_str(&format!(
			"a=x-ss-general.encryptionRequested:{}\r\n",
			Self::encryption_flags_requested(mode)
		));
		result.push_str("sprop-parameter-sets=AAAAAU\r\n");
		result.push_str("a=x-nv-video[0].refPicInvalidation:1\r\n");
		result.push_str("a=rtpmap:98 AV1/90000\r\n");
		result.push_str("a=fmtp:96 packetization-mode=1\r\n");
		if self.supported_codecs & CODEC_PYROWAVE_MASK != 0 {
			result.push_str("a=x-ss-pyrowave.version:1\r\na=rtpmap:99 PYROWAVE/90000\r\n");
			result.push_str(&format!("a=x-ss-pyrowave.bitstream:{BITSTREAM_ID}\r\na=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\na=x-ss-pyrowave.profiles:{}\r\n", pyrowave_profiles(self.supported_codecs)));
			result.push_str(&format!(
				"a={ANNOUNCE_FORMAT_ATTRIBUTE}:{PYROWAVE_BITSTREAM_FORMAT}\r\n"
			));
			result.push_str(&format!(
				"a={FEC_BLOCKS_ATTRIBUTE}:{}\r\n",
				FecBlockLayout::EXTENDED_VALUE
			));
			result.push_str(&format!("a={LINK_MBPS_ATTRIBUTE}:{LINK_MBPS_OFFER}\r\n"));
		}

		// Emit surround-params for each Opus configuration.
		// Moonlight selects the appropriate config at ANNOUNCE based on channel count and quality.
		// Values are packed as single digits with no separators, matching moonlight-common-c's
		// parseOpusConfigFromParamString() which reads one digit character at a time.
		for (i, config) in ALL_AUDIO_CONFIGS.iter().enumerate() {
			// GFE advertises an incorrect mapping for normal quality surround configurations,
			// rotating LFE (index 3) to the end. Moonlight undoes this rotation after parsing.
			// We must apply the same rotation for normal quality 5.1 and 7.1 configs.
			let mut mapping = config.mapping;
			let is_normal_surround = i == 2 || i == 4; // SURROUND51 or SURROUND71
			if is_normal_surround && config.channels >= AudioChannels::Surround51 {
				mapping[3..config.channels as usize].rotate_left(1);
			}

			let mut params = format!(
				"{}{}{}",
				config.channels as usize, config.streams, config.coupled_streams
			);
			for &m in mapping.iter().take(config.channels as usize) {
				params.push_str(&format!("{}", m));
			}
			result.push_str(&format!("a=fmtp:97 surround-params={}\r\n", params));
		}
		// The highest audio quality level a client may request in ANNOUNCE.
		result.push_str(&format!(
			"a=x-moonshine-audio.quality:{}\r\n",
			AudioQuality::MAX.level()
		));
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
