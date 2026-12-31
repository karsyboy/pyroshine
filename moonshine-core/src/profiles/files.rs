//! The files of a profile: its home folder and, beside the state file or in `[profiles]
//! layers_dir`, what it changed in shared games.
//!
//! A folder that goes away is first renamed out of the way, which is instant, so that a launch
//! waits for no deletion and never sees half of it. Names that start with [`REMOVED`] are no
//! profile's; what a crash leaves of them goes at the next start.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// A name in an opened folder. Where `[profiles] layers_dir` is not in the home folder, a program that sees
/// the whole disk can replace the folders in it at any time, so what is renamed or deleted there is
/// never found by its path.
#[derive(Clone, Debug)]
pub(super) struct Spot {
	folder: Arc<Folder>,
	/// For people, and for the name.
	path: PathBuf,
}

impl Spot {
	/// `path` in its folder, which no program can replace. `None` when that folder is not there.
	pub fn at(path: &Path) -> Result<Option<Self>, ProfileError> {
		match Folder::open(crate::durable::directory(path)) {
			Ok(folder) => Ok(Some(Self::new(&Arc::new(folder), path.into()))),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
			Err(source) => Err(ProfileError::Files {
				action: "open the folder of",
				path: path.into(),
				source,
			}),
		}
	}

	/// The last part of `path` in the opened `folder`.
	pub fn new(folder: &Arc<Folder>, path: PathBuf) -> Self {
		Self {
			folder: folder.clone(),
			path,
		}
	}

	fn name(&self) -> &OsStr {
		self.path.file_name().unwrap_or_default()
	}

	/// Another name in the same folder.
	fn beside(&self, name: impl AsRef<OsStr>) -> Self {
		Self::new(&self.folder, self.path.with_file_name(name.as_ref()))
	}

	/// What else is in the folder. What cannot be read is left out.
	fn all_beside(&self) -> impl Iterator<Item = Self> {
		let names = self.folder.names().into_iter().flatten().flatten();
		names.map(|name| self.beside(name))
	}
}

/// Folders on their way out. [`Self::delete`] takes them off the disk.
#[derive(Debug, Default)]
#[must_use = "the files stay on the disk until the next start"]
pub(crate) struct Removed {
	paths: Vec<Spot>,
	/// Folders that held them and go too if nothing else is in them.
	holders: Vec<Spot>,
	/// Folders in what stays that go, too: where they are, as an opened folder and the name in it, and
	/// their path for people.
	inside: Vec<(Folder, OsString, PathBuf)>,
	/// What stays although it should not, and what helps, each in sentences for the operator.
	left: Vec<String>,
}

impl Removed {
	/// Rename what is at `spot`, if it is there, to a name in its own folder that is no profile's.
	pub(super) fn set_aside(&mut self, spot: &Spot) -> Result<bool, ProfileError> {
		self.set_aside_as(REMOVED, spot)
	}

	/// The same, with a name that starts with `prefix`.
	pub(super) fn set_aside_as(&mut self, prefix: &str, spot: &Spot) -> Result<bool, ProfileError> {
		let target = rename_to(spot, prefix).map_err(|source| ProfileError::Files {
			action: "move",
			path: spot.path.clone(),
			source,
		})?;
		let found = target.is_some();
		self.paths.extend(target);
		Ok(found)
	}

	/// Make sure that the new names are on the disk, also after a power cut. Before the state says that
	/// the files are gone: otherwise they could be back in their place, and nothing would take them away.
	pub(super) fn sync(&self) -> Result<(), ProfileError> {
		let mut synced = HashSet::new();
		for spot in &self.paths {
			let mut sync = || {
				if synced.insert(spot.folder.identity()?) {
					crate::durable::sync_folder(&spot.folder)?;
				}
				Ok(())
			};
			sync().map_err(|source| ProfileError::Files {
				action: "save the new name of",
				path: spot.path.clone(),
				source,
			})?;
		}
		Ok(())
	}

	pub(super) fn also_if_empty(&mut self, holder: Spot) {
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
		for spot in self.paths {
			if let Err(error) = spot.folder.remove_all(spot.name()) {
				tracing::warn!(path = %spot.path.display(), %error, "Cannot delete a profile's old files; trying again at the next start");
			}
		}
		for holder in self.holders {
			let _ = holder.folder.remove_empty(holder.name());
		}
	}

	/// Also take off the disk what is at `spot`, which has a name of something to delete.
	pub(super) fn also(&mut self, spot: Spot) {
		self.paths.push(spot);
	}

	/// What is in `folder`, which no program can replace, with a name that starts with `prefix`.
	pub(super) fn called(prefix: &str, folder: &Path) -> Self {
		let any = Spot::at(&folder.join(prefix)).ok().flatten();
		let is_one = |spot: &Spot| spot.name().as_encoded_bytes().starts_with(prefix.as_bytes());
		Self {
			paths: any.iter().flat_map(Spot::all_beside).filter(is_one).collect(),
			..Self::default()
		}
	}

	/// Take over what earlier attempts left of `spot`: what they could not delete, and of the folders
	/// that they could not empty the ones in which `is_needless` finds nothing to keep.
	/// `known`: a profile has these files, so that somebody can reset or delete it.
	pub(super) fn take_leftovers(&mut self, spot: &Spot, known: bool, is_needless: &dyn Fn(&Path) -> bool) {
		for (old, kind) in leftovers_of(spot) {
			if self.paths.iter().any(|known| known.path == old.path) {
				continue;
			}
			if kind == REMOVED {
				self.paths.push(old);
			} else if !is_needless(&old.path) {
				let advice = match known {
					true => "A reset together with the games, or deleting the profile, removes that folder.".into(),
					false => format!(
						"No profile has them now: rename the folder to {} to get the profile's files back, or delete it.",
						spot.path.display()
					),
				};
				self.left.push(format!(
					"Games that an earlier reset should have kept are still in {}, with the profile's former files. {advice}",
					old.path.display()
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

/// What earlier attempts left of `spot` beside it, each with the start of its name.
fn leftovers_of(spot: &Spot) -> Vec<(Spot, &'static str)> {
	spot.all_beside()
		.filter_map(|entry| {
			let (of, kind) = left_name(entry.name().to_str()?)?;
			(Some(of) == spot.name().to_str()).then_some((entry, kind))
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

/// Empty the folder at `spot`, a home or the layers of a profile, but for what stays by `fates`, by
/// the paths in it.
///
/// Until all of these are in the new folder, the old one has a name that nothing deletes while it has
/// one of them. If one cannot be moved, the old folder keeps that name, and the error says where it is.
pub(super) fn empty(spot: &Spot, fates: &Fates, removed: &mut Removed) -> Result<(), ProfileError> {
	let path = spot.path.as_path();
	let failed = |action, path: &Path, source| ProfileError::Files {
		action,
		path: path.to_path_buf(),
		source,
	};
	let found = spot.folder.find(spot.name());
	if found
		.map_err(|error| failed("look at", path, error))?
		.is_some_and(|found| found.is_link())
	{
		return Err(ProfileError::Linked(path.to_path_buf()));
	}
	// A new folder with the rights of its own: a program may have taken away those to the old one.
	let make = || spot.folder.make_new(spot.name());
	if fates.is_empty() {
		return match removed.set_aside(spot)? {
			true => make().map(drop).map_err(|error| failed("make", path, error)),
			false => Ok(()),
		};
	}
	let Some(old_spot) = rename_to(spot, EMPTIED).map_err(|error| failed("move", path, error))? else {
		return Ok(());
	};
	let not_kept = |path: PathBuf, source| ProfileError::NotKept {
		path,
		old: old_spot.path.clone(),
		source,
	};
	let open = || Ok((old_spot.folder.folder(old_spot.name())?, make()?));
	let (old, new) = match open() {
		Ok((Some(old), new)) => (old, new),
		Ok((None, _)) => return Err(not_kept(path.into(), std::io::ErrorKind::NotADirectory.into())),
		Err(error) => return Err(not_kept(path.into(), error)),
	};
	let mut result = Ok(());
	// What should go and could only get another name where it was: its opened parent and that name.
	let mut aside: Vec<(&Path, Folder, OsString)> = Vec::new();
	// What is in a folder comes after it.
	for (moved, fate) in fates {
		let taken_from = aside
			.iter()
			.rposition(|(place, ..)| *fate == Fate::Stays && moved.starts_with(place));
		let (from, source, to) = match (fate, taken_from) {
			(Fate::Goes, _) => (&new, moved.clone(), &old),
			(Fate::Stays, None) => (&old, moved.clone(), &new),
			(Fate::Stays, Some(index)) => {
				let (place, _, name) = &aside[index];
				let inside = moved.strip_prefix(place).unwrap_or(Path::new(""));
				(&new, place.with_file_name(name).join(inside), &new)
			},
		};
		let mut renamed = None;
		let mut to_its_place = || {
			#[cfg(test)]
			tests::fail_if_told()?;
			// Neither way through a link.
			let Some((from, name)) = from.parent_of(&source)? else {
				return Ok(());
			};
			let to = to.make(moved.parent().unwrap_or(Path::new("")))?;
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
	removed.set_aside(&old_spot)?;
	// What stays is out of them now. The inner ones first.
	let inside = aside.into_iter().rev().map(|(place, parent, name)| {
		let path = path.join(place.with_file_name(&name));
		(parent, name, path)
	});
	removed.inside.extend(inside);
	Ok(())
}

/// Rename what is at `spot`, if it is there, to a name in its own folder that starts with `prefix`.
fn rename_to(spot: &Spot, prefix: &str) -> std::io::Result<Option<Spot>> {
	#[cfg(test)]
	tests::meanwhile();
	if spot.folder.find(spot.name())?.is_none() {
		return Ok(None);
	}
	let name = spot.name().to_string_lossy();
	// Not one prefix after the other.
	let name = name.strip_prefix(EMPTIED).unwrap_or(&name);
	let target = spot.beside(format!("{prefix}{name}-{}", uuid::Uuid::new_v4().simple()));
	spot.folder.rename(spot.name(), target.name())?;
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
pub(super) mod tests {
	use super::*;
	use std::os::unix::fs::PermissionsExt;

	thread_local! {
		/// The move that fails, counted down.
		static FAIL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
	}

	thread_local! {
		/// What another program does between two steps of a reset or delete.
		pub(crate) static MEANWHILE: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
	}

	pub(crate) fn meanwhile() {
		MEANWHILE.with_borrow_mut(|other| {
			if let Some(other) = other {
				other();
			}
		});
	}

	pub(super) fn fail_if_told() -> std::io::Result<()> {
		let left = FAIL.get();
		FAIL.set(left.saturating_sub(1));
		match left {
			1 => Err(std::io::ErrorKind::StorageFull.into()),
			_ => Ok(()),
		}
	}

	fn at(path: &Path) -> Spot {
		Spot::at(path).unwrap().unwrap()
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
		empty(&at(&home), &keep, &mut removed).unwrap();
		assert!(home.join("games/a/file").exists());
		assert!(!home.join("games/b").exists() && !home.join("save").exists());
		assert_eq!(std::fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);

		// The rest is beside it until it is deleted, also by a later run.
		let mut left = Removed::default();
		left.take_leftovers(&at(&home), true, &|_| true);
		let paths = |removed: &Removed| removed.paths.iter().map(|spot| spot.path.clone()).collect::<Vec<_>>();
		assert_eq!(paths(&left), paths(&removed));
		left.delete();
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
		assert!(outside.join("file").exists());

		// A home that is a link itself is left to its owner.
		let link = folder.path().join("sam");
		std::os::unix::fs::symlink(&outside, &link).unwrap();
		let refused = empty(&at(&link), &Fates::new(), &mut Removed::default());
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
		empty(&at(&home), &keep, &mut removed).unwrap();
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
		empty(&at(&home), &Fates::new(), &mut removed).unwrap();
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
		let error = empty(&at(&home), &keep, &mut removed).unwrap_err();
		assert!(matches!(&error, ProfileError::NotKept { .. }), "{error}");
		assert!(
			home.join("b/game").exists() && home.join("c/game").exists(),
			"the others go on"
		);
		removed.delete();
		let mut left = Removed::default();
		left.take_leftovers(&at(&home), true, &|_| false);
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
		left.take_leftovers(&at(&folder.path().join("al")), true, &|_| true);
		assert!(left.paths.is_empty(), "another profile's");
		left.take_leftovers(&at(&home), true, &|_| true);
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
		let error = empty(&at(&home), &fates, &mut Removed::default()).unwrap_err();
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
		assert!(removed.set_aside(&at(&home)).unwrap());
		assert!(!removed.set_aside(&at(&home)).unwrap(), "nothing is there any more");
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
