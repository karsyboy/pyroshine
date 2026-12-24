//! `GET /api/network-path`: whether a client reaches this host directly or
//! through a relay, which costs latency.
//!
//! Only Tailscale can tell, for the devices of its network. For any other address
//! the answer is `unknown`: a direct path is not claimed where nothing says so.

use std::net::IpAddr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;

pub(super) const PATH: &str = "/api/network-path";
/// `NetworkPathVersion` in `/serverinfo`, and of the answer.
pub(super) const VERSION: u32 = 1;
/// How long Tailscale may take. The client waits for four seconds.
const TIMEOUT: Duration = Duration::from_secs(2);

/// The answer for the client at `peer`.
pub(super) async fn answer(peer: IpAddr) -> Value {
	// An IPv4 client of a listener for both.
	let peer = peer.to_canonical();
	let kind = match is_tailscale(peer) {
		true => tailscale_status().await.and_then(|status| kind(&status, peer)),
		false => None,
	};
	json!({ "version": VERSION, "kind": kind.unwrap_or("unknown") })
}

/// Whether an address is one of Tailscale's: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
fn is_tailscale(address: IpAddr) -> bool {
	match address {
		IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
		IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
	}
}

async fn tailscale_status() -> Option<Value> {
	/// However many clients ask, one process runs at a time.
	static RUNNING: Mutex<()> = Mutex::const_new(());
	let output = tokio::time::timeout(TIMEOUT, async {
		let _running = RUNNING.lock().await;
		tokio::process::Command::new("tailscale")
			.args(["status", "--json"])
			.stdin(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.kill_on_drop(true)
			.output()
			.await
	});
	match output.await {
		Ok(Ok(output)) => serde_json::from_slice(&output.stdout).ok(),
		Ok(Err(error)) => {
			tracing::debug!(%error, "Cannot run tailscale");
			None
		},
		Err(_) => {
			tracing::debug!("Tailscale did not answer in time");
			None
		},
	}
}

/// How the peer at `address` is reached, from `tailscale status --json`.
fn kind(status: &Value, address: IpAddr) -> Option<&'static str> {
	let set = |peer: &Value, field: &str| peer[field].as_str().is_some_and(|value| !value.is_empty());
	let peer = status["Peer"].as_object()?.values().find(|peer| {
		let addresses = peer["TailscaleIPs"].as_array().into_iter().flatten();
		addresses
			.filter_map(Value::as_str)
			.any(|text| text.parse() == Ok(address))
	})?;
	// `Relay` names the peer's home relay even while the path is direct.
	if set(peer, "CurAddr") {
		Some("direct")
	} else if set(peer, "PeerRelay") {
		Some("peer_relay")
	} else {
		set(peer, "Relay").then_some("relay")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tailscale_tells_the_path_of_its_peers() {
		let peer = |ip: &str, current: &str, peer_relay: &str| {
			json!({
				"TailscaleIPs": [ip, "fd7a:115c:a1e0::9"], "CurAddr": current, "PeerRelay": peer_relay, "Relay": "ams",
			})
		};
		let status = json!({ "Peer": {
			"a": peer("100.64.0.1", "192.0.2.1:41641", ""),
			"b": peer("100.64.0.2", "", "192.0.2.7:7000:vni:3"),
			"c": peer("100.64.0.3", "", ""),
			"d": { "TailscaleIPs": ["100.64.0.4"], "CurAddr": "", "Relay": "" },
		} });
		for (ip, expected) in [
			("100.64.0.1", Some("direct")),
			("100.64.0.2", Some("peer_relay")),
			("100.64.0.3", Some("relay")),
			("100.64.0.4", None),
			("100.64.0.5", None),
		] {
			assert_eq!(kind(&status, ip.parse().unwrap()), expected, "{ip}");
		}
		assert_eq!(kind(&json!({ "Peer": null }), "100.64.0.1".parse().unwrap()), None);
	}

	#[tokio::test]
	async fn other_networks_are_unknown() {
		for ip in [
			"192.168.1.2",
			"100.128.0.1",
			"100.63.0.1",
			"fd00::1",
			"::ffff:192.168.1.2",
		] {
			let ip: IpAddr = ip.parse().unwrap();
			assert!(!is_tailscale(ip.to_canonical()), "{ip}");
			assert_eq!(answer(ip).await["kind"], "unknown");
		}
		assert!(is_tailscale("100.127.0.1".parse().unwrap()));
		assert!(is_tailscale("fd7a:115c:a1e0:1::1".parse().unwrap()));
	}
}
