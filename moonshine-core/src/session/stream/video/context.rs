//! The negotiated properties of one video epoch.

// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::format::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat, TransferFunction, VideoCodec};
use super::pyrowave_protocol;
use super::transport::fec::FecChoice;
use super::transport::gso_socket::FramePacing;

use super::transport::link_budget::PyroWavePacing;
use super::transport::{gso_socket, link_budget, packetizer};

/// Dolby Vision profile and its base-layer compatibility identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DolbyVisionProfile {
	/// Profile 8.1 carries a PQ base layer.
	Pq,
	/// Profile 8.4 carries an HLG base layer.
	Hlg,
}

impl DolbyVisionProfile {
	pub(crate) fn for_base(format: NegotiatedVideoFormat) -> Option<Self> {
		if format.codec != VideoCodec::Hevc
			|| !format.hdr
			|| format.bit_depth != BitDepth::Ten
			|| format.chroma != ChromaFormat::Yuv420
			|| format.range != ColorRange::Limited
		{
			return None;
		}
		match format.transfer {
			TransferFunction::Pq => Some(Self::Pq),
			TransferFunction::Hlg => Some(Self::Hlg),
			_ => None,
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoStreamContext {
	/// Nightjar packs full chroma into an ordinary 4:2:0 coded picture.
	pub packed_chroma: bool,
	/// Selected frame envelope for PyroWave.
	pub pyrowave_dialect: Option<pyrowave_protocol::PyroWaveDialect>,
	/// A record-framed client that presents by the control stream's HDR mode
	/// (see [`super::pyrowave_protocol::record_client_follows_hdr_mode`]): SDR frames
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
	/// Carry per-frame ST 2094-40 in this HEVC epoch.
	pub hdr10_plus: bool,
	/// Carry frame-local Dolby Vision metadata for this HEVC epoch.
	pub dolby_vision: Option<DolbyVisionProfile>,
	/// Display limits for the isolated output, independent of frame metadata.
	pub output_luminance: Option<moonshine_management::dto::ResolvedLuminance>,
	/// Certificate policy captured by the active authorization.
	pub auto_hdr_permission: crate::session::auto_hdr::ClientPermission,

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

	/// Wired Ethernet speed in Mb/s the client reported for its end
	/// (`x-ss-video[0].pyrowaveLinkMbps`), 0 when it reported none.
	pub client_link_mbps: u64,

	/// Link whose burst share frames are sent at, 0 to pace them by the bitrate;
	/// see [`Self::pace_by_link`].
	pub pacing_link_mbps: u64,

	/// Pace in Mb/s at which a PyroWave client measured that frames reach it
	/// whole (`path_test`). It replaces the pace from the links; 0 when there is
	/// none, or `pyrowave_pacing` wants the bitrate's.
	pub measured_pace_mbps: u64,
}

impl VideoStreamContext {
	pub(super) fn encoder_extent(&self) -> Option<(u32, u32)> {
		if self.packed_chroma {
			super::packed_chroma::coded_extent(self.width, self.height)
		} else {
			Some((self.width, self.height))
		}
	}

	pub(crate) fn hdr10_plus_base(format: NegotiatedVideoFormat) -> bool {
		(format.codec == VideoCodec::Hevc || (format.codec == VideoCodec::Av1 && format.chroma == ChromaFormat::Yuv420))
			&& format.bit_depth == BitDepth::Ten
			&& format.hdr
			&& format.transfer == TransferFunction::Pq
	}

	/// Transmit pacing for video frames.
	///
	/// PyroWave paces against capture timestamps across its bitrate window or
	/// negotiated wired link burst share. Conventional inter-frame codecs
	/// (H.264, HEVC, AV1) use bounded burst pacing starting at send time so
	/// single-chunk frames go out immediately, normal P-frames finish in a few
	/// milliseconds, and large P-frames / unprotected IDR frames do not
	/// overflow the OS default `SO_SNDBUF` (~208 KiB) or burst at host NIC
	/// line rate into slower downstream hops. Between two wired ends whose speeds
	/// are known they go at the burst share of the slower one instead.
	pub(super) fn frame_pacing(&self) -> Option<FramePacing> {
		let bitrate_bps = u64::try_from(self.bitrate).unwrap_or(u64::MAX);
		if bitrate_bps == 0 {
			return None;
		}
		if self.format.codec == VideoCodec::PyroWave {
			Some(FramePacing {
				bitrate_bps,
				frame_interval: std::time::Duration::from_secs(1) / self.fps.max(1),
				receive_window: (self.pyrowave_dialect == Some(pyrowave_protocol::PyroWaveDialect::Foundation))
					.then_some(pyrowave_protocol::foundation::WINDOW),
				link_bps: link_budget::usable_link_bps(self.path_link_mbps()),
				burst_bps: self.pyrowave_burst_bps(),
			})
		} else {
			Some(FramePacing {
				bitrate_bps,
				// Conventional VBR frames vary from 1-chunk P-frames to
				// multi-megabyte IDRs and start pacing at send time; leaving
				// `frame_interval` zero keeps `pacing_schedule` from compressing
				// a large unprotected IDR back into a line-rate burst.
				frame_interval: std::time::Duration::ZERO,
				receive_window: None,
				link_bps: link_budget::usable_link_bps(match self.pacing_link_mbps {
					0 => self.link_mbps,
					link => link,
				}),
				burst_bps: self.conventional_burst_bps(bitrate_bps),
			})
		}
	}

	/// Choose the link whose burst share frames are sent at, from both links and `mode`
	/// (`pyrowave_pacing`).
	///
	/// The other codecs are sent at a known link only when both ends are: a frame spread over a
	/// few times its bitrate is little later, so an unknown hop is not worth a lost frame, also
	/// where `link` accepts that for PyroWave.
	pub fn pace_by_link(&mut self, mode: PyroWavePacing) {
		let mode = match mode {
			PyroWavePacing::Link if self.format.codec != VideoCodec::PyroWave => PyroWavePacing::Auto,
			mode => mode,
		};
		self.pacing_link_mbps = link_budget::pacing_link_mbps(mode, self.link_mbps, self.client_link_mbps);
	}

	/// Bits per second an H.264, HEVC or AV1 frame encoded at `bitrate_bps` is sent at.
	pub(super) fn conventional_burst_bps(&self, bitrate_bps: u64) -> u64 {
		match self.pacing_link_mbps {
			0 => link_budget::conventional_burst_bps(bitrate_bps, self.link_mbps),
			link => link_budget::burst_bps(link),
		}
	}

	/// Bits per second a PyroWave frame is sent at; 0 spreads it across its bitrate window.
	pub(crate) fn pyrowave_burst_bps(&self) -> u64 {
		match self.measured_pace_mbps {
			0 => link_budget::burst_bps(self.pacing_link_mbps),
			measured => measured.saturating_mul(1_000_000),
		}
	}

	/// [`Self::measured_pace_mbps`] in bits per second, for a PyroWave stream.
	pub(super) fn measured_pace_bps(&self) -> u64 {
		if self.format.codec == VideoCodec::PyroWave {
			self.measured_pace_mbps.saturating_mul(1_000_000)
		} else {
			0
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
		if self.packed_chroma
			&& (super::packed_chroma::mode_index(self.format.codec, self.format.bit_depth).is_none()
				|| self.format.chroma != ChromaFormat::Yuv420
				|| self.format.transfer == TransferFunction::Hlg
				|| (self.hdr10_plus && !super::packed_chroma::hdr10_plus_base(self.format))
				|| self.dolby_vision.is_some()
				|| self.encoder_extent().is_none())
		{
			return Err("Unsupported packed full-chroma video format or dimensions".into());
		}
		if self.hdr10_plus && !Self::hdr10_plus_base(self.format) {
			return Err("HDR10+ requires 10-bit HEVC PQ or AV1 Main10 PQ".into());
		}
		if let Some(profile) = self.dolby_vision
			&& (self.hdr10_plus || DolbyVisionProfile::for_base(self.format) != Some(profile))
		{
			return Err(
				"Dolby Vision requires limited-range HEVC Main10 4:2:0 with matching PQ or HLG and no HDR10+".into(),
			);
		}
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
		if self.format.codec == VideoCodec::PyroWave {
			use pyrowave_protocol::PyroWaveDialect::{Foundation, RecordFramed};
			match (self.format.transfer, self.pyrowave_dialect) {
				(TransferFunction::Bt709, dialect) if dialect != Some(Foundation) => {
					return Err("PyroWave BT.709 requires the Foundation dialect".into());
				},
				(TransferFunction::Hlg, dialect) if !matches!(dialect, Some(Foundation | RecordFramed)) => {
					return Err("PyroWave HLG requires Foundation or an explicit record HLG offer".into());
				},
				_ => {},
			}
		}
		if self.pyrowave_dialect == Some(pyrowave_protocol::PyroWaveDialect::Foundation) {
			if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
				return Err("Foundation PyroWave requires even 4:2:0 dimensions".into());
			}
			let bytes =
				packetizer::foundation::max_codec_bytes(super::transport::packet_size::fallback_size(self.packet_size));
			let budget = super::pyrowave::frame_budget(self.bitrate, self.fps);
			if !matches!((bytes, budget), (Some(maximum), Some(codec)) if codec + 8 <= maximum) {
				return Err("Foundation PyroWave frame budget does not fit the packet size or encoder".into());
			}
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
		// AV1 signals the exact frame size and 4:4:4 crops per pixel.
		if matches!(self.format.codec, VideoCodec::H264 | VideoCodec::Hevc)
			&& self.format.chroma == ChromaFormat::Yuv420
			&& !self.packed_chroma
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
		crate::session::capture::OutputMode {
			width: self.width,
			height: self.height,
			refresh_rate: self.fps,
			hdr: self.format.hdr,
			output_luminance: self.output_luminance,
			// Preserve the measured base used by Dolby Vision 8.4.
			auto_hdr_output: (self.dolby_vision != Some(DolbyVisionProfile::Hlg))
				.then_some((self.format, self.auto_hdr_permission)),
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
			packed_chroma,
			pyrowave_dialect,
			output_luminance,
			auto_hdr_permission,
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
			hdr10_plus,
			dolby_vision,
			max_reference_frames,
			acknowledged_references,
			adaptive_bitrate,
			encrypt_video,
			capture_timing,
			link_mbps,
			client_link_mbps,
			pacing_link_mbps,
			measured_pace_mbps,
		} = requested;
		let mut changed = Vec::new();
		macro_rules! changed {
			($field:ident, $name:literal) => {
				if self.$field != *$field {
					changed.push($name);
				}
			};
		}
		changed!(pyrowave_sdr_as_sdr, "PyroWave SDR presentation");
		changed!(pyrowave_dialect, "PyroWave dialect");
		changed!(packed_chroma, "packed full chroma");
		changed!(width, "width");
		changed!(hdr10_plus, "HDR10+");
		changed!(dolby_vision, "Dolby Vision profile");
		changed!(output_luminance, "output luminance");
		changed!(auto_hdr_permission, "Auto HDR permission");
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
		changed!(pacing_link_mbps, "link pacing");
		changed!(measured_pace_mbps, "measured PyroWave pace");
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
		if self.format.sdr_matrix != format.sdr_matrix && self.format.matrix == format.matrix {
			changed.push("SDR matrix coefficients");
		}
		if self.format.range != format.range {
			changed.push("color range");
		}
		let known_format_change = self.format.codec != format.codec
			|| self.format.chroma != format.chroma
			|| self.format.bit_depth != format.bit_depth
			|| self.format.hdr != format.hdr
			|| self.format.primaries != format.primaries
			|| self.format.transfer != format.transfer
			|| self.format.matrix != format.matrix
			|| self.format.sdr_matrix != format.sdr_matrix
			|| self.format.range != format.range;
		if self.format != requested.format && !known_format_change {
			changed.push("other video format property");
		}
		changed
	}
}
