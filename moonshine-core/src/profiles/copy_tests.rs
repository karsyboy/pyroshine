//! Copies of profiles, and what is left when one is interrupted. The test with real layers needs a
//! kernel that lets a user mount them: `MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core
//! copy::tests -- --ignored`. `TMPDIR` chooses the file system.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::time::UNIX_EPOCH;

use moonshine_management::dto::{ClientSettings, ProfileView, SharedGames};

use super::*;
use crate::config::Config;
use crate::profiles::libraries::SharedLibrary;
use crate::profiles::{TO_EMPTY, pin};
use crate::sandbox::layers::run_in;
use crate::state::PersistentState;

fn called(name: &str) -> NewProfileCopy {
	NewProfileCopy {
		name: name.into(),
		color: None,
		reset: false,
	}
}

thread_local! {
	/// How much is free in these folders, in bytes.
	static FREE: std::cell::RefCell<Vec<(PathBuf, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
	/// The home folders and the other files are on two disks of the same size.
	pub(super) static TWO_DISKS: Cell<bool> = const { Cell::new(false) };
	/// As on a file system without shared space.
	pub(super) static NO_SHARING: Cell<bool> = const { Cell::new(false) };
	/// What was synced, by its identity, and when it had last changed.
	static SYNCED: std::cell::RefCell<BTreeMap<String, (i64, i64)>> = const { std::cell::RefCell::new(BTreeMap::new()) };
	/// The sync that fails, counted down.
	static FAIL_SYNC: Cell<usize> = const { Cell::new(0) };
	/// Before which step of [`Profiles::settle_as`] something goes wrong, counted from 1.
	static INTERRUPT: Cell<usize> = const { Cell::new(0) };
}

/// What a disk has free when no test says otherwise, on any thread: far more than a test copies and
/// the reserve together.
const PLENTY: u64 = 1 << 40;

/// How much is free in `folder` for a test: what it set for its own thread, or [`PLENTY`]. A build
/// machine may have less than the reserve left, and its disk is not what the tests are about.
pub(super) fn free(folder: &Folder) -> u64 {
	let path = folder.real_path().unwrap();
	let set = FREE.with_borrow(|free| Some(free.iter().find(|(inside, _)| path.starts_with(inside))?.1));
	set.unwrap_or(PLENTY)
}

pub(super) fn interrupt() -> io::Result<()> {
	let step = INTERRUPT.get();
	INTERRUPT.set(step.saturating_sub(1));
	if step == 1 {
		return Err(ErrorKind::Other.into());
	}
	Ok(())
}

pub(super) fn synced(new: &File) -> io::Result<()> {
	let about = new.metadata()?;
	let identity = format!("{:x}:{:x}", about.dev(), about.ino());
	SYNCED.with_borrow_mut(|synced| synced.insert(identity, (about.ctime(), about.ctime_nsec())));
	let left = FAIL_SYNC.get();
	FAIL_SYNC.set(left.saturating_sub(1));
	match left {
		1 => Err(io::Error::from_raw_os_error(libc::EIO)),
		_ => Ok(()),
	}
}

struct Pc {
	profiles: Profiles,
	root: PathBuf,
	_folder: tempfile::TempDir,
}

const ALEX: &str = "[profiles.alex]\nname = 'Alex'\ncolor = '#3f7fd0'\nview = 'whole'\nshared_games = 'all'\n\
	created_at = 5\n[client_settings.a]\nprofile = 'alex'\n";

impl Pc {
	fn new() -> Self {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path().canonicalize().unwrap();
		std::fs::create_dir(root.join("data")).unwrap();
		std::fs::write(
			root.join("data/state.toml"),
			format!("unique_id = 'u'\npaired_certs = ['a']\n{ALEX}"),
		)
		.unwrap();
		Self {
			profiles: open(&root),
			root,
			_folder: folder,
		}
	}

	fn home(&self) -> PathBuf {
		self.profiles.home("alex")
	}

	/// With a home and the changes to a game of a shared library.
	fn with_files() -> Self {
		let pc = Self::new();
		for (path, content) in [
			("profiles/alex/.config/save", "gold: 7"),
			("profiles/alex/.local/share/Steam/steamapps/common/Harbor/game", "v1"),
			(
				"profiles/alex/.local/share/Steam/steamapps/appmanifest_30.acf",
				"\"AppState\" { \"installdir\" \"Harbor\" }",
			),
			("profiles/alex/.pyroshine-work/games/work/file", "the kernel's"),
			("profile-layers/alex/layers/games-1/steamapps/common/Racer/game", "mine"),
			(
				"profile-layers/alex/layers/games-1/steamapps/compatdata/10/save",
				"level 3",
			),
			("profile-layers/alex/layers/work/games-1/work/file", "the kernel's"),
			("profile-layers/alex/layers/played", ""),
			("profile-layers/alex/shared.toml", "version = 2\n"),
			("profile-layers/alex/other", "somebody's"),
		] {
			write(&pc.root.join("data").join(path), content);
		}
		pc
	}

	fn copy(&self) -> (Result<Copied, NotCopied>, Removed) {
		let copy = self.profiles.begin_copy("alex", called("Alex copy")).unwrap();
		copy.run(&|| false)
	}

	/// Everything in the folders of all profiles but `alex`.
	fn others(&self) -> Vec<String> {
		let entries = ["profiles", "profile-layers"]
			.iter()
			.filter_map(|folder| std::fs::read_dir(self.root.join("data").join(folder)).ok())
			.flatten()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap());
		let mut names: Vec<_> = entries.filter(|name| name != "alex").collect();
		names.sort();
		names
	}

	fn ids(&self) -> Vec<String> {
		let profiles = self.profiles.list().unwrap();
		profiles.into_iter().map(|profile| profile.id).collect()
	}
}

fn open(root: &Path) -> Profiles {
	let state = PersistentState::load(root.join("data/state.toml")).unwrap();
	// An inaccessible profile library falls back to the host's Steam layout.
	Profiles::with(&state, &Config::default(), Some(root.join("host")))
}

fn write(path: &Path, content: &str) {
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	std::fs::write(path, content).unwrap();
}

/// Everything about each file below `root` but where it is on the disk: its kind and permissions, times,
/// names, attributes and content.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
	let entries = walkdir::WalkDir::new(root).into_iter().filter_entry(|entry| {
		let name = entry.file_name();
		name != WORK && name != WORK_IN_HOME
	});
	let entries = entries.map(|entry| {
		let entry = entry.unwrap();
		let (path, about) = (entry.path(), entry.metadata().unwrap());
		let content = if about.is_file() {
			hex::encode(<sha2::Sha256 as sha2::Digest>::digest(std::fs::read(path).unwrap()))
		} else if about.is_symlink() {
			format!("{:?}", std::fs::read_link(path).unwrap())
		} else {
			format!("{:x}", about.rdev())
		};
		let mut names = vec![0; LONGEST_ATTRIBUTE];
		let length = rustix::fs::llistxattr(path, &mut names[..]).unwrap_or(0);
		let mut attributes: Vec<_> = names[..length]
			.split(|byte| *byte == 0)
			.filter(|name| name.starts_with(b"user.") && *name != b"user.overlay.uuid")
			.map(|name| {
				let mut value = vec![0; LONGEST_ATTRIBUTE];
				let length = rustix::fs::lgetxattr(path, name, &mut value[..]).unwrap();
				(
					String::from_utf8_lossy(name).into_owned(),
					hex::encode(&value[..length]),
				)
			})
			.collect();
		attributes.sort();
		// The size of a folder is the file system's.
		let size = if about.is_dir() { 0 } else { about.len() };
		let links = if about.is_dir() { 0 } else { about.nlink() };
		if about.file_type().is_char_device() {
			// The kernel gives them all one file.
			return (
				path.strip_prefix(root).unwrap().to_path_buf(),
				format!("device {content}"),
			);
		}
		let text = format!(
			"{:o} {size} {}.{} {links} {attributes:?} {content}",
			about.mode(),
			about.mtime(),
			about.mtime_nsec()
		);
		(path.strip_prefix(root).unwrap().to_path_buf(), text)
	});
	entries.collect()
}

/// Compares what [`snapshot`] found, and says what differs.
#[track_caller]
fn assert_same(found: &BTreeMap<PathBuf, String>, expected: &BTreeMap<PathBuf, String>, why: &str) {
	let paths: std::collections::BTreeSet<_> = found.keys().chain(expected.keys()).collect();
	let different: Vec<_> = paths
		.into_iter()
		.filter(|path| found.get(*path) != expected.get(*path))
		.map(|path| (path, found.get(path), expected.get(path)))
		.collect();
	assert!(different.is_empty(), "{why}: {different:#?}");
}

#[test]
fn a_copy_is_a_profile_of_its_own() {
	for sharing in [true, false] {
		NO_SHARING.set(!sharing);
		let pc = Pc::with_files();
		let before = snapshot(&pc.home());
		let stored = pin::stored(pin::Pin::parse("1234").unwrap()).unwrap();
		pc.profiles.set_pin(Some("alex"), Some(stored)).unwrap();
		let (copied, removed) = pc.copy();
		removed.delete();
		let copied = copied.unwrap();
		assert_eq!((copied.id.as_str(), copied.left_out.entries), ("alex-copy", 0));
		// The copy is for somebody else, who gets a PIN of their own.
		assert!(pc.profiles.has_pin(Some("alex")) && !pc.profiles.has_pin(Some("alex-copy")));
		assert_eq!(pc.ids(), ["alex", "alex-copy"]);
		assert_eq!(pc.others(), ["alex-copy", "alex-copy"], "nothing else is there");

		let (alex, copy) = (
			pc.profiles.get("alex").unwrap().unwrap(),
			pc.profiles.get("alex-copy").unwrap().unwrap(),
		);
		assert_eq!(copy.settings.name, "Alex copy");
		assert_eq!(copy.settings.view, ProfileView::Whole);
		let settings = ProfileSettings {
			name: "Alex".into(),
			..copy.settings
		};
		assert_eq!(settings, alex.settings);
		assert!(copy.created_at > alex.created_at);
		let uses = ClientSettings {
			profile: Some("alex".into()),
			profile_choices: vec!["alex".into()],
			..Default::default()
		};
		assert_eq!(pc.profiles.state.client_settings("a").unwrap(), uses);

		assert_same(&snapshot(&pc.profiles.home("alex-copy")), &before, "the home");
		let layers = snapshot(&pc.profiles.layers("alex"));
		assert_same(&snapshot(&pc.profiles.layers("alex-copy")), &layers, "the layers");
		assert_eq!(
			std::fs::read_to_string(pc.profiles.sync_record("alex-copy")).unwrap(),
			"version = 2\n"
		);
		// Neither the kernel's folders, nor what is not the profile's.
		assert!(!pc.profiles.home("alex-copy").join(WORK_IN_HOME).exists());
		assert!(!pc.profiles.layers("alex-copy").join(WORK).exists());
		assert!(!pc.root.join("data/profile-layers/alex-copy/other").exists());

		// What happens to one leaves the other alone.
		pc.profiles.reset("alex-copy", true).unwrap().delete();
		pc.profiles.remove("alex-copy", false).unwrap().delete();
		assert_eq!(pc.others(), Vec::<String>::new());
		assert_same(&snapshot(&pc.home()), &before, "the original");
	}
	NO_SHARING.set(false);
}

/// The original may be a profile without a record, and then there is none left when its copy is taken back.
#[test]
fn a_copy_that_is_taken_back_leaves_the_main_profiles_pin() {
	let pc = Pc::with_files();
	pc.profiles.state.remove_profile("alex", false).unwrap();
	let stored = pin::stored(pin::Pin::parse("1234").unwrap()).unwrap();
	pc.profiles.set_pin(None, Some(stored)).unwrap();

	// By the copy itself, in its last steps, and by the next start.
	INTERRUPT.set(1);
	let (copied, removed) = pc.copy();
	INTERRUPT.set(0);
	assert!(copied.is_err());
	removed.delete();
	assert!(pc.profiles.has_pin(None));
	write(&pc.profiles.copied_home("sam").join("save"), "gold: 7");
	let profiles = open(&pc.root);
	profiles.settle_copies();
	assert!(!profiles.copied_home("sam").exists());
	assert_eq!(pc.ids(), ["alex"]);
	assert!(profiles.has_pin(None));
}

#[test]
fn a_profile_that_never_started_is_copied_too() {
	let pc = Pc::new();
	let (copied, removed) = pc.copy();
	removed.delete();
	assert_eq!(copied.unwrap().id, "alex-copy");
	assert_eq!(pc.ids(), ["alex", "alex-copy"]);
	assert_eq!(pc.others(), ["alex-copy"]);
}

/// After a power cut, a profile in the list has all of its files, whole.
#[test]
fn everything_in_a_copy_is_on_the_disk_before_it_is_a_profile() {
	for sharing in [true, false] {
		NO_SHARING.set(!sharing);
		let pc = Pc::with_files();
		write(&pc.home().join("locked/file"), "x");
		std::fs::hard_link(pc.home().join("locked/file"), pc.home().join("again")).unwrap();
		std::fs::create_dir(pc.home().join("closed")).unwrap();
		for (path, mode) in [("again", 0o400), ("locked", 0o555), ("closed", 0o000)] {
			std::fs::set_permissions(pc.home().join(path), std::fs::Permissions::from_mode(mode)).unwrap();
		}
		SYNCED.take();
		let (copied, removed) = pc.copy();
		removed.delete();
		assert_eq!(copied.unwrap().id, "alex-copy");
		let synced = SYNCED.take();
		let (home, files) = (pc.profiles.home("alex-copy"), pc.profiles.files.join("alex-copy"));
		let mut seen = 0;
		for root in [&home, &files] {
			for entry in walkdir::WalkDir::new(root).into_iter().filter_map(Result::ok) {
				let about = entry.metadata().unwrap();
				let when = synced.get(&format!("{:x}:{:x}", about.dev(), about.ino()));
				let when = when.unwrap_or_else(|| panic!("{} was not synced", entry.path().display()));
				// The two folders were renamed since, and a file with two names got the second one.
				if entry.depth() > 0 && (about.is_dir() || about.nlink() == 1) {
					let changed = (about.ctime(), about.ctime_nsec());
					assert_eq!(*when, changed, "{} changed again", entry.path().display());
				}
				seen += 1;
			}
		}
		assert!(seen > 15, "{seen}");

		// If the disk fails, there is no copy.
		for fails in 1..=synced.len() {
			FAIL_SYNC.set(fails);
			let copy = pc.profiles.begin_copy("alex", called("Sam")).unwrap();
			let (copied, removed) = copy.run(&|| false);
			removed.delete();
			assert!(matches!(copied, Err(NotCopied::Failed(_))), "{fails} {copied:?}");
			assert_eq!(pc.ids(), ["alex", "alex-copy"]);
			assert_eq!(pc.others(), ["alex-copy", "alex-copy"]);
		}
		for home in [pc.home(), home] {
			std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
		}
	}
	NO_SHARING.set(false);
}

/// Whatever a program made in the profile, the copy is in its own folder, and is the same.
#[test]
fn what_programs_left_is_copied_as_it_is_and_never_followed() {
	for sharing in [true, false] {
		NO_SHARING.set(!sharing);
		let pc = Pc::new();
		let (home, outside) = (pc.home(), pc.root.join("outside"));
		write(&outside.join("secret"), "the host's");
		write(&home.join("a/file"), "one");
		std::fs::hard_link(home.join("a/file"), home.join("again")).unwrap();
		symlink(&outside, home.join("folder")).unwrap();
		symlink(outside.join("secret"), home.join("secret")).unwrap();
		symlink("../../../..", home.join("a/up")).unwrap();
		for (name, kind) in [
			("pipe", rustix::fs::FileType::Fifo),
			("socket", rustix::fs::FileType::Socket),
		] {
			rustix::fs::mknodat(rustix::fs::CWD, home.join(name), kind, rustix::fs::Mode::RUSR, 0).unwrap();
		}

		// Holes at the start, in the middle and at the end.
		let holes = File::create(home.join("holes")).unwrap();
		holes.write_all_at(&[7; 5000], 40 << 20).unwrap();
		holes.write_all_at(&[8; 3 << 20], 60 << 20).unwrap();
		holes.set_len(90 << 20).unwrap();
		File::create(home.join("only a hole"))
			.unwrap()
			.set_len(1 << 40)
			.unwrap();
		write(&home.join("locked/file"), "x");
		write(&home.join("secret folder/file"), "x");
		write(&home.join("unreadable"), "x");
		rustix::fs::setxattr(
			home.join("locked/file"),
			"user.test",
			b"value",
			rustix::fs::XattrFlags::empty(),
		)
		.unwrap();
		let attribute = rustix::fs::XattrFlags::empty();
		rustix::fs::setxattr(home.join("secret folder"), "user.test", b"x", attribute).unwrap();
		for (path, mode) in [
			("locked/file", 0o444),
			("locked", 0o555),
			("secret folder", 0o000),
			("unreadable", 0o000),
		] {
			std::fs::set_permissions(home.join(path), std::fs::Permissions::from_mode(mode)).unwrap();
		}

		let (copied, removed) = pc.copy();
		removed.delete();
		assert_eq!(
			copied.unwrap().left_out.entries,
			4,
			"a pipe, a socket, and what nobody may read in a folder and a file"
		);
		let copy = pc.profiles.home("alex-copy");
		assert!(std::fs::read_dir(&copy).unwrap().count() > 5);
		for home in [&home, &copy] {
			let folder = home.join("secret folder");
			assert_eq!(std::fs::metadata(&folder).unwrap().mode() & 0o777, 0);
			std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
			std::fs::remove_dir_all(folder).unwrap();
			std::fs::remove_file(home.join("only a hole")).unwrap();
		}
		for left_out in ["pipe", "socket", "unreadable"] {
			assert!(!copy.join(left_out).exists(), "{left_out}");
			std::fs::remove_file(home.join(left_out)).unwrap();
		}
		let (mut expected, mut found) = (snapshot(&home), snapshot(&copy));
		// The test just changed it.
		assert!(expected.remove(Path::new("")).is_some() && found.remove(Path::new("")).is_some());
		assert_same(&found, &expected, "what programs left");
		let about = |path: &str| std::fs::metadata(copy.join(path)).unwrap();
		assert_eq!(about("a/file").ino(), about("again").ino());
		assert_ne!(
			about("again").ino(),
			std::fs::metadata(home.join("again")).unwrap().ino()
		);
		assert!(about("holes").blocks() * 512 < 10 << 20, "the holes stay holes");
		assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"the host's");
		assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
		for home in [&home, &copy] {
			std::fs::set_permissions(home.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
		}
	}
	NO_SHARING.set(false);
}

#[test]
fn a_home_that_nobody_may_use_is_copied_like_that() {
	let pc = Pc::with_files();
	for (mode, left_out) in [(0o555, 0), (0o000, 1)] {
		std::fs::set_permissions(pc.home(), std::fs::Permissions::from_mode(mode)).unwrap();
		let (copied, removed) = pc.copy();
		removed.delete();
		assert_eq!(copied.unwrap().left_out.entries, left_out);
		let copy = pc.profiles.home("alex-copy");
		assert_eq!(std::fs::metadata(copy).unwrap().mode() & 0o777, mode);
		pc.profiles.remove("alex-copy", false).unwrap().delete();
		assert_eq!(pc.others(), Vec::<String>::new());
	}
	std::fs::set_permissions(pc.home(), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn folders_without_an_end_are_left_out() {
	let pc = Pc::new();
	let home = pc.home();
	std::fs::create_dir_all(&home).unwrap();
	let mut folder = Folder::open(&home).unwrap();
	for _ in 0..2 * DEEPEST_FOLDER {
		folder = folder.make_new(OsStr::new("d")).unwrap();
	}
	let long = "n".repeat(250);
	folder = Folder::open(&home).unwrap();
	for _ in 0..DEEPEST_FOLDER / 2 {
		folder = folder.make_new(OsStr::new(&long)).unwrap();
	}
	let (copied, removed) = pc.copy();
	removed.delete();
	assert_eq!(copied.unwrap().left_out.entries, 2);
	for id in ["alex", "alex-copy"] {
		pc.profiles.remove(id, true).unwrap().delete();
	}
	assert_eq!(pc.others(), Vec::<String>::new());
}

#[test]
fn what_cannot_be_copied_is_refused() {
	let pc = Pc::with_files();
	let refused = |id: &str, name: &str| pc.profiles.begin_copy(id, called(name)).err().unwrap();
	assert!(matches!(refused("nobody", "Sam"), ProfileError::Unknown(_)));
	assert!(matches!(refused("alex", "ALEX"), ProfileError::NameTaken(_)));
	assert!(matches!(refused("alex", " "), ProfileError::Invalid(_)));

	// One at a time, and its name is taken meanwhile.
	let copy = pc.profiles.begin_copy("alex", called("Alex copy")).unwrap();
	assert!(pc.profiles.is_copied("alex") && !pc.profiles.is_copied("sam"));
	assert!(matches!(refused("alex", "Sam"), ProfileError::CopyRuns));
	let new = serde_json::from_value(serde_json::json!({ "name": "alex COPY" })).unwrap();
	assert!(matches!(pc.profiles.create(new), Err(ProfileError::NameTaken(_))));
	drop(copy);
	assert!(!pc.profiles.is_copied("alex"));

	for link in ["profile-layers/alex/layers", "profile-layers/alex", "profiles/alex"] {
		let path = pc.root.join("data").join(link);
		std::fs::rename(&path, pc.root.join("elsewhere")).unwrap();
		symlink(pc.root.join("elsewhere"), &path).unwrap();
		assert!(matches!(refused("alex", "Sam"), ProfileError::CopiedLink(found) if found == path));
		std::fs::remove_file(&path).unwrap();
		std::fs::rename(pc.root.join("elsewhere"), &path).unwrap();
	}
	assert_eq!(pc.others(), Vec::<String>::new());
}

/// At whatever moment the copy is stopped, nothing stays of it.
#[test]
fn a_copy_that_is_stopped_leaves_nothing() {
	let pc = Pc::with_files();
	let before = snapshot(&pc.root.join("data"));
	let mut moment = 0;
	loop {
		let copy = pc.profiles.begin_copy("alex", called("Alex copy")).unwrap();
		let (state, asked) = (copy.state(), Cell::new(0));
		let (result, removed) = copy.run(&|| {
			if asked.replace(asked.get() + 1) == moment {
				state.cancel();
			}
			false
		});
		// A crash would leave the rest to the next start.
		if moment % 2 == 0 {
			removed.delete();
		} else {
			open(&pc.root).leftovers().into_iter().for_each(Removed::delete);
		}
		if result.is_ok() {
			break;
		}
		assert!(matches!(result, Err(NotCopied::Cancelled)));
		assert_eq!(pc.ids(), ["alex"], "{moment}");
		assert_eq!(pc.others(), Vec::<String>::new(), "{moment}");
		let mut after = snapshot(&pc.root.join("data"));
		for folder in ["", "profiles", "profile-layers", "state.toml"] {
			// Something was in it for a while, and a start writes the state again.
			after.insert(folder.into(), before[Path::new(folder)].clone());
		}
		assert_same(&after, &before, &moment.to_string());
		moment += 1;
	}
	assert!(moment > 20, "{moment}");
}

/// Between the steps that make a profile of the copy, the next start completes it or takes it back.
#[test]
fn a_crash_leaves_a_whole_profile_or_none() {
	for (step, complete) in [(1, false), (2, false), (3, false), (4, true)] {
		for crash in [false, true] {
			let pc = Pc::with_files();
			let (home, files) = (
				pc.root.join("data/profiles/.pyroshine-copying-new"),
				pc.profiles.files.join(".pyroshine-copying-new"),
			);
			write(&home.join("new/save"), "gold: 7");
			write(&files.join("new/layers/changes.toml"), "");
			let part = |path: &Path| {
				let holder = Folder::open(path).unwrap();
				let new = holder.folder(OsStr::new(NEW)).unwrap().unwrap();
				let path = path.join(NEW);
				Complete { holder, new, path }
			};
			let (home, files) = (part(&home), part(&files));
			let settings = ProfileSettings {
				name: "Sam".into(),
				color: None,
				icon: None,
				view: ProfileView::Short,
				shared_games: SharedGames::None,
				empties_itself: false,
			};
			INTERRUPT.set(step);
			let mut removed = Removed::default();
			if crash {
				pc.profiles
					.settle_as("sam", &settings, &home, Some(&files))
					.unwrap_err();
			} else {
				pc.profiles
					.settle(&settings, &home, Some(&files), &mut removed)
					.unwrap_err();
			}
			let profiles = open(&pc.root);
			profiles.settle_copies();
			profiles.leftovers().into_iter().for_each(Removed::delete);
			removed.delete();
			let names: Vec<_> = profiles.list().unwrap().into_iter().map(|profile| profile.id).collect();
			if complete && crash {
				assert_eq!(names, ["alex", "sam"]);
				assert_eq!(pc.others(), ["sam", "sam"]);
				assert!(profiles.home("sam").join("save").exists());
				assert_eq!(profiles.record("sam").unwrap().settings, settings);
			} else {
				assert_eq!(names, ["alex"], "{step} {crash}");
				assert_eq!(pc.others(), Vec::<String>::new(), "{step} {crash}");
			}
		}
	}
}

/// The folder may be somebody else's: the setting may name another one since the interruption.
#[test]
fn taking_back_a_copy_leaves_the_files_of_others() {
	let pc = Pc::with_files();
	write(&pc.root.join("data/profiles/.pyroshine-copied-music/save"), "gold: 7");
	let music = pc.profiles.files.join("music");
	for file in ["album/song", "layers/changes.toml", "shared.toml"] {
		write(&music.join(file), "x");
	}
	pc.profiles.settle_copies();
	pc.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert_eq!(std::fs::read_to_string(music.join("album/song")).unwrap(), "x");
	assert_eq!(std::fs::read_dir(&music).unwrap().count(), 1, "the copy's are gone");
	assert_eq!(pc.others(), ["music"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_comes_first_and_a_session_elsewhere_is_waited_for() {
	let pc = Pc::with_files();
	let copy = pc.profiles.begin_copy("alex", called("Alex copy")).unwrap();
	let state = copy.state();
	let session = Arc::new(AtomicBool::new(true));
	let running = tokio::task::spawn_blocking({
		let session = session.clone();
		move || copy.run(&|| session.load(Ordering::Relaxed))
	});
	while !state.waits() {
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
	assert!(!running.is_finished());
	// Another profile is not in its way.
	tokio::time::timeout(LOOK_AGAIN / 5, pc.profiles.turns.stop_copy("sam"))
		.await
		.unwrap();
	assert!(!running.is_finished());
	tokio::time::timeout(LOOK_AGAIN / 5, pc.profiles.turns.stop_copy("alex"))
		.await
		.expect("a launch waits only for an instant");
	assert!(!pc.profiles.is_copied("alex"));
	let (result, removed) = running.await.unwrap();
	assert!(matches!(result, Err(NotCopied::Started)));
	removed.delete();
	assert_eq!(pc.others(), Vec::<String>::new());

	// When the session is over, it goes on.
	let copy = pc.profiles.begin_copy("alex", called("Alex copy")).unwrap();
	let state = copy.state();
	let running = tokio::task::spawn_blocking({
		let session = session.clone();
		move || copy.run(&|| session.load(Ordering::Relaxed))
	});
	while !state.waits() {
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
	session.store(false, Ordering::Relaxed);
	running.await.unwrap().0.unwrap();
	let (done, total) = state.progress();
	assert!(!state.waits() && total > 0 && done == total, "{done} of {total}");
}

#[test]
fn a_copy_gets_the_color_that_it_is_given() {
	let pc = Pc::new();
	let new = NewProfileCopy {
		color: Some("#D05A3F".into()),
		..called("Sam")
	};
	pc.profiles.begin_copy("alex", new).unwrap().run(&|| false).0.unwrap();
	let color = |id: &str| pc.profiles.record(id).unwrap().settings.color.unwrap();
	assert_eq!((color("alex").as_str(), color("sam").as_str()), ("#3f7fd0", "#d05a3f"));
}

/// A program may have made a folder above the games unusable. That is not for the next person.
#[test]
fn a_copy_of_the_games_has_usable_folders_above_them() {
	let pc = Pc::with_files();
	let steam = ".local/share/Steam";
	let set = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
	let on_the_way = ["", ".local", ".local/share", steam];
	for path in on_the_way {
		let none = rustix::fs::XattrFlags::empty();
		rustix::fs::setxattr(pc.home().join(path), "user.test", b"x", none).unwrap();
		File::open(pc.home().join(path))
			.unwrap()
			.set_modified(UNIX_EPOCH)
			.unwrap();
	}
	let copy = |name: &str| {
		let new = NewProfileCopy {
			reset: true,
			..called(name)
		};
		let (copied, removed) = pc.profiles.begin_copy("alex", new).unwrap().run(&|| false);
		removed.delete();
		let copied = copied.unwrap();
		(pc.profiles.home(&copied.id), copied.left_out)
	};
	let is_new = |home: &Path, path: &str| {
		let about = std::fs::metadata(home.join(path)).unwrap();
		assert_eq!(about.mode() & 0o7777, 0o700, "{path}");
		assert!(about.modified().unwrap() > UNIX_EPOCH, "{path}");
		assert!(
			rustix::fs::getxattr(home.join(path), "user.test", &mut [0; 9][..]).is_err(),
			"{path}"
		);
	};

	// Nothing may be written to it, or listed in it.
	for (name, mode) in [("Sam", 0o555), ("Sam 2", 0o311)] {
		set(&pc.home().join(steam), mode);
		let (home, left_out) = copy(name);
		on_the_way.iter().for_each(|path| is_new(&home, path));
		let games = home.join(steam).join("steamapps/common/Harbor/game");
		assert_eq!((games.exists(), left_out.games), (mode == 0o555, mode != 0o555));
	}

	// One that hides the games.
	for path in [steam, ".local"] {
		set(&pc.home().join(path), 0o000);
		let (home, left_out) = copy(path.rsplit('/').next().unwrap());
		assert_eq!((left_out.entries, left_out.games), (1, true), "{path}");
		is_new(&home, "");
		let mode = std::fs::metadata(pc.home().join(path)).unwrap().mode();
		assert_eq!(mode & 0o7777, 0, "the original is only read");
		assert!(!home.join(steam).join("steamapps/common/Harbor").exists());
		set(&pc.home().join(path), 0o755);
	}
}

/// Names go to the log and to the administrator.
#[test]
fn an_error_names_a_file_without_control_characters() {
	let error = named(OsStr::new("a\nERROR\u{1b}[2J"))(ErrorKind::NotFound.into());
	assert!(!error.to_string().contains(char::is_control), "{error:?}");
	assert_eq!(error.kind(), ErrorKind::NotFound);
}

/// The same as a copy that is reset.
#[test]
fn a_copy_without_the_sign_in_is_a_copy_that_was_reset() {
	let pc = Pc::with_files();
	let copy = pc
		.profiles
		.begin_copy(
			"alex",
			NewProfileCopy {
				reset: true,
				..called("Fresh")
			},
		)
		.unwrap();
	let (copied, removed) = copy.run(&|| false);
	removed.delete();
	copied.unwrap();
	let (copied, removed) = pc.copy();
	removed.delete();
	copied.unwrap();
	pc.profiles.reset("alex-copy", false).unwrap().delete();
	let names = |id: &str| {
		let folders = [pc.profiles.home(id), pc.profiles.files.join(id)];
		folders.map(|folder| snapshot(&folder).into_keys().collect::<Vec<_>>())
	};
	assert_eq!(names("fresh"), names("alex-copy"));
	let fresh = pc.profiles.home("fresh");
	assert!(!fresh.join(".config").exists());
	assert!(fresh.join(".local/share/Steam/steamapps/common/Harbor/game").exists());
	assert!(pc.home().join(".config/save").exists());
}

#[test]
fn the_space_of_a_copy_is_known_before() {
	let pc = Pc::new();
	write(&pc.home().join("file"), &"x".repeat(100_000));
	std::fs::hard_link(pc.home().join("file"), pc.home().join("again")).unwrap();
	write(&pc.home().join(WORK_IN_HOME).join("file"), &"x".repeat(100_000));
	NO_SHARING.set(true);
	let space = pc.profiles.copy_space("alex", &|| false).unwrap();
	assert!((100_000..150_000).contains(&space), "{space}");
	assert_eq!(pc.profiles.copy_space("alex", &|| true), None);
	NO_SHARING.set(false);
	let file = File::open(pc.home().join("file")).unwrap();
	let shares = rustix::fs::ioctl_ficlone(tempfile::tempfile_in(&pc.root).unwrap(), file).is_ok();
	assert_eq!(pc.profiles.copy_space("alex", &|| false).unwrap() == 0, shares);
}

fn no_space(result: &Result<Copied, NotCopied>) -> bool {
	matches!(result, Err(NotCopied::Failed(ProfileError::NoSpace { .. })))
}

/// The names of a copy in the making are only its own, and only in the two folders where it is made.
#[test]
fn the_start_deletes_what_is_left_of_copies_and_nothing_else() {
	let pc = Pc::with_files();
	let outside = pc.root.join("outside");
	write(&outside.join("file"), "the host's");
	let (homes, files) = (pc.root.join("data/profiles"), pc.root.join("data/profile-layers"));
	for folder in [&homes, &files] {
		write(&folder.join(format!("{UNFINISHED}1/new/file")), "x");
		symlink(&outside, folder.join(format!("{UNFINISHED}2"))).unwrap();
	}
	// What a program makes in its profile.
	let own = [homes.join("alex"), files.join("alex"), files.join("alex/layers")];
	for folder in &own {
		write(&folder.join(format!("{UNFINISHED}3/file")), "x");
		symlink(&outside, folder.join(format!("{UNFINISHED}4"))).unwrap();
	}
	pc.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert_eq!(pc.others(), Vec::<String>::new());
	assert!(outside.join("file").exists());
	for folder in own {
		assert!(folder.join(format!("{UNFINISHED}3/file")).exists());
		assert!(folder.join(format!("{UNFINISHED}4")).is_symlink());
	}
}

/// A profile that empties itself is copied with that setting, but never with the files of a use.
#[test]
fn a_copy_of_a_profile_that_empties_itself_does_so_too() {
	let pc = Pc::with_files();
	let state = &pc.profiles.state;
	let set = |name: &str, value: toml::Value| {
		let result = state.change_profile("alex", |record| {
			record.insert(name.into(), value);
			Ok(())
		});
		result.unwrap();
	};
	// The record says the whole view, too, which does not go together.
	set("empties_itself", true.into());
	set(TO_EMPTY, true.into());
	for reset in [false, true] {
		let new = NewProfileCopy { reset, ..called("Sam") };
		let refused = pc.profiles.begin_copy("alex", new).err().unwrap();
		assert!(matches!(refused, ProfileError::ToBeEmptied), "{refused}");
	}
	assert_eq!(pc.others(), Vec::<String>::new());

	state
		.change_profile("alex", |record| {
			record.remove(TO_EMPTY);
			Ok(())
		})
		.unwrap();
	let (copied, removed) = pc.copy();
	removed.delete();
	let id = copied.unwrap().id;
	let record = state.profile(&id).unwrap().unwrap();
	assert_eq!(record["empties_itself"].as_bool(), Some(true));
	assert_eq!(record["view"].as_str(), Some("short"));
	assert!(!record.contains_key(TO_EMPTY));
	assert!(pc.profiles.to_empty().unwrap().is_empty());
	// Each goes by its own mark.
	pc.profiles.note_use(&id).unwrap();
	pc.profiles.empty_after_use(&id).unwrap().unwrap().delete();
	assert!(!pc.profiles.home(&id).join(".config").exists());
	assert!(pc.home().join(".config/save").exists());
}

/// What is left of copies and of profiles have names of their own, and each clean-up takes only its
/// own.
#[test]
fn leftovers_of_copies_and_of_profiles_are_not_mixed_up() {
	const ID: &str = "0123456789abcdef0123456789abcdef";
	let pc = Pc::with_files();
	let homes = pc.root.join("data/profiles");
	let make = || {
		let names = [
			format!("{UNFINISHED}{ID}"),
			format!(".pyroshine-removed-alex-{ID}"),
			format!(".pyroshine-emptied-alex-{ID}"),
		];
		for name in &names {
			let game = ".local/share/Steam/steamapps/common/Harbor/game";
			write(&homes.join(name).join(game), "v1");
		}
		names.map(|name| homes.join(name))
	};
	let exist = |paths: &[PathBuf; 3]| [0, 1, 2].map(|index| paths[index].exists());

	// Of the profile, without the copy: also a reset together with the games.
	let paths = make();
	assert_eq!(files::names_left_in(&homes).into_iter().collect::<Vec<_>>(), ["alex"]);
	let mut left = Removed::default();
	pc.profiles.take_leftovers("alex", true, &mut left);
	left.delete();
	assert_eq!(exist(&paths), [true, false, false]);

	// Of copies, without the profile.
	let paths = make();
	pc.profiles.unfinished_copies().into_iter().for_each(Removed::delete);
	assert_eq!(exist(&paths), [false, true, true]);

	// The start takes both, but not what still has a game, and nothing of a copy that runs.
	let paths = make();
	let copy = pc.profiles.begin_copy("alex", called("Sam")).unwrap();
	pc.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert_eq!(exist(&paths), [true, false, true]);
	drop(copy);
	pc.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert_eq!(exist(&paths), [false, false, true]);
	assert!(pc.home().join(".config/save").exists());
}

/// Whatever the profile is called, what deletes its leftovers does not take a copy for one.
#[test]
fn a_copy_in_the_making_is_no_leftover_of_a_profile() {
	let pc = Pc::with_files();
	let copy = pc.profiles.begin_copy("alex", called("Copy")).unwrap();
	let most = Cell::new(0);
	let (result, removed) = copy.run(&|| {
		let names = pc.others();
		assert!(
			names.iter().all(|name| name.starts_with(".pyroshine-copying-")),
			"{names:?}"
		);
		most.set(most.get().max(names.len()));
		false
	});
	assert_eq!(result.unwrap().id, "copy");
	assert_eq!(most.get(), 2);
	removed.delete();
	assert_eq!(pc.others(), ["copy", "copy"]);
}

/// A copy never fills the disk, whatever was thought before.
#[test]
fn a_copy_leaves_space_on_the_disk() {
	for (sharing, free, fits) in [
		(false, RESERVE + 20_000, false),
		(false, RESERVE + 200_000, true),
		(true, RESERVE - 5_000, false),
		(true, RESERVE + 5_000, true),
	] {
		let pc = Pc::new();
		write(&pc.home().join("file"), &"x".repeat(100_000));
		let file = File::open(pc.home().join("file")).unwrap();
		if sharing && rustix::fs::ioctl_ficlone(tempfile::tempfile_in(&pc.root).unwrap(), file).is_err() {
			continue;
		}
		NO_SHARING.set(!sharing);
		FREE.set(vec![(pc.root.clone(), free)]);
		let (result, removed) = pc.copy();
		NO_SHARING.set(false);
		FREE.take();
		removed.delete();
		assert_eq!(
			(result.is_ok(), no_space(&result)),
			(fits, !fits),
			"{sharing} {free}: {result:?}"
		);
		assert_eq!(pc.ids().len(), if fits { 2 } else { 1 });
	}

	// It counts what it wrote, although the disk says that nothing is less.
	let pc = Pc::new();
	for name in ["a", "b", "c"] {
		write(&pc.home().join(name), &"x".repeat(100_000));
	}
	let copy = pc.profiles.begin_copy("alex", called("Sam")).unwrap();
	let (state, mut removed) = (copy.state(), Removed::default());
	let disk = Disk {
		free: RESERVE + 250_000,
		..Disk::of(&pc.root).unwrap()
	};
	NO_SHARING.set(true);
	let result = copy.part(
		&pc.profiles.homes,
		(disk, None),
		&|| false,
		(&mut removed, &mut LeftOut::default()),
		|copier, homes, new| copier.top(&own_folder(homes, OsStr::new("alex"))?.unwrap(), new, NEW, WORK),
	);
	NO_SHARING.set(false);
	assert!(no_space(&result.map(|_| unreachable!())));
	assert_eq!(state.progress().0, 0, "no total yet");
	removed.delete();
}

/// Each part goes by the space of its own disk, also if both disks have the same size.
#[test]
fn each_part_has_its_own_disk() {
	const PLENTY: u64 = RESERVE + (1 << 30);
	const LITTLE: u64 = RESERVE + 100_000;
	for (two, home_free, files_free, fits) in [
		(true, PLENTY, LITTLE, false),
		(true, LITTLE, PLENTY, true),
		(true, RESERVE, PLENTY, false),
		(false, PLENTY, PLENTY, true),
		// On one disk both together have to fit.
		(false, RESERVE + 330_000, RESERVE + 330_000, false),
	] {
		let pc = Pc::new();
		write(&pc.home().join("file"), &"x".repeat(50_000));
		write(&pc.profiles.layers("alex").join("games/file"), &"x".repeat(300_000));
		FREE.set(vec![
			(pc.profiles.homes.clone(), home_free),
			(pc.profiles.files.clone(), files_free),
		]);
		NO_SHARING.set(true);
		TWO_DISKS.set(two);
		let (result, removed) = pc.copy();
		NO_SHARING.set(false);
		TWO_DISKS.set(false);
		FREE.take();
		removed.delete();
		assert_eq!(
			(result.is_ok(), no_space(&result)),
			(fits, !fits),
			"{two} {home_free} {files_free}: {result:?}"
		);
	}
	let folder = tempfile::tempdir().unwrap();
	let (first, mut second) = (Disk::of(folder.path()).unwrap(), Disk::of(folder.path()).unwrap());
	assert!(second.join(&first));
	first.written.set(5);
	assert_eq!(second.written.get(), 5);
	let (mut other, sizes) = (Disk::of(Path::new("/proc")).unwrap(), Disk::of(folder.path()).unwrap());
	assert!(!other.join(&sizes));
}

/// One file can have many of them.
#[test]
fn attributes_are_copied_with_a_look_at_the_space_and_at_who_waits() {
	let pc = Pc::new();
	write(&pc.home().join("file"), "x");
	for name in ["a", "b", "c"] {
		let none = rustix::fs::XattrFlags::empty();
		rustix::fs::setxattr(pc.home().join("file"), format!("user.{name}"), &[1; 1000], none).unwrap();
	}
	let source = File::open(pc.home().join("file")).unwrap();
	let mut buffer = vec![0; LONGEST_ATTRIBUTE];
	for allowed in 0..4 {
		let copy = tempfile::NamedTempFile::new_in(&pc.root).unwrap();
		let mut asked = 0;
		let result = finish_file_like(&source, copy.as_file(), &mut buffer, |length| {
			assert_eq!(length, 1000);
			asked += 1;
			if asked > allowed {
				Err(Interrupted::Stopped)
			} else {
				Ok(())
			}
		});
		assert_eq!(result.is_ok(), allowed == 3);
		let length = rustix::fs::listxattr(copy.path(), &mut buffer[..]).unwrap();
		let names = buffer[..length].split(|byte| *byte == 0);
		assert_eq!(names.filter(|name| name.starts_with(b"user.")).count(), allowed.min(3));
	}
}

/// btrfs shares nothing between a file that is written in place and one that is not.
#[test]
fn files_that_are_written_in_place_share_their_space_too() {
	let folder = tempfile::tempdir().unwrap();
	let file = |name: &str, in_place: bool| {
		let file = File::options()
			.create(true)
			.truncate(true)
			.read(true)
			.write(true)
			.open(folder.path().join(name))
			.unwrap();
		if in_place {
			let flags = rustix::fs::ioctl_getflags(&file)?;
			rustix::fs::ioctl_setflags(&file, flags | IFlags::NOCOW)?;
		}
		io::Result::Ok(file)
	};
	let plain = file("plain", false).unwrap();
	plain.write_all_at(&[1; 100_000], 0).unwrap();
	let shares = share(&plain, &file("copy of plain", false).unwrap());
	let Ok(in_place) = file("in place", true) else {
		return;
	};
	in_place.write_all_at(&[1; 100_000], 0).unwrap();
	for (source, copy_in_place) in [(&plain, true), (&in_place, false), (&in_place, true)] {
		let copy = file("copy", copy_in_place).unwrap();
		assert_eq!(share(source, &copy), shares);
		let is_in_place = |file: &File| rustix::fs::ioctl_getflags(file).unwrap().contains(IFlags::NOCOW);
		if shares {
			assert_eq!(is_in_place(&copy), is_in_place(source));
			assert_eq!(copy.metadata().unwrap().len(), 100_000);
		}
		drop(copy);
		std::fs::remove_file(folder.path().join("copy")).unwrap();
	}
}

/// While a copy waits, a program in another profile that sees the whole disk puts links to files of the
/// host, or another folder, in the place of the unfinished ones.
#[test]
fn what_replaces_an_unfinished_copy_is_never_followed() {
	let host = tempfile::tempdir().unwrap();
	let host = host.path().canonicalize().unwrap();
	let victim = host.join("victim");
	for file in ["layers/save", "layers/changes.toml", "shared.toml", ".config/save"] {
		write(&victim.join(file), "the host's");
	}
	let before = snapshot(&victim);
	let layers_dir = host.join("layers dir");
	let config: Config = toml::from_str(&format!("[profiles]\nlayers_dir = '{}'\n", layers_dir.display())).unwrap();
	let mut replaced = 0;
	for reset in [false, true] {
		for (swapped, link) in [("new", true), ("new/layers", true), ("", true), ("new", false)] {
			for moment in 0.. {
				let mut pc = Pc::with_files();
				std::fs::rename(pc.root.join("data/profile-layers"), &layers_dir).unwrap();
				pc.profiles = Profiles::open(&pc.profiles.state, &config);
				let new = NewProfileCopy {
					reset,
					..called("Alex copy")
				};
				let copy = pc.profiles.begin_copy("alex", new).unwrap();
				let (asked, done) = (Cell::new(0), Cell::new(false));
				let (result, removed) = copy.run(&|| {
					if asked.replace(asked.get() + 1) != moment {
						return false;
					}
					let mut entries = std::fs::read_dir(&layers_dir)
						.unwrap()
						.map(|entry| entry.unwrap().path());
					let hidden = entries.find(|path| path.file_name().unwrap().as_encoded_bytes().starts_with(b"."));
					let Some(hidden) = hidden.map(|hidden| hidden.join(swapped)).filter(|path| path.is_dir()) else {
						return false;
					};
					// A path that ends with a separator is what a link leads to.
					let hidden: PathBuf = hidden.components().collect();
					let target = if swapped == "new/layers" {
						victim.join("layers")
					} else {
						victim.clone()
					};
					std::fs::rename(&hidden, host.join("stolen")).unwrap();
					if link {
						symlink(target, &hidden).unwrap();
					} else {
						write(&hidden.join("layers/changes.toml"), "another folder");
					}
					done.set(true);
					false
				});
				let ids = pc.ids();
				removed.delete();
				open(&pc.root).leftovers().into_iter().for_each(Removed::delete);
				Profiles::open(&pc.profiles.state, &config)
					.leftovers()
					.into_iter()
					.for_each(Removed::delete);
				let why = format!("{reset} {swapped:?} {moment}: {result:?}");
				assert_same(&snapshot(&victim), &before, &why);
				if done.get() {
					replaced += 1;
					// Nobody misses the folder out of sight itself: what is in it goes by the opened one.
					if !swapped.is_empty() {
						assert!(result.is_err(), "{why}");
					}
				}
				assert_eq!(ids.len(), if result.is_ok() { 2 } else { 1 }, "{why}");
				let is_over = asked.get() <= moment;
				for left in [&layers_dir, &host.join("stolen")] {
					let _ = Folder::open(&host).unwrap().remove_all(left.file_name().unwrap());
				}
				if is_over {
					break;
				}
			}
		}
	}
	assert!(replaced > 20, "{replaced}");
}

/// A played shared game: the copy sees what the original saw, and both go on alike.
#[test]
#[ignore = "needs a kernel that lets a user layer folders: MOONSHINE_TEST_SANDBOX=1"]
fn a_copied_layer_shows_the_same_game() {
	assert!(std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some());
	const PLAY: &str = "cd 'Meadow Racer' && echo mine > game && echo fast > settings && rm data/level && rm -r extras \
		&& mkdir extras && echo own > extras/own && rm -r intro && mkdir saves && echo 7 > saves/slot && ln saves/slot saves/same \
		&& ln engine engine2 && ln -s /etc/passwd outside && ln -s ../../../.. up && mkfifo pipe && truncate -s 50M holes \
		&& echo end >> holes && chmod 555 saves && touch -d '2001-02-03 04:05:06.789' extras/own";
	const LIST: &str = "find . -not -type d -not -type p -printf '%P %y %m %s %n %T@ %l\\n' | sort && find . -type d -printf '%P %m\\n' \
		| sort && find . -type f | sort | xargs -d '\\n' sha256sum";
	for (sharing, in_home) in [(true, true), (true, false), (false, true), (false, false)] {
		NO_SHARING.set(!sharing);
		let pc = Pc::new();
		let host_home = pc.root.join("host");
		let library = if in_home {
			host_home.join(".local/share/Steam")
		} else {
			pc.root.join("games")
		};
		let game = library.join("steamapps/common/Meadow Racer");
		for file in [
			"game",
			"settings",
			"engine",
			"data/level",
			"data/sound",
			"extras/theirs",
			"intro/film",
		] {
			write(&game.join(file), &format!("{file} v1"));
		}
		let install = |build: u32| {
			let manifest = format!(
				"\"AppState\"\n{{\n\"appid\" \"10\"\n\"name\" \"Meadow Racer\"\n\"StateFlags\" \"4\"\n\"installdir\" \"Meadow Racer\"\n\
				 \"buildid\" \"{build}\"\n}}\n"
			);
			write(&library.join("steamapps/appmanifest_10.acf"), &manifest);
		};
		install(1);
		let folders = |id: &str| pc.profiles.folders_with(id, host_home.clone()).unwrap();
		let sync = |id: &str| {
			let shared = vec![SharedLibrary {
				configured: library.clone(),
				path: library.clone(),
			}];
			folders(id).sync(Some(shared), &SharedGames::All).unwrap()
		};
		let run = |id: &str, script: &str| {
			let output = run_in(&sync(id).layers[0], script).unwrap();
			assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
			String::from_utf8(output.stdout).unwrap()
		};
		let layer = sync("alex").layers.remove(0);
		folders("alex").begin().unwrap();
		let output = run_in(&layer, PLAY).unwrap();
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

		// Before the sync after the session: its records are still to be made, in both.
		let all = |id: &str| {
			let mut all = snapshot(&pc.profiles.home(id));
			for (path, about) in snapshot(&pc.profiles.files.join(id)) {
				if path != Path::new("") {
					all.insert(Path::new("files").join(path), about);
				}
			}
			all
		};
		let (before, shared) = (all("alex"), snapshot(&library));
		let (copied, removed) = pc.copy();
		removed.delete();
		assert_eq!(
			copied.unwrap(),
			Copied {
				id: "alex-copy".into(),
				left_out: LeftOut {
					entries: 1,
					games: false
				}
			}
		);
		assert_same(&all("alex"), &before, "the original is as it was");
		let own = pc
			.profiles
			.home("alex-copy")
			.join(".local/share/Steam/steamapps/common");
		assert_eq!(own.join("Meadow Racer/game").exists(), in_home);
		let mut without_pipe = before.clone();
		without_pipe.retain(|path, _| !path.ends_with("pipe"));
		assert_same(&all("alex-copy"), &without_pipe, "deletions and marks too");

		let seen = run("alex", LIST);
		assert!(
			seen.contains("saves/slot") && !seen.contains("level") && !seen.contains("theirs"),
			"{seen}"
		);
		assert!(!seen.contains("intro"));
		assert_eq!(run("alex-copy", LIST), seen);
		assert!(!sync("alex-copy").changed, "its record is its own by now");

		// An update of the game: both keep the player's settings and get the rest.
		std::thread::sleep(Duration::from_millis(20));
		write(&game.join("game"), "game v2, which is longer");
		install(2);
		assert_eq!(
			run("alex-copy", "cat 'Meadow Racer/game' 'Meadow Racer/settings'"),
			"game v2, which is longerfast\n"
		);
		assert_eq!(run("alex", LIST), run("alex-copy", LIST));

		// Neither has anything to do with the other any more.
		let before = all("alex");
		run("alex-copy", "echo other > 'Meadow Racer/settings'");
		pc.profiles.reset("alex-copy", false).unwrap().delete();
		sync("alex-copy");
		pc.profiles.reset("alex-copy", true).unwrap().delete();
		assert_same(&all("alex"), &before, "the original after its copy");
		let (copied, removed) = pc.profiles.begin_copy("alex", called("Sam")).unwrap().run(&|| false);
		removed.delete();
		copied.unwrap();
		let before = all("sam");
		pc.profiles.reset("alex", false).unwrap().delete();
		pc.profiles.remove("alex", true).unwrap().delete();
		pc.profiles.remove("alex-copy", true).unwrap().delete();
		assert_same(&all("sam"), &before, "the copy after its original");
		assert!(run("sam", LIST).contains("saves/slot"));
		pc.profiles.remove("sam", true).unwrap().delete();
		if in_home {
			assert_ne!(snapshot(&library), shared, "only by the update");
		}
		assert_eq!(
			std::fs::read_to_string(game.join("settings")).unwrap(),
			"settings v1",
			"the shared game is only read"
		);
	}
	NO_SHARING.set(false);
}
