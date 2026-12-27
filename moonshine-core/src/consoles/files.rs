//! The files of a console: its home folder and, beside the state file or in `[consoles]
//! layers_dir`, what it changed in shared games.
//!
//! A folder that goes away is first renamed out of the way, which is instant, so that a launch
//! waits for no deletion and never sees half of it. Names that start with [`REMOVED`] are no
//! console's; what a crash leaves of them goes at the next start.

use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::ConsoleError;
use crate::untrusted::Folder;

const REMOVED: &str = ".pyroshine-removed-";
/// Where Steam usually lives in a home folder, and its first library.
pub(super) const STEAM: &str = ".local/share/Steam";

/// Folders on their way out. [`Self::delete`] takes them off the disk.
#[derive(Debug, Default)]
#[must_use = "the files stay on the disk until the next start"]
pub(crate) struct Removed {
	paths: Vec<PathBuf>,
	/// Folders that held them and go too if nothing else is in them.
	holders: Vec<PathBuf>,
}

impl Removed {
	/// Rename `path`, if it is there, to a name in its own folder that is no console's.
	pub(super) fn set_aside(&mut self, path: &Path) -> Result<bool, ConsoleError> {
		let failed = |source| ConsoleError::Files {
			action: "move",
			path: path.to_path_buf(),
			source,
		};
		match std::fs::symlink_metadata(path) {
			Ok(_) => {},
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
			Err(error) => return Err(failed(error)),
		}
		let name = path.file_name().unwrap_or_default().to_string_lossy();
		let target = path.with_file_name(format!("{REMOVED}{name}-{}", uuid::Uuid::new_v4().simple()));
		std::fs::rename(path, &target).map_err(failed)?;
		self.paths.push(target);
		Ok(true)
	}

	pub(super) fn also_if_empty(&mut self, holder: PathBuf) {
		self.holders.push(holder);
	}

	pub(super) fn is_empty(&self) -> bool {
		self.paths.is_empty()
	}

	/// Delete them. Blocking, and slow for a home with many files.
	pub(crate) fn delete(self) {
		for path in self.paths {
			let name = path.file_name().unwrap_or_default();
			let removed = Folder::open(crate::durable::directory(&path)).and_then(|folder| folder.remove_all(name));
			if let Err(error) = removed {
				tracing::warn!(path = %path.display(), %error, "Cannot delete a console's old files; trying again at the next start");
			}
		}
		for holder in self.holders {
			let _ = std::fs::remove_dir(holder);
		}
	}

	/// What an earlier run could not delete in `folder`.
	pub(super) fn left_in(folder: &Path) -> Self {
		let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
		Self {
			paths: entries
				.filter(|entry| entry.file_name().to_string_lossy().starts_with(REMOVED))
				.map(|entry| entry.path())
				.collect(),
			holders: vec![folder.to_path_buf()],
		}
	}
}

/// Empty the folder at `path`, a home or the layers of a console, but for `keep`, the paths in it
/// that stay.
pub(super) fn empty(path: &Path, keep: &BTreeSet<PathBuf>, removed: &mut Removed) -> Result<(), ConsoleError> {
	refuse_link(path)?;
	if !removed.set_aside(path)? {
		return Ok(());
	}
	let old = removed.paths.last().expect("the folder was set aside").clone();
	let failed = |action, path: &Path, source| ConsoleError::Files {
		action,
		path: path.to_path_buf(),
		source,
	};
	std::fs::create_dir(path)
		.and_then(|()| std::fs::set_permissions(path, std::fs::metadata(&old)?.permissions()))
		.map_err(|error| failed("create", path, error))?;
	for kept in keep {
		let keep = || {
			// Neither way through a link.
			let Some((from, name)) = Folder::open(&old)?.parent_of(kept)? else {
				return Ok(());
			};
			let to = Folder::open(path)?.make(kept.parent().unwrap_or(Path::new("")))?;
			from.move_to(name, &to)
		};
		keep().map_err(|error| failed("keep", &path.join(kept), error))?;
	}
	Ok(())
}

/// A home that is a link leads to files that Pyroshine did not make.
pub(super) fn refuse_link(home: &Path) -> Result<(), ConsoleError> {
	if home.is_symlink() {
		return Err(ConsoleError::Linked(home.to_path_buf()));
	}
	Ok(())
}

/// The space that the files at `paths` use, in bytes, without what is in `except`. `None` once
/// `cancelled`. Blocking, and slow for many files.
pub(super) fn disk_usage(paths: &[PathBuf], except: &HashSet<PathBuf>, cancelled: &dyn Fn() -> bool) -> Option<u64> {
	let mut bytes = 0;
	for path in paths {
		let entries = walkdir::WalkDir::new(path)
			.follow_root_links(false)
			.into_iter()
			.filter_entry(|entry| !except.contains(entry.path()));
		for (index, entry) in entries.filter_map(Result::ok).enumerate() {
			if index % 256 == 0 && cancelled() {
				return None;
			}
			if let Ok(metadata) = entry.metadata()
				&& !metadata.is_dir()
			{
				// Blocks in use, so that sparse files count as on the disk.
				bytes += metadata.blocks() * 512;
			}
		}
	}
	Some(bytes)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::PermissionsExt;

	fn write(path: &Path) {
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, vec![1; 5000]).unwrap();
	}

	#[test]
	fn emptying_a_folder_keeps_what_it_is_told_and_follows_no_link() {
		let folder = tempfile::tempdir().unwrap();
		let (home, outside) = (folder.path().join("alex"), folder.path().join("outside"));
		for path in ["alex/games/a/file", "alex/games/b/file", "alex/save", "outside/file"] {
			write(&folder.path().join(path));
		}
		std::os::unix::fs::symlink(&outside, home.join("link")).unwrap();
		std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
		let keep = ["games/a", "link/file", "games/none/file"].map(PathBuf::from).into();
		let mut removed = Removed::default();
		empty(&home, &keep, &mut removed).unwrap();
		assert!(home.join("games/a/file").exists());
		assert!(!home.join("games/b").exists() && !home.join("save").exists());
		assert_eq!(std::fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);

		// The rest is beside it until it is deleted, also by a later run.
		assert_eq!(Removed::left_in(folder.path()).paths, removed.paths);
		Removed::left_in(folder.path()).delete();
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
		assert!(outside.join("file").exists());

		// A home that is a link itself is left to its owner.
		let link = folder.path().join("sam");
		std::os::unix::fs::symlink(&outside, &link).unwrap();
		let refused = empty(&link, &BTreeSet::new(), &mut Removed::default());
		assert!(matches!(refused, Err(ConsoleError::Linked(_))));
		assert!(outside.join("file").exists());
	}

	#[test]
	fn folders_without_write_permission_are_deleted() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().join("alex");
		write(&home.join("runtime/locked/file"));
		std::fs::set_permissions(home.join("runtime/locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
		let mut removed = Removed::default();
		assert!(removed.set_aside(&home).unwrap());
		assert!(!removed.set_aside(&home).unwrap(), "nothing is there any more");
		removed.delete();
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
	}

	#[test]
	fn disk_usage_leaves_out_what_it_is_told_and_stops() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().to_path_buf();
		write(&home.join("a/file"));
		write(&home.join("b/file"));
		let all = disk_usage(std::slice::from_ref(&home), &HashSet::new(), &|| false).unwrap();
		let some = disk_usage(std::slice::from_ref(&home), &HashSet::from([home.join("a")]), &|| false).unwrap();
		assert!(some > 0 && some < all, "{some} of {all}");
		assert_eq!(disk_usage(&[home], &HashSet::new(), &|| true), None);
	}
}
