//! Whether a client is on a network that this host is on itself, asked over rtnetlink.
//!
//! A private address does not say so: a router that joins two sites with a VPN, or a subnet
//! router of one, gives a client across the internet such an address too, while the route to it
//! still leaves through this host's own Ethernet port. The kernel's route has a gateway then.

use std::io;
use std::net::IpAddr;

use super::qdisc_stats::{
	NETLINK_HEADER_BYTES, NLM_F_REQUEST, NLMSG_ERROR, NetlinkSocket, RTA_HEADER_BYTES, attributes,
};

const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
/// `struct rtmsg`, whose first byte is the address family, second the prefix length, and eighth
/// the type of the route.
const RTMSG_BYTES: usize = 12;
const RTMSG_TYPE_OFFSET: usize = 7;
/// An ordinary route to another host.
const RTN_UNICAST: u8 = 1;
const RTA_DST: u16 = 1;
const RTA_GATEWAY: u16 = 5;
const RTA_MULTIPATH: u16 = 9;
/// A gateway of the other address family.
const RTA_VIA: u16 = 18;

/// Whether packets to `peer` go there without a gateway. `false` if the kernel does not say.
pub(super) fn is_on_link(peer: IpAddr) -> bool {
	ask(peer.to_canonical()).unwrap_or_else(|error| {
		tracing::debug!(%error, %peer, "Cannot read the route to the client");
		false
	})
}

fn ask(peer: IpAddr) -> io::Result<bool> {
	let socket = NetlinkSocket::open()?;
	socket.send(&request(peer))?;
	let mut answer = [0; 4096];
	let len = socket.recv(&mut answer)?;
	without_gateway(&answer[..len])
}

fn request(peer: IpAddr) -> Vec<u8> {
	let (family, address) = match peer {
		IpAddr::V4(ip) => (libc::AF_INET, ip.octets().to_vec()),
		IpAddr::V6(ip) => (libc::AF_INET6, ip.octets().to_vec()),
	};
	let attribute = RTA_HEADER_BYTES + address.len();
	let mut request = Vec::with_capacity(NETLINK_HEADER_BYTES + RTMSG_BYTES + attribute);
	request.extend(((NETLINK_HEADER_BYTES + RTMSG_BYTES + attribute) as u32).to_ne_bytes());
	request.extend(RTM_GETROUTE.to_ne_bytes());
	request.extend(NLM_F_REQUEST.to_ne_bytes());
	request.extend([1, 0, 0, 0, 0, 0, 0, 0]);
	request.extend([family as u8, (address.len() * 8) as u8]);
	request.extend([0; RTMSG_BYTES - 2]);
	request.extend((attribute as u16).to_ne_bytes());
	request.extend(RTA_DST.to_ne_bytes());
	request.extend(address);
	request
}

fn without_gateway(answer: &[u8]) -> io::Result<bool> {
	let invalid = || io::Error::new(io::ErrorKind::InvalidData, "unexpected answer about a route");
	let len = u32::from_ne_bytes(answer.get(..4).ok_or_else(invalid)?.try_into().unwrap()) as usize;
	let kind = u16::from_ne_bytes(answer.get(4..6).ok_or_else(invalid)?.try_into().unwrap());
	let payload = answer.get(NETLINK_HEADER_BYTES..len).ok_or_else(invalid)?;
	match kind {
		RTM_NEWROUTE if payload.len() >= RTMSG_BYTES => {
			let (route, rest) = payload.split_at(RTMSG_BYTES);
			let gateway = |kind| matches!(kind, RTA_GATEWAY | RTA_VIA | RTA_MULTIPATH);
			Ok(route[RTMSG_TYPE_OFFSET] == RTN_UNICAST && !attributes(rest).any(|(kind, _)| gateway(kind)))
		},
		NLMSG_ERROR if payload.len() >= 4 => Err(io::Error::from_raw_os_error(
			i32::from_ne_bytes(payload[..4].try_into().unwrap()).saturating_neg(),
		)),
		_ => Err(invalid()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn answer(kind: u16, payload: &[u8]) -> Vec<u8> {
		let mut answer = ((NETLINK_HEADER_BYTES + payload.len()) as u32).to_ne_bytes().to_vec();
		answer.extend(kind.to_ne_bytes());
		answer.extend([0; 10]);
		answer.extend(payload);
		answer
	}

	fn route(route_type: u8, attributes: &[(u16, &[u8])]) -> Vec<u8> {
		let mut payload = vec![0; RTMSG_BYTES];
		payload[RTMSG_TYPE_OFFSET] = route_type;
		for (kind, value) in attributes {
			payload.extend(((RTA_HEADER_BYTES + value.len()) as u16).to_ne_bytes());
			payload.extend(kind.to_ne_bytes());
			payload.extend(*value);
		}
		answer(RTM_NEWROUTE, &payload)
	}

	#[test]
	fn a_route_with_a_gateway_is_not_on_link() {
		const RTA_OIF: u16 = 4;
		let client = (RTA_DST, &[192, 168, 1, 20][..]);
		let port = (RTA_OIF, &[2, 0, 0, 0][..]);
		assert!(without_gateway(&route(RTN_UNICAST, &[client, port])).unwrap());
		for gateway in [
			(RTA_GATEWAY, &[192, 168, 1, 1][..]),
			(RTA_GATEWAY, &[0xfe; 16][..]),
			(RTA_VIA, &[10, 0, 0xfe, 0x80][..]),
			(RTA_MULTIPATH, &[0; 8][..]),
		] {
			assert!(!without_gateway(&route(RTN_UNICAST, &[client, gateway, port])).unwrap());
		}
		// This host itself, or a network it does not reach.
		for other in [2, 6, 7] {
			assert!(!without_gateway(&route(other, &[client, port])).unwrap());
		}
	}

	#[test]
	fn a_failed_or_strange_answer_is_an_error() {
		let error = without_gateway(&answer(NLMSG_ERROR, &(-libc::ENETUNREACH).to_ne_bytes())).unwrap_err();
		assert_eq!(error.raw_os_error(), Some(libc::ENETUNREACH));
		for strange in [&[][..], &[1; 8], &answer(RTM_NEWROUTE, &[0; 4]), &answer(3, &[0; 4])] {
			assert!(without_gateway(strange).is_err());
		}
		let mut cut = route(RTN_UNICAST, &[]);
		cut.truncate(20);
		assert!(without_gateway(&cut).is_err());
	}

	#[test]
	fn the_kernel_answers_for_this_host() {
		assert!(!ask([127, 0, 0, 1].into()).unwrap(), "not another host");
	}
}
