//! Who may use an endpoint: operators on this host and paired clients.

use http_body_util::Full;
use hyper::{
	Request, Response, StatusCode,
	body::Bytes,
	header::{self},
};
use std::net::{IpAddr, SocketAddr};

use super::Webserver;
use super::responses::{bad_request, unauthorized};

impl Webserver {
	/// Operator approval is a host-local administrative action served on the
	/// client-reachable HTTP listener; reject anything else with 403.
	pub(super) fn verify_operator(
		&self,
		request: &Request<hyper::body::Incoming>,
		peer_address: SocketAddr,
	) -> Option<Response<Full<Bytes>>> {
		let reason = authorize_operator_request(peer_address, request.headers(), self.webserver_config.port).err()?;
		tracing::warn!(%peer_address, reason, "Rejected pairing approval request");
		Some(
			Response::builder()
				.status(StatusCode::FORBIDDEN)
				.body(Full::new(Bytes::from(
					"Pairing approval is only available from the host itself (http://localhost).",
				)))
				.unwrap(),
		)
	}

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

/// Authorize a request to the operator route (`POST /unpair`). It can only
/// remove trust, never grant it.
///
/// - The peer must be loopback.
/// - `Host` must name a loopback host on our port, defeating DNS rebinding of
///   an attacker domain to 127.0.0.1.
/// - Browser metadata, when present, must describe a same-origin request on a
///   loopback origin, so another website cannot revoke a client through the
///   operator's browser (CSRF). Non-browser clients (curl) send neither header.
pub(super) fn authorize_operator_request(
	peer: SocketAddr,
	headers: &header::HeaderMap,
	port: u16,
) -> Result<(), &'static str> {
	if !peer.ip().to_canonical().is_loopback() {
		return Err("non-loopback peer");
	}
	let host = headers
		.get(header::HOST)
		.and_then(|value| value.to_str().ok())
		.ok_or("missing Host")?;
	if !is_loopback_authority(host, port) {
		return Err("non-loopback Host");
	}
	if let Some(origin) = headers.get(header::ORIGIN) {
		let origin = origin.to_str().map_err(|_| "invalid Origin")?;
		let authority = origin.strip_prefix("http://").ok_or("cross-origin request")?;
		if !is_loopback_authority(authority, port) {
			return Err("cross-origin request");
		}
	}
	if let Some(site) = headers.get("sec-fetch-site")
		&& !matches!(site.as_bytes(), b"same-origin" | b"none")
	{
		return Err("cross-site request");
	}
	Ok(())
}

/// Whether `authority` (`host[:port]`) names a loopback host on `port`.
fn is_loopback_authority(authority: &str, port: u16) -> bool {
	let (host, authority_port) = match authority.strip_prefix('[') {
		Some(bracketed) => match bracketed.split_once(']') {
			Some((host, "")) => (host, None),
			Some((host, rest)) => match rest.strip_prefix(':') {
				Some(port) => (host, Some(port)),
				None => return false,
			},
			None => return false,
		},
		None => match authority.rsplit_once(':') {
			Some((host, port)) => (host, Some(port)),
			None => (authority, None),
		},
	};
	let port_matches = match authority_port {
		Some(authority_port) => authority_port.parse::<u16>().is_ok_and(|value| value == port),
		None => port == 80,
	};
	let loopback = host.eq_ignore_ascii_case("localhost")
		|| host.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback());
	port_matches && loopback
}
