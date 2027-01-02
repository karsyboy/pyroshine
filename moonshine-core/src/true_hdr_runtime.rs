//! NVIDIA's TrueHDR runtime: where the server finds it, and the copy that it
//! downloads from NVIDIA when the administrator asks for one.
//!
//! Pyroshine contains nothing of NVIDIA's. [`find`] says what the loader
//! (`true_hdr/vfx.rs`) uses: the library named by `MOONSHINE_TRUEHDR_LIBRARY`,
//! else the downloaded runtime. Web management downloads and removes that one
//! (`management/true_hdr.rs`).
//!
//! The downloaded runtime is in `truehdr/<version>/` beside `state.toml`. The
//! server makes it from a single file with a pinned address, size and SHA-256
//! (`pin.rs`), and of that only the files that the pin lists. Everything
//! happens in a folder with another name ([`PARTIAL`]), which gets its final
//! name once it is complete and on the disk. So a folder with that name is
//! complete, unless somebody changed it later: see [`Runtime::state`] and
//! [`Runtime::load`] for what notices that. This finds damage and mistakes. It
//! is no protection against other programs of the same user, which can change
//! the server's configuration as well.

mod archive;
mod download;
mod pin;
#[cfg(test)]
pub(crate) mod tests;

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};
use url::Url;

pub(crate) use self::download::download;
pub(crate) use self::pin::TERMS;

/// The library with the API that the loader calls.
pub(crate) const CORE_LIBRARY: &str = "nvvfx/libs/libVideoFX.so";

const ADMINISTRATOR_LIBRARY: &str = "MOONSHINE_TRUEHDR_LIBRARY";

/// Starts the names of folders that are not complete, or about to be deleted.
const PARTIAL: &str = ".partial-";
/// In a complete folder: what was installed.
const MANIFEST: &str = "pyroshine-runtime.json";
/// Left free on the disk.
const RESERVE: u64 = 256 << 20;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RuntimeError {
	#[error("{0}")]
	Network(String),
	#[error("NVIDIA's server answered {0} instead of sending the file.")]
	Status(u16),
	#[error("NVIDIA's server sent nothing for {0} seconds.")]
	Stalled(u64),
	#[error("NVIDIA's server did not send the file: {0}.")]
	Redirect(&'static str),
	#[error("This is not the file that Pyroshine expects: it has {got} bytes instead of {expected}.")]
	WrongSize { got: u64, expected: u64 },
	#[error("This is not the file that Pyroshine expects: its SHA-256 checksum is wrong. The download was deleted.")]
	WrongHash,
	#[error("The download cannot be unpacked: {0}.")]
	Archive(String),
	#[error("Not enough free disk space: {} MB are needed and {} MB are free.", .needed / 1_000_000, .free / 1_000_000)]
	NoSpace { needed: u64, free: u64 },
	#[error("Pyroshine cannot {what}: {error}.")]
	File { what: &'static str, error: io::Error },
	#[error(
		"A stream has used TrueHDR since Pyroshine started, so its files are still loaded. Restart Pyroshine first."
	)]
	InUse,
	#[error("The download was cancelled.")]
	Cancelled,
}

fn file_error(what: &'static str) -> impl Fn(io::Error) -> RuntimeError {
	move |error| RuntimeError::File { what, error }
}

/// A release of the runtime, and what of it is installed.
pub(crate) struct Pin {
	pub version: String,
	pub url: Url,
	/// Of the download.
	pub size: u64,
	pub sha256: String,
	/// In the order in which they are loaded.
	pub libraries: Vec<PinnedFile>,
	pub licenses: Vec<PinnedFile>,
}

pub(crate) struct PinnedFile {
	/// In the download, and below the installed folder.
	pub path: String,
	pub size: u64,
	pub sha256: String,
}

impl Pin {
	fn files(&self) -> impl Iterator<Item = &PinnedFile> {
		self.libraries.iter().chain(&self.licenses)
	}

	/// The size on the disk.
	pub(crate) fn installed_size(&self) -> u64 {
		self.files().map(|file| file.size).sum()
	}
}

/// What was installed. Its files must be those of the pin; only the times are new.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
	version: String,
	/// Of the download.
	sha256: String,
	files: Vec<InstalledFile>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct InstalledFile {
	path: String,
	size: u64,
	sha256: String,
	/// When the file last changed (ctime, in nanoseconds), which no program can set.
	changed: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum State {
	Missing,
	Complete,
	/// Something is there, but it is not what was installed.
	Damaged(String),
}

/// The folder for downloaded runtimes, and the release that belongs there.
pub(crate) struct Runtime {
	root: PathBuf,
	pub(crate) pin: Pin,
	/// Whether this process has loaded the libraries, or does so now. They then stay mapped.
	loaded: AtomicBool,
	/// Held while the libraries are loaded, and while the installed folder is replaced or removed.
	in_place: Mutex<()>,
}

/// A download that is not installed yet. Dropping it deletes its files.
pub(crate) struct Attempt {
	folder: tempfile::TempDir,
}

/// The server's own, beside its state. `None` without a home folder.
pub(crate) fn shared() -> Option<Arc<Runtime>> {
	static SHARED: LazyLock<Option<Arc<Runtime>>> = LazyLock::new(|| {
		let state = crate::state::state_path()?;
		let root = crate::durable::directory(&state).join("truehdr");
		Some(Arc::new(Runtime::new(root, pin::nvidia())))
	});
	SHARED.clone()
}

/// Whether NVIDIA has the runtime for this kind of computer.
pub(crate) const fn is_supported_here() -> bool {
	cfg!(all(target_os = "linux", target_arch = "x86_64"))
}

pub(crate) enum Library {
	/// Loaded alone: the administrator lets the loader find what it needs.
	Administrator(PathBuf),
	Downloaded(Arc<Runtime>),
}

/// The library that the administrator configured.
pub(crate) fn administrator_library() -> Option<PathBuf> {
	std::env::var_os(ADMINISTRATOR_LIBRARY)
		.filter(|path| !path.is_empty())
		.map(PathBuf::from)
}

/// The runtime to use, without loading it: `None` if there is none, and an error if
/// there is one that cannot be used. What the administrator configured comes first,
/// also if it cannot be used.
pub(crate) fn find() -> Option<Result<Library, String>> {
	choose(
		administrator_library(),
		shared().filter(|_| is_supported_here()),
		std::env::var_os("HOME").is_some_and(|home| !home.is_empty()),
	)
}

fn choose(
	administrator: Option<PathBuf>,
	downloaded: Option<Arc<Runtime>>,
	has_home: bool,
) -> Option<Result<Library, String>> {
	let found = match administrator {
		Some(path) => check_library_path(&path).map(|()| Library::Administrator(path)),
		None => {
			let runtime = downloaded?;
			match runtime.state() {
				State::Missing => return None,
				State::Complete => Ok(Library::Downloaded(runtime)),
				State::Damaged(reason) => Err(format!("The downloaded TrueHDR runtime is damaged: {reason}")),
			}
		},
	};
	Some(found.and_then(|library| {
		if has_home {
			Ok(library)
		} else {
			// This SDK aborts instead of returning an error when HOME is absent.
			Err("TrueHDR requires HOME for the server account".into())
		}
	}))
}

fn check_library_path(path: &Path) -> Result<(), String> {
	if !path.is_absolute() {
		return Err(format!("{ADMINISTRATOR_LIBRARY} must be an absolute path"));
	}
	let file = OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NONBLOCK)
		.open(path)
		.map_err(|error| format!("TrueHDR runtime is unreadable: {error}"))?;
	if !file.metadata().map_err(|error| error.to_string())?.is_file() {
		return Err(format!("{ADMINISTRATOR_LIBRARY} must name a library file"));
	}
	Ok(())
}

impl Runtime {
	pub(crate) fn new(root: PathBuf, pin: Pin) -> Self {
		Self {
			root,
			pin,
			loaded: AtomicBool::new(false),
			in_place: Mutex::new(()),
		}
	}

	/// Where the release is when it is installed.
	pub(crate) fn folder(&self) -> PathBuf {
		self.root.join(&self.pin.version)
	}

	/// Whether the libraries are loaded, or about to be.
	pub(crate) fn is_loaded(&self) -> bool {
		self.loaded.load(Ordering::Acquire)
	}

	/// The right to change the installed folder. Waits while its libraries are loaded, and is
	/// refused afterwards: the runtime opens more of its files when it starts on another GPU.
	fn change(&self) -> Result<MutexGuard<'_, ()>, RuntimeError> {
		let in_place = self.in_place.lock().unwrap_or_else(PoisonError::into_inner);
		if self.is_loaded() {
			return Err(RuntimeError::InUse);
		}
		Ok(in_place)
	}

	/// Whether the release is installed: its manifest lists the pinned files, and each is a
	/// regular file of its size. Reads only the manifest, so it can be asked at any time.
	pub(crate) fn state(&self) -> State {
		match self.check() {
			Ok(_) => State::Complete,
			Err(_) if !self.folder().exists() => State::Missing,
			Err(reason) => State::Damaged(reason),
		}
	}

	fn check(&self) -> Result<Manifest, String> {
		let folder = self.folder();
		let manifest = std::fs::read(folder.join(MANIFEST)).map_err(|error| format!("{MANIFEST}: {error}"))?;
		let manifest: Manifest = serde_json::from_slice(&manifest).map_err(|error| format!("{MANIFEST}: {error}"))?;
		let is_pinned = manifest.version == self.pin.version
			&& manifest.sha256 == self.pin.sha256
			&& manifest
				.files
				.iter()
				.map(|file| (&file.path, file.size, &file.sha256))
				.eq(self.pin.files().map(|file| (&file.path, file.size, &file.sha256)));
		if !is_pinned {
			return Err(format!("{MANIFEST} does not list the files of this release"));
		}
		for file in &manifest.files {
			let found = folder
				.join(&file.path)
				.symlink_metadata()
				.map_err(|error| format!("{}: {error}", file.path))?;
			if !found.is_file() || found.len() != file.size {
				return Err(format!("{} is not the installed file", file.path));
			}
		}
		Ok(manifest)
	}

	/// Check the installed files and have `open` load them from their folder. Besides what
	/// [`Self::state`] looks at, a file that changed in any way since it was installed must
	/// still have its pinned SHA-256. Once `open` succeeded, the folder stays as it is for
	/// as long as the process runs.
	pub(crate) fn load<T>(&self, open: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
		let _in_place = self.in_place.lock().unwrap_or_else(PoisonError::into_inner);
		let folder = self.folder();
		for file in self.check()?.files {
			let path = folder.join(&file.path);
			let unchanged = path
				.symlink_metadata()
				.is_ok_and(|found| changed(&found) == file.changed);
			if !unchanged && !hash(&path).is_ok_and(|hash| hash == file.sha256) {
				return Err(format!(
					"{} changed since it was installed. Remove the runtime in the web interface and download it again",
					file.path
				));
			}
		}
		self.loaded.store(true, Ordering::Release);
		open(&folder).inspect_err(|_| self.loaded.store(false, Ordering::Release))
	}

	/// Make room for a download: a file to write it to, in a folder that is deleted with the
	/// attempt. Deletes what earlier attempts left.
	pub(crate) fn begin(&self) -> Result<(Attempt, File), RuntimeError> {
		crate::durable::create_directories(&self.root).map_err(file_error("make the folder for TrueHDR"))?;
		std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700))
			.map_err(file_error("make the folder for TrueHDR private"))?;
		self.clean();
		let room =
			rustix::fs::statvfs(&self.root).map_err(|error| file_error("look at the free disk space")(error.into()))?;
		let needed = self.pin.size + self.pin.installed_size() + RESERVE;
		let free = room.f_bavail.saturating_mul(room.f_frsize);
		// Some file systems do not say how large they are.
		if room.f_blocks > 0 && free < needed {
			return Err(RuntimeError::NoSpace { needed, free });
		}
		let folder = tempfile::Builder::new()
			.prefix(PARTIAL)
			.permissions(std::fs::Permissions::from_mode(0o700))
			.tempdir_in(&self.root)
			.map_err(file_error("make a folder for the download"))?;
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(folder.path().join("download"))
			.map_err(file_error("make a file for the download"))?;
		Ok((Attempt { folder }, file))
	}

	/// Unpack the complete download and put it in place at once. `cancelled` is asked until then.
	pub(crate) fn install(
		&self,
		attempt: Attempt,
		download: File,
		cancelled: &dyn Fn() -> bool,
	) -> Result<(), RuntimeError> {
		let unpacked = attempt.folder.path().join("unpacked");
		DirBuilder::new()
			.mode(0o700)
			.create(&unpacked)
			.map_err(file_error("make a folder"))?;
		archive::unpack(download, &self.pin, &unpacked, cancelled)?;
		self.seal(&unpacked).map_err(file_error("save the unpacked files"))?;
		let _in_place = self.change()?;
		if cancelled() {
			return Err(RuntimeError::Cancelled);
		}
		let folder = self.folder();
		if folder.symlink_metadata().is_ok() {
			// One that is damaged. It goes with the attempt.
			std::fs::rename(&folder, attempt.folder.path().join("replaced"))
				.map_err(file_error("replace the damaged files"))?;
		}
		std::fs::rename(&unpacked, &folder)
			.and_then(|()| File::open(&self.root)?.sync_all())
			.map_err(file_error("put the files in place"))
	}

	/// Write the manifest of the files in `folder`, and have the disk keep their names.
	fn seal(&self, folder: &Path) -> io::Result<()> {
		let mut folders = std::collections::BTreeSet::from([folder.to_path_buf()]);
		let mut files = Vec::new();
		for file in self.pin.files() {
			let path = folder.join(&file.path);
			let above = path.ancestors().skip(1).take_while(|above| above.starts_with(folder));
			folders.extend(above.map(Path::to_path_buf));
			files.push(InstalledFile {
				path: file.path.clone(),
				size: file.size,
				sha256: file.sha256.clone(),
				changed: changed(&path.symlink_metadata()?),
			});
		}
		let manifest = Manifest {
			version: self.pin.version.clone(),
			sha256: self.pin.sha256.clone(),
			files,
		};
		let mut output = OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(folder.join(MANIFEST))?;
		output.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
		output.sync_all()?;
		for folder in folders {
			File::open(folder)?.sync_all()?;
		}
		Ok(())
	}

	/// Delete the installed release, unless this process has loaded it.
	pub(crate) fn remove(&self) -> Result<(), RuntimeError> {
		let _in_place = self.change()?;
		self.discard(&self.folder()).map_err(file_error("remove the files"))
	}

	/// Delete `folder` so that it is gone at once, also if that is interrupted.
	fn discard(&self, folder: &Path) -> io::Result<()> {
		let grave = tempfile::Builder::new().prefix(PARTIAL).tempdir_in(&self.root)?;
		match std::fs::rename(folder, grave.path().join("removed")) {
			Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
			result => result?,
		}
		File::open(&self.root)?.sync_all()?;
		grave.close()
	}

	/// Delete what interrupted attempts left, and releases that another version of Pyroshine
	/// installed. Call it only while no attempt runs.
	pub(crate) fn clean(&self) {
		for entry in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
			let name = entry.file_name();
			let path = entry.path();
			let is_partial = name.to_string_lossy().starts_with(PARTIAL);
			let is_other_release = name != *self.pin.version && path.join(MANIFEST).is_file();
			let result = if is_partial {
				std::fs::remove_dir_all(&path)
			} else if is_other_release {
				self.discard(&path)
			} else {
				continue;
			};
			match result {
				Ok(()) => tracing::info!("Deleted unused files of the TrueHDR runtime: {}", path.display()),
				Err(error) => tracing::warn!("Cannot delete {}: {error}", path.display()),
			}
		}
	}
}

fn changed(metadata: &std::fs::Metadata) -> i64 {
	metadata
		.ctime()
		.saturating_mul(1_000_000_000)
		.saturating_add(metadata.ctime_nsec())
}

fn hash(path: &Path) -> io::Result<String> {
	let mut file = OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW)
		.open(path)?;
	let mut hash = digest::Context::new(&digest::SHA256);
	let mut buffer = vec![0; 256 * 1024];
	loop {
		match io::Read::read(&mut file, &mut buffer)? {
			0 => return Ok(hex::encode(hash.finish())),
			read => hash.update(&buffer[..read]),
		}
	}
}
