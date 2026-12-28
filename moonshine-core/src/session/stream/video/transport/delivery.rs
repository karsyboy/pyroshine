//! The packet sender: serves epoch commands, discovers the client's endpoint and
//! paces each frame to it.

use std::future::Future;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::{mpsc, watch};

use super::gso_socket::{FramePacing, LATE_FRAME_SLOT_TENTHS, SendStats, UdpGsoSocket, duration_micros_u64};
use super::link_budget;
use super::loss_pace::{LossPace, Pace, SlowPace};
use super::packet_size::{LossWatch, Traffic};
use super::shard_batch::{CompletionDisposition, ShardBatch};
use crate::session::AuthorizationReceiver;
use crate::session::authorization::{MediaStream, StreamAuthorization};
use crate::session::browser::EncodedFrame;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::counters::StreamCounters;
use crate::session::stream::video::context::VideoStreamContext;
use crate::session::stream::video::diagnostics::{EgressQueueDrops, TransportWindow};
use crate::session::stream::{MediaDemand, qos};

// Almost every message on this small bounded channel is `Batch(ShardBatch)`;
// keep it unboxed so video frames avoid a per-frame heap allocation.
#[allow(clippy::large_enum_variant)]
pub(in crate::session::stream) enum VideoPacketMessage {
	Batch(ShardBatch),
	Pause(tokio::sync::oneshot::Sender<()>),
	/// Ordered after every batch of the previous epoch. Delivery resumes only
	/// for `generation`, and only while it is the current authorization.
	BeginEpoch {
		context: VideoStreamContext,
		generation: AuthorizationGeneration,
		ready: tokio::sync::oneshot::Sender<()>,
	},
	/// An encoded frame for a browser's generation (see `session::browser`).
	Encoded(EncodedFrame),
	/// A live bitrate update, ordered before the first batch encoded with it:
	/// frames are paced over their bytes at the bitrate (and conventional burst
	/// ceiling) they were encoded for. The next `BeginEpoch` restores the
	/// negotiated rate.
	PacingBitrate {
		bitrate_bps: u64,
		burst_bps: Option<u64>,
	},
}

/// Sends a stream's frames to its client, on a task or thread of its own.
///
/// Delivery is bound to one authorization generation: the epoch the last
/// `BeginEpoch` (or the initial start) activated. A batch is sent only after
/// `StartB`, to an endpoint that generation discovered, while it is still the
/// current authorization. A `/resume` therefore ends delivery to the replaced
/// client at once, including a paced send in progress; datagrams already
/// handed to the kernel cannot be recalled. Pause/epoch commands and endpoint
/// discovery are served before `StartB` so a reconnect never waits on it.
pub(in crate::session::stream::video) struct PacketSender {
	pub(in crate::session::stream::video) packets: mpsc::Receiver<VideoPacketMessage>,
	/// Urgent pauses, which overtake the packets still queued.
	pub(in crate::session::stream::video) pauses: watch::Receiver<u64>,
	pub(in crate::session::stream::video) socket: UdpGsoSocket,
	pub(in crate::session::stream::video) authorization: AuthorizationReceiver,
	/// The generation of the active epoch.
	pub(in crate::session::stream::video) generation: AuthorizationGeneration,
	/// Whether frames would reach a client.
	pub(in crate::session::stream::video) demand: MediaDemand,
	pub(in crate::session::stream::video) stop: ShutdownManager<SessionShutdownReason>,
	pub(in crate::session::stream::video) pacing: Option<FramePacing>,
	/// The pace at which the client measured that whole frames reach it; 0 without one.
	pub(in crate::session::stream::video) measured_pace_bps: u64,
	/// Slows frames down while the client loses them to bursts.
	pub(in crate::session::stream::video) loss_pace: Arc<LossPace>,
	pub(in crate::session::stream::video) fps: u32,
	pub(in crate::session::stream::video) log_stats: bool,
	pub(in crate::session::stream::video) counters: Arc<StreamCounters>,
}

impl PacketSender {
	/// `worker` was registered by the caller, so a stop before `StartB` still
	/// waits for the sender to drop its socket.
	pub(in crate::session::stream::video) fn spawn(mut self, start: StartWaiter, worker: WorkerGuard) {
		// An activated epoch is not yet deliverable until StartB and the current
		// client's PING. In particular, do not discard the only recovery frame of
		// an idle desktop while its endpoint is still being discovered.
		self.demand.set(false);
		let runtime = tokio::runtime::Handle::current();
		let dedicated_thread = runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread;
		if dedicated_thread {
			self.socket.set_direct_pacing(true);
		}
		let run = async move {
			// Released after the sender dropped its socket and channel.
			let _worker = worker;
			Delivery::new(self).run(start).await;
		};
		if !dedicated_thread {
			tokio::spawn(run);
			return;
		}
		// A dedicated thread paces with `clock_nanosleep`, so ~2,000 Hz GSO
		// pacing never churns Tokio's reactor or occupies a worker. Its worker
		// guard tracks its lifetime; if the thread cannot start, dropping the
		// guard stops the session.
		let spawned = std::thread::Builder::new().name("video-tx".to_string()).spawn(move || {
			crate::session::scheduling::wake_on_time();
			runtime.block_on(run)
		});
		if let Err(e) = spawned {
			tracing::error!("Failed to start the video-tx thread: {e}");
		}
	}
}

/// Why a send ended early.
enum Interruption {
	Paused,
	/// Another client, or another epoch of it, is authorized now.
	Replaced,
}

/// Wait for `send` unless delivery is paused or `generation` loses its
/// authorization first.
async fn while_authorized<T>(
	pauses: &mut watch::Receiver<u64>,
	authorization: &mut AuthorizationReceiver,
	generation: AuthorizationGeneration,
	send: impl Future<Output = T>,
) -> Result<T, Interruption> {
	tokio::pin!(send);
	loop {
		tokio::select! {
			biased;
			Ok(()) = pauses.changed() => return Err(Interruption::Paused),
			Ok(()) = authorization.changed() => {
				if authorization.borrow_and_update().generation() != generation {
					return Err(Interruption::Replaced);
				}
			},
			result = &mut send => return Ok(result),
		}
	}
}

/// The sender's loop and what it knows about the client.
struct Delivery {
	sender: PacketSender,
	started: bool,
	paused: bool,
	/// The discovered endpoint, for the generation and the move it was
	/// discovered in.
	endpoint: Option<((AuthorizationGeneration, u32), SocketAddr)>,
	window: TransportWindow,
	queue_drops: EgressQueueDrops,
	/// Rate-limits the GSO-fallback warning.
	last_send_warning: Option<Instant>,
	/// Notices when jumbo packets do not arrive.
	loss: LossWatch,
	sent_packets: u64,
}

impl Delivery {
	fn new(sender: PacketSender) -> Self {
		Self {
			started: false,
			paused: false,
			endpoint: None,
			window: TransportWindow::new(sender.log_stats),
			queue_drops: EgressQueueDrops::new(),
			last_send_warning: None,
			loss: LossWatch::default(),
			sent_packets: 0,
			sender,
		}
	}

	async fn run(mut self, start: StartWaiter) {
		let stop = self.sender.stop.clone();
		if stop.is_shutdown_triggered() {
			tracing::debug!("Video packet handler stopped before start signal.");
			return;
		}
		let start = start.wait(&stop);
		tokio::pin!(start);
		let mut ping = [0; 1024];
		while !stop.is_shutdown_triggered() {
			let sender = &mut self.sender;
			let flow = tokio::select! {
				result = &mut start, if !self.started => {
					self.started = result.is_ok();
					if !self.started {
						tracing::debug!("Video packet handler stopped before start signal.");
						break;
					}
					ControlFlow::Continue(())
				},
				Ok(()) = sender.pauses.changed() => {
					self.pause();
					ControlFlow::Continue(())
				},
				message = stop.wrap_cancel(sender.packets.recv()) => match message {
					Ok(Some(message)) => self.handle(message).await,
					Ok(None) => {
						tracing::debug!("Video packet channel closed.");
						break;
					},
					Err(_) => break,
				},
				Ok(()) = sender.authorization.changed() => {
					sender.authorization.borrow_and_update();
					ControlFlow::Continue(())
				},
				received = stop.wrap_cancel(sender.socket.recv_from(&mut ping)) => match received {
					Ok(Ok((len, address))) => {
						self.discover(address, &ping[..len]);
						ControlFlow::Continue(())
					},
					Ok(Err(e)) => {
						tracing::warn!("Failed to receive message: {e}");
						break;
					},
					Err(_) => break,
				},
			};
			if flow.is_break() {
				break;
			}
			self.update_demand();
		}
		tracing::debug!("Video packet stream stopped.");
	}

	/// A PING names the client's endpoint. Only the current launch/resume
	/// generation may (re)discover the destination; the source port may change
	/// (NAT, client sockets).
	fn discover(&mut self, address: SocketAddr, datagram: &[u8]) {
		let sender = &mut self.sender;
		let authorization = sender.authorization.borrow();
		if authorization.admits_media_ping(MediaStream::Video, address, datagram) {
			tracing::trace!("Received video stream PING message from {address}.");
			self.endpoint = Some(((authorization.generation(), authorization.moves()), address));
			if authorization.roamed() {
				// Before the encoder makes the key frame for the new address.
				sender.socket.jumbo_path().give_up("the client changed networks");
			}
			sender.socket.settle(address);
		} else {
			tracing::debug!(%address, len = datagram.len(), "Ignoring unauthorized video endpoint discovery datagram");
		}
	}

	/// Stop delivery until the next `BeginEpoch`. A PING may discover the next
	/// endpoint meanwhile, so a repeated pause does not forget it.
	fn pause(&mut self) {
		if !self.paused {
			self.endpoint = None;
		}
		self.paused = true;
		self.sender.demand.set(false);
	}

	fn enabled(&self) -> bool {
		self.started && !self.paused
	}

	/// Where the active epoch's frames may be sent now.
	fn deliverable(&self) -> Option<SocketAddr> {
		let current = self.sender.authorization.borrow();
		deliverable(self.endpoint, self.enabled(), self.sender.generation, &current)
	}

	fn update_demand(&self) {
		let browser = {
			let current = self.sender.authorization.borrow();
			browser_deliverable(self.enabled(), self.sender.generation, &current)
		};
		self.sender.demand.set(browser || self.deliverable().is_some());
	}

	async fn handle(&mut self, message: VideoPacketMessage) -> ControlFlow<()> {
		match message {
			VideoPacketMessage::Batch(batch) => return self.send(batch).await,
			VideoPacketMessage::Encoded(frame) => return self.send_to_browser(frame).await,
			VideoPacketMessage::Pause(ready) => {
				// The FIFO barrier can win before changed(). Consume
				// its urgent notification before acknowledging; otherwise
				// that old notification could pause the next BeginEpoch.
				self.sender.pauses.borrow_and_update();
				self.pause();
				let _ = ready.send(());
			},
			VideoPacketMessage::BeginEpoch {
				context,
				generation,
				ready,
			} => {
				self.sender.pacing = context.frame_pacing();
				self.sender.measured_pace_bps = context.measured_pace_bps();
				self.sender.fps = context.fps;
				if generation != self.sender.generation {
					self.sender.socket.jumbo_path().renew();
					self.loss = LossWatch::default();
				}
				self.sender.generation = generation;
				self.paused = false;
				self.sender.socket.expect_encryption(context.encrypt_video);
				qos::apply(&self.sender.socket, qos::MediaClass::Video, context.qos);
				let _ = ready.send(());
			},
			VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps } => {
				if let Some(pacing) = self.sender.pacing.as_mut() {
					pacing.bitrate_bps = bitrate_bps;
					pacing.burst_bps = burst_bps.unwrap_or(pacing.burst_bps);
				}
			},
		}
		ControlFlow::Continue(())
	}

	/// The frame's credit is released when it is sent or dropped here.
	async fn send_to_browser(&mut self, frame: EncodedFrame) -> ControlFlow<()> {
		let enabled = self.enabled();
		let sender = &mut self.sender;
		let browser = {
			let current = sender.authorization.borrow();
			(enabled && current.generation() == sender.generation)
				.then(|| current.browser().cloned())
				.flatten()
		};
		let Some(browser) = browser else {
			return ControlFlow::Continue(());
		};
		let send = sender.stop.wrap_cancel(browser.send_video(frame));
		match while_authorized(&mut sender.pauses, &mut sender.authorization, sender.generation, send).await {
			Ok(Err(_stopped)) => return ControlFlow::Break(()),
			Err(Interruption::Paused) => self.pause(),
			// A browser that has gone is noticed by `update_demand`.
			Ok(Ok(_)) | Err(Interruption::Replaced) => {},
		}
		ControlFlow::Continue(())
	}

	async fn send(&mut self, mut batch: ShardBatch) -> ControlFlow<()> {
		let mut sent = None;
		if let Some(address) = self.deliverable() {
			if batch.shard_count() == 0 {
				return ControlFlow::Continue(());
			}
			batch.mark_send_started();
			let Some(stats) = self.transmit(&mut batch, address).await else {
				if self.sender.stop.is_shutdown_triggered() {
					self.release(batch, CompletionDisposition::Cancelled);
					return ControlFlow::Break(());
				}
				self.release(batch, CompletionDisposition::Discarded);
				return ControlFlow::Continue(());
			};
			if tracing::enabled!(tracing::Level::TRACE) {
				trace_frame(&batch, &stats, self.sender.fps);
			}
			// Before the frame is released: the next one may be made into packets right after.
			self.watch_jumbo_packets(&stats);
			sent = Some((address, stats));
		}
		// A client replaced while its last shards left is not credited with them.
		if self.deliverable().is_some() {
			batch.notify_sent();
			drop(batch);
		} else {
			self.release(batch, CompletionDisposition::Discarded);
		}
		// Writes to the log and asks the kernel, and nothing needs to wait for that: the
		// pipeline has the frame's credit and buffer back.
		if let Some((address, stats)) = sent {
			self.record(&stats);
			self.count_queue_drops(address);
		}
		ControlFlow::Continue(())
	}

	fn count_queue_drops(&mut self, address: SocketAddr) {
		let sender = &self.sender;
		let link_bps = sender.pacing.map_or(0, |pacing| pacing.link_bps);
		sender
			.counters
			.record_host_queue_drops(self.queue_drops.poll(address.ip(), link_bps));
	}

	/// Send a batch, or `None` if a pause, a replaced authorization or the
	/// session's end stopped its remaining shards. A socket that stops draining
	/// cannot block any of them.
	async fn transmit(&mut self, batch: &mut ShardBatch, address: SocketAddr) -> Option<SendStats> {
		let sender = &mut self.sender;
		let generation = sender.generation;
		let stop = &sender.stop;
		// Checked between paced chunks, where the sender does not await.
		let pauses = sender.pauses.clone();
		let mut authorization = sender.authorization.clone();
		let (mut authorized, moves, roamed) = {
			let current = authorization.borrow_and_update();
			(current.generation() == generation, current.moves(), current.roamed())
		};
		let mut pacing = sender.pacing.map(|pacing| {
			if roamed {
				pacing.on_an_unknown_link()
			} else {
				at_measured_pace(pacing, sender.measured_pace_bps, batch)
			}
		});
		let mut segments = None;
		let mut learns_pace = false;
		if let Some(pacing) = pacing.as_mut() {
			let (path, frame, now) = ((generation, moves), batch.frame_number(), Instant::now());
			// Only PyroWave's frames have a capture slot. Without a burst rate they already
			// take as long as they may.
			if pacing.frame_interval.is_zero() {
				let usual = pacing.on_an_unknown_link();
				let link = pacing.burst_bps > usual.burst_bps;
				match sender.loss_pace.pace(path, frame, now, link) {
					Pace::Link => {},
					Pace::Usual => *pacing = usual,
					Pace::Slower => {
						let slow = SlowPace::new(pacing.bitrate_bps, batch);
						pacing.burst_bps = usual.burst_bps.min(slow.burst_bps);
						segments = Some(slow.datagrams);
					},
				}
			} else if pacing.burst_bps > 0 {
				match sender.loss_pace.limit(path, frame, now) {
					Some(pace_bps) => {
						pacing.burst_bps = pacing.burst_bps.min(pace_bps);
						*pacing = at_measured_pace(*pacing, pace_bps, batch);
					},
					None => learns_pace = true,
				}
			}
		}
		sender.socket.limit_segments(segments);
		let should_stop = move || {
			if authorization.has_changed().unwrap_or(false) {
				authorized = authorization.borrow_and_update().generation() == generation;
			}
			!authorized || stop.is_shutdown_triggered() || pauses.has_changed().unwrap_or(false)
		};
		let send = stop.wrap_cancel(
			sender
				.socket
				.send_batch_interruptible(batch, address, pacing, should_stop),
		);
		let sent = while_authorized(&mut sender.pauses, &mut sender.authorization, generation, send).await;
		match sent {
			Ok(Ok(Some(stats))) => {
				if learns_pace {
					self.sender
						.loss_pace
						.sent(stats.wire_pace_bps(batch.shard_count() as u64));
				}
				return Some(stats);
			},
			Err(Interruption::Paused) => self.pause(),
			Ok(Ok(None)) if self.sender.pauses.has_changed().unwrap_or(false) => {
				self.sender.pauses.borrow_and_update();
				self.pause();
			},
			Ok(Ok(None) | Err(_)) | Err(Interruption::Replaced) => {},
		}
		None
	}

	/// Finish a batch that was not (completely) sent.
	fn release(&mut self, mut batch: ShardBatch, disposition: CompletionDisposition) {
		let completion = batch.finish(disposition);
		self.window
			.record(&SendStats::released(completion), self.sender.packets.len());
	}

	fn record(&mut self, stats: &SendStats) {
		let sender = &self.sender;
		self.window.record(stats, sender.packets.len());
		sender
			.counters
			.record_socket_waits(stats.would_block_events, stats.writable_wait);
		let failed = stats.fallback_chunks > 0 || stats.outcome.failed_datagrams > 0;
		if failed
			&& self
				.last_send_warning
				.is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
		{
			tracing::warn!(
				last_error = ?stats.outcome.last_error,
				"Video transport: {} fallback chunks, {} failed datagrams",
				stats.fallback_chunks,
				stats.outcome.failed_datagrams
			);
			self.last_send_warning = Some(Instant::now());
		}
	}

	/// Go on with normal packets once jumbo packets cannot arrive.
	fn watch_jumbo_packets(&mut self, stats: &SendStats) {
		self.sent_packets += stats.outcome.submitted_datagrams as u64;
		let socket = &mut self.sender.socket;
		let path = socket.jumbo_path();
		if !path.in_use() {
			return;
		}
		let counters = &self.sender.counters;
		let traffic = Traffic {
			sent: self.sent_packets,
			arrived: counters.arrived_packets(),
			requests: counters.recovery_requests(),
		};
		if stats.oversized {
			socket.leave_jumbo_packets();
		} else if self.loss.follow(traffic, Instant::now()) {
			path.give_up("they do not reach the client");
		}
	}
}

/// `pacing` for a frame that goes no faster than the pace that the client measured.
fn at_measured_pace(pacing: FramePacing, pace_bps: u64, batch: &ShardBatch) -> FramePacing {
	if pace_bps == 0 {
		return pacing;
	}
	let limit = link_budget::measured_pace_limit(
		pace_bps,
		batch.as_bytes().len() as u64,
		batch.shard_count() as u64,
		pacing.frame_interval * LATE_FRAME_SLOT_TENTHS / 10,
	);
	let link_bps = match pacing.link_bps {
		0 => limit,
		link => link.min(limit),
	};
	FramePacing { link_bps, ..pacing }
}

fn trace_frame(batch: &ShardBatch, stats: &SendStats, fps: u32) {
	let effective_wire_bitrate = (u128::from(stats.wire_bytes) * 8_000_000)
		.checked_div(stats.elapsed.as_micros())
		.map_or(0, |bps| bps.min(u128::from(u64::MAX)) as u64);
	tracing::trace!(
		frame_number = batch.frame_number(),
		fps,
		shard_size = batch.shard_size(),
		encoded_bytes = batch.encoded_size(),
		wire_bytes = stats.wire_bytes,
		data_shards = batch.data_shards(),
		parity_shards = batch.parity_shards(),
		total_shards = batch.shard_count(),
		fec_blocks = batch.fec_blocks(),
		gso_segments_per_send = stats.gso_segments_per_send,
		gso_sends = stats.gso_sends,
		final_chunk_segments = stats.final_chunk_segments,
		final_chunk_bytes = stats.final_chunk_bytes,
		per_shard_sends = stats.per_shard_sends,
		would_block_events = stats.would_block_events,
		gso_fallback_chunks = stats.fallback_chunks,
		send_us = duration_micros_u64(stats.elapsed),
		pacing_window_us = duration_micros_u64(stats.pacing_duration),
		scheduled_pacing_us = duration_micros_u64(stats.scheduled_pacing_duration),
		initial_pacing_lateness_us = duration_micros_u64(stats.initial_pacing_lateness),
		max_pacing_lateness_us = duration_micros_u64(stats.max_pacing_lateness),
		pacing_rebased = stats.pacing_rebased,
		backpressure_rebases = stats.backpressure_rebases,
		effective_wire_bitrate,
		"Video frame transport"
	);
}

/// The endpoint a batch may be sent to: only once started and not paused, only
/// to the endpoint the active epoch's generation discovered, and only while
/// that generation is the current authorization. After a move only a new PING
/// tells where the client is; until then the encoder waits, and starts with the
/// key frame that the move asked for.
fn deliverable(
	client_address: Option<((AuthorizationGeneration, u32), SocketAddr)>,
	enabled: bool,
	active_generation: AuthorizationGeneration,
	current: &StreamAuthorization,
) -> Option<SocketAddr> {
	client_address
		.filter(|(discovered, _)| {
			enabled && current.generation() == active_generation && *discovered == (active_generation, current.moves())
		})
		.map(|(_, address)| address)
}

/// Whether frames go to a browser: once started and not paused, while the active epoch's
/// generation is current and belongs to a browser that is still connected.
fn browser_deliverable(
	enabled: bool,
	active_generation: AuthorizationGeneration,
	current: &StreamAuthorization,
) -> bool {
	enabled
		&& current.generation() == active_generation
		&& current.browser().is_some_and(|browser| browser.is_connected())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::transport::fec::FrameFecStatus;
	use crate::session::stream::video::transport::shard_batch::ShardBuf;

	type Senders = (
		mpsc::Sender<VideoPacketMessage>,
		watch::Sender<u64>,
		watch::Sender<StreamAuthorization>,
	);

	/// A started delivery to `address`.
	async fn delivery(address: SocketAddr) -> (Delivery, Senders) {
		let generation = AuthorizationGeneration::new(1);
		let (packets_tx, packets) = mpsc::channel(1);
		let (pauses_tx, pauses) = watch::channel(0);
		let (authorization_tx, authorization) =
			watch::channel(StreamAuthorization::new(generation, address.ip()).unwrap());
		let mut delivery = Delivery::new(PacketSender {
			packets,
			pauses,
			socket: UdpGsoSocket::new("127.0.0.1", 0).await.unwrap(),
			authorization,
			generation,
			demand: MediaDemand::new(),
			stop: ShutdownManager::new(),
			pacing: None,
			measured_pace_bps: 0,
			loss_pace: Default::default(),
			fps: 60,
			log_stats: false,
			counters: Default::default(),
		});
		delivery.started = true;
		delivery.endpoint = Some(((generation, 0), address));
		(delivery, (packets_tx, pauses_tx, authorization_tx))
	}

	/// The next frame may wait for this one's credit, and the log and the kernel
	/// may take a while.
	#[tokio::test]
	async fn a_sent_frame_is_released_before_the_summary_and_the_queue_reading() {
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let address = client.local_addr().unwrap();
		let (mut delivery, _senders) = delivery(address).await;
		let created = delivery.queue_drops.checked();
		delivery.window = TransportWindow::due();

		let mut batch = ShardBuf::new(3, 64, 0).into_batch();
		let (sent, completed) = std::sync::mpsc::sync_channel(1);
		batch.set_send_completion(sent);
		assert!(delivery.send(batch).await.is_continue());

		let completion = completed.try_recv().unwrap();
		assert_eq!(completion.disposition, CompletionDisposition::Submitted);
		// The first frame to a client always takes a reading.
		assert!(delivery.queue_drops.checked() > created);
		assert!(delivery.queue_drops.checked() >= completion.finished_at);
		assert!(delivery.window.started() >= completion.finished_at, "summary");
	}

	/// The next frame may be made into packets as soon as this one is released.
	#[tokio::test]
	async fn jumbo_packets_are_given_up_before_the_frame_is_released() {
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let (mut delivery, _senders) = delivery(client.local_addr().unwrap()).await;
		let jumbo = delivery.sender.socket.jumbo_path();
		assert_eq!(jumbo.packet_size(8192, 1_000_000), 8192);
		assert!(jumbo.in_use());
		// No route takes a datagram of this size.
		let mut batch = ShardBuf::new(1, super::super::gso_socket::MAX_UDP_PAYLOAD + 1, 0).into_batch();
		let (released, in_use) = std::sync::mpsc::sync_channel(1);
		batch.observe_completion(move |_| released.send(jumbo.in_use()).unwrap());
		assert!(delivery.send(batch).await.is_continue());
		assert!(!in_use.try_recv().unwrap());
	}

	/// A frame of 365 packets, 1474 bytes each with their headers: 6.62 ms at 650 Mb/s.
	fn frame(origin: Instant) -> ShardBatch {
		let mut batch = ShardBuf::new(365, 1408, 0).into_batch();
		batch.set_frame_metadata(1, 416_000, 303, 62, 2);
		batch.set_pacing_origin(origin);
		batch
	}

	const PACE: u64 = 650_000_000;

	fn pacing(link_bps: u64) -> FramePacing {
		FramePacing {
			bitrate_bps: 200_000_000,
			frame_interval: Duration::from_secs(1) / 60,
			link_bps,
			burst_bps: PACE,
		}
	}

	#[tokio::test]
	async fn a_late_frame_keeps_the_measured_pace() {
		let mut socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let own = socket.local_addr().unwrap();
		// Little, and after the frame's window and its whole slot.
		for late in [0, 1, 8, 20] {
			let mut batch = frame(Instant::now() - Duration::from_millis(late));
			let pacing = at_measured_pace(pacing(0), PACE, &batch);
			let stats = socket
				.send_batch_interruptible(&mut batch, own, Some(pacing), || false)
				.await
				.unwrap();
			let window = link_budget::serialization_floor(PACE, stats.planned_wire_bytes, 365);
			assert_eq!(stats.scheduled_pacing_duration, window, "{late} ms late");
		}
	}

	/// 303 data and 62 parity packets, of which the hop passed on every other one from the 100th on.
	fn half_lost(frame_index: u32) -> FrameFecStatus {
		FrameFecStatus {
			frame_index,
			total_data_packets: 303,
			total_parity_packets: 62,
			received_data_packets: 201,
			received_parity_packets: 31,
			missing_packets_before_highest: 132,
			next_contiguous_sequence_number: 100,
			highest_received_sequence_number: 363,
			..Default::default()
		}
	}

	#[tokio::test]
	async fn pyrowave_slows_down_for_a_slower_hop_unless_it_already_takes_its_time() {
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let address = client.local_addr().unwrap();
		for (burst_bps, measured_pace_bps) in [(PACE, 0), (PACE, PACE), (0, 0)] {
			let (mut delivery, _senders) = delivery(address).await;
			delivery.sender.pacing = Some(FramePacing {
				burst_bps,
				..pacing(2_325_000_000)
			});
			delivery.sender.measured_pace_bps = measured_pace_bps;
			let mut windows = Vec::new();
			for number in 1..=4 {
				let mut batch = frame(Instant::now());
				batch.set_frame_metadata(number, 416_000, 303, 62, 2);
				let stats = delivery.transmit(&mut batch, address).await.unwrap();
				windows.push(stats.scheduled_pacing_duration);
				delivery.sender.loss_pace.report(&half_lost(number), Instant::now());
			}
			// 6.6 ms, then 14.7 ms at nine tenths of half the pace.
			assert_eq!(windows[3] > windows[2] * 2, burst_bps > 0, "{windows:?}");
		}
	}

	/// A key frame of a 20 Mb/s HEVC stream between two ends with 1 Gb/s.
	#[tokio::test]
	async fn conventional_frames_leave_at_the_link_pace_until_the_client_loses_some() {
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let address = client.local_addr().unwrap();
		let (mut delivery, _senders) = delivery(address).await;
		let paced = |link: bool| {
			let mut context = VideoStreamContext {
				bitrate: 20_000_000,
				fps: 60,
				link_mbps: 1_000,
				client_link_mbps: if link { 1_000 } else { 0 },
				..Default::default()
			};
			context.format.codec = crate::session::stream::video::VideoCodec::Hevc;
			context.pace_by_link(link_budget::PyroWavePacing::Auto);
			context.frame_pacing()
		};
		let mut windows = Vec::new();
		for (number, link) in [(1, true), (2, true), (3, true), (4, true), (5, false)] {
			delivery.sender.pacing = paced(link);
			let mut batch = frame(Instant::now());
			batch.set_frame_metadata(number, 416_000, 303, 62, 2);
			let stats = delivery.transmit(&mut batch, address).await.unwrap();
			windows.push(stats.scheduled_pacing_duration);
			delivery.sender.loss_pace.report(&half_lost(number), Instant::now());
		}
		// 5.5 ms at 800 Mb/s for the first three, 44 ms at 100 Mb/s after they were lost.
		assert!(windows[2] * 7 < windows[3], "{windows:?}");
		let same = |a: Duration, b: Duration| a.abs_diff(b) < Duration::from_millis(1);
		assert!(same(windows[0], windows[2]), "{windows:?}");
		assert!(same(windows[3], windows[4]), "as on an unknown link: {windows:?}");
	}

	#[test]
	fn the_measured_pace_limits_what_the_link_allows() {
		let batch = frame(Instant::now());
		let limit = |link, pace| at_measured_pace(pacing(link), pace, &batch).link_bps;
		assert_eq!(limit(0, PACE), PACE);
		assert_eq!(limit(2_325_000_000, PACE), PACE);
		assert_eq!(limit(500_000_000, PACE), 500_000_000, "never above the link's share");
		assert_eq!(limit(0, 0), 0, "nothing measured");
		assert_eq!(limit(2_325_000_000, 0), 2_325_000_000);
		// Measured for a lower bitrate: 538 kB in the 15 ms that a frame may take.
		let needed = limit(0, 100_000_000);
		assert!((286_000_000..288_000_000).contains(&needed), "{needed}");
	}
}
