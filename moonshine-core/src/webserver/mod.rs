use crate::tls::TlsError;
use std::{convert::Infallible, net::SocketAddr};

use async_shutdown::ShutdownManager;
use http_body_util::{BodyExt, Full};
use hyper::{
	Method, Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
};

use crate::healthcheck::{CODEC_PYROWAVE, CODEC_PYROWAVE_444};
use crate::{
	ShutdownReason,
	app_scanner::Library,
	clients::{ClientManager, RevokeError},
	config::RuntimeConfig,
	ingress::Ingress,
	session::{frame_limit::FrameLimitConfig, manager::SessionManager},
	tls::TlsAcceptor,
};

use self::pairing::handle_pair_request;

mod bandwidth;
pub(crate) use bandwidth::{routed_interface, routed_link_mbps};
#[cfg(test)]
mod bandwidth_tests;
mod pairing;
#[cfg(test)]
mod security_tests;

mod applications;
mod authorization;
mod config;
mod parameters;
mod replacement;
mod responses;
mod server;
mod server_info;
mod session;

pub use self::config::WebserverConfig;
use self::replacement::ReplacementConfirmations;
pub(crate) use self::responses::escape_xml;
use self::responses::{bad_request, not_found, xml_error, xml_response};
pub(crate) use self::server::WebLimits;
use self::server::{MAX_HTTP_CONNECTIONS, bind_listener, operator_listen_address, resolve_listen_address};

#[derive(Clone)]
pub struct Webserver {
	probe_slots: std::sync::Arc<tokio::sync::Semaphore>,
	name: String,
	rtsp_port: u16,
	encryption_policy: crate::session::stream::encryption::EncryptionPolicy,
	webserver_config: WebserverConfig,
	/// The application catalog. Each request reads the snapshot current when
	/// it starts; a refresh never changes a request (or a session) in flight.
	library: Library,
	unique_id: String,
	client_manager: ClientManager,
	session_manager: SessionManager,
	server_certs: String,
	supported_codecs: u32,
	hdr_supported: bool,
	/// Configured default frame limit, described in `/serverinfo`.
	frame_limit: FrameLimitConfig,
	/// Pending confirmations of `/launch` replacing the running application.
	replacements: std::sync::Arc<std::sync::Mutex<ReplacementConfirmations>>,
	shutdown: ShutdownManager<ShutdownReason>,
	limits: WebLimits,
}

/// Why the GameStream web server did not start.
#[derive(Debug, thiserror::Error)]
pub enum WebserverError {
	#[error("cannot resolve the listen address {0}")]
	Address(String),
	#[error(transparent)]
	Tls(#[from] TlsError),
}

/// The identity this host presents to GameStream clients.
pub struct HostIdentity {
	pub unique_id: String,
	/// PEM text of the server certificate, which clients pin when pairing.
	pub certificate: String,
}

impl Webserver {
	pub fn new(
		runtime: &RuntimeConfig,
		identity: HostIdentity,
		library: Library,
		client_manager: ClientManager,
		session_manager: SessionManager,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, WebserverError> {
		let settings = &runtime.settings;
		let address = &settings.address;
		let server = Self {
			probe_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
			name: settings.name.clone(),
			rtsp_port: settings.stream.port,
			encryption_policy: settings.stream.encryption_policy(),
			webserver_config: settings.webserver.clone(),
			library,
			unique_id: identity.unique_id,
			client_manager,
			session_manager,
			server_certs: identity.certificate,
			supported_codecs: runtime.host.supported_codecs,
			hdr_supported: runtime.hdr_advertised(),
			frame_limit: settings.frame_limit.clone(),
			replacements: Default::default(),
			shutdown,
			limits: WebLimits::default(),
		};

		// Run HTTP webserver.
		let http_address = resolve_listen_address(address, server.webserver_config.port)?;
		server.spawn_listener("http", http_address, None, ShutdownReason::HttpShutdown);

		// Operator revocation (`POST /unpair`) is restricted to loopback peers.
		// When the configured address does not accept loopback connections,
		// give the operator a loopback-only listener on the same port. Failing
		// to bind it only disables local revocation, not the GameStream service.
		if let Some(operator_address) = operator_listen_address(http_address) {
			tokio::spawn({
				let server = server.clone();
				async move {
					let shutdown = server.shutdown.clone();
					let _ = shutdown
						.wrap_cancel(async move {
							let listener = bind_listener(operator_address).map_err(|e| {
								tracing::warn!(
									"Failed to bind the local revocation listener on {operator_address}: {e}"
								)
							})?;
							tracing::debug!("Local revocation available on {operator_address}");
							let ingress = Ingress::new("http-operator", MAX_HTTP_CONNECTIONS, server.shutdown.clone());
							server.serve_listener(listener, None, ingress).await
						})
						.await;
				}
			});
		}

		// Run HTTPS webserver.
		let https_address = resolve_listen_address(address, server.webserver_config.port_https)?;
		let acceptor = TlsAcceptor::from_config(
			server.webserver_config.certificate.clone(),
			server.webserver_config.private_key.clone(),
		)?;
		server.spawn_listener(
			"https",
			https_address,
			Some(std::sync::Arc::new(acceptor)),
			ShutdownReason::HttpsShutdown,
		);

		Ok(server)
	}

	async fn serve(
		&self,
		request: Request<hyper::body::Incoming>,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: Option<String>,
	) -> Result<Response<bandwidth::ResponseBody>, Infallible> {
		let params = request
			.uri()
			.query()
			.map(|v| url::form_urlencoded::parse(v.as_bytes()).into_owned().collect())
			.unwrap_or_default();

		tracing::debug!("Received {} request for {}.", request.method(), request.uri().path());

		// Drain in-flight launch/resume/cancel operations before revoking trust
		// and stopping sessions. Requests starting afterward recheck durable trust.
		let _authorization = if https && matches!(request.uri().path(), "/launch" | "/resume" | "/cancel") {
			Some(self.client_manager.authorization_gate.read().await)
		} else {
			None
		};
		let response = if https {
			match (request.method(), request.uri().path()) {
				(&Method::GET, "/serverinfo") => {
					self.server_info(
						local_address,
						peer_address,
						mac_address,
						https,
						peer_cert_fingerprint.as_ref(),
					)
					.await
				},
				(&Method::GET, "/pyrowave-bandwidth-probe") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					if self.supported_codecs & (CODEC_PYROWAVE | CODEC_PYROWAVE_444) == 0 {
						return Ok(not_found().map(BodyExt::boxed_unsync));
					}
					// Explicit calibration is unavailable during a session so a
					// bulk download never competes with interactive streaming.
					if self.session_manager.get_session_context().await.is_some() {
						return Ok(Response::builder()
							.status(StatusCode::CONFLICT)
							.body(Full::new(Bytes::from_static(
								b"End the stream before bandwidth calibration",
							)))
							.unwrap()
							.map(BodyExt::boxed_unsync));
					}
					let Ok(permit) = self.probe_slots.clone().try_acquire_owned() else {
						return Ok(Response::builder()
							.status(StatusCode::TOO_MANY_REQUESTS)
							.body(Full::new(Bytes::new()))
							.unwrap()
							.map(BodyExt::boxed_unsync));
					};
					return Ok(bandwidth::response(permit));
				},
				// UDP bandwidth calibration (see `crate::calibration`). Like the HTTPS
				// probe it is refused during a session; a session start preempts it.
				(&Method::GET, "/pyroshine-udp-probe") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					if self.session_manager.get_session_context().await.is_some() {
						return Ok(
							xml_error(409, "End the stream before bandwidth calibration").map(BodyExt::boxed_unsync)
						);
					}
					let link = crate::calibration::host_link_mbps(local_address, peer_address.ip());
					let video_encryption = self.encryption_policy.mode_for(peer_address.ip())
						!= crate::session::stream::encryption::EncryptionMode::Never;
					match self
						.session_manager
						.calibration()
						.start(
							&params,
							peer_cert_fingerprint.as_deref().unwrap_or_default(),
							peer_address,
							link,
							video_encryption,
						)
						.await
					{
						Ok(reply) => xml_response(reply.to_xml()),
						Err(error) => xml_error(error.status, &error.message),
					}
				},
				(&Method::GET, "/pyroshine-udp-probe-result") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					match self
						.session_manager
						.calibration()
						.result(&params, peer_cert_fingerprint.as_deref().unwrap_or_default())
						.await
					{
						Ok(xml) => xml_response(xml),
						Err(error) => xml_error(error.status, &error.message),
					}
				},
				(&Method::GET, "/applist") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.app_list()
				},
				(&Method::GET, "/appasset") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.app_asset(params).await
				},
				(&Method::GET, "/pair") => {
					if !self.webserver_config.enable_pairing {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(bad_request("Pairing is disabled.".to_string()).map(BodyExt::boxed_unsync));
					}
					handle_pair_request(
						request,
						params,
						local_address,
						peer_address,
						&self.server_certs,
						&self.client_manager,
						self.limits.pairing_approval_timeout,
						&self.shutdown,
					)
					.await
				},
				(&Method::GET, "/unpair") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					// TLS self-revocation targets the authenticated credential, never a
					// caller-supplied uniqueid or fingerprint.
					self.unpair(None, peer_cert_fingerprint.as_deref()).await
				},
				(&Method::GET, "/launch") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.launch(params, local_address, peer_address, peer_cert_fingerprint.clone())
						.await
				},
				(&Method::GET, "/resume") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.resume(params, local_address, peer_address, peer_cert_fingerprint.clone())
						.await
				},
				(&Method::GET, "/cancel") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.cancel(params).await
				},
				(&Method::GET, "/bitrate") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint, peer_address.ip()) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.set_live_bitrate(params, peer_address).await
				},
				(method, uri) => {
					tracing::warn!("Unhandled {method} request with URI '{uri}'");
					not_found()
				},
			}
		} else {
			match (request.method(), request.uri().path()) {
				(&Method::GET, "/serverinfo") => {
					self.server_info(
						local_address,
						peer_address,
						mac_address,
						https,
						peer_cert_fingerprint.as_ref(),
					)
					.await
				},
				(&Method::GET, "/pair") => {
					if !self.webserver_config.enable_pairing {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(bad_request("Pairing is disabled.".to_string()).map(BodyExt::boxed_unsync));
					}
					handle_pair_request(
						request,
						params,
						local_address,
						peer_address,
						&self.server_certs,
						&self.client_manager,
						self.limits.pairing_approval_timeout,
						&self.shutdown,
					)
					.await
				},
				// The loopback PIN page trusted any local process and user; approval
				// now needs the web interface's administrator sign-in, the tray or
				// `pyroshine pair` (all through the management operations).
				(&Method::GET, "/pin") | (&Method::POST, "/submit-pin") => self.operator_page_moved(),
				(&Method::POST, "/unpair") => {
					if let Some(resp) = self.verify_operator(&request, peer_address) {
						return Ok(resp.map(BodyExt::boxed_unsync));
					}
					self.unpair(
						params.get("uniqueid").map(String::as_str),
						params.get("fingerprint").map(String::as_str),
					)
					.await
				},
				(method, uri) => {
					tracing::warn!("Unhandled {method} request with URI '{uri}'");
					not_found()
				},
			}
		};

		Ok(response.map(BodyExt::boxed_unsync))
	}

	fn operator_page_moved(&self) -> Response<Full<Bytes>> {
		let message = match self.client_manager.operator_page() {
			Some(page) => format!(
				"Pairing requests are approved in the Pyroshine web interface: open {page} on the host, \
				 or run `pyroshine pair`."
			),
			None => "Pairing requests are approved with `pyroshine pair` on the host.".to_string(),
		};
		Response::builder()
			.status(StatusCode::GONE)
			.header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
			.header(header::CACHE_CONTROL, "no-store")
			.body(Full::new(Bytes::from(message)))
			.unwrap()
	}

	async fn unpair(&self, id: Option<&str>, fingerprint: Option<&str>) -> Response<Full<Bytes>> {
		match self
			.client_manager
			.revoke_and_stop_session(&self.session_manager, id, fingerprint)
			.await
		{
			Ok(()) => {},
			Err(RevokeError::SessionStopFailed) => {
				return bad_request("Trust revoked, but session shutdown failed.".to_string());
			},
			Err(RevokeError::NotRevoked) => {
				return bad_request(
					"Revocation failed or credential not found; legacy clients require fingerprint.".to_string(),
				);
			},
		}
		let xml = r#"<root status_code="200"/>"#;
		let mut response = Response::new(Full::new(Bytes::from(xml)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}
}
