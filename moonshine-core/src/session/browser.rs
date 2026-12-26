//! A browser as the client of a session: the web interface's Play page.
//!
//! A browser streams through the same session as a Moonlight client. It owns an authorization
//! generation like a `/launch` or `/resume` does (see `session::authorization`), but its endpoint
//! is a [`BrowserEndpoint`] instead of a network address: no PING, ENet connection or microphone
//! datagram from the network is admitted for that generation. The media workers deliver to it
//! while its generation is current:
//!
//! - video: the packet consumer hands encoded frames (with their in-flight credit) to the packet
//!   handler instead of packetizing them, and the handler forwards them here;
//! - audio: the packet handler forwards the Opus payload of each audio data packet (the browser
//!   context is unencrypted; audio FEC packets are not sent);
//! - control: the control loop takes the browser's commands (input, key frame and reference
//!   frame invalidation requests, start) as the active peer's, sends it feedback, and detaches it
//!   when its command channel closes, as for a Moonlight client that disconnects;
//! - microphone: the microphone receiver decodes the browser's plain Opus packets.
//!
//! A Moonlight `/resume` replaces the browser's generation, and a browser joins a session whose
//! client went away the same way. The web interface carries the endpoint over WebTransport
//! (`management::web::stream`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::{broadcast, mpsc};

use crate::session::stream::video::transport::NetworkCredit;
use crate::session::stream::video::{FrameStats, NegotiatedVideoFormat, VideoCodec, VideoStreamContext};

/// An encoded video frame for the browser, which does its own framing.
pub struct EncodedFrame {
	/// The bitstream: Annex B for H.264 and HEVC, OBUs for AV1, and for PyroWave a whole
	/// frame (its start-of-frame header and blocks), which the browser decodes with WebGPU.
	pub data: Vec<u8>,
	pub key_frame: bool,
	/// The frame recovers from a reference frame invalidation without referring to lost frames.
	pub recovery: bool,
	/// Counts from 1 after each reset of the stream; the browser's invalidations refer to it.
	pub frame_number: u32,
	/// When the capture backend made the frame.
	pub captured_at: Instant,
	/// The encoder's in-flight credit: capture admission waits while frames queue for the
	/// browser, so a slow connection drops captures instead of queueing them.
	pub(crate) _credit: Option<NetworkCredit>,
	/// Published when the frame is dropped, sent or not.
	pub(crate) report: Option<FrameReport>,
}

/// The statistics of a frame on its way to the browser. They are published once, when this is
/// dropped with its frame: they say what the browser's sender noted by then, or that nothing
/// was sent when the frame never got there.
pub(crate) struct FrameReport {
	stats: FrameStats,
	publish: broadcast::Sender<FrameStats>,
	captured_at: Instant,
	handed_over: Instant,
	packetized: Option<Instant>,
}

impl FrameReport {
	pub(crate) fn new(stats: FrameStats, publish: broadcast::Sender<FrameStats>, captured_at: Instant) -> Self {
		Self {
			stats,
			publish,
			captured_at,
			handed_over: Instant::now(),
			packetized: None,
		}
	}

	/// The packets that the frame takes. Those not sent count as discarded.
	pub(crate) fn planned(&mut self, data: usize, parity: usize, parity_percent: u8) {
		self.stats.data_shards = data;
		self.stats.parity_shards = parity;
		self.stats.fec_percentage = parity_percent;
		self.stats.requested_fec_percentage = parity_percent;
		self.stats.discarded_packet_count = data + parity;
	}

	/// The packets are made; from here the frame waits for the network.
	pub(crate) fn packetized(&mut self, started: Instant) {
		let now = Instant::now();
		self.stats.enqueue = started.saturating_duration_since(self.handed_over);
		self.stats.packetize = now.saturating_duration_since(started);
		self.packetized = Some(now);
	}

	/// QUIC took a packet of `bytes` (`Some`), or refused it.
	pub(crate) fn attempted(&mut self, bytes: Option<usize>) {
		self.stats.attempted_packet_count += 1;
		self.stats.discarded_packet_count = self.stats.discarded_packet_count.saturating_sub(1);
		match bytes {
			Some(bytes) => {
				self.stats.packet_count += 1;
				self.stats.wire_bytes += bytes;
			},
			None => self.stats.failed_packet_count += 1,
		}
	}
}

impl Drop for FrameReport {
	fn drop(&mut self) {
		let now = Instant::now();
		match self.packetized {
			Some(packetized) => self.stats.send = now.saturating_duration_since(packetized),
			None => self.stats.enqueue = now.saturating_duration_since(self.handed_over),
		}
		self.stats.total = now.saturating_duration_since(self.captured_at);
		let _ = self.publish.send(std::mem::take(&mut self.stats));
	}
}

impl std::fmt::Debug for EncodedFrame {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("EncodedFrame")
			.field("bytes", &self.data.len())
			.field("key_frame", &self.key_frame)
			.field("recovery", &self.recovery)
			.field("frame_number", &self.frame_number)
			.finish()
	}
}

/// What the browser asks of its session.
#[derive(Debug)]
pub enum BrowserCommand {
	/// The browser is ready for the media (GameStream's `StartB`).
	Start,
	/// A Moonlight input packet: event type (u32, little-endian) and payload, as in the control
	/// stream's input message.
	Input(Vec<u8>),
	/// A frame was lost and no recovery is possible.
	RequestKeyFrame,
	/// The frames from `first` were lost; `last` is the newest frame the browser saw.
	InvalidateReferenceFrames { first: u32, last: u32 },
}

/// What the session tells the browser, besides video and audio.
#[derive(Debug)]
pub enum BrowserEvent {
	/// A Moonlight feedback packet (rumble, trigger effects, LEDs), as the control stream would
	/// send it.
	Feedback(Vec<u8>),
	/// The browser no longer streams the session, with the reason for the user.
	Ended(String),
}

/// Frames waiting for the browser's sender. Few: the encoder's credits do the rest.
const VIDEO_QUEUE: usize = 2;
/// Opus packets waiting for the browser's sender (10 ms each at most).
const AUDIO_QUEUE: usize = 32;
/// Commands the browser can queue (input bursts).
const COMMAND_QUEUE: usize = 256;
/// Events queued for the browser.
const EVENT_QUEUE: usize = 32;
/// A microphone packet from the browser: its sequence number and an Opus packet (mono, 48 kHz).
pub type MicrophonePacket = (u32, Vec<u8>);

/// Microphone packets queued for the decoder.
const MICROPHONE_QUEUE: usize = 32;

/// Identifies endpoints, so authorizations compare equal only for the same browser.
static NEXT_ENDPOINT: AtomicU64 = AtomicU64::new(1);

/// The session side of a browser's stream, carried by its authorization generation.
pub struct BrowserEndpoint {
	id: u64,
	video: mpsc::Sender<EncodedFrame>,
	audio: mpsc::Sender<(Instant, Vec<u8>)>,
	events: mpsc::Sender<BrowserEvent>,
	/// Taken by the control loop when it adopts the generation.
	commands: Mutex<Option<mpsc::Receiver<BrowserCommand>>>,
	/// Taken by the microphone receiver when it adopts the generation.
	microphone: Mutex<Option<mpsc::Receiver<MicrophonePacket>>>,
}

impl std::fmt::Debug for BrowserEndpoint {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BrowserEndpoint").field("id", &self.id).finish()
	}
}

impl PartialEq for BrowserEndpoint {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}

impl Eq for BrowserEndpoint {}

/// The browser's side: what the WebTransport connection sends and receives.
pub struct BrowserLink {
	pub video: mpsc::Receiver<EncodedFrame>,
	/// Opus packets, with the time at which each was queued.
	pub audio: mpsc::Receiver<(Instant, Vec<u8>)>,
	pub events: mpsc::Receiver<BrowserEvent>,
	/// Dropping this sender detaches the browser from the session.
	pub commands: mpsc::Sender<BrowserCommand>,
	/// Opus packets from the browser's microphone (mono, 48 kHz) with their sequence numbers.
	pub microphone: mpsc::Sender<MicrophonePacket>,
}

impl BrowserEndpoint {
	/// A new endpoint and the browser's side of it.
	pub fn new() -> (Arc<Self>, BrowserLink) {
		let (video_tx, video) = mpsc::channel(VIDEO_QUEUE);
		let (audio_tx, audio) = mpsc::channel(AUDIO_QUEUE);
		let (events_tx, events) = mpsc::channel(EVENT_QUEUE);
		let (commands, commands_rx) = mpsc::channel(COMMAND_QUEUE);
		let (microphone, microphone_rx) = mpsc::channel(MICROPHONE_QUEUE);
		let endpoint = Arc::new(Self {
			id: NEXT_ENDPOINT.fetch_add(1, Ordering::Relaxed),
			video: video_tx,
			audio: audio_tx,
			events: events_tx,
			commands: Mutex::new(Some(commands_rx)),
			microphone: Mutex::new(Some(microphone_rx)),
		});
		(
			endpoint,
			BrowserLink {
				video,
				audio,
				events,
				commands,
				microphone,
			},
		)
	}

	/// Send a frame; waits while the browser's queue is full (the caller bounds the wait).
	pub(crate) async fn send_video(&self, frame: EncodedFrame) -> Result<(), ()> {
		self.video.send(frame).await.map_err(|_| ())
	}

	/// Queue an Opus packet; a full queue drops it (the browser conceals a short gap) rather than
	/// holding back the audio worker.
	pub(crate) fn send_audio(&self, opus: Vec<u8>) {
		let _ = self.audio.try_send((Instant::now(), opus));
	}

	pub(crate) fn send_event(&self, event: BrowserEvent) {
		let _ = self.events.try_send(event);
	}

	/// Whether the browser's side still exists.
	pub(crate) fn is_connected(&self) -> bool {
		!self.events.is_closed()
	}

	/// The command receiver, once: the control loop that adopts the generation owns it.
	pub(crate) fn take_commands(&self) -> Option<mpsc::Receiver<BrowserCommand>> {
		self.commands.lock().unwrap_or_else(PoisonError::into_inner).take()
	}

	/// The microphone receiver, once.
	pub(crate) fn take_microphone(&self) -> Option<mpsc::Receiver<MicrophonePacket>> {
		self.microphone.lock().unwrap_or_else(PoisonError::into_inner).take()
	}
}

/// The browser's ordered decoder offers and its codec-independent stream parameters.
/// Game Mode's probe is known at startup; Desktop Mode's is known only after capture is launched.
pub(crate) struct BrowserVideoOffer {
	pub template: VideoStreamContext,
	pub sdr: Vec<NegotiatedVideoFormat>,
	pub hdr: Vec<NegotiatedVideoFormat>,
	pub game_codecs: u32,
	pub game_hdr: bool,
}

impl BrowserVideoOffer {
	pub(crate) fn select_game(&self) -> Result<VideoStreamContext, String> {
		self.select(self.game_codecs, self.game_hdr)
	}

	/// The desktop capture currently supplies SDR pixels. The browser has separate decoder
	/// offers for SDR and HDR, so do not select an HDR format from Game Mode's capability.
	pub(crate) fn select_desktop(&self, mask: u32) -> Result<VideoStreamContext, String> {
		self.select(mask, false)
	}

	fn select(&self, mask: u32, hdr: bool) -> Result<VideoStreamContext, String> {
		let offers = if hdr { &self.hdr } else { &self.sdr };
		let format = offers
			.iter()
			.copied()
			.find(|format| crate::healthcheck::supports_video_format(mask, *format))
			.ok_or_else(|| {
				format!(
					"This session encodes no {}codec that this browser decodes.",
					if hdr { "10-bit " } else { "" }
				)
			})?;
		let video = VideoStreamContext {
			format,
			..self.template.clone()
		};
		video.validate()?;
		// A PyroWave frame takes the frame's share of the bitrate, within PyroWave's frame bounds.
		if format.codec == VideoCodec::PyroWave
			&& crate::session::stream::video::pyrowave::frame_budget(video.bitrate, video.fps).is_none()
		{
			return Err(format!(
				"PyroWave needs between 1 KiB and 3 MiB for each frame: {} Mb/s at {} FPS is outside that. Change the bitrate or the frame rate.",
				video.bitrate / 1_000_000,
				video.fps
			));
		}
		Ok(video)
	}
}

/// What a browser asks to stream, before selecting the session's video profile.
pub(crate) struct BrowserStart {
	/// The application to launch, with its ID, or `None` to resume the running session only.
	pub application: Option<(crate::session::application::ApplicationConfig, i32)>,
	/// Launch-only metadata, including HDR preference before capability selection.
	pub launch_metadata: crate::session::LaunchMetadata,
	/// The browser's address, for logs and status.
	pub peer: std::net::IpAddr,
	pub video: BrowserVideoOffer,
	pub audio: crate::session::stream::audio::AudioStreamContext,
}

/// Fresh keys for a browser's session. The browser's media are not encrypted with them (its
/// connection is), but the session keeps keys for every generation, and a Moonlight client
/// that takes over brings its own.
pub(crate) fn session_keys() -> Result<crate::session::keys::SessionKeyData, String> {
	use aws_lc_rs::rand::{SecureRandom, SystemRandom};
	let mut random = [0u8; 20];
	SystemRandom::new()
		.fill(&mut random)
		.map_err(|_| "Pyroshine could not make the session keys.".to_string())?;
	let key: String = random[..16].iter().map(|byte| format!("{byte:02x}")).collect();
	let key_id = i32::from_le_bytes(random[16..].try_into().unwrap_or_default()) & 0x7fff_ffff;
	crate::session::keys::SessionKeyData::from_params(&key, &key_id.to_string())
		.map_err(|_| "Pyroshine could not make the session keys.".to_string())
}

/// The Opus payload of a GameStream audio data packet (RTP payload type 97), or `None` for an
/// audio FEC packet. The browser context is unencrypted, so the payload is plain Opus.
pub(crate) fn audio_payload(packet: &[u8]) -> Option<&[u8]> {
	const RTP_HEADER: usize = 12;
	const OPUS_PAYLOAD_TYPE: u8 = 97;
	if packet.len() <= RTP_HEADER || packet[1] & 0x7f != OPUS_PAYLOAD_TYPE {
		return None;
	}
	Some(&packet[RTP_HEADER..])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn endpoints_are_equal_only_to_themselves() {
		let (a, _link_a) = BrowserEndpoint::new();
		let (b, _link_b) = BrowserEndpoint::new();
		assert_eq!(*a, *a);
		assert_ne!(*a, *b);
	}

	#[test]
	fn the_command_and_microphone_receivers_are_taken_once() {
		let (endpoint, _link) = BrowserEndpoint::new();
		assert!(endpoint.take_commands().is_some());
		assert!(endpoint.take_commands().is_none());
		assert!(endpoint.take_microphone().is_some());
		assert!(endpoint.take_microphone().is_none());
	}

	#[test]
	fn a_dropped_link_disconnects_the_endpoint() {
		let (endpoint, link) = BrowserEndpoint::new();
		assert!(endpoint.is_connected());
		drop(link);
		assert!(!endpoint.is_connected());
	}

	#[test]
	fn audio_keeps_the_time_at_which_it_was_queued() {
		let (endpoint, mut link) = BrowserEndpoint::new();
		endpoint.send_audio(vec![1]);
		let queued_before = Instant::now();
		std::thread::sleep(std::time::Duration::from_millis(1));
		let (at, packet) = link.audio.try_recv().unwrap();
		assert!(at <= queued_before);
		assert_eq!(packet, [1]);
	}

	#[test]
	fn only_audio_data_packets_carry_opus() {
		let mut data = vec![0x80, 97, 0, 1, 0, 0, 0, 10, 0, 0, 0, 0];
		data.extend([1, 2, 3]);
		assert_eq!(audio_payload(&data), Some(&[1u8, 2, 3][..]));
		let mut fec = data.clone();
		fec[1] = 127;
		assert_eq!(audio_payload(&fec), None);
		assert_eq!(audio_payload(&data[..12]), None);
	}
}
