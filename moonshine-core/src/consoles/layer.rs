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
//! None of this may run while the layer is mounted. It goes through both folders name by name
//! ([`Folder`]), so it never follows a link, and never writes to the shared one. Each function
//! takes the two `common` folders, with the console's one opened from its home or layers, and the
//! path of a game's folder in them.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::untrusted::{DEEPEST, Folder, Found};

const OPAQUE: &str = "user.overlay.opaque";
const COPIED: &str = "user.overlay.origin";

/// How much of two files is compared at a time.
const CHUNK: usize = 1 << 20;

/// What tells whether a shared file is still the one that it was: its size, and when it was last
/// written, in seconds and nanoseconds.
pub(super) type Stamp = (u64, i64, i64);
/// Files that a console has its own version of, by their path in `common`, with the shared file
/// that each one replaces. One game's folder may be in another's, so a file is no game's alone.
pub(super) type Changes = BTreeMap<String, Original>;

/// A shared file as it was when a console's version of it was recorded.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Original {
	pub file: Stamp,
	/// Stands for its content. Empty until that was read, which the background does for files up to
	/// [`LONGEST_READ`]. It tells that the file is the same after the game was installed again.
	pub content: String,
}

const LONGEST_READ: u64 = 64 << 20;

impl Original {
	/// Whether the file `name` in `folder` is still this one.
	fn is_in(&self, folder: &Folder, name: &OsStr, file: &Found) -> bool {
		if self.file == stamp_of(file) {
			return true;
		}
		// One that cannot be read says nothing against what the player has.
		!self.content.is_empty()
			&& self.file.0 == file.size()
			&& content_of(folder, name).map_or(true, |content| content == self.content)
	}

	/// Read the content of the file at `path` below `folder`, if it is still this one.
	pub fn read(&mut self, folder: &Folder, path: &Path) {
		if !self.content.is_empty() || self.file.0 > LONGEST_READ || stamp(folder, path) != Some(self.file) {
			return;
		}
		let Ok(Some((parent, name))) = folder.parent_of(path) else {
			return;
		};
		if let Ok(content) = content_of(&parent, name)
			// Changed meanwhile, it is another one.
			&& stamp(folder, path) == Some(self.file)
		{
			self.content = content;
		}
	}
}

fn content_of(folder: &Folder, name: &OsStr) -> io::Result<String> {
	let content = folder.read(name, LONGEST_READ)?.ok_or(io::ErrorKind::NotFound)?;
	Ok(hex::encode(Sha256::digest(content)))
}

fn named(name: &OsStr) -> impl Fn(io::Error) -> io::Error + '_ {
	move |error| io::Error::new(error.kind(), format!("{}: {error}", Path::new(name).display()))
}

/// How long the files in the game's folder are together, in bytes.
pub(super) fn size(own: &Folder, game: &Path) -> io::Result<u64> {
	fn size_in(folder: &Folder, depth: usize) -> io::Result<u64> {
		let mut size = 0;
		for name in folder.names()? {
			let name = name?;
			match folder.find(&name)? {
				Some(found) if found.is_file() => size = u64::saturating_add(size, found.size()),
				Some(found) if found.is_folder() && depth > 0 => {
					if let Some(folder) = folder.folder(&name)? {
						size = size.saturating_add(size_in(&folder, depth - 1)?);
					}
				},
				_ => {},
			}
		}
		Ok(size)
	}
	own.walk(game)?.map_or(Ok(0), |folder| size_in(&folder, DEEPEST))
}

/// Hide the shared folder at the place of the game's own, which is complete without it.
pub(super) fn keep_apart(own: &Folder, game: &Path) -> io::Result<()> {
	own.walk(game)?
		.map_or(Ok(()), |folder| folder.set_attribute(OPAQUE, b"y"))
}

fn stamp_of(file: &Found) -> Stamp {
	let (seconds, nanoseconds) = file.written();
	(file.size(), seconds, nanoseconds)
}

/// The [`Stamp`] of the file at `path` below `folder`, if there is one.
pub(super) fn stamp(folder: &Folder, path: &Path) -> Option<Stamp> {
	let (parent, name) = folder.parent_of(path).ok()??;
	let file = parent.find(name).ok()??;
	file.is_file().then(|| stamp_of(&file))
}

/// The files that both have in the game's folder. Which of them are the same is not looked at.
pub(super) fn changes(own: &Folder, shared: &Folder, game: &Path) -> io::Result<Changes> {
	let mut changes = Changes::new();
	if let (Some(own), Some(shared)) = (own.walk(game)?, shared.walk(game)?) {
		// The record is text.
		if let Some(game) = game.to_str() {
			changes_in(&own, &shared, game, DEEPEST, &mut changes)?;
		}
	}
	Ok(changes)
}

fn changes_in(own: &Folder, shared: &Folder, inside: &str, depth: usize, changes: &mut Changes) -> io::Result<()> {
	for name in own.names()? {
		let name = name?;
		let Some(theirs) = shared.find(&name)? else {
			continue;
		};
		let (Some(mine), Some(path)) = (own.find(&name)?, name.to_str().map(|name| joined(inside, name))) else {
			// The record is text.
			continue;
		};
		if mine.is_file() && theirs.is_file() {
			changes.insert(
				path,
				Original {
					file: stamp_of(&theirs),
					content: String::new(),
				},
			);
		} else if depth > 0
			&& let (Some(own), Some(shared)) = (own.folder(&name)?, shared.folder(&name)?)
		{
			changes_in(&own, &shared, &path, depth - 1, changes)?;
		}
	}
	Ok(())
}

fn joined(folder: &str, name: &str) -> String {
	format!("{folder}/{name}")
}

/// Take back what the console changed in the game's folder in `own` over the one in `shared`:
/// its copies and deletions of shared files go, so that the shared ones show again. What only the
/// console has stays, such as files that a game wrote; so do folders with such files.
///
/// So does the console's version of a file in `keep` while the shared file is the one recorded
/// there: whatever happened to the others, this one did not change.
///
/// Neither folder has to exist.
pub(super) fn take_back(own: &Folder, shared: Option<&Folder>, game: &Path, keep: &Changes) -> io::Result<()> {
	take_back_at(own, shared, game, Some((&game.to_string_lossy(), keep)))
}

/// [`take_back`] for a tool, which keeps nothing of a person's: files that began as copies of
/// shared ones go too, wherever they are now. A game may have renamed a file to keep it.
pub(super) fn take_back_tool(own: &Folder, shared: Option<&Folder>, tool: &Path) -> io::Result<()> {
	take_back_at(own, shared, tool, None)
}

fn take_back_at(own: &Folder, shared: Option<&Folder>, path: &Path, game: Option<(&str, &Changes)>) -> io::Result<()> {
	let Some((own, name)) = own.parent_of(path)? else {
		return Ok(());
	};
	let shared = match shared {
		Some(shared) => shared.parent_of(path)?.map(|(shared, _)| shared),
		None => None,
	};
	own.make_writable()?;
	take_back_in(&own, shared.as_ref(), name, game, DEEPEST).map_err(named(path.as_os_str()))
}

/// `game` is the path in `common` and what to keep, or `None` in a tool.
fn take_back_in(
	own: &Folder,
	shared: Option<&Folder>,
	name: &OsStr,
	game: Option<(&str, &Changes)>,
	depth: usize,
) -> io::Result<()> {
	let Some(mine) = own.find(name)? else {
		return Ok(());
	};
	let theirs = shared.map(|shared| shared.find(name)).transpose()?.flatten();
	if !mine.is_folder() {
		let unchanged = || {
			let (path, keep) = game?;
			let theirs = theirs.as_ref().filter(|theirs| theirs.is_file() && mine.is_file())?;
			keep.get(path)?.is_in(shared?, name, theirs).then_some(())
		};
		if mine.is_whiteout()
			|| theirs.is_some() && unchanged().is_none()
			|| game.is_none() && own.file_has_attribute(name, COPIED)?
		{
			own.remove_file(name).map_err(named(name))?;
		}
		return Ok(());
	}
	// No game has folders this deep, so what is there is only the console's.
	let Some(folder) = own.folder(name)?.filter(|_| depth > 0) else {
		return Ok(());
	};
	folder.make_writable()?;
	// What a shared link leads to is not at this place.
	let below = shared.map(|shared| shared.folder(name)).transpose()?.flatten();
	for name in folder.names()? {
		let name = name?;
		// A name that is not text is not in the record.
		let inside = game.map(|(path, keep)| (joined(path, &name.to_string_lossy()), keep));
		let game = inside.as_ref().map(|(path, keep)| (path.as_str(), *keep));
		take_back_in(&folder, below.as_ref(), &name, game, depth - 1)?;
	}
	folder.remove_attribute(OPAQUE)?;
	// Something that only the console has may be in it.
	own.remove_empty(name).map(drop).map_err(named(name))
}

/// Delete the files in the game's folder in `own` that are the same as in `shared`, which gives
/// their space back: the application then sees the shared ones. It sees no difference; everything
/// else stays, deletions too. Returns the bytes, or `None` once `cancelled`, which it asks
/// often; what is done by then stays done.
pub(super) fn drop_copies(
	own: &Folder,
	shared: &Folder,
	game: &Path,
	cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<u64>> {
	let (Some((own, name)), Some((shared, _))) = (own.parent_of(game)?, shared.parent_of(game)?) else {
		return Ok(Some(0));
	};
	let mut freed = 0;
	let done = drop_copies_at(&own, &shared, name, cancelled, DEEPEST, &mut freed).map_err(named(game.as_os_str()))?;
	Ok(done.then_some(freed))
}

/// Delete the file at `path` in `own` if it is the same as in `shared`, and the folders on its way
/// that are empty then. Returns the bytes, or `None` once `cancelled`.
pub(super) fn drop_copy(
	own: &Folder,
	shared: &Folder,
	path: &Path,
	cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<u64>> {
	let (Some((folder, name)), Some((below, _))) = (own.parent_of(path)?, shared.parent_of(path)?) else {
		return Ok(Some(0));
	};
	let (Some(mine), Some(theirs)) = (folder.find(name)?, below.find(name)?) else {
		return Ok(Some(0));
	};
	match same_file((&folder, &mine), (&below, &theirs), name, cancelled) {
		Ok(Some(true)) => {},
		// The shared library may change at any time.
		Ok(Some(false)) | Err(_) => return Ok(Some(0)),
		Ok(None) => return Ok(None),
	}
	folder.make_writable()?;
	folder.remove_file(name).map_err(named(name))?;
	for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) {
		let Some((parent, name)) = own.parent_of(folder)? else {
			break;
		};
		if !parent.remove_empty(name)? {
			break;
		}
	}
	Ok(Some(mine.space()))
}

/// The folder `name` of [`drop_copies`]. Removed if it says nothing any more over the shared one.
fn drop_copies_at(
	own: &Folder,
	shared: &Folder,
	name: &OsStr,
	cancelled: &dyn Fn() -> bool,
	depth: usize,
	freed: &mut u64,
) -> io::Result<bool> {
	let (Some(mine), Some(theirs)) = (own.find(name)?, shared.find(name)?) else {
		return Ok(true);
	};
	let (Some(folder), Some(below)) = (own.folder(name)?, shared.folder(name)?) else {
		return Ok(true);
	};
	if depth == 0 {
		return Ok(true);
	}
	if !drop_copies_in(&folder, &below, cancelled, depth - 1, freed)? {
		return Ok(false);
	}
	if mine.mode() == theirs.mode() && !folder.has_attribute(OPAQUE)? {
		// Not empty: it still has something to say.
		let _ = own.remove_empty(name);
	}
	Ok(true)
}

fn drop_copies_in(
	own: &Folder,
	shared: &Folder,
	cancelled: &dyn Fn() -> bool,
	depth: usize,
	freed: &mut u64,
) -> io::Result<bool> {
	if own.has_attribute(OPAQUE)? && !show_through(own, shared)? {
		// A deleted shared file would come back.
		return Ok(true);
	}
	for name in own.names()? {
		if cancelled() {
			return Ok(false);
		}
		let name = name?;
		let Some(mine) = own.find(&name)? else {
			continue;
		};
		let Some(theirs) = shared.find(&name)? else {
			// It hides nothing any more.
			if mine.is_whiteout() {
				own.make_writable()?;
				own.remove_file(&name).map_err(named(&name))?;
			}
			continue;
		};
		if mine.is_folder() {
			if !drop_copies_at(own, shared, &name, cancelled, depth, freed)? {
				return Ok(false);
			}
			continue;
		}
		let same = match same_file((own, &mine), (shared, &theirs), &name, cancelled) {
			Ok(Some(same)) => same,
			Ok(None) => return Ok(false),
			// The shared library may change at any time.
			Err(error) => {
				tracing::debug!(name = %Path::new(&name).display(), %error, "Cannot compare a console's file with the shared one");
				false
			},
		};
		if same {
			own.make_writable()?;
			own.remove_file(&name).map_err(named(&name))?;
			// The space of a file with more names stays in use.
			if mine.links() == 1 {
				*freed += mine.space();
			}
		}
	}
	Ok(true)
}

/// Let the shared folder show through the opaque folder `own`, if the application sees the same
/// afterwards. That takes an entry in `own` for each shared one. Folders in it, for which the
/// same question is still open, become opaque themselves.
fn show_through(own: &Folder, shared: &Folder) -> io::Result<bool> {
	let mut folders = Vec::new();
	for name in shared.names()? {
		let name = name?;
		match own.find(&name)? {
			None => return Ok(false),
			Some(mine) if mine.is_folder() => folders.push(name),
			Some(_) => {},
		}
	}
	own.make_writable()?;
	for name in folders {
		if let Some(folder) = own.folder(&name)? {
			folder.make_writable()?;
			folder.set_attribute(OPAQUE, b"y")?;
		}
	}
	own.remove_attribute(OPAQUE)?;
	Ok(true)
}

/// Whether two files, or two links, are the same to an application. Times do not count: Steam
/// sets them when it installs. `None` once `cancelled`.
fn same_file(
	(own, mine): (&Folder, &Found),
	(shared, theirs): (&Folder, &Found),
	name: &OsStr,
	cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<bool>> {
	if mine.is_link() && theirs.is_link() {
		return Ok(Some(own.link(name)? == shared.link(name)?));
	}
	// The mode tells the kind, too.
	if !mine.is_file() || mine.size() != theirs.size() || mine.mode() != theirs.mode() {
		return Ok(Some(false));
	}
	let (Some(mut own), Some(mut shared)) = (own.file(name)?, shared.file(name)?) else {
		return Ok(Some(false));
	};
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

fn read_full(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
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
