//! The settings in one file: the configuration, the applications hidden from clients, and what
//! the operator set for each paired client and each profile. A profile's files are not in it.
//!
//! A backup holds no trust and no secrets: no certificates or keys, no administrator password.
//! Restoring one therefore pairs nobody; what it says about a client applies only if that client
//! is paired here. Settings that name this PC's identity files stay as they are.
//!
//! The settings before a restore are kept in `backups/` beside the state file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use moonshine_management::ManagementError;
use moonshine_management::dto::{
	ClientPermissions, ClientSettings, HOST_PROFILE, NO_PROFILE, ProfileSettings, SaveOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::Management;
use crate::app_scanner::HiddenApplication;
use crate::clients::{normalize_client_label, settings};
use crate::profiles::{self, ProfileRecord};
use crate::state::PairedCredential;

const FORMAT: &str = "pyroshine-settings";
const VERSION: u32 = 1;

/// Settings that belong to this PC, not to a backup.
const KEPT: [&str; 4] = [
	"/webserver/certificate",
	"/webserver/private_key",
	"/management/certificate",
	"/management/private_key",
];

/// How many automatic copies stay.
const COPIES: usize = 5;
const COPY_PREFIX: &str = "before-restore-";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Backup {
	format: String,
	version: u32,
	created_at_ms: u64,
	/// The Pyroshine that wrote it.
	server: String,
	/// The complete configuration, by the names of `config.toml`.
	config: Value,
	#[serde(default)]
	hidden_applications: Vec<HiddenApplication>,
	/// By certificate fingerprint.
	#[serde(default)]
	clients: BTreeMap<String, ClientBackup>,
	/// By id.
	#[serde(default)]
	profiles: BTreeMap<String, ProfileBackup>,
	/// Absent also in a backup of a version without icons, so that a restore leaves the icon then.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	main_profile_icon: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ProfileBackup {
	#[serde(flatten)]
	settings: ProfileSettings,
	/// In seconds since 1970.
	created_at: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ClientBackup {
	name: Option<String>,
	/// By name, so that a permission added later has its default.
	#[serde(default)]
	permissions: Map<String, Value>,
	#[serde(default)]
	settings: ClientSettings,
}

/// What restoring a backup would change.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct RestorePlan {
	created_at_ms: u64,
	server: String,
	/// The configuration that the plan is for; a restore needs it.
	revision: String,
	changed_paths: Vec<String>,
	/// The clients paired here that change, by name or fingerprint.
	clients: Vec<String>,
	/// The profiles that are added or change, by name.
	profiles: Vec<String>,
	/// Of these, by the names that they have now, the ones that begin to empty themselves although they have
	/// files, or may have some. The next use deletes these.
	emptied_profiles: Vec<String>,
	/// Of the clients, the ones that get other profiles, or get or lose Desktop Mode.
	reassigned_clients: Vec<String>,
	/// Clients in the backup that are not paired here.
	unknown_clients: usize,
	/// Applications that become hidden or visible.
	applications: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Restored {
	/// Where the settings before the restore are.
	copy: String,
	restart_required: bool,
}

fn failed(what: &str, error: impl std::fmt::Display) -> ManagementError {
	ManagementError::Failed(format!("{what}: {error}."))
}

fn permission_values(permissions: ClientPermissions) -> Map<String, Value> {
	match serde_json::to_value(permissions) {
		Ok(Value::Object(values)) => values,
		_ => Map::new(),
	}
}

impl ClientBackup {
	fn of(client: &PairedCredential) -> Self {
		Self {
			name: client.label.clone(),
			permissions: permission_values(client.permissions),
			settings: client.settings.clone(),
		}
	}

	fn permissions(&self) -> Result<ClientPermissions, ManagementError> {
		let mut values = permission_values(ClientPermissions::default());
		for (name, value) in &mut values {
			if let Some(saved) = self.permissions.get(name) {
				*value = saved.clone();
			}
		}
		serde_json::from_value(Value::Object(values)).map_err(|error| invalid(format!("its permissions: {error}")))
	}

	/// As it would be stored here.
	fn checked(&self) -> Result<Self, ManagementError> {
		settings::validate(&self.settings).map_err(invalid)?;
		Ok(Self {
			name: normalize_client_label(self.name.as_deref().unwrap_or_default()).map_err(invalid)?,
			permissions: permission_values(self.permissions()?),
			settings: self.settings.clone(),
		})
	}
}

/// What decides which applications and files of this PC a client gets to: its profiles, and whether it is
/// offered Desktop Mode. Not the profile that it used last.
fn access(settings: &ClientSettings) -> (BTreeSet<&str>, bool) {
	let mut profiles: BTreeSet<_> = settings.profile_choices.iter().map(String::as_str).collect();
	profiles.remove(NO_PROFILE);
	let has_main_profile = settings.has_main_profile();
	if has_main_profile {
		profiles.insert(HOST_PROFILE);
	}
	(profiles, has_main_profile && settings.desktop_mode)
}

fn client_name(client: &PairedCredential) -> String {
	client.label.clone().unwrap_or_else(|| client.fingerprint.clone())
}

fn invalid(reason: impl std::fmt::Display) -> ManagementError {
	ManagementError::Invalid(format!("This backup cannot be restored: {reason}."))
}

impl Backup {
	/// Read one, and check all but its configuration.
	pub(crate) fn parse(document: Value) -> Result<Self, ManagementError> {
		if document["format"] != FORMAT {
			return Err(ManagementError::Invalid(
				"This is not a Pyroshine settings backup.".into(),
			));
		}
		if document["version"]
			.as_u64()
			.is_none_or(|version| version > u64::from(VERSION))
		{
			return Err(ManagementError::Invalid(
				"A newer Pyroshine made this backup. Update this PC first.".into(),
			));
		}
		let mut backup: Self = serde_json::from_value(document).map_err(invalid)?;
		for client in backup.clients.values_mut() {
			*client = client.checked()?;
		}
		for (id, profile) in &mut backup.profiles {
			// These end their sentences themselves.
			let refused = |reason: String| invalid(reason.trim_end_matches('.'));
			profiles::validate_id(id).map_err(refused)?;
			profile.settings = profiles::checked(profile.settings.clone()).map_err(refused)?;
		}
		if backup
			.main_profile_icon
			.as_deref()
			.is_some_and(|icon| !profiles::is_icon(icon))
		{
			return Err(invalid("the icon of the Main profile has no valid name"));
		}
		Ok(backup)
	}

	/// Its configuration with this PC's own settings from `current`.
	fn config_for(&self, current: &Value) -> Value {
		let mut config = self.config.clone();
		for path in KEPT {
			let (section, name) = path[1..].split_once('/').expect("a section and a name");
			if let Some(section) = config.get_mut(section).and_then(Value::as_object_mut) {
				match current.pointer(path) {
					Some(value) => section.insert(name.into(), value.clone()),
					None => section.remove(name),
				};
			} else if let (Some(config), Some(own)) = (config.as_object_mut(), current.get(section)) {
				// Without the section it would get the defaults, also for these.
				config.insert(section.into(), own.clone());
			}
		}
		config
	}
}

/// Write `backup` beside the state file, and drop the oldest copies.
fn keep_copy(state: &Path, backup: &Backup) -> std::io::Result<PathBuf> {
	let directory = crate::durable::directory(state).join("backups");
	crate::durable::create_directories(&directory)?;
	let path = directory.join(format!("{COPY_PREFIX}{}.json", backup.created_at_ms));
	crate::durable::replace(&path, &serde_json::to_vec_pretty(backup)?)?;
	let mut copies: Vec<_> = std::fs::read_dir(&directory)?
		.filter_map(|entry| {
			let path = entry.ok()?.path();
			let time = path
				.file_stem()?
				.to_str()?
				.strip_prefix(COPY_PREFIX)?
				.parse::<u64>()
				.ok()?;
			Some((time, path))
		})
		.collect();
	copies.sort();
	for (_, old) in copies.iter().rev().skip(COPIES) {
		std::fs::remove_file(old)?;
	}
	Ok(path)
}

impl Management {
	fn paired_clients(&self) -> Result<Vec<PairedCredential>, ManagementError> {
		let (clients, _) = self
			.clients
			.persistent_state()
			.paired_credentials()
			.map_err(|error| failed("The paired clients could not be read", error))?;
		Ok(clients)
	}

	fn recorded_profiles(&self) -> Result<BTreeMap<String, ProfileBackup>, ManagementError> {
		let profiles = profiles::recorded(self.clients.persistent_state())
			.map_err(|error| failed("The profiles could not be read", error))?;
		let backup = |profile: ProfileRecord| ProfileBackup {
			settings: profile.settings,
			created_at: profile.created_at,
		};
		Ok(profiles
			.into_iter()
			.map(|(id, profile)| (id, backup(profile)))
			.collect())
	}

	fn main_profile_icon(&self) -> Result<Option<String>, ManagementError> {
		let icon = self.clients.persistent_state().main_profile_icon();
		icon.map_err(|error| failed("The profiles could not be read", error))
	}

	pub(crate) async fn op_backup(&self) -> Result<Backup, ManagementError> {
		Ok(Backup {
			format: FORMAT.into(),
			version: VERSION,
			created_at_ms: super::telemetry::unix_millis(std::time::SystemTime::now()),
			server: self.server().version,
			config: self.op_config()?.values,
			hidden_applications: self.library.hidden().await?,
			clients: self
				.paired_clients()?
				.iter()
				.map(|client| (client.fingerprint.clone(), ClientBackup::of(client)))
				.collect(),
			profiles: self.recorded_profiles()?,
			main_profile_icon: self.main_profile_icon()?,
		})
	}

	pub(crate) async fn op_plan_restore(&self, backup: &Backup) -> Result<RestorePlan, ManagementError> {
		let current = self.op_config()?;
		let config = backup.config_for(&current.values).to_string();
		let report = self.op_validate_config(&config)?;
		if !report.valid {
			let issues: Vec<_> = report
				.issues
				.into_iter()
				.map(|issue| match issue.path {
					Some(path) => format!("{path}: {}", issue.message),
					None => issue.message,
				})
				.collect();
			return Err(invalid(issues.join("; ")));
		}
		let paired = self.paired_clients()?;
		let keys = |applications: &[HiddenApplication]| -> BTreeSet<String> {
			applications.iter().map(|application| application.key.clone()).collect()
		};
		let hidden = keys(&self.library.hidden().await?);
		let profiles = self.recorded_profiles()?;
		let main_profile_changes =
			backup.main_profile_icon.is_some() && backup.main_profile_icon != self.main_profile_icon()?;
		Ok(RestorePlan {
			created_at_ms: backup.created_at_ms,
			server: backup.server.clone(),
			revision: current.revision,
			changed_paths: report.changed_paths,
			clients: paired
				.iter()
				.filter(|client| {
					let saved = backup.clients.get(&client.fingerprint);
					saved.is_some_and(|saved| *saved != ClientBackup::of(client))
				})
				.map(client_name)
				.collect(),
			profiles: backup
				.profiles
				.iter()
				.filter(|(id, saved)| profiles.get(*id) != Some(saved))
				.map(|(_, saved)| saved.settings.name.clone())
				.chain(main_profile_changes.then(|| profiles::MAIN_PROFILE.into()))
				.collect(),
			emptied_profiles: self.emptied_by(backup)?,
			reassigned_clients: paired
				.iter()
				.filter(|client| {
					let saved = backup.clients.get(&client.fingerprint);
					saved.is_some_and(|saved| access(&saved.settings) != access(&client.settings))
				})
				.map(client_name)
				.collect(),
			unknown_clients: backup
				.clients
				.keys()
				.filter(|saved| paired.iter().all(|client| client.fingerprint != **saved))
				.count(),
			applications: hidden.symmetric_difference(&keys(&backup.hidden_applications)).count(),
		})
	}

	/// The profiles for [`RestorePlan::emptied_profiles`].
	fn emptied_by(&self, backup: &Backup) -> Result<Vec<String>, ManagementError> {
		let mut names = Vec::new();
		for (id, saved) in &backup.profiles {
			if !saved.settings.empties_itself {
				continue;
			}
			// Also one that has only a home folder, and no record.
			let current = self.profiles.registry.get(id);
			let current = current.map_err(|error| failed("The profiles could not be read", error))?;
			if let Some(current) = current
				&& !current.settings.empties_itself
				&& self.profiles.may_have_files(id)
			{
				names.push(current.settings.name);
			}
		}
		Ok(names)
	}

	/// Restore `backup`, as planned for the configuration `revision`. The
	/// configuration goes first: if it is refused, nothing changes.
	pub(crate) async fn op_restore(
		&self,
		backup: &Backup,
		revision: &str,
		actor: &str,
	) -> Result<Restored, ManagementError> {
		let before = self.op_backup().await?;
		let state = self.clients.persistent_state().path().to_path_buf();
		let copy = tokio::task::spawn_blocking(move || keep_copy(&state, &before))
			.await
			.map_err(|error| failed("The current settings could not be kept", error))?
			.map_err(|error| failed("The current settings could not be kept", error))?;
		let config = backup.config_for(&self.op_config()?.values).to_string();
		let SaveOutcome { restart_required, .. } = self.op_save_config(&config, revision, actor).await?;

		for (id, profile) in &backup.profiles {
			self.profiles
				.registry
				.restore(id, &profile.settings, profile.created_at)?;
		}
		if let Some(icon) = &backup.main_profile_icon {
			self.profiles.registry.restore_main_icon(icon)?;
		}
		for client in self.paired_clients()? {
			let Some(saved) = backup.clients.get(&client.fingerprint) else {
				continue;
			};
			let label = saved.name.as_deref().unwrap_or_default();
			self.op_rename_client(&client.fingerprint, label)?;
			self.op_set_client_permissions(&client.fingerprint, saved.permissions()?, actor)
				.await?;
			let _authorization = self.clients.authorization_gate.write().await;
			self.store_client_settings(
				&client.fingerprint,
				&moonshine_management::dto::ClientSettings {
					stream_profile: Some(saved.settings.stream_profile.unwrap_or_default()),
					..saved.settings.clone()
				},
				actor,
			)?;
		}
		self.publish_profiles();
		self.library.restore_hidden(backup.hidden_applications.clone()).await?;
		tracing::info!(actor, copy = %copy.display(), "Settings restored from a backup");
		Ok(Restored {
			copy: copy.display().to_string(),
			restart_required,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn backup(config: Value) -> Value {
		json!({ "format": FORMAT, "version": 1, "created_at_ms": 5, "server": "test", "config": config })
	}

	#[test]
	fn only_our_files_of_a_known_version_are_read() {
		assert!(Backup::parse(backup(json!({}))).is_ok());
		let mut newer = backup(json!({}));
		newer["version"] = json!(2);
		for refused in [newer, json!({ "format": "other" }), json!([]), json!("text")] {
			assert!(Backup::parse(refused).is_err());
		}
	}

	#[test]
	fn a_client_keeps_only_valid_settings_and_gets_defaults_for_new_permissions() {
		let with = |client: Value| {
			let mut document = backup(json!({}));
			document["clients"] = json!({ "ab": client });
			Backup::parse(document)
		};
		let parsed = with(json!({ "name": " TV ", "permissions": { "launch": false, "retired": true } })).unwrap();
		let client = &parsed.clients["ab"];
		assert_eq!(client.name.as_deref(), Some("TV"));
		assert_eq!(
			client.permissions().unwrap(),
			ClientPermissions {
				launch: false,
				..Default::default()
			}
		);
		assert!(with(json!({ "permissions": { "launch": "yes" } })).is_err());
		assert!(with(json!({ "settings": { "max_bitrate_kbps": 1 } })).is_err());
		let profile = |name: &str| with(json!({ "settings": { "profile": name } }));
		assert_eq!(
			profile("alice").unwrap().clients["ab"].settings.profile.as_deref(),
			Some("alice")
		);
		for name in ["", "..", "/etc", "a/../b", "a b", "é", &"a".repeat(65)] {
			assert!(profile(name).is_err(), "{name:?}");
		}
	}

	#[test]
	fn this_pcs_identity_files_stay() {
		let own = json!({
			"webserver": { "port": 1, "certificate": "/here/cert.pem", "private_key": "/here/key.pem" },
			"management": { "port": 2, "certificate": null },
		});
		let other = json!({
			"webserver": { "port": 9, "certificate": "/there/cert.pem", "private_key": "/there/key.pem" },
			"management": { "port": 8, "certificate": "/there/web.pem" },
		});
		let merged = Backup::parse(backup(other)).unwrap().config_for(&own);
		assert_eq!(merged["webserver"]["port"], 9);
		assert_eq!(merged["webserver"]["certificate"], "/here/cert.pem");
		assert_eq!(merged["management"], json!({ "port": 8, "certificate": null }));
		let empty = Backup::parse(backup(json!({}))).unwrap().config_for(&own);
		assert_eq!(empty["webserver"], own["webserver"]);
	}

	#[test]
	fn the_newest_copies_stay() {
		let directory = tempfile::tempdir().unwrap();
		let state = directory.path().join("state.toml");
		for time in 1..=7 {
			let mut document = backup(json!({}));
			document["created_at_ms"] = json!(time);
			keep_copy(&state, &Backup::parse(document).unwrap()).unwrap();
		}
		let mut names: Vec<_> = std::fs::read_dir(directory.path().join("backups"))
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.collect();
		names.sort();
		assert_eq!(names, [3, 4, 5, 6, 7].map(|time| format!("{COPY_PREFIX}{time}.json")));
	}
}
