//! The folder of one session in the service's runtime folder, for the sockets that its application
//! uses (the sound server's).
//!
//! The session's sandbox shows it, and the application can write there. So it is made for one
//! session, with a name that none had before, and removed after it: nothing that an application
//! leaves is there for another one, or for Pyroshine to fall over. Only what stands in the runtime
//! folder itself, which no sandbox shows, is found by its path; what is in the folder is removed
//! without following links ([`Folder`]).
//!
//! A crash leaves the folder behind. The next session removes it: a folder in use is locked.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::FlockOperation;

use crate::untrusted::Folder;

/// The folder's name is this and eight hexadecimal digits.
const PREFIX: &str = "moonshine-";

/// Dropping it removes the folder, on a thread of its own: an application can leave many files.
#[derive(Debug)]
pub(crate) struct RuntimeFolder {
	path: PathBuf,
	/// Locked while the folder is in use.
	lock: Option<File>,
}

impl RuntimeFolder {
	/// Make a folder in `runtime`, and remove what ended sessions left there. Blocks.
	pub fn create(runtime: &Path) -> io::Result<Self> {
		remove_left(runtime);
		loop {
			let id = uuid::Uuid::new_v4().simple().to_string();
			let path = runtime.join(format!("{PREFIX}{}", &id[..8]));
			// Fails when there is anything of this name, also a link.
			match std::fs::DirBuilder::new().mode(0o700).create(&path) {
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
				result => result?,
			}
			// Another process that is just removing old folders can have taken it for one.
			if let Some(lock) = lock(&path)?
				&& path.exists()
			{
				return Ok(Self { path, lock: Some(lock) });
			}
		}
	}

	pub fn path(&self) -> &Path {
		&self.path
	}
}

impl Drop for RuntimeFolder {
	fn drop(&mut self) {
		let (path, lock) = (self.path.clone(), self.lock.take());
		let remove = move || {
			remove(&path);
			drop(lock);
		};
		if let Err(e) = std::thread::Builder::new().name("runtime-folder".into()).spawn(remove) {
			tracing::warn!("Failed to start a thread to remove the session's runtime folder: {e}");
		}
	}
}

/// Lock the folder at `path`. `None` when it is in use, or gone.
fn lock(path: &Path) -> io::Result<Option<File>> {
	let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
	let folder = match std::fs::OpenOptions::new().read(true).custom_flags(flags).open(path) {
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
		folder => folder?,
	};
	match rustix::fs::flock(&folder, FlockOperation::NonBlockingLockExclusive) {
		Ok(()) => Ok(Some(folder)),
		Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
		Err(e) => Err(e.into()),
	}
}

fn remove(path: &Path) {
	let removed = match (path.parent(), path.file_name()) {
		(Some(runtime), Some(name)) => Folder::open(runtime).and_then(|runtime| runtime.remove_all(name)),
		_ => Ok(()),
	};
	if let Err(e) = removed {
		tracing::warn!("Cannot remove the session's runtime folder {}: {e}", path.display());
	}
}

/// Remove the folders in `runtime` that no session uses.
fn remove_left(runtime: &Path) {
	let left = || -> io::Result<()> {
		let folder = Folder::open(runtime)?;
		for name in folder.names()? {
			let name = name?;
			if !is_ours(&name) {
				continue;
			}
			// One entry that is no folder, or cannot be opened, must not keep the others.
			let one = || -> io::Result<()> {
				// An application can have made its folder unreadable.
				if let Some(old) = folder.folder(&name)? {
					old.make_writable()?;
				}
				let path = runtime.join(&name);
				if let Some(lock) = lock(&path)? {
					remove(&path);
					drop(lock);
				}
				Ok(())
			};
			if let Err(e) = one() {
				tracing::debug!("Left {name:?} in the runtime folder: {e}");
			}
		}
		Ok(())
	};
	if let Err(e) = left() {
		tracing::warn!("Cannot remove the runtime folders of ended sessions: {e}");
	}
}

fn is_ours(name: &OsStr) -> bool {
	name.to_str()
		.and_then(|name| name.strip_prefix(PREFIX))
		.is_some_and(|id| id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::{PermissionsExt, symlink};
	use std::time::{Duration, Instant};

	fn wait_gone(path: &Path) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while path.symlink_metadata().is_ok() {
			assert!(Instant::now() < deadline, "{} is still there", path.display());
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	/// What an application can do to its session's folder.
	fn spoil(folder: &Path, target: &Path) {
		std::fs::create_dir_all(folder.join("pulse/native/full")).unwrap();
		std::fs::write(folder.join("left"), "for the next one").unwrap();
		symlink(target, folder.join("link")).unwrap();
		symlink(target, folder.join("pulse/native/link")).unwrap();
		for hidden in ["pulse/native", "pulse", ""] {
			std::fs::set_permissions(folder.join(hidden), PermissionsExt::from_mode(0o000)).unwrap();
		}
	}

	#[test]
	fn every_session_has_a_new_folder_that_goes_with_it() {
		let root = tempfile::tempdir().unwrap();
		let (runtime, target) = (root.path().join("runtime"), root.path().join("target"));
		std::fs::create_dir_all(&runtime).unwrap();
		std::fs::create_dir(&target).unwrap();
		std::fs::write(target.join("native"), "the desktop's").unwrap();

		let first = RuntimeFolder::create(&runtime).unwrap();
		let second = RuntimeFolder::create(&runtime).unwrap();
		assert_ne!(first.path(), second.path());
		assert_eq!(first.path().metadata().unwrap().permissions().mode() & 0o777, 0o700);
		spoil(first.path(), &target);
		let path = first.path().to_path_buf();
		drop(first);
		wait_gone(&path);
		assert!(second.path().exists());
		assert_eq!(std::fs::read_to_string(target.join("native")).unwrap(), "the desktop's");
	}

	#[test]
	fn a_crashed_sessions_folder_is_removed_and_nothing_else() {
		let root = tempfile::tempdir().unwrap();
		let (runtime, target) = (root.path().join("runtime"), root.path().join("target"));
		std::fs::create_dir_all(&target).unwrap();
		std::fs::write(target.join("native"), "the desktop's").unwrap();
		let left = runtime.join("moonshine-0123abcd");
		std::fs::create_dir_all(&left).unwrap();
		spoil(&left, &target);
		for other in ["moonshine-bench", "moonshine-0123ABCD", "moonshine-0123abcd0", "pulse"] {
			std::fs::create_dir(runtime.join(other)).unwrap();
		}

		// Entries with such a name that are no folders are passed over, and do not keep the rest.
		std::fs::write(runtime.join("moonshine-00000000"), "no folder").unwrap();
		symlink(&target, runtime.join("moonshine-00000001")).unwrap();

		let used = RuntimeFolder::create(&runtime).unwrap();
		assert!(left.symlink_metadata().is_err());
		let _next = RuntimeFolder::create(&runtime).unwrap();
		assert!(used.path().exists(), "it is in use");
		for other in ["moonshine-bench", "moonshine-0123ABCD", "moonshine-0123abcd0", "pulse"] {
			assert!(runtime.join(other).exists(), "{other}");
		}
		assert_eq!(std::fs::read_to_string(target.join("native")).unwrap(), "the desktop's");
	}
}
