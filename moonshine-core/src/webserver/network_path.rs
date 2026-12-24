//! `GET /api/network-path`: whether a client reaches this host directly or
//! through a relay, which costs latency.
//!
//! Only Tailscale can tell, for the devices of its network. For any other address
//! the answer is `unknown`: a direct path is not claimed where nothing says so.
//! Tailscale is only asked for its state; nothing of its answer but the kind of
//! path is passed on.

use std::collections::HashMap;
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

pub(super) const PATH: &str = "/api/network-path";
/// `NetworkPathVersion` in `/serverinfo`, and of the answer.
pub(super) const VERSION: u32 = 1;
/// How long Tailscale may take. The client waits for four seconds.
const TIMEOUT: Duration = Duration::from_secs(2);
/// However many clients ask, Tailscale is asked once in this time.
const FRESH: Duration = Duration::from_secs(5);
/// It writes about a kilobyte for each device that is active.
const MAX_STATUS: u64 = 1024 * 1024;

/// The kind of path to each Tailscale device in use.
type Paths = HashMap<IpAddr, &'static str>;

/// Asks Tailscale; clones share its last answer.
#[derive(Clone)]
pub(super) struct NetworkPaths {
	/// The program and its first arguments.
	command: Arc<[String]>,
	known: Arc<Mutex<Option<(Instant, Paths)>>>,
}

impl Default for NetworkPaths {
	fn default() -> Self {
		Self::asking(["tailscale".into()])
	}
}

impl NetworkPaths {
	fn asking(command: impl Into<Arc<[String]>>) -> Self {
		Self {
			command: command.into(),
			known: Default::default(),
		}
	}

	/// Rubylight's name for the path to the client at `peer`.
	pub(super) async fn kind(&self, peer: IpAddr) -> &'static str {
		// An IPv4 client of a listener for both.
		let peer = peer.to_canonical();
		if !is_tailscale(peer) {
			return "unknown";
		}
		// Clients that ask meanwhile wait for the same answer.
		let mut known = self.known.lock().await;
		if known.as_ref().is_none_or(|(asked, _)| asked.elapsed() >= FRESH) {
			// Noted first: a client that hangs up now must not make the next one ask at once.
			let (_, paths) = known.insert((Instant::now(), Paths::new()));
			*paths = self.ask().await.unwrap_or_default();
		}
		known
			.as_ref()
			.and_then(|(_, paths)| paths.get(&peer).copied())
			.unwrap_or("unknown")
	}

	async fn ask(&self) -> Option<Paths> {
		let answer = async {
			let mut tailscale = tokio::process::Command::new(&self.command[0])
				.args(&self.command[1..])
				.args(["status", "--json", "--active"])
				.stdin(Stdio::null())
				.stdout(Stdio::piped())
				.stderr(Stdio::null())
				// Also when it takes too long or the client hangs up.
				.kill_on_drop(true)
				.spawn()?;
			let mut status = Vec::new();
			if let Some(output) = tailscale.stdout.take() {
				output.take(MAX_STATUS + 1).read_to_end(&mut status).await?;
			}
			if status.len() as u64 > MAX_STATUS {
				return Err(std::io::ErrorKind::FileTooLarge.into());
			}
			tailscale.wait().await?;
			Ok(serde_json::from_slice(&status)?)
		};
		match tokio::time::timeout(TIMEOUT, answer).await {
			Ok(Ok(status)) => Some(paths(&status)),
			Ok(Err::<_, std::io::Error>(error)) => {
				tracing::debug!(%error, "Tailscale does not tell its paths");
				None
			},
			Err(_) => {
				tracing::debug!("Tailscale did not answer in time");
				None
			},
		}
	}
}

/// Whether an address is one of Tailscale's: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
fn is_tailscale(address: IpAddr) -> bool {
	match address {
		IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
		IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
	}
}

/// The paths in the output of `tailscale status --json`.
fn paths(status: &Value) -> Paths {
	let mut paths = Paths::new();
	for peer in status["Peer"].as_object().into_iter().flat_map(|peers| peers.values()) {
		let set = |field: &str| peer[field].as_str().is_some_and(|value| !value.is_empty());
		let kind = if peer["Active"] != true {
			// What it says then is about an earlier connection.
			continue;
		} else if set("PeerRelay") {
			"peer_relay"
		} else if set("CurAddr") {
			"direct"
		} else if set("Relay") {
			// Names the device's home relay also while another path is in use.
			"relay"
		} else {
			continue;
		};
		let addresses = peer["TailscaleIPs"].as_array().into_iter().flatten();
		paths.extend(
			addresses
				.filter_map(|address| address.as_str()?.parse::<IpAddr>().ok())
				.map(|address| (address, kind)),
		);
	}
	paths
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use serde_json::json;

	use super::*;

	const DIRECT: &str = r#"{"Peer":{"a":{"TailscaleIPs":["100.64.0.1"],"Active":true,"CurAddr":"192.0.2.1:41641"}}}"#;

	fn ip(address: &str) -> IpAddr {
		address.parse().unwrap()
	}

	/// A `tailscale` that runs `script` and notes each time that it does.
	fn tailscale(directory: &Path, script: &str) -> NetworkPaths {
		let command = directory.join("tailscale");
		let asked = directory.join("asked");
		std::fs::write(&command, format!("echo \"$@\" >> '{}'\n{script}\n", asked.display())).unwrap();
		NetworkPaths::asking(["sh".into(), command.to_str().unwrap().into()])
	}

	fn asked(directory: &Path) -> usize {
		std::fs::read_to_string(directory.join("asked")).map_or(0, |asked| asked.lines().count())
	}

	#[test]
	fn tailscale_tells_the_path_of_its_peers() {
		let peer = |ip: &str, current: &str, peer_relay: &str, active: bool| {
			json!({
				"TailscaleIPs": [ip, "nonsense"], "CurAddr": current, "PeerRelay": peer_relay, "Relay": "ams",
				"Active": active,
			})
		};
		let status = json!({ "Peer": {
			"a": peer("100.64.0.1", "192.0.2.1:41641", "", true),
			"b": peer("fd7a:115c:a1e0::2", "", "192.0.2.7:7000:vni:3", true),
			"c": peer("100.64.0.3", "", "", true),
			"d": { "TailscaleIPs": ["100.64.0.4"], "CurAddr": "", "Relay": "", "Active": true },
			"e": peer("100.64.0.5", "192.0.2.1:41641", "", false),
			"f": 7,
		} });
		let found = paths(&status);
		assert_eq!(found[&ip("100.64.0.1")], "direct");
		assert_eq!(found[&ip("fd7a:115c:a1e0::2")], "peer_relay");
		assert_eq!(found[&ip("100.64.0.3")], "relay");
		assert_eq!(found.len(), 3, "{found:?}");
		for nonsense in [json!(null), json!([1]), json!({ "Peer": null }), json!({ "Peer": [1] })] {
			assert!(paths(&nonsense).is_empty());
		}
	}

	#[tokio::test]
	async fn other_networks_are_unknown_without_asking() {
		let directory = tempfile::tempdir().unwrap();
		let paths = tailscale(directory.path(), "");
		for other in [
			"192.168.1.2",
			"100.128.0.1",
			"100.63.0.1",
			"fd00::1",
			"::ffff:192.168.1.2",
		] {
			assert_eq!(paths.kind(ip(other)).await, "unknown", "{other}");
		}
		assert_eq!(asked(directory.path()), 0);
	}

	#[tokio::test]
	async fn clients_that_ask_together_share_one_answer() {
		let directory = tempfile::tempdir().unwrap();
		let paths = tailscale(directory.path(), &format!("sleep 0.1\necho '{DIRECT}'"));
		let (first, mapped, other) = tokio::join!(
			paths.kind(ip("100.64.0.1")),
			paths.kind(ip("::ffff:100.64.0.1")),
			paths.kind(ip("100.64.0.2"))
		);
		assert_eq!((first, mapped, other), ("direct", "direct", "unknown"));
		assert_eq!(asked(directory.path()), 1);
	}

	#[tokio::test]
	async fn a_client_that_hangs_up_does_not_make_the_next_one_ask() {
		let directory = tempfile::tempdir().unwrap();
		let paths = tailscale(directory.path(), "exec sleep 60");
		let hung_up = tokio::time::timeout(Duration::from_millis(300), paths.kind(ip("100.64.0.1"))).await;
		assert!(hung_up.is_err());
		assert_eq!(paths.kind(ip("100.64.0.1")).await, "unknown");
		assert!(asked(directory.path()) <= 1);
	}

	#[tokio::test]
	async fn a_tailscale_that_does_not_answer_well_is_unknown() {
		let missing = NetworkPaths::asking(["/nonexistent/tailscale".into()]);
		assert_eq!(missing.kind(ip("100.64.0.1")).await, "unknown");
		for script in ["exec sleep 60", "exit 1", "echo '{\"Peer\":'", "exec cat /dev/zero"] {
			let directory = tempfile::tempdir().unwrap();
			let started = Instant::now();
			let paths = tailscale(directory.path(), script);
			assert_eq!(paths.kind(ip("100.64.0.1")).await, "unknown", "{script}");
			assert!(started.elapsed() < TIMEOUT * 2, "{script}");
		}
	}
}
