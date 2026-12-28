//! PyroWave setup contract: the record-framed dialect that Nightjar and other
//! Nonary-derived clients use. Codec API and transport framing are independent.
/// Shared block format, verified against Nonary's vendored codec.
pub const BITSTREAM_ID: &str = "186f0393";
/// How PyroWave frames travel. Record framing is the only dialect: shards that
/// start a record are flagged and the first shard names the critical prefix,
/// so a client can decode a frame that lost detail packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyroWaveDialect {
	RecordFramed,
}
impl PyroWaveDialect {
	/// A record client announces itself by feature bit 1 (Nightjar) or by Nonary's
	/// documented adaptive-FEC attribute. No user-agent heuristics.
	pub fn negotiate(
		bitstream: Option<&str>,
		features: Option<&str>,
		adaptive_fec: Option<&str>,
	) -> Result<Self, &'static str> {
		if bitstream.is_some_and(|id| id != BITSTREAM_ID) {
			return Err("PyroWave bitstream revision incompatible: host=186f0393");
		}
		let features = features
			.map(|s| s.parse::<u32>().map_err(|_| "Malformed PyroWave feature bits"))
			.transpose()?;
		if adaptive_fec.is_some_and(|s| s != "0" && s != "1") {
			return Err("Malformed PyroWave adaptive FEC attribute");
		}
		if features.is_some_and(|f| f & 1 != 0) || adaptive_fec.is_some() {
			return Ok(Self::RecordFramed);
		}
		Err(
			"Unsupported PyroWave client: Pyroshine sends record-framed PyroWave, announced by feature bit 1 (Nightjar)",
		)
	}
}
/// The client's own wired link speed in Mb/s (Rubylight's `rubylight_protocol`
/// name, which Nightjar sends unasked in every ANNOUNCE whose route is a
/// known-speed wired link, never as 0).
pub const LINK_MBPS_ATTRIBUTE: &str = "x-ss-video[0].pyrowaveLinkMbps";
/// The pace in Mb/s that Nightjar's *PyroWave pace calibration* found for this host.
pub const MEASURED_PACE_ATTRIBUTE: &str = "x-ss-video[0].pyrowavePaceMbps";
/// Nightjar's `1` when its route to the host is wireless; absent otherwise.
pub const CLIENT_WIRELESS_ATTRIBUTE: &str = "x-rl-video[0].clientWireless";
/// ANNOUNCE attribute of a client that knows how large its receive buffer for video is, in KiB,
/// sent for every codec.
pub const RECEIVE_BUFFER_ATTRIBUTE: &str = "x-rl-video[0].recvBufKiB";

/// Whether a record-framed client converts PyroWave planes by the control
/// stream's HDR mode rather than by the sequence header, so SDR frames of an
/// HDR10 stream can be sent as SDR with HDR mode off (the Rubylight host's
/// convention).
///
/// Nightjar does. Nonary builds that send the adaptive FEC or bitrate
/// attributes treat zero header color bits as "the negotiated format" and
/// would show such SDR frames as PQ, so they keep every frame in HDR10.
pub fn record_client_follows_hdr_mode(adaptive_fec: Option<&str>, adaptive_bitrate: Option<&str>) -> bool {
	adaptive_fec.is_none() && adaptive_bitrate.is_none()
}

/// Which packets of a flat record frame start at a record, and how many the
/// coarse bands need: the reference for the packetizer, which finds both while it
/// copies the mapped bitstream.
///
/// Nonary accepts unpadded and straddling records. Prefix completeness permits
/// partial recovery; ordinary GameStream FEC and encryption remain unchanged.
#[cfg(test)]
pub(crate) fn record_boundaries(frame: &[u8], payload: usize, starts: &mut [bool]) -> Result<u16, ()> {
	let critical_end = record_critical_end(frame, payload, starts)?;
	u16::try_from((8 + critical_end).div_ceil(payload)).map_err(|_| ())
}

/// [`record_boundaries`], returning the critical prefix in bytes (the sequence
/// header and the coarse records) instead of packets.
#[cfg(test)]
pub(crate) fn record_critical_end(frame: &[u8], payload: usize, starts: &mut [bool]) -> Result<usize, ()> {
	if frame.len() < 8 || payload < 16 {
		return Err(());
	}
	let header = 8;
	if starts.len() != (header + frame.len()).div_ceil(payload) {
		return Err(());
	}
	let word = |at| u32::from_le_bytes(frame[at..at + 4].try_into().unwrap());
	let a = word(0);
	if a >> 31 == 0 || (word(4) >> 24) & 3 != 0 {
		return Err(());
	}
	let blocks = |extent: usize| ((extent.div_ceil(32) * 32).max(128) >> 5).div_ceil(32);
	let coarse = blocks((a & 0x3fff) as usize + 1) * blocks(((a >> 14) & 0x3fff) as usize + 1) * 12;
	// Only a record aligned with a packet boundary gets a flag. Walk the
	// boundaries once, accounting for the short header before the codec data.
	starts.fill(false);
	starts[0] = true;
	let mut packet = 1;
	let mut offset = 8;
	let mut critical_end = 8;
	let mut detail_seen = false;
	while offset < frame.len() {
		if frame.len() - offset < 8 {
			return Err(());
		}
		let bytes = ((word(offset) >> 16) & 0xfff) as usize * 4;
		if word(offset) >> 31 != 0 || bytes < 8 || bytes > frame.len() - offset {
			return Err(());
		}
		if (word(offset + 4) >> 8) as usize >= coarse {
			detail_seen = true;
		} else if detail_seen {
			return Err(());
		} else {
			critical_end = offset + bytes;
		}
		while packet * payload < header + offset {
			packet += 1;
		}
		if packet * payload == header + offset {
			starts[packet] = true;
		}
		offset += bytes;
	}
	Ok(critical_end)
}
#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_clients_without_nonary_attributes_follow_hdr_mode() {
		assert!(record_client_follows_hdr_mode(None, None));
		assert!(!record_client_follows_hdr_mode(Some("0"), None));
		assert!(!record_client_follows_hdr_mode(None, Some("1")));
	}
	#[test]
	fn record_clients_are_explicit() {
		assert_eq!(
			PyroWaveDialect::negotiate(None, Some("1"), None),
			Ok(PyroWaveDialect::RecordFramed)
		);
		assert_eq!(
			PyroWaveDialect::negotiate(Some(BITSTREAM_ID), None, Some("0")),
			Ok(PyroWaveDialect::RecordFramed)
		);
		// A native wire v1 client announced only a version; it is not served.
		assert!(PyroWaveDialect::negotiate(None, None, None).is_err());
		assert!(PyroWaveDialect::negotiate(None, Some("2"), None).is_err());
		assert!(PyroWaveDialect::negotiate(Some("unknown"), Some("1"), None).is_err());
		assert!(PyroWaveDialect::negotiate(None, Some("junk"), None).is_err());
		assert!(PyroWaveDialect::negotiate(None, None, Some("2")).is_err());
	}
	#[test]
	fn prefix_and_record_starts_are_bounded() {
		let mut frame = Vec::new();
		frame.extend_from_slice(&(0x80000000u32 | 127 | (127 << 14)).to_le_bytes());
		frame.extend_from_slice(&2u32.to_le_bytes());
		frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
		frame.extend_from_slice(&0u32.to_le_bytes());
		frame.extend_from_slice(&(2u32 << 16).to_le_bytes());
		frame.extend_from_slice(&(12u32 << 8).to_le_bytes());
		let mut starts = [false; 2];
		assert_eq!(record_boundaries(&frame, 16, &mut starts).unwrap(), 2);
		assert_eq!(starts, [true, true]);
		assert!(record_boundaries(&frame[..23], 16, &mut starts).is_err());
	}
}
