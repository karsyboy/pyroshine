use pixelforge::VideoContext;
use std::ffi::CStr;
use std::time::Instant;

use crate::config::Config;
use crate::session::stream::video::{ConversionQueueMode, EncoderPreference};

mod codecs;
mod encoders;
mod gpu;
mod host;
mod ports;
mod report;

#[cfg(test)]
pub(crate) use self::codecs::CODEC_AV1_HIGH_10444;
pub(crate) use self::codecs::CODEC_HEVC_MAIN10_HLG;
#[cfg(test)]
pub(crate) use self::codecs::CODEC_HEVC_REXT_10444_HLG;
pub(crate) use self::codecs::CODEC_PYROWAVE_EXTENDED_COLOR;
#[cfg(test)]
pub(crate) use self::codecs::{CODEC_AV1_HIGH_10444_HLG, CODEC_AV1_MAIN10_HLG};
pub(crate) use self::codecs::{CODEC_AV1_MAIN8, CODEC_HEVC_REXT_10444};
pub use self::codecs::{
	CODEC_AV1_MAIN10, CODEC_H264, CODEC_HEVC, CODEC_HEVC_MAIN10, CODEC_PROFILES, CODEC_PYROWAVE, CODEC_PYROWAVE_444,
	CODEC_PYROWAVE_HDR, CODEC_PYROWAVE_MASK, codec_profile_labels, profile_bit, server_codec_mode_support,
	supports_video_format,
};
use self::encoders::{COLOR_CONVERSION, check_codecs, check_color_conversion, check_true_hdr_environment};
pub(crate) use self::encoders::{probe_vulkan, probe_vulkan_capabilities};
use self::gpu::{check_dmabuf, check_egl, check_render_node_open, check_render_nodes, check_vulkan};
pub(crate) use self::gpu::{find_render_node, find_render_node_without_override};
use self::host::{
	check_dbus_daemon, check_dirs, check_frame_limit, check_inhibit, check_input_group, check_kcmp, check_sandbox,
	check_shared_games, check_uhid, check_uinput, check_xdg_runtime, check_xwayland,
};
use self::ports::{check_ports, check_ports_in_server};
#[cfg(test)]
pub(crate) use self::report::CheckResult;
pub use self::report::{Capabilities, CheckOutcome, HealthReport, log_health_report, print_health_report};

/// Probe GPU capabilities and HDR support without the full health check.
///
/// Runs the render-node, EGL, Vulkan, codec and DMA-BUF probes and records
/// their results. This is the value-producing part of [`run_healthcheck`] and
/// is invoked unconditionally so the server always advertises real capabilities.
pub fn probe_capabilities(config: Option<&Config>) -> Capabilities {
	let gpu_config = config.map(|c| c.compositor.gpu.clone()).unwrap_or(None);
	let conversion_queue = conversion_queue(config);

	let mut report = HealthReport::empty();

	run_gpu_checks(&mut report, &gpu_config, conversion_queue, encoder_preference(config));
	// --no-health-check discards the report, but identity/selection failures
	// and profiles withdrawn for wrong colors must still reach the
	// administrator before the generic startup gate.
	for check in report.checks.iter().filter(|check| {
		(check.outcome == CheckOutcome::Failed
			&& matches!(
				check.name.as_ref(),
				"GPU config" | "Render access" | "EGL/GLES" | "Vulkan"
			))
			|| (check.outcome != CheckOutcome::Passed && check.name.as_ref() == COLOR_CONVERSION)
	}) {
		tracing::error!(check = %check.name, error = %check.message, "GPU capability probe failed");
	}

	Capabilities {
		supported_codecs: report.supported_codecs,
		hdr_supported: report.hdr_supported,
		dma_buf_supported: report.dma_buf_supported,
		gpu_name: report.gpu_name,
		gpu: report.gpu,
	}
}

/// Probe the actual desktop capture context, not the Game Mode selection.
/// Desktop capture is SDR and does not create an EGL compositor.
pub(crate) fn probe_desktop_video(
	context: &VideoContext,
	queue: ConversionQueueMode,
	preference: EncoderPreference,
) -> Result<HealthReport, String> {
	let mut report = HealthReport::empty();
	let props = context.device_properties();
	// SAFETY: Vulkan device_name is a NUL-terminated property string.
	report.gpu_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
		.to_string_lossy()
		.to_string();
	check_codecs(&mut report, Some(context), preference, None);
	check_color_conversion(&mut report, Some(context), queue);
	report.dma_buf_supported = check_dmabuf(&mut report, Some(context));
	if !report.dma_buf_supported || report.supported_codecs == 0 {
		return Err(report
			.checks
			.iter()
			.filter(|check| check.outcome != CheckOutcome::Passed)
			.map(|check| format!("{}: {}", check.name, check.message))
			.collect::<Vec<_>>()
			.join("; "));
	}
	Ok(report)
}

fn encoder_preference(config: Option<&Config>) -> EncoderPreference {
	config.map(|config| config.stream.video.encoder).unwrap_or_default()
}

fn conversion_queue(config: Option<&Config>) -> ConversionQueueMode {
	config
		.map(|config| config.stream.video.conversion_queue)
		.unwrap_or_default()
}

/// Run the GPU/codec/HDR probes and record their results into `report`.
fn run_gpu_checks(
	report: &mut HealthReport,
	gpu_config: &Option<String>,
	conversion_queue: ConversionQueueMode,
	preference: EncoderPreference,
) {
	check_render_nodes(report, gpu_config);
	let render_node_open = check_render_node_open(report, gpu_config);
	// Prefer the configured/accessible node over the first discovered one, so
	// the EGL probe (HDR detection) runs on the GPU the compositor will use.
	let egl_result = check_egl(report, render_node_open.as_ref());
	let vk_context = check_vulkan(report, render_node_open.as_ref().filter(|_| egl_result.is_some()));
	check_codecs(report, vk_context.as_ref(), preference, Some(conversion_queue));
	check_true_hdr_environment(report, vk_context.as_ref());
	check_color_conversion(report, vk_context.as_ref(), conversion_queue);
	encoders::check_packed_chroma(report, vk_context.as_ref(), conversion_queue);
	report.dma_buf_supported = check_dmabuf(report, vk_context.as_ref());

	if let Some(ref ctx) = vk_context {
		let props = ctx.device_properties();
		let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
			.to_string_lossy()
			.to_string();
		report.gpu_name = name;
	} else if let Some((ref name, _, _)) = egl_result {
		report.gpu_name = name.clone();
	}

	if let Some((_, hdr, _)) = &egl_result {
		report.hdr_supported = *hdr && vk_context.is_some() && report.dma_buf_supported;
	}
}

/// Checks whose probes create GPU encoders or contexts. A re-run inside the
/// server repeats them only while no session runs.
pub const GPU_CHECKS: &[&str] = &[
	"Render nodes",
	"GPU config",
	"Render access",
	"EGL/GLES",
	"Vulkan",
	"Codecs",
	COLOR_CONVERSION,
	"PyroWave",
	"TrueHDR environment",
	"DMA-BUF",
];

/// Run the checks again inside the running server (the web interface's
/// "Run checks"). Unlike [`run_healthcheck`] it never binds the server's own
/// listeners, and while a session runs it reports the GPU probes of
/// `previous` instead of creating encoders next to the live stream.
pub fn recheck_in_server(config: &Config, previous: Option<&HealthReport>, session_active: bool) -> HealthReport {
	let started = Instant::now();
	let mut report = HealthReport::empty();
	match previous.filter(|_| session_active) {
		None if session_active => report.add_warn(
			"GPU",
			"  GPU probes were not run: a session is streaming.\n  Run the checks again when no session runs.".into(),
			0,
		),
		Some(previous) => {
			for check in previous
				.checks
				.iter()
				.filter(|check| GPU_CHECKS.contains(&check.name.as_ref()))
			{
				let message = format!(
					"{}\n  Result of the previous check: GPU probes do not run while a session streams.",
					check.message.trim_end()
				);
				report.add(check.name.clone(), check.outcome, message, check.duration_ms);
			}
			report.supported_codecs = previous.supported_codecs;
			report.hdr_supported = previous.hdr_supported;
			report.dma_buf_supported = previous.dma_buf_supported;
			report.gpu_name = previous.gpu_name.clone();
			report.gpu = previous.gpu.clone();
		},
		None => run_gpu_checks(
			&mut report,
			&config.compositor.gpu,
			conversion_queue(Some(config)),
			encoder_preference(Some(config)),
		),
	}
	check_xwayland(&mut report);
	check_dbus_daemon(&mut report);
	check_xdg_runtime(&mut report);
	if config.inhibit_sleep {
		check_inhibit(&mut report);
	}
	check_kcmp(&mut report);
	check_ports_in_server(&mut report, config, session_active);
	check_uinput(&mut report);
	check_uhid(&mut report);
	check_input_group(&mut report);
	check_sandbox(&mut report);
	check_shared_games(&mut report, config);
	check_dirs(&mut report, config);
	check_frame_limit(&mut report, config);
	report.duration = started.elapsed();
	report
}

pub fn run_healthcheck(config: Option<&Config>) -> HealthReport {
	let started = Instant::now();

	let gpu_config = config.map(|c| c.compositor.gpu.clone()).unwrap_or(None);

	let mut report = HealthReport::empty();

	// --- GPU checks ---

	run_gpu_checks(
		&mut report,
		&gpu_config,
		conversion_queue(config),
		encoder_preference(config),
	);

	// --- External dependencies ---

	check_xwayland(&mut report);
	check_dbus_daemon(&mut report);
	check_xdg_runtime(&mut report);
	if config.is_none_or(|config| config.inhibit_sleep) {
		check_inhibit(&mut report);
	}
	check_kcmp(&mut report);

	// --- Ports (requires config) ---

	if let Some(config) = config {
		check_ports(&mut report, config);
	}

	check_uinput(&mut report);
	check_uhid(&mut report);
	check_input_group(&mut report);
	check_sandbox(&mut report);

	if let Some(config) = config {
		check_shared_games(&mut report, config);
		check_dirs(&mut report, config);
		check_frame_limit(&mut report, config);
	}

	report.duration = started.elapsed();
	report
}

#[cfg(test)]
mod tests;
