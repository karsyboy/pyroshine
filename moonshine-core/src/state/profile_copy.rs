//! What an older Pyroshine drops from the state file: the records of profiles, and the settings
//! of clients that are about profiles.
//!
//! A version writes the state file with the names it knows. So this version keeps these in a
//! file of their own beside it too, which older versions never touch, and marks the state file
//! ([`StateData::profiles_saved`]). The state file always counts: the copy is used only when the
//! mark is missing, because then another version wrote the state file. The mark is there for as long
//! as the copy is. The copy is written before the state file and deleted before the mark goes, so
//! no interruption brings back what was deleted. The other way round only at the start after another
//! version wrote the state file: until that has everything again, the copy may be the only one that
//! does. A copy that cannot be brought up to date is deleted, or if that fails too, marked as out of
//! date by a file beside it. If the state file cannot be replaced, the copy stays as it was too.
//!
//! There is no copy, and no mark, without a profile, a PIN of the Main profile, or a client that is
//! limited to a profile or may switch between them.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::StateData;
use crate::clients::settings;
use crate::untrusted::read_text;

const HEADER: &str = "# A copy of what state.toml has about profiles, for after an older Pyroshine wrote that file.\n\
                      # Pyroshine replaces this file; changes to it have no effect.\n\n";

/// The longest copy that is read, in bytes. A long list of games is some 100 KiB.
const LONGEST: u64 = 16 << 20;

/// The copy that belongs to the state file at `state`.
fn path(state: &Path) -> PathBuf {
	state.with_file_name("profiles.toml")
}

/// Exists while the copy at `copy` is out of date and could not be deleted.
fn stale_mark(copy: &Path) -> PathBuf {
	copy.with_extension("toml.stale")
}

/// Delete the copy at `copy`, so that nothing comes back from it. Returns whether it is gone.
fn discard(copy: &Path) -> bool {
	let gone = match crate::durable::remove(copy) {
		Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
		_ => Ok(()),
	};
	let is_gone = gone.is_ok();
	if let Err(error) = gone {
		tracing::warn!(path = %copy.display(), %error, "Cannot delete the copy of the profiles' settings; ignoring it");
		if let Err(error) = crate::durable::replace(&stale_mark(copy), b"") {
			tracing::warn!(path = %copy.display(), %error, "Cannot mark the copy of the profiles' settings as out of date");
		}
	} else {
		let _ = std::fs::remove_file(stale_mark(copy));
	}
	is_gone
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProfileCopy {
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	profiles: BTreeMap<String, toml::Table>,
	/// By certificate fingerprint, the settings about profiles as the state file has them.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	clients: BTreeMap<String, toml::Table>,
	/// The PIN of the Main profile, as the state file has it. Without it, an older version would
	/// leave the Main profile open.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	main_profile_pin: Option<String>,
}

/// The copy that belongs to the state file at `state`, if there is one that can be read.
fn read(state: &Path) -> Option<ProfileCopy> {
	let path = path(state);
	if stale_mark(&path).exists() {
		return None;
	}
	let parse = |text: String| {
		let mut copy: toml::Table = toml::from_str(&text)?;
		super::former_names::in_copy(&mut copy);
		copy.try_into()
	};
	let copy = read_text(&path, LONGEST)
		.and_then(|text| parse(text).map_err(|error: toml::de::Error| Error::other(error.to_string())));
	copy.inspect_err(|error| {
		if error.kind() != ErrorKind::NotFound {
			tracing::warn!(path = %path.display(), %error, "Cannot read the copy of the profiles' settings");
		}
	})
	.ok()
}

/// What is recorded of each profile, for who runs without the server's state: in the state file
/// at `state`, and in the copy if an older version wrote that file. Nothing else in the state file
/// has to be readable for that.
pub(crate) fn profiles_in(state: &Path) -> BTreeMap<String, toml::Table> {
	let text = std::fs::read_to_string(state).unwrap_or_default();
	let mut state_file: toml::Table = text.parse().unwrap_or_default();
	super::former_names::in_state_in(&mut state_file, state.parent());
	let saved = state_file.contains_key("profiles_saved");
	let mut profiles = if saved {
		BTreeMap::new()
	} else {
		read(state).unwrap_or_default().profiles
	};
	if let Some(toml::Value::Table(records)) = state_file.remove("profiles") {
		let records = records.into_iter();
		profiles.extend(records.filter_map(|(id, record)| Some((id, record.as_table()?.clone()))));
	}
	profiles
}

/// Write `text` to the copy that belongs to the state file at `state`, or delete it without a text.
/// Returns whether the state file is to have the mark. A copy that cannot be written keeps nobody from
/// changing the state: it only matters after an older version ran, and the next write tries again. Until
/// then there is none.
pub(super) fn save(state: &Path, text: Option<&str>) -> bool {
	let path = path(state);
	let Some(text) = text else {
		return !discard(&path);
	};
	let current = read_text(&path, LONGEST).is_ok_and(|current| current == text);
	let written = if current {
		Ok(())
	} else {
		crate::durable::replace(&path, text.as_bytes())
	};
	match written {
		Ok(()) => {
			let _ = std::fs::remove_file(stale_mark(&path));
		},
		Err(error) => {
			tracing::warn!(path = %path.display(), %error, "Cannot keep a copy of the profiles' settings");
			discard(&path);
		},
	}
	true
}

/// How much came back from the copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Recovered {
	pub profiles: usize,
	pub clients: usize,
}

impl StateData {
	/// Whether there is anything about profiles that an older version drops.
	fn needs_copy(&self) -> bool {
		!self.profiles.is_empty()
			|| self.main_profile_pin.is_some()
			|| self.client_settings.iter().any(|(client, stored)| {
				self.paired_certs.contains(client) && settings::is_new_to_older_versions(stored)
			})
	}

	/// Get ready to be written, and return the text of the copy if there is to be one.
	pub(super) fn prepare_copy(&mut self) -> Result<Option<String>, toml::ser::Error> {
		let needed = self.needs_copy();
		let mut clients = BTreeMap::new();
		for (client, stored) in &mut self.client_settings {
			settings::mark(stored, needed);
			if needed && self.paired_certs.contains(client) {
				let about_profiles = settings::about_profiles(stored);
				if !about_profiles.is_empty() {
					clients.insert(client.clone(), about_profiles);
				}
			}
		}
		self.client_settings.retain(|_, stored| !stored.is_empty());
		if !needed {
			return Ok(None);
		}
		let copy = ProfileCopy {
			profiles: self.profiles.clone(),
			clients,
			main_profile_pin: self.main_profile_pin.clone(),
		};
		Ok(Some(format!("{HEADER}{}", toml::to_string_pretty(&copy)?)))
	}

	/// Take back what an older version dropped when it wrote the state file at `state`, which
	/// this was read from. What it kept or changed stays as it is.
	pub(super) fn recover_profiles(&mut self, state: &Path) -> Recovered {
		let mut recovered = Recovered::default();
		if self.profiles_saved {
			return recovered;
		}
		let Some(copy) = read(state) else {
			return recovered;
		};
		for (id, record) in copy.profiles {
			self.profiles.entry(id).or_insert_with(|| {
				recovered.profiles += 1;
				record
			});
		}
		if self.main_profile_pin.is_none() {
			self.main_profile_pin = copy.main_profile_pin;
		}
		for (client, saved) in copy.clients {
			// One that was revoked meanwhile gets nothing back.
			if self.paired_certs.contains(&client)
				&& settings::recover(self.client_settings.entry(client).or_default(), saved)
			{
				recovered.clients += 1;
			}
		}
		recovered
	}
}

#[cfg(test)]
mod tests {
	use moonshine_management::dto::ClientSettings;

	use super::*;
	use crate::state::PersistentState;

	/// The state file as this version writes it, with two profiles and three clients.
	struct Fixture {
		folder: tempfile::TempDir,
	}

	/// Assigned to these profiles, of which it used `profile` last.
	fn client(profile: Option<&str>, assigned: &[&str]) -> ClientSettings {
		let mut settings = ClientSettings {
			max_bitrate_kbps: Some(20_000),
			profile: profile.map(Into::into),
			profile_choices: assigned.iter().map(|id| id.to_string()).collect(),
			..Default::default()
		};
		settings.settle();
		settings
	}

	/// Kept from Desktop Mode too, for when it gets the Main profile.
	fn limited() -> ClientSettings {
		ClientSettings {
			desktop_mode: false,
			..client(Some("alex"), &["alex", "sam"])
		}
	}

	impl Fixture {
		fn new() -> Self {
			let fixture = Self {
				folder: tempfile::tempdir().unwrap(),
			};
			std::fs::write(
				fixture.path(),
				"unique_id = 'u'\npaired_certs = ['tv', 'phone', 'other']\n",
			)
			.unwrap();
			let state = fixture.load();
			for id in ["alex", "sam"] {
				let record = toml::from_str(&format!("name = '{id}'\nview = 'short'\nfuture = 1")).unwrap();
				state
					.change_profile(id, |stored| {
						*stored = record;
						Ok(())
					})
					.unwrap();
			}
			state.set_client_settings("tv", &limited()).unwrap();
			state.set_client_settings("phone", &client(Some("sam"), &[])).unwrap();
			state.set_client_settings("other", &client(None, &[])).unwrap();
			fixture
		}

		fn path(&self) -> PathBuf {
			self.folder.path().join("state.toml")
		}

		fn copy(&self) -> PathBuf {
			path(&self.path())
		}

		fn load(&self) -> PersistentState {
			PersistentState::load(self.path()).unwrap()
		}

		fn edit(&self, edit: impl FnOnce(&mut toml::Table)) {
			let mut state: toml::Table = std::fs::read_to_string(self.path()).unwrap().parse().unwrap();
			edit(&mut state);
			std::fs::write(self.path(), state.to_string()).unwrap();
		}

		/// As a version that knows clients' settings writes the file, but not profiles: it keeps
		/// the names in a client's settings that it does not know.
		fn before_profiles(&self, edit: impl FnOnce(&mut toml::Table)) {
			self.edit(|state| {
				state.remove("profiles").unwrap();
				state.remove("profiles_saved").unwrap();
				edit(state["client_settings"].as_table_mut().unwrap());
			});
		}

		/// As a version without settings for clients writes it.
		fn before_client_settings(&self) {
			self.edit(|state| {
				for name in ["profiles", "profiles_saved", "client_settings"] {
					state.remove(name).unwrap();
				}
			});
		}
	}

	fn settings_of(state: &PersistentState) -> [ClientSettings; 3] {
		["tv", "phone", "other"].map(|client| state.client_settings(client).unwrap())
	}

	#[test]
	fn an_older_version_finds_the_profile_under_the_name_it_knows() {
		let fixture = Fixture::new();
		let state: toml::Table = std::fs::read_to_string(fixture.path()).unwrap().parse().unwrap();
		for (client, profile) in [("tv", "alex"), ("phone", "sam")] {
			let stored = state["client_settings"][client].as_table().unwrap();
			assert_eq!(stored["steam_profile"].as_str(), Some(profile));
			assert!(!stored.contains_key("profile"));
		}
	}

	/// What a prerelease of 0.27 left, which called profiles consoles: the state file, the copy and
	/// the folder of the layers, each by its former name.
	fn as_a_prerelease_wrote_it(fixture: &Fixture) {
		let former = |text: String| {
			text.replace("profiles", "consoles")
				.replace("profile_", "console_")
				.replace("steam_console", "steam_profile")
		};
		for file in [fixture.path(), fixture.copy()] {
			std::fs::write(&file, former(std::fs::read_to_string(&file).unwrap())).unwrap();
		}
		let folder = fixture.folder.path();
		std::fs::rename(fixture.copy(), folder.join("consoles.toml")).unwrap();
		std::fs::create_dir_all(folder.join("consoles/alex/layers")).unwrap();
	}

	#[test]
	fn what_a_prerelease_called_consoles_is_loaded_as_profiles() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let (profiles, settings) = (state.profiles().unwrap(), settings_of(&state));
		drop(state);
		as_a_prerelease_wrote_it(&fixture);
		let text = std::fs::read_to_string(fixture.path()).unwrap();
		assert!(
			text.contains("[consoles.alex]") && text.contains("console_choices"),
			"{text}"
		);
		assert!(
			text.contains("consoles_saved = true") && !text.contains("profiles"),
			"{text}"
		);

		let state = fixture.load();
		assert_eq!(state.profiles().unwrap(), profiles);
		assert_eq!(settings_of(&state), settings);
		let folder = fixture.folder.path();
		assert!(fixture.copy().exists() && !folder.join("consoles.toml").exists());
		assert!(folder.join("profile-layers/alex/layers").is_dir() && !folder.join("consoles").exists());

		// The first change writes today's names, and nothing of the former ones.
		state.set_client_settings("other", &client(Some("sam"), &[])).unwrap();
		for file in [fixture.path(), fixture.copy()] {
			let text = std::fs::read_to_string(file).unwrap();
			assert!(text.contains("profiles") && !text.contains("console"), "{text}");
		}
		assert_eq!(state.profiles().unwrap(), profiles);
	}

	/// A stable version ran after the prerelease, and dropped what it did not know.
	#[test]
	fn what_an_older_version_dropped_comes_back_from_the_copy_of_a_prerelease() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let (profiles, settings) = (state.profiles().unwrap(), settings_of(&state));
		drop(state);
		as_a_prerelease_wrote_it(&fixture);
		fixture.edit(|state| {
			for name in ["consoles", "consoles_saved", "client_settings"] {
				state.remove(name).unwrap();
			}
		});
		let state = fixture.load();
		assert_eq!(state.profiles().unwrap(), profiles);
		// The bitrate is not in the copy.
		let settings = settings.map(|settings| ClientSettings {
			max_bitrate_kbps: None,
			..settings
		});
		assert_eq!(settings_of(&state), settings);
	}

	/// A prerelease ran after this version. It did not know today's profiles and dropped them, and
	/// made a console of its own, with its mark and its copy. Its mark says nothing about our copy.
	#[test]
	fn what_a_prerelease_dropped_after_this_version_comes_back_beside_what_it_made() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let (mut profiles, settings) = (state.profiles().unwrap(), settings_of(&state));
		drop(state);
		let robin: toml::Table = toml::from_str("name = 'Robin'").unwrap();
		fixture.edit(|state| {
			for name in ["profiles", "profiles_saved", "client_settings"] {
				state.remove(name).unwrap();
			}
			state.insert("consoles_saved".into(), true.into());
			let consoles = toml::Table::from_iter([("robin".to_owned(), robin.clone().into())]);
			state.insert("consoles".into(), consoles.into());
		});
		let folder = fixture.folder.path();
		std::fs::write(folder.join("consoles.toml"), "[consoles.robin]\nname = 'Robin'\n").unwrap();

		profiles.insert("robin".into(), robin);
		assert_eq!(profiles_in(&fixture.path()), profiles, "also for who only reads");
		let state = fixture.load();
		assert_eq!(state.profiles().unwrap(), profiles);
		let settings = settings.map(|settings| ClientSettings {
			max_bitrate_kbps: None,
			..settings
		});
		assert_eq!(settings_of(&state), settings);
		assert!(state.data.read().unwrap().profiles_saved);
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		assert!(
			copy.contains("[profiles.robin]") && copy.contains("[profiles.alex]"),
			"{copy}"
		);
		drop(state);
		// Today's mark is there now, and counts whatever the prerelease left.
		assert!(folder.join("consoles.toml").exists());
		fixture.load().remove_profile("robin", false).unwrap();
		assert_eq!(fixture.load().profiles().unwrap().len(), 2);
	}

	#[test]
	fn what_a_version_before_profiles_drops_comes_back() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let (profiles, settings) = (state.profiles().unwrap(), settings_of(&state));
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		fixture.before_profiles(|_| {});
		assert_eq!(profiles_in(&fixture.path()), profiles, "also for who only reads");
		let state = fixture.load();
		assert_eq!(state.profiles().unwrap(), profiles);
		assert_eq!(settings_of(&state), settings);
		assert!(state.data.read().unwrap().profiles_saved);
		assert_eq!(std::fs::read_to_string(fixture.copy()).unwrap(), copy);
	}

	#[test]
	fn the_profile_that_an_older_version_set_counts() {
		let fixture = Fixture::new();
		fixture.before_profiles(|settings| {
			settings["tv"]["steam_profile"] = "robin".into();
			settings["phone"]
				.as_table_mut()
				.unwrap()
				.remove("steam_profile")
				.unwrap();
			settings["other"]
				.as_table_mut()
				.unwrap()
				.insert("steam_profile".into(), "alex".into());
		});
		let [tv, phone, other] = settings_of(&fixture.load());
		let robin = ClientSettings {
			desktop_mode: false,
			..client(Some("robin"), &["alex", "sam"])
		};
		assert_eq!(tv, robin);
		assert_eq!(phone, client(None, &[]), "it was cleared");
		assert_eq!(other, client(Some("alex"), &[]));
		// Also if that version drops the names it does not know.
		let fixture = Fixture::new();
		fixture.before_profiles(|settings| {
			settings["tv"] = toml::Value::Table(toml::from_str("steam_profile = 'robin'").unwrap());
		});
		let [tv, ..] = settings_of(&fixture.load());
		assert_eq!((tv.profile.as_deref(), tv.desktop_mode), (Some("robin"), false));
		assert_eq!(tv.profile_choices, ["robin", "alex", "sam"]);
	}

	#[test]
	fn what_a_version_without_client_settings_drops_comes_back() {
		let fixture = Fixture::new();
		let profiles = fixture.load().profiles().unwrap();
		fixture.before_client_settings();
		let mut data: StateData = toml::from_str(&std::fs::read_to_string(fixture.path()).unwrap()).unwrap();
		let expected = Recovered {
			profiles: 2,
			clients: 2,
		};
		assert_eq!(data.recover_profiles(&fixture.path()), expected);

		let state = fixture.load();
		assert_eq!(state.profiles().unwrap(), profiles);
		let [tv, phone, other] = settings_of(&state);
		// Its other settings are not about profiles.
		let without_bitrate = |settings: ClientSettings| ClientSettings {
			max_bitrate_kbps: None,
			..settings
		};
		assert_eq!(tv, without_bitrate(limited()));
		assert_eq!(phone, without_bitrate(client(Some("sam"), &[])));
		assert_eq!(other, ClientSettings::default());
	}

	#[test]
	fn the_deleted_and_the_revoked_stay_gone() {
		// Here.
		let fixture = Fixture::new();
		let state = fixture.load();
		state.remove_profile("alex", false).unwrap();
		state.revoke(None, Some("phone")).unwrap();
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		assert!(!copy.contains("alex") && !copy.contains("phone"), "{copy}");
		fixture.before_client_settings();
		let state = fixture.load();
		assert_eq!(state.profiles().unwrap().into_keys().collect::<Vec<_>>(), ["sam"]);
		state.add_paired_cert("phone".into()).unwrap();
		assert_eq!(state.client_settings("phone").unwrap(), ClientSettings::default());

		// In the older version.
		let fixture = Fixture::new();
		fixture.before_client_settings();
		fixture.edit(|state| state["paired_certs"] = toml::Value::Array(vec!["phone".into(), "new".into()]));
		let state = fixture.load();
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		assert!(!copy.contains("tv"), "{copy}");
		for client in ["tv", "new"] {
			assert_eq!(state.client_settings(client).unwrap(), ClientSettings::default());
		}
		assert_eq!(state.client_settings("phone").unwrap().profile.as_deref(), Some("sam"));
	}

	#[test]
	fn without_profiles_the_copy_goes_and_the_state_is_as_before() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let nothing: ClientSettings = toml::from_str("profile_only = true").unwrap();
		state.set_client_settings("other", &nothing).unwrap();
		state.remove_profile("alex", false).unwrap();
		state.remove_profile("sam", false).unwrap();
		assert!(fixture.copy().exists(), "a client has no profile at all");
		state
			.change_client_settings("other", |settings| *settings = ClientSettings::default())
			.unwrap();
		assert!(!fixture.copy().exists());
		let tv = state.client_settings("tv").unwrap();
		assert!(tv.has_main_profile() && !tv.desktop_mode);
		let text = std::fs::read_to_string(fixture.path()).unwrap();
		assert!(!text.contains("profile"), "{text}");

		// A device with a profile alone is what older versions know.
		state.set_client_settings("tv", &client(Some("alex"), &[])).unwrap();
		assert!(!fixture.copy().exists());
		let text = std::fs::read_to_string(fixture.path()).unwrap();
		assert!(
			text.contains("steam_profile") && !text.contains("profile_") && !text.contains("profiles"),
			"{text}"
		);
	}

	/// Whatever the copy says, a state file that this version wrote is right.
	#[test]
	fn an_interrupted_change_brings_nothing_back() {
		let fixture = Fixture::new();
		// Without this client there would be no copy any more in the end.
		let nothing: ClientSettings = toml::from_str("profile_only = true").unwrap();
		fixture.load().set_client_settings("other", &nothing).unwrap();
		let old = std::fs::read_to_string(fixture.copy()).unwrap();
		fixture.load().remove_profile("alex", false).unwrap();
		let new = std::fs::read_to_string(fixture.copy()).unwrap();
		std::fs::write(fixture.copy(), old).unwrap();
		assert!(fixture.load().profile("alex").unwrap().is_none());
		assert_eq!(std::fs::read_to_string(fixture.copy()).unwrap(), new);

		// The copy is written first, so a failure there leaves the state as it can be.
		let state = fixture.load();
		crate::durable::fail_next("rename", libc::ENOSPC);
		assert!(state.remove_profile("sam", false).unwrap());
		assert!(!fixture.copy().exists(), "it still had the profile");
		assert!(fixture.load().profiles().unwrap().is_empty());
		assert!(
			!std::fs::read_to_string(fixture.copy())
				.unwrap()
				.contains("[profiles.sam]")
		);
	}

	/// Until the state file has what came back from the copy, the copy is the only one that has it.
	#[test]
	fn a_full_disk_after_an_older_version_ran_loses_no_profiles() {
		let fixture = Fixture::new();
		let profiles = fixture.load().profiles().unwrap();
		let copy = std::fs::read(fixture.copy()).unwrap();
		fixture.before_client_settings();
		// The copy is to be another one then.
		fixture.edit(|state| state["paired_certs"] = toml::Value::Array(vec!["tv".into()]));
		crate::durable::set_disk_full(true);
		let start = PersistentState::load(fixture.path());
		crate::durable::set_disk_full(false);
		assert!(start.is_err());
		assert!(!stale_mark(&fixture.copy()).exists());
		assert_eq!(std::fs::read(fixture.copy()).unwrap(), copy);
		for operation in ["file_sync", "rename"] {
			crate::durable::fail_next(operation, libc::ENOSPC);
			assert!(PersistentState::load(fixture.path()).is_err(), "{operation}");
			assert_eq!(std::fs::read(fixture.copy()).unwrap(), copy, "{operation}");
		}

		// Space for the state file, but not for the copy.
		crate::durable::fail_after("write", 1, libc::ENOSPC);
		let state = fixture.load();
		assert!(!fixture.copy().exists(), "it is out of date");
		for state in [state, fixture.load()] {
			assert_eq!(state.profiles().unwrap(), profiles);
			let tv = state.client_settings("tv").unwrap();
			assert_eq!(
				(tv.profile_choices, tv.desktop_mode),
				(limited().profile_choices, false)
			);
		}
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		assert!(copy.contains("[clients.tv]") && !copy.contains("phone"), "{copy}");
	}

	/// Neither here nor after an older version.
	#[test]
	fn a_change_that_failed_does_not_come_back_from_the_copy() {
		let fails: [fn(); 3] = [
			|| crate::durable::set_disk_full(true),
			|| crate::durable::fail_next("file_sync", libc::EIO),
			// The second one is that of the state file.
			|| crate::durable::fail_after("rename", 1, libc::EIO),
		];
		for (index, fail) in fails.into_iter().enumerate() {
			// The first thing that needs a copy.
			let folder = tempfile::tempdir().unwrap();
			let path = folder.path().join("state.toml");
			std::fs::write(&path, "unique_id = 'u'\npaired_certs = ['tv']\n").unwrap();
			let state = PersistentState::load(path.clone()).unwrap();
			fail();
			let changed = state.set_client_settings("tv", &limited());
			crate::durable::set_disk_full(false);
			assert!(changed.is_err(), "{index}");
			assert!(!super::path(&path).exists(), "{index}");
			let restarted = PersistentState::load(path).unwrap();
			assert_eq!(
				restarted.client_settings("tv").unwrap(),
				ClientSettings::default(),
				"{index}"
			);

			// One that changes the copy.
			let fixture = Fixture::new();
			let state = fixture.load();
			let before = std::fs::read(fixture.copy()).unwrap();
			fail();
			let removed = state.remove_profile("alex", false);
			crate::durable::set_disk_full(false);
			assert!(removed.is_err(), "{index}");
			assert_eq!(std::fs::read(fixture.copy()).unwrap(), before, "{index}");
			assert!(state.profile("alex").unwrap().is_some(), "{index}");
		}

		// One that ends the need for a copy.
		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("state.toml");
		std::fs::write(&path, "unique_id = 'u'\n[profiles.alex]\nname = 'Alex'\n").unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		let before = std::fs::read(super::path(&path)).unwrap();
		for operation in ["write", "file_sync", "rename"] {
			crate::durable::fail_next(operation, libc::EIO);
			assert!(state.remove_profile("alex", false).is_err(), "{operation}");
			assert_eq!(std::fs::read(super::path(&path)).unwrap(), before, "{operation}");
		}
		assert!(state.remove_profile("alex", false).unwrap());
		assert!(!super::path(&path).exists());
	}

	#[test]
	fn a_copy_that_cannot_be_deleted_is_not_used() {
		let fixture = Fixture::new();
		let state = fixture.load();
		state.remove_profile("alex", false).unwrap();
		state
			.change_client_settings("tv", |settings| *settings = ClientSettings::default())
			.unwrap();
		crate::durable::fail_next("remove", libc::EPERM);
		state.remove_profile("sam", false).unwrap();
		assert!(fixture.copy().exists() && stale_mark(&fixture.copy()).exists());
		assert!(profiles_in(&fixture.path()).is_empty());
		// Also after an older version, which drops the mark in the state file.
		fixture.edit(|state| assert!(state.remove("profiles_saved").is_some()));
		assert!(profiles_in(&fixture.path()).is_empty());
		let state = fixture.load();
		assert!(state.profiles().unwrap().is_empty());
		assert!(!fixture.copy().exists() && !stale_mark(&fixture.copy()).exists());
	}

	#[test]
	fn a_copy_that_is_no_file_or_too_long_is_ignored_and_replaced() {
		use std::os::unix::fs::symlink;
		type Place = fn(&Path);
		let places: [Place; 3] = [
			|copy| rustix::fs::mknodat(rustix::fs::CWD, copy, rustix::fs::FileType::Fifo, 0o600.into(), 0).unwrap(),
			|copy| symlink("/dev/zero", copy).unwrap(),
			|copy| std::fs::File::create(copy).unwrap().set_len(LONGEST + 1).unwrap(),
		];
		for place in places {
			let fixture = Fixture::new();
			fixture.before_profiles(|_| {});
			std::fs::remove_file(fixture.copy()).unwrap();
			place(&fixture.copy());
			assert!(profiles_in(&fixture.path()).is_empty());
			let state = fixture.load();
			assert!(state.profiles().unwrap().is_empty());
			let copy = std::fs::symlink_metadata(fixture.copy()).unwrap();
			assert!(copy.is_file() && copy.len() < 5000);
		}
	}

	#[test]
	fn a_damaged_copy_is_replaced() {
		let fixture = Fixture::new();
		fixture.before_profiles(|_| {});
		std::fs::write(fixture.copy(), "profiles = 5").unwrap();
		let state = fixture.load();
		assert!(state.profiles().unwrap().is_empty());
		assert_eq!(
			state.client_settings("tv").unwrap(),
			limited(),
			"the other version kept them"
		);
		assert!(
			std::fs::read_to_string(fixture.copy())
				.unwrap()
				.contains("[clients.tv]")
		);
	}

	#[test]
	fn a_change_that_changes_nothing_is_none() {
		let fixture = Fixture::new();
		let state = fixture.load();
		for (client, settings) in ["tv", "phone", "other"].into_iter().zip(settings_of(&state)) {
			assert!(!state.set_client_settings(client, &settings).unwrap(), "{client}");
		}
	}
}
