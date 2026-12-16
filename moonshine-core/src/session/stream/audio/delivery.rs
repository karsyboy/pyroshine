//! Sends audio packets to the client, and discovers its endpoint.

use crate::session::AuthorizationReceiver;
use crate::session::authorization::MediaStream;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::ReadableUdpSocket;
use async_shutdown::ShutdownManager;
use std::time::{Duration, Instant};
#[cfg(test)]
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// Direct UDP send target shared between the audio packet handler (which owns
/// PING discovery, pause barriers and QoS) and `audio-encode`, so encoded audio
/// datagrams go straight out from the encoder thread without per-packet `Vec`
/// allocations or Tokio worker wakeups.
pub(crate) struct DirectAudioTarget {
	socket: std::net::UdpSocket,
	authorization: AuthorizationReceiver,
	endpoint: std::sync::Mutex<Option<(AuthorizationGeneration, std::net::SocketAddr)>>,
	active_generation: std::sync::atomic::AtomicU64,
	/// Packets queued onto the async fallback channel (e.g. after `WouldBlock`)
	/// that have not yet been drained by the packet handler. While non-zero,
	/// subsequent packets also route through the channel to preserve send order.
	queued_backlog: std::sync::atomic::AtomicUsize,
	/// When a send error was last logged. A dead route fails every packet
	/// (about 250 a second with FEC), so failures are logged at most every
	/// [`SEND_ERROR_LOG_INTERVAL`].
	last_send_error: std::sync::Mutex<Option<Instant>>,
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
			endpoint: std::sync::Mutex::new(None),
			active_generation: std::sync::atomic::AtomicU64::new(0),
			queued_backlog: std::sync::atomic::AtomicUsize::new(0),
			last_send_error: std::sync::Mutex::new(None),
		})
	}

	pub(crate) fn note_queued(&self) {
		self.queued_backlog.fetch_add(1, std::sync::atomic::Ordering::Release);
	}

	pub(crate) fn note_drained(&self) {
		let mut current = self.queued_backlog.load(std::sync::atomic::Ordering::Acquire);
		while current > 0 {
			match self.queued_backlog.compare_exchange_weak(
				current,
				current - 1,
				std::sync::atomic::Ordering::AcqRel,
				std::sync::atomic::Ordering::Acquire,
			) {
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
		client_address: Option<(AuthorizationGeneration, std::net::SocketAddr)>,
	) {
		if started
			&& !paused
			&& let Some((discovered, addr)) = client_address
			&& discovered == active_generation
		{
			*self.endpoint.lock().unwrap() = Some((active_generation, addr));
			self.active_generation
				.store(active_generation.get(), std::sync::atomic::Ordering::Release);
		} else {
			self.active_generation.store(0, std::sync::atomic::Ordering::Release);
			*self.endpoint.lock().unwrap() = None;
		}
	}

	pub(crate) fn try_send(&self, generation: AuthorizationGeneration, data: &[u8]) -> DirectSendOutcome {
		{
			let auth = self.authorization.borrow();
			if auth.generation() != generation {
				return DirectSendOutcome::Drop;
			}
			if auth.browser().is_some() {
				return DirectSendOutcome::FallbackChannel;
			}
		}
		if self.active_generation.load(std::sync::atomic::Ordering::Acquire) != generation.get() {
			return DirectSendOutcome::Drop;
		}
		if self.queued_backlog.load(std::sync::atomic::Ordering::Acquire) > 0 {
			return DirectSendOutcome::FallbackChannel;
		}
		// Hold the endpoint lock across the non-blocking `send_to` so
		// `publish(..., paused = true, ...)` cannot acknowledge Pause until any
		// in-flight direct send to the old endpoint has completed.
		let endpoint = self.endpoint.lock().unwrap();
		let Some((endpoint_gen, addr)) = *endpoint else {
			return DirectSendOutcome::Drop;
		};
		if endpoint_gen != generation {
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

/// `worker` was registered by the caller before spawning, so a stop before
/// `StartB` still waits for this task to drop its socket.
///
/// Lifecycle commands (pause, epoch activation) and endpoint discovery are
/// served from the start, so a reconnect can negotiate with workers that never
/// received `StartB`. Packets are sent only after `StartB`, to the endpoint the
/// active generation discovered, while that generation is still current.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_handle_audio_packets(
	packet_rx: mpsc::Receiver<AudioPacketMessage>,
	socket: UdpSocket,
	authorization: AuthorizationReceiver,
	initial_generation: AuthorizationGeneration,
	demand: crate::session::stream::MediaDemand,
	start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	worker: WorkerGuard,
) {
	spawn_handle_audio_packets_with_direct(
		packet_rx,
		ReadableUdpSocket::from_tokio(socket).unwrap(),
		authorization,
		initial_generation,
		demand,
		start,
		stop,
		worker,
		None,
	);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_handle_audio_packets_with_direct(
	packet_rx: mpsc::Receiver<AudioPacketMessage>,
	socket: ReadableUdpSocket,
	authorization: AuthorizationReceiver,
	initial_generation: AuthorizationGeneration,
	demand: crate::session::stream::MediaDemand,
	start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	worker: WorkerGuard,
	direct_target: Option<std::sync::Arc<DirectAudioTarget>>,
) {
	tokio::spawn(async move {
		// Declared first so it is released after the socket, cloned direct-target
		// socket, and channel below.
		let _worker = worker;
		let socket = socket;
		let direct_target = direct_target;
		let mut packet_rx = packet_rx;
		if stop.is_shutdown_triggered() {
			tracing::debug!("Audio packet handler stopped before start signal.");
			return;
		}
		let start = start.wait(&stop);
		tokio::pin!(start);
		let mut started = false;

		let mut buf = [0; 1024];
		let mut client_address = None;
		let mut paused = false;
		let mut active_generation = initial_generation;
		let publish_direct =
			|started: bool, paused: bool, active_generation: AuthorizationGeneration, client_address| {
				if let Some(target) = &direct_target {
					target.publish(started, paused, active_generation, client_address);
				}
			};

		while !stop.is_shutdown_triggered() {
			tokio::select! {
				result = &mut start, if !started => {
					if result.is_err() {
						tracing::debug!("Audio packet handler stopped before start signal.");
						break;
					}
					started = true;
					publish_direct(started, paused, active_generation, client_address);
				},
				message = stop.wrap_cancel(packet_rx.recv()) => {
					match message {
						Ok(Some(AudioPacketMessage::Pause(ready))) => {
							if !paused { client_address = None; }
							paused = true;
							demand.set(false);
							publish_direct(started, paused, active_generation, client_address);
							let _ = ready.send(());
						},
						Ok(Some(AudioPacketMessage::BeginEpoch { generation, qos, ready })) => {
							active_generation = generation;
							paused = false;
							demand.set(true);
							crate::session::stream::qos::apply(&socket, crate::session::stream::qos::MediaClass::Audio, qos);
							publish_direct(started, paused, active_generation, client_address);
							let _ = ready.send(());
						},
						Ok(Some(AudioPacketMessage::Packet { generation, data: packet })) => {
							let deliverable = started && !paused && generation == active_generation;
							let browser = {
								let current = authorization.borrow();
								(deliverable && generation == current.generation()).then(|| current.browser().cloned()).flatten()
							};
							if let Some(browser) = browser {
								// A browser gets the Opus data packets of its unencrypted context;
								// it conceals a lost packet instead of using audio FEC.
								if let Some(opus) = crate::session::browser::audio_payload(&packet) {
									browser.send_audio(opus.to_vec());
								}
							} else if let Some((_, client_address)) = client_address.filter(|(discovered, _)| started && !paused && *discovered == generation && generation == active_generation && generation == authorization.borrow().generation())
								&& let Err(e) = stop.wrap_cancel(socket.send_to(packet.as_slice(), client_address)).await.unwrap_or(Ok(0)) {
									tracing::warn!("Failed to send packet to client: {e}");
								}
							if let Some(target) = &direct_target {
								target.note_drained();
							}
						},
						_ => {
							tracing::debug!("Audio packet channel closed.");
							break;
						},
					}
				},

				message = stop.wrap_cancel(socket.recv_from(&mut buf)) => {
					let (len, address) = match message {
						Ok(Ok((len, address))) => (len, address),
						Ok(Err(e)) => {
							tracing::warn!("Failed to receive message: {e}");
							break;
						},
						Err(_) => break,
					};

					// Only the current launch/resume generation may (re)discover the
					// destination; the source port may change (NAT, client sockets).
					if authorization.borrow().admits_media_ping(MediaStream::Audio, address, &buf[..len]) {
						tracing::trace!("Received audio stream PING message from {address}.");
						client_address = Some((authorization.borrow().generation(), address));
						publish_direct(started, paused, active_generation, client_address);
					} else {
						tracing::debug!(%address, len, "Ignoring unauthorized audio endpoint discovery datagram");
					}
				},
			}
		}

		publish_direct(false, true, active_generation, None);
		tracing::debug!("Audio packet stream stopped.");
	});
}
