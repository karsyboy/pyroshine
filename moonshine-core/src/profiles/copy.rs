//! Copies a profile: a new one with the same settings, home folder and layers.
//!
//! The copy is made out of sight, in folders whose name says from the start that they are to be
//! deleted ([`UNFINISHED`]), so that whatever interrupts it leaves nothing that anybody sees, and
//! the next start of Pyroshine deletes the rest. Only when it is complete does it become a
//! profile, in steps that the next start goes on with or takes back ([`Profiles::settle_copies`]).
//!
//! Programs in the profile wrote these files, so they are read by the rules of [`crate::untrusted`],
//! and nothing is written outside of the new folders whatever is in the old ones: links are copied
//! as links, and pipes, sockets and devices are left out and counted.
//!
//! Another profile that sees the whole disk sees `[profiles] layers_dir`, too, and the unfinished copy in
//! it. Its programs run whenever this one waits. So everything here goes by opened folders, and what
//! is renamed is compared with the opened one: a path may lead elsewhere by then.
//!
//! It takes a while, and gives way ([`Copying`]): it waits while a session runs anywhere, and a launch
//! in the profile that is copied stops it.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use moonshine_management::dto::NewProfileCopy;
use rustix::fs::{IFlags, SeekFrom};
use rustix::io::Errno;
use tokio::sync::watch;

use super::files::{self, Fate, Fates, Removed, Spot, is_set_aside};
use super::layer::named;
use super::sync::{ProfileFolders, WORK, WORK_IN_HOME};
use super::{LAYERS, ProfileError, ProfileSettings, Profiles, SYNC_RECORD, is_to_empty, now, validate_id};
use crate::untrusted::{DEEPEST, Folder, Found, LONGEST_ATTRIBUTE, finish_file_like};

/// Beside the home folders and in `[profiles] layers_dir`: a copy that is made, or taken back. No other
/// code may take it for what is left of a profile, so it has a prefix of its own.
const UNFINISHED: &str = ".pyroshine-copying-";
/// Beside the home folders: the complete home of a new profile that is not in the list yet, by its id.
const COPIED_HOME: &str = ".pyroshine-copied-";
/// How much of a file is copied at a time.
const CHUNK: usize = 1 << 20;
/// After how many new files and folders, and after how many bytes in them, they are synced. Nothing
/// interrupts that, and a launch in the profile waits for it.
const SYNC_FILES: usize = 64;
const SYNC_BYTES: u64 = 64 << 20;
/// How many of them are synced at once. The file system writes its journal once for all that wait for it, and
/// one after the other thousands of small files would take many times as long.
const SYNC_THREADS: usize = 16;
/// The deepest folder and the longest path in a profile that are copied, as in
/// [`crate::untrusted::is_inside`].
const DEEPEST_FOLDER: usize = 2 * DEEPEST;
const LONGEST_PATH: usize = 4096;
/// What a copy leaves free on a disk, in bytes and in files. A full one would stop the whole PC.
const RESERVE: u64 = 1 << 30;
const RESERVED_FILES: u64 = 20_000;
/// How soon a copy that waits looks again whether the session is over.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// Why there is no copy.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotCopied {
	/// The operator wanted that, or the server stops.
	#[error("The copy was stopped.")]
	Cancelled,
	#[error("The profile was started, so the copy was stopped. Copy it again when nobody plays in it.")]
	Started,
	#[error(transparent)]
	Failed(#[from] ProfileError),
}

/// A new profile that is complete.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Copied {
	pub id: String,
	pub left_out: LeftOut,
}

/// What a copy does not have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LeftOut {
	/// Pipes, sockets, devices and files that nobody may read, and what is in folders too deep.
	pub entries: u64,
	/// A copy of only the games may lack some, because a folder could not be read.
	pub games: bool,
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
	/// What the new profile will be called.
	pub name: String,
	/// The icon that it will have, whatever its source gets meanwhile.
	pub icon: Option<String>,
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
	fn new(source: String, settings: &ProfileSettings) -> Self {
		Self {
			source,
			name: settings.name.clone(),
			icon: settings.icon.clone(),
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
	/// longer than a [`CHUNK`], or than to sync [`SYNC_FILES`] or [`SYNC_BYTES`].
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
/// changes it, and no other profile gets the name.
pub(crate) struct Copy {
	profiles: Profiles,
	settings: ProfileSettings,
	/// Only what a reset of the profile would keep.
	reset: bool,
	state: Arc<Copying>,
}

impl Drop for Copy {
	fn drop(&mut self) {
		self.state.released.send_replace(true);
		*self.profiles.turns.copy() = None;
	}
}

fn failed<'a>(action: &'static str, path: &'a Path) -> impl Fn(io::Error) -> ProfileError + 'a {
	move |source| ProfileError::Files {
		action,
		path: path.to_path_buf(),
		source,
	}
}

impl Profiles {
	/// Begin to copy the profile `id` as `new` says.
	///
	/// No session may run in the profile, and the caller has the [`Self::turn`]. Both are over once this
	/// returns.
	pub(crate) fn begin_copy(&self, id: &str, new: NewProfileCopy) -> Result<Copy, ProfileError> {
		let mut settings = self.existing(id)?.settings;
		// Its copy would keep what should go. Whoever empties it has the turn, so that is not half done.
		if self.state.profile(id)?.is_some_and(|record| is_to_empty(id, &record)) {
			return Err(ProfileError::ToBeEmptied);
		}
		settings.name = new.name;
		settings.color = new.color.or(settings.color);
		let settings = super::checked(settings).map_err(ProfileError::Invalid)?;
		self.copied_folders(id)?;
		let _changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
		self.refuse_taken_name(&settings.name, None)?;
		let mut current = self.turns.copy();
		if current.is_some() {
			return Err(ProfileError::CopyRuns);
		}
		let state = Arc::new(Copying::new(id.to_string(), &settings));
		*current = Some(state.clone());
		drop(current);
		Ok(Copy {
			profiles: self.clone(),
			settings,
			reset: new.reset,
			state,
		})
	}

	/// Whether a copy reads the files of the profile `id`. Whoever changes them, also in the background,
	/// asks this once it has the [`Self::turn`], and leaves them alone then.
	pub(crate) fn is_copied(&self, id: &str) -> bool {
		self.turns.copy().as_ref().is_some_and(|copy| copy.reads(id))
	}

	/// Its folders, if they can be copied.
	fn copied_folders(&self, id: &str) -> Result<ProfileFolders, ProfileError> {
		let linked = |error| match error {
			ProfileError::Linked(path) => ProfileError::CopiedLink(path),
			error => error,
		};
		files::refuse_link(&self.home(id)).map_err(linked)?;
		self.folders(id).map_err(linked)
	}

	/// The space that a copy of the profile `id` takes at most, in bytes: none where the file system
	/// lets both share it. `None` once `cancelled`. Blocking, and slow for many files.
	pub(crate) fn copy_space(&self, id: &str, cancelled: &dyn Fn() -> bool) -> Option<u64> {
		let Ok(folders) = self.copied_folders(id) else {
			return Some(0);
		};
		self.parts(&folders)
			.iter()
			.map(|part| {
				if part.shares {
					Some(0)
				} else {
					part.space(None, cancelled)
				}
			})
			.sum()
	}

	/// The two parts of a profile's files, each with the folder that its copy goes to.
	fn parts(&self, folders: &ProfileFolders) -> [Part; 2] {
		let part = |from: &Path, to: &Path, without| Part {
			shares: shares(from, to),
			from: from.to_path_buf(),
			without,
		};
		[
			part(&folders.home, &self.homes, WORK_IN_HOME),
			part(&folders.layers, &self.files, WORK),
		]
	}

	/// What earlier runs left of copies: nothing while a copy runs, whose files look the same. The caller has
	/// the [`Self::turn`], so none begins meanwhile.
	///
	/// Only what is directly in the two folders counts. No profile sees them, but for a `layers_dir`
	/// outside of the home. What a program calls like that there is its own, and a link goes itself.
	pub(super) fn unfinished_copies(&self) -> Vec<Removed> {
		if self.turns.copy().is_some() {
			return Vec::new();
		}
		[&self.homes, &self.files]
			.map(|folder| Removed::called(UNFINISHED, folder))
			.into()
	}

	/// Make of each copy that was complete, but no profile yet when Pyroshine was interrupted, a
	/// profile, or take it back. For the start, before anything else works with the profiles: a sync or
	/// a launch would make a new home in the place of the copied one. What is taken back is only renamed, for
	/// [`Self::unfinished_copies`].
	pub(super) fn settle_copies(&self) {
		let entries = std::fs::read_dir(&self.homes).into_iter().flatten().flatten();
		let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
		let ids = names.filter_map(|name| Some(name.strip_prefix(COPIED_HOME)?.to_string()));
		for id in ids.filter(|id| validate_id(id).is_ok()) {
			let home = self.copied_home(&id);
			let completed = match self.state.profile(&id) {
				Ok(None) => {
					tracing::info!(profile = id, "Taking back the copy of a profile that was interrupted");
					self.take_back(&id, &mut Removed::default());
					continue;
				},
				Ok(Some(_)) => std::fs::rename(&home, self.home(&id)).map_err(|error| error.to_string()),
				Err(error) => Err(error.to_string()),
			};
			match completed {
				Ok(()) => tracing::info!(profile = id, "Completed the copy of a profile"),
				// Its files are nowhere else.
				Err(error) => tracing::error!(
					profile = id,
					path = %home.display(),
					"Cannot complete the copy of a profile, whose home folder stays there: {error}"
				),
			}
		}
	}

	/// The home of the new profile `id` between its completion and its record. Only Pyroshine sees the
	/// folder that it is in.
	fn copied_home(&self, id: &str) -> PathBuf {
		self.homes.join(format!("{COPIED_HOME}{id}"))
	}

	/// The new profile `id` cannot become one.
	fn take_back(&self, id: &str, removed: &mut Removed) {
		let home = Spot::at(&self.copied_home(id)).and_then(|home| match home {
			Some(home) => removed.set_aside_as(UNFINISHED, &home).map(drop),
			None => Ok(()),
		});
		if super::exists(&self.home(id)) {
			// Somebody else made it.
			return;
		}
		let path = self.files.join(id);
		let layers = self.take_back_files(id, removed).map_err(failed("move", &path));
		// It never was a profile, so it is not the last one either.
		let record = self
			.state
			.remove_profile(id, false)
			.map(drop)
			.map_err(ProfileError::from);
		for error in [home, layers, record].into_iter().filter_map(Result::err) {
			tracing::error!(profile = id, "Cannot take back the copy of a profile: {error}");
		}
	}

	/// The same for its other files. Only these are the copy's: `layers_dir` may be another folder than when
	/// the copy was interrupted, and have somebody's folder with that name.
	fn take_back_files(&self, id: &str, removed: &mut Removed) -> io::Result<()> {
		let Some(files) = super::opened(&self.files)?.map(Arc::new) else {
			return Ok(());
		};
		let Some(own) = files.folder(OsStr::new(id))? else {
			return Ok(());
		};
		for name in [LAYERS, SYNC_RECORD] {
			let name = OsStr::new(name);
			if own.find(name)?.is_some() {
				// Beside the folder, where the next start finds it.
				let new = format!("{UNFINISHED}{}", uuid::Uuid::new_v4().simple());
				own.rename_to(name, &files, OsStr::new(&new))?;
				removed.also(Spot::new(&files, self.files.join(new)));
			}
		}
		files.remove_empty(OsStr::new(id)).map(drop)
	}

	/// Make a profile of the complete parts. Returns its id.
	fn settle(
		&self,
		settings: &ProfileSettings,
		home: &Complete,
		files: Option<&Complete>,
		removed: &mut Removed,
	) -> Result<String, ProfileError> {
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
		settings: &ProfileSettings,
		home: &Complete,
		files: Option<&Complete>,
	) -> Result<(), ProfileError> {
		let copied = self.copied_home(id);
		home.take_place(&copied).map_err(failed("move", &home.path))?;
		if let Some(files) = files {
			files
				.take_place(&self.files.join(id))
				.map_err(failed("move", &files.path))?;
			if let Some(link) = super::sync::linked_layers(&self.layers(id)) {
				return Err(ProfileError::CopiedLink(link));
			}
		}
		let step = || {
			#[cfg(test)]
			tests::interrupt()?;
			io::Result::Ok(())
		};
		step().map_err(failed("write", &copied))?;
		self.write(id, settings, now())?;
		// No profile sees this folder.
		step()
			.and_then(|()| std::fs::rename(&copied, self.home(id)))
			.and_then(|()| crate::durable::sync_parent(&copied))
			.map_err(failed("move", &copied))
	}
}

/// A part of the new profile that has all of its files, still out of sight.
struct Complete {
	/// The folder out of sight, which has it as [`NEW`].
	holder: Folder,
	new: Folder,
	/// For messages.
	path: PathBuf,
}

impl Complete {
	/// Whether it is what is called `name` in `folder`.
	fn is(&self, folder: &Folder, name: &OsStr) -> io::Result<bool> {
		let found = folder.folder(name)?;
		Ok(found.map(|found| found.identity()).transpose()? == Some(self.new.identity()?))
	}

	/// Rename it to `path`, where nothing is.
	fn take_place(&self, path: &Path) -> io::Result<()> {
		#[cfg(test)]
		tests::interrupt()?;
		let replaced = || io::Error::other("something else is in the place of the copy");
		let to = Folder::open(crate::durable::directory(path))?;
		let name = path.file_name().unwrap_or_default();
		if !self.is(&self.holder, OsStr::new(NEW))? {
			return Err(replaced());
		}
		self.holder.rename_to(OsStr::new(NEW), &to, name)?;
		// It may have been replaced just before.
		if !self.is(&to, name)? {
			return Err(replaced());
		}
		// The record must not be there without it, also after a power failure.
		crate::durable::sync_parent(path)
	}
}

/// One part of a profile's files.
struct Part {
	from: PathBuf,
	/// The kernel's folder in it, which each profile has for itself.
	without: &'static str,
	/// The file system lets a copy share the space.
	shares: bool,
}

impl Part {
	/// What a copy has to read at most, in bytes, or with `kept` what a copy of that has to. `None`
	/// once `cancelled`.
	fn space(&self, kept: Option<&Fates>, cancelled: &dyn Fn() -> bool) -> Option<u64> {
		let Some(kept) = kept else {
			let except = HashSet::from([self.from.join(self.without)]);
			return files::disk_usage(std::slice::from_ref(&self.from), &except, cancelled);
		};
		let of = |fate| {
			let paths = kept.iter().filter(move |(_, found)| **found == fate);
			paths.map(|(path, _)| self.from.join(path))
		};
		let (stays, goes) = (of(Fate::Stays).collect::<Vec<_>>(), of(Fate::Goes).collect());
		files::disk_usage(&stays, &goes, cancelled)
	}
}

/// The disk that a part of the copy goes to.
struct Disk {
	folder: Folder,
	/// What was free before the copy, in bytes.
	free: u64,
	/// What the copy wrote. The disk may not say so yet. Two folders on one disk have this together.
	written: Rc<Cell<u64>>,
	/// What the kernel calls it.
	device: u64,
	/// What the file system calls itself. Its first half is the same for all subvolumes of btrfs, which
	/// have devices of their own.
	file_system: u32,
}

impl Disk {
	/// The one of `folder`, which may not exist yet.
	fn of(folder: &Path) -> io::Result<Self> {
		let folder = Folder::open(existing_parent(folder))?;
		let room = Self::room(&folder)?;
		Ok(Self {
			free: room.f_bavail.saturating_mul(room.f_frsize),
			written: Rc::default(),
			device: folder.itself()?.device(),
			file_system: room.f_fsid as u32,
			folder,
		})
	}

	/// Count what is written together with `other`, if that is the same disk. Returns whether it is. If that
	/// is wrong, less is copied than fits, and never more.
	fn join(&mut self, other: &Self) -> bool {
		#[cfg(test)]
		if tests::TWO_DISKS.get() {
			return false;
		}
		let is_one = self.device == other.device || self.file_system != 0 && self.file_system == other.file_system;
		if is_one {
			self.written = other.written.clone();
		}
		is_one
	}

	fn room(folder: &Folder) -> io::Result<rustix::fs::StatVfs> {
		#[allow(unused_mut, reason = "only a test changes it")]
		let mut room = rustix::fs::fstatvfs(folder)?;
		// A test says how much is free, or has plenty: what it finds must not depend on the disk
		// of the machine that runs it.
		#[cfg(test)]
		if let Some(blocks) = tests::free(folder).checked_div(room.f_frsize) {
			room.f_bavail = blocks;
		}
		Ok(room)
	}

	/// An error unless `bytes` more fit on it, and the [`RESERVE`]. `remaining` is what is left to copy at most.
	fn check(&self, bytes: u64, remaining: u64) -> Result<(), ProfileError> {
		let room = Self::room(&self.folder).map_err(failed("look at the space of", &self.path()))?;
		if room.f_blocks == 0 {
			// The file system does not say.
			return Ok(());
		}
		let now = room.f_bavail.saturating_mul(room.f_frsize);
		let free = now.min(self.free.saturating_sub(self.written.get()));
		if bytes.saturating_add(RESERVE) > free {
			return Err(ProfileError::NoSpace {
				needed: remaining.max(bytes),
				free,
				reserve: RESERVE,
			});
		}
		if room.f_files > 0 && room.f_favail < RESERVED_FILES {
			return Err(ProfileError::TooManyFiles);
		}
		Ok(())
	}

	fn path(&self) -> PathBuf {
		self.folder.real_path().unwrap_or_default()
	}
}

/// `path`, or the closest folder above it that exists.
fn existing_parent(path: &Path) -> &Path {
	path.ancestors().find(|path| path.is_dir()).unwrap_or(path)
}

/// Whether a file in `to` can share the space of one in `from`. Tries it, with files that have no
/// name. That says nothing for certain about the others.
fn shares(from: &Path, to: &Path) -> bool {
	let try_it = || -> io::Result<bool> {
		let mut source = tempfile::tempfile_in(from)?;
		// More than a file system keeps beside the file's name.
		io::Write::write_all(&mut source, &[1; 64 << 10])?;
		let copy = tempfile::tempfile_in(existing_parent(to))?;
		Ok(share(&source, &copy))
	};
	try_it().unwrap_or(false)
}

/// In a folder out of sight: a part of the new profile, and one name of each file with several.
const NEW: &str = "new";
const NAMES: &str = "names";

impl Copy {
	/// For whoever wants to know how it goes.
	pub fn state(&self) -> Arc<Copying> {
		self.state.clone()
	}

	/// Copy the profile. It waits while `pauses`, and asks often. Blocking, and slow.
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
		let (profiles, source) = (&self.profiles, OsStr::new(&self.state.source));
		let stop = || self.state.has_to_stop(pauses);
		let folders = profiles.copied_folders(&self.state.source)?;
		// A reset decides now what it would keep, and the rest is not copied. So nothing has to be taken out
		// of the copy later.
		let kept = self.reset.then(|| folders.games());
		let (home_kept, files_kept) = (
			kept.as_ref().map(|kept| &kept.home),
			kept.as_ref().map(|kept| &kept.layers),
		);

		let disk = |folder: &Path| Disk::of(folder).map_err(failed("look at the space of", folder));
		let (home_disk, mut files_disk) = (disk(&profiles.homes)?, disk(&profiles.files)?);
		let is_one = files_disk.join(&home_disk);
		let (mut total, mut stored) = (0, 0);
		for (part, kept, disk) in profiles
			.parts(&folders)
			.iter()
			.zip([home_kept, files_kept])
			.zip([&home_disk, &files_disk])
			.map(|((part, kept), disk)| (part, kept, disk))
		{
			let space = part.space(kept, &stop).ok_or_else(|| self.why_stopped())?;
			total += space;
			if !part.shares {
				stored = if is_one { stored + space } else { space };
				disk.check(stored, stored)?;
			}
		}
		self.state.total.store(total, Ordering::Relaxed);

		let mut left_out = LeftOut {
			entries: 0,
			games: kept.as_ref().is_some_and(|kept| !kept.unread.is_empty()),
		};
		left_out.entries += u64::from(left_out.games);
		let home = self.part(
			&profiles.homes,
			(home_disk, home_kept),
			&stop,
			(removed, &mut left_out),
			|copier, homes, new| {
				match own_folder(homes, source)? {
					Some(home) => copier.top(&home, new, NEW, WORK_IN_HOME),
					// It never started.
					None => {
						let home = new.make_new(OsStr::new(NEW))?;
						copier.sync_later(home.for_sync()?, source)?;
						Ok(home)
					},
				}
			},
		)?;
		let mut files = None;
		if super::exists(&profiles.files.join(source)) {
			let copied = self.part(
				&profiles.files,
				(files_disk, files_kept),
				&stop,
				(removed, &mut left_out),
				|copier, all, new| {
					let new = new.make_new(OsStr::new(NEW))?;
					if let Some(own) = own_folder(all, source)? {
						if let Some(layers) = own_folder(&own, OsStr::new(LAYERS))? {
							copier.top(&layers, &new, LAYERS, WORK)?;
						}
						copier.record(&own, &new, OsStr::new(SYNC_RECORD))?;
					}
					copier.sync_later(new.for_sync()?, source)?;
					Ok(new)
				},
			)?;
			files = Some(copied);
		}
		self.state.released.send_replace(true);

		if stop() {
			return Err(self.why_stopped());
		}
		let id = profiles.settle(&self.settings, &home, files.as_ref(), removed)?;
		Ok(Copied { id, left_out })
	}

	/// Let `copy` copy one part in `parent`, or what is `kept` of it, to a new folder there, out of sight. It
	/// returns the folder that it made. Adds to what is left out.
	fn part(
		&self,
		parent: &Path,
		(disk, kept): (Disk, Option<&Fates>),
		stop: &dyn Fn() -> bool,
		(removed, left_out): (&mut Removed, &mut LeftOut),
		copy: impl FnOnce(&mut Copier, &Folder, &Folder) -> Result<Folder, Interrupted>,
	) -> Result<Complete, NotCopied> {
		let name = format!("{UNFINISHED}{}", uuid::Uuid::new_v4().simple());
		let path = parent.join(&name);
		let run = || {
			std::fs::create_dir_all(parent)?;
			let folder = Arc::new(Folder::open(parent)?);
			let holder = folder.make_new(OsStr::new(&name))?;
			removed.also(Spot::new(&folder, path.clone()));
			let mut copier = Copier {
				stop,
				state: &self.state,
				disk,
				names: holder.make_new(OsStr::new(NAMES))?,
				inside: PathBuf::new(),
				kept: kept.map(Kept::new),
				left_out,
				buffer: vec![0; CHUNK],
				unsynced: Vec::new(),
				unsynced_bytes: 0,
			};
			let new = copy(&mut copier, &folder, &holder)?;
			copier.sync()?;
			let path = path.join(NEW);
			Ok(Complete { holder, new, path })
		};
		run().map_err(|interrupted| match interrupted {
			Interrupted::Stopped => self.why_stopped(),
			Interrupted::Refused(error) => error.into(),
			Interrupted::Failed(source) => ProfileError::Files {
				action: "copy the profile to",
				path: parent.to_path_buf(),
				source,
			}
			.into(),
		})
	}
}

/// The folder `name` in `parent`. `None` when nothing is there, and an error for anything else.
fn own_folder(parent: &Folder, name: &OsStr) -> io::Result<Option<Folder>> {
	match parent.folder(name)? {
		None if parent.find(name)?.is_some() => Err(named(name)(ErrorKind::NotADirectory.into())),
		folder => Ok(folder),
	}
}

/// What keeps [`Copier`] from going on.
#[derive(Debug)]
enum Interrupted {
	Stopped,
	Refused(ProfileError),
	Failed(io::Error),
}

impl From<io::Error> for Interrupted {
	fn from(error: io::Error) -> Self {
		Self::Failed(error)
	}
}

/// Copies files that programs in a profile wrote.
struct Copier<'a> {
	/// Asked before each file and each [`CHUNK`]. It may wait.
	stop: &'a dyn Fn() -> bool,
	/// Has how much is copied.
	state: &'a Copying,
	disk: Disk,
	/// Has one name of each new file that has several, called by the identity of the old one.
	names: Folder,
	/// Where it is in the part.
	inside: PathBuf,
	kept: Option<Kept<'a>>,
	left_out: &'a mut LeftOut,
	/// As long as a [`CHUNK`], and longer than any attribute.
	buffer: Vec<u8>,
	/// The new files and folders that are complete and may not be on the disk yet, with their names.
	unsynced: Vec<(File, OsString)>,
	unsynced_bytes: u64,
}

const _: () = assert!(CHUNK >= LONGEST_ATTRIBUTE);

/// What of a part is copied, if not everything.
struct Kept<'a> {
	fates: &'a Fates,
	/// The folders that something kept is in.
	above: HashSet<&'a Path>,
}

impl<'a> Kept<'a> {
	fn new(fates: &'a Fates) -> Self {
		let stays = fates.iter().filter(|(_, fate)| **fate == Fate::Stays);
		Self {
			above: stays.flat_map(|(path, _)| path.ancestors().skip(1)).collect(),
			fates,
		}
	}
}

/// A folder in the part.
#[derive(Clone, Copy)]
struct Place {
	depth: usize,
	/// What is in it is copied, unless [`Kept`] says otherwise.
	stays: bool,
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

	/// Something in a folder, or the folder, could not be read.
	fn leave_out_forbidden(&mut self) {
		self.left_out.entries += 1;
		self.left_out.games |= self.kept.is_some();
	}

	/// Have `new`, a complete file or folder, on the disk before the part is complete, with everything about
	/// it: a profile in the list has its files, also after a power failure. For a folder that includes the names
	/// in it, and so its links and whiteouts. A file that shares its space needs it too: only its metadata says so.
	///
	/// Not with `syncfs`, which waits for whatever else is written to that file system.
	fn sync_later(&mut self, new: File, name: &OsStr) -> io::Result<()> {
		self.unsynced.push((new, name.into()));
		if self.unsynced.len() < SYNC_FILES {
			return Ok(());
		}
		self.sync()
	}

	fn sync(&mut self) -> io::Result<()> {
		let files = std::mem::take(&mut self.unsynced);
		self.unsynced_bytes = 0;
		#[cfg(test)]
		files.iter().try_for_each(|(file, _)| tests::synced(file))?;
		let sync = |files: &[(File, OsString)]| {
			let mut files = files.iter();
			files.try_for_each(|(file, name)| file.sync_all().map_err(named(name)))
		};
		std::thread::scope(|scope| {
			let each = files.len().div_ceil(SYNC_THREADS).max(1);
			let threads: Vec<_> = files
				.chunks(each)
				.map(|files| scope.spawn(move || sync(files)))
				.collect();
			let failed = |_| Err(io::Error::other("a thread that writes to the disk ended"));
			let results = threads.into_iter().map(|thread| thread.join().unwrap_or_else(failed));
			results.fold(Ok(()), io::Result::and)
		})
	}

	fn copied(&self, bytes: u64) {
		self.state.done.fetch_add(bytes, Ordering::Relaxed);
	}

	/// For `finish`, which gives a file or folder its attributes: `finish` gets the buffer, and what to call
	/// before each one.
	fn attributes(
		&mut self,
		name: &OsStr,
		finish: impl FnOnce(&mut [u8], &mut dyn FnMut(usize) -> Result<(), Interrupted>) -> Result<bool, Interrupted>,
	) -> Result<(), Interrupted> {
		let mut buffer = std::mem::take(&mut self.buffer);
		let finished = finish(&mut buffer, &mut |length| {
			self.go_on()?;
			self.check_space(length as u64)?;
			self.disk.written.set(self.disk.written.get() + length as u64);
			Ok(())
		});
		self.buffer = buffer;
		match finished {
			Ok(true) => {},
			Ok(false) => self.left_out.entries += 1,
			Err(Interrupted::Failed(error)) => return Err(named(name)(error).into()),
			Err(interrupted) => return Err(interrupted),
		}
		Ok(())
	}

	/// An error unless `bytes` more fit on the disk.
	fn check_space(&self, bytes: u64) -> Result<(), Interrupted> {
		let (done, total) = self.state.progress();
		self.disk.check(bytes, total - done).map_err(Interrupted::Refused)
	}

	/// Copy the folder `from`, but for `without` in it, as `new` in `to`. With [`Self::kept`] only that.
	fn top(&mut self, from: &Folder, to: &Folder, new: &str, without: &str) -> Result<Folder, Interrupted> {
		let place = Place {
			depth: 0,
			stays: self.kept.is_none(),
		};
		self.folder(from, to, OsStr::new(new), place, Some(OsStr::new(without)))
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
	) -> Result<Folder, Interrupted> {
		let copy = to.make_new(new).map_err(named(new))?;
		let mut is_readable = true;
		match from.names() {
			Ok(names) => {
				for name in names {
					let name = name?;
					if Some(name.as_os_str()) != without {
						self.inside.push(&name);
						self.entry(from, &copy, &name, place)?;
						self.inside.pop();
					}
				}
			},
			Err(error) if is_forbidden(&error) => {
				self.leave_out_forbidden();
				is_readable = false;
			},
			Err(error) => return Err(named(new)(error).into()),
		}
		// Before it gets the old one's permissions, with which it may not be opened.
		let to_sync = copy.for_sync().map_err(named(new))?;
		// One that is only on the way to something kept is a new one, as after a reset: with what a program did
		// to the old one, such as taking all permissions away, nothing might start.
		if place.stays {
			// Last, because what is added to it changes its times, and it may be one that nobody writes to.
			let found = from.itself()?;
			let before = self.left_out.entries;
			self.attributes(new, |buffer, before| copy.finish_like(from, &found, buffer, before))?;
			if !is_readable {
				// It counts once.
				self.left_out.entries = before;
			}
		}
		self.sync_later(to_sync, new)?;
		Ok(copy)
	}

	fn entry(&mut self, from: &Folder, to: &Folder, name: &OsStr, place: Place) -> Result<(), Interrupted> {
		let stays = match &self.kept {
			Some(kept) => match kept.fates.get(&self.inside) {
				Some(fate) => *fate == Fate::Stays,
				None => place.stays,
			},
			// What a reset could not delete is not for the copy either.
			None => !is_set_aside(name),
		};
		let is_above = || {
			self.kept
				.as_ref()
				.is_some_and(|kept| kept.above.contains(self.inside.as_path()))
		};
		if !stays && !is_above() {
			return Ok(());
		}
		self.go_on()?;
		// Names and small files take space, too.
		self.check_space(0)?;
		let found = match from.find(name) {
			Ok(Some(found)) => found,
			Ok(None) => return Ok(()),
			Err(error) if is_forbidden(&error) => {
				self.leave_out_forbidden();
				return Ok(());
			},
			Err(error) => return Err(named(name)(error).into()),
		};
		if found.is_folder() {
			let place = Place {
				depth: place.depth + 1,
				stays,
			};
			let is_near = place.depth < DEEPEST_FOLDER && self.inside.as_os_str().len() < LONGEST_PATH;
			let folder = from.folder(name).map_err(named(name))?;
			let Some(folder) = folder.filter(|_| is_near) else {
				self.left_out.entries += 1;
				return Ok(());
			};
			return self.folder(&folder, to, name, place, None).map(drop);
		}
		if !stays {
			return Ok(());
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
			self.left_out.entries += 1;
		}
		self.copied(found.space());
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
				self.leave_out_forbidden();
				return Ok(());
			},
			Err(error) => return Err(named(name)(error).into()),
		};
		let copy = to.make_file(name).map_err(named(name))?;
		let mut told = 0;
		if found.size() > 0 && !share(&source, &copy) {
			self.check_space(found.space())?;
			self.content(&source, &copy, name, found.space(), &mut told)?;
		}
		self.attributes(name, |buffer, before| finish_file_like(&source, &copy, buffer, before))?;
		if let Some(known) = &known {
			// One with as many names as are possible is copied again.
			match to.name_again(name, &self.names, known) {
				Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(named(name)(error).into()),
				_ => {},
			}
		}
		self.sync_later(copy, name)?;
		self.copied(found.space() - told);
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
				// The file may have more in it than the space that it takes, and others use the disk, too.
				self.check_space(read as u64)?;
				copy.write_all_at(&self.buffer[..read], at).map_err(failed)?;
				self.disk.written.set(self.disk.written.get() + read as u64);
				at += read as u64;
				self.unsynced_bytes += read as u64;
				if self.unsynced_bytes >= SYNC_BYTES {
					copy.sync_data().map_err(failed)?;
					self.sync()?;
				}
				let new = (read as u64).min(space - *told);
				self.copied(new);
				*told += new;
			}
		}
		Ok(())
	}
}

/// Let the empty file `copy` share the space of `source`, if the file system can.
fn share(source: &File, copy: &File) -> bool {
	#[cfg(test)]
	if tests::NO_SHARING.get() {
		return false;
	}
	let share = || rustix::fs::ioctl_ficlone(copy, source).is_ok();
	share() || write_in_place_like(source, copy) && share()
}

/// btrfs lets files share only if both or neither of them is written in place (`chattr +C`). Make the empty
/// file `copy` like `source`. Returns whether that changed anything.
fn write_in_place_like(source: &File, copy: &File) -> bool {
	const IN_PLACE: IFlags = IFlags::NOCOW;
	let (Ok(theirs), Ok(own)) = (rustix::fs::ioctl_getflags(source), rustix::fs::ioctl_getflags(copy)) else {
		return false;
	};
	let wanted = own.difference(IN_PLACE) | theirs.intersection(IN_PLACE);
	wanted != own && rustix::fs::ioctl_setflags(copy, wanted).is_ok()
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
