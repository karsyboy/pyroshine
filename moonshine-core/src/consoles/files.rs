//! The files of a console: its home folder and, beside the state file or in `[consoles]
//! layers_dir`, what it changed in shared games.
//!
//! A folder that goes away is first renamed out of the way, which is instant, so that a launch
//! waits for no deletion and never sees half of it. Names that start with [`REMOVED`] are no
//! console's; what a crash leaves of them goes at the next start.

use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::ConsoleError;
use crate::untrusted::Folder;

const REMOVED: &str = ".pyroshine-removed-";
/// A folder from which something is still to be kept. Only the operator deletes one that a crash
/// or an error leaves.
const EMPTIED: &str = ".pyroshine-emptied-";
/// Where Steam usually lives in a home folder, and its first library.
pub(super) const STEAM: &str = ".local/share/Steam";

/// What [`empty`] does with a path. The deepest one says it, and what is in none of them goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fate {
	Stays,
	/// Although it is in something that stays.
	Goes,
}

pub(super) type Fates = BTreeMap<PathBuf, Fate>;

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
		self.set_aside_as(REMOVED, path)
	}

	/// The same, with a name that starts with `prefix`.
	pub(super) fn set_aside_as(&mut self, prefix: &str, path: &Path) -> Result<bool, ConsoleError> {
		let target = rename_to(path, prefix).map_err(|source| ConsoleError::Files {
			action: "move",
			path: path.to_path_buf(),
			source,
		})?;
		let found = target.is_some();
		self.paths.extend(target);
		Ok(found)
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

	/// Also take off the disk what has a name of something to delete, at `path`.
	pub(super) fn also(&mut self, path: PathBuf) {
		self.paths.push(path);
	}

	/// What is in `folder` with a name that starts with `prefix`.
	pub(super) fn called(prefix: &str, folder: &Path) -> Self {
		let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
		let is_one = |entry: &std::fs::DirEntry| entry.file_name().as_encoded_bytes().starts_with(prefix.as_bytes());
		Self {
			paths: entries.filter(is_one).map(|entry| entry.path()).collect(),
			holders: Vec::new(),
		}
	}

	/// What an earlier run could not delete in `folder`.
	pub(super) fn left_in(folder: &Path) -> Self {
		let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
		let mut paths = Vec::new();
		for entry in entries {
			let name = entry.file_name();
			let name = name.to_string_lossy();
			if name.starts_with(REMOVED) {
				paths.push(entry.path());
			} else if name.starts_with(EMPTIED) {
				tracing::warn!(
					path = %entry.path().display(),
					"A reset of a console was interrupted. Games that it should have kept may be in this folder; delete it \
					 when you do not need them"
				);
			}
		}
		Self {
			paths,
			holders: vec![folder.to_path_buf()],
		}
	}
}

/// Empty the folder at `path`, a home or the layers of a console, but for what stays by `fates`, by
/// the paths in it.
///
/// Until all of these are in the new folder, the old one has a name that nothing deletes. If one
/// cannot be moved, the old folder keeps that name, and the error says where it is.
pub(super) fn empty(path: &Path, fates: &Fates, removed: &mut Removed) -> Result<(), ConsoleError> {
	refuse_link(path)?;
	let failed = |action, path: &Path, source| ConsoleError::Files {
		action,
		path: path.to_path_buf(),
		source,
	};
	let Some(old) = rename_to(path, EMPTIED).map_err(|error| failed("move", path, error))? else {
		return Ok(());
	};
	let not_kept = |path: PathBuf, source| ConsoleError::NotKept {
		path,
		old: old.clone(),
		source,
	};
	std::fs::create_dir(path)
		.and_then(|()| std::fs::set_permissions(path, std::fs::metadata(&old)?.permissions()))
		.map_err(|error| not_kept(path.to_path_buf(), error))?;
	let mut result = Ok(());
	// What is in a folder comes after it.
	for (moved, fate) in fates {
		let (from, to) = match fate {
			Fate::Stays => (old.as_path(), path),
			Fate::Goes => (path, old.as_path()),
		};
		let to_its_place = || {
			#[cfg(test)]
			tests::fail_if_told()?;
			// Neither way through a link.
			let Some((from, name)) = Folder::open(from)?.parent_of(moved)? else {
				return Ok(());
			};
			let to = Folder::open(to)?.make(moved.parent().unwrap_or(Path::new("")))?;
			from.move_to(name, &to)
		};
		if let Err(error) = to_its_place() {
			let error = match fate {
				Fate::Stays => not_kept(path.join(moved), error),
				Fate::Goes => failed("delete", &path.join(moved), error),
			};
			tracing::error!("{error}");
			result = result.and(Err(error));
		}
	}
	result?;
	removed.set_aside(&old)?;
	Ok(())
}

/// Rename `path`, if it is there, to a name in its own folder that starts with `prefix`.
fn rename_to(path: &Path, prefix: &str) -> std::io::Result<Option<PathBuf>> {
	if let Err(error) = std::fs::symlink_metadata(path) {
		return match error.kind() {
			std::io::ErrorKind::NotFound => Ok(None),
			_ => Err(error),
		};
	}
	let name = path.file_name().unwrap_or_default().to_string_lossy();
	// Not one prefix after the other.
	let name = name.strip_prefix(EMPTIED).unwrap_or(&name);
	let target = path.with_file_name(format!("{prefix}{name}-{}", uuid::Uuid::new_v4().simple()));
	std::fs::rename(path, &target)?;
	Ok(Some(target))
}

/// A home that is a link leads to files that Pyroshine did not make.
pub(super) fn refuse_link(home: &Path) -> Result<(), ConsoleError> {
	if home.is_symlink() {
		return Err(ConsoleError::Linked(home.to_path_buf()));
	}
	Ok(())
}

/// How many files with several names [`disk_usage`] remembers. The names of others count one by one.
const MOST_LINKED: usize = 1_000_000;

/// The space that the files at `paths` use, in bytes, without what is in `except`. A file with
/// several names counts once. `None` once `cancelled`. Blocking, and slow for many files.
pub(super) fn disk_usage(paths: &[PathBuf], except: &HashSet<PathBuf>, cancelled: &dyn Fn() -> bool) -> Option<u64> {
	let mut linked = HashSet::new();
	let mut is_new = |file: &std::fs::Metadata| {
		file.nlink() == 1 || linked.len() >= MOST_LINKED || linked.insert((file.dev(), file.ino()))
	};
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
				&& is_new(&metadata)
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

	thread_local! {
		static FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
	}

	pub(super) fn fail_if_told() -> std::io::Result<()> {
		match FAIL.take() {
			true => Err(std::io::ErrorKind::StorageFull.into()),
			false => Ok(()),
		}
	}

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
		let keep = ["games/a", "link/file", "games/none/file"]
			.map(|path| (path.into(), Fate::Stays))
			.into();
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
		let refused = empty(&link, &Fates::new(), &mut Removed::default());
		assert!(matches!(refused, Err(ConsoleError::Linked(_))));
		assert!(outside.join("file").exists());
	}

	#[test]
	fn a_folder_that_nobody_may_write_to_is_kept_like_any_other() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().join("alex");
		write(&home.join("tools/store/file"));
		write(&home.join("tools/zebra/file"));
		let mode = |path: PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
		for locked in ["tools/store", "tools"] {
			std::fs::set_permissions(home.join(locked), std::fs::Permissions::from_mode(0o555)).unwrap();
		}
		let keep = ["tools/store", "tools/zebra"]
			.map(|path| (path.into(), Fate::Stays))
			.into();
		let mut removed = Removed::default();
		empty(&home, &keep, &mut removed).unwrap();
		removed.delete();
		assert!(home.join("tools/store/file").exists() && home.join("tools/zebra/file").exists());
		assert_eq!(mode(home.join("tools/store")), 0o555, "as it was");
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
		// The temporary folder's own clean-up cannot delete it.
		std::fs::set_permissions(home.join("tools/store"), std::fs::Permissions::from_mode(0o755)).unwrap();
	}

	/// Whatever goes wrong, what should stay is not deleted, by this run or the next one.
	#[test]
	fn what_could_not_be_kept_is_not_deleted() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().join("alex");
		for path in ["a/game", "b/game", "c/game", "save"] {
			write(&home.join(path));
		}
		let keep = ["a/game", "b/game", "c/game"]
			.map(|path| (path.into(), Fate::Stays))
			.into();
		let mut removed = Removed::default();
		FAIL.set(true);
		let error = empty(&home, &keep, &mut removed).unwrap_err();
		assert!(matches!(&error, ConsoleError::NotKept { .. }), "{error}");
		assert!(
			home.join("b/game").exists() && home.join("c/game").exists(),
			"the others go on"
		);
		removed.delete();
		Removed::left_in(folder.path()).delete();
		let old = std::fs::read_dir(folder.path())
			.unwrap()
			.flatten()
			.map(|entry| entry.path());
		let old: Vec<_> = old.filter(|path| *path != home).collect();
		assert!(old[0].join("a/game").exists(), "{old:?}");
		assert!(error.to_string().contains(old[0].to_str().unwrap()), "{error}");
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
		// Another name takes no space.
		std::fs::hard_link(home.join("a/file"), home.join("b/again")).unwrap();
		let linked = disk_usage(std::slice::from_ref(&home), &HashSet::new(), &|| false).unwrap();
		assert_eq!(linked, all);
		assert_eq!(disk_usage(&[home], &HashSet::new(), &|| true), None);
	}
}
