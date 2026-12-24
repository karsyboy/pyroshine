//! Which video profiles this GPU really encodes, and with the right colors.

use crate::session::stream::video::PROBE_EXTENT;
use crate::session::stream::video::pyrowave::{PyroWaveEncoder, SOURCE_PATCHES, SOURCE_REVISION, SOURCE_URL};
use crate::session::stream::video::{
	BitDepth, ChromaFormat, CodedLimit, ConversionQueueMode, EncoderBackend, EncoderPreference, PackedProfile,
	PictureModes, VideoCodec, convert,
};
use pixelforge::{
	Codec, ColorDescription, EncodeConfig, Encoder, EncoderCapabilities, Frame, RateControl, Source, StreamColor,
	VideoContext,
};
use std::time::Instant;

use super::codecs::{
	CODEC_AV1_HIGH_8444, CODEC_AV1_HIGH_10444, CODEC_AV1_MAIN8, CODEC_AV1_MAIN10, CODEC_H264, CODEC_H264_HIGH_8444,
	CODEC_HEVC, CODEC_HEVC_MAIN10, CODEC_HEVC_REXT_8444, CODEC_HEVC_REXT_10444, CODEC_PROFILES, CODEC_PYROWAVE,
	CODEC_PYROWAVE_444, CODEC_PYROWAVE_HDR, codec_profile_labels,
};
use super::report::{HealthReport, ProfileProbe};

pub(super) fn check_codecs(report: &mut HealthReport, context: Option<&VideoContext>, preference: EncoderPreference) {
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
	probe_conventional(report, &mut offer, context, preference);
	probe_pyrowave(report, &mut offer, context, start);
	report.supported_codecs = offer.profiles;
	summarize(report, &offer, start);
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
) {
	let several = preference.candidates().len() > 1;
	for &(codec, chroma, depth, bit, label) in CONVENTIONAL_PROFILES {
		let mut reasons = Vec::new();
		let backend = preference.candidates().iter().copied().find(|&backend| {
			let probe = probe_backend(context, backend, codec, chroma, depth);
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
	| CODEC_H264_HIGH_8444
	| CODEC_HEVC
	| CODEC_HEVC_MAIN10
	| CODEC_HEVC_REXT_8444
	| CODEC_HEVC_REXT_10444
	| CODEC_AV1_MAIN8
	| CODEC_AV1_MAIN10
	| CODEC_AV1_HIGH_8444
	| CODEC_AV1_HIGH_10444;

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
];

/// Probe a conventional profile on one backend exactly as a stream would use
/// it (an encoder instance with constant-bitrate rate control); returns the
/// first reason it cannot be used.
fn probe_backend(
	ctx: &VideoContext,
	backend: EncoderBackend,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<(), String> {
	use crate::session::stream::video::{nvenc, vaapi};
	match backend {
		EncoderBackend::Vulkan => probe_vulkan(ctx, codec, chroma, depth),
		EncoderBackend::Vaapi => vaapi::probe(ctx, codec, chroma, depth),
		EncoderBackend::Nvenc => nvenc::probe(ctx, codec, chroma, depth),
	}
}

/// Well below every encoder's maximum: probes test support, not limits.
const PROBE_BITRATE: u32 = 10_000_000;
/// Enough to create an encoder, but not to encode a frame everywhere.
const VULKAN_PROBE_EXTENT: (u32, u32) = (128, 128);

fn vulkan_probe_config(
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
	(width, height): (u32, u32),
) -> Result<(Codec, EncodeConfig), String> {
	let (codec, base) = match codec {
		VideoCodec::H264 => (Codec::H264, EncodeConfig::h264(width, height)),
		VideoCodec::Hevc => (Codec::H265, EncodeConfig::h265(width, height)),
		VideoCodec::Av1 => (Codec::AV1, EncodeConfig::av1(width, height)),
		VideoCodec::PyroWave => return Err("PyroWave is not a Vulkan Video codec".into()),
	};
	let config = base
		.with_chroma_format(match chroma {
			ChromaFormat::Yuv420 => pixelforge::ChromaFormat::Yuv420,
			ChromaFormat::Yuv444 => pixelforge::ChromaFormat::Yuv444,
		})
		.with_bit_depth(match depth {
			BitDepth::Eight => pixelforge::BitDepth::Eight,
			BitDepth::Ten => pixelforge::BitDepth::Ten,
		})
		.with_rate_control(RateControl::Cbr { bitrate: PROBE_BITRATE });
	Ok((codec, config))
}

/// Whether Vulkan Video can encode the profile with constant-bitrate rate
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
	let (codec, config) = vulkan_probe_config(video_codec, chroma, depth, VULKAN_PROBE_EXTENT)?;
	let caps = EncoderCapabilities::query(ctx, &config).map_err(|error| error.to_string())?;
	crate::session::stream::video::encode_caps::cbr_target(&caps, codec, u64::from(PROBE_BITRATE)).map(drop)
}

fn probe_vulkan(ctx: &VideoContext, codec: VideoCodec, chroma: ChromaFormat, depth: BitDepth) -> Result<(), String> {
	let (pixelforge_codec, config) = vulkan_probe_config(codec, chroma, depth, VULKAN_PROBE_EXTENT)?;
	probe_vulkan_capabilities(ctx, pixelforge_codec, chroma, depth)?;
	Encoder::new(ctx.clone(), config)
		.map(drop)
		.map_err(|error| error.to_string())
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
		convert::self_check(context, mode, convert::SelfCheck::basic(format)).map_err(|failure| failure.detail)
	});
}

/// Find what the encoders can carry beyond the stock formats. Each of these has
/// a color conversion of its own, checked like the ones every stream needs, but a
/// failure only keeps the format itself from clients. `hdr`: the pictures can be HDR.
pub(super) fn check_picture_modes(
	report: &mut HealthReport,
	context: Option<&VideoContext>,
	mode: ConversionQueueMode,
	hdr: bool,
) {
	let Some(context) = context else {
		return;
	};
	let passes = |what: &str, check: convert::SelfCheck| match convert::self_check(context, mode, check) {
		Ok(()) => true,
		Err(failure) => {
			tracing::warn!(%failure, "{what} is not offered to clients");
			false
		},
	};
	let ten_bit = |what: &str, spaces: &'static [convert::ColorSpace]| {
		let mut formats = conversion_formats(report)
			.into_iter()
			.map(|(format, _)| format)
			.filter(|format| format.bit_depth() == 10)
			.peekable();
		formats.peek().is_some()
			&& formats.all(|format| {
				passes(
					what,
					convert::SelfCheck {
						spaces,
						..convert::SelfCheck::basic(format)
					},
				)
			})
	};
	let hlg = hdr && ten_bit("HLG", convert::ColorSpace::TO_HLG) && vulkan_signals_hlg(report, context);
	let sdr_in_hdr = ten_bit("SDR in an HDR stream", convert::ColorSpace::SDR_TO_PQ);
	let packed_444 = report
		.gpu
		.profiles
		.iter()
		.filter(|probe| report.supported_codecs & probe.bit != 0)
		.filter_map(|probe| {
			let &(codec, chroma, depth, bit, label) =
				CONVENTIONAL_PROFILES.iter().find(|profile| profile.3 == probe.bit)?;
			if chroma != ChromaFormat::Yuv420 || codec == VideoCodec::H264 {
				return None;
			}
			let backend = probe.backend?;
			let limit = match largest_picture(context, backend, codec, chroma, depth) {
				Ok(limit) => limit?,
				Err(error) => {
					tracing::warn!(
						error,
						label,
						"Cannot find the largest picture; packed 4:4:4 is not offered"
					);
					return None;
				},
			};
			let check = convert::SelfCheck {
				packed_444: true,
				..convert::SelfCheck::basic(backend.convert_format(chroma, depth).ok()?)
			};
			((depth == BitDepth::Eight || sdr_in_hdr) && passes("Packed 4:4:4", check))
				.then_some(PackedProfile { bit, limit })
		})
		.collect();
	let measures_light = hdr
		&& convert::light::self_check_light(context, mode)
			.inspect_err(|error| tracing::warn!(error, "HDR10+ and Dolby Vision are not offered to clients"))
			.is_ok();
	let dolby_vision = [CODEC_HEVC_MAIN10, CODEC_AV1_MAIN10]
		.into_iter()
		.filter(|bit| hdr && sdr_in_hdr && report.supported_codecs & bit != 0)
		.collect();
	report.gpu.picture = PictureModes {
		hlg,
		packed_444,
		measures_light,
		dolby_vision,
	};
}

/// The largest picture a backend codes with a probed profile, where it says.
fn largest_picture(
	context: &VideoContext,
	backend: EncoderBackend,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<Option<CodedLimit>, String> {
	use crate::session::stream::video::{encode_caps, nvenc, vaapi};
	match backend {
		EncoderBackend::Vulkan => {
			let (codec, config) = vulkan_probe_config(codec, chroma, depth, VULKAN_PROBE_EXTENT)?;
			let caps = EncoderCapabilities::query(context, &config).map_err(|error| error.to_string())?;
			Ok(Some(encode_caps::largest_picture(&caps, codec)))
		},
		EncoderBackend::Vaapi => vaapi::largest_picture(context, codec, chroma, depth),
		EncoderBackend::Nvenc => nvenc::largest_picture(context, codec, chroma, depth).map(Some),
	}
}

/// Whether every 10-bit profile that Vulkan Video encodes says HLG in its stream.
/// The headers of the other backends are ours.
fn vulkan_signals_hlg(report: &HealthReport, context: &VideoContext) -> bool {
	let encoded_by_vulkan = report
		.gpu
		.profiles
		.iter()
		.filter(|probe| report.supported_codecs & probe.bit != 0 && probe.backend == Some(EncoderBackend::Vulkan));
	encoded_by_vulkan
		.filter_map(|probe| CONVENTIONAL_PROFILES.iter().find(|profile| profile.3 == probe.bit))
		.filter(|(_, _, depth, ..)| *depth == BitDepth::Ten)
		.all(
			|&(codec, chroma, depth, _, label)| match vulkan_encoder_signals_hlg(context, codec, chroma, depth) {
				Ok(true) => true,
				Ok(false) => {
					tracing::info!("HLG is not offered: the {label} encoder does not signal it");
					false
				},
				Err(error) => {
					tracing::warn!(error, "HLG is not offered: the {label} encoder failed its check");
					false
				},
			},
		)
}

/// Whether Vulkan Video's stream says HLG when asked to. The encoder library and the
/// driver write its headers, and one that does not know a transfer names another.
///
/// Two key frames of the same black picture that differ in nothing but their
/// transfer are the same bytes only when it was not written.
pub(crate) fn vulkan_encoder_signals_hlg(
	context: &VideoContext,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
) -> Result<bool, String> {
	let hlg = ColorDescription::bt2020_hlg();
	let other = ColorDescription {
		transfer_characteristics: ColorDescription::bt709().transfer_characteristics,
		..hlg
	};
	let key_frame = |color| vulkan_key_frame(context, codec, chroma, depth, color);
	Ok(key_frame(hlg)? != key_frame(other)?)
}

/// A key frame of a black picture in `color`.
fn vulkan_key_frame(
	context: &VideoContext,
	codec: VideoCodec,
	chroma: ChromaFormat,
	depth: BitDepth,
	color: ColorDescription,
) -> Result<Vec<u8>, String> {
	let (_, config) = vulkan_probe_config(codec, chroma, depth, PROBE_EXTENT)?;
	let config = config.with_source(Source::Yuv).with_color(StreamColor::Other(color));
	let mut encoder = Encoder::new(context.clone(), config).map_err(|error| error.to_string())?;
	let slot = encoder.input_slot().map_err(|error| error.to_string())?;
	let frame = encoder.submit(Frame::input(slot)).map_err(|error| error.to_string())?;
	let runtime = tokio::runtime::Builder::new_current_thread()
		.build()
		.map_err(|error| error.to_string())?;
	let packet = runtime.block_on(frame).map_err(|error| error.to_string())?;
	Ok(packet.data)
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
