//! The download against a server of the test's own, with a small archive in
//! place of NVIDIA's, and what of it is trusted afterwards.

use std::io::Write as _;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;
use crate::https::Client;

fn sha256(bytes: &[u8]) -> String {
	hex::encode(digest::digest(&digest::SHA256, bytes))
}

/// The files of the small runtime. The core library is there under its real name.
fn contents() -> Vec<(&'static str, Vec<u8>)> {
	vec![
		("libs/first.so", vec![1; 300_000]),
		(CORE_LIBRARY, b"the core".to_vec()),
		("terms/LICENSE", b"the terms".to_vec()),
	]
}

pub(crate) fn archive(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
	let mut writer = ZipWriter::new(io::Cursor::new(Vec::new()));
	for (path, bytes) in files {
		writer.start_file(*path, SimpleFileOptions::default()).unwrap();
		writer.write_all(bytes).unwrap();
	}
	writer.finish().unwrap().into_inner()
}

/// The small runtime as NVIDIA packs its own: between files that are not wanted.
pub(crate) fn wheel() -> Vec<u8> {
	let mut files = vec![
		("../outside.so", b"escaped".to_vec()),
		("/tmp/absolute.so", b"escaped".to_vec()),
		("nvvfx/__init__.py", b"import os".to_vec()),
	];
	files.extend(contents());
	files.push(("nvvfx/libs/libOther.so", b"another effect".to_vec()));
	archive(&files)
}

/// A pin for `download` at `url` with the files of the small runtime.
pub(crate) fn pin(url: &str, download: &[u8]) -> Pin {
	let mut libraries: Vec<_> = contents()
		.iter()
		.map(|(path, bytes)| PinnedFile {
			path: (*path).into(),
			size: bytes.len() as u64,
			sha256: sha256(bytes),
		})
		.collect();
	let licenses = libraries.split_off(2);
	Pin {
		version: "1.2.3".into(),
		url: url.parse().unwrap(),
		size: download.len() as u64,
		sha256: sha256(download),
		libraries,
		licenses,
	}
}

/// What the server sends for a request.
pub(crate) enum Answer {
	/// The head and body, then the end of the connection.
	All(Vec<u8>),
	/// Then nothing, with the connection open.
	Hang(Vec<u8>),
}

pub(crate) fn ok(body: &[u8]) -> Vec<u8> {
	let mut answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
	answer.extend(body);
	answer
}

/// An HTTPS server on this computer that only its own [`Self::client`] trusts.
pub(crate) struct Server {
	port: u16,
	roots: rustls::RootCertStore,
	pub(crate) requests: Arc<AtomicUsize>,
}

impl Server {
	/// `answer` gets the path of each request.
	pub(crate) async fn start(answer: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Self {
		let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
		let certificate = identity.cert.der().clone();
		let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
		let config = rustls::ServerConfig::builder()
			.with_no_client_auth()
			.with_single_cert(vec![certificate.clone()], key.into())
			.unwrap();
		let mut roots = rustls::RootCertStore::empty();
		roots.add(certificate).unwrap();
		let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let requests = Arc::new(AtomicUsize::new(0));
		let (answer, counter) = (Arc::new(answer), requests.clone());
		tokio::spawn(async move {
			while let Ok((stream, _)) = listener.accept().await {
				let (acceptor, answer, counter) = (acceptor.clone(), answer.clone(), counter.clone());
				tokio::spawn(async move {
					let Ok(stream) = acceptor.accept(stream).await else {
						return;
					};
					let mut stream = BufReader::new(stream);
					let mut request = String::new();
					while !request.ends_with("\r\n\r\n") {
						if stream.read_line(&mut request).await.unwrap_or(0) == 0 {
							return;
						}
					}
					counter.fetch_add(1, Ordering::SeqCst);
					let path = request.split(' ').nth(1).unwrap();
					let (bytes, hang) = match answer(path) {
						Answer::All(bytes) => (bytes, false),
						Answer::Hang(bytes) => (bytes, true),
					};
					// The client may have seen enough.
					let _ = stream.get_mut().write_all(&bytes).await;
					let _ = stream.get_mut().flush().await;
					if hang {
						std::future::pending::<()>().await;
					}
					let _ = stream.get_mut().shutdown().await;
				});
			}
		});
		Self { port, roots, requests }
	}

	pub(crate) fn client(&self) -> Client {
		Client::trusting(self.roots.clone())
	}

	pub(crate) fn url(&self, path: &str) -> String {
		format!("https://localhost:{}{path}", self.port)
	}
}

fn names(folder: &Path) -> Vec<String> {
	let mut names: Vec<_> = std::fs::read_dir(folder)
		.into_iter()
		.flatten()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.collect();
	names.sort();
	names
}

fn never() -> bool {
	false
}

/// Unpack `download` as if it had just been received.
fn install(runtime: &Runtime, download: &[u8]) -> Result<(), RuntimeError> {
	let (attempt, mut file) = runtime.begin()?;
	file.write_all(download).unwrap();
	runtime.install(attempt, file, &never)
}

fn installed(root: &Path) -> Runtime {
	let wheel = wheel();
	let runtime = Runtime::new(root.join("truehdr"), pin("https://localhost/", &wheel));
	install(&runtime, &wheel).unwrap();
	runtime
}

fn opens(runtime: &Runtime) -> Result<(), String> {
	// As if the libraries could not be loaded, which keeps the folder free to change.
	match runtime.load(|_| Err::<(), _>("opened".into())) {
		Err(reason) if reason == "opened" => Ok(()),
		result => result,
	}
}

#[tokio::test]
async fn a_download_installs_the_listed_files_and_nothing_else() {
	let wheel = wheel();
	let server = Server::start({
		let wheel = wheel.clone();
		move |_| Answer::All(ok(&wheel))
	})
	.await;
	let home = tempfile::tempdir().unwrap();
	let runtime = Runtime::new(home.path().join("new/truehdr"), pin(&server.url("/wheel"), &wheel));
	assert_eq!(runtime.state(), State::Missing);

	let (attempt, file) = runtime.begin().unwrap();
	let mut progress = Vec::new();
	let file = download(
		&server.client(),
		&runtime.pin,
		file,
		Duration::from_secs(5),
		|received| progress.push(received),
	)
	.await
	.unwrap();
	assert_eq!(progress.last(), Some(&(wheel.len() as u64)));
	assert!(progress.is_sorted());
	assert_eq!(runtime.state(), State::Missing, "only a complete folder has its name");
	runtime.install(attempt, file, &never).unwrap();

	assert_eq!(runtime.state(), State::Complete);
	assert_eq!(names(home.path()), ["new"]);
	assert_eq!(names(&runtime.root), ["1.2.3"], "no download is left");
	assert_eq!(names(&runtime.folder()), ["libs", "nvvfx", MANIFEST, "terms"]);
	assert_eq!(names(&runtime.folder().join("nvvfx/libs")), ["libVideoFX.so"]);
	for (path, bytes) in contents() {
		let path = runtime.folder().join(path);
		assert_eq!(std::fs::read(&path).unwrap(), bytes);
		assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
	}
	for folder in [&runtime.root, &runtime.folder(), &runtime.folder().join("libs")] {
		assert_eq!(folder.metadata().unwrap().mode() & 0o777, 0o700, "{}", folder.display());
	}
	opens(&runtime).unwrap();
}

#[tokio::test]
async fn only_the_pinned_file_is_accepted() {
	fn answer(path: &str, wheel: &[u8]) -> Answer {
		let to = |location: &str| {
			Answer::All(format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").into_bytes())
		};
		let mut other = wheel.to_vec();
		*other.last_mut().unwrap() ^= 1;
		// Without a length, the end of the connection ends the body.
		let unannounced = |body: &[u8]| [b"HTTP/1.1 200 OK\r\n\r\n", body].concat();
		match path {
			"/good" => Answer::All(ok(wheel)),
			"/unannounced" => Answer::All(unannounced(wheel)),
			"/hop/3" => to("2"),
			"/hop/2" => to("/hop/1"),
			"/hop/1" => to("/good"),
			"/hop/4" => to("/hop/3"),
			"/loop" => to("/loop"),
			"/plain" => to("http://localhost/good"),
			"/nowhere" => Answer::All(b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n".to_vec()),
			"/gone" => Answer::All(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()),
			"/other" => Answer::All(ok(&other)),
			"/short" => Answer::All(unannounced(&wheel[..1000])),
			"/announces-less" => Answer::All(ok(&wheel[..1000])),
			"/long" => Answer::All(unannounced(&[wheel, b"more"].concat())),
			"/breaks-off" => Answer::All(ok(wheel)[..1000].to_vec()),
			"/silent" => Answer::Hang(Vec::new()),
			"/stalls" => Answer::Hang(ok(wheel)[..1000].to_vec()),
			path => panic!("{path}"),
		}
	}
	let wheel = wheel();
	let server = Server::start({
		let wheel = wheel.clone();
		move |path| answer(path, &wheel)
	})
	.await;
	let home = tempfile::tempdir().unwrap();
	for (path, expected) in [
		("/good", None),
		("/unannounced", None),
		("/hop/3", None),
		("/hop/4", Some("redirected too often")),
		("/loop", Some("redirected too often")),
		("/plain", Some("without HTTPS")),
		("/nowhere", Some("no valid address")),
		("/gone", Some("answered 404")),
		("/other", Some("checksum is wrong")),
		("/short", Some("has 1000 bytes instead of")),
		("/announces-less", Some("has 1000 bytes instead of")),
		("/long", Some("bytes instead of")),
		("/breaks-off", Some("broke off")),
		("/silent", Some("sent nothing for 1 seconds")),
		("/stalls", Some("sent nothing for 1 seconds")),
	] {
		let runtime = Runtime::new(home.path().join("truehdr"), pin(&server.url(path), &wheel));
		let (attempt, file) = runtime.begin().unwrap();
		let result = download(&server.client(), &runtime.pin, file, Duration::from_secs(1), |_| ()).await;
		match (result, expected) {
			(Ok(_), None) => {},
			(Err(error), Some(expected)) => assert!(error.to_string().contains(expected), "{path}: {error}"),
			(result, _) => panic!("{path}: {result:?}"),
		}
		drop(attempt);
		assert_eq!(names(&runtime.root), [""; 0], "{path}");
	}
	// Another computer cannot pose as the server.
	let runtime = Runtime::new(home.path().join("truehdr"), pin(&server.url("/good"), &wheel));
	let (_attempt, file) = runtime.begin().unwrap();
	let stranger = Server::start(|_| Answer::Hang(Vec::new())).await;
	let error = download(&stranger.client(), &runtime.pin, file, Duration::from_secs(5), |_| ())
		.await
		.unwrap_err();
	assert!(error.to_string().contains("Secure connection"), "{error}");
}

#[test]
fn an_archive_with_anything_wrong_installs_nothing() {
	type Files = Vec<(&'static str, Vec<u8>)>;
	let with = |change: &dyn Fn(&mut Files)| {
		let mut files = contents();
		change(&mut files);
		archive(&files)
	};
	let good = wheel();
	// The archive says that the file is as small as it should be, but more comes out of it.
	let larger = {
		let mut larger = with(&|files| files[1].1 = b"the core and more".to_vec());
		let (wrong, right) = (17u32.to_le_bytes(), 8u32.to_le_bytes());
		let places: Vec<_> = (0..larger.len() - 4)
			.filter(|&at| larger[at..at + 4] == wrong)
			.collect();
		assert!(places.len() >= 2, "in the file's header and in the list of files");
		for at in places {
			larger[at..at + 4].copy_from_slice(&right);
		}
		larger
	};
	let home = tempfile::tempdir().unwrap();
	for (case, download) in [
		("a missing file", with(&|files| drop(files.remove(0)))),
		(
			"a name that only looks like it",
			with(&|files| files[0].0 = "./libs/first.so"),
		),
		(
			"a folder in its place",
			with(&|files| files[1].0 = "nvvfx/libs/libVideoFX.so/"),
		),
		("a shorter file", with(&|files| files[0].1.truncate(299_999))),
		("a longer file", with(&|files| files[0].1.push(0))),
		("other content", with(&|files| files[0].1[7] = 9)),
		("a file with a wrong size in the archive", larger),
		("the first half", good[..good.len() / 2].to_vec()),
		("no archive", b"<html>".to_vec()),
	] {
		let runtime = Runtime::new(home.path().join("truehdr"), pin("https://localhost/", &download));
		let error = install(&runtime, &download).expect_err(case);
		assert!(matches!(error, RuntimeError::Archive(_)), "{case}: {error}");
		assert_eq!(names(&runtime.root), [""; 0], "{case}");
		assert_eq!(runtime.state(), State::Missing, "{case}");
	}
	assert_eq!(names(home.path()), ["truehdr"], "nothing was written elsewhere");
}

#[test]
fn a_cancelled_installation_leaves_nothing() {
	let wheel = wheel();
	let home = tempfile::tempdir().unwrap();
	let runtime = Runtime::new(home.path().join("truehdr"), pin("https://localhost/", &wheel));
	// At each point where it asks.
	for polls in 0.. {
		let (attempt, mut file) = runtime.begin().unwrap();
		file.write_all(&wheel).unwrap();
		let asked = AtomicUsize::new(0);
		let result = runtime.install(attempt, file, &|| asked.fetch_add(1, Ordering::SeqCst) >= polls);
		if result.is_ok() {
			assert!(polls > 5);
			break;
		}
		assert!(matches!(result, Err(RuntimeError::Cancelled)));
		assert_eq!(names(&runtime.root), [""; 0]);
	}
}

#[test]
fn a_download_that_does_not_fit_is_not_begun() {
	let home = tempfile::tempdir().unwrap();
	let mut pin = pin("https://localhost/", b"");
	pin.size = 1 << 60;
	let runtime = Runtime::new(home.path().join("truehdr"), pin);
	assert!(matches!(runtime.begin(), Err(RuntimeError::NoSpace { .. })));
	assert_eq!(names(&runtime.root), [""; 0]);
}

#[test]
fn leftovers_go_and_what_is_not_ours_stays() {
	let home = tempfile::tempdir().unwrap();
	let runtime = installed(home.path());
	// The server stopped during a download, and while it unpacked the next release.
	std::fs::create_dir_all(runtime.root.join(".partial-a/unpacked/libs")).unwrap();
	std::fs::write(runtime.root.join(".partial-a/download"), "half").unwrap();
	// Another version of Pyroshine installed another release.
	std::fs::create_dir(runtime.root.join("1.0.0")).unwrap();
	std::fs::write(runtime.root.join("1.0.0").join(MANIFEST), "{}").unwrap();
	std::fs::create_dir(runtime.root.join("my-own-copy")).unwrap();
	runtime.clean();
	assert_eq!(names(&runtime.root), ["1.2.3", "my-own-copy"]);
	opens(&runtime).unwrap();
	// Without a folder there is nothing to do.
	Runtime::new(home.path().join("none"), pin("https://localhost/", b"")).clean();
	assert_eq!(names(home.path()), ["truehdr"]);
}

#[test]
fn files_that_changed_after_the_installation_are_not_loaded() {
	let home = tempfile::tempdir().unwrap();
	let runtime = installed(home.path());
	let library = runtime.folder().join("libs/first.so");
	let other = || vec![2; 300_000];

	// Written again with the same content, as from a backup.
	std::fs::write(&library, &contents()[0].1).unwrap();
	opens(&runtime).unwrap();

	// The same size and time, but other content: too expensive to see each time somebody looks.
	let times = library.metadata().unwrap().modified().unwrap();
	std::fs::write(&library, other()).unwrap();
	File::options()
		.write(true)
		.open(&library)
		.unwrap()
		.set_modified(times)
		.unwrap();
	assert_eq!(runtime.state(), State::Complete);
	assert!(opens(&runtime).unwrap_err().contains("libs/first.so changed"));

	let damaged = |what: &str| {
		assert!(
			matches!(runtime.state(), State::Damaged(reason) if reason.contains(what)),
			"{what}"
		);
		assert!(opens(&runtime).unwrap_err().contains(what));
		// Downloading it again repairs it.
		install(&runtime, &wheel()).unwrap();
		assert_eq!(names(&runtime.root), ["1.2.3"]);
		opens(&runtime).unwrap();
	};
	std::fs::write(&library, "short").unwrap();
	damaged("libs/first.so");
	std::fs::remove_file(&library).unwrap();
	damaged("libs/first.so");
	std::fs::write(home.path().join("other.so"), other()).unwrap();
	std::fs::remove_file(&library).unwrap();
	std::os::unix::fs::symlink(home.path().join("other.so"), &library).unwrap();
	damaged("libs/first.so");
	std::fs::remove_file(runtime.folder().join("terms/LICENSE")).unwrap();
	damaged("terms/LICENSE");

	// Files that the manifest was made to fit are still not those of the pin.
	let manifest = runtime.folder().join(MANIFEST);
	std::fs::write(&library, other()).unwrap();
	let text = std::fs::read_to_string(&manifest)
		.unwrap()
		.replace(&sha256(&contents()[0].1), &sha256(&other()));
	std::fs::write(&manifest, text).unwrap();
	damaged(MANIFEST);
	std::fs::write(&manifest, "").unwrap();
	damaged(MANIFEST);
	std::fs::remove_file(&manifest).unwrap();
	damaged(MANIFEST);
}

#[test]
fn a_loaded_runtime_stays_until_the_server_restarts() {
	let home = tempfile::tempdir().unwrap();
	let runtime = installed(home.path());
	assert!(runtime.load(|_| Err::<(), _>("no such symbol".into())).is_err());
	assert!(!runtime.is_loaded(), "it may be replaced");
	let folder = runtime
		.load(|folder| {
			assert!(runtime.is_loaded(), "from the first library on");
			Ok(folder.to_path_buf())
		})
		.unwrap();
	assert_eq!(folder, runtime.folder());
	assert!(matches!(runtime.remove(), Err(RuntimeError::InUse)));
	assert!(matches!(install(&runtime, &wheel()), Err(RuntimeError::InUse)));
	assert_eq!(runtime.state(), State::Complete);

	let restarted = Runtime::new(runtime.root.clone(), pin("https://localhost/", &wheel()));
	restarted.remove().unwrap();
	assert_eq!(restarted.state(), State::Missing);
	assert_eq!(names(&restarted.root), [""; 0]);
	restarted.remove().unwrap();
}

#[test]
fn the_administrators_library_comes_before_the_download() {
	let home = tempfile::tempdir().unwrap();
	let runtime = Arc::new(installed(home.path()));
	let library = std::env::current_exe().unwrap();
	let choose = |administrator: Option<&Path>, downloaded: &Arc<Runtime>, has_home| {
		choose(administrator.map(Path::to_path_buf), Some(downloaded.clone()), has_home)
	};
	assert!(matches!(
		choose(Some(&library), &runtime, true),
		Some(Ok(Library::Administrator(path))) if path == library
	));
	assert!(matches!(
		choose(None, &runtime, true),
		Some(Ok(Library::Downloaded(found))) if Arc::ptr_eq(&found, &runtime)
	));
	let error = |found: Option<Result<Library, String>>| found.unwrap().err().unwrap();
	// One that does not work is reported, not replaced by the download.
	assert!(error(choose(Some(Path::new("libVideoFX.so")), &runtime, true)).contains("absolute"));
	assert!(error(choose(Some(&library.join("libVideoFX.so")), &runtime, true)).contains("unreadable"));
	assert!(error(choose(Some(home.path()), &runtime, true)).contains("library file"));
	assert!(error(choose(Some(&library), &runtime, false)).contains("HOME"));
	assert!(error(choose(None, &runtime, false)).contains("HOME"));

	std::fs::write(runtime.folder().join(CORE_LIBRARY), "").unwrap();
	assert!(error(choose(None, &runtime, true)).contains("damaged"));
	runtime.remove().unwrap();
	assert!(choose(None, &runtime, true).is_none());
	assert!(super::choose(None, None, true).is_none());
}

/// Downloads 444 MB from NVIDIA and keeps the unpacked runtime in
/// `$MOONSHINE_TEST_TRUEHDR_DOWNLOAD/moonshine/truehdr`. With that folder as `XDG_DATA_HOME`,
/// the GPU tests, `moonshine-bench` and the server use it.
///
/// `MOONSHINE_TEST_TRUEHDR_DOWNLOAD=<folder> cargo test -p moonshine-core the_real_runtime -- --ignored --nocapture`
#[tokio::test]
#[ignore = "downloads NVIDIA's runtime: MOONSHINE_TEST_TRUEHDR_DOWNLOAD=<folder>"]
async fn the_real_runtime_is_downloaded_and_unpacked() {
	let folder = std::env::var_os("MOONSHINE_TEST_TRUEHDR_DOWNLOAD").expect("MOONSHINE_TEST_TRUEHDR_DOWNLOAD");
	let runtime = Runtime::new(Path::new(&folder).join("moonshine/truehdr"), pin::nvidia());
	let started = std::time::Instant::now();
	let (attempt, file) = runtime.begin().unwrap();
	let client = Client::system().unwrap();
	let file = download(&client, &runtime.pin, file, Duration::from_secs(30), |_| ())
		.await
		.unwrap();
	let downloaded = started.elapsed();
	runtime.install(attempt, file, &never).unwrap();
	let unpacked = started.elapsed() - downloaded;
	assert_eq!(runtime.state(), State::Complete);
	assert_eq!(names(&runtime.root), [runtime.pin.version.as_str()]);
	for file in runtime.pin.files() {
		let path = runtime.folder().join(&file.path);
		assert_eq!(hash(&path).unwrap(), file.sha256, "{}", file.path);
		eprintln!("{:>11}  {}", path.metadata().unwrap().len(), file.path);
	}
	let checked = std::time::Instant::now();
	opens(&runtime).unwrap();
	eprintln!(
		"{} bytes downloaded in {downloaded:.1?}, {} bytes unpacked and saved in {unpacked:.1?}, checked before loading in {:.1?}",
		runtime.pin.size,
		runtime.pin.installed_size(),
		checked.elapsed()
	);
}
