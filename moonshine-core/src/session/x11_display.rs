//! The names of the sessions' X displays in the PC's network namespace.
//!
//! An X client looks for display `:N` at the abstract socket name `@/tmp/.X11-unix/XN` first, and
//! at the file of that name only when nobody answers there. Every program on the PC, in a sandbox
//! or not, shares the abstract names, so a session's X server must not listen at one: each other
//! session's application could connect to it, read its keys and send it input. Leaving the name
//! free is no better, since another program could take it and pose as the session's X server.
//!
//! So a session holds its name with a socket that does not listen. Clients get "connection
//! refused" there and go on to the file, which only the session's own sandbox shows.

use std::io;
use std::os::fd::OwnedFd;

use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

/// The path of the X server sockets, up to the display's number.
const SOCKET_PREFIX: &str = "/tmp/.X11-unix/X";

/// The abstract name of an X display. Dropping it releases the name.
#[derive(Debug)]
pub(crate) struct HeldName {
	_socket: OwnedFd,
}

impl HeldName {
	/// Fails with [`io::ErrorKind::AddrInUse`] when the name is taken, for example by an X server
	/// of the desktop.
	pub fn take(display: u32) -> io::Result<Self> {
		let socket = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
		let name = SocketAddrUnix::new_abstract_name(format!("{SOCKET_PREFIX}{display}").as_bytes())?;
		rustix::net::bind(&socket, &name)?;
		Ok(Self { _socket: socket })
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::linux::net::SocketAddrExt;
	use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};

	fn address(display: u32) -> SocketAddr {
		SocketAddr::from_abstract_name(format!("{SOCKET_PREFIX}{display}")).unwrap()
	}

	/// Displays that no X server uses, and that differ between test processes.
	fn free_display(offset: u32) -> u32 {
		1_000_000 + std::process::id() * 10 + offset
	}

	#[test]
	fn a_held_name_refuses_clients_and_other_servers() {
		let display = free_display(0);
		let held = HeldName::take(display).unwrap();
		// X clients go on to the file only for this error (or for a name that nobody has).
		let error = UnixStream::connect_addr(&address(display)).unwrap_err();
		assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
		let error = UnixListener::bind_addr(&address(display)).unwrap_err();
		assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
		assert_eq!(HeldName::take(display).unwrap_err().kind(), io::ErrorKind::AddrInUse);

		drop(held);
		HeldName::take(display).unwrap();
	}
}
