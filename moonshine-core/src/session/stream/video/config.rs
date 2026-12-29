//! Configuration of the video stream.

use super::VideoCodec;
use super::transport::link_budget::PyroWavePacing;
use serde::{Deserialize, Serialize};
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::transport::fec::{FecChoice, FecMode, FecPolicy};

use super::context::VideoStreamContext;
use super::pyrowave_protocol::PyroWaveDialect;
use super::transport::{link_budget, packet_size, packetizer};
use super::{pipeline, pyrowave};

/// Configuration for the video stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoStreamConfig {
	/// Port to use for streaming video data.
	pub port: u16,

	/// What percentage of data packets should be parity packets.
	pub fec_percentage: u8,

	/// Whether FEC is disabled, fixed, or driven by client feedback.
	pub fec_mode: FecMode,

	/// Lower bound for automatic FEC.
	pub fec_min_percentage: u8,

	/// Upper bound for automatic FEC.
	pub fec_max_percentage: u8,

	/// Lower the bitrate while the network to a client that reports arrivals
	/// cannot carry it, and raise it again (`adaptation`).
	pub adaptive_bitrate: bool,

	/// The switch for LAN encryption before 0.24, which `stream.lan_encryption_mode` replaced. Only
	/// read from existing files: without a LAN policy, `true` still means encryption when supported.
	/// Neither the web interface nor a new file has it.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub encrypt: bool,

	/// Emit periodic capture, pipeline, transport, and runtime statistics.
	/// Disabling this also skips diagnostic accumulation and process sampling;
	/// benchmark frame statistics and operational warnings remain available.
	pub log_stats: bool,
	/// GPU scheduling preference for cross-process PyroWave encoding; auto prefers graphics.
	pub pyrowave_queue: pyrowave::PyroWaveQueueMode,
	/// How fast PyroWave frames are sent: at the stream bitrate, or at a share
	/// of a known wired link (see [`PyroWavePacing`]). `bitrate` also keeps the
	/// other codecs from being sent at the link's speed
	/// ([`VideoStreamContext::pace_by_link`]).
	pub pyrowave_pacing: PyroWavePacing,
	/// Queue for H.264/HEVC/AV1 RGB-to-YCbCr conversion; auto prefers a
	/// dedicated compute family so a GPU-bound game cannot delay it.
	pub conversion_queue: pipeline::ConversionQueueMode,
	/// Which encoder implementations encode H.264/HEVC/AV1: `auto` uses Vulkan
	/// Video wherever it encodes a profile and VA-API or NVENC for the profiles
	/// it cannot; `vulkan`, `vaapi` or `nvenc` use only that one.
	pub encoder: pipeline::EncoderPreference,

	/// Upper bound for the client-requested video packet size, in bytes.
	///
	/// Moonlight's default packet size (1392 bytes) can exceed the path MTU
	/// over VPNs and tunnels, causing fragmented, dropped video. When non-zero,
	/// the client's `x-nv-video[0].packetSize` is clamped to this value; a
	/// smaller client request is honored. `0` disables the cap.
	///
	/// This is the stream's packet size, not a raw interface MTU: the on-wire
	/// UDP payload is `max_packet_size + 16` bytes. For example, to fit a
	/// 1420-byte WireGuard MTU over IPv4, use 1376 (1420 minus the 20-byte IP
	/// and 8-byte UDP headers and the 16-byte stream overhead).
	#[serde(default)]
	pub max_packet_size: usize,

	/// Threads computing FEC parity for large frames. `0` (default) uses a
	/// quarter of the host's hardware threads, at least one and at most four;
	/// a larger value is capped at the host's threads.
	#[serde(default)]
	pub fec_threads: usize,
}

/// Smallest accepted packet size cap. Lower values would leave almost no room
/// for payload after the 16-byte NV video header, so they are ignored.
const MIN_PACKET_SIZE: usize = 200;

impl VideoStreamConfig {
	/// Clamp a client-requested video packet size to `max_packet_size`.
	///
	/// A client only asks for what it believes it can receive, so a request
	/// smaller than the cap is honored; the cap only lowers oversized requests.
	/// A cap of `0` disables the limit.
	///
	/// The cap bounds the on-wire datagram at `max_packet_size + 16` bytes. An
	/// encrypted stream's packet size excludes its 32-byte per-shard prefix
	/// (Moonlight subtracts it before announcing), so the cap does as well.
	pub(crate) fn clamp_packet_size(&self, requested: usize, encrypted: bool) -> usize {
		if self.max_packet_size == 0 {
			return requested;
		}
		if self.max_packet_size < MIN_PACKET_SIZE {
			tracing::warn!(
				"max_packet_size {} is below the minimum of {MIN_PACKET_SIZE}, ignoring the cap.",
				self.max_packet_size
			);
			return requested;
		}
		let cap = if encrypted {
			self.max_packet_size - packetizer::ENC_PREFIX_SIZE
		} else {
			self.max_packet_size
		};
		requested.min(cap)
	}
}

impl VideoStreamConfig {
	/// The parity of a stream with `ctx`: the client's choice, except that
	/// PyroWave keeps the host's. A browser gets the host's with every codec.
	pub(crate) fn fec(&self, ctx: &VideoStreamContext) -> FecPolicy {
		let host = self.host_fec();
		if ctx.pyrowave_dialect == Some(PyroWaveDialect::Foundation) {
			return match host.mode {
				FecMode::Off => host,
				FecMode::Fixed if host.percentage == 0 => host,
				FecMode::Fixed | FecMode::Auto => FecPolicy {
					mode: FecMode::Fixed,
					percentage: packetizer::foundation::XOR_PERCENT,
					..host
				},
			};
		}
		if ctx.format.codec == VideoCodec::PyroWave && ctx.fec_choice != FecChoice::Unreported {
			host
		} else {
			ctx.fec_choice.policy(host)
		}
	}

	fn host_fec(&self) -> FecPolicy {
		FecPolicy {
			mode: self.fec_mode,
			percentage: self.fec_percentage,
			min: self.fec_min_percentage,
			max: self.fec_max_percentage,
		}
	}

	/// The parity that a PyroWave stream sends on top of its bitrate.
	pub(crate) fn pyrowave_fec_percentage(&self) -> u8 {
		self.host_fec().reserved()
	}

	/// Highest PyroWave bitrate allowed by the link and wire framing.
	/// Record streams use their least FEC to leave room for automatic parity
	/// and have no link cap when the path speed is unknown.
	pub(crate) fn pyrowave_link_bitrate(&self, ctx: &VideoStreamContext) -> Option<usize> {
		let parity = self.fec(ctx).least();
		if ctx.pyrowave_dialect == Some(PyroWaveDialect::Foundation) {
			let packet = packet_size::fallback_size(ctx.packet_size);
			let body = packetizer::foundation::body_size(packet)?;
			let max_frame = packetizer::foundation::max_codec_bytes(packet)?;
			let frame_limit = max_frame.saturating_sub(8).saturating_mul(8 * ctx.fps as usize);
			let wire_packet = packetizer::wire_shard_size(packet, ctx.encrypt_video)?;
			let link_limit =
				link_budget::max_video_bitrate_for_payload(ctx.path_link_mbps(), wire_packet, body, parity).map_or(
					usize::MAX,
					|bps| {
						// Leave room for the separate frame header, the last data shard's
						// padding and the parity of the final partial group.
						let framing = (2 + usize::from(parity != 0)) * body + packetizer::foundation::LATENCY_TLV_BYTES;
						let window_ms = super::pyrowave_protocol::foundation::WINDOW.as_millis();
						let duty = (u128::from(ctx.fps) * window_ms).min(1000);
						let bps = u128::from(bps) * duty / 1000;
						usize::try_from(bps)
							.unwrap_or(usize::MAX)
							.saturating_sub(framing * 8 * ctx.fps as usize)
					},
				);
			return Some(frame_limit.min(link_limit));
		}
		link_budget::max_video_bitrate(ctx.path_link_mbps(), ctx.packet_size, parity)
			.map(|bps| usize::try_from(bps).unwrap_or(usize::MAX))
	}
}

impl Default for VideoStreamConfig {
	fn default() -> Self {
		Self {
			port: 47998,
			fec_percentage: 20,
			// Fixed preserves the behavior of configurations written before the
			// explicit policy fields existed. Users opt into feedback with `auto`.
			fec_mode: FecMode::Fixed,
			fec_min_percentage: 0,
			fec_max_percentage: 25,
			// A client that is offered this turns its own control off.
			adaptive_bitrate: false,
			encrypt: false,
			log_stats: true,
			pyrowave_queue: pyrowave::PyroWaveQueueMode::Auto,
			pyrowave_pacing: PyroWavePacing::Auto,
			conversion_queue: pipeline::ConversionQueueMode::Auto,
			encoder: pipeline::EncoderPreference::Auto,
			max_packet_size: 0,
			fec_threads: 0,
		}
	}
}

/// The video bitrate that keeps a stream within `configured` bits per second,
/// as Sunshine computes it from `x-ml-video.configuredBitrateKbps` in
/// `cmd_announce()` (src/rtsp.cpp): take off the FEC parity (unless over
/// 80%), then the audio bitrate (at most a fifth of what's left), then
/// 500 kb/s for packet headers and control traffic (at most a tenth). The caps
/// stop a low bitrate from leaving almost nothing for video.
pub fn video_bitrate_within(configured: usize, fec_percentage: u8, audio_bitrate: usize) -> usize {
	let mut bitrate = configured as u64;
	if fec_percentage <= 80 {
		bitrate = bitrate * (100 - u64::from(fec_percentage)) / 100;
	}
	bitrate -= (audio_bitrate as u64).min(bitrate / 5);
	bitrate -= 500_000.min(bitrate / 10);
	bitrate as usize
}
