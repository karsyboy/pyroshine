//! Copies a console: a new one with the same settings, home folder and layers.
//!
//! The copy is made out of sight, in folders that have the name of something to delete from the
//! start ([`REMOVED`]), so that whatever interrupts it leaves nothing that anybody sees, and
//! the next start of Pyroshine deletes the rest. Only when it is complete does it become a
//! console, in steps that the next start goes on with or takes back ([`Consoles::settle_copies`]).
//!
//! Programs in the console wrote these files, so they are read by the rules of [`crate::untrusted`],
//! and nothing is written outside of the new folders whatever is in the old ones: links are copied
//! as links, and pipes, sockets and devices are left out and counted.
//!
//! It takes a while, and gives way ([`Copying`]): it waits while a session runs anywhere, and a launch
//! in the console that is copied stops it.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use rustix::fs::SeekFrom;
use rustix::io::Errno;
use tokio::sync::watch;

use super::files::{self, REMOVED, Removed};
use super::layer::named;
use super::sync::{ConsoleFolders, WORK, WORK_IN_HOME};
use super::{ConsoleError, ConsoleSettings, Consoles, LAYERS, SYNC_RECORD, now, validate_id};
use crate::untrusted::{DEEPEST, Folder, Found, LONGEST_ATTRIBUTE, finish_file_like};

/// Beside the home folders: the complete home of a new console that is not in the list yet, by its id.
const COPIED_HOME: &str = ".pyroshine-copied-";
/// How much of a file is copied at a time.
const CHUNK: usize = 1 << 20;
/// How many files with several names are remembered while the space is counted. The names of others
/// count one by one.
const MOST_LINKED: usize = 1_000_000;
/// The deepest folder and the longest path in a console that are copied, as in
/// [`crate::untrusted::is_inside`].
const DEEPEST_FOLDER: usize = 2 * DEEPEST;
const LONGEST_PATH: usize = 4096;
/// How soon a copy that waits looks again whether the session is over.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// Why there is no copy.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotCopied {
	/// The operator wanted that, or the server stops.
	#[error("The copy was stopped.")]
	Cancelled,
	#[error("The console was started, so the copy was stopped. Copy it again when nobody plays in it.")]
	Started,
	#[error(transparent)]
	Failed(#[from] ConsoleError),
}

/// A new console that is complete.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Copied {
	pub id: String,
	/// Pipes, sockets, devices and files that nobody may read, and what is in folders too deep.
	pub left_out: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
	Cancelled,
	Started,
}

/// A copy that runs, for whoever wants to know or to stop it.
#[derive(Debug)]
pub(crate) struct Copying {
	pub source: String,
	/// What the new console will be called.
	pub name: String,
	stop: Mutex<Option<Stop>>,
	changed: Condvar,
	/// Nothing reads the files of the source any more.
	released: watch::Sender<bool>,
	waits: AtomicBool,
	/// In bytes. 0 until it is known.
	total: AtomicU64,
	done: AtomicU64,
}

impl Copying {
	fn new(source: String, name: String) -> Self {
		Self {
			source,
			name,
			stop: Mutex::default(),
			changed: Condvar::new(),
			released: watch::channel(false).0,
			waits: AtomicBool::new(false),
			total: AtomicU64::new(0),
			done: AtomicU64::new(0),
		}
	}

	pub fn cancel(&self) {
		self.stop(Stop::Cancelled);
	}

	fn stop(&self, stop: Stop) {
		let mut current = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
		current.get_or_insert(stop);
		self.changed.notify_all();
	}

	fn stopped(&self) -> Option<Stop> {
		*self.stop.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// How much is copied, and of how much, in bytes.
	pub fn progress(&self) -> (u64, u64) {
		let total = self.total.load(Ordering::Relaxed);
		(self.done.load(Ordering::Relaxed).min(total), total)
	}

	/// Whether it waits for a session to end.
	pub fn waits(&self) -> bool {
		self.waits.load(Ordering::Relaxed)
	}

	pub(super) fn reads(&self, id: &str) -> bool {
		self.source == id && !*self.released.borrow()
	}

	/// Take the files of the source back, for a launch. Returns once nothing reads them, which takes no
	/// longer than a [`CHUNK`].
	pub(super) async fn give_way(&self) {
		if *self.released.borrow() {
			return;
		}
		self.stop(Stop::Started);
		let _ = self.released.subscribe().wait_for(|released| *released).await;
	}

	/// Whether to stop. Returns only when no session runs, or the copy has to stop.
	fn has_to_stop(&self, pauses: &dyn Fn() -> bool) -> bool {
		// Not with the lock: whoever says that may stop the copy.
		while self.stopped().is_none() && pauses() {
			self.waits.store(true, Ordering::Relaxed);
			let stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
			let _ = self.changed.wait_timeout_while(stop, LOOK_AGAIN, |stop| stop.is_none());
		}
		self.waits.store(false, Ordering::Relaxed);
		self.stopped().is_some()
	}
}

/// A copy that is about to run. While it exists, its source is neither reset nor deleted, no sync
/// changes it, and no other console gets the name.
pub(crate) struct Copy {
	consoles: Consoles,
	settings: ConsoleSettings,
	/// Without what a reset deletes.
	reset: bool,
	state: Arc<Copying>,
}

impl Drop for Copy {
	fn drop(&mut self) {
		self.state.released.send_replace(true);
		*self.consoles.turns.copy() = None;
	}
}

fn failed<'a>(action: &'static str, path: &'a Path) -> impl Fn(io::Error) -> ConsoleError + 'a {
	move |source| ConsoleError::Files {
		action,
		path: path.to_path_buf(),
		source,
	}
}

impl Consoles {
	/// Begin to copy the console `id` to a new one called `name`, `reset` or as it is.
	///
	/// No session may run in the console, and the caller has the [`Self::turn`]. Both are over once this
	/// returns.
	pub(crate) fn begin_copy(&self, id: &str, name: &str, reset: bool) -> Result<Copy, ConsoleError> {
		let mut settings = self.existing(id)?.settings;
		settings.name = name.to_string();
		let settings = super::checked(settings).map_err(ConsoleError::Invalid)?;
		self.copied_folders(id)?;
		let _changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
		self.refuse_taken_name(&settings.name, None)?;
		let mut current = self.turns.copy();
		if current.is_some() {
			return Err(ConsoleError::CopyRuns);
		}
		let state = Arc::new(Copying::new(id.to_string(), settings.name.clone()));
		*current = Some(state.clone());
		drop(current);
		Ok(Copy {
			consoles: self.clone(),
			settings,
			reset,
			state,
		})
	}

	/// Whether a copy reads the files of the console `id`.
	pub(crate) fn is_copied(&self, id: &str) -> bool {
		self.turns.copy().as_ref().is_some_and(|copy| copy.reads(id))
	}

	/// Its folders, if they can be copied.
	fn copied_folders(&self, id: &str) -> Result<ConsoleFolders, ConsoleError> {
		let linked = |error| match error {
			ConsoleError::Linked(path) => ConsoleError::CopiedLink(path),
			error => error,
		};
		files::refuse_link(&self.home(id)).map_err(linked)?;
		self.folders(id).map_err(linked)
	}

	/// The space that a copy of the console `id` takes at most, in bytes: none where the file system
	/// lets both share it. `None` once `cancelled`. Blocking, and slow for many files.
	pub(crate) fn copy_space(&self, id: &str, cancelled: &dyn Fn() -> bool) -> Option<u64> {
		let Ok(folders) = self.copied_folders(id) else {
			return Some(0);
		};
		self.parts(&folders)
			.iter()
			.map(|part| if part.shares { Some(0) } else { part.space(cancelled) })
			.sum()
	}

	/// The two parts of a console's files, each with the folder that its copy goes to.
	fn parts(&self, folders: &ConsoleFolders) -> [Part; 2] {
		let part = |from: &Path, to: &Path, without| Part {
			shares: shares(from, to),
			from: from.to_path_buf(),
			to: to.to_path_buf(),
			without,
		};
		[
			part(&folders.home, &self.homes, WORK_IN_HOME),
			part(&folders.layers, &self.files, WORK),
		]
	}

	/// Make of each copy that was complete, but no console yet when Pyroshine was interrupted, a
	/// console, or take it back.
	pub(super) fn settle_copies(&self) -> Vec<Removed> {
		let entries = std::fs::read_dir(&self.homes).into_iter().flatten().flatten();
		let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
		let ids = names.filter_map(|name| Some(name.strip_prefix(COPIED_HOME)?.to_string()));
		ids.filter(|id| validate_id(id).is_ok())
			.filter_map(|id| {
				let complete = matches!(self.state.console(&id), Ok(Some(_)));
				if complete && std::fs::rename(self.copied_home(&id), self.home(&id)).is_ok() {
					tracing::info!(console = id, "Completed the copy of a console");
					return None;
				}
				tracing::info!(console = id, "Taking back the copy of a console that was interrupted");
				let mut removed = Removed::default();
				self.take_back(&id, &mut removed);
				Some(removed)
			})
			.collect()
	}

	/// The home of the new console `id` between its completion and its record. Only Pyroshine sees the
	/// folder that it is in.
	fn copied_home(&self, id: &str) -> PathBuf {
		self.homes.join(format!("{COPIED_HOME}{id}"))
	}

	/// The new console `id` cannot become one.
	fn take_back(&self, id: &str, removed: &mut Removed) {
		let home = removed.set_aside(&self.copied_home(id)).map(drop);
		if super::exists(&self.home(id)) {
			// Somebody else made it.
			return;
		}
		let layers = self
			.remove_linked_layers(id)
			.and_then(|()| self.set_layers_aside(id, removed));
		let record = self.state.remove_console(id).map(drop).map_err(ConsoleError::from);
		for error in [home, layers, record].into_iter().filter_map(Result::err) {
			tracing::error!(console = id, "Cannot take back the copy of a console: {error}");
		}
	}

	/// Make a console of the complete copy in `home` and, if it has any, in `files`. Returns its id.
	fn settle(
		&self,
		settings: &ConsoleSettings,
		home: &Path,
		files: Option<&Path>,
		removed: &mut Removed,
	) -> Result<String, ConsoleError> {
		let _changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
		let id = self.new_id(&settings.name)?;
		self.settle_as(&id, settings, home, files)
			.inspect_err(|_| self.take_back(&id, removed))?;
		Ok(id)
	}

	/// The steps of [`Self::settle`], in the order that [`Self::settle_copies`] relies on.
	fn settle_as(
		&self,
		id: &str,
		settings: &ConsoleSettings,
		home: &Path,
		files: Option<&Path>,
	) -> Result<(), ConsoleError> {
		let step = |from: &Path, to: &Path| {
			#[cfg(test)]
			tests::interrupt()?;
			// A folder that nobody may write to cannot get another parent.
			let folder = Folder::open(from)?;
			let mode = folder.itself()?.mode();
			folder.make_writable()?;
			std::fs::rename(from, to)?;
			folder.set_mode(mode)?;
			// The record must not be there without it, also after a power failure.
			crate::durable::sync_parent(to)
		};
		let copied = self.copied_home(id);
		step(home, &copied).map_err(failed("move", home))?;
		if let Some(files) = files {
			step(files, &self.files.join(id)).map_err(failed("move", files))?;
		}
		#[cfg(test)]
		tests::interrupt().map_err(failed("move", home))?;
		self.write(id, settings, now())?;
		step(&copied, &self.home(id)).map_err(failed("move", &copied))
	}
}

/// One part of a console's files.
struct Part {
	from: PathBuf,
	/// The folder that the copy goes to.
	to: PathBuf,
	/// The kernel's folder in it, which each console has for itself.
	without: &'static str,
	/// The file system lets a copy share the space.
	shares: bool,
}

impl Part {
	/// What a copy has to read at most, in bytes. `None` once `cancelled`.
	fn space(&self, cancelled: &dyn Fn() -> bool) -> Option<u64> {
		let mut linked = HashSet::new();
		let except = HashSet::from([self.from.join(self.without)]);
		files::usage(std::slice::from_ref(&self.from), &except, cancelled, |file| {
			file.nlink() == 1 || linked.len() >= MOST_LINKED || linked.insert((file.dev(), file.ino()))
		})
	}

	/// An error when the disk has less than `needed`, in bytes.
	fn check_space(&self, needed: u64) -> Result<(), ConsoleError> {
		if self.shares {
			return Ok(());
		}
		let Ok(disk) = Folder::open(existing_parent(&self.to)).and_then(|folder| Ok(rustix::fs::fstatvfs(folder)?))
		else {
			return Ok(());
		};
		let free = disk.f_bavail.saturating_mul(disk.f_frsize);
		if needed > free {
			return Err(ConsoleError::NoSpace { needed, free });
		}
		Ok(())
	}
}

/// `path`, or the closest folder above it that exists.
fn existing_parent(path: &Path) -> &Path {
	path.ancestors().find(|path| path.is_dir()).unwrap_or(path)
}

/// Whether a file in `to` can share the space of one in `from`. Tries it, with files that have no
/// name.
fn shares(from: &Path, to: &Path) -> bool {
	#[cfg(test)]
	if tests::NO_SHARING.get() {
		return false;
	}
	let try_it = || -> io::Result<()> {
		let mut source = tempfile::tempfile_in(from)?;
		// More than a file system keeps beside the file's name.
		io::Write::write_all(&mut source, &[1; 64 << 10])?;
		let copy = tempfile::tempfile_in(existing_parent(to))?;
		Ok(rustix::fs::ioctl_ficlone(&copy, &source)?)
	};
	try_it().is_ok()
}

/// In a folder out of sight: a part of the new console, and one name of each file with several.
const NEW: &str = "new";
const NAMES: &str = "names";

impl Copy {
	/// For whoever wants to know how it goes.
	pub fn state(&self) -> Arc<Copying> {
		self.state.clone()
	}

	/// Copy the console. It waits while `pauses`, and asks often. Blocking, and slow.
	///
	/// What it returns to be deleted is there whether it worked or not.
	pub fn run(self, pauses: &dyn Fn() -> bool) -> (Result<Copied, NotCopied>, Removed) {
		let mut removed = Removed::default();
		let result = self.copy(pauses, &mut removed);
		(result, removed)
	}

	fn why_stopped(&self) -> NotCopied {
		match self.state.stopped() {
			Some(Stop::Started) => NotCopied::Started,
			_ => NotCopied::Cancelled,
		}
	}

	fn copy(&self, pauses: &dyn Fn() -> bool, removed: &mut Removed) -> Result<Copied, NotCopied> {
		let (consoles, source) = (&self.consoles, OsStr::new(&self.state.source));
		let stop = || self.state.has_to_stop(pauses);
		let folders = consoles.copied_folders(&self.state.source)?;
		let mut total = 0;
		for part in consoles.parts(&folders) {
			let space = part.space(&stop).ok_or_else(|| self.why_stopped())?;
			part.check_space(space)?;
			total += space;
		}
		self.state.total.store(total, Ordering::Relaxed);

		let (home, mut left_out) = self.part(&consoles.homes, &stop, removed, |copier, homes, new| {
			if !copier.top(homes, source, new, OsStr::new(NEW), WORK_IN_HOME)? {
				// It never started.
				new.make_new(OsStr::new(NEW))?;
			}
			Ok(())
		})?;
		let mut files = None;
		if consoles.files.join(source).is_dir() {
			let (copied, more) = self.part(&consoles.files, &stop, removed, |copier, all, new| {
				let new = new.make_new(OsStr::new(NEW))?;
				if let Some(own) = all.folder(source)? {
					copier.top(&own, OsStr::new(LAYERS), &new, OsStr::new(LAYERS), WORK)?;
					copier.record(&own, &new, OsStr::new(SYNC_RECORD))?;
				}
				Ok(())
			})?;
			left_out += more;
			files = Some(copied);
		}
		self.state.released.send_replace(true);

		if self.reset {
			let files = files.as_deref().unwrap_or(&home);
			let copy = ConsoleFolders {
				home: home.clone(),
				layers: files.join(LAYERS),
				record: files.join(SYNC_RECORD),
				host_home: folders.host_home,
			};
			let mut emptied = Removed::default();
			super::empty(&copy, &mut emptied).map_err(|error| match error {
				// The original has everything.
				ConsoleError::NotKept { path, source, .. } => failed("copy", &path)(source),
				error => error,
			})?;
			emptied.delete();
		}
		// A console in the list has its files, also after a power failure.
		for part in [Some(&home), files.as_ref()].into_iter().flatten() {
			// Its own folder may be one that nobody may read.
			let written =
				File::open(crate::durable::directory(part)).and_then(|folder| Ok(rustix::fs::syncfs(folder)?));
			written.map_err(failed("write", part))?;
		}
		if self.state.stopped().is_some() {
			return Err(self.why_stopped());
		}
		let id = consoles.settle(&self.settings, &home, files.as_deref(), removed)?;
		Ok(Copied { id, left_out })
	}

	/// Let `copy` copy one part in `parent` to a new folder there, out of sight. Returns where [`NEW`]
	/// is, and how many files were left out.
	fn part(
		&self,
		parent: &Path,
		stop: &dyn Fn() -> bool,
		removed: &mut Removed,
		copy: impl FnOnce(&mut Copier, &Folder, &Folder) -> Result<(), Interrupted>,
	) -> Result<(PathBuf, u64), NotCopied> {
		let name = format!("{REMOVED}copy-{}", uuid::Uuid::new_v4().simple());
		let path = parent.join(&name);
		let run = || {
			std::fs::create_dir_all(parent)?;
			let folder = Folder::open(parent)?;
			let new = folder.make_new(OsStr::new(&name))?;
			removed.also(path.clone());
			let mut copier = Copier {
				stop,
				copied: &|bytes| {
					self.state.done.fetch_add(bytes, Ordering::Relaxed);
				},
				names: new.make_new(OsStr::new(NAMES))?,
				left_out: 0,
				buffer: vec![0; CHUNK],
			};
			copy(&mut copier, &folder, &new)?;
			Ok(copier.left_out)
		};
		match run() {
			Ok(left_out) => Ok((path.join(NEW), left_out)),
			Err(Interrupted::Stopped) => Err(self.why_stopped()),
			Err(Interrupted::Failed(source)) => Err(ConsoleError::Files {
				action: "copy the console to",
				path: parent.to_path_buf(),
				source,
			}
			.into()),
		}
	}
}

/// What keeps [`Copier`] from going on.
#[derive(Debug)]
enum Interrupted {
	Stopped,
	Failed(io::Error),
}

impl From<io::Error> for Interrupted {
	fn from(error: io::Error) -> Self {
		Self::Failed(error)
	}
}

/// Copies files that programs in a console wrote.
struct Copier<'a> {
	/// Asked before each file and each [`CHUNK`]. It may wait.
	stop: &'a dyn Fn() -> bool,
	/// Told the space of what is copied, in bytes.
	copied: &'a dyn Fn(u64),
	/// Has one name of each new file that has several, called by the identity of the old one.
	names: Folder,
	left_out: u64,
	/// As long as a [`CHUNK`], and longer than any attribute.
	buffer: Vec<u8>,
}

const _: () = assert!(CHUNK >= LONGEST_ATTRIBUTE);

/// Where in the console a folder is.
#[derive(Clone, Copy)]
struct Place {
	depth: usize,
	/// Of its path.
	length: usize,
}

fn is_forbidden(error: &io::Error) -> bool {
	error.kind() == ErrorKind::PermissionDenied
}

impl Copier<'_> {
	fn go_on(&self) -> Result<(), Interrupted> {
		if (self.stop)() {
			Err(Interrupted::Stopped)
		} else {
			Ok(())
		}
	}

	/// Copy the folder `name` in `from`, but for `without` in it, as `new` in `to`. Returns whether it is
	/// there.
	fn top(
		&mut self,
		from: &Folder,
		name: &OsStr,
		to: &Folder,
		new: &OsStr,
		without: &str,
	) -> Result<bool, Interrupted> {
		let Some(folder) = from.folder(name)? else {
			return Ok(false);
		};
		let place = Place { depth: 0, length: 0 };
		self.folder(&folder, to, new, place, Some(OsStr::new(without)))?;
		Ok(true)
	}

	/// Copy the file `name`, if it is one.
	fn record(&mut self, from: &Folder, to: &Folder, name: &OsStr) -> Result<(), Interrupted> {
		match from.find(name)? {
			Some(found) if found.is_file() => self.file(from, name, &found, to),
			_ => Ok(()),
		}
	}

	fn folder(
		&mut self,
		from: &Folder,
		to: &Folder,
		new: &OsStr,
		place: Place,
		without: Option<&OsStr>,
	) -> Result<(), Interrupted> {
		let copy = to.make_new(new).map_err(named(new))?;
		match from.names() {
			Ok(names) => {
				for name in names {
					let name = name?;
					if Some(name.as_os_str()) != without {
						self.entry(from, &copy, &name, place)?;
					}
				}
			},
			Err(error) if is_forbidden(&error) => self.left_out += 1,
			Err(error) => return Err(named(new)(error).into()),
		}
		// Last, because what is added to it changes its times, and it may be one that nobody writes to.
		copy.finish_like(from, &from.itself()?, &mut self.buffer)
			.map_err(named(new))?;
		Ok(())
	}

	fn entry(&mut self, from: &Folder, to: &Folder, name: &OsStr, place: Place) -> Result<(), Interrupted> {
		self.go_on()?;
		let found = match from.find(name) {
			Ok(Some(found)) => found,
			Ok(None) => return Ok(()),
			Err(error) if is_forbidden(&error) => {
				self.left_out += 1;
				return Ok(());
			},
			Err(error) => return Err(named(name)(error).into()),
		};
		if found.is_folder() {
			let place = Place {
				depth: place.depth + 1,
				length: place.length + name.len() + 1,
			};
			let folder = from.folder(name).map_err(named(name))?;
			let Some(folder) = folder.filter(|_| place.depth < DEEPEST_FOLDER && place.length < LONGEST_PATH) else {
				self.left_out += 1;
				return Ok(());
			};
			return self.folder(&folder, to, name, place, None);
		}
		if found.is_file() {
			return self.file(from, name, &found, to);
		}
		if found.is_link() {
			let target = from.link(name).map_err(named(name))?;
			to.make_link(name, &target, &found).map_err(named(name))?;
		} else if found.is_whiteout() {
			to.make_whiteout(name).map_err(named(name))?;
		} else {
			self.left_out += 1;
		}
		(self.copied)(found.space());
		Ok(())
	}

	fn file(&mut self, from: &Folder, name: &OsStr, found: &Found, to: &Folder) -> Result<(), Interrupted> {
		let known = (found.links() > 1).then(|| OsString::from(found.identity()));
		if let Some(known) = &known
			&& self.names.name_again(known, to, name).map_err(named(name))?
		{
			return Ok(());
		}
		let source = match from.file(name) {
			Ok(Some(source)) => source,
			Ok(None) => return Ok(()),
			Err(error) if is_forbidden(&error) => {
				self.left_out += 1;
				return Ok(());
			},
			Err(error) => return Err(named(name)(error).into()),
		};
		let copy = to.make_file(name).map_err(named(name))?;
		let mut told = 0;
		if found.size() > 0 && !share(&source, &copy) {
			self.content(&source, &copy, name, found.space(), &mut told)?;
		}
		finish_file_like(&source, &copy, &mut self.buffer).map_err(named(name))?;
		if let Some(known) = &known {
			// One with as many names as are possible is copied again.
			match to.name_again(name, &self.names, known) {
				Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(named(name)(error).into()),
				_ => {},
			}
		}
		(self.copied)(found.space() - told);
		Ok(())
	}

	/// Copy what is in a file, and leave its holes. `told` is how much of its `space` was reported.
	fn content(
		&mut self,
		source: &File,
		copy: &File,
		name: &OsStr,
		space: u64,
		told: &mut u64,
	) -> Result<(), Interrupted> {
		let failed = |error: io::Error| Interrupted::from(named(name)(error));
		let size = source.metadata().map_err(failed)?.len();
		copy.set_len(size).map_err(failed)?;
		let mut at = 0;
		while at < size {
			let end = match rustix::fs::seek(source, SeekFrom::Data(at)) {
				Ok(data) => {
					at = data;
					rustix::fs::seek(source, SeekFrom::Hole(at)).map_or(size, |hole| hole.min(size))
				},
				// Only a hole is left.
				Err(Errno::NXIO) => break,
				// The file system does not know where they are.
				Err(_) => size,
			};
			while at < end {
				self.go_on()?;
				let length = (end - at).min(CHUNK as u64) as usize;
				let read = source.read_at(&mut self.buffer[..length], at).map_err(failed)?;
				if read == 0 {
					return Ok(());
				}
				copy.write_all_at(&self.buffer[..read], at).map_err(failed)?;
				at += read as u64;
				let new = (read as u64).min(space - *told);
				(self.copied)(new);
				*told += new;
			}
		}
		Ok(())
	}
}

/// Let `copy` share the space of `source`, if the file system can.
fn share(source: &File, copy: &File) -> bool {
	#[cfg(test)]
	if tests::NO_SHARING.get() {
		return false;
	}
	rustix::fs::ioctl_ficlone(copy, source).is_ok()
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
