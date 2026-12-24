//! Hub Sync in the native API: stream profiles that a user's devices keep on this
//! PC, so each finds those of the others, and digests of the games' covers, so a
//! device fetches one only after it changed.
//!
//! A profile belongs to one device, which alone may change it, or to all of them.
//! Each change names the revision that it starts from (`If-Match`, 0 for a new
//! profile). From another revision it is refused with the current one, so the
//! device merges and tries again instead of overwriting what another one saved.
//! The profiles are in `hub.json` beside the paired clients' state. This host does
//! not use them itself.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::dto::ClientPermissions;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::Webserver;
use super::native_api::{Answer, Refusal, unix_ms};
use super::responses::json_response;
use crate::app_scanner::CatalogEntry;
use crate::healthcheck;

const SCHEMA_VERSION: u32 = 1;
/// The largest profile a device may send.
const MAX_PROFILE_BYTES: usize = 64 * 1024;
/// Profiles of one device, and shared ones.
const MAX_PROFILES: usize = 32;
/// The current revision, with a refused change.
const CURRENT_REVISION: HeaderName = HeaderName::from_static("x-hub-current-revision");
/// How long a snapshot may render covers that no client has asked for yet. The
/// next one goes on.
const COVERS_FOR: Duration = Duration::from_secs(2);

/// A stored profile, as the snapshot gives it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Profile {
	id: String,
	revision: u64,
	scope: Scope,
	/// Empty for a shared one.
	owner_device_uuid: String,
	name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	network_matcher: Option<Map<String, Value>>,
	/// As the device sent it, with what this version does not know.
	stream: Map<String, Value>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	input_deck_id: Option<String>,
	updated_unix_ms: u64,
	/// Who saved this revision.
	updated_by_device: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
	Device,
	Shared,
}

/// `PUT hub/profiles/{id}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileWrite {
	scope: Scope,
	#[serde(default)]
	owner_device_uuid: Option<String>,
	name: String,
	#[serde(default)]
	network_matcher: Option<Map<String, Value>>,
	#[serde(default)]
	stream: Map<String, Value>,
	#[serde(default)]
	input_deck_id: Option<String>,
}

/// Why a change is refused.
#[derive(Debug)]
enum Refused {
	/// The profile is at this revision; 0 if there is none.
	Conflict(u64),
	NotOwner,
	/// Why, to show.
	Invalid(&'static str),
	Full,
	Storage(std::io::Error),
}

impl Refused {
	fn answer(self) -> Answer {
		let (status, code, message) = match self {
			Self::Conflict(current) => {
				let message = "Another device changed this profile.";
				let mut response = Refusal::new(StatusCode::CONFLICT, "revision_conflict", message).response();
				response.headers_mut().insert(CURRENT_REVISION, current.into());
				return Ok(response);
			},
			Self::NotOwner => (
				StatusCode::FORBIDDEN,
				"forbidden",
				"This profile belongs to another device.",
			),
			Self::Invalid(message) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_value", message),
			Self::Full => (
				StatusCode::INSUFFICIENT_STORAGE,
				"limit_reached",
				"This PC keeps no more profiles. Delete one first.",
			),
			Self::Storage(error) => {
				tracing::error!(%error, "Cannot save the synced profiles");
				(
					StatusCode::INTERNAL_SERVER_ERROR,
					"internal",
					"The PC could not save the profile.",
				)
			},
		};
		Err(Refusal::new(status, code, message))
	}
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
	/// Counts the changes.
	revision: u64,
	profiles: BTreeMap<String, Profile>,
}

/// A cover's digest and facts.
#[derive(Clone, Debug, Serialize)]
struct Cover {
	/// `sha256:<hex>`, its `ETag` without the quotes.
	etag: String,
	bytes: usize,
	width: u32,
	height: u32,
	mime: &'static str,
	updated_unix_ms: u64,
}

pub(super) struct Hub {
	path: PathBuf,
	/// Read with the first request.
	store: Mutex<Option<Store>>,
	/// By application, with the version of its artwork.
	covers: Mutex<HashMap<i32, (String, Cover)>>,
}

impl Hub {
	/// Beside the state file `state`.
	pub(super) fn beside(state: &std::path::Path) -> Self {
		Self {
			path: crate::durable::directory(state).join("hub.json"),
			store: Default::default(),
			covers: Default::default(),
		}
	}

	/// Work on the profiles. Reads their file the first time.
	fn with_store<T>(&self, work: impl FnOnce(&mut Store) -> T) -> T {
		let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
		work(store.get_or_insert_with(|| self.read()))
	}

	fn read(&self) -> Store {
		let read =
			std::fs::read(&self.path).and_then(|data| serde_json::from_slice(&data).map_err(std::io::Error::other));
		match read {
			Ok(store) => store,
			Err(error) if error.kind() == ErrorKind::NotFound => Store::default(),
			Err(error) => {
				// Else the next change would overwrite it.
				let kept = self.path.with_extension("json.damaged");
				let moved = std::fs::rename(&self.path, &kept).is_ok();
				tracing::warn!(%error, path = %self.path.display(), moved, "Cannot read the synced profiles; starting without any");
				Store::default()
			},
		}
	}

	/// Save `change` before it counts. `store` keeps the old state otherwise.
	fn commit(&self, store: &mut Store, mut change: Store) -> Result<(), Refused> {
		change.revision += 1;
		let data = serde_json::to_vec_pretty(&change).map_err(|error| Refused::Storage(error.into()))?;
		crate::durable::replace(&self.path, &data).map_err(Refused::Storage)?;
		*store = change;
		Ok(())
	}

	/// The profiles that `caller` sees, and the store's revision: its own and the
	/// shared ones, and with `others` those of the other devices in `paired`.
	fn profiles(&self, caller: &str, others: Option<&HashSet<String>>) -> (Vec<Profile>, u64) {
		self.with_store(|store| {
			let visible = |profile: &&Profile| {
				let owner = &profile.owner_device_uuid;
				profile.scope == Scope::Shared || owner == caller || others.is_some_and(|paired| paired.contains(owner))
			};
			(
				store.profiles.values().filter(visible).cloned().collect(),
				store.revision,
			)
		})
	}

	/// Save `write` as the profile `id`, from the revision `base`. Those of clients
	/// that are no longer in `paired` go.
	fn put(
		&self,
		id: &str,
		base: u64,
		write: ProfileWrite,
		caller: &str,
		paired: &HashSet<String>,
	) -> Result<Profile, Refused> {
		if write.name.trim().is_empty() || write.name.len() > 256 {
			return Err(Refused::Invalid("A profile needs a name of at most 256 bytes."));
		}
		let owner = match (write.scope, write.owner_device_uuid.as_deref()) {
			(Scope::Shared, _) => String::new(),
			(Scope::Device, None | Some("")) => caller.to_owned(),
			(Scope::Device, Some(owner)) if owner == caller => caller.to_owned(),
			(Scope::Device, Some(_)) => return Err(Refused::NotOwner),
		};
		self.with_store(|store| {
			let mut change = store.clone();
			change
				.profiles
				.retain(|_, profile| profile.scope == Scope::Shared || paired.contains(&profile.owner_device_uuid));
			let revision = writable(&change, id, caller)?.map_or(0, |profile| profile.revision);
			if base != revision {
				return Err(Refused::Conflict(revision));
			}
			let beside = change
				.profiles
				.values()
				.filter(|profile| profile.id != id && profile.owner_device_uuid == owner);
			if beside.count() >= MAX_PROFILES {
				return Err(Refused::Full);
			}
			let profile = Profile {
				id: id.to_owned(),
				revision: revision + 1,
				scope: write.scope,
				owner_device_uuid: owner,
				name: write.name,
				network_matcher: write.network_matcher,
				stream: write.stream,
				input_deck_id: write.input_deck_id,
				updated_unix_ms: unix_ms(SystemTime::now()),
				updated_by_device: caller.to_owned(),
			};
			change.profiles.insert(id.to_owned(), profile.clone());
			self.commit(store, change)?;
			Ok(profile)
		})
	}

	/// Delete the profile `id` at the revision `base`: whether there was one, and
	/// the store's revision.
	fn delete(&self, id: &str, base: u64, caller: &str) -> Result<(bool, u64), Refused> {
		self.with_store(|store| {
			let Some(profile) = writable(store, id, caller)? else {
				return Ok((false, store.revision));
			};
			if base != profile.revision {
				return Err(Refused::Conflict(profile.revision));
			}
			let mut change = store.clone();
			change.profiles.remove(id);
			self.commit(store, change)?;
			Ok((true, store.revision))
		})
	}

	/// The digest of an application's cover, if it was made for this `version` of
	/// its artwork.
	fn known_cover(&self, application: i32, version: &str) -> Option<Cover> {
		let covers = self.covers.lock().unwrap_or_else(PoisonError::into_inner);
		let (known, cover) = covers.get(&application)?;
		(known == version).then(|| cover.clone())
	}

	fn remember_cover(&self, application: i32, version: String, png: &[u8]) -> Option<Cover> {
		let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png)
			.into_dimensions()
			.ok()?;
		let cover = Cover {
			etag: format!("sha256:{}", hex::encode(Sha256::digest(png))),
			bytes: png.len(),
			width,
			height,
			mime: "image/png",
			updated_unix_ms: unix_ms(SystemTime::now()),
		};
		let mut covers = self.covers.lock().unwrap_or_else(PoisonError::into_inner);
		covers.insert(application, (version, cover.clone()));
		Some(cover)
	}
}

/// The profile `id`, if there is one and `caller` may change it.
fn writable<'a>(store: &'a Store, id: &str, caller: &str) -> Result<Option<&'a Profile>, Refused> {
	match store.profiles.get(id) {
		Some(profile) if profile.scope == Scope::Device && profile.owner_device_uuid != caller => {
			Err(Refused::NotOwner)
		},
		profile => Ok(profile),
	}
}

/// 1 to 64 lowercase letters, digits, `-` and `_`, of which the first is a letter
/// or digit.
fn valid_id(id: &str) -> bool {
	let first = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
	id.len() <= 64
		&& id.as_bytes().first().is_some_and(first)
		&& id.bytes().all(|c| first(&c) || matches!(c, b'-' | b'_'))
}

/// The revision in `If-Match`: `"5"`, `5` or `W/"5"`.
fn revision(value: &str) -> Option<u64> {
	let value = value.trim();
	let value = value.strip_prefix("W/").unwrap_or(value);
	let quoted = value.strip_prefix('"').and_then(|value| value.strip_suffix('"'));
	quoted.unwrap_or(value).parse().ok()
}

/// Whether `If-None-Match` names `etag`, which has its quotes.
fn is_known(known: Option<&str>, etag: &str) -> bool {
	known.is_some_and(|known| {
		known
			.split(',')
			.map(str::trim)
			.any(|tag| tag == "*" || tag.trim_start_matches("W/") == etag)
	})
}

fn text<'a>(request: &'a Request<hyper::body::Incoming>, name: &HeaderName) -> Option<&'a str> {
	request.headers().get(name)?.to_str().ok()
}

/// The answer with its tag, or that the client has it already.
fn tagged(etag: &str, known: Option<&str>, answer: impl FnOnce() -> Response<Full<Bytes>>) -> Response<Full<Bytes>> {
	let mut response = if is_known(known, etag) {
		let mut response = Response::new(Full::default());
		*response.status_mut() = StatusCode::NOT_MODIFIED;
		response
	} else {
		answer()
	};
	if let Ok(etag) = HeaderValue::from_str(etag) {
		response.headers_mut().insert(header::ETAG, etag);
	}
	response
}

impl Webserver {
	/// A request under `hub/`.
	pub(super) async fn hub_request(
		&self,
		request: Request<hyper::body::Incoming>,
		route: &str,
		client: &str,
		permissions: ClientPermissions,
	) -> Answer {
		match (request.method(), route.split_once('/')) {
			(&Method::GET, None) if route == "snapshot" => {
				let query = request.uri().query().unwrap_or_default();
				let all = query.split('&').any(|pair| pair == "all_devices=1");
				let known = text(&request, &header::IF_NONE_MATCH);
				self.hub_snapshot(client, permissions, all, known).await
			},
			(&Method::GET, Some(("covers", id))) => self.hub_cover(id, text(&request, &header::IF_NONE_MATCH)).await,
			(&Method::PUT | &Method::DELETE, Some(("profiles", id))) => {
				if !valid_id(id) {
					return Err(Refusal::new(
						StatusCode::BAD_REQUEST,
						"invalid_argument",
						"A profile's id has only lowercase letters, digits, - and _.",
					));
				}
				let base = text(&request, &header::IF_MATCH).and_then(revision).ok_or_else(|| {
					Refusal::new(
						StatusCode::PRECONDITION_REQUIRED,
						"invalid_request",
						"The request names no revision to start from.",
					)
				})?;
				let id = id.to_owned();
				self.change_profile(request, &id, base, client).await
			},
			_ => Err(Refusal::not_offered()),
		}
	}

	/// A name for a client in the profiles. Other clients see it, and its
	/// certificate's fingerprint is none of their business.
	fn hub_device(&self, client: &str) -> String {
		let digest = Sha256::new()
			.chain_update(b"hub-device\0")
			.chain_update(self.unique_id.as_bytes())
			.chain_update(b"\0")
			.chain_update(client.as_bytes())
			.finalize();
		hex::encode(&digest[..16])
	}

	fn hub_devices(&self) -> Result<HashSet<String>, Refusal> {
		let (clients, _) = self.client_manager.paired_clients().map_err(|error| {
			tracing::error!(%error, "Cannot read the paired clients");
			Refusal::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The PC could not read its devices.",
			)
		})?;
		Ok(clients
			.iter()
			.map(|client| self.hub_device(&client.credential.fingerprint))
			.collect())
	}

	async fn change_profile(
		&self,
		request: Request<hyper::body::Incoming>,
		id: &str,
		base: u64,
		client: &str,
	) -> Answer {
		let device = self.hub_device(client);
		if request.method() == Method::DELETE {
			return match self.hub.delete(id, base, &device) {
				Ok((deleted, revision)) => Ok(json_response(
					StatusCode::OK,
					&json!({ "deleted": deleted, "snapshot_revision": revision }),
				)),
				Err(refused) => refused.answer(),
			};
		}
		let body = Limited::new(request.into_body(), MAX_PROFILE_BYTES).collect().await;
		let body = body.map_err(|_| {
			Refusal::new(
				StatusCode::PAYLOAD_TOO_LARGE,
				"too_large",
				"The profile is too large or incomplete.",
			)
		})?;
		let write = serde_json::from_slice(&body.to_bytes()).map_err(|error| {
			tracing::debug!(%error, "A client sent a profile that is none");
			Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_request",
				"The PC cannot read this profile.",
			)
		})?;
		match self.hub.put(id, base, write, &device, &self.hub_devices()?) {
			Ok(profile) => Ok(tagged(&format!("\"{}\"", profile.revision), None, || {
				json_response(StatusCode::OK, &profile)
			})),
			Err(refused) => refused.answer(),
		}
	}

	async fn hub_snapshot(
		&self,
		client: &str,
		permissions: ClientPermissions,
		all: bool,
		known: Option<&str>,
	) -> Answer {
		// What other devices play and how is told only to one that may take over.
		let others = match all && permissions.other_sessions {
			true => Some(self.hub_devices()?),
			false => None,
		};
		let device = self.hub_device(client);
		let (profiles, revision) = self.hub.profiles(&device, others.as_ref());
		let capabilities = self.capabilities(client, permissions).await;
		let codecs: Vec<&str> = [
			(healthcheck::CODEC_H264, "h264"),
			(healthcheck::CODEC_HEVC, "hevc"),
			(healthcheck::CODEC_HEVC_MAIN10, "hevc10"),
			(healthcheck::CODEC_AV1_MAIN8, "av1"),
			(healthcheck::CODEC_AV1_MAIN10, "av1_10"),
			(healthcheck::CODEC_PYROWAVE, "pyrowave"),
		]
		.into_iter()
		.filter_map(|(bit, name)| (self.supported_codecs & bit != 0).then_some(name))
		.collect();
		let mut snapshot = json!({
			"schema_version": SCHEMA_VERSION,
			"snapshot_revision": revision,
			"host_unique_id": self.unique_id,
			"caller_device_uuid": device,
			"capabilities_snapshot": {
				"api_version": capabilities["api_version"],
				"features": capabilities["features"],
				"permissions": capabilities["permissions"],
				"codecs": codecs,
				"virtual_display": true,
				"hdr": self.hdr_supported,
			},
			"covers": self.hub_covers().await,
			"profiles": profiles,
			"input_decks": [],
			"host_overrides_summary": self.host_overrides(client),
		});
		let digest = Sha256::digest(snapshot.to_string());
		let etag = format!("\"sha256:{}\"", hex::encode(&digest[..16]));
		// Not part of the tag: that the time passes changes nothing.
		snapshot["generated_unix_ms"] = unix_ms(SystemTime::now()).into();
		Ok(tagged(&etag, known, || json_response(StatusCode::OK, &snapshot)))
	}

	/// What the PC sets whatever the client asks for: in every game for this
	/// client (`app_id` 0), and in single games.
	fn host_overrides(&self, client: &str) -> Vec<Value> {
		let limited = self.client_manager.settings(client).max_bitrate_kbps.is_some();
		let device = limited.then(|| json!({ "app_id": 0, "source": "device", "locked_keys": ["max_bitrate"] }));
		let catalog = self.library.catalog();
		let applications = catalog.offered().filter_map(|entry| {
			let names = entry.application.stream_limits.names();
			(!names.is_empty()).then(|| json!({ "app_id": entry.id, "source": "app", "locked_keys": names }))
		});
		device.into_iter().chain(applications).collect()
	}

	async fn hub_covers(&self) -> Vec<Value> {
		let started = Instant::now();
		let mut covers = Vec::new();
		for entry in self
			.library
			.catalog()
			.offered()
			.filter(|entry| !entry.artwork.is_empty())
		{
			let version = super::native_api::artwork_version(entry);
			let mut cover = self.hub.known_cover(entry.id, &version);
			if cover.is_none() && started.elapsed() < COVERS_FOR {
				cover = self
					.render_cover(entry)
					.await
					.and_then(|png| self.hub.remember_cover(entry.id, version, &png));
			}
			if let Some(Ok(mut cover)) = cover.map(serde_json::to_value) {
				cover["app_id"] = entry.id.into();
				cover["app_uuid"] = entry.uuid().into();
				covers.push(cover);
			}
		}
		covers
	}

	/// The image that `/appasset` serves.
	async fn render_cover(&self, entry: &CatalogEntry) -> Option<Vec<u8>> {
		let rendered = self.library.render_artwork(entry.artwork.clone()).await;
		rendered
			.inspect_err(|reason| tracing::debug!(title = entry.application.title, reason, "No cover to sync"))
			.ok()
	}

	async fn hub_cover(&self, id: &str, known: Option<&str>) -> Answer {
		let none = || Refusal::new(StatusCode::NOT_FOUND, "not_found", "This game has no cover.");
		let id = id.parse::<i32>().map_err(|_| none())?;
		let catalog = self.library.catalog();
		let entry = catalog.offered().find(|entry| entry.id == id).ok_or_else(none)?;
		let png = self.render_cover(entry).await.ok_or_else(none)?;
		let etag = format!("\"sha256:{}\"", hex::encode(Sha256::digest(&png)));
		Ok(tagged(&etag, known, || {
			let mut response = Response::new(Full::new(Bytes::from(png)));
			let png = HeaderValue::from_static("image/png");
			response.headers_mut().insert(header::CONTENT_TYPE, png);
			response
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn write(scope: &str, name: &str) -> ProfileWrite {
		let stream = json!({ "width": 1920, "fps": 60, "future_field": true });
		serde_json::from_value(json!({ "scope": scope, "name": name, "stream": stream })).unwrap()
	}

	fn hub() -> (Hub, tempfile::TempDir, HashSet<String>) {
		let directory = tempfile::tempdir().unwrap();
		let hub = Hub::beside(&directory.path().join("state.toml"));
		(hub, directory, ["a", "b"].map(String::from).into())
	}

	#[test]
	fn a_change_starts_from_the_current_revision() {
		let (hub, _directory, paired) = hub();
		let put = |base, name| hub.put("couch", base, write("device", name), "a", &paired);
		let saved = put(0, "Couch").unwrap();
		assert_eq!((saved.revision, saved.owner_device_uuid.as_str()), (1, "a"));
		assert_eq!(saved.stream["future_field"], true);
		assert!(matches!(put(0, "Other"), Err(Refused::Conflict(1))));
		assert_eq!(put(1, "Couch 2").unwrap().revision, 2);
		assert!(matches!(hub.delete("couch", 1, "a"), Err(Refused::Conflict(2))));
		assert_eq!(hub.delete("couch", 2, "a").unwrap(), (true, 3));
		assert_eq!(hub.delete("couch", 2, "a").unwrap(), (false, 3));
	}

	#[test]
	fn a_devices_profile_is_its_own() {
		let (hub, _directory, paired) = hub();
		hub.put("mine", 0, write("device", "Mine"), "a", &paired).unwrap();
		hub.put("ours", 0, write("shared", "Ours"), "a", &paired).unwrap();
		for scope in ["device", "shared"] {
			let taken = hub.put("mine", 1, write(scope, "Taken"), "b", &paired);
			assert!(matches!(taken, Err(Refused::NotOwner)), "{scope}");
		}
		assert!(matches!(hub.delete("mine", 1, "b"), Err(Refused::NotOwner)));
		assert_eq!(
			hub.put("ours", 1, write("shared", "Ours 2"), "b", &paired)
				.unwrap()
				.revision,
			2
		);
		let mut foreign = write("device", "Foreign");
		foreign.owner_device_uuid = Some("a".into());
		assert!(matches!(
			hub.put("new", 0, foreign, "b", &paired),
			Err(Refused::NotOwner)
		));

		let seen = |caller, others| -> Vec<String> {
			let (profiles, _) = hub.profiles(caller, others);
			profiles.into_iter().map(|profile| profile.id).collect()
		};
		assert_eq!(seen("b", None), ["ours"]);
		assert_eq!(seen("a", None), ["mine", "ours"]);
		assert_eq!(seen("b", Some(&paired)), ["mine", "ours"]);
		// Its trust was revoked.
		let left: HashSet<String> = ["b".to_owned()].into();
		assert_eq!(seen("b", Some(&left)), ["ours"]);
		hub.put("next", 0, write("device", "Next"), "b", &left).unwrap();
		assert_eq!(seen("a", None), ["ours"], "it is gone for good");
	}

	#[test]
	fn profiles_are_bounded_and_stay_in_their_private_file() {
		use std::os::unix::fs::PermissionsExt;
		let (hub, directory, paired) = hub();
		for number in 0..MAX_PROFILES {
			let id = format!("p{number}");
			hub.put(&id, 0, write("device", "P"), "a", &paired).unwrap();
		}
		assert!(matches!(
			hub.put("more", 0, write("device", "P"), "a", &paired),
			Err(Refused::Full)
		));
		hub.put("p0", 1, write("device", "Changed"), "a", &paired).unwrap();
		hub.put("more", 0, write("device", "P"), "b", &paired).unwrap();

		// A change that cannot be saved did not happen.
		crate::durable::fail_next("write", libc::ENOSPC);
		assert!(matches!(
			hub.put("p1", 1, write("device", "Lost"), "a", &paired),
			Err(Refused::Storage(_))
		));
		assert!(hub.profiles("a", None).0.iter().all(|profile| profile.name != "Lost"));

		let again = Hub::beside(&directory.path().join("state.toml"));
		assert_eq!(again.profiles("a", None), hub.profiles("a", None));
		let file = directory.path().join("hub.json");
		assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
		// A file that cannot be read is kept, not overwritten.
		std::fs::write(&file, "{ damaged").unwrap();
		let damaged = Hub::beside(&directory.path().join("state.toml"));
		assert!(damaged.profiles("a", None).0.is_empty());
		damaged.put("new", 0, write("device", "New"), "a", &paired).unwrap();
		let kept = std::fs::read_to_string(directory.path().join("hub.json.damaged")).unwrap();
		assert_eq!(kept, "{ damaged");
	}

	#[test]
	fn requests_are_checked() {
		for (id, valid) in [
			("couch-1_a", true),
			("-couch", false),
			("Couch", false),
			("", false),
			("../state", false),
			("a/b", false),
			(&"a".repeat(64), true),
			(&"a".repeat(65), false),
		] {
			assert_eq!(valid_id(id), valid, "{id}");
		}
		for (header, expected) in [
			("\"5\"", Some(5)),
			("W/\"7\"", Some(7)),
			("0", Some(0)),
			("\"x\"", None),
			("*", None),
		] {
			assert_eq!(revision(header), expected, "{header}");
		}
		assert!(is_known(Some("\"other\", W/\"sha256:ab\""), "\"sha256:ab\""));
		assert!(!is_known(Some("\"sha256:cd\""), "\"sha256:ab\"") && !is_known(None, "\"sha256:ab\""));
		for wrong in [
			json!({ "scope": "device", "name": "a", "x": 1 }),
			json!({ "scope": "other", "name": "a" }),
			json!({ "scope": "device", "name": "a", "network_matcher": 1 }),
			json!({ "scope": "device" }),
		] {
			assert!(
				serde_json::from_value::<ProfileWrite>(wrong.clone()).is_err(),
				"{wrong}"
			);
		}
		let (hub, _directory, paired) = hub();
		for name in [" ", &"n".repeat(257)] {
			let refused = hub.put("a", 0, write("device", name), "a", &paired);
			assert!(matches!(refused, Err(Refused::Invalid(_))));
		}
	}
}
