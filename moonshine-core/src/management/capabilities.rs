//! What this server supports, for the management documents.

use super::telemetry::unix_millis;
use crate::config::Config;
use crate::healthcheck;
use moonshine_management::dto::{Capabilities, CodecCapability, Listeners, ServerInfo};
use std::time::SystemTime;

use super::ServerFacts;
use super::diagnostics::health_report;

pub(super) fn codec_capabilities(supported: u32) -> Vec<CodecCapability> {
	healthcheck::CODEC_PROFILES
		.iter()
		.filter(|(bit, _, _)| supported & bit != 0)
		.map(|(_, id, label)| CodecCapability {
			id: (*id).into(),
			label: (*label).into(),
		})
		.collect()
}

pub(super) fn server_info(facts: &ServerFacts, config: &Config) -> ServerInfo {
	ServerInfo {
		api_version: moonshine_management::API_VERSION,
		version: facts.version.clone(),
		name: config.name.clone(),
		pid: std::process::id(),
		started_at_ms: unix_millis(SystemTime::now()),
		config_path: facts.config_path.display().to_string(),
		capabilities: Capabilities {
			codecs: codec_capabilities(facts.host.supported_codecs),
			hdr_advertised: facts.hdr_advertised,
			dma_buf: facts.host.dma_buf,
			gpu: facts.host.gpu_name.clone(),
		},
		health: facts.health.as_ref().map(|report| health_report(report, false)),
		listeners: Listeners {
			address: config.address.clone(),
			http_port: config.webserver.port,
			https_port: config.webserver.port_https,
			rtsp_port: config.stream.port,
			video_port: config.stream.video.port,
			audio_port: config.stream.audio.port,
			control_port: config.stream.control.port,
		},
		pairing_enabled: config.webserver.enable_pairing,
	}
}
