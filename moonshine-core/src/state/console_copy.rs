//! What an older Pyroshine drops from the state file: the records of consoles, and the settings
//! of clients that are about consoles.
//!
//! A version writes the state file with the names it knows. So this version keeps these in a
//! file of their own beside it too, which older versions never touch, and marks the state file
//! ([`StateData::consoles_saved`]). The state file always counts: the copy is used only when the
//! mark is missing, because then another version wrote the state file. The mark is there for as long
//! as the copy is. The copy is written before the state file and deleted before the mark goes, so
//! no interruption brings back what was deleted. A copy that cannot be brought up to date is
//! deleted, or if that fails too, marked as out of date by a file beside it.
//!
//! There is no copy, and no mark, without a console or a client that is limited to one or may
//! switch between them.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::StateData;
use crate::clients::settings;
use crate::untrusted::read_text;

const HEADER: &str = "# A copy of what state.toml has about consoles, for after an older Pyroshine wrote that file.\n\
                      # Pyroshine replaces this file; changes to it have no effect.\n\n";

/// The longest copy that is read, in bytes. A long list of games is some 100 KiB.
const LONGEST: u64 = 16 << 20;

/// The copy that belongs to the state file at `state`.
fn path(state: &Path) -> PathBuf {
	state.with_file_name("consoles.toml")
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
		tracing::warn!(path = %copy.display(), %error, "Cannot delete the copy of the consoles' settings; ignoring it");
		if let Err(error) = crate::durable::replace(&stale_mark(copy), b"") {
			tracing::warn!(path = %copy.display(), %error, "Cannot mark the copy of the consoles' settings as out of date");
		}
	} else {
		let _ = std::fs::remove_file(stale_mark(copy));
	}
	is_gone
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConsoleCopy {
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	consoles: BTreeMap<String, toml::Table>,
	/// By certificate fingerprint, the settings about consoles as the state file has them.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	clients: BTreeMap<String, toml::Table>,
}

/// The copy that belongs to the state file at `state`, if there is one that can be read.
fn read(state: &Path) -> Option<ConsoleCopy> {
	let path = path(state);
	if stale_mark(&path).exists() {
		return None;
	}
	let copy = read_text(&path, LONGEST)
		.and_then(|text| toml::from_str(&text).map_err(|error| Error::other(error.to_string())));
	copy.inspect_err(|error| {
		if error.kind() != ErrorKind::NotFound {
			tracing::warn!(path = %path.display(), %error, "Cannot read the copy of the consoles' settings");
		}
	})
	.ok()
}

/// What is recorded of each console, for who runs without the server's state: in the state file
/// at `state`, and in the copy if an older version wrote that file. Nothing else in the state file
/// has to be readable for that.
pub(crate) fn consoles_in(state: &Path) -> BTreeMap<String, toml::Table> {
	let text = std::fs::read_to_string(state).unwrap_or_default();
	let mut state_file: toml::Table = text.parse().unwrap_or_default();
	let saved = state_file.contains_key("consoles_saved");
	let mut consoles = if saved {
		BTreeMap::new()
	} else {
		read(state).unwrap_or_default().consoles
	};
	if let Some(toml::Value::Table(records)) = state_file.remove("consoles") {
		let records = records.into_iter();
		consoles.extend(records.filter_map(|(id, record)| Some((id, record.as_table()?.clone()))));
	}
	consoles
}

/// How much came back from the copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Recovered {
	pub consoles: usize,
	pub clients: usize,
}

impl StateData {
	/// Whether there is anything about consoles that an older version drops.
	fn needs_copy(&self) -> bool {
		!self.consoles.is_empty()
			|| self.client_settings.iter().any(|(client, stored)| {
				self.paired_certs.contains(client) && settings::is_new_to_older_versions(stored)
			})
	}

	/// Get ready to be written, and return the text of the copy if there is to be one.
	fn prepare_copy(&mut self) -> Result<Option<String>, toml::ser::Error> {
		let needed = self.needs_copy();
		let mut clients = BTreeMap::new();
		for (client, stored) in &mut self.client_settings {
			settings::mark(stored, needed);
			if needed && self.paired_certs.contains(client) {
				let about_consoles = settings::about_consoles(stored);
				if !about_consoles.is_empty() {
					clients.insert(client.clone(), about_consoles);
				}
			}
		}
		self.client_settings.retain(|_, stored| !stored.is_empty());
		if !needed {
			return Ok(None);
		}
		let copy = ConsoleCopy {
			consoles: self.consoles.clone(),
			clients,
		};
		Ok(Some(format!("{HEADER}{}", toml::to_string_pretty(&copy)?)))
	}

	/// Write or delete the copy, before this is written to the state file at `state`. A copy
	/// that cannot be written keeps nobody from changing the state: it only matters after an
	/// older version ran, and the next write tries again. Until then there is none.
	pub(super) fn save_consoles(&mut self, state: &Path) -> Result<(), toml::ser::Error> {
		let path = path(state);
		let text = self.prepare_copy()?;
		self.consoles_saved = true;
		let Some(text) = text else {
			self.consoles_saved = !discard(&path);
			return Ok(());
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
				tracing::warn!(path = %path.display(), %error, "Cannot keep a copy of the consoles' settings");
				discard(&path);
			},
		}
		Ok(())
	}

	/// Take back what an older version dropped when it wrote the state file at `state`, which
	/// this was read from. What it kept or changed stays as it is.
	pub(super) fn recover_consoles(&mut self, state: &Path) -> Recovered {
		let mut recovered = Recovered::default();
		if self.consoles_saved {
			return recovered;
		}
		let Some(copy) = read(state) else {
			return recovered;
		};
		for (id, record) in copy.consoles {
			self.consoles.entry(id).or_insert_with(|| {
				recovered.consoles += 1;
				record
			});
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

	/// The state file as this version writes it, with two consoles and three clients.
	struct Fixture {
		folder: tempfile::TempDir,
	}

	/// Assigned to these consoles, of which it used `console` last.
	fn client(console: Option<&str>, assigned: &[&str]) -> ClientSettings {
		let mut settings = ClientSettings {
			max_bitrate_kbps: Some(20_000),
			console: console.map(Into::into),
			console_choices: assigned.iter().map(|id| id.to_string()).collect(),
			..Default::default()
		};
		settings.settle();
		settings
	}

	/// Kept from Desktop Mode too, for when it gets the Main console.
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
					.change_console(id, |stored| {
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

		/// As a version that knows clients' settings writes the file, but not consoles: it keeps
		/// the names in a client's settings that it does not know.
		fn before_consoles(&self, edit: impl FnOnce(&mut toml::Table)) {
			self.edit(|state| {
				state.remove("consoles").unwrap();
				state.remove("consoles_saved").unwrap();
				edit(state["client_settings"].as_table_mut().unwrap());
			});
		}

		/// As a version without settings for clients writes it.
		fn before_client_settings(&self) {
			self.edit(|state| {
				for name in ["consoles", "consoles_saved", "client_settings"] {
					state.remove(name).unwrap();
				}
			});
		}
	}

	fn settings_of(state: &PersistentState) -> [ClientSettings; 3] {
		["tv", "phone", "other"].map(|client| state.client_settings(client).unwrap())
	}

	#[test]
	fn an_older_version_finds_the_console_under_the_name_it_knows() {
		let fixture = Fixture::new();
		let state: toml::Table = std::fs::read_to_string(fixture.path()).unwrap().parse().unwrap();
		for (client, console) in [("tv", "alex"), ("phone", "sam")] {
			let stored = state["client_settings"][client].as_table().unwrap();
			assert_eq!(stored["steam_profile"].as_str(), Some(console));
			assert!(!stored.contains_key("console"));
		}
	}

	#[test]
	fn what_a_version_before_consoles_drops_comes_back() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let (consoles, settings) = (state.consoles().unwrap(), settings_of(&state));
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		fixture.before_consoles(|_| {});
		assert_eq!(consoles_in(&fixture.path()), consoles, "also for who only reads");
		let state = fixture.load();
		assert_eq!(state.consoles().unwrap(), consoles);
		assert_eq!(settings_of(&state), settings);
		assert!(state.data.read().unwrap().consoles_saved);
		assert_eq!(std::fs::read_to_string(fixture.copy()).unwrap(), copy);
	}

	#[test]
	fn the_console_that_an_older_version_set_counts() {
		let fixture = Fixture::new();
		fixture.before_consoles(|settings| {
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
		fixture.before_consoles(|settings| {
			settings["tv"] = toml::Value::Table(toml::from_str("steam_profile = 'robin'").unwrap());
		});
		let [tv, ..] = settings_of(&fixture.load());
		assert_eq!((tv.console.as_deref(), tv.desktop_mode), (Some("robin"), false));
		assert_eq!(tv.console_choices, ["robin", "alex", "sam"]);
	}

	#[test]
	fn what_a_version_without_client_settings_drops_comes_back() {
		let fixture = Fixture::new();
		let consoles = fixture.load().consoles().unwrap();
		fixture.before_client_settings();
		let mut data: StateData = toml::from_str(&std::fs::read_to_string(fixture.path()).unwrap()).unwrap();
		let expected = Recovered {
			consoles: 2,
			clients: 2,
		};
		assert_eq!(data.recover_consoles(&fixture.path()), expected);

		let state = fixture.load();
		assert_eq!(state.consoles().unwrap(), consoles);
		let [tv, phone, other] = settings_of(&state);
		// Its other settings are not about consoles.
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
		state.remove_console("alex").unwrap();
		state.revoke(None, Some("phone")).unwrap();
		let copy = std::fs::read_to_string(fixture.copy()).unwrap();
		assert!(!copy.contains("alex") && !copy.contains("phone"), "{copy}");
		fixture.before_client_settings();
		let state = fixture.load();
		assert_eq!(state.consoles().unwrap().into_keys().collect::<Vec<_>>(), ["sam"]);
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
		assert_eq!(state.client_settings("phone").unwrap().console.as_deref(), Some("sam"));
	}

	#[test]
	fn without_consoles_the_copy_goes_and_the_state_is_as_before() {
		let fixture = Fixture::new();
		let state = fixture.load();
		let nothing: ClientSettings = toml::from_str("console_only = true").unwrap();
		state.set_client_settings("other", &nothing).unwrap();
		state.remove_console("alex").unwrap();
		state.remove_console("sam").unwrap();
		assert!(fixture.copy().exists(), "a client has no console at all");
		state
			.change_client_settings("other", |settings| *settings = ClientSettings::default())
			.unwrap();
		assert!(!fixture.copy().exists());
		let tv = state.client_settings("tv").unwrap();
		assert!(tv.has_main_console() && !tv.desktop_mode);
		let text = std::fs::read_to_string(fixture.path()).unwrap();
		assert!(!text.contains("console"), "{text}");

		// A device with a profile alone is what older versions know.
		state.set_client_settings("tv", &client(Some("alex"), &[])).unwrap();
		assert!(!fixture.copy().exists());
		let text = std::fs::read_to_string(fixture.path()).unwrap();
		assert!(text.contains("steam_profile") && !text.contains("console"), "{text}");
	}

	/// Whatever the copy says, a state file that this version wrote is right.
	#[test]
	fn an_interrupted_change_brings_nothing_back() {
		let fixture = Fixture::new();
		// Without this client there would be no copy any more in the end.
		let nothing: ClientSettings = toml::from_str("console_only = true").unwrap();
		fixture.load().set_client_settings("other", &nothing).unwrap();
		let old = std::fs::read_to_string(fixture.copy()).unwrap();
		fixture.load().remove_console("alex").unwrap();
		let new = std::fs::read_to_string(fixture.copy()).unwrap();
		std::fs::write(fixture.copy(), old).unwrap();
		assert!(fixture.load().console("alex").unwrap().is_none());
		assert_eq!(std::fs::read_to_string(fixture.copy()).unwrap(), new);

		// The copy is written first, so a failure there leaves the state as it can be.
		let state = fixture.load();
		crate::durable::fail_next("rename", libc::ENOSPC);
		assert!(state.remove_console("sam").unwrap());
		assert!(!fixture.copy().exists(), "it still had the console");
		assert!(fixture.load().consoles().unwrap().is_empty());
		assert!(
			!std::fs::read_to_string(fixture.copy())
				.unwrap()
				.contains("[consoles.sam]")
		);
	}

	#[test]
	fn a_copy_that_cannot_be_deleted_is_not_used() {
		let fixture = Fixture::new();
		let state = fixture.load();
		state.remove_console("alex").unwrap();
		state
			.change_client_settings("tv", |settings| *settings = ClientSettings::default())
			.unwrap();
		crate::durable::fail_next("remove", libc::EPERM);
		state.remove_console("sam").unwrap();
		assert!(fixture.copy().exists() && stale_mark(&fixture.copy()).exists());
		assert!(consoles_in(&fixture.path()).is_empty());
		// Also after an older version, which drops the mark in the state file.
		fixture.edit(|state| assert!(state.remove("consoles_saved").is_some()));
		assert!(consoles_in(&fixture.path()).is_empty());
		let state = fixture.load();
		assert!(state.consoles().unwrap().is_empty());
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
			fixture.before_consoles(|_| {});
			std::fs::remove_file(fixture.copy()).unwrap();
			place(&fixture.copy());
			assert!(consoles_in(&fixture.path()).is_empty());
			let state = fixture.load();
			assert!(state.consoles().unwrap().is_empty());
			let copy = std::fs::symlink_metadata(fixture.copy()).unwrap();
			assert!(copy.is_file() && copy.len() < 5000);
		}
	}

	#[test]
	fn a_damaged_copy_is_replaced() {
		let fixture = Fixture::new();
		fixture.before_consoles(|_| {});
		std::fs::write(fixture.copy(), "consoles = 5").unwrap();
		let state = fixture.load();
		assert!(state.consoles().unwrap().is_empty());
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
