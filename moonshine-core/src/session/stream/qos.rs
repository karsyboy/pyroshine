//! Media socket QoS marking.
//!
//! GameStream's `qosTrafficType` asks the host to mark its media. The DSCP
//! values follow moonlight-common-c's client (video CS5, audio CS7): Wi-Fi
//! drivers derive the WMM access category from the DSCP's top three bits
//! (video, voice), and DSCP-aware switches and routers queue by it.
//!
//! The local priority (`SO_PRIORITY`) is chosen separately, for the host's own
//! qdisc. Setting `IP_TOS` resets it to best effort, and the default priomap of
//! `pfifo_fast` and banded `fq` puts priority 6 (interactive) in the first
//! band but priority 5 in the last. moonlight-common-c's video priority 5
//! targets 802.1d user priorities, which Linux Wi-Fi only honors as
//! 256 + priority, so copying it would demote video behind best-effort traffic
//! on the host. Audio gets priority 6, so its few small packets never wait
//! behind a video frame's chunks; video stays best effort. `fq_codel` (the
//! common default) ignores priority and isolates the flows anyway.
//!
//! Sockets bound to `::` carry IPv6 and IPv4-mapped traffic, so both the IPv6
//! traffic class and the IPv4 TOS are set; whichever does not apply fails
//! harmlessly.

use std::os::fd::AsRawFd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaClass {
	Audio,
	Video,
}

impl MediaClass {
	/// IPv4 TOS / IPv6 traffic class byte (DSCP << 2).
	pub(crate) fn traffic_class(self, enabled: bool) -> u32 {
		match (enabled, self) {
			(false, _) => 0,
			(true, MediaClass::Video) => 160,
			(true, MediaClass::Audio) => 224,
		}
	}

	/// `SO_PRIORITY` (`TC_PRIO_*`) for the host's qdisc.
	pub(crate) fn local_priority(self, enabled: bool) -> libc::c_int {
		match (enabled, self) {
			(true, MediaClass::Audio) => 6,
			_ => 0,
		}
	}
}

/// Mark `socket` for `class`, or clear the marking when `enabled` is false.
/// Failures are logged at debug level: marking is advisory, and an IPv4-only
/// socket rejects the IPv6 option.
pub(crate) fn apply(socket: &impl AsRawFd, class: MediaClass, enabled: bool) {
	let fd = socket.as_raw_fd();
	let traffic_class = class.traffic_class(enabled) as libc::c_int;
	let ipv4 = set(fd, libc::IPPROTO_IP, libc::IP_TOS, traffic_class);
	let ipv6 = set(fd, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, traffic_class);
	if ipv4.is_err() && ipv6.is_err() {
		tracing::debug!(?class, ?ipv4, ?ipv6, "Could not set the media socket's traffic class");
	}
	// After IP_TOS, which resets the priority.
	if let Err(error) = set(fd, libc::SOL_SOCKET, libc::SO_PRIORITY, class.local_priority(enabled)) {
		tracing::debug!(?class, %error, "Could not set the media socket's priority");
	}
}

fn set(fd: std::os::fd::RawFd, level: libc::c_int, name: libc::c_int, value: libc::c_int) -> std::io::Result<()> {
	// SAFETY: `fd` is a socket the caller keeps open for the call; the option
	// value is a plain int whose size is passed alongside it.
	let result = unsafe {
		libc::setsockopt(
			fd,
			level,
			name,
			std::ptr::from_ref(&value).cast(),
			std::mem::size_of::<libc::c_int>() as libc::socklen_t,
		)
	};
	if result == 0 {
		Ok(())
	} else {
		Err(std::io::Error::last_os_error())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn get(fd: std::os::fd::RawFd, level: libc::c_int, name: libc::c_int) -> libc::c_int {
		let mut value: libc::c_int = -1;
		let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
		// SAFETY: reads one int option into initialized storage of the given size.
		let result = unsafe { libc::getsockopt(fd, level, name, std::ptr::from_mut(&mut value).cast(), &mut len) };
		assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
		value
	}

	#[test]
	fn marks_ipv4_media_and_clears_it() {
		let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		let fd = socket.as_raw_fd();
		apply(&socket, MediaClass::Audio, true);
		assert_eq!(get(fd, libc::IPPROTO_IP, libc::IP_TOS), 224);
		assert_eq!(get(fd, libc::SOL_SOCKET, libc::SO_PRIORITY), 6);
		apply(&socket, MediaClass::Video, true);
		assert_eq!(get(fd, libc::IPPROTO_IP, libc::IP_TOS), 160);
		assert_eq!(
			get(fd, libc::SOL_SOCKET, libc::SO_PRIORITY),
			0,
			"video stays in the best-effort band"
		);
		apply(&socket, MediaClass::Audio, false);
		assert_eq!(get(fd, libc::IPPROTO_IP, libc::IP_TOS), 0);
		assert_eq!(get(fd, libc::SOL_SOCKET, libc::SO_PRIORITY), 0);
	}

	#[test]
	fn marks_dual_stack_sockets_for_ipv6_too() {
		let Ok(socket) = std::net::UdpSocket::bind("[::1]:0") else {
			return; // No IPv6 on this host.
		};
		let fd = socket.as_raw_fd();
		apply(&socket, MediaClass::Video, true);
		assert_eq!(get(fd, libc::IPPROTO_IPV6, libc::IPV6_TCLASS), 160);
	}
}
