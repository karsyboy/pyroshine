//! File transfer in the native API: a client sends files to the transfer folder
//! and takes them from it (`files`), and browses the folders that the user shares
//! (`folders`). Off by default, and each direction needs a permission that a new
//! client does not have.
//!
//! [`folder`] keeps every path inside its folder. Files travel in pieces, so a
//! transfer needs little memory. It ends when it stands still, or when the user
//! takes the permission or the trust away.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::stream;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use self::folder::{Entry, Folder, Part};
use super::bandwidth::ResponseBody;
use super::native_api::{Answer, PREFIX, Refusal};
use super::responses::json_response;
use super::{Caller, Webserver};
use crate::clients::ClientManager;

mod config;
mod folder;

pub(crate) use self::config::FILE_LIMITS;
pub use self::config::{FilesConfig, SharedFolder};

/// What a download reads at once.
const CHUNK: usize = 256 * 1024;
/// A transfer that stands still this long ends.
const STANDSTILL: Duration = Duration::from_secs(60);
/// How often a transfer looks whether it is still allowed.
const RECHECK: Duration = Duration::from_secs(1);
/// Transfers of all clients at once.
const UPLOADS: usize = 4;
const DOWNLOADS: usize = 8;
/// Clients cannot fill the disk further than this.
const RESERVED_BYTES: u64 = 512 * 1024 * 1024;

/// The settings, and the transfers that run.
pub(super) struct Files {
	config: FilesConfig,
	/// Clients that send a file just now.
	uploading: Mutex<HashSet<String>>,
	uploads: Semaphore,
	downloads: Arc<Semaphore>,
}

impl Files {
	pub(super) fn new(config: FilesConfig) -> Self {
		Self {
			config,
			uploading: Default::default(),
			uploads: Semaphore::new(UPLOADS),
			downloads: Arc::new(Semaphore::new(DOWNLOADS)),
		}
	}

	pub(super) fn features(&self) -> Vec<&'static str> {
		let mut features = Vec::new();
		if self.config.transfer {
			features.extend(["files.upload", "files.download"]);
		}
		if !self.config.shared_folders.is_empty() {
			features.push("folders");
		}
		features
	}

	/// What `client` may do with files, for its capabilities.
	pub(super) fn grants(&self, client: &str, permissions: ClientPermissions) -> [(&'static str, bool); 3] {
		[
			("file_upload", self.config.transfer && permissions.upload_files),
			("file_download", self.config.transfer && permissions.download_files),
			("shared_folders", self.shared_with(client, permissions).next().is_some()),
		]
	}

	fn shared_with(&self, client: &str, permissions: ClientPermissions) -> impl Iterator<Item = &SharedFolder> {
		let folders = self.config.shared_folders.iter();
		folders.filter(move |folder| permissions.download_files && folder.is_for(client))
	}
}

fn refusal(status: StatusCode, code: &'static str, message: &str) -> Refusal {
	Refusal::new(status, code, message)
}

fn forbidden() -> Refusal {
	refusal(StatusCode::FORBIDDEN, "forbidden", "This device may not do that.")
}

fn invalid_name() -> Refusal {
	refusal(
		StatusCode::BAD_REQUEST,
		"invalid_name",
		"That is not a valid file name.",
	)
}

fn incomplete() -> Refusal {
	refusal(
		StatusCode::BAD_REQUEST,
		"incomplete_upload",
		"The upload ended before all of the file came.",
	)
}

fn no_room() -> Refusal {
	refusal(
		StatusCode::INSUFFICIENT_STORAGE,
		"insufficient_storage",
		"The PC does not have room for the file.",
	)
}

fn busy(message: &str) -> Refusal {
	refusal(StatusCode::CONFLICT, "transfer_busy", message)
}

/// Whatever cannot be found or is not in the folder. Clients are not told which.
fn unreadable(error: &std::io::Error) -> Refusal {
	match error.kind() {
		ErrorKind::InvalidInput => invalid_name(),
		ErrorKind::PermissionDenied | ErrorKind::Unsupported => {
			tracing::warn!(%error, "Cannot read what a client asked for");
			refusal(
				StatusCode::FORBIDDEN,
				"folder_unreadable",
				"The PC cannot read this folder.",
			)
		},
		_ => {
			tracing::debug!(%error, "A client asked for a file that is not there");
			refusal(StatusCode::NOT_FOUND, "not_found", "No such file.")
		},
	}
}

fn unwritable(error: &std::io::Error) -> Refusal {
	match error.kind() {
		ErrorKind::StorageFull | ErrorKind::QuotaExceeded => no_room(),
		ErrorKind::InvalidInput | ErrorKind::InvalidFilename => invalid_name(),
		_ => {
			tracing::warn!(%error, "Cannot write the file that a client sends");
			refusal(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The PC could not write the file.",
			)
		},
	}
}

/// Work with the file system on a thread that may wait for it.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Refusal> + Send + 'static) -> Result<T, Refusal> {
	tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| {
		tracing::error!(%error, "File transfer failed");
		Err(refusal(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The PC could not do that.",
		))
	})
}

/// A client's permission while its transfer runs.
struct Grant {
	clients: ClientManager,
	client: String,
	allowed: fn(&ClientPermissions) -> bool,
	checked: Instant,
}

impl Grant {
	fn holds(&mut self) -> bool {
		if self.checked.elapsed() < RECHECK {
			return true;
		}
		self.checked = Instant::now();
		// None for a client whose trust was revoked.
		(self.allowed)(&self.clients.permissions(&self.client))
	}
}

/// A client's place among the uploads.
struct Uploading<'a> {
	files: &'a Files,
	client: String,
	_slot: tokio::sync::SemaphorePermit<'a>,
}

impl<'a> Uploading<'a> {
	fn begin(files: &'a Files, client: &str) -> Result<Self, Refusal> {
		let slot = files
			.uploads
			.try_acquire()
			.map_err(|_| busy("The PC is receiving files from other devices."))?;
		let mut uploading = files.uploading.lock().unwrap_or_else(PoisonError::into_inner);
		if !uploading.insert(client.to_owned()) {
			return Err(busy("This device is sending another file."));
		}
		Ok(Self {
			files,
			client: client.to_owned(),
			_slot: slot,
		})
	}
}

impl Drop for Uploading<'_> {
	fn drop(&mut self) {
		let mut uploading = self.files.uploading.lock().unwrap_or_else(PoisonError::into_inner);
		uploading.remove(&self.client);
	}
}

fn query(request: &Request<Incoming>, key: &str) -> Option<String> {
	url::form_urlencoded::parse(request.uri().query()?.as_bytes())
		.find(|(name, _)| name == key)
		.map(|(_, value)| value.into_owned())
}

/// The file that `path` names, and its size.
async fn open(folder: PathBuf, path: String) -> Result<(std::fs::File, u64), Refusal> {
	blocking(move || {
		let folder = Folder::open(&folder).map_err(|error| unreadable(&error))?;
		let file = folder.file(&path).map_err(|error| unreadable(&error))?;
		let size = file.metadata().map_err(|error| unreadable(&error))?.len();
		Ok((file, size))
	})
	.await
}

/// A place among the downloads, for as long as somebody reads.
fn keep_place(permit: OwnedSemaphorePermit, standstill: Duration) -> watch::Sender<()> {
	let (progress, mut seen) = watch::channel(());
	// The body is only asked for more while the client reads.
	tokio::spawn(async move {
		while let Ok(Ok(())) = tokio::time::timeout(standstill, seen.changed()).await {}
		drop(permit);
	});
	progress
}

struct Download {
	file: tokio::fs::File,
	left: u64,
	grant: Grant,
	/// Closed once the transfer stood still for too long.
	progress: watch::Sender<()>,
}

impl Download {
	/// The next piece. A body that ends early is shorter than it said, which the
	/// client notices.
	async fn next(mut self) -> Option<(Result<Frame<Bytes>, std::convert::Infallible>, Self)> {
		if self.left == 0 || self.progress.send(()).is_err() || !self.grant.holds() {
			return None;
		}
		let mut piece = Vec::with_capacity(self.left.min(CHUNK as u64) as usize);
		let read = (&mut self.file)
			.take(self.left.min(CHUNK as u64))
			.read_buf(&mut piece)
			.await;
		match read {
			Ok(0) => None,
			Ok(read) => {
				self.left -= read as u64;
				Some((Ok(Frame::data(piece.into())), self))
			},
			Err(error) => {
				tracing::warn!(%error, "Cannot read a file for a client");
				None
			},
		}
	}
}

fn content(file: std::fs::File, size: u64, grant: Grant, progress: watch::Sender<()>) -> Response<ResponseBody> {
	let download = Download {
		file: file.into(),
		left: size,
		grant,
		progress,
	};
	let mut response = Response::new(StreamBody::new(stream::unfold(download, Download::next)).boxed_unsync());
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_LENGTH, size.into());
	for (name, value) in [
		(header::CONTENT_TYPE, "application/octet-stream"),
		(header::CACHE_CONTROL, "no-store"),
		(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
	] {
		headers.insert(name, HeaderValue::from_static(value));
	}
	response
}

/// `~` for the user's home: clients show the path.
fn shown(folder: &Path) -> String {
	let home = dirs::home_dir();
	match home.as_deref().and_then(|home| folder.strip_prefix(home).ok()) {
		Some(rest) => Path::new("~").join(rest).display().to_string(),
		None => folder.display().to_string(),
	}
}

fn file_entry(entry: &Entry) -> Value {
	json!({ "name": entry.name, "size": entry.size, "modified_unix_ms": entry.modified_unix_ms })
}

/// Whether this module serves `route` of the native API.
pub(super) fn serves(route: &str) -> bool {
	["files", "folders"].contains(&route.split('/').next().unwrap_or_default())
}

impl Webserver {
	/// A request that [`serves`] names.
	pub(super) async fn file_request(&self, request: Request<Incoming>, caller: &Caller) -> Response<ResponseBody> {
		let result = match self.native_client(caller) {
			Ok((client, permissions)) => self.answer_files(request, client, permissions).await,
			Err(refusal) => Err(refusal),
		};
		result.unwrap_or_else(|refusal| refusal.response().map(BodyExt::boxed_unsync))
	}

	async fn answer_files(
		&self,
		request: Request<Incoming>,
		client: &str,
		permissions: ClientPermissions,
	) -> Result<Response<ResponseBody>, Refusal> {
		let route = request.uri().path().strip_prefix(PREFIX).unwrap_or_default().to_owned();
		let whole = |answer: Answer| answer.map(|response| response.map(BodyExt::boxed_unsync));
		if let Some(rest) = route.strip_prefix("folders") {
			return self.folder_request(request, rest, client, permissions).await;
		}
		let config = &self.files.config;
		if !config.transfer {
			return Err(refusal(
				StatusCode::FORBIDDEN,
				"file_transfer_disabled",
				"File transfer is off on this PC.",
			));
		}
		let folder = config.folder().ok_or_else(|| {
			tracing::error!("Cannot tell where the transfer folder is; set files.folder");
			refusal(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The PC could not open its transfer folder.",
			)
		})?;
		match (request.method(), route.as_str()) {
			(&Method::GET, "files") if !permissions.download_files => Err(forbidden()),
			(&Method::POST, "files") if !permissions.upload_files => Err(forbidden()),
			(&Method::GET, "files/content") if !permissions.download_files => Err(forbidden()),
			(&Method::GET, "files") => {
				let max_file_bytes = config.max_bytes();
				whole(blocking(move || list_transfers(&folder, max_file_bytes)).await)
			},
			(&Method::POST, "files") => {
				let name = query(&request, "name").ok_or_else(invalid_name)?;
				blocking({
					let folder = folder.clone();
					move || make_folder(&folder)
				})
				.await?;
				whole(self.receive(request, folder, String::new(), name, client).await)
			},
			(&Method::GET, "files/content") => {
				// Directories in the folder are not part of it.
				let name = query(&request, "name").filter(|name| folder::valid_name(name));
				self.send(folder, name.ok_or_else(invalid_name)?, client).await
			},
			_ => Err(Refusal::not_offered()),
		}
	}

	/// `rest` follows `folders` in the route.
	async fn folder_request(
		&self,
		request: Request<Incoming>,
		rest: &str,
		client: &str,
		permissions: ClientPermissions,
	) -> Result<Response<ResponseBody>, Refusal> {
		let whole = |answer: Answer| answer.map(|response| response.map(BodyExt::boxed_unsync));
		if self.files.config.shared_folders.is_empty() {
			return Err(refusal(
				StatusCode::FORBIDDEN,
				"folders_disabled",
				"This PC shares no folders.",
			));
		}
		let writable = |folder: &SharedFolder| folder.write && permissions.upload_files;
		if rest.is_empty() && request.method() == Method::GET {
			let folders: Vec<Value> = self
				.files
				.shared_with(client, permissions)
				.map(|folder| {
					let access = if writable(folder) { "write" } else { "read" };
					json!({ "id": folder.id(), "name": folder.name, "access": access })
				})
				.collect();
			return whole(Ok(json_response(StatusCode::OK, &json!({ "folders": folders }))));
		}
		let (id, action) = rest
			.strip_prefix('/')
			.and_then(|rest| rest.split_once('/'))
			.ok_or_else(Refusal::not_offered)?;
		// One that is not for this client does not exist for it.
		let folder = self
			.files
			.shared_with(client, permissions)
			.find(|folder| folder.id() == id)
			.ok_or_else(Refusal::not_offered)?;
		let root = folder
			.path()
			.ok_or_else(|| unreadable(&ErrorKind::Unsupported.into()))?;
		let path = query(&request, "path").unwrap_or_default();
		if !folder::valid_path(&path) {
			return Err(invalid_name());
		}
		match (request.method(), action) {
			(&Method::GET, "entries") => whole(blocking(move || list_folder(&root, &path)).await),
			(&Method::GET, "content") => self.send(root, path, client).await,
			(&Method::PUT, "content") if !writable(folder) => Err(refusal(
				StatusCode::FORBIDDEN,
				"forbidden",
				"This device may not write to this folder.",
			)),
			(&Method::PUT, "content") => {
				let (directory, name) = path.rsplit_once('/').unwrap_or(("", &path));
				let (directory, name) = (directory.to_owned(), name.to_owned());
				whole(self.receive(request, root, directory, name, client).await)
			},
			_ => Err(Refusal::not_offered()),
		}
	}

	fn grant(&self, client: &str, allowed: fn(&ClientPermissions) -> bool) -> Grant {
		Grant {
			clients: self.client_manager.clone(),
			client: client.to_owned(),
			allowed,
			checked: Instant::now(),
		}
	}

	async fn send(&self, folder: PathBuf, path: String, client: &str) -> Result<Response<ResponseBody>, Refusal> {
		let slots = self.files.downloads.clone();
		let permit = slots
			.try_acquire_owned()
			.map_err(|_| busy("The PC is sending files to other devices."))?;
		let (file, size) = open(folder, path).await?;
		tracing::info!(size, "A client takes a file from this PC");
		let grant = self.grant(client, |permissions| permissions.download_files);
		Ok(content(file, size, grant, keep_place(permit, STANDSTILL)))
	}

	/// Receive exactly `Content-Length` bytes as `name` in the `directory` of
	/// `root`, which must exist.
	async fn receive(
		&self,
		request: Request<Incoming>,
		root: PathBuf,
		directory: String,
		name: String,
		client: &str,
	) -> Answer {
		if !folder::valid_name(&name) {
			return Err(invalid_name());
		}
		let length = request
			.headers()
			.get(header::CONTENT_LENGTH)
			.and_then(|length| length.to_str().ok()?.parse::<u64>().ok())
			.ok_or_else(|| {
				refusal(
					StatusCode::LENGTH_REQUIRED,
					"length_required",
					"The upload does not say how large it is.",
				)
			})?;
		if length > self.files.config.max_bytes() {
			let message = format!("The PC takes files of up to {} MiB.", self.files.config.max_file_mib);
			return Err(Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message));
		}
		let _uploading = Uploading::begin(&self.files, client)?;
		let (part, file) = blocking(move || {
			let folder = Folder::open(&root).map_err(|error| unreadable(&error))?;
			let directory = folder.directory(&directory).map_err(|error| unreadable(&error))?;
			let free = directory.free_bytes().map_err(|error| unwritable(&error))?;
			if length > free.saturating_sub(RESERVED_BYTES) {
				return Err(no_room());
			}
			directory.part().map_err(|error| unwritable(&error))
		})
		.await?;
		let grant = self.grant(client, |permissions| permissions.upload_files);
		let name = store(request.into_body(), length, part, file, name, grant, STANDSTILL).await?;
		tracing::info!(size = length, "A client sent a file to this PC");
		tracing::debug!(name, "The received file");
		Ok(json_response(
			StatusCode::CREATED,
			&json!({ "name": name, "size": length }),
		))
	}
}

/// Write `body` to `file`, and give it its name once all of it came.
async fn store<B>(
	mut body: B,
	length: u64,
	part: Part,
	file: std::fs::File,
	name: String,
	mut grant: Grant,
	standstill: Duration,
) -> Result<String, Refusal>
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
{
	let mut file = tokio::fs::File::from_std(file);
	let mut received = 0;
	loop {
		let frame = tokio::time::timeout(standstill, body.frame()).await;
		let Some(frame) = frame.map_err(|_| incomplete())? else {
			break;
		};
		let Ok(data) = frame.map_err(|_| incomplete())?.into_data() else {
			continue;
		};
		received += data.len() as u64;
		// The room was checked for no more than this.
		if received > length {
			return Err(incomplete());
		}
		if !grant.holds() {
			return Err(forbidden());
		}
		file.write_all(&data).await.map_err(|error| unwritable(&error))?;
	}
	if received != length {
		return Err(incomplete());
	}
	file.sync_all().await.map_err(|error| unwritable(&error))?;
	drop(file);
	blocking(move || part.publish(&name).map_err(|error| unwritable(&error))).await
}

fn make_folder(folder: &Path) -> Result<(), Refusal> {
	use std::os::unix::fs::DirBuilderExt;
	let mut builder = std::fs::DirBuilder::new();
	let made = builder.recursive(true).mode(0o700).create(folder);
	made.map_err(|error| {
		tracing::warn!(folder = %folder.display(), %error, "Cannot create the transfer folder");
		refusal(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The PC could not open its transfer folder.",
		)
	})
}

fn list_transfers(folder: &Path, max_file_bytes: u64) -> Answer {
	make_folder(folder)?;
	let directory = Folder::open(folder)
		.and_then(|folder| folder.directory(""))
		.map_err(|error| unreadable(&error))?;
	let entries = directory.entries().map_err(|error| unreadable(&error))?;
	let free = directory.free_bytes().unwrap_or(0);
	let files: Vec<Value> = entries
		.iter()
		.filter(|entry| !entry.directory)
		.map(file_entry)
		.collect();
	Ok(json_response(
		StatusCode::OK,
		&json!({
			"folder": shown(folder),
			"free_bytes": free.saturating_sub(RESERVED_BYTES),
			"max_file_bytes": max_file_bytes,
			"files": files,
		}),
	))
}

fn list_folder(root: &Path, path: &str) -> Answer {
	let entries = Folder::open(root)
		.and_then(|folder| folder.directory(path)?.entries())
		.map_err(|error| unreadable(&error))?;
	let entries: Vec<Value> = entries
		.iter()
		.map(|entry| {
			let mut listed = file_entry(entry);
			listed["kind"] = if entry.directory { "dir" } else { "file" }.into();
			listed
		})
		.collect();
	Ok(json_response(
		StatusCode::OK,
		&json!({ "path": path, "entries": entries }),
	))
}

#[cfg(test)]
mod tests;
