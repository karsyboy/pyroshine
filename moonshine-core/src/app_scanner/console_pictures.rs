//! The pictures that a console's programs can name for a device to show.
//!
//! A program in a console can put anything into the console's folders: a link to a picture of the
//! host or of another console, or a launcher's file that names one. So a picture is taken from a
//! console only if it is in the console's own folders or an icon of a program on this PC. That holds
//! for the file that is opened, not for the path: a link can be changed between a scan and the
//! picture's use.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};

use super::service::ConsoleFiles;
use super::{Discovered, ScannerKind, SourceScan};

/// The system's folders with programs, whose icons no console can change.
const SYSTEM: [&str; 3] = ["/usr", "/opt", "/nix"];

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

/// The entries of what was found, with the name of their unit.
pub(super) fn entries(scan: &mut SourceScan) -> impl Iterator<Item = (&str, &mut Vec<Discovered>)> {
	let units = scan.units.iter_mut();
	units.filter_map(|unit| Some((unit.key.as_str(), unit.result.as_mut().ok()?)))
}

/// Whose pictures a scan found.
pub(super) struct Owner<'a> {
	/// The launcher that was scanned in the console.
	pub kind: ScannerKind,
	pub home: &'a Path,
	pub layers: Option<&'a Path>,
}

/// Take the pictures out of `units` that are neither in the console's folders nor a program's icon
/// on this PC.
pub(super) fn keep_own<'a>(units: impl Iterator<Item = (&'a str, &'a mut Vec<Discovered>)>, owner: &Owner<'_>) {
	keep_own_and(units, owner, || {
		let system = SYSTEM.map(PathBuf::from).into_iter();
		system.chain(super::icons::icon_search_roots()).collect()
	});
}

/// [`keep_own`] with the folders of the programs' icons.
fn keep_own_and<'a>(
	units: impl Iterator<Item = (&'a str, &'a mut Vec<Discovered>)>,
	owner: &Owner<'_>,
	icons: impl Fn() -> Vec<PathBuf>,
) {
	let Owner { kind, home, layers } = *owner;
	let own = |path: &Path| path.starts_with(home) || layers.is_some_and(|layers| path.starts_with(layers));
	let mut shared: Option<Vec<PathBuf>> = None;
	// What no console sees: the host's home folder, and the ones of the other consoles.
	let private: Vec<_> = [dirs::home_dir(), home.parent().map(Path::to_path_buf)]
		.into_iter()
		.flatten()
		.filter_map(|folder| folder.canonicalize().ok())
		.collect();
	// The place of the icon that `path` leads to. `elsewhere`: it may be anywhere that a console with
	// the whole disk sees.
	let mut icon = |path: &Path, elsewhere: bool| {
		let shared = shared.get_or_insert_with(|| {
			let folders = icons().into_iter();
			folders.filter_map(|folder| folder.canonicalize().ok()).collect()
		});
		let real = path.canonicalize().ok()?;
		let is_in = |folders: &[PathBuf]| folders.iter().any(|folder| real.starts_with(folder));
		(is_in(shared) || elsewhere && !is_in(&private)).then_some(real)
	};
	for (unit, entries) in units {
		// The desktop entries of a folder that is not the console's. A console with the whole disk may
		// be able to write there too.
		let elsewhere = kind == ScannerKind::Desktop && !own(Path::new(unit));
		for entry in entries {
			let Discovered {
				application,
				artwork_fallbacks,
				artwork_origin,
				icons_in_place,
				..
			} = entry;
			let pictures = application.boxart.take().into_iter().chain(artwork_fallbacks.drain(..));
			icons_in_place.clear();
			let mut pictures: Vec<_> = pictures
				.filter_map(|path| {
					if own(&path) {
						return Some(path);
					}
					let icon = icon(&path, elsewhere)?;
					icons_in_place.push(icon.clone());
					Some(icon)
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
