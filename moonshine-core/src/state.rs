use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use moonshine_management::dto::{ClientPermissions, ClientProfile, ClientSettings, HOST_PROFILE, NO_PROFILE};
use serde::{Deserialize, Serialize};

use crate::clients::settings;

mod profile_copy;

pub(crate) use profile_copy::profiles_in;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct StateData {
	unique_id: String,
	#[serde(default)]
	clients: HashSet<String>,
	#[serde(default)]
	paired_certs: HashSet<String>,
	/// What the state has about profiles is also in their copy (see [`profile_copy`]). Older
	/// versions drop this name, which shows that one of them wrote the file.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	profiles_saved: bool,
	/// As [`moonshine_management::dto::ProfileSettings::icon`], for the Main profile, which has no record.
	#[serde(skip_serializing_if = "Option::is_none")]
	main_profile_icon: Option<String>,
	/// What [`crate::profiles`] stores of the PIN of the Main profile, which has no record.
	#[serde(skip_serializing_if = "Option::is_none")]
	main_profile_pin: Option<String>,
	/// Explicit associations only; legacy sets cannot safely be zipped together.
	#[serde(default)]
	client_certs: HashMap<String, HashSet<String>>,
	/// Operator-facing details per paired certificate fingerprint. Optional
	/// and display-only: trust decisions never read it.
	#[serde(default, skip_serializing_if = "HashMap::is_empty")]
	client_metadata: HashMap<String, ClientMetadata>,
	/// Per paired certificate fingerprint, the permissions that differ from
	/// [`ClientPermissions::default`], by field name. Names this version does
	/// not know are kept for the version that does.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	client_permissions: BTreeMap<String, PermissionOverrides>,
	/// Per paired certificate fingerprint, its [`ClientSettings`]. Kept as a
	/// table so that one that cannot be read costs no client its trust.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	client_settings: BTreeMap<String, toml::Table>,
	/// Per profile id, what [`crate::profiles`] keeps of it. Tables for the same reason, and
	/// so that names this version does not know stay.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	profiles: BTreeMap<String, toml::Table>,
}

type PermissionOverrides = BTreeMap<String, bool>;

/// The permissions by field name.
fn permission_fields(permissions: ClientPermissions) -> Result<PermissionOverrides, StateError> {
	Ok(toml::Table::try_from(permissions)?
		.into_iter()
		.filter_map(|(name, value)| Some((name, value.as_bool()?)))
		.collect())
}

/// The ones that differ from the defaults.
fn changed_permissions(permissions: ClientPermissions) -> Result<PermissionOverrides, StateError> {
	let defaults = permission_fields(ClientPermissions::default())?;
	let mut changed = permission_fields(permissions)?;
	changed.retain(|name, allowed| defaults.get(name) != Some(allowed));
	Ok(changed)
}

fn resolve_permissions(overrides: Option<&PermissionOverrides>) -> Result<ClientPermissions, StateError> {
	let Some(overrides) = overrides else {
		return Ok(ClientPermissions::default());
	};
	let mut fields = permission_fields(ClientPermissions::default())?;
	fields.extend(overrides.iter().map(|(name, allowed)| (name.clone(), *allowed)));
	let table: toml::Table = fields
		.into_iter()
		.map(|(name, allowed)| (name, toml::Value::Boolean(allowed)))
		.collect();
	// The defaults name every field as a boolean and unknown names are
	// ignored, so this cannot fail; if it did, the client is refused.
	table.try_into().map_err(|_| StateError::Unavailable)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ClientMetadata {
	/// Name assigned by the host operator.
	#[serde(skip_serializing_if = "Option::is_none")]
	label: Option<String>,
	/// Unix time of the most recent completed pairing, in seconds.
	#[serde(skip_serializing_if = "Option::is_none")]
	paired_at: Option<u64>,
	// Read profiles saved by the earlier development builds.
	#[serde(default, rename = "profile", skip_serializing_if = "Option::is_none")]
	legacy_profile: Option<toml::Value>,
}

impl StateData {
	fn settings_for(&self, fingerprint: &str) -> ClientSettings {
		let mut settings = settings::read(self.client_settings.get(fingerprint));
		if settings.stream_profile.is_none() {
			settings.stream_profile = self
				.client_metadata
				.get(fingerprint)
				.and_then(|metadata| metadata.legacy_profile.clone())
				.and_then(|stored| stored.try_into::<ClientProfile>().ok())
				.filter(|profile| settings::validate_profile(profile).is_ok());
		}
		settings
	}

	fn new() -> Self {
		Self {
			unique_id: uuid::Uuid::new_v4().to_string(),
			clients: Default::default(),
			paired_certs: Default::default(),
			profiles_saved: false,
			main_profile_icon: None,
			main_profile_pin: None,
			client_certs: Default::default(),
			client_metadata: Default::default(),
			client_permissions: Default::default(),
			client_settings: Default::default(),
			profiles: Default::default(),
		}
	}

	/// Change the record of the profile `id`; returns whether that made a difference.
	fn change_profile(
		&mut self,
		id: &str,
		change: impl FnOnce(&mut toml::Table) -> Result<(), toml::ser::Error>,
	) -> Result<bool, StateError> {
		let before = self.profiles.get(id).cloned();
		let mut record = before.clone().unwrap_or_default();
		change(&mut record)?;
		let changed = before.as_ref() != Some(&record);
		self.profiles.insert(id.to_string(), record);
		Ok(changed)
	}

	/// Change the stream settings of a paired certificate; returns whether that made a difference.
	fn change_client_settings(
		&mut self,
		fingerprint: &str,
		change: impl FnOnce(&mut ClientSettings),
	) -> Result<bool, StateError> {
		if !self.paired_certs.contains(fingerprint) {
			return Err(StateError::UnknownClient);
		}
		let mut settings = self.settings_for(fingerprint);
		let before = self.client_settings.remove(fingerprint).unwrap_or_default();
		change(&mut settings);
		settings.stream_profile = settings
			.stream_profile
			.filter(|profile| *profile != ClientProfile::default());
		settings.settle();
		let mut stored = before.clone();
		settings::write(&mut stored, &settings)?;
		let migrated = self
			.client_metadata
			.get_mut(fingerprint)
			.and_then(|metadata| metadata.legacy_profile.take())
			.is_some();
		let changed = stored != before || migrated;
		if !stored.is_empty() {
			self.client_settings.insert(fingerprint.to_string(), stored);
		}
		Ok(changed)
	}
}

/// A paired certificate and what is known about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairedCredential {
	pub fingerprint: String,
	/// Client IDs explicitly associated with the certificate.
	pub client_ids: Vec<String>,
	pub label: Option<String>,
	pub paired_at: Option<u64>,
	pub permissions: ClientPermissions,
	pub settings: ClientSettings,
}

/// Path of the durable state file.
pub(crate) fn state_path() -> Option<PathBuf> {
	Some(dirs::data_dir()?.join("moonshine").join("state.toml"))
}

/// The state in `text`, the content of the state file at `path`, whichever version wrote it.
/// Without what is only in the copy of the profiles' settings.
fn parse(text: &str) -> Result<StateData, toml::de::Error> {
	toml::from_str(text)
}

/// The state file at `path`, with what an older version dropped from it, without locking or
/// changing anything.
fn read_only(path: &std::path::Path) -> Option<StateData> {
	let text = std::fs::read_to_string(path).ok()?;
	let mut data = parse(&text).ok()?;
	data.recover_profiles(path);
	Some(data)
}

/// Values in the state file that identify this host or its clients, with
/// the placeholder a support report shows instead: the server ID, client IDs,
/// operator-assigned client names, and the ids and names of profiles. Reads the
/// file without locking or rewriting it, so it is safe while the server runs.
pub(crate) fn identifying_values(path: &std::path::Path) -> Vec<(String, String)> {
	let Some(data) = read_only(path) else {
		return Vec::new();
	};
	let mut values = vec![(data.unique_id, "<server-id>".to_string())];
	let mut ids: Vec<_> = data.clients.into_iter().chain(data.client_certs.into_keys()).collect();
	ids.sort();
	ids.dedup();
	values.extend(
		ids.into_iter()
			.enumerate()
			.map(|(index, id)| (id, format!("<client-id-{}>", index + 1))),
	);
	let mut labels: Vec<_> = data
		.client_metadata
		.into_values()
		.filter_map(|metadata| metadata.label)
		.collect();
	labels.sort();
	labels.dedup();
	values.extend(
		labels
			.into_iter()
			.enumerate()
			.map(|(index, label)| (label, format!("<client-name-{}>", index + 1))),
	);
	let mut profiles: Vec<_> = data
		.client_settings
		.values()
		.flat_map(|stored| settings::read(Some(stored)).profile_choices)
		.filter(|id| id != HOST_PROFILE && id != NO_PROFILE)
		.chain(data.profiles.keys().cloned())
		.chain(crate::profiles::folders_beside(path))
		.collect();
	profiles.sort();
	profiles.dedup();
	let mut names = Vec::new();
	for (index, id) in profiles.into_iter().enumerate() {
		let name = data.profiles.get(&id).and_then(|record| record.get("name")?.as_str());
		names.extend(name.map(|name| (name.to_string(), format!("<profile-name-{}>", index + 1))));
		values.push((id, format!("<profile-{}>", index + 1)));
	}
	values.extend(names);
	values
}

#[derive(Clone)]
pub struct PersistentState {
	data: Arc<RwLock<StateData>>,
	path: PathBuf,
	available: Arc<AtomicBool>,
	_writer_lock: Option<Arc<std::fs::File>>,
}

/// Why the trust state cannot be read or changed. No caller may treat any of
/// these as "not paired" and continue: authorization is refused instead.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
	#[error("cannot determine the data directory")]
	NoDirectory,
	#[error("cannot {action} the state file {}: {source}", path.display())]
	File {
		action: &'static str,
		path: PathBuf,
		source: std::io::Error,
	},
	#[error("cannot acquire the state writer lock (another service may be running): {0}")]
	Locked(#[from] std::fs::TryLockError),
	#[error("cannot parse the state file {}: {source}", path.display())]
	Parse {
		path: PathBuf,
		source: Box<toml::de::Error>,
	},
	#[error("cannot serialize the state: {0}")]
	Serialize(#[from] toml::ser::Error),
	/// The new state file is in its place, but after a power cut it may be the old one.
	#[error("cannot make sure that the state file {} stays on the disk: {source}", path.display())]
	NotSynced { path: PathBuf, source: std::io::Error },
	/// An earlier commit failed so that what is on disk is unknown.
	#[error("authorization is disabled until the server restarts")]
	Unavailable,
	#[error("no such paired client")]
	UnknownClient,
	/// Settings that no client can have.
	#[error("{0}")]
	Settings(String),
	#[error("an earlier operation on the state panicked")]
	Poisoned,
}

impl StateError {
	fn file(action: &'static str, path: &std::path::Path, source: std::io::Error) -> Self {
		Self::File {
			action,
			path: path.to_path_buf(),
			source,
		}
	}
}

/// Write `data` completely beside the state file at `path`. That needs all the space that it takes, so a
/// full disk is noticed here, before anything is replaced.
fn stage(path: &std::path::Path, data: &StateData) -> Result<tempfile::NamedTempFile, StateError> {
	let serialized = toml::to_string_pretty(data)?;
	crate::durable::stage(path, serialized.as_bytes()).map_err(|source| StateError::file("write", path, source))
}

fn publish(staged: tempfile::NamedTempFile, path: &std::path::Path) -> Result<(), StateError> {
	use crate::durable::PublishError;
	crate::durable::publish(staged, path).map_err(|error| match error {
		PublishError::NotReplaced(source) => StateError::file("replace", path, source),
		PublishError::NotSynced(source) => StateError::NotSynced {
			path: path.to_path_buf(),
			source,
		},
	})
}

/// Write `data` to the state file at `path`, and what it has about profiles to their copy first (see
/// [`profile_copy`]). After every error but [`StateError::NotSynced`] the state file is as it was, and
/// the copy as `before` needs it, the state that the file has.
fn persist(path: &std::path::Path, before: Option<&StateData>, data: &mut StateData) -> Result<(), StateError> {
	crate::durable::off_worker(|| {
		let copy = data.prepare_copy()?;
		data.profiles_saved = copy.is_some();
		let staged = stage(path, data)?;
		let replace = || {
			if profile_copy::save(path, copy.as_deref()) == data.profiles_saved {
				return publish(staged, path);
			}
			// There should be no copy any more, but there is.
			data.profiles_saved = true;
			publish(stage(path, data)?, path)
		};
		let replaced = replace();
		if let (Err(error), Some(before)) = (&replaced, before)
			&& !matches!(error, StateError::NotSynced { .. })
			&& let Ok(copy) = before.clone().prepare_copy()
		{
			profile_copy::save(path, copy.as_deref());
		}
		replaced
	})
}

/// [`persist`] for `data` that partly came back from the copy: the copy changes only once the state file
/// has all of it.
fn persist_before_copy(path: &std::path::Path, data: &mut StateData) -> Result<(), StateError> {
	let copy = data.prepare_copy()?;
	data.profiles_saved = copy.is_some();
	publish(stage(path, data)?, path)?;
	profile_copy::save(path, copy.as_deref());
	Ok(())
}

impl PersistentState {
	#[cfg(test)]
	pub(crate) fn isolated(path: PathBuf) -> Self {
		Self {
			data: Arc::new(RwLock::new(StateData::new())),
			path,
			available: Arc::new(AtomicBool::new(true)),
			_writer_lock: None,
		}
	}

	pub(crate) fn new() -> Result<Self, StateError> {
		let path = state_path().ok_or(StateError::NoDirectory)?;

		crate::durable::create_directories(crate::durable::directory(&path))
			.map_err(|source| StateError::file("create the directory of", &path, source))?;
		let lock = std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.mode(0o600)
			.custom_flags(libc::O_NOFOLLOW)
			.open(path.with_extension("lock"))
			.map_err(|source| StateError::file("open the lock of", &path, source))?;
		lock.try_lock()?;
		let mut state = Self::load(path)?;
		state._writer_lock = Some(Arc::new(lock));
		Ok(state)
	}

	pub(crate) fn load(path: PathBuf) -> Result<Self, StateError> {
		let exists = match std::fs::symlink_metadata(&path) {
			Ok(_) => true,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
			Err(source) => return Err(StateError::file("inspect", &path, source)),
		};
		// What the file says.
		let mut on_disk = None;
		let mut was_marked = false;
		let mut data = if exists {
			let serialized =
				std::fs::read_to_string(&path).map_err(|source| StateError::file("read", &path, source))?;
			let mut data = parse(&serialized).map_err(|source| StateError::Parse {
				path: path.clone(),
				source: Box::new(source),
			})?;
			on_disk = Some(data.clone());

			tracing::debug!("Successfully loaded state from {:?}", path);
			was_marked = data.profiles_saved;
			let recovered = data.recover_profiles(&path);
			if recovered != Default::default() {
				tracing::info!(
					profiles = recovered.profiles,
					clients = recovered.clients,
					"An older Pyroshine ran with this state and dropped settings of profiles and clients; they are back"
				);
			}
			// UPGRADE: from the nightlies of 0.27, remove in 0.28.
			let unread = data
				.client_settings
				.values()
				.filter(|stored| settings::has_nightly_names(stored));
			let unread = unread.count();
			if unread > 0 {
				tracing::warn!(
					clients = unread,
					"A nightly build of 0.27 stored the profiles of these clients under names that are no longer read. \
					 They are offered nothing until they are given a profile on the Clients page"
				);
			}

			data
		} else {
			StateData::new()
		};

		let saved = if exists && !was_marked {
			// The copy may be the only file that has what came back from it.
			persist_before_copy(&path, &mut data)
		} else {
			persist(&path, None, &mut data)
		};
		match saved {
			// The disk may be full. Whichever of the two files it has, both say the same.
			Err(error) if on_disk.is_some_and(|on_disk| on_disk == data) => {
				tracing::warn!(%error, "Cannot write the state file at the start; it has nothing to change")
			},
			saved => saved?,
		}

		Ok(Self {
			data: Arc::new(RwLock::new(data)),
			path,
			available: Arc::new(AtomicBool::new(true)),
			_writer_lock: None,
		})
	}

	/// Location of the state file.
	pub(crate) fn path(&self) -> &std::path::Path {
		&self.path
	}

	pub fn get_uuid(&self) -> Result<String, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.unique_id.clone())
	}

	#[cfg(test)]
	pub(crate) fn save(&self) -> Result<(), StateError> {
		let mut data = self.data.write().map_err(|_| StateError::Poisoned)?;
		persist(&self.path, None, &mut data)
	}

	/// Change the state, or after an error nothing. If it is then unknown which state the disk has,
	/// nobody is authorized until a restart.
	fn transaction(&self, mutate: impl FnOnce(&mut StateData) -> Result<bool, StateError>) -> Result<bool, StateError> {
		self.commit(true, mutate)
	}

	/// [`Self::transaction`] for a change that does not alter who may do what. The same clients are
	/// trusted whichever state the disk has, so a failure never takes away anyone's access.
	fn note(&self, mutate: impl FnOnce(&mut StateData) -> Result<bool, StateError>) -> Result<bool, StateError> {
		self.commit(false, mutate)
	}

	fn commit(
		&self,
		decides_access: bool,
		mutate: impl FnOnce(&mut StateData) -> Result<bool, StateError>,
	) -> Result<bool, StateError> {
		let mut data = self.data.write().map_err(|_| StateError::Poisoned)?;
		if !self.available.load(Ordering::Acquire) {
			return Err(StateError::Unavailable);
		}
		let mut next = data.clone();
		let changed = mutate(&mut next)?;
		if changed {
			persist(&self.path, Some(&data), &mut next).inspect_err(|error| {
				if decides_access && matches!(error, StateError::NotSynced { .. }) {
					self.available.store(false, Ordering::Release);
					tracing::error!("Failed to commit the state; authorization disabled until restart: {error}");
				} else {
					tracing::error!("Failed to commit the state, which stays as it was: {error}");
				}
			})?;
			*data = next;
		}
		Ok(changed)
	}

	#[cfg(test)]
	pub(crate) fn has_client(&self, client: String) -> Result<bool, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		if !self.available.load(Ordering::Acquire) {
			return Err(StateError::Unavailable);
		}
		Ok(data.clients.contains(&client))
	}

	pub(crate) fn has_paired_cert(&self, fingerprint: String) -> Result<bool, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		if !self.available.load(Ordering::Acquire) {
			return Err(StateError::Unavailable);
		}
		Ok(data.paired_certs.contains(&fingerprint))
	}

	/// The operator-assigned name of a still-trusted certificate, if any.
	pub(crate) fn paired_client_label(&self, fingerprint: &str) -> Result<Option<String>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		if !self.available.load(Ordering::Acquire) {
			return Err(StateError::Unavailable);
		}
		if !data.paired_certs.contains(fingerprint) {
			return Ok(None);
		}
		Ok(data
			.client_metadata
			.get(fingerprint)
			.and_then(|metadata| metadata.label.clone()))
	}

	#[cfg(test)]
	pub(crate) fn pair(&self, id: String, fingerprint: String) -> Result<bool, StateError> {
		self.pair_with_label(id, fingerprint, None)
	}

	#[cfg(test)]
	pub(crate) fn pair_with_label(
		&self,
		id: String,
		fingerprint: String,
		label: Option<String>,
	) -> Result<bool, StateError> {
		self.pair_with(id, fingerprint, label, None, None)
	}

	/// Trust `fingerprint` for `id`, recording when it was paired and, if
	/// given, its name (an existing name is kept otherwise). `permissions` are
	/// for a certificate that was not paired before.
	pub(crate) fn pair_with(
		&self,
		id: String,
		fingerprint: String,
		label: Option<String>,
		permissions: Option<ClientPermissions>,
		profile: Option<ClientProfile>,
	) -> Result<bool, StateError> {
		let overrides = permissions.map(changed_permissions).transpose()?;
		let paired_at = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map(|elapsed| elapsed.as_secs())
			.ok();
		self.transaction(|data| {
			let client_added = data.clients.insert(id.clone());
			let cert_added = data.paired_certs.insert(fingerprint.clone());
			let association_added = data.client_certs.entry(id).or_default().insert(fingerprint.clone());
			if let Some(overrides) = overrides.filter(|overrides| cert_added && !overrides.is_empty()) {
				data.client_permissions.insert(fingerprint.clone(), overrides);
			}
			if cert_added && let Some(profile) = profile {
				data.change_client_settings(&fingerprint, |settings| settings.stream_profile = Some(profile))?;
			}
			let metadata = data.client_metadata.entry(fingerprint).or_default();
			metadata.paired_at = paired_at.or(metadata.paired_at);
			if label.is_some() {
				metadata.label = label;
			}
			Ok(client_added || cert_added || association_added || paired_at.is_some())
		})
	}

	/// Set or clear the operator's name for a paired certificate. Fails for
	/// an unknown certificate.
	pub(crate) fn set_label(&self, fingerprint: &str, label: Option<String>) -> Result<bool, StateError> {
		self.note(|data| {
			if !data.paired_certs.contains(fingerprint) {
				return Err(StateError::UnknownClient);
			}
			let metadata = data.client_metadata.entry(fingerprint.to_string()).or_default();
			let changed = metadata.label != label;
			metadata.label = label;
			if *metadata == ClientMetadata::default() {
				data.client_metadata.remove(fingerprint);
			}
			Ok(changed)
		})
	}

	pub(crate) fn label(&self, fingerprint: &str) -> Option<String> {
		self.data.read().ok()?.client_metadata.get(fingerprint)?.label.clone()
	}

	/// What a still-trusted certificate may do; `None` if it is not paired.
	pub(crate) fn client_permissions(&self, fingerprint: &str) -> Result<Option<ClientPermissions>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		if !self.available.load(Ordering::Acquire) {
			return Err(StateError::Unavailable);
		}
		if !data.paired_certs.contains(fingerprint) {
			return Ok(None);
		}
		resolve_permissions(data.client_permissions.get(fingerprint)).map(Some)
	}

	/// Set what a paired certificate may do. Fails for an unknown certificate.
	pub(crate) fn set_client_permissions(
		&self,
		fingerprint: &str,
		permissions: ClientPermissions,
	) -> Result<bool, StateError> {
		let defaults = permission_fields(ClientPermissions::default())?;
		let wanted = permission_fields(permissions)?;
		self.transaction(|data| {
			if !data.paired_certs.contains(fingerprint) {
				return Err(StateError::UnknownClient);
			}
			let mut overrides = data.client_permissions.remove(fingerprint).unwrap_or_default();
			let before = overrides.clone();
			for (name, allowed) in wanted {
				if defaults.get(&name) == Some(&allowed) {
					overrides.remove(&name);
				} else {
					overrides.insert(name, allowed);
				}
			}
			let changed = overrides != before;
			if !overrides.is_empty() {
				data.client_permissions.insert(fingerprint.to_string(), overrides);
			}
			Ok(changed)
		})
	}

	/// How a paired certificate's streams differ from the configuration.
	pub(crate) fn client_settings(&self, fingerprint: &str) -> Result<ClientSettings, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.settings_for(fingerprint))
	}

	/// Replace the stream settings, preserving the profile when omitted by the caller.
	pub(crate) fn set_client_settings(&self, fingerprint: &str, settings: &ClientSettings) -> Result<bool, StateError> {
		self.change_client_settings(fingerprint, |current| {
			let profile = settings.stream_profile.or(current.stream_profile);
			current.clone_from(settings);
			current.stream_profile = profile;
		})
	}

	/// Change some of the settings without losing another change to them. Fails for an
	/// unknown certificate.
	pub(crate) fn change_client_settings(
		&self,
		fingerprint: &str,
		change: impl FnOnce(&mut ClientSettings),
	) -> Result<bool, StateError> {
		self.transaction(|data| data.change_client_settings(fingerprint, change))
	}

	/// Note that the client used `profile` last, or the Main profile, if it still has the choice.
	pub(crate) fn remember_profile(&self, fingerprint: &str, profile: Option<String>) -> Result<bool, StateError> {
		self.note(|data| {
			data.change_client_settings(fingerprint, |settings| {
				// The operator may have taken it away meanwhile.
				if settings.is_assigned_to(profile.as_deref().unwrap_or(HOST_PROFILE)) {
					settings.profile = profile;
				}
			})
		})
	}

	/// Assign the paired certificates in `clients` to the profile `id`, and no others. After an error
	/// nothing has changed.
	pub(crate) fn set_profile_clients(&self, id: &str, clients: &HashSet<String>) -> Result<bool, StateError> {
		self.transaction(|data| {
			if !clients.is_subset(&data.paired_certs) {
				return Err(StateError::UnknownClient);
			}
			let mut changed = false;
			for client in data.paired_certs.clone() {
				let assigned = clients.contains(&client);
				let mut settings = settings::read(data.client_settings.get(&client));
				if settings.is_assigned_to(id) == assigned {
					continue;
				}
				settings.assign(id, assigned);
				settings::validate(&settings).map_err(StateError::Settings)?;
				changed |= data.change_client_settings(&client, |current| *current = settings)?;
			}
			Ok(changed)
		})
	}

	pub(crate) fn main_profile_icon(&self) -> Result<Option<String>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.main_profile_icon.clone())
	}

	pub(crate) fn set_main_profile_icon(&self, icon: Option<String>) -> Result<bool, StateError> {
		self.note(|data| {
			let changed = data.main_profile_icon != icon;
			data.main_profile_icon = icon;
			Ok(changed)
		})
	}

	pub(crate) fn main_profile_pin(&self) -> Result<Option<String>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.main_profile_pin.clone())
	}

	pub(crate) fn set_main_profile_pin(&self, pin: Option<String>) -> Result<bool, StateError> {
		self.transaction(|data| {
			let changed = data.main_profile_pin != pin;
			data.main_profile_pin = pin;
			Ok(changed)
		})
	}

	/// What is recorded of each profile, by id.
	pub(crate) fn profiles(&self) -> Result<BTreeMap<String, toml::Table>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.profiles.clone())
	}

	pub(crate) fn profile(&self, id: &str) -> Result<Option<toml::Table>, StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		Ok(data.profiles.get(id).cloned())
	}

	/// Change what is recorded of the profile `id`, which is nothing for a new one.
	pub(crate) fn change_profile(
		&self,
		id: &str,
		change: impl FnOnce(&mut toml::Table) -> Result<(), toml::ser::Error>,
	) -> Result<bool, StateError> {
		self.transaction(|data| data.change_profile(id, change))
	}

	/// The same for something that does not alter who may use the profile, or what it sees.
	pub(crate) fn note_in_profile(&self, id: &str, change: impl FnOnce(&mut toml::Table)) -> Result<bool, StateError> {
		self.note(|data| {
			data.change_profile(id, |record| {
				change(record);
				Ok(())
			})
		})
	}

	/// Forget the profile `id`, also in the settings of the clients that are assigned to it, and with the
	/// `last` one the PIN of the Main profile. Which one that is, the caller knows: there may be
	/// profiles without a record.
	pub(crate) fn remove_profile(&self, id: &str, last: bool) -> Result<bool, StateError> {
		self.transaction(|data| {
			let mut changed = data.profiles.remove(id).is_some();
			// It counts only while there are other profiles, and nobody would remember it when
			// there is one again.
			if last {
				changed |= data.main_profile_pin.take().is_some();
			}
			let naming: Vec<_> = data
				.client_settings
				.iter()
				.filter(|(client, stored)| {
					data.paired_certs.contains(*client) && settings::read(Some(stored)).is_assigned_to(id)
				})
				.map(|(client, _)| client.clone())
				.collect();
			for fingerprint in naming {
				changed |= data.change_client_settings(&fingerprint, |settings| settings.assign(id, false))?;
			}
			Ok(changed)
		})
	}

	/// Paired certificates (sorted by fingerprint) and the legacy client IDs
	/// that have no known certificate association.
	pub(crate) fn paired_credentials(&self) -> Result<(Vec<PairedCredential>, Vec<String>), StateError> {
		let data = self.data.read().map_err(|_| StateError::Poisoned)?;
		let mut credentials: Vec<_> = data
			.paired_certs
			.iter()
			.map(|fingerprint| {
				let mut client_ids: Vec<_> = data
					.client_certs
					.iter()
					.filter(|(_, certs)| certs.contains(fingerprint))
					.map(|(id, _)| id.clone())
					.collect();
				client_ids.sort();
				let metadata = data.client_metadata.get(fingerprint).cloned().unwrap_or_default();
				Ok(PairedCredential {
					fingerprint: fingerprint.clone(),
					client_ids,
					label: metadata.label,
					paired_at: metadata.paired_at,
					permissions: resolve_permissions(data.client_permissions.get(fingerprint))?,
					settings: data.settings_for(fingerprint),
				})
			})
			.collect::<Result<_, StateError>>()?;
		credentials.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
		let mut legacy: Vec<_> = data
			.clients
			.iter()
			.filter(|id| !data.client_certs.contains_key(*id))
			.cloned()
			.collect();
		legacy.sort();
		Ok((credentials, legacy))
	}

	/// Revoke a certificate and every client ID that is only known with it;
	/// returns whether it was trusted. Legacy IDs are retained
	/// when their certificate association is unknown, but cannot authorize TLS.
	pub(crate) fn revoke(&self, fingerprint: &str) -> Result<bool, StateError> {
		self.transaction(|data| {
			let revoked = data.paired_certs.remove(fingerprint);
			data.client_metadata.remove(fingerprint);
			data.client_permissions.remove(fingerprint);
			data.client_settings.remove(fingerprint);
			data.client_certs.retain(|client, certs| {
				certs.remove(fingerprint);
				if certs.is_empty() {
					data.clients.remove(client);
					false
				} else {
					true
				}
			});
			Ok(revoked)
		})
	}

	#[cfg(test)]
	pub(crate) fn add_paired_cert(&self, fingerprint: String) -> Result<bool, StateError> {
		self.transaction(|data| Ok(data.paired_certs.insert(fingerprint)))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn interrupted_commit_child_probe() {
		let Some(path) = std::env::var_os("PYROSHINE_STATE_CRASH_PATH") else {
			return;
		};
		let state = PersistentState::load(path.into()).unwrap();
		let operation = std::env::var("PYROSHINE_STATE_CRASH_OPERATION").unwrap();
		crate::durable::fail_next(if operation == "rename" { "rename" } else { "dir_sync" }, 0);
		let _ = state.pair("A".into(), "cert-A".into());
		panic!("child did not reach interruption point");
	}

	#[test]
	fn process_exit_during_commit_leaves_complete_old_or_new_state() {
		for operation in ["rename", "dir_sync"] {
			let directory = tempfile::tempdir().unwrap();
			let path = directory.path().join("state.toml");
			let state = PersistentState::load(path.clone()).unwrap();
			state.pair("B".into(), "cert-B".into()).unwrap();
			let uuid = state.get_uuid().unwrap();
			let result = std::process::Command::new(std::env::current_exe().unwrap())
				.args(["--exact", "state::tests::interrupted_commit_child_probe"])
				.env("PYROSHINE_STATE_CRASH_PATH", &path)
				.env("PYROSHINE_STATE_CRASH_OPERATION", operation)
				.output()
				.unwrap();
			assert_eq!(result.status.code(), Some(91));
			let restarted = PersistentState::load(path).unwrap();
			assert_eq!(restarted.get_uuid().unwrap(), uuid);
			assert!(restarted.has_paired_cert("cert-B".into()).unwrap());
			assert_eq!(
				restarted.has_paired_cert("cert-A".into()).unwrap(),
				operation == "dir_sync"
			);
			assert_eq!(restarted.has_client("A".into()).unwrap(), operation == "dir_sync");
		}
	}

	#[test]
	fn migration_revocation_aliases_and_restart_preserve_uuid_and_other_clients() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		let uuid = "d6fbb8e9-35b8-4c82-9f2d-ea68c2ef8d12";
		std::fs::write(
			&path,
			format!("unique_id = '{uuid}'\nclients = ['legacy']\npaired_certs = ['legacy-cert']\n"),
		)
		.unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		assert_eq!(state.get_uuid().unwrap(), uuid);
		assert!(state.has_client("legacy".into()).unwrap());
		assert!(state.has_paired_cert("legacy-cert".into()).unwrap());
		state.pair("A".into(), "cert-A".into()).unwrap();
		state.pair("alias-A".into(), "cert-A".into()).unwrap();
		state.pair("B".into(), "cert-B".into()).unwrap();
		assert!(state.revoke("cert-A").unwrap());
		let restarted = PersistentState::load(path).unwrap();
		assert_eq!(restarted.get_uuid().unwrap(), uuid);
		assert!(!restarted.has_client("A".into()).unwrap());
		assert!(!restarted.has_client("alias-A".into()).unwrap());
		assert!(!restarted.has_paired_cert("cert-A".into()).unwrap());
		assert!(restarted.has_paired_cert("cert-B".into()).unwrap());
		assert!(restarted.has_paired_cert("legacy-cert".into()).unwrap());
		assert!(restarted.revoke("legacy-cert").unwrap());
		assert!(restarted.has_client("legacy".into()).unwrap());
	}

	#[test]
	fn failed_commit_never_publishes_uncommitted_trust() {
		for operation in ["write", "file_sync", "rename", "dir_sync"] {
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("state.toml");
			let state = PersistentState::load(path.clone()).unwrap();
			state.pair("B".into(), "cert-B".into()).unwrap();
			let uuid = state.get_uuid().unwrap();
			let before = std::fs::read(&path).unwrap();
			crate::durable::fail_next(operation, libc::ENOSPC);
			assert!(state.pair("A".into(), "cert-A".into()).is_err());
			assert!(!state.data.read().unwrap().clients.contains("A"));
			// Only after the rename it is unknown which of the two states the disk has.
			let is_unknown = operation == "dir_sync";
			if is_unknown {
				for certificate in ["cert-A", "cert-B"] {
					assert!(matches!(
						state.has_paired_cert(certificate.into()),
						Err(StateError::Unavailable)
					));
				}
				assert!(matches!(state.revoke("cert-B"), Err(StateError::Unavailable)));
			} else {
				assert_eq!(std::fs::read(&path).unwrap(), before, "{operation}");
				assert!(!state.has_paired_cert("cert-A".into()).unwrap(), "{operation}");
				assert!(state.has_paired_cert("cert-B".into()).unwrap(), "{operation}");
			}
			let restarted = PersistentState::load(path.clone()).unwrap();
			assert_eq!(restarted.get_uuid().unwrap(), uuid);
			assert!(restarted.has_paired_cert("cert-B".into()).unwrap());
			assert_eq!(restarted.has_paired_cert("cert-A".into()).unwrap(), is_unknown);
			if !is_unknown {
				// The operator can still take trust away, and that lasts.
				assert!(state.revoke("cert-B").unwrap());
				let restarted = PersistentState::load(path).unwrap();
				assert!(!restarted.has_paired_cert("cert-B".into()).unwrap());
			}
		}
	}

	/// Whichever state the disk has then, the same clients may do the same.
	#[test]
	fn a_failed_change_that_is_not_about_access_locks_nobody_out() {
		type Change = fn(&PersistentState) -> Result<bool, StateError>;
		// Each with the number of other files that it replaces first: the profiles' copy, or none.
		let changes: [(usize, Change); 4] = [
			(1, |state| state.remember_profile("tv", Some("sam".into()))),
			(1, |state| {
				state.note_in_profile("alex", |record| {
					record.insert("to_empty".into(), true.into());
				})
			}),
			(0, |state| state.set_label("tv", Some("Living room".into()))),
			(0, |state| state.set_main_profile_icon(Some("rocket".into()))),
		];
		for (others, change) in changes {
			for (operation, earlier) in [("write", 0), ("file_sync", 0), ("rename", others), ("dir_sync", others)] {
				let dir = tempfile::tempdir().unwrap();
				let path = dir.path().join("state.toml");
				std::fs::write(
					&path,
					"unique_id = 'u'\npaired_certs = ['tv']\n[profiles.alex]\n[profiles.sam]\n\
					 [client_settings.tv]\nprofile = 'alex'\nprofile_choices = ['alex', 'sam']\n",
				)
				.unwrap();
				let state = PersistentState::load(path).unwrap();
				let before = state.data.read().unwrap().clone();
				crate::durable::fail_after(operation, earlier, libc::ENOSPC);
				assert!(change(&state).is_err(), "{operation}");
				assert_eq!(*state.data.read().unwrap(), before, "{operation}");
				assert!(state.has_paired_cert("tv".into()).unwrap(), "{operation}");
				assert!(change(&state).unwrap(), "{operation}");
			}
		}
	}

	#[test]
	fn a_start_on_a_full_disk_works_if_there_is_nothing_to_write() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		std::fs::write(
			&path,
			"unique_id = 'u'\npaired_certs = ['a', 'b', 'c']\n[profiles.alex]\n\
			 [client_settings.a]\nprofile = 'alex'\nprofile_choices = ['alex']\n",
		)
		.unwrap();
		crate::durable::set_disk_full(true);
		assert!(
			PersistentState::load(path.clone()).is_err(),
			"the mark of the profiles' copy is missing"
		);
		crate::durable::set_disk_full(false);
		let state = PersistentState::load(path.clone()).unwrap();
		let data = state.data.read().unwrap().clone();
		crate::durable::set_disk_full(true);
		let state = PersistentState::load(path);
		let new = PersistentState::load(dir.path().join("new.toml"));
		crate::durable::set_disk_full(false);
		assert_eq!(*state.unwrap().data.read().unwrap(), data);
		assert!(new.is_err(), "the server's ID would be another one at each start");
	}

	#[test]
	fn concurrent_pairing_commits_keep_every_association() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		let state = PersistentState::load(path.clone()).unwrap();
		let uuid = state.get_uuid().unwrap();
		std::thread::scope(|scope| {
			for index in 0..32 {
				let state = &state;
				scope.spawn(move || state.pair(format!("client-{index}"), format!("cert-{index}")).unwrap());
			}
		});
		let restarted = PersistentState::load(path).unwrap();
		assert_eq!(restarted.get_uuid().unwrap(), uuid);
		let data = restarted.data.read().unwrap();
		assert_eq!(data.clients.len(), 32);
		assert_eq!(data.paired_certs.len(), 32);
		assert_eq!(data.client_certs.len(), 32);
	}

	/// Only differences from the defaults are stored, so a permission added
	/// later gets its own default on every client, and names from a newer
	/// version survive a save by this one.
	#[test]
	fn permissions_store_differences_and_end_with_trust() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		std::fs::write(
			&path,
			"unique_id = 'u'\npaired_certs = ['a', 'b']\n[client_permissions.b]\nmicrophone = false\nfuture = true\n",
		)
		.unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		assert_eq!(
			state.client_permissions("a").unwrap(),
			Some(ClientPermissions::default())
		);
		assert_eq!(state.client_permissions("unknown").unwrap(), None);
		let no_microphone = ClientPermissions {
			microphone: false,
			..ClientPermissions::default()
		};
		assert_eq!(state.client_permissions("b").unwrap(), Some(no_microphone));

		let restricted = ClientPermissions {
			other_sessions: false,
			..ClientPermissions::default()
		};
		assert!(state.set_client_permissions("a", restricted).unwrap());
		assert!(!state.set_client_permissions("a", restricted).unwrap(), "unchanged");
		assert!(state.set_client_permissions("b", ClientPermissions::default()).unwrap());
		assert!(matches!(
			state.set_client_permissions("unknown", restricted),
			Err(StateError::UnknownClient)
		));

		let restarted = PersistentState::load(path.clone()).unwrap();
		assert_eq!(restarted.client_permissions("a").unwrap(), Some(restricted));
		assert_eq!(
			restarted.client_permissions("b").unwrap(),
			Some(ClientPermissions::default())
		);
		{
			let data = restarted.data.read().unwrap();
			assert_eq!(
				data.client_permissions["a"],
				BTreeMap::from([("other_sessions".into(), false)])
			);
			assert_eq!(data.client_permissions["b"], BTreeMap::from([("future".into(), true)]));
		}

		// Pairing the certificate again after a revocation starts afresh.
		restarted.revoke("a").unwrap();
		restarted.pair("A".into(), "a".into()).unwrap();
		assert_eq!(
			restarted.client_permissions("a").unwrap(),
			Some(ClientPermissions::default())
		);
	}

	#[test]
	fn settings_are_kept_per_client_and_end_with_trust() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		std::fs::write(
			&path,
			"unique_id = 'u'\npaired_certs = ['a', 'b']\n[client_settings.b]\nmax_bitrate_kbps = 'fast'\n",
		)
		.unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		assert!(state.has_paired_cert("b".into()).unwrap(), "still trusted");
		let night = ClientSettings {
			night_mode: Some(true),
			..Default::default()
		};
		assert!(state.set_client_settings("a", &night).unwrap());
		assert!(!state.set_client_settings("a", &night).unwrap(), "unchanged");
		assert!(matches!(
			state.set_client_settings("unknown", &night),
			Err(StateError::UnknownClient)
		));

		let restarted = PersistentState::load(path.clone()).unwrap();
		assert_eq!(restarted.client_settings("a").unwrap(), night);
		assert_eq!(restarted.client_settings("b").unwrap(), ClientSettings::default());
		restarted.revoke("a").unwrap();
		restarted.pair("A".into(), "a".into()).unwrap();
		assert_eq!(restarted.client_settings("a").unwrap(), ClientSettings::default());
	}

	/// UPGRADE: from the nightlies of 0.27, remove in 0.28. A client whose profiles they stored under
	/// their own names is offered nothing, and the file stays as it is until the client is given a
	/// profile.
	#[test]
	fn the_names_of_the_nightlies_leave_a_client_with_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		let text = r#"unique_id = "u"
clients = []
paired_certs = ["a", "b", "c", "d"]

[client_certs]

[client_settings.a]
max_bitrate_kbps = 20000
steam_profile = "alex"

[client_settings.b]
profile = "alex"
profile_choices = ["alex", "@host"]
profile_only = false
desktop_mode = false

[client_settings.c]
night_mode = true
profile_only = false

[client_settings.d]
profile = "alex"
profile_choices = ["alex", "@host"]

[profiles.alex]
"#;
		std::fs::write(&path, text).unwrap();
		let nothing = ClientSettings {
			profile_choices: vec!["@none".into()],
			..Default::default()
		};
		let expected = [
			ClientSettings {
				max_bitrate_kbps: Some(20_000),
				..nothing.clone()
			},
			ClientSettings {
				desktop_mode: false,
				..nothing.clone()
			},
			ClientSettings {
				night_mode: Some(true),
				..nothing.clone()
			},
			// Today's names alone are read.
			ClientSettings {
				profile: Some("alex".into()),
				profile_choices: vec!["alex".into(), "@host".into()],
				..Default::default()
			},
		];
		let stored = || -> toml::Table {
			let state: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
			state["client_settings"].as_table().unwrap().clone()
		};
		let before = stored();
		for _ in 0..2 {
			let state = PersistentState::load(path.clone()).unwrap();
			let settings = ["a", "b", "c", "d"].map(|client| state.client_settings(client).unwrap());
			assert_eq!(settings, expected);
			// A write of something else keeps the names, for the nightly that can replace them.
			state.set_label("d", Some("TV".into())).unwrap();
			state.set_label("d", None).unwrap();
			assert_eq!(stored(), before);
		}
		let state = PersistentState::load(path.clone()).unwrap();
		let mut given = state.client_settings("a").unwrap();
		given.assign("alex", true);
		state.set_client_settings("a", &given).unwrap();
		assert_eq!(
			stored()["a"],
			toml::Value::Table(
				toml::from_str("max_bitrate_kbps = 20000\nprofile = 'alex'\nprofile_choices = ['alex']").unwrap()
			)
		);
		let restarted = PersistentState::load(path.clone()).unwrap();
		assert_eq!(restarted.client_settings("a").unwrap(), given);
	}

	#[test]
	fn legacy_profiles_migrate_without_changing_trust_or_stream_settings() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		std::fs::write(
			&path,
			r#"unique_id = 'u'
paired_certs = ['a', 'b', 'c']
[client_metadata.a.profile]
auto_hdr_veto = true
[client_metadata.b]
profile = 'invalid'
[client_settings.a]
max_bitrate_kbps = 25000
[client_settings.b]
night_mode = true
[client_settings.c]
profile = 'invalid'
headphone_surround = false
"#,
		)
		.unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		let a = state.client_settings("a").unwrap();
		assert_eq!(a.max_bitrate_kbps, Some(25000));
		assert!(a.stream_profile.unwrap().auto_hdr_veto);
		assert!(state.has_paired_cert("b".into()).unwrap());
		let b = state.client_settings("b").unwrap();
		assert_eq!(b.night_mode, Some(true));
		assert!(b.stream_profile.is_none());
		let c = state.client_settings("c").unwrap();
		assert_eq!(c.headphone_surround, Some(false));
		assert!(c.stream_profile.is_none());

		assert!(
			state
				.set_client_settings(
					"a",
					&ClientSettings {
						stream_profile: None,
						..a.clone()
					}
				)
				.unwrap()
		);
		let restarted = PersistentState::load(path).unwrap();
		assert_eq!(restarted.client_settings("a").unwrap(), a);
		assert!(
			restarted.data.read().unwrap().client_metadata["a"]
				.legacy_profile
				.is_none()
		);
		assert!(
			restarted
				.set_client_settings(
					"a",
					&ClientSettings {
						stream_profile: Some(ClientProfile::default()),
						..a
					}
				)
				.unwrap()
		);
		assert!(restarted.client_settings("a").unwrap().stream_profile.is_none());
	}

	#[test]
	fn operator_metadata_is_optional_display_state_removed_with_trust() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		// A state file written before metadata existed loads unchanged.
		std::fs::write(
			&path,
			"unique_id = 'u'\nclients = ['A', 'legacy']\npaired_certs = ['cert-A']\n[client_certs]\nA = ['cert-A']\n",
		)
		.unwrap();
		let state = PersistentState::load(path.clone()).unwrap();
		let (credentials, legacy) = state.paired_credentials().unwrap();
		assert_eq!(
			credentials,
			vec![PairedCredential {
				fingerprint: "cert-A".into(),
				client_ids: vec!["A".into()],
				label: None,
				paired_at: None,
				permissions: ClientPermissions::default(),
				settings: ClientSettings::default(),
			}]
		);
		assert_eq!(legacy, vec!["legacy".to_string()]);

		assert!(state.set_label("cert-A", Some("Living room".into())).unwrap());
		assert!(state.set_label("unknown", Some("x".into())).is_err());
		state
			.pair_with_label("B".into(), "cert-B".into(), Some("Laptop".into()))
			.unwrap();
		// Re-pairing without a name keeps the existing one.
		state.pair("B2".into(), "cert-B".into()).unwrap();
		let restarted = PersistentState::load(path.clone()).unwrap();
		let (credentials, _) = restarted.paired_credentials().unwrap();
		assert_eq!(credentials[0].label.as_deref(), Some("Living room"));
		assert_eq!(credentials[1].label.as_deref(), Some("Laptop"));
		assert_eq!(credentials[1].client_ids, vec!["B".to_string(), "B2".to_string()]);
		assert!(credentials[1].paired_at.is_some());

		assert!(restarted.revoke("cert-B").unwrap());
		assert!(!std::fs::read_to_string(&path).unwrap().contains("Laptop"));
		assert!(restarted.set_label("cert-A", None).unwrap());
		assert!(!std::fs::read_to_string(&path).unwrap().contains("client_metadata"));
	}
}
