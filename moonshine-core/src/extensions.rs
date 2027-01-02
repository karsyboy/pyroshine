//! What this host advertises beyond stock Moonlight, as Nightjar and the hosts
//! of the Sunshine family define it.
//!
//! A client learns about an extension from `/serverinfo` ([`serverinfo_fields`])
//! or from DESCRIBE ([`describe_lines`]), and may then wait for the host's
//! answer or turn its own handling off. Both are built here so they cannot
//! disagree, and only for messages the control stream handles
//! (`control::protocol` has the test).

use crate::config::Config;
use crate::hardware_metrics;
use crate::session::capture::phase_lock;
use crate::session::display_luminance;
use crate::session::live_mode::ModeRequest;
use crate::session::stream::audio::{OPUS_HIGH_SURROUND714, OPUS_SURROUND714, pcm};
use crate::session::stream::cipher;
use crate::session::stream::control::input::gamepad::ControllerIdentity;
use crate::session::stream::control::input::touch::BARREL_ROLL_VERSION;
use crate::session::stream::control::{
	clipboard, cursor, keyboard_layout, launch_curtain, network, overlay, pause, roaming,
};
use crate::session::stream::video::adaptation::arrivals;
use crate::session::stream::video::pipeline_rates;
use crate::session::stream::video::transport::fec::LossReport;

// Rubylight's static HDR selection. The PyroWave bit is an offer flag.
pub(crate) const HDR_FORMAT_PQ: u8 = 1;
pub(crate) const HDR_FORMAT_HLG: u8 = 2;
pub(crate) const HDR_FORMAT_PYROWAVE_HLG: u8 = 128;
pub(crate) const HDR_FORMAT_ANNOUNCE: &str = "x-rl-video[0].hdrFormat";

/// The `HdrFormats` of a host, or `None` when it has nothing beyond stock HDR10.
///
/// A client reads [`HDR_FORMAT_HLG`] before the codec is known, so it is offered
/// only when each advertised 10-bit HEVC and AV1 profile passed its HLG probe:
/// with the others the host would refuse what it offered.
/// [`HDR_FORMAT_PYROWAVE_HLG`] says that PyroWave has HLG. Nightjar asks for
/// that only when it also sees [`HDR_FORMAT_HLG`], which a host without 10-bit
/// HEVC and AV1 therefore sends too.
pub(crate) fn hdr_format_offers(capabilities: u32) -> Option<u8> {
	use crate::healthcheck::supports_video_format;
	use crate::session::stream::video::{ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec};

	let chromas = [ChromaFormat::Yuv420, ChromaFormat::Yuv444];
	let hlg = |codec, chroma| {
		supports_video_format(
			capabilities,
			NegotiatedVideoFormat::hlg(codec, chroma, ColorRange::Limited),
		)
	};
	let pyrowave = chromas.into_iter().any(|chroma| hlg(VideoCodec::PyroWave, chroma));
	let mut conventional = [VideoCodec::Hevc, VideoCodec::Av1]
		.into_iter()
		.flat_map(|codec| chromas.map(|chroma| (codec, chroma)))
		.filter(|&(codec, chroma)| {
			let hdr10 = NegotiatedVideoFormat::hdr10(codec, chroma, ColorRange::Limited);
			supports_video_format(capabilities, hdr10)
		})
		.peekable();
	let any_codec = if conventional.peek().is_some() {
		conventional.all(|(codec, chroma)| hlg(codec, chroma))
	} else {
		pyrowave
	};
	let mut formats = HDR_FORMAT_PQ;
	if any_codec {
		formats |= HDR_FORMAT_HLG;
	}
	if pyrowave {
		formats |= HDR_FORMAT_PYROWAVE_HLG;
	}
	(formats != HDR_FORMAT_PQ).then_some(formats)
}

/// What depends on the session a DESCRIBE answers for.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SessionOffers {
	/// Game Mode draws its own output: it owns the capture clock (display phase
	/// lock) and can leave the pointer out of the picture.
	pub game_mode: bool,
	/// Keep the pointer in the Game Mode picture for this client.
	pub cursor_in_video: bool,
	/// The paired client opted into the Qt V+ cursor protocol.
	pub qt_cursor: bool,
	/// The launched application can be paused.
	pub pause: bool,
	/// The client asked how far the application's start is.
	pub launch_curtain: bool,
	/// The keymap follows the client's keyboard.
	pub client_keyboard: bool,
	/// The client may use the clipboard of the session's applications.
	pub clipboard: bool,
	/// The host adapts the bitrate to the network. A client then stops doing so
	/// itself.
	pub adaptive_bitrate: bool,
}

/// What the operator turns on.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HostOffers {
	/// `[stream].launch_curtain`.
	pub launch_curtain: bool,
	/// `[compositor.keyboard].layout = "client"`.
	pub client_keyboard: bool,
	/// `[webserver].enable_pairing`.
	pub pairing: bool,
}

impl From<&Config> for HostOffers {
	fn from(config: &Config) -> Self {
		Self {
			launch_curtain: config.stream.launch_curtain,
			client_keyboard: config.compositor.keyboard.follows_client(),
			pairing: config.webserver.enable_pairing,
		}
	}
}

/// The Rubylight control messages a client may send to a session with `offers`.
/// Clients send them only when they are listed.
pub(crate) fn control_messages(offers: SessionOffers) -> Vec<u16> {
	// The statistics overlay.
	let mut messages = vec![
		overlay::HOST_TIMING,
		overlay::CLOCK_SYNC,
		pipeline_rates::MESSAGE_TYPE,
		LossReport::MESSAGE_TYPE,
	];
	if offers.game_mode {
		messages.push(phase_lock::REPORT_MESSAGE_TYPE);
		if !offers.cursor_in_video {
			messages.push(cursor::REQUEST);
		}
		messages.push(ModeRequest::MESSAGE_TYPE);
		messages.push(display_luminance::MESSAGE_TYPE);
	}
	if offers.pause {
		messages.push(pause::MESSAGE_TYPE);
	}
	if offers.client_keyboard {
		messages.push(keyboard_layout::MESSAGE_TYPE);
	}
	if offers.adaptive_bitrate {
		messages.push(arrivals::MESSAGE_TYPE);
		messages.push(network::NOTICE_MESSAGE_TYPE);
	}
	if offers.clipboard {
		messages.push(clipboard::MESSAGE_TYPE);
	}
	messages
}

fn audio_codecs(game_mode: bool) -> u8 {
	pcm::BASE_CODECS
		| if game_mode {
			crate::session::stream::audio::dolby::rubylight_codecs()
		} else {
			0
		}
}

/// The extension lines of a DESCRIBE answer, each ending in CRLF.
pub(crate) fn describe_lines(offers: SessionOffers) -> String {
	// A client asks for positions only when the host's own message is listed too.
	let positions = (offers.game_mode && !offers.cursor_in_video).then_some(cursor::POSITION);
	let launch = offers.launch_curtain.then_some(launch_curtain::MESSAGE_TYPE);
	let ids: Vec<_> = control_messages(offers)
		.into_iter()
		.chain(positions)
		.chain(launch)
		.map(|id| format!("{id:#06x}"))
		.collect();
	// `captureTiming`: a client that opts in finds each frame's capture time
	// after the frame header (`FrameInfo::capture_time`).
	let mut lines = format!(
		"a=x-rl-control:{}\r\na=x-rl-roaming:{}\r\na=x-rl-cipher:{}\r\na=x-ss-video.captureTiming:1\r\n",
		ids.join(","),
		roaming::VERSION,
		cipher::OFFERED,
	);
	// PCM beside Opus, for a client that asks for it. The PCM format also says
	// that the host repeats audio packets when it is asked to.
	lines += &format!(
		"a=x-rl-audio.codecs:{}\r\na=x-rl-audio.pcmFormats:{}\r\n",
		audio_codecs(offers.game_mode),
		pcm::OFFERED_PCM_FORMAT
	);
	// 7.1.4 in normal and high quality; `surround-params` lists both, too.
	lines += &format!(
		"a=x-rl-audio.layout714:{}\r\na=x-rl-audio.layout714Hq:{}\r\n",
		OPUS_SURROUND714.comma_params(),
		OPUS_HIGH_SURROUND714.comma_params()
	);
	// Desktop Mode takes no pen.
	if offers.game_mode {
		lines += &format!("a=x-ss-general.penBarrelRoll:{BARREL_ROLL_VERSION}\r\n");
	}
	lines
}

/// The extension elements of every `/serverinfo`.
pub(crate) fn serverinfo_fields(host: HostOffers) -> String {
	// A client asks for these only when the host has them.
	let mut optional = String::new();
	for (on, name, version) in [
		(host.pairing, "PairingPakeVersion", crate::clients::pake::VERSION),
		(
			host.launch_curtain,
			"LaunchCurtainVersion",
			launch_curtain::VERSION.into(),
		),
		(
			host.client_keyboard,
			"KeyboardLayoutVersion",
			keyboard_layout::VERSION.into(),
		),
	] {
		if on {
			optional += &format!("<{name}>{version}</{name}>");
		}
	}
	// Nightjar then names each controller's USB identity before its arrival,
	// from which the native virtual models are chosen, lists its controllers at a
	// launch and names the pad picked for a game. By the platform it names
	// keys and picks its built-in shortcuts. The audio layouts are bits: stereo,
	// 5.1, 7.1 and 7.1.4.
	format!(
		"<AudioCodecs>{}</AudioCodecs>\
		 <AudioHiResPcmVersion>{}</AudioHiResPcmVersion>\
		 <AudioLayouts>15</AudioLayouts>\
		 <ControllerIdentityVersion>{}</ControllerIdentityVersion>\
		 <ControllerPreparation>1</ControllerPreparation>\
		 <CursorShapeVersion>{}</CursorShapeVersion>\
		 <FecControlVersion>{}</FecControlVersion>\
		 <GamepadOverrideVersion>1</GamepadOverrideVersion>\
		 <HardwareMetricsVersion>{}</HardwareMetricsVersion>\
		 <HdrCalibrationVersion>{}</HdrCalibrationVersion>\
		 <HostPlatform>linux</HostPlatform>\
		 <LtrAckVersion>1</LtrAckVersion>\
		 <PenBarrelRollVersion>{}</PenBarrelRollVersion>\
		 <PipelineRatesVersion>{}</PipelineRatesVersion>\
		 <QuickSuspendVersion>{}</QuickSuspendVersion>\
		 <SessionCiphers>{}</SessionCiphers>{optional}",
		audio_codecs(true),
		pcm::HIRES_VERSION,
		ControllerIdentity::VERSION,
		cursor::VERSION,
		LossReport::VERSION,
		hardware_metrics::VERSION,
		display_luminance::VERSION,
		BARREL_ROLL_VERSION,
		pipeline_rates::VERSION,
		pause::VERSION,
		cipher::OFFERED,
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::healthcheck::{
		CODEC_AV1_MAIN10, CODEC_AV1_MAIN10_HLG, CODEC_H264, CODEC_HEVC, CODEC_HEVC_MAIN10, CODEC_HEVC_MAIN10_HLG,
		CODEC_HEVC_REXT_10444, CODEC_HEVC_REXT_10444_HLG, CODEC_PYROWAVE, CODEC_PYROWAVE_444,
		CODEC_PYROWAVE_EXTENDED_COLOR, CODEC_PYROWAVE_HDR,
	};

	#[test]
	fn hlg_is_offered_only_for_the_codecs_that_have_it() {
		const HEVC: u32 = CODEC_HEVC | CODEC_HEVC_MAIN10;
		const HEVC_HLG: u32 = HEVC | CODEC_HEVC_MAIN10_HLG;
		const AV1_HLG: u32 = CODEC_AV1_MAIN10 | CODEC_AV1_MAIN10_HLG;
		const PYROWAVE: u32 = CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_HDR;
		const PYROWAVE_HLG: u32 = PYROWAVE | CODEC_PYROWAVE_EXTENDED_COLOR;
		for (name, capabilities, offers) in [
			("nothing", 0, None),
			("8-bit only", CODEC_H264 | CODEC_HEVC, None),
			("PQ only", HEVC | PYROWAVE, None),
			("HEVC", HEVC_HLG, Some(3)),
			("HEVC and AV1", HEVC_HLG | AV1_HLG, Some(3)),
			("HEVC, but not AV1", HEVC_HLG | CODEC_AV1_MAIN10, None),
			("4:2:0, but not 4:4:4", HEVC_HLG | CODEC_HEVC_REXT_10444, None),
			(
				"4:2:0 and 4:4:4",
				HEVC_HLG | CODEC_HEVC_REXT_10444 | CODEC_HEVC_REXT_10444_HLG,
				Some(3),
			),
			("HEVC, with PyroWave in PQ", HEVC_HLG | PYROWAVE, Some(3)),
			("every codec", HEVC_HLG | AV1_HLG | PYROWAVE_HLG, Some(131)),
			("PyroWave, but not HEVC", HEVC | PYROWAVE_HLG, Some(129)),
			(
				"PyroWave, but not AV1",
				HEVC_HLG | CODEC_AV1_MAIN10 | PYROWAVE_HLG,
				Some(129),
			),
			("PyroWave beside 8-bit HEVC", CODEC_HEVC | PYROWAVE_HLG, Some(131)),
			("PyroWave alone", PYROWAVE_HLG, Some(131)),
		] {
			assert_eq!(hdr_format_offers(capabilities), offers, "{name}");
		}
	}
}
