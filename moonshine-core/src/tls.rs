use std::fs::File;
use std::io::{BufReader, ErrorKind};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::SecureRandom;
use rcgen::{
	CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SerialNumber,
};

use crate::config::Config;

use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, Error, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{TlsAcceptor as TlsAcceptorTokio, server::TlsStream};
use x509_parser::prelude::*;

/// GameStream authorizes the exact leaf certificate registered during pairing.
/// The handshake checks its encoding and proves possession of its key. It
/// accepts self-signed certificates without PKI or clock requirements.
#[derive(Debug)]
struct GameStreamClientVerifier(WebPkiSupportedAlgorithms);

impl ClientCertVerifier for GameStreamClientVerifier {
	fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
		&[]
	}

	fn verify_client_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_now: UnixTime,
	) -> Result<ClientCertVerified, Error> {
		client_public_key(end_entity)?;
		Ok(ClientCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		let spki = client_public_key(cert)?;
		let key = webpki::RawPublicKeyEntity::try_from(&spki)
			.map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
		let (_, algorithms) = self
			.0
			.mapping
			.iter()
			.find(|(scheme, _)| *scheme == dss.scheme)
			.ok_or(rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme)?;
		// In TLS 1.2 a scheme can map to several key algorithms, e.g. ECDSA
		// with different curves. WebPKI checks the SPKI algorithm as well as
		// the signature with each candidate.
		for algorithm in *algorithms {
			match key.verify_signature(*algorithm, message, dss.signature()) {
				Ok(()) => return Ok(HandshakeSignatureValid::assertion()),
				Err(webpki::Error::UnsupportedSignatureAlgorithmForPublicKeyContext(_)) => continue,
				Err(_) => break,
			}
		}
		Err(Error::InvalidCertificate(rustls::CertificateError::BadSignature))
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, Error> {
		rustls::crypto::verify_tls13_signature_with_raw_key(message, &client_public_key(cert)?, dss, &self.0)
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		self.0.supported_schemes()
	}
}

/// Use the complete SPKI from X.509, including the algorithm and parameters.
/// Some Moonlight clients present X.509 v2, which WebPKI's end-entity parser
/// rejects even when the key is usable. WebPKI still verifies the proof.
fn client_public_key<'a>(der: &'a CertificateDer<'_>) -> Result<SubjectPublicKeyInfoDer<'a>, Error> {
	let bad_encoding = Error::InvalidCertificate(rustls::CertificateError::BadEncoding);
	let (remaining, cert) = X509Certificate::from_der(der.as_ref()).map_err(|_| bad_encoding.clone())?;
	if !remaining.is_empty() || cert.version().0 > X509Version::V3.0 {
		return Err(bad_encoding);
	}
	Ok(SubjectPublicKeyInfoDer::from(cert.tbs_certificate.subject_pki.raw))
}

pub(crate) struct TlsAcceptor {
	acceptor: TlsAcceptorTokio,
}

impl TlsAcceptor {
	pub(crate) fn for_gamestream<P: AsRef<Path>>(certificate: P, private_key: P) -> Result<Self, TlsError> {
		let config = load_tls_files(certificate, private_key)?;
		let acceptor = TlsAcceptorTokio::from(Arc::new(config));
		Ok(Self { acceptor })
	}

	/// Complete a client's handshake. `None` (already logged) if it failed.
	pub(crate) async fn accept<IO>(&self, connection: IO, peer: SocketAddr) -> Option<TlsStream<IO>>
	where
		IO: AsyncRead + AsyncWrite + Unpin,
	{
		match self.acceptor.accept(connection).await {
			Ok(stream) => Some(stream),
			Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
				tracing::debug!(%peer, "TLS handshake aborted by peer: {}", e);
				None
			},
			Err(e) => {
				tracing::warn!(%peer, "TLS handshake failed: {}", e);
				None
			},
		}
	}
}

impl TlsAcceptor {
	/// An acceptor for browsers (the web management interface): the same
	/// certificate files, but no client certificate is requested, so browsers
	/// do not prompt for one.
	pub(crate) fn for_browsers<P: AsRef<Path>>(certificate: P, private_key: P) -> Result<Self, TlsError> {
		let certs = load_certs(certificate.as_ref())?;
		let key = load_private_key(private_key.as_ref())?;
		let mut config = ServerConfig::builder()
			.with_no_client_auth()
			.with_single_cert(certs, key)?;
		config.alpn_protocols = vec![b"http/1.1".to_vec()];
		Ok(Self {
			acceptor: TlsAcceptorTokio::from(Arc::new(config)),
		})
	}
}

fn load_tls_files<P: AsRef<Path>>(certificate: P, private_key: P) -> Result<ServerConfig, TlsError> {
	let certs = load_certs(certificate.as_ref())?;
	let key = load_private_key(private_key.as_ref())?;

	let builder = ServerConfig::builder();
	let verifier = GameStreamClientVerifier(builder.crypto_provider().signature_verification_algorithms);
	let mut config = builder
		.with_client_cert_verifier(Arc::new(verifier))
		.with_single_cert(certs, key)?;
	// Each connection proves possession of the paired key, including reconnects.
	config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
	config.send_tls13_tickets = 0;

	Ok(config)
}

/// Why the server's TLS identity cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
	#[error("cannot read {}: {source}", path.display())]
	Read { path: PathBuf, source: std::io::Error },
	#[error("{} contains no private key", .0.display())]
	NoPrivateKey(PathBuf),
	#[error("the certificate and private key cannot be used: {0}")]
	Unusable(#[from] rustls::Error),
	#[error("cannot load or provision the TLS identity: {0}")]
	Identity(Box<dyn std::error::Error + Send + Sync>),
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
	File::open(path)
		.and_then(|file| rustls_pemfile::certs(&mut BufReader::new(file)).collect())
		.map_err(|source| TlsError::Read {
			path: path.to_path_buf(),
			source,
		})
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
	File::open(path)
		.and_then(|file| rustls_pemfile::private_key(&mut BufReader::new(file)))
		.map_err(|source| TlsError::Read {
			path: path.to_path_buf(),
			source,
		})?
		.ok_or_else(|| TlsError::NoPrivateKey(path.to_path_buf()))
}

/// Generate a self-signed TLS certificate and private key.
///
/// Creates a 2048-bit RSA key pair and a self-signed X.509 certificate valid for
/// 10 years. The certificate includes the following properties:
/// - Common Name: "Moonshine"
/// - TLS server end entity with digital signature key usage
/// - Serial number: random 64-bit value
pub(crate) fn create_certificate() -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
	let key = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048)?;
	self_signed_certificate(pkcs8_pem(&key)?)
}

/// `key` as a PKCS#8 PEM private key.
pub(crate) fn pkcs8_pem(key: &aws_lc_rs::rsa::KeyPair) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
	let der: aws_lc_rs::encoding::Pkcs8V1Der = key.as_der()?;
	Ok(KeyPair::try_from(der.as_ref())?.serialize_pem())
}

/// A self-signed certificate for `key_pem` (PKCS#8): the certificate and the key, as PEM.
pub(crate) fn self_signed_certificate(
	key_pem: String,
) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
	let mut serial = [0u8; 8];
	aws_lc_rs::rand::SystemRandom::new().fill(&mut serial)?;
	let mut params = CertificateParams::default();
	params.not_before = SystemTime::now().into();
	params.not_after = (SystemTime::now() + Duration::from_secs(3650 * 24 * 60 * 60)).into();
	params.serial_number = Some(SerialNumber::from(u64::from_ne_bytes(serial)));

	let mut distinguished_name = DistinguishedName::new();
	distinguished_name.push(DnType::CommonName, "Moonshine");
	params.distinguished_name = distinguished_name;

	params.is_ca = IsCa::ExplicitNoCa;
	params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
	params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

	let key_pair = KeyPair::from_pem(&key_pem)?;
	let cert = params.self_signed(&key_pair)?;

	Ok((cert.pem(), key_pem))
}

/// Load existing TLS certificate and private key from disk, or create new ones if they don't exist.
pub fn load_or_create_certificate(config: &Config) -> Result<(String, String), TlsError> {
	let identity = initialize_identity(&config.webserver.certificate, &config.webserver.private_key)
		.map_err(TlsError::Identity)?;
	if std::fs::metadata(&config.webserver.private_key).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
		tracing::warn!(
			"Existing TLS private key permits group/other access; ask its administrator to restrict permissions to 0600"
		);
	}
	Ok(identity)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct IdentityJournal {
	certificate: String,
	private_key: String,
}

fn identity_sidecar(key: &Path, suffix: &str) -> std::path::PathBuf {
	let mut name = key.as_os_str().to_os_string();
	name.push(suffix);
	name.into()
}

fn initialize_identity(cert: &Path, key: &Path) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
	if cert == key {
		return Err("Certificate and key paths must differ".into());
	}
	let journal_path = identity_sidecar(key, ".creation.toml");
	if cert.exists() && key.exists() && !journal_path.exists() {
		load_tls_files(cert, key).map_err(|e| format!("Invalid existing identity: {e}"))?;
		return Ok((std::fs::read_to_string(cert)?, std::fs::read_to_string(key)?));
	}
	crate::durable::create_directories(crate::durable::directory(key))?;
	// Kernel lock survives thread races and releases automatically on process death.
	// Do not unlink this file: replacing its inode would split the lock domain.
	let lock_path = identity_sidecar(key, ".creation.lock");
	let lock = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(lock_path)?;
	lock.lock()?;
	let exists = |path: &Path| -> std::io::Result<bool> {
		match std::fs::symlink_metadata(path) {
			Ok(_) => Ok(true),
			Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
			Err(e) => Err(e),
		}
	};
	if exists(cert)? && exists(key)? {
		// Validate the pair without changing externally managed permissions/content.
		load_tls_files(cert, key).map_err(|e| format!("Invalid existing identity: {e}"))?;
		let certificate = std::fs::read_to_string(cert)?;
		let private_key = std::fs::read_to_string(key)?;
		if exists(&journal_path)? && !std::fs::symlink_metadata(&journal_path)?.file_type().is_symlink() {
			let journal: IdentityJournal = toml::from_str(&std::fs::read_to_string(&journal_path)?)
				.map_err(|_| "Invalid identity recovery journal")?;
			if journal.certificate == certificate && journal.private_key == private_key {
				crate::durable::sync_parent(key)?;
				crate::durable::sync_parent(cert)?;
				std::fs::remove_file(&journal_path)?;
				crate::durable::sync_parent(&journal_path)?;
			}
		}
		return Ok((certificate, private_key));
	}
	let journal: IdentityJournal = if exists(&journal_path)? {
		// Never follow a symlink containing an administrator's unrelated secret.
		if std::fs::symlink_metadata(&journal_path)?.file_type().is_symlink() {
			return Err("Identity recovery journal is a symlink".into());
		}
		toml::from_str(&std::fs::read_to_string(&journal_path)?).map_err(|_| "Invalid identity recovery journal")?
	} else {
		if exists(cert)? || exists(key)? {
			return Err("Incomplete existing TLS identity; restore its matching file (no recovery journal)".into());
		}
		let (certificate, private_key) = create_certificate()?;
		let journal = IdentityJournal {
			certificate,
			private_key,
		};
		crate::durable::create(&journal_path, toml::to_string(&journal)?.as_bytes())?;
		journal
	};
	// Both files come from a durable journal. Recovery may complete missing files,
	// but cannot overwrite any existing file, including symlinks or partial files.
	for (path, content) in [(key, &journal.private_key), (cert, &journal.certificate)] {
		if exists(path)? {
			if std::fs::read_to_string(path)? != *content {
				return Err("Existing identity conflicts with recovery journal; restore manually".into());
			}
		} else {
			crate::durable::create(path, content.as_bytes())?;
		}
	}
	load_tls_files(cert, key).map_err(|e| format!("Invalid provisioned identity: {e}"))?;
	std::fs::remove_file(&journal_path)?;
	crate::durable::sync_parent(&journal_path)?;
	Ok((journal.certificate, journal.private_key))
}

#[cfg(test)]
mod identity_tests {
	use super::*;

	#[test]
	fn new_identity_is_a_server_leaf_and_legacy_ca_is_preserved() {
		let (certificate, private_key) = create_certificate().unwrap();
		let (_, pem) = x509_parser::pem::parse_x509_pem(certificate.as_bytes()).unwrap();
		let cert = pem.parse_x509().unwrap();
		assert!(!cert.basic_constraints().unwrap().unwrap().value.ca);
		let usage = cert.key_usage().unwrap().unwrap().value;
		assert!(usage.digital_signature());
		assert!(!usage.key_agreement());
		assert!(cert.extended_key_usage().unwrap().unwrap().value.server_auth);
		assert!(!cert.extended_key_usage().unwrap().unwrap().value.client_auth);

		let mut legacy = CertificateParams::default();
		legacy.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
		legacy.distinguished_name = DistinguishedName::new();
		legacy.distinguished_name.push(DnType::CommonName, "Moonshine");
		legacy.key_usages = vec![
			KeyUsagePurpose::DigitalSignature,
			KeyUsagePurpose::KeyEncipherment,
			KeyUsagePurpose::KeyAgreement,
		];
		let legacy_cert = legacy
			.self_signed(&KeyPair::from_pem(&private_key).unwrap())
			.unwrap()
			.pem();
		let directory = tempfile::tempdir().unwrap();
		let cert_path = directory.path().join("server.pem");
		let key_path = directory.path().join("server.key");
		std::fs::write(&cert_path, &legacy_cert).unwrap();
		std::fs::write(&key_path, &private_key).unwrap();

		let (loaded_cert, loaded_key) = initialize_identity(&cert_path, &key_path).unwrap();
		assert_eq!(loaded_cert, legacy_cert);
		assert!(loaded_key == private_key);
		assert_eq!(std::fs::read_to_string(&cert_path).unwrap(), legacy_cert);
		assert!(std::fs::read_to_string(&key_path).unwrap() == private_key);
	}

	#[test]
	fn interrupted_creation_child_probe() {
		let Some(directory) = std::env::var_os("PYROSHINE_IDENTITY_CRASH_DIR") else {
			return;
		};
		let directory = std::path::PathBuf::from(directory);
		let count = std::env::var("PYROSHINE_IDENTITY_CRASH_AFTER")
			.unwrap()
			.parse()
			.unwrap();
		crate::durable::fail_after("create", count, 0);
		let _ = initialize_identity(&directory.join("server.pem"), &directory.join("server.key"));
		panic!("child did not reach interruption point");
	}

	#[test]
	fn process_exit_during_creation_recovers_and_releases_writer_lock() {
		for count in [0, 1, 2] {
			let directory = tempfile::tempdir().unwrap();
			let result = std::process::Command::new(std::env::current_exe().unwrap())
				.args(["--exact", "tls::identity_tests::interrupted_creation_child_probe"])
				.env("PYROSHINE_IDENTITY_CRASH_DIR", directory.path())
				.env("PYROSHINE_IDENTITY_CRASH_AFTER", count.to_string())
				.output()
				.unwrap();
			assert_eq!(result.status.code(), Some(91));
			let key = directory.path().join("server.key");
			let before = std::fs::read(&key).ok();
			assert!(initialize_identity(&directory.path().join("server.pem"), &key).is_ok());
			if let Some(before) = before {
				assert!(std::fs::read(&key).unwrap() == before);
			}
			for entry in std::fs::read_dir(directory.path()).unwrap() {
				assert_eq!(entry.unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o600);
			}
		}
	}

	#[test]
	fn umask_child_probe() {
		let Some(directory) = std::env::var_os("PYROSHINE_KEY_TEST_DIR") else {
			return;
		};
		let mask = u32::from_str_radix(&std::env::var("PYROSHINE_KEY_TEST_UMASK").unwrap(), 8).unwrap();
		// This test runs alone in a child process; umask cannot race other tests.
		unsafe {
			libc::umask(mask);
		}
		let directory = std::path::PathBuf::from(directory);
		let cert = directory.join("custom-cert/identity.pem");
		let key = directory.join("custom-key/identity.key");
		assert!(initialize_identity(&cert, &key).is_ok());
		assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
		let before = std::fs::read(&key).unwrap();
		assert!(initialize_identity(&cert, &key).is_ok());
		assert!(std::fs::read(&key).unwrap() == before);
	}

	#[test]
	fn private_keys_ignore_permissive_umask() {
		for mask in ["022", "000", "077"] {
			let directory = tempfile::tempdir().unwrap();
			let result = std::process::Command::new(std::env::current_exe().unwrap())
				.args(["--exact", "tls::identity_tests::umask_child_probe"])
				.env("PYROSHINE_KEY_TEST_DIR", directory.path())
				.env("PYROSHINE_KEY_TEST_UMASK", mask)
				.output()
				.unwrap();
			assert!(result.status.success(), "isolated umask test failed for {mask}");
		}
	}

	#[test]
	fn concurrent_creators_preserve_one_valid_identity() {
		let directory = tempfile::tempdir().unwrap();
		let cert = directory.path().join("server.pem");
		let key = directory.path().join("server.key");
		std::thread::scope(|scope| {
			let mut threads = Vec::new();
			for _ in 0..8 {
				let (cert, key) = (&cert, &key);
				threads.push(scope.spawn(move || initialize_identity(cert, key).is_ok()));
			}
			for thread in threads {
				assert!(thread.join().unwrap());
			}
		});
		let original = std::fs::read(&key).unwrap();
		assert!(initialize_identity(&cert, &key).is_ok());
		assert!(std::fs::read(&key).unwrap() == original);
		assert!(load_tls_files(&cert, &key).is_ok());
		assert!(!identity_sidecar(&key, ".creation.toml").exists());
	}

	#[test]
	fn interruption_and_filesystem_failures_recover_without_rotating_keys() {
		let (certificate, private_key) = create_certificate().unwrap();
		for (operation, count, errno) in [
			("write", 0, libc::ENOSPC),
			("file_sync", 0, libc::EIO),
			("create", 0, libc::EACCES),
			("create", 1, libc::EACCES),
			("dir_sync", 1, libc::EIO),
			("dir_sync", 2, libc::EIO),
		] {
			let directory = tempfile::tempdir().unwrap();
			let cert = directory.path().join("server.pem");
			let key = directory.path().join("server.key");
			let journal = IdentityJournal {
				certificate: certificate.clone(),
				private_key: private_key.clone(),
			};
			// An interruption after the durable intent, before either publication.
			crate::durable::create(
				&identity_sidecar(&key, ".creation.toml"),
				toml::to_string(&journal).unwrap().as_bytes(),
			)
			.unwrap();
			crate::durable::fail_after(operation, count, errno);
			assert!(initialize_identity(&cert, &key).is_err());
			assert!(initialize_identity(&cert, &key).is_ok());
			assert!(std::fs::read_to_string(&key).unwrap() == private_key);
			assert!(std::fs::read_to_string(&cert).unwrap() == certificate);
			assert!(!identity_sidecar(&key, ".creation.toml").exists());
		}
	}

	#[test]
	fn incomplete_external_identity_and_symlinks_are_not_overwritten() {
		let directory = tempfile::tempdir().unwrap();
		let cert = directory.path().join("server.pem");
		let key = directory.path().join("server.key");
		let (certificate, private_key) = create_certificate().unwrap();
		std::fs::write(&key, &private_key).unwrap();
		std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
		assert!(initialize_identity(&cert, &key).is_err());
		assert!(std::fs::read_to_string(&key).unwrap() == private_key);
		std::fs::write(&cert, certificate).unwrap();
		assert!(initialize_identity(&cert, &key).is_ok());
		assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o640);
		std::fs::remove_file(&key).unwrap();
		std::fs::remove_file(&cert).unwrap();
		std::os::unix::fs::symlink(directory.path().join("missing"), &key).unwrap();
		assert!(initialize_identity(&cert, &key).is_err());
		assert!(std::fs::symlink_metadata(&key).unwrap().file_type().is_symlink());
	}
}
