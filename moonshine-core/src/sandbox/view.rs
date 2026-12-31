//! How much of the computer an application in the sandbox sees.
//!
//! [`View::Whole`] shows the whole disk, as the application's user sees it. [`View::Short`] shows a
//! list of folders and nothing else: the system's own files (read-only), a home folder of the
//! application's own, and the folders that the administrator adds. The list is made from what exists
//! on this computer, so that it holds on distributions with a merged `/usr`, on ones that keep
//! `/home` and `/opt` under `/var`, and on NixOS.
//!
//! The short view keeps well-behaved programs apart. Like the rest of the sandbox, it is not a
//! security boundary: everything runs as the same user.

use std::path::{Path, PathBuf};

use super::hostdev::Entry;

/// What an application sees of the computer's files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum View {
	/// The whole disk, writable where the user may write. The default.
	#[default]
	Whole,
	/// The system's files, read-only, and the application's own home folder. Needs a home of its own
	/// (`LaunchSpec::profile_home`).
	Short {
		/// More folders to show.
		extra: Vec<ExtraFolder>,
	},
}

/// A folder (or file) of the computer that the short view also shows, at the same path. One that does
/// not exist when an application starts is left out, as a disk may not be connected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraFolder {
	pub path: PathBuf,
	pub writable: bool,
}

impl ExtraFolder {
	/// Read `/path` (read-only) or `/path:rw`.
	pub fn parse(text: &str) -> Result<Self, String> {
		let (path, writable) = match text.strip_suffix(":rw") {
			Some(path) => (path, true),
			None => (text, false),
		};
		if !Path::new(path).is_absolute() {
			return Err(format!("{text:?} is not an absolute path"));
		}
		Ok(Self {
			path: path.into(),
			writable,
		})
	}
}

/// A folder of the application's own, shown at another path, in both views. It is made when it does
/// not exist, and refused when it is a link or below one (see `LaunchSpec::own_roots`). For example the `steamapps` folder that a profile has for a shared library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnFolder {
	pub own: PathBuf,
	pub at: PathBuf,
}

/// The folders at the root that hold the system's programs, libraries and settings.
const SYSTEM: &[&str] = &[
	"/usr", "/etc", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/opt", // NixOS and Guix.
	"/nix", "/gnu",
];

/// What programs read in `/var`: the machine's ID, the font cache, the certificates that openSUSE's
/// `/etc/ssl` links to, the users of a directory service, and `/usr/local` of Fedora's image-based
/// systems.
const VAR: &[&str] = &[
	"/var/cache/fontconfig",
	"/var/lib/ca-certificates",
	"/var/lib/dbus",
	"/var/lib/sss",
	"/var/usrlocal",
];

/// The entries of `/run` in a profile: name resolution, what programs ask of systemd (see [`SYSTEMD`]),
/// and the graphics drivers and programs of NixOS. Not `/run/media` (other disks) and not the sockets
/// of services that give access to the whole disk, such as Docker's. Nor `/run/lock`, where everybody may
/// leave files on some systems: the sandbox has one of its own.
const RUN: &[&str] = &[
	"NetworkManager",
	"avahi-daemon",
	"booted-system",
	"connman",
	"current-system",
	"nscd",
	"nvidia-persistenced",
	"opengl-driver",
	"opengl-driver-32",
	"resolvconf",
	"systemd",
	"wrappers",
];

/// The system's files in the short view, sorted. An [`Entry::Bind`] is read-only.
pub(super) fn system_entries() -> Vec<Entry> {
	entries_in(Path::new("/"), SYSTEM, VAR)
}

/// The entries of `names` and `var` that exist under `root` (`/`, but for tests).
fn entries_in(root: &Path, names: &[&str], var: &[&str]) -> Vec<Entry> {
	let on_disk = |path: &str| root.join(path.trim_start_matches('/'));
	let mut binds: Vec<PathBuf> = Vec::new();
	let mut links = Vec::new();
	for name in names {
		let path = on_disk(name);
		let Ok(metadata) = path.symlink_metadata() else {
			continue;
		};
		if !metadata.is_symlink() {
			binds.push(name.into());
			continue;
		}
		let (Ok(target), Ok(resolved)) = (std::fs::read_link(&path), path.canonicalize()) else {
			continue;
		};
		links.push(Entry::Symlink(name.into(), target));
		// `/bin` links into `/usr`, but `/opt` can link to `/var/opt`.
		if let Ok(resolved) = resolved.strip_prefix(root) {
			binds.push(Path::new("/").join(resolved));
		}
	}
	binds.extend(var.iter().filter(|name| on_disk(name).exists()).map(PathBuf::from));
	binds.sort();
	// A folder brings everything below it.
	let mut kept: Vec<PathBuf> = Vec::new();
	for path in binds {
		if !kept.last().is_some_and(|last| path.starts_with(last)) {
			kept.push(path);
		}
	}
	kept.into_iter().map(Entry::Bind).chain(links).collect()
}

/// What a profile keeps of `/run/systemd`: name resolution, the journal, and what tells programs that
/// systemd runs. Not the sockets of its services, logind's and the manager's among them.
///
/// Nor `userdb`, where programs look up users: a caller with the user's own ID, as the ones in a profile
/// have, also gets the hash of their password (`userwork.c` and `homed-varlink.c` in systemd's source).
/// A profile gets the user's name another way (`launcher/users.rs`).
const SYSTEMD: &[&str] = &["journal", "netif", "resolve", "seats", "sessions", "system", "users"];

/// The entries of `/run` that a profile with the whole view keeps besides [`RUN`]: other disks.
const RUN_OF_THE_WHOLE_VIEW: &[&str] = &["media", "mount"];

/// The entries of the host's `/run` (see `launcher::mounts::run_entries`) that a profile keeps, and the
/// one that `/etc/resolv.conf` leads to.
///
/// It is a list of what is kept, since other services have their sockets there too, and some give the
/// user more rights than a profile should have. The system bus is one: logind lets a user end all of
/// their logins, and does not ask who in particular calls (`bus_user_method_kill` and
/// `check_good_user` in systemd's source).
pub(super) fn keep_run_entries(entries: &mut Vec<(PathBuf, Option<PathBuf>)>, whole: bool) {
	let resolver = Path::new("/etc/resolv.conf").canonicalize().ok();
	entries.retain(|(path, _)| {
		let is_in = |names: &[&str]| {
			path.file_name()
				.is_some_and(|name| names.iter().any(|kept| name == *kept))
		};
		is_in(RUN)
			|| (whole && is_in(RUN_OF_THE_WHOLE_VIEW))
			|| resolver.as_deref().is_some_and(|file| file.starts_with(path))
	});
	if let Some(at) = entries.iter().position(|(path, _)| path.ends_with("systemd")) {
		let (systemd, _) = entries.remove(at);
		let kept = SYSTEMD
			.iter()
			.map(|name| systemd.join(name))
			.filter(|path| path.exists());
		entries.splice(at..at, kept.map(|path| (path, None)));
	}
}

/// The extra folders that exist.
pub(super) fn existing(extra: &[ExtraFolder]) -> Vec<ExtraFolder> {
	extra
		.iter()
		.filter(|folder| {
			let exists = folder.path.exists();
			if !exists {
				tracing::warn!(
					"The folder {} does not exist, so the application does not see it.",
					folder.path.display()
				);
			}
			exists
		})
		.cloned()
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::symlink;

	#[test]
	fn extra_folders_are_read_only_unless_they_say_so() {
		let folder = |path: &str, writable| ExtraFolder {
			path: path.into(),
			writable,
		};
		assert_eq!(ExtraFolder::parse("/mnt/games"), Ok(folder("/mnt/games", false)));
		assert_eq!(ExtraFolder::parse("/mnt/games:rw"), Ok(folder("/mnt/games", true)));
		assert_eq!(ExtraFolder::parse("/mnt/a:b"), Ok(folder("/mnt/a:b", false)));
		assert!(ExtraFolder::parse("games").is_err());
		assert!(ExtraFolder::parse(":rw").is_err());
	}

	fn bind(path: &str) -> Entry {
		Entry::Bind(path.into())
	}

	fn link(path: &str, target: &str) -> Entry {
		Entry::Symlink(path.into(), target.into())
	}

	fn root(folders: &[&str], links: &[(&str, &str)]) -> tempfile::TempDir {
		let root = tempfile::tempdir().unwrap();
		for folder in folders {
			std::fs::create_dir_all(root.path().join(folder)).unwrap();
		}
		for (path, target) in links {
			symlink(target, root.path().join(path)).unwrap();
		}
		root
	}

	#[test]
	fn the_system_is_taken_as_it_is_on_each_distribution() {
		// Arch, Fedora and Ubuntu 24.04: everything is in /usr.
		let merged = root(
			&[
				"usr/bin",
				"usr/lib",
				"usr/lib64",
				"etc",
				"opt",
				"mnt",
				"srv",
				"var/lib/dbus",
				"var/log",
			],
			&[
				("bin", "usr/bin"),
				("sbin", "usr/bin"),
				("lib", "usr/lib"),
				("lib64", "usr/lib64"),
			],
		);
		let root_path = merged.path().canonicalize().unwrap();
		assert_eq!(
			entries_in(&root_path, SYSTEM, VAR),
			[
				bind("/etc"),
				bind("/opt"),
				bind("/usr"),
				bind("/var/lib/dbus"),
				link("/bin", "usr/bin"),
				link("/sbin", "usr/bin"),
				link("/lib", "usr/lib"),
				link("/lib64", "usr/lib64"),
			]
		);
		// NixOS: small real folders that link into the store.
		let nixos = root(&["bin", "usr/bin", "lib64", "etc", "nix/store"], &[]);
		let root_path = nixos.path().canonicalize().unwrap();
		assert_eq!(
			entries_in(&root_path, SYSTEM, VAR),
			[bind("/bin"), bind("/etc"), bind("/lib64"), bind("/nix"), bind("/usr")]
		);
		// Fedora's image-based systems: /opt is elsewhere.
		let image = root(&["usr/lib", "var/opt"], &[("lib", "usr/lib"), ("opt", "var/opt")]);
		let root_path = image.path().canonicalize().unwrap();
		assert_eq!(
			entries_in(&root_path, SYSTEM, VAR),
			[
				bind("/usr"),
				bind("/var/opt"),
				link("/lib", "usr/lib"),
				link("/opt", "var/opt")
			]
		);
	}

	#[test]
	fn a_profile_keeps_only_what_is_listed_of_run() {
		let run = tempfile::tempdir().unwrap();
		for path in [
			"systemd/resolve",
			"systemd/system",
			"systemd/machine",
			"systemd/userdb/io.systemd.Multiplexer",
		] {
			std::fs::create_dir_all(run.path().join(path)).unwrap();
		}
		let entries = |names: &[&str]| -> Vec<_> { names.iter().map(|name| (run.path().join(name), None)).collect() };
		for whole in [false, true] {
			let mut shown = entries(&[
				"current-system",
				"dbus",
				"docker.sock",
				"media",
				"mount",
				"screen",
				"systemd",
				"user",
				"varlink",
			]);
			keep_run_entries(&mut shown, whole);
			let systemd = ["systemd/resolve", "systemd/system"];
			let disks: &[&str] = if whole { &["media", "mount"] } else { &[] };
			assert_eq!(
				shown,
				entries(&[&["current-system"], disks, &systemd].concat()),
				"{whole}"
			);
		}
	}
}
