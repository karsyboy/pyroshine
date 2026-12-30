//! The pictures that a console's programs can name for a device to show.
//!
//! A program in a console can put anything into the console's folders: a link to a picture of the
//! host or of another console, or a launcher's file that names one. So a picture is taken from a
//! console only if it is in the console's own folders, an icon of a program on this PC, or in a
//! folder that the console sees anyway. That holds for the file that is opened, not for the path: a
//! link can be changed between a scan and the picture's use.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};

use super::service::ConsoleFiles;
use super::{Discovered, SourceScan};

/// The system's folders with programs, whose icons no console can change. The icons that Flatpak
/// exports are links into its programs' folders.
const SYSTEM: [&str; 4] = ["/usr", "/opt", "/nix", "/var/lib/flatpak"];

/// Open the regular file that `path` leads to, and tell where that is.
fn open_real(path: &Path) -> io::Result<(File, PathBuf)> {
	let file = crate::untrusted::open_regular(path)?;
	let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
	Ok((file, real))
}

/// Open `path`, a path without links, if there is still none in it.
pub(super) fn open_in_place(path: &Path) -> io::Result<File> {
	let (file, real) = open_real(path)?;
	if real == path {
		return Ok(file);
	}
	Err(io::Error::new(
		io::ErrorKind::PermissionDenied,
		"there is a link in its place now",
	))
}

/// Open `path` if the file is in one of `folders`, whatever links lead there.
pub(super) fn open_in(path: &Path, folders: &[PathBuf]) -> io::Result<File> {
	let (file, real) = open_real(path)?;
	let own = |folder: &PathBuf| folder.canonicalize().is_ok_and(|folder| real.starts_with(folder));
	if folders.iter().any(own) {
		return Ok(file);
	}
	Err(io::Error::new(
		io::ErrorKind::PermissionDenied,
		"it is a link to a file that is not the console's",
	))
}

/// Where the consoles' folders are, to know whose a picture is.
#[derive(Clone, Debug, Default)]
pub(super) struct ConsolePlaces {
	/// The parents of the home folders and of the consoles' other files, by id.
	parents: Option<(PathBuf, PathBuf)>,
}

impl ConsolePlaces {
	pub(super) fn new(files: Option<&ConsoleFiles>) -> Self {
		let parents = files.and_then(|files| {
			let console = crate::consoles::on_disk(&files.state, &files.config, "any");
			let others = console.layers.parent()?.parent()?;
			Some((console.home.parent()?.to_path_buf(), others.to_path_buf()))
		});
		Self { parents }
	}

	/// The folders of the console whose folder `path` is in. `None` when it is in no console's.
	pub(super) fn folders_of(&self, path: &Path) -> Option<Vec<PathBuf>> {
		let (homes, others) = self.parents.as_ref()?;
		let inside = path.strip_prefix(homes).or_else(|_| path.strip_prefix(others)).ok()?;
		Some(match inside.components().next() {
			Some(Component::Normal(id)) => vec![homes.join(id), others.join(id)],
			_ => Vec::new(),
		})
	}
}

/// The entries of what was found, by unit.
pub(super) fn entries(scan: &mut SourceScan) -> impl Iterator<Item = &mut Vec<Discovered>> {
	scan.units.iter_mut().filter_map(|unit| unit.result.as_mut().ok())
}

/// Whose pictures a scan found, and what that console sees of this PC.
pub(super) struct Owner {
	/// The home folder of the account that runs Pyroshine. No console sees it, but at its path the
	/// console's own.
	pub host_home: Option<PathBuf>,
	pub home: PathBuf,
	pub layers: Option<PathBuf>,
	/// What it sees outside its home folder besides the system. `None`: everything.
	pub visible: Option<Vec<PathBuf>>,
	/// Where the configuration says that the launcher keeps its files. That may be on another disk.
	pub data: Vec<PathBuf>,
}

/// Go through the pictures in `units`. One in the console's folders stays as it is. Another one that
/// the console sees too, such as an icon of a program or a cover on another disk, is kept by its path
/// without links. The rest is taken out.
pub(super) fn keep_own<'a>(units: impl Iterator<Item = &'a mut Vec<Discovered>>, owner: &Owner) {
	let system = SYSTEM.map(PathBuf::from).into_iter();
	let lutris = [dirs::data_dir(), dirs::cache_dir()].into_iter().flatten();
	// Where Pyroshine itself looks for the cover of a game that the console has too.
	let lutris = lutris.flat_map(|folder| ["lutris/coverart", "lutris/banners"].map(|art| folder.join(art)));
	let icons = system.chain(super::icons::icon_search_roots()).chain(lutris).collect();
	keep_own_and(units, owner, icons);
}

/// [`keep_own`] with the folders of the pictures that this PC has for everybody.
fn keep_own_and<'a>(units: impl Iterator<Item = &'a mut Vec<Discovered>>, owner: &Owner, shared: Vec<PathBuf>) {
	let real = |folders: Vec<PathBuf>| -> Vec<PathBuf> {
		let folders = folders.into_iter();
		folders.filter_map(|folder| folder.canonicalize().ok()).collect()
	};
	let shared = real(shared);
	let own = real(
		[Some(&owner.home), owner.layers.as_ref()]
			.into_iter()
			.flatten()
			.cloned()
			.collect(),
	);
	let homes = owner.home.parent().map(Path::to_path_buf);
	let private = real(owner.host_home.clone().into_iter().chain(homes).collect());
	let consoles = owner
		.layers
		.as_ref()
		.and_then(|layers| layers.parent()?.parent()?.canonicalize().ok());
	let seen = owner.visible.as_ref().map(|visible| {
		// In its home, the console decides where a folder leads.
		let data = owner.data.iter().filter(|folder| !folder.starts_with(&owner.home));
		real(visible.iter().chain(data).cloned().collect())
	});

	let is_in = |path: &Path, folders: &[PathBuf]| folders.iter().any(|folder| path.starts_with(folder));
	let of_another = |path: &Path| {
		let inside = consoles.as_ref().and_then(|consoles| path.strip_prefix(consoles).ok());
		inside.is_some_and(|inside| inside.iter().nth(1).is_some_and(|name| name == "layers"))
	};
	let place = |path: PathBuf| {
		let real = path.canonicalize().ok()?;
		if is_in(&real, &own)
			&& (path.starts_with(&owner.home) || owner.layers.as_ref().is_some_and(|own| path.starts_with(own)))
		{
			return Some((path, false));
		}
		let sees =
			|| seen.as_ref().is_none_or(|seen| is_in(&real, seen)) && !is_in(&real, &private) && !of_another(&real);
		(is_in(&real, &own) || is_in(&real, &shared) || sees()).then_some((real, true))
	};
	for entries in units {
		for entry in entries {
			let Discovered {
				application,
				artwork_fallbacks,
				artwork_origin,
				icons_in_place,
				..
			} = entry;
			icons_in_place.clear();
			let pictures = application.boxart.take().into_iter().chain(artwork_fallbacks.drain(..));
			let mut pictures: Vec<_> = pictures
				.filter_map(&place)
				.map(|(path, in_place)| {
					if in_place {
						icons_in_place.push(path.clone());
					}
					path
				})
				.collect();
			if pictures.is_empty() {
				*artwork_origin = None;
			} else {
				application.boxart = Some(pictures.remove(0));
				*artwork_fallbacks = pictures;
			}
		}
	}
}

#[cfg(test)]
#[path = "console_pictures_tests.rs"]
mod tests;
