//! Who may use an endpoint: paired clients. Nothing here trusts a caller for being on this host.

use http_body_util::Full;
use hyper::{Response, body::Bytes};
use std::net::IpAddr;

use super::Webserver;
use super::responses::{bad_request, unauthorized};

impl Webserver {
	/// Verify that the connecting client has presented a TLS certificate
	/// that belongs to a paired client. Returns `None` if authorized,
	/// or `Some(response)` with a 401 response if not.
	pub(super) fn verify_paired_client(
		&self,
		peer_cert_fingerprint: &Option<String>,
		peer: IpAddr,
	) -> Option<Response<Full<Bytes>>> {
		match peer_cert_fingerprint {
			Some(fingerprint) => match self.client_manager.is_cert_paired(fingerprint) {
				Ok(true) => {
					self.client_manager.record_seen(fingerprint, peer);
					None
				},
				Ok(false) => {
					tracing::warn!("Client certificate not recognized (fingerprint: {fingerprint})");
					Some(unauthorized("Client certificate is not from a paired client."))
				},
				Err(error) => {
					tracing::error!(%error, "Cannot verify a client certificate");
					Some(bad_request("Failed to verify client certificate.".to_string()))
				},
			},
			None => {
				tracing::warn!("No client certificate provided for protected endpoint.");
				Some(unauthorized("No client certificate provided."))
			},
		}
	}
}
