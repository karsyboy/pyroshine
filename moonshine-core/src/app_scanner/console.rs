//! Which games a console has, read from its own files.
//!
//! A console's Steam knows its home folder by the path of the host's, so every path that it
//! wrote has to be found on this PC first ([`ConsoleFolders`]). Its part of a shared library
//! outside the home folder is in its layers; the manifests there say which of the games it has.

use std::path::{Component, Path, PathBuf};

use moonshine_management::dto::{ConsoleSettings, ConsoleView, SharedGames};

use super::steam::{self, SteamApplicationScannerConfig};
use super::watch::{Filter, WatchTarget};
use super::{ApplicationScannerConfig, SourceScan, UnitError, expand_path};
use crate::consoles::{ConsolesConfig, STEAM_FOLDERS};
use crate::session::application::ApplicationConfig;
use crate::session::steam_instance::runs_steam;
use crate::untrusted::Folder;

/// In the home folder: where Steam installs itself.
const STEAM: &str = ".local/share/Steam";
/// Steam's name as a Flatpak, which its folder has too.
const FLATPAK: &str = "com.valvesoftware.Steam";
const BIG_PICTURE: &str = "steam://open/bigpicture";
/// As the kernel, for links that lead in a circle.
const MAX_LINKS: usize = 40;

/// Where a console's files are, and what it sees of the others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConsoleFolders {
	pub id: String,
	/// The home folder of the account that runs Pyroshine, in whose place the console has
	pub host_home: PathBuf,
	/// this one.
	pub home: PathBuf,
	/// The console's part of the shared libraries outside the home folder, each in a folder of
	/// its own. `None`: it has no shared games.
	pub layers: Option<PathBuf>,
	/// The shared libraries. `None`: the ones of the host's Steam.
	pub shared: Option<Vec<PathBuf>>,
	/// What it sees outside its home folder besides the system. `None`: everything.
	pub visible: Option<Vec<PathBuf>>,
}

/// A console's Steam and its library folders on this PC.
struct Installation {
	root: PathBuf,
	/// Other folders of a Steam, whose games are listed too.
	others: Vec<PathBuf>,
	libraries: Vec<PathBuf>,
	/// The console has none for this scanner, but for another one.
	is_absent: bool,
	/// Its list of libraries could not be read.
	failure: Option<UnitError>,
}

/// A Steam scanner, with all that read the same console in the order of the configuration.
#[derive(Clone, Copy)]
pub(crate) struct Scanner<'a> {
	pub config: &'a SteamApplicationScannerConfig,
	pub beside: &'a [&'a SteamApplicationScannerConfig],
}

impl<'a> Scanner<'a> {
	fn all(&self) -> Vec<&'a SteamApplicationScannerConfig> {
		if self.beside.is_empty() {
			vec![self.config]
		} else {
			self.beside.to_vec()
		}
	}
}

/// The only one.
impl<'a> From<&'a SteamApplicationScannerConfig> for Scanner<'a> {
	fn from(config: &'a SteamApplicationScannerConfig) -> Self {
		Self { config, beside: &[] }
	}
}

/// The Steams in a console, and whether there is a list of libraries in each.
#[derive(Default)]
struct Steams {
	own: Vec<(PathBuf, bool)>,
	/// Another scanner's.
	of_others: Vec<(PathBuf, bool)>,
}

/// The Steam scanners with this `profile`, in the order of the configuration.
pub(super) fn steam_scanners<'a>(
	scanners: impl Iterator<Item = &'a ApplicationScannerConfig>,
	profile: Option<&str>,
) -> Vec<&'a SteamApplicationScannerConfig> {
	let steam = scanners.filter_map(|scanner| match scanner {
		ApplicationScannerConfig::Steam(config) => Some(config),
		_ => None,
	});
	steam.filter(|config| config.profile.as_deref() == profile).collect()
}

fn names_flatpak(path: &Path) -> bool {
	path.iter().any(|name| name == FLATPAK)
}

/// Whether the scanner's games start with the Flatpak of Steam. Its command says so, or if that is a
/// script, the folder that it reads.
fn is_flatpak(config: &SteamApplicationScannerConfig) -> bool {
	config.command.iter().any(|argument| argument.contains(FLATPAK)) || names_flatpak(&config.library)
}

/// The files of consoles, for the scanners that the configuration runs in one.
#[derive(Clone, Debug)]
pub struct ConsoleFiles {
	/// The state file, with the consoles' settings. Their files are beside it.
	pub state: PathBuf,
	pub config: ConsolesConfig,
}

impl ConsoleFiles {
	/// Where the Steam scanner `config` finds the games of its console. `None` without a console,
	/// and for one that sees the whole disk and has no shared games: a profile, whose files are
	/// what the scanner reads anyway.
	pub(super) fn of(&self, config: &ApplicationScannerConfig) -> Option<ConsoleFolders> {
		let ApplicationScannerConfig::Steam(config) = config else {
			return None;
		};
		let id = config.profile.as_deref()?;
		let console = crate::consoles::on_disk(&self.state, &self.config, id);
		let folders = ConsoleFolders::new(id, &console.settings, console.home, console.layers, &self.config)?;
		(folders.layers.is_some() || folders.visible.is_some()).then_some(folders)
	}
}

impl ConsoleFolders {
	/// The console `id` with its `settings`. `None` without a home folder to put it in.
	pub(crate) fn new(
		id: &str,
		settings: &ConsoleSettings,
		home: PathBuf,
		layers: PathBuf,
		config: &ConsolesConfig,
	) -> Option<Self> {
		// The configuration was checked when it was read.
		let extra_folders = || config.extra_folders().unwrap_or_default();
		Some(Self {
			id: id.to_owned(),
			host_home: dirs::home_dir()?,
			home,
			layers: (settings.shared_games != SharedGames::None).then_some(layers),
			shared: config.library_folders().unwrap_or_default(),
			visible: (settings.view == ConsoleView::Short)
				.then(|| extra_folders().into_iter().map(|folder| folder.path).collect()),
		})
	}

	/// Whether the library that the console's Steam has at `path` is a shared one. The console's
	/// list has it without links, and the configuration may have it by one.
	fn is_shared(&self, path: &Path, shared: &[PathBuf]) -> bool {
		let Some(layers) = self
			.layers
			.as_ref()
			.filter(|layers| crate::consoles::linked_layers(layers).is_none())
		else {
			return false;
		};
		let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
		crate::consoles::own_library(layers, &real).is_dir()
			|| shared
				.iter()
				.any(|shared| shared == path || shared.canonicalize().is_ok_and(|shared| shared == real))
	}

	/// Where `path`, as the console's applications know it, is on this PC. Links lead to where
	/// they lead in the console.
	fn locate(&self, path: &Path) -> PathBuf {
		let mut path = plain(path);
		for _ in 0..MAX_LINKS {
			let Ok(inside) = path.strip_prefix(&self.host_home) else {
				return path;
			};
			let mut found = PathBuf::new();
			let mut parts = inside.components();
			let mut link = None;
			for part in parts.by_ref() {
				if let Ok(target) = std::fs::read_link(self.home.join(&found).join(part)) {
					link = Some(self.host_home.join(&found).join(target));
					break;
				}
				found.push(part);
			}
			match link {
				Some(target) => path = plain(&target.join(parts.as_path())),
				None => return self.home.join(found),
			}
		}
		path
	}

	/// The path that `config` reads, as the console knows it, if that is in the home folder.
	fn scanned(&self, config: &SteamApplicationScannerConfig) -> Option<PathBuf> {
		let path = expand_path(&config.library)?;
		// It may be the console's own folder, typed out.
		let path = match path.strip_prefix(&self.home) {
			Ok(inside) => self.host_home.join(inside),
			Err(_) => path,
		};
		path.starts_with(&self.host_home).then_some(path)
	}

	/// The folders in which the console has a Steam that is the `scanner`'s.
	///
	/// A Steam belongs to the scanner that reads its folder. The console's may be elsewhere, because it
	/// is where the Steam that starts there installs itself: then it belongs to the first scanner that
	/// starts such a Steam, else to the first one. The folder that a scanner reads can also be there
	/// as the console's part of a shared library.
	fn steams(&self, scanner: Scanner) -> Steams {
		let beside = scanner.all();
		let own = beside.iter().position(|config| std::ptr::eq(*config, scanner.config));
		let scanned: Vec<_> = beside.iter().map(|config| self.scanned(config)).collect();
		let roots: Vec<_> = scanned
			.iter()
			.map(|path| path.as_ref().map(|path| self.locate(path)))
			.collect();
		let usual = STEAM_FOLDERS.map(|folder| self.host_home.join(folder));

		let mut steams = Steams::default();
		let mut seen = std::collections::HashSet::new();
		for path in scanned.iter().flatten().chain(&usual) {
			let root = self.locate(path);
			let Some(steamapps) = self.open(&root.join("steamapps")) else {
				continue;
			};
			if !seen.insert(root.clone()) {
				continue;
			}
			let is_scanned = roots.iter().flatten().any(|scanned| *scanned == root);
			let is_own = if is_scanned {
				own.is_some_and(|own| roots[own].as_ref() == Some(&root))
			} else {
				let fits = beside
					.iter()
					.position(|config| is_flatpak(config) == names_flatpak(path));
				own == Some(fits.unwrap_or(0))
			};
			let list = steamapps.find(std::ffi::OsStr::new("libraryfolders.vdf"));
			let has_list = list.is_ok_and(|list| list.is_some());
			let of = if is_own { &mut steams.own } else { &mut steams.of_others };
			of.push((root, has_list));
		}
		// The one in use first.
		steams.own.sort_by_key(|(_, has_list)| !has_list);
		steams
	}

	/// The console's Steam in the place of the one that `scanner` reads. `host_libraries` are the
	/// library folders of the host's Steam.
	fn installation(&self, scanner: Scanner, host_libraries: &[PathBuf]) -> Installation {
		let Steams { own: steams, of_others } = self.steams(scanner);
		let root = steams.first().map(|(root, _)| root.clone()).unwrap_or_else(|| {
			let scanned = self.scanned(scanner.config).map(|path| self.locate(&path));
			let scanned = scanned.filter(|path| path.is_dir());
			scanned.unwrap_or_else(|| self.locate(&self.host_home.join(STEAM)))
		});
		if steams.is_empty() && !of_others.is_empty() {
			return Installation {
				root,
				others: Vec::new(),
				libraries: Vec::new(),
				is_absent: true,
				failure: None,
			};
		}
		let mut failure = None;
		let mut listed = Vec::new();
		for (steam, _) in steams.iter().filter(|(_, has_list)| *has_list) {
			match steam::Reader::Console(&|path| self.open(path)).library_paths(steam) {
				Ok(paths) => listed.extend(paths),
				Err(error) if *steam == root => {
					failure = Some(UnitError::Corrupt(format!(
						"Cannot read the list of library folders of the console {}: {error}",
						self.id
					)));
				},
				Err(error) => tracing::debug!(
					console = self.id,
					"Ignoring the library folders of another Steam: {error}"
				),
			}
		}
		let others: Vec<_> = steams
			.into_iter()
			.map(|(steam, _)| steam)
			.filter(|steam| *steam != root)
			.collect();
		let shared = self.shared.as_deref().unwrap_or(host_libraries);
		let mut libraries = vec![root.clone()];
		libraries.extend(others.iter().cloned());
		for path in listed {
			if path.starts_with(&self.host_home) {
				let library = self.locate(&path);
				// A Steam of its own starts its games by itself.
				if !of_others.contains(&(library.clone(), true)) {
					libraries.push(library);
				}
			} else if self.is_shared(&path, shared) {
				// The console sees its layer there.
			} else if self
				.visible
				.as_ref()
				.is_none_or(|folders| folders.iter().any(|folder| path.starts_with(folder)))
			{
				libraries.push(path);
			}
		}
		let layers = self
			.layers
			.iter()
			.filter(|layers| crate::consoles::linked_layers(layers).is_none())
			.filter_map(|layers| std::fs::read_dir(layers).ok())
			.flatten()
			.flatten();
		let mut layers: Vec<_> = layers.map(|layer| layer.path()).collect();
		layers.sort();
		libraries.extend(layers);
		// What has no games yet is nothing to report. A drive that is not there is.
		libraries.retain(|path| {
			let ours = path.starts_with(&self.home) || self.layers.as_ref().is_some_and(|own| path.starts_with(own));
			!ours || self.open(&path.join("steamapps")).is_some()
		});
		let mut known = std::collections::HashSet::new();
		libraries.retain(|path| known.insert(path.clone()));
		Installation {
			root,
			others,
			libraries,
			is_absent: false,
			failure,
		}
	}

	/// Where `path`, a folder of the console's Steam on this PC, leads. The administrator or Steam
	/// may have put a library's `steamapps` on another disk with a link. Links lead to where they
	/// lead in the console. Its layers have none, as a sync refuses them.
	fn resolve(&self, path: &Path) -> PathBuf {
		let mut path = path.to_path_buf();
		if self.layers.as_ref().is_some_and(|layers| path.starts_with(layers)) {
			return path;
		}
		for _ in 0..MAX_LINKS {
			let known = match path.strip_prefix(&self.home) {
				Ok(inside) => self.host_home.join(inside),
				Err(_) => path,
			};
			path = self.locate(&known);
			match (std::fs::read_link(&path), path.parent()) {
				(Ok(target), Some(parent)) => path = plain(&parent.join(target)),
				_ => break,
			}
		}
		path
	}

	/// The folder that `path` leads to (see [`Self::resolve`]), if it is the console's or one that it
	/// sees.
	fn open(&self, path: &Path) -> Option<Folder> {
		self.open_at(&self.resolve(path))
	}

	/// The folder at `path`. The console may be on, so links are not followed on the way from its
	/// own folders, which its programs cannot replace.
	fn open_at(&self, path: &Path) -> Option<Folder> {
		let own = [Some(&self.home), self.layers.as_ref()];
		let visible = self.visible.iter().flatten();
		for base in own.into_iter().flatten().chain(visible) {
			if let Ok(inside) = path.strip_prefix(base) {
				return Folder::open(base).ok()?.walk(inside).ok()?;
			}
		}
		if self.visible.is_some() {
			return None;
		}
		// It sees the whole disk, but for the host's home, in whose place it has its own.
		let folder = Folder::open(path).ok()?;
		let real = folder.real_path().ok()?;
		let is_in = |folder: &Path| folder.canonicalize().is_ok_and(|folder| real.starts_with(folder));
		(is_in(&self.home) || !is_in(&self.host_home)).then_some(folder)
	}

	/// The content of a file of the console's Steam. `None` when it cannot be read.
	pub(super) fn read(&self, path: &Path, limit: u64) -> Option<Vec<u8>> {
		self.open_at(path.parent()?)?.read(path.file_name()?, limit).ok()?
	}

	/// Everything that [`Self::scan`] reads.
	pub(super) fn watch_targets<'a>(
		&self,
		scanner: impl Into<Scanner<'a>>,
		host_libraries: &[PathBuf],
	) -> Vec<WatchTarget> {
		let steam = self.installation(scanner.into(), host_libraries);
		let mut targets = steam::library_targets(&steam.root, &steam.libraries);
		let lists = steam.others.iter().map(|other| other.join("steamapps"));
		targets.extend(lists.map(|folder| WatchTarget::directory(folder, Filter::Names(&["libraryfolders.vdf"]))));
		for target in &mut targets {
			target.path = self.resolve(&target.path);
		}
		targets
	}

	/// Scan the console's Steam in the way of `scanner`.
	pub(crate) fn scan<'a>(&self, scanner: impl Into<Scanner<'a>>, host_libraries: &[PathBuf]) -> SourceScan {
		let scanner = scanner.into();
		let steam = self.installation(scanner, host_libraries);
		if steam.is_absent {
			return SourceScan::default();
		}
		if let Some(failure) = steam.failure {
			return SourceScan::failed(failure);
		}
		let open = |path: &Path| self.open(path);
		steam::scan_libraries(
			scanner.config,
			steam::Reader::Console(&open),
			&steam.root,
			&steam.libraries,
		)
	}

	/// The root of the console's Steam in the place of the one that `scanner` reads.
	pub(super) fn steam<'a>(&self, scanner: impl Into<Scanner<'a>>) -> PathBuf {
		self.installation(scanner.into(), &[]).root
	}
}

/// `path` without `.` and `..`.
fn plain(path: &Path) -> PathBuf {
	let mut plain = PathBuf::new();
	for part in path.components() {
		match part {
			Component::ParentDir => {
				plain.pop();
			},
			Component::CurDir => {},
			part => plain.push(part),
		}
	}
	plain
}

/// What starts Steam in a console: the configured application that starts it here, else as the
/// games of the first Steam scanner are started, else as in the default configuration.
pub(crate) fn big_picture(manual: &[ApplicationConfig], scanners: &[ApplicationScannerConfig]) -> ApplicationConfig {
	let configured = manual.iter().find(|application| {
		application.mode.is_game()
			&& application.profile.is_none()
			&& runs_steam(&application.command)
			&& super::launcher_target(&application.command).is_none()
	});
	if let Some(application) = configured {
		return application.clone();
	}
	let scanned = scanners.iter().find_map(|scanner| match scanner {
		ApplicationScannerConfig::Steam(config) if config.profile.is_none() => Some(config),
		_ => None,
	});
	match scanned {
		Some(config) => steam::application(config, "Steam".into(), |argument| {
			if argument.contains("{game_id}") {
				BIG_PICTURE.into()
			} else {
				argument.to_owned()
			}
		}),
		None => ApplicationConfig {
			title: "Steam".into(),
			command: ["/usr/bin/steam", "-steamos3", BIG_PICTURE].map(String::from).to_vec(),
			..Default::default()
		},
	}
}

#[cfg(test)]
#[path = "console_tests.rs"]
mod tests;
