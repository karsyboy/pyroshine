//! A client's playback stream: its buffer, its write credit and its state.

use bytes::BytesMut;
use pulseaudio::protocol::{self as pulse};

use super::Error;
use super::client::ClientWriter;
use super::dyn_buffer::DynPlaybackBuffer;
use crate::session::stream::audio::buffer::MAX_CHANNELS;

/// Pre-allocated zero-volume slice for muted streams.
const ZERO_VOL: [f32; MAX_CHANNELS] = [0.0; MAX_CHANNELS];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamState {
	/// Waiting for this many more bytes before it plays.
	Prebuffering(u64),
	Corked,
	Playing,
}

pub(super) struct PlaybackStream {
	pub(super) stream_index: u32,
	pub(super) state: StreamState,
	pub(super) buffer_attr: pulse::stream::BufferAttr,
	pub(super) buffer: DynPlaybackBuffer,
	pub(super) volume: Vec<f32>,
	pub(super) muted: bool,
	/// Demand not yet requested from the client. Grows when buffered audio is
	/// consumed or discarded; moved into `requested` when a REQUEST is issued.
	/// Mirrors `pa_memblockq::missing`.
	pub(super) missing: i64,

	/// The client's write credit: every REQUEST adds to it and every write
	/// subtracts its full length. libpulse keeps the same counter
	/// (`pa_stream::requested_bytes`) and only writes while it is positive, so
	/// this must track it exactly. It is negative when the client wrote more
	/// than requested (Chromium always writes whole buffers), and nothing but a
	/// REQUEST or a write may change it. In particular flush, cork, underflow
	/// and prebuffering leave it alone, as in PulseAudio: a reset makes
	/// `missing` under-count, so a prebuffering stream, which consumes nothing,
	/// can wait forever for bytes the client has no credit to send.
	/// Mirrors `pa_memblockq::requested`.
	pub(super) requested: i64,
	pub(super) played_bytes: u64,
	pub(super) write_offset: u64,
	pub(super) read_offset: u64,
	/// Tags of DRAIN requests not answered yet, acknowledged together once the
	/// buffered audio has played out (`pa_memblockq` not readable). While any
	/// is pending, prebuffering is disabled (`pa_memblockq_prebuf_disable`) so
	/// a tail shorter than the prebuffer still plays. Draining keeps the
	/// stream and its credit: clients write again after a drain.
	pub(super) drains: Vec<u32>,
	/// An underflow was reported and no audio has played since; PulseAudio
	/// reports each underrun once.
	pub(super) underrun: bool,
}

/// Serialize a PulseAudio `Command::Request` directly into `outgoing` via a
/// stack buffer instead of `pulse::write_command_message`'s `Cursor<Vec<u8>>`,
/// eliminating per-tick `malloc`/`realloc`/`free` churn at 200 Hz.
pub(super) fn write_request_message(
	outgoing: &mut BytesMut,
	channel: u32,
	length: u32,
	protocol_version: u16,
) -> Result<(), pulse::ProtocolError> {
	let mut payload = [0u8; 64];
	let mut cursor = std::io::Cursor::new(&mut payload[..]);
	pulse::Command::Request(pulse::Request { channel, length }).write_tag_prefixed(
		u32::MAX,
		&mut cursor,
		protocol_version,
	)?;
	let payload_len = cursor.position() as usize;
	let desc = pulse::Descriptor {
		length: payload_len as u32,
		channel: u32::MAX,
		offset: 0,
		flags: pulse::DescriptorFlags::empty(),
	};
	pulse::write_descriptor(&mut ClientWriter(outgoing), &desc)?;
	outgoing.extend_from_slice(&payload[..payload_len]);
	Ok(())
}

/// Mirrors `pa_memblockq_pop_missing`.
///
/// Transfers accumulated demand (`missing`) into in-flight credit (`requested`)
/// and returns the number of bytes to include in the next REQUEST message.
/// Returns 0 if there is nothing to request yet.
///
/// The `in_prebuf` flag bypasses the `min_req` gate — when re-filling after
/// an underrun the server should not wait for a full `min_req` chunk to
/// accumulate before asking; any positive demand should be requested immediately.
pub(super) fn pop_missing(missing: &mut i64, requested: &mut i64, min_req: usize, in_prebuf: bool) -> usize {
	if *missing <= 0 {
		return 0;
	}
	if (*missing as usize) < min_req && !in_prebuf {
		return 0;
	}
	let l = *missing as usize;
	*requested += *missing;
	*missing = 0;
	l
}

impl PlaybackStream {
	fn is_prebuffering(&self) -> bool {
		matches!(self.state, StreamState::Prebuffering(_))
	}

	/// Move accumulated demand into the client's credit; see [`pop_missing`].
	/// With `force`, or while it prebuffers, any demand is requested at once.
	/// A draining stream is emptying, not refilling.
	pub(super) fn take_request(&mut self, force: bool) -> Option<u32> {
		if !self.drains.is_empty() {
			return None;
		}
		let minimum = self.buffer_attr.minimum_request_length as usize;
		let force = force || self.is_prebuffering();
		let bytes = pop_missing(&mut self.missing, &mut self.requested, minimum, force);
		(bytes > 0).then_some(bytes as u32)
	}

	/// Drop buffered audio (`pa_memblockq_flush_read`): the bytes become demand.
	/// libpulse keeps its credit, so the server's mirror of it does too.
	pub(super) fn discard_buffered(&mut self) {
		self.missing += self.buffer.len_bytes() as i64;
		self.read_offset = self.write_offset;
		self.buffer.clear();
	}

	/// Prebuffer again, unless the stream is corked.
	pub(super) fn restart(&mut self) {
		if self.state != StreamState::Corked {
			self.prebuf_force();
		}
	}

	/// Pause the stream from any playing-like state.
	pub(super) fn cork(&mut self) {
		self.state = StreamState::Corked;
	}

	/// Resume a corked stream. Returns the bytes to request at once.
	///
	/// Mirrors PA's PA_SINK_INPUT_MESSAGE_SET_STATE handler: prebuf_force() sets
	/// in_prebuf=true, then handle_seek() → pop_missing() immediately issues a
	/// seeding REQUEST from the command handler (not deferred to the audio
	/// clock) for low startup latency. Accounting is unchanged: the client keeps
	/// any credit it holds.
	pub(super) fn uncork(&mut self) -> Option<u32> {
		if self.state != StreamState::Corked {
			return None;
		}
		self.state = StreamState::Playing;
		self.prebuf_force();
		self.take_request(true)
	}

	/// Start playing without waiting for the prebuffer to fill.
	pub(super) fn trigger(&mut self) {
		if self.is_prebuffering() {
			self.state = StreamState::Playing;
		}
	}

	/// Use other buffer sizes. `missing` is seeded again for the new target
	/// (buffered + credit + missing = target), so the next request has the
	/// right size. A prebuffering stream waits for what the new prebuffer still
	/// lacks, like `pa_memblockq_set_prebuf`: the rest of the old one may not fit
	/// in the new buffer. Returns whether that starts playback.
	pub(super) fn set_buffer_attr(&mut self, mut attr: pulse::stream::BufferAttr) -> bool {
		configure_buffer(&mut attr, &self.buffer.sample_spec());
		self.buffer_attr = attr;
		self.missing = i64::from(attr.target_length) - self.buffer.len_bytes() as i64 - self.requested;
		if !self.is_prebuffering() {
			return false;
		}
		self.await_prebuffer();
		self.state == StreamState::Playing
	}

	/// How much sound waits to be played.
	pub(super) fn buffered_bytes(&self) -> usize {
		self.buffer.len_bytes()
	}

	/// Audio the client wrote.
	pub(super) fn write(
		&mut self,
		outgoing: &mut BytesMut,
		protocol_version: u16,
		desc: &pulse::Descriptor,
		payload: &[u8],
	) -> Result<(), Error> {
		if desc.offset != 0 {
			tracing::warn!("seeking not supported, ignoring offset {}", desc.offset);
		}
		// libpulse charges the whole write against its credit, including any part
		// dropped as overflow below, and may go negative (it writes whole chunks).
		self.requested -= payload.len() as i64;

		let mut notify =
			|command| pulse::write_command_message(&mut ClientWriter(outgoing), u32::MAX, &command, protocol_version);
		let room = (self.buffer_attr.max_length as usize).saturating_sub(self.buffer.len_bytes());
		let accepted = payload.len().min(room);
		if accepted < payload.len() {
			notify(pulse::Command::Overflow((payload.len() - accepted) as u32))?;
		}
		let payload = &payload[..accepted];
		if let StreamState::Prebuffering(needed) = self.state {
			let needed = needed.saturating_sub(payload.len() as u64);
			if needed > 0 {
				self.state = StreamState::Prebuffering(needed);
			} else {
				tracing::debug!("Starting playback for stream {}", desc.channel);
				notify(pulse::Command::Started(desc.channel))?;
				self.state = StreamState::Playing;
			}
		}
		self.buffer.write(payload);
		self.write_offset += payload.len() as u64;
		Ok(())
	}

	/// Mix one clock tick of the stream into `mix`, and request what it needs
	/// next. `on_underrun` is called once per underrun.
	pub(super) fn tick(
		&mut self,
		outgoing: &mut BytesMut,
		protocol_version: u16,
		channel: u32,
		frames: usize,
		mix: &mut [f32],
		on_underrun: impl FnOnce(),
	) -> Result<(), Error> {
		// Prebuffering and corked streams do not consume audio.
		if self.state == StreamState::Playing {
			if self.play(outgoing, frames, mix)? {
				self.underrun = false;
			} else {
				// Accounting is unchanged: any demand not yet covered by
				// the client's credit is requested below, this tick.
				if !std::mem::replace(&mut self.underrun, true) {
					tracing::warn!("Buffer underrun for stream {}", channel);
					on_underrun();
					let underflow = pulse::Command::Underflow(pulse::Underflow { channel, offset: 0 });
					pulse::write_command_message(&mut ClientWriter(outgoing), u32::MAX, &underflow, protocol_version)?;
				}
				self.prebuf_force();
			}
		}
		// A stream waiting to fill does not consume, so playing creates no more
		// demand. Ask for a full mix buffer anyway.
		if self.drains.is_empty() && self.is_prebuffering() {
			self.ensure_writable_quantum();
		}
		if let Some(bytes) = self.take_request(false) {
			write_request_message(outgoing, channel, bytes, protocol_version)?;
		}
		Ok(())
	}

	/// Mix `frames` of buffered audio; `false` if too little is buffered.
	fn play(&mut self, outgoing: &mut BytesMut, frames: usize, mix: &mut [f32]) -> Result<bool, Error> {
		let buffered = self.buffer.len_bytes();
		let volume = if self.muted {
			&ZERO_VOL[..self.volume.len()]
		} else {
			&self.volume[..]
		};
		// A draining stream plays whatever is left, padded with silence.
		let draining = !self.drains.is_empty();
		if !self.buffer.drain_and_mix(frames, mix, volume, draining) {
			return Ok(false);
		}
		// Mirrors pa_memblockq::read_index_changed → missing += delta.
		let read = buffered - self.buffer.len_bytes();
		self.read_offset += read as u64;
		self.played_bytes += read as u64;
		self.missing += read as i64;

		if draining && self.buffer.available_frames() == 0 {
			// Less than one output frame is left: discard it.
			let rest = self.buffer.len_bytes();
			self.buffer.clear();
			self.read_offset += rest as u64;
			self.missing += rest as i64;
			for tag in std::mem::take(&mut self.drains) {
				pulse::write_ack_message(&mut ClientWriter(outgoing), tag)?;
			}
			// Further writes prebuffer again, as after an underrun.
			self.prebuf_force();
		}
		Ok(true)
	}

	/// A prebuffering stream is not consumed, so demand stops growing. SDL
	/// writes only when its credit covers one minimum request (its mix
	/// buffer). Top the outstanding credit up to that, and to whatever the
	/// prebuffer still needs, or the callback waits forever.
	fn ensure_writable_quantum(&mut self) {
		let min_req = i64::from(self.buffer_attr.minimum_request_length).max(1);
		let buffered = self.buffer.len_bytes() as i64;
		let fill = i64::from(self.buffer_attr.pre_buffering).saturating_sub(buffered);
		// A write past max_length is dropped, and libpulse still spends the
		// credit, so the next top-up would ask for even more.
		let room = i64::from(self.buffer_attr.max_length).saturating_sub(buffered);
		if room <= 0 {
			return;
		}
		let want = fill.max(min_req).min(room);
		let granted = self.requested.saturating_add(self.missing);
		if granted < want {
			self.missing = self.missing.saturating_add(want - granted);
		}
	}

	/// Mirrors `pa_memblockq_prebuf_force`: hold playback until the buffer
	/// holds `pre_buffering` bytes. Request accounting is unchanged.
	pub(super) fn prebuf_force(&mut self) {
		if !self.drains.is_empty() {
			return;
		}
		if self.buffer_attr.pre_buffering == 0 {
			return;
		}
		self.await_prebuffer();
	}

	/// Wait for what the prebuffer lacks; play if it lacks nothing.
	fn await_prebuffer(&mut self) {
		let needed = u64::from(self.buffer_attr.pre_buffering).saturating_sub(self.buffer.len_bytes() as u64);
		self.state = if needed > 0 {
			StreamState::Prebuffering(needed)
		} else {
			StreamState::Playing
		};
	}
}

/// The most audio that one stream buffers, as in PulseAudio (`MAX_MEMBLOCKQ_LENGTH`): a second at the highest rate and
/// channel count would be 98 MB.
const MAX_STREAM_BUFFER: u64 = 4 * 1024 * 1024;

/// Negotiate playback buffer attributes, as PulseAudio's
/// `fix_playback_buffer_attr` does, for a spec accepted by `format::validate_sample_spec`.
///
/// `u32::MAX` selects a default. Arithmetic is done in `u64` so client values
/// cannot overflow, and the result always satisfies:
/// every value is a whole number of frames; `frame <= minreq`;
/// `2 * minreq <= tlength <= maxlength <= 1 s` and [`MAX_STREAM_BUFFER`]; `prebuf <= tlength`.
pub(super) fn configure_buffer(attr: &mut pulse::stream::BufferAttr, spec: &pulse::SampleSpec) {
	let frame = (spec.channels as u64 * spec.format.bytes_per_sample() as u64).max(1);
	let align_up = |bytes: u64, unit: u64| bytes.div_ceil(unit) * unit;
	let align_down = |bytes: u64| bytes / frame * frame;
	// One 10 ms block, a whole number of frames (at least one).
	let len_10ms = align_down(frame * u64::from(spec.sample_rate) / 100).max(frame);
	// Half a block, but at least one frame (a block may be a single frame).
	let half_10ms = align_up(len_10ms / 2, frame).max(frame);
	let cap = (len_10ms * 100).min(align_down(MAX_STREAM_BUFFER));

	let mut max_length = match attr.max_length {
		u32::MAX => len_10ms * 20,
		requested => align_up(u64::from(requested), frame),
	}
	// Room for at least two minimum requests.
	.clamp(2 * half_10ms, cap);

	let mut minimum_request_length = match attr.minimum_request_length {
		u32::MAX => half_10ms,
		requested => align_up(u64::from(requested), frame).max(half_10ms),
	};
	// SDL sets minreq to one mix buffer and writes only when at least that
	// much is writable. A 200 ms default would shrink a longer mix buffer and
	// the initial credit would never reach it, so the callback would not run.
	// Grow the buffer (up to one second) to hold two of those requests.
	if attr.minimum_request_length != u32::MAX {
		let room = minimum_request_length.saturating_mul(2).min(cap);
		if room > max_length {
			max_length = room;
		}
	}
	minimum_request_length = minimum_request_length.min(align_down(max_length / 2).max(frame));

	let target_length = match attr.target_length {
		u32::MAX => align_up(len_10ms * 6, minimum_request_length),
		requested => align_up(u64::from(requested), minimum_request_length).max(len_10ms * 6),
	}
	.min(max_length)
	.max(2 * minimum_request_length);

	let pre_buffering = match attr.pre_buffering {
		u32::MAX => target_length,
		requested => align_up(u64::from(requested), minimum_request_length).min(target_length),
	};

	// Every value is bounded by `cap`, which fits in u32.
	let narrow = |bytes: u64| u32::try_from(bytes).unwrap_or(u32::MAX);
	attr.max_length = narrow(max_length);
	attr.minimum_request_length = narrow(minimum_request_length);
	attr.target_length = narrow(target_length);
	attr.pre_buffering = narrow(pre_buffering);
}

#[cfg(test)]
mod tests {
	use super::*;

	/// 10 ms of 48 kHz S16 stereo.
	const BLOCK: usize = 1920;

	fn attr(size: usize, pre_buffering: usize) -> pulse::stream::BufferAttr {
		pulse::stream::BufferAttr {
			max_length: size as u32,
			target_length: size as u32,
			pre_buffering: pre_buffering as u32,
			minimum_request_length: 960,
			fragment_size: u32::MAX,
		}
	}

	/// A stream as `CreatePlaybackStream` makes it, with its first request granted.
	fn stream(mut buffer_attr: pulse::stream::BufferAttr) -> PlaybackStream {
		let spec = pulse::SampleSpec {
			format: pulse::SampleFormat::S16Le,
			channels: 2,
			sample_rate: 48_000,
		};
		configure_buffer(&mut buffer_attr, &spec);
		let mut stream = PlaybackStream {
			stream_index: 0,
			state: StreamState::Prebuffering(buffer_attr.pre_buffering.into()),
			buffer_attr,
			buffer: DynPlaybackBuffer::new(spec, pulse::ChannelMap::stereo(), spec).unwrap(),
			volume: vec![1.0; 2],
			muted: false,
			missing: i64::from(buffer_attr.target_length),
			requested: 0,
			played_bytes: 0,
			write_offset: 0,
			read_offset: 0,
			drains: Vec::new(),
			underrun: false,
		};
		stream.take_request(false);
		stream
	}

	fn write(stream: &mut PlaybackStream, bytes: usize) {
		let payload = 0x4000i16.to_le_bytes().repeat(bytes / 2);
		let desc = pulse::Descriptor {
			length: bytes as u32,
			channel: 0,
			offset: 0,
			flags: pulse::DescriptorFlags::empty(),
		};
		let mut outgoing = BytesMut::new();
		stream
			.write(&mut outgoing, pulse::MAX_VERSION, &desc, &payload)
			.unwrap();
	}

	/// Whether one 5 ms tick plays audio.
	fn audible(stream: &mut PlaybackStream) -> bool {
		let mut mix = [0.0; 480];
		stream
			.tick(&mut BytesMut::new(), pulse::MAX_VERSION, 0, 240, &mut mix, || {})
			.unwrap();
		mix.iter().all(|sample| *sample == 0.5)
	}

	#[test]
	fn sound_that_waits_counts_for_its_client() {
		let (socket, _peer) = mio::net::UnixStream::pair().unwrap();
		let mut client = crate::session::stream::audio::pulse_server::client::Client::new(0, socket);
		for channel in 0..3 {
			let mut stream = stream(attr(6 * BLOCK, 6 * BLOCK));
			write(&mut stream, 2 * BLOCK);
			client.playback_streams.insert(channel, stream);
		}
		assert_eq!(client.shares().held, 3 * 2 * BLOCK);
	}

	#[test]
	fn a_buffer_shrunk_to_what_it_holds_plays() {
		for pre_buffering in [2 * BLOCK, BLOCK, 0] {
			let mut stream = stream(attr(6 * BLOCK, 6 * BLOCK));
			write(&mut stream, 2 * BLOCK);
			assert!(!audible(&mut stream));
			// The new buffer is full, so no further write could start it.
			assert!(
				stream.set_buffer_attr(attr(2 * BLOCK, pre_buffering)),
				"{pre_buffering}"
			);
			assert!(audible(&mut stream), "{pre_buffering}");
			assert!(!stream.set_buffer_attr(attr(2 * BLOCK, pre_buffering)), "starts once");
		}
	}

	#[test]
	fn a_resized_prebuffer_counts_what_is_buffered() {
		// Smaller, but still short of the threshold.
		let mut shrunk = stream(attr(8 * BLOCK, 8 * BLOCK));
		write(&mut shrunk, BLOCK);
		assert!(!shrunk.set_buffer_attr(attr(6 * BLOCK, 3 * BLOCK)));
		assert_eq!(shrunk.state, StreamState::Prebuffering(2 * BLOCK as u64));
		// The client's credit covers the rest of the new target.
		assert_eq!(shrunk.requested, 7 * BLOCK as i64);
		assert_eq!(shrunk.missing, -2 * BLOCK as i64);
		write(&mut shrunk, 2 * BLOCK);
		assert!(audible(&mut shrunk));

		// Larger: it waits for the new threshold, not for the rest of the old one.
		let mut grown = stream(attr(6 * BLOCK, 2 * BLOCK));
		write(&mut grown, BLOCK);
		assert!(!grown.set_buffer_attr(attr(8 * BLOCK, 4 * BLOCK)));
		assert_eq!(grown.missing, 2 * BLOCK as i64);
		write(&mut grown, BLOCK);
		assert!(!audible(&mut grown));
		write(&mut grown, 2 * BLOCK);
		assert!(audible(&mut grown));
	}

	#[test]
	fn a_resize_neither_uncorks_nor_stops_a_stream() {
		let mut corked = stream(attr(6 * BLOCK, 6 * BLOCK));
		write(&mut corked, 2 * BLOCK);
		corked.cork();
		assert!(!corked.set_buffer_attr(attr(2 * BLOCK, 2 * BLOCK)));
		assert_eq!(corked.state, StreamState::Corked);
		corked.uncork();
		assert!(audible(&mut corked));

		// Playing, triggered or draining: a larger prebuffer applies to the next refill.
		let mut playing = stream(attr(6 * BLOCK, 6 * BLOCK));
		write(&mut playing, 2 * BLOCK);
		playing.drains.push(1);
		playing.trigger();
		assert!(!playing.set_buffer_attr(attr(8 * BLOCK, 8 * BLOCK)));
		assert!(audible(&mut playing));
	}
}
