//! Infrequent administrative writes: complete, private, synced staging files.
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

/// Run `work`, which waits for the disk. On one of the few workers that also carry the control
/// stream, another thread takes over the worker's other tasks first: a client's input must not
/// wait for a disk that is busy with a game's download. The caller still waits, so the order of
/// writes stays. Elsewhere it only runs.
pub(crate) fn off_worker<T>(work: impl FnOnce() -> T) -> T {
	use tokio::runtime::{Handle, RuntimeFlavor};
	match Handle::try_current().map(|handle| handle.runtime_flavor()) {
		Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
		_ => work(),
	}
}

pub(crate) fn directory(path: &Path) -> &Path {
	path.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."))
}

pub(crate) fn create_directories(directory: &Path) -> io::Result<()> {
	let mut missing = Vec::new();
	let mut cursor = directory;
	while !cursor.exists() && !cursor.as_os_str().is_empty() {
		missing.push(cursor);
		let Some(parent) = cursor.parent() else {
			break;
		};
		cursor = parent;
	}
	std::fs::create_dir_all(directory)?;
	// Sync newly created directory entries as well as the eventual file entry.
	for path in missing.into_iter().rev() {
		File::open(path)?.sync_all()?;
		File::open(self::directory(path))?.sync_all()?;
	}
	Ok(())
}

pub(crate) fn stage(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
	let parent = directory(path);
	create_directories(parent)?;
	// tempfile uses create-new and mode 0600 on Unix, independently of umask.
	let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
	if let Err(error) = checkpoint("write") {
		// Fault injection exercises a genuinely partial staging write.
		temporary.write_all(&bytes[..bytes.len() / 2])?;
		return Err(error);
	}
	temporary.write_all(bytes)?;
	checkpoint("file_sync")?;
	temporary.as_file().sync_all()?;
	Ok(temporary)
}

pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
	checkpoint("dir_sync")?;
	File::open(directory(path))?.sync_all()
}

/// [`sync_parent`] for a folder that is open.
pub(crate) fn sync_folder(folder: &crate::untrusted::Folder) -> io::Result<()> {
	checkpoint("dir_sync")?;
	folder.for_sync()?.sync_all()
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
	replace_with_mode(path, bytes, None)
}

/// [`replace`] with the replacement's permission bits set to `mode` (the
/// staging file is private until then); `None` keeps it private.
pub(crate) fn replace_with_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
	off_worker(|| {
		let temporary = stage(path, bytes)?;
		if let Some(mode) = mode {
			use std::os::unix::fs::PermissionsExt;
			temporary
				.as_file()
				.set_permissions(std::fs::Permissions::from_mode(mode))?;
		}
		Ok(publish(temporary, path)?)
	})
}

/// Why [`publish`] failed, which says what is on the disk now.
#[derive(Debug)]
pub(crate) enum PublishError {
	/// The old file, as it was.
	NotReplaced(io::Error),
	/// The new file, but after a power cut it may be the old one.
	NotSynced(io::Error),
}

impl From<PublishError> for io::Error {
	fn from(error: PublishError) -> Self {
		match error {
			PublishError::NotReplaced(error) | PublishError::NotSynced(error) => error,
		}
	}
}

/// Put `staged`, from [`stage`], in the place of `path`.
pub(crate) fn publish(staged: tempfile::NamedTempFile, path: &Path) -> Result<(), PublishError> {
	checkpoint("rename").map_err(PublishError::NotReplaced)?;
	staged
		.persist(path)
		.map_err(|error| PublishError::NotReplaced(error.error))?;
	sync_parent(path).map_err(PublishError::NotSynced)
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
	checkpoint("remove")?;
	std::fs::remove_file(path)?;
	sync_parent(path)
}

pub(crate) fn create(path: &Path, bytes: &[u8]) -> io::Result<()> {
	let temporary = stage(path, bytes)?;
	checkpoint("create")?;
	temporary.persist_noclobber(path).map_err(|e| e.error)?;
	sync_parent(path)
}

#[cfg(not(test))]
fn checkpoint(_: &str) -> io::Result<()> {
	Ok(())
}

#[cfg(test)]
thread_local! {
	static FAILURE: std::cell::RefCell<Option<(&'static str, usize, i32)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub(crate) fn fail_next(operation: &'static str, errno: i32) {
	FAILURE.with(|failure| *failure.borrow_mut() = Some((operation, 0, errno)));
}
#[cfg(test)]
pub(crate) fn fail_after(operation: &'static str, successful_calls: usize, errno: i32) {
	FAILURE.with(|failure| *failure.borrow_mut() = Some((operation, successful_calls, errno)));
}
#[cfg(test)]
thread_local! {
	static FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Whether each write of this thread fails from now on, as on a full disk.
#[cfg(test)]
pub(crate) fn set_disk_full(full: bool) {
	FULL.set(full);
}
#[cfg(test)]
type BeforeNext = Option<(&'static str, Box<dyn FnOnce()>)>;
#[cfg(test)]
thread_local! {
	static BEFORE: std::cell::RefCell<BeforeNext> = const { std::cell::RefCell::new(None) };
}
/// Run `then` before this thread's next `operation`.
#[cfg(test)]
fn before_next(operation: &'static str, then: impl FnOnce() + 'static) {
	BEFORE.with(|before| *before.borrow_mut() = Some((operation, Box::new(then))));
}
#[cfg(test)]
fn checkpoint(operation: &str) -> io::Result<()> {
	if let Some((_, then)) = BEFORE.with(|before| before.borrow_mut().take_if(|(expected, _)| *expected == operation)) {
		then();
	}
	if operation == "write" && FULL.get() {
		return Err(io::Error::from_raw_os_error(libc::ENOSPC));
	}
	FAILURE.with(|failure| {
		let mut failure = failure.borrow_mut();
		if failure.is_some_and(|(expected, _, _)| expected == operation) {
			if let Some((_, remaining, _)) = failure.as_mut()
				&& *remaining > 0
			{
				*remaining -= 1;
				return Ok(());
			}
			let (_, _, errno) = failure.take().unwrap();
			if errno == 0 {
				std::process::exit(91);
			}
			Err(io::Error::from_raw_os_error(errno))
		} else {
			Ok(())
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::PermissionsExt;

	/// Input and everything else on the worker goes on while a write waits for the disk.
	#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
	async fn a_write_does_not_hold_the_workers_other_tasks() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("state");
		let (disk_done, disk) = std::sync::mpsc::channel();
		let write = tokio::spawn(async move {
			// Stands for a disk that answers only after the other task ran.
			before_next("rename", move || {
				disk.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
			});
			replace(&path, b"state").unwrap();
			std::fs::read(&path).unwrap()
		});
		let other = tokio::spawn(async move { disk_done.send(()) });
		assert_eq!(write.await.unwrap(), b"state");
		other.await.unwrap().unwrap();
	}

	#[test]
	fn staged_file_is_private_and_old_file_survives_failed_replacement() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("state");
		replace(&path, b"old complete state").unwrap();
		for (operation, errno) in [
			("write", libc::ENOSPC),
			("file_sync", libc::EIO),
			("rename", libc::EACCES),
		] {
			fail_next(operation, errno);
			assert!(replace(&path, b"new complete state").is_err());
			assert_eq!(std::fs::read(&path).unwrap(), b"old complete state");
			assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
		}
		let staged = stage(&path, b"new complete state").unwrap();
		assert_eq!(staged.as_file().metadata().unwrap().permissions().mode() & 0o777, 0o600);
		// An interrupted update before publication leaves the old file intact.
		drop(staged);
		assert_eq!(std::fs::read(&path).unwrap(), b"old complete state");
		fail_next("dir_sync", libc::EIO);
		assert!(replace(&path, b"new complete state").is_err());
		assert_eq!(std::fs::read(&path).unwrap(), b"new complete state");
	}
}
