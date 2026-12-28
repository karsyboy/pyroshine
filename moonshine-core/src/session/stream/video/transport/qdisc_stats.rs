//! Drop counter of an interface's root qdisc, read over rtnetlink.
//!
//! Packets an AQM qdisc such as fq_codel discards after queueing them are
//! never reported to the sending socket: `sendmsg` already succeeded and no
//! UDP counter changes. The root qdisc's own statistics (`tc -s qdisc`) are
//! the only place those drops show, so the video sender reads them here.

use std::io;

pub(super) const NETLINK_HEADER_BYTES: usize = 16;
const TCMSG_BYTES: usize = 20;
pub(super) const RTA_HEADER_BYTES: usize = 4;

const RTM_NEWQDISC: u16 = 36;
const RTM_GETQDISC: u16 = 38;
pub(super) const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
pub(super) const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;

/// `TC_H_ROOT`: the egress root of a device (excludes ingress/clsact).
const TC_H_ROOT: u32 = 0xFFFF_FFFF;
const TCA_KIND: u16 = 1;
const TCA_STATS: u16 = 3;
const TCA_STATS2: u16 = 7;
const TCA_STATS_QUEUE: u16 = 3;
/// `struct tc_stats { u64 bytes; u32 packets; u32 drops; ... }`.
const TC_STATS_DROPS_OFFSET: usize = 12;
/// `struct gnet_stats_queue { u32 qlen; u32 backlog; u32 drops; ... }`.
const GNET_QUEUE_DROPS_OFFSET: usize = 8;

/// Root egress qdisc statistics of one interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::session::stream::video) struct RootQdisc {
	pub kind: String,
	/// `major:minor` as one number; zero for the qdisc the kernel chose itself.
	pub handle: u32,
	/// Kernel counter; 32 bits, so callers diff it with `wrapping_sub`.
	pub drops: u32,
}

/// Dump the qdiscs of `ifindex` and return its root egress qdisc.
pub(in crate::session::stream::video) fn root_qdisc(ifindex: u32) -> io::Result<Option<RootQdisc>> {
	let socket = NetlinkSocket::open()?;
	socket.send(&dump_request(ifindex))?;
	let mut root = None;
	let mut buf = vec![0u8; 32 * 1024];
	loop {
		let len = socket.recv(&mut buf)?;
		match parse_messages(&buf[..len], ifindex, &mut root)? {
			Parsed::Done => return Ok(root),
			Parsed::More => {},
		}
	}
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
	More,
	Done,
}

/// Parse one receive buffer of netlink messages, keeping the root egress
/// qdisc of `ifindex` (kernels may ignore the request's ifindex filter).
fn parse_messages(mut buf: &[u8], ifindex: u32, root: &mut Option<RootQdisc>) -> io::Result<Parsed> {
	while buf.len() >= NETLINK_HEADER_BYTES {
		let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
		let kind = u16::from_ne_bytes(buf[4..6].try_into().unwrap());
		if len < NETLINK_HEADER_BYTES || len > buf.len() {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated netlink message"));
		}
		let payload = &buf[NETLINK_HEADER_BYTES..len];
		match kind {
			NLMSG_DONE => return Ok(Parsed::Done),
			NLMSG_ERROR => {
				let errno = payload
					.get(0..4)
					.map(|b| i32::from_ne_bytes(b.try_into().unwrap()))
					.unwrap_or(0);
				if errno == 0 {
					return Ok(Parsed::Done);
				}
				return Err(io::Error::from_raw_os_error(-errno));
			},
			RTM_NEWQDISC => {
				if let Some(qdisc) = parse_qdisc(payload, ifindex) {
					*root = Some(qdisc);
				}
			},
			_ => {},
		}
		buf = &buf[align4(len).min(buf.len())..];
	}
	Ok(Parsed::More)
}

fn parse_qdisc(payload: &[u8], ifindex: u32) -> Option<RootQdisc> {
	let tcmsg = payload.get(..TCMSG_BYTES)?;
	let index = i32::from_ne_bytes(tcmsg[4..8].try_into().unwrap());
	let handle = u32::from_ne_bytes(tcmsg[8..12].try_into().unwrap());
	let parent = u32::from_ne_bytes(tcmsg[12..16].try_into().unwrap());
	if u32::try_from(index).ok()? != ifindex || parent != TC_H_ROOT {
		return None;
	}
	let mut kind = String::new();
	let mut legacy_drops = None;
	let mut queue_drops = None;
	for (attr, value) in attributes(&payload[TCMSG_BYTES..]) {
		match attr {
			TCA_KIND => {
				kind = String::from_utf8_lossy(value.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
			},
			TCA_STATS => legacy_drops = read_u32(value, TC_STATS_DROPS_OFFSET),
			TCA_STATS2 => {
				queue_drops = attributes(value)
					.find(|(nested, _)| *nested == TCA_STATS_QUEUE)
					.and_then(|(_, queue)| read_u32(queue, GNET_QUEUE_DROPS_OFFSET));
			},
			_ => {},
		}
	}
	Some(RootQdisc {
		kind,
		handle,
		drops: queue_drops.or(legacy_drops)?,
	})
}

/// Iterate `(type, value)` of a run of route attributes. The nested flag
/// (bit 15) and byte-order flag (bit 14) are masked off the type.
pub(super) fn attributes(mut buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
	std::iter::from_fn(move || {
		if buf.len() < RTA_HEADER_BYTES {
			return None;
		}
		let len = u16::from_ne_bytes(buf[0..2].try_into().unwrap()) as usize;
		let kind = u16::from_ne_bytes(buf[2..4].try_into().unwrap()) & 0x3FFF;
		if len < RTA_HEADER_BYTES || len > buf.len() {
			return None;
		}
		let value = &buf[RTA_HEADER_BYTES..len];
		buf = &buf[align4(len).min(buf.len())..];
		Some((kind, value))
	})
}

fn read_u32(buf: &[u8], offset: usize) -> Option<u32> {
	Some(u32::from_ne_bytes(buf.get(offset..offset + 4)?.try_into().ok()?))
}

fn align4(len: usize) -> usize {
	(len + 3) & !3
}

pub(super) struct NetlinkSocket(std::os::fd::OwnedFd);

impl NetlinkSocket {
	pub(super) fn open() -> io::Result<Self> {
		use std::os::fd::FromRawFd;
		// SAFETY: plain socket(2) call; the returned descriptor is owned below.
		let fd = unsafe {
			libc::socket(
				libc::AF_NETLINK,
				libc::SOCK_RAW | libc::SOCK_CLOEXEC,
				libc::NETLINK_ROUTE,
			)
		};
		if fd < 0 {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: `fd` is a fresh, valid descriptor nothing else owns.
		let socket = Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
		// A dump answers within microseconds; never stall the sender on it.
		let timeout = libc::timeval {
			tv_sec: 0,
			tv_usec: 200_000,
		};
		// SAFETY: valid descriptor and a correctly sized timeval option.
		let result = unsafe {
			libc::setsockopt(
				socket.raw(),
				libc::SOL_SOCKET,
				libc::SO_RCVTIMEO,
				(&raw const timeout).cast(),
				std::mem::size_of::<libc::timeval>() as libc::socklen_t,
			)
		};
		if result < 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(socket)
	}

	fn raw(&self) -> libc::c_int {
		use std::os::fd::AsRawFd;
		self.0.as_raw_fd()
	}

	pub(super) fn send(&self, request: &[u8]) -> io::Result<()> {
		// SAFETY: sends the initialized request buffer to the kernel (pid 0).
		let sent = unsafe { libc::send(self.raw(), request.as_ptr().cast(), request.len(), 0) };
		if sent < 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(())
	}

	pub(super) fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
		// SAFETY: receives into a writable buffer of the given length.
		let len = unsafe { libc::recv(self.raw(), buf.as_mut_ptr().cast(), buf.len(), 0) };
		if len < 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(len as usize)
	}
}

fn dump_request(ifindex: u32) -> [u8; NETLINK_HEADER_BYTES + TCMSG_BYTES] {
	let mut request = [0u8; NETLINK_HEADER_BYTES + TCMSG_BYTES];
	request[0..4].copy_from_slice(&((NETLINK_HEADER_BYTES + TCMSG_BYTES) as u32).to_ne_bytes());
	request[4..6].copy_from_slice(&RTM_GETQDISC.to_ne_bytes());
	request[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
	request[8..12].copy_from_slice(&1u32.to_ne_bytes());
	// tcmsg: family AF_UNSPEC, ifindex filter (honored by newer kernels).
	request[NETLINK_HEADER_BYTES + 4..NETLINK_HEADER_BYTES + 8].copy_from_slice(&ifindex.to_ne_bytes());
	request
}

#[cfg(test)]
mod tests {
	use super::*;

	fn attr(kind: u16, value: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		out.extend_from_slice(&((RTA_HEADER_BYTES + value.len()) as u16).to_ne_bytes());
		out.extend_from_slice(&kind.to_ne_bytes());
		out.extend_from_slice(value);
		out.resize(align4(out.len()), 0);
		out
	}

	const HANDLE: u32 = 0x8001_0000;

	fn qdisc_message(ifindex: i32, parent: u32, kind: &str, stats2_drops: Option<u32>, legacy_drops: u32) -> Vec<u8> {
		let mut payload = vec![0u8; TCMSG_BYTES];
		payload[4..8].copy_from_slice(&ifindex.to_ne_bytes());
		payload[8..12].copy_from_slice(&HANDLE.to_ne_bytes());
		payload[12..16].copy_from_slice(&parent.to_ne_bytes());
		payload.extend(attr(TCA_KIND, format!("{kind}\0").as_bytes()));
		let mut legacy = vec![0u8; 36];
		legacy[TC_STATS_DROPS_OFFSET..TC_STATS_DROPS_OFFSET + 4].copy_from_slice(&legacy_drops.to_ne_bytes());
		payload.extend(attr(TCA_STATS, &legacy));
		if let Some(drops) = stats2_drops {
			let mut queue = vec![0u8; 20];
			queue[GNET_QUEUE_DROPS_OFFSET..GNET_QUEUE_DROPS_OFFSET + 4].copy_from_slice(&drops.to_ne_bytes());
			payload.extend(attr(TCA_STATS2 | 0x8000, &attr(TCA_STATS_QUEUE, &queue)));
		}
		message(RTM_NEWQDISC, &payload)
	}

	fn message(kind: u16, payload: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		out.extend_from_slice(&((NETLINK_HEADER_BYTES + payload.len()) as u32).to_ne_bytes());
		out.extend_from_slice(&kind.to_ne_bytes());
		out.extend_from_slice(&[0; 10]);
		out.extend_from_slice(payload);
		out.resize(align4(out.len()), 0);
		out
	}

	#[test]
	fn keeps_only_the_root_egress_qdisc_of_the_interface() {
		let mut buf = Vec::new();
		buf.extend(qdisc_message(6, 0x0001_0004, "fq_codel", Some(9), 9));
		buf.extend(qdisc_message(3, TC_H_ROOT, "noqueue", Some(1), 1));
		buf.extend(qdisc_message(6, TC_H_ROOT, "mq", Some(311_573), 7));
		buf.extend(qdisc_message(6, 0xFFFF_FFF1, "ingress", Some(5), 5));
		let mut root = None;
		assert_eq!(parse_messages(&buf, 6, &mut root).unwrap(), Parsed::More);
		assert_eq!(
			root,
			Some(RootQdisc {
				kind: "mq".into(),
				handle: HANDLE,
				drops: 311_573
			})
		);
		assert_eq!(
			parse_messages(&message(NLMSG_DONE, &[0; 4]), 6, &mut root).unwrap(),
			Parsed::Done
		);
	}

	#[test]
	fn falls_back_to_legacy_stats() {
		let mut root = None;
		parse_messages(&qdisc_message(2, TC_H_ROOT, "fq", None, 42), 2, &mut root).unwrap();
		assert_eq!(root.unwrap().drops, 42);
	}

	#[test]
	fn reports_netlink_errors() {
		let mut root = None;
		let error = parse_messages(&message(NLMSG_ERROR, &(-libc::EPERM).to_ne_bytes()), 2, &mut root).unwrap_err();
		assert_eq!(error.raw_os_error(), Some(libc::EPERM));
	}

	#[test]
	fn rejects_truncated_messages() {
		let mut buf = qdisc_message(2, TC_H_ROOT, "fq", Some(1), 1);
		buf.truncate(buf.len() - 8);
		assert!(parse_messages(&buf, 2, &mut None).is_err());
	}

	#[test]
	fn reads_the_loopback_root_qdisc() {
		// Unprivileged dumps work; loopback (index 1) always exists.
		root_qdisc(1).expect("qdisc dump");
	}
}
