//! Sunshine-compatible network classification and stream encryption policy.
use std::net::{IpAddr, Ipv6Addr};

/// From the least to the most encryption.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EncryptionMode {
	Never,
	Opportunistic,
	Mandatory,
}

impl EncryptionMode {
	fn from_setting(value: u8) -> Self {
		match value {
			0 => Self::Never,
			1 => Self::Opportunistic,
			// Config::validate rejects other values; fail closed if constructed directly.
			_ => Self::Mandatory,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncryptionPolicy {
	lan: EncryptionMode,
	wan: EncryptionMode,
}

impl Default for EncryptionPolicy {
	fn default() -> Self {
		Self::new(0, 1)
	}
}

impl EncryptionPolicy {
	pub fn new(lan: u8, wan: u8) -> Self {
		Self {
			lan: EncryptionMode::from_setting(lan),
			wan: EncryptionMode::from_setting(wan),
		}
	}

	/// Called on launch/resume and RTSP handshakes, never per frame: an IPv6
	/// peer outside Sunshine's ranges costs one interface enumeration.
	pub fn mode_for(self, peer: IpAddr) -> EncryptionMode {
		if on_local_network(peer) { self.lan } else { self.wan }
	}
}

/// Whether `peer` is in this network rather than across the internet. Not for each frame,
/// as [`EncryptionPolicy::mode_for`].
pub(crate) fn on_local_network(peer: IpAddr) -> bool {
	is_lan(peer, host_on_link_v6)
}

/// Shortest host interface prefix that classifies global IPv6 peers as LAN.
/// SLAAC prefixes are /64; a broader (mis)configured mask must never make
/// large parts of the internet local.
const MIN_ON_LINK_PREFIX: u32 = 64;

/// Match Sunshine's address ranges, rather than trusting client-supplied
/// locality information, and add global IPv6 peers on the host's own on-link
/// prefix (see [`host_on_link_v6`]). A VPN or a router performing source NAT
/// can make a remote peer appear local; this is a policy selector, not
/// authentication.
fn is_lan(peer: IpAddr, on_link_v6: impl FnOnce(Ipv6Addr) -> bool) -> bool {
	match peer.to_canonical() {
		IpAddr::V4(ip) => {
			let [a, b, _, _] = ip.octets();
			ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..=127).contains(&b))
		},
		IpAddr::V6(ip) => {
			let segments = ip.segments();
			ip.is_loopback()
				|| segments[0] & 0xfe00 == 0xfc00
				|| (segments[0] == 0xfe80 && segments[1..4] == [0, 0, 0])
				|| on_link_v6(ip)
		},
	}
}

/// Whether `peer` is on an IPv6 prefix (at least /64) assigned to a host
/// interface. Home networks hand out global /64 prefixes, so a client on the
/// same LAN often connects from a global address. Sunshine calls that WAN;
/// the client then requests video encryption and PyroWave pays AES-GCM on
/// every packet of a local, possibly multi-gigabit, stream. Such a peer is
/// reached without a router, like an RFC1918 neighbor. IPv4 keeps Sunshine's
/// ranges: a public on-link IPv4 subnet is usually a hosting network.
fn host_on_link_v6(peer: Ipv6Addr) -> bool {
	use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
	let Ok(interfaces) = NetworkInterface::show() else {
		return false;
	};
	interfaces
		.iter()
		.flat_map(|interface| &interface.addr)
		.any(|addr| match addr {
			Addr::V6(v6) => v6.netmask.is_some_and(|mask| on_prefix(peer, v6.ip, mask)),
			Addr::V4(_) => false,
		})
}

fn on_prefix(peer: Ipv6Addr, host: Ipv6Addr, mask: Ipv6Addr) -> bool {
	let mask = mask.to_bits();
	let prefix = mask.leading_ones();
	// Reject non-contiguous masks as well as broad ones.
	prefix >= MIN_ON_LINK_PREFIX && mask.count_ones() == prefix && (peer.to_bits() ^ host.to_bits()) & mask == 0
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::StreamConfig;

	#[test]
	fn address_ranges_match_sunshine() {
		let policy = EncryptionPolicy::new(0, 2);
		for ip in [
			"127.0.0.1",
			"192.168.11.2",
			"10.1.2.3",
			"172.16.0.1",
			"172.31.255.254",
			"100.64.0.1",
			"100.127.255.254",
			"169.254.1.2",
			"::1",
			"fc00::1",
			"fd00::1",
			"fe80::1",
			"::ffff:192.168.11.2",
		] {
			assert!(is_lan(ip.parse().unwrap(), |_| false), "{ip}");
			assert_eq!(policy.mode_for(ip.parse().unwrap()), EncryptionMode::Never, "{ip}");
		}
		for ip in [
			"8.8.8.8",
			"172.15.0.1",
			"172.32.0.1",
			"100.63.255.254",
			"100.128.0.1",
			"2001:4860::1",
			"fe80:0:0:1::1",
			"::ffff:8.8.8.8",
		] {
			// Without the host's interfaces: these addresses are on no prefix.
			assert!(!is_lan(ip.parse().unwrap(), |_| false), "{ip}");
		}
		// The on-link check only widens IPv6; IPv4 public peers stay WAN.
		assert!(!is_lan("8.8.8.8".parse().unwrap(), |_| true));
		assert!(!is_lan("::ffff:8.8.8.8".parse().unwrap(), |_| true));
		assert!(is_lan("2001:4860::1".parse().unwrap(), |_| true));
	}

	#[test]
	fn on_link_ipv6_prefixes() {
		let host: Ipv6Addr = "2001:db8:1:2::10".parse().unwrap();
		let slash = |bits: u32| Ipv6Addr::from_bits((!0u128).checked_shl(128 - bits).unwrap_or(0));
		let peer = |ip: &str| ip.parse::<Ipv6Addr>().unwrap();
		// Same /64 as the host: a neighbor on the home LAN.
		assert!(on_prefix(peer("2001:db8:1:2:abcd::1"), host, slash(64)));
		assert!(!on_prefix(peer("2001:db8:1:3::1"), host, slash(64)));
		// Narrower prefixes still match exactly; /128 only matches the host.
		assert!(on_prefix(peer("2001:db8:1:2::11"), host, slash(120)));
		assert!(!on_prefix(peer("2001:db8:1:2::1:11"), host, slash(120)));
		assert!(on_prefix(host, host, slash(128)));
		// Broad or non-contiguous masks never classify peers as local.
		assert!(!on_prefix(peer("2001:db8:ffff::1"), host, slash(48)));
		assert!(!on_prefix(peer("2001:db8:1:2::1"), host, slash(0)));
		let holey = Ipv6Addr::from_bits(slash(64).to_bits() & !(1 << 100));
		assert!(!on_prefix(peer("2001:db8:1:2::1"), host, holey));
	}

	#[test]
	fn defaults_legacy_and_explicit_policy() {
		let lan = "127.0.0.1".parse().unwrap();
		let wan = "8.8.8.8".parse().unwrap();
		let config: StreamConfig = toml::from_str("").unwrap();
		assert_eq!(config.encryption_policy().mode_for(lan), EncryptionMode::Never);
		assert_eq!(config.encryption_policy().mode_for(wan), EncryptionMode::Opportunistic);
		let config: StreamConfig = toml::from_str("[video]\nencrypt = true").unwrap();
		assert_eq!(config.encryption_policy().mode_for(lan), EncryptionMode::Opportunistic);
		let config: StreamConfig =
			toml::from_str("lan_encryption_mode = 0\nwan_encryption_mode = 2\n[video]\nencrypt = true").unwrap();
		assert_eq!(config.encryption_policy().mode_for(lan), EncryptionMode::Never);
		assert_eq!(config.encryption_policy().mode_for(wan), EncryptionMode::Mandatory);
	}
}
