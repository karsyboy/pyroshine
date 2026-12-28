//! Datagrams with the address of this PC that they were sent to, or are sent from.
//!
//! A stream's socket is bound to all addresses. Without more, the kernel sends an answer from the address
//! that the route to the client starts with. That is another one than the client wrote to if the PC has
//! several in one network, or two connections to it. Clients that connect their sockets, as Nightjar
//! does, never see such an answer.

use std::io;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;

use socket2::SockAddr;

/// An address of this PC, to send from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Source {
	ip: IpAddr,
	/// The network interface of a link-local address, which means nothing without. Else 0.
	interface: u32,
}

impl Source {
	/// `None` for an address that nothing can be sent from.
	pub(crate) fn new(ip: IpAddr, interface: u32) -> Option<Self> {
		let ip = ip.to_canonical();
		if ip.is_unspecified() || ip.is_multicast() {
			return None;
		}
		let is_link_local = matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local());
		Some(Self {
			ip,
			interface: if is_link_local { interface } else { 0 },
		})
	}

	#[cfg(test)]
	pub(crate) fn ip(self) -> IpAddr {
		self.ip
	}

	/// Whether the kernel has to be told the interface, too. A link-local target names it already.
	pub(crate) fn needs_interface(self, target: SocketAddr) -> bool {
		self.interface != 0 && !matches!(target, SocketAddr::V6(target) if target.scope_id() != 0)
	}
}

/// Room for what the kernel says about a datagram. The video socket asks for more than the address.
const CONTROL_BYTES: usize = 256;

/// Aligned for the headers in it.
#[repr(C, align(8))]
struct Control([MaybeUninit<u8>; CONTROL_BYTES]);

impl Control {
	fn new() -> Self {
		Self([MaybeUninit::uninit(); CONTROL_BYTES])
	}
}

/// Make the kernel tell where datagrams were sent to, if `socket` is bound to all addresses. False if it is bound
/// to one, which it then always sends from.
pub(crate) fn tell_addresses(socket: &UdpSocket) -> io::Result<bool> {
	let local = socket.local_addr()?;
	if !local.ip().is_unspecified() {
		return Ok(false);
	}
	if local.is_ipv6() {
		set(socket, libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO, 1)?;
	}
	// Also for the IPv4 datagrams of an IPv6 socket: only this tells where to answer a broadcast from.
	set(socket, libc::IPPROTO_IP, libc::IP_PKTINFO, 1)?;
	Ok(true)
}

fn set(socket: &UdpSocket, level: libc::c_int, option: libc::c_int, value: libc::c_int) -> io::Result<()> {
	// SAFETY: an option of an open socket, with an int that lives through the call.
	let result = unsafe {
		libc::setsockopt(
			socket.as_raw_fd(),
			level,
			option,
			(&raw const value).cast(),
			size_of_val(&value) as libc::socklen_t,
		)
	};
	if result == 0 {
		Ok(())
	} else {
		Err(io::Error::last_os_error())
	}
}

/// Receive a datagram: its length, its sender, and the address of this PC to answer from, if the socket tells
/// ([`tell_addresses`]). That is the one it was sent to, but for a broadcast one of this PC's own.
pub(crate) fn receive(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, SocketAddr, Option<Source>)> {
	let mut control = Control::new();
	let mut iov = libc::iovec {
		iov_base: buf.as_mut_ptr().cast(),
		iov_len: buf.len(),
	};
	let (mut to, mut to_ipv4) = (None, None);
	let mut length = 0;
	// SAFETY: `recvmsg` fills the name, the data and the control buffer within the lengths given here,
	// and all of them outlive the call. The headers it leaves are read with its own macros, and an
	// address only from one of that kind, unaligned.
	let ((), from) = unsafe {
		SockAddr::try_init(|name, name_length| {
			let mut message: libc::msghdr = std::mem::zeroed();
			message.msg_name = name.cast();
			message.msg_namelen = *name_length;
			message.msg_iov = &raw mut iov;
			message.msg_iovlen = 1;
			message.msg_control = control.0.as_mut_ptr().cast();
			message.msg_controllen = CONTROL_BYTES as _;
			let received = libc::recvmsg(socket.as_raw_fd(), &raw mut message, 0);
			if received < 0 {
				return Err(io::Error::last_os_error());
			}
			length = received as usize;
			*name_length = message.msg_namelen;
			let mut header = libc::CMSG_FIRSTHDR(&raw const message);
			while !header.is_null() {
				match ((*header).cmsg_level, (*header).cmsg_type) {
					(libc::IPPROTO_IP, libc::IP_PKTINFO) => {
						let info: libc::in_pktinfo =
							libc::CMSG_DATA(header).cast::<libc::in_pktinfo>().read_unaligned();
						to_ipv4 = Some(Ipv4Addr::from(info.ipi_spec_dst.s_addr.to_ne_bytes()));
					},
					(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
						let info = libc::CMSG_DATA(header).cast::<libc::in6_pktinfo>().read_unaligned();
						to = Source::new(Ipv6Addr::from(info.ipi6_addr.s6_addr).into(), info.ipi6_ifindex as _);
					},
					_ => {},
				}
				header = libc::CMSG_NXTHDR(&raw const message, header);
			}
			Ok(())
		})
	}?;
	let from = from.as_socket().ok_or(io::ErrorKind::InvalidData)?;
	// An IPv6 socket tells both about an IPv4 datagram.
	let to = to_ipv4.map_or(to, |address| Source::new(address.into(), 0));
	Ok((length, from, to))
}

/// Send a datagram from an address of this PC, or from the one that the route starts with if there is none, or
/// if it cannot be sent from there.
pub(crate) fn send(socket: &UdpSocket, data: &[u8], target: SocketAddr, from: Option<Source>) -> io::Result<usize> {
	let Some(from) = from else {
		return socket.send_to(data, target);
	};
	let mut sent = send_from(socket, data, target, from);
	if sent.as_ref().is_err_and(is_worth_another_try) {
		sent = send_from(socket, data, target, from);
	}
	match sent {
		Err(error) if source_may_be_why(&error) => socket.send_to(data, target),
		sent => sent,
	}
}

/// Whether an error may be about this one datagram, so that the next try from the same address can pass. A client
/// that connected its socket gets nothing from another one.
pub(crate) fn is_worth_another_try(error: &io::Error) -> bool {
	source_may_be_why(error) && !source_is_gone(error)
}

/// Whether a send may have failed because of where it was to come from. The PC may have lost the address. What
/// the kernel says to that differs, and it says the same for other reasons.
pub(crate) fn source_may_be_why(error: &io::Error) -> bool {
	error.kind() != io::ErrorKind::WouldBlock && error.raw_os_error() != Some(libc::EMSGSIZE)
}

/// Whether such an error says that the PC does not have the source any more. Another one may be about a single
/// datagram: a firewall that limits the rate refuses one and lets the next pass.
pub(crate) fn source_is_gone(error: &io::Error) -> bool {
	matches!(
		error.raw_os_error(),
		Some(libc::EINVAL | libc::EADDRNOTAVAIL | libc::ENETUNREACH | libc::ENODEV)
	)
}

fn send_from(socket: &UdpSocket, data: &[u8], target: SocketAddr, source: Source) -> io::Result<usize> {
	send_message(socket, data, target, Some(source), None)
}

/// Send `data` with one system call: as one datagram, or cut into datagrams of `segment` bytes. Tries once.
pub(crate) fn send_message(
	socket: &impl AsRawFd,
	data: &[u8],
	target: SocketAddr,
	from: Option<Source>,
	segment: Option<u16>,
) -> io::Result<usize> {
	let mut control = Messages::default();
	if let Some(source) = from {
		let interface = if source.needs_interface(target) {
			source.interface
		} else {
			0
		};
		match source.ip {
			IpAddr::V4(from) => control.push(
				libc::IPPROTO_IP,
				libc::IP_PKTINFO,
				libc::in_pktinfo {
					ipi_ifindex: 0,
					ipi_spec_dst: libc::in_addr {
						s_addr: u32::from_ne_bytes(from.octets()),
					},
					ipi_addr: libc::in_addr { s_addr: 0 },
				},
			),
			IpAddr::V6(from) => control.push(
				libc::IPPROTO_IPV6,
				libc::IPV6_PKTINFO,
				libc::in6_pktinfo {
					ipi6_addr: libc::in6_addr { s6_addr: from.octets() },
					ipi6_ifindex: interface as _,
				},
			),
		}
	}
	if let Some(segment) = segment {
		control.push(libc::SOL_UDP, libc::UDP_SEGMENT, segment);
	}
	let target = SockAddr::from(target);
	let mut iov = libc::iovec {
		iov_base: data.as_ptr().cast_mut().cast(),
		iov_len: data.len(),
	};
	// SAFETY: all zeros is a valid `msghdr`: no address, no data, no control messages.
	let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
	message.msg_name = target.as_ptr().cast_mut().cast();
	message.msg_namelen = target.len();
	message.msg_iov = &raw mut iov;
	message.msg_iovlen = 1;
	if control.length > 0 {
		message.msg_control = control.bytes.as_mut_ptr().cast();
		message.msg_controllen = control.length as _;
	}
	loop {
		// SAFETY: `message` points to the address, the data and the control messages above, which
		// outlive the call. The kernel only reads them.
		let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, 0) };
		if let Ok(sent) = usize::try_from(sent) {
			return Ok(sent);
		}
		let error = io::Error::last_os_error();
		if error.kind() != io::ErrorKind::Interrupted {
			return Err(error);
		}
	}
}

/// Control messages for the kernel, one after the other. Aligned for their headers.
#[derive(Default)]
struct Messages {
	bytes: [u64; 12],
	length: usize,
}

impl Messages {
	/// `T` is the plain content of the message `kind` of `level`.
	fn push<T: Copy>(&mut self, level: libc::c_int, kind: libc::c_int, content: T) {
		// SAFETY: only computes sizes.
		let (space, length) = unsafe {
			(
				libc::CMSG_SPACE(size_of::<T>() as _) as usize,
				libc::CMSG_LEN(size_of::<T>() as _),
			)
		};
		assert!(self.length + space <= size_of_val(&self.bytes));
		// SAFETY: the message fits, as just checked. `CMSG_SPACE` keeps the next header aligned like the
		// first, and the content is written unaligned.
		unsafe {
			let header = self.bytes.as_mut_ptr().byte_add(self.length).cast::<libc::cmsghdr>();
			(*header).cmsg_level = level;
			(*header).cmsg_type = kind;
			(*header).cmsg_len = length as _;
			libc::CMSG_DATA(header).cast::<T>().write_unaligned(content);
		}
		self.length += space;
	}
}

/// A socket at `address` with these buffers. No other program can bind the port as well.
pub(crate) fn bind(address: SocketAddr, buffers: usize) -> io::Result<UdpSocket> {
	let socket = socket2::Socket::new(socket2::Domain::for_address(address), socket2::Type::DGRAM, None)?;
	socket.set_recv_buffer_size(buffers)?;
	socket.set_send_buffer_size(buffers)?;
	socket.set_nonblocking(true)?;
	socket.bind(&address.into())?;
	Ok(socket.into())
}
