//! Real loopback HTTPS requests through the normal TLS and Webserver handlers.
use super::config::WebserverConfig;
use super::server::WebLimits;
use super::*;
use crate::clients::ClientManager;
use crate::session::manager::SessionManager;
use crate::session::manager::SessionManagerConfig;
use crate::tls::TlsAcceptor;
use async_shutdown::ShutdownManager;
use hyper::service::service_fn;
use hyper_util::rt::tokio::TokioIo;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn request(
	server: Webserver,
	acceptor: Option<TlsAcceptor>,
	tls: Option<rustls::ClientConfig>,
	path: &str,
) -> Vec<u8> {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let task = tokio::spawn(async move {
		let (socket, peer) = listener.accept().await.unwrap();
		if let Some(acceptor) = acceptor {
			let connection = acceptor.accept(socket, peer).await.unwrap();
			let fingerprint = connection
				.get_ref()
				.1
				.peer_certificates()
				.and_then(|c| c.first())
				.map(|c| hex::encode(Sha256::digest(c.as_ref())));
			hyper::server::conn::http1::Builder::new()
				.serve_connection(
					TokioIo::new(connection),
					service_fn(move |req| {
						let server = server.clone();
						let fingerprint = fingerprint.clone();
						async move {
							server
								.serve(
									req,
									Caller {
										address: peer,
										local_address: Some(address),
										mac_address: None,
										https: true,
										fingerprint,
									},
								)
								.await
						}
					}),
				)
				.await
				.unwrap();
		} else {
			hyper::server::conn::http1::Builder::new()
				.serve_connection(
					TokioIo::new(socket),
					service_fn(move |req| {
						let server = server.clone();
						async move {
							server
								.serve(
									req,
									Caller {
										address: peer,
										local_address: Some(address),
										mac_address: None,
										https: false,
										fingerprint: None,
									},
								)
								.await
						}
					}),
				)
				.await
				.unwrap();
		}
	});
	let socket = tokio::net::TcpStream::connect(address).await.unwrap();
	let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
	let mut response = Vec::new();
	if let Some(config) = tls {
		let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
			.connect(ServerName::try_from("localhost").unwrap(), socket)
			.await
			.unwrap();
		stream.write_all(request.as_bytes()).await.unwrap();
		stream.read_to_end(&mut response).await.unwrap();
	} else {
		let mut stream = socket;
		stream.write_all(request.as_bytes()).await.unwrap();
		stream.read_to_end(&mut response).await.unwrap();
	}
	task.await.unwrap();
	response
}

#[tokio::test]
async fn authenticated_probe_discovery_exact_payload_and_admission() {
	let directory = tempfile::tempdir().unwrap();
	let host = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
	let host_cert = directory.path().join("host.pem");
	let host_key = directory.path().join("host.key");
	std::fs::write(&host_cert, host.cert.pem()).unwrap();
	std::fs::write(&host_key, host.signing_key.serialize_pem()).unwrap();
	let (client_cert, client_key) = crate::tls::create_certificate().unwrap();
	let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut client_cert.as_bytes())
		.collect::<Result<_, _>>()
		.unwrap();
	let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut client_key.as_bytes())
		.unwrap()
		.unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(host.cert.der().clone()).unwrap();
	let paired = rustls::ClientConfig::builder()
		.with_root_certificates(roots.clone())
		.with_client_auth_cert(certs.clone(), key)
		.unwrap();
	let (unknown_cert, unknown_key) = crate::tls::create_certificate().unwrap();
	let unpaired = rustls::ClientConfig::builder()
		.with_root_certificates(roots)
		.with_client_auth_cert(
			rustls_pemfile::certs(&mut unknown_cert.as_bytes())
				.collect::<Result<_, _>>()
				.unwrap(),
			rustls_pemfile::private_key(&mut unknown_key.as_bytes())
				.unwrap()
				.unwrap(),
		)
		.unwrap();
	let shutdown = ShutdownManager::new();
	let session_manager = SessionManager::new(
		SessionManagerConfig {
			address: "127.0.0.1".into(),
			inhibit_sleep: false,
			..Default::default()
		},
		shutdown.clone(),
	)
	.unwrap();
	let client_manager = ClientManager::isolated(directory.path().join("state.toml"));
	client_manager
		.persistent_state()
		.add_paired_cert(hex::encode(Sha256::digest(certs[0].as_ref())))
		.unwrap();
	let server = Webserver {
		probe_slots: Arc::new(tokio::sync::Semaphore::new(1)),
		foundation_probe_last: Default::default(),
		video: Default::default(),
		listening_choices: Default::default(),
		name: "ProbeTest".into(),
		rtsp_port: 1,
		encryption_policy: Default::default(),
		webserver_config: WebserverConfig {
			certificate: host_cert.clone(),
			private_key: host_key.clone(),
			..Default::default()
		},
		library: crate::app_scanner::Library::fixed(&[]),
		profiles: client_list::ClientProfiles::new(client_manager.persistent_state(), &Default::default()),
		unique_id: "test".into(),
		client_manager,
		session_manager,
		server_certs: host.cert.pem(),
		supported_codecs: crate::healthcheck::CODEC_PYROWAVE,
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
		limits: WebLimits::default(),
	};
	let acceptor = || TlsAcceptor::for_gamestream(&host_cert, &host_key).unwrap();
	let response = request(
		server.clone(),
		Some(acceptor()),
		Some(paired.clone()),
		"/pyrowave-bandwidth-probe",
	)
	.await;
	let offset = response.windows(4).position(|p| p == b"\r\n\r\n").unwrap() + 4;
	assert!(response.starts_with(b"HTTP/1.1 200"));
	assert_eq!(response.len() - offset, bandwidth::PROBE_BYTES);
	assert!(response[offset..].iter().all(|b| *b == 0x50));
	let response = request(
		server.clone(),
		Some(acceptor()),
		Some(unpaired.clone()),
		"/pyrowave-bandwidth-probe",
	)
	.await;
	assert!(response.starts_with(b"HTTP/1.1 401"));
	let response = request(server.clone(), None, None, "/pyrowave-bandwidth-probe").await;
	assert!(response.starts_with(b"HTTP/1.1 404"));
	let response = request(server.clone(), Some(acceptor()), Some(paired.clone()), "/serverinfo").await;
	assert!(
		String::from_utf8_lossy(&response)
			.contains("<PyroWaveBandwidthProbeBytes>33554432</PyroWaveBandwidthProbeBytes>")
	);
	let info = String::from_utf8_lossy(&response).into_owned();
	assert!(info.contains("<PyroWaveUdpProbeVersion>1</PyroWaveUdpProbeVersion>"));
	assert!(info.contains("<PyroWaveCriticalFecPercentage>20</PyroWaveCriticalFecPercentage>"));
	// The test's connection goes over loopback, whose MTU is 65536.
	assert!(info.contains("<MaxVideoPacket>8192</MaxVideoPacket>"));
	let unknown = unpaired.clone();
	let response = request(server.clone(), Some(acceptor()), Some(unpaired), "/serverinfo").await;
	let denied = String::from_utf8_lossy(&response);
	assert!(denied.contains("status_code=\"401\""));
	assert!(!denied.contains("PyroWaveBandwidthProbeBytes"));
	let permit = server.probe_slots.clone().try_acquire_owned().unwrap();
	let response = request(
		server.clone(),
		Some(acceptor()),
		Some(paired.clone()),
		"/pyrowave-bandwidth-probe",
	)
	.await;
	assert!(response.starts_with(b"HTTP/1.1 429"));
	drop(permit);

	// The test with UDP packets.
	let token = "0123456789abcdef0123456789abcdef";
	let good = format!("/pyrowave-udp-probe?kbps=5000&packetsize=256&token={token}&handshake=1");
	let udp = |tls: Option<&rustls::ClientConfig>, path: &str| {
		let (server, acceptor, tls, path) = (server.clone(), tls.map(|_| acceptor()), tls.cloned(), path.to_owned());
		async move { String::from_utf8_lossy(&request(server, acceptor, tls, &path).await).into_owned() }
	};
	let status = |response: &str| response[9..12].to_owned();
	assert_eq!(status(&udp(Some(&unknown), &good).await), "401");
	assert_eq!(status(&udp(None, &good).await), "404");
	let greedy = good.replace("5000", "4000000000");
	assert_eq!(status(&udp(Some(&paired), &greedy).await), "400");
	// A client that never says where it listens gets nothing.
	let answer = udp(Some(&paired), &good).await;
	assert_eq!(status(&answer), "200");
	assert!(answer.to_lowercase().contains("x-pyrowave-udp-port: "), "{answer}");
	assert!(answer.contains("<sent>0</sent>"), "{answer}");
	let running = server.session_manager.start_network_test().unwrap();
	assert_eq!(status(&udp(Some(&paired), &good).await), "429");
	drop(running);
	let game = super::security_tests::session_context([127, 0, 0, 1].into());
	let _foreground = server.session_manager.reporting_session_for_test(game).await;
	assert_eq!(status(&udp(Some(&paired), &good).await), "400");

	let mut unsupported = server;
	unsupported.supported_codecs = crate::healthcheck::CODEC_H264;
	let response = request(unsupported, Some(acceptor()), Some(paired), "/pyrowave-bandwidth-probe").await;
	assert!(response.starts_with(b"HTTP/1.1 404"));
}
