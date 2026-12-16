//! The guard's process: its socket, signals and service loop.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::journal::{Identity, journal_path, load, logind_login_exists};
use super::process::peer;
use super::{Guard, Phase};
use crate::desktop::Result;
use crate::desktop::native::Native;
use crate::desktop::wire::{self, Reply, Request};
use crate::session::capture::portal::desktop;

/// Set by the signal handlers; restoration remains on the owner thread.
static STOP: AtomicBool = AtomicBool::new(false);

/// Run only as `pyroshine desktop guard`, in the user's independently supervised unit.
pub fn run_guard() -> Result<()> {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(|e| e.to_string())?;
	let desktop = runtime.block_on(async {
		let bus = zbus::Connection::session().await.map_err(|e| e.to_string())?;
		desktop::discover(&bus).await.map_err(|e| e.to_string())
	})?;
	let metadata = std::fs::metadata(&desktop.wayland_socket).map_err(|e| e.to_string())?;
	let identity = Identity {
		uid: metadata.uid(),
		boot: std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(|e| e.to_string())?,
		socket: desktop.wayland_socket.clone(),
		inode: metadata.ino(),
		session: desktop.session_id.clone(),
	};
	let socket = GuardSocket::bind(identity.uid)?;
	let (native, unsupported) = match Native::connect(&desktop) {
		Ok(native) => (native, None),
		Err(reason) => (Native::Unavailable(reason.clone()), Some(reason)),
	};
	let path = journal_path()?;
	let journal = load(&path)?;
	let mut guard = Guard {
		native: Box::new(native),
		identity,
		login_exists: logind_login_exists,
		path,
		desktop: desktop.kind.as_str().into(),
		supported: unsupported.is_none(),
		journal,
		owner: None,
		owner_connection: None,
		owner_pid: 0,
		audio: None,
		phase: if unsupported.is_some() {
			Phase::Unsupported
		} else {
			Phase::Idle
		},
		error: unsupported,
		grace_deadline_ms: None,
		grace_deadline: None,
		grace_revision: 0,
		last_check: Instant::now(),
		last_topology: None,
	};
	if guard.journal.is_some() {
		guard.recover();
	}
	stop_on_signals();
	tracing::info!(socket=%socket.path.display(),"Desktop guard ready");
	while !STOP.load(Ordering::Relaxed) {
		match socket.listener.accept() {
			Ok((stream, _)) => guard.serve(stream)?,
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {},
			Err(e) => return Err(e.to_string()),
		}
		guard.tick();
		std::thread::sleep(Duration::from_millis(20));
	}
	guard.recover();
	let _ = std::fs::remove_file(&socket.path);
	if guard.journal.is_none() {
		return Ok(());
	}
	Err(guard
		.error
		.unwrap_or_else(|| "Desktop recovery incomplete at shutdown".into()))
}

/// The guard's socket. One guard runs per user: the lock is held for this process's lifetime.
struct GuardSocket {
	listener: UnixListener,
	path: PathBuf,
	_lock: File,
}

impl GuardSocket {
	fn bind(uid: u32) -> Result<Self> {
		let path = wire::socket_path()?;
		let directory = path.parent().ok_or("Invalid guard socket path")?;
		crate::durable::create_directories(directory).map_err(|e| e.to_string())?;
		std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
		let lock = lock(directory)?;
		if let Ok(metadata) = std::fs::symlink_metadata(&path) {
			if !metadata.file_type().is_socket() || metadata.uid() != uid {
				return Err("Refusing to replace an unowned desktop socket".into());
			}
			std::fs::remove_file(&path).map_err(|e| e.to_string())?;
		}
		let listener = UnixListener::bind(&path).map_err(|e| e.to_string())?;
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
		listener.set_nonblocking(true).map_err(|e| e.to_string())?;
		Ok(Self {
			listener,
			path,
			_lock: lock,
		})
	}
}

fn lock(directory: &Path) -> Result<File> {
	let lock = OpenOptions::new()
		.create(true)
		.truncate(false)
		.read(true)
		.write(true)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(directory.join("desktop-guard.lock"))
		.map_err(|e| e.to_string())?;
	// SAFETY: flock operates on a live descriptor, which the returned file keeps.
	if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
		return Err("Desktop guard is already running".into());
	}
	Ok(lock)
}

fn stop_on_signals() {
	extern "C" fn stop(_: libc::c_int) {
		STOP.store(true, Ordering::Relaxed);
	}
	// SAFETY: the handler has the required ABI and performs only a lock-free store.
	unsafe {
		libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
		libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
	}
}

/// What a request does to the desktop, which decides what a failure of it undoes.
#[derive(Default)]
struct Effect {
	/// It changes the desktop: a failure halfway restores it.
	mutation: bool,
	/// Its sender owns the transaction it started: an undeliverable reply restores the desktop.
	owns_transaction: bool,
}

impl Guard {
	/// Answer one request. An error is one of the connection's setup, not of the request.
	fn serve(&mut self, mut stream: UnixStream) -> Result<()> {
		stream
			.set_read_timeout(Some(Duration::from_millis(200)))
			.map_err(|e| e.to_string())?;
		stream
			.set_write_timeout(Some(Duration::from_secs(1)))
			.map_err(|e| e.to_string())?;
		let mut effect = Effect::default();
		let result = peer(&stream).and_then(|peer| {
			let request: Request = wire::read_message(&mut stream)?;
			let transaction = matches!(request, Request::Prepare { .. } | Request::Commit { .. });
			effect.mutation = transaction
				|| matches!(request, Request::Restore { .. })
				|| matches!(request, Request::SelectClient { .. }) && self.phase.is_streaming();
			let watch = matches!(request, Request::Watch { .. });
			let result = self.handle(request, peer.pid)?;
			effect.owns_transaction = transaction && self.owner_pid == peer.pid;
			if watch {
				self.owner_connection = Some(stream.try_clone().map_err(|e| e.to_string())?);
			}
			Ok(result)
		});
		let (target, error) = match result {
			Ok(target) => (target, None),
			Err(error) => {
				if effect.mutation
					&& self.journal.is_some()
					&& !self.phase.is_streaming()
					&& self.phase != Phase::RecoveryRequired
				{
					self.recover();
				}
				(None, Some(error))
			},
		};
		let reply = Reply {
			status: self.status(),
			lease: self.journal.as_ref().map(|j| j.lease.clone()),
			target,
			error,
		};
		self.deliver_reply(&mut stream, &reply, effect.owns_transaction);
		Ok(())
	}
}
