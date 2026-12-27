//! Files that a program in the sandbox may have written, for code outside of it.
//!
//! A game in a console can put anything into the console's folders: links to files of this PC or
//! of another console, pipes that nobody writes to, files without an end, folders in folders
//! without an end. So whoever reads or changes these files goes by three rules:
//!
//! - From a folder that the program cannot replace, every step goes from one opened folder to a
//!   name in it, and links are never followed ([`Folder`]). A path is never used as a whole:
//!   the kernel would follow a link in the middle of it.
//! - Only regular files are opened, without waiting, and read up to a limit ([`Folder::read`],
//!   and [`read_file`] where links are fine).
//! - Whoever goes into folders stops at [`DEEPEST`].

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, RawMode, Stat, Timespec, Timestamps, XattrFlags};
use rustix::io::Errno;

/// How many folders inside each other are looked at. No game has as many.
pub(crate) const DEEPEST: usize = 64;
/// The longest file of a launcher that is read, in bytes. The largest ones are a few MiB.
pub(crate) const LAUNCHER_FILE: u64 = 64 << 20;

/// A file or folder as it is, and not as what a link leads to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Found(Stat);

impl Found {
	fn kind(&self) -> FileType {
		FileType::from_raw_mode(self.0.st_mode)
	}

	pub fn is_folder(&self) -> bool {
		self.kind() == FileType::Directory
	}

	pub fn is_file(&self) -> bool {
		self.kind() == FileType::RegularFile
	}

	pub fn is_link(&self) -> bool {
		self.kind() == FileType::Symlink
	}

	/// What an overlay leaves in the place of a deleted file.
	pub fn is_whiteout(&self) -> bool {
		self.kind() == FileType::CharacterDevice && self.0.st_rdev == 0
	}

	/// The kind and the permissions.
	pub fn mode(&self) -> u32 {
		self.0.st_mode
	}

	pub fn size(&self) -> u64 {
		self.0.st_size as u64
	}

	/// When it was last written, in seconds and nanoseconds.
	#[allow(clippy::unnecessary_cast, reason = "the types differ by architecture")]
	pub fn written(&self) -> (i64, i64) {
		(self.0.st_mtime as i64, self.0.st_mtime_nsec as i64)
	}

	/// When its content, name or permissions last changed, in seconds and nanoseconds. No program
	/// can set this time.
	#[allow(clippy::unnecessary_cast, reason = "the types differ by architecture")]
	pub fn changed(&self) -> (i64, i64) {
		(self.0.st_ctime as i64, self.0.st_ctime_nsec as i64)
	}

	pub fn links(&self) -> u64 {
		#[allow(clippy::unnecessary_cast, reason = "the types differ by architecture")]
		let links = self.0.st_nlink as u64;
		links
	}

	/// The space it takes, in bytes.
	pub fn space(&self) -> u64 {
		self.0.st_blocks as u64 * 512
	}

	/// Which file it is, whatever its name.
	pub fn identity(&self) -> String {
		format!("{:x}:{:x}", self.0.st_dev, self.0.st_ino)
	}

	/// The device that it is on.
	pub fn device(&self) -> u64 {
		self.0.st_dev
	}

	/// When it was last read and written.
	fn times(&self) -> Timestamps {
		#[allow(clippy::unnecessary_cast, reason = "the types differ by architecture")]
		let time = |seconds, nanoseconds| Timespec {
			tv_sec: seconds,
			tv_nsec: nanoseconds as _,
		};
		Timestamps {
			last_access: time(self.0.st_atime, self.0.st_atime_nsec),
			last_modification: time(self.0.st_mtime, self.0.st_mtime_nsec),
		}
	}
}

/// An opened folder. It stays the same one, whatever happens to its name.
#[derive(Debug)]
pub(crate) struct Folder(OwnedFd);

fn missing<T>(error: Errno) -> io::Result<Option<T>> {
	match error {
		// Also below something that is no folder.
		Errno::NOENT | Errno::NOTDIR => Ok(None),
		error => Err(error.into()),
	}
}

/// Whether `path`, which a program may have written, can be the one of something in a folder: it
/// leads only downwards, and is short enough to compare with others, folder by folder.
pub(crate) fn is_inside(path: &Path) -> bool {
	const LONGEST: usize = 4096;
	path.file_name().is_some()
		&& path.as_os_str().len() <= LONGEST
		&& path.components().count() <= 2 * DEEPEST
		&& parts(path).is_ok()
}

/// The parts of `path`, if it leads only downwards.
fn parts(path: &Path) -> io::Result<impl Iterator<Item = &OsStr>> {
	if path.components().any(|part| !matches!(part, Component::Normal(_))) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!("{} leads out of its folder", path.display()),
		));
	}
	Ok(path.iter())
}

impl Folder {
	const OPEN: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

	/// The folder at `path`, which no program in the sandbox can replace. Links are followed.
	pub fn open(path: &Path) -> io::Result<Self> {
		Ok(Self(rustix::fs::openat(CWD, path, Self::OPEN, Mode::empty())?))
	}

	/// The folder `name` in this one. `None` when it is no folder, such as a link to one.
	pub fn folder(&self, name: &OsStr) -> io::Result<Option<Self>> {
		match rustix::fs::openat(&self.0, name, Self::OPEN | OFlags::NOFOLLOW, Mode::empty()) {
			Ok(folder) => Ok(Some(Self(folder))),
			Err(Errno::LOOP) => Ok(None),
			Err(error) => missing(error),
		}
	}

	/// The folder at `path` below this one. `None` when any part of it is no folder.
	pub fn walk(&self, path: &Path) -> io::Result<Option<Self>> {
		let mut current = Self(self.0.try_clone()?);
		for part in parts(path)? {
			match current.folder(part)? {
				Some(next) => current = next,
				None => return Ok(None),
			}
		}
		Ok(Some(current))
	}

	/// The folder at `path` below this one, made with its parents if it is not there.
	pub fn make(&self, path: &Path) -> io::Result<Self> {
		let mut current = Self(self.0.try_clone()?);
		for part in parts(path)? {
			match rustix::fs::mkdirat(&current.0, part, Mode::from_raw_mode(0o777)) {
				Ok(()) | Err(Errno::EXIST) => {},
				Err(error) => return Err(error.into()),
			}
			current = current.folder(part)?.ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::NotADirectory,
					format!(
						"{} is a link or a file in the place of a folder",
						Path::new(part).display()
					),
				)
			})?;
		}
		Ok(current)
	}

	/// The folder that holds what is at `path`, and its name there.
	pub fn parent_of<'a>(&self, path: &'a Path) -> io::Result<Option<(Self, &'a OsStr)>> {
		let Some(name) = path.file_name() else {
			return Ok(None);
		};
		Ok(self
			.walk(path.parent().unwrap_or(Path::new("")))?
			.map(|folder| (folder, name)))
	}

	/// The names in the folder. They are read as they are asked for.
	pub fn names(&self) -> io::Result<impl Iterator<Item = io::Result<OsString>> + use<>> {
		let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
		let entries = Dir::new(rustix::fs::openat(&self.0, ".", flags, Mode::empty())?)?;
		Ok(entries.filter_map(|entry| match entry {
			Ok(entry) => {
				let name = entry.file_name().to_bytes();
				(name != b"." && name != b"..").then(|| Ok(OsString::from_vec(name.to_vec())))
			},
			Err(error) => Some(Err(error.into())),
		}))
	}

	/// Whether [`Found::changed`] is what it says for the files in it: on a file system of this PC
	/// that is known to set that time, by this PC's clock, also for a file that is renamed.
	pub fn dates_changes(&self) -> bool {
		const EXT: u32 = 0xef53;
		const BTRFS: u32 = 0x9123_683e;
		const XFS: u32 = 0x5846_5342;
		const F2FS: u32 = 0xf2f5_2010;
		const TMPFS: u32 = 0x0102_1994;
		// The number has 32 bits, whatever the type is.
		#[allow(clippy::unnecessary_cast, reason = "the types differ by architecture")]
		rustix::fs::fstatfs(&self.0).is_ok_and(|found| [EXT, BTRFS, XFS, F2FS, TMPFS].contains(&(found.f_type as u32)))
	}

	/// What `name` is. `None` when there is nothing.
	pub fn find(&self, name: &OsStr) -> io::Result<Option<Found>> {
		match rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
			Ok(found) => Ok(Some(Found(found))),
			Err(error) => missing(error),
		}
	}

	/// The regular file `name`, opened without waiting. `None` when there is nothing, and an error
	/// for anything else.
	pub fn file(&self, name: &OsStr) -> io::Result<Option<File>> {
		match open_file(self.0.as_fd(), Path::new(name), OFlags::NOFOLLOW) {
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			result => result.map(Some),
		}
	}

	/// The content of the regular file `name`, if it is not longer than `limit`. `None` when there
	/// is nothing.
	pub fn read(&self, name: &OsStr, limit: u64) -> io::Result<Option<Vec<u8>>> {
		self.file(name)?.map(|file| read_up_to(file, limit)).transpose()
	}

	pub fn link(&self, name: &OsStr) -> io::Result<OsString> {
		let target = rustix::fs::readlinkat(&self.0, name, Vec::new())?;
		Ok(OsString::from_vec(target.into_bytes()))
	}

	/// Replace the file `name`. What was there goes, also a link. `lasting`: a crash leaves the old
	/// or the new one.
	pub fn write(&self, name: &OsStr, content: &[u8], mode: RawMode, lasting: bool) -> io::Result<()> {
		let new = OsString::from(format!(".pyroshine-{}", uuid::Uuid::new_v4().simple()));
		let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
		let write = || {
			let mut file = File::from(rustix::fs::openat(&self.0, &new, flags, Mode::from_raw_mode(mode))?);
			rustix::fs::fchmod(&file, Mode::from_raw_mode(mode))?;
			file.write_all(content)?;
			if lasting {
				file.sync_all()?;
			}
			rustix::fs::renameat(&self.0, &new, &self.0, name)?;
			Ok(())
		};
		write().inspect_err(|_| {
			let _ = rustix::fs::unlinkat(&self.0, &new, AtFlags::empty());
		})
	}

	/// Make the folder `name`, where nothing has the name. Only its owner can use it.
	pub fn make_new(&self, name: &OsStr) -> io::Result<Self> {
		rustix::fs::mkdirat(&self.0, name, Mode::RWXU)?;
		self.folder(name)?.ok_or_else(|| io::ErrorKind::NotADirectory.into())
	}

	/// Make the file `name`, where nothing has the name. Only its owner can use it.
	pub fn make_file(&self, name: &OsStr) -> io::Result<File> {
		let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
		Ok(rustix::fs::openat(&self.0, name, flags, Mode::RUSR | Mode::WUSR)?.into())
	}

	/// Make the link `name` to `target`, with the times of `like`.
	pub fn make_link(&self, name: &OsStr, target: &OsStr, like: &Found) -> io::Result<()> {
		rustix::fs::symlinkat(target, &self.0, name)?;
		Ok(rustix::fs::utimensat(
			&self.0,
			name,
			&like.times(),
			AtFlags::SYMLINK_NOFOLLOW,
		)?)
	}

	/// Leave in the place of `name` what an overlay does for a deleted file.
	pub fn make_whiteout(&self, name: &OsStr) -> io::Result<()> {
		Ok(rustix::fs::mknodat(
			&self.0,
			name,
			FileType::CharacterDevice,
			Mode::empty(),
			0,
		)?)
	}

	/// Give the file `name` another name in `other` (a hard link). Returns `false` when there is no
	/// such file, or when it cannot have more names.
	pub fn name_again(&self, name: &OsStr, other: &Self, new: &OsStr) -> io::Result<bool> {
		match rustix::fs::linkat(&self.0, name, &other.0, new, AtFlags::empty()) {
			Ok(()) => Ok(true),
			Err(Errno::NOENT | Errno::MLINK | Errno::PERM | Errno::OPNOTSUPP) => Ok(false),
			Err(error) => Err(error.into()),
		}
	}

	/// Give the folder the attributes of `like`, and the permissions and times that it was `found` with.
	/// Nothing may be added to it afterwards. `before` and the result are as for [`finish_file_like`].
	pub fn finish_like<E: From<io::Error>>(
		&self,
		like: &Self,
		found: &Found,
		buffer: &mut [u8],
		before: impl FnMut(usize) -> Result<(), E>,
	) -> Result<bool, E> {
		let all = copy_attributes(like.as_fd(), self.as_fd(), buffer, before)?;
		self.set_mode(found.mode())?;
		rustix::fs::utimensat(CWD, self.as_path(), &found.times(), AtFlags::empty()).map_err(io::Error::from)?;
		Ok(all)
	}

	/// Write everything that waits for the disk of the folder. Blocking, and nothing interrupts it.
	pub fn write_out(&self) -> io::Result<()> {
		let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
		let folder = rustix::fs::openat(&self.0, ".", flags, Mode::empty())?;
		Ok(rustix::fs::syncfs(folder)?)
	}

	/// Remove a file or link. Nothing there is fine.
	pub fn remove_file(&self, name: &OsStr) -> io::Result<()> {
		match rustix::fs::unlinkat(&self.0, name, AtFlags::empty()) {
			Ok(()) | Err(Errno::NOENT) => Ok(()),
			Err(error) => Err(error.into()),
		}
	}

	/// Remove the folder `name` if it is empty. Returns whether it is gone.
	pub fn remove_empty(&self, name: &OsStr) -> io::Result<bool> {
		match rustix::fs::unlinkat(&self.0, name, AtFlags::REMOVEDIR) {
			Ok(()) | Err(Errno::NOENT) => Ok(true),
			Err(Errno::NOTEMPTY | Errno::EXIST) => Ok(false),
			Err(error) => Err(error.into()),
		}
	}

	/// Move `name` to `other`, where nothing has the name. That works for a folder that nobody may
	/// write to, too, such as a copy from a read-only one, and it stays like that.
	pub fn move_to(&self, name: &OsStr, other: &Self) -> io::Result<()> {
		self.rename_to(name, other, name)
	}

	/// The same, with a new name.
	pub fn rename_to(&self, name: &OsStr, other: &Self, new: &OsStr) -> io::Result<()> {
		self.make_writable()?;
		let moved = self.folder(name)?;
		let mode = moved.as_ref().map(Self::mode).transpose()?;
		if let Some(folder) = &moved {
			folder.make_writable()?;
		}
		let result = rustix::fs::renameat(&self.0, name, &other.0, new);
		if let (Some(folder), Some(mode)) = (&moved, mode) {
			folder.set_mode(mode)?;
		}
		Ok(result?)
	}

	/// Which folder it is, whatever its path: another one that takes its place has another identity.
	pub fn identity(&self) -> io::Result<String> {
		Ok(self.itself()?.identity())
	}

	/// What the folder is.
	pub fn itself(&self) -> io::Result<Found> {
		Ok(Found(rustix::fs::statat(&self.0, "", AtFlags::EMPTY_PATH)?))
	}

	fn mode(&self) -> io::Result<RawMode> {
		Ok(self.itself()?.mode())
	}

	fn set_mode(&self, mode: RawMode) -> io::Result<()> {
		Ok(rustix::fs::chmod(self.as_path(), Mode::from_raw_mode(mode & 0o7777))?)
	}

	/// Where the folder really is.
	pub fn real_path(&self) -> io::Result<PathBuf> {
		std::fs::read_link(self.as_path())
	}

	/// Remove `name` with everything in it, however deep that is. What cannot be removed does not
	/// keep the rest; the last error is returned.
	pub fn remove_all(&self, name: &OsStr) -> io::Result<()> {
		let Some(found) = self.find(name)? else {
			return Ok(());
		};
		if !found.is_folder() {
			return self.remove_file(name);
		}
		let Some(top) = self.folder(name)? else {
			return self.remove_file(name);
		};
		loop {
			let mut moved = false;
			let result = top.empty(&top, DEEPEST, &mut moved);
			if !moved {
				return result.and_then(|()| match self.remove_empty(name)? {
					true => Ok(()),
					false => Err(io::ErrorKind::DirectoryNotEmpty.into()),
				});
			}
		}
	}

	/// Remove what is in this folder. A folder deeper than `depth` moves to `top` for the next
	/// time, so that neither the stack nor the opened folders grow with the depth.
	fn empty(&self, top: &Self, depth: usize, moved: &mut bool) -> io::Result<()> {
		self.make_writable()?;
		let mut result = Ok(());
		for name in self.names()? {
			let name = name?;
			let mut remove = || {
				let Some(folder) = self.folder(&name)? else {
					return self.remove_file(&name);
				};
				if depth == 0 {
					folder.make_writable()?;
					let new = OsString::from(uuid::Uuid::new_v4().simple().to_string());
					rustix::fs::renameat(&self.0, &name, &top.0, &new)?;
					*moved = true;
					return Ok(());
				}
				folder.empty(top, depth - 1, moved)?;
				self.remove_empty(&name).map(drop)
			};
			if let Err(error) = remove() {
				result = Err(error);
			}
		}
		result
	}

	/// A path that stands for the opened folder, for what has no other way to name it.
	fn as_path(&self) -> PathBuf {
		descriptor_path(self.0.as_fd())
	}

	/// Some runtimes, and the kernel, leave folders that nobody may write to.
	pub fn make_writable(&self) -> io::Result<()> {
		match self.mode()? {
			mode if mode & 0o700 != 0o700 => self.set_mode(mode | 0o700),
			_ => Ok(()),
		}
	}

	pub fn has_attribute(&self, attribute: &str) -> io::Result<bool> {
		has_attribute(&self.as_path(), attribute)
	}

	/// Whether the file `name` has an attribute. It is not opened, so it can be anything.
	pub fn file_has_attribute(&self, name: &OsStr, attribute: &str) -> io::Result<bool> {
		let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
		let file = rustix::fs::openat(&self.0, name, flags, Mode::empty())?;
		has_attribute(&descriptor_path(file.as_fd()), attribute)
	}

	pub fn set_attribute(&self, attribute: &str, value: &[u8]) -> io::Result<()> {
		Ok(rustix::fs::setxattr(
			self.as_path(),
			attribute,
			value,
			XattrFlags::empty(),
		)?)
	}

	pub fn remove_attribute(&self, attribute: &str) -> io::Result<()> {
		match rustix::fs::removexattr(self.as_path(), attribute) {
			Ok(()) | Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(()),
			Err(error) => Err(error.into()),
		}
	}
}

impl AsFd for Folder {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.0.as_fd()
	}
}

/// Give the new file `to` the attributes, permissions and times of `from`. `before` is called with the
/// length of each attribute before it is written: one file can have hundreds of MB of them. Returns whether
/// all could be read.
pub(crate) fn finish_file_like<E: From<io::Error>>(
	from: &File,
	to: &File,
	buffer: &mut [u8],
	before: impl FnMut(usize) -> Result<(), E>,
) -> Result<bool, E> {
	let all = copy_attributes(from.as_fd(), to.as_fd(), buffer, before)?;
	let found = Found(rustix::fs::fstat(from).map_err(io::Error::from)?);
	rustix::fs::fchmod(to, Mode::from_raw_mode(found.mode() & 0o7777)).map_err(io::Error::from)?;
	rustix::fs::futimens(to, &found.times()).map_err(io::Error::from)?;
	Ok(all)
}

/// The longest attribute, and the longest list of their names, in bytes: the kernel's limits.
pub(crate) const LONGEST_ATTRIBUTE: usize = 64 << 10;

/// Copy the attributes that programs set, the ones of an overlay among them, but not which overlay it
/// is. `buffer` has [`LONGEST_ATTRIBUTE`] bytes. `before` and the result are as for [`finish_file_like`].
fn copy_attributes<E: From<io::Error>>(
	from: BorrowedFd<'_>,
	to: BorrowedFd<'_>,
	buffer: &mut [u8],
	mut before: impl FnMut(usize) -> Result<(), E>,
) -> Result<bool, E> {
	const PROGRAMS: &[u8] = b"user.";
	// Two may be mounted at once.
	const OVERLAY: &[u8] = b"user.overlay.uuid";
	let (from, to) = (descriptor_path(from), descriptor_path(to));
	let length = match rustix::fs::listxattr(&from, &mut *buffer) {
		Ok(length) => length,
		// None are possible on this file system.
		Err(Errno::OPNOTSUPP) => 0,
		Err(error) => return Err(io::Error::from(error).into()),
	};
	if length == 0 {
		return Ok(true);
	}
	let mut all = true;
	let names = buffer[..length].to_vec();
	for name in names
		.split(|byte| *byte == 0)
		.filter(|name| name.starts_with(PROGRAMS) && *name != OVERLAY)
	{
		let length = match rustix::fs::getxattr(&from, name, &mut *buffer) {
			Ok(length) => length,
			Err(Errno::ACCESS) => {
				all = false;
				continue;
			},
			Err(error) => return Err(io::Error::from(error).into()),
		};
		before(length)?;
		rustix::fs::setxattr(&to, name, &buffer[..length], XattrFlags::empty()).map_err(io::Error::from)?;
	}
	Ok(all)
}

fn descriptor_path(descriptor: BorrowedFd<'_>) -> PathBuf {
	format!("/proc/self/fd/{}", descriptor.as_raw_fd()).into()
}

fn has_attribute(path: &Path, attribute: &str) -> io::Result<bool> {
	// Without a buffer, the kernel says how long the value is.
	let mut none: [u8; 0] = [];
	match rustix::fs::getxattr(path, attribute, &mut none) {
		Ok(_) | Err(Errno::RANGE) => Ok(true),
		// None there, none possible on a link, or none on this file system.
		Err(Errno::NODATA | Errno::PERM | Errno::OPNOTSUPP) => Ok(false),
		Err(error) => Err(error.into()),
	}
}

fn open_file(folder: BorrowedFd<'_>, path: &Path, flags: OFlags) -> io::Result<File> {
	// Opening a pipe would wait for its other end.
	let flags = flags | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
	// Looked at first, because opening some devices does something.
	let follow = if flags.contains(OFlags::NOFOLLOW) {
		AtFlags::SYMLINK_NOFOLLOW
	} else {
		AtFlags::empty()
	};
	let regular = |found: Stat| match FileType::from_raw_mode(found.st_mode) {
		FileType::RegularFile => Ok(()),
		_ => Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")),
	};
	regular(rustix::fs::statat(folder, path, follow)?)?;
	let file = rustix::fs::openat(folder, path, flags, Mode::empty())?;
	regular(rustix::fs::fstat(&file)?)?;
	Ok(file.into())
}

fn read_up_to(file: File, limit: u64) -> io::Result<Vec<u8>> {
	let mut content = Vec::new();
	file.take(limit + 1).read_to_end(&mut content)?;
	if content.len() as u64 > limit {
		return Err(io::Error::new(
			io::ErrorKind::FileTooLarge,
			format!("longer than {limit} bytes"),
		));
	}
	Ok(content)
}

/// Open the regular file that `path` leads to, without waiting. For a file whose place is not
/// the question, only what it is.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
	open_file(CWD, path, OFlags::empty())
}

/// The content of the regular file that `path` leads to, if it is not longer than `limit`.
pub(crate) fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
	read_up_to(open_regular(path)?, limit)
}

/// [`read_file`] for text.
pub(crate) fn read_text(path: &Path, limit: u64) -> io::Result<String> {
	String::from_utf8(read_file(path, limit)?).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_known_file_systems_date_changes() {
		assert!(!Folder::open(Path::new("/proc")).unwrap().dates_changes());
	}
	use std::os::unix::fs::{PermissionsExt, symlink};

	fn name(name: &str) -> &OsStr {
		OsStr::new(name)
	}

	#[test]
	fn a_path_never_leaves_its_folder() {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path();
		std::fs::create_dir_all(root.join("console/a/b")).unwrap();
		std::fs::create_dir_all(root.join("outside/b")).unwrap();
		std::fs::write(root.join("outside/b/file"), "x").unwrap();
		symlink(root.join("outside"), root.join("console/link")).unwrap();
		symlink(root.join("outside/b/file"), root.join("console/file")).unwrap();
		let console = Folder::open(&root.join("console")).unwrap();
		assert!(console.walk(Path::new("a/b")).unwrap().is_some());
		assert!(console.walk(Path::new("link")).unwrap().is_none());
		assert!(console.walk(Path::new("link/b")).unwrap().is_none());
		assert!(console.make(Path::new("link/new")).is_err());
		for path in ["..", "a/../../outside", "/"] {
			assert!(console.walk(Path::new(path)).is_err() && console.make(Path::new(path)).is_err());
		}
		assert!(console.read(name("file"), 100).is_err());
		assert!(console.find(name("file")).unwrap().unwrap().is_link());
		console.write(name("file"), b"new", 0o600, true).unwrap();
		assert_eq!(console.read(name("file"), 100).unwrap().unwrap(), b"new");
		console.remove_all(name("link")).unwrap();
		assert_eq!(std::fs::read(root.join("outside/b/file")).unwrap(), b"x");
		assert_eq!(
			std::fs::read_dir(root.join("console")).unwrap().count(),
			2,
			"nothing is left over"
		);
	}

	#[test]
	fn only_files_with_an_end_are_read() {
		let folder = tempfile::tempdir().unwrap();
		let root = Folder::open(folder.path()).unwrap();
		std::fs::write(folder.path().join("file"), "12345").unwrap();
		assert_eq!(root.read(name("file"), 5).unwrap().unwrap(), b"12345");
		assert!(root.read(name("file"), 4).is_err());
		assert!(root.read(name("nothing"), 4).unwrap().is_none());
		rustix::fs::mknodat(&root, "pipe", FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
		symlink("/dev/zero", folder.path().join("zero")).unwrap();
		std::fs::create_dir(folder.path().join("folder")).unwrap();
		for special in ["pipe", "zero", "folder"] {
			assert!(root.read(name(special), 100).is_err(), "{special}");
			assert!(read_file(&folder.path().join(special), 100).is_err(), "{special}");
		}
		symlink("file", folder.path().join("link")).unwrap();
		assert_eq!(read_text(&folder.path().join("link"), 100).unwrap(), "12345");
	}

	#[test]
	fn everything_in_a_folder_is_removed() {
		let folder = tempfile::tempdir().unwrap();
		let locked = folder.path().join("tree/locked");
		std::fs::create_dir_all(locked.join("deeper")).unwrap();
		std::fs::write(locked.join("file"), "x").unwrap();
		std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
		Folder::open(folder.path()).unwrap().remove_all(name("tree")).unwrap();
		assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
	}
}
