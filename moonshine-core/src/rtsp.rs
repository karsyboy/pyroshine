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
use crate::healthcheck::{CODEC_AV1_MAIN10, CODEC_HEVC_MAIN10, CODEC_HEVC_MAIN10_HLG, CODEC_HEVC_REXT_10444};
use crate::ingress::{Ingress, Listener};
use crate::session::authorization::canonical_ip;
use crate::session::failure::Problem;
use crate::session::manager::SessionManager;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::encryption::{EncryptionMode, EncryptionPolicy};
use crate::session::stream::video::transport::link_budget::HostRoute;
use crate::session::stream::video::{EncoderBackend, EncoderTable, VideoStreamConfig};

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
	dynamic_hdr_profiles: u32,
	dolby_vision: bool,
	packed_hdr10_plus: bool,
	packed_chroma: crate::session::stream::video::packed_chroma::ProbedModes,
	limits: RtspLimits,
	/// Looks up the route to a client; replaced in tests.
	route_to: fn(IpAddr) -> HostRoute,
}

fn dynamic_hdr_profiles(encoders: &EncoderTable) -> u32 {
	// AV1 T.35 OBUs are written after encode on every backend. HEVC dynamic
	// metadata remains limited to the exact profiles probed through NVENC.
	let av1 = encoders.get(CODEC_AV1_MAIN10).map_or(0, |_| CODEC_AV1_MAIN10);
	[CODEC_HEVC_MAIN10, CODEC_HEVC_MAIN10_HLG, CODEC_HEVC_REXT_10444]
		.into_iter()
		.filter(|&bit| encoders.get(bit) == Some(EncoderBackend::Nvenc))
		.fold(av1, |mask, bit| mask | bit)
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
			dynamic_hdr_profiles: dynamic_hdr_profiles(&runtime.host.encoder_table),
			dolby_vision: settings.compositor.hdr && settings.compositor.dolby_vision,
			packed_hdr10_plus: runtime.host.encoder_table.packed_hdr10_plus,
			packed_chroma: runtime.host.encoder_table.packed_chroma(),
			limits: RtspLimits::default(),
			route_to: HostRoute::to,
		};

		tokio::spawn({
			let server = server.clone();
			async move {
				let ingress = Ingress::new("rtsp", MAX_RTSP_CONNECTIONS, shutdown.clone());
				let _ = shutdown
					.wrap_cancel(shutdown.wrap_trigger_shutdown(ShutdownReason::RtspShutdown, {
						let server = server.clone();
						async move {
							if let Err(error) = server.listen(ingress).await {
								tracing::error!(address = server.address, port = server.rtsp_port, %error, "The RTSP server cannot accept connections");
							}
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
			dynamic_hdr_profiles: 0,
			dolby_vision: false,
			packed_hdr10_plus: false,
			packed_chroma: Default::default(),
			limits,
			route_to: HostRoute::to,
		}
	}

	async fn listen(&self, ingress: Ingress) -> std::io::Result<()> {
		let address = self.address.parse::<IpAddr>().map_err(std::io::Error::other)?;
		let listener = TcpListener::bind((address, self.rtsp_port)).await?;
		tracing::debug!("RTSP server listening on {address}:{}", self.rtsp_port);
		self.serve_listener(listener, ingress).await
	}

	/// Accept connections, each handled in its own bounded, cancellable task.
	pub(crate) async fn serve_listener(&self, listener: impl Listener, ingress: Ingress) -> std::io::Result<()> {
		loop {
			let (connection, address) = ingress.accept(&listener).await?;
			tracing::trace!("Accepted connection from {}", address);

			let Some(permit) = ingress.admit(address) else {
				continue;
			};
			let server = self.clone();
			permit.spawn(async move {
				if let Err(reason) = server.handle_connection(connection, address).await {
					tracing::warn!(%address, "Dropped an RTSP connection: {reason}");
				}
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

	async fn handle_connection(&self, mut connection: TcpStream, address: SocketAddr) -> Result<(), String> {
		// Gate RTSP access and snapshot the matching key generation atomically.
		let Some((grant, rtsp_keys)) = self.session_manager.authorize_rtsp(canonical_ip(address.ip())).await else {
			return Err("no session is authorized for this client".into());
		};
		if rtsp_keys.is_none() && self.encryption_policy.mode_for(grant.client_ip()) == EncryptionMode::Mandatory {
			return Err("plaintext RTSP, but encryption is mandatory".into());
		}
		let read = async {
			match &rtsp_keys {
				Some(keys) => secure::read(&mut connection, keys).await,
				None => read_rtsp_request(&mut connection).await,
			}
		};
		let request = match tokio::time::timeout(self.limits.request_timeout, read).await {
			Ok(Ok(request)) => request,
			Ok(Err(error)) => return Err(format!("the request was rejected ({error:?})")),
			Err(_) => return Err("the request was not received in time".into()),
		};
		let request = normalize_request_target(request);

		let (message, _consumed) =
			rtsp_types::Message::parse(&request).map_err(|e| format!("the request is not RTSP ({e})"))?;

		let response = match message {
			rtsp_types::Message::Request(ref request) => {
				tracing::debug!("Received RTSP {:?} request", request.method());

				let cseq: i32 = request
					.header(&headers::CSEQ)
					.ok_or("the request has no CSeq header")?
					.as_str()
					.parse()
					.map_err(|e| format!("the CSeq header is not a number ({e})"))?;

				match request.method() {
					Method::Announce => self.handle_announce_request(request, cseq, &grant).await,
					Method::Describe => self.handle_describe_request(request, cseq, &grant).await.into(),
					Method::Options => self.handle_options_request(request, cseq).into(),
					Method::Setup => self.handle_setup_request(request, cseq, &grant).into(),
					Method::Play => self.handle_play_request(request, cseq, &grant).await.into(),
					method => {
						tracing::warn!("Received request with unsupported method {:?}", method);
						rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest).into()
					},
				}
			},
			_ => {
				tracing::warn!("Unknown RTSP message type received");
				rtsp_response(0, rtsp_types::Version::V2_0, rtsp_types::StatusCode::BadRequest).into()
			},
		};

		tracing::debug!(encrypted = rtsp_keys.is_some(), "Sending RTSP response");

		let mut buffer = response
			.serialize()
			.map_err(|e| format!("the response cannot be serialized ({e})"))?;

		if let Some(keys) = &rtsp_keys {
			buffer =
				secure::seal(&buffer, keys).map_err(|error| format!("the response cannot be sealed ({error:?})"))?;
		}

		let respond = async {
			connection.write_all(&buffer).await?;
			// For some reason, Moonlight expects a connection per request, so we close the connection here.
			connection.shutdown().await
		};
		match tokio::time::timeout(self.limits.response_timeout, respond).await {
			Ok(result) => result.map_err(|e| format!("the response could not be sent ({e})")),
			Err(_) => Err("the response was not delivered in time".into()),
		}
	}
}

#[cfg(test)]
mod tests;
