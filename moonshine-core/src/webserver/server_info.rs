//! `/serverinfo`: the host's identity, capabilities and session state.

use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444};
use crate::session::frame_limit::{FrameLimitConfig, FrameLimitMode};
use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use network_interface::NetworkInterfaceConfig;
use std::net::{IpAddr, SocketAddr};

use super::responses::{bad_request, escape_xml};
use super::{Webserver, bandwidth};

// The negative fourth value is to indicate that we are following the protocol introduced with Sunshine.
const SERVERINFO_APP_VERSION: &str = "7.1.431.-1";

const SERVERINFO_GFE_VERSION: &str = "3.23.0.74";

/// Version of the `<PyroshineSource>` application metadata in `/applist`,
/// advertised as `<PyroshineAppSources>` in `/serverinfo`. Bump it only for
/// an incompatible change; adding elements is compatible.
pub(crate) const APP_SOURCES_VERSION: u32 = 1;

/// Version of conditional `/cancel?expectedAppId=`, advertised as
/// `<PyroshineConditionalCancel>` in `/serverinfo`.
pub(crate) const CONDITIONAL_CANCEL_VERSION: u32 = 1;

impl Webserver {
	pub(super) async fn server_info(
		&self,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: Option<&String>,
	) -> Response<Full<Bytes>> {
		let session_context = match self.session_manager.get_session_context().await {
			Ok(session_context) => session_context,
			Err(()) => {
				let message = "Failed to get session context".to_string();
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		// Seems we should only say we paired when using HTTPS.

		let local_ip = local_address.map(|addr| addr.ip().to_string()).unwrap_or_default();

		// TODO: Check the use of some of these values, we leave most of them blank and Moonlight doesn't care.
		let mut response = "<root status_code=\"200\">".to_string();
		response += &format!("<hostname>{}</hostname>", escape_xml(&self.name));
		response += &format!("<appversion>{}</appversion>", SERVERINFO_APP_VERSION);
		response += &format!("<GfeVersion>{}</GfeVersion>", SERVERINFO_GFE_VERSION);
		// Only HTTPS carries the client certificate, which is what pairing
		// registers. The `uniqueid` parameter is not unique: Moonlight clients
		// all send the same one, so it cannot say whether this client is paired
		// (upstream Moonshine 060b074).
		let paired_peer = https
			&& peer_cert_fingerprint.is_some_and(|fp| {
				self.verify_paired_client(&Some(fp.clone()), peer_address.ip())
					.is_none()
			});
		let paired = if paired_peer { "1" } else { "0" };
		response += &format!("<uniqueid>{}</uniqueid>", self.unique_id);
		response += &format!("<HttpsPort>{}</HttpsPort>", self.webserver_config.port_https);
		response += &format!("<ExternalPort>{}</ExternalPort>", self.webserver_config.port);
		response += &format!("<mac>{}</mac>", mac_address.unwrap_or("".to_string()));
		response += "<MaxLumaPixelsHEVC>1869449984</MaxLumaPixelsHEVC>"; // TODO: Check if HEVC is supported, set this to 0 if it is not.
		response += &format!("<LocalIP>{}</LocalIP>", escape_xml(local_ip));
		// PyroWave's bits as upstream moonlight-common-c reserves them, where
		// older Pyrolight reads them correctly, plus the legacy bits (and the
		// record HDR444 alias); see `advertised_pyrowave_modes`.
		let server_codec_mode_support = crate::healthcheck::server_codec_mode_support(self.supported_codecs);
		response += &format!(
			"<ServerCodecModeSupport>{}</ServerCodecModeSupport>",
			server_codec_mode_support
		);
		if paired_peer {
			// UDP calibration works for every codec; clients without it ignore these.
			response += &format!(
				"<PyroshineUdpProbeVersion>{}</PyroshineUdpProbeVersion><PyroshineUdpProbeMaxKbps>{}</PyroshineUdpProbeMaxKbps>",
				crate::calibration::plan::PROTOCOL_VERSION,
				crate::calibration::plan::MAX_RATE_KBPS
			);
		}
		if paired_peer && self.supported_codecs & (CODEC_PYROWAVE | CODEC_PYROWAVE_444) != 0 {
			let speed = local_address
				.map(|a| bandwidth::routed_link_mbps(a.ip(), peer_address.ip()))
				.unwrap_or(0);
			response += &format!(
				"<PyroWaveHostLinkMbps>{speed}</PyroWaveHostLinkMbps><PyroWaveBandwidthProbeBytes>{}</PyroWaveBandwidthProbeBytes>",
				bandwidth::PROBE_BYTES
			);
		}
		if paired_peer && let Some((current, negotiated)) = self.session_manager.video_bitrate().await {
			// Rubylight's names; Nightjar's automatic bitrate starts from the
			// live encoder rate and treats the negotiated one as its ceiling.
			response += &format!(
				"<RustHostEncoderBitrateKbps>{}</RustHostEncoderBitrateKbps><RustHostInitialEncoderBitrateKbps>{}</RustHostInitialEncoderBitrateKbps>",
				current.div_ceil(1000),
				negotiated.div_ceil(1000)
			);
		}
		response += &frame_limiter_fields(&self.frame_limit);
		// Public like the rest of this document: it only tells an integration
		// whether `/applist` (paired clients only) carries launcher identities.
		response += &format!("<PyroshineAppSources>{APP_SOURCES_VERSION}</PyroshineAppSources>");
		// `/cancel?expectedAppId=` is checked under the session lifecycle lock.
		// Earlier builds ignored the parameter and stopped any game, so clients
		// must see this before relying on the check.
		response += &format!("<PyroshineConditionalCancel>{CONDITIONAL_CANCEL_VERSION}</PyroshineConditionalCancel>");
		response += "<SupportedDisplayMode></SupportedDisplayMode>";
		response += &format!("<PairStatus>{paired}</PairStatus>");
		response += &format!(
			"<currentgame>{}</currentgame>",
			session_context.clone().map(|s| s.application_id).unwrap_or(0)
		);
		// Public like `currentgame`, which it qualifies: what Steam reports
		// about the running game (launching, updating, running, exited).
		if session_context.is_some()
			&& let Some(game) = self.session_manager.steam_game().await
		{
			response += &format!("<PyroshineGameState>{}</PyroshineGameState>", game.state.as_str());
		}
		response += &format!(
			"<state>{}</state>",
			session_context
				.map(|_| "MOONSHINE_SERVER_BUSY")
				.unwrap_or("MOONSHINE_SERVER_FREE")
		);
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}
}

/// Vibepollo's description of the configured default frame limit. Clients
/// built for Vibepollo (Nightjar) also read the presence of
/// `FrameLimiterSupported` as the marker of Vibepollo's stream extensions:
/// they then send `clientVrrRequested`, decimal refresh rates and the runtime
/// `/bitrate` call, and `/launch` a different application without `/cancel`,
/// expecting the host to confirm the replacement. Pyroshine serves all four.
fn frame_limiter_fields(config: &FrameLimitConfig) -> String {
	let enabled = config.mode != FrameLimitMode::Off;
	let stream_rate = config.mode == FrameLimitMode::Stream;
	let millihertz = match config.mode {
		FrameLimitMode::Custom => config.fps.saturating_mul(1000),
		FrameLimitMode::Off | FrameLimitMode::Stream => 0,
	};
	format!(
		"<FrameLimiterSupported>1</FrameLimiterSupported><FrameLimiterEnabled>{}</FrameLimiterEnabled>\
		 <VirtualDisplayFrameLimiterEnabled>{}</VirtualDisplayFrameLimiterEnabled>\
		 <FrameLimiterFpsLimitMilliHz>{millihertz}</FrameLimiterFpsLimitMilliHz>",
		u8::from(enabled),
		u8::from(stream_rate)
	)
}

pub(super) fn get_mac_address(address: IpAddr) -> Result<Option<String>, ()> {
	let interfaces = network_interface::NetworkInterface::show()
		.map_err(|e| tracing::warn!("Failed to retrieve network interfaces: {e}"))?;

	for interface in interfaces {
		for interface_address in interface.addr {
			if interface_address.ip() == address {
				tracing::debug!(
					"Found MAC address for address {:?}: {:?}",
					address,
					interface.mac_addr.as_ref().unwrap_or(&"None".to_string())
				);
				return Ok(interface.mac_addr);
			}
		}
	}

	tracing::warn!("No interface found matching address {:?}", address);
	Ok(None)
}
