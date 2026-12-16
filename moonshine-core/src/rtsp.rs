use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use rtsp_types::Method;
use rtsp_types::headers;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

use crate::ShutdownReason;
use crate::config::RuntimeConfig;
use crate::ingress::Ingress;
use crate::session::authorization::canonical_ip;
use crate::session::failure::Problem;
use crate::session::manager::SessionManager;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::encryption::{EncryptionMode, EncryptionPolicy};
use crate::session::stream::video::VideoStreamConfig;

mod secure;

mod announce;
mod capabilities;
mod framing;
mod requests;
mod responses;
mod sdp;

pub(crate) use self::announce::reference_frames;
#[cfg(test)]
pub(crate) use self::capabilities::pyrowave_profiles;
use self::framing::{normalize_request_target, read_rtsp_request};
use self::responses::rtsp_response;

/// Concurrent RTSP connections. Moonlight sends one request per connection,
/// sequentially; the headroom only absorbs abandoned connections.
const MAX_RTSP_CONNECTIONS: usize = 16;

/// Deadlines for one RTSP connection.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RtspLimits {
	/// Time to receive the complete request after the connection is accepted.
	pub request_timeout: Duration,
	/// Time to deliver the response.
	pub response_timeout: Duration,
}

impl Default for RtspLimits {
	fn default() -> Self {
		Self {
			request_timeout: Duration::from_secs(10),
			response_timeout: Duration::from_secs(10),
		}
	}
}

#[derive(Clone)]
pub struct RtspServer {
	address: String,
	rtsp_port: u16,
	encryption_policy: EncryptionPolicy,
	video_config: VideoStreamConfig,
	audio_config: AudioStreamConfig,
	control_config: ControlStreamConfig,
	session_manager: SessionManager,
	supported_codecs: u32,
	limits: RtspLimits,
}

impl RtspServer {
	/// Serve RTSP on the configured address.
	pub fn new(
		runtime: &RuntimeConfig,
		session_manager: SessionManager,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let settings = &runtime.settings;
		let server = Self {
			address: settings.address.clone(),
			rtsp_port: settings.stream.port,
			encryption_policy: settings.stream.encryption_policy(),
			video_config: settings.stream.video.clone(),
			audio_config: settings.stream.audio.clone(),
			control_config: settings.stream.control.clone(),
			session_manager,
			supported_codecs: runtime.host.supported_codecs,
			limits: RtspLimits::default(),
		};

		tokio::spawn({
			let server = server.clone();
			async move {
				let ingress = Ingress::new("rtsp", MAX_RTSP_CONNECTIONS, shutdown.clone());
				let _ = shutdown
					.wrap_cancel(shutdown.wrap_trigger_shutdown(ShutdownReason::RtspShutdown, {
						let server = server.clone();
						async move {
							let ip = server
								.address
								.parse::<IpAddr>()
								.map_err(|e| tracing::error!("Failed to parse address '{}': {}", server.address, e))?;
							let socket_addr = SocketAddr::new(ip, server.rtsp_port);
							let listener = TcpListener::bind(socket_addr)
								.await
								.map_err(|e| tracing::error!("Failed to bind to address {}: {}", socket_addr, e))?;

							tracing::debug!("RTSP server listening on {}", socket_addr);
							server.serve_listener(listener, ingress).await
						}
					}))
					.await;

				tracing::debug!("RTSP server shutting down.");
			}
		});

		server
	}

	/// Server without a listener, for tests that drive [`Self::serve_listener`].
	#[cfg(test)]
	pub(crate) fn for_test(session_manager: SessionManager, limits: RtspLimits) -> Self {
		Self {
			address: "127.0.0.1".into(),
			rtsp_port: 0,
			encryption_policy: Default::default(),
			video_config: Default::default(),
			audio_config: Default::default(),
			control_config: Default::default(),
			session_manager,
			supported_codecs: 0,
			limits,
		}
	}

	/// Accept connections, each handled in its own bounded, cancellable task.
	pub(crate) async fn serve_listener(&self, listener: TcpListener, ingress: Ingress) -> Result<(), ()> {
		loop {
			let (connection, address) = listener
				.accept()
				.await
				.map_err(|e| tracing::error!("Failed to accept connection: {}", e))?;
			tracing::trace!("Accepted connection from {}", address);

			let Some(permit) = ingress.admit(address) else {
				continue;
			};
			let server = self.clone();
			permit.spawn(async move {
				let _ = server.handle_connection(connection, address).await;
			});
		}
	}

	/// Report a rejected negotiation to the operator. Clients show only the
	/// RTSP status (stock Moonlight: "RTSP ANNOUNCE failed: 400"); the cause
	/// reaches the web interface and the tray.
	fn report_rejection(&self, code: &'static str, message: impl Into<String>, hint: impl Into<String>) {
		self.session_manager
			.report_problem(Problem::new(code, message, Some(hint.into())));
	}

	async fn handle_connection(&self, mut connection: TcpStream, address: SocketAddr) -> Result<(), ()> {
		// Gate RTSP access and snapshot the matching key generation atomically.
		let Some((grant, rtsp_keys)) = self.session_manager.authorize_rtsp(canonical_ip(address.ip())).await else {
			tracing::warn!(
				"Rejected RTSP connection from {}: no session authorized for this client",
				address
			);
			return Ok(());
		};
		if rtsp_keys.is_none() && self.encryption_policy.mode_for(grant.client_ip()) == EncryptionMode::Mandatory {
			tracing::warn!(%address, "Rejected plaintext RTSP under mandatory encryption policy");
			return Err(());
		}
		let read = async {
			match &rtsp_keys {
				Some(keys) => secure::read(&mut connection, keys).await,
				None => read_rtsp_request(&mut connection).await,
			}
		};
		let request = match tokio::time::timeout(self.limits.request_timeout, read).await {
			Ok(Ok(request)) => request,
			Ok(Err(error)) => {
				tracing::warn!(%address, ?error, "Rejected RTSP request");
				return Err(());
			},
			Err(_) => {
				tracing::warn!(%address, "RTSP request was not received in time");
				return Err(());
			},
		};
		let request = normalize_request_target(request);

		let message = match rtsp_types::Message::parse(&request) {
			Ok((message, _consumed)) => message,
			Err(e) => {
				tracing::warn!("Failed to parse request as RTSP message: {}", e);
				return Err(());
			},
		};

		let response = match message {
			rtsp_types::Message::Request(ref request) => {
				tracing::debug!("Received RTSP {:?} request", request.method());

				let cseq: i32 = request
					.header(&headers::CSEQ)
					.ok_or_else(|| tracing::warn!("RTSP request has no CSeq header"))?
					.as_str()
					.parse()
					.map_err(|e| tracing::warn!("Failed to parse CSeq header: {}", e))?;

				match request.method() {
					Method::Announce => self.handle_announce_request(request, cseq, &grant).await,
					Method::Describe => self.handle_describe_request(request, cseq, &grant).await,
					Method::Options => self.handle_options_request(request, cseq),
					Method::Setup => self.handle_setup_request(request, cseq, &grant),
					Method::Play => self.handle_play_request(request, cseq, &grant).await,
					method => {
						tracing::warn!("Received request with unsupported method {:?}", method);
						rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
					},
				}
			},
			_ => {
				tracing::warn!("Unknown RTSP message type received");
				rtsp_response(0, rtsp_types::Version::V2_0, rtsp_types::StatusCode::BadRequest)
			},
		};

		tracing::debug!(encrypted = rtsp_keys.is_some(), "Sending RTSP response");

		let mut buffer = Vec::new();
		response
			.write(&mut buffer)
			.map_err(|e| tracing::warn!("Failed to serialize RTSP response: {}", e))?;

		if let Some(keys) = &rtsp_keys {
			buffer =
				secure::seal(&buffer, keys).map_err(|error| tracing::warn!(?error, "Failed to seal RTSP response"))?;
		}

		let respond = async {
			connection.write_all(&buffer).await?;
			// For some reason, Moonlight expects a connection per request, so we close the connection here.
			connection.shutdown().await
		};
		match tokio::time::timeout(self.limits.response_timeout, respond).await {
			Ok(Ok(())) => Ok(()),
			Ok(Err(e)) => {
				tracing::warn!("Failed to send RTSP response: {e}");
				Err(())
			},
			Err(_) => {
				tracing::warn!(%address, "RTSP response was not delivered in time");
				Err(())
			},
		}
	}
}

#[cfg(test)]
mod tests;
