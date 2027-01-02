//! The result of a health check, and how it is printed and logged.

use crate::session::stream::video::{EncoderBackend, EncoderPreference, EncoderTable};
use std::borrow::Cow;
use std::io::IsTerminal;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CheckOutcome {
	Passed,
	Warning,
	Failed,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckResult {
	pub name: Cow<'static, str>,
	pub outcome: CheckOutcome,
	pub message: String,
	pub duration_ms: u64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HealthReport {
	pub checks: Vec<CheckResult>,
	pub all_fatal_passed: bool,
	pub supported_codecs: u32,
	pub hdr_supported: bool,
	pub dma_buf_supported: bool,
	pub gpu_name: String,
	pub gpu: GpuDetails,
	pub duration: Duration,
}

/// The probed capture GPU in detail: what the advertised capabilities were
/// derived from, and why each profile that is not advertised failed.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct GpuDetails {
	pub(super) probe_identity: Option<([u8; 16], EncoderPreference)>,
	/// Vulkan driver name and version (`driverName`/`driverInfo`).
	pub driver: String,
	/// Vulkan Video encode support of the capture device (see `gpu::encode_status`).
	pub vulkan_video_encode: String,
	/// Every profile in [`CODEC_PROFILES`](super::codecs::CODEC_PROFILES) order that was probed.
	pub profiles: Vec<ProfileProbe>,
	#[serde(default)]
	pub(super) packed_chroma: crate::session::stream::video::packed_chroma::ProbedModes,
	#[serde(default)]
	pub(super) packed_hdr10_plus: bool,
}

/// The probe result of one codec profile (a [`CODEC_PROFILES`](super::codecs::CODEC_PROFILES) bit).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProfileProbe {
	pub bit: u32,
	/// Why the profile is not advertised, or `None` when it is.
	pub unavailable: Option<String>,
	/// The backend that encodes an advertised conventional profile.
	pub backend: Option<EncoderBackend>,
}

impl GpuDetails {
	/// Each advertised conventional profile's backend, for stream setup.
	pub fn encoder_table(&self) -> EncoderTable {
		let mut table = EncoderTable::default();
		if let Some((uuid, preference)) = self.probe_identity {
			table.bind(uuid, preference);
		}
		for probe in self.profiles.iter().filter(|probe| probe.unavailable.is_none()) {
			if let Some(backend) = probe.backend {
				table.insert(probe.bit, backend);
			}
		}
		table.set_packed_chroma(self.packed_chroma);
		table.packed_hdr10_plus = self.packed_hdr10_plus;
		table
	}
}

/// GPU capability results produced by [`probe_capabilities`](super::probe_capabilities).
///
/// Unlike [`run_healthcheck`](super::run_healthcheck), this only runs the GPU/codec/HDR/DMA-BUF probes
/// and does not gate startup on the full set of checks, so it can be invoked
/// even when the full health check is skipped. DMA-BUF support is still
/// captured because the video pipeline cannot encode without it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Capabilities {
	pub supported_codecs: u32,
	pub hdr_supported: bool,
	pub dma_buf_supported: bool,
	pub gpu_name: String,
	pub gpu: GpuDetails,
}

impl HealthReport {
	pub(super) fn empty() -> Self {
		Self {
			checks: Vec::new(),
			all_fatal_passed: true,
			supported_codecs: 0,
			hdr_supported: false,
			dma_buf_supported: false,
			gpu_name: String::new(),
			gpu: GpuDetails::default(),
			duration: Duration::ZERO,
		}
	}

	/// Record a profile's probe result; a later result for the same profile
	/// (a withdrawal) replaces the earlier one.
	pub(super) fn record_profile(&mut self, bit: u32, unavailable: Option<String>) {
		match self.gpu.profiles.iter_mut().find(|probe| probe.bit == bit) {
			Some(probe) => {
				if unavailable.is_some() {
					probe.backend = None;
				}
				probe.unavailable = unavailable;
			},
			None => self.gpu.profiles.push(ProfileProbe {
				bit,
				unavailable,
				backend: None,
			}),
		}
	}

	/// Record an advertised conventional profile and its backend.
	pub(super) fn record_profile_backend(&mut self, bit: u32, backend: EncoderBackend) {
		self.record_profile(bit, None);
		if let Some(probe) = self.gpu.profiles.iter_mut().find(|probe| probe.bit == bit) {
			probe.backend = Some(backend);
		}
	}

	pub(super) fn add(
		&mut self,
		name: impl Into<Cow<'static, str>>,
		outcome: CheckOutcome,
		message: String,
		duration_ms: u64,
	) {
		if outcome == CheckOutcome::Failed {
			self.all_fatal_passed = false;
		}
		self.checks.push(CheckResult {
			name: name.into(),
			outcome,
			message,
			duration_ms,
		});
	}

	pub(super) fn add_passed(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Passed, message, duration_ms);
	}

	pub(super) fn add_failed(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Failed, message, duration_ms);
	}

	pub(super) fn add_warn(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Warning, message, duration_ms);
	}
}

/// Return `(all_fatal_passed, fatal_count, warning_count)`.
pub fn health_summary(report: &HealthReport) -> (bool, usize, usize) {
	let fatal = report
		.checks
		.iter()
		.filter(|c| c.outcome == CheckOutcome::Failed)
		.count();
	let warn = report
		.checks
		.iter()
		.filter(|c| c.outcome == CheckOutcome::Warning)
		.count();
	(report.all_fatal_passed, fatal, warn)
}

pub fn log_health_report(report: &HealthReport) {
	iter_checks(report, |outcome, name, msg| match outcome {
		CheckOutcome::Passed => {
			tracing::debug!("{:>15}  OK   {msg}", name);
		},
		CheckOutcome::Failed => {
			tracing::error!("{:>15}  FAIL\n{msg}", name);
		},
		CheckOutcome::Warning => {
			tracing::warn!("{:>15}  WARN\n{msg}", name);
		},
	});

	let (passed, fatal, warn) = health_summary(report);
	if passed {
		if warn > 0 {
			tracing::debug!(
				"Health checks passed in {}ms ({} warnings).",
				report.duration.as_millis(),
				warn
			);
		} else {
			tracing::debug!("Health checks passed in {}ms.", report.duration.as_millis());
		}
	} else {
		tracing::error!(
			"Health checks FAILED in {}ms ({} errors, {} warnings). Fix issues above or use --no-health-check.",
			report.duration.as_millis(),
			fatal,
			warn,
		);
	}
}

/// Invoke `f` for every check with its outcome, name and message.
fn iter_checks(report: &HealthReport, mut f: impl FnMut(CheckOutcome, &str, &str)) {
	for check in &report.checks {
		f(check.outcome, check.name.as_ref(), &check.message);
	}
}

/// Run the health check and log the results to the console.
pub fn print_health_report(report: &HealthReport) {
	let tty = std::io::stdout().is_terminal();
	let (red, green, yellow, reset) = if tty {
		("\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[m")
	} else {
		("", "", "", "")
	};

	iter_checks(report, |outcome, name, msg| match outcome {
		CheckOutcome::Passed => {
			println!("  {green}OK{reset}    {:>15}  {msg}", name);
		},
		CheckOutcome::Failed => {
			println!("  {red}FAIL{reset}  {:>15}", name);
			for line in msg.lines() {
				println!("        {line}");
			}
		},
		CheckOutcome::Warning => {
			println!("  {yellow}WARN{reset}  {:>15}", name);
			for line in msg.lines() {
				println!("        {line}");
			}
		},
	});

	let (passed, fatal, warn) = health_summary(report);
	println!();
	if passed {
		if warn > 0 {
			println!(
				"{green}Health checks passed{reset} in {}ms ({} warnings).",
				report.duration.as_millis(),
				warn
			);
		} else {
			println!(
				"{green}All health checks passed{reset} in {}ms.",
				report.duration.as_millis()
			);
		}
	} else {
		println!(
			"{red}Health checks FAILED{reset} in {}ms ({} errors, {} warnings).",
			report.duration.as_millis(),
			fatal,
			warn,
		);
	}
}
