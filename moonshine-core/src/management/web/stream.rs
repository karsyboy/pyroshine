//! Streaming to the browser over WebTransport: the web interface's Play page.
//!
//! The wire protocol, the frame sharding with Reed-Solomon parity and the send backpressure are
//! upstream Moonshine's (`ui/src/stream.rs`, by Hans Gaiser), so the browser code stays close to
//! upstream's. The session side is Pyroshine's: the browser owns an authorization generation
//! (see `session::browser`), so a browser takes the same launch, resume, takeover and teardown
//! paths as a Moonlight client.
//!
//! The page asks for a token (`POST /api/v1/stream/token`, an administrator request), opens a
//! WebTransport session at `https://<host>:<port>/stream?token=<token>` on the web interface's
//! port (UDP, same address) and opens one bidirectional stream for control messages. Its first
//! message is `start`, with what it wants to stream. The certificate is self-signed, replaced
//! every 10 days, and pinned by the page with `serverCertificateHashes`.
//!
//! # Wire protocol
//!
//! All numbers are little-endian.
//!
//! Datagrams from the server:
//!
//! | Type | Layout |
//! |------|--------|
//! | 1 video | type u8, flags u8 (bit 0 key frame, bit 1 recovery frame), frame u32, block u8, blocks u8, shard index u8, data shards u8, parity shards u8, reserved u8, first data shard u16, frame length u32, timestamp u64 (µs), shard |
//! | 2 audio | type u8, sequence u32, timestamp u64 (µs), Opus packet |
//!
//! Datagrams from the browser:
//!
//! | Type | Layout |
//! |------|--------|
//! | 3 microphone | type u8, sequence u32, Opus packet (mono, 48 kHz) |
//!
//! A video frame is cut into shards of one size (the last one padded with zeros), in blocks of
//! at most 255 shards. Each block has its data shards (index `0..data`), then its Reed-Solomon
//! parity shards (index `data..data + parity`), as `fec-rs` (Moonlight's code) makes them. A block
//! can be rebuilt from any `data` of its shards. The shard size is the datagram's length minus the
//! header; data shard `i` of a block is at byte `(first + i) * shard size` of the frame.
//!
//! Control messages, on the bidirectional stream: length u32 (of what follows), type u8, payload.
//!
//! | From | Type | Payload |
//! |------|------|---------|
//! | browser | 1 start | first: JSON [`StreamRequest`]; then, empty, when it is ready for the media |
//! | browser | 2 input | a Moonlight input packet (event type u32 and payload) |
//! | browser | 3 key frame | none: a frame was lost |
//! | browser | 4 stop | none: end the session |
//! | browser | 5 ping | browser time f64 (ms) |
//! | browser | 6 invalidate | first frame u32, last frame u32: frames from `first` were lost, and `last` is the newest frame seen |
//! | server | 1 ready | JSON [`StreamParams`] |
//! | server | 2 feedback | a Moonlight feedback packet (rumble and so on) |
//! | server | 3 ended | the reason, UTF-8 |
//! | server | 4 pong | the browser time f64 from the ping, server time u64 (µs) |
//! | server | 5 error | what went wrong, UTF-8 |

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use wtransport::endpoint::IncomingSession;
use wtransport::error::SendDatagramError;
use wtransport::{Connection, Endpoint, Identity, RecvStream, SendStream, ServerConfig};

use super::congestion::{self, StreamControllerFactory};
use super::http::Hosts;
use crate::management::Management;
use crate::session::browser::{
	BrowserCommand, BrowserEndpoint, BrowserEvent, BrowserLink, BrowserStart, BrowserVideoOffer, EncodedFrame,
};
use crate::session::stream::audio::{AudioChannels, AudioConfig, AudioStreamContext};
use crate::session::stream::video::transport::fec::{FecChoice, FecMode};
use crate::session::stream::video::{
	BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, VideoCodec, VideoStreamConfig, VideoStreamContext,
	video_bitrate_within,
};

/// A video codec, as the browser names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BrowserCodec {
	H264,
	Hevc,
	Av1,
	/// Decoded with WebGPU (`web/public/stream/pyrowave.js`). The browser lists it only when the
	/// user chose it: it takes several times the bitrate of the others.
	Pyrowave,
}

impl From<BrowserCodec> for VideoCodec {
	fn from(codec: BrowserCodec) -> Self {
		match codec {
			BrowserCodec::H264 => VideoCodec::H264,
			BrowserCodec::Hevc => VideoCodec::Hevc,
			BrowserCodec::Av1 => VideoCodec::Av1,
			BrowserCodec::Pyrowave => VideoCodec::PyroWave,
		}
	}
}

/// What the browser wants to stream.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct StreamRequest {
	/// The application to launch, as Moonlight knows its ID; `None` to resume the running
	/// session. Ignored when the browser joins the running session.
	#[serde(default)]
	pub application_id: Option<i32>,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub bitrate_kbps: u32,
	/// The codecs that the browser can decode, best first.
	pub codecs: Vec<BrowserCodec>,
	/// The codecs that the browser can decode in 10 bits (for HDR), best first.
	#[serde(default)]
	pub codecs_10bit: Vec<BrowserCodec>,
	/// Stream HDR10 (10 bits, BT.2020, PQ) when this computer can.
	#[serde(default)]
	pub hdr: bool,
	/// Keep full chroma (4:4:4) when the stream is PyroWave. The other codecs stream 4:2:0.
	#[serde(default)]
	pub yuv444: bool,
	/// Audio channels: 2, 6 (5.1) or 8 (7.1).
	#[serde(default = "stereo")]
	pub audio_channels: u8,
}

fn stereo() -> u8 {
	2
}

/// The stream as the server started it.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct StreamParams {
	pub codec: BrowserCodec,
	/// 10-bit video, whose frames are BT.2020 PQ while the content is HDR (the bitstream says).
	pub hdr: bool,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub bitrate_kbps: u32,
	/// Parity shards per 100 data shards of video (at least 2 per block); 0 for none.
	pub fec_percent: u8,
	pub audio_channels: u8,
	/// Opus multistream streams and coupled streams.
	pub audio_streams: u8,
	pub audio_coupled_streams: u8,
	/// Opus multistream mapping, in WAVE channel order (FL FR FC LFE RL RR SL SR). A decoder that
	/// takes an `OpusHead` wants it in Vorbis order.
	pub audio_mapping: Vec<u8>,
	pub audio_sample_rate: u32,
}

/// How long a token is valid.
const TOKEN_LIFETIME: Duration = Duration::from_secs(30);

/// How long a self-signed certificate is used. Browsers accept a certificate by its hash only when
/// it is valid for at most 14 days, so a new one replaces it before that.
const CERTIFICATE_ROTATION: Duration = Duration::from_secs(10 * 24 * 60 * 60);

/// How often the sender sets the stream's rate on the connection's congestion controller again.
const RATE_REFRESH: Duration = Duration::from_secs(1);

/// The size of the datagram send buffer. Larger than a key frame at a high bitrate; the sender
/// waits long before it fills (see [`MAX_QUEUED_FRAMES`]), because a full buffer drops the oldest
/// datagrams.
const DATAGRAM_SEND_BUFFER: usize = 8 * 1024 * 1024;

/// The sender waits while more than this many average frames are queued. Meanwhile the frame
/// holds its encoder credit, so capture admission drops captures before they are encoded.
const MAX_QUEUED_FRAMES: usize = 2;

/// The longest the sender waits for room for one frame before it drops it.
const MAX_FRAME_WAIT: Duration = Duration::from_millis(500);

/// The largest control message from the browser.
const MAX_CONTROL_MESSAGE: usize = 64 * 1024;

/// The header of a video datagram.
const VIDEO_HEADER: usize = 1 + 1 + 4 + 1 + 1 + 1 + 1 + 1 + 1 + 2 + 4 + 8;

/// The fewest parity shards in a block, when FEC is on.
const MIN_PARITY_SHARDS: usize = 2;

/// The most shards (data and parity) in one block: GF(2^8) has 256 elements.
const MAX_BLOCK_SHARDS: usize = 255;

/// Moonlight's default video packet size, kept in the browser's context for a Moonlight client
/// that takes the session over (the browser path does not packetize).
const TAKEOVER_PACKET_SIZE: usize = 1392;

/// Bitrates the page may ask for, in kb/s.
const BITRATE_KBPS: std::ops::RangeInclusive<u32> = 500..=500_000;

const DATAGRAM_VIDEO: u8 = 1;
const DATAGRAM_AUDIO: u8 = 2;
const DATAGRAM_MICROPHONE: u8 = 3;

const CLIENT_START: u8 = 1;
const CLIENT_INPUT: u8 = 2;
const CLIENT_KEY_FRAME: u8 = 3;
const CLIENT_STOP: u8 = 4;
const CLIENT_PING: u8 = 5;
const CLIENT_INVALIDATE: u8 = 6;

const SERVER_READY: u8 = 1;
const SERVER_FEEDBACK: u8 = 2;
const SERVER_ENDED: u8 = 3;
const SERVER_PONG: u8 = 4;
const SERVER_ERROR: u8 = 5;

/// What the page needs to open WebTransport.
#[derive(Debug, Serialize)]
pub(crate) struct TokenResponse {
	pub token: String,
	/// The UDP port; the host is the page's own.
	pub port: u16,
	/// SHA-256 of the self-signed certificate, for `serverCertificateHashes`.
	pub certificate_hash: Vec<u8>,
}

struct Token {
	/// The page's address.
	peer: IpAddr,
	expires: Instant,
}

/// Who may open a stream: the names and scheme of the web interface's own pages.
struct Access {
	hosts: Arc<Hosts>,
	https: bool,
}

/// The WebTransport side of the web interface.
pub(crate) struct WebTransport {
	port: u16,
	/// The hash of the current self-signed certificate.
	certificate_hash: Mutex<Vec<u8>>,
	tokens: Mutex<HashMap<String, Token>>,
	/// The time base of the timestamps on the wire.
	epoch: Instant,
}

impl WebTransport {
	/// A new single-use token for a page at `peer`.
	pub(crate) fn issue_token(&self, peer: IpAddr) -> Result<TokenResponse, String> {
		use aws_lc_rs::rand::{SecureRandom, SystemRandom};
		let mut bytes = [0u8; 24];
		SystemRandom::new()
			.fill(&mut bytes)
			.map_err(|_| "Failed to make a stream token.".to_string())?;
		let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();

		let now = Instant::now();
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		tokens.retain(|_, token| token.expires > now);
		tokens.insert(
			token.clone(),
			Token {
				peer: peer.to_canonical(),
				expires: now + TOKEN_LIFETIME,
			},
		);

		Ok(TokenResponse {
			token,
			port: self.port,
			certificate_hash: self
				.certificate_hash
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.clone(),
		})
	}

	/// Take a token, if it is valid and was issued to `peer`.
	fn redeem(&self, token: &str, peer: IpAddr) -> bool {
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		match tokens.remove(token) {
			Some(entry) => entry.expires > Instant::now() && same_peer(entry.peer, peer.to_canonical()),
			None => false,
		}
	}

	fn micros(&self, at: Instant) -> u64 {
		at.saturating_duration_since(self.epoch).as_micros() as u64
	}
}

/// Whether two addresses can be the same browser. The page and the stream can use different
/// address families (TCP over IPv4, QUIC over IPv6), so only addresses of one family are compared,
/// and all loopback addresses are one.
fn same_peer(a: IpAddr, b: IpAddr) -> bool {
	if a.is_loopback() || b.is_loopback() {
		return a.is_loopback() && b.is_loopback();
	}
	a.is_ipv4() != b.is_ipv4() || a == b
}

/// Start the WebTransport server on the web interface's address and port (UDP).
pub(crate) fn serve(
	management: Arc<Management>,
	address: SocketAddr,
	hosts: Arc<Hosts>,
	https: bool,
	shutdown: async_shutdown::ShutdownManager<crate::ShutdownReason>,
) -> Result<Arc<WebTransport>, String> {
	let identity = self_signed()?;
	let webtransport = Arc::new(WebTransport {
		port: address.port(),
		certificate_hash: Mutex::new(hash(&identity)),
		tokens: Mutex::new(HashMap::new()),
		epoch: Instant::now(),
	});
	let endpoint = Arc::new(
		bind(address)
			.and_then(|socket| {
				Endpoint::server(
					ServerConfig::builder()
						.with_bind_socket(socket)
						.with_custom_transport(identity, transport_config())
						.build(),
				)
			})
			.map_err(|e| format!("cannot listen for browser streams on udp://{address}: {e}"))?,
	);
	tracing::info!("Web management listening for browser streams on udp://{address}");

	let access = Arc::new(Access { hosts, https });
	tokio::spawn(shutdown.wrap_cancel(accept(endpoint.clone(), management, webtransport.clone(), access)));
	tokio::spawn(shutdown.wrap_cancel({
		let webtransport = webtransport.clone();
		async move {
			loop {
				tokio::time::sleep(CERTIFICATE_ROTATION).await;
				let identity = match self_signed() {
					Ok(identity) => identity,
					Err(e) => {
						tracing::warn!("{e}");
						continue;
					},
				};
				let hash = hash(&identity);
				// The endpoint keeps its socket; the address is not used.
				let config = ServerConfig::builder()
					.with_bind_address(address)
					.with_custom_transport(identity, transport_config())
					.build();
				if let Err(e) = endpoint.reload_config(config, false) {
					tracing::warn!("Failed to replace the browser streaming certificate: {e}");
					continue;
				}
				*webtransport
					.certificate_hash
					.lock()
					.unwrap_or_else(PoisonError::into_inner) = hash;
				tracing::debug!("Replaced the browser streaming certificate.");
			}
		}
	}));
	Ok(webtransport)
}

fn self_signed() -> Result<Identity, String> {
	Identity::self_signed(["localhost"]).map_err(|e| format!("Failed to make a certificate for browser streams: {e}"))
}

fn hash(identity: &Identity) -> Vec<u8> {
	identity.certificate_chain().as_slice()[0].hash().as_ref().to_vec()
}

/// The UDP socket for browser streams. Like the page's listener, it may be
/// bound before the host has the address.
pub(super) fn bind(address: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
	use socket2::{Domain, Protocol, Socket, Type};
	let socket = Socket::new(Domain::for_address(address), Type::DGRAM, Some(Protocol::UDP))?;
	super::bind_early(&socket, address)?;
	socket.set_nonblocking(true)?;
	Ok(socket.into())
}

fn transport_config() -> wtransport::config::QuicTransportConfig {
	let mut transport = wtransport::config::QuicTransportConfig::default();
	transport.datagram_send_buffer_size(DATAGRAM_SEND_BUFFER);
	transport.datagram_receive_buffer_size(Some(256 * 1024));
	transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("a valid idle timeout")));
	// Keep the connection open while the application starts, which can take long.
	transport.keep_alive_interval(Some(Duration::from_secs(2)));
	// BBR, not Cubic (upstream Moonshine d53a7c5). With a 50 ms round trip, Cubic could not keep
	// 50 Mbit/s (a delay of up to 2 s without loss, and lost frames with 0.1% loss), and it failed at
	// 20 Mbit/s when packets arrived out of order. BBR kept the delay of the link in every case, and
	// was faster on a LAN. Quinn marks its BBR as experimental. The stream's rate is a floor under
	// its window (see `congestion`): its ProbeRTT phase stalled high bitrates every 10 seconds.
	transport.congestion_controller_factory(Arc::new(StreamControllerFactory::default()));
	transport
}

async fn accept(
	endpoint: Arc<Endpoint<wtransport::endpoint::endpoint_side::Server>>,
	management: Arc<Management>,
	webtransport: Arc<WebTransport>,
	access: Arc<Access>,
) {
	loop {
		let incoming = endpoint.accept().await;
		tokio::spawn(session(
			incoming,
			management.clone(),
			webtransport.clone(),
			access.clone(),
		));
	}
}

/// Whether a WebTransport request comes from one of the web interface's own pages: a name the
/// interface answers to (DNS rebinding), and that page's origin.
fn from_own_page(access: &Access, authority: &str, origin: Option<&str>) -> bool {
	let scheme = if access.https { "https" } else { "http" };
	access.hosts.accepts(authority)
		&& origin.is_some_and(|origin| origin.eq_ignore_ascii_case(&format!("{scheme}://{authority}")))
}

async fn session(
	incoming: IncomingSession,
	management: Arc<Management>,
	webtransport: Arc<WebTransport>,
	access: Arc<Access>,
) {
	let request = match incoming.await {
		Ok(request) => request,
		Err(e) => {
			tracing::debug!("A browser stream failed to connect: {e}");
			return;
		},
	};
	let peer = request.remote_address();

	if !from_own_page(&access, request.authority(), request.origin()) {
		tracing::warn!(target: "pyroshine::audit", %peer, "Refused a browser stream that does not come from the Pyroshine page");
		request.forbidden().await;
		return;
	}
	let token = request
		.path()
		.strip_prefix("/stream?")
		.and_then(|query| query.split('&').find_map(|pair| pair.strip_prefix("token=")))
		.unwrap_or_default()
		.to_string();
	if !webtransport.redeem(&token, peer.ip()) {
		tracing::warn!(target: "pyroshine::audit", %peer, "Refused a browser stream without a valid token");
		request.forbidden().await;
		return;
	}

	let connection = match request.accept().await {
		Ok(connection) => connection,
		Err(e) => {
			tracing::debug!("A browser stream from {peer} failed to open: {e}");
			return;
		},
	};

	let (mut send, mut recv) = match tokio::time::timeout(Duration::from_secs(10), connection.accept_bi()).await {
		Ok(Ok(streams)) => streams,
		_ => {
			tracing::debug!("The browser at {peer} opened no control stream.");
			return;
		},
	};

	// The first message says what to stream.
	let request: StreamRequest = match read_message(&mut recv).await {
		Some((CLIENT_START, payload)) => match serde_json::from_slice(&payload) {
			Ok(request) => request,
			Err(e) => {
				let _ = write_message(
					&mut send,
					SERVER_ERROR,
					format!("The start message is not valid: {e}").as_bytes(),
				)
				.await;
				return;
			},
		},
		_ => return,
	};

	tracing::info!(target: "pyroshine::audit", %peer, ?request, "A browser starts a stream");
	let (params, link) = match start(&management, &request, peer.ip()).await {
		Ok(started) => started,
		Err(reason) => {
			tracing::warn!("The browser stream from {peer} failed to start: {reason}");
			let _ = write_message(&mut send, SERVER_ERROR, reason.as_bytes()).await;
			let _ = send.finish().await;
			// Give the message time to arrive before the connection closes.
			tokio::time::sleep(Duration::from_millis(500)).await;
			return;
		},
	};

	let ready = serde_json::to_vec(&params).unwrap_or_default();
	if write_message(&mut send, SERVER_READY, &ready).await.is_err() {
		return;
	}

	run(connection, send, recv, link, params, &webtransport, &management).await;
	tracing::info!("The browser stream from {peer} ended.");
}

/// Start the application, or take over the running session, for the browser.
async fn start(
	management: &Management,
	request: &StreamRequest,
	peer: IpAddr,
) -> Result<(StreamParams, BrowserLink), String> {
	// As for `/launch`: whoever has the gate keeps new sessions out, such as for the deletion of
	// a profile that the application runs in.
	let _authorization = management.clients.authorization_gate.read().await;
	let start = negotiate(management, request, peer)?;
	let (endpoint, link) = BrowserEndpoint::new();
	let audio = start.audio.clone();
	let config = &management.running_config.stream.video;
	let video = management.sessions.stream_to_browser(start, endpoint).await?;
	Ok((stream_params(&video, &audio, parity_percent(config, &video)), link))
}

/// Prepare the browser's ordered decoder offers and stream parameters. The session manager
/// selects the video format after it knows the actual capture GPU's capabilities.
fn negotiate(management: &Management, request: &StreamRequest, peer: IpAddr) -> Result<BrowserStart, String> {
	let config = &management.running_config;
	let mut launch_metadata = crate::session::LaunchMetadata {
		requested_hdr: Some(request.hdr),
		..Default::default()
	};
	let application = match request.application_id {
		Some(id) => {
			let catalog = management.library.catalog();
			let entry = catalog
				.find(id)
				.ok_or_else(|| "The application is not in the library.".to_string())?;
			launch_metadata.set_application(entry);
			Some((entry.application.clone(), id))
		},
		None => None,
	};

	let formats = |codecs: &[BrowserCodec], hdr| {
		codecs
			.iter()
			.map(|codec| {
				let codec = VideoCodec::from(*codec);
				let chroma = if request.yuv444 && codec == VideoCodec::PyroWave {
					ChromaFormat::Yuv444
				} else {
					ChromaFormat::Yuv420
				};
				if hdr {
					NegotiatedVideoFormat::hdr10(codec, chroma, ColorRange::Limited)
				} else {
					NegotiatedVideoFormat::sdr(codec, chroma, BitDepth::Eight, ColorRange::Limited)
				}
			})
			.collect()
	};

	let channels = match request.audio_channels {
		6 => AudioChannels::Surround51,
		8 => AudioChannels::Surround71,
		_ => AudioChannels::Stereo,
	};
	let channel_mask = match channels {
		AudioChannels::Stereo => 0x3,
		AudioChannels::Surround51 => 0x3f,
		AudioChannels::Surround71 => 0x63f,
		AudioChannels::Surround714 => 0x2d63f,
	};
	let mut audio_config = AudioConfig::from_channels(channels, channel_mask, channels == AudioChannels::Stereo);
	audio_config.opus_complexity = config.stream.audio.opus_complexity;
	let audio = AudioStreamContext {
		packet_duration_ms: 10,
		qos: false,
		// High-quality surround packets do not fit one datagram on every path (Tailscale's MTU is
		// 1280), so surround uses the normal quality.
		audio_config,
		encrypt_audio: false,
		listening: config.stream.audio.listening(),
		sound_on_pc: false,
		..Default::default()
	};

	let mut video = VideoStreamContext {
		width: request.width,
		height: request.height,
		fps: request.fps,
		packet_size: TAKEOVER_PACKET_SIZE,
		minimum_fec_packets: 2,
		fec_choice: match config.stream.video.fec_mode {
			// The browser reports no losses that automatic parity could follow.
			FecMode::Auto => FecChoice::Unreported,
			FecMode::Off | FecMode::Fixed => FecChoice::Host,
		},
		qos: false,
		// The browser recovers from a lost frame with reference frame invalidation, as a Moonlight
		// client that leaves the reference count to the host does.
		max_reference_frames: crate::rtsp::reference_frames(0, request.fps),
		encrypt_video: false,
		..Default::default()
	};
	let requested = usize::try_from(request.bitrate_kbps.clamp(*BITRATE_KBPS.start(), *BITRATE_KBPS.end()))
		.unwrap_or(usize::MAX)
		.saturating_mul(1000);
	let audio_bitrate = usize::try_from(audio.opus_bitrate()).unwrap_or(0);
	// The encoder takes no parity off again: it is a fixed share or none.
	video.bitrate = video_bitrate_within(requested, parity_percent(&config.stream.video, &video), audio_bitrate);
	crate::session::negotiation::validate_display_mode(video.width, video.height, video.fps)?;
	Ok(BrowserStart {
		application,
		launch_metadata,
		peer,
		video: BrowserVideoOffer {
			template: video,
			sdr: formats(&request.codecs, false),
			hdr: formats(&request.codecs_10bit, true),
			game_codecs: management.host.supported_codecs,
			game_hdr: request.hdr && management.hdr_advertised,
		},
		audio,
	})
}

/// The parity shards per 100 data shards that the browser gets with `video`.
fn parity_percent(config: &VideoStreamConfig, video: &VideoStreamContext) -> u8 {
	config.fec(video).reserved().min(100)
}

/// SERVER_READY describes the selected stream, not the pre-launch decoder offer.
fn stream_params(video: &VideoStreamContext, audio: &AudioStreamContext, fec_percent: u8) -> StreamParams {
	let codec = match video.format.codec {
		VideoCodec::H264 => BrowserCodec::H264,
		VideoCodec::Hevc => BrowserCodec::Hevc,
		VideoCodec::Av1 => BrowserCodec::Av1,
		VideoCodec::PyroWave => BrowserCodec::Pyrowave,
	};
	let stream_config = &audio.audio_config.stream_config;
	StreamParams {
		codec,
		hdr: video.format.hdr,
		width: video.width,
		height: video.height,
		fps: video.fps,
		bitrate_kbps: (video.bitrate / 1000) as u32,
		fec_percent,
		audio_channels: stream_config.channels as u8,
		audio_streams: stream_config.streams,
		audio_coupled_streams: stream_config.coupled_streams,
		audio_mapping: stream_config.mapping[..stream_config.channels as usize].to_vec(),
		audio_sample_rate: audio.sample_rate_hz(),
	}
}

/// What the browser's control stream carries besides commands for the session.
enum ControlEvent {
	Ping(f64),
	Stop,
}

/// The connection's datagrams, as the stream uses them. A trait, so that tests can fill the queue.
trait MediaConnection {
	/// The largest datagram that fits the path.
	fn max_datagram_size(&self) -> Option<usize>;
	/// Room in the queue of datagrams that QUIC has not sent yet, out of [`DATAGRAM_SEND_BUFFER`].
	fn queue_space(&self) -> usize;
	fn send_datagram(&self, datagram: Vec<u8>) -> Result<(), SendDatagramError>;
	/// The browser's next datagram, or `None` when the connection is gone.
	fn receive_datagram(&self) -> impl Future<Output = Option<Bytes>> + Send;
	fn closed(&self) -> impl Future<Output = ()> + Send;
	/// Tell the congestion controller the stream's rate in bytes per second.
	fn set_stream_rate(&self, rate: u64) -> bool;
}

impl MediaConnection for Connection {
	fn max_datagram_size(&self) -> Option<usize> {
		self.max_datagram_size()
	}

	fn queue_space(&self) -> usize {
		self.quic_connection().datagram_send_buffer_space()
	}

	fn send_datagram(&self, datagram: Vec<u8>) -> Result<(), SendDatagramError> {
		self.send_datagram(datagram)
	}

	async fn receive_datagram(&self) -> Option<Bytes> {
		self.receive_datagram().await.ok().map(|datagram| datagram.payload())
	}

	async fn closed(&self) {
		self.closed().await;
	}

	fn set_stream_rate(&self, rate: u64) -> bool {
		congestion::set_stream_rate(self.quic_connection(), rate)
	}
}

async fn run(
	connection: Connection,
	mut send: SendStream,
	recv: RecvStream,
	mut link: BrowserLink,
	params: StreamParams,
	webtransport: &WebTransport,
	management: &Arc<Management>,
) {
	let ended = stream_media(
		&connection,
		&mut send,
		recv,
		&mut link,
		&params,
		webtransport,
		management,
	)
	.await;
	if let Some(reason) = ended {
		let _ = write_message(&mut send, SERVER_ENDED, reason.as_bytes()).await;
		let _ = send.finish().await;
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
	connection.close(0u32.into(), b"");
}

/// Carry the stream until it ends. Returns the reason when the session ended it, and `None` when
/// the browser or its connection is gone.
async fn stream_media(
	connection: &impl MediaConnection,
	send: &mut (impl AsyncWrite + Unpin),
	recv: impl AsyncRead + Unpin + Send + 'static,
	link: &mut BrowserLink,
	params: &StreamParams,
	webtransport: &WebTransport,
	management: &Arc<Management>,
) -> Option<String> {
	let (control_tx, mut control_rx) = mpsc::channel::<ControlEvent>(16);
	let mut reader = tokio::spawn(read_commands(recv, link.commands.clone(), control_tx));

	let average_frame = (params.bitrate_kbps as usize * 1000 / 8) / params.fps.max(1) as usize
		* (100 + usize::from(params.fec_percent))
		/ 100;
	// The video with its parity; audio is small next to it.
	let rate = u64::from(params.bitrate_kbps) * 1000 / 8 * (100 + u64::from(params.fec_percent)) / 100;
	if !connection.set_stream_rate(rate) {
		tracing::warn!("The browser stream's connection has no stream congestion controller; high bitrates can stall.");
	}
	// Quinn can give the connection a new controller, without the rate, when the browser's address
	// changes. So set the rate again from time to time.
	let mut rate_set_at = Instant::now();
	let mut audio_sequence = 0u32;
	let mut audio_too_large = false;
	let mut video = VideoSender {
		fec: Fec::new(params.fec_percent),
		queue_limit: average_frame * MAX_QUEUED_FRAMES,
		waiting: None,
		skip_until_key_frame: false,
		commands: link.commands.clone(),
	};

	let ended = loop {
		tokio::select! {
			frame = link.video.recv(), if video.waiting.is_none() => {
				let Some(frame) = frame else { break None };
				if rate_set_at.elapsed() >= RATE_REFRESH {
					connection.set_stream_rate(rate);
					rate_set_at = Instant::now();
				}
				if video.send(connection, frame, webtransport).is_err() {
					break None;
				}
			},
			// The other branches go on while a frame waits.
			_ = tokio::time::sleep_until(video.retry_at()), if video.waiting.is_some() => {
				if video.send_waiting(connection).is_err() {
					break None;
				}
			},
			packet = link.audio.recv() => {
				let Some((queued_at, packet)) = packet else { break None };
				let mut datagram = Vec::with_capacity(13 + packet.len());
				datagram.push(DATAGRAM_AUDIO);
				datagram.extend_from_slice(&audio_sequence.to_le_bytes());
				datagram.extend_from_slice(&webtransport.micros(queued_at).to_le_bytes());
				datagram.extend_from_slice(&packet);
				audio_sequence = audio_sequence.wrapping_add(1);
				match connection.send_datagram(datagram) {
					Ok(()) => {},
					// A packet larger than the path allows: the browser hears a short gap.
					Err(SendDatagramError::TooLarge) => {
						if !audio_too_large {
							audio_too_large = true;
							tracing::warn!(
								"An audio packet of {} bytes is too large for the network path to the browser ({:?} bytes); such packets are dropped.",
								packet.len(),
								connection.max_datagram_size()
							);
						}
					},
					Err(_) => break None,
				}
			},
			event = link.events.recv() => match event {
				Some(BrowserEvent::Feedback(packet)) => {
					if write_message(send, SERVER_FEEDBACK, &packet).await.is_err() {
						break None;
					}
				},
				Some(BrowserEvent::Ended(reason)) => break Some(reason),
				None => break Some("The session ended.".into()),
			},
			Some(event) = control_rx.recv() => match event {
				ControlEvent::Ping(sent_at) => {
					let mut payload = Vec::with_capacity(16);
					payload.extend_from_slice(&sent_at.to_le_bytes());
					payload.extend_from_slice(&webtransport.micros(Instant::now()).to_le_bytes());
					if write_message(send, SERVER_PONG, &payload).await.is_err() {
						break None;
					}
				},
				ControlEvent::Stop => {
					tracing::info!("The browser ended the session");
					let _ = management.op_end_session("web:browser").await;
				},
			},
			datagram = connection.receive_datagram() => {
				let Some(datagram) = datagram else { break None };
				if let Some(packet) = microphone_packet(&datagram) {
					// Never wait here: the video and audio go out in this loop.
					let _ = link.microphone.try_send(packet);
				}
			},
			_ = &mut reader => break None,
			_ = connection.closed() => break None,
		}
	};

	reader.abort();
	ended
}

/// The browser is gone, or its path cannot carry the stream.
#[derive(Debug)]
struct ConnectionLost;

/// Sends the frames, one at a time. While the connection's queue is long, a frame waits here and
/// keeps its encoder credit, so capture admission drops captures instead.
struct VideoSender {
	fec: Fec,
	/// A frame waits while more bytes than this are queued.
	queue_limit: usize,
	waiting: Option<WaitingFrame>,
	/// A frame did not go out: everything after it is useless until a key frame.
	skip_until_key_frame: bool,
	commands: mpsc::Sender<BrowserCommand>,
}

/// A frame that is cut into datagrams.
struct WaitingFrame {
	datagrams: Vec<Datagram>,
	bytes: usize,
	since: tokio::time::Instant,
	/// When to look for room again.
	retry_at: tokio::time::Instant,
	/// Holds the encoder credit.
	frame: EncodedFrame,
}

impl VideoSender {
	/// Send a frame, or let it wait for room. An error means that the connection is gone.
	fn send(
		&mut self,
		connection: &impl MediaConnection,
		mut frame: EncodedFrame,
		webtransport: &WebTransport,
	) -> Result<(), ConnectionLost> {
		let max_datagram = connection.max_datagram_size().ok_or(ConnectionLost)?;
		if max_datagram <= VIDEO_HEADER {
			return Err(ConnectionLost);
		}
		if let Some(report) = &mut frame.report
			&& let Some((data, parity)) = self.fec.shards(frame.data.len(), max_datagram - VIDEO_HEADER)
		{
			report.planned(data, parity, self.fec.percent as u8);
		}
		if self.skip_until_key_frame && !frame.key_frame {
			return Ok(());
		}
		let flags = u8::from(frame.key_frame) | (u8::from(frame.recovery) << 1);
		let timestamp = webtransport.micros(frame.captured_at);
		let started = Instant::now();
		let Some(datagrams) = self.fec.datagrams(
			&frame.data,
			frame.frame_number,
			flags,
			timestamp,
			max_datagram - VIDEO_HEADER,
		) else {
			tracing::warn!("A frame of {} bytes is too large to send.", frame.data.len());
			self.lose_frame();
			return Ok(());
		};
		if let Some(report) = &mut frame.report {
			report.packetized(started);
		}
		let now = tokio::time::Instant::now();
		self.waiting = Some(WaitingFrame {
			bytes: datagrams.iter().map(|datagram| datagram.0.len()).sum(),
			datagrams,
			since: now,
			retry_at: now,
			frame,
		});
		self.send_waiting(connection)
	}

	/// Send the waiting frame if there is room, or drop it when it waited too long.
	fn send_waiting(&mut self, connection: &impl MediaConnection) -> Result<(), ConnectionLost> {
		let Some(mut waiting) = self.waiting.take() else {
			return Ok(());
		};
		// Wait while the queue holds more than a few frames, or the frame does not fit.
		let space = connection.queue_space();
		let queued = DATAGRAM_SEND_BUFFER.saturating_sub(space);
		if space < waiting.bytes || queued > self.queue_limit {
			let now = tokio::time::Instant::now();
			if now - waiting.since > MAX_FRAME_WAIT {
				tracing::debug!(
					"Dropped a frame of {} bytes: the network is too slow.",
					waiting.frame.data.len()
				);
				self.lose_frame();
			} else {
				waiting.retry_at = now + Duration::from_millis(1);
				self.waiting = Some(waiting);
			}
			return Ok(());
		}

		for datagram in waiting.datagrams {
			let bytes = datagram.0.len();
			let sent = connection.send_datagram(datagram.0);
			if let Some(report) = &mut waiting.frame.report {
				report.attempted(sent.is_ok().then_some(bytes));
			}
			match sent {
				Ok(()) => {},
				// The path's datagram size shrank since the shards were cut: the next frame fits.
				Err(SendDatagramError::TooLarge) => {
					self.lose_frame();
					return Ok(());
				},
				Err(_) => return Err(ConnectionLost),
			}
		}
		self.skip_until_key_frame = false;
		Ok(())
	}

	/// When to look for room for the waiting frame again.
	fn retry_at(&self) -> tokio::time::Instant {
		self.waiting
			.as_ref()
			.map_or_else(tokio::time::Instant::now, |waiting| waiting.retry_at)
	}

	fn lose_frame(&mut self) {
		self.skip_until_key_frame = true;
		let _ = self.commands.try_send(BrowserCommand::RequestKeyFrame);
	}
}

/// Cuts frames into shards and adds Reed-Solomon parity shards.
struct Fec {
	percent: usize,
	/// Codecs by (data shards, parity shards).
	codecs: HashMap<(usize, usize), fec_rs::ReedSolomon>,
}

impl Fec {
	fn new(percent: u8) -> Self {
		Self {
			percent: usize::from(percent),
			codecs: HashMap::new(),
		}
	}

	/// The parity shards for a block of `data` data shards.
	fn parity(&self, data: usize) -> usize {
		if self.percent == 0 {
			return 0;
		}
		(data * self.percent)
			.div_ceil(100)
			.max(MIN_PARITY_SHARDS)
			.min(MAX_BLOCK_SHARDS - data)
	}

	/// The most data shards in one block.
	fn max_block_data(&self) -> usize {
		let mut data = MAX_BLOCK_SHARDS * 100 / (100 + self.percent);
		while data > 1 && data + self.parity(data) > MAX_BLOCK_SHARDS {
			data -= 1;
		}
		data
	}

	/// The data and parity shards that a frame of `length` bytes takes, with at most `max_shard`
	/// bytes each. `None` when the frame is too large.
	fn shards(&self, length: usize, max_shard: usize) -> Option<(usize, usize)> {
		let shards = length.div_ceil(max_shard).max(1);
		let blocks = shards.div_ceil(self.max_block_data());
		if blocks > usize::from(u8::MAX) || shards > usize::from(u16::MAX) || u32::try_from(length).is_err() {
			return None;
		}
		let parity = (0..blocks)
			.map(|block| self.parity(block_data(shards, blocks, block)))
			.sum();
		Some((shards, parity))
	}

	/// The datagrams of a frame, with at most `max_shard` bytes of shard each. `None` when the
	/// frame is too large.
	fn datagrams(
		&mut self,
		frame: &[u8],
		number: u32,
		flags: u8,
		timestamp: u64,
		max_shard: usize,
	) -> Option<Vec<Datagram>> {
		let length = frame.len();
		let (shards, parity_shards) = self.shards(length, max_shard)?;
		// Even shards: the padding is less than one byte per shard.
		let shard_size = length.div_ceil(shards).max(1);
		let blocks = shards.div_ceil(self.max_block_data());
		let mut datagrams: Vec<Datagram> = Vec::with_capacity(shards + parity_shards);
		let mut first = 0;
		for block in 0..blocks {
			let data = block_data(shards, blocks, block);
			let parity = self.parity(data);
			let block_start = datagrams.len();
			for index in 0..data + parity {
				let mut datagram = Vec::with_capacity(VIDEO_HEADER + shard_size);
				datagram.push(DATAGRAM_VIDEO);
				datagram.push(flags);
				datagram.extend_from_slice(&number.to_le_bytes());
				datagram.push(block as u8);
				datagram.push(blocks as u8);
				datagram.push(index as u8);
				datagram.push(data as u8);
				datagram.push(parity as u8);
				datagram.push(0);
				datagram.extend_from_slice(&(first as u16).to_le_bytes());
				datagram.extend_from_slice(&(length as u32).to_le_bytes());
				datagram.extend_from_slice(&timestamp.to_le_bytes());
				if index < data {
					let start = ((first + index) * shard_size).min(length);
					let end = (start + shard_size).min(length);
					datagram.extend_from_slice(&frame[start..end]);
				}
				// The padding of the last data shard, and room for parity.
				datagram.resize(VIDEO_HEADER + shard_size, 0);
				datagrams.push(Datagram(datagram));
			}
			if parity > 0 {
				let codec = match self.codecs.entry((data, parity)) {
					std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
					std::collections::hash_map::Entry::Vacant(entry) => {
						entry.insert(fec_rs::ReedSolomon::new(data, parity).ok()?)
					},
				};
				codec.encode(&mut datagrams[block_start..]).ok()?;
			}
			first += data;
		}
		Some(datagrams)
	}
}

/// The data shards of one block, when `shards` are spread evenly over `blocks`.
fn block_data(shards: usize, blocks: usize, block: usize) -> usize {
	shards / blocks + usize::from(block < shards % blocks)
}

/// A video datagram: its header and one shard. The Reed-Solomon code sees only the shard, so a
/// shard is made in its datagram and not copied.
struct Datagram(Vec<u8>);

impl AsRef<[u8]> for Datagram {
	fn as_ref(&self) -> &[u8] {
		&self.0[VIDEO_HEADER..]
	}
}

impl AsMut<[u8]> for Datagram {
	fn as_mut(&mut self) -> &mut [u8] {
		&mut self.0[VIDEO_HEADER..]
	}
}

/// Read the browser's control messages until the stream closes.
async fn read_commands(
	mut recv: impl AsyncRead + Unpin,
	commands: mpsc::Sender<BrowserCommand>,
	control: mpsc::Sender<ControlEvent>,
) {
	while let Some((kind, payload)) = read_message(&mut recv).await {
		let command = match kind {
			CLIENT_START => BrowserCommand::Start,
			CLIENT_INPUT => BrowserCommand::Input(payload),
			CLIENT_KEY_FRAME => BrowserCommand::RequestKeyFrame,
			CLIENT_INVALIDATE => {
				let Some((first, last)) = payload.split_first_chunk::<4>().and_then(|(first, rest)| {
					let last = <[u8; 4]>::try_from(rest).ok()?;
					Some((u32::from_le_bytes(*first), u32::from_le_bytes(last)))
				}) else {
					continue;
				};
				BrowserCommand::InvalidateReferenceFrames { first, last }
			},
			CLIENT_STOP => {
				let _ = control.send(ControlEvent::Stop).await;
				continue;
			},
			CLIENT_PING => {
				if let Ok(bytes) = <[u8; 8]>::try_from(payload.as_slice()) {
					let _ = control.try_send(ControlEvent::Ping(f64::from_le_bytes(bytes)));
				}
				continue;
			},
			kind => {
				tracing::debug!("Ignored an unknown control message ({kind}) from the browser.");
				continue;
			},
		};
		if commands.send(command).await.is_err() {
			break;
		}
	}
}

/// A microphone packet from a browser datagram: its sequence number and Opus packet.
fn microphone_packet(datagram: &[u8]) -> Option<crate::session::browser::MicrophonePacket> {
	let (&kind, rest) = datagram.split_first()?;
	if kind != DATAGRAM_MICROPHONE {
		return None;
	}
	let (sequence, data) = rest.split_first_chunk::<4>()?;
	if data.is_empty() {
		return None;
	}
	Some((u32::from_le_bytes(*sequence), data.to_vec()))
}

async fn read_message(recv: &mut (impl AsyncRead + Unpin)) -> Option<(u8, Vec<u8>)> {
	let length = recv.read_u32_le().await.ok()? as usize;
	if length == 0 || length > MAX_CONTROL_MESSAGE {
		return None;
	}
	let mut message = vec![0u8; length];
	recv.read_exact(&mut message).await.ok()?;
	let kind = message.remove(0);
	Some((kind, message))
}

async fn write_message(send: &mut (impl AsyncWrite + Unpin), kind: u8, payload: &[u8]) -> Result<(), ConnectionLost> {
	let mut message = Vec::with_capacity(5 + payload.len());
	message.extend_from_slice(&(payload.len() as u32 + 1).to_le_bytes());
	message.push(kind);
	message.extend_from_slice(payload);
	send.write_all(&message).await.map_err(|_| ConnectionLost)
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};

	use super::*;
	use crate::management::HostCapabilities;
	use crate::session::browser::FrameReport;
	use crate::session::stream::video::FrameStats;
	use crate::session::stream::video::transport::NetworkCredit;

	fn webtransport() -> WebTransport {
		WebTransport {
			port: 1,
			certificate_hash: Mutex::new(Vec::new()),
			tokens: Mutex::new(HashMap::new()),
			epoch: Instant::now(),
		}
	}

	#[test]
	fn tokens_are_single_use_and_bound_to_the_peer() {
		let webtransport = webtransport();
		let peer: IpAddr = "192.168.1.2".parse().unwrap();
		let token = webtransport.issue_token(peer).unwrap().token;
		assert!(!webtransport.redeem(&token, "192.168.1.3".parse().unwrap()));

		let token = webtransport.issue_token(peer).unwrap().token;
		assert!(webtransport.redeem(&token, "::ffff:192.168.1.2".parse().unwrap()));
		assert!(!webtransport.redeem(&token, peer));
		assert!(!webtransport.redeem("", peer));

		let loopback = webtransport.issue_token("127.0.0.1".parse().unwrap()).unwrap().token;
		assert!(webtransport.redeem(&loopback, "::1".parse().unwrap()));
		let remote = webtransport.issue_token(peer).unwrap().token;
		assert!(!webtransport.redeem(&remote, "127.0.0.1".parse().unwrap()));
	}

	#[test]
	fn expired_tokens_are_refused() {
		let webtransport = webtransport();
		let peer: IpAddr = "127.0.0.1".parse().unwrap();
		let token = webtransport.issue_token(peer).unwrap().token;
		webtransport.tokens.lock().unwrap().get_mut(&token).unwrap().expires = Instant::now() - Duration::from_secs(1);
		assert!(!webtransport.redeem(&token, peer));
	}

	#[test]
	fn only_the_interface_own_pages_open_streams() {
		let access = Access {
			hosts: Arc::new(Hosts::new(47990, "127.0.0.1".parse().unwrap(), &[])),
			https: false,
		};
		assert!(from_own_page(
			&access,
			"127.0.0.1:47990",
			Some("http://127.0.0.1:47990")
		));
		assert!(from_own_page(
			&access,
			"localhost:47990",
			Some("http://localhost:47990")
		));
		// Another page, a page on another port, HTTPS on an HTTP interface, no origin, and a
		// name that is not this host's (DNS rebinding).
		assert!(!from_own_page(&access, "127.0.0.1:47990", Some("http://evil.example")));
		assert!(!from_own_page(
			&access,
			"127.0.0.1:47990",
			Some("http://127.0.0.1:8080")
		));
		assert!(!from_own_page(
			&access,
			"127.0.0.1:47990",
			Some("https://127.0.0.1:47990")
		));
		assert!(!from_own_page(&access, "127.0.0.1:47990", None));
		assert!(!from_own_page(
			&access,
			"evil.example:47990",
			Some("http://evil.example:47990")
		));
	}

	#[test]
	fn blocks_hold_at_most_255_shards() {
		for percent in [0u8, 1, 20, 50, 100] {
			let fec = Fec::new(percent);
			let data = fec.max_block_data();
			assert!(
				data >= 1 && data + fec.parity(data) <= MAX_BLOCK_SHARDS,
				"{percent}%: {data}"
			);
			if percent > 0 {
				assert!(fec.parity(1) >= MIN_PARITY_SHARDS);
			}
		}
	}

	#[test]
	fn any_data_shards_of_a_block_rebuild_the_frame() {
		let frame: Vec<u8> = (0..54_321u32).map(|i| (i * 7 + i / 255) as u8).collect();
		let mut fec = Fec::new(20);
		let datagrams = fec.datagrams(&frame, 7, 1, 42, 1000).unwrap();
		// Rebuild every block after losing its first `parity` shards.
		let mut rebuilt = vec![0u8; frame.len()];
		let mut by_block: HashMap<u8, Vec<&Vec<u8>>> = HashMap::new();
		for Datagram(datagram) in &datagrams {
			assert_eq!(datagram[0], DATAGRAM_VIDEO);
			assert_eq!(u32::from_le_bytes(datagram[2..6].try_into().unwrap()), 7);
			by_block.entry(datagram[6]).or_default().push(datagram);
		}
		for shards in by_block.values() {
			let data = usize::from(shards[0][9]);
			let parity = usize::from(shards[0][10]);
			let first = usize::from(u16::from_le_bytes(shards[0][12..14].try_into().unwrap()));
			let shard_size = shards[0].len() - VIDEO_HEADER;
			let mut slots: Vec<Option<Vec<u8>>> = shards.iter().map(|d| Some(d[VIDEO_HEADER..].to_vec())).collect();
			for slot in slots.iter_mut().take(parity) {
				*slot = None;
			}
			fec_rs::ReedSolomon::new(data, parity)
				.unwrap()
				.reconstruct(&mut slots)
				.unwrap();
			for (index, shard) in slots.into_iter().take(data).enumerate() {
				let start = (first + index) * shard_size;
				if start >= frame.len() {
					continue;
				}
				let end = (start + shard_size).min(frame.len());
				rebuilt[start..end].copy_from_slice(&shard.unwrap()[..end - start]);
			}
		}
		assert_eq!(rebuilt, frame);
	}

	/// The wire format, written the simple way: each shard is made on its own and then copied
	/// behind its header.
	fn reference_datagrams(
		fec: &mut Fec,
		frame: &[u8],
		number: u32,
		flags: u8,
		timestamp: u64,
		max_shard: usize,
	) -> Option<Vec<Vec<u8>>> {
		let length = frame.len();
		let shards = length.div_ceil(max_shard).max(1);
		// Even shards: the padding is less than one byte per shard.
		let shard_size = length.div_ceil(shards).max(1);
		let blocks = shards.div_ceil(fec.max_block_data());
		if blocks > usize::from(u8::MAX) || shards > usize::from(u16::MAX) || u32::try_from(length).is_err() {
			return None;
		}

		let mut datagrams = Vec::new();
		let mut first = 0;
		for block in 0..blocks {
			// Spread the shards evenly over the blocks.
			let data = shards / blocks + usize::from(block < shards % blocks);
			let parity = fec.parity(data);
			let mut block_shards: Vec<Vec<u8>> = (0..data + parity)
				.map(|index| {
					let mut shard = vec![0u8; shard_size];
					if index < data {
						let start = ((first + index) * shard_size).min(length);
						let end = (start + shard_size).min(length);
						shard[..end - start].copy_from_slice(&frame[start..end]);
					}
					shard
				})
				.collect();
			if parity > 0 {
				let codec = match fec.codecs.entry((data, parity)) {
					std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
					std::collections::hash_map::Entry::Vacant(entry) => {
						entry.insert(fec_rs::ReedSolomon::new(data, parity).ok()?)
					},
				};
				codec.encode(&mut block_shards).ok()?;
			}

			for (index, shard) in block_shards.into_iter().enumerate() {
				let mut datagram = Vec::with_capacity(VIDEO_HEADER + shard.len());
				datagram.push(DATAGRAM_VIDEO);
				datagram.push(flags);
				datagram.extend_from_slice(&number.to_le_bytes());
				datagram.push(block as u8);
				datagram.push(blocks as u8);
				datagram.push(index as u8);
				datagram.push(data as u8);
				datagram.push(parity as u8);
				datagram.push(0);
				datagram.extend_from_slice(&(first as u16).to_le_bytes());
				datagram.extend_from_slice(&(length as u32).to_le_bytes());
				datagram.extend_from_slice(&timestamp.to_le_bytes());
				datagram.extend_from_slice(&shard);
				datagrams.push(datagram);
			}
			first += data;
		}
		Some(datagrams)
	}

	fn bytes(datagrams: Option<Vec<Datagram>>) -> Option<Vec<Vec<u8>>> {
		datagrams.map(|datagrams| datagrams.into_iter().map(|datagram| datagram.0).collect())
	}

	#[test]
	fn datagrams_have_the_bytes_and_order_of_the_wire_format() {
		// Empty, one byte, exact and partial shards, one and many blocks, and too large.
		let sizes = [
			0, 1, 2, 9, 10, 11, 999, 1000, 1001, 1149, 1150, 1151, 12_345, 212_000, 213_000, 293_250, 293_251, 512_000,
			1_500_000,
		];
		let frame: Vec<u8> = (0..1_500_000u32).map(|i| (i * 31 + i / 97) as u8).collect();
		for percent in [0u8, 1, 20, 50, 100] {
			let (mut fec, mut reference) = (Fec::new(percent), Fec::new(percent));
			for max_shard in [10, 1000, 1150, 1424] {
				for size in sizes {
					let made = bytes(fec.datagrams(&frame[..size], 123, 1, 42, max_shard));
					let expected = reference_datagrams(&mut reference, &frame[..size], 123, 1, 42, max_shard);
					assert!(
						made == expected,
						"{size} bytes, {percent}% parity, shards of {max_shard}"
					);
				}
			}
			assert!(fec.datagrams(&frame, 123, 1, 42, 10).is_none(), "150,000 shards");
		}
	}

	fn management(
		directory: &std::path::Path,
		video: VideoStreamConfig,
		shutdown: &async_shutdown::ShutdownManager<crate::ShutdownReason>,
	) -> Arc<Management> {
		use crate::app_scanner::Library;
		use crate::clients::ClientManager;
		use crate::config::Config;
		use crate::management::{ServerFacts, auth::Auth};
		use crate::session::{application::ApplicationConfig, manager::SessionManager};

		let config_path = directory.join("config.toml");
		std::fs::write(&config_path, "name = \"Test host\"\n").unwrap();
		let mut config = Config {
			applications: vec![ApplicationConfig {
				title: "Example game".into(),
				command: vec!["/usr/bin/true".into()],
				..Default::default()
			}],
			..Default::default()
		};
		config.stream.video = video;
		Management::new(
			ServerFacts {
				version: "test".into(),
				config_path,
				host: HostCapabilities {
					supported_codecs: crate::healthcheck::CODEC_H264 | crate::healthcheck::CODEC_PYROWAVE,
					dma_buf: true,
					gpu_name: "Test GPU".into(),
					..Default::default()
				},
				hdr_advertised: false,
				health: None,
			},
			&config,
			crate::management::Services {
				library: Library::fixed(&config.applications),
				sessions: SessionManager::for_test(shutdown.clone()),
				clients: ClientManager::isolated(directory.join("state.toml")),
				auth: Arc::new(Auth::open(directory.join("management.json"))),
			},
			None,
			shutdown.clone(),
		)
		.into()
	}

	/// A connection whose queue the test fills and empties.
	struct FakeConnection {
		queued: AtomicUsize,
		sent: Mutex<Vec<(tokio::time::Instant, Vec<u8>)>>,
		incoming: tokio::sync::Mutex<mpsc::Receiver<Bytes>>,
		closed: tokio::sync::Notify,
		/// How many more datagrams fit the path.
		accepted: AtomicUsize,
	}

	impl FakeConnection {
		fn sent(&self, kind: u8) -> Vec<(tokio::time::Instant, Vec<u8>)> {
			let sent = self.sent.lock().unwrap();
			sent.iter()
				.filter(|(_, datagram)| datagram[0] == kind)
				.cloned()
				.collect()
		}

		/// The numbers of the frames of which a datagram was sent, in order.
		fn frames(&self) -> Vec<u32> {
			let mut frames: Vec<u32> = self
				.sent(DATAGRAM_VIDEO)
				.iter()
				.map(|(_, datagram)| u32::from_le_bytes(datagram[2..6].try_into().unwrap()))
				.collect();
			frames.dedup();
			frames
		}
	}

	impl MediaConnection for FakeConnection {
		fn max_datagram_size(&self) -> Option<usize> {
			Some(1200)
		}

		fn queue_space(&self) -> usize {
			DATAGRAM_SEND_BUFFER - self.queued.load(Ordering::Relaxed)
		}

		fn send_datagram(&self, datagram: Vec<u8>) -> Result<(), SendDatagramError> {
			let left = self.accepted.load(Ordering::Relaxed);
			let left = left.checked_sub(1).ok_or(SendDatagramError::TooLarge)?;
			self.accepted.store(left, Ordering::Relaxed);
			let mut sent = self.sent.lock().unwrap();
			sent.push((tokio::time::Instant::now(), datagram));
			Ok(())
		}

		async fn receive_datagram(&self) -> Option<Bytes> {
			self.incoming.lock().await.recv().await
		}

		async fn closed(&self) {
			self.closed.notified().await;
		}

		fn set_stream_rate(&self, _rate: u64) -> bool {
			true
		}
	}

	/// A stream over a [`FakeConnection`]: 20 Mbit/s of video at 60 fps.
	struct Stream {
		connection: Arc<FakeConnection>,
		endpoint: Arc<BrowserEndpoint>,
		/// The browser's end of the control stream.
		control: tokio::io::DuplexStream,
		/// The browser's datagrams.
		datagrams: mpsc::Sender<Bytes>,
		commands: mpsc::Receiver<BrowserCommand>,
		microphone: mpsc::Receiver<crate::session::browser::MicrophonePacket>,
		task: tokio::task::JoinHandle<Option<String>>,
		/// The encoder credits that frames hold.
		credits: Arc<AtomicUsize>,
		publish: tokio::sync::broadcast::Sender<FrameStats>,
		stats: tokio::sync::broadcast::Receiver<FrameStats>,
		_directory: tempfile::TempDir,
	}

	/// More than two average frames.
	const FULL: usize = 1024 * 1024;

	impl Stream {
		fn start() -> Self {
			let directory = tempfile::tempdir().unwrap();
			let shutdown = async_shutdown::ShutdownManager::new();
			let management = management(directory.path(), Default::default(), &shutdown);
			let (datagrams, incoming) = mpsc::channel(64);
			let connection = Arc::new(FakeConnection {
				queued: AtomicUsize::new(0),
				sent: Mutex::new(Vec::new()),
				incoming: incoming.into(),
				closed: tokio::sync::Notify::new(),
				accepted: AtomicUsize::new(usize::MAX),
			});
			let (endpoint, mut link) = BrowserEndpoint::new();
			let commands = endpoint.take_commands().unwrap();
			let microphone = endpoint.take_microphone().unwrap();
			let (control, server) = tokio::io::duplex(64 * 1024);
			let video = VideoStreamContext {
				fps: 60,
				bitrate: 20_000_000,
				format: NegotiatedVideoFormat::sdr(
					VideoCodec::H264,
					ChromaFormat::Yuv420,
					BitDepth::Eight,
					ColorRange::Limited,
				),
				..Default::default()
			};
			let params = stream_params(&video, &AudioStreamContext::default(), 20);
			let task = tokio::spawn({
				let connection = connection.clone();
				async move {
					let (recv, mut send) = tokio::io::split(server);
					let webtransport = webtransport();
					stream_media(
						&*connection,
						&mut send,
						recv,
						&mut link,
						&params,
						&webtransport,
						&management,
					)
					.await
				}
			});
			let (publish, stats) = tokio::sync::broadcast::channel(16);
			Self {
				publish,
				stats,
				connection,
				endpoint,
				control,
				datagrams,
				commands,
				microphone,
				task,
				credits: Arc::default(),
				_directory: directory,
			}
		}

		fn fill_queue(&self, full: bool) {
			let queued = if full { FULL } else { 0 };
			self.connection.queued.store(queued, Ordering::Relaxed);
		}

		async fn send_frame(&self, number: u32, key_frame: bool) {
			self.credits.fetch_add(1, Ordering::Relaxed);
			let stats = FrameStats {
				frame_number: number,
				encoded_bytes: 40_000,
				is_key_frame: key_frame,
				..Default::default()
			};
			let frame = EncodedFrame {
				data: vec![number as u8; 40_000],
				key_frame,
				recovery: false,
				frame_number: number,
				captured_at: Instant::now(),
				report: Some(FrameReport::new(stats, self.publish.clone(), Instant::now())),
				_credit: Some(NetworkCredit::new(self.credits.clone())),
			};
			self.endpoint.send_video(frame).await.unwrap();
		}

		fn credits(&self) -> usize {
			self.credits.load(Ordering::Relaxed)
		}
	}

	async fn wait(milliseconds: u64) {
		tokio::time::sleep(Duration::from_millis(milliseconds)).await;
	}

	#[tokio::test(start_paused = true)]
	async fn sound_microphone_and_control_go_on_while_a_frame_waits_for_room() {
		let mut stream = Stream::start();
		stream.fill_queue(true);
		stream.send_frame(1, true).await;
		let mut queued_at = Vec::new();
		for packet in 0..40u8 {
			queued_at.push(tokio::time::Instant::now());
			stream.endpoint.send_audio(vec![packet; 100]);
			if packet == 5 {
				write_message(&mut stream.control, CLIENT_PING, &7f64.to_le_bytes())
					.await
					.unwrap();
				let microphone = Bytes::from_static(&[DATAGRAM_MICROPHONE, 9, 0, 0, 0, 1]);
				stream.datagrams.send(microphone).await.unwrap();
			}
			if packet == 6 {
				assert_eq!(stream.microphone.try_recv().unwrap(), (9, vec![1]));
				let pong = tokio::time::timeout(Duration::ZERO, read_message(&mut stream.control)).await;
				let (kind, payload) = pong.expect("an answer to the ping").unwrap();
				assert_eq!((kind, &payload[..8]), (SERVER_PONG, &7f64.to_le_bytes()[..]));
			}
			wait(10).await;
		}
		assert_eq!(stream.connection.sent(DATAGRAM_VIDEO).len(), 0);
		assert_eq!(stream.credits(), 1, "the waiting frame keeps its credit");
		let audio = stream.connection.sent(DATAGRAM_AUDIO);
		assert_eq!(audio.len(), 40);
		for (packet, ((sent_at, datagram), queued_at)) in audio.iter().zip(&queued_at).enumerate() {
			assert_eq!(datagram[1..5], (packet as u32).to_le_bytes());
			assert_eq!(datagram[13], packet as u8);
			assert_eq!(sent_at, queued_at, "packet {packet} was sent late");
		}

		stream.fill_queue(false);
		wait(2).await;
		assert_eq!(stream.connection.frames(), [1]);
		assert_eq!(stream.credits(), 0);
	}

	#[tokio::test(start_paused = true)]
	async fn frames_go_out_in_order_and_at_once_while_there_is_room() {
		let stream = Stream::start();
		for number in 1..=3 {
			let started = tokio::time::Instant::now();
			stream.send_frame(number, number == 1).await;
			wait(1).await;
			let sent = stream.connection.sent(DATAGRAM_VIDEO);
			assert_eq!(stream.connection.frames().last(), Some(&number));
			assert_eq!(sent.last().unwrap().0, started);
		}
		assert_eq!(stream.credits(), 0);
		// The sender holds one frame, and its queue two more.
		stream.fill_queue(true);
		for number in 4..=6 {
			stream.send_frame(number, false).await;
			wait(1).await;
		}
		assert!(
			tokio::time::timeout(Duration::from_millis(50), stream.send_frame(7, false))
				.await
				.is_err(),
			"frames must not queue without a bound"
		);
		stream.fill_queue(false);
		wait(10).await;
		assert_eq!(stream.connection.frames(), [1, 2, 3, 4, 5, 6]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_frame_that_finds_no_room_is_dropped_up_to_the_next_key_frame() {
		let mut stream = Stream::start();
		stream.fill_queue(true);
		stream.send_frame(1, true).await;
		wait(490).await;
		assert_eq!(stream.credits(), 1);
		assert!(stream.commands.try_recv().is_err());
		wait(20).await;
		assert_eq!(stream.credits(), 0);
		assert!(matches!(
			stream.commands.try_recv(),
			Ok(BrowserCommand::RequestKeyFrame)
		));

		stream.fill_queue(false);
		stream.send_frame(2, false).await;
		stream.send_frame(3, false).await;
		stream.send_frame(4, true).await;
		stream.send_frame(5, false).await;
		wait(2).await;
		assert_eq!(stream.connection.frames(), [4, 5]);
		assert_eq!(stream.credits(), 0);
		assert!(stream.commands.try_recv().is_err());
	}

	#[tokio::test(start_paused = true)]
	async fn a_waiting_frame_does_not_delay_the_end_of_the_stream() {
		for browser_left in [false, true] {
			let stream = Stream::start();
			stream.fill_queue(true);
			stream.send_frame(1, true).await;
			wait(20).await;
			assert_eq!(stream.credits(), 1);
			let started = tokio::time::Instant::now();
			if browser_left {
				stream.connection.closed.notify_one();
			} else {
				stream.endpoint.send_event(BrowserEvent::Ended("Another device".into()));
			}
			let reason = stream.task.await.unwrap();
			assert_eq!(reason.as_deref(), (!browser_left).then_some("Another device"));
			assert!(started.elapsed() <= Duration::from_millis(1), "{:?}", started.elapsed());
			assert_eq!(stream.credits.load(Ordering::Relaxed), 0);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn each_frame_counts_once_with_the_packets_that_quic_took() {
		use crate::management::findings::StreamTarget;
		use crate::management::telemetry::StatsWindow;

		let mut stream = Stream::start();
		// 40,000 bytes in 35 data and 7 parity packets.
		const PACKETS: usize = 42;
		stream.send_frame(1, true).await;
		wait(1).await;
		// Waits too long.
		stream.fill_queue(true);
		stream.send_frame(2, false).await;
		wait(100).await;
		assert_eq!(stream.stats.len(), 1, "a waiting frame is not done");
		wait(450).await;
		// Skipped, because it needs the one before.
		stream.fill_queue(false);
		stream.send_frame(3, false).await;
		wait(1).await;
		// The path takes a part of it.
		stream.connection.accepted.store(10, Ordering::Relaxed);
		stream.send_frame(4, true).await;
		wait(1).await;
		stream.connection.accepted.store(usize::MAX, Ordering::Relaxed);
		stream.send_frame(5, true).await;
		wait(1).await;
		// Still waits when the browser leaves.
		stream.fill_queue(true);
		stream.send_frame(6, false).await;
		wait(1).await;
		stream.connection.closed.notify_one();
		stream.task.await.unwrap();

		let mut window = StatsWindow::new(Instant::now());
		let mut seen = Vec::new();
		while let Ok(stats) = stream.stats.try_recv() {
			window.record(&stats);
			assert_eq!(
				(stats.data_shards, stats.parity_shards, stats.fec_percentage),
				(35, 7, 20)
			);
			assert_eq!(stats.encoded_bytes, 40_000);
			seen.push((
				stats.frame_number,
				stats.attempted_packet_count,
				stats.packet_count,
				stats.failed_packet_count,
				stats.discarded_packet_count,
			));
		}
		assert_eq!(
			seen,
			[
				(1, PACKETS, PACKETS, 0, 0),
				(2, 0, 0, 0, PACKETS),
				(3, 0, 0, 0, PACKETS),
				(4, 11, 10, 1, PACKETS - 11),
				(5, PACKETS, PACKETS, 0, 0),
				(6, 0, 0, 0, PACKETS),
			]
		);
		assert_eq!(stream.credits.load(Ordering::Relaxed), 0);

		let sent = stream.connection.sent(DATAGRAM_VIDEO);
		let bytes: usize = sent.iter().map(|(_, datagram)| datagram.len()).sum();
		let target = StreamTarget {
			fps: 60,
			bitrate_bps: 20_000_000,
		};
		let end = Instant::now() + Duration::from_secs(1);
		let total = window.finish(end, 1, &target, None, Default::default());
		assert_eq!(total.packets, sent.len() as u64);
		assert_eq!((total.failed_packets, total.discarded_packets), (1, 157));
		let wire_bytes = total.wire_bitrate_bps * total.window_ms as f64 / 8000.0;
		assert!(
			(wire_bytes / bytes as f64 - 1.0).abs() < 0.01,
			"{wire_bytes} of {bytes}"
		);
	}

	/// The browser reports no losses, so automatic parity is a fixed share for it. Its bitrate is
	/// reserved once: the encoder takes nothing off a second time.
	#[tokio::test]
	async fn parity_follows_the_mode_and_is_reserved_once() {
		use crate::session::stream::video::transport::fec::EncoderBudget;

		let shutdown = async_shutdown::ShutdownManager::new();
		for (fec_mode, fec_percentage, fec_min_percentage, fec_max_percentage, expected) in [
			(FecMode::Off, 20, 0, 25, 0),
			(FecMode::Fixed, 20, 0, 25, 20),
			(FecMode::Fixed, 60, 0, 25, 60),
			(FecMode::Fixed, 200, 0, 25, 100),
			(FecMode::Fixed, 0, 0, 25, 0),
			(FecMode::Auto, 20, 5, 25, 20),
			(FecMode::Auto, 20, 30, 40, 30),
			(FecMode::Auto, 50, 0, 25, 25),
			(FecMode::Auto, 0, 0, 25, 0),
		] {
			let case = format!("{fec_mode:?} {fec_percentage}% ({fec_min_percentage} to {fec_max_percentage})");
			let config = VideoStreamConfig {
				fec_mode,
				fec_percentage,
				fec_min_percentage,
				fec_max_percentage,
				..Default::default()
			};
			let directory = tempfile::tempdir().unwrap();
			let management = management(directory.path(), config.clone(), &shutdown);
			for codec in [BrowserCodec::H264, BrowserCodec::Pyrowave] {
				let request = serde_json::from_value(serde_json::json!({
					"width": 1920, "height": 1080, "fps": 60, "bitrate_kbps": 125_000, "codecs": [codec],
				}))
				.unwrap();
				let start = negotiate(&management, &request, "127.0.0.1".parse().unwrap()).unwrap();
				let video = start.video.select_game().unwrap();
				let percent = parity_percent(&config, &video);
				assert_eq!(percent, expected, "{case}, {codec:?}");
				let audio = usize::try_from(start.audio.opus_bitrate()).unwrap();
				assert_eq!(
					video.bitrate,
					video_bitrate_within(125_000_000, expected, audio),
					"{case}"
				);

				let datagrams = Fec::new(percent).datagrams(&[7; 50_000], 1, 0, 0, 1000).unwrap();
				let parity = usize::from(expected).div_ceil(2).max(if expected == 0 { 0 } else { 2 });
				assert_eq!(datagrams.len(), 50 + parity, "{case}");

				// What the encoder does with the bitrate.
				let policy = config.fec(&video);
				let initial = policy.controller(codec == BrowserCodec::Pyrowave).percentage();
				let mut budget = EncoderBudget::new(policy.mode, initial, video.bitrate as u64, Default::default());
				assert_eq!(budget.poll(Instant::now()), None, "{case}, {codec:?}");

				// A native client that takes over negotiates a context of its own.
				let native = VideoStreamContext {
					format: video.format,
					..Default::default()
				};
				assert_eq!(config.fec(&native).mode, fec_mode, "{case}");
			}
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	/// While a profile is deleted, nothing starts in it, in the browser either.
	#[tokio::test]
	async fn a_browser_start_waits_for_the_authorization_gate() {
		let directory = tempfile::tempdir().unwrap();
		let shutdown = async_shutdown::ShutdownManager::new();
		let management = management(directory.path(), Default::default(), &shutdown);
		let request = StreamRequest {
			application_id: Some(1),
			width: 1920,
			height: 1080,
			fps: 60,
			bitrate_kbps: 20_000,
			codecs: vec![BrowserCodec::H264],
			codecs_10bit: Vec::new(),
			hdr: false,
			yuv444: false,
			audio_channels: 2,
		};
		let gate = management.clients.authorization_gate.clone().write_owned().await;
		let mut started = std::pin::pin!(start(&management, &request, "127.0.0.1".parse().unwrap()));
		let early = tokio::time::timeout(Duration::from_millis(50), &mut started).await;
		assert!(early.is_err(), "it did not wait");
		drop(gate);
		assert_eq!(started.await.err().unwrap(), "The application is not in the library.");
	}

	#[tokio::test]
	async fn browser_launch_metadata_preserves_catalog_and_requested_hdr() {
		use crate::app_scanner::legacy_id;

		let directory = tempfile::tempdir().unwrap();
		let shutdown = async_shutdown::ShutdownManager::new();
		let management = management(directory.path(), Default::default(), &shutdown);
		let mut request = StreamRequest {
			application_id: Some(legacy_id("Example game")),
			width: 1920,
			height: 1080,
			fps: 60,
			bitrate_kbps: 20_000,
			codecs: vec![BrowserCodec::H264],
			codecs_10bit: vec![BrowserCodec::Hevc],
			hdr: true,
			yuv444: false,
			audio_channels: 2,
		};
		let peer = "127.0.0.1".parse().unwrap();
		for requested in [true, false] {
			request.hdr = requested;
			let start = negotiate(&management, &request, peer).unwrap();
			let video = start.video.select_game().unwrap();
			let params = stream_params(&video, &start.audio, 20);
			assert_eq!(start.launch_metadata.requested_hdr, Some(requested));
			assert_eq!(start.launch_metadata.application_key, "manual:0");
			assert_eq!(start.launch_metadata.application_source, "manual");
			assert!(start.launch_metadata.application_native_id.is_empty());
			assert!(start.launch_metadata.client_name.is_empty());
			assert!(!video.format.hdr);
			assert!(!params.hdr);
		}
		shutdown.trigger_shutdown(crate::ShutdownReason::AppQuit).unwrap();
	}

	#[test]
	fn desktop_browser_uses_its_own_codec_mask_and_sdr_offer() {
		use crate::healthcheck::{CODEC_AV1_MAIN8, CODEC_AV1_MAIN10, CODEC_H264, CODEC_HEVC};

		let sdr = |codec| NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, BitDepth::Eight, ColorRange::Limited);
		let offer = BrowserVideoOffer {
			template: VideoStreamContext {
				width: 1920,
				height: 1080,
				fps: 60,
				packet_size: TAKEOVER_PACKET_SIZE,
				bitrate: 20_000_000,
				..Default::default()
			},
			sdr: vec![sdr(VideoCodec::Av1), sdr(VideoCodec::Hevc), sdr(VideoCodec::H264)],
			hdr: vec![NegotiatedVideoFormat::hdr10(
				VideoCodec::Av1,
				ChromaFormat::Yuv420,
				ColorRange::Limited,
			)],
			game_codecs: CODEC_AV1_MAIN8 | CODEC_AV1_MAIN10,
			game_hdr: true,
		};
		let game = offer.select_game().unwrap();
		assert_eq!(game.format.codec, VideoCodec::Av1);
		assert!(game.format.hdr);
		let desktop = offer.select_desktop(CODEC_H264 | CODEC_HEVC).unwrap();
		assert_eq!(desktop.format.codec, VideoCodec::Hevc);
		assert!(!desktop.format.hdr);
		assert_eq!(offer.select_desktop(CODEC_H264).unwrap().format.codec, VideoCodec::H264);
		let params = stream_params(&desktop, &AudioStreamContext::default(), 20);
		assert_eq!(params.codec, BrowserCodec::Hevc);
		assert!(!params.hdr);
		assert!(offer.select_desktop(0).is_err());
	}

	#[test]
	fn desktop_browser_rejects_a_forced_unsupported_codec() {
		let offer = BrowserVideoOffer {
			template: VideoStreamContext::default(),
			sdr: vec![NegotiatedVideoFormat::sdr(
				VideoCodec::Av1,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Limited,
			)],
			hdr: vec![],
			game_codecs: crate::healthcheck::CODEC_AV1_MAIN8,
			game_hdr: false,
		};
		let error = offer.select_desktop(crate::healthcheck::CODEC_H264).unwrap_err();
		assert!(error.contains("no codec"));
	}

	#[test]
	fn pyrowave_and_full_chroma_are_asked_for_by_name() {
		let request: StreamRequest = serde_json::from_value(serde_json::json!({
			"width": 1920, "height": 1080, "fps": 60, "bitrate_kbps": 125_000,
			"codecs": ["pyrowave"], "codecs_10bit": ["pyrowave"], "yuv444": true,
		}))
		.unwrap();
		assert_eq!(request.codecs, [BrowserCodec::Pyrowave]);
		assert!(request.yuv444);
		assert_eq!(VideoCodec::from(BrowserCodec::Pyrowave), VideoCodec::PyroWave);
		// Older pages send neither.
		let request: StreamRequest = serde_json::from_value(serde_json::json!({
			"width": 1920, "height": 1080, "fps": 60, "bitrate_kbps": 20_000, "codecs": ["hevc"],
		}))
		.unwrap();
		assert!(!request.yuv444);
		assert_eq!(serde_json::to_value(BrowserCodec::Pyrowave).unwrap(), "pyrowave");
	}

	#[test]
	fn microphone_datagrams_carry_a_sequence_and_opus() {
		assert_eq!(microphone_packet(&[3, 5, 0, 0, 0, 9, 9]), Some((5, vec![9, 9])));
		assert_eq!(microphone_packet(&[3, 5, 0, 0, 0]), None);
		assert_eq!(microphone_packet(&[1, 5, 0, 0, 0, 9]), None);
	}
}
