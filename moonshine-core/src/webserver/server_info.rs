//! `/serverinfo`: the host's identity, capabilities and session state.

use crate::healthcheck::{CODEC_AV1_MAIN10, CODEC_HEVC_MAIN10, CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR};
use crate::session::frame_limit::{FrameLimitConfig, FrameLimitMode};
use crate::session::stream::video::transport::packet_size;
use crate::webserver::Caller;
use crate::webserver::responses::{xml_document, xml_response};
use http_body_util::Full;
use hyper::{Response, body::Bytes};
use moonshine_management::dto::ClientPermissions;
use network_interface::NetworkInterfaceConfig;
use std::net::IpAddr;

use super::native_api;
use super::network_path;
use super::responses::escape_xml;
use super::{FamilyHint, Webserver, bandwidth, path_test};

// The negative fourth value is to indicate that we are following the protocol introduced with Sunshine.
const SERVERINFO_APP_VERSION: &str = "7.1.431.-1";

const SERVERINFO_GFE_VERSION: &str = "3.23.0.74";

/// The largest HEVC picture NVIDIA's hosts report; Moonlight only tests it for 0.
const MAX_LUMA_PIXELS_HEVC: u32 = 1_869_449_984;

impl Webserver {
	/// `/serverinfo`: what clients read before and after pairing. Fields left
	/// empty or constant are ones Moonlight expects but does not use.
	pub(super) async fn server_info(&self, caller: &Caller, agent: FamilyHint) -> Response<Full<Bytes>> {
		let session = self.session_manager.get_session_context().await;
		// The HTTPS route has already checked trust in the peer certificate.
		// Plain HTTP discovery always reports an unpaired client.
		let paired = caller.https;
		let local_ip = caller.local_address.map(|address| address.ip().to_string());

		let mut info = Fields::default();
		info.add("hostname", escape_xml(&self.name));
		info.add("appversion", SERVERINFO_APP_VERSION);
		info.add("GfeVersion", SERVERINFO_GFE_VERSION);
		info.add("uniqueid", &self.unique_id);
		info.add("HttpsPort", self.webserver_config.port_https);
		info.add("ExternalPort", self.webserver_config.port);
		info.add("mac", caller.mac_address.as_deref().unwrap_or_default());
		info.add("MaxLumaPixelsHEVC", MAX_LUMA_PIXELS_HEVC);
		info.add("LocalIP", escape_xml(local_ip.unwrap_or_default()));
		// PyroWave's bits as Nightjar reads them; see `server_codec_mode_support`.
		info.add(
			"ServerCodecModeSupport",
			crate::healthcheck::server_codec_mode_support(self.supported_codecs),
		);
		// What Game Mode alone offers is not promised while a Desktop Mode
		// session runs: its DESCRIBE lacks it, and a client that counted on it
		// refuses the handshake.
		let game_mode = session
			.as_ref()
			.is_none_or(|session| session.application.mode.is_game());
		if game_mode && let Some(formats) = crate::extensions::hdr_format_offers(self.supported_codecs) {
			info.add("HdrFormats", formats);
		}
		info.add("Packed444Modes", if game_mode { self.packed_chroma_modes } else { 0 });
		let settings = match caller.fingerprint.as_deref() {
			Some(client) if paired => self.client_manager.settings(client),
			_ => Default::default(),
		};
		let mac_foundation = crate::clients::settings::mac_foundation(&settings);
		let foundation = mac_foundation
			&& game_mode
			&& match caller.fingerprint.as_deref() {
				Some(client) => self.foundation_enabled(client).await,
				None => false,
			};
		if foundation {
			info.add("FsCapabilityVersion", 1);
			info.add("FsPlatform", "linux");
		}
		if paired {
			self.add_paired_fields(&mut info, caller).await;
		}
		info.0 += &frame_limiter_fields(&self.frame_limit.for_client(settings.frame_limit));
		info.0 += &virtual_display_fields(self.supported_codecs);
		info.0 += &crate::extensions::serverinfo_fields(self.offers);
		info.add("SupportedDisplayMode", "");
		info.add("PairStatus", u8::from(paired));
		info.add("currentgame", session.as_ref().map_or(0, |s| s.application_id));
		// 0: served, but not to a client that is not paired yet.
		info.add("NativeApiVersion", if paired { native_api::VERSION } else { 0 });
		info.add(
			"state",
			if session.is_some() {
				"MOONSHINE_SERVER_BUSY"
			} else {
				"MOONSHINE_SERVER_FREE"
			},
		);
		let xml = format!("<root status_code=\"200\">{}</root>", info.0);
		// Start the observation window when discovery can return to the client.
		if let Some(fingerprint) = caller.fingerprint.as_deref().filter(|_| paired) {
			self.client_manager
				.record_server_info(fingerprint, caller.address.ip(), agent);
		}
		if mac_foundation {
			xml_response(xml)
		} else {
			xml_document(xml)
		}
	}

	/// What only a paired client is told.
	async fn add_paired_fields(&self, info: &mut Fields, caller: &Caller) {
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		let permissions = self.client_manager.permissions(client);
		info.add("Permission", apollo_permissions(permissions));
		info.add("NetworkPathVersion", network_path::VERSION);
		if permissions.commands {
			for name in self.pc_commands.iter() {
				info.add("ServerCommand", escape_xml(name));
			}
		}
		for (name, value) in self.sleep_fields(caller).await {
			info.add(name, value);
		}
		if self.supported_codecs & (CODEC_PYROWAVE | CODEC_PYROWAVE_444) != 0 {
			let link = caller
				.local_address
				.map_or(0, |local| bandwidth::routed_link_mbps(local.ip(), caller.address.ip()));
			info.add("PyroWaveHostLinkMbps", link);
			info.add("PyroWaveBandwidthProbeBytes", bandwidth::PROBE_BYTES);
			// Nightjar adds it to the video when it works out which rate to test.
			info.add("PyroWaveCriticalFecPercentage", self.video.pyrowave_fec_percentage());
		}
		for version in path_test::VERSIONS {
			info.add(version, 1);
		}
		if let Some(size) = packet_size::offer(caller.address.ip(), self.video.max_packet_size) {
			info.add("MaxVideoPacket", size);
		}
		if let Some((current, negotiated)) = self.session_manager.video_bitrate().await {
			// Rubylight's names; Nightjar's automatic bitrate starts from the
			// live encoder rate and treats the negotiated one as its ceiling.
			info.add("RustHostEncoderBitrateKbps", current.div_ceil(1000));
			info.add("RustHostInitialEncoderBitrateKbps", negotiated.div_ceil(1000));
		}
	}
}

/// Apollo's bits for what a client may do. Nightjar offers the clipboard only by
/// them. Not sent to an unpaired one, which would then offer to type a one-time PIN.
fn apollo_permissions(permissions: ClientPermissions) -> u32 {
	const LIST_AND_VIEW: u32 = 1 << 24 | 1 << 25;
	[
		(permissions.controllers, 1 << 8),
		// Touch, pen and mouse.
		(permissions.pointer, 1 << 9 | 1 << 10 | 1 << 11),
		(permissions.keyboard, 1 << 12),
		// Set and read.
		(permissions.clipboard, 1 << 16 | 1 << 17),
		(permissions.commands, 1 << 20),
		(permissions.launch, 1 << 26),
	]
	.into_iter()
	.filter(|(allowed, _)| *allowed)
	.fold(LIST_AND_VIEW, |bits, (_, bit)| bits | bit)
}

/// Elements of an XML document, in order.
#[derive(Default)]
struct Fields(String);

impl Fields {
	/// `value` is already safe in XML.
	fn add(&mut self, name: &str, value: impl std::fmt::Display) {
		use std::fmt::Write as _;
		let _ = write!(self.0, "<{name}>{value}</{name}>");
	}
}

/// Vibepollo's description of the configured default frame limit. Clients
/// built for Vibepollo (Nightjar) also read the presence of
/// `FrameLimiterSupported` as the marker of Vibepollo's stream extensions:
/// they then send decimal refresh rates and the runtime `/bitrate` call, and
/// `/launch` a different application without `/cancel`, expecting the host to
/// confirm the replacement; with [`virtual_display_fields`] also
/// `clientVrrRequested`. Pyroshine serves all four.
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

/// Apollo's virtual display fields (from upstream Moonshine). Each session
/// has a compositor of its own whose output takes the client's size and rate,
/// which is what a virtual display gives on other hosts; Desktop Mode streams
/// through a virtual output too. Nightjar then offers host VRR (and sends
/// `clientVrrRequested`) to a host with Vibepollo's extensions, and no longer
/// warns that the virtual display it asked for is missing. HDR is offered when
/// a 10-bit encoder passed its probe.
fn virtual_display_fields(supported_codecs: u32) -> String {
	let hdr = supported_codecs & (CODEC_HEVC_MAIN10 | CODEC_AV1_MAIN10 | CODEC_PYROWAVE_HDR) != 0;
	format!(
		"<VirtualDisplayCapable>1</VirtualDisplayCapable>\
		 <VirtualDisplayDriverReady>1</VirtualDisplayDriverReady>\
		 <VirtualDisplayHDRCapable>{}</VirtualDisplayHDRCapable>",
		u8::from(hdr)
	)
}

pub(super) fn get_mac_address(address: IpAddr) -> Option<String> {
	let interfaces = network_interface::NetworkInterface::show()
		.inspect_err(|e| tracing::warn!("Failed to retrieve network interfaces: {e}"))
		.ok()?;

	for interface in interfaces {
		for interface_address in interface.addr {
			if interface_address.ip() == address {
				tracing::debug!(
					"Found MAC address for address {:?}: {:?}",
					address,
					interface.mac_addr.as_ref().unwrap_or(&"None".to_string())
				);
				return interface.mac_addr;
			}
		}
	}

	tracing::warn!("No interface found matching address {:?}", address);
	None
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::healthcheck::CODEC_HEVC_MAIN10_HLG;
	use crate::session::application::SessionMode;
	use crate::webserver::security_tests::{caller, exchange, fixture, session_context};
	use crate::webserver::server::WebLimits;

	/// A resume reads what the running session can do: Desktop Mode has neither
	/// HLG nor packed full chroma, and DESCRIBE does not offer them there.
	#[tokio::test]
	async fn desktop_mode_offers_no_hlg_and_no_packed_chroma() {
		for (mode, hdr_formats, packed_modes) in [
			(None, true, 3),
			(Some(SessionMode::Game), true, 3),
			(Some(SessionMode::Desktop), false, 0),
		] {
			let mut server = fixture(true, WebLimits::default()).server;
			server.supported_codecs = CODEC_HEVC_MAIN10 | CODEC_HEVC_MAIN10_HLG;
			server.packed_chroma_modes = 3;
			let _foreground = match mode {
				Some(mode) => {
					let mut session = session_context([127, 0, 0, 1].into());
					session.application.mode = mode;
					Some(server.session_manager.reporting_session_for_test(session).await)
				},
				None => None,
			};
			let caller = caller(([192, 168, 1, 50], 50000).into(), None, false);
			let request = "GET /serverinfo HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n";
			let body = exchange(&server, caller, request.into()).await;
			assert_eq!(
				body.contains("<HdrFormats>3</HdrFormats>"),
				hdr_formats,
				"{mode:?}: {body}"
			);
			let packed = format!("<Packed444Modes>{packed_modes}</Packed444Modes>");
			assert!(body.contains(&packed), "{mode:?}: {body}");
		}
	}

	#[test]
	fn every_session_is_a_virtual_display_with_hdr_from_a_10_bit_encoder() {
		let fields = virtual_display_fields(0);
		assert!(fields.contains("<VirtualDisplayCapable>1</VirtualDisplayCapable>"));
		assert!(fields.contains("<VirtualDisplayDriverReady>1</VirtualDisplayDriverReady>"));
		assert!(fields.contains("<VirtualDisplayHDRCapable>0</VirtualDisplayHDRCapable>"));
		for codec in [CODEC_HEVC_MAIN10, CODEC_AV1_MAIN10, CODEC_PYROWAVE_HDR] {
			assert!(virtual_display_fields(codec).contains("<VirtualDisplayHDRCapable>1</VirtualDisplayHDRCapable>"));
		}
		assert!(
			virtual_display_fields(CODEC_PYROWAVE).contains("<VirtualDisplayHDRCapable>0</VirtualDisplayHDRCapable>")
		);
	}
}
