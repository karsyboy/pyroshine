//! What the host's physical Ethernet link can carry for one PyroWave stream.
//!
//! PyroWave sends every frame as a paced burst of hundreds of datagrams. When
//! the stream asks for more than the host's own link can serialize, the excess
//! queues in the host's qdisc and NIC ring, and the default `fq_codel` drops
//! whole GSO super-packets there: `sendmsg` still succeeds, the client sees
//! dozens of consecutive missing shards per FEC block, and no parity level can
//! recover them. A clean wire cannot help a host that drops its own packets,
//! so the PyroWave bitrate, its FEC headroom, and the pacer's fastest send are
//! all bounded by the link the route leaves through.
//!
//! The link speed is only known for a physical, full-duplex Ethernet device
//! (see [`crate::webserver::routed_link_mbps`]); bridges, VPNs and Wi-Fi stay
//! unknown, and an unknown link bounds nothing.

use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How fast a PyroWave frame is sent (`[stream.video] pyrowave_pacing`).
///
/// A PyroWave frame decodes only once its last datagram arrives, so the time
/// its send takes is latency. Spreading a frame across the time its size
/// represents at the stream bitrate is safe for any path but costs most of a
/// frame interval below the link's capacity; sending it at a share of a known
/// wired link costs only its serialization time. A burst a slower hop
/// downstream cannot carry (a 1 GbE port, a Wi-Fi access point) is dropped or
/// queued there instead, so a link speed is used only when it is known.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PyroWavePacing {
	/// Link pacing when both ends report a wired Ethernet link, bitrate pacing
	/// otherwise.
	#[default]
	Auto,
	/// Always spread each frame across its bitrate window.
	Bitrate,
	/// Link pacing whenever either end's link is known.
	Link,
}

/// Share of the slower link a frame is sent at under link pacing. Lower than
/// [`LINK_SHARE_PERCENT`]: a frame's burst should leave room on the switch
/// ports it crosses for other traffic, not only for this host's own.
pub(crate) const BURST_SHARE_PERCENT: u64 = 80;

/// Multiple of the negotiated stream bitrate used as the burst ceiling for
/// conventional inter-frame codecs (H.264, HEVC, AV1). Matches the pacer's
/// late-frame catch-up bound (`LATE_FRAME_MAX_SPEEDUP`): normal P-frames finish
/// in a few milliseconds (single-chunk frames send immediately), while large
/// P-frames and unprotected IDR/scene-change frames do not overflow the OS
/// default `SO_SNDBUF` (~208 KiB) or burst at host NIC line rate into slower
/// downstream hops.
pub(crate) const CONVENTIONAL_BURST_MULTIPLIER: u64 = 4;

/// Lowest burst rate for conventional codecs before the link cap. At low
/// bitrates 4x the bitrate would spread a keyframe over several frame
/// intervals (a 300 KB IDR at 10 Mb/s takes 60 ms at 40 Mb/s) and queue later
/// frames behind it; 100 Mb/s sends it in about 24 ms while still bounding the
/// burst far below NIC line rate.
pub(crate) const CONVENTIONAL_BURST_FLOOR_BPS: u64 = 100_000_000;

/// The slower of the known physical links in Mb/s; 0 when neither is known.
pub(crate) fn path_link_mbps(host_mbps: u64, client_mbps: u64) -> u64 {
	match (host_mbps, client_mbps) {
		(0, client) => client,
		(host, 0) => host,
		(host, client) => host.min(client),
	}
}

/// The link whose [`BURST_SHARE_PERCENT`] frames are sent at; 0 paces at the
/// bitrate.
pub(crate) fn pacing_link_mbps(mode: PyroWavePacing, host_mbps: u64, client_mbps: u64) -> u64 {
	match mode {
		PyroWavePacing::Bitrate => 0,
		PyroWavePacing::Auto if host_mbps == 0 || client_mbps == 0 => 0,
		PyroWavePacing::Auto | PyroWavePacing::Link => path_link_mbps(host_mbps, client_mbps),
	}
}

/// Bits per second a link-paced frame is sent at; 0 when it is paced by the bitrate.
pub(crate) fn burst_bps(pacing_link_mbps: u64) -> u64 {
	pacing_link_mbps
		.saturating_mul(1_000_000)
		.saturating_mul(BURST_SHARE_PERCENT)
		/ 100
}

/// Burst transmit rate in bits per second for conventional inter-frame codecs
/// (H.264, HEVC, AV1) on a way to the client that is not known to be wired and as fast
/// at both ends.
///
/// Scales with the negotiated stream bitrate (`CONVENTIONAL_BURST_MULTIPLIER`x,
/// at least `CONVENTIONAL_BURST_FLOOR_BPS`) and, when a physical Ethernet speed is known, never exceeds its safe burst
/// share (`BURST_SHARE_PERCENT`, 80%).
pub(crate) fn conventional_burst_bps(bitrate_bps: u64, path_link_mbps: u64) -> u64 {
	if bitrate_bps == 0 {
		return 0;
	}
	let target = bitrate_bps
		.saturating_mul(CONVENTIONAL_BURST_MULTIPLIER)
		.max(CONVENTIONAL_BURST_FLOOR_BPS);
	let link_cap = burst_bps(path_link_mbps);
	if link_cap > 0 { target.min(link_cap) } else { target }
}

/// Share of the link a PyroWave stream may fill. The rest is left for audio,
/// control, input, other traffic on the host, and timer jitter, so the queue
/// in front of the NIC drains between chunks instead of standing.
pub(crate) const LINK_SHARE_PERCENT: u64 = 93;

/// Preamble, start delimiter, MAC header, FCS and inter-frame gap of one
/// Ethernet frame: serialization time a datagram occupies beyond its IP bytes.
pub(crate) const ETHERNET_FRAMING_BYTES: u64 = 38;

/// NV video header bytes inside each negotiated `packetSize`.
const NV_HEADER_BYTES: u64 = 16;

/// IPv4 plus UDP header bytes of one datagram. IPv6 adds 20 bytes, about 1.4%
/// of a datagram, which the link share leaves room for; the pacer counts the
/// real headers.
const IP_UDP_HEADER_BYTES: u64 = 28;

/// This host's route to a client.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HostRoute {
	/// Physical speed of the interface it leaves through, in Mb/s, or 0 when that is not a known
	/// physical Ethernet link.
	pub link_mbps: u64,
	/// It has no gateway: the client is on a network of this host.
	pub on_link: bool,
}

impl HostRoute {
	pub(crate) fn to(client: IpAddr) -> Self {
		let local = if client.is_ipv4() {
			IpAddr::from([0, 0, 0, 0])
		} else {
			IpAddr::from([0u16; 8])
		};
		Self {
			link_mbps: crate::webserver::routed_link_mbps(local, client),
			on_link: super::route::is_on_link(client),
		}
	}
}

/// Bits per second the stream may put on a `link_mbps` link, counting
/// Ethernet framing; 0 when the link is unknown.
pub(crate) fn usable_link_bps(link_mbps: u64) -> u64 {
	link_mbps.saturating_mul(1_000_000).saturating_mul(LINK_SHARE_PERCENT) / 100
}

/// Highest video bitrate whose datagrams, `fec_percent` parity and every
/// header fit in the usable share of a `link_mbps` link within nine tenths of
/// each frame interval, the window the pacer aims to finish a frame in
/// (`LATE_FRAME_SLOT_TENTHS`). The last tenth is slack: a frame that fills its
/// whole interval leaves nothing to absorb one late encode, and at a saturated
/// per-frame budget every later frame would then queue behind it for the rest
/// of the stream. `None` when the link is unknown.
pub(crate) fn max_video_bitrate(link_mbps: u64, packet_size: usize, fec_percent: u8) -> Option<u64> {
	let payload = packet_size.checked_sub(NV_HEADER_BYTES as usize)?;
	max_video_bitrate_for_payload(link_mbps, packet_size, payload, fec_percent)
}

pub(in crate::session::stream::video) fn max_video_bitrate_for_payload(
	link_mbps: u64,
	packet_size: usize,
	payload: usize,
	fec_percent: u8,
) -> Option<u64> {
	let usable = usable_link_bps(link_mbps);
	if usable == 0 || payload == 0 {
		return None;
	}
	let frame = packet_size as u64 + IP_UDP_HEADER_BYTES + ETHERNET_FRAMING_BYTES;
	let shard_bps = u128::from(usable) * payload as u128 / u128::from(frame)
		* u128::from(super::gso_socket::LATE_FRAME_SLOT_TENTHS)
		/ 10;
	let video_bps = shard_bps * 100 / (100 + u128::from(fec_percent));
	Some(u64::try_from(video_bps).unwrap_or(u64::MAX))
}

/// Largest FEC percentage, up to `max`, whose parity still fits beside
/// `bitrate_bps` of video on the link; `max` when the link is unknown.
pub(crate) fn fec_ceiling(link_mbps: u64, packet_size: usize, bitrate_bps: u64, max: u8) -> u8 {
	if link_mbps == 0 {
		return max;
	}
	(0..=max)
		.rev()
		.find(|fec| max_video_bitrate(link_mbps, packet_size, *fec).is_some_and(|cap| cap >= bitrate_bps))
		.unwrap_or(0)
}

/// Shortest time `wire_bytes` of IP datagrams (`datagrams` of them) may take
/// on the link, so a late frame's catch-up never outruns it. Zero when the
/// link is unknown.
pub(crate) fn serialization_floor(link_bps: u64, wire_bytes: u64, datagrams: u64) -> Duration {
	if link_bps == 0 {
		return Duration::ZERO;
	}
	let bits = u128::from(wire_bytes.saturating_add(datagrams.saturating_mul(ETHERNET_FRAMING_BYTES))) * 8;
	let nanos = bits * 1_000_000_000 / u128::from(link_bps);
	Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// The fastest a frame of `bytes` in `datagrams` may be sent on a way to the client that was
/// measured to carry whole frames at `pace_bps`.
///
/// The pacer sends a late frame faster to make up for its encode time, and every frame is a
/// little late. Beyond the measured pace, the slowest hop drops what its buffer does not
/// hold, and a frame that arrives late is better than one that does not arrive. Only a pace
/// measured for a much lower bitrate gives way, to what gets the frame out within `slot`:
/// otherwise every frame would wait longer behind the one before.
pub(crate) fn measured_pace_limit(pace_bps: u64, bytes: u64, datagrams: u64, slot: Duration) -> u64 {
	let headers = IP_UDP_HEADER_BYTES + ETHERNET_FRAMING_BYTES;
	let bits = u128::from(bytes.saturating_add(datagrams.saturating_mul(headers))) * 8;
	let needed = (bits * 1_000_000_000).checked_div(slot.as_nanos()).unwrap_or(0);
	pace_bps.max(u64::try_from(needed).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_2_5_gbe_link_carries_about_two_gigabits_of_pyrowave() {
		// 2.5 GbE, 1392-byte packets over IPv4: 93% of the link, minus headers,
		// in nine tenths of each frame interval.
		let at = |fec| max_video_bitrate(2_500, 1392, fec).unwrap();
		assert_eq!(at(0), 1_974_814_814);
		assert!((1_640_000_000..1_650_000_000).contains(&at(20)));
		assert!(at(25) < at(20));
		// The 1.5 Gb/s that dropped frames on 2026-11-30 fits once its burst
		// is bounded; 2.5 Gb/s never can.
		assert!(at(20) > 1_500_000_000);
		assert!(at(0) < 2_500_000_000);
	}

	#[test]
	fn link_pacing_needs_the_links_the_mode_asks_for() {
		use PyroWavePacing::*;
		assert_eq!(path_link_mbps(2_500, 1_000), 1_000);
		assert_eq!(path_link_mbps(0, 1_000), 1_000);
		assert_eq!(path_link_mbps(2_500, 0), 2_500);
		assert_eq!(path_link_mbps(0, 0), 0);
		// Automatic needs both ends wired; Wi-Fi or an older client paces at
		// the bitrate.
		assert_eq!(pacing_link_mbps(Auto, 2_500, 1_000), 1_000);
		assert_eq!(pacing_link_mbps(Auto, 2_500, 0), 0);
		assert_eq!(pacing_link_mbps(Auto, 0, 1_000), 0);
		assert_eq!(pacing_link_mbps(Link, 2_500, 0), 2_500);
		assert_eq!(pacing_link_mbps(Link, 0, 0), 0);
		assert_eq!(pacing_link_mbps(Bitrate, 2_500, 2_500), 0);
		assert_eq!(burst_bps(1_000), 800_000_000);
		assert_eq!(burst_bps(0), 0);
		for (mode, text) in [(Auto, "auto"), (Bitrate, "bitrate"), (Link, "link")] {
			#[derive(Deserialize)]
			struct Config {
				pacing: PyroWavePacing,
			}
			let parsed: Config = toml::from_str(&format!("pacing = '{text}'")).unwrap();
			assert_eq!(parsed.pacing, mode);
		}
	}

	#[test]
	fn unknown_links_bound_nothing() {
		assert_eq!(max_video_bitrate(0, 1392, 20), None);
		assert_eq!(fec_ceiling(0, 1392, u64::MAX, 25), 25);
		assert_eq!(serialization_floor(0, 1_000_000, 700), Duration::ZERO);
	}

	#[test]
	fn fec_ceiling_is_the_parity_that_still_fits() {
		let full = max_video_bitrate(2_500, 1392, 0).unwrap();
		assert_eq!(fec_ceiling(2_500, 1392, full, 25), 0);
		assert_eq!(fec_ceiling(2_500, 1392, full + 1, 25), 0);
		assert_eq!(fec_ceiling(2_500, 1392, 1_500_000_000, 25), 25);
		let at_ten = max_video_bitrate(2_500, 1392, 10).unwrap();
		assert_eq!(fec_ceiling(2_500, 1392, at_ten, 25), 10);
	}

	#[test]
	fn serialization_floor_counts_ethernet_framing() {
		// 1000 datagrams of 1420 IP bytes on 2.5 Gb/s: 1458 * 8 * 1000 bits.
		let floor = serialization_floor(2_500_000_000, 1_420_000, 1_000);
		assert_eq!(floor, Duration::from_nanos(4_665_600));
	}

	#[test]
	fn conventional_burst_scales_with_bitrate_and_respects_link_cap() {
		// Unknown link: 4x bitrate.
		assert_eq!(conventional_burst_bps(111_904_000, 0), 447_616_000);
		assert_eq!(conventional_burst_bps(30_000_000, 0), 120_000_000);
		// Low bitrates keep the floor so a keyframe is not spread over many frames.
		assert_eq!(conventional_burst_bps(10_000_000, 0), 100_000_000);
		// The link cap still wins over the floor on a slow link.
		assert_eq!(conventional_burst_bps(10_000_000, 100), 80_000_000);
		// 2.5 GbE link (2 Gb/s burst share) leaves 112 Mb/s at 4x (448 Mb/s).
		assert_eq!(conventional_burst_bps(111_904_000, 2_500), 447_616_000);
		// 1 GbE link (800 Mb/s burst share) caps a 250 Mb/s stream below line rate.
		assert_eq!(conventional_burst_bps(250_000_000, 1_000), 800_000_000);
		// Zero bitrate stays zero.
		assert_eq!(conventional_burst_bps(0, 2_500), 0);
	}
}
