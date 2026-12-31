//! Commands that the operator names in the configuration and a client with the
//! permission runs during its stream (Apollo's server commands; Nightjar's "PC
//! commands").
//!
//! `/serverinfo` lists the names in order, and the client sends the place of one.
//! Follows Moonshine's `nightjar` branch (25734e6a).

use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Control message type: the command's place, as one byte or as u32.
pub(crate) const MESSAGE_TYPE: u16 = 0x3000;
/// A client that repeats itself runs one command.
const INTERVAL: Duration = Duration::from_secs(1);
/// More than a client's menu can show.
const MAX_COMMANDS: usize = 64;

/// One `[[stream.control.command]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcCommand {
	/// What the client shows.
	pub name: String,
	/// The program and its arguments, without a shell.
	pub command: Vec<String>,
}

pub(crate) fn validate(commands: &[PcCommand]) -> Result<(), String> {
	if commands.len() > MAX_COMMANDS {
		return Err(format!("stream.control.command has more than {MAX_COMMANDS} entries"));
	}
	for (index, command) in commands.iter().enumerate() {
		let path = format!("stream.control.command[{index}]");
		if command.name.trim().is_empty()
			|| command.name.chars().count() > 64
			|| command.name.contains(char::is_control)
		{
			return Err(format!("{path}.name must have 1 to 64 printable characters"));
		}
		if command.command.first().is_none_or(|program| program.is_empty()) {
			return Err(format!("{path}.command names no program"));
		}
	}
	Ok(())
}

pub(super) fn decode(body: &[u8]) -> Option<usize> {
	match *body {
		[place] => Some(place.into()),
		[a, b, c, d] => usize::try_from(u32::from_le_bytes([a, b, c, d])).ok(),
		_ => None,
	}
}

/// The commands during one session.
#[derive(Default)]
pub(super) struct PcCommands {
	commands: Vec<PcCommand>,
	last: Option<Instant>,
}

impl PcCommands {
	pub(super) fn new(commands: Vec<PcCommand>) -> Self {
		Self { commands, last: None }
	}

	/// Start the command at `place` for a client that may (`allowed`).
	pub(super) fn run(&mut self, place: usize, allowed: bool) {
		match self.take(place, allowed, Instant::now()) {
			Ok(command) => start(command),
			Err(reason) => tracing::warn!(place, "Not running a PC command: {reason}"),
		}
	}

	fn take(&mut self, place: usize, allowed: bool, now: Instant) -> Result<PcCommand, &'static str> {
		if !allowed {
			return Err("the client may not run any");
		}
		let command = self.commands.get(place).ok_or("there is none at this place")?;
		if self.last.is_some_and(|last| now.duration_since(last) < INTERVAL) {
			return Err("another one ran just now");
		}
		self.last = Some(now);
		Ok(command.clone())
	}
}

fn start(PcCommand { name, command }: PcCommand) {
	let Some((program, arguments)) = command.split_first() else {
		return;
	};
	tracing::info!(name, "A client runs a PC command");
	let mut process = tokio::process::Command::new(program);
	process
		.args(arguments)
		// The server may run outside the desktop session, whose sound and
		// notifications such commands are mostly about.
		.env("XDG_RUNTIME_DIR", crate::runtime::desktop_runtime_dir())
		.env("DBUS_SESSION_BUS_ADDRESS", crate::runtime::desktop_bus_address())
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.process_group(0);
	crate::gpu::restore_driver_options(process.as_std_mut());
	match process.spawn() {
		Ok(mut child) => {
			tokio::spawn(async move {
				match child.wait().await {
					Ok(status) if status.success() => tracing::info!(name, "The PC command finished"),
					Ok(status) => tracing::warn!(name, "The PC command failed ({status})"),
					Err(error) => tracing::warn!(name, %error, "Cannot follow the PC command"),
				}
			});
		},
		Err(error) => tracing::warn!(name, program, %error, "Cannot start the PC command"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn command(name: &str, command: &[&str]) -> PcCommand {
		PcCommand {
			name: name.into(),
			command: command.iter().map(|part| part.to_string()).collect(),
		}
	}

	#[test]
	fn a_permitted_client_runs_one_command_a_second() {
		let mut commands = PcCommands::new(vec![command("Lock", &["true"]), command("Mute", &["true"])]);
		let now = Instant::now();
		assert!(commands.take(0, false, now).is_err());
		assert_eq!(commands.take(1, true, now).unwrap().name, "Mute");
		assert!(commands.take(0, true, now + INTERVAL / 2).is_err());
		assert!(commands.take(2, true, now + INTERVAL).is_err());
		assert_eq!(commands.take(0, true, now + INTERVAL).unwrap().name, "Lock");
	}

	#[test]
	fn clients_name_the_place_in_one_or_four_bytes() {
		assert_eq!(decode(&[2]), Some(2));
		assert_eq!(decode(&[1, 1, 0, 0]), Some(257));
		assert_eq!(decode(&[1, 0]), None);
		assert_eq!(decode(&[]), None);
	}

	#[test]
	fn unusable_commands_are_refused() {
		assert!(validate(&[command("Lock", &["loginctl", "lock-sessions"])]).is_ok());
		for bad in [
			command(" ", &["true"]),
			command("a\nb", &["true"]),
			command("Lock", &[]),
			command("Lock", &[""]),
		] {
			assert!(validate(&[bad]).is_err());
		}
	}

	#[tokio::test]
	async fn a_command_runs_with_its_arguments_and_the_desktops_session() {
		let directory = tempfile::tempdir().unwrap();
		let file = directory.path().join("ran");
		let script = "printf '%s|%s' \"$1\" \"$XDG_RUNTIME_DIR\" > \"$2.part\"; mv \"$2.part\" \"$2\"";
		start(command(
			"Write",
			&["sh", "-c", script, "sh", "a b", file.to_str().unwrap()],
		));
		for _ in 0..100 {
			if file.exists() {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		let expected = format!("a b|{}", crate::runtime::desktop_runtime_dir().display());
		assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
	}

	/// logind lets the PC sleep only once nobody holds the lock any more, and the command may run
	/// longer than the stream.
	#[tokio::test]
	async fn a_command_does_not_keep_the_pc_awake() {
		use std::os::fd::AsRawFd;

		let (_inhibitor, held) = crate::session::inhibit::tests::inhibitor().await;
		// Both ends of a pipe have the same name here.
		let lock = std::fs::read_link(format!("/proc/self/fd/{}", held.as_raw_fd())).unwrap();
		let directory = tempfile::tempdir().unwrap();
		let file = directory.path().join("open");
		let script = "ls -l /proc/$$/fd > \"$1.part\"; mv \"$1.part\" \"$1\"";
		start(command("List", &["sh", "-c", script, "sh", file.to_str().unwrap()]));
		for _ in 0..100 {
			if file.exists() {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		let open = std::fs::read_to_string(&file).unwrap();
		assert!(open.contains("/dev/null"), "{open}");
		assert!(!open.contains(lock.to_str().unwrap()), "{open}");
	}
}
