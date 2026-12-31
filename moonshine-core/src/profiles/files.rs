//! The files of a profile: its home folder and, beside the state file or in `[profiles]
//! layers_dir`, what it changed in shared games.
//!
//! A folder that goes away is first renamed out of the way, which is instant, so that a launch
//! waits for no deletion and never sees half of it. Names that start with [`REMOVED`] are no
//! profile's; what a crash leaves of them goes at the next start.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use super::ProfileError;
use crate::untrusted::Folder;

const REMOVED: &str = ".pyroshine-removed-";
/// A folder from which something is still to be kept. One that a crash or an error leaves goes when
/// nothing to keep is in it, or when the profile is reset with its games or deleted.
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
	/// Folders in what stays that go, too: where they are, as an opened folder and the name in it, and
	/// their path for people.
	inside: Vec<(Folder, OsString, PathBuf)>,
	/// What stays although it should not, and what helps, each in sentences for the operator.
	left: Vec<String>,
}

impl Removed {
	/// Rename `path`, if it is there, to a name in its own folder that is no profile's.
	pub(super) fn set_aside(&mut self, path: &Path) -> Result<bool, ProfileError> {
		self.set_aside_as(REMOVED, path)
	}

	/// The same, with a name that starts with `prefix`.
	pub(super) fn set_aside_as(&mut self, prefix: &str, path: &Path) -> Result<bool, ProfileError> {
		let target = rename_to(path, prefix).map_err(|source| ProfileError::Files {
			action: "move",
			path: path.to_path_buf(),
			source,
		})?;
		let found = target.is_some();
		self.paths.extend(target);
		Ok(found)
	}

	/// Make sure that the new names are on the disk, also after a power cut. Before the state says that
	/// the files are gone: otherwise they could be back in their place, and nothing would take them away.
	pub(super) fn sync(&self) -> Result<(), ProfileError> {
		let folders: BTreeMap<_, _> = self.paths.iter().map(|path| (path.parent(), path)).collect();
		for path in folders.into_values() {
			crate::durable::sync_parent(path).map_err(|source| ProfileError::Files {
				action: "save the new name of",
				path: path.clone(),
				source,
			})?;
		}
		Ok(())
	}

	pub(super) fn also_if_empty(&mut self, holder: PathBuf) {
		self.holders.push(holder);
	}

	pub(super) fn is_empty(&self) -> bool {
		self.paths.is_empty() && self.inside.is_empty() && self.left.is_empty()
	}

	/// Delete what is in folders that stay, and return what stays although it should not, for the
	/// operator. Blocking, and slow for many files.
	pub(crate) fn delete_inside(&mut self) -> Vec<String> {
		for (folder, name, path) in std::mem::take(&mut self.inside) {
			if let Err(error) = folder.remove_all(&name) {
				tracing::warn!(path = %path.display(), %error, "Cannot delete files that a reset should have deleted");
				self.left.push(format!(
					"Cannot delete {}: {error}. It has files that the reset should have deleted. An administrator of this \
					 PC can delete it.",
					path.display()
				));
			}
		}
		std::mem::take(&mut self.left)
	}

	/// Delete them by a thread that nobody waits for: what a restart interrupts goes at the next
	/// start.
	pub(crate) fn delete_in_background(self) {
		// Not a Tokio worker: the server's exit would wait for it.
		std::thread::spawn(move || self.delete());
	}

	/// Delete them. Blocking, and slow for a home with many files.
	pub(crate) fn delete(mut self) {
		self.delete_inside();
		for path in self.paths {
			let name = path.file_name().unwrap_or_default();
			let removed = Folder::open(crate::durable::directory(&path)).and_then(|folder| folder.remove_all(name));
			if let Err(error) = removed {
				tracing::warn!(path = %path.display(), %error, "Cannot delete a profile's old files; trying again at the next start");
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
			..Self::default()
		}
	}

	/// Take over what earlier attempts left of `path`: what they could not delete, and of the folders
	/// that they could not empty the ones in which `is_needless` finds nothing to keep.
	/// `known`: a profile has these files, so that somebody can reset or delete it.
	pub(super) fn take_leftovers(&mut self, path: &Path, known: bool, is_needless: &dyn Fn(&Path) -> bool) {
		for (old, kind) in leftovers_of(path) {
			if self.paths.contains(&old) {
				continue;
			}
			if kind == REMOVED {
				self.paths.push(old);
			} else if !is_needless(&old) {
				let advice = match known {
					true => "A reset together with the games, or deleting the profile, removes that folder.".into(),
					false => format!(
						"No profile has them now: rename the folder to {} to get the profile's files back, or delete it.",
						path.display()
					),
				};
				self.left.push(format!(
					"Games that an earlier reset should have kept are still in {}, with the profile's former files. {advice}",
					old.display()
				));
			} else if let Err(error) = self.set_aside(&old) {
				tracing::warn!("{error}");
			}
		}
	}
}

/// The names in `folder` of which earlier attempts left something there.
pub(super) fn names_left_in(folder: &Path) -> BTreeSet<String> {
	let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
	entries
		.filter_map(|entry| Some(left_name(entry.file_name().to_str()?)?.0.to_string()))
		.collect()
}

/// What earlier attempts left of `path` beside it, each with the start of its name.
fn leftovers_of(path: &Path) -> Vec<(PathBuf, &'static str)> {
	let entries = std::fs::read_dir(crate::durable::directory(path)).into_iter();
	entries
		.flatten()
		.flatten()
		.filter_map(|entry| {
			let name = entry.file_name();
			let (of, kind) = left_name(name.to_str()?)?;
			(Some(of) == path.file_name()?.to_str()).then(|| (entry.path(), kind))
		})
		.collect()
}

/// The former name of what [`rename_to`] called `name`, and the start of the new one. That is an id of
/// a profile, or one of the names in its other files. Whatever has a name of this form is deleted, so
/// no other code may use it: a folder in the making for something else needs another start.
fn left_name(name: &str) -> Option<(&str, &'static str)> {
	[REMOVED, EMPTIED].into_iter().find_map(|kind| {
		let (of, id) = name.strip_prefix(kind)?.rsplit_once('-')?;
		// One that was first emptied and then removed has two.
		let is_id = |id: &str| id.len() == 32 && id.bytes().all(|digit| digit.is_ascii_hexdigit());
		let of = match of.rsplit_once('-') {
			Some((first, id)) if kind == REMOVED && is_id(id) => first,
			_ => of,
		};
		(is_id(id) && super::validate_id(of).is_ok()).then_some((of, kind))
	})
}

/// Whether [`empty`] gave this name to something that it could not take out of a folder.
pub(super) fn is_set_aside(name: &OsStr) -> bool {
	let id = name.to_str().and_then(|name| name.strip_prefix(REMOVED));
	id.is_some_and(|id| id.len() == 32 && id.bytes().all(|digit| digit.is_ascii_hexdigit()))
}

/// Empty the folder at `path`, a home or the layers of a profile, but for what stays by `fates`, by
/// the paths in it.
///
/// Until all of these are in the new folder, the old one has a name that nothing deletes while it has
/// one of them. If one cannot be moved, the old folder keeps that name, and the error says where it is.
pub(super) fn empty(path: &Path, fates: &Fates, removed: &mut Removed) -> Result<(), ProfileError> {
	refuse_link(path)?;
	let failed = |action, path: &Path, source| ProfileError::Files {
		action,
		path: path.to_path_buf(),
		source,
	};
	if fates.is_empty() {
		return match removed.set_aside(path)? {
			true => make(path).map_err(|error| failed("make", path, error)),
			false => Ok(()),
		};
	}
	let Some(old) = rename_to(path, EMPTIED).map_err(|error| failed("move", path, error))? else {
		return Ok(());
	};
	let not_kept = |path: PathBuf, source| ProfileError::NotKept {
		path,
		old: old.clone(),
		source,
	};
	make(path).map_err(|error| not_kept(path.to_path_buf(), error))?;
	let mut result = Ok(());
	// What should go and could only get another name where it was: its opened parent and that name.
	let mut aside: Vec<(&Path, Folder, OsString)> = Vec::new();
	// What is in a folder comes after it.
	for (moved, fate) in fates {
		let taken_from = aside
			.iter()
			.rposition(|(place, ..)| *fate == Fate::Stays && moved.starts_with(place));
		let (from, source, to) = match (fate, taken_from) {
			(Fate::Goes, _) => (path, moved.clone(), old.as_path()),
			(Fate::Stays, None) => (old.as_path(), moved.clone(), path),
			(Fate::Stays, Some(index)) => {
				let (place, _, new) = &aside[index];
				let inside = moved.strip_prefix(place).unwrap_or(Path::new(""));
				(path, place.with_file_name(new).join(inside), path)
			},
		};
		let mut renamed = None;
		let mut to_its_place = || {
			#[cfg(test)]
			tests::fail_if_told()?;
			// Neither way through a link.
			let Some((from, name)) = Folder::open(from)?.parent_of(&source)? else {
				return Ok(());
			};
			let to = Folder::open(to)?.make(moved.parent().unwrap_or(Path::new("")))?;
			from.move_to(name, &to).or_else(|error| match fate {
				Fate::Stays => Err(error),
				// Out of a btrfs subvolume nothing moves, and one that nobody may read or change does
				// not either. Under another name it is no game's folder any more.
				Fate::Goes => {
					let new = format!("{REMOVED}{}", uuid::Uuid::new_v4().simple());
					from.rename(name, new.as_ref())?;
					renamed = Some((moved.as_path(), from, new.into()));
					Ok(())
				},
			})
		};
		let done = to_its_place();
		aside.extend(renamed);
		if let Err(error) = done {
			let error = match fate {
				Fate::Stays if let Some(index) = taken_from => {
					// It is still in there, so the folder gets a name that no reset deletes.
					let (place, parent, name) = &mut aside[index];
					let new = OsString::from(format!("{EMPTIED}{}", uuid::Uuid::new_v4().simple()));
					if parent.rename(name, &new).is_ok() {
						*name = new;
					}
					ProfileError::NotKept {
						path: path.join(moved),
						old: path.join(place.with_file_name(name)),
						source: error,
					}
				},
				Fate::Stays => not_kept(path.join(moved), error),
				Fate::Goes => failed("delete", &path.join(moved), error),
			};
			tracing::error!("{error}");
			result = result.and(Err(error));
		}
	}
	result?;
	removed.set_aside(&old)?;
	// What stays is out of them now. The inner ones first.
	let inside = aside.into_iter().rev().map(|(place, parent, name)| {
		let path = path.join(place.with_file_name(&name));
		(parent, name, path)
	});
	removed.inside.extend(inside);
	Ok(())
}

/// A new folder with the rights of its own: a program may have taken away those to the old one.
fn make(path: &Path) -> std::io::Result<()> {
	std::fs::DirBuilder::new().mode(0o700).create(path)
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
pub(super) fn refuse_link(home: &Path) -> Result<(), ProfileError> {
	if home.is_symlink() {
		return Err(ProfileError::Linked(home.to_path_buf()));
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
		/// The move that fails, counted down.
		static FAIL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
	}

	pub(super) fn fail_if_told() -> std::io::Result<()> {
		let left = FAIL.get();
		FAIL.set(left.saturating_sub(1));
		match left {
			1 => Err(std::io::ErrorKind::StorageFull.into()),
			_ => Ok(()),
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
		let mut left = Removed::default();
		left.take_leftovers(&home, true, &|_| true);
		assert_eq!(left.paths, removed.paths);
		left.delete();
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
		assert!(outside.join("file").exists());

		// A home that is a link itself is left to its owner.
		let link = folder.path().join("sam");
		std::os::unix::fs::symlink(&outside, &link).unwrap();
		let refused = empty(&link, &Fates::new(), &mut Removed::default());
		assert!(matches!(refused, Err(ProfileError::Linked(_))));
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

	#[test]
	fn a_home_that_its_profile_locked_can_be_used_again() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().join("alex");
		write(&home.join("save"));
		std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o000)).unwrap();
		let mut removed = Removed::default();
		empty(&home, &Fates::new(), &mut removed).unwrap();
		removed.delete();
		write(&home.join("save"));
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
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
		FAIL.set(1);
		let error = empty(&home, &keep, &mut removed).unwrap_err();
		assert!(matches!(&error, ProfileError::NotKept { .. }), "{error}");
		assert!(
			home.join("b/game").exists() && home.join("c/game").exists(),
			"the others go on"
		);
		removed.delete();
		let mut left = Removed::default();
		left.take_leftovers(&home, true, &|_| false);
		left.delete();
		let old = std::fs::read_dir(folder.path())
			.unwrap()
			.flatten()
			.map(|entry| entry.path());
		let old: Vec<_> = old.filter(|path| *path != home).collect();
		assert!(old[0].join("a/game").exists(), "{old:?}");
		assert!(error.to_string().contains(old[0].to_str().unwrap()), "{error}");
		assert_eq!(names_left_in(folder.path()), BTreeSet::from(["alex".into()]));
		let mut left = Removed::default();
		left.take_leftovers(&folder.path().join("al"), true, &|_| true);
		assert!(left.paths.is_empty(), "another profile's");
		left.take_leftovers(&home, true, &|_| true);
		left.delete();
		assert!(!old[0].exists());
	}

	/// A shared game's folder in a subvolume, from which a game of the profile's own cannot be taken.
	#[test]
	#[ignore = "needs MOONSHINE_TEST_BTRFS naming a folder on btrfs, and the btrfs program"]
	fn a_game_that_cannot_be_taken_out_is_not_deleted() {
		let place = std::env::var_os("MOONSHINE_TEST_BTRFS").expect("set MOONSHINE_TEST_BTRFS");
		let folder = tempfile::tempdir_in(place).unwrap();
		let home = folder.path().join("alex");
		std::fs::create_dir(&home).unwrap();
		let common = home.join("common");
		let made = std::process::Command::new("btrfs")
			.args(["subvolume", "create"])
			.arg(&common)
			.output();
		assert!(made.unwrap().status.success());
		write(&common.join("Shared/save"));
		write(&common.join("Shared/Own/game"));
		let fates = [
			("common", Fate::Stays),
			("common/Shared", Fate::Goes),
			("common/Shared/Own", Fate::Stays),
		];
		let fates = fates.map(|(path, fate)| (path.into(), fate)).into();
		FAIL.set(3);
		let error = empty(&home, &fates, &mut Removed::default()).unwrap_err();
		let ProfileError::NotKept { old, .. } = &error else {
			panic!("{error}");
		};
		assert!(old.starts_with(&common) && old.join("Own/game").exists(), "{error}");
		assert!(
			!is_set_aside(old.file_name().unwrap()),
			"the next reset would delete it"
		);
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
