//! The files of a console: its home folder and, beside the state file or in `[consoles]
//! layers_dir`, what it changed in shared games.
//!
//! A folder that goes away is first renamed out of the way, which is instant, so that a launch
//! waits for no deletion and never sees half of it. Names that start with [`REMOVED`] are no
//! console's; what a crash leaves of them goes at the next start.

use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::ConsoleError;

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
			if let Err(error) = remove_tree(&path)
				&& error.kind() != std::io::ErrorKind::NotFound
			{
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

/// Delete `path` and everything in it, following no links.
fn remove_tree(path: &Path) -> std::io::Result<()> {
	if !std::fs::symlink_metadata(path)?.is_dir() {
		return std::fs::remove_file(path);
	}
	match std::fs::remove_dir_all(path) {
		Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
			// Some runtimes and layered folders leave folders that nobody may write to.
			make_folders_writable(path);
			std::fs::remove_dir_all(path)
		},
		result => result,
	}
}

fn make_folders_writable(path: &Path) {
	use std::os::unix::fs::PermissionsExt;
	// Contents come after their folder, so that it can be read by then.
	for entry in walkdir::WalkDir::new(path).into_iter().filter_map(Result::ok) {
		if entry.file_type().is_dir()
			&& let Ok(metadata) = entry.metadata()
		{
			let mut permissions = metadata.permissions();
			permissions.set_mode(permissions.mode() | 0o700);
			let _ = std::fs::set_permissions(entry.path(), permissions);
		}
	}
}

/// Whether `relative` leads from `base` to a folder without passing a link.
fn is_real_folder(base: &Path, relative: &Path) -> bool {
	let mut path = base.to_path_buf();
	relative.components().all(|part| {
		path.push(part);
		matches!(part, Component::Normal(_)) && std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir())
	})
}

/// The installed games in a console's `home`, and the console's changes to shared ones, relative
/// to it: what stays when the home is emptied. `host_home` is the path that the home has in the
/// console, which its Steam knows its libraries by.
pub(super) fn games(home: &Path, host_home: Option<&Path>) -> BTreeSet<PathBuf> {
	let steam = super::libraries::steam_folder(home, host_home);
	let mut libraries = BTreeSet::from([steam.to_path_buf()]);
	if let Some(host_home) = host_home
		&& let Ok(paths) = steamlocate::SteamDir::from_dir(&home.join(steam)).and_then(|steam| steam.library_paths())
	{
		let inside = paths.iter().filter_map(|path| path.strip_prefix(host_home).ok());
		libraries.extend(inside.map(Path::to_path_buf));
	}
	let mut games = BTreeSet::new();
	for library in libraries {
		let steamapps = library.join("steamapps");
		if !is_real_folder(home, &steamapps) {
			continue;
		}
		for entry in std::fs::read_dir(home.join(&steamapps)).into_iter().flatten().flatten() {
			let name = entry.file_name();
			let text = name.to_string_lossy();
			if text == "common" || text.starts_with("appmanifest_") && text.ends_with(".acf") {
				games.insert(steamapps.join(name));
			}
		}
	}
	// The Proton versions that Steam did not install.
	let tools = steam.join(super::libraries::TOOLS);
	if is_real_folder(home, &tools) {
		games.insert(tools);
	}
	games
}

/// Empty `home`, but for `keep`, the paths in it that stay.
pub(super) fn empty_home(home: &Path, keep: &BTreeSet<PathBuf>, removed: &mut Removed) -> Result<(), ConsoleError> {
	refuse_link(home)?;
	if !removed.set_aside(home)? {
		return Ok(());
	}
	let old = removed.paths.last().expect("the home was set aside").clone();
	let failed = |action, path: &Path, source| ConsoleError::Files {
		action,
		path: path.to_path_buf(),
		source,
	};
	std::fs::create_dir(home)
		.and_then(|()| std::fs::set_permissions(home, std::fs::metadata(&old)?.permissions()))
		.map_err(|error| failed("create", home, error))?;
	for path in keep {
		let target = home.join(path);
		std::fs::create_dir_all(target.parent().unwrap_or(home))
			.and_then(|()| std::fs::rename(old.join(path), &target))
			.map_err(|error| failed("keep", &target, error))?;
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
	fn emptying_a_home_keeps_the_games_of_every_library_in_it() {
		let folder = tempfile::tempdir().unwrap();
		let home = folder.path().join("alex");
		let steam = home.join(STEAM);
		let kept = [
			steam.join("steamapps/common/Meadow Racer/game"),
			steam.join("steamapps/appmanifest_10.acf"),
			steam.join("compatibilitytools.d/proton/version"),
			home.join("More/steamapps/common/Star Kitchen/game"),
		];
		let gone = [
			steam.join("steamapps/compatdata/10/save"),
			steam.join("userdata/1/config"),
			home.join(".config/settings"),
			home.join("Elsewhere/steamapps/common/Unlisted/game"),
		];
		kept.iter().chain(&gone).for_each(|path| write(path));
		std::fs::write(
			steam.join("steamapps/libraryfolders.vdf"),
			r#""libraryfolders" {
				"0" { "path" "/home/admin/.local/share/Steam" "apps" { } }
				"1" { "path" "/home/admin/More" "apps" { } }
				"2" { "path" "/mnt/games" "apps" { } }
			}"#,
		)
		.unwrap();
		std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();

		let games = games(&home, Some(Path::new("/home/admin")));
		assert_eq!(games.len(), 4, "{games:?}");
		let mut removed = Removed::default();
		empty_home(&home, &games, &mut removed).unwrap();
		assert!(kept.iter().all(|path| path.exists()));
		assert!(gone.iter().all(|path| !path.exists()));
		assert_eq!(std::fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);

		// The rest is beside it until it is deleted, also by a later run.
		assert_eq!(Removed::left_in(folder.path()).paths, removed.paths);
		Removed::left_in(folder.path()).delete();
		let left: Vec<_> = std::fs::read_dir(folder.path()).unwrap().flatten().collect();
		assert_eq!(left.len(), 1, "{left:?}");
	}

	#[test]
	fn what_a_link_leads_to_stays() {
		let folder = tempfile::tempdir().unwrap();
		let outside = folder.path().join("outside");
		write(&outside.join("steamapps/common/game"));
		let home = folder.path().join("alex");
		std::fs::create_dir_all(home.join(".local/share")).unwrap();
		std::os::unix::fs::symlink(&outside, home.join(STEAM)).unwrap();

		let games = games(&home, None);
		assert!(games.is_empty(), "{games:?}");
		let mut removed = Removed::default();
		empty_home(&home, &games, &mut removed).unwrap();
		removed.delete();
		assert!(!home.join(STEAM).exists());
		assert!(outside.join("steamapps/common/game").exists());

		// A home that is a link itself is left to its owner.
		let link = folder.path().join("sam");
		std::os::unix::fs::symlink(&outside, &link).unwrap();
		let refused = empty_home(&link, &BTreeSet::new(), &mut Removed::default());
		assert!(matches!(refused, Err(ConsoleError::Linked(_))));
		assert!(outside.join("steamapps/common/game").exists());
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
