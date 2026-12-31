//! A blocking connection to a PulseAudio-compatible server, for its control commands.
//!
//! The `pulseaudio` crate's own client lacks the commands that routing needs, and drops events.
//! This uses the crate's protocol types only.

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use pulseaudio::protocol::{self as pulse, CommandTag, PulseError, TagStructRead, TagStructReader};
use socket2::{Domain, SockAddr, Socket, Type};

use crate::desktop::Result;

/// For the greeting, and for each command.
const TIMEOUT: Duration = Duration::from_secs(3);
/// How long to wait before looking for an answer again.
const POLL: Duration = Duration::from_millis(1);
/// The largest message that PulseAudio's own library accepts.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

pub(super) struct Connection {
	/// Nonblocking: a server that hangs must not hang the guard.
	socket: UnixStream,
	version: u16,
	/// The number of the last command, which its answer repeats.
	sequence: u32,
	/// What arrived and was not handled: at most the beginning of a message, between commands.
	incoming: Vec<u8>,
	/// The server went away, or its messages can no longer be told apart.
	lost: bool,
	/// Something in the server changed since this was last cleared.
	pub changed: bool,
}

/// What the server says to a command.
enum Answer {
	/// Done, with this information.
	Reply(Vec<u8>),
	Refused(PulseError),
}

/// Reach the server's socket, without waiting for one that accepts nobody.
pub(super) fn reach(path: &Path) -> std::io::Result<UnixStream> {
	let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
	socket.set_nonblocking(true)?;
	socket.connect(&SockAddr::unix(path)?)?;
	Ok(socket.into())
}

impl Connection {
	/// Greet the server at the other end of `socket`, and ask for the events of `mask`.
	pub fn open(socket: UnixStream, cookie: Vec<u8>, mask: pulse::SubscriptionMask) -> Result<Self> {
		socket.set_nonblocking(true).map_err(|error| error.to_string())?;
		let mut this = Self {
			socket,
			version: pulse::MAX_VERSION,
			sequence: 0,
			incoming: Vec::new(),
			lost: false,
			changed: true,
		};
		let deadline = Instant::now() + TIMEOUT;
		let auth = pulse::Command::Auth(pulse::AuthParams {
			version: pulse::MAX_VERSION,
			supports_shm: false,
			supports_memfd: false,
			cookie,
		});
		let reply: pulse::AuthReply = this.ask_until(&auth, deadline)?;
		if reply.version < pulse::MIN_VERSION {
			return Err(format!("Audio server is too old: protocol {}", reply.version));
		}
		this.version = reply.version.min(pulse::MAX_VERSION);
		let mut props = pulse::Props::new();
		props.set(pulse::Prop::ApplicationName, c"Pyroshine Desktop Guard");
		let _: pulse::SetClientNameReply = this.ask_until(&pulse::Command::SetClientName(props), deadline)?;
		if !this.order(&pulse::Command::Subscribe(mask))? {
			return Err("Audio server refused routing notifications".into());
		}
		Ok(this)
	}

	/// Get the information that `command` asks for.
	pub fn ask<T: TagStructRead>(&mut self, command: &pulse::Command) -> Result<T> {
		self.ask_until(command, Instant::now() + TIMEOUT)
	}

	fn ask_until<T: TagStructRead>(&mut self, command: &pulse::Command, deadline: Instant) -> Result<T> {
		match self.call(command, deadline)? {
			Answer::Reply(body) => T::read(
				&mut TagStructReader::new(&mut body.as_slice(), self.version),
				self.version,
			)
			.map_err(|error| format!("Cannot read the audio server's answer: {error}")),
			Answer::Refused(error) => Err(format!("Audio server refused a request: {error}")),
		}
	}

	/// Have the server do something. `false` means that it refused.
	pub fn order(&mut self, command: &pulse::Command) -> Result<bool> {
		match self.call(command, Instant::now() + TIMEOUT)? {
			Answer::Reply(_) => Ok(true),
			Answer::Refused(error) => {
				tracing::debug!(%error, command = ?command.tag(), "Audio server refused a command");
				Ok(false)
			},
		}
	}

	/// Take in the events that arrived, without waiting. Fails when the server is gone.
	pub fn pump(&mut self) -> Result<()> {
		while self.receive()? {
			while self.next_message()?.is_some() {}
		}
		Ok(())
	}

	fn call(&mut self, command: &pulse::Command, deadline: Instant) -> Result<Answer> {
		self.sequence = self.sequence.wrapping_add(1);
		let mut message = Vec::new();
		pulse::write_command_message(&mut message, self.sequence, command, self.version)
			.map_err(|error| error.to_string())?;
		self.send(&message, deadline)?;
		loop {
			while let Some((sequence, answer)) = self.next_message()? {
				// Another number is that of a command that was given up.
				if sequence == self.sequence {
					return Ok(answer);
				}
			}
			if Instant::now() >= deadline {
				return Err("Audio control operation timed out".into());
			}
			if !self.receive()? {
				std::thread::sleep(POLL);
			}
		}
	}

	fn send(&mut self, mut message: &[u8], deadline: Instant) -> Result<()> {
		if self.lost {
			return Err(self.lose());
		}
		while !message.is_empty() {
			match self.socket.write(message) {
				Ok(sent) => message = &message[sent..],
				Err(error) if error.kind() == ErrorKind::Interrupted => {},
				Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
					std::thread::sleep(POLL);
				},
				// Also after the deadline: half a command may be on its way.
				Err(_) => return Err(self.lose()),
			}
		}
		Ok(())
	}

	/// Read once. `false` means that nothing waits.
	fn receive(&mut self) -> Result<bool> {
		if self.lost {
			return Err(self.lose());
		}
		let mut bytes = [0; 16 * 1024];
		match self.socket.read(&mut bytes) {
			Ok(0) => Err(self.lose()),
			Ok(read) => {
				self.incoming.extend_from_slice(&bytes[..read]);
				Ok(true)
			},
			Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
			Err(error) if error.kind() == ErrorKind::Interrupted => Ok(true),
			Err(_) => Err(self.lose()),
		}
	}

	/// Handle the messages that arrived whole, up to the next answer: its number and what it says.
	/// An event can come before the answer to a command that was sent earlier.
	fn next_message(&mut self) -> Result<Option<(u32, Answer)>> {
		while self.incoming.len() >= pulse::DESCRIPTOR_SIZE {
			let Ok(descriptor) = pulse::read_descriptor(&mut self.incoming.as_slice()) else {
				return Err(self.lose());
			};
			let length = descriptor.length as usize;
			if length > MAX_MESSAGE {
				return Err(self.lose());
			}
			let end = pulse::DESCRIPTOR_SIZE + length;
			if self.incoming.len() < end {
				break;
			}
			let message: Vec<u8> = self.incoming.drain(..end).skip(pulse::DESCRIPTOR_SIZE).collect();
			let mut rest = message.as_slice();
			let mut header = TagStructReader::new(&mut rest, self.version);
			let (Ok(tag), Ok(sequence)) = (header.read_u32(), header.read_u32()) else {
				return Err(self.lose());
			};
			if tag == CommandTag::Reply as u32 {
				return Ok(Some((sequence, Answer::Reply(rest.to_vec()))));
			}
			if tag == CommandTag::Error as u32 {
				let error = header.read_enum().unwrap_or(PulseError::Unknown);
				return Ok(Some((sequence, Answer::Refused(error))));
			}
			// The other messages are about streams, of which this client has none.
			self.changed |= tag == CommandTag::SubscribeEvent as u32;
		}
		Ok(None)
	}

	fn lose(&mut self) -> String {
		self.lost = true;
		"Desktop audio server disconnected".into()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn connected() -> (Connection, UnixStream) {
		let (socket, server) = UnixStream::pair().unwrap();
		socket.set_nonblocking(true).unwrap();
		let connection = Connection {
			socket,
			version: pulse::MAX_VERSION,
			sequence: 0,
			incoming: Vec::new(),
			lost: false,
			changed: false,
		};
		(connection, server)
	}

	fn soon() -> Instant {
		Instant::now() + Duration::from_millis(20)
	}

	fn event() -> Vec<u8> {
		let mut message = Vec::new();
		let event = pulse::SubscriptionEvent {
			event_facility: pulse::SubscriptionEventFacility::SinkInput,
			event_type: pulse::SubscriptionEventType::New,
			index: Some(7),
		};
		pulse::write_command_message(
			&mut message,
			u32::MAX,
			&pulse::Command::SubscribeEvent(event),
			pulse::MAX_VERSION,
		)
		.unwrap();
		message
	}

	#[test]
	fn an_answer_after_its_time_limit_does_not_answer_the_next_command() {
		let (mut connection, mut server) = connected();
		let timed_out = connection.call(&pulse::Command::GetServerInfo, soon());
		assert_eq!(timed_out.err().unwrap(), "Audio control operation timed out");
		pulse::write_ack_message(&mut server, 1).unwrap();
		pulse::write_error(&mut server, 2, &PulseError::NoEntity).unwrap();
		assert!(!connection.order(&pulse::Command::UnloadModule(3)).unwrap());
	}

	#[test]
	fn a_message_in_pieces_is_read_once_it_is_whole() {
		let (mut connection, mut server) = connected();
		let event = event();
		let (first, second) = event.split_at(pulse::DESCRIPTOR_SIZE + 3);
		server.write_all(first).unwrap();
		connection.pump().unwrap();
		assert!(!connection.changed);
		server.write_all(second).unwrap();
		connection.pump().unwrap();
		assert!(connection.changed);
		assert!(connection.incoming.is_empty());
	}

	#[test]
	fn a_server_that_ends_or_makes_no_sense_is_lost() {
		let (mut connection, server) = connected();
		drop(server);
		assert_eq!(connection.pump().unwrap_err(), "Desktop audio server disconnected");
		assert!(
			connection
				.ask::<pulse::ServerInfo>(&pulse::Command::GetServerInfo)
				.is_err()
		);

		let (mut connection, mut server) = connected();
		server.write_all(&[0xff; pulse::DESCRIPTOR_SIZE]).unwrap();
		assert!(connection.pump().is_err(), "a message of 4 GiB");
		assert!(connection.pump().is_err(), "and nothing after it");
	}

	#[test]
	fn a_server_that_reads_nothing_does_not_block() {
		let (mut connection, _server) = connected();
		let filler = vec![0; 16 * 1024 * 1024];
		assert!(connection.send(&filler, soon()).is_err());
		assert!(connection.lost, "half a command was sent");
	}
}
