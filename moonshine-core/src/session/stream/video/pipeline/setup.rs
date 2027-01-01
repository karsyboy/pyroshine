//! Selects and creates an epoch's conventional encoder and color converter.

use super::backend::ConventionalEncoder;
use super::backend::EncoderBackend;
use super::convert::{ColorSpace, ConvertFormat, InputConverter};
use crate::session::capture::frame::FrameColorSpace;
use crate::session::stream::video::convert::ConverterConfig;
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, VideoCodec};
use pixelforge::{Codec, ColorDescription, EncodeConfig, Encoder, EncoderTuningMode, Source, StreamColor};

use super::color::{chroma_siting_for, color_description_for, frame_color};
use super::error::EncoderError;
use super::{VideoPipelineInner, backend, convert, encode_caps, nvenc, vaapi};

/// Pixelforge's codec for a conventional stream codec.
fn pixelforge_codec(codec: VideoCodec) -> Result<Codec, String> {
	match codec {
		VideoCodec::H264 => Ok(Codec::H264),
		VideoCodec::Hevc => Ok(Codec::H265),
		VideoCodec::Av1 => Ok(Codec::AV1),
		VideoCodec::PyroWave => Err("PyroWave must use the PyroWave encoder backend".to_string()),
	}
}

/// An epoch's conventional encoder and what its converter must produce.
pub(super) struct EncoderSetup {
	pub(super) encoder: ConventionalEncoder,
	pub(super) backend: EncoderBackend,
	convert: ConvertFormat,
	/// Extent the converter writes: the frame padded to the encoder's alignment.
	extent: (u32, u32),
	/// Row pitch alignment of a buffer target in bytes.
	row_alignment: u32,
}

impl VideoPipelineInner {
	/// Create the RGB-to-YCbCr converter for this epoch's encoder.
	///
	/// The only RGB-to-YCbCr path of the conventional codecs: preferably on the
	/// dedicated compute family, compositing late layers (cursor and
	/// notification), padding to the encoder's alignment and writing the
	/// layout its backend reads. A converter this GPU cannot run correctly
	/// fails the stream setup ([`EncoderError::ColorConversion`]).
	pub(super) fn create_converter(&self, setup: &EncoderSetup) -> Result<InputConverter, EncoderError> {
		let ctx = &self.context;
		let (extent_width, extent_height) = setup.extent;
		let mut converter = InputConverter::new_with_packing(
			self.capture_context.clone(),
			ConverterConfig {
				queue: self.config.conversion_queue,
				frame: (ctx.width, ctx.height),
				extent: setup.extent,
				format: setup.convert,
				row_alignment: setup.row_alignment,
				color_space: if ctx.format.transfer == crate::session::stream::video::TransferFunction::Hlg {
					ColorSpace::Hlg(FrameColorSpace::Srgb)
				} else {
					// Until the first frame says what it holds.
					frame_color(
						ctx.format,
						if ctx.format.hdr {
							FrameColorSpace::Bt2020Pq
						} else {
							FrameColorSpace::Srgb
						},
					)
					.0
				},
				full_range: ctx.format.range == ColorRange::Full,
			},
			ctx.packed_chroma,
		)
		.map(|mut converter| {
			converter.set_chroma_siting(chroma_siting_for(ctx.format));
			setup
				.encoder
				.prepare_converter(&mut converter, self.config.conversion_queue);
			converter
		})
		.map_err(|error| match error {
			convert::ConverterError::Create(error) => {
				EncoderError::Setup(format!("Failed to create the YCbCr converter: {error}"))
			},
			convert::ConverterError::SelfCheck(failure) => EncoderError::ColorConversion(failure),
		})?;
		if ctx.hdr10_plus || ctx.dolby_vision.is_some() {
			if self.capture_sdr_only {
				return Err(EncoderError::Setup("Dynamic HDR requires Game Mode".into()));
			}
			if ctx.format.codec == VideoCodec::Hevc && setup.backend != EncoderBackend::Nvenc {
				return Err(EncoderError::Setup("Dynamic HDR on HEVC requires NVENC".into()));
			}
			converter.enable_luminance().map_err(EncoderError::Setup)?;
		}
		tracing::info!(
			async_compute = converter.async_compute,
			conversion_width = extent_width,
			conversion_height = extent_height,
			format = ?setup.convert,
			"Using RGB to YCbCr converter with late cursor composition"
		);
		Ok(converter)
	}

	/// The backend for this epoch's profile: the startup probe's choice, or,
	/// without one (benchmarks, tests), the preference's first backend that
	/// can encode it on the capture GPU.
	fn select_backend(&self) -> Result<EncoderBackend, String> {
		let format = self.context.format;
		let bit = crate::healthcheck::profile_bit(format)
			.ok_or_else(|| format!("{format:?} is not a conventional profile"))?;
		let verified =
			self.encoder_table
				.resolve(crate::gpu::device_uuid(&self.capture_context), self.config.encoder, bit)?;
		if self.context.packed_chroma {
			if verified.is_some()
				&& (!self.context.hdr10_plus || self.encoder_table.packed_hdr10_plus)
				&& !self.capture_sdr_only
				&& self.config.encoder.candidates().contains(&EncoderBackend::Nvenc)
				&& self.encoder_table.packed_chroma().permits(
					format.codec,
					format.bit_depth,
					self.context.width,
					self.context.height,
				) {
				return Ok(EncoderBackend::Nvenc);
			}
			return Err("Packed full chroma requires a verified Game Mode NVENC mode at this size".into());
		}
		if let Some(backend) = verified {
			return Ok(backend);
		}
		let codec = pixelforge_codec(format.codec)?;
		let mut reasons = Vec::new();
		for &backend in self.config.encoder.candidates() {
			let available = match backend {
				EncoderBackend::Vulkan if format.transfer == crate::session::stream::video::TransferFunction::Hlg => {
					crate::healthcheck::probe_vulkan(&self.capture_context, format)
				},
				EncoderBackend::Vulkan => crate::healthcheck::probe_vulkan_capabilities(
					&self.capture_context,
					codec,
					format.chroma,
					format.bit_depth,
				),
				EncoderBackend::Vaapi => vaapi::probe(&self.capture_context, format),
				EncoderBackend::Nvenc => nvenc::probe(&self.capture_context, format),
			};
			match available {
				Ok(()) => return Ok(backend),
				Err(reason) => reasons.push(format!("{}: {reason}", backend.label())),
			}
		}
		Err(format!(
			"no encoder backend encodes this profile ({})",
			reasons.join("; ")
		))
	}

	/// Create the encoder for this epoch and describe the input it reads.
	pub(super) fn create_encoder(&self) -> Result<EncoderSetup, String> {
		let ctx = &self.context;
		ctx.format.validate().map_err(str::to_string)?;
		let codec = pixelforge_codec(ctx.format.codec)?;
		let backend = self.select_backend()?;
		let (width, height) = ctx
			.encoder_extent()
			.ok_or("Unsupported packed full-chroma dimensions")?;
		let color_description = color_description_for(ctx.format)?;
		let convert = backend
			.convert_format(ctx.format.chroma, ctx.format.bit_depth)
			.map_err(str::to_string)?;
		let native = backend::NativeFormat {
			codec: ctx.format.codec,
			chroma: ctx.format.chroma,
			bit_depth: ctx.format.bit_depth,
			width,
			height,
			fps: ctx.fps,
			bitrate: u32::try_from(ctx.bitrate).unwrap_or(u32::MAX),
			color: color_description,
		};
		let setup = match backend {
			EncoderBackend::Vulkan => self.create_vulkan_encoder(codec, convert, color_description)?,
			EncoderBackend::Vaapi => {
				let encoder = vaapi::VaapiEncoder::new(&self.capture_context, native)?;
				let (convert, extent) = encoder.conversion();
				EncoderSetup {
					backend,
					encoder: ConventionalEncoder::Vaapi(encoder),
					convert,
					extent,
					row_alignment: 4,
				}
			},
			EncoderBackend::Nvenc => {
				let encoder = nvenc::NvencEncoder::new(&self.capture_context, native)?;
				let (convert, extent, row_alignment) = encoder.conversion();
				EncoderSetup {
					backend,
					encoder: ConventionalEncoder::Nvenc(encoder),
					convert,
					extent,
					row_alignment,
				}
			},
		};
		#[cfg(test)]
		super::replacement_tests::encoder_created();
		tracing::info!(
			backend = backend.label(),
			codec = %ctx.format.codec,
			chroma = %ctx.format.chroma,
			packed_chroma = ctx.packed_chroma,
			coded_width = width,
			coded_height = height,
			bit_depth = ctx.format.bit_depth.bits(),
			"Encoding with {}",
			backend.label()
		);
		Ok(setup)
	}

	/// The Vulkan Video (Pixelforge) encoder for this epoch.
	fn create_vulkan_encoder(
		&self,
		codec: Codec,
		convert: ConvertFormat,
		color_description: ColorDescription,
	) -> Result<EncoderSetup, String> {
		let ctx = &self.context;
		// Reuse the compositor-verified device through every stream epoch.
		let context = self.capture_context.clone();
		// A compute-only capture context (no Vulkan Video encode) never
		// advertises Vulkan Video profiles; refuse before any video call.
		if let Some(reason) = context.encode_unsupported_reason(codec) {
			return Err(format!("{codec:?} cannot be encoded on this GPU: {reason}"));
		}

		let chroma_format = match ctx.format.chroma {
			ChromaFormat::Yuv420 => pixelforge::ChromaFormat::Yuv420,
			ChromaFormat::Yuv444 => pixelforge::ChromaFormat::Yuv444,
		};
		let bit_depth = match ctx.format.bit_depth {
			BitDepth::Eight => pixelforge::BitDepth::Eight,
			BitDepth::Ten => pixelforge::BitDepth::Ten,
		};

		// Create encode configuration. The bitrate is set once the profile's
		// limits are known.
		let config = match codec {
			Codec::H264 => EncodeConfig::h264(ctx.width, ctx.height),
			Codec::H265 => EncodeConfig::h265(ctx.width, ctx.height),
			Codec::AV1 => EncodeConfig::av1(ctx.width, ctx.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(chroma_format)
		.with_bit_depth(bit_depth)
		// The converter writes YUV in the stream's colour, so the encoder
		// converts nothing and signals the description as it is.
		.with_source(Source::Yuv)
		.with_color(StreamColor::Other(color_description))
		.with_frame_rate(ctx.fps, 1)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		// Each reference predicted from costs encode time (RADV H.264 takes
		// ~75% longer with two than with one); invalidation recovers from the
		// whole window either way.
		.with_active_reference_frames(1)
		// One frame of VBV, but never 0 ms for refresh rates above 1 kHz.
		.with_virtual_buffer_size_ms((1000 / ctx.fps).max(1))
		.with_initial_virtual_buffer_size_ms(0)
		.with_readback_thread_start(crate::session::scheduling::wake_early);

		// Pixelforge pads the coded extent up to the device minimum but keeps
		// the frame size, which drivers do not support below that minimum.
		let caps = pixelforge::EncoderCapabilities::query(&context, &config)
			.map_err(|e| format!("Failed to query encoder capabilities: {e}"))?;
		encode_caps::check_frame(&caps, codec, ctx.width, ctx.height)?;
		let requested_bitrate = ctx.bitrate as u64;
		let rate_mode = encode_caps::RateMode::select(codec == Codec::AV1, encode_caps::Av1Fault::of(&context));
		let target_bitrate = encode_caps::target_bitrate(&caps, codec, rate_mode, requested_bitrate)?;
		if rate_mode == encode_caps::RateMode::Variable {
			tracing::info!("Encoding {codec:?} at a variable bitrate: a constant one can hang this GPU's video engine");
		}
		if u64::from(target_bitrate) < requested_bitrate {
			tracing::info!(
				requested_bps = ctx.bitrate,
				encoder_bps = target_bitrate,
				"Encoding at this GPU's maximum {codec:?} bitrate, below the requested bitrate"
			);
		}
		let config = config.with_rate_control(rate_mode.at(target_bitrate));
		if let Some(alignment) = caps.av1_coded_picture_alignment
			&& (!ctx.width.is_multiple_of(alignment.width.max(1))
				|| !ctx.height.is_multiple_of(alignment.height.max(1)))
		{
			tracing::info!(
				width = ctx.width,
				height = ctx.height,
				alignment_width = alignment.width,
				alignment_height = alignment.height,
				"AV1 frames are coded on this GPU's picture grid; the stream signals the requested size as the render size"
			);
		}

		// The confirmed frame and the one waiting for it take two more places in
		// the picture buffer, which a large frame may not leave.
		let config = config.with_acknowledged_references(ctx.acknowledged_references);
		let encoder = match Encoder::new(context.clone(), config.clone()) {
			Err(error) if ctx.acknowledged_references => {
				tracing::warn!(%error, "Cannot keep confirmed frames; a long loss needs a key frame");
				Encoder::new(context, config.with_acknowledged_references(false))
			},
			result => result,
		}
		.map_err(|e| format!("Failed to create encoder: {e}"))?;
		let input = encoder.input_image_extent();
		let extent = convert::conversion_extent(codec, ctx.width, ctx.height)?;
		if extent.0 > input.width || extent.1 > input.height {
			return Err(format!(
				"conversion extent {}x{} exceeds the encoder input {}x{}",
				extent.0, extent.1, input.width, input.height
			));
		}
		Ok(EncoderSetup {
			backend: EncoderBackend::Vulkan,
			encoder: ConventionalEncoder::Vulkan(backend::VulkanEncoder::new(encoder)),
			convert,
			extent,
			row_alignment: 4,
		})
	}
}
