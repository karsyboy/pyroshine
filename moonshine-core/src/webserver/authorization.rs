//! Who may use an endpoint: paired clients. Nothing here trusts a caller for being on this host.

use http_body_util::Full;
use hyper::{Response, body::Bytes};
use std::net::IpAddr;

use super::Webserver;
use super::responses::{bad_request, unauthorized};

impl Webserver {
	/// Verify that the connecting client has presented a TLS certificate
	/// that belongs to a paired client. Returns the certificate's fingerprint,
	/// which names the client to everything after this, or a 401 response.
	#[allow(clippy::result_large_err)]
	pub(super) fn verify_paired_client<'a>(
		&self,
		peer_cert_fingerprint: &'a Option<String>,
		peer: IpAddr,
	) -> Result<&'a str, Response<Full<Bytes>>> {
		match peer_cert_fingerprint {
			Some(fingerprint) => match self.client_manager.is_cert_paired(fingerprint) {
				Ok(true) => {
					self.client_manager.record_seen(fingerprint, peer);
					Ok(fingerprint)
				},
				Ok(false) => {
					tracing::warn!("Client certificate not recognized (fingerprint: {fingerprint})");
					Err(unauthorized("Client certificate is not from a paired client."))
				},
				Err(error) => {
					tracing::error!(%error, "Cannot verify a client certificate");
					Err(bad_request("Failed to verify client certificate.".to_string()))
				},
			},
			None => {
				tracing::warn!("No client certificate provided for protected endpoint.");
				Err(unauthorized("No client certificate provided."))
			},
		}
	}
}
