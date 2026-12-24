//! The negotiated properties of one video epoch.

// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::format::{ChromaFormat, NegotiatedVideoFormat, VideoCodec};
use super::transport::fec::FecChoice;
use super::transport::gso_socket::FramePacing;

use super::picture_protocol::packed_444_size;
use super::pyrowave_protocol;
use super::transport::{gso_socket, link_budget, packetizer};
use crate::session::application::StreamLimits;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoStreamContext {
	/// Explicit setup-time PyroWave dialect; conventional codecs use None.
	pub pyrowave_dialect: Option<pyrowave_protocol::PyroWaveDialect>,
	/// A record-framed client that presents by the control stream's HDR mode
	/// (see [`pyrowave_protocol::record_client_follows_hdr_mode`]): SDR frames
	/// of an HDR10 PyroWave stream are encoded as SDR with HDR mode off.
	pub pyrowave_sdr_as_sdr: bool,
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// Size of each encoded packet in bytes.
	pub packet_size: usize,

	/// Target bitrate for the video stream in bits per second.
	pub bitrate: usize,

	/// Minimum number of FEC packets to include for each frame.
	pub minimum_fec_packets: u32,

	/// The parity the client asks for (`VideoStreamConfig::fec`).
	pub fec_choice: FecChoice,

	/// Whether to apply QoS markings to video stream packets.
	pub qos: bool,

	/// Fully negotiated codec, chroma, bit depth, and color representation.
	pub format: NegotiatedVideoFormat,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,

	/// The client confirms marked frames, and the encoder keeps the newest
	/// confirmed one to recover from.
	pub acknowledged_references: bool,

	/// The bitrate follows the client's network (`adaptation`).
	pub adaptive_bitrate: bool,

	/// Whether the client has enabled video encryption.
	pub encrypt_video: bool,

	/// Whether each frame's header carries its capture time
	/// (`x-ml-video.captureTiming:1`).
	pub capture_timing: bool,

	/// Physical Ethernet speed in Mb/s of the host interface that routes to the
	/// client, 0 when unknown (Wi-Fi, bridges, VPNs, browser streams). With
	/// [`Self::client_link_mbps`] it bounds the PyroWave bitrate, its FEC and
	/// its pacing; see `link_budget.rs`.
	pub link_mbps: u64,

	/// Wired Ethernet speed in Mb/s the PyroWave client reported for its end
	/// (`x-ss-pyrowave.linkMbps`), 0 when it reported none.
	pub client_link_mbps: u64,

	/// Link whose burst share PyroWave frames are sent at, 0 to pace them at
	/// the bitrate; resolved from `pyrowave_pacing` and both links at ANNOUNCE.
	pub pacing_link_mbps: u64,

	/// Pace in Mb/s at which a PyroWave client measured that frames reach it
	/// whole, 0 when it did not. It replaces the pace from the links.
	pub measured_pace_mbps: u64,
	/// The application's limits. Bitrate and frame rate are within them already;
	/// its screen follows them too (`output_mode`).
	pub limits: StreamLimits,
}

impl VideoStreamContext {
	/// Size of the picture that the encoder codes.
	pub(crate) fn coded_size(&self) -> (u32, u32) {
		if self.format.packed_444 {
			packed_444_size(self.width, self.height)
		} else {
			(self.width, self.height)
		}
	}

	/// Transmit pacing for video frames.
	///
	/// PyroWave paces against capture timestamps across its bitrate window or
	/// negotiated wired link burst share. Conventional inter-frame codecs
	/// (H.264, HEVC, AV1) use bounded burst pacing starting at send time so
	/// single-chunk frames go out immediately, normal P-frames finish in a few
	/// milliseconds, and large P-frames / unprotected IDR frames do not
	/// overflow the OS default `SO_SNDBUF` (~208 KiB) or burst at host NIC
	/// line rate into slower downstream hops.
	pub(super) fn frame_pacing(&self) -> Option<FramePacing> {
		let bitrate_bps = u64::try_from(self.bitrate).unwrap_or(u64::MAX);
		if bitrate_bps == 0 {
			return None;
		}
		let path_link = self.path_link_mbps();
		let link_bps = link_budget::usable_link_bps(path_link);
		if self.format.codec == VideoCodec::PyroWave {
			Some(FramePacing {
				bitrate_bps,
				frame_interval: std::time::Duration::from_secs(1) / self.fps.max(1),
				link_bps,
				burst_bps: match self.measured_pace_mbps {
					0 => link_budget::burst_bps(self.pacing_link_mbps),
					measured => measured.saturating_mul(1_000_000),
				},
				group: None,
			})
		} else {
			Some(FramePacing {
				bitrate_bps,
				// Conventional VBR frames vary from 1-chunk P-frames to
				// multi-megabyte IDRs and start pacing at send time; leaving
				// `frame_interval` zero keeps `pacing_schedule` from compressing
				// a large unprotected IDR back into a line-rate burst.
				frame_interval: std::time::Duration::ZERO,
				link_bps,
				burst_bps: link_budget::conventional_burst_bps(bitrate_bps, path_link),
				group: None,
			})
		}
	}

	/// The slower of the known links between host and client, 0 when neither
	/// is known.
	pub(crate) fn path_link_mbps(&self) -> u64 {
		link_budget::path_link_mbps(self.link_mbps, self.client_link_mbps)
	}

	/// Check every value that timing, allocation, encoder and transport code
	/// consume. Callers validate before pausing or reconfiguring a live epoch.
	pub(crate) fn validate(&self) -> Result<(), String> {
		crate::session::negotiation::validate_display_mode(self.width, self.height, self.fps)?;
		self.format.validate().map_err(str::to_string)?;
		let minimum = if self.capture_timing {
			packetizer::MIN_TIMED_VIDEO_PACKET_SIZE
		} else {
			packetizer::MIN_VIDEO_PACKET_SIZE
		};
		if self.packet_size < minimum {
			return Err(format!(
				"video packet size {} is below the {minimum}-byte protocol minimum",
				self.packet_size
			));
		}
		match packetizer::wire_shard_size(self.packet_size, self.encrypt_video) {
			Some(shard) if shard <= gso_socket::MAX_UDP_PAYLOAD => {},
			_ => {
				return Err(format!(
					"video packet size {} does not fit one UDP datagram{}",
					self.packet_size,
					if self.encrypt_video { " with encryption" } else { "" }
				));
			},
		}
		if self.bitrate == 0 {
			return Err("video bitrate must be non-zero".to_string());
		}
		// Vulkan Video rate control takes a 32-bit bit rate; PyroWave budgets
		// with checked `usize` arithmetic and has no such limit.
		if self.format.codec != VideoCodec::PyroWave && u32::try_from(self.bitrate).is_err() {
			return Err(format!(
				"video bitrate {} bps exceeds the {} encoder's 32-bit rate-control range",
				self.bitrate, self.format.codec
			));
		}
		// H.264 and HEVC encode whole 4:2:0 chroma samples and crop the coded
		// picture in units of two luma samples (CropUnitX/Y, SubWidthC and
		// SubHeightC are 2), so an odd extent would decode one pixel larger.
		// AV1 signals the exact frame size and 4:4:4 crops per pixel. A packed picture
		// is even whatever it holds.
		if !self.format.packed_444
			&& matches!(self.format.codec, VideoCodec::H264 | VideoCodec::Hevc)
			&& self.format.chroma == ChromaFormat::Yuv420
			&& (!self.width.is_multiple_of(2) || !self.height.is_multiple_of(2))
		{
			return Err(format!(
				"{} 4:2:0 cannot represent the odd extent {}x{} (it crops in 2-pixel units); \
				 request an even extent, 4:4:4 or AV1",
				self.format.codec, self.width, self.height
			));
		}
		Ok(())
	}

	/// The virtual-output properties this stream requires from the compositor.
	pub(crate) fn output_mode(
		&self,
		capture_pacing: crate::session::capture::CapturePacing,
	) -> crate::session::capture::OutputMode {
		let (width, height) = self.limits.screen(self.width, self.height);
		crate::session::capture::OutputMode {
			width,
			height,
			picture: (self.width, self.height),
			refresh_rate: self.fps,
			// PyroWave has no 10-bit SDR format, so its stream may be HDR10 all the same.
			hdr: self.format.hdr && self.limits.allows_hdr(),
			capture_pacing,
		}
	}

	/// Names of negotiated properties whose change requires a new stream epoch.
	///
	/// Keep this list next to the context definition so newly-added negotiated
	/// fields cannot silently fall through the reconnect fast path.
	pub(crate) fn changed_fields(&self, requested: &Self) -> Vec<&'static str> {
		// Every field, so that a new one does not compile until it is compared.
		let Self {
			pyrowave_dialect,
			pyrowave_sdr_as_sdr,
			width,
			height,
			fps,
			packet_size,
			bitrate,
			minimum_fec_packets,
			fec_choice,
			qos,
			format,
			max_reference_frames,
			acknowledged_references,
			adaptive_bitrate,
			encrypt_video,
			capture_timing,
			link_mbps,
			client_link_mbps,
			pacing_link_mbps,
			measured_pace_mbps,
			limits,
		} = requested;
		let mut changed = Vec::new();
		macro_rules! changed {
			($field:ident, $name:literal) => {
				if self.$field != *$field {
					changed.push($name);
				}
			};
		}
		changed!(pyrowave_dialect, "PyroWave dialect");
		changed!(pyrowave_sdr_as_sdr, "PyroWave SDR presentation");
		changed!(width, "width");
		changed!(height, "height");
		changed!(fps, "fps");
		changed!(packet_size, "packet size");
		changed!(bitrate, "bitrate");
		changed!(minimum_fec_packets, "minimum FEC packets");
		changed!(fec_choice, "error correction");
		changed!(qos, "QoS");
		changed!(max_reference_frames, "max reference frames");
		changed!(acknowledged_references, "acknowledged references");
		changed!(adaptive_bitrate, "adaptive bitrate");
		changed!(encrypt_video, "video encryption");
		changed!(capture_timing, "capture timing");
		changed!(link_mbps, "host link speed");
		changed!(client_link_mbps, "client link speed");
		changed!(pacing_link_mbps, "PyroWave pacing");
		changed!(measured_pace_mbps, "measured PyroWave pace");
		changed!(limits, "stream limits");
		if self.format.codec != format.codec {
			changed.push("codec");
		}
		if self.format.chroma != format.chroma {
			changed.push("chroma sampling");
		}
		if self.format.bit_depth != format.bit_depth {
			changed.push("bit depth");
		}
		if self.format.hdr != format.hdr {
			changed.push("dynamic range");
		}
		if self.format.primaries != format.primaries {
			changed.push("color primaries");
		}
		if self.format.transfer != format.transfer {
			changed.push("transfer function");
		}
		if self.format.matrix != format.matrix {
			changed.push("matrix coefficients");
		}
		if self.format.range != format.range {
			changed.push("color range");
		}
		if self.format.packed_444 != format.packed_444 {
			changed.push("packed 4:4:4");
		}
		if self.format.dynamic_hdr != format.dynamic_hdr {
			changed.push("dynamic HDR metadata");
		}
		let known_format_change = self.format.codec != format.codec
			|| self.format.chroma != format.chroma
			|| self.format.bit_depth != format.bit_depth
			|| self.format.hdr != format.hdr
			|| self.format.primaries != format.primaries
			|| self.format.transfer != format.transfer
			|| self.format.matrix != format.matrix
			|| self.format.range != format.range
			|| self.format.packed_444 != format.packed_444
			|| self.format.dynamic_hdr != format.dynamic_hdr;
		if self.format != requested.format && !known_format_change {
			changed.push("other video format property");
		}
		changed
	}
}
