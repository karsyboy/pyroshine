//! Video packets that need more than Ethernet's usual 1500 bytes ("jumbo"), for a client
//! that asks for them.
//!
//! The host offers what its route to the client carries ([`offer`]). The client tests the
//! rest of the way (`path_test`) and announces the size it wants, which [`admit`] checks
//! against the route again. A path can still change under the stream, and a switch drops
//! what it cannot carry without a word. The sender then calls [`JumboPath::give_up`], and
//! the stream goes on with packets that fit everywhere.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::gso_socket::MAX_UDP_PAYLOAD;
use super::packetizer::{ENC_PREFIX_SIZE, MAX_DATA_SHARDS_WITHOUT_FEC, MAX_FEC_BLOCKS, wire_shard_size};

/// The most that clients ask for without an offer.
const STOCK: usize = 1400;
/// What a client asks for by default.
const USUAL: usize = 1392;
/// The most that Nightjar's jumbo packets define.
const LARGEST: usize = 8192;
/// Without encryption, over IPv4, a larger packet does not fit 1500 bytes.
const FITS_ETHERNET: usize = 1456;
/// What goes in front of a packet at most: RTP (16), UDP (8) and IPv6 (40).
const HEADERS: usize = 64;

/// The size of the other packets in a stream with jumbo packets. Nightjar rebuilds lost
/// packets of the announced size and of the few that hosts change to; this is one of them
/// (`recovery_size` in its `video/queue.rs`). It fits a VPN's 1420 bytes with all headers.
const NORMAL: usize = 1296;
/// Smaller frames are sent in normal packets. Parity is made of whole packets, so a few
/// large ones cost more and protect less.
const JUMBO_FRAME_PACKETS: usize = 16;
/// The most that one frame carries in normal packets.
const NORMAL_FRAME_BYTES: usize = MAX_FEC_BLOCKS * MAX_DATA_SHARDS_WITHOUT_FEC * (NORMAL - 32);

/// The largest video packet that the route to `peer` carries whole, for a client that asks
/// for jumbo packets. `None` on an ordinary network, or with `limit` (the configured
/// `max_packet_size`; 0 for none) below it.
pub(crate) fn offer(peer: IpAddr, limit: usize) -> Option<usize> {
	largest_packet(route_mtu(peer)?, limit)
}

fn largest_packet(mtu: usize, limit: usize) -> Option<usize> {
	let limit = if limit == 0 { LARGEST } else { limit.min(LARGEST) };
	let packet = mtu.saturating_sub(HEADERS).min(limit) / 16 * 16;
	(mtu > 1500 && packet > STOCK).then_some(packet)
}

/// The largest IP packet for the route to `peer`, as the kernel knows it: the interface's
/// MTU (a VPN's or VLAN's own), or less if the route or a router on it says so. No packet
/// is sent.
fn route_mtu(peer: IpAddr) -> Option<usize> {
	let peer = peer.to_canonical();
	let any: IpAddr = match peer {
		IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
		IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
	};
	let socket = UdpSocket::bind((any, 0)).ok()?;
	socket.connect((peer, 9)).ok()?;
	let mtu = match peer {
		IpAddr::V4(_) => rustix::net::sockopt::ip_mtu(&socket),
		IpAddr::V6(_) => rustix::net::sockopt::ipv6_mtu(&socket),
	};
	mtu.ok().map(|mtu| mtu as usize)
}

/// The packet size of a stream whose client announced `requested`: that, unless the route
/// to `peer` cannot carry it. The stream's datagrams are never fragmented, so the client
/// would get none.
pub(crate) fn admit(requested: usize, encrypted: bool, peer: IpAddr) -> usize {
	// A size that no datagram has is refused later, not lowered.
	if requested <= STOCK || wire_shard_size(requested, encrypted).is_none_or(|size| size > MAX_UDP_PAYLOAD) {
		return requested;
	}
	admit_on(
		route_mtu(peer).unwrap_or(1500),
		requested,
		encrypted,
		peer.to_canonical().is_ipv4(),
	)
}

fn admit_on(mtu: usize, requested: usize, encrypted: bool, ipv4: bool) -> usize {
	let prefix = if encrypted { ENC_PREFIX_SIZE } else { 0 };
	let headers = if ipv4 { HEADERS - 20 } else { HEADERS };
	if requested <= mtu.saturating_sub(headers + prefix) {
		requested
	} else {
		requested.min(largest_packet(mtu, 0).unwrap_or(USUAL) - prefix)
	}
}

/// Smallest packet size this sender may use after negotiating the given size.
pub(in crate::session::stream::video) fn fallback_size(packet_size: usize) -> usize {
	if packet_size > FITS_ETHERNET {
		NORMAL
	} else {
		packet_size
	}
}

/// Whether the way to the client takes jumbo packets. The stream's sender finds out, and
/// its packetizers follow.
#[derive(Debug, Default)]
pub(crate) struct JumboPath {
	used: AtomicBool,
	given_up: AtomicBool,
}

impl JumboPath {
	/// Jumbo packets are being sent.
	pub(super) fn in_use(&self) -> bool {
		self.used.load(Ordering::Relaxed) && !self.given_up.load(Ordering::Relaxed)
	}

	/// The packet size of a frame of `bytes` in a stream that negotiated `packet_size`.
	pub(crate) fn packet_size(&self, packet_size: usize, bytes: usize) -> usize {
		if packet_size <= FITS_ETHERNET || bytes > NORMAL_FRAME_BYTES {
			return packet_size;
		}
		if bytes < packet_size * JUMBO_FRAME_PACKETS || self.given_up.load(Ordering::Relaxed) {
			return NORMAL;
		}
		self.used.store(true, Ordering::Relaxed);
		packet_size
	}

	/// Send normal packets from now on, because of `reason`.
	pub(super) fn give_up(&self, reason: &str) {
		if !self.given_up.swap(true, Ordering::Relaxed) && self.used.load(Ordering::Relaxed) {
			tracing::warn!("Sending video in normal packets instead of jumbo packets: {reason}.");
		}
	}

	/// A new connection announced its own packet size.
	pub(super) fn renew(&self) {
		self.used.store(false, Ordering::Relaxed);
		self.given_up.store(false, Ordering::Relaxed);
	}
}

/// Notices from what the client says that jumbo packets get lost on the way.
#[derive(Default)]
pub(super) struct LossWatch {
	second: Option<(Instant, Traffic)>,
	/// Seconds in a row in which much was lost.
	lossy: u32,
}

/// What was sent and what the client said, so far.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Traffic {
	pub(super) sent: u64,
	/// Packets that the client reported to have ([`super::fec::LossReport`]). It reports about
	/// frames of which something arrived, once a second.
	pub(super) arrived: u64,
	/// What it asked for after it missed frames. With PyroWave it never asks.
	pub(super) requests: u64,
}

impl LossWatch {
	/// A working network does not lose frames in so many seconds in a row; where one does,
	/// normal packets are no worse.
	const GIVE_UP_AFTER: u32 = 3;
	/// Too few packets a second to judge by the client's reports.
	const FEW: u64 = 100;

	/// True once jumbo packets should stop.
	pub(super) fn follow(&mut self, traffic: Traffic, now: Instant) -> bool {
		let (since, before) = *self.second.get_or_insert((now, traffic));
		if now.saturating_duration_since(since) < Duration::from_secs(1) {
			return false;
		}
		self.second = Some((now, traffic));
		let sent = traffic.sent - before.sent;
		let missing = sent >= Self::FEW && (traffic.arrived - before.arrived) * 4 < sent;
		let lossy = missing || traffic.requests > before.requests;
		self.lossy = if lossy { self.lossy + 1 } else { 0 };
		self.lossy >= Self::GIVE_UP_AFTER
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_offer_needs_a_route_with_jumbo_frames() {
		for (mtu, limit, offered) in [
			(9000, 0, Some(8192)),
			(65_536, 0, Some(8192)),
			(4000, 0, Some(3936)),
			// A VLAN or a tunnel on a jumbo link.
			(8996, 0, Some(8192)),
			(8920, 0, Some(8192)),
			(1501, 0, Some(1424)),
			(1500, 0, None),
			(1280, 0, None),
			(0, 0, None),
			// The configured limit holds.
			(9000, 1200, None),
			(9000, 4100, Some(4096)),
		] {
			assert_eq!(largest_packet(mtu, limit), offered, "{mtu} {limit}");
		}
		// Loopback, which every system has.
		assert_eq!(offer([127, 0, 0, 1].into(), 0), Some(8192));
		assert_eq!(offer("::ffff:127.0.0.1".parse().unwrap(), 0), Some(8192));
		assert_eq!(offer([127, 0, 0, 1].into(), 1392), None);
	}

	#[test]
	fn a_size_that_the_route_cannot_carry_is_lowered() {
		for (mtu, requested, encrypted, ipv4, size) in [
			(9000, 8192, false, true, 8192),
			(9000, 8160, true, false, 8160),
			// The route changed since the offer.
			(1500, 8192, false, true, 1392),
			(1500, 8160, true, true, 1360),
			(4000, 8192, false, false, 3936),
			(4000, 8160, true, false, 3904),
			// Fits as it did without jumbo packets.
			(1500, 1456, false, true, 1456),
			(1500, 1457, false, true, 1392),
			(1500, 1436, false, false, 1436),
		] {
			assert_eq!(admit_on(mtu, requested, encrypted, ipv4), size, "{mtu} {requested}");
		}
		// Never touched: what clients ask for without jumbo packets, on any route.
		for usual in [1024, 1360, 1392, 1400] {
			assert_eq!(admit(usual, true, [192, 0, 2, 1].into()), usual);
		}
		assert_eq!(admit(usize::MAX, true, [192, 0, 2, 1].into()), usize::MAX);
	}

	#[test]
	fn only_large_frames_use_jumbo_packets() {
		let path = JumboPath::default();
		// A stream without them is left alone.
		assert_eq!(path.packet_size(1392, 1_000_000), 1392);
		assert_eq!(path.packet_size(1392, 100), 1392);
		assert_eq!(path.packet_size(8192, 100_000), NORMAL);
		assert!(!path.in_use());

		assert_eq!(path.packet_size(8192, 1_000_000), 8192);
		assert!(path.in_use());
		path.give_up("test");
		assert!(!path.in_use());
		assert_eq!(path.packet_size(8192, 1_000_000), NORMAL);
		// Too large for normal packets.
		assert_eq!(path.packet_size(8192, 6_000_000), 8192);
		path.renew();
		assert_eq!(path.packet_size(8192, 1_000_000), 8192);
	}

	/// The second in which a stream of 60 frames a second gives up jumbo packets, if in the
	/// first ten.
	fn gives_up(traffic: impl Fn(u64) -> Traffic) -> Option<u64> {
		let start = Instant::now();
		let mut watch = LossWatch::default();
		(0..600)
			.map(|frame| frame * 1000 / 60)
			.find(|ms| watch.follow(traffic(*ms), start + Duration::from_millis(*ms)))
			.map(|ms| ms / 1000)
	}

	#[test]
	fn frames_missing_second_after_second_end_jumbo_packets() {
		let clean = |ms: u64| Traffic {
			sent: ms * 10,
			// Reports come every 1.1 seconds, and late.
			arrived: ms.saturating_sub(300) / 1100 * 11_000,
			requests: 0,
		};
		assert_eq!(gives_up(clean), None);
		// Everything is lost from the fourth second on, and the client says nothing (PyroWave).
		let silent = |ms: u64| Traffic {
			arrived: clean(ms.min(4000)).arrived,
			..clean(ms)
		};
		assert!((6..=8).contains(&gives_up(silent).unwrap()));
		// Small frames still arrive, and the client asks for the others.
		let asking = |ms: u64| Traffic {
			requests: ms / 500,
			..clean(ms)
		};
		assert_eq!(gives_up(asking), Some(3));
		// Loss that comes and goes is no reason, nor is a still picture.
		let now_and_then = |ms: u64| Traffic {
			requests: ms / 3000,
			..clean(ms)
		};
		assert_eq!(gives_up(now_and_then), None);
		let still = |ms: u64| Traffic {
			sent: ms / 100,
			..Traffic::default()
		};
		assert_eq!(gives_up(still), None);
	}
}
