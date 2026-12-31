//! What an application sees of the file system: the arguments of bubblewrap.

use crate::sandbox::SandboxConfig;
use crate::sandbox::device_helper::HOSTDEV;
use crate::sandbox::hostdev::Entry;
use crate::sandbox::view::{self, ExtraFolder, View};
use std::ffi::OsString;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use super::{EXE_FD, INFO_FD, LaunchSpec, MANAGER_FD, SESSION_SELECT_FD, USERS_FD};

/// Where the init (Pyroshine's own binary) is mounted in the sandbox.
pub(super) const INIT_PATH: &str = "/run/.moonshine-init";

/// The folder in the sandbox with Pyroshine's helpers for Steam. It comes first in `PATH`.
pub(super) const STEAM_HELPERS: &str = "/run/moonshine/bin";

/// Steam started with `-steamos3` runs `steamos-session-select` for "Switch to Desktop" in its power
/// menu. Pyroshine's version shuts Steam down, which ends the session.
pub(super) const STEAMOS_SESSION_SELECT: &str = include_str!("../../../../dist/steamos-session-select");

/// The list of users.
pub(super) const USERS: &str = "/etc/passwd";

/// The control groups (cgroup v2).
pub(super) const CONTROL_GROUPS: &str = "/sys/fs/cgroup";

/// What the sandbox mounts, from the host's state.
#[derive(Debug, Default)]
pub(in crate::sandbox) struct MountPlan {
	/// The short view. `None` shows the whole disk.
	pub short: Option<ShortView>,
	/// The paths that the launch covers, under the application's own folders.
	pub covers: Vec<Hidden>,
	/// Folders of the application's own and the paths it sees them at: its [`OwnFolder`]s, then its
	/// layers (whose mount is on their own folder).
	///
	/// [`OwnFolder`]: crate::sandbox::view::OwnFolder
	pub folders: Vec<(PathBuf, PathBuf)>,
	/// Paths over which an empty tmpfs is mounted after these folders. Never a folder of the disk:
	/// the application could have put something else in its place.
	pub emptied: Vec<PathBuf>,
	/// The entries of `/dev` (see [`hostdev`](crate::sandbox::hostdev)), and the configured extra devices.
	pub devices: Vec<Entry>,
	/// The session's uinput proxy, bound at `/dev/uinput`.
	pub uinput: Option<PathBuf>,
	/// Shows the control groups read-only, but for the sandbox's own (if it has one). `None` leaves
	/// them writable where the user may write, Pyroshine's own among them.
	pub control_groups: Option<Option<PathBuf>>,
	/// The entries of the host's `/run` (without `udev`), and the target of each symbolic link.
	pub run_entries: Vec<(PathBuf, Option<PathBuf>)>,
	/// Whether `/run/lock` is a folder of the sandbox's own. The entries of `/run` have none then.
	pub own_locks: bool,
	/// Whether the sandbox gets a list of users of its own (see [`users`](super::users)).
	pub own_users: bool,
	pub home: PathBuf,
	pub profile_home: Option<PathBuf>,
	pub working_directory: Option<String>,
	/// Whether to add Pyroshine's `steamos-session-select` in [`STEAM_HELPERS`].
	pub steam_helpers: bool,
	/// A private `$XDG_RUNTIME_DIR`, independent of the sandbox's user manager.
	pub private_runtime: Option<PrivateRuntime>,
	/// The socket of the session's X server, bound in the sandbox's own `/tmp/.X11-unix`.
	pub x11_socket: Option<PathBuf>,
	/// The other X servers' sockets. `/dev/null` is in their place, so that an X server started in
	/// the sandbox takes their displays for used, as they are.
	pub x11_covered: Vec<PathBuf>,
	/// The paths of the `hide` setting, mounted over last.
	pub hidden: Vec<Hidden>,
}

/// The files of the computer in the short view.
#[derive(Debug, Default)]
pub(in crate::sandbox) struct ShortView {
	/// The system's files (see [`view::system_entries`]).
	pub system: Vec<Entry>,
	/// The symbolic link at the root that the home folder's path goes through, and its target: on some
	/// systems `/home` is a link to `/var/home`.
	pub home_link: Option<(PathBuf, PathBuf)>,
	pub extra: Vec<ExtraFolder>,
}

/// A path of the host that the sandbox hides.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::sandbox) enum Hidden {
	/// A folder, covered by an empty tmpfs.
	Folder(PathBuf),
	/// Anything else, covered by `/dev/null`. bwrap's `--ro-bind` mounts it `nodev`, so opening the
	/// file fails with `EACCES`.
	File(PathBuf),
}

impl Hidden {
	fn path(&self) -> &Path {
		match self {
			Self::Folder(path) | Self::File(path) => path,
		}
	}

	/// The arguments that mount nothing over it.
	fn mount(&self) -> Vec<&dyn AsRef<std::ffi::OsStr>> {
		match self {
			Self::Folder(path) => vec![&"--tmpfs", path],
			Self::File(path) => vec![&"--ro-bind", &"/dev/null", path],
		}
	}

	/// The same path where the application sees the folder `shown`, a path without links, at `at`.
	/// `None` when it is not in that folder.
	fn seen_at(&self, shown: &Path, at: &Path) -> Option<Self> {
		let at = at.join(self.path().strip_prefix(shown).ok()?);
		Some(match self {
			Self::Folder(_) => Self::Folder(at),
			Self::File(_) => Self::File(at),
		})
	}
}

/// A tmpfs over `$XDG_RUNTIME_DIR`, with only the session's own sockets from the host's.
#[derive(Debug, Default)]
pub(in crate::sandbox) struct PrivateRuntime {
	pub dir: PathBuf,
	/// The host's entries to keep: the compositor's Wayland socket and the PulseAudio folder.
	pub binds: Vec<PathBuf>,
}

/// The bwrap arguments, without the command.
///
/// What comes from a list of what is there, and can go away at any time, is bound with `-try`: a
/// device that is unplugged just then must not make the launch fail.
pub(in crate::sandbox) fn bwrap_args(plan: &MountPlan) -> Vec<OsString> {
	let mut args: Vec<OsString> = Vec::new();
	let mut push = |items: &[&dyn AsRef<std::ffi::OsStr>]| args.extend(items.iter().map(|i| i.as_ref().to_os_string()));

	push(&[
		&"--die-with-parent",
		&"--unshare-user",
		&"--unshare-pid",
		&"--as-pid-1",
		&"--info-fd",
		&INFO_FD.to_string(),
	]);
	match &plan.short {
		// The host's files, writable as before: a game can still write to a library on another disk.
		None => push(&[&"--bind", &"/", &"/"]),
		Some(short) => {
			// A folder that holds one of the mounts below, such as `/home`, goes under them.
			for folder in short.extra.iter().filter(|folder| short.goes_first(folder, &plan.home)) {
				push(&[&bind_option(folder), &folder.path, &folder.path]);
			}
			let made = |link: &Path| {
				!short
					.extra
					.iter()
					.any(|folder| link != folder.path && link.starts_with(&folder.path))
			};
			for entry in &short.system {
				match entry {
					Entry::Bind(path) => push(&[&"--ro-bind", path, path]),
					Entry::Symlink(path, target) => push(&[&"--symlink", target, path]),
				}
			}
			for (link, target) in [("/var/run", "/run"), ("/var/lock", "/run/lock")] {
				if made(Path::new(link)) {
					push(&[&"--symlink", &target, &link]);
				}
			}
			push(&[
				&"--perms",
				&"1777",
				&"--tmpfs",
				&"/var/tmp",
				&"--bind",
				&"/sys",
				&"/sys",
			]);
			if let Some((link, target)) = &short.home_link {
				let target = target.strip_prefix("/").unwrap_or(target);
				// Relative: bwrap follows the link before the sandbox's root is the root.
				push(&[&"--dir", &Path::new("/").join(target), &"--symlink", &target, link]);
			}
		},
	}

	if plan.own_users {
		push(&[&"--perms", &"0444", &"--ro-bind-data", &USERS_FD.to_string(), &USERS]);
	}
	if let Some(own) = &plan.control_groups {
		push(&[&"--ro-bind", &CONTROL_GROUPS, &CONTROL_GROUPS]);
		if let Some(own) = own {
			push(&[&"--bind", own, own]);
		}
	}

	// A profile has its own home folder, `/tmp` and `/dev/shm`, like another user. Without one, the
	// application shares them with the host as before (a host wineserver needs both).
	if let Some(profile) = &plan.profile_home {
		push(&[&"--bind", profile, &plan.home, &"--tmpfs", &"/tmp"]);
	}

	// A new /dev with the basic nodes, an empty /dev/input and the host's other devices. The pads
	// come later, through the device helper.
	push(&[&"--dev", &"/dev", &"--dir", &"/dev/input"]);
	if plan.profile_home.is_none() {
		push(&[&"--bind", &"/dev/shm", &"/dev/shm"]);
	}
	for device in &plan.devices {
		match device {
			Entry::Bind(path) => push(&[&"--dev-bind-try", path, path]),
			Entry::Symlink(path, target) => push(&[&"--symlink", target, path]),
		}
	}
	if let Some(proxy) = &plan.uinput {
		push(&[&"--dev-bind", proxy, &"/dev/uinput"]);
	}
	push(&[&"--proc", &"/proc"]);

	// /run without udev's database: SDL then lists only the devices it can see.
	push(&[&"--tmpfs", &"/run"]);
	for (entry, link) in &plan.run_entries {
		// With a private runtime the desktop's /run/user tree is not needed.
		// Keeping it would reintroduce the host bus through hard-coded paths.
		if plan.private_runtime.is_some() && entry == Path::new("/run/user") {
			continue;
		}
		match link {
			Some(target) => push(&[&"--symlink", target, entry]),
			None => push(&[&"--bind-try", entry, entry]),
		}
	}
	if plan.own_locks {
		push(&[&"--perms", &"1777", &"--dir", &"/run/lock"]);
	}
	// After `/run`, which can hold other disks.
	if let Some(short) = &plan.short {
		for folder in short
			.extra
			.iter()
			.filter(|folder| !short.goes_first(folder, &plan.home))
		{
			push(&[&bind_option(folder), &folder.path, &folder.path]);
		}
	}
	// Before the application's own folders, which can be in one of them.
	for covered in &plan.covers {
		push(&covered.mount());
	}
	for (own, at) in &plan.folders {
		push(&[&"--bind", own, at]);
	}
	for path in &plan.emptied {
		push(&[&"--tmpfs", path]);
	}
	if let Some(runtime) = &plan.private_runtime {
		push(&[&"--dir", &"/run/user"]);
		push(&[&"--perms", &"0700", &"--tmpfs", &runtime.dir]);
		for path in &runtime.binds {
			push(&[&"--bind", path, path]);
		}
		// Some applications assume the conventional runtime path. In this
		// namespace only, point it at the private runtime, never the host's.
		let conventional = crate::runtime::logind_runtime_dir();
		if !runtime.dir.starts_with(&conventional) {
			push(&[&"--symlink", &runtime.dir, &conventional]);
		}
	}
	if plan.steam_helpers {
		push(&[
			&"--perms",
			&"0755",
			&"--ro-bind-data",
			&SESSION_SELECT_FD.to_string(),
			&format!("{STEAM_HELPERS}/steamos-session-select"),
		]);
	}
	// A /tmp/.X11-unix of the sandbox's own user, with the session's X11 socket (the compositor's
	// Xwayland). The host's folder belongs to root, which the user namespace shows as `nobody`: an
	// Xwayland started in the sandbox (pyroshine-gamescope's) does not accept such a folder.
	push(&[&"--perms", &"1777", &"--tmpfs", &X11_SOCKETS]);
	if let Some(socket) = &plan.x11_socket {
		push(&[&"--bind", socket, socket]);
	}
	for socket in &plan.x11_covered {
		push(&[&"--ro-bind", &"/dev/null", socket]);
	}
	// After every other mount, so that none shows a hidden path again.
	for hidden in &plan.hidden {
		push(&hidden.mount());
	}
	push(&[
		&"--ro-bind-data",
		&MANAGER_FD.to_string(),
		&"/run/host/container-manager",
		&"--ro-bind-fd",
		&EXE_FD.to_string(),
		&INIT_PATH,
		&"--dev-bind",
		&"/dev",
		&HOSTDEV,
	]);
	// Only now: the mounts above made their folders in it.
	if plan.short.is_some() {
		push(&[&"--remount-ro", &"/"]);
	}

	if let Some(directory) = &plan.working_directory {
		push(&[&"--chdir", directory]);
	} else {
		push(&[&"--chdir", &plan.home]);
	}
	args
}

fn bind_option(folder: &ExtraFolder) -> &'static str {
	if folder.writable { "--bind-try" } else { "--ro-bind-try" }
}

impl ShortView {
	fn new(extra: &[ExtraFolder], home: &Path) -> Self {
		let top: PathBuf = home.components().take(2).collect();
		Self {
			system: view::system_entries(),
			home_link: top
				.is_symlink()
				.then(|| std::fs::read_link(&top).ok())
				.flatten()
				.map(|target| (top, target)),
			extra: view::existing(extra),
		}
	}

	/// Whether an extra folder holds a mount point of the sandbox, which it would cover.
	fn goes_first(&self, folder: &ExtraFolder, home: &Path) -> bool {
		let holds = |path: &Path| path.starts_with(&folder.path);
		holds(home)
			|| ["/dev", "/proc", "/run", "/sys", "/tmp", "/var/tmp"]
				.iter()
				.any(|path| holds(Path::new(path)))
			|| self
				.system
				.iter()
				.any(|entry| matches!(entry, Entry::Bind(path) if *path != folder.path && holds(path)))
	}

	/// Whether the application sees the host's `path`, a path without links, among the system's files.
	fn shows(&self, path: &Path, run_entries: &[(PathBuf, Option<PathBuf>)]) -> bool {
		let system = self.system.iter().filter_map(|entry| match entry {
			Entry::Bind(path) => Some(path.as_path()),
			Entry::Symlink(..) => None,
		});
		system
			.chain(run_entries.iter().map(|(entry, _)| entry.as_path()))
			.chain([Path::new("/sys"), Path::new("/dev")])
			.any(|shown| path.starts_with(shown))
	}

	/// The `configured` paths of the `hide` setting where the application would see them. An extra
	/// folder shows them at its own path, which may be a link or lead through one. An extra folder in
	/// a hidden one is taken out: a cover over it would also cover what is mounted in it.
	fn hide(
		&mut self,
		configured: Vec<Hidden>,
		spec: &LaunchSpec,
		home: &Path,
		run_entries: &[(PathBuf, Option<PathBuf>)],
	) -> Vec<Hidden> {
		let mut seen = Vec::new();
		self.extra.retain(|folder| {
			let Ok(shown) = folder.path.canonicalize() else {
				return false;
			};
			if configured.iter().any(|hidden| shown.starts_with(hidden.path())) {
				tracing::warn!(
					"The application does not see the folder {}, because it is in what the sandbox hides: the paths of its hide setting, and the files of the profiles.",
					folder.path.display()
				);
				return false;
			}
			// What the application has of its own in the folder is on top of it.
			let own = [home]
				.into_iter()
				.chain(spec.folders.iter().map(|own| own.at.as_path()))
				.chain(spec.layers.iter().map(|layer| layer.at.as_path()))
				.filter(|own| own.starts_with(&folder.path));
			let own: Vec<_> = own.collect();
			seen.extend(
				configured
					.iter()
					.filter_map(|hidden| hidden.seen_at(&shown, &folder.path))
					.filter(|hidden| !own.iter().any(|own| hidden.path().starts_with(own))),
			);
			true
		});
		let mut hidden = configured;
		// The home folder is the application's own.
		hidden.retain(|hidden| !hidden.path().starts_with(home) && self.shows(hidden.path(), run_entries));
		for path in seen {
			if !hidden.contains(&path) {
				hidden.push(path);
			}
		}
		hidden
	}
}

/// What the sandbox shows of the computer's files, from the launch's view, folders and layers.
#[derive(Debug)]
pub(super) struct Sight {
	pub short: Option<ShortView>,
	pub run_entries: Vec<(PathBuf, Option<PathBuf>)>,
	pub covers: Vec<Hidden>,
	pub folders: Vec<(PathBuf, PathBuf)>,
	pub working_directory: Option<String>,
	pub hidden: Vec<Hidden>,
}

impl Sight {
	pub fn new(spec: &LaunchSpec, home: &Path) -> Self {
		let mut run_entries = run_entries();
		let mut short = match &spec.view {
			View::Whole => None,
			View::Short { extra } => Some(ShortView::new(extra, home)),
		};
		if spec.kept_apart || short.is_some() {
			view::keep_run_entries(&mut run_entries, short.is_none());
		}
		let covers = short.as_mut().map_or_else(Vec::new, |short| {
			short.hide(hidden_paths(&spec.covered, home, false), spec, home, &run_entries)
		});
		let mut hidden = match &mut short {
			Some(short) => {
				let configured = hidden_paths(&spec.sandbox.hide, home, false);
				short.hide(configured, spec, home, &run_entries)
			},
			None => hidden_paths(&spec.sandbox.hide, home, spec.profile_home.is_some()),
		};
		for path in hidden_in_layers(spec, home) {
			if !hidden.contains(&path) {
				hidden.push(path);
			}
		}
		let working_directory = start_directory(spec, home).filter(|directory| {
			let directory = Path::new(directory);
			let shown = short.as_ref().is_none_or(|short| {
				let in_extra = |directory: &Path| short.extra.iter().any(|folder| directory.starts_with(&folder.path));
				let covered = || {
					let mut paths = hidden.iter().chain(&covers);
					paths.any(|hidden| directory.starts_with(hidden.path()))
				};
				directory.starts_with(home)
					|| in_own_folders(spec, directory).is_some()
					|| (in_extra(directory) && !covered())
					|| directory
						.canonicalize()
						.is_ok_and(|real| (short.shows(&real, &run_entries) || in_extra(&real)) && !covered())
			});
			if !shown {
				tracing::info!(
					directory = %directory.display(),
					"The application does not see this folder; it starts in its home folder"
				);
			}
			shown
		});
		let folders = spec
			.folders
			.iter()
			.map(|folder| (folder.own.clone(), folder.at.clone()))
			.chain(spec.layers.iter().map(|layer| (layer.own.clone(), layer.at.clone())))
			.collect();
		Self {
			short,
			run_entries,
			covers,
			folders,
			working_directory,
			hidden,
		}
	}
}

/// Whether `directory` exists in the layer or the application's own folder that it is in. `None` when
/// it is in none of them.
pub(super) fn in_own_folders(spec: &LaunchSpec, directory: &Path) -> Option<bool> {
	if let Some(emptied) = spec.emptied.iter().find(|emptied| directory.starts_with(emptied)) {
		return Some(directory == emptied);
	}
	let layer = spec.layers.iter().rev().find_map(|layer| {
		let inside = directory.strip_prefix(&layer.at).ok()?;
		Some(layer.own.join(inside).is_dir() || layer.shared.join(inside).is_dir())
	});
	layer.or_else(|| {
		spec.folders.iter().rev().find_map(|folder| {
			let inside = directory.strip_prefix(&folder.at).ok()?;
			Some(folder.own.join(inside).is_dir())
		})
	})
}

/// The paths of the `hide` setting that a layer would show again, at the path of the layer.
fn hidden_in_layers(spec: &LaunchSpec, home: &Path) -> Vec<Hidden> {
	if spec.layers.is_empty() {
		return Vec::new();
	}
	let hidden = hidden_paths(&spec.sandbox.hide, home, false);
	spec.layers
		.iter()
		.filter_map(|layer| Some((layer, layer.shared.canonicalize().ok()?)))
		.flat_map(|(layer, shared)| {
			hidden
				.iter()
				.filter_map(move |hidden| hidden.seen_at(&shared, &layer.at))
				.collect::<Vec<_>>()
		})
		.collect()
}

/// Where the application starts: its working directory, unless that is a folder of the user's home
/// that the profile does not have. bwrap would refuse to start there; the home folder it is then.
pub(super) fn start_directory(spec: &LaunchSpec, home: &Path) -> Option<String> {
	let directory = spec.working_directory.clone()?;
	let missing = match in_own_folders(spec, Path::new(&directory)) {
		Some(exists) => !exists,
		None => spec.profile_home.as_ref().is_some_and(|profile| {
			Path::new(&directory)
				.strip_prefix(home)
				.is_ok_and(|inside| !profile.join(inside).is_dir())
		}),
	};
	if missing {
		tracing::info!(
			directory,
			"The profile has no such folder; the application starts in its home folder"
		);
		return None;
	}
	Some(directory)
}

/// The paths of the `hide` setting that exist, with `~` and variables expanded and symbolic links
/// resolved (a mount on a link would cover its target anyway, and the link must lead to the cover).
///
/// With a profile, the profile's folder is mounted over `home`, so the host's own files there are
/// out of sight already; covering them would add mount points to the profile's folder instead.
pub(super) fn hidden_paths(configured: &[PathBuf], home: &Path, profile: bool) -> Vec<Hidden> {
	let mut hidden = Vec::new();
	for path in configured {
		let text = path.to_string_lossy();
		let expanded = match shellexpand::full(&text) {
			Ok(expanded) => PathBuf::from(expanded.as_ref()),
			Err(e) => {
				tracing::warn!("Cannot expand the hidden path {text:?}, so the sandbox does not hide it: {e}");
				continue;
			},
		};
		if !expanded.is_absolute() {
			tracing::warn!("The hidden path {text:?} is not absolute, so the sandbox does not hide it.");
			continue;
		}
		let Ok(resolved) = expanded.canonicalize() else {
			tracing::debug!("The hidden path {} does not exist.", expanded.display());
			continue;
		};
		if profile && resolved.starts_with(home) {
			tracing::debug!("The profile's home folder already hides {}.", resolved.display());
			continue;
		}
		hidden.push(if resolved.is_dir() {
			Hidden::Folder(resolved)
		} else {
			Hidden::File(resolved)
		});
	}
	hidden
}

/// The last value of `key` in `KEY=value` entries. A later entry wins, as in `Command::env`.
pub(super) fn env_value<'a>(envs: &'a [String], key: &str) -> Option<&'a str> {
	envs.iter()
		.rev()
		.find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
		.filter(|value| !value.is_empty())
}

/// The private runtime retains only the session's own folder, with the PulseAudio socket, and the
/// compositor's Wayland socket. It never mounts a host session bus.
pub(super) fn private_runtime(dir: &Path, spec: &LaunchSpec) -> PrivateRuntime {
	let mut binds: Vec<PathBuf> = spec.runtime_folder.iter().cloned().collect();
	if let Some(display) = env_value(&spec.envs, "WAYLAND_DISPLAY") {
		let socket = dir.join(display);
		binds.push(PathBuf::from(format!("{}.lock", socket.display())));
		binds.push(socket);
	}
	binds.retain(|path| path.starts_with(dir) && path.exists());
	binds.sort();
	PrivateRuntime {
		dir: dir.to_path_buf(),
		binds,
	}
}

/// The application's `PATH` with [`STEAM_HELPERS`] first. A later entry wins, as in `Command::env`.
pub(super) fn steam_path(envs: &[String]) -> String {
	let path = env_value(envs, "PATH").unwrap_or("/usr/local/bin:/usr/bin:/bin");
	format!("{STEAM_HELPERS}:{path}")
}

/// The host's devices for the sandbox, and the configured extra devices that exist.
pub(super) fn sandbox_devices(config: &SandboxConfig, host_gamepads: bool) -> Vec<Entry> {
	let mut devices = crate::sandbox::hostdev::initial_entries(host_gamepads);
	for extra in &config.devices {
		if extra.exists() && !devices.contains(&Entry::Bind(extra.clone())) {
			devices.push(Entry::Bind(extra.clone()));
		}
	}
	devices
}

/// The folder of the X11 sockets.
const X11_SOCKETS: &str = "/tmp/.X11-unix";

/// The X11 sockets of the computer when the sandbox starts: that of the session's X server `own`, and
/// the others. The compositor's Xwayland is listening by then (its display is part of the
/// application's launch context).
pub(super) fn x11_sockets(own: Option<u32>) -> (Option<PathBuf>, Vec<PathBuf>) {
	let own = own.map(|display| Path::new(X11_SOCKETS).join(format!("X{display}")));
	let Ok(entries) = std::fs::read_dir(X11_SOCKETS) else {
		return Default::default();
	};
	let mut sockets: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_socket()))
		.map(|entry| entry.path())
		.collect();
	sockets.sort();
	let (mut own, others): (Vec<_>, Vec<_>) = sockets.into_iter().partition(|socket| Some(socket) == own.as_ref());
	(own.pop(), others)
}

/// The X11 lock files in `/tmp`.
pub(in crate::sandbox) fn x11_locks() -> Vec<PathBuf> {
	let Ok(entries) = std::fs::read_dir("/tmp") else {
		return Vec::new();
	};
	let mut locks: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|entry| {
			is_x11_lock(&entry.file_name().to_string_lossy()) && entry.file_type().is_ok_and(|kind| kind.is_file())
		})
		.map(|entry| entry.path())
		.collect();
	locks.sort();
	locks
}

/// `.X<display>-lock`.
pub(super) fn is_x11_lock(name: &str) -> bool {
	name.strip_prefix(".X")
		.and_then(|rest| rest.strip_suffix("-lock"))
		.is_some_and(|display| !display.is_empty() && display.bytes().all(|b| b.is_ascii_digit()))
}

/// The entries of the host's `/run`, except udev's database, Pyroshine's own mount points and the runtime
/// folders of every Pyroshine: whoever reaches the management bus in one has the operator's rights.
pub(super) fn run_entries() -> Vec<(PathBuf, Option<PathBuf>)> {
	let Ok(entries) = std::fs::read_dir("/run") else {
		return Vec::new();
	};
	let mut entries: Vec<(PathBuf, Option<PathBuf>)> = entries
		.filter_map(Result::ok)
		.filter(|e| {
			let name = e.file_name();
			let name = name.to_string_lossy();
			name != "udev" && name != "host" && !name.starts_with(".moonshine") && !name.starts_with("pyroshine-")
		})
		.map(|e| {
			let path = e.path();
			let link = e
				.file_type()
				.is_ok_and(|t| t.is_symlink())
				.then(|| std::fs::read_link(&path).ok())
				.flatten();
			(path, link)
		})
		.collect();
	entries.sort();
	entries
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An X server in the sandbox must not take the number of one outside of it.
	#[test]
	fn the_displays_of_other_x_servers_stay_taken() {
		let mut plan = full_plan(true);
		plan.x11_covered = vec!["/tmp/.X11-unix/X0".into()];
		let arguments = bwrap_args(&plan);
		let arguments: Vec<&str> = arguments.iter().map(|a| a.to_str().unwrap()).collect();
		let expected = "--tmpfs /tmp/.X11-unix --bind /tmp/.X11-unix/X1 /tmp/.X11-unix/X1 \
		                --ro-bind /dev/null /tmp/.X11-unix/X0";
		assert!(arguments.join(" ").contains(expected));
	}

	/// Everything that a launch can put in the plan.
	fn full_plan(profile: bool) -> MountPlan {
		let runtime = crate::runtime::logind_runtime_dir();
		MountPlan {
			devices: vec![
				Entry::Bind("/dev/dri".into()),
				Entry::Symlink("/dev/log".into(), "/run/systemd/journal/dev-log".into()),
			],
			uinput: Some("/dev/moonshine-uinput-test".into()),
			run_entries: vec![
				("/run/dbus".into(), None),
				("/run/lock".into(), Some("/var/lock".into())),
				("/run/user".into(), None),
			],
			home: "/home/alex".into(),
			profile_home: profile.then(|| "/data/profiles/sam".into()),
			working_directory: Some("/home/alex/Games".into()),
			steam_helpers: true,
			private_runtime: Some(PrivateRuntime {
				binds: vec![runtime.join("wayland-1")],
				dir: runtime,
			}),
			x11_socket: Some("/tmp/.X11-unix/X1".into()),
			hidden: vec![Hidden::Folder("/srv/a".into()), Hidden::File("/srv/b".into())],
			..Default::default()
		}
	}

	/// The arguments of an application outside a profile, written out: any change to what it sees
	/// has to change this test.
	#[test]
	fn the_whole_view_has_exactly_these_arguments() {
		for profile in [false, true] {
			let runtime = crate::runtime::logind_runtime_dir();
			let runtime = runtime.to_str().unwrap();
			let (home, shm) = if profile {
				(" --bind /data/profiles/sam /home/alex --tmpfs /tmp", "")
			} else {
				("", " --bind /dev/shm /dev/shm")
			};
			let expected = format!(
				"--die-with-parent --unshare-user --unshare-pid --as-pid-1 --info-fd 3 --bind / /{home} \
				 --dev /dev --dir /dev/input{shm} --dev-bind-try /dev/dri /dev/dri \
				 --symlink /run/systemd/journal/dev-log /dev/log \
				 --dev-bind /dev/moonshine-uinput-test /dev/uinput --proc /proc --tmpfs /run \
				 --bind-try /run/dbus /run/dbus --symlink /var/lock /run/lock --dir /run/user \
				 --perms 0700 --tmpfs {runtime} --bind {runtime}/wayland-1 {runtime}/wayland-1 \
				 --perms 0755 --ro-bind-data 8 /run/moonshine/bin/steamos-session-select \
				 --perms 1777 --tmpfs /tmp/.X11-unix --bind /tmp/.X11-unix/X1 /tmp/.X11-unix/X1 \
				 --tmpfs /srv/a --ro-bind /dev/null /srv/b \
				 --ro-bind-data 6 /run/host/container-manager --ro-bind-fd 5 /run/.moonshine-init \
				 --dev-bind /dev /run/.moonshine-hostdev --chdir /home/alex/Games"
			);
			let arguments = bwrap_args(&full_plan(profile));
			let arguments: Vec<&str> = arguments.iter().map(|a| a.to_str().unwrap()).collect();
			assert_eq!(arguments, expected.split(' ').collect::<Vec<_>>(), "profile: {profile}");
		}
	}

	/// The health check must not say that all is well when a launch cannot work.
	#[test]
	fn the_check_tries_every_option_that_an_old_bubblewrap_may_lack() {
		/// In bubblewrap 0.5, from 2021, and before.
		const OLD: &[&str] = &[
			"--chdir",
			"--dev-bind",
			"--die-with-parent",
			"--dir",
			"--info-fd",
			"--remount-ro",
			"--ro-bind",
			"--ro-bind-data",
			"--symlink",
		];
		let mut plan = full_plan(true);
		plan.control_groups = Some(None);
		plan.own_users = true;
		plan.short = Some(ShortView {
			extra: vec![extra("/srv"), extra("/data:rw")],
			..Default::default()
		});
		for option in bwrap_args(&plan).iter().map(|a| a.to_str().unwrap()) {
			let known = OLD.contains(&option) || crate::sandbox::CHECKED_OPTIONS.contains(&option);
			assert!(!option.starts_with("--") || known, "{option}");
		}
	}

	/// Over the PC's `/etc`, in both views.
	#[test]
	fn a_profile_gets_a_list_of_users_of_its_own() {
		let mut plan = full_plan(true);
		let list = "--perms 0444 --ro-bind-data 9 /etc/passwd";
		assert!(!words(&plan).contains(list));
		plan.own_users = true;
		assert!(words(&plan).contains(&format!("--bind / / {list}")));
		plan.short = Some(ShortView {
			system: vec![Entry::Bind("/etc".into())],
			..Default::default()
		});
		let arguments = words(&plan);
		assert!(arguments.find("--ro-bind /etc /etc").unwrap() < arguments.find(list).unwrap());
	}

	fn words(plan: &MountPlan) -> String {
		let arguments = bwrap_args(plan);
		arguments
			.iter()
			.map(|a| a.to_str().unwrap())
			.collect::<Vec<_>>()
			.join(" ")
	}

	fn extra(path: &str) -> ExtraFolder {
		ExtraFolder::parse(path).unwrap()
	}

	#[test]
	fn the_short_view_replaces_only_the_whole_disk() {
		let whole = words(&full_plan(true));
		let mut plan = full_plan(true);
		plan.short = Some(ShortView {
			system: vec![
				Entry::Bind("/etc".into()),
				Entry::Bind("/usr".into()),
				Entry::Symlink("/bin".into(), "usr/bin".into()),
			],
			home_link: None,
			extra: Vec::new(),
		});
		plan.own_locks = true;
		let expected = whole
			.replacen(
				"--bind / /",
				"--ro-bind /etc /etc --ro-bind /usr /usr --symlink usr/bin /bin --symlink /run /var/run \
				 --symlink /run/lock /var/lock --perms 1777 --tmpfs /var/tmp --bind /sys /sys",
				1,
			)
			.replacen(" --dir /run/user", " --perms 1777 --dir /run/lock --dir /run/user", 1)
			.replacen("--chdir", "--remount-ro / --chdir", 1);
		assert_eq!(words(&plan), expected);
	}

	/// The kernel lets the user freeze and kill the processes of all control groups below Pyroshine's.
	#[test]
	fn a_profile_can_change_its_own_control_group_only() {
		let mut plan = full_plan(true);
		plan.control_groups = Some(Some("/sys/fs/cgroup/pyroshine/sandbox".into()));
		let own = "--bind / / --ro-bind /sys/fs/cgroup /sys/fs/cgroup \
		           --bind /sys/fs/cgroup/pyroshine/sandbox /sys/fs/cgroup/pyroshine/sandbox --bind /data/profiles/sam";
		assert!(words(&plan).contains(own));
		plan.control_groups = Some(None);
		assert!(words(&plan).contains("--bind / / --ro-bind /sys/fs/cgroup /sys/fs/cgroup --bind /data/profiles/sam"));
	}

	#[test]
	fn extra_folders_and_layers_are_not_covered_by_the_other_mounts() {
		let mut plan = full_plan(true);
		plan.short = Some(ShortView {
			system: vec![Entry::Bind("/usr".into())],
			// `/home` is a link on some systems.
			home_link: Some(("/home".into(), "var/home".into())),
			extra: vec![
				extra("/home"),
				extra("/run/media/disk:rw"),
				extra("/home/alex/Music"),
				extra("/usr/local:rw"),
			],
		});
		plan.folders = vec![
			("/data/own".into(), "/run/media/disk/steamapps".into()),
			("/data/layer".into(), "/run/media/disk/steamapps/common".into()),
		];
		plan.emptied = vec!["/run/media/disk/work".into()];
		let arguments = words(&plan);
		let order = [
			"--ro-bind-try /home /home",
			"--ro-bind /usr /usr",
			"--dir /var/home --symlink var/home /home",
			"--bind /data/profiles/sam /home/alex",
			"--tmpfs /run",
			"--bind-try /run/media/disk /run/media/disk",
			"--ro-bind-try /home/alex/Music /home/alex/Music",
			"--bind-try /usr/local /usr/local",
			"--bind /data/own /run/media/disk/steamapps",
			"--bind /data/layer /run/media/disk/steamapps/common",
			"--tmpfs /run/media/disk/work",
			"--tmpfs /srv/a",
		];
		let places: Vec<usize> = order
			.iter()
			.map(|part| arguments.find(part).unwrap_or_else(|| panic!("{part} in {arguments}")))
			.collect();
		assert!(places.is_sorted(), "{places:?} in {arguments}");
	}
}
