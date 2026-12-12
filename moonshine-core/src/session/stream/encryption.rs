//! Sunshine-compatible network classification and stream encryption policy.
use std::net::IpAddr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

	pub fn mode_for(self, peer: IpAddr) -> EncryptionMode {
		if is_lan(peer) { self.lan } else { self.wan }
	}
}

/// Match Sunshine's address ranges, rather than trusting client-supplied
/// locality information. A VPN or a router performing source NAT can make a
/// remote peer appear local; this is a policy selector, not authentication.
fn is_lan(peer: IpAddr) -> bool {
	match peer.to_canonical() {
		IpAddr::V4(ip) => {
			let [a, b, _, _] = ip.octets();
			ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..=127).contains(&b))
		},
		IpAddr::V6(ip) => {
			let segments = ip.segments();
			ip.is_loopback() || segments[0] & 0xfe00 == 0xfc00 || (segments[0] == 0xfe80 && segments[1..4] == [0, 0, 0])
		},
	}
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
			assert_eq!(policy.mode_for(ip.parse().unwrap()), EncryptionMode::Mandatory, "{ip}");
		}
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
