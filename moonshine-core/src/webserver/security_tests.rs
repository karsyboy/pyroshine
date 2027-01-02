//! Pairing approval authority and network ingress regressions (SEC-001,
//! STAB-005), driven through the normal HTTP handlers.
use super::config::WebserverConfig;
use super::parameters::launch_client_metadata;
use super::replacement::REPLACEMENT_CONFIRMATION;
use super::replacement::REPLACEMENT_CONFIRMATION_WINDOW;
use super::replacement::ReplacementConfirmations;
use super::server::MAX_HTTP_CONNECTIONS;
use super::server::WebLimits;
use super::*;
use crate::ShutdownReason;
use crate::clients::ClientManager;
use crate::clients::{aes_decrypt_ecb, aes_encrypt_ecb, create_key, extract_certificate_signature, sign};
use crate::ingress::Ingress;
use crate::rtsp::{RtspLimits, RtspServer};
use crate::session::LaunchMetadata;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionKeys;
use crate::session::ids::SessionEpoch;
use crate::session::manager::SessionManager;
use crate::session::stream::audio::AudioChannels;
use crate::tls::TlsAcceptor;
use async_shutdown::ShutdownManager;
use http_body_util::Full;
use hyper::Response;
use hyper::body::Bytes;
use hyper::header;
use hyper_util::rt::tokio::TokioIo;
use rustls::pki_types::ServerName;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const HTTP_PORT: u16 = 47989;
const REMOTE: &str = "192.168.1.50:50000";
const LOCAL: &str = "127.0.0.1:40000";
/// The attributes of the `/resume` answer when no session runs.
const NOTHING_TO_RESUME: &str = "status_code=\"503\" status_message=\"No running app to resume\"";

pub(super) struct Fixture {
	pub(super) server: Webserver,
	pub(super) client_manager: ClientManager,
	_directory: tempfile::TempDir,
}

pub(super) fn fixture(enable_pairing: bool, limits: WebLimits) -> Fixture {
	let directory = tempfile::tempdir().unwrap();
	let (server_cert, server_key) = crate::tls::create_certificate().unwrap();
	let certificate = directory.path().join("host.pem");
	let private_key = directory.path().join("host.key");
	std::fs::write(&certificate, &server_cert).unwrap();
	std::fs::write(&private_key, &server_key).unwrap();
	let client_manager =
		ClientManager::isolated_with_identity(directory.path().join("state.toml"), server_cert.clone(), server_key);
	let shutdown = ShutdownManager::new();
	let server = Webserver {
		probe_slots: Arc::new(tokio::sync::Semaphore::new(1)),
		foundation_probe_last: Default::default(),
		video: Default::default(),
		listening_choices: Default::default(),
		name: "SecurityTest".into(),
		rtsp_port: 48010,
		encryption_policy: Default::default(),
		webserver_config: WebserverConfig {
			port: HTTP_PORT,
			enable_pairing,
			certificate,
			private_key,
			..Default::default()
		},
		library: crate::app_scanner::Library::fixed(&[]),
		profiles: super::client_list::ClientProfiles::new(client_manager.persistent_state(), &Default::default()),
		unique_id: "test".into(),
		client_manager: client_manager.clone(),
		session_manager: SessionManager::for_test(shutdown.clone()),
		server_certs: server_cert,
		supported_codecs: 0,
		packed_chroma_modes: 0,
		hardware_metrics: crate::hardware_metrics::HardwareMetrics::new("Test GPU"),
		network_paths: Default::default(),
		hdr_supported: false,
		frame_limit: Default::default(),
		offers: Default::default(),
		pc_commands: Default::default(),
		power: Default::default(),
		replacements: Default::default(),
		shutdown,
		limits,
	};
	Fixture {
		server,
		client_manager,
		_directory: directory,
	}
}

/// One HTTP/1.1 exchange over an in-memory connection from `peer`.
async fn http(server: &Webserver, peer: &str, request: String) -> (u16, String) {
	let local = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), HTTP_PORT));
	let response = exchange(server, caller(peer.parse().unwrap(), local, false), request).await;
	let status = response[9..12].parse().unwrap();
	let body = response
		.split_once("\r\n\r\n")
		.map(|(_, body)| body.to_string())
		.unwrap();
	(status, body)
}

/// The whole answer to `request`, sent as `caller`.
pub(super) async fn exchange(server: &Webserver, caller: Caller, request: String) -> String {
	let (client, serving) = tokio::io::duplex(256 * 1024);
	let server = server.clone();
	let task = tokio::spawn(async move {
		server
			.serve_http(
				TokioIo::new(serving),
				caller,
				crate::ingress::ConnectionActivity::untracked(),
			)
			.await;
	});
	let (mut read, mut write) = tokio::io::split(client);
	write.write_all(request.as_bytes()).await.unwrap();
	let mut response = Vec::new();
	read.read_to_end(&mut response).await.unwrap();
	task.await.unwrap();
	String::from_utf8(response).unwrap()
}

fn get(path: &str, host: &str) -> String {
	format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
}

fn post(path: &str, host: &str, headers: &str, body: &str) -> String {
	format!(
		"POST {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
		body.len()
	)
}

fn xml_value(body: &str, tag: &str) -> String {
	let start = body.find(&format!("<{tag}>")).unwrap() + tag.len() + 2;
	let end = body.find(&format!("</{tag}>")).unwrap();
	body[start..end].to_string()
}

/// The approval token of the request the operator is shown (by the web
/// interface, the tray or `pyroshine pair`), which names its requester.
fn shown_token(client_manager: &ClientManager, unique_id: &str) -> String {
	let pending = client_manager.pending_approval(unique_id).unwrap();
	assert_eq!(
		pending.requester.to_string(),
		"192.168.1.50",
		"the request names its requester"
	);
	pending.approval
}

/// Moonlight's side of the pairing protocol.
pub(super) struct PairingClient {
	unique_id: String,
	cert_pem: String,
	key_pem: String,
	pub(super) salt: [u8; 16],
	pin: String,
}

impl PairingClient {
	pub(super) fn new(unique_id: &str, pin: &str) -> Self {
		let (cert_pem, key_pem) = crate::tls::create_certificate().unwrap();
		Self::with_identity(unique_id, pin, cert_pem, key_pem)
	}

	/// A client with an RSA-4096 identity, which Moonlight generates by default since moonlight-qt
	/// 141ac1a2.
	fn rsa_4096(unique_id: &str, pin: &str) -> Self {
		let key = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa4096).unwrap();
		let key_pem = crate::tls::pkcs8_pem(&key).unwrap();
		let (cert_pem, key_pem) = crate::tls::self_signed_certificate(key_pem).unwrap();
		Self::with_identity(unique_id, pin, cert_pem, key_pem)
	}

	fn with_identity(unique_id: &str, pin: &str, cert_pem: String, key_pem: String) -> Self {
		Self {
			unique_id: unique_id.into(),
			cert_pem,
			key_pem,
			salt: [0x5a; 16],
			pin: pin.into(),
		}
	}

	pub(super) fn fingerprint(&self) -> String {
		let (_, pem) = x509_parser::pem::parse_x509_pem(self.cert_pem.as_bytes()).unwrap();
		hex::encode(Sha256::digest(&pem.contents))
	}

	/// Step 1, which blocks until the operator approves.
	pub(super) fn request_server_cert(&self, server: &Webserver) -> tokio::task::JoinHandle<(u16, String)> {
		self.request_server_cert_with(server, "")
	}

	/// With more parameters, each after a `&`.
	pub(super) fn request_server_cert_with(
		&self,
		server: &Webserver,
		more: &str,
	) -> tokio::task::JoinHandle<(u16, String)> {
		let path = format!(
			"/pair?uniqueid={}&devicename=roth&updateState=1&phrase=getservercert&salt={}&clientcert={}{more}",
			self.unique_id,
			hex::encode(self.salt),
			hex::encode(&self.cert_pem)
		);
		let server = server.clone();
		tokio::spawn(async move { http(&server, REMOTE, get(&path, "192.168.1.10:47989")).await })
	}

	pub(super) async fn wait_pending(&self, client_manager: &ClientManager) {
		let deadline = Instant::now() + Duration::from_secs(5);
		while client_manager.pending_approval(&self.unique_id).is_none() {
			assert!(Instant::now() < deadline, "pairing request was not registered");
			tokio::task::yield_now().await;
		}
	}

	/// Steps 2–5 over HTTP from the client's address. Returns whether the
	/// server accepted the final pairing secret.
	pub(super) async fn complete(&self, server: &Webserver) -> bool {
		let key = create_key(&self.salt, &self.pin).unwrap();
		let pair = |query: String| {
			let request = get(
				&format!("/pair?uniqueid={}&{query}", self.unique_id),
				"192.168.1.10:47989",
			);
			async move { http(server, REMOTE, request).await }
		};

		let challenge = aes_encrypt_ecb(&[0x11; 16], &key).unwrap();
		let (status, body) = pair(format!("clientchallenge={}", hex::encode(challenge))).await;
		if status != 200 {
			return false;
		}
		let response = aes_decrypt_ecb(&hex::decode(xml_value(&body, "challengeresponse")).unwrap(), &key).unwrap();
		let server_challenge = &response[32..48];

		let client_secret = [0x22; 16];
		let mut hashed = server_challenge.to_vec();
		hashed.extend(extract_certificate_signature(&self.cert_pem).unwrap());
		hashed.extend(client_secret);
		let client_hash = aes_encrypt_ecb(&Sha256::digest(&hashed), &key).unwrap();
		let (status, _) = pair(format!("serverchallengeresp={}", hex::encode(client_hash))).await;
		if status != 200 {
			return false;
		}
		let mut pairing_secret = client_secret.to_vec();
		pairing_secret.extend(sign(&client_secret, &self.key_pem).unwrap());
		let (status, _) = pair(format!("clientpairingsecret={}", hex::encode(pairing_secret))).await;
		status == 200
	}
}

/// A caller without a TLS certificate.
pub(super) fn caller(address: SocketAddr, local_address: Option<SocketAddr>, https: bool) -> Caller {
	Caller {
		address,
		local_address,
		mac_address: None,
		https,
		fingerprint: None,
	}
}

/// Every application in a session and every local process reaches this port, so
/// nothing about a request can prove that the operator sent it. Moonlight
/// clients all pair with the same ID, so one request could remove them all.
#[tokio::test]
async fn plain_http_revokes_no_client_whoever_asks() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let certificates = ["ab".repeat(32), "cd".repeat(32)];
	for certificate in &certificates {
		client_manager
			.persistent_state()
			.pair("0123456789ABCDEF".into(), certificate.clone())
			.unwrap();
	}
	let mut context = session_context(IpAddr::V4(Ipv4Addr::LOCALHOST));
	context.client_identity = Some(certificates[0].clone());
	let _foreground = server.session_manager.reporting_session_for_test(context).await;
	let session = server.session_manager.session_view().await.unwrap();

	let targets = [
		"/unpair?uniqueid=0123456789ABCDEF".to_string(),
		format!("/unpair?fingerprint={}", certificates[0]),
	];
	let hosts = ["localhost:47989", "LocalHost:47989", "127.0.0.1:47989", "[::1]:47989"];
	let browser_headers = [
		"",
		"Origin: http://localhost:47989\r\n",
		"Origin: http://127.0.0.1:47989\r\n",
		"Sec-Fetch-Site: same-origin\r\n",
		"Sec-Fetch-Site: none\r\n",
		"Origin: http://localhost:47989\r\nSec-Fetch-Site: same-origin\r\n",
	];
	for peer in [LOCAL, "127.0.0.53:1", "[::1]:1", "[::ffff:127.0.0.1]:1", REMOTE] {
		for host in hosts {
			let unknown = http(&server, peer, post("/no-such-route", host, "", "")).await;
			assert_eq!(unknown.0, 404);
			for target in &targets {
				for headers in browser_headers {
					let answer = http(&server, peer, post(target, host, headers, "")).await;
					assert_eq!(answer, unknown, "{peer} {host} {target} {headers:?}");
				}
				assert_eq!(
					http(&server, peer, get(target, host)).await,
					unknown,
					"{peer} {host} {target}"
				);
			}
		}
	}

	for certificate in &certificates {
		assert!(client_manager.is_cert_paired(certificate).unwrap());
	}
	assert_eq!(
		server.session_manager.session_view().await.map(|view| view.epoch),
		Some(session.epoch),
		"the session goes on"
	);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// The GameStream listeners offer no approval route at all, to anyone: the
/// former loopback PIN page trusted any local process and user. Approval
/// goes through the management operations (authenticated web interface,
/// same-user tray or `pyroshine pair`), which need the displayed request.
#[tokio::test]
async fn pairing_requires_operator_approval_outside_the_gamestream_routes() {
	use moonshine_management::dto::{ClientDevice, ClientFamilyPreference, ClientProfile};

	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::new("0123456789ABCDEF", "4321");
	let server_cert = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	let token = shown_token(&client_manager, &client.unique_id);

	let body = format!("uniqueid={}&request={token}&pin={}", client.unique_id, client.pin);
	for peer in [REMOTE, "[::ffff:192.168.1.50]:50000", LOCAL, "[::1]:40000"] {
		for host in ["192.168.1.10:47989", "localhost:47989"] {
			let (status, _) = http(&server, peer, get(&format!("/pin?uniqueid={}", client.unique_id), host)).await;
			assert_eq!(status, 410, "{peer} {host}");
			let (status, _) = http(&server, peer, post("/submit-pin", host, "", &body)).await;
			assert_eq!(status, 410, "{peer} {host}");
		}
	}
	assert!(!server_cert.is_finished(), "still waiting for operator approval");
	assert!(!client.complete(&server).await, "no pairing without approval");

	// The operator approves exactly the displayed request with a numeric PIN.
	assert!(
		client_manager
			.register_pin(&client.unique_id, &client.pin, &"0".repeat(32))
			.is_err()
	);
	assert!(client_manager.register_pin(&client.unique_id, "12ab", &token).is_err());
	let profile = ClientProfile {
		device: Some(ClientDevice::Pc),
		family: ClientFamilyPreference::QtVPlus,
		..Default::default()
	};
	client_manager
		.register_pin_with_profile(&client.unique_id, &client.pin, &token, None, Some(profile))
		.unwrap();
	assert!(client_manager.settings(&client.fingerprint()).stream_profile.is_none());
	let (status, body) = tokio::time::timeout(Duration::from_secs(5), server_cert)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(status, 200, "{body}");
	assert!(body.contains("<plaincert>"));

	assert!(client.complete(&server).await);
	assert!(client_manager.is_cert_paired(&client.fingerprint()).unwrap());
	assert!(client_manager.pending_approval(&client.unique_id).is_none());
	assert_eq!(
		client_manager.settings(&client.fingerprint()).stream_profile,
		Some(profile)
	);
}

/// A client with an RSA-4096 identity pairs (its larger signatures pass the pairing secret check)
/// and authenticates over HTTPS.
#[tokio::test]
async fn rsa_4096_client_pairs() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::rsa_4096("0123456789ABCDEF", "4321");
	let server_cert = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	let token = shown_token(&client_manager, &client.unique_id);
	client_manager
		.register_pin(&client.unique_id, &client.pin, &token)
		.unwrap();
	let (status, body) = tokio::time::timeout(Duration::from_secs(5), server_cert)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(status, 200, "{body}");

	assert!(client.complete(&server).await);
	assert!(client_manager.is_cert_paired(&client.fingerprint()).unwrap());

	// Its certificate then authenticates HTTPS requests.
	let address = serve_https(&server).await;
	let connector = tls_client_with_identity(Some(&client));
	let path = format!("/pair?uniqueid={}&phrase=pairchallenge", client.unique_id);
	let (_, response) = tls_request(address, &connector, &path).await;
	assert_eq!(xml_value(&response, "paired"), "1");
	assert_eq!(credential_request(address, &client, "/applist").await, 200);
}

/// A wrong operator PIN cannot complete pairing.
#[tokio::test]
async fn wrong_pin_does_not_pair() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::new("0123456789ABCDEF", "1111");
	let server_cert = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	let token = shown_token(&client_manager, &client.unique_id);
	client_manager.register_pin(&client.unique_id, "2222", &token).unwrap();
	assert_eq!(server_cert.await.unwrap().0, 200);
	assert!(!client.complete(&server).await);
	assert!(!client_manager.is_cert_paired(&client.fingerprint()).unwrap());
	// The pending request accepts only one PIN.
	assert!(
		client_manager
			.register_pin(&client.unique_id, &client.pin, &token)
			.is_err()
	);
}

/// An approval applies only to the request the operator was shown: a request
/// that replaces it under the same client ID does not inherit the PIN, and an
/// unapproved request expires without removing its replacement.
#[tokio::test]
async fn approval_is_bound_to_the_displayed_request() {
	let limits = WebLimits {
		pairing_approval_timeout: Duration::from_millis(300),
		..Default::default()
	};
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, limits);
	let first = PairingClient::new("0123456789ABCDEF", "1234");
	let first_cert = first.request_server_cert(&server);
	first.wait_pending(&client_manager).await;
	let shown = shown_token(&client_manager, &first.unique_id);

	let replacement = PairingClient::new("0123456789ABCDEF", "9999");
	let replacement_cert = replacement.request_server_cert(&server);
	let deadline = Instant::now() + Duration::from_secs(5);
	while client_manager.pending_approval(&first.unique_id).unwrap().approval == shown {
		assert!(Instant::now() < deadline);
		tokio::task::yield_now().await;
	}
	assert!(
		client_manager
			.register_pin(&first.unique_id, &first.pin, &shown)
			.is_err()
	);

	let (status, body) = first_cert.await.unwrap();
	assert_eq!(status, 400, "{body}");
	let (status, body) = replacement_cert.await.unwrap();
	assert_eq!(status, 400, "{body}");
	assert!(
		client_manager.pending_approval(&first.unique_id).is_none(),
		"expired requests are removed"
	);
	assert!(!replacement.complete(&server).await);
}

#[tokio::test]
async fn disabled_pairing_rejects_every_pairing_route() {
	let Fixture { server, _directory, .. } = fixture(false, WebLimits::default());
	for (peer, request) in [(
		REMOTE,
		get("/pair?uniqueid=1&phrase=getservercert", "192.168.1.10:47989"),
	)] {
		let (status, body) = http(&server, peer, request).await;
		assert_eq!((status, body.as_str()), (400, "Pairing is disabled."));
	}
}

fn tls_client_with_identity(identity: Option<&PairingClient>) -> tokio_rustls::TlsConnector {
	tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(identity, rustls::ALL_VERSIONS)))
}

fn tls_client_config(
	identity: Option<&PairingClient>,
	versions: &[&'static rustls::SupportedProtocolVersion],
) -> rustls::ClientConfig {
	#[derive(Debug)]
	struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);
	impl rustls::client::danger::ServerCertVerifier for AcceptAny {
		fn verify_server_cert(
			&self,
			_: &rustls::pki_types::CertificateDer<'_>,
			_: &[rustls::pki_types::CertificateDer<'_>],
			_: &ServerName<'_>,
			_: &[u8],
			_: rustls::pki_types::UnixTime,
		) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
			Ok(rustls::client::danger::ServerCertVerified::assertion())
		}
		fn verify_tls12_signature(
			&self,
			message: &[u8],
			cert: &rustls::pki_types::CertificateDer<'_>,
			dss: &rustls::DigitallySignedStruct,
		) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
			rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
		}
		fn verify_tls13_signature(
			&self,
			message: &[u8],
			cert: &rustls::pki_types::CertificateDer<'_>,
			dss: &rustls::DigitallySignedStruct,
		) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
			rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
		}
		fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
			self.0.signature_verification_algorithms.supported_schemes()
		}
	}
	let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
	let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
		.with_protocol_versions(versions)
		.unwrap()
		.dangerous()
		.with_custom_certificate_verifier(Arc::new(AcceptAny(provider)));
	if let Some(client) = identity {
		let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(&client.cert_pem))
			.collect::<Result<Vec<_>, _>>()
			.unwrap();
		let key = rustls_pemfile::private_key(&mut std::io::Cursor::new(&client.key_pem))
			.unwrap()
			.unwrap();
		builder.with_client_auth_cert(certs, key).unwrap()
	} else {
		builder.with_no_client_auth()
	}
}

async fn serve_https(server: &Webserver) -> SocketAddr {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let acceptor = TlsAcceptor::for_gamestream(
		server.webserver_config.certificate.clone(),
		server.webserver_config.private_key.clone(),
	)
	.unwrap();
	let ingress = Ingress::new("https-test", MAX_HTTP_CONNECTIONS, server.shutdown.clone());
	let server = server.clone();
	tokio::spawn(async move {
		let shutdown = server.shutdown.clone();
		shutdown
			.wrap_cancel(server.serve_listener(listener, Some(Arc::new(acceptor)), ingress))
			.await
	});
	address
}

async fn connect_tls(
	address: SocketAddr,
	connector: &tokio_rustls::TlsConnector,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
	let socket = tokio::net::TcpStream::connect(address).await.unwrap();
	connector
		.connect(ServerName::try_from("localhost").unwrap(), socket)
		.await
}

async fn tls_request(
	address: SocketAddr,
	connector: &tokio_rustls::TlsConnector,
	path: &str,
) -> (rustls::HandshakeKind, String) {
	let mut stream = connect_tls(address, connector).await.unwrap();
	let kind = stream.get_ref().1.handshake_kind().unwrap();
	stream.write_all(get(path, "localhost").as_bytes()).await.unwrap();
	let mut response = Vec::new();
	stream.read_to_end(&mut response).await.unwrap();
	(kind, String::from_utf8(response).unwrap())
}

/// TLS 1.3 may report the alert only when the client reads after its Finished.
async fn handshake_refusal(address: SocketAddr, client: rustls::ClientConfig) -> rustls::Error {
	let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
	let io_error = match connect_tls(address, &connector).await {
		Ok(mut stream) => stream.read(&mut [0]).await.unwrap_err(),
		Err(error) => error,
	};
	*io_error.into_inner().unwrap().downcast::<rustls::Error>().unwrap()
}

#[tokio::test]
async fn gamestream_requires_a_client_certificate_and_proof_of_possession() {
	let Fixture { server, _directory, .. } = fixture(true, WebLimits::default());
	let address = serve_https(&server).await;
	let client = PairingClient::new("client", "1234");
	let other = PairingClient::new("other", "1234");
	let provider = rustls::crypto::aws_lc_rs::default_provider();
	let wrong_key = rustls_pemfile::private_key(&mut other.key_pem.as_bytes())
		.unwrap()
		.unwrap();
	let signing_key = provider.key_provider.load_private_key(wrong_key).unwrap();
	let certs = rustls_pemfile::certs(&mut client.cert_pem.as_bytes())
		.collect::<Result<Vec<_>, _>>()
		.unwrap();
	let mismatched = Arc::new(rustls::sign::SingleCertAndKey::from(rustls::sign::CertifiedKey::new(
		certs,
		signing_key,
	)));

	for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
		let config = tls_client_config(None, &[version]);
		assert_eq!(
			handshake_refusal(address, config.clone()).await,
			rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRequired),
		);
		let mut config = config;
		// Send the mismatched pair to the actual server verifier. The safe
		// rustls client builder would reject the pair before opening TLS.
		config.client_auth_cert_resolver = mismatched.clone();
		assert_eq!(
			handshake_refusal(address, config).await,
			rustls::Error::AlertReceived(rustls::AlertDescription::DecryptError),
		);
	}
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn paired_x509_v2_client_works_in_tls12_and_tls13() {
	use x509_parser::prelude::{FromDer, X509Certificate, X509Version};

	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::new("legacy", "1234");
	let key = rcgen::KeyPair::from_pem(&client.key_pem).unwrap();
	let certificate = rcgen::CertificateParams::default().self_signed(&key).unwrap();
	let (_, parsed) = X509Certificate::from_der(certificate.der()).unwrap();

	// rcgen writes v3. Change the version in this extension-free fixture and
	// sign the resulting v2 certificate with its own key.
	let mut tbs = parsed.tbs_certificate.as_ref().to_vec();
	let version = tbs.windows(5).position(|bytes| bytes == [0xa0, 3, 2, 1, 2]).unwrap();
	tbs[version + 4] = 1;
	let signature = sign(&tbs, &client.key_pem).unwrap();
	let mut der = certificate.der().to_vec();
	let tbs_start = der
		.windows(tbs.len())
		.position(|bytes| bytes == parsed.tbs_certificate.as_ref())
		.unwrap();
	der[tbs_start..][..tbs.len()].copy_from_slice(&tbs);
	let signature_start = der.len() - signature.len();
	der[signature_start..].copy_from_slice(&signature);
	assert_eq!(X509Certificate::from_der(&der).unwrap().1.version(), X509Version::V2);

	let fingerprint = hex::encode(Sha256::digest(&der));
	client_manager.persistent_state().add_paired_cert(fingerprint).unwrap();
	let address = serve_https(&server).await;
	let private_key = rustls_pemfile::private_key(&mut client.key_pem.as_bytes())
		.unwrap()
		.unwrap();
	let provider = rustls::crypto::aws_lc_rs::default_provider();
	let signing_key = provider.key_provider.load_private_key(private_key).unwrap();
	let certified = rustls::sign::CertifiedKey::new(vec![der.into()], signing_key);
	let resolver = Arc::new(rustls::sign::SingleCertAndKey::from(certified));
	for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
		let mut config = tls_client_config(None, &[version]);
		config.client_auth_cert_resolver = resolver.clone();
		let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
		let (_, response) = tls_request(address, &connector, "/applist").await;
		assert!(response.starts_with("HTTP/1.1 200"), "{response}");
	}

	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn browser_tls_works_without_a_client_certificate() {
	let Fixture { server, _directory, .. } = fixture(true, WebLimits::default());
	let acceptor = TlsAcceptor::for_browsers(
		&server.webserver_config.certificate,
		&server.webserver_config.private_key,
	)
	.unwrap();
	let (client_io, server_io) = tokio::io::duplex(8192);
	let peer = "127.0.0.1:50000".parse().unwrap();
	let connector = tls_client_with_identity(None);
	let (server_tls, client_tls) = tokio::join!(
		acceptor.accept(server_io, peer),
		connector.connect(ServerName::try_from("localhost").unwrap(), client_io),
	);
	assert!(server_tls.unwrap().get_ref().1.peer_certificates().is_none());
	assert!(client_tls.is_ok());
}

#[tokio::test]
async fn https_authorizes_each_credential_independently() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let paired = PairingClient::new("shared-id", "1234");
	let unknown = PairingClient::new("shared-id", "1234");
	client_manager
		.persistent_state()
		.pair(paired.unique_id.clone(), paired.fingerprint())
		.unwrap();
	let address = serve_https(&server).await;
	let paired = tls_client_with_identity(Some(&paired));
	let unknown = tls_client_with_identity(Some(&unknown));

	for path in [
		"/serverinfo?uniqueid=shared-id",
		"/pair?uniqueid=shared-id&phrase=pairchallenge",
	] {
		let ((_, accepted), (_, rejected)) = tokio::join!(
			tls_request(address, &paired, path),
			tls_request(address, &unknown, path),
		);
		assert!(accepted.contains("status_code=\"200\""), "{accepted}");
		assert!(rejected.starts_with("HTTP/1.1 200"), "{rejected}");
		assert!(rejected.contains("status_code=\"401\""), "{rejected}");
		assert!(!rejected.contains("<PairStatus>") && !rejected.contains("<paired>"));
	}

	let (status, response) = http(&server, REMOTE, get("/serverinfo?uniqueid=shared-id", "localhost")).await;
	assert_eq!(status, 200);
	assert_eq!(xml_value(&response, "PairStatus"), "0");
	assert_eq!(http(&server, REMOTE, get("/applist", "localhost")).await.0, 404);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// A client that never sends a ClientHello neither blocks other clients nor
/// holds its connection beyond the handshake deadline.
#[tokio::test]
async fn idle_tls_connection_does_not_block_valid_clients() {
	let limits = WebLimits {
		tls_handshake_timeout: Duration::from_millis(400),
		..Default::default()
	};
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, limits);
	let client = PairingClient::new("poller", "1234");
	client_manager
		.persistent_state()
		.add_paired_cert(client.fingerprint())
		.unwrap();
	let connector = tls_client_with_identity(Some(&client));
	let address = serve_https(&server).await;
	let mut idle = tokio::net::TcpStream::connect(address).await.unwrap();

	let started = Instant::now();
	let (_, response) = tokio::time::timeout(Duration::from_secs(5), tls_request(address, &connector, "/serverinfo"))
		.await
		.expect("valid client served while another connection is idle");
	assert!(response.starts_with("HTTP/1.1 200"));
	assert!(
		started.elapsed() < limits.tls_handshake_timeout,
		"not serialized behind the idle socket"
	);

	let mut buf = [0u8; 16];
	let closed = tokio::time::timeout(Duration::from_secs(5), idle.read(&mut buf))
		.await
		.unwrap();
	assert!(
		matches!(closed, Ok(0) | Err(_)),
		"idle handshake closed at its deadline"
	);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// Moonlight iOS opens a new HTTPS connection for every request and leaves the
/// previous one idle in keep-alive. Those abandoned connections must not use
/// up the address's share and refuse the next request, which iOS reports as
/// "A TLS error caused the secure connection to fail".
#[tokio::test]
async fn abandoned_keep_alive_connections_do_not_lock_out_a_client() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let acceptor = TlsAcceptor::for_gamestream(
		server.webserver_config.certificate.clone(),
		server.webserver_config.private_key.clone(),
	)
	.unwrap();
	let ingress = Ingress::new("https-test", MAX_HTTP_CONNECTIONS, server.shutdown.clone())
		.with_idle_eviction_after(Duration::from_millis(50));
	tokio::spawn({
		let server = server.clone();
		async move {
			let shutdown = server.shutdown.clone();
			shutdown
				.wrap_cancel(server.serve_listener(listener, Some(Arc::new(acceptor)), ingress))
				.await
		}
	});

	let client = PairingClient::new("poller", "1234");
	client_manager
		.persistent_state()
		.add_paired_cert(client.fingerprint())
		.unwrap();
	let connector = tls_client_with_identity(Some(&client));
	let mut abandoned = Vec::new();
	// Twice the per-address share of the listener.
	for poll in 0..MAX_HTTP_CONNECTIONS / 2 {
		let mut stream = tokio::time::timeout(Duration::from_secs(5), connect_tls(address, &connector))
			.await
			.unwrap()
			.unwrap_or_else(|e| panic!("poll {poll}: TLS connection refused: {e}"));
		let request = "GET /serverinfo HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
		stream.write_all(request.as_bytes()).await.unwrap();
		let mut response = Vec::new();
		let mut buffer = [0u8; 4096];
		while !String::from_utf8_lossy(&response).contains("</root>") {
			let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
				.await
				.unwrap()
				.unwrap();
			assert!(read > 0, "poll {poll}: connection closed before the response");
			response.extend_from_slice(&buffer[..read]);
		}
		assert!(response.starts_with(b"HTTP/1.1 200"), "poll {poll}");
		abandoned.push(stream);
		tokio::time::sleep(Duration::from_millis(60)).await;
	}
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// Request headers that never complete are closed at the header deadline.
#[tokio::test]
async fn incomplete_http_request_is_closed() {
	let limits = WebLimits {
		header_read_timeout: Duration::from_millis(300),
		..Default::default()
	};
	let Fixture { server, _directory, .. } = fixture(true, limits);
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let ingress = Ingress::new("http-test", MAX_HTTP_CONNECTIONS, server.shutdown.clone());
	tokio::spawn({
		let server = server.clone();
		async move { server.serve_listener(listener, None, ingress).await }
	});
	let mut slow = tokio::net::TcpStream::connect(address).await.unwrap();
	slow.write_all(b"GET /serverinfo HTTP/1.1\r\nHost: local")
		.await
		.unwrap();
	let mut response = Vec::new();
	tokio::time::timeout(Duration::from_secs(5), slow.read_to_end(&mut response))
		.await
		.expect("closed at the header deadline")
		.ok();
	assert!(!response.starts_with(b"HTTP/1.1 200"));
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// A PC without a free file descriptor for a moment keeps its server, and its game.
#[tokio::test]
async fn a_failed_accept_does_not_end_the_server() {
	let Fixture { server, _directory, .. } = fixture(true, WebLimits::default());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let listener = crate::ingress::FailsOnce::new(listener, libc::EMFILE);
	let ingress = Ingress::new("http-test", MAX_HTTP_CONNECTIONS, server.shutdown.clone());
	tokio::spawn(async move { server.serve_listener(listener, None, ingress).await });
	let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
	client.write_all(get("/serverinfo", "pc").as_bytes()).await.unwrap();
	let mut answer = String::new();
	let _ = client.read_to_string(&mut answer).await;
	assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
}

/// Global shutdown completes promptly with stalled HTTPS, HTTP, RTSP and
/// pairing clients, and every handler releases the shared session manager
/// (whose delay token holds shutdown open until it is dropped).
#[tokio::test]
async fn shutdown_releases_stalled_connection_handlers() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let shutdown = server.shutdown.clone();
	let https = serve_https(&server).await;
	let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let http_address = http_listener.local_addr().unwrap();
	tokio::spawn({
		let server = server.clone();
		let ingress = Ingress::new("http-test", MAX_HTTP_CONNECTIONS, shutdown.clone());
		async move {
			let cancel = server.shutdown.clone();
			cancel
				.wrap_cancel(server.serve_listener(http_listener, None, ingress))
				.await
		}
	});
	server
		.session_manager
		.authorize_client_for_test(IpAddr::V4(Ipv4Addr::LOCALHOST))
		.await;
	let rtsp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let rtsp_address = rtsp_listener.local_addr().unwrap();
	tokio::spawn({
		let rtsp = RtspServer::for_test(server.session_manager.clone(), RtspLimits::default());
		let ingress = Ingress::new("rtsp-test", 16, shutdown.clone());
		let cancel = shutdown.clone();
		async move { cancel.wrap_cancel(rtsp.serve_listener(rtsp_listener, ingress)).await }
	});

	let _idle_tls = tokio::net::TcpStream::connect(https).await.unwrap();
	let mut partial_http = tokio::net::TcpStream::connect(http_address).await.unwrap();
	partial_http.write_all(b"GET /serverinfo HTTP/1.1\r\n").await.unwrap();
	let mut partial_rtsp = tokio::net::TcpStream::connect(rtsp_address).await.unwrap();
	partial_rtsp.write_all(b"OPTIONS rtsp://x RTSP/1.0\r\n").await.unwrap();
	let pairing = PairingClient::new("0123456789ABCDEF", "1234");
	let waiting_for_pin = pairing.request_server_cert(&server);
	pairing.wait_pending(&client_manager).await;
	tokio::time::sleep(Duration::from_millis(50)).await;

	drop(server);
	shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	tokio::time::timeout(Duration::from_secs(2), shutdown.wait_shutdown_complete())
		.await
		.expect("connection handlers released the session manager and their sockets");
	let (status, body) = waiting_for_pin.await.unwrap();
	assert_eq!((status, body.as_str()), (400, "Server is shutting down."));
	assert!(client_manager.pending_approval(&pairing.unique_id).is_none());
}

async fn body_text(response: Response<Full<Bytes>>) -> String {
	use http_body_util::BodyExt;
	let body = response.into_body().collect().await.unwrap().to_bytes();
	String::from_utf8(body.to_vec()).unwrap()
}

pub(super) fn launch_params(overrides: &[(&str, Option<&str>)]) -> HashMap<String, String> {
	let mut params: HashMap<String, String> = [
		("appid", "1"),
		("mode", "3840x2160x120"),
		("rikey", "00112233445566778899aabbccddeeff"),
		("rikeyid", "-123456"),
		("surroundAudioInfo", "196610"),
	]
	.into_iter()
	.map(|(name, value)| (name.to_string(), value.to_string()))
	.collect();
	for (name, value) in overrides {
		match value {
			Some(value) => params.insert(name.to_string(), value.to_string()),
			None => params.remove(*name),
		};
	}
	params
}

#[tokio::test]
async fn rtsp_encryption_policy_matches_corever_at_http_boundary() {
	use crate::session::stream::encryption::EncryptionPolicy;

	let mut fixture = fixture(true, WebLimits::default());
	let server = &mut fixture.server;
	let lan: SocketAddr = REMOTE.parse().unwrap();
	let wan: SocketAddr = "203.0.113.10:50000".parse().unwrap();
	let mapped_wan: SocketAddr = "[::ffff:203.0.113.10]:50000".parse().unwrap();
	for (mode, peer, corever, expected) in [
		(1, wan, None, Ok(false)),
		(1, wan, Some("0"), Ok(false)),
		(1, wan, Some("1"), Ok(true)),
		(2, wan, None, Err(403)),
		(2, wan, Some("0"), Err(403)),
		(2, wan, Some("1"), Ok(true)),
		(2, mapped_wan, Some("0"), Err(403)),
		(2, wan, Some("2"), Ok(true)),
		(2, lan, None, Ok(false)),
		(2, lan, Some("1"), Ok(true)),
		(2, lan, Some("-1"), Err(400)),
		(1, wan, Some("yes"), Err(400)),
		(2, wan, Some("4294967296"), Err(400)),
	] {
		server.encryption_policy = EncryptionPolicy::new(0, mode);
		let params = launch_params(&[("corever", corever)]);
		assert_eq!(
			server
				.rtsp_encryption(&params, peer)
				.map_err(|rejection| rejection.status),
			expected
		);
	}
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// The HTTP policy and fresh-key checks must run before replacing a live
/// application, changing the client address or publishing a new key generation.
#[tokio::test]
async fn rejected_encryption_requests_preserve_the_live_session() {
	use crate::app_scanner::{Library, legacy_id};
	use crate::session::application::ApplicationConfig;
	use crate::session::stream::encryption::EncryptionPolicy;

	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.encryption_policy = EncryptionPolicy::new(0, 2);
	fixture.server.library = Library::fixed(&[
		ApplicationConfig {
			title: "First".into(),
			command: vec!["/usr/bin/true".into()],
			..Default::default()
		},
		ApplicationConfig {
			title: "Second".into(),
			command: vec!["/usr/bin/true".into()],
			..Default::default()
		},
	]);
	// The handlers below run behind the pairing check.
	for client in ["client", "other-client"] {
		fixture
			.client_manager
			.persistent_state()
			.add_paired_cert(client.into())
			.unwrap();
	}
	let server = &fixture.server;
	let entry = server.library.catalog().find(legacy_id("First")).unwrap().clone();
	let next = legacy_id("Second").to_string();
	let lan: SocketAddr = REMOTE.parse().unwrap();
	let wan: SocketAddr = "203.0.113.10:50000".parse().unwrap();
	let key_hex = "07070707070707070707070707070707";
	let keys = SessionKeyData::from_params(key_hex, "1").unwrap();
	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: entry.application,
			application_id: entry.id,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: lan.ip(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(keys.clone()),
		})
		.await;
	server
		.session_manager
		.authorize_encrypted_rtsp_for_test(lan.ip(), keys)
		.await;
	let (grant, active_keys) = server.session_manager.authorize_rtsp(lan.ip()).await.unwrap();
	let active_keys = active_keys.unwrap();
	let original = server.session_manager.session_view().await.unwrap();
	for (corever, code) in [(None, 403), (Some("0"), 403), (Some("bad"), 400)] {
		let params = launch_params(&[("appid", Some(&next)), ("corever", corever)]);
		let launch = body_text(
			server
				.launch(params.clone(), None, wan, "client", Default::default())
				.await,
		)
		.await;
		let resume = body_text(server.resume(params, None, wan, "client", Default::default()).await).await;
		let status = format!("status_code=\"{code}\"");
		assert!(launch.contains(&status), "{corever:?}: {launch}");
		assert!(resume.contains(&status), "{corever:?}: {resume}");
	}

	// A key ID change does not make an already admitted AES key fresh.
	let params = launch_params(&[
		("appid", Some(&next)),
		("corever", Some("1")),
		("rikey", Some(key_hex)),
		("rikeyid", Some("2")),
	]);
	let resume = body_text(
		server
			.resume(params.clone(), None, wan, "client", Default::default())
			.await,
	)
	.await;
	assert!(
		resume.contains("status_code=\"400\"") && resume.contains("fresh session key"),
		"{resume}"
	);
	// An initial replacement prompt changes no session state; a confirmed
	// launch using the old key is rejected before the existing app is stopped.
	let prompt = body_text(
		server
			.launch(params.clone(), None, wan, "client", Default::default())
			.await,
	)
	.await;
	assert!(prompt.contains("status_code=\"410\""), "{prompt}");
	let launch = body_text(server.launch(params, None, wan, "client", Default::default()).await).await;
	assert!(
		launch.contains("status_code=\"400\"") && launch.contains("fresh session key"),
		"{launch}"
	);
	assert!(!resume.contains(key_hex) && !launch.contains(key_hex));

	// A fresh key is not consumed by the first replacement confirmation prompt.
	let fresh = "08080808080808080808080808080808";
	let params = launch_params(&[("appid", Some(&next)), ("corever", Some("1")), ("rikey", Some(fresh))]);
	let prompt = body_text(
		server
			.launch(params, None, wan, "other-client", Default::default())
			.await,
	)
	.await;
	assert!(prompt.contains("status_code=\"410\""), "{prompt}");
	let fresh = SessionKeyData::from_params(fresh, "3")
		.unwrap()
		.with_rtsp_encryption(true);
	assert!(server.reserve_rtsp_key(&fresh).await.is_ok());

	let (current, current_keys) = server.session_manager.authorize_rtsp(lan.ip()).await.unwrap();
	let current_keys = current_keys.unwrap();
	assert_eq!(current, grant);
	assert_eq!(
		current_keys.material().generation(),
		active_keys.material().generation()
	);
	assert_eq!(current_keys.key_id(), active_keys.key_id());
	assert!(server.session_manager.authorize_rtsp(wan.ip()).await.is_none());
	let view = server.session_manager.session_view().await.unwrap();
	assert_eq!(
		(view.epoch, view.application_id, view.client_ip),
		(original.epoch, original.application_id, lan.ip())
	);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn malformed_resume_from_another_client_preserves_reported_address() {
	use crate::session::stream::audio::AudioChannels;

	let fixture = fixture(true, WebLimits::default());
	let server = &fixture.server;
	let client = "127.0.0.1".parse().unwrap();
	let peer: SocketAddr = "127.0.0.2:50000".parse().unwrap();
	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: Default::default(),
			application_id: 1,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: client,
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([7; 16]),
				crate::session::RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let grant = server.session_manager.authorize_client_for_test(client).await;
	let original = server.session_manager.session_view().await.unwrap();
	for (name, value) in [
		("rikey", Some("nothex")),
		("rikeyid", None),
		("mode", Some("3840x2160x0")),
		("hdrMode", Some("yes")),
		("surroundAudioInfo", Some("196611")),
	] {
		let response = body_text(
			server
				.resume(
					launch_params(&[(name, value)]),
					None,
					peer,
					"client",
					Default::default(),
				)
				.await,
		)
		.await;
		assert!(response.contains("status_code=\"400\""), "{name}: {response}");
		assert!(
			!response.contains("Failed to update session keys") && !response.contains(NOTHING_TO_RESUME),
			"rejected before the manager"
		);
		assert_eq!(
			server.session_manager.authorize_stream(client).await,
			Some(grant.clone())
		);
		assert!(server.session_manager.authorize_stream(peer.ip()).await.is_none());
		let view = server.session_manager.session_view().await.unwrap();
		assert_eq!(view.client_ip, client);
		assert_eq!(view.epoch, original.epoch);
	}
	server.session_manager.stop_session().await.unwrap();
}

pub(super) fn session_context(client_ip: IpAddr) -> SessionContext {
	SessionContext {
		application: Default::default(),
		application_id: 1,
		launch_metadata: Default::default(),
		resolution: (1920, 1080),
		refresh_rate: 60,
		hdr: false,
		hdr_mode: None,
		output_luminance: None,
		audio_channels: AudioChannels::Stereo,
		audio_channel_mask: 3,
		client_ip,
		client_identity: None,
		options: Default::default(),
		browser: None,
		keys: SessionKeys::Keys(SessionKeyData::from_params(&"07".repeat(16), "1").unwrap()),
	}
}

/// Clients launch instead when `/resume` says that nothing runs, and Nightjar
/// sends the same encrypted RTSP key again for that, so the answer must not
/// consume it. A session that runs but cannot be resumed yet is not reported so.
#[tokio::test]
async fn resume_without_a_running_session_leaves_the_key_for_a_launch() {
	let fixture = fixture(true, WebLimits::default());
	let state = fixture.client_manager.persistent_state();
	state.add_paired_cert("client".into()).unwrap();
	let server = &fixture.server;
	let peer: SocketAddr = REMOTE.parse().unwrap();
	let resume = |key: &'static str| async move {
		let params = launch_params(&[("corever", Some("1")), ("rikey", Some(key))]);
		body_text(server.resume(params, None, peer, "client", Default::default()).await).await
	};
	let encrypted = |key| {
		SessionKeyData::from_params(key, "1")
			.unwrap()
			.with_rtsp_encryption(true)
	};

	let idle_key = "01010101010101010101010101010101";
	for _ in 0..2 {
		let idle = resume(idle_key).await;
		assert!(idle.contains(NOTHING_TO_RESUME), "{idle}");
	}
	assert!(server.reserve_rtsp_key(&encrypted(idle_key)).await.is_ok());

	let _foreground = server
		.session_manager
		.reporting_session_for_test(session_context(peer.ip()))
		.await;
	let starting = resume("02020202020202020202020202020202").await;
	assert!(
		starting.contains("status_code=\"400\"") && starting.contains("Failed to update session keys"),
		"{starting}"
	);

	server.session_manager.request_stop_for_test().await;
	let ending_key = "03030303030303030303030303030303";
	let ending = resume(ending_key).await;
	assert!(ending.contains(NOTHING_TO_RESUME), "{ending}");
	assert!(server.reserve_rtsp_key(&encrypted(ending_key)).await.is_ok());
	server.session_manager.stop_session().await.unwrap();
}

/// Whose session it is depends on the certificate, so nothing happens without one.
#[tokio::test]
async fn a_request_without_a_certificate_neither_starts_nor_takes_nor_ends_a_session() {
	let fixture = fixture(true, WebLimits::default());
	let server = &fixture.server;
	let peer: SocketAddr = REMOTE.parse().unwrap();
	let _foreground = server
		.session_manager
		.reporting_session_for_test(session_context(peer.ip()))
		.await;
	for path in ["/launch", "/resume", "/cancel"] {
		let response = server
			.serve_paired(path, launch_params(&[]), &caller(peer, None, true), Default::default())
			.await;
		assert_eq!(response.status(), 401, "{path}");
	}
	assert!(server.session_manager.session_view().await.is_some());
	server.session_manager.stop_session().await.unwrap();
}

/// Whether a session runs is told only to a client that may resume it: an
/// unpaired client, and one the encryption policy refuses, get the same answer
/// either way.
#[tokio::test]
async fn refused_resume_does_not_tell_whether_a_session_runs() {
	use crate::session::stream::encryption::EncryptionPolicy;

	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.encryption_policy = EncryptionPolicy::new(2, 2);
	let server = &fixture.server;
	let peer: SocketAddr = REMOTE.parse().unwrap();
	let refusals = || async {
		let mut unpaired = caller(peer, None, true);
		unpaired.fingerprint = Some("unpaired".into());
		let params = launch_params(&[("corever", Some("1"))]);
		let response = server
			.serve_paired("/resume", params, &unpaired, Default::default())
			.await;
		assert_eq!(response.status(), 401);
		let unpaired = body_text(response).await;
		let unencrypted = body_text(
			server
				.resume(launch_params(&[]), None, peer, "client", Default::default())
				.await,
		)
		.await;
		assert!(unencrypted.contains("status_code=\"403\""), "{unencrypted}");
		(unpaired, unencrypted)
	};

	let idle = refusals().await;
	let _foreground = server
		.session_manager
		.reporting_session_for_test(session_context(peer.ip()))
		.await;
	assert_eq!(refusals().await, idle);
	server.session_manager.stop_session().await.unwrap();
}

#[test]
fn a_resume_asks_for_the_launch_curtain_with_1() {
	for (value, asked) in [
		(None, false),
		(Some("0"), false),
		(Some("yes"), false),
		(Some("1"), true),
	] {
		let mut params = launch_params(&[("rlLaunchCurtain", value)]);
		let request =
			super::parameters::resume_parameters(&mut params, "client", crate::session::SessionScope::Any).unwrap();
		assert_eq!(request.options.launch_curtain, asked, "{value:?}");
	}
}

#[test]
fn a_client_chooses_how_it_listens() {
	for (value, expected) in [
		(None, None),
		(Some("on"), Some(true)),
		(Some("off"), Some(false)),
		(Some("1"), None),
	] {
		let mut params = launch_params(&[("audioNightMode", value), ("audioHeadphoneSurround", Some("on"))]);
		let options = super::parameters::resume_parameters(&mut params, "client", Default::default())
			.unwrap()
			.options;
		assert_eq!(options.listening.night_mode, expected, "{value:?}");
		assert_eq!(options.listening.headphone_surround, Some(true));
		assert!(!options.sound_on_pc);
	}
}

#[test]
fn a_client_chooses_its_error_correction() {
	use crate::session::stream::video::transport::fec::FecChoice;
	for (value, expected) in [
		(None, Some(FecChoice::Host)),
		(Some("auto"), Some(FecChoice::Auto)),
		(Some("30"), Some(FecChoice::Fixed(30))),
		(Some("lots"), None),
	] {
		let mut params = launch_params(&[("rlFecPercentage", value), ("rlLtrAck", Some("1"))]);
		let options =
			super::parameters::resume_parameters(&mut params, "client", Default::default()).map(|r| r.options);
		assert_eq!(options.as_ref().ok().map(|options| options.fec), expected, "{value:?}");
		assert!(options.is_err() || options.is_ok_and(|options| options.acknowledges_frames));
	}
}

#[test]
fn a_client_names_its_controllers_and_the_pad_for_them() {
	let mut params = launch_params(&[
		("rlGamepad", Some("vhf_ds5")),
		("rlControllers", Some("0:1:3:0,1:2:255:0")),
	]);
	let options = super::parameters::resume_parameters(&mut params, "client", Default::default())
		.unwrap()
		.options;
	assert!(options.gamepad.is_some());
	assert_eq!(options.controllers.len(), 2);
	let mut params = launch_params(&[("rlGamepad", Some("auto")), ("rlControllers", Some("nonsense"))]);
	let options = super::parameters::resume_parameters(&mut params, "client", Default::default())
		.unwrap()
		.options;
	assert_eq!(options, Default::default());
}

#[test]
fn client_vrr_request_is_read_per_request() {
	for (value, expected) in [(None, false), (Some("0"), false), (Some("1"), true), (Some("2"), true)] {
		let mut params = launch_params(&[("clientVrrRequested", value)]);
		assert_eq!(
			super::parameters::client_vrr_requested(&mut params),
			Ok(expected),
			"{value:?}"
		);
		assert!(!params.contains_key("clientVrrRequested"), "consumed");
	}
	let mut params = launch_params(&[("clientVrrRequested", Some("true"))]);
	assert!(super::parameters::client_vrr_requested(&mut params).is_err());
}

#[test]
fn launch_metadata_parses_sunshine_values_and_defaults() {
	let mut params = launch_params(&[]);
	assert_eq!(launch_client_metadata(&mut params), LaunchMetadata::default());

	for (mask, expected) in [("3", 3), ("-1", -1), ("4294967295", -1), ("2147483648", i32::MIN)] {
		let mut params = launch_params(&[
			("gcmap", Some(mask)),
			("localAudioPlayMode", Some("1")),
			("sops", Some("2")),
			("surroundParams", Some("21101")),
			("uniqueid", Some("untrusted-name")),
		]);
		let metadata = launch_client_metadata(&mut params);
		assert_eq!(metadata.gcmap, expected);
		assert!(metadata.host_audio);
		assert!(metadata.enable_sops);
		assert_eq!(metadata.surround_params, "21101");
		assert!(metadata.client_name.is_empty());
		assert_eq!(params["uniqueid"], "untrusted-name");
		for name in ["gcmap", "localAudioPlayMode", "sops", "surroundParams"] {
			assert!(!params.contains_key(name), "{name}");
		}
	}
	let mut params = launch_params(&[("localAudioPlayMode", Some("0")), ("sops", Some("0"))]);
	assert_eq!(launch_client_metadata(&mut params), LaunchMetadata::default());
}

/// The application learns of it too, so a launch reads the value twice.
#[test]
fn a_client_hears_the_sound_on_the_pc_after_a_launch_and_a_resume() {
	use super::parameters::{LaunchRequest, resume_parameters};
	for (value, asked) in [(None, false), (Some("0"), false), (Some("1"), true)] {
		let mut params = launch_params(&[("localAudioPlayMode", value)]);
		let display = LaunchRequest::display(&mut params).unwrap();
		let launch = LaunchRequest::parse(&mut params, 1, display, false).unwrap();
		assert_eq!((launch.options.sound_on_pc, launch.metadata.host_audio), (asked, asked));
		let mut params = launch_params(&[("localAudioPlayMode", value)]);
		let resume = resume_parameters(&mut params, "client", Default::default()).unwrap();
		assert_eq!(resume.options.sound_on_pc, asked);
	}
}

/// Like Sunshine, an unreadable launch-only value falls back to its default
/// instead of refusing the launch. `surroundParams` reaches host commands, so
/// anything but its documented digit form is dropped.
#[test]
fn malformed_launch_metadata_falls_back_to_defaults() {
	for (name, value) in [
		("gcmap", "4294967296"),
		("gcmap", "-2147483649"),
		("gcmap", "invalid"),
		("localAudioPlayMode", "true"),
		("localAudioPlayMode", "-1"),
		("sops", "invalid"),
		("sops", "4294967296"),
		("surroundParams", "bad\0value"),
		("surroundParams", "$(touch /tmp/x)"),
		("surroundParams", "21101 extra"),
		("surroundParams", "12345678901234567"),
	] {
		let mut params = launch_params(&[(name, Some(value))]);
		assert_eq!(
			launch_client_metadata(&mut params),
			LaunchMetadata::default(),
			"{name}={value:?}"
		);
		assert!(!params.contains_key(name), "{name}");
	}
	let mut params = launch_params(&[("surroundParams", Some("8800123456"))]);
	assert_eq!(launch_client_metadata(&mut params).surround_params, "8800123456");
}

/// A launch with unreadable launch-only metadata goes ahead like any other:
/// it is refused only for the reasons it was refused before (here: no such
/// application), never because of these values.
#[tokio::test]
async fn malformed_launch_metadata_does_not_refuse_the_launch() {
	let fixture = fixture(true, WebLimits::default());
	let server = &fixture.server;
	let peer: SocketAddr = REMOTE.parse().unwrap();
	server.session_manager.authorize_client_for_test(peer.ip()).await;
	let params = launch_params(&[
		("gcmap", Some("invalid")),
		("localAudioPlayMode", Some("true")),
		("sops", Some("invalid")),
		("surroundParams", Some("bad\0value")),
		("appid", Some("987654")),
		("corever", Some("1")),
	]);
	let launch = body_text(server.launch(params, None, peer, "client", Default::default()).await).await;
	assert!(!launch.contains("Invalid launch request"), "{launch}");
	assert!(launch.contains("find application"), "{launch}");
}

#[tokio::test]
async fn launch_client_name_is_bound_to_the_authenticated_certificate() {
	let fixture = fixture(true, WebLimits::default());
	let state = fixture.client_manager.persistent_state();
	// Two clients may share a legacy ID; the certificate, not that ID,
	// determines which operator label may be exported.
	state
		.pair_with_label("same-id".into(), "cert-A".into(), Some("Living room".into()))
		.unwrap();
	state
		.pair_with_label("same-id".into(), "cert-B".into(), Some("Phone".into()))
		.unwrap();
	state.pair("same-id".into(), "cert-C".into()).unwrap();
	let server = &fixture.server;
	assert_eq!(server.launch_client_name("cert-A"), "Living room");
	assert_eq!(server.launch_client_name("cert-B"), "Phone");
	assert_eq!(server.launch_client_name("cert-C"), "");
	assert_eq!(server.launch_client_name("same-id"), "");
	state.revoke("cert-A").unwrap();
	assert_eq!(server.launch_client_name("cert-A"), "");
	assert_eq!(server.launch_client_name("cert-B"), "Phone");
}

/// CFG-001/SEC-004: launch and resume reject malformed keys and numeric
/// domains at the authenticated boundary, before the session manager creates,
/// rekeys or re-authorizes anything.
#[tokio::test]
async fn malformed_launch_and_resume_values_change_nothing() {
	let fixture = fixture(true, WebLimits::default());
	let server = &fixture.server;
	let peer: SocketAddr = "192.168.1.50:50000".parse().unwrap();
	let grant = server.session_manager.authorize_client_for_test(peer.ip()).await;

	let malformed: [(&str, Option<&str>); 18] = [
		("rikey", None),
		("rikeyid", None),
		("rikey", Some("")),
		("rikey", Some("00112233445566778899aabbccddee")),
		("rikey", Some("00112233445566778899aabbccddeeff00")),
		("rikey", Some("00112233445566778899aabbccddeeg")),
		("rikey", Some("zz112233445566778899aabbccddeeff")),
		("rikeyid", Some("4294967296")),
		("rikeyid", Some("-2147483649")),
		("rikeyid", Some("-9223372036854775808")),
		("rikeyid", Some("one")),
		("mode", Some("3840x2160x0")),
		("mode", Some("0x2160x120")),
		("mode", Some("16385x2160x120")),
		("mode", Some("3840x2160")),
		("surroundAudioInfo", Some("196611")),
		("hdrMode", Some("yes")),
		("clientVrrRequested", Some("yes")),
	];
	for (name, value) in malformed {
		let launch = body_text(
			server
				.launch(
					launch_params(&[(name, value)]),
					None,
					peer,
					"client",
					Default::default(),
				)
				.await,
		)
		.await;
		assert!(launch.contains("status_code=\"400\""), "{name}={value:?}: {launch}");
		assert!(
			!launch.contains("application"),
			"{name}={value:?} reached application lookup: {launch}"
		);
		let resume = body_text(
			server
				.resume(
					launch_params(&[(name, value)]),
					None,
					peer,
					"client",
					Default::default(),
				)
				.await,
		)
		.await;
		if name != "appid" {
			assert!(resume.contains("status_code=\"400\""), "{name}={value:?}: {resume}");
			assert!(
				!resume.contains("Failed to update session keys") && !resume.contains(NOTHING_TO_RESUME),
				"{name}={value:?}: {resume}"
			);
		}
		// Key bytes are never echoed.
		assert!(!launch.contains("8899aabb") && !resume.contains("8899aabb"));
	}

	// Valid high-end values, including the most negative key ID, pass validation
	// and only fail later for lack of an application / an active session.
	for (name, value) in [
		("rikeyid", Some("-2147483648")),
		("rikeyid", Some("4294967295")),
		("mode", Some("7680x4320x240")),
		// Fractional refresh as Nightjar (decimal) and Artemis (millihertz) send it.
		("mode", Some("3840x2160x59.94")),
		("mode", Some("3840x2160x119880")),
		("clientVrrRequested", Some("1")),
		("clientVrrRequested", Some("0")),
	] {
		let launch = body_text(
			server
				.launch(
					launch_params(&[(name, value)]),
					None,
					peer,
					"client",
					Default::default(),
				)
				.await,
		)
		.await;
		assert!(launch.contains("find application"), "{launch}");
		let resume = body_text(
			server
				.resume(
					launch_params(&[(name, value)]),
					None,
					peer,
					"client",
					Default::default(),
				)
				.await,
		)
		.await;
		assert!(resume.contains(NOTHING_TO_RESUME), "{resume}");
	}

	assert!(server.session_manager.get_session_context().await.is_none());
	assert_eq!(
		server.session_manager.authorize_stream(peer.ip()).await,
		Some(grant),
		"rejected requests did not rotate the authorization generation"
	);
}

/// Administrative revocation survives restart; another client's
/// certificate continues to authorize requests on existing TLS connections.
#[tokio::test]
async fn authorized_revocation_survives_restart_and_blocks_https() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	client_manager
		.persistent_state()
		.pair("A".into(), "cert-A".into())
		.unwrap();
	client_manager
		.persistent_state()
		.pair("B".into(), "cert-B".into())
		.unwrap();
	let uuid = client_manager.persistent_state().get_uuid().unwrap();
	let revoke = || client_manager.revoke_and_stop_session(&server.session_manager, "cert-A");
	revoke().await.unwrap();
	let restarted = crate::state::PersistentState::load(_directory.path().join("state.toml")).unwrap();
	assert_eq!(restarted.get_uuid().unwrap(), uuid);
	assert!(!restarted.has_paired_cert("cert-A".into()).unwrap());
	assert!(restarted.has_paired_cert("cert-B".into()).unwrap());
	assert!(
		server
			.verify_paired_client(
				&Some("cert-A".into()),
				REMOTE.parse::<std::net::SocketAddr>().unwrap().ip()
			)
			.is_err()
	);
	assert!(
		server
			.verify_paired_client(
				&Some("cert-B".into()),
				REMOTE.parse::<std::net::SocketAddr>().unwrap().ip()
			)
			.is_ok()
	);
	assert_eq!(
		revoke().await,
		Err(RevokeError::NotRevoked),
		"absent credentials must not report revocation success"
	);
}

#[tokio::test]
async fn disconnect_cleans_unapproved_request() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::new("disconnected", "1234");
	let waiting = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	waiting.abort();
	let _ = waiting.await;
	let deadline = Instant::now() + Duration::from_secs(2);
	while client_manager.pending_approval(&client.unique_id).is_some() {
		assert!(Instant::now() < deadline, "disconnected pairing was retained");
		tokio::task::yield_now().await;
	}
}

async fn credential_request(address: SocketAddr, client: &PairingClient, path: &str) -> u16 {
	let connector = tls_client_with_identity(Some(client));
	let (_, response) = tls_request(address, &connector, path).await;
	response[9..12].parse().unwrap()
}

#[tokio::test]
async fn revocation_blocks_keep_alive_and_full_tls_reconnects() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let address = serve_https(&server).await;
	let client = PairingClient::new("client", "1234");
	let fingerprint = client.fingerprint();
	let state = client_manager.persistent_state();

	for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
		state.pair(client.unique_id.clone(), fingerprint.clone()).unwrap();
		// Reuse the same connector and TLS session cache across requests.
		let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config(Some(&client), &[version])));
		for _ in 0..2 {
			let (kind, response) = tls_request(address, &connector, "/applist").await;
			assert_eq!(kind, rustls::HandshakeKind::Full);
			assert!(response.starts_with("HTTP/1.1 200"), "{response}");
		}

		let mut stream = connect_tls(address, &connector).await.unwrap();
		let request = b"GET /serverinfo HTTP/1.1\r\nHost: localhost\r\n\r\n";
		stream.write_all(request).await.unwrap();
		let mut response = Vec::new();
		let mut buffer = [0; 4096];
		while !response.ends_with(b"</root>") {
			let len = stream.read(&mut buffer).await.unwrap();
			assert_ne!(len, 0);
			response.extend_from_slice(&buffer[..len]);
		}
		assert_eq!(xml_value(std::str::from_utf8(&response).unwrap(), "PairStatus"), "1");

		client_manager
			.revoke_and_stop_session(&server.session_manager, &fingerprint)
			.await
			.unwrap();
		stream.write_all(get("/applist", "localhost").as_bytes()).await.unwrap();
		response.clear();
		stream.read_to_end(&mut response).await.unwrap();
		assert!(response.starts_with(b"HTTP/1.1 401"));
		let (kind, response) = tls_request(address, &connector, "/applist").await;
		assert_eq!(kind, rustls::HandshakeKind::Full);
		assert!(response.starts_with("HTTP/1.1 401"), "{response}");
	}
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn tls_self_revocation_ignores_other_client_id_and_survives_restart() {
	let Fixture {
		mut server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let a = PairingClient::new("A", "1234");
	let b = PairingClient::new("B", "1234");
	client_manager
		.persistent_state()
		.pair(a.unique_id.clone(), a.fingerprint())
		.unwrap();
	client_manager
		.persistent_state()
		.pair(b.unique_id.clone(), b.fingerprint())
		.unwrap();
	let address = serve_https(&server).await;
	assert_eq!(credential_request(address, &a, "/applist").await, 200);
	assert_eq!(credential_request(address, &a, "/unpair?uniqueid=B").await, 200);
	assert_eq!(credential_request(address, &a, "/launch").await, 401);
	assert_eq!(credential_request(address, &b, "/applist").await, 200);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
	server.shutdown.wait_shutdown_complete().await;
	server.client_manager = client_manager.restarted(_directory.path().join("state.toml"));
	server.shutdown = ShutdownManager::new();
	server.session_manager = SessionManager::for_test(server.shutdown.clone());
	let address = serve_https(&server).await;
	assert_eq!(credential_request(address, &a, "/launch").await, 401);
	assert_eq!(credential_request(address, &a, "/unpair?uniqueid=B").await, 401);
	assert_eq!(credential_request(address, &b, "/applist").await, 200);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

#[tokio::test]
async fn failed_pairing_persistence_never_authorizes_and_cleans_pending() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	client_manager.persistent_state().save().unwrap();
	let client = PairingClient::new("d6fbb8e9-35b8-4c82-9f2d-ea68c2ef8d12", "1234");
	let waiting = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	let token = shown_token(&client_manager, &client.unique_id);
	client_manager
		.register_pin(&client.unique_id, &client.pin, &token)
		.unwrap();
	assert_eq!(waiting.await.unwrap().0, 200);
	crate::durable::fail_next("rename", libc::ENOSPC);
	assert!(!client.complete(&server).await);
	assert!(client_manager.pending_approval(&client.unique_id).is_none());
	assert!(!client_manager.is_cert_paired(&client.fingerprint()).unwrap());
	let restarted = client_manager.restarted(_directory.path().join("state.toml"));
	assert!(!restarted.is_cert_paired(&client.fingerprint()).unwrap());
	assert!(!restarted.is_paired(client.unique_id).unwrap());
}

#[tokio::test]
async fn approved_protocol_failure_cleans_transaction() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let client = PairingClient::new("malformed-pairing", "1234");
	let waiting = client.request_server_cert(&server);
	client.wait_pending(&client_manager).await;
	let token = shown_token(&client_manager, &client.unique_id);
	client_manager
		.register_pin(&client.unique_id, &client.pin, &token)
		.unwrap();
	assert_eq!(waiting.await.unwrap().0, 200);
	let (status, _) = http(
		&server,
		REMOTE,
		get(
			"/pair?uniqueid=malformed-pairing&clientchallenge=nothex",
			"192.168.1.10:47989",
		),
	)
	.await;
	assert_eq!(status, 400);
	assert!(client_manager.pending_approval(&client.unique_id).is_none());
}

#[tokio::test]
async fn revocation_drains_in_flight_session_authorization() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	client_manager
		.persistent_state()
		.pair("A".into(), "cert-A".into())
		.unwrap();
	let in_flight = client_manager.authorization_gate.read().await;
	let revoking = tokio::spawn({
		let (clients, sessions) = (client_manager.clone(), server.session_manager.clone());
		async move { clients.revoke_and_stop_session(&sessions, "cert-A").await }
	});
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert!(!revoking.is_finished());
	assert!(client_manager.is_cert_paired("cert-A").unwrap());
	drop(in_flight);
	revoking.await.unwrap().unwrap();
	assert!(!client_manager.is_cert_paired("cert-A").unwrap());
}

/// A paired client sends the head of a POST to the native API and not its body. That may hold up
/// neither its revocation nor what other devices ask for, and what it sends afterwards is refused.
#[tokio::test(start_paused = true)]
async fn an_unfinished_post_holds_up_no_revocation() {
	const SOON: Duration = Duration::from_secs(1);
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let state = client_manager.persistent_state();
	state.pair("A".into(), "cert-A".into()).unwrap();
	state.pair("B".into(), "cert-B".into()).unwrap();
	let as_client = |fingerprint: &str| Caller {
		fingerprint: Some(fingerprint.into()),
		..caller(REMOTE.parse().unwrap(), None, true)
	};
	let stall = async || {
		let (mut client, serving) = tokio::io::duplex(64 * 1024);
		let (server, caller) = (server.clone(), as_client("cert-A"));
		tokio::spawn(async move {
			let activity = crate::ingress::ConnectionActivity::untracked();
			server.serve_http(TokioIo::new(serving), caller, activity).await;
		});
		let head = b"POST /api/native/v1/session/end HTTP/1.1\r\nHost: pc\r\nContent-Length: 2\r\n\r\n";
		client.write_all(head).await.unwrap();
		tokio::time::sleep(Duration::from_millis(10)).await;
		client
	};
	let answer = async |mut client: tokio::io::DuplexStream| {
		let mut answer = vec![0; 4096];
		let read = client.read(&mut answer).await.unwrap();
		String::from_utf8(answer[..read].to_vec()).unwrap()
	};

	// Without the body, the request ends at the deadline.
	let sent = tokio::time::Instant::now();
	let unfinished = answer(stall().await).await;
	assert!(unfinished.starts_with("HTTP/1.1 400"), "{unfinished}");
	assert_eq!(
		sent.elapsed().as_secs(),
		WebLimits::default().header_read_timeout.as_secs()
	);

	let mut stalled = stall().await;
	let revoked = client_manager.revoke_and_stop_session(&server.session_manager, "cert-A");
	let revoked = tokio::time::timeout(SOON, revoked).await;
	assert!(matches!(revoked, Ok(Ok(()))), "the revocation waits for the body");
	assert!(!client_manager.is_cert_paired("cert-A").unwrap());
	let cancel = exchange(&server, as_client("cert-B"), get("/cancel", "pc"));
	let cancelled = tokio::time::timeout(SOON, cancel)
		.await
		.expect("the other device waits");
	assert!(cancelled.starts_with("HTTP/1.1 200"), "{cancelled}");

	stalled.write_all(b"{}").await.unwrap();
	let late = answer(stalled).await;
	assert!(
		late.starts_with("HTTP/1.1 403") && late.contains("not_paired"),
		"{late}"
	);
}

/// Batch 1.5: a catalog refresh while a session streams changes what
/// clients are offered, but never the session: no stop, no new epoch, no
/// re-authorization, no change of the launched command or reported game,
/// even when the running game disappears from the catalog.
#[tokio::test]
async fn catalog_refresh_during_an_active_stream_leaves_it_untouched() {
	use crate::app_scanner::{CatalogSnapshot, Library, legacy_id};
	use crate::session::application::ApplicationConfig;
	use crate::session::stream::audio::AudioChannels;

	let application = |title: &str| ApplicationConfig {
		title: title.into(),
		command: vec![format!("/usr/bin/{}", title.to_lowercase().replace(' ', "-"))],
		..Default::default()
	};
	let (library, publish) = Library::for_test(&[application("Steam"), application("Portal 2")]);
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = library;
	let server = &fixture.server;

	// Launch "Portal 2" the way `/launch` does: from the catalog entry.
	let catalog = server.library.catalog();
	let entry = catalog.find(legacy_id("Portal 2")).unwrap().clone();
	let client: IpAddr = "127.0.0.1".parse().unwrap();
	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: entry.application.clone(),
			application_id: entry.id,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: client,
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([7; 16]),
				crate::session::RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let grant = server.session_manager.authorize_client_for_test(client).await;
	let before = server.session_manager.session_view().await.unwrap();
	let mut status = server.session_manager.subscribe_status();
	status.borrow_and_update();

	// The refresh: the running game is uninstalled, another one appears.
	for generation in 1..=3 {
		publish.send_modify(|view| {
			let catalog = CatalogSnapshot::new(
				generation,
				CatalogSnapshot::from_applications(&[application("Steam"), application("Half-Life")])
					.entries()
					.to_vec(),
			);
			Arc::make_mut(view).catalog = Arc::new(catalog);
		});
	}

	let list = body_text(server.app_list("client").await).await;
	assert!(list.contains("<AppTitle>Half-Life</AppTitle>"), "{list}");
	assert!(!list.contains("Portal 2"), "{list}");

	let after = server.session_manager.session_view().await.unwrap();
	assert_eq!(after.epoch, before.epoch);
	assert_eq!(after.application_title, "Portal 2");
	assert_eq!(after.application_id, entry.id);
	assert_eq!(
		(after.resolution, after.refresh_rate),
		(before.resolution, before.refresh_rate)
	);
	assert_eq!(server.session_manager.authorize_stream(client).await, Some(grant));
	assert!(!status.has_changed().unwrap(), "no lifecycle transition");

	// Clients are still told the game they launched is running.
	let peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();
	let info = body_text(server.server_info(&caller(peer, None, false), Default::default()).await).await;
	assert!(
		info.contains(&format!("<currentgame>{}</currentgame>", entry.id)),
		"{info}"
	);
	assert!(info.contains("MOONSHINE_SERVER_BUSY"), "{info}");
	// Pair status comes from a paired client certificate, never from the
	// shared `uniqueid` Moonlight clients send.
	assert!(info.contains("<PairStatus>0</PairStatus>"), "{info}");

	server.session_manager.stop_session().await.unwrap();
}

/// Client features gated on `/serverinfo` are advertised without pairing, and
/// the fields of the retired clients are gone.
#[tokio::test]
async fn serverinfo_advertises_client_feature_versions() {
	let Fixture { server, .. } = fixture(true, WebLimits::default());
	let (status, body) = http(&server, REMOTE, get("/serverinfo", "192.168.1.10")).await;
	assert_eq!(status, 200);
	for gone in [
		"PyroshineAppSources",
		"PyroshineConditionalCancel",
		"PyroshineGameState",
	] {
		assert!(!body.contains(gone), "{gone} in {body}");
	}
	// Nightjar sends controller identities only to a host that lists this.
	assert_eq!(xml_value(&body, "ControllerIdentityVersion"), "1");
	// Version 3 lets its automatic mouse mode follow the application's pointer.
	assert_eq!(xml_value(&body, "CursorShapeVersion"), "3");
	assert_eq!(xml_value(&body, "QuickSuspendVersion"), "1");
	// AES-128-GCM, ChaCha20-Poly1305 and authenticated audio.
	assert_eq!(xml_value(&body, "SessionCiphers"), "7");
	// Off by default: Nightjar then does not ask for it.
	assert!(!body.contains("LaunchCurtainVersion"), "{body}");
	assert!(!body.contains("KeyboardLayoutVersion"), "{body}");
	let mut config = crate::config::Config::default();
	config.stream.launch_curtain = true;
	config.compositor.keyboard.layout = "client".into();
	assert!(
		crate::extensions::serverinfo_fields((&config).into()).ends_with(
			"<LaunchCurtainVersion>1</LaunchCurtainVersion><KeyboardLayoutVersion>1</KeyboardLayoutVersion>"
		)
	);
	assert_eq!(xml_value(&body, "PenBarrelRollVersion"), "1");
	// Served, but only to a paired client: this one is not.
	assert_eq!(xml_value(&body, "NativeApiVersion"), "0");
	assert_eq!(xml_value(&body, "HostPlatform"), "linux");
	assert_eq!(xml_value(&body, "ControllerPreparation"), "1");
	assert_eq!(xml_value(&body, "GamepadOverrideVersion"), "1");
	// And asks for these in its statistics overlay.
	assert_eq!(xml_value(&body, "HardwareMetricsVersion"), "1");
	assert_eq!(xml_value(&body, "PipelineRatesVersion"), "1");
	// Every session is a virtual display; Nightjar then offers host VRR.
	assert_eq!(xml_value(&body, "VirtualDisplayCapable"), "1");
	assert_eq!(xml_value(&body, "VirtualDisplayDriverReady"), "1");
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// `currentgame` says which game runs; the session view (the dashboard) adds
/// what Steam reports about it, and only while a Steam game's session is live.
#[tokio::test]
async fn session_view_reports_steam_game_state_with_the_running_game() {
	use crate::session::steam_game::{SteamGame, SteamGameState};
	let Fixture { server, .. } = fixture(true, WebLimits::default());
	assert!(server.session_manager.session_view().await.is_none());

	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: crate::session::application::ApplicationConfig {
				title: "Valheim".into(),
				command: vec!["/usr/bin/steam".into(), "steam://rungameid/892970".into()],
				..Default::default()
			},
			application_id: 77,
			launch_metadata: Default::default(),
			resolution: (1280, 800),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: "127.0.0.1".parse().unwrap(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([7; 16]),
				crate::session::RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let (_, unknown) = http(&server, REMOTE, get("/serverinfo", "192.168.1.10")).await;
	assert_eq!(xml_value(&unknown, "currentgame"), "77");
	assert!(
		server
			.session_manager
			.session_view()
			.await
			.unwrap()
			.steam_game
			.is_none()
	);

	let steam = server.session_manager.report_steam_game_for_test().await;
	for (state, text) in [
		(SteamGameState::Updating, "updating"),
		(SteamGameState::Running, "running"),
	] {
		steam.send_replace(Some(SteamGame {
			app_id: 892970,
			state,
			since: std::time::SystemTime::UNIX_EPOCH,
		}));
		let view = server.session_manager.session_view().await.unwrap();
		assert_eq!(view.steam_game.unwrap().state.as_str(), text);
	}
	assert_eq!(
		server
			.session_manager
			.session_view()
			.await
			.unwrap()
			.steam_game
			.unwrap()
			.state,
		SteamGameState::Running
	);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// `/bitrate` (the Vibepollo/Foundation Sunshine runtime call) is a paired,
/// HTTPS-only request that changes nothing unless the caller holds the live
/// stream; refusals keep the `<bitrate>0</bitrate>` element clients read.
#[tokio::test]
async fn live_bitrate_requires_a_paired_caller_and_its_own_stream() {
	use crate::session::stream::audio::AudioChannels;

	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let (status, _) = http(&server, REMOTE, get("/bitrate?bitrate=20000", "192.168.1.10")).await;
	assert_eq!(status, 404, "not served over plain HTTP");

	let paired = PairingClient::new("A", "1234");
	client_manager
		.persistent_state()
		.pair(paired.unique_id.clone(), paired.fingerprint())
		.unwrap();
	let address = serve_https(&server).await;
	assert_eq!(
		credential_request(address, &PairingClient::new("B", "1234"), "/bitrate?bitrate=20000").await,
		401
	);
	assert_eq!(
		credential_request(address, &paired, "/bitrate?bitrate=20000").await,
		200
	);

	let client: SocketAddr = "192.168.1.50:50000".parse().unwrap();
	let owner = paired.fingerprint();
	let reply = |params: &[(&str, &str)], client: &str| {
		let params = params
			.iter()
			.map(|(name, value)| (name.to_string(), value.to_string()))
			.collect();
		let server = server.clone();
		let client = client.to_string();
		async move { body_text(server.set_live_bitrate(params, &client).await).await }
	};
	for params in [
		&[][..],
		&[("bitrate", "0")][..],
		&[("bitrate", "-1")][..],
		&[("bitrate", "20 Mbps")][..],
		&[("bitrate", "4294968")][..],
	] {
		let body = reply(params, &owner).await;
		assert!(body.contains("status_code=\"400\""), "{params:?}: {body}");
		assert_eq!(xml_value(&body, "bitrate"), "0");
	}

	let idle = reply(&[("bitrate", "20000")], &owner).await;
	assert!(idle.contains("status_code=\"404\""), "{idle}");
	assert_eq!(xml_value(&idle, "bitrate"), "0");

	// A launched session without running video, and a paired client that does
	// not own the session, are both "no stream for this client".
	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: Default::default(),
			application_id: 1,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: client.ip(),
			client_identity: Some(owner.clone()),
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([7; 16]),
				crate::session::RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let grant = server.session_manager.authorize_client_for_test(client.ip()).await;
	for caller in [owner.as_str(), "another-client"] {
		let body = reply(&[("bitrate", "4294967")], caller).await;
		assert!(body.contains("status_code=\"404\""), "{caller}: {body}");
		assert_eq!(xml_value(&body, "bitrate"), "0");
	}
	assert_eq!(
		server.session_manager.authorize_stream(client.ip()).await,
		Some(grant),
		"a bitrate request never rotates the authorization"
	);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// A client limited to its own sessions gets 403 for everything that would end,
/// replace or take over another client's, including by unpairing itself, while
/// the session's owner and an unrestricted client keep their full use of it.
#[tokio::test]
async fn permissions_protect_another_clients_session() {
	use crate::app_scanner::{Library, legacy_id};
	use crate::session::application::ApplicationConfig;
	use moonshine_management::dto::ClientPermissions;

	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[ApplicationConfig {
		title: "Steam".into(),
		command: vec!["/usr/bin/steam".into()],
		..Default::default()
	}]);
	let server = &fixture.server;
	let trust = fixture.client_manager.persistent_state();
	for client in ["owner", "restricted", "trusted"] {
		trust.pair(client.into(), client.into()).unwrap();
	}
	let peer: SocketAddr = REMOTE.parse().unwrap();
	let request = |client: &str, path: &'static str, params: &[(&str, Option<&str>)]| {
		let caller = Caller {
			fingerprint: Some(client.to_string()),
			..caller(peer, None, true)
		};
		let params = launch_params(params);
		async move { body_text(server.serve_paired(path, params, &caller, Default::default()).await).await }
	};
	let running = || async { server.session_manager.session_view().await.is_some() };
	let run = || async {
		let mut context = session_context(peer.ip());
		context.client_identity = Some("owner".into());
		server.session_manager.reporting_session_for_test(context).await
	};
	let steam = legacy_id("Steam").to_string();
	let permissions = |change: fn(&mut ClientPermissions)| {
		let mut permissions = ClientPermissions::ALL;
		change(&mut permissions);
		permissions
	};
	let set = |client: &'static str, permissions| {
		fixture
			.client_manager
			.set_permissions(&server.session_manager, client, permissions)
	};
	set("restricted", permissions(|p| p.other_sessions = false))
		.await
		.unwrap();

	let _foreground = run().await;
	for (path, params) in [
		("/cancel", &[][..]),
		("/resume", &[][..]),
		("/launch", &[("appid", Some(steam.as_str()))][..]),
	] {
		let refused = request("restricted", path, params).await;
		assert!(
			refused.contains("status_code=\"403\"") && refused.contains("Another device is using this PC"),
			"{path}: {refused}"
		);
		assert!(running().await, "{path}");
	}
	let unpaired = request("restricted", "/unpair", &[]).await;
	assert!(unpaired.contains("status_code=\"200\""), "{unpaired}");
	assert!(!fixture.client_manager.is_cert_paired("restricted").unwrap());
	assert!(
		running().await,
		"unpairing itself leaves the other client's session alone"
	);

	// An unrestricted client is asked before it replaces the application, and
	// may end the session.
	let prompt = request("trusted", "/launch", &[("appid", Some(&steam))]).await;
	assert!(prompt.contains("status_code=\"410\""), "{prompt}");
	assert!(request("trusted", "/cancel", &[]).await.contains("<cancel>1</cancel>"));
	assert!(!running().await);

	// The owner needs no permission for its own session, only for launching.
	set("owner", ClientPermissions::NONE).await.unwrap();
	let _foreground = run().await;
	assert!(request("owner", "/cancel", &[]).await.contains("<cancel>1</cancel>"));
	assert!(!running().await);
	let refused = request("owner", "/launch", &[("appid", Some(&steam))]).await;
	assert!(
		refused.contains("status_code=\"403\"") && refused.contains("may not start applications"),
		"{refused}"
	);

	// Unpairing the owner still ends its session.
	let _foreground = run().await;
	request("owner", "/unpair", &[]).await;
	assert!(!running().await);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// Hardware readings go to the device that streams, and nobody else.
#[tokio::test]
async fn hardware_metrics_need_the_callers_own_stream() {
	let fixture = fixture(true, WebLimits::default());
	let server = &fixture.server;
	let (status, _) = http(server, REMOTE, get("/api/hardware-metrics", "192.168.1.10")).await;
	assert_eq!(status, 404, "not served over plain HTTP");

	let trust = fixture.client_manager.persistent_state();
	for client in ["owner", "other"] {
		trust.pair(client.into(), client.into()).unwrap();
	}
	let peer: SocketAddr = REMOTE.parse().unwrap();
	let read = |client: &'static str| async move {
		let caller = Caller {
			fingerprint: Some(client.to_string()),
			..caller(peer, None, true)
		};
		let response = server
			.serve_paired("/api/hardware-metrics", Default::default(), &caller, Default::default())
			.await;
		assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
		assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
		let status = response.status().as_u16();
		let body: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
		(status, body)
	};
	assert_eq!(read("owner").await.0, 409, "no session");

	let mut context = session_context(peer.ip());
	context.client_identity = Some("owner".into());
	let _foreground = server.session_manager.reporting_session_for_test(context).await;
	let (status, body) = read("owner").await;
	assert_eq!(
		(status, body["error"].as_str()),
		(409, Some("An active video stream is required"))
	);

	server
		.session_manager
		.negotiated_for_test("/nonexistent/renderD128".into())
		.await;
	let (status, body) = read("owner").await;
	assert_eq!(status, 200);
	assert_eq!((&body["version"], &body["interval_ms"]), (&1.into(), &1000.into()));
	assert!(body["cpu"].is_object() && body["gpus"].is_array(), "{body}");
	assert_eq!(read("other").await.0, 409, "another device's stream");
	let stranger = Caller {
		fingerprint: Some("stranger".into()),
		..caller(peer, None, true)
	};
	let refused = server
		.serve_paired(
			"/api/hardware-metrics",
			Default::default(),
			&stranger,
			Default::default(),
		)
		.await;
	assert_eq!(refused.status(), 401);
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// Vibepollo's replacement protocol: `/launch` of another application while
/// one runs is answered with the exact prompt Nightjar matches, and nothing
/// stops until the same client repeats the same request for the same session.
#[test]
fn launch_replacement_needs_a_matching_repeat_within_the_window() {
	let start = Instant::now();
	let mut confirmations = ReplacementConfirmations::default();
	assert!(!confirmations.arm_or_confirm("a", SessionEpoch::new(1), 10, start));
	// Another client, application or session does not confirm it.
	assert!(!confirmations.arm_or_confirm("b", SessionEpoch::new(1), 10, start));
	assert!(
		!confirmations.arm_or_confirm("a", SessionEpoch::new(1), 11, start),
		"re-armed for 11"
	);
	assert!(
		!confirmations.arm_or_confirm("a", SessionEpoch::new(2), 11, start),
		"re-armed for session 2"
	);
	assert!(confirmations.arm_or_confirm("a", SessionEpoch::new(2), 11, start + Duration::from_secs(59)));
	// Consumed: a third request prompts again.
	assert!(!confirmations.arm_or_confirm("a", SessionEpoch::new(2), 11, start + Duration::from_secs(59)));
	// Expired: a repeat at the window's end prompts again.
	assert!(!confirmations.arm_or_confirm("c", SessionEpoch::new(1), 10, start));
	assert!(!confirmations.arm_or_confirm("c", SessionEpoch::new(1), 10, start + REPLACEMENT_CONFIRMATION_WINDOW));
	assert_eq!(
		REPLACEMENT_CONFIRMATION,
		"An app is already running. Launch this app again within 60 seconds to confirm that you want to close it."
	);
}

#[tokio::test]
async fn launch_of_another_application_asks_for_confirmation_first() {
	use crate::app_scanner::{Library, legacy_id};
	use crate::session::application::ApplicationConfig;
	use crate::session::stream::audio::AudioChannels;

	let application = |title: &str| ApplicationConfig {
		title: title.into(),
		command: vec![format!("/usr/bin/{}", title.to_lowercase().replace(' ', "-"))],
		..Default::default()
	};
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[application("Steam"), application("Portal 2")]);
	fixture
		.client_manager
		.persistent_state()
		.add_paired_cert("a".into())
		.unwrap();
	let server = &fixture.server;
	let entry = server.library.catalog().find(legacy_id("Portal 2")).unwrap().clone();
	let peer: SocketAddr = "192.168.1.50:50000".parse().unwrap();
	let _foreground = server
		.session_manager
		.reporting_session_for_test(SessionContext {
			application: entry.application.clone(),
			application_id: entry.id,
			launch_metadata: Default::default(),
			resolution: (1920, 1080),
			refresh_rate: 60,
			hdr: false,
			hdr_mode: None,
			output_luminance: None,
			audio_channels: AudioChannels::Stereo,
			audio_channel_mask: 3,
			client_ip: peer.ip(),
			client_identity: None,
			options: Default::default(),
			browser: None,
			keys: SessionKeys::Keys(SessionKeyData::new(
				crate::session::RemoteInputKey::from_bytes([7; 16]),
				crate::session::RemoteInputKeyId::new(1),
			)),
		})
		.await;
	let before = server.session_manager.session_view().await.unwrap();
	let steam = legacy_id("Steam").to_string();
	let portal = entry.id.to_string();

	let prompt = body_text(
		server
			.launch(
				launch_params(&[("appid", Some(&steam))]),
				None,
				peer,
				"a",
				Default::default(),
			)
			.await,
	)
	.await;
	assert!(prompt.contains("status_code=\"410\""), "{prompt}");
	assert!(prompt.contains(REPLACEMENT_CONFIRMATION), "{prompt}");

	// The running application itself keeps the previous answer.
	let same = body_text(
		server
			.launch(
				launch_params(&[("appid", Some(&portal))]),
				None,
				peer,
				"a",
				Default::default(),
			)
			.await,
	)
	.await;
	assert!(
		!same.contains("status_code=\"410\"") && !same.contains("status_code=\"200\""),
		"{same}"
	);

	let after = server.session_manager.session_view().await.unwrap();
	assert_eq!(
		(after.epoch, after.application_id),
		(before.epoch, before.application_id)
	);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// The operator's settings for one client reach its launch and resume, and no
/// other client's.
#[tokio::test]
async fn a_clients_settings_travel_with_its_request() {
	use moonshine_management::dto::{ClientFrameLimit, ClientSettings};
	let fixture = fixture(true, WebLimits::default());
	let clients = &fixture.server.client_manager;
	for client in ["a", "b"] {
		clients.persistent_state().add_paired_cert(client.into()).unwrap();
	}
	let settings = ClientSettings {
		max_bitrate_kbps: Some(20_000),
		frame_limit: Some(ClientFrameLimit::Fps(60)),
		..Default::default()
	};
	clients.set_settings("a", &settings).unwrap();
	let granted = |client| {
		fixture
			.server
			.grant_options(Default::default(), client, Some(1))
			.settings
	};
	assert_eq!(granted("a"), settings);
	assert_eq!(granted("b"), ClientSettings::default());
	fixture
		.server
		.shutdown
		.trigger_shutdown(ShutdownReason::AppQuit)
		.unwrap();
}

/// A client's Steam profile is for Steam only, and comes after the application's
/// own. A game that runs keeps its account, which another client is told.
#[tokio::test]
async fn a_client_can_have_a_steam_of_its_own() {
	use crate::session::application::ApplicationConfig;
	let mut fixture = fixture(true, WebLimits::default());
	let application = |title: &str, command: &[&str], profile: Option<&str>| ApplicationConfig {
		title: title.into(),
		command: command.iter().map(|part| part.to_string()).collect(),
		profile: profile.map(str::to_owned),
		..Default::default()
	};
	let game = application("Portal 2", &["/usr/bin/steam", "steam://rungameid/620"], None);
	let own = application("Family", &["/usr/bin/steam"], Some("family"));
	let other = application("Browser", &["/usr/bin/firefox"], None);
	let desktop = ApplicationConfig {
		title: "Desktop".into(),
		mode: crate::session::application::SessionMode::Desktop,
		..game.clone()
	};
	let applications = [game.clone(), own.clone(), other.clone(), desktop.clone()];
	fixture.server.library = crate::app_scanner::Library::fixed(&applications);
	let server = &fixture.server;
	let clients = &server.client_manager;
	for client in ["a", "b"] {
		clients.persistent_state().add_paired_cert(client.into()).unwrap();
	}
	let settings = moonshine_management::dto::ClientSettings {
		profile_choices: vec!["alice".into(), moonshine_management::dto::HOST_PROFILE.into()],
		..Default::default()
	};
	clients.set_settings("a", &settings).unwrap();
	let profile = async |application: &ApplicationConfig, client| {
		let list = server.client_list(client, super::client_list::Read::Now).await;
		let id = crate::app_scanner::legacy_id(&application.title);
		let places = list.places(id).into_iter();
		places
			.map(|place| place.profile.unwrap_or("this PC".into()))
			.collect::<Vec<_>>()
	};
	assert_eq!(profile(&game, "a").await, ["this PC", "alice"]);
	assert_eq!(profile(&own, "a").await, ["family"]);
	assert_eq!(profile(&other, "a").await, ["this PC"]);
	assert_eq!(profile(&game, "b").await, ["this PC"]);
	assert_eq!(profile(&desktop, "a").await, ["this PC"], "the desktop's own Steam");
	clients
		.change_settings("a", |settings| settings.assign("@host", false))
		.unwrap();
	assert_eq!(profile(&game, "a").await, ["alice"]);
	assert!(profile(&own, "a").await.is_empty() && profile(&other, "a").await.is_empty());

	// The application, the profile it runs in, and whether each client is told.
	for (application, running, told_a, told_b) in [
		(&game, None, true, false),
		(&game, Some("alice"), false, true),
		(&own, Some("family"), false, false),
		(&other, None, false, false),
	] {
		let mut context = session_context("10.0.0.2".parse().unwrap());
		context.application_id = crate::app_scanner::legacy_id(&application.title);
		context.application = ApplicationConfig {
			profile: running.map(str::to_owned),
			..application.clone()
		};
		let _foreground = server.session_manager.reporting_session_for_test(context).await;
		for (client, told) in [("a", told_a), ("b", told_b)] {
			let code = server.resume_warning(client).await.map(|warning| warning.code);
			assert_eq!(
				code,
				told.then_some("steam_account_kept"),
				"{} {client}",
				application.title
			);
		}
		server.session_manager.stop_session().await.unwrap();
	}
	assert!(server.resume_warning("a").await.is_none(), "nothing runs");
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// A game changed on this PC under the profile that a client comes back to.
#[tokio::test]
async fn a_client_is_told_about_a_shared_game_that_changed() {
	use crate::session::manager::SessionManagerConfig;
	let mut fixture = fixture(true, WebLimits::default());
	let game = crate::session::application::ApplicationConfig {
		title: "Star Kitchen".into(),
		command: vec!["/usr/bin/steam".into()],
		profile: Some("alex".into()),
		..Default::default()
	};
	fixture.server.library = crate::app_scanner::Library::fixed(std::slice::from_ref(&game));
	let profiles = crate::profiles::ProfileUpkeep::open(fixture.client_manager.persistent_state(), &Default::default());
	let config = SessionManagerConfig {
		profiles: Some(profiles.clone()),
		..Default::default()
	};
	fixture.server.session_manager = SessionManager::new(config, fixture.server.shutdown.clone()).unwrap();
	let server = &fixture.server;
	let mut context = session_context("10.0.0.2".parse().unwrap());
	context.application_id = crate::app_scanner::legacy_id(&game.title);
	context.application = game;
	let _foreground = server.session_manager.reporting_session_for_test(context).await;
	assert!(server.resume_warning("a").await.is_none());
	profiles.replaced_for_test("sam", &["Meadow Racer"]);
	assert!(server.resume_warning("a").await.is_none(), "another profile's");
	profiles.replaced_for_test("alex", &["Star Kitchen", "Meadow Racer"]);
	let warning = server.resume_warning("a").await.unwrap();
	assert_eq!(warning.code, "shared_game_changed");
	assert!(
		warning
			.message
			.starts_with("Star Kitchen, Meadow Racer changed on this PC")
	);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}

/// The frame-limiter description doubles as Nightjar's marker of Vibepollo's
/// stream extensions, so it is present on every serverinfo.
#[tokio::test]
async fn serverinfo_describes_the_frame_limiter() {
	use crate::session::frame_limit::{FrameLimitConfig, FrameLimitMode};
	let mut fixture = fixture(true, WebLimits::default());
	for (config, enabled, stream, millihertz) in [
		(FrameLimitConfig::default(), "0", "0", "0"),
		(
			FrameLimitConfig {
				mode: FrameLimitMode::Stream,
				..Default::default()
			},
			"1",
			"1",
			"0",
		),
		(
			FrameLimitConfig {
				mode: FrameLimitMode::Custom,
				fps: 90,
				..Default::default()
			},
			"1",
			"0",
			"90000",
		),
	] {
		fixture.server.frame_limit = config;
		let (_, body) = http(&fixture.server, REMOTE, get("/serverinfo", "192.168.1.10")).await;
		assert_eq!(xml_value(&body, "FrameLimiterSupported"), "1");
		assert_eq!(xml_value(&body, "FrameLimiterEnabled"), enabled);
		assert_eq!(xml_value(&body, "VirtualDisplayFrameLimiterEnabled"), stream);
		assert_eq!(xml_value(&body, "FrameLimiterFpsLimitMilliHz"), millihertz);
		// Encoder rates are for paired clients during a stream only.
		assert!(!body.contains("RustHostEncoderBitrateKbps"), "{body}");
	}
	fixture
		.server
		.shutdown
		.trigger_shutdown(ShutdownReason::AppQuit)
		.unwrap();
}

/// Box art for an application without any, or for an id the catalog does not
/// list, is a 404, which clients read as "no cover" (Nightjar retries anything
/// else as a failed load). A request it cannot read stays a 400.
#[tokio::test]
async fn missing_box_art_is_not_found_and_a_malformed_request_is_bad() {
	use crate::app_scanner::{Library, legacy_id};
	use crate::session::application::ApplicationConfig;
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[ApplicationConfig {
		title: "Plain".into(),
		command: vec!["/usr/bin/true".into()],
		..Default::default()
	}]);
	let server = &fixture.server;
	let asset = |appid: Option<String>| {
		let mut params = HashMap::from([
			("AssetType".to_string(), "2".to_string()),
			("AssetIdx".to_string(), "0".to_string()),
		]);
		if let Some(appid) = appid {
			params.insert("appid".to_string(), appid);
		}
		server.app_asset(params, "client")
	};
	assert_eq!(asset(Some(legacy_id("Plain").to_string())).await.status(), 404);
	assert_eq!(asset(Some(legacy_id("Missing").to_string())).await.status(), 404);
	assert_eq!(asset(Some("cover".to_string())).await.status(), 400);
	assert_eq!(asset(None).await.status(), 400);
}

#[tokio::test]
async fn foundation_v1_requires_the_paired_opt_in_and_an_isolated_desktop_entry() {
	use crate::app_scanner::Library;
	use crate::session::application::{ApplicationConfig, SessionMode};
	use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference, ClientProfile, ClientSettings};

	let mut fixture = fixture(true, WebLimits::default());
	let desktop = ApplicationConfig {
		title: "Desktop".into(),
		..Default::default()
	};
	let other_app = ApplicationConfig {
		title: "Game".into(),
		..Default::default()
	};
	fixture.server.library = Library::fixed(&[desktop.clone(), other_app.clone()]);
	let mac = PairingClient::new("mac", "1234");
	let standard = PairingClient::new("standard", "1234");
	let state = fixture.client_manager.persistent_state();
	for client in [&mac, &standard] {
		state.pair(client.unique_id.clone(), client.fingerprint()).unwrap();
	}
	let settings = |compatibility| ClientSettings {
		stream_profile: Some(ClientProfile {
			family: ClientFamilyPreference::MacEnhanced,
			compatibility,
			..Default::default()
		}),
		..Default::default()
	};
	state
		.set_client_settings(&mac.fingerprint(), &settings(ClientCompatibility::Auto))
		.unwrap();
	let fingerprint = mac.fingerprint();

	for (catalog, expected, connect_title) in [
		(vec![other_app.clone()], false, None),
		(
			vec![
				desktop.clone(),
				ApplicationConfig {
					title: "桌面".into(),
					..Default::default()
				},
			],
			false,
			None,
		),
		(
			vec![
				desktop.clone(),
				ApplicationConfig {
					mode: SessionMode::Desktop,
					title: "Workstation".into(),
					..other_app.clone()
				},
			],
			false,
			Some("Workstation"),
		),
		(vec![desktop, other_app], true, Some("Desktop")),
	] {
		fixture.server.library = Library::fixed(&catalog);
		// Prefer the actual XML response and caching policy to just the catalog predicate.
		let mut client = caller(REMOTE.parse().unwrap(), None, true);
		client.fingerprint = Some(fingerprint.clone());
		let response = fixture
			.server
			.serve_paired("/serverinfo", Default::default(), &client, FamilyHint::Unknown)
			.await;
		assert_eq!(response.headers()[hyper::header::CACHE_CONTROL], "no-store");
		let body = body_text(response).await;
		assert_eq!(body.contains("<FsCapabilityVersion>1</FsCapabilityVersion>"), expected);
		assert!(!body.contains("VddCapabilityVersion") && !body.contains("FsFeatures"));
		let response = fixture
			.server
			.serve_paired("/applist", Default::default(), &client, FamilyHint::Unknown)
			.await;
		assert_eq!(response.headers()[hyper::header::CACHE_CONTROL], "no-store");
		let body = body_text(response).await;
		for entry in fixture.server.library.catalog().offered() {
			let title = &entry.application.title;
			let role = if connect_title == Some(title.as_str()) {
				"<FsKind>desktop</FsKind>"
			} else if connect_title == Some("Workstation") {
				"<FsKind>game</FsKind>"
			} else {
				""
			};
			assert!(body.contains(&format!(
				"<AppTitle>{title}</AppTitle><ID>{}</ID>{role}</App>",
				entry.id
			)));
		}
	}
	let address = serve_https(&fixture.server).await;
	let mac_tls = tls_client_with_identity(Some(&mac));
	let standard_tls = tls_client_with_identity(Some(&standard));
	let (_, mac_info) = tls_request(address, &mac_tls, "/serverinfo").await;
	assert!(mac_info.contains("<FsCapabilityVersion>1</FsCapabilityVersion>"));
	let (_, mac_list) = tls_request(address, &mac_tls, "/applist").await;
	assert_eq!(mac_list.matches("<FsKind>desktop</FsKind>").count(), 1);
	let (_, standard_list) = tls_request(address, &standard_tls, "/applist").await;
	assert!(!standard_list.contains("FsKind"));
	let (_, standard_info) = tls_request(address, &standard_tls, "/serverinfo").await;
	assert!(!standard_info.contains("FsCapabilityVersion"));
	let (_, public_info) = http(&fixture.server, REMOTE, get("/serverinfo", "localhost")).await;
	assert!(!public_info.contains("FsCapabilityVersion"));
	let (_, no_output) = tls_request(address, &mac_tls, "/display-scale-options").await;
	assert!(no_output.starts_with("HTTP/1.1 403"));
	assert!(no_output.contains("permission_denied"));
	let (_, topology) = tls_request(address, &mac_tls, "/displays").await;
	assert!(topology.contains("\"displays\":[]"));
	let (_, inaccessible) = tls_request(address, &standard_tls, "/display-scale-options").await;
	assert!(inaccessible.starts_with("HTTP/1.1 404"));

	let post = |body: &'static str| {
		let mac_tls = &mac_tls;
		async move {
			let mut socket = connect_tls(address, mac_tls).await.unwrap();
			let request = format!(
				"POST /display-scale HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
				body.len()
			);
			socket.write_all(request.as_bytes()).await.unwrap();
			let mut response = Vec::new();
			socket.read_to_end(&mut response).await.unwrap();
			String::from_utf8(response).unwrap()
		}
	};
	assert!(
		post(r#"{"scale_percent":150,"device_id":"foreign-display"}"#)
			.await
			.contains("display_not_found")
	);
	assert!(
		post(r#"{"scale_percent":150,"scale_percent":100}"#)
			.await
			.contains("invalid_request")
	);
	assert!(post(r#"{"scale_percent":150}"#).await.contains("permission_denied"));
	// A body that never comes holds no connection: not at all without the profile, briefly with it.
	for (connector, expected) in [(&standard_tls, "HTTP/1.1 404"), (&mac_tls, "HTTP/1.1 408")] {
		let mut socket = connect_tls(address, connector).await.unwrap();
		let request = "POST /display-scale HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 21\r\n\r\n";
		socket.write_all(request.as_bytes()).await.unwrap();
		let mut status = [0; 12];
		tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut status))
			.await
			.expect("the host waits for the body")
			.unwrap();
		assert_eq!(std::str::from_utf8(&status).unwrap(), expected);
	}
	// A running Desktop can outlive a catalog update to Game Mode only.
	let mut context = session_context(REMOTE.parse::<SocketAddr>().unwrap().ip());
	context.application.mode = SessionMode::Desktop;
	let _foreground = fixture.server.session_manager.reporting_session_for_test(context).await;
	let (_, active_desktop) = tls_request(address, &mac_tls, "/serverinfo").await;
	assert!(!active_desktop.contains("FsCapabilityVersion"));
	let (_, no_desktop_scale) = tls_request(address, &mac_tls, "/display-scale-options").await;
	assert!(no_desktop_scale.starts_with("HTTP/1.1 403"));
	state
		.set_client_settings(&fingerprint, &settings(ClientCompatibility::Standard))
		.unwrap();
	let (_, disabled) = tls_request(address, &mac_tls, "/serverinfo").await;
	assert!(!disabled.contains("FsCapabilityVersion"));
	fixture
		.server
		.shutdown
		.trigger_shutdown(ShutdownReason::AppQuit)
		.unwrap();
}

/// Clients poll `/serverinfo` to see whether the PC is there. A launch holds the gate until its
/// application has started, and a revocation or a settings change queues behind it; new readers
/// then wait, too. The poll must not be one of them.
#[tokio::test]
async fn server_info_answers_while_a_launch_holds_the_gate_and_a_change_waits_for_it() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	client_manager
		.persistent_state()
		.pair("A".into(), "cert-A".into())
		.unwrap();
	let mut paired = caller(REMOTE.parse().unwrap(), None, true);
	paired.fingerprint = Some("cert-A".into());
	let launch = client_manager.authorization_gate.clone().read_owned().await;
	let change = tokio::spawn(client_manager.authorization_gate.clone().write_owned());
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert!(!change.is_finished());
	// The change is queued: another launch waits behind it.
	let gate = client_manager.authorization_gate.clone();
	assert!(
		tokio::time::timeout(Duration::from_millis(200), gate.read_owned())
			.await
			.is_err()
	);
	let answer = server.serve_paired("/serverinfo", Default::default(), &paired, FamilyHint::Unknown);
	let answer = tokio::time::timeout(Duration::from_secs(10), answer)
		.await
		.expect("/serverinfo waits for the authorization gate");
	let body = body_text(answer).await;
	assert!(body.contains("<PairStatus>1</PairStatus>"), "{body}");
	drop(launch);
	drop(change.await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn client_observation_server_info_is_paired_peer_bound_and_single_use() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let state = client_manager.persistent_state();
	let peer: SocketAddr = "192.0.2.1:50000".parse().unwrap();
	let other: SocketAddr = "192.0.2.2:50000".parse().unwrap();
	let mut paired = caller(peer, None, true);
	paired.fingerprint = Some("cert-A".into());
	let clients = &server.client_manager;

	let server_info = |agent| server.serve_paired("/serverinfo", Default::default(), &paired, agent);
	let unpaired = body_text(server_info(FamilyHint::MacEnhanced).await).await;
	assert!(unpaired.contains("status_code=\"401\""), "{unpaired}");
	assert_eq!(clients.take_server_info("cert-A", peer.ip()), None);

	state.pair("A".into(), "cert-A".into()).unwrap();
	state.pair("B".into(), "cert-B".into()).unwrap();
	let info = body_text(server_info(FamilyHint::MacEnhanced).await).await;
	state
		.set_client_settings(
			"cert-A",
			&moonshine_management::dto::ClientSettings {
				stream_profile: Some(moonshine_management::dto::ClientProfile {
					family: moonshine_management::dto::ClientFamilyPreference::MacEnhanced,
					compatibility: moonshine_management::dto::ClientCompatibility::Foundation,
					..Default::default()
				}),
				..Default::default()
			},
		)
		.unwrap();
	let repeated = body_text(server_info(FamilyHint::QtVPlus).await).await;
	assert_eq!(info, repeated);
	assert!(!repeated.contains("FsCapabilityVersion") && !repeated.contains("VddCapabilityVersion"));
	assert!(info.contains("<PairStatus>1</PairStatus>"));
	assert!(!info.contains("MacEnhanced"));
	assert_eq!(clients.take_server_info("cert-B", peer.ip()), None);
	assert_eq!(clients.take_server_info("cert-A", other.ip()), None);
	assert_eq!(clients.take_server_info("cert-A", peer.ip()), Some(FamilyHint::QtVPlus));
	assert_eq!(clients.take_server_info("cert-A", peer.ip()), None);

	server_info(FamilyHint::MacEnhanced).await;
	tokio::time::advance(Duration::from_secs(61)).await;
	assert_eq!(clients.take_server_info("cert-A", peer.ip()), None);

	paired.https = false;
	let public = body_text(server.server_info(&paired, FamilyHint::VoidLink).await).await;
	assert!(public.contains("<PairStatus>0</PairStatus>"));
	assert!(!public.contains("FsCapabilityVersion") && !public.contains("VddCapabilityVersion"));
	assert_eq!(clients.take_server_info("cert-A", peer.ip()), None);
}

/// Only the GameStream HTTPS listener serves the two Foundation contracts.
#[tokio::test]
async fn foundation_abr_and_probe_use_paired_https_and_bound_the_download() {
	let Fixture {
		server,
		client_manager,
		_directory,
	} = fixture(true, WebLimits::default());
	let address = serve_https(&server).await;
	let client = PairingClient::new("probe", "1234");
	let connector = tls_client_with_identity(Some(&client));
	let exchange = |request: String| {
		let connector = connector.clone();
		async move {
			let mut stream = connect_tls(address, &connector).await.unwrap();
			stream.write_all(request.as_bytes()).await.unwrap();
			let mut response = Vec::new();
			stream.read_to_end(&mut response).await.unwrap();
			response
		}
	};
	let status = |response: &[u8]| std::str::from_utf8(&response[9..12]).unwrap().parse::<u16>().unwrap();
	let download = "/api/network/probe?bytes=65537&nonce=abcd-1234";
	for (path, refusal) in [
		(abr::CAPABILITIES, 401),
		(foundation_probe::CAPABILITIES, 403),
		(download, 403),
	] {
		assert_eq!(http(&server, REMOTE, get(path, "localhost")).await.0, 404);
		assert_eq!(status(&exchange(get(path, "localhost")).await), refusal);
	}
	client_manager
		.persistent_state()
		.pair(client.unique_id.clone(), client.fingerprint())
		.unwrap();
	let (_, reply) = tls_request(address, &connector, abr::CAPABILITIES).await;
	assert!(reply.contains(r#""supported":false"#));
	assert_eq!(status(&exchange(get(abr::CONFIGURE, "localhost")).await), 405);
	assert_eq!(status(&exchange(get(abr::FEEDBACK, "localhost")).await), 405);
	assert_eq!(
		status(&exchange(post(abr::CAPABILITIES, "localhost", "", "{}")).await),
		405
	);
	assert_eq!(
		status(&exchange(post(abr::CONFIGURE, "localhost", "", r#"{"enabled":true}"#)).await),
		400
	);
	assert_eq!(status(&exchange(post(abr::FEEDBACK, "localhost", "", "{}")).await), 400);

	let (_, caps) = tls_request(address, &connector, foundation_probe::CAPABILITIES).await;
	assert!(caps.contains(r#""endpoint":"/api/network/probe""#));
	assert!(caps.contains(r#""maxBytes":4194304"#));
	assert_eq!(
		status(&exchange(post(foundation_probe::PROBE, "localhost", "", "")).await),
		405
	);
	for args in [
		"bytes=65535&nonce=abc",
		"bytes=4194305&nonce=abc",
		"bytes=65536&nonce=",
		"bytes=65536&nonce=a%20b",
	] {
		assert_eq!(
			status(&exchange(get(&format!("/api/network/probe?{args}"), "localhost")).await),
			400,
			"{args}"
		);
	}
	let range = get(download, "localhost").replace("Connection: close", "Range: bytes=0-31\r\nConnection: close");
	assert_eq!(status(&exchange(range).await), 400);
	let turn = server.session_manager.start_network_test().unwrap();
	assert_eq!(
		status(&exchange(get(download, "localhost")).await),
		429,
		"shares admission with UDP calibration"
	);
	drop(turn);
	let permit = server.probe_slots.clone().try_acquire_owned().unwrap();
	assert_eq!(
		status(&exchange(get(download, "localhost")).await),
		429,
		"shares the HTTPS calibration slot"
	);
	drop(permit);
	let result = exchange(get(download, "localhost")).await;
	let offset = result.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap() + 4;
	let head = std::str::from_utf8(&result[..offset]).unwrap().to_ascii_lowercase();
	assert_eq!(status(&result), 200);
	assert!(head.contains("content-length: 65537"));
	assert!(head.contains("x-bandwidth-probe-version: 1"));
	assert!(head.contains("x-bandwidth-probe-nonce: abcd-1234"));
	assert_eq!(result.len() - offset, 65537);
	let (_, cooldown) = tls_request(address, &connector, download).await;
	assert_eq!(status(cooldown.as_bytes()), 429);
	assert!(cooldown.contains("retryAfterMs") && cooldown.contains("retry-after:"));

	let _foreground = server
		.session_manager
		.reporting_session_for_test(session_context([127, 0, 0, 1].into()))
		.await;
	assert_eq!(status(&exchange(get(download, "localhost")).await), 409);
	server.session_manager.stop_session().await.unwrap();
	server.shutdown.trigger_shutdown(ShutdownReason::AppQuit).unwrap();
}
