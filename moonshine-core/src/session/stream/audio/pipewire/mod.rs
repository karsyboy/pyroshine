//! The session's own sound server: a private PipeWire for each Game Mode session.
//!
//! PulseAudio, native PipeWire, JACK and ALSA applications (through PipeWire's
//! ALSA plugin) all reach it. Pyroshine owns its default sink ([`sink`]), whose
//! mix is encoded for the client, and its default microphone ([`microphone`]),
//! which plays the client's.
//!
//! One thread runs the daemons, Pyroshine's connection to them and the clock:
//! each tick of it is one graph cycle, and a packet is one or two. The server starts before
//! the application, because some look for a sound device only once, and before
//! the client negotiated its stream: until [`SessionAudio::stream`], and while
//! no client listens, the applications play in real time and nobody hears it.
//! They stay connected across every reconnect.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use crossbeam_channel::{Receiver, Sender, TryRecvError};

mod connection;
mod daemon;
mod fold;
mod format;
mod manager;
mod microphone;
mod mix;
pub(crate) mod pad_card;
mod ring;
mod sink;
#[cfg(test)]
mod tests;

pub(super) use self::connection::Connection;
pub(crate) use self::daemon::{DaemonError, check_host};
use self::daemon::{Daemons, Layout};
pub(super) use self::format::{format_pod, positions, samples};
use self::manager::SessionManager;
pub(super) use self::microphone::{MicrophoneIdentity, MicrophoneSource};
use self::mix::Mix;
pub(super) use self::mix::MixOutput;
pub(crate) use self::ring::SampleRing;
use self::sink::Sink;
use super::interval_timer::IntervalTimer;
use super::microphone::MicrophoneFeed;
use super::{AudioChannels, AudioReconfigure, CAPTURE_SAMPLE_RATE};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{SessionStopped, WorkerGuard};
use crate::session::manager::SessionShutdownReason;

/// The microphone's node name. Applications may have remembered it.
const MICROPHONE_NAME: &str = "moonshine_mic";
/// Frames in a graph cycle, and so in a tick of the clock: 5 ms, the shortest
/// packet. It never changes (see [`daemon`]'s configuration).
const CYCLE_FRAMES: usize = 240;
const CYCLE: Duration = Duration::from_millis(5);
/// How long the daemons have until applications can use them.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the loop may sleep before it looks at commands and the stop signal.
const COMMAND_POLL: Duration = Duration::from_millis(50);
/// How often the daemons, and the applications' links, are checked.
const CHECK: Duration = Duration::from_millis(100);
/// How long a new sink exists before it becomes the default one. SDL ignores a
/// default that it does not know yet.
const ANNOUNCED_FOR: Duration = Duration::from_millis(150);

/// Why the session has no sound server.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AudioServerError {
	#[error(transparent)]
	Daemon(#[from] DaemonError),
	#[error("PipeWire: {0}")]
	PipeWire(#[from] ::pipewire::Error),
	#[error("PipeWire: {0}")]
	Ended(String),
	#[error("WirePlumber did not set up the session's devices in {} s", START_TIMEOUT.as_secs())]
	Timeout,
	#[error("no clock: {0}")]
	Clock(#[source] std::io::Error),
	#[error("cannot start its thread: {0}")]
	Thread(#[source] std::io::Error),
	#[error(transparent)]
	Stopped(#[from] SessionStopped),
}

/// Where applications find the session's sound server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioSockets {
	/// For `PIPEWIRE_REMOTE`.
	pub pipewire: PathBuf,
	/// For `PULSE_SERVER`.
	pub pulse: PathBuf,
}

/// What the server needs from the stream it serves.
pub(super) struct SessionStream {
	pub channels: AudioChannels,
	pub packet_duration_ms: u32,
	pub output: MixOutput,
	pub reconfigure_rx: Receiver<AudioReconfigure>,
}

/// The running server. It stops with the session, or when this is dropped
/// before a stream started. The session's shutdown completes only after its
/// daemons are gone.
pub(crate) struct SessionAudio {
	sockets: AudioSockets,
	stream_tx: Sender<SessionStream>,
}

impl SessionAudio {
	/// Start the server in `directory`, and wait until applications find its
	/// devices. Blocks for up to [`START_TIMEOUT`].
	pub fn launch(
		directory: &Path,
		channels: AudioChannels,
		microphone: Option<MicrophoneFeed>,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, AudioServerError> {
		let layout = Layout::new(directory);
		let sockets = AudioSockets {
			pipewire: layout.pipewire_socket(),
			pulse: layout.pulse_socket(),
		};
		// Registered before the thread exists, and held until the daemons are gone.
		let hold = stop.delay_shutdown_token().map_err(|_| SessionStopped)?;
		let (stream_tx, stream_rx) = crossbeam_channel::bounded(1);
		let (ready_tx, ready_rx) = std::sync::mpsc::channel();
		std::thread::Builder::new()
			.name("session-audio".into())
			.spawn(move || {
				let _hold = hold;
				let server = match Server::start(layout, channels, microphone, &stop) {
					Ok(server) => server,
					Err(error) => {
						let _ = ready_tx.send(Err(error));
						return;
					},
				};
				if ready_tx.send(Ok(())).is_ok() {
					server.run(&stream_rx, &stop);
				}
			})
			.map_err(AudioServerError::Thread)?;
		ready_rx
			.recv()
			.unwrap_or_else(|_| Err(AudioServerError::Ended("its thread ended".into())))?;
		Ok(Self { sockets, stream_tx })
	}

	pub fn sockets(&self) -> &AudioSockets {
		&self.sockets
	}

	/// Send the applications' sound to `stream` until the session stops.
	pub(super) fn stream(self, stream: SessionStream) -> Result<(), AudioServerError> {
		self.stream_tx
			.send(stream)
			.map_err(|_| AudioServerError::Ended("the session's sound server stopped".into()))
	}
}

/// Interleaved samples in a packet.
fn packet_len(channels: AudioChannels, packet_duration_ms: u32) -> usize {
	(CAPTURE_SAMPLE_RATE * packet_duration_ms / 1000) as usize * channels as usize
}

/// The server, on its own thread.
struct Server {
	// Dropped in this order: the nodes, the connection, then the daemons.
	/// A sink for each layout the session had. The one of the current stream is
	/// the default. The others stay, with what plays into them: an application
	/// whose output is removed may fall silent for good (SDL does), and one that
	/// is bound to its output, as Wine binds a game, could not follow. Their mixes
	/// are folded into the stream's layout.
	sinks: Vec<Sink>,
	channels: AudioChannels,
	/// When the current layout's sink becomes the default one.
	switch_at: Option<Instant>,
	microphone: Option<(MicrophoneSource, MicrophoneFeed)>,
	manager: SessionManager,
	connection: Connection,
	daemons: Daemons,
	checked: Instant,
	clock: IntervalTimer,
	mix: std::rc::Rc<std::cell::RefCell<Mix>>,
	/// Where microphone audio nobody records goes.
	discarded: Vec<f32>,
}

impl Server {
	fn start(
		layout: Layout,
		channels: AudioChannels,
		microphone: Option<MicrophoneFeed>,
		stop: &ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, AudioServerError> {
		let started = Instant::now();
		let remote = layout.pipewire_socket().to_string_lossy().into_owned();
		let mut daemons = Daemons::start(layout)?;
		let check = |daemons: &mut Daemons| {
			daemons.supervise()?;
			if stop.is_shutdown_triggered() {
				Err(SessionStopped.into())
			} else if started.elapsed() > START_TIMEOUT {
				Err(AudioServerError::Timeout)
			} else {
				Ok(())
			}
		};
		while !daemons.listens() {
			check(&mut daemons)?;
			std::thread::sleep(Duration::from_millis(2));
		}
		daemons.start_wireplumber()?;

		// The path, because a name would be looked up in the desktop's runtime directory.
		let connection = Connection::connect(Some(remote))?;
		let manager = SessionManager::follow(&connection.core)?;
		// Devices before WirePlumber is ready are sometimes never set up.
		while !manager.is_ready() {
			check(&mut daemons)?;
			connection.wait(Duration::from_millis(10));
		}
		let mix = std::rc::Rc::new(std::cell::RefCell::new(Mix::new(channels)));
		let sink = new_sink(&connection, channels, &mix)?;
		let name = sink.name();
		let microphone = microphone
			.map(|feed| {
				let identity = MicrophoneIdentity {
					node_name: MICROPHONE_NAME,
					priority: Some(2000),
				};
				MicrophoneSource::new(connection.core.clone(), identity, feed.clone()).map(|source| (source, feed))
			})
			.transpose()?;
		let mut clock = IntervalTimer::new().map_err(AudioServerError::Clock)?;
		clock.set_interval(CYCLE).map_err(AudioServerError::Clock)?;
		let mut server = Self {
			sinks: vec![sink],
			channels,
			switch_at: None,
			microphone,
			manager,
			connection,
			daemons,
			checked: started,
			clock,
			mix,
			discarded: vec![0.0; CYCLE_FRAMES],
		};
		let source = server.microphone.as_ref().map(|_| MICROPHONE_NAME);
		while !server.manager.defaults_are(name, source) {
			check(&mut server.daemons)?;
			server.serve()?;
		}
		tracing::info!(
			took_ms = started.elapsed().as_millis() as u64,
			channels = channels as u8,
			"The session's PipeWire is ready"
		);
		Ok(server)
	}

	/// Serve until the session stops, or its stream's owner is gone.
	fn run(mut self, stream_rx: &Receiver<SessionStream>, stop: &ShutdownManager<SessionShutdownReason>) {
		// From here on the session cannot go on without its sound server.
		let Ok(_worker) = WorkerGuard::register(stop, SessionShutdownReason::AudioServerStopped) else {
			return;
		};
		let mut reconfigure_rx: Option<Receiver<AudioReconfigure>> = None;
		while !stop.is_shutdown_triggered() {
			match &reconfigure_rx {
				None => match stream_rx.try_recv() {
					Ok(stream) => {
						let generation = stream.output.generation;
						self.mix.borrow_mut().start(stream.output);
						if let Err(error) = self.begin_epoch(generation, stream.channels, stream.packet_duration_ms) {
							tracing::error!(%error, "The session's sound cannot be captured");
							return;
						}
						reconfigure_rx = Some(stream.reconfigure_rx);
					},
					Err(TryRecvError::Empty) => {},
					Err(TryRecvError::Disconnected) => return,
				},
				Some(requests) => {
					if let Ok(request) = requests.try_recv() {
						self.reconfigure(request);
					}
				},
			}
			if let Err(error) = self.serve() {
				tracing::error!(%error, "The session's sound server stopped");
				return;
			}
		}
	}

	/// Start the next client's epoch, with the capture format it negotiated.
	fn reconfigure(&mut self, request: AudioReconfigure) {
		let result = self.begin_epoch(request.generation, request.channels, request.packet_duration_ms);
		let _ = request.applied.send(result.map_err(|error| error.to_string()));
	}

	fn begin_epoch(
		&mut self,
		generation: AuthorizationGeneration,
		channels: AudioChannels,
		packet_duration_ms: u32,
	) -> Result<(), AudioServerError> {
		if channels != self.channels {
			let mut switch_at = Instant::now();
			if !self.sinks.iter().any(|sink| sink.channels == channels) {
				self.sinks.push(new_sink(&self.connection, channels, &self.mix)?);
				switch_at += ANNOUNCED_FOR;
			}
			self.switch_at = Some(switch_at);
			self.channels = channels;
			tracing::info!(channels = channels as u8, "The session's sound has another layout");
		}
		self.mix
			.borrow_mut()
			.begin_epoch(generation, channels, packet_len(channels, packet_duration_ms));
		Ok(())
	}

	/// Wait for PipeWire or the clock, for a short while at most, and serve them.
	fn serve(&mut self) -> Result<(), AudioServerError> {
		let readable = |fd| libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		};
		let mut fds = [readable(self.connection.fd()), readable(self.clock.as_raw_fd())];
		// SAFETY: a valid pollfd array for the call.
		unsafe {
			libc::poll(
				fds.as_mut_ptr(),
				fds.len() as libc::nfds_t,
				COMMAND_POLL.as_millis() as i32,
			)
		};
		// Before the tick, which gives up on a mix that is not here yet.
		if fds[0].revents != 0 {
			self.connection.dispatch();
		}
		// A late thread skips ticks instead of catching up in a burst.
		if fds[1].revents != 0 && self.clock.read().map_err(AudioServerError::Clock)? > 0 {
			self.tick();
		}
		if self.switch_at.take_if(|at| *at <= Instant::now()).is_some()
			&& let Some(sink) = self.sinks.iter().find(|sink| sink.channels == self.channels)
		{
			self.manager.set_default_sink(sink.name());
		}
		if self.checked.elapsed() > CHECK {
			self.checked = Instant::now();
			self.daemons.supervise()?;
			self.manager.relink_orphans();
		}
		match (self.connection.failure()).or_else(|| self.sinks.iter().find_map(Sink::failure)) {
			Some(failure) => Err(AudioServerError::Ended(failure)),
			None => Ok(()),
		}
	}

	fn tick(&mut self) {
		let playing = self.sinks.iter().filter(|sink| sink.plays()).count();
		self.mix.borrow_mut().tick(playing);
		// While nobody records, the microphone's audio passes unheard, so that a
		// recording never starts with old sound.
		if let Some((source, feed)) = &self.microphone
			&& !source.records()
		{
			feed.pull(&mut self.discarded);
		}
		self.sinks.iter().for_each(Sink::cycle);
	}
}

/// The sink of a layout, whose mix goes to `mix`.
fn new_sink(
	connection: &Connection,
	channels: AudioChannels,
	mix: &std::rc::Rc<std::cell::RefCell<Mix>>,
) -> Result<Sink, ::pipewire::Error> {
	let mix = mix.clone();
	Sink::new(connection.core.clone(), channels, move |samples| {
		mix.borrow_mut().push(samples, channels);
	})
}
