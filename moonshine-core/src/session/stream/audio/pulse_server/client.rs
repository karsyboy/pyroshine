//! One connected PulseAudio client: its socket, its buffers and its streams.

use std::collections::BTreeMap;
use std::io::{Cursor, Write};

use bytes::{Buf, BytesMut};
use pulseaudio::protocol::{self as pulse};

use super::playback::PlaybackStream;
use super::record::RecordStream;
use super::server_state::ServerState;
use super::{Error, commands};

/// Cap on the pending outgoing data of all clients. Exceeding it means that
/// some have stopped reading; a stuck client is dropped rather than letting
/// the buffers grow unboundedly, and the session survives.
pub(super) const MAX_OUTGOING_BUFFER: usize = 64 * 1024 * 1024;
/// The most bytes that the server keeps for all clients: sound that is to be played, requests that are not
/// complete, and the outgoing data.
pub(super) const MAX_HELD: usize = 256 * 1024 * 1024;
/// What each client may leave unread, or have kept, whatever the others do.
const FAIR_SHARE: usize = 1024 * 1024;
/// Bytes read from one client per dispatch before other clients, capture ticks
/// and lifecycle commands get a turn. The client is rescheduled explicitly
/// because its edge-triggered readiness does not fire again for unread data.
pub(super) const READ_BUDGET: usize = 256 * 1024;
/// Most bytes read at once. Reads go into uninitialized spare capacity, so
/// trailing `WouldBlock` polls never zero-fill a buffer.
const READ_SIZE: usize = 16 * 1024;
/// Largest request payload accepted.
const MAX_PAYLOAD_SIZE: u32 = 4 * 1024 * 1024;

/// Whether a read error means the client went away rather than misbehaved.
pub(super) fn ends_stream(error: &std::io::Error) -> bool {
	matches!(
		error.kind(),
		std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionAborted
	)
}

/// How a receive pass ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Received {
	/// Everything available was read.
	Drained,
	/// The read budget ran out; more may be buffered in the socket.
	Budget,
	/// The client ended its stream; complete requests before it were handled.
	Closed,
}

pub(super) struct Client {
	pub(super) id: u32,
	pub(super) socket: mio::net::UnixStream,
	pub(super) protocol_version: u16,
	pub(super) incoming: BytesMut,
	pub(super) outgoing: BytesMut,
	/// Reusable serialization scratch buffer for [`Self::reply`].
	reply_scratch: Vec<u8>,
	pub(super) writable_registered: bool,
	pub(super) playback_streams: BTreeMap<u32, PlaybackStream>,
	pub(super) record_streams: BTreeMap<u32, RecordStream>,
}

/// What the clients of the server hold of what all of them share.
#[derive(Clone, Copy, Default)]
pub(super) struct Shares {
	pub(super) streams: usize,
	/// Bytes of outgoing data.
	pub(super) unread: usize,
	/// Bytes of everything that is kept for them.
	pub(super) held: usize,
}

/// Outcome of attempting to flush a client's outgoing buffer.
pub(super) enum FlushResult {
	/// Buffer fully drained; socket is idle.
	Done,
	/// Socket send buffer is full; retry when the socket becomes writable.
	Blocked,
	/// Socket write failed (peer gone, etc.); the client should be dropped.
	Dead,
}

impl Client {
	pub(super) fn new(id: u32, socket: mio::net::UnixStream) -> Self {
		Self {
			id,
			socket,
			protocol_version: pulse::MAX_VERSION,
			incoming: BytesMut::new(),
			outgoing: BytesMut::new(),
			reply_scratch: Vec::new(),
			writable_registered: false,
			playback_streams: BTreeMap::new(),
			record_streams: BTreeMap::new(),
		}
	}

	pub(super) fn shares(&self) -> Shares {
		let sound: usize = self.playback_streams.values().map(PlaybackStream::buffered_bytes).sum();
		Shares {
			streams: self.playback_streams.len() + self.record_streams.len(),
			unread: self.outgoing.len(),
			held: sound + self.incoming.len() + self.outgoing.len(),
		}
	}

	/// Whether this client has to go because too much is unread, or kept for it.
	pub(super) fn is_stuck(&self, others: Shares) -> bool {
		let own = self.shares();
		own.unread > FAIR_SHARE && own.unread + others.unread > MAX_OUTGOING_BUFFER
			|| own.held > FAIR_SHARE && own.held + others.held > MAX_HELD
	}

	/// Write as much of the outgoing buffer to the socket as possible.
	///
	/// `WouldBlock` is not an error: the remainder stays buffered and the
	/// caller arms `WRITABLE` interest. A real write error only ever kills the
	/// offending client, never the server.
	pub(super) fn flush(&mut self) -> FlushResult {
		loop {
			if self.outgoing.is_empty() {
				return FlushResult::Done;
			}
			match self.socket.write(&self.outgoing) {
				Ok(0) => return FlushResult::Dead,
				Ok(n) => self.outgoing.advance(n),
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return FlushResult::Blocked,
				Err(_) => return FlushResult::Dead,
			}
		}
	}

	pub(super) fn reply<T: pulse::CommandReply + std::fmt::Debug>(&mut self, seq: u32, reply: &T) -> Result<(), Error> {
		tracing::trace!("sending reply [{}] ({}): {:#?}", seq, self.protocol_version, reply);
		// Reuse a per-client scratch buffer instead of `write_reply_message`'s
		// temporary `Vec::new()`, avoiding malloc/realloc churn on periodic
		// `GetPlaybackLatency` queries.
		self.reply_scratch.clear();
		let len = pulse::encode_reply_message(&mut self.reply_scratch, seq, reply, self.protocol_version)?;
		self.outgoing.extend_from_slice(&self.reply_scratch[..len]);
		self.reply_scratch.shrink_to(4096);
		Ok(())
	}

	pub(super) fn ack(&mut self, seq: u32) -> Result<(), Error> {
		Ok(pulse::write_ack_message(&mut ClientWriter(&mut self.outgoing), seq)?)
	}

	pub(super) fn refuse(&mut self, seq: u32, error: pulse::PulseError) -> Result<(), Error> {
		Ok(pulse::write_error(&mut ClientWriter(&mut self.outgoing), seq, &error)?)
	}

	/// Read and handle requests until the socket would block, the stream ends or
	/// the read budget is used. A zero-byte read is the end of stream: complete
	/// requests already buffered are handled, an incomplete one is discarded,
	/// and the caller removes the client.
	pub(super) fn serve(&mut self, server: &mut ServerState) -> Result<Received, Error> {
		let mut budget = READ_BUDGET;
		loop {
			let missing = self.handle_buffered(server)?;
			// What a client leaves unread or makes the server keep is bounded
			// while it is being served, not only after its socket drains.
			if self.is_stuck(server.others) {
				return Err(format!(
					"client {} is not reading its replies, or makes the server keep too much (more than \
					 {MAX_OUTGOING_BUFFER} B or {MAX_HELD} B for all clients)",
					self.id
				)
				.into());
			}
			if budget == 0 {
				return Ok(Received::Budget);
			}
			match self.read(missing.min(budget).min(READ_SIZE)) {
				Ok(0) => {
					if !self.incoming.is_empty() {
						tracing::debug!(
							bytes = self.incoming.len(),
							"PulseAudio client ended its stream inside a request"
						);
					}
					return Ok(Received::Closed);
				},
				Ok(n) => budget -= n,
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(Received::Drained),
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {},
				// The peer closed with unread replies queued: an ordinary
				// disconnect, ended like EOF rather than reported as an error.
				Err(e) if ends_stream(&e) => return Ok(Received::Closed),
				Err(e) => return Err(format!("recv error: {e}").into()),
			}
		}
	}

	/// Append up to `size` bytes of the socket to `incoming`.
	fn read(&mut self, size: usize) -> std::io::Result<usize> {
		if self.incoming.is_empty() {
			// Reclaim any leading advanced prefix before reserving so
			// the backing buffer is reused without shifting or growing.
			self.incoming.clear();
		}
		self.incoming.reserve(size);
		let len = self.incoming.len();
		let spare = &mut self.incoming.spare_capacity_mut()[..size];
		let (init, _) = rustix::io::read(&self.socket, spare)?;
		let n = init.len();
		// SAFETY: `rustix::io::read` initialized the first `n` bytes of
		// `spare` (`n <= size <= spare_capacity_mut().len()`).
		unsafe { self.incoming.set_len(len + n) };
		Ok(n)
	}

	/// Handle every complete request already buffered. Returns how many bytes the
	/// next one still needs.
	fn handle_buffered(&mut self, server: &mut ServerState) -> Result<usize, Error> {
		loop {
			if self.incoming.len() < pulse::DESCRIPTOR_SIZE {
				return Ok(READ_SIZE);
			}
			let desc = pulse::read_descriptor(&mut Cursor::new(&self.incoming[..pulse::DESCRIPTOR_SIZE]))?;
			if desc.length > MAX_PAYLOAD_SIZE {
				return Err(format!("payload too large: {} bytes", desc.length).into());
			}
			let frame_len = pulse::DESCRIPTOR_SIZE + desc.length as usize;
			if self.incoming.len() < frame_len {
				return Ok(frame_len - self.incoming.len());
			}
			// Borrow the framed payload in place and `advance()` instead of
			// `split_to().freeze()` so `incoming` stays uniquely owned
			// and reuses its backing allocation without reallocating.
			let payload = &self.incoming[pulse::DESCRIPTOR_SIZE..frame_len];
			if desc.channel == u32::MAX {
				let command = pulse::Command::read_tag_prefixed(&mut Cursor::new(payload), self.protocol_version);
				self.incoming.advance(frame_len);
				self.handle_command(server, command)?;
			} else {
				let written = match self.playback_streams.get_mut(&desc.channel) {
					Some(stream) => stream.write(&mut self.outgoing, self.protocol_version, &desc, payload),
					None => Err(format!("invalid channel {}", desc.channel).into()),
				};
				self.incoming.advance(frame_len);
				written?;
			}
		}
	}

	fn handle_command(
		&mut self,
		server: &mut ServerState,
		command: Result<(u32, pulse::Command), pulse::ProtocolError>,
	) -> Result<(), Error> {
		match command {
			Ok((seq, command)) => commands::handle_command(self, server, seq, command).inspect_err(|_| {
				let _ = self.refuse(seq, pulse::PulseError::Internal);
			}),
			Err(pulse::ProtocolError::Unimplemented(seq, command)) => {
				tracing::warn!("Unimplemented PA command: {:?}", command);
				self.refuse(seq, pulse::PulseError::NotImplemented)
			},
			Err(e) => Err(format!("decoding command: {e}").into()),
		}
	}
}

/// Adapter that lets the `pulseaudio` protocol writers append directly into a
/// client's outgoing buffer instead of hitting a nonblocking socket.
pub(super) struct ClientWriter<'a>(pub(super) &'a mut BytesMut);

impl std::io::Write for ClientWriter<'_> {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.0.extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}
