//! The daemon's same-UID local management bus. No desktop service activation,
//! no TCP listener, and no dependency on the user's logind lifetime.
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_shutdown::ShutdownManager;

use super::Management;
use crate::{ShutdownReason, runtime};

fn configuration(uid: u32) -> String {
	format!(
		"<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>\
		 <policy context=\"default\"><deny user=\"*\"/><allow user=\"{uid}\"/>\
		 <allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/>\
		 </policy></busconfig>"
	)
}

fn remove_stale_socket(socket: &Path) -> std::io::Result<()> {
	match std::fs::symlink_metadata(socket) {
		Ok(meta) if meta.file_type().is_socket() => match std::os::unix::net::UnixStream::connect(socket) {
			Ok(_) => Err(std::io::Error::new(
				std::io::ErrorKind::AddrInUse,
				"Management socket is live",
			)),
			Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(socket),
			Err(error) => Err(error),
		},
		Ok(_) => Err(std::io::Error::new(
			std::io::ErrorKind::AlreadyExists,
			"Management path is not a socket",
		)),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(error),
	}
}

/// The first wait before starting the bus again, and the longest.
const RETRY_DELAY: (Duration, Duration) = (Duration::from_secs(3), Duration::from_secs(60));

pub(super) fn spawn(management: Arc<Management>, shutdown: ShutdownManager<ShutdownReason>) {
	let Ok(delay) = shutdown.delay_shutdown_token() else {
		return;
	};
	tokio::spawn(async move {
		let _delay = delay;
		let Some(dir) = dirs::runtime_dir() else { return };
		let socket = runtime::management_socket(&dir);
		let address = runtime::unix_address(&socket);
		// A bus that ran for a while restarts promptly and is reported again. Quick repeated
		// failures (no dbus-daemon installed) are reported once and retried less and less often.
		let mut delay = RETRY_DELAY.0;
		let mut reported = false;
		loop {
			let started = std::time::Instant::now();
			let result = serve(&management, &shutdown, &dir, &socket, &address).await;
			if started.elapsed() >= RETRY_DELAY.1 {
				delay = RETRY_DELAY.0;
				reported = false;
			}
			if let Err(error) = result {
				if reported {
					tracing::debug!(%error, "Local management bus still unavailable; retrying in {delay:?}");
				} else {
					tracing::warn!(
						%error,
						"Local management bus unavailable; `pyroshine` commands and the tray cannot reach the \
						 server until it starts. Retrying."
					);
					reported = true;
				}
			}
			tokio::select! {
				_ = shutdown.wait_shutdown_triggered() => return,
				() = tokio::time::sleep(delay) => {},
			}
			delay = (delay * 2).min(RETRY_DELAY.1);
		}
	});
}

async fn serve(
	management: &Arc<Management>,
	shutdown: &ShutdownManager<ShutdownReason>,
	dir: &Path,
	socket: &Path,
	address: &str,
) -> std::io::Result<()> {
	let (_config, mut child) = start_bus(dir, socket, address)?;
	let result = tokio::select! {
		_ = shutdown.wait_shutdown_triggered() => Ok(()),
		status = child.wait() => status.and_then(|status| Err(std::io::Error::other(format!("dbus-daemon exited: {status}")))),
		() = super::dbus::serve_transport(management.clone(), || {
			zbus::connection::Builder::address(address)
		}, false) => Err(std::io::Error::other("Management transport stopped")),
	};
	// The delay token remains held until the child is reaped, including restart.
	stop_bus(&mut child, socket).await?;
	result
}

fn start_bus(
	dir: &Path,
	socket: &Path,
	address: &str,
) -> std::io::Result<(tempfile::NamedTempFile, tokio::process::Child)> {
	remove_stale_socket(socket)?;
	let mut config = tempfile::NamedTempFile::new_in(dir)?;
	config.write_all(configuration(runtime::uid()).as_bytes())?;
	let mut command = tokio::process::Command::new("dbus-daemon");
	command
		.arg("--nofork")
		.arg("--nopidfile")
		.arg(format!("--config-file={}", config.path().display()))
		.arg(format!("--address={address}"))
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.kill_on_drop(true);
	// SAFETY: only syscalls between fork and exec. Protect standalone invocations
	// from an orphaned bus if the server is killed before normal shutdown.
	let parent = unsafe { libc::getpid() };
	unsafe {
		command.pre_exec(move || {
			if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
				return Err(std::io::Error::last_os_error());
			}
			if libc::getppid() != parent {
				return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Server exited"));
			}
			Ok(())
		});
	}
	// The signal is for the death of the thread that starts the bus, and this one may end while
	// the server runs.
	let child = crate::parent_thread::spawn(command)?;
	Ok((config, child))
}

async fn stop_bus(child: &mut tokio::process::Child, socket: &Path) -> std::io::Result<()> {
	if child.try_wait()?.is_none() {
		child.kill().await?;
	}
	remove_stale_socket(socket)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn private_bus_accepts_clients_and_can_restart() {
		let dir = tempfile::tempdir().unwrap();
		let socket = runtime::management_socket(dir.path());
		let address = runtime::unix_address(&socket);
		for unexpected_exit in [true, false] {
			let (_config, mut child) = start_bus(dir.path(), &socket, &address).unwrap();
			let connection = tokio::time::timeout(Duration::from_secs(5), async {
				loop {
					if let Ok(connection) = zbus::connection::Builder::address(address.as_str())
						.unwrap()
						.build()
						.await
					{
						break connection;
					}
					tokio::time::sleep(Duration::from_millis(25)).await;
				}
			})
			.await
			.expect("private bus becomes reachable");
			let proxy = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
			let names = tokio::time::timeout(Duration::from_secs(3), proxy.list_names())
				.await
				.unwrap()
				.unwrap();
			assert!(names.iter().any(|name| name.as_str() == "org.freedesktop.DBus"));
			assert!(remove_stale_socket(&socket).is_err());
			if unexpected_exit {
				child.kill().await.unwrap();
			}
			stop_bus(&mut child, &socket).await.unwrap();
			assert!(child.try_wait().unwrap().is_some());
			assert!(!socket.exists());
		}
	}

	/// The bus asks for a signal when its parent dies, and its parent is the thread that started it.
	#[test]
	fn the_bus_outlives_the_thread_that_started_it() {
		use crate::parent_thread::tests::{THREADS_ENDED, short_lived_threads};
		let dir = tempfile::tempdir().unwrap();
		let socket = runtime::management_socket(dir.path());
		let address = runtime::unix_address(&socket);
		short_lived_threads().block_on(async {
			let start = {
				let (dir, socket) = (dir.path().to_path_buf(), socket.clone());
				move || start_bus(&dir, &socket, &address)
			};
			let (_config, mut child) = tokio::task::spawn_blocking(start).await.unwrap().unwrap();
			tokio::time::sleep(THREADS_ENDED).await;
			assert!(child.try_wait().unwrap().is_none(), "the thread's end stopped the bus");
			stop_bus(&mut child, &socket).await.unwrap();
		});
	}

	#[test]
	fn live_socket_and_regular_file_are_not_removed() {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("bus");
		let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
		assert_eq!(
			remove_stale_socket(&socket).unwrap_err().kind(),
			std::io::ErrorKind::AddrInUse
		);
		drop(listener);
		remove_stale_socket(&socket).unwrap();
		std::fs::write(&socket, b"keep").unwrap();
		assert!(remove_stale_socket(&socket).is_err());
		assert_eq!(std::fs::read(&socket).unwrap(), b"keep");
	}
}
