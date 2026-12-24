//! `GET wake` in the native API: the network adapters through which a magic packet
//! can wake this PC, and how the PC sleeps.
//!
//! Only root can read an adapter's wake-on-LAN mode. While it is on, its driver
//! also marks the device as one that may wake the PC, which everyone can read.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use hyper::StatusCode;
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use serde::Serialize;
use serde_json::{Value, json};

use super::native_api::{Answer, Refusal};
use super::responses::json_response;

const NET: &str = "/sys/class/net";
const POWER: &str = "/sys/power";
/// `ARPHRD_ETHER`, which Wi-Fi adapters have too.
const ETHERNET: &str = "1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Target {
	mac: String,
	kind: &'static str,
	connected: bool,
	/// The client came in through this adapter.
	route: bool,
	/// The broadcast addresses of its IPv4 networks.
	broadcasts: Vec<Ipv4Addr>,
	state: &'static str,
	checks: [Check; 1],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Check {
	id: &'static str,
	state: &'static str,
}

/// The answer to a client that reached this host at `local`.
pub(super) async fn status(local: Option<IpAddr>) -> Answer {
	let read = tokio::task::spawn_blocking(move || {
		let interfaces = NetworkInterface::show().unwrap_or_default();
		let targets = targets(Path::new(NET), &interfaces, local.map(|local| local.to_canonical()));
		let power = |file| read(&Path::new(POWER).join(file));
		report(&targets, &power("state"), &power("mem_sleep"))
	});
	let report = read.await.map_err(|error| {
		tracing::error!(%error, "Cannot read the network adapters");
		Refusal::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The network adapters could not be read.",
		)
	})?;
	Ok(json_response(StatusCode::OK, &report))
}

/// `states` and `suspend` are the kernel's lists of sleep states and of the ways
/// to suspend.
fn report(targets: &[Target], states: &str, suspend: &str) -> Value {
	let has = |list: &str, name: &str| {
		list.split_whitespace()
			.any(|word| word.trim_matches(['[', ']']) == name)
	};
	let s3 = has(states, "mem") && has(suspend, "deep");
	let primary = targets
		.iter()
		.find(|target| target.route)
		.or_else(|| targets.iter().find(|target| target.connected))
		.map(|target| &target.mac);
	let mut answer = json!({
		"primary": primary,
		"targets": targets,
		"system": {
			"sleep": if s3 { "s3" } else { "none" },
			// The light sleep of a PC without S3.
			"modern_standby": !s3 && has(suspend, "s2idle"),
			"hibernate": has(states, "disk"),
			"fast_startup": "off",
			"shutdown_wake": "firmware_unknown",
		},
		// The desktop puts the PC to sleep, not this host.
		"idle_sleep": { "state": "off", "minutes": 0, "reason": null },
	});
	let mut hasher = DefaultHasher::new();
	answer.to_string().hash(&mut hasher);
	// JavaScript could not hold all 64 bits.
	answer["revision"] = (hasher.finish() >> 16).into();
	answer
}

/// The physical adapters in `net`, by name.
fn targets(net: &Path, interfaces: &[NetworkInterface], local: Option<IpAddr>) -> Vec<Target> {
	let Ok(adapters) = std::fs::read_dir(net) else {
		return Vec::new();
	};
	let mut names: Vec<String> = adapters
		.flatten()
		.filter_map(|adapter| adapter.file_name().into_string().ok())
		.collect();
	names.sort();
	names
		.iter()
		.filter_map(|name| target(&net.join(name), name, interfaces, local))
		.collect()
}

fn target(adapter: &Path, name: &str, interfaces: &[NetworkInterface], local: Option<IpAddr>) -> Option<Target> {
	// Virtual adapters have no device.
	if !adapter.join("device").exists() || read(&adapter.join("type")) != ETHERNET {
		return None;
	}
	let wifi = adapter.join("wireless").exists() || adapter.join("phy80211").exists();
	// The adapter's own address: a connection may use a random one.
	let mac = Some(read(&adapter.join("perm_address")))
		.filter(|mac| !mac.is_empty())
		.unwrap_or_else(|| read(&adapter.join("address")));
	let (check, state) = match (read(&adapter.join("device/power/wakeup")).as_str(), wifi) {
		("enabled", false) => ("ok", "ready"),
		("enabled", true) => ("ok", "experimental"),
		("disabled", _) => ("error", "needs_setup"),
		_ => ("unknown", "unknown"),
	};
	let addresses: Vec<Addr> = interfaces
		.iter()
		.filter(|interface| interface.name == name)
		.flat_map(|interface| interface.addr.iter().copied())
		.collect();
	Some(Target {
		mac,
		kind: if wifi { "wifi" } else { "ethernet" },
		connected: read(&adapter.join("operstate")) == "up",
		route: local.is_some_and(|local| addresses.iter().any(|address| address.ip() == local)),
		broadcasts: addresses
			.iter()
			.filter_map(|address| match address {
				Addr::V4(v4) => v4.broadcast,
				Addr::V6(_) => None,
			})
			.collect(),
		state,
		checks: [Check {
			id: "wake_enabled",
			state: check,
		}],
	})
}

fn read(path: &Path) -> String {
	std::fs::read_to_string(path).unwrap_or_default().trim().to_owned()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn adapter(net: &Path, name: &str, files: &[(&str, &str)]) {
		for (file, text) in files {
			let path = net.join(name).join(file);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, format!("{text}\n")).unwrap();
		}
	}

	#[test]
	fn physical_adapters_are_targets() {
		let directory = tempfile::tempdir().unwrap();
		let net = directory.path();
		adapter(
			net,
			"enp2s0",
			&[
				("type", "1"),
				("address", "aa:bb:cc:dd:ee:01"),
				("operstate", "up"),
				("device/power/wakeup", "enabled"),
			],
		);
		adapter(
			net,
			"wlan0",
			&[
				("type", "1"),
				("address", "aa:bb:cc:dd:ee:02"),
				("operstate", "down"),
				("wireless/x", ""),
				("device/power/wakeup", "disabled"),
			],
		);
		adapter(net, "tailscale0", &[("type", "65534"), ("address", "")]);
		adapter(net, "docker0", &[("type", "1"), ("address", "aa:bb:cc:dd:ee:03")]);
		let interfaces = [
			NetworkInterface::new_afinet(
				"enp2s0",
				"192.168.1.5".parse().unwrap(),
				None,
				"192.168.1.255".parse().ok(),
				2,
				false,
			),
			NetworkInterface::new_afinet("tailscale0", "100.64.0.1".parse().unwrap(), None, None, 3, false),
		];
		let found = targets(net, &interfaces, "192.168.1.5".parse().ok());
		assert_eq!(found.len(), 2);
		assert_eq!((found[0].kind, found[0].state), ("ethernet", "ready"));
		assert!(found[0].connected && found[0].route);
		assert_eq!(found[0].broadcasts, ["192.168.1.255".parse::<Ipv4Addr>().unwrap()]);
		assert_eq!((found[1].kind, found[1].state), ("wifi", "needs_setup"));
		assert!(!found[1].connected && !found[1].route);

		// Through a VPN no adapter is the route, and the connected one is the primary.
		let found = targets(net, &interfaces, "100.64.0.1".parse().ok());
		assert!(found.iter().all(|target| !target.route));
		let answer = report(&found, "freeze mem disk", "s2idle [deep]");
		assert_eq!(answer["primary"], "aa:bb:cc:dd:ee:01");
		let system = &answer["system"];
		assert_eq!(
			(&system["sleep"], &system["modern_standby"], &system["hibernate"]),
			(&json!("s3"), &json!(false), &json!(true))
		);
		assert!(answer["revision"].as_u64().unwrap() < 1 << 53);
	}

	#[test]
	fn a_pc_without_s3_has_only_a_light_sleep() {
		let answer = report(&[], "freeze mem", "[s2idle]");
		assert_eq!(answer["primary"], Value::Null);
		let system = &answer["system"];
		assert_eq!(
			(&system["sleep"], &system["modern_standby"], &system["hibernate"]),
			(&json!("none"), &json!(true), &json!(false))
		);
	}
}
