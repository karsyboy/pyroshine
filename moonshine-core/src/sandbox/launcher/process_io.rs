//! Descriptors passed to the sandbox, and the standard output of applications.

use std::io::{Read, Write};
use std::os::fd::{OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::Stdio;

/// journald's socket for output streams (what `systemd-cat` and systemd's own units use).
const JOURNAL_STREAM_SOCKET: &str = "/run/systemd/journal/stdout";

/// The syslog priority of the lines of an output stream in the journal.
#[derive(Clone, Copy)]
pub(in crate::sandbox) enum Priority {
	Error = 3,
	Info = 6,
}

/// Map a systemd `StandardOutput`/`StandardError` value to a file for bwrap. The journal values
/// connect to journald's stream socket, with `identifier` as the lines' `SYSLOG_IDENTIFIER`.
pub(in crate::sandbox) fn standard_io(
	value: &Option<String>,
	identifier: &str,
	priority: Priority,
) -> Result<Stdio, String> {
	let Some(value) = value.as_deref() else {
		return Ok(Stdio::null());
	};
	let open = |path: &str, append: bool, truncate: bool| -> Result<Stdio, String> {
		std::fs::OpenOptions::new()
			.create(true)
			.write(true)
			.append(append)
			.truncate(truncate)
			.open(path)
			.map(Stdio::from)
			.map_err(|e| format!("Cannot open the output file {path}: {e}"))
	};
	if let Some(path) = value.strip_prefix("file:") {
		return open(path, false, false);
	}
	if let Some(path) = value.strip_prefix("append:") {
		return open(path, true, false);
	}
	if let Some(path) = value.strip_prefix("truncate:") {
		return open(path, false, true);
	}
	if value == "null" {
		return Ok(Stdio::null());
	}
	// systemd sends "kmsg" and "syslog" to the journal too.
	if ["journal", "kmsg", "syslog"]
		.iter()
		.any(|prefix| value.starts_with(prefix))
	{
		match journal_stream(identifier, priority) {
			Ok(stream) => return Ok(Stdio::from(OwnedFd::from(stream))),
			Err(e) => {
				tracing::debug!("Cannot connect to the journal ({e}); the output goes to Pyroshine's own output.")
			},
		}
	} else if value != "inherit" {
		tracing::debug!("Output \"{value}\" in the sandbox goes to Pyroshine's own output.");
	}
	Ok(Stdio::inherit())
}

/// The exit status of bwrap (which is the init's, which is the application's), for the log.
pub(super) fn describe_exit(status: std::process::ExitStatus) -> String {
	use std::os::unix::process::ExitStatusExt;
	match (status.code(), status.signal()) {
		(Some(code @ 125), _) => format!("exit code {code} (the sandbox's init failed)"),
		(Some(code @ 127), _) => format!("exit code {code} (the command could not be started)"),
		(Some(code), _) if code > 128 => format!("exit code {code} (signal {})", code - 128),
		(Some(code), _) => format!("exit code {code}"),
		(None, Some(signal)) => format!("signal {signal}"),
		(None, None) => format!("{status}"),
	}
}

/// Open an output stream to journald. The header is the one of journald's stdout protocol: the
/// identifier, the unit (empty: journald takes it from the cgroup), the priority, and four flags
/// (level prefix, forward to syslog, kmsg, console).
fn journal_stream(identifier: &str, priority: Priority) -> std::io::Result<std::os::unix::net::UnixStream> {
	use std::io::Write;
	let mut stream = std::os::unix::net::UnixStream::connect(JOURNAL_STREAM_SOCKET)?;
	stream.shutdown(std::net::Shutdown::Read)?;
	let identifier: String = identifier.chars().filter(|c| !c.is_control()).collect();
	write!(stream, "{identifier}\n\n{}\n0\n0\n0\n0\n", priority as u8)?;
	Ok(stream)
}

/// Open Pyroshine's own executable as an `O_PATH` fd, for `--ro-bind-fd`.
pub(super) fn open_own_executable() -> Result<OwnedFd, String> {
	let exe = std::env::current_exe().map_err(|e| format!("Cannot find Pyroshine's executable: {e}"))?;
	// After a rebuild, the running binary is deleted and a new one has its path.
	let exe = match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
		Some(path) => PathBuf::from(path),
		None => exe,
	};
	rustix::fs::open(
		&exe,
		rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
		rustix::fs::Mode::empty(),
	)
	.map_err(|e| format!("Cannot open Pyroshine's executable {}: {e}", exe.display()))
}

pub(super) fn pipe() -> Result<(OwnedFd, OwnedFd), String> {
	rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|e| format!("Cannot create a pipe: {e}"))
}

/// A pipe that holds `data` and then ends.
pub(super) fn pipe_with(data: &[u8]) -> Result<OwnedFd, String> {
	let (read, write) = pipe()?;
	write_all(write, data)?;
	Ok(read)
}

/// Write `data` and close the pipe.
pub(super) fn write_all(fd: OwnedFd, data: &[u8]) -> Result<(), String> {
	std::fs::File::from(fd)
		.write_all(data)
		.map_err(|e| format!("Cannot write to the sandbox: {e}"))
}

/// In the child, between fork and exec: put each fd at its fixed number. The sources are moved
/// above the targets first, so a source that already sits on a target number is not overwritten.
pub(super) fn dup_to_fixed(fds: &[(RawFd, RawFd)]) -> std::io::Result<()> {
	let mut moved = Vec::with_capacity(fds.len());
	for &(source, target) in fds {
		// SAFETY: async-signal-safe syscall.
		let high = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 100) };
		if high < 0 {
			return Err(std::io::Error::last_os_error());
		}
		moved.push((high, target));
	}
	for (high, target) in moved {
		// SAFETY: async-signal-safe syscall. dup2 clears close-on-exec on the target.
		if unsafe { libc::dup2(high, target) } < 0 {
			return Err(std::io::Error::last_os_error());
		}
	}
	Ok(())
}

/// Wait for the init's byte on the ready pipe. False at end of file (the sandbox failed).
pub(super) async fn read_ready(ready: OwnedFd) -> bool {
	tokio::task::spawn_blocking(move || {
		let mut byte = [0u8; 1];
		std::fs::File::from(ready).read(&mut byte).is_ok_and(|n| n == 1)
	})
	.await
	.unwrap_or(false)
}

/// Read `"child-pid": N` from bwrap's info fd.
pub(super) async fn read_child_pid(info: OwnedFd) -> Option<i32> {
	tokio::task::spawn_blocking(move || {
		let mut file = std::fs::File::from(info);
		let mut text = String::new();
		let mut buffer = [0u8; 256];
		loop {
			let n = file.read(&mut buffer).ok()?;
			if n == 0 {
				break;
			}
			text.push_str(&String::from_utf8_lossy(&buffer[..n]));
			if text.contains('}') {
				break;
			}
		}
		parse_child_pid(&text)
	})
	.await
	.ok()?
}

pub(in crate::sandbox) fn parse_child_pid(info: &str) -> Option<i32> {
	let value: serde_json::Value = serde_json::from_str(info.trim()).ok()?;
	value.get("child-pid")?.as_i64().map(|pid| pid as i32)
}
