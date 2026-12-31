//! Release notifications.
//!
//! The server can look up the project's published releases and tell the web
//! interface when a newer one exists, with update steps for the way it was
//! installed. It never downloads or installs anything: packages are updated
//! by the operator with the system's package manager.
//!
//! Automatic checks are off until the operator turns them on (preferences in
//! `updates.json` beside `state.toml`; they take effect at once and are not
//! configuration). "Check now" works either way. A check is one HTTPS
//! request to the GitHub releases API, verified against the system's trust
//! store, bounded in time and size. A failed check (offline host, rate
//! limit) is reported on the page and retried at the next interval; it never
//! affects streaming.
//!
//! The release link is built from the validated version, never taken from
//! the response, so the page only ever links to the project's own releases.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use moonshine_management::ManagementError;
use moonshine_management::dto::{InstallGuidance, ReleaseInfo, UpdateStatus};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::telemetry::unix_millis;

const REPOSITORY: &str = "karsyboy/pyroshine";
const API_HOST: &str = "api.github.com";
const INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// After startup, wait before the first automatic check.
const FIRST_CHECK: Duration = Duration::from_secs(120);
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE: usize = 2 * 1024 * 1024;

pub(crate) fn updates_path(state_path: &Path) -> PathBuf {
	crate::durable::directory(state_path).join("updates.json")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct Preferences {
	automatic: bool,
	prerelease: bool,
	/// The release version whose notice was dismissed.
	dismissed: Option<String>,
}

/// A semantic version, compared by precedence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
	core: [u64; 3],
	pre: Vec<String>,
}

impl Version {
	/// `1.2.3` or `1.2.3-alpha.1`, with an optional leading `v`.
	pub(crate) fn parse(text: &str) -> Option<Self> {
		let text = text.strip_prefix('v').unwrap_or(text);
		let (core, pre) = match text.split_once('-') {
			Some((core, pre)) => (core, Some(pre)),
			None => (text, None),
		};
		let mut numbers = core.split('.').map(|part| {
			(!part.is_empty() && part.len() <= 9 && part.bytes().all(|b| b.is_ascii_digit()))
				.then(|| part.parse::<u64>().ok())
				.flatten()
		});
		let core = [numbers.next()??, numbers.next()??, numbers.next()??];
		if numbers.next().is_some() {
			return None;
		}
		let pre = match pre {
			None => Vec::new(),
			Some(pre) => {
				let parts: Vec<String> = pre.split('.').map(str::to_string).collect();
				if parts
					.iter()
					.any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric()))
				{
					return None;
				}
				parts
			},
		};
		Some(Self { core, pre })
	}

	pub(crate) fn is_prerelease(&self) -> bool {
		!self.pre.is_empty()
	}
}

impl std::fmt::Display for Version {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}.{}.{}", self.core[0], self.core[1], self.core[2])?;
		if !self.pre.is_empty() {
			write!(f, "-{}", self.pre.join("."))?;
		}
		Ok(())
	}
}

impl PartialOrd for Version {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for Version {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		use std::cmp::Ordering;
		self.core
			.cmp(&other.core)
			.then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
				(true, true) => Ordering::Equal,
				(true, false) => Ordering::Greater,
				(false, true) => Ordering::Less,
				(false, false) => {
					for (a, b) in self.pre.iter().zip(&other.pre) {
						let order = match (a.parse::<u64>(), b.parse::<u64>()) {
							(Ok(a), Ok(b)) => a.cmp(&b),
							(Ok(_), Err(_)) => Ordering::Less,
							(Err(_), Ok(_)) => Ordering::Greater,
							(Err(_), Err(_)) => a.cmp(b),
						};
						if order != Ordering::Equal {
							return order;
						}
					}
					self.pre.len().cmp(&other.pre.len())
				},
			})
	}
}

#[derive(Deserialize)]
struct GithubRelease {
	tag_name: String,
	#[serde(default)]
	draft: bool,
	#[serde(default)]
	prerelease: bool,
	#[serde(default)]
	published_at: Option<String>,
}

/// The newest release on the channel, from the releases API's response.
fn newest(releases: &[GithubRelease], prerelease: bool) -> Option<ReleaseInfo> {
	releases
		.iter()
		.filter(|release| !release.draft)
		.filter_map(|release| Some((Version::parse(&release.tag_name)?, release)))
		.filter(|(version, release)| prerelease || (!version.is_prerelease() && !release.prerelease))
		.max_by(|(a, _), (b, _)| a.cmp(b))
		.map(|(version, release)| ReleaseInfo {
			prerelease: version.is_prerelease() || release.prerelease,
			url: format!("https://github.com/{REPOSITORY}/releases/tag/v{version}"),
			version: version.to_string(),
			published_at: release
				.published_at
				.clone()
				.filter(|date| date.len() <= 40 && date.bytes().all(|b| b.is_ascii_graphic())),
		})
}

/// How Pyroshine was installed, as far as the files of the system tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Installation {
	Nix,
	/// `pyroshine-bin` from the `[pyrowave]` pacman repository.
	Pacman {
		/// `/etc/pacman.conf` names the repository.
		repository: bool,
	},
	/// `pyroshine-prerelease-bin` from the same repository.
	PacmanPrerelease {
		repository: bool,
	},
	/// The release's own Arch package, `pyroshine`, which no repository has.
	ArchFile,
	Debian,
	Rpm,
	/// The release's `.rpm`, layered on Fedora Atomic.
	Ostree,
	/// Under `/usr` in a way that the release has no package for, or that cannot be told.
	System,
	Portable,
}

impl Installation {
	/// From the location of the `executable` and the package databases under `root`.
	pub(crate) fn detect(executable: &Path, root: &Path) -> Self {
		let exists = |path: &str| root.join(path).exists();
		if executable.starts_with("/nix/store") {
			return Self::Nix;
		}
		if !executable.starts_with("/usr") {
			return Self::Portable;
		}
		let pacman = pacman_packages(root);
		let installed = |name: &str| pacman.iter().any(|package| package == name);
		if installed("pyroshine-bin") {
			Self::Pacman {
				repository: has_pyrowave_repository(root),
			}
		} else if installed("pyroshine-prerelease-bin") {
			Self::PacmanPrerelease {
				repository: has_pyrowave_repository(root),
			}
		} else if installed("pyroshine") {
			Self::ArchFile
		} else if exists("var/lib/dpkg/info/pyroshine.list") {
			Self::Debian
		} else if exists("run/ostree-booted") {
			// `dnf` changes nothing there. Without rpm-ostree it is another image-based system.
			if exists("usr/bin/rpm-ostree") {
				Self::Ostree
			} else {
				Self::System
			}
		} else if (exists("var/lib/rpm") || exists("usr/lib/sysimage/rpm")) && is_fedora_family(root) {
			Self::Rpm
		} else {
			Self::System
		}
	}

	/// The steps to the newest release. `prerelease`: that release is one.
	pub(crate) fn guidance(self, prerelease: bool) -> InstallGuidance {
		const ADD_REPOSITORY: &str = "Add the [pyrowave] repository, which /etc/pacman.conf does not name: follow https://github.com/karsyboy/pyrowave-packages#setup";
		let restart = "Restart the service to run the new version: sudo systemctl restart \"pyroshine@$USER\"";
		let (kind, label, steps): (_, _, Vec<&str>) = match self {
			Self::Nix => (
				"nix",
				"NixOS / Nix",
				vec![
					"Update the flake input that provides Pyroshine (nix flake update), then rebuild (sudo nixos-rebuild switch).",
				],
			),
			Self::Pacman { repository } | Self::PacmanPrerelease { repository } => {
				let mut steps = Vec::new();
				if !repository {
					steps.push(ADD_REPOSITORY);
				}
				// pyroshine-bin never gets a prerelease. pyroshine-prerelease-bin gets the stable releases too.
				steps.push(if prerelease && matches!(self, Self::Pacman { .. }) {
					"Prereleases are in a package of their own, which replaces pyroshine-bin: sudo pacman -Syu pyroshine-prerelease-bin"
				} else {
					"Update from the [pyrowave] repository: sudo pacman -Syu"
				});
				steps.push(restart);
				("arch", "Arch Linux / CachyOS package", steps)
			},
			Self::ArchFile => (
				"arch",
				"Arch Linux / CachyOS package, installed from a file",
				vec![
					"Download pyroshine-<version>-1-x86_64.pkg.tar.zst from the release page and verify it against SHA256SUMS.",
					"Install it: sudo pacman -U ./pyroshine-<version>-1-x86_64.pkg.tar.zst",
					restart,
				],
			),
			Self::Debian => (
				"debian",
				"Debian / Ubuntu package",
				vec![
					"Download pyroshine_<version>_amd64.deb from the release page and verify it against SHA256SUMS.",
					"Install it: sudo apt install ./pyroshine_<version>_amd64.deb",
					restart,
				],
			),
			Self::Rpm => (
				"rpm",
				"Fedora / RHEL package",
				vec![
					"Download pyroshine-<version>-1.x86_64.rpm from the release page and verify it against SHA256SUMS.",
					"Install it: sudo dnf install ./pyroshine-<version>-1.x86_64.rpm",
					restart,
				],
			),
			Self::Ostree => (
				"ostree",
				"Fedora Atomic package",
				vec![
					"Download pyroshine-<version>-1.x86_64.rpm from the release page and verify it against SHA256SUMS.",
					// As dist/pyroshine-install.sh: a layered package cannot be installed again.
					"Replace the layered package: sudo rpm-ostree uninstall pyroshine --install ./pyroshine-<version>-1.x86_64.rpm",
					"Restart the computer to run the new version: sudo systemctl reboot",
				],
			),
			Self::System => (
				"unknown",
				"System installation",
				vec![
					"Get the new release from the release page and install it the same way you installed this one.",
					restart,
				],
			),
			Self::Portable => (
				"portable",
				"Portable installation",
				vec![
					"Download pyroshine-install.sh from the release page and run it again; it replaces this installation.",
					restart,
				],
			),
		};
		InstallGuidance {
			kind: kind.into(),
			label: label.into(),
			steps: steps.into_iter().map(String::from).collect(),
		}
	}
}

/// The names of the installed pacman packages. An entry of the database is `<name>-<version>-<release>`.
fn pacman_packages(root: &Path) -> Vec<String> {
	std::fs::read_dir(root.join("var/lib/pacman/local"))
		.into_iter()
		.flatten()
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let entry = entry.file_name().into_string().ok()?;
			entry.rsplitn(3, '-').nth(2).map(str::to_string)
		})
		.collect()
}

fn has_pyrowave_repository(root: &Path) -> bool {
	std::fs::read_to_string(root.join("etc/pacman.conf"))
		.is_ok_and(|text| text.lines().any(|line| line.trim() == "[pyrowave]"))
}

/// Whether the release's `.rpm` is for this distribution. openSUSE has other names for its dependencies.
fn is_fedora_family(root: &Path) -> bool {
	let text = ["etc/os-release", "usr/lib/os-release"]
		.iter()
		.find_map(|path| std::fs::read_to_string(root.join(path)).ok())
		.unwrap_or_default();
	text.lines()
		.filter_map(|line| line.strip_prefix("ID=").or_else(|| line.strip_prefix("ID_LIKE=")))
		.flat_map(|value| value.trim().trim_matches(['"', '\'']).split_whitespace())
		.any(|id| matches!(id, "fedora" | "rhel" | "centos"))
}

struct State {
	preferences: Preferences,
	checking: bool,
	last_checked_ms: Option<u64>,
	last_error: Option<String>,
	latest: Option<ReleaseInfo>,
}

/// Fetches the release list. Replaced in tests.
pub(crate) type Fetch =
	Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>> + Send + Sync>;

pub(crate) struct Updates {
	path: PathBuf,
	current: Version,
	install: Installation,
	state: Mutex<State>,
	/// Wakes the automatic checker after a preference change.
	wake: Notify,
	fetch: Fetch,
}

impl Updates {
	pub(crate) fn open(path: PathBuf) -> Self {
		let executable = std::env::current_exe().unwrap_or_default();
		Self::with(
			path,
			env!("CARGO_PKG_VERSION"),
			Installation::detect(&executable, Path::new("/")),
			Arc::new(|| Box::pin(fetch_releases())),
		)
	}

	pub(crate) fn with(path: PathBuf, current: &str, install: Installation, fetch: Fetch) -> Self {
		let preferences = std::fs::read(&path)
			.ok()
			.and_then(|bytes| serde_json::from_slice(&bytes).ok())
			.unwrap_or_default();
		Self {
			path,
			current: Version::parse(current).unwrap_or(Version {
				core: [0, 0, 0],
				pre: Vec::new(),
			}),
			install,
			state: Mutex::new(State {
				preferences,
				checking: false,
				last_checked_ms: None,
				last_error: None,
				latest: None,
			}),
			wake: Notify::new(),
			fetch,
		}
	}

	pub(crate) fn status(&self) -> UpdateStatus {
		let state = self.state.lock().unwrap();
		let newer = state
			.latest
			.as_ref()
			.and_then(|latest| Version::parse(&latest.version))
			.is_some_and(|latest| latest > self.current);
		UpdateStatus {
			current_version: self.current.to_string(),
			automatic: state.preferences.automatic,
			channel: if state.preferences.prerelease {
				"prerelease"
			} else {
				"stable"
			}
			.into(),
			checking: state.checking,
			last_checked_ms: state.last_checked_ms,
			last_error: state.last_error.clone(),
			update_available: newer,
			dismissed: newer
				&& state.latest.as_ref().map(|latest| &latest.version) == state.preferences.dismissed.as_ref(),
			latest: state.latest.clone(),
			install: self
				.install
				.guidance(state.latest.as_ref().is_some_and(|latest| latest.prerelease)),
		}
	}

	fn save(&self, preferences: &Preferences) -> Result<(), ManagementError> {
		let bytes = serde_json::to_vec_pretty(preferences).expect("preferences serialize");
		crate::durable::replace(&self.path, &bytes)
			.map_err(|error| ManagementError::Failed(format!("Cannot save the update preferences: {error}")))
	}

	pub(crate) fn set(&self, automatic: bool, channel: &str) -> Result<UpdateStatus, ManagementError> {
		let prerelease = match channel {
			"stable" => false,
			"prerelease" => true,
			_ => return Err(ManagementError::Invalid("The channel is stable or prerelease.".into())),
		};
		let preferences = {
			let mut state = self.state.lock().unwrap();
			if state.preferences.prerelease != prerelease {
				// Another channel: the previous result no longer applies.
				state.latest = None;
			}
			state.preferences.automatic = automatic;
			state.preferences.prerelease = prerelease;
			state.preferences.clone()
		};
		self.save(&preferences)?;
		self.wake.notify_one();
		Ok(self.status())
	}

	pub(crate) fn dismiss(&self, version: &str) -> Result<UpdateStatus, ManagementError> {
		let version = Version::parse(version)
			.ok_or_else(|| ManagementError::Invalid("A release version is required.".into()))?
			.to_string();
		let preferences = {
			let mut state = self.state.lock().unwrap();
			state.preferences.dismissed = Some(version);
			state.preferences.clone()
		};
		self.save(&preferences)?;
		Ok(self.status())
	}

	/// Look up the releases now.
	pub(crate) async fn check(&self) -> UpdateStatus {
		{
			let mut state = self.state.lock().unwrap();
			if state.checking {
				drop(state);
				return self.status();
			}
			state.checking = true;
		}
		let result = tokio::time::timeout(TIMEOUT, (self.fetch)())
			.await
			.unwrap_or_else(|_| Err("The release server did not answer in time.".into()))
			.and_then(|body| {
				serde_json::from_slice::<Vec<GithubRelease>>(&body)
					.map_err(|error| format!("Unexpected answer from the release server: {error}"))
			});
		{
			let mut state = self.state.lock().unwrap();
			state.checking = false;
			state.last_checked_ms = Some(unix_millis(SystemTime::now()));
			match result {
				Ok(releases) => {
					// The answer has every channel; the choice may have changed while it was on its way.
					state.latest = newest(&releases, state.preferences.prerelease);
					state.last_error = None;
				},
				Err(error) => {
					tracing::info!("Update check failed: {error}");
					state.last_error = Some(error);
				},
			}
		}
		self.status()
	}

	/// Check once a day while automatic checks are on. `published` receives
	/// each result.
	pub(crate) async fn run(&self, published: impl Fn(&UpdateStatus)) {
		let mut delay = FIRST_CHECK;
		loop {
			tokio::select! {
				() = tokio::time::sleep(delay) => {},
				() = self.wake.notified() => {
					delay = FIRST_CHECK.min(delay);
					continue;
				},
			}
			if self.state.lock().unwrap().preferences.automatic {
				published(&self.check().await);
			}
			delay = INTERVAL;
		}
	}
}

/// One GET of the releases list over HTTPS, verified against the system's
/// trust store.
async fn fetch_releases() -> Result<Vec<u8>, String> {
	let mut roots = rustls::RootCertStore::empty();
	let native = rustls_native_certs::load_native_certs();
	for certificate in native.certs {
		let _ = roots.add(certificate);
	}
	if roots.is_empty() {
		return Err("No trusted certificates were found on this system (install ca-certificates).".into());
	}
	let config = rustls::ClientConfig::builder()
		.with_root_certificates(roots)
		.with_no_client_auth();
	let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
	let tcp = tokio::net::TcpStream::connect((API_HOST, 443))
		.await
		.map_err(|error| format!("Cannot reach {API_HOST}: {error}"))?;
	let name = rustls::pki_types::ServerName::try_from(API_HOST).expect("valid host name");
	let tls = connector
		.connect(name, tcp)
		.await
		.map_err(|error| format!("Secure connection to {API_HOST} failed: {error}"))?;
	let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
		.await
		.map_err(|error| error.to_string())?;
	tokio::spawn(async move {
		let _ = connection.await;
	});
	let request = hyper::Request::get(format!("/repos/{REPOSITORY}/releases?per_page=30"))
		.header(hyper::header::HOST, API_HOST)
		.header(
			hyper::header::USER_AGENT,
			concat!("Pyroshine/", env!("CARGO_PKG_VERSION")),
		)
		.header(hyper::header::ACCEPT, "application/vnd.github+json")
		.body(Empty::<Bytes>::new())
		.expect("valid request");
	let response = sender.send_request(request).await.map_err(|error| error.to_string())?;
	let status = response.status();
	if !status.is_success() {
		return Err(match status.as_u16() {
			403 | 429 => "The release server limited requests from this address; the next check will try again.".into(),
			code => format!("The release server answered {code}."),
		});
	}
	Limited::new(response.into_body(), MAX_RESPONSE)
		.collect()
		.await
		.map(|body| body.to_bytes().to_vec())
		.map_err(|error| format!("Cannot read the release list: {error}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn version(text: &str) -> Version {
		Version::parse(text).unwrap()
	}

	#[test]
	fn versions_follow_semver_precedence() {
		assert!(version("0.18.0") > version("0.18.0-alpha.0"));
		assert!(version("0.18.0-alpha.10") > version("0.18.0-alpha.2"));
		assert!(version("0.18.0-beta") > version("0.18.0-alpha.9"));
		assert!(version("0.18.0-alpha.1") > version("0.18.0-alpha"));
		assert!(version("1.0.0") > version("0.99.99"));
		assert_eq!(version("v0.17.6"), version("0.17.6"));
		assert_eq!(version("0.18.0-alpha.0").to_string(), "0.18.0-alpha.0");
		for invalid in [
			"",
			"1.2",
			"1.2.3.4",
			"1.2.x",
			"1.2.3-",
			"1.2.3-a..b",
			"1.2.3-<script>",
			"../1.2.3",
		] {
			assert!(Version::parse(invalid).is_none(), "{invalid}");
		}
	}

	fn releases() -> Vec<GithubRelease> {
		serde_json::from_str(
			r#"[
				{"tag_name": "v0.19.0-alpha.1", "prerelease": true, "html_url": "https://evil.example/"},
				{"tag_name": "v0.18.1", "published_at": "2026-10-20T10:00:00Z"},
				{"tag_name": "v0.20.0", "draft": true},
				{"tag_name": "not-a-version"},
				{"tag_name": "v0.17.6"}
			]"#,
		)
		.unwrap()
	}

	#[test]
	fn the_newest_release_follows_the_channel_and_links_to_the_project() {
		let stable = newest(&releases(), false).unwrap();
		assert_eq!(stable.version, "0.18.1");
		assert_eq!(stable.url, "https://github.com/karsyboy/pyroshine/releases/tag/v0.18.1");
		assert!(!stable.prerelease);
		let pre = newest(&releases(), true).unwrap();
		assert_eq!(pre.version, "0.19.0-alpha.1");
		assert!(pre.prerelease);
		assert!(!pre.url.contains("evil"));
	}

	fn fixed(body: &'static str) -> Fetch {
		Arc::new(move || Box::pin(async move { Ok(body.as_bytes().to_vec()) }))
	}

	#[tokio::test]
	async fn checks_report_updates_dismissal_and_failures() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("updates.json");
		let body = r#"[{"tag_name":"v0.18.1"},{"tag_name":"v0.19.0-rc.1","prerelease":true}]"#;
		let updates = Updates::with(path.clone(), "0.18.0", Installation::Portable, fixed(body));
		let status = updates.status();
		assert!(!status.automatic && status.latest.is_none() && !status.update_available);
		let status = updates.check().await;
		assert_eq!(status.latest.unwrap().version, "0.18.1");
		assert!(status.update_available && !status.dismissed);
		let status = updates.dismiss("0.18.1").unwrap();
		assert!(status.dismissed);
		let status = updates.set(true, "prerelease").unwrap();
		assert!(status.automatic && status.latest.is_none());
		assert_eq!(updates.check().await.latest.unwrap().version, "0.19.0-rc.1");
		assert!(updates.set(true, "nightly").is_err());
		// Preferences persist.
		let reopened = Updates::with(path, "0.18.0", Installation::Portable, fixed("[]"));
		assert!(reopened.status().automatic);
		assert_eq!(reopened.status().channel, "prerelease");

		let offline = Updates::with(
			directory.path().join("offline.json"),
			"0.18.0",
			Installation::Portable,
			Arc::new(|| Box::pin(async { Err("Cannot reach api.github.com: no route".to_string()) })),
		);
		let status = offline.check().await;
		assert!(status.last_error.unwrap().contains("Cannot reach"));
		assert!(status.last_checked_ms.is_some() && !status.update_available);
		let garbage = Updates::with(
			directory.path().join("g.json"),
			"0.18.0",
			Installation::Portable,
			fixed("<html>"),
		);
		assert!(garbage.check().await.last_error.unwrap().contains("Unexpected"));
		// The running version is never offered as an update.
		let current = Updates::with(
			directory.path().join("c.json"),
			"0.18.1",
			Installation::Portable,
			fixed(body),
		);
		assert!(!current.check().await.update_available);
	}

	#[tokio::test]
	async fn a_channel_chosen_during_a_check_decides_its_result() {
		for (before, after, expected) in [
			("prerelease", "stable", "0.18.1"),
			("stable", "prerelease", "0.19.0-rc.1"),
		] {
			let directory = tempfile::tempdir().unwrap();
			let (asked, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
			let fetch: Fetch = {
				let (asked, answer) = (asked.clone(), answer.clone());
				Arc::new(move || {
					let (asked, answer) = (asked.clone(), answer.clone());
					Box::pin(async move {
						asked.notify_one();
						answer.notified().await;
						Ok(br#"[{"tag_name":"v0.18.1"},{"tag_name":"v0.19.0-rc.1","prerelease":true}]"#.to_vec())
					})
				})
			};
			let updates = Updates::with(
				directory.path().join("updates.json"),
				"0.18.0",
				Installation::Portable,
				fetch,
			);
			updates.set(false, before).unwrap();
			let (status, ()) = tokio::join!(updates.check(), async {
				asked.notified().await;
				updates.set(false, after).unwrap();
				answer.notify_one();
			});
			assert_eq!(status.channel, after);
			assert_eq!(status.latest.unwrap().version, expected);
			assert_eq!(updates.status().latest.unwrap().version, expected);
		}
	}

	/// A system with these files, and what is detected on it for an executable in `/usr/bin`.
	fn detected(files: &[(&str, &str)]) -> Installation {
		let root = tempfile::tempdir().unwrap();
		for (path, text) in files {
			let path = root.path().join(path);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, text).unwrap();
		}
		Installation::detect(Path::new("/usr/bin/pyroshine"), root.path())
	}

	const REPOSITORY_CONF: (&str, &str) = (
		"etc/pacman.conf",
		"[options]\n[core]\nInclude = x\n\n[pyrowave]\nServer = https://repository.example\n",
	);
	const OTHER_CONF: (&str, &str) = ("etc/pacman.conf", "[options]\n#[pyrowave]\n[core]\nInclude = x\n");
	const FEDORA: (&str, &str) = ("etc/os-release", "NAME=\"Fedora Linux\"\nID=fedora\n");
	const RPM_DATABASE: (&str, &str) = ("usr/lib/sysimage/rpm/rpmdb.sqlite", "");

	#[test]
	fn the_installation_is_detected() {
		let empty = tempfile::tempdir().unwrap();
		for (executable, expected) in [
			("/opt/pyroshine/bin/pyroshine", Installation::Portable),
			("/nix/store/abc-moonshine/bin/moonshine", Installation::Nix),
			("/usr/bin/pyroshine", Installation::System),
		] {
			assert_eq!(Installation::detect(Path::new(executable), empty.path()), expected);
		}

		let stable = ("var/lib/pacman/local/pyroshine-bin-0.18.0-1/desc", "");
		let prerelease = (
			"var/lib/pacman/local/pyroshine-prerelease-bin-0.18.0prerelease.1-1/desc",
			"",
		);
		let by_hand = ("var/lib/pacman/local/pyroshine-0.18.0-1/desc", "");
		let own_build = ("var/lib/pacman/local/pyroshine-git-0.18.0-1/desc", "");
		let debian = ("var/lib/dpkg/info/pyroshine.list", "");
		let atomic = ("run/ostree-booted", "");
		let rpm_ostree = ("usr/bin/rpm-ostree", "");
		let rocky = ("etc/os-release", "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n");
		let suse = (
			"etc/os-release",
			"ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n",
		);
		for (files, expected) in [
			(vec![stable, REPOSITORY_CONF], Installation::Pacman { repository: true }),
			(vec![stable, OTHER_CONF], Installation::Pacman { repository: false }),
			(
				vec![prerelease, REPOSITORY_CONF],
				Installation::PacmanPrerelease { repository: true },
			),
			(vec![by_hand, REPOSITORY_CONF], Installation::ArchFile),
			(vec![own_build, REPOSITORY_CONF], Installation::System),
			(vec![debian], Installation::Debian),
			(vec![RPM_DATABASE, FEDORA], Installation::Rpm),
			(vec![RPM_DATABASE, rocky], Installation::Rpm),
			(vec![RPM_DATABASE, FEDORA, atomic, rpm_ostree], Installation::Ostree),
			(vec![RPM_DATABASE, FEDORA, atomic], Installation::System),
			(vec![RPM_DATABASE, suse], Installation::System),
			(vec![RPM_DATABASE], Installation::System),
		] {
			assert_eq!(detected(&files), expected, "{files:?}");
		}
	}

	#[test]
	fn guidance_follows_the_installation() {
		let steps = |installation: Installation, prerelease| installation.guidance(prerelease).steps.join("\n");
		for prerelease in [false, true] {
			let atomic = steps(Installation::Ostree, prerelease);
			assert!(atomic.contains("sudo rpm-ostree uninstall pyroshine --install ./pyroshine-"));
			assert!(atomic.contains("reboot") && !atomic.contains("dnf") && !atomic.contains("systemctl restart"));

			let by_hand = steps(Installation::ArchFile, prerelease);
			assert!(by_hand.contains("sudo pacman -U ./pyroshine-") && !by_hand.contains("-Syu"));

			// The same commands for every system without a package, and none of a package manager.
			let system = steps(Installation::System, prerelease);
			assert!(system.contains("release page"));
			for manager in ["dnf", "zypper", "pacman", "apt"] {
				assert!(!system.contains(manager), "{system}");
			}
			assert!(!Installation::Rpm.guidance(prerelease).label.contains("openSUSE"));

			let channel = steps(Installation::PacmanPrerelease { repository: true }, prerelease);
			assert!(channel.contains("sudo pacman -Syu\n"), "{channel}");
		}

		let stable = Installation::Pacman { repository: true };
		assert!(steps(stable, false).contains("sudo pacman -Syu\n"));
		assert!(steps(stable, true).contains("sudo pacman -Syu pyroshine-prerelease-bin\n"));
		assert!(!steps(stable, true).contains("pyrowave-packages#setup"));
		let without = Installation::Pacman { repository: false };
		assert!(without.guidance(false).steps[0].contains("pyrowave-packages#setup"));
	}

	#[tokio::test]
	async fn the_steps_are_for_the_release_that_was_found() {
		let directory = tempfile::tempdir().unwrap();
		let body = r#"[{"tag_name":"v0.18.1"},{"tag_name":"v0.19.0-rc.1","prerelease":true}]"#;
		let installation = Installation::Pacman { repository: true };
		let updates = Updates::with(
			directory.path().join("updates.json"),
			"0.18.0",
			installation,
			fixed(body),
		);
		let asks_for_the_other_package = |status: UpdateStatus| {
			let steps = status.install.steps.join("\n");
			steps.contains("pyroshine-prerelease-bin")
		};
		assert!(!asks_for_the_other_package(updates.check().await));
		updates.set(false, "prerelease").unwrap();
		assert!(asks_for_the_other_package(updates.check().await));
	}
}
