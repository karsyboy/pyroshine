use std::os::fd::{AsFd, OwnedFd};

use zbus::{Connection, Message};

/// Holds a logind sleep-inhibit file descriptor for the lifetime of a session.
///
/// While this value is alive, logind will not suspend or hibernate the host.
/// Dropping it (which closes the underlying fd) releases the inhibit, so it is
/// enough to keep this in scope for the duration of a streaming session.
///
/// Moonshine acquires the inhibit on the user's behalf; the `moonshine` group
/// plus the polkit rule shipped with Moonshine grant the required permission
/// (see `dist/50-pyroshine-inhibit-sleep.rules`).
pub(crate) struct SleepInhibitor {
	_fd: OwnedFd,
}

impl SleepInhibitor {
	/// Ask logind to block sleep for the duration of the session.
	///
	/// Returns `None` if the inhibit could not be acquired (for example the user
	/// is not in the `moonshine` group, or the polkit rule is missing). This is
	/// non-fatal: streaming still works, the host may just suspend.
	pub async fn acquire() -> Option<Self> {
		let conn = match Connection::system().await {
			Ok(conn) => conn,
			Err(e) => {
				tracing::warn!("Sleep inhibit unavailable (no system bus): {e}");
				return None;
			},
		};
		Self::acquire_on(&conn).await
	}

	async fn acquire_on(conn: &Connection) -> Option<Self> {
		let msg = match conn
			.call_method(
				Some("org.freedesktop.login1"),
				"/org/freedesktop/login1",
				Some("org.freedesktop.login1.Manager"),
				"Inhibit",
				&("sleep", "Moonshine", "streaming session", "block"),
			)
			.await
		{
			Ok(msg) => msg,
			Err(e) => {
				tracing::warn!(
					"Failed to acquire sleep inhibit; is the user in the 'moonshine' group? Streaming continues, but the host may suspend."
				);
				tracing::debug!("Sleep inhibit error: {e}");
				return None;
			},
		};

		match lock_in(&msg)? {
			Ok(fd) => Some(Self { _fd: fd }),
			Err(e) => {
				tracing::warn!("Failed to duplicate sleep inhibit fd: {e}");
				None
			},
		}
	}
}

/// The lock in logind's reply to `Inhibit`, `None` if there is none.
///
/// logind releases the lock when the last copy of this descriptor is closed. The copy is therefore
/// close-on-exec: a program started meanwhile would otherwise keep the PC awake until it ends.
pub(crate) fn lock_in(reply: &Message) -> Option<std::io::Result<OwnedFd>> {
	// The descriptor belongs to the message, not to its body. The copy outlives the message.
	Some(reply.data().fds().first()?.as_fd().try_clone_to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
	use std::os::fd::AsRawFd;
	use std::path::{Path, PathBuf};
	use std::sync::Mutex;
	use std::time::Duration;

	use zbus::zvariant;

	use super::*;
	use crate::management::dbus_tests::PrivateBus;

	/// logind as far as a sleep inhibitor needs it: it gives out one end of a pipe, and the lock is
	/// held as long as anybody has that end open.
	struct Login(Mutex<Option<OwnedFd>>);

	#[zbus::interface(name = "org.freedesktop.login1.Manager")]
	impl Login {
		fn inhibit(&self, _what: &str, _who: &str, _why: &str, _mode: &str) -> zvariant::OwnedFd {
			self.0.lock().unwrap().take().unwrap().into()
		}
	}

	/// An inhibitor from a stand-in for logind on a private bus, and logind's end of the lock.
	pub(crate) async fn inhibitor() -> (SleepInhibitor, OwnedFd) {
		let (held, lock) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
		let bus = PrivateBus::start();
		// The builder listens for calls before it takes the name, so that none is lost.
		let _login = zbus::connection::Builder::address(bus.address())
			.unwrap()
			.serve_at("/org/freedesktop/login1", Login(Mutex::new(Some(lock))))
			.unwrap()
			.name("org.freedesktop.login1")
			.unwrap()
			.build()
			.await
			.unwrap();
		let inhibitor = SleepInhibitor::acquire_on(&bus.connect().await).await.unwrap();
		// The D-Bus library closes its own copies of the lock a moment later. They are not
		// close-on-exec, and not what these tests are about.
		let name = name_of(held.as_raw_fd().to_string()).unwrap();
		let deadline = std::time::Instant::now() + Duration::from_secs(10);
		while open_in_this_process(&name) > 2 {
			assert!(std::time::Instant::now() < deadline, "the library keeps the lock");
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
		(inhibitor, held)
	}

	fn name_of(descriptor: impl AsRef<Path>) -> std::io::Result<PathBuf> {
		std::fs::read_link(Path::new("/proc/self/fd").join(descriptor))
	}

	/// How many descriptors of this process are an end of the pipe `name`.
	fn open_in_this_process(name: &Path) -> usize {
		std::fs::read_dir("/proc/self/fd")
			.unwrap()
			.filter(|entry| name_of(entry.as_ref().unwrap().file_name()).is_ok_and(|other| other == name))
			.count()
	}

	#[tokio::test]
	async fn started_programs_do_not_inherit_the_lock() {
		let (inhibitor, _held) = inhibitor().await;
		// SAFETY: F_GETFD only reads the flags of an open descriptor.
		let flags = unsafe { libc::fcntl(inhibitor._fd.as_raw_fd(), libc::F_GETFD) };
		assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
	}
}
