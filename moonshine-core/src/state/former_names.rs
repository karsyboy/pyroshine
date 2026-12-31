//! The names of the prereleases of 0.27, in which profiles were called consoles.
//!
//! No stable version ever wrote them. What such a prerelease left beside the state file gets
//! today's names when the state is loaded, so that nobody who tried one loses a profile: the names in
//! the state file and in the copy of the profiles' settings, and the folders and files themselves.
//! A name of today always wins over a former one.

use std::path::Path;

/// In the state file, and in a backup: the former name and today's.
const IN_STATE: [(&str, &str); 3] = [
	("consoles", "profiles"),
	("consoles_saved", "profiles_saved"),
	("main_console_icon", "main_profile_icon"),
];
/// In the settings of a client.
const IN_CLIENT_SETTINGS: [(&str, &str); 3] = [
	("console", "profile"),
	("console_choices", "profile_choices"),
	("console_only", "profile_only"),
];
/// Beside the state file. The home folders were always in `profiles`.
const FILES: [(&str, &str); 4] = [
	("consoles.toml", "profiles.toml"),
	("consoles.toml.stale", "profiles.toml.stale"),
	("console-icons", "profile-icons"),
	("consoles", "profile-layers"),
];

fn rename_all(table: &mut toml::Table, names: &[(&str, &str)]) -> bool {
	let mut renamed = false;
	for (former, today) in names {
		if let Some(value) = table.remove(*former) {
			renamed = true;
			if !table.contains_key(*today) {
				table.insert((*today).into(), value);
			}
		}
	}
	renamed
}

fn rename_in_clients(clients: Option<&mut toml::Value>) -> bool {
	let clients = clients.and_then(toml::Value::as_table_mut);
	let settings = clients.into_iter().flat_map(|clients| clients.iter_mut());
	let mut renamed = false;
	for settings in settings.filter_map(|(_, settings)| settings.as_table_mut()) {
		renamed |= rename_all(settings, &IN_CLIENT_SETTINGS);
	}
	renamed
}

/// The mark that the copy of the profiles' settings matches the state file, and the copy that a
/// prerelease meant with it.
const MARK: &str = "consoles_saved";
const COPY: &str = "consoles.toml";

/// Give `state`, the content of a state file, today's names. Returns whether it had a former one.
pub(super) fn in_state(state: &mut toml::Table) -> bool {
	let renamed = rename_all(state, &IN_STATE);
	rename_in_clients(state.get_mut("client_settings")) || renamed
}

/// [`in_state`] for the state file in `folder`. The mark of a prerelease counts only for its own
/// copy, which [`move_files`] gave today's name. Where that copy still has its former name, a copy
/// of this version was there before it: the prerelease ran after this version, knew nothing of
/// today's profiles, and its mark says nothing about their copy. They come back from it.
pub(super) fn in_state_in(state: &mut toml::Table, folder: Option<&Path>) -> bool {
	let apart = folder.is_some_and(|folder| std::fs::symlink_metadata(folder.join(COPY)).is_ok());
	if apart && state.remove(MARK).is_some() {
		tracing::info!(
			"A prerelease ran after this version; reading the profiles that it did not know from their copy"
		);
	}
	in_state(state)
}

/// The same for `copy`, the content of the copy of the profiles' settings.
pub(super) fn in_copy(copy: &mut toml::Table) {
	rename_all(copy, &IN_STATE[..1]);
	rename_in_clients(copy.get_mut("clients"));
}

/// Whether `text`, the content of a state file, has only names of today.
pub(super) fn has_none(text: &str) -> bool {
	text.parse().is_ok_and(|mut state| !in_state(&mut state))
}

/// Give what a prerelease left in `folder`, where the state file is, today's names. Something that
/// has today's name already stays, and so does the former one beside it.
pub(super) fn move_files(folder: &Path) {
	for (former, today) in FILES {
		let (from, to) = (folder.join(former), folder.join(today));
		if std::fs::symlink_metadata(&from).is_err() || std::fs::symlink_metadata(&to).is_ok() {
			continue;
		}
		match std::fs::rename(&from, &to) {
			Ok(()) => {
				tracing::info!(from = %from.display(), to = %to.display(), "Renamed what a prerelease called consoles")
			},
			Err(error) => tracing::error!(
				from = %from.display(), to = %to.display(), %error,
				"Cannot rename what a prerelease called consoles; the profiles are without it until it has that name"
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_names_of_the_prereleases_are_read_as_todays() {
		let mut state: toml::Table = toml::from_str(
			"unique_id = 'u'\nconsoles_saved = true\nmain_console_icon = 'rocket'\n\
			 [consoles.alex]\nname = 'Alex'\n\
			 [client_settings.tv]\nsteam_profile = 'alex'\nconsole_choices = ['alex', '@host']\nconsole_only = false\n\
			 [client_settings.phone]\nconsole = 'alex'\nmax_bitrate_kbps = 9000\n",
		)
		.unwrap();
		assert!(in_state(&mut state));
		let expected: toml::Table = toml::from_str(
			"unique_id = 'u'\nprofiles_saved = true\nmain_profile_icon = 'rocket'\n\
			 [profiles.alex]\nname = 'Alex'\n\
			 [client_settings.tv]\nsteam_profile = 'alex'\nprofile_choices = ['alex', '@host']\nprofile_only = false\n\
			 [client_settings.phone]\nprofile = 'alex'\nmax_bitrate_kbps = 9000\n",
		)
		.unwrap();
		assert_eq!(state, expected);
		assert!(!in_state(&mut state), "nothing is left to rename");

		let mut copy: toml::Table =
			toml::from_str("[consoles.alex]\nname = 'Alex'\n[clients.tv]\nconsole_only = true\n").unwrap();
		in_copy(&mut copy);
		let expected: toml::Table =
			toml::from_str("[profiles.alex]\nname = 'Alex'\n[clients.tv]\nprofile_only = true\n").unwrap();
		assert_eq!(copy, expected);
	}

	/// A prerelease may have run again after this version, and left its names beside today's.
	#[test]
	fn a_name_of_today_wins() {
		let mut state: toml::Table = toml::from_str(
			"[profiles.sam]\nname = 'Sam'\n[consoles.alex]\nname = 'Alex'\n\
			 [client_settings.tv]\nprofile_only = true\nconsole_only = false\n",
		)
		.unwrap();
		assert!(in_state(&mut state));
		let expected: toml::Table =
			toml::from_str("[profiles.sam]\nname = 'Sam'\n[client_settings.tv]\nprofile_only = true\n").unwrap();
		assert_eq!(state, expected);
	}

	#[test]
	fn the_files_of_a_prerelease_get_todays_names_once() {
		let folder = tempfile::tempdir().unwrap();
		let at = |name: &str| folder.path().join(name);
		std::fs::create_dir_all(at("consoles/alex/layers")).unwrap();
		std::fs::create_dir(at("console-icons")).unwrap();
		std::fs::write(at("consoles.toml"), "").unwrap();
		std::fs::create_dir_all(at("profiles/alex")).unwrap();
		move_files(folder.path());
		assert!(at("profile-layers/alex/layers").is_dir() && at("profile-icons").is_dir());
		assert!(at("profiles.toml").is_file() && at("profiles/alex").is_dir());
		for former in ["consoles", "console-icons", "consoles.toml"] {
			assert!(!at(former).exists(), "{former}");
		}

		// The prerelease ran once more.
		std::fs::create_dir_all(at("consoles/sam")).unwrap();
		move_files(folder.path());
		assert!(at("consoles/sam").is_dir() && !at("profile-layers/sam").exists());
		move_files(&at("nowhere"));
	}
}
