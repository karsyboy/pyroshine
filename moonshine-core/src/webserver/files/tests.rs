//! File transfer over the wire, and how transfers end.

use std::net::SocketAddr;

use http_body_util::Full;

use super::*;
use crate::webserver::WebLimits;
use crate::webserver::security_tests::{Fixture, caller, fixture, raw_exchange};

const OWNER: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const OTHER: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b";
const BOTH: ClientPermissions = ClientPermissions {
	upload_files: true,
	download_files: true,
	..ClientPermissions::NONE
};

struct Host {
	fixture: Fixture,
	directory: tempfile::TempDir,
}

struct Reply {
	status: u16,
	head: String,
	body: Vec<u8>,
}

impl Reply {
	fn json(&self) -> Value {
		serde_json::from_slice(&self.body).unwrap_or_default()
	}

	fn refusal(&self) -> (u16, String) {
		(
			self.status,
			self.json()["error"]["code"].as_str().unwrap_or_default().to_owned(),
		)
	}
}

impl Host {
	/// With the transfer folder `transfer` and the shared folder `music`.
	async fn new(change: impl FnOnce(&mut FilesConfig)) -> Self {
		let directory = tempfile::tempdir().unwrap();
		let music = directory.path().join("music");
		std::fs::create_dir_all(music.join("albums")).unwrap();
		std::fs::write(music.join("song.ogg"), "la la la").unwrap();
		std::fs::write(directory.path().join("secret"), "secret").unwrap();
		std::os::unix::fs::symlink(directory.path(), music.join("out")).unwrap();
		let mut config = FilesConfig {
			transfer: true,
			folder: Some(directory.path().join("transfer")),
			max_file_mib: 1,
			shared_folders: vec![SharedFolder {
				name: "Music".into(),
				path: music,
				write: true,
				devices: Vec::new(),
			}],
		};
		change(&mut config);
		let mut fixture = fixture(true, WebLimits::default());
		fixture.server.files = Arc::new(Files::new(config));
		for client in [OWNER, OTHER] {
			let trust = fixture.client_manager.persistent_state();
			trust.pair(client.into(), client.into()).unwrap();
		}
		let host = Self { fixture, directory };
		host.permit(OWNER, BOTH).await;
		host
	}

	async fn permit(&self, client: &str, permissions: ClientPermissions) {
		let sessions = &self.fixture.server.session_manager;
		let clients = &self.fixture.client_manager;
		clients.set_permissions(sessions, client, permissions).await.unwrap();
	}

	async fn send(&self, client: Option<&str>, method: &str, route: &str, headers: &str, body: &str) -> Reply {
		let caller = Caller {
			fingerprint: client.map(str::to_owned),
			..caller("192.168.1.50:50000".parse::<SocketAddr>().unwrap(), None, true)
		};
		let request =
			format!("{method} /api/native/v1/{route} HTTP/1.1\r\nHost: pc\r\n{headers}Connection: close\r\n\r\n{body}");
		let answer = raw_exchange(&self.fixture.server, caller, request).await;
		let end = answer.windows(4).position(|part| part == b"\r\n\r\n").unwrap();
		Reply {
			status: std::str::from_utf8(&answer[9..12]).unwrap().parse().unwrap(),
			head: String::from_utf8_lossy(&answer[..end]).to_ascii_lowercase(),
			body: answer[end + 4..].to_vec(),
		}
	}

	async fn get(&self, client: &str, route: &str) -> Reply {
		self.send(Some(client), "GET", route, "", "").await
	}

	async fn put(&self, client: &str, method: &str, route: &str, body: &str) -> Reply {
		let length = format!("Content-Length: {}\r\n", body.len());
		self.send(Some(client), method, route, &length, body).await
	}

	fn music(&self) -> String {
		format!("folders/{}", self.fixture.server.files.config.shared_folders[0].id())
	}
}

#[tokio::test]
async fn files_go_to_the_transfer_folder_and_back() {
	let host = Host::new(|_| {}).await;
	let empty = host.get(OWNER, "files").await.json();
	assert_eq!(
		(&empty["files"], &empty["max_file_bytes"]),
		(&json!([]), &json!(1_048_576))
	);
	let sent = host
		.put(OWNER, "POST", "files?name=a%20b.txt&uniqueid=1", "hello")
		.await;
	assert_eq!(
		(sent.status, sent.json()),
		(201, json!({ "name": "a b.txt", "size": 5 }))
	);
	let again = host.put(OWNER, "POST", "files?name=a%20b.txt", "other").await;
	assert_eq!(again.json()["name"], "a b (2).txt", "nothing is replaced");
	std::fs::create_dir(host.directory.path().join("transfer/folder")).unwrap();
	let list = host.get(OWNER, "files").await.json();
	let names: Vec<_> = list["files"]
		.as_array()
		.unwrap()
		.iter()
		.map(|file| &file["name"])
		.collect();
	assert_eq!(names, ["a b (2).txt", "a b.txt"]);
	let taken = host.get(OWNER, "files/content?name=a+b.txt").await;
	assert_eq!((taken.status, taken.body.as_slice()), (200, b"hello".as_slice()));
	assert!(taken.head.contains("content-length: 5") && taken.head.contains("nosniff"));
	for name in ["..%2Fsecret", "%2Fetc%2Fpasswd", "..", ".hidden", "", "a%2Fb", "a%00b"] {
		let route = format!("files/content?name={name}");
		assert_eq!(
			host.get(OWNER, &route).await.refusal(),
			(400, "invalid_name".into()),
			"{name}"
		);
		let sent = host.put(OWNER, "POST", &format!("files?name={name}"), "x").await;
		assert_eq!(sent.refusal(), (400, "invalid_name".into()), "{name}");
	}
	assert_eq!(host.get(OWNER, "files/content").await.refusal().0, 400);
	assert_eq!(
		host.get(OWNER, "files/content?name=none").await.refusal(),
		(404, "not_found".into())
	);
	assert_eq!(host.get(OWNER, "files/content?name=folder").await.status, 404);
}

#[tokio::test]
async fn an_upload_has_to_fit_and_be_complete() {
	let host = Host::new(|_| {}).await;
	let send = async |headers: &str, body: &str| {
		let reply = host.send(Some(OWNER), "POST", "files?name=x", headers, body).await;
		reply.refusal()
	};
	assert_eq!(send("", "").await, (411, "length_required".into()));
	let chunked = send("Transfer-Encoding: chunked\r\n", "1\r\nx\r\n0\r\n\r\n").await;
	assert_eq!(chunked, (411, "length_required".into()));
	assert_eq!(send("Content-Length: 1048577\r\n", "").await, (413, "too_large".into()));
	assert_eq!(host.put(OWNER, "POST", "files?name=empty", "").await.status, 201);

	let files = &host.fixture.server.files;
	let running = Uploading::begin(files, OWNER).ok().unwrap();
	assert_eq!(send("Content-Length: 1\r\n", "x").await, (409, "transfer_busy".into()));
	drop(running);
	let others: Vec<_> = (0..UPLOADS)
		.map(|n| Uploading::begin(files, &n.to_string()).ok().unwrap())
		.collect();
	assert_eq!(send("Content-Length: 1\r\n", "x").await, (409, "transfer_busy".into()));
	drop(others);
	assert_eq!(host.put(OWNER, "POST", "files?name=x", "x").await.status, 201);
	let names: Vec<_> = std::fs::read_dir(host.directory.path().join("transfer"))
		.unwrap()
		.map(|entry| entry.unwrap().file_name())
		.collect();
	assert_eq!(names.len(), 2, "nothing is left of the others: {names:?}");
}

#[tokio::test]
async fn shared_folders_are_browsed_and_never_left() {
	let host = Host::new(|_| {}).await;
	let music = host.music();
	let folders = host.get(OWNER, "folders").await.json();
	assert_eq!(folders["folders"][0]["name"], "Music");
	assert_eq!(folders["folders"][0]["access"], "write");
	assert!(!folders.to_string().contains(host.directory.path().to_str().unwrap()));
	let list = host.get(OWNER, &format!("{music}/entries?path=")).await.json();
	let seen: Vec<_> = list["entries"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| (entry["name"].as_str().unwrap(), entry["kind"].as_str().unwrap()))
		.collect();
	assert_eq!(seen, [("albums", "dir"), ("song.ogg", "file")], "no link");
	let song = host.get(OWNER, &format!("{music}/content?path=song.ogg")).await;
	assert_eq!(song.body, b"la la la");
	let sent = host
		.put(OWNER, "PUT", &format!("{music}/content?path=albums/new.ogg"), "la")
		.await;
	assert_eq!((sent.status, &sent.json()["name"]), (201, &json!("new.ogg")));
	assert!(host.directory.path().join("music/albums/new.ogg").is_file());

	for path in [
		"../secret",
		"albums/../../secret",
		"/etc/passwd",
		"a//b",
		".ssh/id",
		"./song.ogg",
		"a%00",
	] {
		let path = path.replace('/', "%2F");
		for (method, action) in [("GET", "content"), ("GET", "entries"), ("PUT", "content")] {
			let reply = host
				.put(OWNER, method, &format!("{music}/{action}?path={path}"), "x")
				.await;
			assert_eq!(
				reply.refusal(),
				(400, "invalid_name".into()),
				"{method} {action} {path}"
			);
		}
	}
	for route in [
		"content?path=out/secret",
		"entries?path=out",
		"content?path=albums",
		"entries?path=song.ogg",
	] {
		assert_eq!(
			host.get(OWNER, &format!("{music}/{route}")).await.status,
			404,
			"{route}"
		);
	}
	for path in ["out/new", "missing/new"] {
		let reply = host
			.put(OWNER, "PUT", &format!("{music}/content?path={path}"), "x")
			.await;
		assert_eq!(reply.status, 404, "{path}");
	}
	assert!(!host.directory.path().join("new").exists());
	// Not a file name: the folder itself.
	let reply = host.put(OWNER, "PUT", &format!("{music}/content?path="), "x").await;
	assert_eq!(reply.refusal(), (400, "invalid_name".into()));
}

#[tokio::test]
async fn every_request_needs_trust_the_setting_and_the_permission() {
	let host = Host::new(|_| {}).await;
	let music = host.music();
	let requests = [
		("GET", "files".to_owned()),
		("POST", "files?name=x".to_owned()),
		("GET", "files/content?name=x".to_owned()),
		("GET", "folders".to_owned()),
		("GET", format!("{music}/entries")),
		("GET", format!("{music}/content?path=song.ogg")),
		("PUT", format!("{music}/content?path=x")),
	];
	for client in [None, Some("stranger")] {
		for (method, route) in &requests {
			let reply = host.send(client, method, route, "Content-Length: 0\r\n", "").await;
			assert_eq!(reply.refusal(), (403, "not_paired".into()), "{route}");
		}
	}
	// A new client may nothing of it, and does not learn what is shared.
	assert_eq!(host.get(OTHER, "folders").await.json(), json!({ "folders": [] }));
	for (method, route) in requests.iter().filter(|(_, route)| route != "folders") {
		let status = host.put(OTHER, method, route, "").await.status;
		assert!([403, 404].contains(&status), "{route}: {status}");
	}
	let only = |upload_files| ClientPermissions {
		upload_files,
		download_files: !upload_files,
		..ClientPermissions::NONE
	};
	host.permit(OTHER, only(true)).await;
	assert_eq!(host.get(OTHER, "files").await.refusal(), (403, "forbidden".into()));
	assert_eq!(host.put(OTHER, "POST", "files?name=x", "x").await.status, 201);
	assert_eq!(host.put(OTHER, "PUT", &requests[6].1, "x").await.status, 404);
	host.permit(OTHER, only(false)).await;
	assert_eq!(host.get(OTHER, "files/content?name=x").await.status, 200);
	assert_eq!(
		host.put(OTHER, "POST", "files?name=x", "x").await.refusal(),
		(403, "forbidden".into())
	);
	assert_eq!(host.get(OTHER, "folders").await.json()["folders"][0]["access"], "read");
	assert_eq!(
		host.put(OTHER, "PUT", &requests[6].1, "x").await.refusal(),
		(403, "forbidden".into())
	);

	// Nothing over plain HTTP.
	let caller = caller("192.168.1.50:50000".parse::<SocketAddr>().unwrap(), None, false);
	let request = "GET /api/native/v1/files HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n";
	let answer = raw_exchange(&host.fixture.server, caller, request.into()).await;
	assert!(answer.starts_with(b"HTTP/1.1 404"));

	let off = Host::new(|config| *config = FilesConfig::default()).await;
	assert_eq!(
		off.get(OWNER, "files").await.refusal(),
		(403, "file_transfer_disabled".into())
	);
	assert_eq!(
		off.get(OWNER, "folders").await.refusal(),
		(403, "folders_disabled".into())
	);
}

#[tokio::test]
async fn capabilities_follow_the_settings_and_the_client() {
	let host = Host::new(|config| config.shared_folders[0].devices = vec![OWNER.to_uppercase()]).await;
	host.permit(OTHER, BOTH).await;
	let capabilities = async |host: &Host, client| {
		let answer = host.get(client, "capabilities").await.json();
		let has = |feature| answer["features"].as_array().unwrap().contains(&json!(feature));
		let features = [has("files.upload"), has("files.download"), has("folders")];
		let permissions =
			["file_upload", "file_download", "shared_folders"].map(|name| answer["permissions"][name] == true);
		(features, permissions)
	};
	assert_eq!(capabilities(&host, OWNER).await, ([true; 3], [true; 3]));
	assert_eq!(capabilities(&host, OTHER).await, ([true; 3], [true, true, false]));
	// It is not among those that the folder is shared with.
	let music = host.music();
	assert_eq!(host.get(OTHER, &format!("{music}/entries")).await.status, 404);
	assert_eq!(host.get(OWNER, &format!("{music}/entries")).await.status, 200);
	let off = Host::new(|config| *config = FilesConfig::default()).await;
	assert_eq!(capabilities(&off, OWNER).await, ([false; 3], [false; 3]));
}

/// The folder, a part of a file in it, and its client's permission.
fn arriving(host: &Host) -> (Part, std::fs::File, Grant) {
	let folder = Folder::open(host.directory.path()).unwrap();
	let (part, file) = folder.directory("").unwrap().part().unwrap();
	let mut grant = host.fixture.server.grant(OWNER, |permissions| permissions.upload_files);
	grant.checked = Instant::now() - RECHECK * 2;
	(part, file, grant)
}

#[tokio::test]
async fn an_upload_that_breaks_off_leaves_nothing() {
	let host = Host::new(|_| {}).await;
	let left = || {
		let names = std::fs::read_dir(host.directory.path()).unwrap();
		names
			.map(|entry| entry.unwrap().file_name())
			.filter(|name| name != "music" && name != "secret")
			.count()
	};
	let short = Duration::from_millis(50);
	// Fewer bytes than announced, more, and none for too long.
	for (body, length) in [("abc", 5), ("abcdef", 5)] {
		let (part, file, grant) = arriving(&host);
		let stored = store(
			Full::new(Bytes::from(body)),
			length,
			part,
			file,
			"x".into(),
			grant,
			short,
		)
		.await;
		assert_eq!(stored.unwrap_err().status(), StatusCode::BAD_REQUEST, "{body}");
		assert_eq!(left(), 0);
	}
	let (part, file, grant) = arriving(&host);
	let body = StreamBody::new(stream::pending::<Result<Frame<Bytes>, std::io::Error>>());
	let stored = store(body, 5, part, file, "x".into(), grant, short).await;
	assert_eq!(stored.unwrap_err().status(), StatusCode::BAD_REQUEST);
	assert_eq!(left(), 0);
	// The user takes the permission away.
	let (part, file, grant) = arriving(&host);
	host.permit(OWNER, ClientPermissions::default()).await;
	let stored = store(Full::new(Bytes::from("abcde")), 5, part, file, "x".into(), grant, short).await;
	assert_eq!(stored.unwrap_err().status(), StatusCode::FORBIDDEN);
	assert_eq!(left(), 0);
}

#[tokio::test]
async fn a_download_ends_with_the_permission_and_when_nobody_reads() {
	let host = Host::new(|_| {}).await;
	let path = host.directory.path().join("large");
	std::fs::write(&path, vec![7; CHUNK * 3]).unwrap();
	let slots = Arc::new(Semaphore::new(1));
	let start = |standstill| {
		let file = std::fs::File::open(&path).unwrap();
		let grant = host
			.fixture
			.server
			.grant(OWNER, |permissions| permissions.download_files);
		let permit = slots.clone().try_acquire_owned().unwrap();
		content(file, CHUNK as u64 * 3, grant, keep_place(permit, standstill)).into_body()
	};
	let freed = async || {
		let freed = tokio::time::timeout(Duration::from_secs(5), slots.acquire()).await;
		assert!(freed.is_ok());
	};
	let whole = start(STANDSTILL).collect().await.unwrap().to_bytes();
	assert_eq!(whole.len(), CHUNK * 3);
	freed().await;

	let mut stalled = start(Duration::from_millis(20));
	assert!(stalled.frame().await.is_some());
	freed().await;
	assert!(stalled.frame().await.is_none(), "it lost its place");

	let mut revoked = start(STANDSTILL);
	assert!(revoked.frame().await.is_some());
	let clients = &host.fixture.client_manager;
	clients.persistent_state().revoke(None, Some(OWNER)).unwrap();
	tokio::time::sleep(RECHECK + Duration::from_millis(100)).await;
	assert!(revoked.frame().await.is_none());
}
