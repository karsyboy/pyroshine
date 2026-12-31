//! End-to-end tests of the management interface over a private D-Bus
//! daemon, through the same client proxy the tray and the commands use.

use crate::management::HostCapabilities;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use moonshine_management::dto::{
	ClientFrameLimit, ClientPermissions, ClientSettings, ClientsSnapshot, ConfigDocument, ConfigSaved, PairingOutcome,
	PairingResolution, PairingSnapshot, PendingPairing, Profile, ProfilesSnapshot, SaveOutcome, ServerInfo,
	SessionPhase, SessionSnapshot,
};
use moonshine_management::{ManagementError, ManagementProxy, UI_BUS_NAME};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::observers::follow;
use super::{Management, ServerFacts};
use crate::clients::{ClientManager, PendingClient, new_approval_token};
use crate::config::Config;
use crate::session::manager::SessionManager;

/// A `dbus-daemon` with a session-bus policy on a private socket.
pub(crate) struct PrivateBus {
	child: Child,
	address: String,
	_directory: tempfile::TempDir,
}

/// Absolute locations first: another test temporarily replaces `PATH`.
fn dbus_daemon() -> std::path::PathBuf {
	[
		"/usr/bin/dbus-daemon",
		"/bin/dbus-daemon",
		"/usr/local/bin/dbus-daemon",
		"/run/current-system/sw/bin/dbus-daemon",
	]
	.iter()
	.map(std::path::PathBuf::from)
	.find(|path| path.exists())
	.unwrap_or_else(|| "dbus-daemon".into())
}

impl PrivateBus {
	pub(crate) fn start() -> Self {
		let directory = tempfile::tempdir().unwrap();
		let config = directory.path().join("bus.conf");
		std::fs::write(
			&config,
			format!(
				r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
				directory.path().display()
			),
		)
		.unwrap();
		let mut child = Command::new(dbus_daemon())
			.arg(format!("--config-file={}", config.display()))
			.args(["--nofork", "--print-address=1"])
			.stdout(Stdio::piped())
			.spawn()
			.expect("dbus-daemon is required for the management interface tests");
		let mut address = String::new();
		BufReader::new(child.stdout.take().unwrap())
			.read_line(&mut address)
			.unwrap();
		Self {
			child,
			address: address.trim().to_string(),
			_directory: directory,
		}
	}

	pub(crate) fn address(&self) -> &str {
		&self.address
	}

	pub(crate) async fn connect(&self) -> zbus::Connection {
		zbus::connection::Builder::address(self.address.as_str())
			.unwrap()
			.build()
			.await
			.unwrap()
	}
}

impl Drop for PrivateBus {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

const CONFIG: &str = "# Comment kept by saves.\nname = \"Test host\"\n";

struct Harness {
	bus: PrivateBus,
	sessions: SessionManager,
	clients: ClientManager,
	proxy: ManagementProxy<'static>,
	config_path: std::path::PathBuf,
	tray_requests: Arc<Notify>,
	_directory: tempfile::TempDir,
	_server: tokio::task::JoinHandle<()>,
}

impl Harness {
	async fn start() -> Self {
		Self::start_after_bus_failures(0).await
	}

	/// The service sees no bus for its first `failures` connection attempts, as when the
	/// user's bus starts after the server.
	async fn start_after_bus_failures(failures: u32) -> Self {
		let bus = PrivateBus::start();
		let directory = tempfile::tempdir().unwrap();
		let config_path = directory.path().join("config.toml");
		std::fs::write(&config_path, CONFIG).unwrap();
		let shutdown = async_shutdown::ShutdownManager::new();
		let sessions = SessionManager::for_test(shutdown.clone());
		let clients = ClientManager::isolated(directory.path().join("state.toml"));
		clients.ensure_cleanup(shutdown.clone());
		let mut config = Config::default();
		config.profiles.shared_libraries = crate::profiles::SharedLibraries::Folders(Vec::new());
		config.webserver.enable_pairing = true;
		config.stream.timeout = 60;
		let facts = ServerFacts {
			version: "test".into(),
			config_path: config_path.clone(),
			host: HostCapabilities {
				supported_codecs: crate::healthcheck::CODEC_H264 | crate::healthcheck::CODEC_PYROWAVE,
				dma_buf: true,
				gpu_name: "Test GPU".into(),
				..Default::default()
			},
			hdr_advertised: false,
			health: None,
		};
		let management = Arc::new(Management::new(
			facts,
			&config,
			super::Services {
				library: crate::app_scanner::Library::fixed(&config.applications),
				sessions: sessions.clone(),
				clients: clients.clone(),
				auth: Arc::new(super::auth::Auth::open(directory.path().join("management.json"))),
			},
			None,
			shutdown,
		));
		let tray_requests = management.tray_requests.clone();
		let address = bus.address.clone();
		let attempts = std::sync::atomic::AtomicU32::new(0);
		let builder = move || {
			if attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < failures {
				return Err(zbus::Error::Address("no session bus yet".into()));
			}
			zbus::connection::Builder::address(address.as_str())
		};
		let server = tokio::spawn(async move {
			tokio::join!(follow(&management), super::dbus::serve(management.clone(), builder));
		});
		let connection = bus.connect().await;
		let proxy = ManagementProxy::new(&connection).await.unwrap();
		// The service owns its name once it answers.
		let deadline = Instant::now() + Duration::from_secs(5);
		while proxy.get_server().await.is_err() {
			assert!(Instant::now() < deadline, "management service did not start");
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		Self {
			bus,
			sessions,
			clients,
			proxy,
			config_path,
			tray_requests,
			_directory: directory,
			_server: server,
		}
	}

	/// What `/pair?phrase=getservercert` registers for a Moonlight client.
	fn request_pairing(&self, client_id: &str) -> String {
		let approval = new_approval_token().unwrap();
		let certificate = rcgen::generate_simple_self_signed(vec!["client".into()])
			.unwrap()
			.cert
			.pem();
		self.clients
			.start_pairing(PendingClient {
				deadline: Instant::now() + Duration::from_secs(360),
				id: client_id.into(),
				pem: certificate,
				salt: [3; 16],
				pin_notify: Arc::new(Notify::new()),
				approval: approval.clone(),
				requester: "192.0.2.7".parse().unwrap(),
				received_at: SystemTime::now(),
				approval_deadline: Instant::now() + Duration::from_secs(300),
				name: Some("Test TV".into()),
				label: None,
				approver: None,
				key: None,
				server_secret: None,
				server_challenge: None,
				client_hash: None,
				pake: None,
			})
			.unwrap();
		approval
	}
}

fn error_kind(error: zbus::Error) -> &'static str {
	ManagementError::from(error).kind()
}

async fn next<T: serde::de::DeserializeOwned>(stream: &mut (impl futures_util::Stream<Item = String> + Unpin)) -> T {
	let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
		.await
		.expect("signal arrives")
		.expect("signal stream open");
	serde_json::from_str(&message).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_interface_comes_up_when_the_session_bus_appears_after_the_server() {
	// `start` waits until the service answers, after one failed attempt and its retry delay.
	let harness = Harness::start_after_bus_failures(1).await;
	assert_eq!(harness.proxy.get_server().await.map(|_| ()).ok(), Some(()));
}

#[tokio::test]
async fn server_session_and_capabilities_are_reported() {
	let harness = Harness::start().await;
	let server: ServerInfo = serde_json::from_str(&harness.proxy.get_server().await.unwrap()).unwrap();
	assert_eq!(server.api_version, moonshine_management::API_VERSION);
	assert_eq!(server.capabilities.gpu, "Test GPU");
	let codecs: Vec<_> = server
		.capabilities
		.codecs
		.iter()
		.map(|codec| codec.id.as_str())
		.collect();
	assert_eq!(codecs, ["h264", "pyrowave"]);

	let session: SessionSnapshot = serde_json::from_str(&harness.proxy.get_session().await.unwrap()).unwrap();
	assert_eq!(session.phase, SessionPhase::Idle);
	assert!(session.session.is_none());
	// Ending a session that does not exist is a no-op, not an error.
	harness.proxy.end_session().await.unwrap();
	assert_eq!(harness.proxy.get_stats().await.unwrap(), "null");
}

#[tokio::test]
async fn show_tray_wakes_the_tray_launcher() {
	let harness = Harness::start().await;
	harness.proxy.show_tray().await.unwrap();
	tokio::time::timeout(Duration::from_secs(5), harness.tray_requests.notified())
		.await
		.expect("the launcher is woken");
}

#[tokio::test]
async fn foreground_only_changes_emit_session_snapshots_without_lifecycle_changes() {
	use crate::session::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
	use crate::session::status::ForegroundApplication;
	use crate::session::stream::audio::AudioChannels;
	use crate::session::{SessionContext, SessionKeys};

	let harness = Harness::start().await;
	let mut signals = harness
		.proxy
		.receive_session_changed()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().snapshot().clone());
	let sender = harness
		.sessions
		.reporting_session_for_test(SessionContext {
			application: crate::session::application::ApplicationConfig {
				title: "Steam".into(),
				..Default::default()
			},
			application_id: 42,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: "127.0.0.1".parse().unwrap(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				RemoteInputKey::from_bytes([7; 16]),
				RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let mut epoch = None;
	for title in [
		Some("Steam"),
		Some("Grim Dawn"),
		Some("Grim Dawn - Running"),
		None,
		Some("Steam"),
	] {
		sender.send_replace(title.map(|title| ForegroundApplication {
			title: title.into(),
			steam: false,
			app_id: 0,
		}));
		let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				let snapshot: SessionSnapshot = next(&mut signals).await;
				if snapshot.session.as_ref().is_some_and(|session| {
					session.foreground_application.as_ref().map(|app| app.title.as_str()) == title
				}) {
					break snapshot;
				}
			}
		})
		.await
		.expect("focus-only change emits SessionChanged");
		let session = snapshot.session.as_ref().unwrap();
		assert_eq!(snapshot.phase, SessionPhase::Starting);
		assert_eq!(*epoch.get_or_insert(session.epoch), session.epoch);
		assert_eq!(session.application.title, "Steam");
		assert_eq!(session.application.id, 42);
		let fetched: SessionSnapshot = serde_json::from_str(&harness.proxy.get_session().await.unwrap()).unwrap();
		assert_eq!(fetched, snapshot);
	}
	harness.sessions.stop_session().await.unwrap();
}

/// The generation watch wakes the existing signal path even when the public
/// phase and retained session metadata do not change.
#[tokio::test]
async fn authorization_changes_emit_current_client_address() {
	use crate::session::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
	use crate::session::stream::audio::AudioChannels;
	use crate::session::{SessionContext, SessionKeys};

	let harness = Harness::start().await;
	let mut signals = harness
		.proxy
		.receive_session_changed()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().snapshot().clone());
	let _foreground = harness
		.sessions
		.reporting_session_for_test(SessionContext {
			application: Default::default(),
			application_id: 42,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: "127.0.0.1".parse().unwrap(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				RemoteInputKey::from_bytes([7; 16]),
				RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let initializing: SessionSnapshot = next(&mut signals).await;
	assert_eq!(initializing.session.as_ref().unwrap().client_address, "127.0.0.1");
	harness
		.sessions
		.authorize_client_for_test("127.0.0.1".parse().unwrap())
		.await;
	let initial: SessionSnapshot = next(&mut signals).await;
	assert_eq!(initial.session.as_ref().unwrap().client_address, "127.0.0.1");
	for address in ["127.0.0.2", "127.0.0.3", "127.0.0.1"] {
		// Same authorization rotation as launch/resume; lifecycle transitions
		// and application retention are exercised by the manager's fake backend.
		harness
			.sessions
			.authorize_client_for_test(address.parse().unwrap())
			.await;
		let snapshot: SessionSnapshot = next(&mut signals).await;
		let mut expected = initial.clone();
		expected.session.as_mut().unwrap().client_address = address.into();
		assert_eq!(snapshot, expected);
		let fetched: SessionSnapshot = serde_json::from_str(&harness.proxy.get_session().await.unwrap()).unwrap();
		assert_eq!(fetched, snapshot);
	}
	harness.sessions.stop_session().await.unwrap();
}

#[tokio::test]
async fn pairing_approval_is_bound_to_the_displayed_request() {
	let harness = Harness::start().await;
	let proxy = &harness.proxy;
	let mut requested = proxy
		.receive_pairing_requested()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().request().clone());
	let mut resolved = proxy
		.receive_pairing_resolved()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().resolution().clone());

	let shown = harness.request_pairing("moonlight");
	let request: PendingPairing = next(&mut requested).await;
	assert_eq!(request.request, shown);
	assert_eq!(request.requester, "192.0.2.7");
	assert_eq!(request.fingerprint.as_ref().map(String::len), Some(64));
	assert!(!request.approved);

	// The client replaces its request (same client ID) before the operator
	// submits: the PIN typed for the shown request must not approve it.
	let replacement = harness.request_pairing("moonlight");
	let replaced: PairingResolution = next(&mut resolved).await;
	assert_eq!(
		(replaced.request.as_str(), replaced.outcome),
		(shown.as_str(), PairingOutcome::Replaced)
	);
	let _: PendingPairing = next(&mut requested).await;
	let stale = proxy
		.approve_pairing("moonlight", &shown, "1234", "")
		.await
		.unwrap_err();
	assert_eq!(error_kind(stale), "conflict");
	let pending: PairingSnapshot = serde_json::from_str(&proxy.get_pairing().await.unwrap()).unwrap();
	assert!(!pending.requests[0].approved, "stale input approved nothing");

	let invalid = proxy
		.approve_pairing("moonlight", &replacement, "12a4", "")
		.await
		.unwrap_err();
	assert_eq!(error_kind(invalid), "invalid");
	proxy
		.approve_pairing("moonlight", &replacement, "4321", "Living room")
		.await
		.unwrap();
	let pending: PairingSnapshot = serde_json::from_str(&proxy.get_pairing().await.unwrap()).unwrap();
	assert!(pending.requests[0].approved);
	let again = proxy
		.approve_pairing("moonlight", &replacement, "4321", "")
		.await
		.unwrap_err();
	assert_eq!(error_kind(again), "conflict");

	// Rejection resolves exactly the named request.
	let other = harness.request_pairing("other-client");
	let _: PendingPairing = next(&mut requested).await;
	proxy.reject_pairing("other-client", &other).await.unwrap();
	let rejected: PairingResolution = next(&mut resolved).await;
	assert_eq!(
		(rejected.request.as_str(), rejected.outcome),
		(other.as_str(), PairingOutcome::Rejected)
	);
	let missing = proxy.reject_pairing("other-client", &other).await.unwrap_err();
	assert_eq!(error_kind(missing), "not_found");
}

#[tokio::test]
async fn paired_clients_are_listed_renamed_and_revoked_through_trust_state() {
	let harness = Harness::start().await;
	let proxy = &harness.proxy;
	let fingerprint = "ab".repeat(32);
	let state = harness.clients.persistent_state();
	state.pair("moonlight".into(), fingerprint.clone()).unwrap();
	state.pair("moonlight".into(), "cd".repeat(32)).unwrap();
	harness
		.clients
		.record_seen(&fingerprint, "::ffff:192.0.2.9".parse().unwrap());

	let clients: ClientsSnapshot = serde_json::from_str(&proxy.get_clients().await.unwrap()).unwrap();
	assert_eq!(clients.clients.len(), 2);
	let client = clients
		.clients
		.iter()
		.find(|client| client.fingerprint == fingerprint)
		.unwrap();
	assert_eq!(client.client_ids, ["moonlight"]);
	assert_eq!(client.last_address.as_deref(), Some("192.0.2.9"));
	assert!(client.paired_at_ms.is_some());

	let mut changed = proxy
		.receive_clients_changed()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().snapshot().clone());
	proxy.rename_client(&fingerprint, "  Steam Deck ").await.unwrap();
	let renamed: ClientsSnapshot = next(&mut changed).await;
	let client = renamed
		.clients
		.iter()
		.find(|client| client.fingerprint == fingerprint)
		.unwrap();
	assert_eq!(client.label.as_deref(), Some("Steam Deck"));
	assert_eq!(
		error_kind(proxy.rename_client(&fingerprint, &"x".repeat(65)).await.unwrap_err()),
		"invalid"
	);

	// Permissions reach the listing; a document that omits one is refused.
	assert_eq!(client.permissions, ClientPermissions::default());
	let restricted = ClientPermissions {
		launch: false,
		..ClientPermissions::ALL
	};
	proxy
		.set_client_permissions(&fingerprint, &serde_json::to_string(&restricted).unwrap())
		.await
		.unwrap();
	let changed_permissions: ClientsSnapshot = next(&mut changed).await;
	let client = changed_permissions
		.clients
		.iter()
		.find(|client| client.fingerprint == fingerprint)
		.unwrap();
	assert_eq!(client.permissions, restricted);
	assert_eq!(
		error_kind(
			proxy
				.set_client_permissions(&fingerprint, "{\"launch\":true}")
				.await
				.unwrap_err()
		),
		"invalid"
	);

	// So do its stream settings, which only name what differs.
	assert_eq!(client.settings, ClientSettings::default());
	let limited = ClientSettings {
		max_bitrate_kbps: Some(20_000),
		frame_limit: Some(ClientFrameLimit::Fps(60)),
		..Default::default()
	};
	proxy
		.set_client_settings(
			&fingerprint,
			"{\"max_bitrate_kbps\":20000,\"frame_limit\":{\"fps\":60}}",
		)
		.await
		.unwrap();
	let changed_settings: ClientsSnapshot = next(&mut changed).await;
	assert!(
		changed_settings
			.clients
			.iter()
			.any(|client| client.fingerprint == fingerprint && client.settings == limited)
	);
	for refused in [
		"{\"max_bitrate_kbps\":1}",
		"{\"frame_limit\":\"sometimes\"}",
		"{\"steam_profile\":\"\"}",
		"{\"steam_profile\":\"a\\u0000\"}",
		"{\"steam_profile\":\"../../etc\"}",
		"{\"profile\":\"nobody\"}",
		"{\"profile_choices\":[\"nobody\"]}",
	] {
		assert_eq!(
			error_kind(proxy.set_client_settings(&fingerprint, refused).await.unwrap_err()),
			"invalid"
		);
	}

	// Revocation by fingerprint keeps the other certificate that shares the
	// (common) Moonlight client ID.
	proxy.revoke_client(&fingerprint.to_uppercase()).await.unwrap();
	let revoked: ClientsSnapshot = next(&mut changed).await;
	assert_eq!(revoked.clients.len(), 1);
	assert!(!harness.clients.is_cert_paired(&fingerprint).unwrap());
	assert!(harness.clients.is_cert_paired(&"cd".repeat(32)).unwrap());
	assert_eq!(
		error_kind(proxy.revoke_client(&fingerprint).await.unwrap_err()),
		"not_found"
	);
	assert_eq!(
		error_kind(proxy.revoke_client("not-a-fingerprint").await.unwrap_err()),
		"invalid"
	);
}

/// The operator's revocation ends the session of the client it removes, and
/// nobody else's.
#[tokio::test]
async fn revocation_ends_the_revoked_clients_session() {
	use crate::session::keys::{RemoteInputKey, RemoteInputKeyId, SessionKeyData};
	use crate::session::stream::audio::AudioChannels;
	use crate::session::{SessionContext, SessionKeys};

	let harness = Harness::start().await;
	let (owner, other) = ("ab".repeat(32), "cd".repeat(32));
	for fingerprint in [&owner, &other] {
		harness
			.clients
			.persistent_state()
			.pair("0123456789ABCDEF".into(), fingerprint.clone())
			.unwrap();
	}
	let _foreground = harness
		.sessions
		.reporting_session_for_test(SessionContext {
			application: Default::default(),
			application_id: 42,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: "127.0.0.1".parse().unwrap(),
			client_identity: Some(owner.clone()),
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				RemoteInputKey::from_bytes([7; 16]),
				RemoteInputKeyId::new(1),
			)),
		})
		.await;

	harness.proxy.revoke_client(&other).await.unwrap();
	assert!(!harness.clients.is_cert_paired(&other).unwrap());
	assert!(harness.clients.is_cert_paired(&owner).unwrap());
	assert!(harness.sessions.session_view().await.is_some());

	harness.proxy.revoke_client(&owner).await.unwrap();
	assert!(!harness.clients.is_cert_paired(&owner).unwrap());
	assert!(harness.sessions.session_view().await.is_none());
}

#[tokio::test]
async fn profiles_are_managed_and_announced() {
	let harness = Harness::start().await;
	let proxy = &harness.proxy;
	let mut changed = proxy
		.receive_profiles_changed()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().snapshot().clone());
	let list = async || serde_json::from_str::<ProfilesSnapshot>(&proxy.get_profiles().await.unwrap()).unwrap();
	assert_eq!(list().await, ProfilesSnapshot::default());

	let alex: Profile = serde_json::from_str(&proxy.create_profile("{\"name\":\"Alex\"}").await.unwrap()).unwrap();
	assert_eq!(alex.id, "alex");
	assert_eq!(
		next::<ProfilesSnapshot>(&mut changed).await.profiles,
		vec![alex.clone()]
	);
	// Asking for the profiles measures them.
	assert_eq!(list().await.profiles, [alex]);
	let measured: ProfilesSnapshot = next(&mut changed).await;
	assert_eq!(measured.profiles[0].sizes.unwrap().home_bytes, 0);

	let settings = "{\"name\":\"Sam\",\"view\":\"whole\",\"shared_games\":\"none\"}";
	let sam: Profile = serde_json::from_str(&proxy.change_profile("alex", settings).await.unwrap()).unwrap();
	assert_eq!((sam.id.as_str(), sam.settings.name.as_str()), ("alex", "Sam"));
	assert_eq!(next::<ProfilesSnapshot>(&mut changed).await.profiles, [sam]);
	assert_eq!(
		error_kind(proxy.change_profile("alex", "{\"name\":\"Sam\"}").await.unwrap_err()),
		"invalid"
	);
	assert_eq!(
		error_kind(proxy.create_profile("{\"name\":\"sam\"}").await.unwrap_err()),
		"conflict"
	);
	assert_eq!(
		error_kind(proxy.reset_profile("nobody", false).await.unwrap_err()),
		"not_found"
	);
	assert_eq!(proxy.get_shared_games().await.unwrap(), "{\"games\":[]}");

	assert_eq!(
		error_kind(proxy.copy_profile("nobody", "{\"name\":\"Alex\"}").await.unwrap_err()),
		"not_found"
	);
	proxy
		.copy_profile("alex", "{\"name\":\"Alex\",\"reset\":true}")
		.await
		.unwrap();
	// Until the copy is a profile. A copy ends with a sync of the whole file system, which takes as
	// long as everything else that is being written to the disk, so this waits longer than for a
	// signal. When no word of it comes, say where the copy stands instead of only that.
	let started = std::time::Instant::now();
	loop {
		let word = tokio::time::timeout(Duration::from_secs(60), changed.next()).await;
		let Ok(Some(word)) = word else {
			panic!("no word of the copy after {:?}: {:?}", started.elapsed(), list().await);
		};
		let now: ProfilesSnapshot = serde_json::from_str(&word).unwrap();
		if now.profiles.len() >= 2 {
			break;
		}
		assert_eq!(now.copy.and_then(|copy| copy.error), None, "the copy failed");
	}
	assert_eq!(
		list().await.copy.unwrap().id.as_deref(),
		Some("alex-2"),
		"the first name of the other one is its id"
	);
	proxy.cancel_profile_copy().await.unwrap();
	assert_eq!(list().await.copy, None);
	proxy.delete_profile("alex-2", false).await.unwrap();

	let tv = "ab".repeat(32);
	let state = harness.clients.persistent_state();
	state.pair("0123456789ABCDEF".into(), tv.clone()).unwrap();
	let clients = [tv.clone()];
	proxy.set_profile_clients("alex", &clients).await.unwrap();
	assert_eq!(list().await.profiles[0].clients[0].fingerprint, tv);
	assert_eq!(
		error_kind(proxy.set_profile_clients("nobody", &clients).await.unwrap_err()),
		"not_found"
	);
	proxy.allow_desktop_mode(&tv, false).await.unwrap();
	let settings = state.client_settings(&tv).unwrap();
	assert_eq!(
		(&settings.profile_choices[..], settings.desktop_mode),
		(&["alex".to_string()][..], false)
	);
	proxy.set_profile_clients("alex", &[]).await.unwrap();

	proxy.reset_profile("alex", true).await.unwrap();
	proxy.delete_profile("alex", false).await.unwrap();
	let gone = async { while !next::<ProfilesSnapshot>(&mut changed).await.profiles.is_empty() {} };
	tokio::time::timeout(Duration::from_secs(5), gone).await.unwrap();
	assert_eq!(
		error_kind(proxy.delete_profile("alex", false).await.unwrap_err()),
		"not_found"
	);
}

#[tokio::test]
async fn configuration_saves_are_validated_conflict_checked_and_announced() {
	let harness = Harness::start().await;
	let proxy = &harness.proxy;
	let document: ConfigDocument = serde_json::from_str(&proxy.get_config().await.unwrap()).unwrap();
	assert!(document.writable && !document.restart_required);
	assert_eq!(document.values["name"], "Test host");
	let schema: moonshine_management::dto::ConfigSchema =
		serde_json::from_str(&proxy.get_config_schema().await.unwrap()).unwrap();
	assert!(schema.fields.iter().any(|field| field.path == "stream.video.fec_mode"));

	let mut values = document.values.clone();
	values["stream"]["video"]["fec_mode"] = "auto".into();
	let report: moonshine_management::dto::ValidationReport =
		serde_json::from_str(&proxy.validate_config(&values.to_string()).await.unwrap()).unwrap();
	assert!(report.valid && report.restart_required);
	assert_eq!(report.changed_paths, ["stream.video.fec_mode"]);
	assert_eq!(
		std::fs::read_to_string(&harness.config_path).unwrap(),
		CONFIG,
		"validation writes nothing"
	);

	let mut invalid = values.clone();
	invalid["stream"]["video"]["port"] = invalid["stream"]["audio"]["port"].clone();
	let error = proxy
		.save_config(&invalid.to_string(), &document.revision)
		.await
		.unwrap_err();
	assert_eq!(error_kind(error), "invalid");

	let mut saved_signal = proxy
		.receive_config_saved()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().saved().clone());
	let outcome: SaveOutcome = serde_json::from_str(
		&proxy
			.save_config(&values.to_string(), &document.revision)
			.await
			.unwrap(),
	)
	.unwrap();
	assert!(outcome.restart_required);
	let saved: ConfigSaved = next(&mut saved_signal).await;
	assert_eq!(saved.revision, outcome.revision);
	let text = std::fs::read_to_string(&harness.config_path).unwrap();
	assert!(
		text.starts_with("# Comment kept by saves.\nname = \"Test host\"\n"),
		"{text}"
	);
	assert!(text.contains("fec_mode = \"auto\""));

	// The first revision is stale now.
	let conflict = proxy
		.save_config(&values.to_string(), &document.revision)
		.await
		.unwrap_err();
	assert_eq!(error_kind(conflict), "conflict");
}

#[tokio::test]
async fn the_desktop_ui_name_suppresses_fallback_notifications() {
	let harness = Harness::start().await;
	assert!(!harness.clients.operator_ui_present());
	let ui = zbus::connection::Builder::address(harness.bus.address.as_str())
		.unwrap()
		.name(UI_BUS_NAME)
		.unwrap()
		.build()
		.await
		.unwrap();
	let deadline = Instant::now() + Duration::from_secs(5);
	while !harness.clients.operator_ui_present() {
		assert!(Instant::now() < deadline, "UI presence was not observed");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	// A crashed or closed UI releases its name.
	drop(ui);
	let deadline = Instant::now() + Duration::from_secs(5);
	while harness.clients.operator_ui_present() {
		assert!(Instant::now() < deadline, "UI departure was not observed");
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

/// Rejected launches and negotiations reach the management clients as events with
/// their cause and hint, are kept for `GetEvents`, and appear in the
/// diagnostic report.
#[tokio::test]
async fn reported_problems_are_signalled_kept_and_included_in_the_report() {
	use crate::session::failure::Problem;
	use moonshine_management::dto::{DiagnosticReport, ServerEvent};

	let harness = Harness::start().await;
	let mut events = harness
		.proxy
		.receive_server_event()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().event().clone());
	let events_before: Vec<ServerEvent> = serde_json::from_str(&harness.proxy.get_events().await.unwrap()).unwrap();
	assert!(events_before.is_empty());

	harness.sessions.report_problem(Problem::new(
		"codec_unsupported",
		"The client requested AV1 4:2:0 8-bit, which this GPU did not pass at startup.",
		Some("Choose a verified profile in the client: H.264, PyroWave.".into()),
	));
	let event: ServerEvent = next(&mut events).await;
	assert_eq!(event.level, "error");
	assert_eq!(event.code, "codec_unsupported");
	assert_eq!(
		event.hint.as_deref(),
		Some("Choose a verified profile in the client: H.264, PyroWave.")
	);

	let kept: Vec<ServerEvent> = serde_json::from_str(&harness.proxy.get_events().await.unwrap()).unwrap();
	assert_eq!(kept, std::slice::from_ref(&event));
	let report: DiagnosticReport = serde_json::from_str(&harness.proxy.get_diagnostic_report().await.unwrap()).unwrap();
	assert_eq!(report.events, [event]);
	assert_eq!(report.server.capabilities.gpu, "Test GPU");
	assert_eq!(report.session.phase, SessionPhase::Idle);
	assert!(report.stats.is_none());
}

/// The support bundle is a redacted archive built from the daemon's own
/// report, and "Copy diagnostics" is redacted the same way.
#[tokio::test]
async fn support_bundles_and_diagnostic_reports_are_redacted() {
	use moonshine_management::dto::DiagnosticReport;

	let harness = Harness::start().await;
	let bundle = harness.proxy.get_support_bundle().await.unwrap();
	let entries = crate::support::archive_entries(&bundle);
	let file = |name: &str| {
		entries
			.iter()
			.find(|(path, ..)| path.ends_with(&format!("/{name}")))
			.map(|(.., data)| String::from_utf8(data.clone()).unwrap())
			.unwrap_or_else(|| panic!("{name} is in the bundle"))
	};
	let report: DiagnosticReport = serde_json::from_str(&file("report.json")).unwrap();
	assert_eq!(report.server.capabilities.gpu, "Test GPU");
	assert!(report.host.is_some());
	assert!(
		report.server.config_path.ends_with("config.toml") && !report.server.config_path.contains(&whoami()),
		"{}",
		report.server.config_path
	);
	let config = file("config.toml");
	assert!(config.contains("name = \"<server-name>\""), "{config}");
	assert!(!config.contains("Test host"));
	assert!(file("README.txt").contains("report.json"));
	assert!(file("host.json").contains("\"kernel\""));

	let report: DiagnosticReport = serde_json::from_str(&harness.proxy.get_diagnostic_report().await.unwrap()).unwrap();
	assert!(report.host.is_some_and(|host| !host.kernel.is_empty()));
}

fn whoami() -> String {
	// Short or generic account names are not redacted; nothing to check then.
	std::env::var("USER")
		.ok()
		.filter(|user| user.len() >= 3)
		.unwrap_or_else(|| "\0".into())
}

/// The event log keeps the most recent events only.
#[tokio::test]
async fn the_event_log_is_bounded() {
	use crate::session::failure::Problem;
	use moonshine_management::dto::ServerEvent;

	let harness = Harness::start().await;
	let mut events = harness
		.proxy
		.receive_server_event()
		.await
		.unwrap()
		.map(|signal| signal.args().unwrap().event().clone());
	for index in 0..super::EVENT_LOG + 5 {
		harness
			.sessions
			.report_problem(Problem::new("test", format!("problem {index}"), None));
		// Paced by the signal so the bounded problem channel never lags.
		let _: ServerEvent = next(&mut events).await;
	}
	let kept: Vec<ServerEvent> = serde_json::from_str(&harness.proxy.get_events().await.unwrap()).unwrap();
	assert_eq!(kept.len(), super::EVENT_LOG);
	assert_eq!(kept[0].message, "problem 5");
	assert_eq!(
		kept.last().unwrap().message,
		format!("problem {}", super::EVENT_LOG + 4)
	);
}
