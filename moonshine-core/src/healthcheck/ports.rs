//! Whether the server's network ports are free.

use crate::config::Config;
use std::time::Instant;

use super::report::HealthReport;

// ---------------------------------------------------------------------------
// Ports
// ---------------------------------------------------------------------------

pub(super) fn check_ports(report: &mut HealthReport, config: &Config) {
	let start = Instant::now();

	let mut ports: Vec<(u16, &str, bool)> = vec![
		(config.webserver.port, "HTTP", true),
		(config.webserver.port_https, "HTTPS", true),
		(config.stream.port, "RTSP", true),
		(config.stream.video.port, "Video UDP", false),
		(config.stream.audio.port, "Audio UDP", false),
		(config.stream.control.port, "Control UDP", false),
	];
	if config.stream.audio.microphone {
		ports.push((config.stream.audio.microphone_port, "Microphone UDP", false));
	}

	let mut failed = Vec::new();
	let mut ok_list = Vec::new();

	for (port, name, is_tcp) in ports {
		let result = if is_tcp {
			std::net::TcpListener::bind((config.address.as_str(), port)).map(|_| ())
		} else {
			std::net::UdpSocket::bind((config.address.as_str(), port)).map(|_| ())
		};

		match result {
			Ok(_) => ok_list.push(format!("{name}({port})")),
			Err(e) => failed.push(format!("{name} port {port}: {e}")),
		}
	}

	report_ports(report, start, &failed, &ok_list);
}

fn report_ports(report: &mut HealthReport, start: Instant, failed: &[String], ok_list: &[String]) {
	if failed.is_empty() {
		report.add_passed("Ports", ok_list.join(", "), start.elapsed().as_millis() as u64);
	} else {
		let mut msg = format!("  Port conflicts detected: {}\n", failed.join("; "));
		msg.push_str(
			"  Another program (often another streaming server such as Sunshine) holds them.\n  \
			 Stop it, or change the ports in the configuration.\n",
		);
		msg.push_str(&format!("  Available ports: {}", ok_list.join(", ")));
		report.add_failed("Ports", msg, start.elapsed().as_millis() as u64);
	}
}

/// [`check_ports`] from inside the running server: its TCP listeners are
/// held by the server itself, and the UDP stream ports by a live session.
pub(super) fn check_ports_in_server(report: &mut HealthReport, config: &Config, session_active: bool) {
	let start = Instant::now();
	let mut failed = Vec::new();
	let mut ok_list = vec![format!(
		"HTTP({}), HTTPS({}), RTSP({}) served by Pyroshine",
		config.webserver.port, config.webserver.port_https, config.stream.port
	)];
	let mut udp = vec![
		(config.stream.video.port, "Video UDP"),
		(config.stream.audio.port, "Audio UDP"),
		(config.stream.control.port, "Control UDP"),
	];
	if config.stream.audio.microphone {
		udp.push((config.stream.audio.microphone_port, "Microphone UDP"));
	}
	if session_active {
		ok_list.push("UDP stream ports in use by the session".into());
	} else {
		for (port, name) in udp {
			match std::net::UdpSocket::bind((config.address.as_str(), port)) {
				Ok(_) => ok_list.push(format!("{name}({port})")),
				Err(e) => failed.push(format!("{name} port {port}: {e}")),
			}
		}
	}
	report_ports(report, start, &failed, &ok_list);
}
