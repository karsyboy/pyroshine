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
	extensions::HostOffers,
	hardware_metrics::HardwareMetrics,
	ingress::Ingress,
	session::{frame_limit::FrameLimitConfig, manager::SessionManager, status::SessionPhase},
	tls::TlsAcceptor,
};

use self::pairing::Pairing;

mod bandwidth;
mod udp_probe;
pub(crate) use bandwidth::{jumbo_video_packet, routed_interface, routed_link_mbps};
#[cfg(test)]
mod bandwidth_tests;
#[cfg(test)]
mod device_approval_tests;
#[cfg(test)]
mod native_api_tests;
mod pairing;
mod pake;
#[cfg(test)]
mod pake_tests;
#[cfg(test)]
mod security_tests;

mod applications;
mod authorization;
pub(crate) mod clipboard;
mod config;
mod device_approval;
pub(crate) mod files;
mod hub;
mod launch_curtain;
mod link_probe;
mod listening;
mod native_api;
mod network_path;
mod parameters;
mod power;
mod replacement;
mod responses;
mod server;
mod server_info;
mod session;
mod stream_doctor;
mod usb_tunnel;
mod wake;

pub use self::config::WebserverConfig;
pub(crate) use self::link_probe::VERSION as BANDWIDTH_PROBE_VERSION;
use self::replacement::ReplacementConfirmations;
use self::responses::{Rejection, bad_request, json_error, json_response, not_found};
pub(crate) use self::server::WebLimits;
use self::server::{MAX_HTTP_CONNECTIONS, bind_listener, operator_listen_address, resolve_listen_address};

type Params = std::collections::HashMap<String, String>;

/// HTTPS routes only a paired client may use.
const PAIRED_ROUTES: &[&str] = &[
	"/serverinfo",
	"/pair",
	"/applist",
	"/appasset",
	"/launch",
	"/resume",
	"/cancel",
	"/bitrate",
	"/unpair",
	"/api/hardware-metrics",
	network_path::PATH,
];

const END_STREAM_FIRST: &str = "End the stream before bandwidth calibration";

/// The connection a request came in on.
#[derive(Clone)]
struct Caller {
	address: SocketAddr,
	/// The address of this host the client connected to, and its interface's MAC.
	local_address: Option<SocketAddr>,
	mac_address: Option<String>,
	https: bool,
	/// Fingerprint of the TLS certificate the client presented.
	fingerprint: Option<String>,
	/// The HTTPS connection's socket, for the bandwidth probe to adjust.
	socket: Option<std::sync::Arc<std::os::fd::OwnedFd>>,
}

#[derive(Clone)]
pub struct Webserver {
	probe_slots: std::sync::Arc<tokio::sync::Semaphore>,
	link_probe_slots: std::sync::Arc<tokio::sync::Semaphore>,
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
	hardware_metrics: HardwareMetrics,
	/// Configured default frame limit, described in `/serverinfo`.
	frame_limit: FrameLimitConfig,
	offers: HostOffers,
	/// The names of the configured PC commands, in order.
	pc_commands: std::sync::Arc<[String]>,
	power: std::sync::Arc<crate::power::Power>,
	/// Pending confirmations of `/launch` replacing the running application.
	replacements: std::sync::Arc<std::sync::Mutex<ReplacementConfirmations>>,
	shutdown: ShutdownManager<ShutdownReason>,
	video: VideoNetwork,
	/// The test of the way to a client with UDP packets.
	udp_probes: udp_probe::UdpProbes,
	files: std::sync::Arc<files::Files>,
	/// The stream profiles that clients keep here.
	hub: std::sync::Arc<hub::Hub>,
	/// What clients last switched for their listeners.
	listening_choices: std::sync::Arc<listening::ListeningChoices>,
	limits: WebLimits,
}

/// What clients are told about the video stream's packets.
#[derive(Clone, Copy, Debug)]
struct VideoNetwork {
	port: u16,
	max_packet_size: usize,
	fec_percentage: u8,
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
		let hub = hub::Hub::beside(client_manager.persistent_state().path());
		let server = Self {
			files: std::sync::Arc::new(files::Files::new(settings.files.clone())),
			hub: std::sync::Arc::new(hub),
			probe_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
			link_probe_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(link_probe::SLOTS)),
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
			hardware_metrics: HardwareMetrics::new(&runtime.host.gpu_name),
			frame_limit: settings.frame_limit.clone(),
			offers: HostOffers {
				picture: runtime.picture_offers(),
				..HostOffers::from(&**settings)
			},
			pc_commands: settings
				.stream
				.control
				.commands
				.iter()
				.map(|command| command.name.clone())
				.collect(),
			power: Default::default(),
			replacements: Default::default(),
			video: VideoNetwork {
				port: settings.stream.video.port,
				max_packet_size: settings.stream.video.max_packet_size,
				fec_percentage: settings.stream.video.fec_percentage,
			},
			udp_probes: Default::default(),
			listening_choices: Default::default(),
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
							let served = async {
								let listener = bind_listener(operator_address)?;
								tracing::debug!("Local revocation available on {operator_address}");
								let ingress =
									Ingress::new("http-operator", MAX_HTTP_CONNECTIONS, server.shutdown.clone());
								server.serve_listener(listener, None, ingress).await
							};
							if let Err(error) = served.await {
								tracing::warn!(address = %operator_address, %error, "Local revocation is unavailable");
							}
						})
						.await;
				}
			});
		}

		// Run HTTPS webserver.
		let https_address = resolve_listen_address(address, server.webserver_config.port_https)?;
		let acceptor = TlsAcceptor::for_gamestream(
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
		caller: Caller,
	) -> Result<Response<bandwidth::ResponseBody>, Infallible> {
		let params: Params = request
			.uri()
			.query()
			.map(|v| url::form_urlencoded::parse(v.as_bytes()).into_owned().collect())
			.unwrap_or_default();
		let method = request.method().clone();
		let path = request.uri().path().to_string();
		tracing::debug!("Received {method} request for {path}.");

		let response = match (&method, path.as_str()) {
			(&Method::GET, "/serverinfo") if !caller.https => self.server_info(&caller).await,
			(&Method::GET, "/pair") if !caller.https => self.pair(params, &caller).await,
			(&Method::GET, "/pyrowave-bandwidth-probe") if caller.https => {
				return Ok(self.bandwidth_probe(&caller).await);
			},
			(&Method::GET, udp_probe::PATH) if caller.https => {
				return Ok(self.udp_probe(&params, &caller).await);
			},
			(&Method::GET, link_probe::PATH) if caller.https => {
				return Ok(self.link_probe(params.get("bytes").map(String::as_str), &caller).await);
			},
			(_, path) if caller.https && path.strip_prefix(native_api::PREFIX).is_some_and(files::serves) => {
				return Ok(self.file_request(request, &caller).await);
			},
			(_, path) if caller.https && path.starts_with(native_api::PREFIX) => {
				self.native_api(request, &caller).await
			},
			(_, pake::START | pake::FINISH) if caller.https => self.pair_with_pake(request, &caller).await,
			(_, clipboard::PATH) if caller.https => self.clipboard(request, params, &caller).await,
			(_, power::SLEEP_OFFER | power::SLEEP) if caller.https => self.sleep_action(request, &caller).await,
			(&Method::GET, path) if caller.https && PAIRED_ROUTES.contains(&path) => {
				self.serve_paired(path, params, &caller).await
			},
			// The loopback PIN page trusted any local process and user; approval
			// now needs the web interface's administrator sign-in, the tray or
			// `pyroshine pair` (all through the management operations).
			(&Method::GET, "/pin") | (&Method::POST, "/submit-pin") if !caller.https => self.operator_page_moved(),
			(&Method::POST, "/unpair") if !caller.https => match self.verify_operator(&request, caller.address) {
				Some(refusal) => refusal,
				None => {
					let param = |name: &str| params.get(name).map(String::as_str);
					self.unpair(param("uniqueid"), param("fingerprint")).await
				},
			},
			_ => {
				tracing::warn!("Unhandled {method} request with URI '{path}'");
				not_found()
			},
		};
		Ok(response.map(BodyExt::boxed_unsync))
	}

	/// Initial pairing runs over HTTP. The HTTPS confirmation uses the
	/// credential registered at the end of the HTTP exchange.
	async fn pair(&self, params: Params, caller: &Caller) -> Response<Full<Bytes>> {
		if !self.webserver_config.enable_pairing {
			tracing::warn!("Pairing is disabled in configuration.");
			return bad_request("Pairing is disabled.".to_string());
		}
		self.pairing(caller).handle(params).await
	}

	fn pairing(&self, caller: &Caller) -> Pairing<'_> {
		Pairing {
			local_address: caller.local_address,
			peer_address: caller.address,
			server_certificate: &self.server_certs,
			clients: &self.client_manager,
			approval_timeout: self.limits.pairing_approval_timeout,
			shutdown: &self.shutdown,
		}
	}

	/// [`PAIRED_ROUTES`], for a client whose certificate is trusted.
	async fn serve_paired(&self, path: &str, params: Params, caller: &Caller) -> Response<Full<Bytes>> {
		// Drain in-flight launch/resume/cancel operations before revoking trust
		// and stopping sessions. Requests starting afterward recheck durable trust.
		let _authorization = if matches!(path, "/launch" | "/resume" | "/cancel") {
			Some(self.client_manager.authorization_gate.read().await)
		} else {
			None
		};
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			// Moonlight reads the status from XML for host discovery and
			// pairing confirmation. Keep the existing errors on other routes.
			return if matches!(path, "/serverinfo" | "/pair") {
				responses::xml_error(refusal.status().as_u16(), "Client certificate is not authorized.")
			} else {
				refusal
			};
		}
		let fingerprint = caller.fingerprint.as_deref().unwrap_or_default();
		if path == "/launch" && !self.client_manager.permissions(fingerprint).launch {
			return Rejection::new(403, "This device may not start applications on this PC").response();
		}
		match path {
			"/serverinfo" => self.server_info(caller).await,
			"/pair" => self.pair(params, caller).await,
			"/applist" => self.app_list(),
			"/appasset" => self.app_asset(params).await,
			// TLS self-revocation targets the authenticated credential, never a
			// caller-supplied uniqueid or fingerprint.
			"/unpair" => self.unpair(None, Some(fingerprint)).await,
			"/launch" => {
				self.launch(params, caller.local_address, caller.address, caller.fingerprint.clone())
					.await
			},
			"/resume" => {
				self.resume(params, caller.local_address, caller.address, caller.fingerprint.clone())
					.await
			},
			"/cancel" => self.cancel(fingerprint).await,
			"/bitrate" => self.set_live_bitrate(params, fingerprint).await,
			network_path::PATH => json_response(StatusCode::OK, &network_path::answer(caller.address.ip()).await),
			"/api/hardware-metrics" => self.read_hardware_metrics(fingerprint).await,
			_ => not_found(),
		}
	}

	/// CPU and GPU load for the overlay of the client that is streaming.
	async fn read_hardware_metrics(&self, fingerprint: &str) -> Response<Full<Bytes>> {
		let Some(gpu) = self.session_manager.stream_gpu(fingerprint).await else {
			return json_error(StatusCode::CONFLICT, "An active video stream is required");
		};
		match self.hardware_metrics.sample(gpu).await {
			Some(sample) => json_response(StatusCode::OK, &sample),
			None => json_error(StatusCode::SERVICE_UNAVAILABLE, "Hardware metrics timed out"),
		}
	}

	/// The HTTPS bulk download a PyroWave client estimates its bandwidth with.
	async fn bandwidth_probe(&self, caller: &Caller) -> Response<bandwidth::ResponseBody> {
		let refuse = |status, message: &'static str| {
			Response::builder()
				.status(status)
				.body(Full::new(Bytes::from_static(message.as_bytes())))
				.expect("a static response")
				.map(BodyExt::boxed_unsync)
		};
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal.map(BodyExt::boxed_unsync);
		}
		if self.supported_codecs & (CODEC_PYROWAVE | CODEC_PYROWAVE_444) == 0 {
			return not_found().map(BodyExt::boxed_unsync);
		}
		// Explicit calibration is unavailable during a session so a
		// bulk download never competes with interactive streaming.
		if self.session_manager.get_session_context().await.is_some() {
			return refuse(StatusCode::CONFLICT, END_STREAM_FIRST);
		}
		match self.probe_slots.clone().try_acquire_owned() {
			Ok(permit) => bandwidth::response(permit),
			Err(_) => refuse(StatusCode::TOO_MANY_REQUESTS, ""),
		}
	}

	/// The test of the way to the client with UDP packets, while nothing streams.
	async fn udp_probe(&self, params: &Params, caller: &Caller) -> Response<bandwidth::ResponseBody> {
		let refuse = |status, message| json_error(status, message).map(BodyExt::boxed_unsync);
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal.map(BodyExt::boxed_unsync);
		}
		let Some(request) = udp_probe::Request::parse(params) else {
			return refuse(
				StatusCode::BAD_REQUEST,
				"The network test's settings are outside its limits",
			);
		};
		let Some(local) = caller.local_address else {
			return refuse(
				StatusCode::SERVICE_UNAVAILABLE,
				"The network test needs a direct connection",
			);
		};
		if self.session_manager.get_session_context().await.is_some() {
			return refuse(StatusCode::CONFLICT, END_STREAM_FIRST);
		}
		let Some((port, answer)) = self
			.udp_probes
			.start(request, local.ip(), caller.address.ip(), self.video.port)
		else {
			return refuse(StatusCode::TOO_MANY_REQUESTS, "Another network test runs");
		};
		Response::builder()
			.header(header::CONTENT_TYPE, "application/xml")
			.header(header::CACHE_CONTROL, "no-store")
			.header(udp_probe::PORT_HEADER, port)
			.body(answer.boxed_unsync())
			.expect("a valid response")
	}

	/// The HTTPS download a client chooses its first bitrate by.
	async fn link_probe(&self, bytes: Option<&str>, caller: &Caller) -> Response<bandwidth::ResponseBody> {
		let refuse = |status, message| json_error(status, message).map(BodyExt::boxed_unsync);
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return refusal.map(BodyExt::boxed_unsync);
		}
		let Some(bytes) = link_probe::requested(bytes) else {
			return refuse(StatusCode::BAD_REQUEST, "The number of bytes is not a number");
		};
		// It would disturb whoever plays.
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		if self.session_manager.client_session(client).await.0 == SessionPhase::Streaming {
			return refuse(StatusCode::CONFLICT, "A stream is running");
		}
		let Ok(permit) = self.link_probe_slots.clone().try_acquire_owned() else {
			return refuse(StatusCode::TOO_MANY_REQUESTS, "Other devices are measuring");
		};
		if let Some(socket) = &caller.socket {
			link_probe::limit_unsent(std::os::fd::AsFd::as_fd(&**socket));
		}
		link_probe::response(bytes, permit)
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
