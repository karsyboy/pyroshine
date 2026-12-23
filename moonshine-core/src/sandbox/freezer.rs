//! Pauses everything in a sandbox through its cgroup.
//!
//! The kernel freezes the whole tree at once, with the processes that start
//! meanwhile. Pyroshine's own helpers (devices, uinput, compositor, audio) are
//! outside the cgroup and keep running. A frozen process ignores SIGTERM, so
//! the stop path thaws first ([`Freezer::retire`]); SIGKILL works regardless.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a freeze may take. A process in an uninterruptible wait, such as
/// for a disk, delays it.
const FREEZE_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub(crate) enum FreezeError {
	/// The sandbox has no cgroup of its own, or is stopping.
	#[error("the application has no cgroup that can be paused")]
	Unavailable,
	#[error("the application did not pause within {} s", FREEZE_WAIT.as_secs())]
	TimedOut,
	#[error(transparent)]
	Io(#[from] std::io::Error),
}

/// Every method blocks.
#[derive(Default)]
pub(super) struct Freezer {
	/// The cgroup's directory, from the sandbox's start until it stops.
	cgroup: Mutex<Option<PathBuf>>,
}

impl Freezer {
	fn cgroup(&self) -> MutexGuard<'_, Option<PathBuf>> {
		self.cgroup.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub(super) fn attach(&self, cgroup: PathBuf) {
		*self.cgroup() = Some(cgroup);
	}

	/// Whether there are processes to pause.
	pub(super) fn available(&self) -> bool {
		self.cgroup()
			.as_deref()
			.is_some_and(|cgroup| processes(cgroup).is_ok_and(|count| count > 0))
	}

	/// Pause every process and return how many there are. A failed pause leaves
	/// them running.
	pub(super) fn freeze(&self) -> Result<usize, FreezeError> {
		let cgroup = self.cgroup();
		let cgroup = cgroup.as_deref().ok_or(FreezeError::Unavailable)?;
		if processes(cgroup)? == 0 {
			return Err(FreezeError::Unavailable);
		}
		let frozen = set_frozen(cgroup, true).and_then(|()| {
			let deadline = Instant::now() + FREEZE_WAIT;
			while !is_frozen(cgroup)? {
				if Instant::now() >= deadline {
					return Err(FreezeError::TimedOut);
				}
				std::thread::sleep(Duration::from_millis(5));
			}
			Ok(processes(cgroup)?)
		});
		if frozen.is_err() {
			let _ = set_frozen(cgroup, false);
		}
		frozen
	}

	pub(super) fn thaw(&self) -> Result<(), FreezeError> {
		set_frozen(self.cgroup().as_deref().ok_or(FreezeError::Unavailable)?, false)
	}

	/// The sandbox stops: let it run to its end, and pause it no more.
	pub(super) fn retire(&self) {
		if let Some(cgroup) = self.cgroup().take()
			&& let Err(error) = set_frozen(&cgroup, false)
		{
			tracing::warn!(%error, "Cannot let the application run to stop it");
		}
	}
}

fn set_frozen(cgroup: &Path, frozen: bool) -> Result<(), FreezeError> {
	Ok(std::fs::write(
		cgroup.join("cgroup.freeze"),
		if frozen { "1" } else { "0" },
	)?)
}

/// Whether the kernel finished freezing.
fn is_frozen(cgroup: &Path) -> Result<bool, FreezeError> {
	let events = std::fs::read_to_string(cgroup.join("cgroup.events"))?;
	Ok(events.lines().any(|line| line == "frozen 1"))
}

/// Processes in the cgroup and those below it.
fn processes(cgroup: &Path) -> std::io::Result<usize> {
	let mut count = std::fs::read_to_string(cgroup.join("cgroup.procs"))?.lines().count();
	for entry in std::fs::read_dir(cgroup)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			match processes(&entry.path()) {
				Ok(below) => count += below,
				// It went away meanwhile.
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
				Err(error) => return Err(error),
			}
		}
	}
	Ok(count)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn cgroup(events: &str, procs: &str) -> tempfile::TempDir {
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir(dir.path().join("app.slice")).unwrap();
		std::fs::write(dir.path().join("cgroup.events"), events).unwrap();
		std::fs::write(dir.path().join("cgroup.procs"), procs).unwrap();
		std::fs::write(dir.path().join("app.slice/cgroup.procs"), "12\n").unwrap();
		dir
	}

	fn written(dir: &tempfile::TempDir) -> String {
		std::fs::read_to_string(dir.path().join("cgroup.freeze")).unwrap_or_default()
	}

	#[test]
	fn a_pause_covers_the_whole_tree_and_ends_before_a_stop() {
		let dir = cgroup("populated 1\nfrozen 1\n", "10\n11\n");
		let freezer = Freezer::default();
		assert!(!freezer.available());
		assert!(matches!(freezer.freeze(), Err(FreezeError::Unavailable)));
		freezer.attach(dir.path().into());
		assert!(freezer.available());
		assert_eq!(freezer.freeze().unwrap(), 3);
		assert_eq!(written(&dir), "1");
		freezer.thaw().unwrap();
		assert_eq!(written(&dir), "0");

		freezer.freeze().unwrap();
		freezer.retire();
		assert_eq!(written(&dir), "0", "a frozen application would ignore SIGTERM");
		assert!(matches!(freezer.freeze(), Err(FreezeError::Unavailable)));
	}

	#[test]
	fn a_pause_that_does_not_finish_is_undone() {
		let dir = cgroup("populated 1\nfrozen 0\n", "10\n");
		let freezer = Freezer::default();
		freezer.attach(dir.path().into());
		assert!(matches!(freezer.freeze(), Err(FreezeError::TimedOut)));
		assert_eq!(written(&dir), "0");
	}

	#[test]
	fn an_empty_cgroup_cannot_be_paused() {
		// bwrap could not move into it, so the application runs elsewhere.
		let dir = cgroup("populated 0\nfrozen 0\n", "");
		std::fs::write(dir.path().join("app.slice/cgroup.procs"), "").unwrap();
		let freezer = Freezer::default();
		freezer.attach(dir.path().into());
		assert!(!freezer.available());
		assert!(matches!(freezer.freeze(), Err(FreezeError::Unavailable)));
		assert_eq!(written(&dir), "");
	}
}
