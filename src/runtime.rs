//! Single-threaded bootstrap for daemon and healthcheck invocations.
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use moonshine_core::runtime::{logind_runtime_dir, standalone_runtime_dir, uid, unix_address};

/// Keep the lock for the daemon's lifetime. Systemd owns the packaged runtime;
/// the standalone directory may remain on disk, but cannot be used concurrently.
pub struct Runtime {
	_lock: Option<File>,
}

fn private_directory(path: &Path) -> Result<(), String> {
	if !path.is_absolute() {
		return Err("The runtime directory must be absolute".into());
	}
	match std::fs::DirBuilder::new().mode(0o700).create(path) {
		Ok(()) => {},
		Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {},
		Err(error) => return Err(format!("Cannot create runtime {}: {error}", path.display())),
	}
	let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
	if !metadata.is_dir() || metadata.uid() != uid() || metadata.mode() & 0o777 != 0o700 {
		return Err(format!(
			"Runtime {} must be a non-symlink directory owned by this user with mode 0700",
			path.display()
		));
	}
	Ok(())
}

/// The host desktop's runtime: an explicit `MOONSHINE_DESKTOP_RUNTIME_DIR`, else an inherited
/// `XDG_RUNTIME_DIR` owned by this user (a login, `systemd-run --user`, or a test instance's own
/// runtime, which keeps it away from the real desktop), else logind's `/run/user/<uid>`. A system
/// service inherits no `XDG_RUNTIME_DIR`, so it takes logind's.
fn desktop_runtime(explicit: Option<PathBuf>, inherited: Option<PathBuf>, runtime: &Path) -> PathBuf {
	explicit
		.or_else(|| {
			inherited.filter(|dir| {
				dir.is_absolute()
					&& !dir.starts_with(runtime)
					&& !runtime.starts_with(dir)
					&& std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid())
			})
		})
		.unwrap_or_else(logind_runtime_dir)
}

/// Only called before any threads are created. No desktop/client/helper command
/// changes its inherited environment. The daemon keeps desktop endpoints separate.
pub fn prepare(daemon: bool) -> Result<Runtime, String> {
	let runtime = std::env::var_os("RUNTIME_DIRECTORY")
		.filter(|value| !value.is_empty())
		.map(PathBuf::from)
		.unwrap_or_else(standalone_runtime_dir);
	let inherited = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
	let desktop = desktop_runtime(
		std::env::var_os("MOONSHINE_DESKTOP_RUNTIME_DIR").map(PathBuf::from),
		inherited.clone(),
		&runtime,
	);
	let desktop_bus = std::env::var("MOONSHINE_DESKTOP_BUS")
		.ok()
		.or_else(|| {
			(inherited.as_ref() == Some(&desktop))
				.then(|| std::env::var("DBUS_SESSION_BUS_ADDRESS").ok())
				.flatten()
		})
		.filter(|value| !value.is_empty())
		.unwrap_or_else(|| unix_address(&desktop.join("bus")));
	if runtime.starts_with(&desktop) || desktop.starts_with(&runtime) {
		return Err("The service runtime must be independent of the desktop runtime".into());
	}
	private_directory(&runtime)?;
	let lock = if daemon {
		let file = OpenOptions::new()
			.create(true)
			.truncate(false)
			.read(true)
			.write(true)
			.mode(0o600)
			.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
			.open(runtime.join(".daemon-lock"))
			.map_err(|error| format!("Cannot open runtime lock: {error}"))?;
		if !file.metadata().is_ok_and(|meta| meta.is_file() && meta.uid() == uid()) {
			return Err("Invalid runtime lock".into());
		}
		// SAFETY: the file descriptor remains owned by `file`.
		if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
			return Err("Another Pyroshine process owns this runtime".into());
		}
		Some(file)
	} else {
		None
	};
	// SAFETY: main calls this after helper dispatch/CLI parsing and before
	// starting Tokio or any other thread. Never mutate the environment later.
	unsafe {
		std::env::set_var("MOONSHINE_DESKTOP_RUNTIME_DIR", desktop);
		std::env::set_var("MOONSHINE_DESKTOP_BUS", desktop_bus);
		std::env::set_var("XDG_RUNTIME_DIR", runtime);
		std::env::remove_var("DBUS_SESSION_BUS_ADDRESS");
	}
	Ok(Runtime { _lock: lock })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_inherited_runtime_is_the_desktop_unless_it_is_unusable() {
		let service = tempfile::tempdir().unwrap();
		let inherited = tempfile::tempdir().unwrap();
		let explicit = PathBuf::from("/explicit/desktop");
		// An explicit desktop runtime wins.
		assert_eq!(
			desktop_runtime(Some(explicit.clone()), Some(inherited.path().into()), service.path()),
			explicit
		);
		// A test instance's own runtime (no display variables) stays its desktop.
		assert_eq!(
			desktop_runtime(None, Some(inherited.path().into()), service.path()),
			inherited.path()
		);
		// Missing, relative, or overlapping the service runtime: logind's.
		assert_eq!(desktop_runtime(None, None, service.path()), logind_runtime_dir());
		assert_eq!(
			desktop_runtime(None, Some("relative".into()), service.path()),
			logind_runtime_dir()
		);
		assert_eq!(
			desktop_runtime(None, Some(service.path().into()), service.path()),
			logind_runtime_dir()
		);
		assert_eq!(
			desktop_runtime(None, Some(inherited.path().join("missing")), service.path()),
			logind_runtime_dir()
		);
	}
}
