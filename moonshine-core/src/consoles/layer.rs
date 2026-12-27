//! What a console changed in a shared folder, on the disk: taking it back, and giving back the
//! space of copies that are the same.
//!
//! A layer is a folder of the console's own over the shared one (see [`crate::sandbox::layers`]).
//! The kernel keeps in it:
//!
//! | In the console's folder | Meaning |
//! | --- | --- |
//! | A file or link | The application sees it instead of the shared one |
//! | A file with the attribute [`COPIED`] | It began as a copy of the shared file at its place |
//! | A character device 0:0, a *whiteout* | The application deleted the shared file or folder |
//! | A folder | What the application sees is both, one over the other |
//! | A folder with the attribute [`OPAQUE`] | The shared folder at its place does not show through |
//!
//! None of this may run while the layer is mounted. It never follows a link, and never writes to
//! the shared folder.

use std::fs::Metadata;
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::XattrFlags;
use rustix::io::Errno;

const OPAQUE: &str = "user.overlay.opaque";
const COPIED: &str = "user.overlay.origin";

/// How much of two files is compared at a time.
const CHUNK: usize = 1 << 20;

fn has_attribute(path: &Path, name: &str) -> io::Result<bool> {
	// Without a buffer, the kernel says how long the value is.
	let mut none: [u8; 0] = [];
	match rustix::fs::lgetxattr(path, name, &mut none) {
		Ok(_) | Err(Errno::RANGE) => Ok(true),
		// None there, none possible on a link, or none on this file system.
		Err(Errno::NODATA | Errno::PERM | Errno::OPNOTSUPP) => Ok(false),
		Err(error) => Err(error.into()),
	}
}

fn set_opaque(folder: &Path) -> io::Result<()> {
	Ok(rustix::fs::lsetxattr(folder, OPAQUE, b"y", XattrFlags::empty())?)
}

fn clear_opaque(folder: &Path) -> io::Result<()> {
	match rustix::fs::lremovexattr(folder, OPAQUE) {
		Ok(()) | Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(()),
		Err(error) => Err(error.into()),
	}
}

fn is_whiteout(metadata: &Metadata) -> bool {
	metadata.file_type().is_char_device() && metadata.rdev() == 0
}

/// `None` when nothing is at `path`. Links are not followed.
fn at(path: &Path) -> io::Result<Option<Metadata>> {
	match std::fs::symlink_metadata(path) {
		Ok(metadata) => Ok(Some(metadata)),
		// Also below something that is no folder.
		Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
		Err(error) => Err(error),
	}
}

/// Some runtimes leave folders that nobody may write to.
fn make_writable(folder: &Path, metadata: &Metadata) -> io::Result<()> {
	let mode = metadata.permissions().mode();
	if mode & 0o700 != 0o700 {
		std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode | 0o700))?;
	}
	Ok(())
}

fn named(path: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
	move |error| io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// How long the files in `folder` are together, in bytes.
pub(super) fn size(folder: &Path) -> u64 {
	walkdir::WalkDir::new(folder)
		.into_iter()
		.filter_map(|entry| entry.ok()?.metadata().ok())
		.filter(Metadata::is_file)
		.map(|file| file.len())
		.sum()
}

/// Hide the shared folder at the place of `own`, which is complete without it.
pub(super) fn keep_apart(own: &Path) -> io::Result<()> {
	match at(own)? {
		Some(metadata) if metadata.is_dir() => set_opaque(own).map_err(named(own)),
		_ => Ok(()),
	}
}

/// Take back what the console changed in the folder `own` over `shared`: its copies and
/// deletions of shared files go, so that the shared ones show again. What only the console has
/// stays, such as files that a game wrote; so do folders with such files.
///
/// With `former_copies` also files go that began as copies of shared ones, wherever they are
/// now. That is for tools, which keep nothing of a person's: a game may have renamed a file of
/// its own to keep it.
///
/// Neither folder has to exist.
pub(super) fn take_back(own: &Path, shared: &Path, former_copies: bool) -> io::Result<()> {
	take_back_in(own, Some(shared), former_copies)
}

fn take_back_in(own: &Path, shared: Option<&Path>, former_copies: bool) -> io::Result<()> {
	let Some(mine) = at(own)? else {
		return Ok(());
	};
	let theirs = shared.map(at).transpose()?.flatten();
	if !mine.is_dir() {
		if is_whiteout(&mine) || theirs.is_some() || former_copies && has_attribute(own, COPIED)? {
			std::fs::remove_file(own).map_err(named(own))?;
		}
		return Ok(());
	}
	make_writable(own, &mine).map_err(named(own))?;
	// What a shared link leads to is not at this place.
	let shared = shared.filter(|_| theirs.is_some_and(|theirs| theirs.is_dir()));
	for entry in std::fs::read_dir(own).map_err(named(own))? {
		let name = entry.map_err(named(own))?.file_name();
		let shared = shared.map(|shared| shared.join(&name));
		take_back_in(&own.join(&name), shared.as_deref(), former_copies)?;
	}
	clear_opaque(own).map_err(named(own))?;
	match std::fs::remove_dir(own) {
		// Something that only the console has is in it.
		Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
		result => result.map_err(named(own)),
	}
}

/// Delete the files in the folder `own` that are the same as in `shared`, which gives their
/// space back: the application then sees the shared ones. It sees no difference; everything
/// else stays, deletions too. Returns the bytes, or `None` once `cancelled`, which it asks
/// often; what is done by then stays done.
pub(super) fn drop_copies(own: &Path, shared: &Path, cancelled: &dyn Fn() -> bool) -> io::Result<Option<u64>> {
	let (Some(metadata), Some(below)) = (at(own)?, at(shared)?) else {
		return Ok(Some(0));
	};
	if !metadata.is_dir() || !below.is_dir() {
		return Ok(Some(0));
	}
	let mut freed = 0;
	let done = drop_copies_in(own, &metadata, shared, cancelled, &mut freed)?;
	remove_if_empty(own, &metadata, &below)?;
	Ok(done.then_some(freed))
}

/// Remove a folder that says nothing any more over the shared one.
fn remove_if_empty(own: &Path, mine: &Metadata, theirs: &Metadata) -> io::Result<()> {
	if mine.mode() == theirs.mode() && !has_attribute(own, OPAQUE).map_err(named(own))? {
		// Not empty: it still has something to say.
		let _ = std::fs::remove_dir(own);
	}
	Ok(())
}

fn drop_copies_in(
	own: &Path,
	metadata: &Metadata,
	shared: &Path,
	cancelled: &dyn Fn() -> bool,
	freed: &mut u64,
) -> io::Result<bool> {
	if has_attribute(own, OPAQUE).map_err(named(own))? && !show_through(own, metadata, shared)? {
		// A deleted shared file would come back.
		return Ok(true);
	}
	for entry in std::fs::read_dir(own).map_err(named(own))? {
		if cancelled() {
			return Ok(false);
		}
		let name = entry.map_err(named(own))?.file_name();
		let (path, other) = (own.join(&name), shared.join(&name));
		let Some(mine) = at(&path)? else {
			continue;
		};
		let Some(theirs) = at(&other)? else {
			// It hides nothing any more.
			if is_whiteout(&mine) {
				make_writable(own, metadata).map_err(named(own))?;
				std::fs::remove_file(&path).map_err(named(&path))?;
			}
			continue;
		};
		if mine.is_dir() && theirs.is_dir() {
			if !drop_copies_in(&path, &mine, &other, cancelled, freed)? {
				return Ok(false);
			}
			remove_if_empty(&path, &mine, &theirs)?;
			continue;
		}
		let same = match same_file((&path, &mine), (&other, &theirs), cancelled) {
			Ok(Some(same)) => same,
			Ok(None) => return Ok(false),
			// The shared library may change at any time.
			Err(error) => {
				tracing::debug!(path = %path.display(), %error, "Cannot compare a console's file with the shared one");
				false
			},
		};
		if same {
			make_writable(own, metadata).map_err(named(own))?;
			std::fs::remove_file(&path).map_err(named(&path))?;
			// The space of a file with more names stays in use.
			if mine.nlink() == 1 {
				*freed += mine.blocks() * 512;
			}
		}
	}
	Ok(true)
}

/// Let the shared folder show through the opaque folder `own`, if the application sees the same
/// afterwards. That takes an entry in `own` for each shared one. Folders in it, for which the
/// same question is still open, become opaque themselves.
fn show_through(own: &Path, metadata: &Metadata, shared: &Path) -> io::Result<bool> {
	let mut folders = Vec::new();
	for entry in std::fs::read_dir(shared).map_err(named(shared))? {
		let entry = entry.map_err(named(shared))?;
		let path = own.join(entry.file_name());
		let Some(mine) = at(&path)? else {
			return Ok(false);
		};
		if mine.is_dir() {
			folders.push((path, mine));
		}
	}
	make_writable(own, metadata).map_err(named(own))?;
	for (folder, metadata) in folders {
		make_writable(&folder, &metadata).map_err(named(&folder))?;
		set_opaque(&folder).map_err(named(&folder))?;
	}
	clear_opaque(own).map_err(named(own))?;
	Ok(true)
}

/// Whether two files, or two links, are the same to an application. Times do not count: Steam
/// sets them when it installs. `None` once `cancelled`.
fn same_file(
	(own, mine): (&Path, &Metadata),
	(shared, theirs): (&Path, &Metadata),
	cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<bool>> {
	if mine.file_type() != theirs.file_type() {
		return Ok(Some(false));
	}
	if mine.is_symlink() {
		return Ok(Some(std::fs::read_link(own)? == std::fs::read_link(shared)?));
	}
	if !mine.is_file() || mine.len() != theirs.len() || mine.mode() != theirs.mode() {
		return Ok(Some(false));
	}
	let (mut own, mut shared) = (std::fs::File::open(own)?, std::fs::File::open(shared)?);
	let (mut left, mut right) = (vec![0; CHUNK], vec![0; CHUNK]);
	loop {
		if cancelled() {
			return Ok(None);
		}
		let read = read_full(&mut own, &mut left)?;
		if read != read_full(&mut shared, &mut right)? || left[..read] != right[..read] {
			return Ok(Some(false));
		}
		if read < CHUNK {
			return Ok(Some(true));
		}
	}
}

fn read_full(file: &mut std::fs::File, buffer: &mut [u8]) -> io::Result<usize> {
	let mut length = 0;
	while length < buffer.len() {
		match file.read(&mut buffer[length..]) {
			Ok(0) => break,
			Ok(read) => length += read,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
			Err(error) => return Err(error),
		}
	}
	Ok(length)
}
