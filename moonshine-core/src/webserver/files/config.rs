//! `[files]`: file transfer with paired clients.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// In MiB.
pub(crate) const FILE_LIMITS: std::ops::RangeInclusive<u64> = 1..=1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesConfig {
	/// Let clients with the permissions send files to the transfer folder and
	/// take them from it.
	pub transfer: bool,

	/// The transfer folder. `~` and environment variables are expanded. Without
	/// it, `Pyroshine` in the user's download folder.
	pub folder: Option<PathBuf>,

	/// The largest file a client may send, in MiB.
	pub max_file_mib: u64,

	/// Folders that clients with the permissions browse.
	#[serde(rename = "shared_folder")]
	pub shared_folders: Vec<SharedFolder>,
}

impl Default for FilesConfig {
	fn default() -> Self {
		Self {
			transfer: false,
			folder: None,
			max_file_mib: 4096,
			shared_folders: Vec::new(),
		}
	}
}

/// One `[[files.shared_folder]]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedFolder {
	/// What clients call it.
	pub name: String,
	/// `~` and environment variables are expanded.
	pub path: PathBuf,
	/// Clients that may send files may put some in here.
	#[serde(default)]
	pub write: bool,
	/// The certificate fingerprints of the clients that see it; empty for every
	/// client that may take files. No names: a new client chooses its own.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub devices: Vec<String>,
}

fn expand(path: &Path) -> Option<PathBuf> {
	let expanded = shellexpand::full(path.to_str()?).ok()?;
	Some(PathBuf::from(expanded.as_ref()))
}

/// Where Pyroshine keeps its private key and its trust.
fn own_folders() -> impl Iterator<Item = PathBuf> {
	[dirs::config_dir(), dirs::data_dir()]
		.into_iter()
		.flatten()
		.map(|folder| folder.join("moonshine"))
}

fn check_folder(setting: &str, path: &Path) -> Result<(), String> {
	let folder = expand(path).ok_or_else(|| format!("{setting} '{}' cannot be expanded", path.display()))?;
	if !folder.is_absolute() {
		return Err(format!("{setting} '{}' is not an absolute path", path.display()));
	}
	// Where links lead to, if it is there yet.
	let folder = folder.canonicalize().unwrap_or(folder);
	if folder.parent().is_none() {
		return Err(format!("{setting} must not be the whole file system"));
	}
	for own in own_folders() {
		if folder.starts_with(own.canonicalize().unwrap_or(own)) {
			return Err(format!(
				"{setting} must not be in the folder with Pyroshine's own files"
			));
		}
	}
	Ok(())
}

impl FilesConfig {
	pub(crate) fn validate(&self) -> Result<(), String> {
		if !FILE_LIMITS.contains(&self.max_file_mib) {
			let (least, most) = (FILE_LIMITS.start(), FILE_LIMITS.end());
			return Err(format!("files.max_file_mib must be between {least} and {most}"));
		}
		if let Some(folder) = &self.folder {
			check_folder("files.folder", folder)?;
		}
		for (index, folder) in self.shared_folders.iter().enumerate() {
			let setting = format!("files.shared_folder[{index}]");
			let name = folder.name.trim();
			if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
				return Err(format!("{setting}.name must have 1 to 64 characters"));
			}
			check_folder(&format!("{setting}.path"), &folder.path)?;
			if self.shared_folders[..index]
				.iter()
				.any(|other| other.path == folder.path)
			{
				return Err(format!("{setting}.path is shared twice"));
			}
			let fingerprint = |device: &&String| device.len() == 64 && device.bytes().all(|c| c.is_ascii_hexdigit());
			if let Some(device) = folder.devices.iter().find(|device| !fingerprint(device)) {
				return Err(format!(
					"{setting}.devices: '{device}' is not the fingerprint of a client's certificate"
				));
			}
		}
		Ok(())
	}

	pub(super) fn folder(&self) -> Option<PathBuf> {
		match &self.folder {
			Some(folder) => expand(folder),
			None => dirs::download_dir()
				.or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
				.map(|downloads| downloads.join("Pyroshine")),
		}
	}

	pub(super) fn max_bytes(&self) -> u64 {
		self.max_file_mib.saturating_mul(1024 * 1024)
	}
}

impl SharedFolder {
	/// Its name in requests, which stays when the user names it otherwise.
	pub(super) fn id(&self) -> String {
		hex::encode(&Sha256::digest(self.path.as_os_str().as_encoded_bytes())[..8])
	}

	pub(super) fn path(&self) -> Option<PathBuf> {
		expand(&self.path)
	}

	pub(super) fn is_for(&self, client: &str) -> bool {
		self.devices.is_empty() || self.devices.iter().any(|device| device.eq_ignore_ascii_case(client))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn shared(path: &str, devices: &[&str]) -> FilesConfig {
		FilesConfig {
			shared_folders: vec![SharedFolder {
				name: "Music".into(),
				path: path.into(),
				write: false,
				devices: devices.iter().map(|device| device.to_string()).collect(),
			}],
			..Default::default()
		}
	}

	#[test]
	fn nothing_is_shared_by_default() {
		let config: FilesConfig = toml::from_str("").unwrap();
		assert_eq!(config, FilesConfig::default());
		assert!(!config.transfer && config.shared_folders.is_empty());
		assert_eq!(config.validate(), Ok(()));
	}

	#[test]
	fn folders_that_would_give_away_too_much_are_refused() {
		assert_eq!(shared("/srv/music", &[]).validate(), Ok(()));
		assert_eq!(shared("~/Music", &[&"aB".repeat(32)]).validate(), Ok(()));
		let own: Vec<_> = own_folders().map(|own| own.join("x").display().to_string()).collect();
		assert_eq!(own.len(), 2);
		for path in ["/", "/..", "Music", "", "$NO_SUCH_VARIABLE_HERE/x", &own[0], &own[1]] {
			assert!(shared(path, &[]).validate().is_err(), "{path}");
			let folder = FilesConfig {
				folder: Some(path.into()),
				..Default::default()
			};
			assert!(folder.validate().is_err(), "{path}");
		}
		// A link does not hide where it leads.
		let directory = tempfile::tempdir().unwrap();
		let link = directory.path().join("link");
		std::os::unix::fs::symlink("/", &link).unwrap();
		assert!(shared(link.to_str().unwrap(), &[]).validate().is_err());
		// A name is no proof of who a client is.
		assert!(shared("/srv/music", &["Phone"]).validate().is_err());
		let mut twice = shared("/srv/music", &[]);
		twice.shared_folders.push(twice.shared_folders[0].clone());
		assert!(twice.validate().is_err());
		for name in ["", " ", "a\nb", &"n".repeat(65)] {
			let mut named = shared("/srv/music", &[]);
			named.shared_folders[0].name = name.into();
			assert!(named.validate().is_err(), "{name:?}");
		}
		for size in [0, u64::MAX] {
			let config = FilesConfig {
				max_file_mib: size,
				..Default::default()
			};
			assert!(config.validate().is_err());
		}
	}
}
