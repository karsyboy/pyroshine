//! The startup probes of the host and its GPU.
//!
//! They run in a short-lived child process, so the EGL, Gallium and unused
//! Vulkan drivers they load do not stay mapped in the daemon. A child that
//! cannot run falls back to probing in this process.

use std::path::{Path, PathBuf};

use moonshine_core::config::{Config, HostCapabilities};
use moonshine_core::healthcheck::{self, Capabilities, HealthReport};

use crate::daemon::StartupError;

/// Probe the host. Without `--no-health-check` this is the full health check,
/// and a failed required check is an error.
pub async fn host(
	config: &Config,
	health_check: bool,
) -> Result<(HostCapabilities, Option<HealthReport>), StartupError> {
	if !health_check {
		tracing::info!("Health checks disabled (--no-health-check); probing GPU capabilities only.");
		// Every Game Mode application runs in a sandbox, so this check stays.
		tokio::task::spawn_blocking(moonshine_core::sandbox::check)
			.await?
			.map_err(StartupError::Sandbox)?;
		let capabilities: Capabilities = isolated_or_here(config, true, healthcheck::probe_capabilities).await?;
		let host = HostCapabilities {
			supported_codecs: capabilities.supported_codecs,
			hdr: capabilities.hdr_supported,
			dma_buf: capabilities.dma_buf_supported,
			encoder_table: capabilities.gpu.encoder_table(),
			gpu_name: capabilities.gpu_name,
		};
		return Ok((host, None));
	}

	tracing::debug!("Running health checks...");
	let report: HealthReport = isolated_or_here(config, false, healthcheck::run_healthcheck).await?;
	healthcheck::log_health_report(&report);
	if !report.all_fatal_passed {
		return Err(StartupError::HealthCheck);
	}
	let host = HostCapabilities {
		supported_codecs: report.supported_codecs,
		hdr: report.hdr_supported,
		dma_buf: report.dma_buf_supported,
		encoder_table: report.gpu.encoder_table(),
		gpu_name: report.gpu_name.clone(),
	};
	Ok((host, Some(report)))
}

async fn isolated_or_here<T>(
	config: &Config,
	capabilities_only: bool,
	probe: fn(Option<&Config>) -> T,
) -> Result<T, StartupError>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	match run_isolated(config, capabilities_only).await {
		Ok(result) => Ok(result),
		Err(error) => {
			tracing::warn!(%error, "Isolated host probe failed; probing in-process");
			let config = config.clone();
			Ok(tokio::task::spawn_blocking(move || probe(Some(&config))).await?)
		},
	}
}

/// The child side: the parent's loaded configuration arrives on stdin and the
/// result goes to `output`, since logging uses stdout.
pub async fn run_child(capabilities_only: bool, output: &Path) -> Result<(), String> {
	let config: Config = serde_json::from_reader(std::io::stdin())
		.map_err(|e| format!("Failed to read probe configuration snapshot: {e}"))?;
	let json = tokio::task::spawn_blocking(move || {
		if capabilities_only {
			serde_json::to_vec(&healthcheck::probe_capabilities(Some(&config)))
		} else {
			serde_json::to_vec(&healthcheck::run_healthcheck(Some(&config)))
		}
	})
	.await
	.map_err(|e| format!("Failed to run isolated probe task: {e}"))?
	.map_err(|e| format!("Failed to serialize probe result: {e}"))?;
	std::fs::write(output, json).map_err(|e| format!("Failed to write probe output: {e}"))
}

/// A new private (0600) file for the probe child's result, removed on drop.
struct TempProbeFile(PathBuf);

impl TempProbeFile {
	fn create() -> std::io::Result<Self> {
		use std::os::unix::fs::OpenOptionsExt;
		// Not in `/tmp`, which applications outside of consoles share: one could put a link there.
		let dir = std::env::var_os("XDG_RUNTIME_DIR")
			.map(PathBuf::from)
			.filter(|dir| dir.is_absolute() && dir.is_dir())
			.unwrap_or_else(std::env::temp_dir);
		let pid = std::process::id();
		for attempt in 0u32..32 {
			let path = dir.join(format!("moonshine-probe-{pid}-{attempt}.json"));
			match std::fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.mode(0o600)
				.open(&path)
			{
				Ok(_) => return Ok(Self(path)),
				Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
				Err(e) => return Err(e),
			}
		}
		Err(std::io::Error::new(
			std::io::ErrorKind::AlreadyExists,
			"could not create unique probe output file",
		))
	}
}

impl Drop for TempProbeFile {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.0);
	}
}

/// Run the probe subcommand of this executable and read its result.
async fn run_isolated<T: serde::de::DeserializeOwned>(config: &Config, capabilities_only: bool) -> Result<T, String> {
	use tokio::io::AsyncWriteExt;

	let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
	let output = TempProbeFile::create().map_err(|e| format!("temp probe file failed: {e}"))?;
	let config_json = serde_json::to_vec(config).map_err(|e| format!("failed to serialize probe config: {e}"))?;
	let mut cmd = tokio::process::Command::new(exe);
	cmd.arg("probe")
		.arg("--output")
		.arg(&output.0)
		.stdin(std::process::Stdio::piped())
		.kill_on_drop(true);
	if capabilities_only {
		cmd.arg("--capabilities-only");
	}
	let mut child = cmd.spawn().map_err(|e| format!("failed to spawn probe child: {e}"))?;
	if let Some(mut stdin) = child.stdin.take() {
		stdin
			.write_all(&config_json)
			.await
			.map_err(|e| format!("failed to write probe config: {e}"))?;
		stdin
			.shutdown()
			.await
			.map_err(|e| format!("failed to close probe stdin: {e}"))?;
	}
	let status = child
		.wait()
		.await
		.map_err(|e| format!("failed to wait on probe child: {e}"))?;
	if !status.success() {
		return Err(format!("probe child exited with {status}"));
	}
	let bytes = tokio::fs::read(&output.0)
		.await
		.map_err(|e| format!("failed to read probe output: {e}"))?;
	serde_json::from_slice(&bytes).map_err(|e| format!("failed to parse probe output: {e}"))
}
