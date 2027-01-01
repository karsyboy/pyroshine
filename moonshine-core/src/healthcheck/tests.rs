use super::codecs::CODEC_AV1_HIGH_8444;
use super::codecs::CODEC_AV1_HIGH_10444;
use super::codecs::CODEC_AV1_MAIN8;
use super::codecs::CODEC_H264;
use super::codecs::CODEC_HEVC;
use super::codecs::CODEC_HEVC_MAIN10;
use super::codecs::CODEC_HEVC_REXT_8444;
use super::codecs::CODEC_PYROWAVE;
use super::encoders::CODEC_CONVENTIONAL_MASK;
use super::encoders::COLOR_CONVERSION;
use super::encoders::CONVENTIONAL_PROFILES;
use super::encoders::check_codecs;
use super::encoders::profile_variants;
use super::encoders::record_color_conversion;
use super::encoders::unavailable_summary;
use super::gpu::check_dmabuf;
use super::gpu::check_vulkan;
use super::report::CheckOutcome;
use super::report::HealthReport;
use crate::session::stream::video::BitDepth;
use crate::session::stream::video::ColorRange;
use crate::session::stream::video::EncoderBackend;
use crate::session::stream::video::EncoderPreference;
use crate::session::stream::video::convert;

#[test]
fn unavailable_capture_path_advertises_no_video_capabilities() {
	let mut report = HealthReport::empty();
	let context = check_vulkan(&mut report, None);
	assert!(context.is_none());
	check_codecs(&mut report, context.as_ref(), EncoderPreference::Auto, None);
	assert!(!check_dmabuf(&mut report, context.as_ref()));
	assert_eq!(report.supported_codecs, 0);
	assert!(!report.hdr_supported);
	assert!(!report.all_fatal_passed);
	assert!(
		report
			.checks
			.iter()
			.any(|check| check.message.contains("capture render node/EGL"))
	);
}

/// Game Mode probes each color that one advertised bit stands for. Desktop
/// Mode's capture is SDR, so its probe at each session start has no PQ.
#[test]
fn only_an_hdr_capture_probes_pq() {
	for &(codec, chroma, depth, _, label) in CONVENTIONAL_PROFILES {
		let game = profile_variants(codec, chroma, depth, true);
		let desktop = profile_variants(codec, chroma, depth, false);
		let (pq, sdr): (Vec<_>, Vec<_>) = game.into_iter().partition(|(_, format)| format.hdr);
		assert_eq!(desktop, sdr, "{label}");
		assert_eq!(sdr[0].1.range, ColorRange::Limited, "{label}");
		let pq_ranges: Vec<_> = pq.iter().map(|(_, format)| format.range).collect();
		let expected: &[_] = if depth == BitDepth::Ten {
			&[ColorRange::Limited, ColorRange::Full]
		} else {
			&[]
		};
		assert_eq!(pq_ranges, expected, "{label}");
	}
}

fn conversion_report(supported_codecs: u32) -> HealthReport {
	let mut report = HealthReport {
		supported_codecs,
		dma_buf_supported: true,
		..HealthReport::empty()
	};
	for &(_, _, _, bit, _) in CONVENTIONAL_PROFILES
		.iter()
		.filter(|profile| supported_codecs & profile.3 != 0)
	{
		report.record_profile_backend(bit, EncoderBackend::Vulkan);
	}
	report
}

/// Issue #11: a GPU whose conversion loses chroma samples encodes every
/// frame "successfully" with wrong colors. The check withdraws exactly the
/// profiles that convert through the failing format and keeps the rest.
#[test]
fn wrong_colors_withdraw_the_affected_profiles() {
	use convert::ConvertFormat;
	let all = CODEC_H264 | CODEC_HEVC | CODEC_HEVC_MAIN10 | CODEC_HEVC_REXT_8444 | CODEC_AV1_MAIN8 | CODEC_PYROWAVE;
	let mut report = conversion_report(all);
	let mut checked = Vec::new();
	record_color_conversion(&mut report, |format| {
		checked.push(format);
		match format {
			ConvertFormat::Nv12 => Err("Cb 0/4 by column within a 4x2 block".into()),
			_ => Ok(()),
		}
	});
	// AV1/HEVC 4:4:4 10-bit are not supported: their format is not checked.
	assert_eq!(
		checked,
		[ConvertFormat::Nv12, ConvertFormat::P010, ConvertFormat::Yuv444]
	);
	assert_eq!(
		report.supported_codecs,
		CODEC_HEVC_MAIN10 | CODEC_HEVC_REXT_8444 | CODEC_PYROWAVE
	);
	let check = &report.checks[0];
	assert_eq!(
		(check.name.as_ref(), check.outcome),
		(COLOR_CONVERSION, CheckOutcome::Warning)
	);
	assert!(report.all_fatal_passed, "other profiles still stream");
	let mut lines = check.message.lines().map(str::trim);
	assert_eq!(
		lines.next(),
		Some("Wrong colors from this GPU's conversion to 4:2:0 8-bit (NV12): Cb 0/4 by column within a 4x2 block")
	);
	assert_eq!(lines.next(), Some("Not offered to clients: H.264, HEVC, AV1."));
	assert!(
		check
			.message
			.contains("Clients can still use: HEVC Main10, HEVC 4:4:4, PyroWave.")
	);
	assert!(check.message.contains(crate::session::failure::ISSUES_URL));
	// The withdrawn profiles' probe results now carry the reason.
	let reason = |bit| {
		report
			.gpu
			.profiles
			.iter()
			.find(|probe| probe.bit == bit)
			.and_then(|probe| probe.unavailable.clone())
	};
	assert!(reason(CODEC_H264).unwrap().contains("wrong colors"));
	assert_eq!(reason(CODEC_HEVC_MAIN10), None);
}

#[test]
fn unavailable_profiles_are_listed_once_per_reason() {
	let mut report = HealthReport::empty();
	report.record_profile(CODEC_H264, None);
	report.record_profile(CODEC_HEVC_REXT_8444, Some("no 4:4:4".into()));
	report.record_profile(CODEC_AV1_HIGH_8444, Some("no 4:4:4".into()));
	report.record_profile(CODEC_AV1_MAIN8, Some("no AV1 encoder".into()));
	report.record_profile(CODEC_PYROWAVE, Some("library missing".into()));
	// A later result replaces the earlier one.
	report.record_profile(CODEC_H264, Some("withdrawn".into()));
	assert_eq!(report.gpu.profiles.len(), 5);
	assert_eq!(
		unavailable_summary(&report.gpu.profiles, CODEC_CONVENTIONAL_MASK),
		"    H.264: withdrawn\n    HEVC 4:4:4, AV1 4:4:4: no 4:4:4\n    AV1: no AV1 encoder"
	);
	assert_eq!(unavailable_summary(&[], CODEC_CONVENTIONAL_MASK), "");
}

#[test]
fn wrong_colors_for_every_remaining_profile_fail_the_check() {
	let mut report = conversion_report(CODEC_H264 | CODEC_HEVC);
	record_color_conversion(&mut report, |_| Err("Y 3/4".into()));
	assert_eq!(report.supported_codecs, 0);
	assert_eq!(report.checks[0].outcome, CheckOutcome::Failed);
	assert!(!report.all_fatal_passed);
	assert!(report.checks[0].message.contains("No codec profile remains"));

	// A correct conversion passes and keeps every profile.
	let mut report = conversion_report(CODEC_H264 | CODEC_AV1_HIGH_10444);
	record_color_conversion(&mut report, |_| Ok(()));
	assert_eq!(report.supported_codecs, CODEC_H264 | CODEC_AV1_HIGH_10444);
	assert_eq!(report.checks[0].outcome, CheckOutcome::Passed);
	assert_eq!(
		report.checks[0].message,
		"Output matches the reference for 4:2:0 8-bit (NV12), 4:4:4 10-bit"
	);
	// PyroWave alone needs no conversion check.
	let mut report = conversion_report(CODEC_PYROWAVE);
	record_color_conversion(&mut report, |_| unreachable!());
	assert!(report.checks.is_empty());
}
