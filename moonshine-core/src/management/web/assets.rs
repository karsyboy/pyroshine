//! The browser UI's files.
//!
//! The frontend (`web/`) is built at release time into static
//! files; Node.js is never needed at runtime. Packages install them under
//! `share/pyroshine/web`; the server reads that directory once at startup
//! into memory. A request path is only ever a key into that map, never a
//! file system path, so no request can reach another file.
//!
//! Text files are held and sent as gzip. The build already stores them that
//! way (`app.js.gz` is served as `app.js`), so they also take less room on
//! disk; a plain file, as in a directory of your own, is compressed when it
//! is read. A browser that does not accept gzip gets the file unpacked.
//!
//! The build writes `pyroshine-web.json` with the version it was built for.
//! A mismatch with the server is logged and reported to the page, which
//! warns that it may not match the API.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hyper::body::Bytes;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde::Deserialize;

use super::http::{Body, body, error};

/// Bounds on what is read into memory.
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_TOTAL: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 512;
/// A smaller file is not worth compressing when it is read.
const MIN_COMPRESS: usize = 1024;

struct Asset {
	/// The file, as gzip data when `gzip` is set.
	bytes: Bytes,
	gzip: bool,
	content_type: &'static str,
	etag: String,
	/// Content-hashed build output (`assets/…`), cacheable forever.
	immutable: bool,
}

pub(crate) struct Assets {
	files: HashMap<String, Asset>,
	version: Option<String>,
	root: Option<PathBuf>,
}

#[derive(Deserialize)]
struct BuildInfo {
	version: String,
}

fn content_type(path: &str) -> Option<&'static str> {
	Some(match path.rsplit_once('.')?.1 {
		"html" => "text/html; charset=utf-8",
		"js" | "mjs" => "text/javascript; charset=utf-8",
		"css" => "text/css; charset=utf-8",
		"json" => "application/json",
		"webmanifest" => "application/manifest+json",
		"png" => "image/png",
		"svg" => "image/svg+xml",
		"ico" => "image/x-icon",
		"woff" => "font/woff",
		"woff2" => "font/woff2",
		"txt" => "text/plain; charset=utf-8",
		_ => return None,
	})
}

/// Whether a file of this type is text, which gzip makes much smaller. Pictures and fonts are
/// compressed already.
fn compressible(content_type: &str) -> bool {
	content_type.starts_with("text/") || content_type.contains("json") || content_type.contains("xml")
}

fn compress(bytes: &[u8]) -> Option<Vec<u8>> {
	let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 3), Compression::default());
	encoder.write_all(bytes).ok()?;
	encoder.finish().ok().filter(|packed| packed.len() < bytes.len())
}

/// Unpack gzip data, or `None` when it is damaged or larger than a file may be.
fn unpack(bytes: &[u8]) -> Option<Vec<u8>> {
	let mut plain = Vec::new();
	GzDecoder::new(bytes)
		.take(MAX_FILE + 1)
		.read_to_end(&mut plain)
		.ok()
		.filter(|size| *size as u64 <= MAX_FILE)?;
	Some(plain)
}

/// Whether the request's `Accept-Encoding` allows gzip.
fn accepts_gzip(headers: &HeaderMap) -> bool {
	headers
		.get_all(header::ACCEPT_ENCODING)
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(','))
		.any(|coding| {
			let mut parts = coding.split(';').map(str::trim);
			let name = parts.next().unwrap_or_default();
			let refused = parts.any(|parameter| {
				parameter
					.strip_prefix("q=")
					.and_then(|weight| weight.parse::<f32>().ok())
					.is_some_and(|weight| weight <= 0.0)
			});
			(name.eq_ignore_ascii_case("gzip") || name == "*") && !refused
		})
}

/// Whether the browser's copy (`If-None-Match`) is this file. The comparison is the weak one, as
/// the HTTP standard asks for here.
fn has_copy(headers: &HeaderMap, etag: &str) -> bool {
	headers
		.get_all(header::IF_NONE_MATCH)
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(','))
		.map(str::trim)
		.any(|candidate| candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag)
}

/// Where packages install the files, relative to the executable first so a
/// portable installation finds its own copy.
fn candidates(configured: Option<&Path>) -> Vec<PathBuf> {
	let mut candidates = Vec::new();
	if let Some(path) = configured {
		candidates.push(path.to_path_buf());
		return candidates;
	}
	if let Some(path) = std::env::var_os("MOONSHINE_WEB_ROOT") {
		candidates.push(PathBuf::from(path));
		return candidates;
	}
	if let Ok(executable) = std::env::current_exe()
		&& let Some(prefix) = executable.parent().and_then(Path::parent)
	{
		candidates.push(prefix.join("share/pyroshine/web"));
	}
	candidates.push("/usr/share/pyroshine/web".into());
	candidates.push("/usr/local/share/pyroshine/web".into());
	candidates
}

impl Assets {
	pub(crate) fn load(configured: Option<&Path>) -> Self {
		let root = candidates(configured)
			.into_iter()
			.find(|candidate| candidate.join("index.html").is_file());
		let Some(root) = root else {
			tracing::warn!(
				"The web management UI's files were not found (install them to share/pyroshine/web, or set \
				 [management] web_root); the API is available but the page only explains this"
			);
			return Self {
				files: HashMap::new(),
				version: None,
				root: None,
			};
		};
		let mut files = HashMap::new();
		let mut total = 0u64;
		for entry in walkdir::WalkDir::new(&root)
			.follow_links(false)
			.max_depth(4)
			.into_iter()
			.filter_map(Result::ok)
			.filter(|entry| entry.file_type().is_file())
		{
			let Ok(relative) = entry.path().strip_prefix(&root) else {
				continue;
			};
			let Some(key) = relative.to_str().map(|key| key.replace('\\', "/")) else {
				continue;
			};
			// `name.gz` is `name`, stored compressed. A plain file of the same name wins.
			let (key, stored_gzip) = match key.strip_suffix(".gz") {
				Some(name) => (name.to_string(), true),
				None => (key, false),
			};
			let Some(content_type) = content_type(&key) else {
				continue;
			};
			if stored_gzip && files.contains_key(&key) {
				continue;
			}
			let size = entry.metadata().map_or(u64::MAX, |metadata| metadata.len());
			if size > MAX_FILE || total + size > MAX_TOTAL || files.len() >= MAX_FILES {
				tracing::warn!(file = %entry.path().display(), "Web UI file skipped: the UI exceeds its size bounds");
				continue;
			}
			let Ok(bytes) = std::fs::read(entry.path()) else {
				continue;
			};
			let (bytes, gzip) = if stored_gzip {
				if unpack(&bytes).is_none() {
					tracing::warn!(file = %entry.path().display(), "Web UI file skipped: it is not valid gzip data");
					continue;
				}
				(bytes, true)
			} else if compressible(content_type) && bytes.len() >= MIN_COMPRESS {
				match compress(&bytes) {
					Some(packed) => (packed, true),
					None => (bytes, false),
				}
			} else {
				(bytes, false)
			};
			total += bytes.len() as u64;
			let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
			files.insert(
				key.clone(),
				Asset {
					etag: format!("\"{}\"", hex::encode(&digest.as_ref()[..12])),
					immutable: key.starts_with("assets/"),
					bytes: Bytes::from(bytes),
					gzip,
					content_type,
				},
			);
		}
		let version = files
			.get("pyroshine-web.json")
			.and_then(|asset| serde_json::from_slice::<BuildInfo>(&asset.plain()).ok())
			.map(|info| info.version);
		let server = env!("CARGO_PKG_VERSION");
		match &version {
			Some(version) if version == server => {},
			Some(version) => tracing::warn!(
				ui = version,
				server,
				root = %root.display(),
				"The web management UI was built for another Pyroshine version; install matching packages"
			),
			None => tracing::warn!(root = %root.display(), "The web management UI does not state its version"),
		}
		tracing::debug!(root = %root.display(), files = files.len(), bytes = total, "Web management UI loaded");
		Self {
			files,
			version,
			root: Some(root),
		}
	}

	#[cfg(test)]
	pub(crate) fn from_files(files: &[(&str, &str)], version: Option<&str>) -> Self {
		Self {
			files: files
				.iter()
				.map(|(path, text)| {
					(
						path.to_string(),
						Asset {
							bytes: Bytes::from(text.to_string()),
							gzip: false,
							content_type: content_type(path).unwrap_or("application/octet-stream"),
							etag: format!("\"{path}\""),
							immutable: path.starts_with("assets/"),
						},
					)
				})
				.collect(),
			version: version.map(str::to_string),
			root: None,
		}
	}

	pub(crate) fn version(&self) -> Option<&str> {
		self.version.as_deref()
	}

	pub(crate) fn respond(&self, method: &Method, path: &str, request: &HeaderMap) -> Response<Body> {
		if !matches!(*method, Method::GET | Method::HEAD) {
			return error(StatusCode::METHOD_NOT_ALLOWED, "invalid", "Only GET is supported here.");
		}
		let key = match path.trim_start_matches('/') {
			"" => "index.html",
			key => key,
		};
		if self.files.is_empty() && key == "index.html" {
			return missing_page(self.root.as_deref());
		}
		let Some(asset) = self.files.get(key) else {
			return error(StatusCode::NOT_FOUND, "not_found", "Not found.");
		};
		let unchanged = has_copy(request, &asset.etag);
		let packed = asset.gzip && accepts_gzip(request);
		let mut response = Response::new(if unchanged || *method == Method::HEAD {
			body(Bytes::new())
		} else if packed {
			body(asset.bytes.clone())
		} else {
			body(asset.plain())
		});
		if unchanged {
			*response.status_mut() = StatusCode::NOT_MODIFIED;
		}
		let headers = response.headers_mut();
		headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
		// The unpacked form is the same file in other bytes, which is what a weak tag says.
		let etag = if asset.gzip && !packed {
			format!("W/{}", asset.etag)
		} else {
			asset.etag.clone()
		};
		headers.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex etag"));
		if asset.gzip {
			headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
			if packed && !unchanged {
				headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
			}
		}
		headers.insert(
			header::CACHE_CONTROL,
			HeaderValue::from_static(if asset.immutable {
				"public, max-age=31536000, immutable"
			} else {
				// The page and its manifest name the current build's files.
				"no-cache"
			}),
		);
		response
	}
}

impl Asset {
	/// The file's own bytes.
	fn plain(&self) -> Bytes {
		if self.gzip {
			// Checked when the file was read.
			Bytes::from(unpack(&self.bytes).unwrap_or_default())
		} else {
			self.bytes.clone()
		}
	}
}

fn missing_page(root: Option<&Path>) -> Response<Body> {
	let _ = root;
	let html = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Pyroshine</title>\
		<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"></head>\
		<body style=\"font-family:sans-serif;max-width:40em;margin:3em auto;padding:0 1em\">\
		<h1>Pyroshine is running</h1><p>The web management interface's files are not installed, so this \
		page cannot show it. Install the <code>pyroshine</code> package (it includes them), or set \
		<code>web_root</code> in the <code>[management]</code> section of the configuration to the \
		directory that contains <code>index.html</code>, then restart Pyroshine.</p>\
		<p>Pairing remains available with <code>pyroshine pair</code> in a terminal.</p></body></html>";
	let mut response = Response::new(body(html));
	*response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
	response.headers_mut().insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static("text/html; charset=utf-8"),
	);
	response
}

#[cfg(test)]
mod tests {
	use http_body_util::BodyExt;

	use super::*;

	fn get(assets: &Assets, path: &str, headers: &[(header::HeaderName, &str)]) -> Response<Body> {
		let mut request = HeaderMap::new();
		for (name, value) in headers {
			request.insert(name, HeaderValue::from_str(value).unwrap());
		}
		assets.respond(&Method::GET, path, &request)
	}

	fn bytes(response: Response<Body>) -> Vec<u8> {
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(response.into_body().collect())
			.unwrap()
			.to_bytes()
			.to_vec()
	}

	const GZIP: &[(header::HeaderName, &str)] = &[(header::ACCEPT_ENCODING, "gzip, deflate, br")];

	#[test]
	fn only_indexed_files_are_served() {
		let directory = tempfile::tempdir().unwrap();
		let root = directory.path().join("web");
		std::fs::create_dir_all(root.join("assets")).unwrap();
		std::fs::write(root.join("index.html"), "<html></html>").unwrap();
		std::fs::write(root.join("assets/app-1234.js"), "console.log(1)").unwrap();
		std::fs::write(root.join("pyroshine-web.json"), r#"{"version":"0.0.0-test"}"#).unwrap();
		std::fs::write(root.join("notes.md"), "not served").unwrap();
		std::fs::write(directory.path().join("secret.txt"), "outside").unwrap();
		std::os::unix::fs::symlink(directory.path().join("secret.txt"), root.join("link.txt")).unwrap();
		let assets = Assets::load(Some(&root));
		assert_eq!(assets.version(), Some("0.0.0-test"));

		let index = get(&assets, "/", &[]);
		assert_eq!(index.status(), StatusCode::OK);
		assert_eq!(index.headers()[header::CACHE_CONTROL], "no-cache");
		let script = get(&assets, "/assets/app-1234.js", &[]);
		assert!(
			script.headers()[header::CACHE_CONTROL]
				.to_str()
				.unwrap()
				.contains("immutable")
		);
		assert!(
			script.headers()[header::CONTENT_TYPE]
				.to_str()
				.unwrap()
				.starts_with("text/javascript")
		);
		for path in [
			"/../secret.txt",
			"/assets/../../secret.txt",
			"/link.txt",
			"/notes.md",
			"/%2e%2e/secret.txt",
			"//etc/passwd",
		] {
			assert_eq!(get(&assets, path, &[]).status(), StatusCode::NOT_FOUND, "{path}");
		}
		assert_eq!(
			assets.respond(&Method::POST, "/", &HeaderMap::new()).status(),
			StatusCode::METHOD_NOT_ALLOWED
		);
	}

	#[test]
	fn a_missing_build_explains_itself() {
		let directory = tempfile::tempdir().unwrap();
		let assets = Assets::load(Some(directory.path()));
		let response = get(&assets, "/", &[]);
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
	}

	fn web_root(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Assets) {
		let directory = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(directory.path().join("assets")).unwrap();
		std::fs::write(directory.path().join("index.html"), "<html></html>").unwrap();
		for (name, content) in files {
			std::fs::write(directory.path().join(name), content).unwrap();
		}
		let assets = Assets::load(Some(directory.path()));
		(directory, assets)
	}

	#[test]
	fn a_stored_gzip_file_is_served_under_its_own_name() {
		let script = "console.log('made-up script');".repeat(100);
		let packed = compress(script.as_bytes()).unwrap();
		let (_directory, assets) = web_root(&[
			("assets/app-1234.js.gz", &packed),
			("pyroshine-web.json", br#"{"version":"0.0.0-test"}"#),
		]);
		assert_eq!(assets.version(), Some("0.0.0-test"));

		let response = get(&assets, "/assets/app-1234.js", GZIP);
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
		assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
		assert!(
			response.headers()[header::CONTENT_TYPE]
				.to_str()
				.unwrap()
				.starts_with("text/javascript")
		);
		let strong = response.headers()[header::ETAG].to_str().unwrap().to_string();
		assert!(strong.starts_with('"'));
		assert_eq!(bytes(response), packed);

		// A client that does not accept gzip gets the file itself.
		let refusals: [&[(header::HeaderName, &str)]; 3] = [
			&[],
			&[(header::ACCEPT_ENCODING, "identity")],
			&[(header::ACCEPT_ENCODING, "gzip;q=0, br")],
		];
		for refusing in refusals {
			let response = get(&assets, "/assets/app-1234.js", refusing);
			assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
			assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
			assert_eq!(
				response.headers()[header::ETAG].to_str().unwrap(),
				format!("W/{strong}")
			);
			assert_eq!(bytes(response), script.as_bytes());
		}

		// The stored name is not an address.
		assert_eq!(
			get(&assets, "/assets/app-1234.js.gz", GZIP).status(),
			StatusCode::NOT_FOUND
		);
	}

	#[test]
	fn the_version_is_read_from_a_stored_gzip_file() {
		let info = format!(r#"{{"version":"0.0.0-test","padding":"{}"}}"#, "x".repeat(200));
		let (_directory, assets) = web_root(&[("pyroshine-web.json.gz", &compress(info.as_bytes()).unwrap())]);
		assert_eq!(assets.version(), Some("0.0.0-test"));
	}

	#[test]
	fn plain_text_is_compressed_when_it_is_read_and_pictures_are_not() {
		let style = "body { color: red; }\n".repeat(200);
		let picture = [0x89u8; 4096];
		let (_directory, assets) = web_root(&[
			("assets/style.css", style.as_bytes()),
			("small.txt", b"short"),
			("icon.png", &picture),
		]);

		let response = get(&assets, "/assets/style.css", GZIP);
		assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
		let packed = bytes(response);
		assert!(packed.len() < style.len() / 4);
		assert_eq!(unpack(&packed).unwrap(), style.as_bytes());
		assert_eq!(bytes(get(&assets, "/assets/style.css", &[])), style.as_bytes());

		for (path, content) in [("/small.txt", &b"short"[..]), ("/icon.png", &picture[..])] {
			let response = get(&assets, path, GZIP);
			assert!(!response.headers().contains_key(header::CONTENT_ENCODING), "{path}");
			assert!(!response.headers().contains_key(header::VARY), "{path}");
			assert_eq!(bytes(response), content, "{path}");
		}
	}

	#[test]
	fn a_plain_file_wins_over_a_stored_gzip_file_and_damaged_gzip_is_skipped() {
		let (_directory, assets) = web_root(&[
			("both.txt", b"plain"),
			("both.txt.gz", &compress("packed ".repeat(50).as_bytes()).unwrap()),
			("damaged.js.gz", b"not gzip data"),
		]);
		assert_eq!(bytes(get(&assets, "/both.txt", GZIP)), b"plain");
		assert_eq!(get(&assets, "/damaged.js", GZIP).status(), StatusCode::NOT_FOUND);
	}

	#[test]
	fn a_browser_that_has_the_file_is_told_so() {
		let style = "body { color: red; }\n".repeat(200);
		let (_directory, assets) = web_root(&[("assets/style.css", style.as_bytes()), ("small.txt", b"short")]);
		for path in ["/assets/style.css", "/small.txt", "/"] {
			let first = get(&assets, path, GZIP);
			let etag = first.headers()[header::ETAG].to_str().unwrap().to_string();
			let cache = first.headers()[header::CACHE_CONTROL].clone();
			for sent in [
				etag.clone(),
				format!("W/{etag}"),
				format!("\"other\", {etag}"),
				"*".to_string(),
			] {
				let again = get(
					&assets,
					path,
					&[(header::ACCEPT_ENCODING, "gzip"), (header::IF_NONE_MATCH, &sent)],
				);
				assert_eq!(again.status(), StatusCode::NOT_MODIFIED, "{path} {sent}");
				assert_eq!(again.headers()[header::ETAG].to_str().unwrap(), etag, "{path}");
				assert_eq!(again.headers()[header::CACHE_CONTROL], cache, "{path}");
				assert!(!again.headers().contains_key(header::CONTENT_ENCODING), "{path}");
				assert!(bytes(again).is_empty(), "{path}");
			}
			let other = get(
				&assets,
				path,
				&[(header::IF_NONE_MATCH, "\"0123456789abcdef01234567\"")],
			);
			assert_eq!(other.status(), StatusCode::OK, "{path}");
		}
	}
}
