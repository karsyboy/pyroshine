//! The few HTTPS requests that the server itself makes: for its releases
//! (`management::updates`) and for NVIDIA's TrueHDR runtime
//! (`true_hdr_runtime`).
//!
//! Servers are verified against the system's trust store. One connection
//! serves one request; redirects are left to the caller. Nothing here bounds
//! time or size: every caller sets its own limits.

use std::sync::Arc;

use http_body_util::Empty;
use hyper::Response;
use hyper::body::{Bytes, Incoming};
use hyper::header;
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

pub(crate) struct Client(TlsConnector);

impl Client {
	/// Trusts what this system trusts.
	pub(crate) fn system() -> Result<Self, String> {
		let mut roots = rustls::RootCertStore::empty();
		for certificate in rustls_native_certs::load_native_certs().certs {
			let _ = roots.add(certificate);
		}
		if roots.is_empty() {
			return Err("No trusted certificates were found on this system (install ca-certificates).".into());
		}
		Ok(Self::trusting(roots))
	}

	pub(crate) fn trusting(roots: rustls::RootCertStore) -> Self {
		let config = rustls::ClientConfig::builder()
			.with_root_certificates(roots)
			.with_no_client_auth();
		Self(TlsConnector::from(Arc::new(config)))
	}

	/// The answer to a GET of `url`, whatever its status.
	pub(crate) async fn get(&self, url: &Url, accept: &str) -> Result<Response<Incoming>, String> {
		if url.scheme() != "https" {
			return Err(format!("{url} is not an HTTPS address."));
		}
		let host = url.host().ok_or_else(|| format!("{url} names no server."))?;
		let port = url.port().unwrap_or(443);
		let (address, name) = match host {
			Host::Domain(name) => (name.to_string(), ServerName::try_from(name.to_string()).ok()),
			Host::Ipv4(ip) => (ip.to_string(), Some(ServerName::from(std::net::IpAddr::from(ip)))),
			Host::Ipv6(ip) => (ip.to_string(), Some(ServerName::from(std::net::IpAddr::from(ip)))),
		};
		let name = name.ok_or_else(|| format!("{url} names no valid server."))?;
		let tcp = tokio::net::TcpStream::connect((address, port))
			.await
			.map_err(|error| format!("Cannot reach {host}: {error}"))?;
		let tls = self
			.0
			.connect(name, tcp)
			.await
			.map_err(|error| format!("Secure connection to {host} failed: {error}"))?;
		let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
			.await
			.map_err(|error| error.to_string())?;
		// Ends when the answer was read or dropped.
		tokio::spawn(async move {
			let _ = connection.await;
		});
		let authority = match url.port() {
			Some(port) => format!("{host}:{port}"),
			None => host.to_string(),
		};
		let request = hyper::Request::get(&url[url::Position::BeforePath..url::Position::AfterQuery])
			.header(header::HOST, authority)
			.header(header::USER_AGENT, concat!("Pyroshine/", env!("CARGO_PKG_VERSION")))
			.header(header::ACCEPT, accept)
			.body(Empty::<Bytes>::new())
			.map_err(|error| error.to_string())?;
		sender.send_request(request).await.map_err(|error| error.to_string())
	}
}
