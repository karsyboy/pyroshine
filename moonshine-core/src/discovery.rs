use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;

use mdns_sd::{IfKind, IfPredicate, ServiceDaemon, ServiceInfo};

const SERVICE_TYPE: &str = "_nvstream._tcp.local.";

/// Advertises the Moonshine service over mDNS until dropped.
///
/// This embeds its own responder (no avahi-daemon required). It coexists with a
/// running avahi-daemon: both bind UDP 5353 with SO_REUSEPORT, and we advertise a
/// hostname distinct from the machine's `<hostname>.local` so avahi never sees
/// conflicting unique records (which would trigger its conflict resolution and a
/// `<hostname>-2.local` rename).
pub struct MdnsDiscovery {
	daemon: Option<ServiceDaemon>,
	fullname: String,
}

impl MdnsDiscovery {
	/// Start advertising. Errors are logged and otherwise ignored, as discovery is
	/// not critical: clients can still add the host manually.
	pub fn spawn(address: &str, port: u16, name: &str) -> Self {
		match register(address, port, name) {
			Ok((daemon, fullname)) => Self {
				daemon: Some(daemon),
				fullname,
			},
			Err(e) => {
				tracing::error!("Failed to advertise Moonshine service: {e}");
				Self {
					daemon: None,
					fullname: String::new(),
				}
			},
		}
	}
}

fn register(address: &str, port: u16, name: &str) -> Result<(ServiceDaemon, String), mdns_sd::Error> {
	let daemon = ServiceDaemon::new()?;

	let machine_name = gethostname::gethostname();
	let machine_name = machine_name.to_string_lossy();
	let machine_name = machine_name.split('.').next().unwrap_or("host");
	let hostname = format!("{machine_name}-moonshine.local.");

	let mode = advertise_mode(address);
	let mut service = match mode {
		Advertise::Fixed(ip) => ServiceInfo::new(
			SERVICE_TYPE,
			name,
			&hostname,
			ip,
			port,
			HashMap::<String, String>::new(),
		)?,
		_ => ServiceInfo::new(
			SERVICE_TYPE,
			name,
			&hostname,
			"",
			port,
			HashMap::<String, String>::new(),
		)?
		.enable_addr_auto(),
	};

	match mode {
		Advertise::All => service.set_interfaces(auto_service_interfaces(true)),
		Advertise::Ipv4Only => service.set_interfaces(auto_service_interfaces(false)),
		Advertise::Fixed(_) => {},
	}

	let fullname = service.get_fullname().to_string();
	daemon.register(service)?;
	tracing::debug!("Advertising service '{fullname}' with hostname '{hostname}'.");

	Ok((daemon, fullname))
}

/// The interfaces to advertise on. The daemon asks again whenever an address
/// appears, so a network that comes up after the service (at boot, or a VPN or
/// Wi-Fi later) is advertised too.
fn auto_service_interfaces(include_ipv6: bool) -> Vec<IfKind> {
	vec![IfKind::Predicate(IfPredicate::new(move |interface| {
		let address = interface.ip();
		!address.is_loopback()
			&& (include_ipv6 || address.is_ipv4())
			&& !is_internal_bridge(Path::new("/sys/class/net"), &interface.name)
	}))]
}

/// Whether `name` is a bridge that only connects containers or virtual
/// machines on this host (Docker, Podman, libvirt), not one that contains a
/// network adapter. No other device can reach its address. A client on this
/// host can, but Docker's masquerading rewrites the source of its packets, so
/// it launches a session and then never gets the stream's UDP replies.
fn is_internal_bridge(interfaces: &Path, name: &str) -> bool {
	interfaces.join(name).join("bridge").exists() && !reaches_adapter(interfaces, name, 0)
}

/// Whether `name` is a network adapter or is built on one (`lower_*` links:
/// bridge ports, bonds and VLANs).
fn reaches_adapter(interfaces: &Path, name: &str, depth: usize) -> bool {
	/// Deeper than any real stacking; the kernel's own limit is 8.
	const MAX_DEPTH: usize = 8;
	let interface = interfaces.join(name);
	if interface.join("device").exists() {
		return true;
	}
	if depth == MAX_DEPTH {
		return false;
	}
	let Ok(entries) = std::fs::read_dir(interface) else {
		return false;
	};
	entries.flatten().any(|entry| {
		entry
			.file_name()
			.to_str()
			.and_then(|entry| entry.strip_prefix("lower_"))
			.is_some_and(|lower| reaches_adapter(interfaces, lower, depth + 1))
	})
}

impl Drop for MdnsDiscovery {
	fn drop(&mut self) {
		if let Some(daemon) = self.daemon.take() {
			// Unregister first so goodbye packets are sent, then stop the daemon thread.
			if let Ok(receiver) = daemon.unregister(&self.fullname) {
				let _ = receiver.recv_timeout(std::time::Duration::from_secs(2));
			}
			let _ = daemon.shutdown();
		}
	}
}

/// Which addresses to advertise over mDNS, derived from the configured bind address.
#[derive(Debug, PartialEq)]
enum Advertise {
	/// Advertise all host addresses (IPv4 and IPv6), tracking changes.
	All,
	/// Advertise all host IPv4 addresses, tracking changes.
	Ipv4Only,
	/// Advertise exactly this address.
	Fixed(IpAddr),
}

fn advertise_mode(address: &str) -> Advertise {
	match address.parse::<IpAddr>() {
		Ok(ip) if ip.is_unspecified() => {
			if ip.is_ipv4() {
				Advertise::Ipv4Only
			} else {
				Advertise::All
			}
		},
		Ok(ip) => Advertise::Fixed(ip),
		// The configured address is a hostname; we can't tell which addresses it
		// resolves to, so advertise everything.
		Err(_) => Advertise::All,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unspecified_ipv6_advertises_all() {
		assert_eq!(advertise_mode("::"), Advertise::All);
	}

	#[test]
	fn unspecified_ipv4_advertises_ipv4_only() {
		assert_eq!(advertise_mode("0.0.0.0"), Advertise::Ipv4Only);
	}

	#[test]
	fn specific_ipv4_is_fixed() {
		assert_eq!(
			advertise_mode("192.168.1.5"),
			Advertise::Fixed("192.168.1.5".parse().unwrap())
		);
	}

	#[test]
	fn specific_ipv6_is_fixed() {
		assert_eq!(
			advertise_mode("fd12:3456::1"),
			Advertise::Fixed("fd12:3456::1".parse().unwrap())
		);
	}

	#[test]
	fn hostname_falls_back_to_all() {
		assert_eq!(advertise_mode("localhost"), Advertise::All);
	}

	#[test]
	fn only_bridges_without_a_network_adapter_are_internal() {
		let directory = tempfile::tempdir().unwrap();
		let interfaces = directory.path();
		for path in [
			"eno1/device",
			"tailscale0",
			"docker0/bridge",
			"veth1",
			"br-dev/bridge",
			"br-dev/lower_veth1",
			"br0/bridge",
			"br0/lower_veth1",
			"br0/lower_eno1",
			"bond0/lower_eno1",
			"bond0.10/lower_bond0",
			"br10/bridge",
			"br10/lower_bond0.10",
		] {
			std::fs::create_dir_all(interfaces.join(path)).unwrap();
		}
		for internal in ["docker0", "br-dev"] {
			assert!(is_internal_bridge(interfaces, internal), "{internal}");
		}
		for reachable in ["eno1", "tailscale0", "veth1", "br0", "bond0.10", "br10", "gone"] {
			assert!(!is_internal_bridge(interfaces, reachable), "{reachable}");
		}
	}
}
