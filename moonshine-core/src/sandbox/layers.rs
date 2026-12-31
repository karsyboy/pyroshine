//! Layered folders: a shared folder that an application can change without changing it.
//!
//! A layer is an overlay mount: the application reads the shared folder, and what it writes, replaces
//! or deletes goes to a folder of its own. Pyroshine makes the mount itself, in a user and mount
//! namespace of its own, and then becomes `bwrap` there:
//!
//! ```text
//! Pyroshine ── fork ── user + mount namespace A: the overlay mounts ── exec bwrap ── the sandbox
//! ```
//!
//! - bubblewrap makes such mounts only from version 0.11 on, and Ubuntu 24.04 has 0.9.
//! - A maps the user's own ID to itself and nothing else, so no helper with more privileges is
//!   needed. The kernel takes the capabilities of A away at the exec, because that ID is not root:
//!   `bwrap` runs as it does without layers, one user namespace deeper.
//! - The host never sees the mounts, and they go away with the last process of the sandbox.
//!
//! The mount is made on the layer's own folder, and `bwrap` binds that where the application sees it
//! (see `launcher/mounts.rs`). So the sandbox cannot reach the files under the mount either, which
//! must not change while it is mounted.
//!
//! Known limits of an overlay without root: `rename` of a folder that comes from the shared folder
//! fails with `EXDEV` (programs then copy and delete), and a hard link to a shared file copies it into
//! the own folder first.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

/// A shared folder with a folder of the application's own on top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerMount {
	/// The shared folder. It is never written.
	pub shared: PathBuf,
	/// What the application changes, adds or deletes. Made when it does not exist.
	pub own: PathBuf,
	/// A folder the kernel works in: on the file system of `own`, outside it. Made when it does not
	/// exist. The kernel leaves a folder without any permission in it (see [`remove_work_folder`]).
	pub work: PathBuf,
	/// Where the application sees the result.
	pub at: PathBuf,
}

/// Why the layers of a sandbox could not be mounted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LayerError {
	#[error("a layer needs absolute paths, not {0}")]
	Relative(PathBuf),
	#[error("the shared folder {0} does not exist")]
	SharedMissing(PathBuf),
	#[error("cannot create the folder {path}: {error}")]
	Create { path: PathBuf, error: io::Error },
	#[error("cannot open the folder {path}: {error}")]
	Open { path: PathBuf, error: io::Error },
	#[error("Linux does not allow a namespace for them (unprivileged user namespaces must be allowed): {0}")]
	Namespace(io::Error),
	#[error("Linux refused to layer {own} over {shared}: {error}{}", mount_hint(.error))]
	Mount {
		shared: PathBuf,
		own: PathBuf,
		error: io::Error,
	},
	#[error("{0}")]
	Other(io::Error),
}

/// What usually causes the kernel's answer to an overlay mount.
fn mount_hint(error: &io::Error) -> &'static str {
	match error.raw_os_error() {
		Some(libc::ENODEV) => ". The kernel has no overlay file system (the `overlay` module)",
		Some(libc::EPERM) => ". This needs Linux 5.11 or newer",
		Some(libc::EINVAL | libc::EXDEV | libc::EOPNOTSUPP) => {
			". The profile's folder must be on a Linux file system such as ext4, XFS or btrfs, and the shared folder on \
			 one that tells upper and lower case apart"
		},
		_ => "",
	}
}

/// The mounts of one launch, ready to be made between fork and exec.
pub(super) struct Layers {
	mounts: Vec<PreparedMount>,
	/// `/proc/self/uid_map` and `gid_map` of the namespace.
	uid_map: Vec<u8>,
	gid_map: Vec<u8>,
	/// The child tells here what failed: `exec` errors carry nothing but an error number.
	report: OwnedFd,
}

struct PreparedMount {
	shared: CString,
	own: CString,
	work: CString,
}

/// The parent's end of a launch with layers.
pub(super) struct LayerReport {
	read: OwnedFd,
	/// Closed before reading.
	write: OwnedFd,
	layers: Vec<LayerMount>,
}

/// Steps of [`Layers::enter`], as the child reports them.
const NAMESPACE: u8 = 1;
const OPEN_SHARED: u8 = 2;
const OPEN_OWN: u8 = 3;
const OPEN_WORK: u8 = 4;
const MOUNT: u8 = 5;

impl Layers {
	/// Create the missing folders, and prepare everything the child needs: it must not allocate.
	pub fn prepare(layers: &[LayerMount]) -> Result<(Self, LayerReport), LayerError> {
		let mounts = layers
			.iter()
			.map(|layer| {
				for path in [&layer.shared, &layer.own, &layer.work, &layer.at] {
					if !path.is_absolute() {
						return Err(LayerError::Relative(path.clone()));
					}
				}
				if !layer.shared.is_dir() {
					return Err(LayerError::SharedMissing(layer.shared.clone()));
				}
				for path in [&layer.own, &layer.work] {
					std::fs::create_dir_all(path).map_err(|error| LayerError::Create {
						path: path.clone(),
						error,
					})?;
				}
				Ok(PreparedMount {
					shared: cstring(&layer.shared)?,
					own: cstring(&layer.own)?,
					work: cstring(&layer.work)?,
				})
			})
			.collect::<Result<_, _>>()?;
		let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
			.map_err(|error| LayerError::Other(error.into()))?;
		// SAFETY: plain syscalls.
		let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
		let child_end = write.try_clone().map_err(LayerError::Other)?;
		Ok((
			Self {
				mounts,
				uid_map: format!("{uid} {uid} 1\n").into_bytes(),
				gid_map: format!("{gid} {gid} 1\n").into_bytes(),
				report: child_end,
			},
			LayerReport {
				read,
				write,
				layers: layers.to_vec(),
			},
		))
	}

	/// Enter the namespace and make the mounts. For the child, between fork and exec: only
	/// async-signal-safe calls, and nothing allocates.
	pub fn enter(&self) -> io::Result<()> {
		self.enter_namespace()
			.inspect_err(|error| self.tell(NAMESPACE, 0, error))?;
		for (index, mount) in self.mounts.iter().enumerate() {
			// By descriptor, so that no path needs the mount options' escapes for `,` and `:` or can
			// exceed their length. Opened here, because the kernel wants folders of this namespace.
			// The application's own folders are no links, which could lead to files that are not its.
			let open = |path: &CString, flags: libc::c_int, step: u8| {
				open_folder(path, flags).inspect_err(|error| self.tell(step, index as u8, error))
			};
			let shared = open(&mount.shared, 0, OPEN_SHARED)?;
			let own = open(&mount.own, libc::O_NOFOLLOW, OPEN_OWN)?;
			let work = open(&mount.work, libc::O_NOFOLLOW, OPEN_WORK)?;
			let mut options = Text::default();
			options.push(b"userxattr,lowerdir=/proc/self/fd/");
			options.push_number(shared.as_raw_fd());
			options.push(b",upperdir=/proc/self/fd/");
			options.push_number(own.as_raw_fd());
			options.push(b",workdir=/proc/self/fd/");
			options.push_number(work.as_raw_fd());
			options.push(b"\0");
			// SAFETY: NUL-terminated strings that outlive the call.
			check(unsafe {
				libc::mount(
					c"overlay".as_ptr(),
					mount.own.as_ptr(),
					c"overlay".as_ptr(),
					0,
					options.bytes.as_ptr().cast(),
				)
			})
			.inspect_err(|error| self.tell(MOUNT, index as u8, error))?;
		}
		Ok(())
	}

	fn enter_namespace(&self) -> io::Result<()> {
		// The mounts of a namespace in a new user namespace receive the host's mounts and unmounts,
		// and send none back.
		// SAFETY: plain syscall. A forked child has one thread, as a new user namespace requires.
		check(unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) })?;
		write_file(c"/proc/self/setgroups", b"deny")?;
		write_file(c"/proc/self/uid_map", &self.uid_map)?;
		write_file(c"/proc/self/gid_map", &self.gid_map)
	}

	fn tell(&self, step: u8, layer: u8, error: &io::Error) {
		let mut message = [step, layer, 0, 0, 0, 0];
		message[2..].copy_from_slice(&error.raw_os_error().unwrap_or(0).to_ne_bytes());
		// SAFETY: a valid buffer and fd.
		unsafe { libc::write(self.report.as_raw_fd(), message.as_ptr().cast(), message.len()) };
	}
}

impl LayerReport {
	/// Why the child did not start, if a layer is the reason. The child's [`Layers`] must be dropped.
	pub fn failure(self) -> Option<LayerError> {
		drop(self.write);
		let mut message = [0u8; 6];
		if rustix::io::read(&self.read, &mut message) != Ok(message.len()) {
			return None;
		}
		let error = io::Error::from_raw_os_error(i32::from_ne_bytes(message[2..].try_into().ok()?));
		let Some(layer) = self.layers.get(usize::from(message[1])) else {
			return Some(LayerError::Other(error));
		};
		let open = |path: &PathBuf, error| LayerError::Open {
			path: path.clone(),
			error,
		};
		Some(match message[0] {
			NAMESPACE => LayerError::Namespace(error),
			OPEN_SHARED => open(&layer.shared, error),
			OPEN_OWN => open(&layer.own, error),
			OPEN_WORK => open(&layer.work, error),
			_ => LayerError::Mount {
				shared: layer.shared.clone(),
				own: layer.own.clone(),
				error,
			},
		})
	}
}

/// Text built without allocating, for the child between fork and exec.
struct Text {
	bytes: [u8; 160],
	length: usize,
}

impl Default for Text {
	fn default() -> Self {
		Self {
			bytes: [0; 160],
			length: 0,
		}
	}
}

impl Text {
	fn push(&mut self, bytes: &[u8]) {
		for &byte in bytes {
			if let Some(place) = self.bytes.get_mut(self.length) {
				*place = byte;
				self.length += 1;
			}
		}
	}

	fn push_number(&mut self, number: RawFd) {
		let mut digits = [0u8; 10];
		let mut rest = number.unsigned_abs();
		let mut first = digits.len();
		loop {
			first -= 1;
			digits[first] = b'0' + (rest % 10) as u8;
			rest /= 10;
			if rest == 0 {
				break;
			}
		}
		self.push(&digits[first..]);
	}
}

fn cstring(path: &Path) -> Result<CString, LayerError> {
	CString::new(path.as_os_str().as_bytes()).map_err(|_| LayerError::Open {
		path: path.to_path_buf(),
		error: io::ErrorKind::InvalidInput.into(),
	})
}

fn check(result: libc::c_int) -> io::Result<()> {
	if result < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

fn open_folder(path: &CString, flags: libc::c_int) -> io::Result<OwnedFd> {
	let flags = flags | libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
	// SAFETY: a valid path.
	let fd = unsafe { libc::open(path.as_ptr(), flags) };
	check(fd)?;
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn write_file(path: &std::ffi::CStr, content: &[u8]) -> io::Result<()> {
	// SAFETY: a valid path, then a valid buffer. The fd is closed once.
	unsafe {
		let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
		check(fd)?;
		let fd = OwnedFd::from_raw_fd(fd);
		if libc::write(fd.as_raw_fd(), content.as_ptr().cast(), content.len()) < 0 {
			return Err(io::Error::last_os_error());
		}
	}
	Ok(())
}

/// What keeps this computer from layering folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obstacle {
	/// The folder cannot be written.
	Folder,
	/// The file system that the folder is on.
	FileSystem,
	/// Linux allows no namespace, for example because of AppArmor.
	Permission,
	/// Linux is too old or was built without the overlay file system.
	Kernel,
	Other,
}

/// Why folders cannot be layered.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct Unsupported {
	pub obstacle: Obstacle,
	/// For somebody who knows Linux.
	pub detail: String,
}

impl Unsupported {
	fn new(obstacle: Obstacle, detail: String) -> Self {
		Self { obstacle, detail }
	}
}

impl LayerError {
	fn obstacle(&self) -> Obstacle {
		match self {
			Self::Create { .. } | Self::Open { .. } => Obstacle::Folder,
			Self::Namespace(_) => Obstacle::Permission,
			Self::Mount { error, .. } => match error.raw_os_error() {
				Some(libc::ENODEV | libc::EPERM) => Obstacle::Kernel,
				Some(libc::EINVAL | libc::EXDEV | libc::EOPNOTSUPP) => Obstacle::FileSystem,
				_ => Obstacle::Other,
			},
			Self::Relative(_) | Self::SharedMissing(_) | Self::Other(_) => Obstacle::Other,
		}
	}
}

/// Whether this computer can layer folders for an application, and the reason when it cannot. Tried
/// once, in Pyroshine's data folder, where the profiles are. Blocking.
pub fn supported() -> Result<(), String> {
	static RESULT: OnceLock<Result<(), String>> = OnceLock::new();
	RESULT
		.get_or_init(|| {
			let dir = dirs::data_dir()
				.ok_or_else(|| "Cannot find the data folder ($XDG_DATA_HOME or ~/.local/share).".to_string())?
				.join("moonshine");
			std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
			supported_in(&dir).map_err(|e| e.detail)
		})
		.clone()
}

/// The name of the folder that [`supported_in`] tries a layer in begins with this.
const PROBE_PREFIX: &str = ".layer-test-";

/// A test folder older than this is from a Pyroshine that was stopped during the test.
const PROBE_LEFTOVER_AGE: Duration = Duration::from_secs(600);

/// Removes the folders that an interrupted [`supported_in`] left in `dir`. The kernel's work
/// folder in them has no permissions, so nothing else can delete them. A link with such a name is
/// left alone, and so is a folder that another test may still be using.
fn remove_old_tests(dir: &Path, older_than: Duration) {
	let Ok(entries) = std::fs::read_dir(dir) else { return };
	for entry in entries.filter_map(Result::ok) {
		let old = || {
			let metadata = entry.metadata().ok()?;
			let age = metadata.modified().ok()?.elapsed().ok()?;
			Some(metadata.is_dir() && age >= older_than)
		};
		if entry.file_name().to_string_lossy().starts_with(PROBE_PREFIX) && old() == Some(true) {
			let _ = remove_work_folder(&entry.path());
		}
	}
}

/// Whether a folder in `dir` can be layered: mounts one, and changes and deletes a shared file
/// through it. Blocking.
pub fn supported_in(dir: &Path) -> Result<(), Unsupported> {
	let unusable = |detail| Unsupported::new(Obstacle::Folder, detail);
	remove_old_tests(dir, PROBE_LEFTOVER_AGE);
	let folder = tempfile::Builder::new()
		.prefix(PROBE_PREFIX)
		.tempdir_in(dir)
		.map_err(|e| unusable(format!("Cannot create a folder in {}: {e}", dir.display())))?;
	let path = |name: &str| folder.path().join(name);
	let layer = LayerMount {
		shared: path("shared"),
		own: path("own"),
		work: path("work"),
		at: path("own"),
	};
	let result = try_layer(&layer);
	remove_work_folder(&layer.work).map_err(|e| unusable(format!("Cannot remove {}: {e}", layer.work.display())))?;
	result
}

fn try_layer(layer: &LayerMount) -> Result<(), Unsupported> {
	let files = || -> io::Result<()> {
		std::fs::create_dir(&layer.shared)?;
		std::fs::write(layer.shared.join("changed"), "shared")?;
		std::fs::write(layer.shared.join("deleted"), "shared")
	};
	files().map_err(|e| {
		Unsupported::new(
			Obstacle::Folder,
			format!("Cannot write to {}: {e}", layer.shared.display()),
		)
	})?;
	let output = run_in(layer, "echo own >> changed && rm deleted")
		.map_err(|e| Unsupported::new(e.obstacle(), format!("Folders cannot be layered: {e}.")))?;
	let untouched = || {
		["changed", "deleted"]
			.iter()
			.all(|name| std::fs::read(layer.shared.join(name)).is_ok_and(|content| content == b"shared"))
	};
	if !output.status.success() || !untouched() || !layer.own.join("changed").is_file() {
		let error = String::from_utf8_lossy(&output.stderr);
		return Err(Unsupported::new(
			Obstacle::FileSystem,
			format!(
				"Folders can be layered, but a shared file cannot be changed or deleted: {}",
				error.trim()
			),
		));
	}
	Ok(())
}

/// Run a shell script in the mounted layer. Blocking.
pub(crate) fn run_in(layer: &LayerMount, script: &str) -> Result<std::process::Output, LayerError> {
	let (layers, report) = Layers::prepare(std::slice::from_ref(layer))?;
	let mut command = std::process::Command::new("/bin/sh");
	command
		.args(["-c", &format!("cd \"$1\" && {script}"), "sh"])
		.arg(&layer.own)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	// SAFETY: `enter` makes only async-signal-safe calls.
	unsafe { command.pre_exec(move || layers.enter()) };
	let output = command.output();
	drop(command);
	output.map_err(|e| report.failure().unwrap_or(LayerError::Other(e)))
}

/// Delete a layer's work folder. The kernel leaves a folder without any permission in it, which stops
/// an ordinary delete. A folder that does not exist is fine. Blocking.
pub fn remove_work_folder(work: &Path) -> io::Result<()> {
	super::profiles::make_folders_writable(work);
	match std::fs::remove_dir_all(work) {
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
		result => result,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_test_folder_from_an_interrupted_test_is_removed() {
		use std::os::unix::fs::PermissionsExt;
		let root = tempfile::tempdir().unwrap();
		let target = root.path().join("target");
		std::fs::create_dir_all(target.join("kept")).unwrap();
		let left = root.path().join(".layer-test-left");
		// As the kernel leaves it: a work folder without permissions.
		std::fs::create_dir_all(left.join("work/work")).unwrap();
		std::fs::set_permissions(left.join("work/work"), std::fs::Permissions::from_mode(0o000)).unwrap();
		std::os::unix::fs::symlink(&target, root.path().join(".layer-test-link")).unwrap();
		std::fs::create_dir(root.path().join("other")).unwrap();

		remove_old_tests(root.path(), Duration::from_secs(3600));
		assert!(left.exists(), "a test that may still run is left alone");

		remove_old_tests(root.path(), Duration::ZERO);
		assert!(!left.exists());
		assert!(target.join("kept").exists(), "a link is not followed");
		assert!(root.path().join(".layer-test-link").is_symlink());
		assert!(root.path().join("other").exists());
	}

	fn layer(root: &Path) -> LayerMount {
		LayerMount {
			shared: root.join("shared"),
			own: root.join("own"),
			work: root.join("work"),
			at: root.join("own"),
		}
	}

	#[test]
	fn the_folders_of_a_layer_are_checked_and_made() {
		let root = tempfile::tempdir().unwrap();
		let mut layer = layer(root.path());
		let prepare = |layer: &LayerMount| Layers::prepare(std::slice::from_ref(layer)).map(|_| ());
		assert!(matches!(prepare(&layer), Err(LayerError::SharedMissing(_))));
		assert!(!layer.own.exists());
		std::fs::create_dir(&layer.shared).unwrap();
		prepare(&layer).unwrap();
		assert!(layer.own.is_dir() && layer.work.is_dir());
		layer.at = "common".into();
		assert!(matches!(prepare(&layer), Err(LayerError::Relative(_))));
	}

	#[test]
	fn a_launch_that_fails_elsewhere_blames_no_layer() {
		let root = tempfile::tempdir().unwrap();
		let layer = layer(root.path());
		std::fs::create_dir(&layer.shared).unwrap();
		let (layers, report) = Layers::prepare(std::slice::from_ref(&layer)).unwrap();
		drop(layers);
		assert!(report.failure().is_none());

		let (layers, report) = Layers::prepare(std::slice::from_ref(&layer)).unwrap();
		layers.tell(MOUNT, 0, &io::Error::from_raw_os_error(libc::ENODEV));
		drop(layers);
		let error = report.failure().unwrap().to_string();
		assert!(error.contains(layer.shared.to_str().unwrap()), "{error}");
		assert!(error.contains("no overlay file system"), "{error}");
	}

	#[test]
	fn numbers_are_written_without_allocating() {
		let mut text = Text::default();
		for number in [0, 7, 1024, i32::MAX] {
			text.push_number(number);
			text.push(b",");
		}
		assert_eq!(&text.bytes[..text.length], b"0,7,1024,2147483647,");
	}

	#[test]
	fn a_work_folder_can_be_removed_as_the_kernel_leaves_it() {
		use std::os::unix::fs::PermissionsExt;
		let root = tempfile::tempdir().unwrap();
		let work = root.path().join("work");
		std::fs::create_dir_all(work.join("work")).unwrap();
		std::fs::set_permissions(work.join("work"), std::fs::Permissions::from_mode(0o000)).unwrap();
		remove_work_folder(&work).unwrap();
		assert!(!work.exists());
		remove_work_folder(&work).unwrap();
	}

	#[test]
	#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
	fn this_computer_can_layer_folders() {
		assert!(std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some());
		let root = tempfile::tempdir().unwrap();
		supported_in(root.path()).unwrap();
		assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0, "it leaves nothing");
	}
}
