//! The pictures that a console's programs can name for a device to show.
//!
//! A program in a console can put anything into the console's folders: a link to a picture of the
//! host or of another console, or a launcher's file that names one. So a picture is taken from a
//! console only if it is in the console's own folders. That holds for the file that is opened, not
//! for the path: a link can be changed between a scan and the picture's use.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use super::service::ConsoleFiles;
use super::{Discovered, ScannerKind, SourceScan};

/// The system's folders with programs, whose icons no console can change.
const SYSTEM: [&str; 3] = ["/usr", "/opt", "/nix"];

/// Open `path` if the file is in one of `folders`, whatever links lead there.
pub(super) fn open_in(path: &Path, folders: &[PathBuf]) -> io::Result<File> {
	let file = OpenOptions::new()
		.read(true)
		// A pipe would wait for its other end.
		.custom_flags(libc::O_NONBLOCK)
		.open(path)?;
	let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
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

/// Take the pictures out of `scan` that are neither in the console's folders `home` and `layers`
/// nor a program's icon on this PC. `kind` is the launcher that was scanned in the console.
pub(super) fn keep_own(scan: &mut SourceScan, kind: ScannerKind, home: &Path, layers: Option<&Path>) {
	let own = |path: &Path| path.starts_with(home) || layers.is_some_and(|layers| path.starts_with(layers));
	let mut shared: Option<Vec<PathBuf>> = None;
	let mut is_icon = |path: &Path| {
		let shared = shared.get_or_insert_with(|| {
			let system = SYSTEM.map(PathBuf::from).into_iter();
			let folders = system.chain(super::icons::icon_search_roots());
			folders.filter_map(|folder| folder.canonicalize().ok()).collect()
		});
		path.canonicalize()
			.is_ok_and(|path| shared.iter().any(|folder| path.starts_with(folder)))
	};
	for unit in &mut scan.units {
		// The desktop entries of a folder that is not the console's are not its own either.
		if kind == ScannerKind::Desktop && !own(Path::new(&unit.key)) {
			continue;
		}
		for entry in unit.result.iter_mut().flatten() {
			let Discovered {
				application,
				artwork_fallbacks,
				artwork_origin,
				..
			} = entry;
			let pictures = application.boxart.take().into_iter().chain(artwork_fallbacks.drain(..));
			let mut pictures: Vec<_> = pictures.filter(|path| own(path) || is_icon(path)).collect();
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
