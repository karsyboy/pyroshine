//! Profiles: a home folder of its own for an application in the sandbox.
//!
//! A profile lives in `$XDG_DATA_HOME/moonshine/profiles/<name>` (by default
//! `~/.local/share/moonshine/profiles/<name>`). The sandbox mounts it over the user's home folder,
//! so the application (for example Steam) has its own settings, login and files.

use std::path::{Path, PathBuf};

/// The longest profile name.
const MAX_NAME_LENGTH: usize = 64;

/// Check a profile name. A name becomes a folder name, so it can only hold letters, digits, `_`,
/// `-` and `.`, and it cannot start with `.`. The error quotes the name with control characters
/// escaped: D-Bus disconnects a service that replies with a NUL.
pub fn validate_name(name: &str) -> Result<(), String> {
	if name.is_empty() {
		return Err("A profile name cannot be empty.".to_string());
	}
	if name.len() > MAX_NAME_LENGTH {
		return Err(format!(
			"A profile name cannot be longer than {MAX_NAME_LENGTH} characters."
		));
	}
	if name.starts_with('.') {
		return Err(format!("The profile name {name:?} cannot start with a dot."));
	}
	if let Some(c) = name
		.chars()
		.find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
	{
		return Err(format!(
			"The profile name {name:?} contains {c:?}. Use only letters, digits, \"_\", \"-\" and \".\"."
		));
	}
	Ok(())
}

/// The folder that holds all profiles.
pub fn profiles_dir() -> Option<PathBuf> {
	dirs::data_dir().map(|dir| dir.join("moonshine").join("profiles"))
}

/// The home folder of a profile. The name must be valid (see [`validate_name`]).
pub fn profile_dir(name: &str) -> Result<PathBuf, String> {
	validate_name(name)?;
	let dir =
		profiles_dir().ok_or_else(|| "Cannot find the data folder ($XDG_DATA_HOME or ~/.local/share).".to_string())?;
	Ok(dir.join(name))
}

pub(super) fn make_folders_writable(path: &Path) {
	use std::os::unix::fs::PermissionsExt;
	for entry in walkdir::WalkDir::new(path)
		.follow_links(false)
		.into_iter()
		.filter_map(Result::ok)
	{
		if entry.file_type().is_dir()
			&& let Ok(metadata) = entry.metadata()
		{
			let mut permissions = metadata.permissions();
			permissions.set_mode(permissions.mode() | 0o700);
			let _ = std::fs::set_permissions(entry.path(), permissions);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn valid_names() {
		for name in ["alice", "Alice_2", "a.b-c", "x"] {
			assert_eq!(validate_name(name), Ok(()), "{name}");
		}
	}

	#[test]
	fn invalid_names() {
		for name in ["", ".", "..", ".hidden", "a/b", "../etc", "a b", "é", &"a".repeat(65)] {
			assert!(validate_name(name).is_err(), "{name:?}");
		}
		let error = validate_name("a\0\n").unwrap_err();
		assert!(!error.contains(char::is_control), "{error:?}");
	}

	#[test]
	fn profile_dir_is_under_the_profiles_folder() {
		let dir = profile_dir("alice").unwrap();
		assert!(dir.ends_with("moonshine/profiles/alice"));
		assert!(profile_dir("../alice").is_err());
	}

	#[test]
	fn delete_removes_read_only_folders() {
		use std::os::unix::fs::PermissionsExt;
		let tempdir = tempfile::tempdir().unwrap();
		let locked = tempdir.path().join("profile/runtime/locked");
		std::fs::create_dir_all(&locked).unwrap();
		std::fs::write(locked.join("file"), b"x").unwrap();
		std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
		let path = tempdir.path().join("profile");
		assert!(std::fs::remove_dir_all(&path).is_err());
		make_folders_writable(&path);
		std::fs::remove_dir_all(&path).unwrap();
	}
}
