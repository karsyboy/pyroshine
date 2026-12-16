//! The packet sender: serves epoch commands, discovers the client's endpoint and
//! paces each frame to it.

use crate::session::AuthorizationReceiver;
use crate::session::authorization::MediaStream;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::{StartWaiter, WorkerGuard};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use async_shutdown::ShutdownManager;
use tokio::sync::{mpsc, watch};
// The UDP bandwidth calibration probe (`crate::calibration`) reuses the
// production sender so its datagrams leave with the stream's GSO cadence and pacing.
use super::gso_socket::duration_micros_u64;
use super::gso_socket::{FramePacing, UdpGsoSocket};
use super::shard_batch::ShardBatch;

use super::{gso_socket, shard_batch};
use crate::session::stream::video::context::VideoStreamContext;
use crate::session::stream::video::diagnostics;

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
	Encoded(crate::session::browser::EncodedFrame),
	/// A live bitrate update, ordered before the first batch encoded with it:
	/// frames are paced over their bytes at the bitrate (and conventional burst
	/// ceiling) they were encoded for. The next `BeginEpoch` restores the
	/// negotiated rate.
	PacingBitrate {
		bitrate_bps: u64,
		burst_bps: Option<u64>,
	},
}

/// `worker` was registered by the caller before spawning, so a stop before
/// `StartB` still waits for this task to drop its socket.
///
/// Delivery is bound to one authorization generation: the epoch the last
/// `BeginEpoch` (or the initial start) activated. A batch is sent only after
/// `StartB`, to an endpoint that generation discovered, while it is still the
/// current authorization. A `/resume` therefore ends delivery to the replaced
/// client at once, including a paced send in progress; datagrams already
/// handed to the kernel cannot be recalled. Pause/epoch commands and endpoint
/// discovery are served before `StartB` so a reconnect never waits on it.
#[allow(clippy::too_many_arguments)]
pub(in crate::session::stream::video) fn spawn_handle_video_packets(
	packet_rx: mpsc::Receiver<VideoPacketMessage>,
	mut pause_rx: watch::Receiver<u64>,
	socket: UdpGsoSocket,
	mut authorization: AuthorizationReceiver,
	initial_generation: AuthorizationGeneration,
	demand: MediaDemand,
	start: StartWaiter,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	worker: WorkerGuard,
	mut pacing: Option<FramePacing>,
	mut fps: u32,
	log_stats: bool,
	counters: std::sync::Arc<crate::session::stream::counters::StreamCounters>,
) {
	// An activated epoch is not yet deliverable until StartB and the current
	// client's PING. In particular, do not discard the only recovery frame of
	// an idle desktop while its endpoint is still being discovered.
	demand.set(false);
	let handle = tokio::runtime::Handle::current();
	let use_dedicated_thread = handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread;
	let mut socket = socket;
	if use_dedicated_thread {
		socket.set_direct_pacing(true);
	}
	let run = async move {
		// Declared first so it is released after the socket and channel below.
		let _worker = worker;
		let mut socket = socket;
		let mut packet_rx = packet_rx;
		if stop_session_manager.is_shutdown_triggered() {
			tracing::debug!("Video packet handler stopped before start signal.");
			return;
		}
		let start = start.wait(&stop_session_manager);
		tokio::pin!(start);
		let mut started = false;

		let mut buf = [0; 1024];
		// The discovered endpoint and the generation that discovered it.
		let mut client_address: Option<(AuthorizationGeneration, std::net::SocketAddr)> = None;
		let mut paused = false;
		let mut active_generation = initial_generation;
		// Rate-limits the GSO-fallback warning.
		let mut last_send_warn: Option<std::time::Instant> = None;
		let mut transport_window = diagnostics::TransportWindow::new(log_stats);
		let mut egress_queue_drops = diagnostics::EgressQueueDrops::new();

		while !stop_session_manager.is_shutdown_triggered() {
			let mut delivery_changed = false;
			tokio::select! {
				result = &mut start, if !started => {
					if result.is_err() {
						tracing::debug!("Video packet handler stopped before start signal.");
						break;
					}
					started = true;
					delivery_changed = true;
				},
				Ok(()) = pause_rx.changed() => {
					if !paused { client_address = None; }
					paused = true;
					demand.set(false);
				},
				message = stop_session_manager.wrap_cancel(packet_rx.recv()) => {
					match message {
						Ok(Some(VideoPacketMessage::Pause(ready))) => {
							// The FIFO barrier can win before changed(). Consume
							// its urgent notification before acknowledging; otherwise
							// that old notification could pause the next BeginEpoch.
							pause_rx.borrow_and_update();
							if !paused {
								client_address = None;
							}
							// PING may discover the next endpoint, but only an ordered
							// BeginEpoch from the producer can enable delivery again.
							paused = true;
							demand.set(false);
							let _ = ready.send(());
						},
						Ok(Some(VideoPacketMessage::BeginEpoch { context, generation, ready })) => {
							pacing = context.frame_pacing();
							fps = context.fps;
							active_generation = generation;
							paused = false;
							delivery_changed = true;
							crate::session::stream::qos::apply(
								&socket,
								crate::session::stream::qos::MediaClass::Video,
								context.qos,
							);
							let _ = ready.send(());
						},
						Ok(Some(VideoPacketMessage::Encoded(frame))) => {
							// The frame's credit is released when it is sent or dropped here.
							let browser = {
								let current = authorization.borrow();
								(started && !paused && current.generation() == active_generation)
									.then(|| current.browser().cloned())
									.flatten()
							};
							let Some(browser) = browser else {
								continue;
							};
							let result = {
								let send = stop_session_manager.wrap_cancel(browser.send_video(frame));
								tokio::pin!(send);
								loop {
									tokio::select! {
										biased;
										Ok(()) = pause_rx.changed() => {
											paused = true;
											client_address = None;
											break None;
										},
										Ok(()) = authorization.changed() => {
											if authorization.borrow_and_update().generation() != active_generation {
												break None;
											}
										},
										result = &mut send => break Some(result),
									}
								}
							};
							if matches!(result, Some(Err(_))) {
								break;
							}
							delivery_changed = true;
						},
						Ok(Some(VideoPacketMessage::PacingBitrate { bitrate_bps, burst_bps })) => {
							if let Some(pacing) = pacing.as_mut() {
								pacing.bitrate_bps = bitrate_bps;
								if let Some(burst_bps) = burst_bps {
									pacing.burst_bps = burst_bps;
								}
							}
						},
						Ok(Some(VideoPacketMessage::Batch(mut batch))) => {
							let current = authorization.borrow().generation();
							if let Some(addr) = deliverable(client_address, started && !paused, active_generation, current) {
								if batch.shard_count() == 0 {
									continue;
								}

								batch.mark_send_started();
								// Sends are wrapped in wrap_cancel so a socket that
								// stops draining cannot block session shutdown. A pause
								// or a replaced authorization stops the remaining shards.
								let pause_check = pause_rx.clone();
								let mut auth_check = authorization.clone();
								let auth_ok = auth_check.borrow_and_update().generation() == active_generation;
								let stop_ref = &stop_session_manager;
								let interrupted = {
									let send = stop_session_manager.wrap_cancel(socket.send_batch_interruptible(
										&mut batch,
										addr,
										pacing,
										move || {
											!auth_ok
												|| stop_ref.is_shutdown_triggered()
												|| pause_check.has_changed().unwrap_or(false)
												|| (auth_check.has_changed().unwrap_or(false)
													&& auth_check.borrow().generation() != active_generation)
										},
									));
									tokio::pin!(send);
									loop {
										tokio::select! {
											biased;
											Ok(()) = pause_rx.changed() => {
												paused = true;
												demand.set(false);
												client_address = None;
												break None;
											},
											Ok(()) = authorization.changed() => {
												if authorization.borrow_and_update().generation() != active_generation {
													demand.set(false);
													break None;
												}
											},
											result = &mut send => break Some(result),
										}
									}
								};
								let result = match interrupted {
									None => {
										let completion = batch.finish(shard_batch::CompletionDisposition::Discarded);
										transport_window.record(&gso_socket::SendStats::released(completion), packet_rx.len());
										continue;
									},
									Some(Ok(None)) => {
										if stop_session_manager.is_shutdown_triggered() {
											let completion = batch.finish(shard_batch::CompletionDisposition::Cancelled);
											transport_window.record(&gso_socket::SendStats::released(completion), packet_rx.len());
											break;
										}
										if pause_rx.has_changed().unwrap_or(false) {
											pause_rx.borrow_and_update();
											paused = true;
											demand.set(false);
											client_address = None;
										} else if authorization.borrow_and_update().generation() != active_generation {
											demand.set(false);
										}
										let completion = batch.finish(shard_batch::CompletionDisposition::Discarded);
										transport_window.record(&gso_socket::SendStats::released(completion), packet_rx.len());
										continue;
									},
									Some(Ok(Some(send_stats))) => Ok(send_stats),
									Some(Err(cancelled)) => Err(cancelled),
								};
								match result
								{
									Ok(send_stats) => {
										transport_window.record(&send_stats, packet_rx.len());
										counters.record_socket_waits(send_stats.would_block_events, send_stats.writable_wait);
										counters.record_host_queue_drops(
											egress_queue_drops.poll(addr.ip(), pacing.map_or(0, |pacing| pacing.link_bps)),
										);
										if (send_stats.fallback_chunks > 0 || send_stats.outcome.failed_datagrams > 0)
											&& last_send_warn
												.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1))
										{
											tracing::warn!(
												last_error = ?send_stats.outcome.last_error,
												"Video transport: {} fallback chunks, {} failed datagrams",
												send_stats.fallback_chunks, send_stats.outcome.failed_datagrams
											);
											last_send_warn = Some(std::time::Instant::now());
										}
										if tracing::enabled!(tracing::Level::TRACE) {
											let effective_wire_bitrate = if send_stats.elapsed.is_zero() {
												0
											} else {
												(u128::from(send_stats.wire_bytes)
													.saturating_mul(8)
													.saturating_mul(1_000_000)
													/ send_stats.elapsed.as_micros().max(1))
													.min(u128::from(u64::MAX)) as u64
											};
											tracing::trace!(
												frame_number = batch.frame_number(),
												fps,
												shard_size = batch.shard_size(),
												encoded_bytes = batch.encoded_size(),
												wire_bytes = send_stats.wire_bytes,
												data_shards = batch.data_shards(),
												parity_shards = batch.parity_shards(),
												total_shards = batch.shard_count(),
												fec_blocks = batch.fec_blocks(),
												gso_segments_per_send = send_stats.gso_segments_per_send,
												gso_sends = send_stats.gso_sends,
												final_chunk_segments = send_stats.final_chunk_segments,
												final_chunk_bytes = send_stats.final_chunk_bytes,
												per_shard_sends = send_stats.per_shard_sends,
												would_block_events = send_stats.would_block_events,
												gso_fallback_chunks = send_stats.fallback_chunks,
												send_us = duration_micros_u64(send_stats.elapsed),
												pacing_window_us = duration_micros_u64(send_stats.pacing_duration),
												scheduled_pacing_us = duration_micros_u64(send_stats.scheduled_pacing_duration),
												initial_pacing_lateness_us = duration_micros_u64(send_stats.initial_pacing_lateness),
												max_pacing_lateness_us = duration_micros_u64(send_stats.max_pacing_lateness),
												pacing_rebased = send_stats.pacing_rebased,
												backpressure_rebases = send_stats.backpressure_rebases,
												effective_wire_bitrate,
												"Video frame transport"
											);
										}
									},
									Err(_) => {
										let completion = batch.finish(shard_batch::CompletionDisposition::Cancelled);
										transport_window.record(&gso_socket::SendStats::released(completion), packet_rx.len());
										break;
									},
								}
							}
							let current = authorization.borrow().generation();
							if deliverable(client_address, started && !paused, active_generation, current).is_some() {
								batch.notify_sent();
							} else {
								let completion = batch.finish(shard_batch::CompletionDisposition::Discarded);
								transport_window.record(&gso_socket::SendStats::released(completion), packet_rx.len());
							}
						},
						Ok(None) => {
							tracing::debug!("Video packet channel closed.");
							break;
						},
						Err(_) => break,
					}
				},

				Ok(()) = authorization.changed() => {
					authorization.borrow_and_update();
					delivery_changed = true;
				},
				message = stop_session_manager.wrap_cancel(socket.recv_from(&mut buf)) => {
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
					if authorization.borrow().admits_media_ping(MediaStream::Video, address, &buf[..len]) {
						tracing::trace!("Received video stream PING message from {address}.");
						client_address = Some((authorization.borrow().generation(), address));
						delivery_changed = true;
					} else {
						tracing::debug!(%address, len, "Ignoring unauthorized video endpoint discovery datagram");
					}
				},
			}
			if delivery_changed {
				let current = authorization.borrow();
				demand.set(
					deliverable(
						client_address,
						started && !paused,
						active_generation,
						current.generation(),
					)
					.is_some()
						|| browser_deliverable(started && !paused, active_generation, &current),
				);
			}
		}

		tracing::debug!("Video packet stream stopped.");
	};
	if use_dedicated_thread {
		// A dedicated thread paces with `clock_nanosleep`, so ~2,000 Hz GSO
		// pacing never churns Tokio's reactor or occupies a worker. Its worker
		// guard tracks its lifetime; if the thread cannot start, dropping the
		// guard stops the session.
		let runtime = handle.clone();
		if let Err(e) = std::thread::Builder::new()
			.name("video-tx".to_string())
			.spawn(move || runtime.block_on(run))
		{
			tracing::error!("Failed to start the video-tx thread: {e}");
		}
	} else {
		tokio::spawn(run);
	}
}

/// The endpoint a batch may be sent to: only once started and not paused, only
/// to the endpoint the active epoch's generation discovered, and only while
/// that generation is the current authorization.
fn deliverable(
	client_address: Option<(AuthorizationGeneration, std::net::SocketAddr)>,
	enabled: bool,
	active_generation: AuthorizationGeneration,
	current_generation: AuthorizationGeneration,
) -> Option<std::net::SocketAddr> {
	client_address
		.filter(|(discovered, _)| {
			enabled && *discovered == active_generation && current_generation == active_generation
		})
		.map(|(_, address)| address)
}

/// Whether frames go to a browser: once started and not paused, while the active epoch's
/// generation is current and belongs to a browser that is still connected.
fn browser_deliverable(
	enabled: bool,
	active_generation: AuthorizationGeneration,
	current: &crate::session::authorization::StreamAuthorization,
) -> bool {
	enabled
		&& current.generation() == active_generation
		&& current.browser().is_some_and(|browser| browser.is_connected())
}
