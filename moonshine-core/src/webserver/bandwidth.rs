//! Fixed, bounded HTTPS calibration response. Admission/authentication belongs to
//! Webserver; this body holds the global probe permit until completed or dropped.
use futures_util::stream;
use http_body_util::{BodyExt, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
	Response,
	body::{Bytes, Frame},
	header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE},
};
use std::{convert::Infallible, net::IpAddr, sync::OnceLock, time::Instant};
use tokio::sync::OwnedSemaphorePermit;

pub(super) const PROBE_BYTES: usize = 32 * 1024 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
pub(super) type ResponseBody = UnsyncBoxBody<Bytes, Infallible>;

pub(super) fn response(permit: OwnedSemaphorePermit) -> Response<ResponseBody> {
	static CHUNK: OnceLock<Bytes> = OnceLock::new();
	let chunk = CHUNK.get_or_init(|| Bytes::from(vec![0x50; CHUNK_BYTES])).clone();
	let chunks = stream::unfold(
		(PROBE_BYTES, chunk, permit, Instant::now()),
		|(left, chunk, permit, start)| async move {
			if left == 0 || start.elapsed().as_secs() >= 15 {
				return None;
			}
			Some((
				Ok(Frame::data(chunk.clone())),
				(left - CHUNK_BYTES, chunk, permit, start),
			))
		},
	);
	Response::builder()
		.header(CONTENT_TYPE, "application/octet-stream")
		.header(CONTENT_LENGTH, PROBE_BYTES)
		.header(CACHE_CONTROL, "no-store")
		.body(StreamBody::new(chunks).boxed_unsync())
		.expect("fixed response headers")
}

/// Identify the interface owning the selected route's source, then require a
/// physical, active, full-duplex Ethernet device. Bridges/VPNs stay unknown.
pub(crate) fn routed_link_mbps(local: IpAddr, peer: IpAddr) -> u64 {
	routed_interface(local, peer).map_or(0, |(name, _)| {
		physical_link_mbps(&std::path::Path::new("/sys/class/net").join(name))
	})
}

/// The largest video packet Nightjar's jumbo packets define.
const MAX_VIDEO_PACKET: usize = 8192;
/// What clients ask for at most without them.
const STOCK_VIDEO_PACKET: usize = 1400;
/// What a datagram has beyond the packet size: the RTP header (16), UDP (8) and IPv6 (40).
const DATAGRAM_OVERHEAD: usize = 64;

/// The largest video packet that the host's link to `peer` carries whole, for a client that asks
/// for jumbo packets. `None` without jumbo frames, or with the configured `limit` (0: none) below
/// them.
pub(crate) fn jumbo_video_packet(local: IpAddr, peer: IpAddr, limit: usize) -> Option<usize> {
	let (name, _) = routed_interface(local, peer)?;
	let mtu = std::fs::read_to_string(std::path::Path::new("/sys/class/net").join(name).join("mtu")).ok()?;
	jumbo_packet(mtu.trim().parse().ok()?, limit)
}

fn jumbo_packet(mtu: usize, limit: usize) -> Option<usize> {
	if mtu <= 1500 {
		return None;
	}
	let limit = if limit == 0 {
		MAX_VIDEO_PACKET
	} else {
		limit.min(MAX_VIDEO_PACKET)
	};
	let packet = (mtu - DATAGRAM_OVERHEAD).min(limit) / 16 * 16;
	(packet > STOCK_VIDEO_PACKET).then_some(packet)
}

#[cfg(test)]
#[test]
fn jumbo_packets_need_a_link_with_jumbo_frames() {
	assert_eq!(jumbo_packet(9000, 0), Some(8192));
	assert_eq!(jumbo_packet(65536, 0), Some(8192));
	assert_eq!(jumbo_packet(4000, 0), Some(3936));
	assert_eq!(jumbo_packet(1500, 0), None);
	assert_eq!(jumbo_packet(0, 0), None);
	// The configured limit holds.
	assert_eq!(jumbo_packet(9000, 1200), None);
	assert_eq!(jumbo_packet(9000, 4100), Some(4096));
}

/// Name and index of the interface owning the source address the kernel
/// selects to reach `peer` (no packet is sent).
pub(crate) fn routed_interface(local: IpAddr, peer: IpAddr) -> Option<(String, u32)> {
	use network_interface::{NetworkInterface, NetworkInterfaceConfig};
	let socket = std::net::UdpSocket::bind((if local.is_ipv4() { "0.0.0.0" } else { "::" }, 0)).ok()?;
	socket.connect((peer, 9)).ok()?;
	let source = socket.local_addr().ok()?;
	NetworkInterface::show()
		.ok()?
		.into_iter()
		.find(|i| i.addr.iter().any(|a| a.ip() == source.ip()))
		.map(|i| (i.name, i.index))
}

fn physical_link_mbps(path: &std::path::Path) -> u64 {
	let read = |name| {
		std::fs::read_to_string(path.join(name))
			.unwrap_or_default()
			.trim()
			.to_owned()
	};
	if !path.join("device").exists()
		|| path.join("wireless").exists()
		|| path.join("phy80211").exists()
		|| read("type") != "1"
		|| read("operstate") != "up"
		|| read("duplex") != "full"
	{
		return 0;
	}
	read("speed")
		.parse::<u64>()
		.ok()
		.filter(|s| *s > 0 && *s <= 1_000_000)
		.unwrap_or(0)
}

#[cfg(test)]
mod tests {
	use super::*;
	#[tokio::test]
	async fn probe_exact_length_and_permit_lifetime() {
		let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
		let reply = response(sem.clone().try_acquire_owned().unwrap());
		assert_eq!(reply.headers()[CONTENT_LENGTH], PROBE_BYTES.to_string());
		assert!(sem.clone().try_acquire_owned().is_err());
		let data = reply.into_body().collect().await.unwrap().to_bytes();
		assert_eq!(data.len(), PROBE_BYTES);
		assert!(data.iter().all(|b| *b == 0x50));
		assert!(sem.clone().try_acquire_owned().is_ok());
		drop(response(sem.clone().try_acquire_owned().unwrap()));
		assert!(sem.try_acquire_owned().is_ok());
	}
	#[test]
	fn virtual_route_stays_unknown() {
		assert_eq!(
			routed_link_mbps("127.0.0.1".parse().unwrap(), "127.0.0.1".parse().unwrap()),
			0
		);
		assert_eq!(physical_link_mbps(std::path::Path::new("/missing-interface")), 0);
	}
}
