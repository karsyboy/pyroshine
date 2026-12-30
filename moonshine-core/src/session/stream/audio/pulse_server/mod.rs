//! A PulseAudio-compatible server: applications play into its virtual sink, whose
//! mix is encoded for the client, and record the client's microphone from its
//! source.

mod client;
mod commands;
mod dyn_buffer;
mod format;
mod playback;
mod record;
mod server_state;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::os::unix::io::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use crossbeam_channel::{Receiver, TryRecvError, TrySendError};
use mio::net::UnixListener;
use pulseaudio::protocol::{self as pulse};

use self::client::{Client, ClientWriter, FlushResult, MAX_OUTGOING_BUFFER, Received, Shares};
use self::server_state::ServerState;
pub(super) use self::server_state::sink_channel_map;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::WorkerGuard;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::audio::interval_timer::IntervalTimer;
use crate::session::stream::audio::microphone::MicrophoneFeed;
use crate::session::stream::audio::{AudioFrameSender, PulseReconfigure};
use crate::session::stream::counters::StreamCounters;

type Error = Box<dyn std::error::Error + Send + Sync>;

const LISTENER: mio::Token = mio::Token(0);
const CLOCK: mio::Token = mio::Token(1);
const FIRST_CLIENT: usize = 1024;
/// The most connections at once. PulseAudio takes 64.
const MAX_CLIENTS: usize = 128;
/// How long the loop may sleep before it looks at lifecycle commands again.
const COMMAND_POLL: Duration = Duration::from_millis(50);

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

/// A buffer of interleaved f32 samples ready for Opus encoding.
pub(crate) struct AudioFrame {
	/// Interleaved f32 samples for the negotiated channel count.
	pub buf: Vec<f32>,
	pub generation: AuthorizationGeneration,

	/// Capture timestamp in milliseconds since process start.
	pub capture_ts_ms: u64,
}

/// What the audio server needs from the stream it serves.
pub(crate) struct PulseServerConfig {
	pub channels: u8,
	pub packet_duration_ms: u32,
	pub generation: AuthorizationGeneration,
	pub frame_tx: AudioFrameSender,
	/// Frames the encoder is done with.
	pub frame_recycle_rx: Receiver<AudioFrame>,
	pub reconfigure_rx: Receiver<PulseReconfigure>,
	/// Whether a client wants encoded audio.
	pub demand: MediaDemand,
	/// The client's microphone, played by the microphone source.
	pub microphone: Option<MicrophoneFeed>,
	/// Counts underruns for management telemetry.
	pub counters: Arc<StreamCounters>,
}

pub(crate) struct PulseServer {
	config: PulseServerConfig,
	listener: UnixListener,
	poll: mio::Poll,
	clock: IntervalTimer,
	spare_frame: Option<AudioFrame>,
	/// Reusable scratch buffer used to drain playback streams while no client
	/// wants encoded audio, avoiding waking `audio-encode`.
	discard_buf: Vec<f32>,
	/// Reusable scratch list of client tokens flushed each audio clock tick.
	flush_tokens: Vec<mio::Token>,
	clients: BTreeMap<mio::Token, Client>,
	next_client: usize,
	/// A client may still wait: accepting failed, and the listener does not become ready for it again.
	accept_again: bool,
	server_state: ServerState,
	microphone_tick: Vec<f32>,
	epoch: Instant,
}

fn clock_period(clock_rate_hz: u32) -> Duration {
	Duration::from_nanos(1_000_000_000 / u64::from(clock_rate_hz))
}

fn frames_per_tick(clock_rate_hz: u32) -> usize {
	(CAPTURE_SAMPLE_RATE / clock_rate_hz) as usize
}

impl PulseServer {
	pub fn spawn(
		listener: std::os::unix::net::UnixListener,
		config: PulseServerConfig,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<(), Error> {
		listener.set_nonblocking(true)?;
		let clock_rate_hz = clock_rate_hz(config.packet_duration_ms)?;
		let mut clock = IntervalTimer::new()?;
		clock.set_interval(clock_period(clock_rate_hz))?;
		let server = Self {
			listener: UnixListener::from_std(listener),
			poll: mio::Poll::new()?,
			clock,
			spare_frame: None,
			discard_buf: Vec::new(),
			flush_tokens: Vec::new(),
			clients: BTreeMap::new(),
			next_client: FIRST_CLIENT,
			accept_again: false,
			server_state: ServerState::new(
				config.channels,
				config.microphone.is_some(),
				frames_per_tick(clock_rate_hz),
			),
			microphone_tick: Vec::new(),
			epoch: Instant::now(),
			config,
		};

		// The server owns the fixed-name Pulse socket; the next session may bind
		// it only after this worker has exited.
		let worker = WorkerGuard::register(&stop, SessionShutdownReason::PulseServerStopped)?;
		std::thread::Builder::new()
			.name("pulse-server".to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early();
				let _worker = worker;
				if let Err(e) = server.run(stop) {
					tracing::error!("PulseServer error: {e}");
				}
			})?;
		Ok(())
	}

	fn run(mut self, stop: ShutdownManager<SessionShutdownReason>) -> Result<(), Error> {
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
			self.apply_reconfigurations();
			let timeout = if rescheduled.is_empty() {
				COMMAND_POLL
			} else {
				Duration::ZERO
			};
			match self.poll.poll(&mut events, Some(timeout)) {
				Ok(()) => {},
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(e) => return Err(e.into()),
			}
			if stop.is_shutdown_triggered() {
				return Ok(());
			}
			for event in &events {
				match event.token() {
					CLOCK => match self.clock.read() {
						Ok(_) => {
							self.clock_tick()?;
							if self.accept_again {
								self.accept_clients()?;
							}
						},
						// A wakeup can race its own drain and find no expirations
						// left to read; skip the tick, don't kill the session.
						Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {},
						Err(e) => return Err(e.into()),
					},
					LISTENER => self.accept_clients()?,
					token => {
						// A closed peer may still have complete requests buffered:
						// read them, then remove the client at end of stream.
						if (event.is_readable() || event.is_read_closed())
							&& self.service_client(token)
							&& !rescheduled.contains(&token)
						{
							rescheduled.push(token);
						}
						if event.is_writable() {
							self.flush_client(token);
						}
					},
				}
			}
			// Continue clients that used their budget, after this round's events.
			rescheduled.retain(|token| self.service_client(*token));
		}
	}

	fn accept_clients(&mut self) -> Result<(), Error> {
		loop {
			let mut socket = match self.listener.accept() {
				Ok((socket, _)) => socket,
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
					self.accept_again = false;
					return Ok(());
				},
				// That client gave up.
				Err(e)
					if matches!(
						e.kind(),
						std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::Interrupted
					) =>
				{
					continue;
				},
				// Descriptors have run out, for example: no reason to end the session.
				Err(e) => {
					if !self.accept_again {
						tracing::warn!("Cannot accept a PulseAudio client, trying again: {e}");
					}
					self.accept_again = true;
					return Ok(());
				},
			};
			if self.clients.len() >= MAX_CLIENTS {
				tracing::warn!("Refusing a PulseAudio client: there are {MAX_CLIENTS} already");
				continue;
			}
			let token = mio::Token(self.next_client);
			self.next_client += 1;
			tracing::debug!("PulseAudio client connected (id={})", token.0);
			self.poll
				.registry()
				.register(&mut socket, token, mio::Interest::READABLE)?;
			self.clients.insert(token, Client::new(token.0 as u32, socket));
		}
	}

	/// What the clients other than `token` hold together.
	fn others(&self, token: mio::Token) -> Shares {
		let others = self.clients.iter().filter(|(other, _)| **other != token);
		others.fold(Shares::default(), |sum, (_, client)| {
			let shares = client.shares();
			Shares {
				streams: sum.streams + shares.streams,
				unread: sum.unread + shares.unread,
				held: sum.held + shares.held,
			}
		})
	}

	fn remove_client(&mut self, token: mio::Token) {
		if let Some(mut client) = self.clients.remove(&token) {
			tracing::debug!("PulseAudio client disconnected (id={})", client.id);
			let _ = self.poll.registry().deregister(&mut client.socket);
		}
	}

	/// One receive pass for a readable client. Removes it at end of stream or
	/// on error; returns whether it must be continued (budget exhausted).
	fn service_client(&mut self, token: mio::Token) -> bool {
		self.server_state.others = self.others(token);
		let Some(client) = self.clients.get_mut(&token) else {
			return false;
		};
		let served = client.serve(&mut self.server_state);
		if served.is_ok() {
			self.flush_client(token);
		}
		match served {
			Ok(Received::Budget) => return true,
			Ok(Received::Drained) => {},
			Ok(Received::Closed) => {
				tracing::debug!(token = token.0, "PulseAudio client ended its stream");
				self.remove_client(token);
			},
			Err(e) => {
				tracing::error!("PulseAudio client error: {:#}", e);
				self.remove_client(token);
			},
		}
		false
	}

	/// Flush a client's pending outgoing data, managing `WRITABLE` interest and
	/// dropping clients that are stuck or whose socket has failed.
	fn flush_client(&mut self, token: mio::Token) {
		let others = self.others(token);
		let Some(client) = self.clients.get_mut(&token) else {
			return;
		};
		if client.is_stuck(others) {
			tracing::warn!(
				"PulseAudio client {} is stuck, or makes the server keep too much (more than {} B unread or {} B in all), dropping",
				client.id,
				MAX_OUTGOING_BUFFER,
				client::MAX_HELD,
			);
			return self.remove_client(token);
		}
		let wait_writable = match client.flush() {
			FlushResult::Done => false,
			FlushResult::Blocked => true,
			FlushResult::Dead => return self.remove_client(token),
		};
		if client.writable_registered != wait_writable {
			client.writable_registered = wait_writable;
			let interest = if wait_writable {
				mio::Interest::READABLE | mio::Interest::WRITABLE
			} else {
				mio::Interest::READABLE
			};
			let _ = self.poll.registry().reregister(&mut client.socket, token, interest);
		}
	}

	/// Start the next client epoch, with the capture format it negotiated.
	fn apply_reconfigurations(&mut self) {
		while let Ok(request) = self.config.reconfigure_rx.try_recv() {
			let result = if request.reconfigure_capture {
				self.reconfigure(request.channels, request.packet_duration_ms)
			} else {
				Ok(())
			};
			if result.is_ok() {
				// Retain Pulse sockets, but discard buffered PCM and resampler
				// history; the streams prebuffer again.
				for client in self.clients.values_mut() {
					for stream in client.playback_streams.values_mut() {
						stream.discard_buffered();
						stream.restart();
					}
				}
				self.spare_frame = None;
				self.config.generation = request.generation;
			}
			let _ = request.applied.send(result.map_err(|error| error.to_string()));
		}
	}

	fn reconfigure(&mut self, channels: u8, packet_duration_ms: u32) -> Result<(), Error> {
		let channels = match channels {
			6 | 8 | 12 => channels,
			_ => 2,
		};
		let clock_rate_hz = clock_rate_hz(packet_duration_ms)?;
		self.clock.set_interval(clock_period(clock_rate_hz))?;
		let tick_frames = frames_per_tick(clock_rate_hz);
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
		if channels == self.server_state.channels() {
			return Ok(());
		}
		self.server_state.set_channels(channels);
		// Playback wire formats remain valid: rebuild their output conversion,
		// retaining Pulse sockets and per-client negotiated source formats.
		for client in self.clients.values_mut() {
			for stream in client.playback_streams.values_mut() {
				stream.discard_buffered();
				stream.buffer.reconfigure_output(self.server_state.capture_spec);
				stream.volume.resize(channels as usize, 1.0);
			}
		}
		self.spare_frame = None;
		self.epoch = Instant::now();
		tracing::info!(channels, packet_duration_ms, "Reconfigured live PulseAudio capture");
		Ok(())
	}

	/// A silent frame of `len` samples for the encoder; `None` once it is gone.
	fn take_frame(&mut self, len: usize) -> Option<AudioFrame> {
		let recycled = match self.config.frame_recycle_rx.try_recv() {
			Ok(frame) => Some(frame),
			Err(TryRecvError::Empty) => self.spare_frame.take(),
			Err(TryRecvError::Disconnected) => return None,
		};
		// With the recycle pool temporarily exhausted, a fresh frame avoids
		// deadlocking the encoder, which is blocked on receiving one.
		let mut frame = recycled.unwrap_or_else(|| AudioFrame {
			buf: Vec::new(),
			generation: self.config.generation,
			capture_ts_ms: 0,
		});
		frame.buf.clear();
		frame.buf.resize(len, 0.0);
		Some(frame)
	}

	fn clock_tick(&mut self) -> Result<(), Error> {
		let capture_ts = self.epoch.elapsed().as_millis() as u64;
		let frames = self.server_state.tick_frames;
		let samples = frames * self.server_state.channels() as usize;
		let mut frame = if self.config.demand.wanted() {
			let Some(frame) = self.take_frame(samples) else {
				return Ok(());
			};
			Some(frame)
		} else {
			self.discard_buf.clear();
			self.discard_buf.resize(samples, 0.0);
			None
		};
		let mix = frame.as_mut().map_or(&mut self.discard_buf, |frame| &mut frame.buf);
		let counters = &self.config.counters;
		for client in self.clients.values_mut() {
			for (channel, stream) in &mut client.playback_streams {
				stream.tick(
					&mut client.outgoing,
					client.protocol_version,
					*channel,
					frames,
					mix,
					|| counters.record_audio_underrun(),
				)?;
			}
		}
		self.record_tick(frames)?;
		self.flush_pending();
		if let Some(frame) = frame {
			self.publish(frame, capture_ts);
		}
		Ok(())
	}

	/// Flush pending output only for clients that actually queued replies.
	/// WouldBlock is handled gracefully (buffered + WRITABLE interest); a
	/// stuck client is dropped, never the whole server.
	fn flush_pending(&mut self) {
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
	}

	/// Apply the sink's volume and hand the mix to the encoder.
	fn publish(&mut self, mut frame: AudioFrame, capture_ts_ms: u64) {
		let volume = &self.server_state.sink_volume;
		if self.server_state.sink_muted {
			frame.buf.fill(0.0);
		} else if volume.iter().any(|&v| v != 1.0) {
			for (sample, volume) in frame.buf.iter_mut().zip(volume.iter().cycle()) {
				*sample *= volume;
			}
		}
		frame.capture_ts_ms = capture_ts_ms;
		frame.generation = self.config.generation;
		if let Err(TrySendError::Full(frame)) = self.config.frame_tx.try_send(frame) {
			// Encoder is behind; stash the frame so we don't lose the allocation.
			self.spare_frame = Some(frame);
		}
	}

	/// Play one tick of the microphone to every running record stream. The
	/// feed is drained every tick, recorded or not, so it never holds old audio.
	fn record_tick(&mut self, frames: usize) -> Result<(), Error> {
		let Some(feed) = &self.config.microphone else {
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
