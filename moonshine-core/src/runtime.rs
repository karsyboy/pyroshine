//! Explicit host desktop and local management endpoints. A service runtime is
//! not a desktop runtime, even when both belong to the same Unix user.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn uid() -> u32 {
	// SAFETY: geteuid has no preconditions.
	unsafe { libc::geteuid() }
}

pub fn logind_runtime_dir() -> PathBuf {
	PathBuf::from(format!("/run/user/{}", uid()))
}

/// The login session's runtime, not the daemon's private XDG_RUNTIME_DIR.
/// The daemon captures its original desktop context before starting threads.
/// Desktop tools themselves still use the desktop environment they inherit.
pub fn desktop_runtime_dir() -> PathBuf {
	std::env::var_os("MOONSHINE_DESKTOP_RUNTIME_DIR")
		.map(PathBuf::from)
		.or_else(dirs::runtime_dir)
		.filter(|path| path.is_absolute())
		.unwrap_or_else(logind_runtime_dir)
}

/// D-Bus addresses use percent escapes for bytes outside the address grammar.
pub fn unix_address(path: &Path) -> String {
	let mut address = String::from("unix:path=");
	for byte in path.as_os_str().as_bytes() {
		if byte.is_ascii_alphanumeric() || matches!(*byte, b'/' | b'_' | b'-' | b'.') {
			address.push(char::from(*byte));
		} else {
			use std::fmt::Write as _;
			let _ = write!(address, "%{byte:02X}");
		}
	}
	address
}

pub fn desktop_bus_address() -> String {
	std::env::var("MOONSHINE_DESKTOP_BUS")
		.ok()
		.or_else(|| std::env::var("DBUS_SESSION_BUS_ADDRESS").ok())
		.filter(|value| !value.is_empty())
		.unwrap_or_else(|| unix_address(&desktop_runtime_dir().join("bus")))
}

pub async fn desktop_bus() -> zbus::Result<zbus::Connection> {
	zbus::connection::Builder::address(desktop_bus_address().as_str())?
		.method_timeout(Duration::from_secs(3))
		.build()
		.await
}

/// The runtime fallback for an invocation outside systemd, independent of login.
/// The caller must validate ownership/mode and hold the runtime lock.
pub fn standalone_runtime_dir() -> PathBuf {
	PathBuf::from(format!("/tmp/pyroshine-{}", uid()))
}

/// Read this process's user from NSS, wherever the system keeps its users.
pub(crate) fn account<T>(read: impl FnOnce(&libc::passwd) -> T) -> Option<T> {
	let mut buffer = vec![0u8; 16384];
	let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
	let mut result = std::ptr::null_mut();
	// SAFETY: the record, result and buffer are writable for the supplied lengths.
	let status = unsafe {
		libc::getpwuid_r(
			uid(),
			record.as_mut_ptr(),
			buffer.as_mut_ptr().cast(),
			buffer.len(),
			&mut result,
		)
	};
	if status != 0 || result.is_null() {
		return None;
	}
	// SAFETY: getpwuid_r succeeded, and what the record points to is in the live buffer.
	Some(read(unsafe { &*result }))
}

/// Resolve the account name through NSS, not through a possibly stale USER
/// variable. The packaged template uses the account name as its instance.
fn account_name() -> Option<String> {
	// SAFETY: the record of `account` has a C string.
	let name = account(|user| {
		unsafe { std::ffi::CStr::from_ptr(user.pw_name) }
			.to_str()
			.map(str::to_owned)
	})?
	.ok()?;
	(!name.is_empty() && !name.contains('/')).then_some(name)
}

pub fn management_socket(runtime: &Path) -> PathBuf {
	runtime.join("management-bus")
}

/// A socket owned by this account inside a private, non-symlink runtime.
fn private_socket(runtime: &Path) -> Option<String> {
	let meta = std::fs::symlink_metadata(runtime).ok()?;
	if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o777 != 0o700 {
		return None;
	}
	let socket = management_socket(runtime);
	let meta = std::fs::symlink_metadata(&socket).ok()?;
	(meta.file_type().is_socket() && meta.uid() == uid()).then(|| unix_address(&socket))
}

/// Discover the default system or standalone daemon. An explicit address wins;
/// without a dedicated socket, older installations can still use the session bus.
pub fn management_address() -> Option<String> {
	if let Ok(address) = std::env::var("MOONSHINE_MANAGEMENT_BUS") {
		return Some(address);
	}
	if let Some(address) = std::env::var_os("RUNTIME_DIRECTORY").and_then(|path| private_socket(Path::new(&path))) {
		return Some(address);
	}
	if let Some(address) =
		account_name().and_then(|name| private_socket(&PathBuf::from(format!("/run/pyroshine-{name}"))))
	{
		return Some(address);
	}
	private_socket(&standalone_runtime_dir())
}

/// Explicit PipeWire remote for the host desktop. An administrator's configured
/// remote/runtime (e.g. system-wide PipeWire) keeps precedence.
pub(crate) fn desktop_pipewire_remote() -> Option<String> {
	let configured = std::env::var("PIPEWIRE_REMOTE").ok();
	let remote = configured.as_deref().unwrap_or("pipewire-0");
	if Path::new(remote).is_absolute() {
		return Some(remote.into());
	}
	let runtime = std::env::var_os("PIPEWIRE_RUNTIME_DIR").map(PathBuf::from);
	let dir = runtime.clone().unwrap_or_else(desktop_runtime_dir);
	let socket = dir.join(remote);
	// If there is no conventional socket, allow PipeWire's client configuration
	// to select its own remote (including a system-wide server).
	(configured.is_some() || runtime.is_some() || socket.exists()).then(|| socket.to_string_lossy().into_owned())
}

/// The sound server of the user's desktop. The server's environment does not name it: this
/// process has a runtime directory of its own.
pub(crate) fn desktop_sound_socket() -> PathBuf {
	desktop_runtime_dir().join("pulse/native")
}

/// What to show the desktop's sound server. PulseAudio lets the same user in without a cookie, or
/// with a wrong one. PipeWire ignores what it says, but refuses one of another length.
pub(crate) fn desktop_sound_cookie() -> Vec<u8> {
	const BYTES: usize = 256;
	pulseaudio::cookie_path_from_env()
		.and_then(|path| std::fs::read(path).ok())
		.filter(|cookie| cookie.len() == BYTES)
		.unwrap_or_else(|| vec![0; BYTES])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dbus_address_escapes_special_bytes() {
		assert_eq!(unix_address(Path::new("/tmp/a,b %")), "unix:path=/tmp/a%2Cb%20%25");
	}

	#[test]
	fn management_discovery_rejects_an_insecure_runtime() {
		let dir = tempfile::tempdir().unwrap();
		use std::os::unix::fs::PermissionsExt;
		let socket = management_socket(dir.path());
		let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
		std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
		assert_eq!(private_socket(dir.path()), Some(unix_address(&socket)));
		std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
		assert_eq!(private_socket(dir.path()), None);
	}
}
