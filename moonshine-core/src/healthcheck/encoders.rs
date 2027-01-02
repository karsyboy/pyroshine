//! Which video profiles this GPU really encodes, and with the right colors.

use crate::session::stream::video::encode_caps::{self, Av1Fault, RateMode};
use crate::session::stream::video::pyrowave::{PyroWaveEncoder, SOURCE_PATCHES, SOURCE_REVISION, SOURCE_URL};
use crate::session::stream::video::{
	BitDepth, ChromaFormat, ColorRange, ConversionQueueMode, EncoderBackend, EncoderPreference, NegotiatedVideoFormat,
	VideoCodec, color_description_for, convert,
};
use crate::true_hdr_runtime;
use pixelforge::{Codec, EncodeConfig, Encoder, EncoderCapabilities, Source, StreamColor, VideoContext};
use std::time::Instant;

use super::codecs::{
	CODEC_AV1_HIGH_8444, CODEC_AV1_HIGH_10444, CODEC_AV1_HIGH_10444_HLG, CODEC_AV1_MAIN8, CODEC_AV1_MAIN10,
	CODEC_AV1_MAIN10_HLG, CODEC_H264, CODEC_H264_HIGH_8444, CODEC_HEVC, CODEC_HEVC_MAIN10, CODEC_HEVC_MAIN10_HLG,
	CODEC_HEVC_REXT_8444, CODEC_HEVC_REXT_10444, CODEC_HEVC_REXT_10444_HLG, CODEC_PROFILES, CODEC_PYROWAVE,
	CODEC_PYROWAVE_444, CODEC_PYROWAVE_EXTENDED_COLOR, CODEC_PYROWAVE_HDR, HLG_PROFILES, codec_profile_labels,
	hlg_base_bit,
};
use super::report::{HealthReport, ProfileProbe};

/// `hdr_queue` is the conversion queue that also checks the HLG conversion, or
/// `None` for Desktop Mode, whose capture is SDR: no PQ or HLG variant is then
/// probed.
pub(super) fn check_codecs(
	report: &mut HealthReport,
	context: Option<&VideoContext>,
	preference: EncoderPreference,
	hdr_queue: Option<ConversionQueueMode>,
) {
	let start = Instant::now();
	let Some(context) = context else {
		report.add_failed(
			"Codecs",
			"  Skipped (Vulkan check failed).".into(),
			start.elapsed().as_millis() as u64,
		);
		return;
	};
	report.gpu.probe_identity = Some((crate::gpu::device_uuid(context), preference));
	let mut offer = Offer::default();
	probe_conventional(report, &mut offer, context, preference, hdr_queue);
	probe_pyrowave(report, &mut offer, context, start);
	report.supported_codecs = offer.profiles;
	summarize(report, &offer, start);
}

pub(super) fn check_true_hdr_environment(report: &mut HealthReport, context: Option<&VideoContext>) {
	let Some(runtime) = true_hdr_runtime::find() else {
		return;
	};
	let result = runtime.and_then(|runtime| {
		let Some(context) = context else {
			return Err("The Vulkan capture GPU is unavailable".into());
		};
		if context.device_properties().vendor_id != crate::gpu::NVIDIA {
			return Err("The capture GPU is not NVIDIA".into());
		}
		Ok(match runtime {
			true_hdr_runtime::Library::Administrator(_) => "The configured library is readable".to_string(),
			true_hdr_runtime::Library::Downloaded(runtime) => {
				format!("The downloaded runtime {} is complete", runtime.pin.version)
			},
		})
	});
	match result {
		Ok(found) => report.add_passed(
			"TrueHDR environment",
			format!("{found}, on an NVIDIA host. It loads on eligible SDR capture."),
			0,
		),
		Err(error) => report.add_warn("TrueHDR environment", error, 0),
	}
}

/// What the host can offer to clients.
#[derive(Default)]
struct Offer {
	/// `CODEC_*` bits.
	profiles: u32,
	names: Vec<String>,
}

/// Find the first backend that encodes each H.264, HEVC and AV1 profile.
fn probe_conventional(
	report: &mut HealthReport,
	offer: &mut Offer,
	context: &VideoContext,
	preference: EncoderPreference,
	hdr_queue: Option<ConversionQueueMode>,
) {
	let several = preference.candidates().len() > 1;
	let mut hlg = HlgConversion::default();
	for &(codec, chroma, depth, bit, label) in CONVENTIONAL_PROFILES {
		let hlg_base = hlg_base_bit(bit);
		if hlg_base.is_some_and(|base| hdr_queue.is_none() || offer.profiles & base == 0) {
			continue;
		}
		let mut reasons = Vec::new();
		let backend = preference.candidates().iter().copied().find(|&backend| {
			let probe = match hdr_queue {
				Some(queue) if hlg_base.is_some() => probe_backend(context, backend, &hlg_variants(codec, chroma))
					.and_then(|()| hlg.check(context, queue, backend.convert_format(chroma, depth)?)),
				_ => probe_backend(
					context,
					backend,
					&profile_variants(codec, chroma, depth, hdr_queue.is_some()),
				),
			};
			if let Err(error) = &probe {
				tracing::debug!(label, backend = backend.label(), %error, "Video profile is not supported");
				reasons.push(if several {
					format!("{}: {error}", backend.label())
				} else {
					error.clone()
				});
			}
			probe.is_ok()
		});
		match backend {
			Some(backend) => {
				offer.profiles |= bit;
				offer.names.push(if backend == EncoderBackend::Vulkan {
					label.to_string()
				} else {
					format!("{label} ({})", backend.label())
				});
				report.record_profile_backend(bit, backend);
			},
			None => report.record_profile(bit, Some(reasons.join("; "))),
		}
	}
}

/// PyroWave is compute-based, not a Vulkan Video profile. Probe its exact
/// library ABI, same-adapter creation, external-memory interop, and both
/// chroma encoder configurations independently.
fn probe_pyrowave(report: &mut HealthReport, offer: &mut Offer, context: &VideoContext, start: Instant) {
	let mut probe = |chroma: ChromaFormat, depth: BitDepth| -> Result<(), String> {
		PyroWaveEncoder::is_available(context, chroma, depth)
			.inspect(|()| offer.names.push(format!("PyroWave {chroma} {}-bit", depth.bits())))
			.map_err(|error| {
				tracing::debug!(%error, %chroma, bit_depth = depth.bits(), "PyroWave profile is unavailable");
				format!("{chroma} {}-bit: {error}", depth.bits())
			})
	};
	let sdr_420 = probe(ChromaFormat::Yuv420, BitDepth::Eight);
	let hdr_420 = probe(ChromaFormat::Yuv420, BitDepth::Ten);
	let sdr_444 = probe(ChromaFormat::Yuv444, BitDepth::Eight);
	let hdr_444 = probe(ChromaFormat::Yuv444, BitDepth::Ten);
	let errors: Vec<String> = [&sdr_420, &hdr_420, &sdr_444, &hdr_444]
		.into_iter()
		.filter_map(|result| result.clone().err())
		.collect();
	// The HDR flag is shared by every advertised chroma mode. Only advertise
	// it when each SDR-capable mode also passed its 10-bit probe.
	let hdr = match (&sdr_420, &sdr_444) {
		(Err(_), Err(_)) => Err("no SDR PyroWave profile is available".into()),
		(Ok(()), Err(_)) => hdr_420,
		(Err(_), Ok(())) => hdr_444,
		(Ok(()), Ok(())) => hdr_420.and(hdr_444),
	};
	for (bit, result) in [
		(CODEC_PYROWAVE, sdr_420),
		(CODEC_PYROWAVE_444, sdr_444),
		(CODEC_PYROWAVE_HDR, hdr),
	] {
		if result.is_ok() {
			offer.profiles |= bit;
		}
		report.record_profile(bit, result.err());
	}
	if offer.profiles & CODEC_PYROWAVE != 0 && PyroWaveEncoder::extended_color_available() {
		offer.profiles |= CODEC_PYROWAVE_EXTENDED_COLOR;
	}
	let source = format!("{SOURCE_URL} @ {SOURCE_REVISION} + {SOURCE_PATCHES}");
	let elapsed = start.elapsed().as_millis() as u64;
	if errors.is_empty() {
		report.add_passed("PyroWave", source, elapsed);
	} else {
		report.add_warn(
			"PyroWave",
			format!("  Optional codec unavailable from {source}:\n  {}", errors.join("\n  ")),
			elapsed,
		);
	}
}

fn summarize(report: &mut HealthReport, offer: &Offer, start: Instant) {
	let elapsed = start.elapsed().as_millis() as u64;
	let not_offered = unavailable_summary(&report.gpu.profiles, CODEC_CONVENTIONAL_MASK);
	let names = offer.names.join(", ");
	if offer.names.is_empty() {
		report.add_failed(
			"Codecs",
			format!(
				"  No usable video encode profile: no H.264/HEVC/AV1 encoder and no PyroWave.\n  Vulkan Video encode: {}\n  Not offered:\n{not_offered}",
				report.gpu.vulkan_video_encode
			),
			elapsed,
		);
	} else if offer.profiles & CODEC_CONVENTIONAL_MASK == 0 {
		// Startup proceeds: PyroWave clients can stream. Moonlight clients
		// without PyroWave are told which profiles exist when they connect.
		report.add_warn(
			"Codecs",
			format!(
				"  Only PyroWave can stream from this GPU: {names}\n  No H.264, HEVC or AV1 for Moonlight clients without PyroWave.\n  Vulkan Video encode: {}\n  Not offered:\n{not_offered}",
				report.gpu.vulkan_video_encode
			),
			elapsed,
		);
	} else if not_offered.is_empty() {
		report.add_passed("Codecs", names, elapsed);
	} else {
		report.add_passed("Codecs", format!("{names}\n  Not offered:\n{not_offered}"), elapsed);
	}
}

/// Every conventional profile bit (H.264/HEVC/AV1 on any encoder).
pub(super) const CODEC_CONVENTIONAL_MASK: u32 = CODEC_H264
	| CODEC_HEVC_MAIN10_HLG
	| CODEC_H264_HIGH_8444
	| CODEC_HEVC
	| CODEC_HEVC_MAIN10
	| CODEC_HEVC_REXT_8444
	| CODEC_HEVC_REXT_10444
	| CODEC_HEVC_REXT_10444_HLG
	| CODEC_AV1_MAIN8
	| CODEC_AV1_MAIN10
	| CODEC_AV1_HIGH_8444
	| CODEC_AV1_HIGH_10444
	| CODEC_AV1_MAIN10_HLG
	| CODEC_AV1_HIGH_10444_HLG;

/// Conventional profiles in probe order: codec, chroma, bit depth, capability
/// bit, label.
pub(super) const CONVENTIONAL_PROFILES: &[(VideoCodec, ChromaFormat, BitDepth, u32, &str)] = &[
	(
		VideoCodec::H264,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		CODEC_H264,
		"H.264 4:2:0 8-bit",
	),
	(
		VideoCodec::H264,
		ChromaFormat::Yuv444,
		BitDepth::Eight,
		CODEC_H264_HIGH_8444,
		"H.264 4:4:4 8-bit",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		CODEC_HEVC,
		"HEVC 4:2:0 8-bit",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv420,
		BitDepth::Ten,
		CODEC_HEVC_MAIN10,
		"HEVC 4:2:0 10-bit",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv420,
		BitDepth::Ten,
		CODEC_HEVC_MAIN10_HLG,
		"HEVC Main10 HLG",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv444,
		BitDepth::Eight,
		CODEC_HEVC_REXT_8444,
		"HEVC 4:4:4 8-bit",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv444,
		BitDepth::Ten,
		CODEC_HEVC_REXT_10444,
		"HEVC 4:4:4 10-bit",
	),
	(
		VideoCodec::Hevc,
		ChromaFormat::Yuv444,
		BitDepth::Ten,
		CODEC_HEVC_REXT_10444_HLG,
		"HEVC 4:4:4 10-bit HLG",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		CODEC_AV1_MAIN8,
		"AV1 4:2:0 8-bit",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv420,
		BitDepth::Ten,
		CODEC_AV1_MAIN10,
		"AV1 4:2:0 10-bit",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv420,
		BitDepth::Ten,
		CODEC_AV1_MAIN10_HLG,
		"AV1 Main10 HLG",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv444,
		BitDepth::Eight,
		CODEC_AV1_HIGH_8444,
		"AV1 4:4:4 8-bit",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv444,
		BitDepth::Ten,
		CODEC_AV1_HIGH_10444,
		"AV1 4:4:4 10-bit",
	),
	(
		VideoCodec::Av1,
		ChromaFormat::Yuv444,
		BitDepth::Ten,
		CODEC_AV1_HIGH_10444_HLG,
		"AV1 4:4:4 10-bit HLG",
	),
];

/// A color variant of a profile, and its name in a probe error.
type ColorVariant = (&'static str, NegotiatedVideoFormat);

/// The variants that must all work before a profile is advertised.
///
/// The protocol uses one profile bit for both sample ranges and, at 10 bits,
/// both SDR and PQ. `pq` is off for a capture that only delivers SDR.
pub(super) fn profile_variants(
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
	pq: bool,
) -> Vec<ColorVariant> {
	let sdr = |range| NegotiatedVideoFormat::sdr(codec, chroma, depth, range);
	let hdr10 = |range| NegotiatedVideoFormat::hdr10(codec, chroma, range);
	let mut variants = vec![("", sdr(ColorRange::Limited))];
	if codec == VideoCodec::Hevc {
		variants.push(("full-range SDR", sdr(ColorRange::Full)));
	}
	if pq && depth == BitDepth::Ten && matches!(codec, VideoCodec::Hevc | VideoCodec::Av1) {
		variants.push(("Limited-range PQ", hdr10(ColorRange::Limited)));
		variants.push(("Full-range PQ", hdr10(ColorRange::Full)));
	}
	variants
}

fn hlg_variants(codec: VideoCodec, chroma: ChromaFormat) -> [ColorVariant; 2] {
	let hlg = |range| NegotiatedVideoFormat::hlg(codec, chroma, range);
	[
		("Limited-range HLG", hlg(ColorRange::Limited)),
		("Full-range HLG", hlg(ColorRange::Full)),
	]
}

/// The HLG self-check of each converter output, which HEVC and AV1 share.
#[derive(Default)]
struct HlgConversion(Vec<(convert::ConvertFormat, Result<(), String>)>);

impl HlgConversion {
	fn check(
		&mut self,
		ctx: &VideoContext,
		queue: ConversionQueueMode,
		format: convert::ConvertFormat,
	) -> Result<(), String> {
		use crate::session::capture::frame::FrameColorSpace::Srgb;
		if let Some((_, result)) = self.0.iter().find(|(known, _)| *known == format) {
			return result.clone();
		}
		let hlg = convert::ColorSpace::Hlg(Srgb);
		let result =
			convert::self_check(ctx, queue, format, &[(hlg, false), (hlg, true)]).map_err(|error| error.detail);
		self.0.push((format, result.clone()));
		result
	}
}

/// Probe color variants of one profile on one backend exactly as a stream would
/// use it (an encoder instance with constant-bitrate rate control); returns the
/// first reason it cannot be used.
fn probe_backend(ctx: &VideoContext, backend: EncoderBackend, variants: &[ColorVariant]) -> Result<(), String> {
	use crate::session::stream::video::{nvenc, vaapi};
	let probe = match backend {
		EncoderBackend::Vulkan => return probe_vulkan_variants(ctx, variants),
		EncoderBackend::Vaapi => vaapi::probe,
		EncoderBackend::Nvenc => nvenc::probe,
	};
	variants
		.iter()
		.try_for_each(|&(name, format)| probe(ctx, format).map_err(|error| variant_error(name, error)))
}

fn variant_error(name: &str, error: String) -> String {
	if name.is_empty() {
		error
	} else {
		format!("{name}: {error}")
	}
}

/// Well below every encoder's maximum: probes test support, not limits.
const PROBE_BITRATE: u32 = 10_000_000;

fn vulkan_probe_config(
	ctx: &VideoContext,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<(Codec, RateMode, EncodeConfig), String> {
	let (codec, base) = match codec {
		VideoCodec::H264 => (Codec::H264, EncodeConfig::h264(128, 128)),
		VideoCodec::Hevc => (Codec::H265, EncodeConfig::h265(128, 128)),
		VideoCodec::Av1 => (Codec::AV1, EncodeConfig::av1(128, 128)),
		VideoCodec::PyroWave => return Err("PyroWave is not a Vulkan Video codec".into()),
	};
	let mode = RateMode::select(codec == Codec::AV1, Av1Fault::of(ctx));
	let config = base
		.with_chroma_format(match chroma {
			ChromaFormat::Yuv420 => pixelforge::ChromaFormat::Yuv420,
			ChromaFormat::Yuv444 => pixelforge::ChromaFormat::Yuv444,
		})
		.with_bit_depth(match depth {
			BitDepth::Eight => pixelforge::BitDepth::Eight,
			BitDepth::Ten => pixelforge::BitDepth::Ten,
		})
		.with_rate_control(mode.at(PROBE_BITRATE));
	Ok((codec, mode, config))
}

/// Whether Vulkan Video can encode the profile with a stream's rate
/// control, from capabilities alone (no encoder instance).
pub(crate) fn probe_vulkan_capabilities(
	ctx: &VideoContext,
	codec: Codec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<(), String> {
	if let Some(reason) = ctx.encode_unsupported_reason(codec) {
		return Err(reason.to_string());
	}
	let video_codec = match codec {
		Codec::H264 => VideoCodec::H264,
		Codec::H265 => VideoCodec::Hevc,
		Codec::AV1 => VideoCodec::Av1,
	};
	let (codec, mode, config) = vulkan_probe_config(ctx, video_codec, chroma, depth)?;
	let caps = EncoderCapabilities::query(ctx, &config).map_err(|error| error.to_string())?;
	encode_caps::target_bitrate(&caps, codec, mode, u64::from(PROBE_BITRATE)).map(drop)
}

pub(crate) fn probe_vulkan(ctx: &VideoContext, format: NegotiatedVideoFormat) -> Result<(), String> {
	probe_vulkan_variants(ctx, &[("", format)])
}

/// Probe `variants` of one profile with one encoder. With a YUV source the
/// color is only part of the stream's headers, so an encoder takes another one
/// the way it does in a stream, without a new video session.
fn probe_vulkan_variants(ctx: &VideoContext, variants: &[ColorVariant]) -> Result<(), String> {
	let mut encoder: Option<Encoder> = None;
	for &(name, format) in variants {
		let color = StreamColor::Other(color_description_for(format)?);
		let result = match &mut encoder {
			Some(encoder) => encoder
				.reconfigure(Source::Yuv, color)
				.map_err(|error| error.to_string()),
			None => vulkan_probe_encoder(ctx, format, color).map(|created| encoder = Some(created)),
		};
		result.map_err(|error| variant_error(name, error))?;
	}
	Ok(())
}

fn vulkan_probe_encoder(
	ctx: &VideoContext,
	format: NegotiatedVideoFormat,
	color: StreamColor,
) -> Result<Encoder, String> {
	let (pixelforge_codec, _, config) = vulkan_probe_config(ctx, format.codec, format.chroma, format.bit_depth)?;
	probe_vulkan_capabilities(ctx, pixelforge_codec, format.chroma, format.bit_depth)?;
	Encoder::new(ctx.clone(), config.with_source(Source::Yuv).with_color(color)).map_err(|error| error.to_string())
}

/// Indented lines naming the unavailable profiles within `mask`, one line per
/// distinct reason.
pub(super) fn unavailable_summary(profiles: &[ProfileProbe], mask: u32) -> String {
	let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
	for probe in profiles.iter().filter(|probe| probe.bit & mask != 0) {
		let Some(reason) = probe.unavailable.as_deref() else {
			continue;
		};
		let label = CODEC_PROFILES
			.iter()
			.find(|(bit, _, _)| *bit == probe.bit)
			.map_or("?", |(_, _, label)| *label);
		match groups.iter_mut().find(|(r, _)| *r == reason) {
			Some((_, labels)) => labels.push(label),
			None => groups.push((reason, vec![label])),
		}
	}
	groups
		.iter()
		.map(|(reason, labels)| format!("    {}: {reason}", labels.join(", ")))
		.collect::<Vec<_>>()
		.join("\n")
}

pub(super) const COLOR_CONVERSION: &str = "Color conversion";

/// The converter output format each conventional profile encodes from.
/// The converter output each advertised conventional profile encodes from,
/// which depends on the backend that will encode it, with the profiles that
/// need each format.
fn conversion_formats(report: &HealthReport) -> Vec<(convert::ConvertFormat, u32)> {
	let mut formats: Vec<(convert::ConvertFormat, u32)> = Vec::new();
	for probe in &report.gpu.profiles {
		let Some(backend) = probe.backend else {
			continue;
		};
		if report.supported_codecs & probe.bit == 0 {
			continue;
		}
		let Some(&(_, chroma, depth, _, _)) = CONVENTIONAL_PROFILES.iter().find(|profile| profile.3 == probe.bit)
		else {
			continue;
		};
		let Ok(format) = backend.convert_format(chroma, depth) else {
			continue;
		};
		match formats.iter_mut().find(|(known, _)| *known == format) {
			Some((_, profiles)) => *profiles |= probe.bit,
			None => formats.push((format, probe.bit)),
		}
	}
	formats
}

/// Probe packed chroma separately from the ordinary 4:2:0 carrier, whose
/// availability must survive a failure of the larger coded picture or shader.
pub(super) fn check_packed_chroma(
	report: &mut HealthReport,
	context: Option<&VideoContext>,
	queue: ConversionQueueMode,
) {
	use crate::session::stream::video::{nvenc, packed_chroma};

	let (Some(context), Some((_, preference))) = (context, report.gpu.probe_identity) else {
		return;
	};
	if !preference.candidates().contains(&EncoderBackend::Nvenc) {
		return;
	}
	let start = Instant::now();
	let mut conversion = [None, None];
	for (i, (codec, depth, bit)) in packed_chroma::PROFILES.into_iter().enumerate() {
		if report.supported_codecs & bit == 0 {
			continue;
		}
		let result = (|| {
			// Probe the larger carrier for both SDR ranges and (for Main10)
			// both PQ ranges. A single wire bit covers all four requests.
			let limits = nvenc::probe_packed(
				context,
				NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, depth, ColorRange::Limited),
			)?;
			nvenc::probe_packed(
				context,
				NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, depth, ColorRange::Full),
			)?;
			if depth == BitDepth::Ten {
				for range in [ColorRange::Limited, ColorRange::Full] {
					nvenc::probe_packed(
						context,
						NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, range),
					)?;
				}
			}
			// Last: compiling its shader takes much longer than finding out
			// that the host has no NVENC.
			let layout = EncoderBackend::Nvenc.convert_format(ChromaFormat::Yuv420, depth)?;
			conversion[usize::from(depth == BitDepth::Ten)]
				.get_or_insert_with(|| convert::check_packed_chroma(context, queue, layout))
				.as_ref()
				.map_err(|error| error.detail.clone())?;
			Ok::<_, String>(limits)
		})();
		match result {
			Ok(limits) => report.gpu.packed_chroma.0[i] = Some(limits),
			Err(error) => tracing::debug!(%codec, ?depth, %error, "Packed full-chroma mode unavailable"),
		}
	}
	let modes = report.gpu.packed_chroma.mask(report.supported_codecs);
	if report.gpu.packed_chroma.offers_hevc_main10(report.supported_codecs) {
		match convert::check_packed_luminance(context, queue) {
			Ok(()) => report.gpu.packed_hdr10_plus = true,
			Err(error) => tracing::debug!(%error, "Packed HDR10+ unavailable"),
		}
	}
	if modes != 0 {
		report.add_passed(
			"Packed full chroma",
			format!("Verified NVENC modes 0x{modes:x}"),
			start.elapsed().as_millis() as u64,
		);
	}
}

/// Run the stream converter's known-answer self-check for every output format
/// a verified profile needs, on the configured conversion queue.
///
/// Encoder probes only show that a profile can be created; a GPU or driver
/// that miscompiles the conversion shader still produces wrong colors in every
/// frame (issue #11: green, striped video on an RTX 5070 Ti). Stream setup runs
/// the same check and refuses such a converter; running it here reports the
/// defect before any client connects, and withdraws the affected profiles so
/// clients are offered only profiles that stream correctly.
pub(super) fn check_color_conversion(
	report: &mut HealthReport,
	context: Option<&VideoContext>,
	mode: ConversionQueueMode,
) {
	// Without Vulkan, the Vulkan and Codecs checks already explain the failure.
	let Some(context) = context else {
		return;
	};
	record_color_conversion(report, |format| {
		use convert::ColorSpace::{Bt709, Bt2020};
		let colors: &[_] = if format.bit_depth() == 10 {
			&[(Bt709, false), (Bt709, true), (Bt2020, false), (Bt2020, true)]
		} else {
			&[(Bt709, false), (Bt709, true)]
		};
		convert::self_check(context, mode, format, colors).map_err(|failure| failure.detail)
	});
}

/// [`check_color_conversion`] with the self-check supplied by the caller.
pub(super) fn record_color_conversion(
	report: &mut HealthReport,
	mut self_check: impl FnMut(convert::ConvertFormat) -> Result<(), String>,
) {
	let start = Instant::now();
	let mut passed = Vec::new();
	let mut failures = Vec::new();
	let mut withdrawn = 0;
	for (format, profiles) in conversion_formats(report) {
		match self_check(format) {
			Ok(()) => passed.push(convert::format_label(format)),
			Err(detail) => {
				failures.push(format!("{}: {detail}", convert::format_label(format)));
				withdrawn |= report.supported_codecs & profiles;
			},
		}
	}
	let elapsed = start.elapsed().as_millis() as u64;
	if failures.is_empty() {
		if !passed.is_empty() {
			report.add_passed(
				COLOR_CONVERSION,
				format!("Output matches the reference for {}", passed.join(", ")),
				elapsed,
			);
		}
		return;
	}
	for (hlg, base) in HLG_PROFILES {
		if withdrawn & base != 0 {
			withdrawn |= report.supported_codecs & hlg;
		}
	}
	report.supported_codecs &= !withdrawn;
	for (bit, _, _) in CODEC_PROFILES.iter().filter(|(bit, _, _)| withdrawn & bit != 0) {
		report.record_profile(*bit, Some("wrong colors from this GPU's color conversion".into()));
	}
	let remaining = codec_profile_labels(report.supported_codecs);
	let mut message = format!(
		"  Wrong colors from this GPU's conversion to {}\n  \
		 Not offered to clients: {}.\n  \
		 This is a Pyroshine or GPU driver bug, not a setting. Report it with the Diagnostics page's \
		 Copy diagnostics (or this output) at {}.\n",
		failures.join("; "),
		codec_profile_labels(withdrawn).join(", "),
		crate::session::failure::ISSUES_URL,
	);
	if remaining.is_empty() {
		message.push_str("  No codec profile remains: this host cannot stream until the conversion is fixed.");
		report.add_failed(COLOR_CONVERSION, message, elapsed);
	} else {
		message.push_str(&format!("  Clients can still use: {}.", remaining.join(", ")));
		report.add_warn(COLOR_CONVERSION, message, elapsed);
	}
}
