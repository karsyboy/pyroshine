//! `GET wake` in the native API: the network adapters through which a magic packet
//! can wake this PC, and how the PC sleeps. It only reads; nothing here changes a
//! setting or puts the PC to sleep.
//!
//! Only root can read an adapter's wake-on-LAN mode. While it is on, its driver
//! also marks the device as one that may wake the PC, which everyone can read.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use hyper::StatusCode;
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use serde::Serialize;
use serde_json::{Value, json};

use super::native_api::{Answer, Refusal, hash};
use super::responses::json_response;

const NET: &str = "/sys/class/net";
const POWER: &str = "/sys/power";
/// `ARPHRD_ETHER`, which Wi-Fi adapters have too.
const ETHERNET: &str = "1";
/// `NET_ADDR_PERM`: the address is the adapter's own.
const OWN_ADDRESS: &str = "0";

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
	let local = local.map(|local| local.to_canonical());
	let read = tokio::task::spawn_blocking(move || {
		let interfaces = NetworkInterface::show()?;
		let targets = targets(Path::new(NET), &interfaces, local);
		let power = |file| read(&Path::new(POWER).join(file));
		Ok::<_, network_interface::Error>(report(&targets, &power("state"), &power("mem_sleep")))
	});
	let report = match read.await {
		Ok(Ok(report)) => Ok(report),
		Ok(Err(error)) => Err(error.to_string()),
		Err(error) => Err(error.to_string()),
	};
	// Adapters without their addresses would make the client forget the ones it knows.
	let report = report.map_err(|error| {
		tracing::warn!(%error, "Cannot read the network adapters");
		Refusal::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The network adapters could not be read.",
		)
	})?;
	Ok(json_response(StatusCode::OK, &report))
}

/// `states` are the kernel's ways to sleep, `suspend` its kinds of suspend with the
/// one in use in brackets.
fn report(targets: &[Target], states: &str, suspend: &str) -> Value {
	let has = |state| states.split_whitespace().any(|word| word == state);
	let suspends = |kind| has("mem") && suspend.split_whitespace().any(|word| word == kind);
	let primary = targets
		.iter()
		.find(|target| target.route)
		.or_else(|| targets.iter().find(|target| target.connected))
		.map(|target| &target.mac);
	let mut answer = json!({
		"primary": primary,
		"targets": targets,
		"system": {
			"sleep": if suspends("[deep]") { "s3" } else { "none" },
			"modern_standby": suspends("[s2idle]"),
			"hibernate": has("disk"),
			"fast_startup": "off",
			"shutdown_wake": "firmware_unknown",
		},
		// The desktop puts the PC to sleep, not this host.
		"idle_sleep": { "state": "off", "minutes": 0, "reason": null },
	});
	answer["revision"] = (hash(&answer.to_string()) >> 16).into();
	answer
}

/// The physical adapters in `net`, wired ones first.
fn targets(net: &Path, interfaces: &[NetworkInterface], local: Option<IpAddr>) -> Vec<Target> {
	let Ok(adapters) = std::fs::read_dir(net) else {
		return Vec::new();
	};
	let mut names: Vec<String> = adapters
		.flatten()
		.filter_map(|adapter| adapter.file_name().into_string().ok())
		.collect();
	names.sort();
	let mut targets: Vec<Target> = names
		.iter()
		.filter_map(|name| target(net, name, interfaces, local))
		.collect();
	targets.sort_by_key(|target| target.kind == "wifi");
	targets
}

fn target(net: &Path, name: &str, interfaces: &[NetworkInterface], local: Option<IpAddr>) -> Option<Target> {
	let adapter = net.join(name);
	// Bridges, VPNs, containers and other virtual adapters have no device.
	if !adapter.join("device").exists() || read(&adapter.join("type")) != ETHERNET {
		return None;
	}
	let connected = read(&adapter.join("operstate")) == "up";
	// NetworkManager gives Wi-Fi without a connection another random address every
	// few minutes. Once connected, the address in use is the one that wakes it.
	if !connected && read(&adapter.join("addr_assign_type")) != OWN_ADDRESS {
		return None;
	}
	let wifi = match device_type(&read(&adapter.join("uevent"))) {
		None => false,
		Some("wlan") => true,
		// Bluetooth and mobile broadband.
		Some(_) => return None,
	};
	let (check, state) = match (read(&adapter.join("device/power/wakeup")).as_str(), wifi) {
		("enabled", false) => ("ok", "ready"),
		// It depends on the access point.
		("enabled", true) => ("ok", "experimental"),
		("disabled", _) => ("error", "needs_setup"),
		_ => ("unknown", "unknown"),
	};
	let addresses = addresses(net, name, interfaces);
	let mut broadcasts: Vec<Ipv4Addr> = addresses.iter().filter_map(broadcast).collect();
	broadcasts.sort();
	broadcasts.dedup();
	Some(Target {
		mac: read(&adapter.join("address")),
		kind: if wifi { "wifi" } else { "ethernet" },
		connected,
		route: local.is_some_and(|local| addresses.iter().any(|address| address.ip() == local)),
		broadcasts,
		state,
		checks: [Check {
			id: "wake_enabled",
			state: check,
		}],
	})
}

fn device_type(uevent: &str) -> Option<&str> {
	uevent.lines().find_map(|line| line.strip_prefix("DEVTYPE="))
}

/// The addresses of an adapter. One in a bridge or a bond has none itself.
fn addresses(net: &Path, name: &str, interfaces: &[NetworkInterface]) -> Vec<Addr> {
	/// A bond in a bridge.
	const DEPTH: usize = 2;
	let master = |name: &String| {
		let master = std::fs::read_link(net.join(name).join("master")).ok()?;
		master.file_name()?.to_str().map(str::to_owned)
	};
	let names: Vec<String> = std::iter::successors(Some(name.to_owned()), master)
		.take(1 + DEPTH)
		.collect();
	interfaces
		.iter()
		// An address with a label is listed as `eth0:label`.
		.filter(|interface| {
			let name = interface.name.split(':').next().unwrap_or_default();
			names.iter().any(|known| known == name)
		})
		.flat_map(|interface| interface.addr.iter().copied())
		.collect()
}

/// Of the network, because an address may be set up without one. A network of one
/// or two addresses has none.
fn broadcast(address: &Addr) -> Option<Ipv4Addr> {
	let Addr::V4(address) = address else {
		return None;
	};
	let hosts = !address.netmask?.to_bits();
	(hosts > 1).then(|| Ipv4Addr::from_bits(address.ip.to_bits() | hosts))
}

fn read(path: &Path) -> String {
	std::fs::read_to_string(path).unwrap_or_default().trim().to_owned()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A `/sys/class/net` with these files.
	fn adapters(files: &[(&str, &str)]) -> tempfile::TempDir {
		let net = tempfile::tempdir().unwrap();
		for (file, text) in files {
			let path = net.path().join(file);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, format!("{text}\n")).unwrap();
		}
		net
	}

	fn v4(name: &str, address: &str, netmask: &str) -> NetworkInterface {
		NetworkInterface::new_afinet(name, address.parse().unwrap(), netmask.parse().ok(), None, 1, false)
	}

	fn ip(address: &str) -> Option<IpAddr> {
		Some(address.parse().unwrap())
	}

	#[test]
	fn physical_adapters_are_targets() {
		let net = adapters(&[
			("eno1/type", "1"),
			("eno1/address", "aa:bb:cc:dd:ee:01"),
			("eno1/operstate", "up"),
			("eno1/uevent", "INTERFACE=eno1\nIFINDEX=2"),
			("eno1/device/power/wakeup", "enabled"),
			// Sorts before the wired one.
			("ath0/type", "1"),
			("ath0/address", "aa:bb:cc:dd:ee:02"),
			("ath0/operstate", "down"),
			("ath0/addr_assign_type", "0"),
			("ath0/uevent", "DEVTYPE=wlan\nINTERFACE=ath0"),
			("ath0/device/power/wakeup", "disabled"),
			// A USB adapter's own device does not say.
			("enx0/type", "1"),
			("enx0/address", "aa:bb:cc:dd:ee:03"),
			("enx0/operstate", "up"),
			("enx0/device/x", ""),
			// Not connected, with a random address.
			("wlan1/type", "1"),
			("wlan1/address", "aa:bb:cc:dd:ee:04"),
			("wlan1/operstate", "down"),
			("wlan1/addr_assign_type", "3"),
			("wlan1/uevent", "DEVTYPE=wlan"),
			("wlan1/device/x", ""),
			// Not physical, not for a cable, not Ethernet.
			("docker0/type", "1"),
			("docker0/uevent", "DEVTYPE=bridge"),
			("bnep0/type", "1"),
			("bnep0/uevent", "DEVTYPE=bluetooth"),
			("bnep0/device/x", ""),
			("tailscale0/type", "65534"),
			("ib0/type", "32"),
			("ib0/device/x", ""),
		]);
		let interfaces = [
			v4("eno1", "192.168.1.5", "255.255.255.0"),
			v4("eno1:0", "192.168.1.6", "255.255.255.0"),
			v4("eno1", "10.1.2.3", "255.255.0.0"),
			v4("eno1", "198.51.100.1", "255.255.255.255"),
			v4("tailscale0", "100.64.0.1", "255.255.255.255"),
			NetworkInterface::new_afinet6("eno1", "fd00::5".parse().unwrap(), None, None, 1, false),
		];
		let found = targets(net.path(), &interfaces, ip("192.168.1.6"));
		let [wired, usb, wifi] = &found[..] else {
			panic!("{found:?}");
		};
		assert_eq!((wired.mac.as_str(), wired.kind), ("aa:bb:cc:dd:ee:01", "ethernet"));
		assert_eq!(wired.state, "ready");
		assert!(wired.connected && wired.route);
		assert_eq!(
			wired.broadcasts,
			[Ipv4Addr::new(10, 1, 255, 255), Ipv4Addr::new(192, 168, 1, 255)]
		);
		assert_eq!((usb.state, usb.checks[0].state), ("unknown", "unknown"));
		assert_eq!((wifi.kind, wifi.state), ("wifi", "needs_setup"));
		assert!(!wifi.connected && !wifi.route && wifi.broadcasts.is_empty());

		assert!(targets(net.path(), &interfaces, ip("fd00::5"))[0].route);
		// Through a VPN no adapter is the route, and the connected one is the primary.
		let found = targets(net.path(), &interfaces, ip("100.64.0.1"));
		assert!(found.iter().all(|target| !target.route));
		assert_eq!(report(&found, "", "")["primary"], "aa:bb:cc:dd:ee:01");
	}

	#[test]
	fn an_adapter_in_a_bridge_has_the_addresses_of_the_bridge() {
		let net = adapters(&[
			("eno1/type", "1"),
			("eno1/operstate", "up"),
			("eno1/addr_assign_type", "3"),
			("eno1/device/power/wakeup", "enabled"),
			("bond0/type", "1"),
			("br0/type", "1"),
		]);
		std::os::unix::fs::symlink("../bond0", net.path().join("eno1/master")).unwrap();
		std::os::unix::fs::symlink("../br0", net.path().join("bond0/master")).unwrap();
		let interfaces = [v4("br0", "192.168.1.5", "255.255.255.0")];
		let found = targets(net.path(), &interfaces, ip("192.168.1.5"));
		assert_eq!(found.len(), 1);
		assert!(found[0].route);
		assert_eq!(found[0].broadcasts, [Ipv4Addr::new(192, 168, 1, 255)]);
	}

	#[test]
	fn the_kind_of_sleep_is_the_one_in_use() {
		for (states, suspend, sleep, standby, hibernate) in [
			("freeze mem disk", "s2idle [deep]", "s3", false, true),
			("freeze mem", "[s2idle] deep", "none", true, false),
			("freeze mem", "[s2idle]", "none", true, false),
			("freeze", "[s2idle]", "none", false, false),
			("", "", "none", false, false),
		] {
			let answer = report(&[], states, suspend);
			assert_eq!(answer["primary"], Value::Null);
			let system = &answer["system"];
			assert_eq!(
				(&system["sleep"], &system["modern_standby"], &system["hibernate"]),
				(&json!(sleep), &json!(standby), &json!(hibernate)),
				"{states} {suspend}"
			);
		}
	}
}
