//! Who asks the guard, and whether the owner of the transaction still lives.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use crate::desktop::Result;

pub(in crate::desktop) fn peer(stream: &UnixStream) -> Result<libc::ucred> {
	let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
	let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
	// SAFETY: pointers and length describe the initialized ucred output buffer.
	if unsafe {
		libc::getsockopt(
			stream.as_raw_fd(),
			libc::SOL_SOCKET,
			libc::SO_PEERCRED,
			(&mut cred as *mut libc::ucred).cast(),
			&mut length,
		)
	} != 0
	{
		return Err(std::io::Error::last_os_error().to_string());
	}
	// SAFETY: geteuid has no preconditions.
	if cred.uid != unsafe { libc::geteuid() } {
		return Err("Desktop guard accepts only its own user".into());
	}
	Ok(cred)
}

pub(super) fn pidfd(pid: i32) -> Result<OwnedFd> {
	// SAFETY: pidfd_open has no pointer arguments; zero flags requests an owned fd.
	let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
	if fd < 0 {
		return Err(format!(
			"Cannot watch the desktop owner: {}",
			std::io::Error::last_os_error()
		));
	}
	// SAFETY: the successful syscall returned a fresh owned descriptor.
	Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

pub(super) fn connection_closed(stream: &UnixStream) -> bool {
	let mut poll = libc::pollfd {
		fd: stream.as_raw_fd(),
		events: libc::POLLRDHUP,
		revents: 0,
	};
	// SAFETY: one initialized pollfd. Only EOF/hangup, never media, is observed.
	unsafe { libc::poll(&mut poll, 1, 0) > 0 && poll.revents & (libc::POLLHUP | libc::POLLRDHUP | libc::POLLERR) != 0 }
}

pub(super) fn dead(fd: &OwnedFd) -> bool {
	let mut poll = libc::pollfd {
		fd: fd.as_raw_fd(),
		events: libc::POLLIN,
		revents: 0,
	};
	// SAFETY: one initialized pollfd, nonblocking observation only.
	unsafe { libc::poll(&mut poll, 1, 0) > 0 }
}
