//! Health checks, diagnostic reports and support bundles.

use super::telemetry::unix_millis;
use crate::gpu_sensors;
use crate::healthcheck::{self, CheckOutcome};
use crate::support;
use moonshine_management::dto::{DiagnosticReport, HealthCheck, HealthReport, SessionPhase};
use std::path::PathBuf;
use std::time::SystemTime;

use super::Management;
use super::capabilities::codec_capabilities;

impl Management {
	/// Re-run the health check without disturbing a live session (see
	/// [`healthcheck::recheck_in_server`]) and make it the reported one.
	pub(super) async fn run_health_check(&self) -> HealthReport {
		let _running = self.health_running.lock().await;
		let session_active = self.session.borrow().phase != SessionPhase::Idle;
		let previous = self.health.lock().unwrap().clone();
		let config = self.running_config.clone();
		let advertised = self.server.lock().unwrap().capabilities.codecs.clone();
		let report = tokio::task::spawn_blocking(move || {
			healthcheck::recheck_in_server(&config, previous.as_ref(), session_active)
		})
		.await
		.expect("health check task");
		let mut dto = health_report(&report, true);
		// Clients see the codecs probed at startup until Pyroshine restarts.
		let now: Vec<_> = codec_capabilities(report.supported_codecs);
		if !session_active && now != advertised {
			dto.checks.push(HealthCheck {
				name: "Advertised codecs".into(),
				outcome: "warning".into(),
				message: "The verified codec profiles changed since Pyroshine started.".into(),
				duration_ms: 0,
				id: Some("advertised_codecs".into()),
				hint: Some("Restart Pyroshine so clients are offered the profiles this GPU now passes.".into()),
				fatal: false,
			});
		}
		*self.health.lock().unwrap() = Some(report);
		self.server.lock().unwrap().health = Some(dto.clone());
		dto
	}

	/// The capture GPU's render node, as the compositor selects it.
	pub(super) fn capture_node(&self) -> Option<PathBuf> {
		healthcheck::find_render_node(&self.running_config.compositor.gpu).ok()
	}

	/// The diagnostic report, including host details (read on a blocking thread).
	async fn diagnostic_report(&self) -> DiagnosticReport {
		let capture = self.capture_node();
		let host = tokio::task::spawn_blocking(move || {
			let service =
				gpu_sensors::process_cgroup("self").and_then(|cgroup| support::ServiceUnit::from_cgroup(&cgroup));
			support::host_info(capture.as_deref(), service.as_ref())
		})
		.await
		.ok();
		DiagnosticReport {
			generated_at_ms: unix_millis(SystemTime::now()),
			server: self.server(),
			session: self.session.borrow().clone(),
			stats: self.stats.borrow().clone(),
			events: self.events(),
			host,
			true_hdr: Some(self.true_hdr.status()),
		}
	}

	/// The diagnostic report as redacted JSON, for "Copy diagnostics".
	pub(super) async fn redacted_diagnostic_report(&self) -> String {
		let report = self.diagnostic_report().await;
		let mut redactor = support::Redactor::for_host();
		for (value, placeholder) in crate::state::identifying_values(self.clients.persistent_state().path()) {
			redactor.word(&value, &placeholder);
		}
		redactor.word(&self.running_config.name, "<server-name>");
		let mut value = serde_json::to_value(&report).expect("management documents serialize");
		redactor.json(&mut value);
		value.to_string()
	}

	/// A redacted support bundle (see [`support`]).
	pub(super) async fn support_bundle(&self) -> Vec<u8> {
		let sources = support::BundleSources {
			report: Some(self.diagnostic_report().await),
			stats_history: self.stats_history.lock().unwrap().iter().cloned().collect(),
			health: None,
			config_path: PathBuf::from(self.server().config_path),
			state_path: Some(self.clients.persistent_state().path().to_path_buf()),
			capture_node: self.capture_node(),
			service: gpu_sensors::process_cgroup("self").and_then(|cgroup| support::ServiceUnit::from_cgroup(&cgroup)),
			notes: Vec::new(),
		};
		match tokio::task::spawn_blocking(move || support::build(sources, SystemTime::now())).await {
			Ok(bundle) => bundle.archive,
			Err(error) => {
				tracing::warn!("Support bundle collection failed: {error}");
				Vec::new()
			},
		}
	}
}

/// The health report for the management clients. Each check's message is split into
/// what it found (the first line) and what to do (the remaining lines, which
/// the command-line report prints indented below it).
pub(crate) fn health_report(report: &healthcheck::HealthReport, rechecked: bool) -> HealthReport {
	HealthReport {
		all_fatal_passed: report.all_fatal_passed,
		checks: report
			.checks
			.iter()
			.map(|check| {
				let mut lines = check.message.lines().map(str::trim).filter(|line| !line.is_empty());
				let message = lines.next().unwrap_or_default().to_string();
				let rest: Vec<_> = lines.collect();
				let hint = (check.outcome != CheckOutcome::Passed && !rest.is_empty()).then(|| rest.join("\n"));
				HealthCheck {
					name: check.name.to_string(),
					outcome: match check.outcome {
						CheckOutcome::Passed => "passed",
						CheckOutcome::Warning => "warning",
						CheckOutcome::Failed => "failed",
					}
					.into(),
					message: if hint.is_some() || rest.is_empty() {
						message
					} else {
						// A passed check keeps every line it reported.
						std::iter::once(message.as_str())
							.chain(rest)
							.collect::<Vec<_>>()
							.join("\n")
					},
					duration_ms: check.duration_ms,
					id: Some(check_id(check.name.as_ref())),
					hint,
					fatal: check.outcome == CheckOutcome::Failed,
				}
			})
			.collect(),
		checked_at_ms: Some(unix_millis(SystemTime::now())),
		rechecked,
	}
}

/// A check's stable identifier from its name: `"Render access"` is
/// `render_access`, `"kcmp(2)"` is `kcmp`.
fn check_id(name: &str) -> String {
	let mut id = String::new();
	for word in name
		.split(|c: char| !c.is_ascii_alphabetic())
		.filter(|word| !word.is_empty())
	{
		if !id.is_empty() {
			id.push('_');
		}
		id.push_str(&word.to_ascii_lowercase());
	}
	id
}

#[cfg(test)]
mod health_report_tests {
	use super::*;
	use crate::config::Config;
	use crate::healthcheck::{CheckResult, HealthReport as CoreReport};
	use std::time::Duration;

	fn report(checks: Vec<CheckResult>) -> CoreReport {
		CoreReport {
			all_fatal_passed: checks.iter().all(|check| check.outcome != CheckOutcome::Failed),
			checks,
			supported_codecs: 0,
			hdr_supported: false,
			dma_buf_supported: false,
			gpu_name: String::new(),
			gpu: Default::default(),
			duration: Duration::ZERO,
		}
	}

	fn check(name: &'static str, outcome: CheckOutcome, message: &str) -> CheckResult {
		CheckResult {
			name: std::borrow::Cow::Borrowed(name),
			outcome,
			message: message.into(),
			duration_ms: 1,
		}
	}

	/// The command line prints a check's remedy indented below its finding;
	/// the web interface receives the two separately.
	#[test]
	fn failed_checks_separate_the_finding_from_the_remedy() {
		let dto = health_report(
			&report(vec![
				check(
					"Render access",
					CheckOutcome::Failed,
					"  Cannot open /dev/dri/renderD128: Permission denied\n  The node is owned by group 'render'.\n  \
					 Add your user to this group: `sudo usermod -aG render $USER`",
				),
				check("kcmp(2)", CheckOutcome::Passed, "Available"),
				check(
					"Sleep inhibit",
					CheckOutcome::Warning,
					"  logind returned no file descriptor.",
				),
			]),
			true,
		);
		assert!(!dto.all_fatal_passed && dto.rechecked && dto.checked_at_ms.is_some());
		let access = &dto.checks[0];
		assert_eq!(access.id.as_deref(), Some("render_access"));
		assert_eq!(access.message, "Cannot open /dev/dri/renderD128: Permission denied");
		assert_eq!(
			access.hint.as_deref(),
			Some("The node is owned by group 'render'.\nAdd your user to this group: `sudo usermod -aG render $USER`")
		);
		assert!(access.fatal);
		assert_eq!(dto.checks[1].id.as_deref(), Some("kcmp"));
		assert_eq!((dto.checks[1].hint.as_ref(), dto.checks[1].fatal), (None, false));
		assert_eq!(dto.checks[2].message, "logind returned no file descriptor.");
		assert_eq!(dto.checks[2].hint, None);
	}

	/// A re-run while a session streams never probes the GPU or binds the
	/// stream ports: it repeats the previous GPU results and reports the
	/// ports as the server's own.
	#[test]
	fn a_recheck_during_a_session_reuses_gpu_results_and_skips_port_binding() {
		let mut previous = report(vec![
			check("Vulkan", CheckOutcome::Passed, "Test GPU, Vulkan 1.4"),
			check("Codecs", CheckOutcome::Passed, "H.264 4:2:0 8-bit"),
			check("uinput", CheckOutcome::Warning, "  stale"),
		]);
		previous.supported_codecs = crate::healthcheck::CODEC_H264;
		let config = Config::default();
		let recheck = healthcheck::recheck_in_server(&config, Some(&previous), true);
		assert_eq!(recheck.supported_codecs, crate::healthcheck::CODEC_H264);
		let names: Vec<_> = recheck.checks.iter().map(|check| check.name.as_ref()).collect();
		assert_eq!(&names[..2], ["Vulkan", "Codecs"], "GPU results first, others re-run");
		assert!(recheck.checks[0].message.contains("do not run while a session streams"));
		let ports = recheck.checks.iter().find(|check| check.name == "Ports").unwrap();
		assert_eq!(ports.outcome, CheckOutcome::Passed, "{}", ports.message);
		assert!(ports.message.contains("in use by the session"), "{}", ports.message);
		// Without a previous report the GPU is not probed either.
		let recheck = healthcheck::recheck_in_server(&config, None, true);
		assert_eq!(recheck.checks[0].name, "GPU");
		assert_eq!(recheck.checks[0].outcome, CheckOutcome::Warning);
	}
}
