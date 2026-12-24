//! A folder that clients reach, and what is in it. No path leaves it.
//!
//! The kernel resolves every path from the folder's descriptor (`openat2` with
//! `RESOLVE_BENEATH` and `RESOLVE_NO_SYMLINKS`), so neither `..`, an absolute path
//! nor a link leads out of it, and nobody can swap a directory for a link between
//! a check and its use. Whatever follows works on descriptors, not on paths.
//!
//! Names that start with a dot do not exist for clients. A shared home folder
//! then does not give away keys and passwords.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, SystemTime};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::io::Errno;

/// The longest name on Linux file systems, in bytes.
const MAX_NAME: usize = 255;
const MAX_DEPTH: usize = 64;
/// The most of a directory that a client is told, in entries and in bytes of names.
const MAX_ENTRIES: usize = 10_000;
const MAX_NAMES: usize = 2 * 1024 * 1024;
/// A file while it arrives: hidden, with a random name between the two.
const PART: (&str, &str) = (".pyroshine-", ".part");
/// Nothing arrives for this long, so what is left is of a server that was killed.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

/// One name of a file or directory that clients may use.
pub(super) fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= MAX_NAME
		&& !name.starts_with('.')
		&& !name.contains('/')
		&& !name.chars().any(|c| {
			// Those that turn the writing around make a name look like another.
			c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
		})
}

/// A path within a folder; empty for the folder itself.
pub(super) fn valid_path(path: &str) -> bool {
	path.is_empty() || (path.split('/').count() <= MAX_DEPTH && path.split('/').all(valid_name))
}

pub(super) struct Entry {
	pub name: String,
	pub directory: bool,
	pub size: u64,
	pub modified_unix_ms: u64,
}

pub(super) struct Folder(OwnedFd);

impl Folder {
	/// The folder that the user configured, wherever that leads.
	pub(super) fn open(path: &Path) -> io::Result<Self> {
		let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
		Ok(Self(rustix::fs::open(path, flags, Mode::empty())?))
	}

	/// `path` must be a [`valid_path`].
	fn resolve(&self, path: &str, flags: OFlags) -> io::Result<OwnedFd> {
		if !valid_path(path) {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let path = if path.is_empty() { "." } else { path };
		let how = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
		// The kernel asks to try again when something was renamed meanwhile.
		for _ in 0..8 {
			match rustix::fs::openat2(&self.0, path, flags | OFlags::CLOEXEC, Mode::empty(), how) {
				Err(Errno::AGAIN | Errno::INTR) => {},
				result => return Ok(result?),
			}
		}
		Err(Errno::AGAIN.into())
	}

	pub(super) fn directory(&self, path: &str) -> io::Result<Directory> {
		self.resolve(path, OFlags::RDONLY | OFlags::DIRECTORY).map(Directory)
	}

	/// A plain file, to read.
	pub(super) fn file(&self, path: &str) -> io::Result<File> {
		// Opening a pipe or a device could already do something, so look first.
		let found = self.resolve(path, OFlags::PATH | OFlags::NOFOLLOW)?;
		if !FileType::from_raw_mode(rustix::fs::fstat(&found)?.st_mode).is_file() {
			return Err(io::ErrorKind::NotFound.into());
		}
		File::open(format!("/proc/self/fd/{}", found.as_raw_fd()))
	}
}

pub(super) struct Directory(OwnedFd);

impl Directory {
	/// Plain files and directories, by name.
	pub(super) fn entries(&self) -> io::Result<Vec<Entry>> {
		let mut entries = Vec::new();
		let mut names = 0;
		for entry in rustix::fs::Dir::read_from(&self.0)? {
			let entry = entry?;
			let Some(name) = entry.file_name().to_str().ok().filter(|name| valid_name(name)) else {
				continue;
			};
			// It may be gone by now.
			let Ok(stat) = rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) else {
				continue;
			};
			let kind = FileType::from_raw_mode(stat.st_mode);
			if !kind.is_file() && !kind.is_dir() {
				continue;
			}
			names += name.len();
			if entries.len() == MAX_ENTRIES || names > MAX_NAMES {
				tracing::info!(shown = entries.len(), "A client is told only a part of a large folder");
				break;
			}
			let seconds = u64::try_from(stat.st_mtime).unwrap_or(0);
			entries.push(Entry {
				name: name.to_owned(),
				directory: kind.is_dir(),
				size: if kind.is_file() { stat.st_size.max(0) as u64 } else { 0 },
				modified_unix_ms: seconds * 1000 + stat.st_mtime_nsec / 1_000_000,
			});
		}
		entries.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(entries)
	}

	/// What the user may still write here.
	pub(super) fn free_bytes(&self) -> io::Result<u64> {
		let volume = rustix::fs::fstatvfs(&self.0)?;
		Ok(volume.f_bavail.saturating_mul(volume.f_frsize))
	}

	/// A new file, which becomes one of the directory's only with
	/// [`Part::publish`].
	pub(super) fn part(self) -> io::Result<(Part, File)> {
		self.remove_abandoned();
		let mut random = [0; 16];
		aws_lc_rs::rand::fill(&mut random).map_err(|_| io::Error::other("no random numbers"))?;
		let name = format!("{}{}{}", PART.0, hex::encode(random), PART.1);
		let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
		// Only for the user, and nothing that can be started.
		let file = rustix::fs::openat(&self.0, name.as_str(), flags, Mode::RUSR | Mode::WUSR)?;
		let part = Part {
			directory: self,
			name: Some(name),
		};
		Ok((part, file.into()))
	}

	fn remove_abandoned(&self) {
		let Ok(entries) = rustix::fs::Dir::read_from(&self.0) else {
			return;
		};
		let now = SystemTime::now()
			.duration_since(SystemTime::UNIX_EPOCH)
			.unwrap_or_default();
		for entry in entries.flatten().take(MAX_ENTRIES) {
			let name = entry.file_name();
			let is_part = name
				.to_str()
				.is_ok_and(|name| name.starts_with(PART.0) && name.ends_with(PART.1));
			if !is_part {
				continue;
			}
			let abandoned = rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
				let modified = Duration::from_secs(u64::try_from(stat.st_mtime).unwrap_or(0));
				FileType::from_raw_mode(stat.st_mode).is_file() && now.saturating_sub(modified) > ABANDONED
			});
			if abandoned {
				let _ = rustix::fs::unlinkat(&self.0, name, AtFlags::empty());
			}
		}
	}
}

/// A file that is not complete yet. Dropping it removes it.
pub(super) struct Part {
	directory: Directory,
	name: Option<String>,
}

impl Part {
	/// Give the complete file its name, or with one that is taken, the first free
	/// one with a number. Never replaces a file. Returns the name.
	pub(super) fn publish(mut self, name: &str) -> io::Result<String> {
		if !valid_name(name) {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let part = self.name.clone().ok_or(io::ErrorKind::NotFound)?;
		for number in 1..=1000 {
			let candidate = numbered(name, number);
			match self.rename(&part, &candidate) {
				Ok(()) => {
					self.name = None;
					// The file is complete either way.
					let _ = rustix::fs::fsync(&self.directory.0);
					return Ok(candidate);
				},
				Err(Errno::EXIST) => {},
				Err(error) => return Err(error.into()),
			}
		}
		Err(io::ErrorKind::AlreadyExists.into())
	}

	fn rename(&self, part: &str, name: &str) -> Result<(), Errno> {
		let directory = &self.directory.0;
		match rustix::fs::renameat_with(directory, part, directory, name, RenameFlags::NOREPLACE) {
			// The file system does not know that. Reserve the name first: what is
			// replaced then is this host's own empty file.
			Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
				let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
				rustix::fs::openat(directory, name, flags, Mode::RUSR | Mode::WUSR)?;
				rustix::fs::renameat(directory, part, directory, name)
			},
			result => result,
		}
	}
}

impl Drop for Part {
	fn drop(&mut self) {
		if let Some(name) = self.name.take() {
			let _ = rustix::fs::unlinkat(&self.directory.0, name.as_str(), AtFlags::empty());
		}
	}
}

/// `name`, with ` (n)` before its extension for a `number` above 1.
fn numbered(name: &str, number: u32) -> String {
	if number <= 1 {
		return name.to_owned();
	}
	match name.rsplit_once('.') {
		Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({number}).{extension}"),
		_ => format!("{name} ({number})"),
	}
}

#[cfg(test)]
mod tests {
	use std::io::{Read, Write};
	use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

	use super::*;

	/// A folder with a file and a directory, beside a secret.
	fn shared() -> (tempfile::TempDir, Folder) {
		let directory = tempfile::tempdir().unwrap();
		let root = directory.path().join("shared");
		std::fs::create_dir_all(root.join("sub")).unwrap();
		std::fs::write(root.join("sub/a.txt"), "a").unwrap();
		std::fs::write(root.join("b.txt"), "bb").unwrap();
		std::fs::write(directory.path().join("secret"), "secret").unwrap();
		let folder = Folder::open(&root).unwrap();
		(directory, folder)
	}

	fn read(folder: &Folder, path: &str) -> io::Result<String> {
		let mut text = String::new();
		folder.file(path)?.read_to_string(&mut text)?;
		Ok(text)
	}

	#[test]
	fn names_are_plain() {
		for name in ["photo.jpg", "a b (2).txt", "ä", "a..b", "-rf"] {
			assert!(valid_name(name), "{name}");
		}
		let long = "x".repeat(256);
		for name in [
			"",
			".",
			"..",
			".ssh",
			"a/b",
			"/a",
			"a\nb",
			"a\0b",
			"\u{202e}gpj.exe",
			&long,
		] {
			assert!(!valid_name(name), "{name:?}");
			assert!(name == "a/b" || !valid_path(&format!("a/{name}")), "{name:?}");
		}
		assert!(valid_path("") && valid_path("a/b.txt"));
		for path in ["/a", "a//b", "a/", "../a", "a/../b", "a/./b", ".config/x"] {
			assert!(!valid_path(path), "{path}");
		}
		assert!(!valid_path(&vec!["a"; MAX_DEPTH + 1].join("/")));
	}

	#[test]
	fn no_path_leaves_the_folder() {
		let (directory, folder) = shared();
		let root = directory.path().join("shared");
		assert_eq!(read(&folder, "sub/a.txt").unwrap(), "a");
		let secret = directory.path().join("secret");
		symlink(&secret, root.join("link.txt")).unwrap();
		symlink(directory.path(), root.join("out")).unwrap();
		symlink("../..", root.join("sub/up")).unwrap();
		symlink("b.txt", root.join("inside")).unwrap();
		symlink("/proc/self/root", root.join("magic")).unwrap();
		let absolute = secret.to_str().unwrap();
		for path in [
			"../secret",
			"sub/../../secret",
			absolute,
			"link.txt",
			"out/secret",
			"sub/up/secret",
			"inside",
			"magic/etc/passwd",
			"missing",
			"b.txt/x",
			"sub",
		] {
			assert!(read(&folder, path).is_err(), "{path}");
		}
		for path in ["out", "sub/up", "..", "/", "magic", "b.txt"] {
			assert!(folder.directory(path).is_err(), "{path}");
		}
		// Even for names that got past the first check.
		for path in ["../secret", absolute, "out/secret", "link.txt"] {
			let how = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
			let found = rustix::fs::openat2(&folder.0, path, OFlags::PATH, Mode::empty(), how);
			assert!(found.is_err(), "{path}");
		}
	}

	/// Somebody swaps a directory for a link out of the folder, again and again.
	#[test]
	fn a_race_does_not_leave_the_folder_either() {
		let (directory, folder) = shared();
		let root = directory.path().join("shared");
		let outside = directory.path().join("outside");
		std::fs::create_dir(&outside).unwrap();
		std::fs::write(outside.join("a.txt"), "secret").unwrap();
		symlink(&outside, root.join("trap")).unwrap();
		let stop = std::sync::atomic::AtomicBool::new(false);
		std::thread::scope(|scope| {
			scope.spawn(|| {
				let (sub, trap) = (root.join("sub"), root.join("trap"));
				while !stop.load(std::sync::atomic::Ordering::Relaxed) {
					let swap = RenameFlags::EXCHANGE;
					rustix::fs::renameat_with(rustix::fs::CWD, &sub, rustix::fs::CWD, &trap, swap).unwrap();
				}
			});
			let mut inside = 0;
			for _ in 0..5000 {
				if let Ok(text) = read(&folder, "sub/a.txt") {
					assert_eq!(text, "a");
					inside += 1;
				}
			}
			stop.store(true, std::sync::atomic::Ordering::Relaxed);
			assert!(inside > 0, "the test hit both");
		});
	}

	#[test]
	fn only_plain_files_and_directories_are_shown() {
		let (directory, folder) = shared();
		let root = directory.path().join("shared");
		symlink("b.txt", root.join("link")).unwrap();
		std::fs::write(root.join(".hidden"), "x").unwrap();
		std::fs::create_dir(root.join(".ssh")).unwrap();
		std::fs::write(root.join(".ssh/id"), "key").unwrap();
		let pipe = root.join("pipe");
		rustix::fs::mknodat(rustix::fs::CWD, &pipe, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
		let entries = folder.directory("").unwrap().entries().unwrap();
		let seen: Vec<_> = entries
			.iter()
			.map(|entry| (entry.name.as_str(), entry.directory, entry.size))
			.collect();
		assert_eq!(seen, [("b.txt", false, 2), ("sub", true, 0)]);
		assert!(entries[0].modified_unix_ms > 1_600_000_000_000);
		// Does not wait for somebody to write into the pipe.
		assert!(read(&folder, "pipe").is_err());
		assert!(read(&folder, ".ssh/id").is_err());
	}

	#[test]
	fn a_file_appears_complete_and_replaces_nothing() {
		let (directory, folder) = shared();
		let root = directory.path().join("shared");
		let send = |name: &str, text: &str| {
			let (part, mut file) = folder.directory("").unwrap().part().unwrap();
			file.write_all(text.as_bytes()).unwrap();
			let shown = folder.directory("").unwrap().entries().unwrap();
			assert!(shown.iter().all(|entry| !entry.name.contains("part")));
			part.publish(name)
		};
		assert_eq!(send("b.txt", "new").unwrap(), "b (2).txt");
		assert_eq!(send("b.txt", "newer").unwrap(), "b (3).txt");
		assert_eq!(send("sub", "x").unwrap(), "sub (2)");
		assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "bb");
		assert_eq!(std::fs::read_to_string(root.join("b (2).txt")).unwrap(), "new");
		// A link that waits for its target is a taken name, too.
		symlink(directory.path().join("target"), root.join("trap")).unwrap();
		assert_eq!(send("trap", "x").unwrap(), "trap (2)");
		assert!(!directory.path().join("target").exists());
		let metadata = std::fs::metadata(root.join("b (2).txt")).unwrap();
		assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
		assert_eq!(metadata.nlink(), 1);
		for name in ["../x", ".bashrc", "", "a/b"] {
			assert!(send(name, "x").is_err(), "{name}");
		}
		// Nothing is left of those.
		let names = std::fs::read_dir(&root)
			.unwrap()
			.map(|entry| entry.unwrap().file_name());
		assert!(names.into_iter().all(|name| !name.to_str().unwrap().starts_with('.')));
	}

	#[test]
	fn what_a_killed_server_left_goes_after_a_day() {
		let (directory, folder) = shared();
		let root = directory.path().join("shared");
		let (old, new) = (root.join(".pyroshine-1.part"), root.join(".pyroshine-2.part"));
		for file in [&old, &new] {
			std::fs::write(file, "x").unwrap();
		}
		let past = SystemTime::now() - ABANDONED * 2;
		File::options()
			.write(true)
			.open(&old)
			.unwrap()
			.set_modified(past)
			.unwrap();
		drop(folder.directory("").unwrap().part().unwrap());
		assert!(!old.exists() && new.exists());
	}

	#[test]
	fn a_number_goes_before_the_extension() {
		assert_eq!(numbered("photo.jpg", 1), "photo.jpg");
		assert_eq!(numbered("photo.jpg", 2), "photo (2).jpg");
		assert_eq!(numbered("archive.tar.gz", 3), "archive.tar (3).gz");
		assert_eq!(numbered("README", 2), "README (2)");
	}
}
