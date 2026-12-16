mod commands;
mod dyn_buffer;
mod record;

use crate::session::ids::AuthorizationGeneration;
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::time;

use async_shutdown::ShutdownManager;
use bytes::{Buf, BytesMut};
use mio::net::UnixListener;
use pulseaudio::protocol::{self as pulse};

use dyn_buffer::DynPlaybackBuffer;

use crate::session::manager::SessionShutdownReason;
use crate::session::stream::audio::PulseReconfigure;
use crate::session::stream::audio::microphone::MicrophoneFeed;

type Error = Box<dyn std::error::Error + Send + Sync>;

const LISTENER: mio::Token = mio::Token(0);
const CLOCK: mio::Token = mio::Token(1);

/// Cap on per-client pending outgoing data. A buffer exceeding this means the
/// client has stopped reading; the stuck client is dropped rather than letting
/// the buffer grow unboundedly, and the session survives.
const MAX_OUTGOING_BUFFER: usize = 64 * 1024 * 1024;
/// Bytes read from one client per dispatch before other clients, capture ticks
/// and lifecycle commands get a turn. The client is rescheduled explicitly
/// because its edge-triggered readiness does not fire again for unread data.
const READ_BUDGET: usize = 256 * 1024;
/// Reusable socket read buffer size. Avoids zero-filling `client.incoming` on
/// every `read()` (including trailing `WouldBlock` polls).
const READ_SCRATCH_SIZE: usize = 16 * 1024;

/// Whether a read error means the client went away rather than misbehaved.
fn ends_stream(error: &std::io::Error) -> bool {
	matches!(
		error.kind(),
		std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionAborted
	)
}

/// How a receive pass ended.
#[derive(Debug, PartialEq, Eq)]
enum Received {
	/// Everything available was read.
	Drained,
	/// The read budget ran out; more may be buffered in the socket.
	Budget,
	/// The client ended its stream; complete requests before it were handled.
	Closed,
}

/// The server emits samples at this rate to the encoder.
pub(crate) const CAPTURE_SAMPLE_RATE: u32 = 48000;

/// Clock tick rate for a negotiated packet duration. Determines the audio
/// frame size sent to the encoder: 200 Hz for 5 ms frames, 100 Hz for 10 ms.
/// Negotiation rejects other durations; reaching here with one is an error
/// rather than a silent change of the client's requested timing.
fn clock_rate_hz(packet_duration_ms: u32) -> Result<u32, Error> {
	crate::session::negotiation::validate_audio_packet_duration(packet_duration_ms)?;
	Ok(1000 / packet_duration_ms)
}

const SINK_NAME: &str = "moonshine";

/// The sink's channel map for a negotiated channel count; playback streams are
/// routed to these positions (see [`super::buffer::output_positions`]).
fn sink_channel_map(channels: u8) -> pulse::ChannelMap {
	pulse::ChannelMap::new(super::buffer::output_positions(channels as usize).iter().copied())
}

/// [`sink_channel_map`] in PulseAudio's `pa_channel_map_snprint` notation.
fn sink_channel_map_names(channels: u8) -> &'static str {
	match channels {
		6 => "front-left,front-right,front-center,lfe,rear-left,rear-right",
		8 => "front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right",
		_ => "front-left,front-right",
	}
}

/// Pre-allocated zero-volume slice for muted streams (up to 8 channels).
const ZERO_VOL: [f32; 8] = [0.0; 8];

/// A buffer of interleaved f32 samples ready for Opus encoding.
pub(crate) struct AudioFrame {
	/// Interleaved f32 samples for the negotiated channel count.
	pub buf: Vec<f32>,
	pub generation: AuthorizationGeneration,

	/// Capture timestamp in milliseconds since process start.
	pub capture_ts_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
	Prebuffering(u64),
	Corked,
	Playing,
}

struct PlaybackStream {
	stream_index: u32,
	state: StreamState,
	buffer_attr: pulse::stream::BufferAttr,
	buffer: DynPlaybackBuffer,
	volume: Vec<f32>,
	muted: bool,
	/// Demand not yet requested from the client. Grows when buffered audio is
	/// consumed or discarded; moved into `requested` when a REQUEST is issued.
	/// Mirrors `pa_memblockq::missing`.
	missing: i64,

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
	requested: i64,
	played_bytes: u64,
	write_offset: u64,
	read_offset: u64,
	/// Tags of DRAIN requests not answered yet, acknowledged together once the
	/// buffered audio has played out (`pa_memblockq` not readable). While any
	/// is pending, prebuffering is disabled (`pa_memblockq_prebuf_disable`) so
	/// a tail shorter than the prebuffer still plays. Draining keeps the
	/// stream and its credit: clients write again after a drain.
	drains: Vec<u32>,
	/// An underflow was reported and no audio has played since; PulseAudio
	/// reports each underrun once.
	underrun: bool,
}

struct Client {
	id: u32,
	socket: mio::net::UnixStream,
	protocol_version: u16,
	props: Option<pulse::Props>,
	incoming: BytesMut,
	outgoing: BytesMut,
	/// Reusable serialization scratch buffer for `commands::write_reply`.
	reply_scratch: Vec<u8>,
	writable_registered: bool,
	playback_streams: BTreeMap<u32, PlaybackStream>,
	record_streams: BTreeMap<u32, record::RecordStream>,
}

/// Outcome of attempting to flush a client's outgoing buffer.
enum FlushResult {
	/// Buffer fully drained; socket is idle.
	Done,
	/// Socket send buffer is full; retry when the socket becomes writable.
	Blocked,
	/// Socket write failed (peer gone, etc.); the client should be dropped.
	Dead,
}

impl Client {
	/// Write as much of the outgoing buffer to the socket as possible.
	///
	/// `WouldBlock` is not an error: the remainder stays buffered and the
	/// caller arms `WRITABLE` interest. A real write error only ever kills the
	/// offending client, never the server.
	fn flush(&mut self) -> FlushResult {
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
}

/// Adapter that lets the `pulseaudio` protocol writers append directly into a
/// client's outgoing buffer instead of hitting a nonblocking socket.
struct ClientWriter<'a>(&'a mut BytesMut);

impl std::io::Write for ClientWriter<'_> {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.0.extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

struct ServerState {
	server_info: pulse::ServerInfo,
	sinks: Vec<pulse::SinkInfo>,
	default_format_info: pulse::FormatInfo,
	next_playback_channel_index: u32,
	next_stream_index: u32,
	sink_volume: Vec<f32>,
	sink_muted: bool,
	capture_channels: u8,
	capture_spec: pulse::SampleSpec,
	/// The microphone source; empty when the microphone is off.
	sources: Vec<pulse::SourceInfo>,
	next_record_channel_index: u32,
	source_volume: f32,
	source_muted: bool,
	/// Source frames per clock tick.
	tick_frames: usize,
}

pub(crate) struct PulseServer {
	generation: AuthorizationGeneration,
	/// Counts underruns for management telemetry.
	counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
	listener: UnixListener,
	poll: mio::Poll,
	clock: super::interval_timer::IntervalTimer,
	clock_rate_hz: u32,

	frame_tx: super::AudioFrameSender,
	frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	spare_frame: Option<AudioFrame>,
	/// Reusable scratch buffer used to drain playback streams while no client
	/// wants encoded audio (`!demand.wanted()`), avoiding waking `audio-encode`.
	discard_buf: Vec<f32>,
	demand: crate::session::stream::MediaDemand,
	/// Reusable scratch list of client tokens flushed each audio clock tick.
	flush_tokens: Vec<mio::Token>,

	clients: BTreeMap<mio::Token, Client>,
	server_state: ServerState,
	reconfigure_rx: crossbeam_channel::Receiver<PulseReconfigure>,

	/// The client's microphone, played by the microphone source.
	microphone: Option<MicrophoneFeed>,
	microphone_tick: Vec<f32>,

	epoch: time::Instant,
}

/// Serialize a PulseAudio `Command::Request` directly into `outgoing` via a
/// stack buffer instead of `pulse::write_command_message`'s `Cursor<Vec<u8>>`,
/// eliminating per-tick `malloc`/`realloc`/`free` churn at 200 Hz.
fn write_request_message(
	outgoing: &mut BytesMut,
	channel: u32,
	length: u32,
	protocol_version: u16,
) -> Result<(), pulse::ProtocolError> {
	let mut payload = [0u8; 64];
	let mut cursor = Cursor::new(&mut payload[..]);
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
fn pop_missing(missing: &mut i64, requested: &mut i64, min_req: usize, in_prebuf: bool) -> usize {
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
	fn prebuf_force(&mut self) {
		if !self.drains.is_empty() {
			return;
		}
		let pre_buffering = u64::from(self.buffer_attr.pre_buffering);
		if pre_buffering == 0 {
			return;
		}
		let needed = pre_buffering.saturating_sub(self.buffer.len_bytes() as u64);
		self.state = if needed > 0 {
			StreamState::Prebuffering(needed)
		} else {
			StreamState::Playing
		};
	}
}

impl PulseServer {
	#[allow(clippy::too_many_arguments)]
	pub fn spawn(
		listener: std::os::unix::net::UnixListener,
		_socket_path: PathBuf,
		channels: u8,
		packet_duration_ms: u32,
		frame_tx: super::AudioFrameSender,
		frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
		stop: ShutdownManager<SessionShutdownReason>,
		reconfigure_rx: crossbeam_channel::Receiver<PulseReconfigure>,
		generation: AuthorizationGeneration,
		demand: crate::session::stream::MediaDemand,
		microphone: Option<MicrophoneFeed>,
		counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
	) -> Result<(), Error> {
		listener.set_nonblocking(true)?;
		let listener = UnixListener::from_std(listener);
		let poll = mio::Poll::new()?;

		let clock_rate_hz = clock_rate_hz(packet_duration_ms)?;

		let mut clock = super::interval_timer::IntervalTimer::new()?;
		clock.set_interval(time::Duration::from_nanos(1_000_000_000 / clock_rate_hz as u64))?;

		let sink_name = std::ffi::CString::new(SINK_NAME).unwrap();

		let capture_spec = pulse::SampleSpec {
			format: pulse::SampleFormat::Float32Le,
			channels,
			sample_rate: CAPTURE_SAMPLE_RATE,
		};

		let channel_map = sink_channel_map(channels);

		let port_name = match channels {
			6 => "Surround 5.1 Output",
			8 => "Surround 7.1 Output",
			_ => "Stereo Output",
		};

		let mut dummy_sink = pulse::SinkInfo::new_dummy(1);
		dummy_sink.name = sink_name.clone();
		dummy_sink.description = Some(std::ffi::CString::new("Moonshine virtual output").unwrap());
		dummy_sink.sample_spec = capture_spec;
		dummy_sink.channel_map = channel_map;
		dummy_sink.cvolume = pulse::ChannelVolume::norm(channels);

		let server_info = pulse::ServerInfo {
			server_name: Some(std::ffi::CString::new("Moonshine").unwrap()),
			server_version: Some(std::ffi::CString::new(env!("CARGO_PKG_VERSION")).unwrap()),
			host_name: Some(std::ffi::CString::new("moonshine").unwrap()),
			default_sink_name: Some(sink_name.clone()),
			default_source_name: Some(
				std::ffi::CString::new(if microphone.is_some() { record::SOURCE_NAME } else { "" }).unwrap(),
			),
			sample_spec: capture_spec,
			channel_map,
			..Default::default()
		};

		dummy_sink.ports[0].name = std::ffi::CString::new(port_name).unwrap();
		dummy_sink.ports[0].port_type = pulse::port_info::PortType::Network;
		dummy_sink.ports[0].description = Some(std::ffi::CString::new("virtual output").unwrap());

		let channel_map_str = sink_channel_map_names(channels);

		let mut format_props = pulse::Props::new();
		format_props.set(
			pulse::Prop::FormatChannels,
			std::ffi::CString::new(channels.to_string()).unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatChannelMap,
			std::ffi::CString::new(channel_map_str).unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatSampleFormat,
			std::ffi::CString::new("float32le").unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatRate,
			std::ffi::CString::new(CAPTURE_SAMPLE_RATE.to_string()).unwrap(),
		);

		let default_format_info = pulse::FormatInfo {
			encoding: pulse::FormatEncoding::Pcm,
			props: format_props,
		};

		dummy_sink.formats[0] = default_format_info.clone();

		let server = Self {
			generation,
			counters,
			listener,
			poll,
			clock,
			clock_rate_hz,
			frame_tx,
			frame_recycle_rx,
			spare_frame: None,
			discard_buf: Vec::new(),
			demand,
			flush_tokens: Vec::new(),
			clients: BTreeMap::new(),
			server_state: ServerState {
				server_info,
				sinks: vec![dummy_sink],
				default_format_info,
				next_playback_channel_index: 0,
				next_stream_index: 0,
				sink_volume: vec![1.0; channels as usize],
				sink_muted: false,
				capture_channels: channels,
				capture_spec,
				sources: if microphone.is_some() {
					vec![record::source_info()]
				} else {
					Vec::new()
				},
				next_record_channel_index: 0,
				source_volume: 1.0,
				source_muted: false,
				tick_frames: (CAPTURE_SAMPLE_RATE / clock_rate_hz) as usize,
			},
			reconfigure_rx,
			microphone,
			microphone_tick: Vec::new(),
			epoch: time::Instant::now(),
		};

		// The server owns the fixed-name Pulse socket; the next session may bind
		// it only after this worker has exited.
		let worker = crate::session::lifecycle::WorkerGuard::register(&stop, SessionShutdownReason::PulseServerStopped)
			.map_err(|()| std::io::Error::other("session stopped before the PulseAudio server started"))?;
		std::thread::Builder::new()
			.name("pulse-server".to_string())
			.spawn(move || {
				let _worker = worker;
				if let Err(e) = server.run(stop) {
					tracing::error!("PulseServer error: {e}");
				}
			})?;

		Ok(())
	}

	fn run(mut self, stop: ShutdownManager<SessionShutdownReason>) -> Result<(), Error> {
		let mut next_client_token = 1024u64;

		self.poll.registry().register(
			&mut mio::unix::SourceFd(&self.clock.as_raw_fd()),
			CLOCK,
			mio::Interest::READABLE,
		)?;
		self.poll
			.registry()
			.register(&mut self.listener, LISTENER, mio::Interest::READABLE)?;

		let mut events = mio::Events::with_capacity(1024);
		// Clients whose last receive pass stopped at the budget.
		let mut rescheduled: Vec<mio::Token> = Vec::new();

		loop {
			while let Ok(request) = self.reconfigure_rx.try_recv() {
				let result = if request.reconfigure_capture {
					self.reconfigure(request.channels, request.packet_duration_ms)
				} else {
					Ok(())
				};
				if result.is_ok() {
					// Retain Pulse sockets, but discard buffered PCM and resampler
					// history (`pa_memblockq_flush_read`): the discarded bytes become
					// demand and the stream prebuffers again.
					for client in self.clients.values_mut() {
						for stream in client.playback_streams.values_mut() {
							stream.missing += stream.buffer.len_bytes() as i64;
							stream.read_offset = stream.write_offset;
							stream.buffer.clear();
							if matches!(stream.state, StreamState::Playing | StreamState::Prebuffering(_)) {
								stream.prebuf_force();
							}
						}
					}
					self.spare_frame = None;
					self.generation = request.generation;
				}
				let _ = request.applied.send(result.map_err(|error| error.to_string()));
			}

			let timeout = if rescheduled.is_empty() {
				time::Duration::from_millis(50)
			} else {
				time::Duration::ZERO
			};
			match self.poll.poll(&mut events, Some(timeout)) {
				Ok(_) => (),
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(e) => return Err(e.into()),
			}

			if stop.is_shutdown_triggered() {
				return Ok(());
			}

			for event in events.iter() {
				match event.token() {
					CLOCK => {
						// A wakeup can race its own drain and find no expirations
						// left to read (EAGAIN); skip the tick, don't kill the session.
						match self.clock.read() {
							Ok(_) => self.clock_tick()?,
							Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
							Err(e) => return Err(e.into()),
						}
					},
					LISTENER => loop {
						let (mut socket, _) = match self.listener.accept() {
							Ok(conn) => conn,
							Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
							Err(e) => return Err(e.into()),
						};
						let id = next_client_token as u32;
						let token = mio::Token(next_client_token as usize);
						next_client_token += 1;

						tracing::debug!("PulseAudio client connected (id={})", id);

						self.poll
							.registry()
							.register(&mut socket, token, mio::Interest::READABLE)?;

						self.clients.insert(
							token,
							Client {
								id,
								socket,
								protocol_version: pulse::MAX_VERSION,
								props: None,
								incoming: BytesMut::new(),
								outgoing: BytesMut::new(),
								reply_scratch: Vec::new(),
								writable_registered: false,
								playback_streams: BTreeMap::new(),
								record_streams: BTreeMap::new(),
							},
						);
					},
					// A closed peer may still have complete requests buffered:
					// read them, then remove the client at end of stream.
					client_token
						if (event.is_readable() || event.is_read_closed())
							&& self.clients.contains_key(&client_token) =>
					{
						if self.service_client(client_token) && !rescheduled.contains(&client_token) {
							rescheduled.push(client_token);
						}
						if event.is_writable() {
							self.flush_client(client_token);
						}
					},
					client_token if event.is_writable() => {
						self.flush_client(client_token);
					},
					_ => (),
				}
			}

			// Continue clients that used their budget, after this round's events.
			for client_token in std::mem::take(&mut rescheduled) {
				if self.clients.contains_key(&client_token) && self.service_client(client_token) {
					rescheduled.push(client_token);
				}
			}
		}
	}

	/// One receive pass for a readable client. Removes it at end of stream or
	/// on error; returns whether it must be continued (budget exhausted).
	fn service_client(&mut self, client_token: mio::Token) -> bool {
		let outcome = self.recv(client_token);
		let remove = match &outcome {
			Ok(Received::Budget) => return true,
			Ok(Received::Drained) => false,
			Ok(Received::Closed) => {
				tracing::debug!(token = client_token.0, "PulseAudio client ended its stream");
				true
			},
			Err(e) => {
				tracing::error!("PulseAudio client error: {:#}", e);
				true
			},
		};
		if remove && let Some(mut client) = self.clients.remove(&client_token) {
			tracing::debug!("PulseAudio client disconnected (id={})", client.id);
			let _ = self.poll.registry().deregister(&mut client.socket);
		}
		false
	}

	fn reconfigure(&mut self, channels: u8, packet_duration_ms: u32) -> Result<(), Error> {
		let channels = match channels {
			6 | 8 => channels,
			_ => 2,
		};
		let clock_rate_hz = clock_rate_hz(packet_duration_ms)?;
		self.clock
			.set_interval(time::Duration::from_nanos(1_000_000_000 / u64::from(clock_rate_hz)))?;
		self.clock_rate_hz = clock_rate_hz;
		let tick_frames = (CAPTURE_SAMPLE_RATE / clock_rate_hz) as usize;
		if tick_frames != self.server_state.tick_frames {
			self.server_state.tick_frames = tick_frames;
			for client in self.clients.values_mut() {
				for stream in client.record_streams.values_mut() {
					stream.flush();
					if let Err(error) = stream.set_tick_frames(tick_frames) {
						tracing::error!(%error, "Cannot follow the new packet duration; muting a record stream");
						stream.muted = true;
					}
				}
			}
		}
		if channels == self.server_state.capture_channels {
			return Ok(());
		}

		let channel_map = sink_channel_map(channels);
		let capture_spec = pulse::SampleSpec {
			format: pulse::SampleFormat::Float32Le,
			channels,
			sample_rate: CAPTURE_SAMPLE_RATE,
		};
		// Playback wire formats remain valid: rebuild their output conversion,
		// retaining Pulse sockets and per-client negotiated source formats.
		for client in self.clients.values_mut() {
			for stream in client.playback_streams.values_mut() {
				stream.missing += stream.buffer.len_bytes() as i64;
				stream.read_offset = stream.write_offset;
				stream.buffer.reconfigure_output(capture_spec);
				stream.volume.resize(channels as usize, 1.0);
			}
		}
		self.server_state.capture_channels = channels;
		self.server_state.capture_spec = capture_spec;
		self.server_state.server_info.sample_spec = capture_spec;
		self.server_state.server_info.channel_map = channel_map;
		self.server_state.sink_volume = vec![1.0; channels as usize];
		let channel_map_str = sink_channel_map_names(channels);
		let mut format_props = pulse::Props::new();
		format_props.set(
			pulse::Prop::FormatChannels,
			std::ffi::CString::new(channels.to_string()).unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatChannelMap,
			std::ffi::CString::new(channel_map_str).unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatSampleFormat,
			std::ffi::CString::new("float32le").unwrap(),
		);
		format_props.set(
			pulse::Prop::FormatRate,
			std::ffi::CString::new(CAPTURE_SAMPLE_RATE.to_string()).unwrap(),
		);
		self.server_state.default_format_info = pulse::FormatInfo {
			encoding: pulse::FormatEncoding::Pcm,
			props: format_props,
		};
		if let Some(sink) = self.server_state.sinks.first_mut() {
			sink.sample_spec = capture_spec;
			sink.channel_map = channel_map;
			sink.cvolume = pulse::ChannelVolume::norm(channels);
			sink.formats[0] = self.server_state.default_format_info.clone();
		}
		self.spare_frame = None;
		self.epoch = time::Instant::now();
		tracing::info!(channels, packet_duration_ms, "Reconfigured live PulseAudio capture");
		Ok(())
	}

	/// Read and handle a client's requests until its socket would block, its
	/// stream ends or the read budget is used. A zero-byte read is the end of
	/// stream: complete requests already buffered are handled, an incomplete
	/// one is discarded, and the caller removes the client.
	fn recv(&mut self, client_token: mio::Token) -> Result<Received, Error> {
		let result = (|| -> Result<Received, Error> {
			let client = self.clients.get_mut(&client_token).unwrap();

			let mut read_size;
			let mut budget = READ_BUDGET;

			loop {
				// Handle every complete request already buffered.
				loop {
					if client.incoming.len() < pulse::DESCRIPTOR_SIZE {
						read_size = READ_SCRATCH_SIZE;
						break;
					}

					let desc = pulse::read_descriptor(&mut Cursor::new(&client.incoming[..pulse::DESCRIPTOR_SIZE]))?;

					// Guard against excessively large payloads (max 4 MiB).
					const MAX_PAYLOAD_SIZE: u32 = 4 * 1024 * 1024;
					if desc.length > MAX_PAYLOAD_SIZE {
						return Err(format!("payload too large: {} bytes", desc.length).into());
					}

					let frame_len = pulse::DESCRIPTOR_SIZE + desc.length as usize;
					if client.incoming.len() < frame_len {
						read_size = frame_len - client.incoming.len();
						break;
					}

					// Borrow the framed payload in place and `advance()` instead of
					// `split_to().freeze()` so `client.incoming` stays uniquely owned
					// and reuses its backing allocation without reallocating.
					if desc.channel == u32::MAX {
						let parsed = pulse::Command::read_tag_prefixed(
							&mut Cursor::new(&client.incoming[pulse::DESCRIPTOR_SIZE..frame_len]),
							client.protocol_version,
						);
						client.incoming.advance(frame_len);

						let (seq, cmd) = match parsed {
							Err(pulse::ProtocolError::Unimplemented(seq, cmd)) => {
								tracing::warn!("Unimplemented PA command: {:?}", cmd);
								pulse::write_error(
									&mut ClientWriter(&mut client.outgoing),
									seq,
									&pulse::PulseError::NotImplemented,
								)?;
								continue;
							},
							v => v.map_err(|e| -> Error { format!("decoding command: {e}").into() })?,
						};

						match commands::handle_command(client, &mut self.server_state, seq, cmd) {
							Ok(()) => (),
							Err(e) => {
								let _ = pulse::write_error(
									&mut ClientWriter(&mut client.outgoing),
									seq,
									&pulse::PulseError::Internal,
								);
								return Err(e);
							},
						}
					} else {
						let write_result = commands::handle_stream_write(
							&mut client.playback_streams,
							&mut client.outgoing,
							client.protocol_version,
							desc,
							&client.incoming[pulse::DESCRIPTOR_SIZE..frame_len],
						);
						client.incoming.advance(frame_len);
						write_result?;
					}

					// Replies a client does not read are bounded while it is being
					// served, not only after its socket drains.
					if client.outgoing.len() > MAX_OUTGOING_BUFFER {
						return Err(format!(
							"client {} is not reading its replies (outgoing buffer exceeds {MAX_OUTGOING_BUFFER} B)",
							client.id
						)
						.into());
					}
				}

				if budget == 0 {
					return Ok(Received::Budget);
				}
				let size = read_size.min(budget).min(READ_SCRATCH_SIZE);
				if client.incoming.is_empty() {
					// Reclaim any leading advanced prefix before reserving so
					// the backing buffer is reused without shifting or growing.
					client.incoming.clear();
				}
				client.incoming.reserve(size);
				let old_len = client.incoming.len();
				let spare = &mut client.incoming.spare_capacity_mut()[..size];
				let n = match rustix::io::read(&client.socket, spare) {
					Ok((init, _)) => init.len(),
					Err(errno) => {
						let e = std::io::Error::from(errno);
						if e.kind() == std::io::ErrorKind::WouldBlock {
							return Ok(Received::Drained);
						}
						if e.kind() == std::io::ErrorKind::Interrupted {
							continue;
						}
						// The peer closed with unread replies queued: an ordinary
						// disconnect, ended like EOF rather than reported as an error.
						if ends_stream(&e) {
							return Ok(Received::Closed);
						}
						return Err(format!("recv error: {e}").into());
					},
				};
				if n == 0 {
					if !client.incoming.is_empty() {
						tracing::debug!(
							bytes = client.incoming.len(),
							"PulseAudio client ended its stream inside a request"
						);
					}
					return Ok(Received::Closed);
				}
				// SAFETY: `rustix::io::read` initialized the first `n` bytes of
				// `spare` (`n <= size <= spare_capacity_mut().len()`).
				unsafe { client.incoming.set_len(old_len + n) };
				budget -= n;
			}
		})();

		if result.is_ok() {
			self.flush_client(client_token);
		}

		result
	}

	/// Flush a client's pending outgoing data, managing `WRITABLE` interest and
	/// dropping clients that are stuck or whose socket has failed.
	fn flush_client(&mut self, client_token: mio::Token) {
		let remove = {
			let client = match self.clients.get_mut(&client_token) {
				Some(client) => client,
				None => return,
			};

			if client.outgoing.len() > MAX_OUTGOING_BUFFER {
				tracing::warn!(
					"PulseAudio client {} is stuck (outgoing buffer {} B exceeds cap), dropping",
					client.id,
					MAX_OUTGOING_BUFFER,
				);
				true
			} else {
				match client.flush() {
					FlushResult::Done => {
						if client.writable_registered {
							client.writable_registered = false;
							let _ = self.poll.registry().reregister(
								&mut client.socket,
								client_token,
								mio::Interest::READABLE,
							);
						}
						false
					},
					FlushResult::Blocked => {
						if !client.writable_registered {
							client.writable_registered = true;
							let _ = self.poll.registry().reregister(
								&mut client.socket,
								client_token,
								mio::Interest::READABLE | mio::Interest::WRITABLE,
							);
						}
						false
					},
					FlushResult::Dead => true,
				}
			}
		};

		if remove && let Some(mut client) = self.clients.remove(&client_token) {
			tracing::debug!("PulseAudio client disconnected (id={})", client.id);
			let _ = self.poll.registry().deregister(&mut client.socket);
		}
	}

	fn clock_tick(&mut self) -> Result<(), Error> {
		let capture_ts = self.epoch.elapsed().as_millis() as u64;
		let channels = self.server_state.capture_channels as u32;
		let num_frames = CAPTURE_SAMPLE_RATE / self.clock_rate_hz;
		let encode_len = (num_frames * channels) as usize;
		let demand_wanted = self.demand.wanted();

		let mut frame = if demand_wanted {
			let frame = match self.frame_recycle_rx.try_recv() {
				Ok(mut frame) => {
					frame.buf.resize(encode_len, 0.0);
					frame.buf.fill(0.0);
					frame
				},
				Err(crossbeam_channel::TryRecvError::Empty) => {
					if let Some(mut frame) = self.spare_frame.take() {
						frame.buf.resize(encode_len, 0.0);
						frame.buf.fill(0.0);
						frame
					} else {
						// Recycle pool temporarily exhausted; allocate a fresh frame to avoid
						// deadlocking the encoder which is blocked on frame_rx.recv().
						AudioFrame {
							buf: vec![0.0; encode_len],
							generation: self.generation,
							capture_ts_ms: 0,
						}
					}
				},
				Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
			};
			Some(frame)
		} else {
			if self.discard_buf.len() != encode_len {
				self.discard_buf.resize(encode_len, 0.0);
			}
			self.discard_buf.fill(0.0);
			None
		};
		let mix_buf: &mut [f32] = match frame.as_mut() {
			Some(frame) => &mut frame.buf,
			None => &mut self.discard_buf,
		};

		for client in self.clients.values_mut() {
			for (id, stream) in client.playback_streams.iter_mut() {
				// ── Drain phase ─────────────────────────────────────────────────────
				// Only playing streams consume audio data each tick; Prebuffering
				// and Corked streams do not drain.
				if stream.state == StreamState::Playing {
					let buffer_len = stream.buffer.len_bytes();
					let volume = if stream.muted {
						&ZERO_VOL[..stream.volume.len()]
					} else {
						&stream.volume[..]
					};
					// A draining stream plays whatever is left, padded with silence.
					let draining = !stream.drains.is_empty();
					let drained = stream
						.buffer
						.drain_and_mix(num_frames as usize, mix_buf, volume, draining);

					if !drained {
						// Buffer underrun: notify client and (re-)enter prebuffering.
						if !stream.underrun {
							tracing::warn!("Buffer underrun for stream {}", id);
							self.counters.record_audio_underrun();
							pulse::write_command_message(
								&mut ClientWriter(&mut client.outgoing),
								u32::MAX,
								&pulse::Command::Underflow(pulse::Underflow {
									channel: *id,
									offset: 0,
								}),
								client.protocol_version,
							)?;
							stream.underrun = true;
						}
						// Accounting is unchanged: any demand not yet covered by
						// the client's credit is requested below, this tick.
						stream.prebuf_force();
						// Fall through to REQUEST phase — do NOT continue.
					} else {
						stream.underrun = false;
						// Successful drain: accumulate demand.
						// Mirrors pa_memblockq::read_index_changed → missing += delta.
						let read_len = buffer_len - stream.buffer.len_bytes();
						stream.read_offset += read_len as u64;
						stream.played_bytes += read_len as u64;
						stream.missing += read_len as i64;

						if draining && stream.buffer.available_frames() == 0 {
							// Less than one output frame is left: discard it.
							let rest = stream.buffer.len_bytes();
							stream.buffer.clear();
							stream.read_offset += rest as u64;
							stream.missing += rest as i64;
							for tag in std::mem::take(&mut stream.drains) {
								pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), tag)?;
							}
							// Further writes prebuffer again, as after an underrun.
							stream.prebuf_force();
						}
					}
				}

				// A stream waiting to fill does not consume, so the drain above
				// will not create more demand. Ask for a full mix buffer anyway.
				if stream.drains.is_empty() && matches!(stream.state, StreamState::Prebuffering(_)) {
					stream.ensure_writable_quantum();
				}

				// ── Request phase ────────────────────────────────────────────────────
				// Issue a REQUEST if enough demand has accumulated.
				// Draining streams are excluded — they are emptying, not refilling.
				if stream.drains.is_empty() {
					let min_req = stream.buffer_attr.minimum_request_length as usize;
					let in_prebuf = matches!(stream.state, StreamState::Prebuffering(_));
					let req = pop_missing(&mut stream.missing, &mut stream.requested, min_req, in_prebuf);
					if req > 0 {
						write_request_message(&mut client.outgoing, *id, req as u32, client.protocol_version)?;
					}
				}
			}
		}

		self.record_tick(num_frames as usize)?;

		// Flush pending output only for clients that actually queued replies.
		// WouldBlock is handled gracefully (buffered + WRITABLE interest); a
		// stuck client is dropped, never the whole server.
		let mut tokens = std::mem::take(&mut self.flush_tokens);
		tokens.clear();
		tokens.extend(
			self.clients
				.iter()
				.filter(|(_, client)| !client.outgoing.is_empty())
				.map(|(&token, _)| token),
		);
		for &token in &tokens {
			self.flush_client(token);
		}
		self.flush_tokens = tokens;

		if let Some(mut frame) = frame {
			// Apply sink-level volume.
			if self.server_state.sink_muted {
				frame.buf.fill(0.0);
			} else if self.server_state.sink_volume.iter().any(|&v| v != 1.0) {
				let vol = &self.server_state.sink_volume;
				for (i, sample) in frame.buf.iter_mut().enumerate() {
					*sample *= vol[i % vol.len()];
				}
			}

			frame.capture_ts_ms = capture_ts;
			frame.generation = self.generation;
			match self.frame_tx.try_send(frame) {
				Ok(()) => {},
				Err(crossbeam_channel::TrySendError::Full(frame)) => {
					// Encoder is behind; stash the frame so we don't lose the allocation.
					self.spare_frame = Some(frame);
				},
				Err(crossbeam_channel::TrySendError::Disconnected(_)) => return Ok(()),
			}
		}

		Ok(())
	}
}

impl PulseServer {
	/// Play one tick of the microphone to every running record stream. The
	/// feed is drained every tick, recorded or not, so it never holds old audio.
	fn record_tick(&mut self, frames: usize) -> Result<(), Error> {
		let Some(feed) = &self.microphone else {
			return Ok(());
		};
		self.microphone_tick.resize(frames, 0.0);
		feed.pull(&mut self.microphone_tick);
		if self.server_state.source_muted {
			self.microphone_tick.fill(0.0);
		} else if self.server_state.source_volume != 1.0 {
			let volume = self.server_state.source_volume;
			self.microphone_tick.iter_mut().for_each(|sample| *sample *= volume);
		}
		for client in self.clients.values_mut() {
			for (&channel, stream) in client.record_streams.iter_mut() {
				if stream.corked {
					continue;
				}
				if let Some(chunk) = stream.push(&self.microphone_tick) {
					pulse::write_memblock(&mut ClientWriter(&mut client.outgoing), channel, &chunk, 0)?;
				}
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod epoch_tests {
	use super::*;
	#[tokio::test]
	async fn same_mode_duration_and_layout_resumes_retain_pulse_connection() {
		use std::io::Read;
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let (frame_tx, frame_rx) = super::super::audio_frame_channel(3);
		let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
		let (commands, command_rx) = crossbeam_channel::unbounded();
		let stop = ShutdownManager::new();
		PulseServer::spawn(
			listener,
			path.clone(),
			2,
			5,
			frame_tx,
			recycle_rx,
			stop.clone(),
			command_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			None,
			Default::default(),
		)
		.unwrap();
		let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
		client.set_nonblocking(true).unwrap();
		tokio::time::sleep(time::Duration::from_millis(30)).await;
		for (index, (channels, duration, changed)) in
			[(2, 5, false), (2, 10, true), (6, 10, true), (8, 5, true), (2, 5, true)]
				.into_iter()
				.enumerate()
		{
			let generation = index as u64 + 2;
			let (applied, waiting) = tokio::sync::oneshot::channel();
			commands
				.send(PulseReconfigure {
					generation: AuthorizationGeneration::new(generation),
					reconfigure_capture: changed,
					channels,
					packet_duration_ms: duration,
					applied,
				})
				.unwrap();
			tokio::time::timeout(time::Duration::from_secs(1), waiting)
				.await
				.unwrap()
				.unwrap()
				.unwrap();
			let error = client.read(&mut [0; 1]).unwrap_err();
			assert_eq!(
				error.kind(),
				std::io::ErrorKind::WouldBlock,
				"Pulse socket remains connected"
			);
			// The capture producer stamps its generation and negotiated frame size.
			let frame = tokio::task::spawn_blocking({
				let rx = frame_rx.clone();
				move || {
					loop {
						let f = rx.recv_timeout(time::Duration::from_secs(1)).unwrap();
						if f.generation == AuthorizationGeneration::new(generation) {
							break f;
						}
					}
				}
			})
			.await
			.unwrap();
			assert_eq!(frame.buf.len(), 48 * duration as usize * channels as usize);
		}
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		stop.wait_shutdown_complete().await;
	}

	#[tokio::test]
	async fn pulse_skips_encoder_frames_when_media_demand_is_off() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let (frame_tx, frame_rx) = super::super::audio_frame_channel(3);
		let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
		let (_commands, command_rx) = crossbeam_channel::unbounded();
		let stop = ShutdownManager::new();
		let demand = crate::session::stream::MediaDemand::new();
		demand.set(false);
		PulseServer::spawn(
			listener,
			path,
			2,
			5,
			frame_tx,
			recycle_rx,
			stop.clone(),
			command_rx,
			AuthorizationGeneration::new(1),
			demand.clone(),
			None,
			Default::default(),
		)
		.unwrap();
		// Several 5 ms ticks pass with demand off: nothing should be pushed to the encoder.
		let rx = frame_rx.clone();
		let skipped = tokio::task::spawn_blocking(move || rx.recv_timeout(time::Duration::from_millis(35)))
			.await
			.unwrap();
		assert!(matches!(skipped, Err(crossbeam_channel::RecvTimeoutError::Timeout)));
		// Turning demand back on immediately resumes encoder frame delivery.
		demand.set(true);
		let frame = tokio::task::spawn_blocking(move || frame_rx.recv_timeout(time::Duration::from_secs(1)))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(frame.buf.len(), 48 * 5 * 2);
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		stop.wait_shutdown_complete().await;
	}
}

/// Review 2026-10-05 STAB-006: a client's end of stream and a client that never
/// stops writing must not trap the server's single thread. Each case is judged
/// by whether the server still serves reconfiguration, capture ticks and stop.
#[cfg(test)]
mod receive_tests {
	use super::*;
	use std::io::{Read, Write};
	use std::os::unix::net::UnixStream;

	struct Server {
		_dir: tempfile::TempDir,
		path: PathBuf,
		frames: super::super::AudioFrameReceiver,
		_recycle: crossbeam_channel::Sender<AudioFrame>,
		commands: crossbeam_channel::Sender<PulseReconfigure>,
		stop: ShutdownManager<SessionShutdownReason>,
		generation: AuthorizationGeneration,
	}

	impl Server {
		fn spawn() -> Self {
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("native");
			let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
			let (frame_tx, frames) = super::super::audio_frame_channel(3);
			let (recycle, recycle_rx) = crossbeam_channel::bounded(3);
			let (commands, command_rx) = crossbeam_channel::unbounded();
			let stop = ShutdownManager::new();
			PulseServer::spawn(
				listener,
				path.clone(),
				2,
				5,
				frame_tx,
				recycle_rx,
				stop.clone(),
				command_rx,
				AuthorizationGeneration::new(1),
				crate::session::stream::MediaDemand::new(),
				None,
				Default::default(),
			)
			.unwrap();
			Self {
				_dir: dir,
				path,
				frames,
				_recycle: recycle,
				commands,
				stop,
				generation: AuthorizationGeneration::new(1),
			}
		}

		/// The event loop still answers a reconfiguration and still produces
		/// capture frames for it.
		async fn responsive(&mut self) -> bool {
			self.generation.advance();
			let generation = self.generation;
			let (applied, waiting) = tokio::sync::oneshot::channel();
			self.commands
				.send(PulseReconfigure {
					generation,
					reconfigure_capture: false,
					channels: 2,
					packet_duration_ms: 5,
					applied,
				})
				.unwrap();
			if !matches!(
				tokio::time::timeout(time::Duration::from_secs(2), waiting).await,
				Ok(Ok(Ok(())))
			) {
				return false;
			}
			let frames = self.frames.clone();
			tokio::task::spawn_blocking(move || {
				let deadline = time::Instant::now() + time::Duration::from_secs(2);
				while let Some(left) = deadline.checked_duration_since(time::Instant::now()) {
					match frames.recv_timeout(left) {
						Ok(frame) if frame.generation == generation => return true,
						Ok(_) => {},
						Err(_) => return false,
					}
				}
				false
			})
			.await
			.unwrap()
		}

		async fn stop(self) -> bool {
			self.stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			tokio::time::timeout(time::Duration::from_secs(2), self.stop.wait_shutdown_complete())
				.await
				.is_ok()
		}
	}

	fn command(seq: u32, command: &pulse::Command) -> Vec<u8> {
		let mut message = Vec::new();
		pulse::write_command_message(&mut message, seq, command, pulse::MAX_VERSION).unwrap();
		message
	}

	fn descriptor(length: u32, channel: u32) -> Vec<u8> {
		let mut bytes = [0u8; pulse::DESCRIPTOR_SIZE];
		pulse::encode_descriptor(
			&mut bytes,
			&pulse::Descriptor {
				length,
				channel,
				offset: 0,
				flags: pulse::DescriptorFlags::empty(),
			},
		);
		bytes.to_vec()
	}

	/// A client that disconnects with replies unread (the server then sees a
	/// connection reset) is an ordinary disconnect, not a client error.
	#[test]
	fn connection_resets_end_the_stream() {
		for kind in [
			std::io::ErrorKind::ConnectionReset,
			std::io::ErrorKind::BrokenPipe,
			std::io::ErrorKind::ConnectionAborted,
		] {
			assert!(super::ends_stream(&std::io::Error::from(kind)), "{kind:?}");
		}
		assert!(!super::ends_stream(&std::io::Error::from(
			std::io::ErrorKind::InvalidData
		)));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_client_vanishing_with_unread_replies_is_removed() {
		let mut server = Server::spawn();
		let mut client = UnixStream::connect(&server.path).unwrap();
		client
			.write_all(&command(1, &pulse::Command::GetServerInfo).repeat(64))
			.unwrap();
		assert!(server.responsive().await);
		drop(client);
		assert!(server.responsive().await, "the server keeps serving after the reset");
		assert!(server.stop().await);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn end_of_stream_in_any_receive_state_removes_the_client() {
		let complete = command(1, &pulse::Command::GetServerInfo);
		let cases: [(&str, Vec<u8>); 4] = [
			("empty", Vec::new()),
			("partial descriptor", descriptor(100, u32::MAX)[..5].to_vec()),
			("partial payload", [descriptor(100, u32::MAX), vec![0; 10]].concat()),
			("complete command", complete),
		];
		for (name, bytes) in cases {
			let mut server = Server::spawn();
			let mut client = UnixStream::connect(&server.path).unwrap();
			assert!(server.responsive().await, "{name}: fixture");
			client.write_all(&bytes).unwrap();
			client.shutdown(std::net::Shutdown::Write).unwrap();
			assert!(
				server.responsive().await,
				"review 2026-10-05 STAB-006: {name} followed by EOF stalled the PulseAudio server"
			);
			// A complete request before the EOF is still answered, then the
			// server closes its side.
			client.set_read_timeout(Some(time::Duration::from_secs(2))).unwrap();
			let mut reply = Vec::new();
			let closed = client.read_to_end(&mut reply).is_ok();
			assert!(closed, "{name}: the server closes a client that ended its stream");
			assert_eq!(
				!reply.is_empty(),
				name == "complete command",
				"{name}: {} reply bytes",
				reply.len()
			);
			assert!(server.stop().await, "{name}: stop");
		}
	}

	/// A client that keeps sending requests without reading the replies is
	/// served in bounded slices: capture and reconfiguration keep running, and
	/// the client is dropped once its unread replies exceed the cap.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_flooding_non_reading_client_cannot_starve_the_server() {
		let mut server = Server::spawn();
		let mut client = UnixStream::connect(&server.path).unwrap();
		let request = command(1, &pulse::Command::GetServerInfo);
		let batch = request.repeat(1024);
		let writer = std::thread::spawn(move || {
			let mut written = 0usize;
			while client.write_all(&batch).is_ok() {
				written += batch.len();
				if written > 1 << 30 {
					break;
				}
			}
			written
		});
		for _ in 0..3 {
			assert!(server.responsive().await, "the server kept serving while flooded");
		}
		assert!(server.stop().await);
		// The server dropped the client (or stopped): the writer ends.
		assert!(writer.join().unwrap() > 0);
	}

	/// Section 9 B/E: clients send mutated command and playback streams in
	/// arbitrary fragments and then close, half-close or stall at random. The
	/// event loop keeps reconfiguring and capturing, a well-formed client is
	/// still answered after every round, and shutdown completes.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn mutated_client_streams_cannot_stall_the_server() {
		let auth = command(
			0,
			&pulse::Command::Auth(pulse::AuthParams {
				version: pulse::MAX_VERSION,
				..Default::default()
			}),
		);
		let mut name = pulse::Props::new();
		name.set(pulse::Prop::ApplicationName, c"fuzz");
		let name = command(1, &pulse::Command::SetClientName(name));
		let create = command(
			2,
			&pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
				sample_spec: pulse::SampleSpec {
					format: pulse::SampleFormat::S16Le,
					sample_rate: 48_000,
					channels: 2,
				},
				channel_map: pulse::ChannelMap::stereo(),
				..Default::default()
			}),
		);
		let audio = [descriptor(960, 0), vec![0x40; 960]].concat();
		let info = command(3, &pulse::Command::GetServerInfo);
		let corpus = vec![
			[auth.clone(), name.clone(), info.clone()].concat(),
			[auth.clone(), name.clone(), create.clone(), audio.clone(), audio.clone()].concat(),
			[auth.clone(), create, audio.repeat(4), info.clone()].concat(),
			[descriptor(u32::MAX, u32::MAX), info.clone()].concat(),
		];
		let mut fuzz = crate::test_fuzz::Mutator::new("pulse-client");
		let mut server = Server::spawn();
		for round in 0..crate::test_fuzz::iterations(24) {
			let clients: Vec<_> = (0..4)
				.map(|_| {
					let input = fuzz.mutate(&corpus);
					let reads: Vec<Vec<u8>> = fuzz.chunks(&input).into_iter().map(<[u8]>::to_vec).collect();
					let ending = fuzz.below(3);
					let path = server.path.clone();
					tokio::task::spawn_blocking(move || {
						let mut client = UnixStream::connect(path).unwrap();
						client.set_write_timeout(Some(time::Duration::from_secs(1))).unwrap();
						for read in reads {
							if client.write_all(&read).is_err() {
								return None;
							}
						}
						match ending {
							0 => None,
							1 => {
								let _ = client.shutdown(std::net::Shutdown::Write);
								None
							},
							// Stay connected, unread, through the next checks.
							_ => Some(client),
						}
					})
				})
				.collect();
			let mut stalled = Vec::new();
			for client in clients {
				stalled.extend(client.await.unwrap());
			}
			assert!(server.responsive().await, "round {round}: event loop stalled");
			let mut healthy = UnixStream::connect(&server.path).unwrap();
			healthy.set_read_timeout(Some(time::Duration::from_secs(2))).unwrap();
			healthy.write_all(&[auth.clone(), info.clone()].concat()).unwrap();
			let mut reply = [0u8; pulse::DESCRIPTOR_SIZE];
			assert!(
				healthy.read_exact(&mut reply).is_ok(),
				"round {round}: a well-formed client was not answered"
			);
			drop(stalled);
		}
		assert!(server.stop().await, "shutdown with fuzzed clients");
	}

	/// A client that writes like Chromium (Steam's web helper, Big Picture's UI
	/// sound) is audible again after every reconnect flush. libpulse writes
	/// only while its credit (initial request + REQUESTs - writes) is positive,
	/// and Chromium writes whole buffers, overshooting a request. The server
	/// used to forget that credit when a flushed stream underflowed and
	/// re-entered prebuffering: with 512-frame buffers it then asked for
	/// `prebuf` bytes against a client still in debt, the client wrote one
	/// buffer short of `prebuf`, and a prebuffering stream never requests
	/// again. The stream stayed silent until the next reconnect.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn chromium_like_client_is_audible_after_every_resume() {
		use std::sync::Arc;
		use std::sync::atomic::{AtomicBool, Ordering};

		const BUFFER: usize = 512 * 2 * 4; // 512 frames, f32 stereo
		let mut server = Server::spawn();
		let mut client = UnixStream::connect(&server.path).unwrap();
		let auth = pulse::Command::Auth(pulse::AuthParams {
			version: pulse::MAX_VERSION,
			..Default::default()
		});
		let mut name = pulse::Props::new();
		name.set(pulse::Prop::ApplicationName, c"chromium-like");
		let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
			sample_spec: pulse::SampleSpec {
				format: pulse::SampleFormat::Float32Le,
				sample_rate: 48_000,
				channels: 2,
			},
			channel_map: pulse::ChannelMap::stereo(),
			buffer_attr: pulse::stream::BufferAttr {
				max_length: u32::MAX,
				target_length: 3 * BUFFER as u32,
				pre_buffering: u32::MAX,
				minimum_request_length: BUFFER as u32 / 2,
				fragment_size: u32::MAX,
			},
			flags: pulse::stream::StreamFlags {
				start_corked: true,
				adjust_latency: true,
				..Default::default()
			},
			..Default::default()
		});
		client
			.write_all(
				&[
					command(0, &auth),
					command(1, &pulse::Command::SetClientName(name)),
					command(2, &create),
				]
				.concat(),
			)
			.unwrap();

		let stop = Arc::new(AtomicBool::new(false));
		let player = std::thread::spawn({
			let stop = stop.clone();
			move || {
				client.set_read_timeout(Some(time::Duration::from_millis(20))).unwrap();
				let chunk = [descriptor(BUFFER as u32, 0), 0.5f32.to_le_bytes().repeat(BUFFER / 4)].concat();
				let mut credit = 0i64;
				let mut channel = None;
				while !stop.load(Ordering::Relaxed) {
					let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
					match client.read_exact(&mut message) {
						Ok(()) => {},
						Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
							continue;
						},
						Err(e) => panic!("client read: {e}"),
					}
					let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
					let start = message.len();
					message.resize(start + desc.length as usize, 0);
					client.set_read_timeout(None).unwrap();
					client.read_exact(&mut message[start..]).unwrap();
					client.set_read_timeout(Some(time::Duration::from_millis(20))).unwrap();
					match pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap()
					{
						(2, pulse::Command::Reply) => {
							let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
								&mut std::io::Cursor::new(&message),
								pulse::MAX_VERSION,
							)
							.unwrap();
							credit += i64::from(reply.requested_bytes);
							channel = Some(reply.channel);
							let uncork = pulse::Command::CorkPlaybackStream(pulse::CorkStreamParams {
								channel: reply.channel,
								cork: false,
							});
							client.write_all(&command(3, &uncork)).unwrap();
						},
						(_, pulse::Command::Request(request)) => credit += i64::from(request.length),
						_ => {},
					}
					// Chromium's write callback: whole buffers until the request is covered.
					if let Some(channel) = channel {
						assert_eq!(channel, 0, "the chunk descriptor addresses channel 0");
						while credit > 0 {
							client.write_all(&chunk).unwrap();
							credit -= BUFFER as i64;
						}
					}
				}
			}
		});

		let audible = |generation: AuthorizationGeneration, frames: super::super::AudioFrameReceiver| {
			let deadline = time::Instant::now() + time::Duration::from_secs(1);
			while let Some(left) = deadline.checked_duration_since(time::Instant::now()) {
				match frames.recv_timeout(left) {
					Ok(frame) if frame.generation == generation && frame.buf.iter().any(|v| *v > 0.1) => return true,
					Ok(_) => {},
					Err(_) => return false,
				}
			}
			false
		};
		assert!(
			tokio::task::spawn_blocking({
				let frames = server.frames.clone();
				move || audible(AuthorizationGeneration::new(1), frames)
			})
			.await
			.unwrap(),
			"the client plays before any resume"
		);
		let mut silent = Vec::new();
		for cycle in 0..60u64 {
			// Vary the flush's phase against the client's write cycle.
			tokio::time::sleep(time::Duration::from_millis(cycle * 7 % 23)).await;
			server.generation.advance();
			let generation = server.generation;
			let (applied, waiting) = tokio::sync::oneshot::channel();
			server
				.commands
				.send(PulseReconfigure {
					generation,
					reconfigure_capture: false,
					channels: 2,
					packet_duration_ms: 5,
					applied,
				})
				.unwrap();
			waiting.await.unwrap().unwrap();
			let frames = server.frames.clone();
			if !tokio::task::spawn_blocking(move || audible(generation, frames))
				.await
				.unwrap()
			{
				silent.push(cycle);
			}
		}
		stop.store(true, Ordering::Relaxed);
		player.join().unwrap();
		assert!(silent.is_empty(), "silent after resumes {silent:?}");
		assert!(server.stop().await);
	}

	/// SDL writes a whole mix buffer or nothing. A prebuffer that is still short
	/// by less than that must be asked for another full mix buffer, or the
	/// device callback never runs.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn sdl_prebuffer_shortfall_is_refilled_to_a_mix_buffer() {
		const MIXLEN: usize = 4096;
		let server = Server::spawn();
		let path = server.path.clone();
		let client = tokio::task::spawn_blocking(move || {
			let mut client = UnixStream::connect(&path).unwrap();
			client.set_read_timeout(Some(time::Duration::from_millis(500))).unwrap();
			let auth = pulse::Command::Auth(pulse::AuthParams {
				version: pulse::MAX_VERSION,
				..Default::default()
			});
			let mut name = pulse::Props::new();
			name.set(pulse::Prop::ApplicationName, c"sdl");
			let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
				sample_spec: pulse::SampleSpec {
					format: pulse::SampleFormat::Float32Le,
					sample_rate: 48_000,
					channels: 2,
				},
				channel_map: pulse::ChannelMap::stereo(),
				buffer_attr: pulse::stream::BufferAttr {
					max_length: u32::MAX,
					target_length: (MIXLEN * 4) as u32,
					pre_buffering: u32::MAX,
					minimum_request_length: MIXLEN as u32,
					fragment_size: u32::MAX,
				},
				..Default::default()
			});
			client
				.write_all(
					&[
						command(0, &auth),
						command(1, &pulse::Command::SetClientName(name)),
						command(2, &create),
					]
					.concat(),
				)
				.unwrap();

			let reply = loop {
				let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
				client.read_exact(&mut message).expect("create reply");
				let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
				let start = message.len();
				message.resize(start + desc.length as usize, 0);
				client.read_exact(&mut message[start..]).unwrap();
				let (seq, _) =
					pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap();
				if seq == 2 {
					let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
						&mut std::io::Cursor::new(&message),
						pulse::MAX_VERSION,
					)
					.unwrap();
					break reply;
				}
			};
			assert!(reply.requested_bytes as usize >= MIXLEN, "{reply:?}");
			let pre = reply.buffer_attr.pre_buffering as usize;
			let credit = reply.requested_bytes as usize;
			let leave = MIXLEN - 8;
			let write_len = credit - leave;
			assert!(
				write_len < pre,
				"credit {credit} pre {pre} would already start playback"
			);
			let payload = [
				descriptor(write_len as u32, reply.channel),
				0.5f32.to_le_bytes().repeat(write_len / 4),
			]
			.concat();
			client.write_all(&payload).unwrap();

			let mut credit = leave;
			let deadline = time::Instant::now() + time::Duration::from_secs(1);
			while credit < MIXLEN {
				assert!(time::Instant::now() < deadline, "no mix-sized request; credit {credit}");
				let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
				client.read_exact(&mut message).expect("a further request");
				let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
				let start = message.len();
				message.resize(start + desc.length as usize, 0);
				client.read_exact(&mut message[start..]).unwrap();
				let (_, command) =
					pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION).unwrap();
				if let pulse::Command::Request(request) = command {
					credit += request.length as usize;
				}
			}
			credit
		});
		let credit = client.await.unwrap();
		assert!(credit >= MIXLEN);
		assert!(server.stop().await);
	}

	/// A drain is answered exactly once: at once when nothing is buffered, and
	/// after a tail shorter than one capture tick (and than the prebuffer) has
	/// played. The stream and its write credit survive the drain, and deleting
	/// a stream with a drain pending answers that drain with an error.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn drains_finish_short_tails_and_keep_the_stream() {
		use std::sync::Arc;
		use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

		let server = Server::spawn();
		let stop = Arc::new(AtomicBool::new(false));
		// Count capture frames that carry the test signal.
		let audible = Arc::new(AtomicU32::new(0));
		let listener = std::thread::spawn({
			let (frames, stop, audible) = (server.frames.clone(), stop.clone(), audible.clone());
			move || {
				while !stop.load(Ordering::Relaxed) {
					if let Ok(frame) = frames.recv_timeout(time::Duration::from_millis(20))
						&& frame.buf.iter().any(|v| *v > 0.4)
					{
						audible.fetch_add(1, Ordering::Relaxed);
					}
				}
			}
		});
		let path = server.path.clone();
		tokio::task::spawn_blocking({
			let audible = audible.clone();
			move || {
				let mut client = UnixStream::connect(&path).unwrap();
				client.set_read_timeout(Some(time::Duration::from_secs(2))).unwrap();
				let requests = std::cell::Cell::new(0u32);
				// The next command answering `seq`, skipping stream notifications.
				let answer = |client: &mut UnixStream| -> (u32, pulse::Command, Vec<u8>) {
					let deadline = time::Instant::now() + time::Duration::from_secs(2);
					loop {
						assert!(time::Instant::now() < deadline, "no answer within 2 s");
						let mut message = vec![0u8; pulse::DESCRIPTOR_SIZE];
						client.read_exact(&mut message).expect("an answer within 2 s");
						let desc = pulse::read_descriptor(&mut std::io::Cursor::new(&message)).unwrap();
						let start = message.len();
						message.resize(start + desc.length as usize, 0);
						client.read_exact(&mut message[start..]).unwrap();
						let (seq, command) =
							pulse::read_command_message(&mut std::io::Cursor::new(&message), pulse::MAX_VERSION)
								.unwrap();
						match command {
							pulse::Command::Request(_) => requests.set(requests.get() + 1),
							pulse::Command::Started(_) | pulse::Command::Underflow(_) => {},
							command => return (seq, command, message),
						}
					}
				};
				let tail = |frames: usize| {
					[
						descriptor(frames as u32 * 8, 0),
						0.5f32.to_le_bytes().repeat(frames * 2),
					]
					.concat()
				};

				let auth = pulse::Command::Auth(pulse::AuthParams {
					version: pulse::MAX_VERSION,
					..Default::default()
				});
				let mut name = pulse::Props::new();
				name.set(pulse::Prop::ApplicationName, c"drain");
				let create = pulse::Command::CreatePlaybackStream(pulse::PlaybackStreamParams {
					sample_spec: pulse::SampleSpec {
						format: pulse::SampleFormat::Float32Le,
						sample_rate: 48_000,
						channels: 2,
					},
					channel_map: pulse::ChannelMap::stereo(),
					buffer_attr: pulse::stream::BufferAttr {
						max_length: u32::MAX,
						target_length: 48_000 * 8,
						// One second: the tails below never start playback by themselves.
						pre_buffering: 48_000 * 8,
						minimum_request_length: u32::MAX,
						fragment_size: u32::MAX,
					},
					..Default::default()
				});
				client
					.write_all(
						&[
							command(0, &auth),
							command(1, &pulse::Command::SetClientName(name)),
							command(2, &create),
						]
						.concat(),
					)
					.unwrap();
				let (seq, _, message) = loop {
					let answer = answer(&mut client);
					if answer.0 == 2 {
						break answer;
					}
				};
				assert_eq!(seq, 2);
				let (_, reply) = pulse::read_reply_message::<pulse::CreatePlaybackStreamReply>(
					&mut std::io::Cursor::new(&message),
					pulse::MAX_VERSION,
				)
				.unwrap();
				let channel = reply.channel;
				assert_eq!(channel, 0, "the tail descriptor addresses channel 0");

				// Nothing buffered: answered at once.
				client
					.write_all(&command(3, &pulse::Command::DrainPlaybackStream(channel)))
					.unwrap();
				assert!(matches!(answer(&mut client), (3, pulse::Command::Reply, _)));

				// 100 frames: less than one 5 ms tick and than the prebuffer.
				client
					.write_all(&[tail(100), command(4, &pulse::Command::DrainPlaybackStream(channel))].concat())
					.unwrap();
				assert!(matches!(answer(&mut client), (4, pulse::Command::Reply, _)));
				std::thread::sleep(time::Duration::from_millis(50));
				assert!(audible.load(Ordering::Relaxed) > 0, "the tail was played");

				// The stream still exists and asks for audio again.
				let requested = requests.get();
				let latency = pulse::Command::GetPlaybackLatency(pulse::LatencyParams {
					channel,
					now: time::SystemTime::now(),
				});
				client.write_all(&command(5, &latency)).unwrap();
				assert!(matches!(answer(&mut client), (5, pulse::Command::Reply, _)));
				client
					.write_all(&command(6, &pulse::Command::TriggerPlaybackStream(channel)))
					.unwrap();
				assert!(matches!(answer(&mut client), (6, pulse::Command::Reply, _)));
				assert!(requests.get() > requested, "the drained stream requests audio");
				let before = audible.load(Ordering::Relaxed);
				client.write_all(&tail(4800)).unwrap();
				std::thread::sleep(time::Duration::from_millis(100));
				assert!(audible.load(Ordering::Relaxed) > before, "writes after a drain play");

				// A corked stream keeps its drain pending; deleting it answers the
				// drain with an error before the delete's acknowledgement.
				let cork = pulse::Command::CorkPlaybackStream(pulse::CorkStreamParams { channel, cork: true });
				client.write_all(&command(7, &cork)).unwrap();
				assert!(matches!(answer(&mut client), (7, pulse::Command::Reply, _)));
				client
					.write_all(
						&[
							tail(100),
							command(8, &pulse::Command::DrainPlaybackStream(channel)),
							command(9, &pulse::Command::DeletePlaybackStream(channel)),
						]
						.concat(),
					)
					.unwrap();
				assert!(matches!(
					answer(&mut client),
					(8, pulse::Command::Error(pulse::PulseError::NoEntity), _)
				));
				assert!(matches!(answer(&mut client), (9, pulse::Command::Reply, _)));
			}
		})
		.await
		.unwrap();
		stop.store(true, Ordering::Relaxed);
		listener.join().unwrap();
		assert!(server.stop().await);
	}

	/// Real libpulse clients (`pacat`) play stereo, 5.1 and 7.1 in the sink's
	/// channel map into the server; every channel reaches the capture frames.
	/// (libpulse's default 5.1 map is AIFF's, which has no LFE.) A second client is
	/// killed mid-stream (its socket ends without any shutdown handshake) while
	/// the first keeps playing, and the server stays responsive.
	/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core real_pulse_clients -- --ignored`
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	#[ignore = "needs pacat (libpulse): MOONSHINE_TEST_PULSE_CLIENT=1"]
	async fn real_pulse_clients_play_every_layout_and_may_vanish() {
		use std::process::{Command, Stdio};
		assert!(
			std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
			"set MOONSHINE_TEST_PULSE_CLIENT=1"
		);
		for channels in [2u8, 6, 8] {
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("native");
			let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
			let (frame_tx, frames) = super::super::audio_frame_channel(3);
			let (_recycle, recycle_rx) = crossbeam_channel::bounded(3);
			let (_commands, command_rx) = crossbeam_channel::unbounded();
			let stop = ShutdownManager::new();
			PulseServer::spawn(
				listener,
				path.clone(),
				channels,
				5,
				frame_tx,
				recycle_rx,
				stop.clone(),
				command_rx,
				AuthorizationGeneration::new(1),
				crate::session::stream::MediaDemand::new(),
				None,
				Default::default(),
			)
			.unwrap();
			let pacat = |frames: usize| {
				let mut child = Command::new("pacat")
					.args([
						&format!("--server=unix:{}", path.display()),
						"--playback",
						"--raw",
						"--format=float32le",
						"--rate=48000",
						&format!("--channels={channels}"),
						&format!("--channel-map={}", sink_channel_map_names(channels)),
						"--latency-msec=20",
					])
					.stdin(Stdio::piped())
					.stderr(Stdio::null())
					.spawn()
					.expect("pacat");
				let mut stdin = child.stdin.take().unwrap();
				let writer = std::thread::spawn(move || {
					// A distinct level per channel, so a dropped channel shows.
					let frame: Vec<u8> = (0..channels)
						.flat_map(|channel| (0.1 + 0.1 * f32::from(channel)).to_le_bytes())
						.collect();
					let block = frame.repeat(480);
					for start in (0..frames).step_by(480) {
						let len = (frames - start).min(480) * frame.len();
						if std::io::Write::write_all(&mut stdin, &block[..len]).is_err() {
							break;
						}
					}
				});
				(child, writer)
			};
			let (mut player, player_writer) = pacat(3 * 48_000);
			let (mut victim, _victim_writer) = pacat(30 * 48_000);
			// Mixed output carries every channel of the playing client.
			let levels = tokio::task::spawn_blocking({
				let frames = frames.clone();
				move || {
					let deadline = time::Instant::now() + time::Duration::from_secs(3);
					while time::Instant::now() < deadline {
						let frame = frames.recv_timeout(time::Duration::from_secs(1)).unwrap();
						let levels: Vec<f32> = (0..usize::from(channels))
							.map(|channel| {
								frame
									.buf
									.iter()
									.skip(channel)
									.step_by(usize::from(channels))
									.fold(0f32, |m, v| m.max(v.abs()))
							})
							.collect();
						if levels.iter().all(|level| *level > 0.05) {
							return Some(levels);
						}
					}
					None
				}
			})
			.await
			.unwrap();
			assert!(levels.is_some(), "{channels} channels: every channel reaches capture");
			// End one client abruptly while the other plays.
			victim.kill().unwrap();
			victim.wait().unwrap();
			let still_capturing = tokio::task::spawn_blocking({
				let frames = frames.clone();
				move || (0..20).all(|_| frames.recv_timeout(time::Duration::from_secs(1)).is_ok())
			})
			.await
			.unwrap();
			assert!(
				still_capturing,
				"{channels} channels: capture continues after a client vanished"
			);
			player_writer.join().unwrap();
			let _ = player.wait();
			// pacat drains its stream at the end of its input and exits once the
			// drain is acknowledged, here for a tail shorter than one tick.
			let (mut short, short_writer) = pacat(100);
			short_writer.join().unwrap();
			let deadline = time::Instant::now() + time::Duration::from_secs(3);
			while short.try_wait().unwrap().is_none() {
				if time::Instant::now() > deadline {
					short.kill().unwrap();
					panic!("{channels} channels: pacat's drain was not acknowledged");
				}
				tokio::time::sleep(time::Duration::from_millis(20)).await;
			}
			stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			tokio::time::timeout(time::Duration::from_secs(2), stop.wait_shutdown_complete())
				.await
				.expect("stop after real clients");
		}
	}

	/// Real libpulse clients see the microphone as the default source and
	/// record it in the format they ask for (`parecord`, resampled to 16 kHz
	/// stereo s16 and at 48 kHz mono float); without a client microphone the
	/// source is silent.
	/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core real_pulse_clients_record -- --ignored`
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	#[ignore = "needs parecord and pactl (libpulse): MOONSHINE_TEST_PULSE_CLIENT=1"]
	async fn real_pulse_clients_record_the_microphone() {
		use std::process::{Command, Stdio};
		assert!(
			std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
			"set MOONSHINE_TEST_PULSE_CLIENT=1"
		);
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("native");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let (frame_tx, frames) = super::super::audio_frame_channel(3);
		let (_recycle, recycle_rx) = crossbeam_channel::bounded(3);
		let (_commands, command_rx) = crossbeam_channel::unbounded();
		let stop = ShutdownManager::new();
		let feed = MicrophoneFeed::default();
		PulseServer::spawn(
			listener,
			path.clone(),
			2,
			10,
			frame_tx,
			recycle_rx,
			stop.clone(),
			command_rx,
			AuthorizationGeneration::new(1),
			crate::session::stream::MediaDemand::new(),
			Some(feed.clone()),
			Default::default(),
		)
		.unwrap();
		// The encoder side keeps the clock's frames flowing.
		let drain = std::thread::spawn(move || while frames.recv_timeout(time::Duration::from_secs(1)).is_ok() {});
		let server = format!("--server=unix:{}", path.display());

		let pactl = |args: &[&str]| {
			let output = Command::new("pactl").arg(&server).args(args).output().expect("pactl");
			assert!(
				output.status.success(),
				"pactl {args:?}: {}",
				String::from_utf8_lossy(&output.stderr)
			);
			String::from_utf8_lossy(&output.stdout).into_owned()
		};
		assert!(pactl(&["get-default-source"]).contains(record::SOURCE_NAME));
		assert!(pactl(&["list", "short", "sources"]).contains(record::SOURCE_NAME));

		// Records for `seconds` while `speak` decides whether the client sends.
		let record = |format: &str, rate: u32, channels: u8, speak: bool| {
			let mut child = Command::new("parecord")
				.args([
					server.as_str(),
					"--raw",
					&format!("--format={format}"),
					&format!("--rate={rate}"),
					&format!("--channels={channels}"),
					"--latency-msec=20",
				])
				.stdout(Stdio::piped())
				.stderr(Stdio::null())
				.spawn()
				.expect("parecord");
			let mut stdout = child.stdout.take().unwrap();
			let reader = std::thread::spawn(move || {
				let mut bytes = Vec::new();
				let _ = std::io::Read::read_to_end(&mut stdout, &mut bytes);
				bytes
			});
			let start = time::Instant::now();
			while start.elapsed() < time::Duration::from_secs(1) {
				if speak {
					feed.push(&[0.5; 480]);
				}
				std::thread::sleep(time::Duration::from_millis(10));
			}
			child.kill().unwrap();
			child.wait().unwrap();
			reader.join().unwrap()
		};

		let voice = record("s16le", 16000, 2, true);
		let samples: Vec<i16> = voice
			.as_chunks::<2>()
			.0
			.iter()
			.map(|b| i16::from_le_bytes(*b))
			.collect();
		assert!(
			samples.len() > 16000,
			"about a second of stereo 16 kHz: {} samples",
			samples.len()
		);
		let loud = samples.iter().filter(|s| (i32::from(**s) - 16384).abs() < 2000).count();
		assert!(
			loud > samples.len() / 2,
			"the microphone is heard: {loud} of {}",
			samples.len()
		);

		let float = record("float32le", 48000, 1, true);
		let samples: Vec<f32> = float
			.as_chunks::<4>()
			.0
			.iter()
			.map(|b| f32::from_le_bytes(*b))
			.collect();
		let heard = samples.iter().filter(|s| (**s - 0.5).abs() < 1e-3).count();
		assert!(
			heard > samples.len() / 2,
			"the microphone is heard at 48 kHz float: {heard} of {}",
			samples.len()
		);

		// Audio the client already sent still plays out (up to the feed's
		// bound) after it stops; a recorder that starts before then hears it.
		let start = time::Instant::now();
		while feed.queued() > 0 {
			assert!(
				start.elapsed() < time::Duration::from_secs(2),
				"the microphone queue drains"
			);
			std::thread::sleep(time::Duration::from_millis(5));
		}
		let quiet = record("s16le", 48000, 1, false);
		let sounding: Vec<usize> = quiet
			.as_chunks::<2>()
			.0
			.iter()
			.enumerate()
			.filter(|(_, b)| i16::from_le_bytes(**b) != 0)
			.map(|(i, _)| i)
			.collect();
		assert!(
			!quiet.is_empty() && sounding.is_empty(),
			"silent without a client microphone: {} of {} samples sound, the first at {:?} and the last at {:?}",
			sounding.len(),
			quiet.len() / 2,
			sounding.first(),
			sounding.last()
		);

		stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
		tokio::time::timeout(time::Duration::from_secs(2), stop.wait_shutdown_complete())
			.await
			.expect("stop after recording");
		drain.join().unwrap();
	}

	/// Clients that prefer native PipeWire over PulseAudio (OpenAL Soft here,
	/// like SDL3) ignore `PULSE_SERVER`: with it alone, `openal-info` picks the
	/// user's PipeWire and its devices. With the application unit's environment
	/// it falls back to PulseAudio and finds the stream's output.
	/// `MOONSHINE_TEST_PULSE_CLIENT=1 cargo test -p moonshine-core pipewire_preferring -- --ignored`
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	#[ignore = "needs openal-info and the user's PipeWire: MOONSHINE_TEST_PULSE_CLIENT=1"]
	async fn pipewire_preferring_clients_use_the_stream_server() {
		use std::process::Command;
		assert!(
			std::env::var_os("MOONSHINE_TEST_PULSE_CLIENT").is_some(),
			"set MOONSHINE_TEST_PULSE_CLIENT=1"
		);
		let server = Server::spawn();
		// The encoder side keeps the clock's frames flowing.
		let frames = server.frames.clone();
		let drain = std::thread::spawn(move || while frames.recv_timeout(time::Duration::from_secs(1)).is_ok() {});
		// No user OpenAL configuration may choose the backend.
		let config_home = tempfile::tempdir().unwrap();
		let openal_info = |envs: &[String]| {
			let mut command = Command::new("openal-info");
			command
				.env_remove("PULSE_SERVER")
				.env_remove("PULSE_RUNTIME_PATH")
				.env_remove("PIPEWIRE_REMOTE")
				.env_remove("ALSOFT_DRIVERS")
				.env("XDG_CONFIG_HOME", config_home.path())
				.env("ALSOFT_LOGLEVEL", "3");
			for entry in envs {
				let (key, value) = entry.split_once('=').unwrap();
				command.env(key, value);
			}
			let output = command.output().expect("openal-info");
			assert!(output.status.success(), "openal-info failed");
			format!(
				"{}{}",
				String::from_utf8_lossy(&output.stdout),
				String::from_utf8_lossy(&output.stderr)
			)
		};

		let pulse_only = openal_info(&[format!("PULSE_SERVER=unix:{}", server.path.display())]);
		assert!(
			pulse_only.contains("Initialized backend \"pipewire\""),
			"the user's PipeWire is reachable, so PULSE_SERVER alone is bypassed:\n{pulse_only}"
		);

		let context = crate::session::application::ApplicationContext {
			seat_input: None,
			unit_name: "test.service".into(),
			pulse_socket_path: server.path.clone(),
			xdisplay: 0,
			wayland_display: "wayland-test".into(),
			hdr: false,
			extra_env: Default::default(),
			frame_limit: None,
			sandbox: Default::default(),
			session_name: "test".into(),
		};
		let envs = crate::session::application::make_envs(&context, &[], &Default::default()).unwrap();
		let unit = openal_info(&envs);
		assert!(
			unit.contains("Initialized backend \"pulse\"") && !unit.contains("Initialized backend \"pipewire\""),
			"the application unit's environment selects the stream server:\n{unit}"
		);
		assert!(
			unit.contains("Default playback device: Moonshine virtual output")
				&& unit.contains("** Info for device \"Moonshine virtual output\" **"),
			"the stream's output is the default and opens:\n{unit}"
		);

		assert!(server.stop().await, "stop after the clients");
		drain.join().unwrap();
	}

	#[test]
	fn write_request_message_matches_reference() {
		for version in [16u16, 26, 30, pulse::MAX_VERSION] {
			for (channel, length) in [(0u32, 1920u32), (1, 3840), (7, 65536)] {
				let mut expected = BytesMut::new();
				pulse::write_command_message(
					&mut ClientWriter(&mut expected),
					u32::MAX,
					&pulse::Command::Request(pulse::Request { channel, length }),
					version,
				)
				.unwrap();
				let mut actual = BytesMut::new();
				write_request_message(&mut actual, channel, length, version).unwrap();
				assert_eq!(actual, expected, "version={version} channel={channel} length={length}");
			}
		}
	}
}
