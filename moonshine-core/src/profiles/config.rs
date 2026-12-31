//! The `[profiles]` table: what profiles share, and where their files go.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where a profile with the short folder list may write to an extra folder.
const WRITABLE: &str = ":rw";

/// The `[profiles]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilesConfig {
	/// The Steam library folders whose games every profile can play.
	pub shared_libraries: SharedLibraries,

	/// What profiles with the short folder list see of this PC besides the system: `/path` to
	/// read, `/path:rw` to write too. See [`Self::extra_folders`].
	pub extra_folders: Vec<String>,

	/// Where profiles keep what they change in shared libraries outside the home folder. Empty:
	/// in `profile-layers` beside the state file. See [`Self::layers_dir`].
	pub layers_dir: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedLibraries {
	/// Every library of the Steam of the account that runs Pyroshine.
	#[default]
	Auto,
	/// These library folders, each with a `steamapps` folder in it. None: no shared games.
	#[serde(untagged)]
	Folders(Vec<PathBuf>),
}

/// One of [`ProfilesConfig::extra_folders`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraFolder {
	pub path: PathBuf,
	pub writable: bool,
}

/// `path` with `~` and variables expanded, if that is a plain absolute path.
fn expand(path: &str) -> Result<PathBuf, String> {
	let expanded = shellexpand::full(path).map_err(|error| format!("cannot be expanded ({path}: {error})"))?;
	let path = Path::new(expanded.as_ref());
	if !path.is_absolute() {
		return Err(format!("must be an absolute path, not {expanded:?}"));
	}
	if path.components().any(|part| part == Component::ParentDir) {
		return Err(format!("must not contain \"..\": {expanded:?}"));
	}
	Ok(path.to_path_buf())
}

fn extra_folder(entry: &str) -> Result<ExtraFolder, String> {
	let (path, writable) = match entry.strip_suffix(WRITABLE) {
		Some(path) => (path, true),
		None => (entry, false),
	};
	let path = expand(path)?;
	if path.parent().is_none() {
		return Err("must not be the whole file system".into());
	}
	Ok(ExtraFolder { path, writable })
}

impl ProfilesConfig {
	pub(crate) fn validate(&self) -> Result<(), String> {
		self.library_folders()?;
		self.extra_folders()?;
		self.layers_dir().map(|_| ())
	}

	/// The configured library folders, expanded. `None`: the ones Steam knows.
	pub fn library_folders(&self) -> Result<Option<Vec<PathBuf>>, String> {
		let SharedLibraries::Folders(folders) = &self.shared_libraries else {
			return Ok(None);
		};
		folders
			.iter()
			.map(|folder| expand(&folder.to_string_lossy()))
			.collect::<Result<_, _>>()
			.map(Some)
			.map_err(|reason| format!("profiles.shared_libraries: a folder {reason}"))
	}

	pub fn extra_folders(&self) -> Result<Vec<ExtraFolder>, String> {
		self.extra_folders
			.iter()
			.map(|entry| extra_folder(entry))
			.collect::<Result<_, _>>()
			.map_err(|reason| format!("profiles.extra_folders: a folder {reason}"))
	}

	/// The configured folder, expanded. `None`: beside the state file.
	pub fn layers_dir(&self) -> Result<Option<PathBuf>, String> {
		if self.layers_dir.is_empty() {
			return Ok(None);
		}
		expand(&self.layers_dir)
			.map(Some)
			.map_err(|reason| format!("profiles.layers_dir {reason}"))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn read(text: &str) -> ProfilesConfig {
		toml::from_str(text).unwrap()
	}

	#[test]
	fn shared_libraries_are_automatic_listed_or_off() {
		assert_eq!(read("").shared_libraries, SharedLibraries::Auto);
		assert_eq!(read("").validate(), Ok(()));
		assert_eq!(read("shared_libraries = 'auto'"), ProfilesConfig::default());
		let folders = |text| read(text).library_folders().unwrap().unwrap();
		assert_eq!(folders("shared_libraries = []"), Vec::<PathBuf>::new());
		assert_eq!(folders("shared_libraries = ['/games']"), [PathBuf::from("/games")]);
		assert!(toml::from_str::<ProfilesConfig>("shared_libraries = 'some'").is_err());

		// As the file and the editor write them.
		let text = toml::to_string(&ProfilesConfig::default()).unwrap();
		assert!(text.contains("shared_libraries = \"auto\""), "{text}");
		assert_eq!(read(&text), ProfilesConfig::default());
	}

	#[test]
	fn extra_folders_are_read_only_unless_they_say_so() {
		let folders = read("extra_folders = ['/srv/music', '/srv/mods:rw']")
			.extra_folders()
			.unwrap();
		let expected = [("/srv/music", false), ("/srv/mods", true)].map(|(path, writable)| ExtraFolder {
			path: path.into(),
			writable,
		});
		assert_eq!(folders, expected);
	}

	#[test]
	fn unusable_folders_are_refused() {
		for text in [
			"extra_folders = ['music']",
			"extra_folders = ['/']",
			"extra_folders = ['/:rw']",
			"extra_folders = ['/srv/../etc']",
			"extra_folders = ['']",
			"shared_libraries = ['games']",
			"shared_libraries = ['']",
			"layers_dir = 'layers'",
			"layers_dir = '$PYROSHINE_NO_SUCH_VARIABLE/layers'",
		] {
			let error = read(text).validate().unwrap_err();
			assert!(error.starts_with("profiles."), "{text}: {error}");
		}
	}
}
