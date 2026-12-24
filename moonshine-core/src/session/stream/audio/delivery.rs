//! Sends audio packets to the client, and discovers its endpoint.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::mpsc;

use crate::session::AuthorizationReceiver;
use crate::session::authorization::{MediaStream, canonical_ip};
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::qos::{self, MediaClass};
use crate::session::stream::{MediaDemand, ReadableUdpSocket};

/// Direct UDP send target shared between the audio packet handler (which owns
/// PING discovery, pause barriers and QoS) and `audio-encode`, so encoded audio
/// datagrams go straight out from the encoder thread without per-packet `Vec`
/// allocations or Tokio worker wakeups.
pub(crate) struct DirectAudioTarget {
	socket: std::net::UdpSocket,
	authorization: AuthorizationReceiver,
	endpoint: Mutex<Option<(AuthorizationGeneration, SocketAddr)>>,
	active_generation: AtomicU64,
	/// Packets queued onto the async fallback channel (e.g. after `WouldBlock`)
	/// that have not yet been drained by the packet handler. While non-zero,
	/// subsequent packets also route through the channel to preserve send order.
	queued_backlog: AtomicUsize,
	/// When a send error was last logged. A dead route fails every packet
	/// (about 250 a second with FEC), so failures are logged at most every
	/// [`SEND_ERROR_LOG_INTERVAL`].
	last_send_error: Mutex<Option<Instant>>,
	/// Outlives the socket: whoever asks must not keep the port open.
	unconnected: Arc<Unconnected>,
}

/// Since when a running stream has had nowhere to send its sound.
#[derive(Default)]
pub(crate) struct Unconnected(Mutex<Option<(AuthorizationGeneration, Instant)>>);

impl Unconnected {
	/// How long the stream has been running without a ping of the client's audio
	/// connection.
	pub(super) fn time(&self) -> Option<Duration> {
		self.0.lock().unwrap().map(|(_, since)| since.elapsed())
	}
}

const SEND_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectSendOutcome {
	/// Delivered straight to the client UDP socket.
	Sent,
	/// Not deliverable (paused, pre-PING, or stale generation) and not a browser session.
	Drop,
	/// Hand off to the async packet handler (browser WebTransport or rare `WouldBlock`).
	FallbackChannel,
}

impl DirectAudioTarget {
	pub(crate) fn from_tokio(
		socket: &impl std::os::fd::AsFd,
		authorization: AuthorizationReceiver,
	) -> std::io::Result<Self> {
		let owned = socket.as_fd().try_clone_to_owned()?;
		let std_socket = std::net::UdpSocket::from(owned);
		Ok(Self {
			socket: std_socket,
			authorization,
			endpoint: Mutex::new(None),
			active_generation: AtomicU64::new(0),
			queued_backlog: AtomicUsize::new(0),
			last_send_error: Mutex::new(None),
			unconnected: Default::default(),
		})
	}

	pub(crate) fn note_queued(&self) {
		self.queued_backlog.fetch_add(1, Ordering::Release);
	}

	pub(crate) fn note_drained(&self) {
		let mut current = self.queued_backlog.load(Ordering::Acquire);
		while current > 0 {
			match self
				.queued_backlog
				.compare_exchange_weak(current, current - 1, Ordering::AcqRel, Ordering::Acquire)
			{
				Ok(_) => break,
				Err(observed) => current = observed,
			}
		}
	}

	pub(crate) fn publish(
		&self,
		started: bool,
		paused: bool,
		active_generation: AuthorizationGeneration,
		client_address: Option<(AuthorizationGeneration, SocketAddr)>,
	) {
		if started
			&& !paused
			&& let Some((discovered, addr)) = client_address
			&& discovered == active_generation
		{
			*self.endpoint.lock().unwrap() = Some((active_generation, addr));
			self.active_generation.store(active_generation.get(), Ordering::Release);
		} else {
			self.active_generation.store(0, Ordering::Release);
			*self.endpoint.lock().unwrap() = None;
		}
		let connected = client_address.is_some_and(|(discovered, _)| discovered == active_generation);
		let mut unconnected = self.unconnected.0.lock().unwrap();
		*unconnected = match *unconnected {
			// A browser's sound goes another way.
			_ if !started || paused || connected || self.authorization.borrow().browser().is_some() => None,
			Some((generation, since)) if generation == active_generation => Some((generation, since)),
			_ => Some((active_generation, Instant::now())),
		};
	}

	pub(super) fn unconnected(&self) -> Arc<Unconnected> {
		self.unconnected.clone()
	}

	pub(crate) fn try_send(&self, generation: AuthorizationGeneration, data: &[u8]) -> DirectSendOutcome {
		let client_ip = {
			let auth = self.authorization.borrow();
			if auth.generation() != generation {
				return DirectSendOutcome::Drop;
			}
			if auth.browser().is_some() {
				return DirectSendOutcome::FallbackChannel;
			}
			auth.client_ip()
		};
		if self.active_generation.load(Ordering::Acquire) != generation.get() {
			return DirectSendOutcome::Drop;
		}
		if self.queued_backlog.load(Ordering::Acquire) > 0 {
			return DirectSendOutcome::FallbackChannel;
		}
		// Hold the endpoint lock across the non-blocking `send_to` so
		// `publish(..., paused = true, ...)` cannot acknowledge Pause until any
		// in-flight direct send to the old endpoint has completed.
		let endpoint = self.endpoint.lock().unwrap();
		let Some((endpoint_gen, addr)) = *endpoint else {
			return DirectSendOutcome::Drop;
		};
		// A client that moved is reached again with its next ping.
		if endpoint_gen != generation || canonical_ip(addr.ip()) != client_ip {
			return DirectSendOutcome::Drop;
		}
		match self.socket.send_to(data, addr) {
			Ok(_) => DirectSendOutcome::Sent,
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
				drop(endpoint);
				DirectSendOutcome::FallbackChannel
			},
			Err(e) => {
				drop(endpoint);
				let mut last = self.last_send_error.lock().unwrap();
				if last.is_none_or(|last| last.elapsed() >= SEND_ERROR_LOG_INTERVAL) {
					*last = Some(Instant::now());
					tracing::warn!("Failed to send packet to client: {e}");
				}
				DirectSendOutcome::Sent
			},
		}
	}
}

pub(crate) enum AudioPacketMessage {
	Packet {
		generation: AuthorizationGeneration,
		data: Vec<u8>,
	},
	Pause(tokio::sync::oneshot::Sender<()>),
	BeginEpoch {
		generation: AuthorizationGeneration,
		qos: bool,
		ready: tokio::sync::oneshot::Sender<()>,
	},
}

/// Delivers packets, discovers the client's endpoint and orders epochs.
///
/// Lifecycle commands (pause, epoch activation) and endpoint discovery are
/// served from the start, so a reconnect can negotiate with workers that never
/// received `StartB`. Packets are sent only after `StartB`, to the endpoint the
/// active generation discovered, while that generation is still current.
pub(super) struct PacketHandler {
	pub packets: mpsc::Receiver<AudioPacketMessage>,
	pub socket: ReadableUdpSocket,
	pub authorization: AuthorizationReceiver,
	/// The active generation: packets of any other are dropped.
	pub generation: AuthorizationGeneration,
	pub demand: MediaDemand,
	/// Kept up to date with where the encoder thread may send itself.
	pub direct: Option<Arc<DirectAudioTarget>>,
}

impl PacketHandler {
	/// `worker` was registered by the caller before spawning, so a stop before
	/// `StartB` still waits for this task to drop its socket.
	pub fn spawn(self, start: StartWaiter, stop: ShutdownManager<SessionShutdownReason>, worker: WorkerGuard) {
		let delivery = Delivery {
			handler: self,
			started: false,
			paused: false,
			client: None,
		};
		tokio::spawn(async move {
			// Declared first so it is released after the sockets and channel.
			let _worker = worker;
			delivery.run(start, stop).await;
		});
	}
}

struct Delivery {
	handler: PacketHandler,
	started: bool,
	paused: bool,
	/// The endpoint a generation's PING came from.
	client: Option<(AuthorizationGeneration, SocketAddr)>,
}

impl Delivery {
	async fn run(mut self, start: StartWaiter, stop: ShutdownManager<SessionShutdownReason>) {
		let start = start.wait(&stop);
		tokio::pin!(start);
		let mut buf = [0; 1024];
		while !stop.is_shutdown_triggered() {
			tokio::select! {
				result = &mut start, if !self.started => {
					if result.is_err() {
						tracing::debug!("Audio packet handler stopped before start signal.");
						break;
					}
					self.started = true;
					self.publish();
				},
				message = stop.wrap_cancel(self.handler.packets.recv()) => match message {
					Ok(Some(message)) => self.handle(message, &stop).await,
					_ => {
						tracing::debug!("Audio packet channel closed.");
						break;
					},
				},
				received = stop.wrap_cancel(self.handler.socket.recv_from(&mut buf)) => match received {
					Ok(Ok((len, address))) => self.discover(address, &buf[..len]),
					Ok(Err(error)) => {
						tracing::warn!("Failed to receive message: {error}");
						break;
					},
					Err(_) => break,
				},
			}
		}
		if let Some(direct) = &self.handler.direct {
			direct.publish(false, true, self.handler.generation, None);
		}
		tracing::debug!("Audio packet stream stopped.");
	}

	async fn handle(&mut self, message: AudioPacketMessage, stop: &ShutdownManager<SessionShutdownReason>) {
		match message {
			AudioPacketMessage::Pause(ready) => {
				// A repeated pause keeps what was discovered since the first.
				if !self.paused {
					self.client = None;
				}
				self.paused = true;
				self.handler.demand.set(false);
				self.publish();
				let _ = ready.send(());
			},
			AudioPacketMessage::BeginEpoch { generation, qos, ready } => {
				self.handler.generation = generation;
				self.paused = false;
				self.handler.demand.set(true);
				qos::apply(&self.handler.socket, MediaClass::Audio, qos);
				self.publish();
				let _ = ready.send(());
			},
			AudioPacketMessage::Packet { generation, data } => {
				self.deliver(generation, &data, stop).await;
				if let Some(direct) = &self.handler.direct {
					direct.note_drained();
				}
			},
		}
	}

	async fn deliver(
		&self,
		generation: AuthorizationGeneration,
		packet: &[u8],
		stop: &ShutdownManager<SessionShutdownReason>,
	) {
		if !self.started || self.paused || generation != self.handler.generation {
			return;
		}
		let (browser, client_ip) = {
			let current = self.handler.authorization.borrow();
			if generation != current.generation() {
				return;
			}
			(current.browser().cloned(), current.client_ip())
		};
		if let Some(browser) = browser {
			// A browser gets the Opus data packets of its unencrypted context;
			// it conceals a lost packet instead of using audio FEC.
			if let Some(opus) = crate::session::browser::audio_payload(packet) {
				browser.send_audio(opus.to_vec());
			}
		} else if let Some((discovered, address)) = self.client
			&& discovered == generation
			&& canonical_ip(address.ip()) == client_ip
			&& let Ok(Err(error)) = stop.wrap_cancel(self.handler.socket.send_to(packet, address)).await
		{
			tracing::warn!("Failed to send packet to client: {error}");
		}
	}

	/// Only the current launch/resume generation may (re)discover the
	/// destination; the source port may change (NAT, client sockets).
	fn discover(&mut self, address: SocketAddr, datagram: &[u8]) {
		let generation = {
			let authorization = self.handler.authorization.borrow();
			if !authorization.admits_media_ping(MediaStream::Audio, address, datagram) {
				tracing::debug!(%address, len = datagram.len(), "Ignoring unauthorized audio endpoint discovery datagram");
				return;
			}
			authorization.generation()
		};
		tracing::trace!("Received audio stream PING message from {address}.");
		self.client = Some((generation, address));
		self.publish();
	}

	fn publish(&self) {
		if let Some(direct) = &self.handler.direct {
			direct.publish(self.started, self.paused, self.handler.generation, self.client);
		}
	}
}
