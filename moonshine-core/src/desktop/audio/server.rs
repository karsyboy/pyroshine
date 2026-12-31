//! Which sound server is the desktop's.

use std::path::PathBuf;

use crate::runtime::desktop_sound_socket;

/// PulseAudio as a service of the whole system, which no user session has to run.
const SYSTEM_SOCKET: &str = "/var/run/pulse/native";

/// Where a sound server may be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Server {
	Socket(PathBuf),
	/// `PULSE_SERVER` names one that is reached over the network, which is not supported.
	Network,
}

/// Where the desktop's sound server may be, in the order in which PulseAudio's own library tries them.
pub(super) fn servers() -> Vec<Server> {
	let variable = |name| {
		std::env::var_os(name)
			.filter(|value| !value.is_empty())
			.map(|value| value.to_string_lossy().into_owned())
	};
	let machine = ["/etc/machine-id", "/var/lib/dbus/machine-id"]
		.iter()
		.find_map(|path| std::fs::read_to_string(path).ok());
	match variable("PULSE_SERVER") {
		Some(names) => named(&names, machine.as_deref().map(str::trim)),
		None => vec![
			Server::Socket(
				variable("PULSE_RUNTIME_PATH")
					.map_or_else(desktop_sound_socket, |folder| PathBuf::from(folder).join("native")),
			),
			Server::Socket(SYSTEM_SOCKET.into()),
		],
	}
}

/// The servers of a `PULSE_SERVER`: a list with spaces between them. One can begin with the ID of
/// the machine that it is for in braces; those of other machines are left out.
fn named(names: &str, machine: Option<&str>) -> Vec<Server> {
	names
		.split_ascii_whitespace()
		.filter_map(|name| match name.strip_prefix('{') {
			Some(name) => {
				let (id, address) = name.split_once('}')?;
				(Some(id) == machine).then_some(address)
			},
			None => Some(name),
		})
		.map(|address| {
			let path = address.strip_prefix("unix:").unwrap_or(address);
			if path.len() < address.len() || path.starts_with('/') {
				Server::Socket(path.into())
			} else {
				Server::Network
			}
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pulse_server_names_sockets_and_servers_on_the_network() {
		let socket = |path: &str| Server::Socket(path.into());
		assert_eq!(named("unix:/run/sound/native", None), [socket("/run/sound/native")]);
		assert_eq!(named("/run/sound/native", None), [socket("/run/sound/native")]);
		for remote in [
			"tcp:sound.example:4713",
			"tcp4:192.0.2.1",
			"tcp6:[2001:db8::1]",
			"sound.example",
		] {
			assert_eq!(named(remote, None), [Server::Network], "{remote}");
		}
		assert_eq!(
			named("unix:/run/a  tcp:sound.example /run/b", None),
			[socket("/run/a"), Server::Network, socket("/run/b")],
			"in the order of the list"
		);
	}

	#[test]
	fn servers_of_other_machines_are_left_out() {
		let names = "{0123}unix:/run/here {4567}unix:/run/there";
		assert_eq!(named(names, Some("0123")), [Server::Socket("/run/here".into())]);
		assert_eq!(named(names, None), []);
	}
}
