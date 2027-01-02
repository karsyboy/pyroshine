//! Foundation's versioned PYRF envelope over GameStream RTP.

use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444, CODEC_PYROWAVE_EXTENDED_COLOR, CODEC_PYROWAVE_HDR};
use crate::session::stream::video::{ColorRange, VideoDynamicRange};

pub(crate) const FORMAT: u32 = 65_536;
pub(crate) const VERSION: u8 = 2;
const BITSTREAM_VERSION: u8 = 2;
const PAYLOAD_VERSION: u8 = 3;

pub(crate) const HEADER_BYTES: usize = 64;
pub(crate) const WINDOW: std::time::Duration = std::time::Duration::from_millis(100);
pub(crate) const DATA_PER_GROUP: usize = 16;
pub(crate) const MAX_INNER_PACKET: usize = 65_536;
// Reassembly, deadlines, block-aware FEC and metadata.
const BASE: u32 = 0x20b;
const SDR: u32 = 1 << 4;
const FULL_RANGE: u32 = 1 << 5;
const PQ: u32 = 1 << 6;
const HLG: u32 = 1 << 7;
const LIMITED_RANGE: u32 = 1 << 8;
const FIELDS: [&str; 5] = [
	"protocolVersion",
	"bitstreamVersion",
	"payloadVersion",
	"capabilityFlags",
	"maxPacketSize",
];

pub(crate) const CLIENT_FIELDS: [&str; 5] = [
	"x-ml-pyrowave.protocolVersion",
	"x-ml-pyrowave.bitstreamVersion",
	"x-ml-pyrowave.payloadVersion",
	"x-ml-pyrowave.capabilityFlags",
	"x-ml-pyrowave.maxPacketSize",
];

pub(crate) fn describe(codecs: u32) -> String {
	if codecs & CODEC_PYROWAVE == 0 {
		return String::new();
	}
	let extended = codecs & CODEC_PYROWAVE_EXTENDED_COLOR != 0;
	let hdr = codecs & CODEC_PYROWAVE_HDR != 0;
	let modes = (if extended { SDR } else { 0 }) | (if hdr { PQ } else { 0 }) | (if hdr && extended { HLG } else { 0 });
	if modes == 0 {
		return String::new();
	}
	let mut description: String = FIELDS
		.into_iter()
		.zip([
			u32::from(VERSION),
			u32::from(BITSTREAM_VERSION),
			u32::from(PAYLOAD_VERSION),
			BASE | modes | FULL_RANGE | LIMITED_RANGE,
			MAX_INNER_PACKET as u32,
		])
		.map(|(field, value)| format!("a=x-ss-pyrowave.{field}:{value}\r\n"))
		.collect();
	// Foundation's original capability flags describe 4:2:0. A client
	// selects 4:4:4 explicitly through chromaSamplingType in ANNOUNCE.
	if codecs & CODEC_PYROWAVE_444 != 0 {
		description.push_str("a=x-ss-pyrowave.chroma444:1\r\n");
	}
	description
}

pub(crate) struct Offer {
	pub max_packet_size: usize,
	capabilities: u32,
}

impl Offer {
	pub(crate) fn supports(&self, mode: VideoDynamicRange, range: ColorRange) -> bool {
		let signal = match mode {
			VideoDynamicRange::Sdr => SDR,
			VideoDynamicRange::Hdr => PQ,
			VideoDynamicRange::Hlg => HLG,
		};
		let range = match range {
			ColorRange::Full => FULL_RANGE,
			ColorRange::Limited => LIMITED_RANGE,
		};
		let required = signal | range;
		self.capabilities & required == required
	}
}

/// Check the exact versions before interpreting capabilities from the offer.
pub(crate) fn negotiate(fields: [Option<&str>; 5]) -> Result<Offer, &'static str> {
	let mut values = [0; 5];
	for (value, field) in values.iter_mut().zip(fields) {
		*value = field
			.filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
			.and_then(|text| text.parse::<u32>().ok())
			.ok_or("Missing or invalid Foundation PyroWave capability")?;
	}
	let [protocol, bitstream, payload, capabilities, packet] = values;
	if (protocol, bitstream, payload)
		!= (
			u32::from(VERSION),
			u32::from(BITSTREAM_VERSION),
			u32::from(PAYLOAD_VERSION),
		) {
		return Err("Unsupported Foundation PyroWave versions (expected 2/2/3)");
	}
	if capabilities & BASE != BASE || capabilities & (FULL_RANGE | LIMITED_RANGE) == 0 {
		return Err("Foundation PyroWave requires frame reassembly and a supported range");
	}
	let packet = packet as usize;
	if !(HEADER_BYTES + 1..=MAX_INNER_PACKET).contains(&packet) {
		return Err("Invalid Foundation PyroWave maximum packet size");
	}
	Ok(Offer {
		max_packet_size: packet,
		capabilities,
	})
}
