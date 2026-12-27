use crate::session::stream::video::adaptation::AdaptationSource;
use crate::session::stream::video::adaptation::arrivals::SendLog;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn_udp::{UdpSockRef, UdpSocketState};
#[cfg(test)]
use tokio::net::UdpSocket;

use super::link_budget;
use super::pacing_timer::PacingTimer;
use super::packet_size::JumboPath;
use super::shard_batch::{ShardBatch, TransportCompletion, TransportOutcome};
use crate::session::stream::ReadableUdpSocket;
use crate::session::stream::addressed::{self, Source};
use crate::session::stream::port_socket::PortSocket;

/// Maximum payload of one UDP datagram (65535 minus IPv4/UDP headers).
pub(in crate::session::stream::video) const MAX_UDP_PAYLOAD: usize = 65507;
/// Datagrams per GSO send, and paced together without GSO. A GSO send is one skb in the qdisc, and an AQM
/// qdisc (fq_codel, the common default) drops whole skbs: at the 47 datagrams
/// a 64 KiB send holds at 1392-byte shards, one drop removed a quarter of a
/// 190-shard FEC block, more than the 25% maximum parity can repair. Sixteen
/// keeps a single drop within ~8.5% of such a block at about three times the
/// sendmsg rate (≈11k/s at 2 Gb/s), which pacing already spreads.
const MAX_GSO_SEGMENTS_PER_SEND: usize = 16;
/// The same bound for jumbo packets: what 16 of the largest usual datagrams (1400 bytes and
/// 48 of headers) hold.
const MAX_GSO_BYTES_PER_SEND: usize = MAX_GSO_SEGMENTS_PER_SEND * 1448;

/// Keep the uncontended raw-send path without keeping `EPOLLOUT` registered on
/// Tokio's reactor. On the rare `WouldBlock`, dedicated `video-tx` threads wait
/// directly in `poll(POLLOUT)` (checking `should_stop` every millisecond), while
/// async callers register a temporary `WRITABLE` interest for the stall only.
/// Time spent waiting for room in the send buffer is added to `waited`; the
/// uncontended path reads no clock. Returns `None` if `should_stop` interrupts
/// a direct wait.
async fn send_with_readiness(
	socket: &ReadableUdpSocket,
	direct_pacing: bool,
	should_stop: &mut impl FnMut() -> bool,
	would_block_events: &mut u32,
	waited: &mut Duration,
	mut send: impl FnMut() -> std::io::Result<()>,
) -> Option<std::io::Result<()>> {
	let mut send = || {
		let result = send();
		if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) {
			*would_block_events = would_block_events.saturating_add(1);
		}
		result
	};
	match send() {
		Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
			let started = Instant::now();
			if direct_pacing {
				let fd = socket.as_raw_fd();
				let result = loop {
					if should_stop() {
						*waited += started.elapsed();
						return None;
					}
					let mut pfd = libc::pollfd {
						fd,
						events: libc::POLLOUT,
						revents: 0,
					};
					// SAFETY: `pfd` points to a valid single-element pollfd for
					// our open socket descriptor.
					let ready = unsafe { libc::poll(&mut pfd, 1, 1) };
					if should_stop() {
						*waited += started.elapsed();
						return None;
					}
					if ready > 0 {
						match send() {
							Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
								// Kernel reported POLLOUT but a multi-segment GSO chunk
								// may still exceed available wmem; pause briefly to avoid
								// spinning on POLLOUT.
								let pause = libc::timespec {
									tv_sec: 0,
									tv_nsec: 100_000,
								};
								// SAFETY: valid relative timespec with null remainder.
								unsafe {
									libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, &pause, std::ptr::null_mut());
								}
							},
							other => break other,
						}
					} else if ready < 0 {
						let err = std::io::Error::last_os_error();
						if err.kind() != std::io::ErrorKind::Interrupted {
							break Err(err);
						}
					}
				};
				*waited += started.elapsed();
				Some(result)
			} else {
				let result = socket.async_write_io(send).await;
				*waited += started.elapsed();
				Some(result)
			}
		},
		result => Some(result),
	}
}

/// The datagrams a GSO send may hold, so that parity repairs the loss of all of them.
fn segments_within_one_drop(shard_size: usize) -> usize {
	MAX_GSO_SEGMENTS_PER_SEND.min(MAX_GSO_BYTES_PER_SEND.checked_div(shard_size).unwrap_or(0))
}

/// Send `payload` as datagrams of `segment_size` bytes with one system call.
///
/// Unlike `quinn_udp`'s send, this passes no traffic class of its own, which would replace the
/// one that [`qos::apply`](crate::session::stream::qos::apply) gave the socket.
fn send_segments(
	socket: &impl AsRawFd,
	payload: &[u8],
	segment_size: usize,
	destination: SocketAddr,
	source: Option<Source>,
) -> std::io::Result<()> {
	let segment = u16::try_from(segment_size).map_err(|_| std::io::Error::from_raw_os_error(libc::EMSGSIZE))?;
	let segment = (payload.len() > segment_size).then_some(segment);
	addressed::send_message(socket, payload, destination, source, segment).map(|_| ())
}

fn network_header_size(addr: SocketAddr) -> usize {
	// UDP plus the IP header. Ethernet framing varies with VLANs and offload.
	if addr.is_ipv4() { 28 } else { 48 }
}

fn wire_bytes(payload_bytes: usize, shard_count: usize, addr: SocketAddr) -> u64 {
	let payload = u64::try_from(payload_bytes).unwrap_or(u64::MAX);
	let headers = u64::try_from(shard_count)
		.unwrap_or(u64::MAX)
		.saturating_mul(network_header_size(addr) as u64);
	payload.saturating_add(headers)
}

/// Transmit pacing for video frames.
///
/// PyroWave frames are paced across their bitrate window or negotiated wired
/// link burst share, anchored to capture time. Conventional inter-frame codecs
/// (H.264, HEVC, AV1) use bounded burst pacing starting at send time
/// (`frame_interval == Duration::ZERO`, `burst_bps > 0`) so single-chunk frames
/// go out immediately while large P-frames and unprotected IDRs do not overflow
/// `SO_SNDBUF` or burst at NIC line rate into slower downstream hops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FramePacing {
	/// Negotiated encoder bitrate. A frame is spread across the time its
	/// encoded size represents at this rate.
	pub bitrate_bps: u64,
	/// Capture slot length. The next frame is captured and encoded while this
	/// one is sent, and waits for it: a send that runs past the next slot
	/// delays that frame.
	pub frame_interval: Duration,
	/// Usable share of the host's physical link to the client in bits per
	/// second ([`super::link_budget::usable_link_bps`]); 0 when unknown. No
	/// chunk is scheduled faster than this, also when a late frame catches
	/// up: the excess would only queue in front of the NIC, where the qdisc
	/// drops whole GSO super-packets.
	pub link_bps: u64,
	/// Rate a frame is sent at when it is faster than the bitrate window
	/// ([`super::link_budget::burst_bps`]); 0 spreads every frame across its
	/// bitrate window. The frame still never goes slower than the bitrate.
	pub burst_bps: u64,
}

impl FramePacing {
	/// The pacing for a client that left the link it was made for, or whose link
	/// does not carry it: a PyroWave frame spreads across its bitrate window again,
	/// and a conventional one goes at no more than its multiple of the bitrate.
	/// `link_bps` depends on this host.
	pub(crate) fn on_an_unknown_link(self) -> Self {
		let burst_bps = if self.frame_interval.is_zero() {
			self.burst_bps
				.min(link_budget::conventional_burst_bps(self.bitrate_bps, 0))
		} else {
			0
		};
		Self { burst_bps, ..self }
	}
}

/// A late frame finishes within this many tenths of its capture slot, so the
/// frame captured at the next tick does not wait behind it.
pub(in crate::session::stream::video) const LATE_FRAME_SLOT_TENTHS: u32 = 9;
/// A late frame is never sent faster than this multiple of the bitrate, also
/// when it was late only for part of its window (it waited for the previous
/// frame's send or a slow encode): no catch-up burst approaches line rate.
const LATE_FRAME_MAX_SPEEDUP: u32 = 4;

/// Duration represented by `encoded_bytes` at the negotiated encoder bitrate.
/// Chunk deadlines are scaled by actual wire bytes, so FEC and headers are
/// spread across this duration without changing the codec bitrate.
fn frame_pacing_duration(encoded_bytes: usize, bitrate_bps: u64) -> Duration {
	if encoded_bytes == 0 || bitrate_bps == 0 {
		return Duration::ZERO;
	}
	let nanos = (encoded_bytes as u128)
		.saturating_mul(8)
		.saturating_mul(1_000_000_000)
		.checked_div(u128::from(bitrate_bps))
		.unwrap_or_default()
		.min(u128::from(u64::MAX));
	Duration::from_nanos(nanos as u64)
}

fn scaled_duration(total: Duration, numerator: u64, denominator: u64) -> Duration {
	if numerator == 0 || denominator == 0 || total.is_zero() {
		return Duration::ZERO;
	}
	let nanos = total
		.as_nanos()
		.saturating_mul(u128::from(numerator))
		.checked_div(u128::from(denominator))
		.unwrap_or_default()
		.min(u128::from(u64::MAX));
	Duration::from_nanos(nanos as u64)
}

pub(crate) fn duration_micros_u64(duration: Duration) -> u64 {
	duration.as_micros().min(u128::from(u64::MAX)) as u64
}

fn pacing_schedule(
	requested: Instant,
	pacing_duration: Duration,
	frame_interval: Duration,
	link_floor: Duration,
	started: Instant,
) -> (Instant, Duration, bool, Duration) {
	let lateness = started.saturating_duration_since(requested);
	// Cap the target transmit window within the capture slot (at least 1 /
	// LATE_FRAME_MAX_SPEEDUP of bitrate duration) so oversized intra frames
	// do not overrun the next capture tick and stall the following frame on
	// network credit.
	let target_duration = if frame_interval.is_zero() {
		pacing_duration
	} else {
		let slot_cap = frame_interval * LATE_FRAME_SLOT_TENTHS / 10;
		pacing_duration
			.min(slot_cap)
			.max(pacing_duration / LATE_FRAME_MAX_SPEEDUP)
	};
	// Every window below also honors the link: a frame larger than the link
	// carries in one slot is late however it is scheduled, and sending it
	// faster than the link only moves the wait into the qdisc, which drops.
	let target_duration = if target_duration.is_zero() {
		target_duration
	} else {
		target_duration.max(link_floor)
	};
	if target_duration.is_zero() || requested >= started {
		return (requested, target_duration, false, lateness);
	}

	match requested.checked_add(target_duration) {
		Some(deadline) if deadline > started => {
			// Encoding, or the previous frame's send, used part of this frame's
			// transmit window. Start now and distribute every chunk across the
			// time that remains; do not dump the already-due prefix as a
			// catch-up burst, nor send faster than LATE_FRAME_MAX_SPEEDUP times
			// the bitrate when little of the window remains.
			let window = deadline
				.duration_since(started)
				.max(pacing_duration / LATE_FRAME_MAX_SPEEDUP)
				.max(link_floor);
			(started, window, false, lateness)
		},
		_ => {
			// The complete window elapsed while encoding or queued behind the
			// previous frame. A fresh full window would add the whole window to
			// the delay and push the send past the next capture slot, so every
			// following frame would queue behind it (slow GPU clocks, a
			// contended queue). Finish before that slot instead, never slower
			// than the bitrate and never faster than LATE_FRAME_MAX_SPEEDUP
			// times it; when even that cannot meet the slot, the frame is late
			// regardless.
			let slot_end = requested.checked_add(frame_interval * LATE_FRAME_SLOT_TENTHS / 10);
			let window = slot_end
				.map_or(pacing_duration, |end| end.saturating_duration_since(started))
				.clamp(pacing_duration / LATE_FRAME_MAX_SPEEDUP, pacing_duration)
				.max(link_floor);
			(started, window, true, lateness)
		},
	}
}

/// Chunk-level transmit schedule within one frame's pacing window.
///
/// Minor timer wakeup jitter while the frame deadline still has headroom is
/// absorbed across the remaining chunks (up to [`LATE_FRAME_MAX_SPEEDUP`]) so
/// one slipped wakeup cannot stretch every remaining chunk past the next
/// capture slot. After actual kernel `WouldBlock` backpressure, or a stall far
/// past the frame deadline, the rest of the frame moves back by the stall and
/// keeps the spacing it had, so overdue chunks never dump in a microburst. A
/// late frame's spacing stays compressed then: the full send buffer already
/// holds the frame to the rate of this host's link and loses nothing, so a
/// slower rest arrives later. Measured, it saves packets only in front of a
/// slower port with a small buffer, which loses most of them without any wait
/// here.
struct ChunkPacer {
	base_duration: Duration,
	/// Shortest time the link can carry the whole frame in; re-plans never
	/// compress the remainder below its share of it.
	link_floor: Duration,
	planned_wire_bytes: u64,
	segment_origin: Instant,
	segment_duration: Duration,
	segment_start_wire: u64,
	frame_deadline: Instant,
}

impl ChunkPacer {
	fn new(
		origin: Instant,
		scheduled_duration: Duration,
		base_duration: Duration,
		link_floor: Duration,
		planned_wire_bytes: u64,
	) -> Self {
		Self {
			base_duration,
			link_floor,
			planned_wire_bytes,
			segment_origin: origin,
			segment_duration: scheduled_duration,
			segment_start_wire: 0,
			frame_deadline: origin + scheduled_duration,
		}
	}

	fn deadline_for(&self, preceding_wire_bytes: u64) -> Instant {
		let segment_total = self.planned_wire_bytes.saturating_sub(self.segment_start_wire);
		let segment_done = preceding_wire_bytes.saturating_sub(self.segment_start_wire);
		self.segment_origin + scaled_duration(self.segment_duration, segment_done, segment_total)
	}

	/// Update the schedule after sending `chunk_wire` starting at `preceding`.
	/// Returns `true` when socket backpressure or a full-window overrun forced
	/// a rebase past the current frame deadline.
	fn on_chunk_sent(&mut self, preceding: u64, chunk_wire: u64, completed: Instant, waited: bool) -> bool {
		if self.segment_duration.is_zero() || self.planned_wire_bytes == 0 {
			return false;
		}
		let next_preceding = preceding.saturating_add(chunk_wire);
		let remaining_wire = self.planned_wire_bytes.saturating_sub(next_preceding);
		if remaining_wire == 0 {
			return false;
		}
		let next_deadline = self.deadline_for(next_preceding);
		if !waited && completed < next_deadline {
			return false;
		}

		// Absorb wake jitter inside the frame window and minor deadline slips
		// without counting them as socket backpressure or resetting to 1x spacing.
		// Actual WouldBlock stalls or multi-window stalls (>= base_duration past
		// frame_deadline) keep the spacing to prevent a catch-up microburst.
		if !waited && completed < self.frame_deadline + self.base_duration {
			let natural_remaining = scaled_duration(self.base_duration, remaining_wire, self.planned_wire_bytes);
			let window_remaining = self.frame_deadline.saturating_duration_since(completed);
			let link_remaining = scaled_duration(self.link_floor, remaining_wire, self.planned_wire_bytes);
			self.segment_origin = completed;
			self.segment_duration = window_remaining
				.max(natural_remaining / LATE_FRAME_MAX_SPEEDUP)
				.max(link_remaining);
			self.segment_start_wire = next_preceding;
			// Keep frame_deadline anchored unless LATE_FRAME_MAX_SPEEDUP caps compression.
			self.frame_deadline = self.segment_origin + self.segment_duration;
			return false;
		}

		// Keep the inter-chunk spacing on kernel backpressure or multi-slot stalls:
		// the next chunk leaves one share after this one.
		let segment_total = self.planned_wire_bytes.saturating_sub(self.segment_start_wire);
		let offset = scaled_duration(
			self.segment_duration,
			preceding.saturating_sub(self.segment_start_wire),
			segment_total,
		);
		self.segment_origin = completed.checked_sub(offset).unwrap_or(completed);
		self.frame_deadline = self.segment_origin + self.segment_duration;
		true
	}
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SendStats {
	pub gso_sends: u32,
	pub per_shard_sends: u32,
	pub would_block_events: u32,
	/// Time spent waiting for room in the socket's send buffer.
	pub writable_wait: Duration,
	pub fallback_chunks: u32,
	pub gso_segments_per_send: usize,
	pub final_chunk_segments: usize,
	pub final_chunk_bytes: usize,
	/// Successfully submitted IP/UDP bytes, not confirmed receiver delivery.
	pub wire_bytes: u64,
	pub planned_wire_bytes: u64,
	pub outcome: TransportOutcome,
	pub discarded_datagrams: usize,
	pub discarded_payload_bytes: usize,
	pub elapsed: Duration,
	pub pacing_duration: Duration,
	pub scheduled_pacing_duration: Duration,
	pub initial_pacing_lateness: Duration,
	pub max_pacing_lateness: Duration,
	pub pacing_rebased: bool,
	pub backpressure_rebases: u32,
	/// The route does not carry datagrams of this size.
	pub oversized: bool,
}

impl SendStats {
	/// The pace that the frame's `datagrams` left at, as a link counts them; 0 if all left at once.
	pub(super) fn wire_pace_bps(&self, datagrams: u64) -> u64 {
		// Longer than scheduled if the socket had to wait.
		let took = self.scheduled_pacing_duration.max(self.elapsed);
		let bytes = self.planned_wire_bytes + datagrams * link_budget::ETHERNET_FRAMING_BYTES;
		let bits = u128::from(bytes) * 8_000_000_000;
		bits.checked_div(took.as_nanos())
			.map_or(0, |bps| u64::try_from(bps).unwrap_or(u64::MAX))
	}

	pub fn released(completion: TransportCompletion) -> Self {
		Self {
			outcome: completion.outcome,
			discarded_datagrams: completion.discarded_datagrams,
			discarded_payload_bytes: completion.discarded_payload_bytes,
			elapsed: completion
				.send_started_at
				.map(|start| completion.finished_at.saturating_duration_since(start))
				.unwrap_or_default(),
			..Self::default()
		}
	}
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::session::stream::video) struct SendFaults {
	pub reject_gso: bool,
	/// Refuse the next sends that name their source, with these errors.
	pub refuse_source: std::sync::Mutex<Vec<i32>>,
	/// The same for those that do not.
	pub refuse_route: std::sync::Mutex<Vec<i32>>,
	pub fail_after: Option<usize>,
	pub stall_after: Option<usize>,
	pub stall_duration: Option<Duration>,
}

/// Direct `clock_nanosleep` for the dedicated `video-tx` OS thread: avoids
/// `timerfd_settime`, `epoll_wait`, and Tokio worker wakeups (~2,000/s at 4K60)
/// while bounding each sleep slice so mid-frame pause/reauth checks remain
/// sub-millisecond. Returns `None` if `should_stop` fires before `deadline`.
///
/// The caller checks `should_stop()` immediately before entering and supplies
/// the `now` already read for the deadline comparison, avoiding an extra
/// `clock_gettime` and `should_stop()` call on the common single-slice sleep.
fn sleep_until_direct(
	mut current: Instant,
	deadline: Instant,
	mut should_stop: impl FnMut() -> bool,
) -> Option<Instant> {
	const MAX_SLICE: Duration = Duration::from_millis(1);
	while current < deadline {
		let remaining = deadline.saturating_duration_since(current).min(MAX_SLICE);
		let req = libc::timespec {
			tv_sec: remaining.as_secs() as libc::time_t,
			tv_nsec: remaining.subsec_nanos() as libc::c_long,
		};
		// SAFETY: `req` is a valid relative duration for `CLOCK_MONOTONIC` and
		// passing a null remainder pointer is explicitly allowed by POSIX/Linux.
		unsafe {
			libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, &req, std::ptr::null_mut());
		}
		if should_stop() {
			return None;
		}
		current = Instant::now();
	}
	Some(current)
}

/// UDP socket for video with GSO and frame-aware super-packet pacing.
///
/// A complete intra frame arrives here at once. Submitting all GSO packets
/// back-to-back creates a several-hundred-datagram microburst. GSO is retained,
/// but its chunk boundaries are paced from encoded bytes, negotiated bitrate,
/// and actual per-frame wire bytes.
pub(crate) struct UdpGsoSocket {
	jumbo: Arc<JumboPath>,
	/// Notes every datagram of a stream that adapts to the network.
	send_log: Option<SendRecorder>,
	#[cfg(test)]
	pub(in crate::session::stream::video) faults: SendFaults,
	#[cfg(test)]
	chunk_starts: Vec<Instant>,
	socket: PortSocket,
	/// The datagrams that the kernel takes in one send; 1 without GSO, or once it failed.
	gso_segments: usize,
	disable_gso: bool,
	/// The most datagrams of one send ([`Self::limit_segments`]).
	max_segments: usize,
	direct_pacing: bool,
	pacing_timer: Option<PacingTimer>,
	pacing_timer_initialized: bool,
}

/// Notes when each datagram was sent, for the client's arrival reports.
struct SendRecorder {
	adaptation: Arc<AdaptationSource>,
	/// Where a datagram carries its id.
	encrypted: bool,
	/// The frame being sent.
	frame: u16,
}

impl SendRecorder {
	fn record(&self, chunk: &[u8], shard_size: usize) {
		if !self.adaptation.active() {
			return;
		}
		let now = Instant::now();
		for datagram in chunk.chunks(shard_size) {
			if let Some(id) = SendLog::packet_id(datagram, self.encrypted) {
				self.adaptation.log.record(id, datagram.len(), self.frame, now);
			}
		}
	}
}

impl std::os::fd::AsRawFd for UdpGsoSocket {
	fn as_raw_fd(&self) -> std::os::fd::RawFd {
		self.socket.as_raw_fd()
	}
}

impl UdpGsoSocket {
	pub async fn new(address: &str, port: u16) -> std::io::Result<Self> {
		Self::bind((address, port)).await
	}

	pub(in crate::session::stream::video) async fn bind(
		address: impl tokio::net::ToSocketAddrs,
	) -> std::io::Result<Self> {
		let socket = PortSocket::bind(address).await?;
		// Keep the OS default SO_SNDBUF (`net.core.wmem_default`, ~208 KiB); do
		// not raise it. For UDP it is the only bound on what one socket queues
		// below it, since sent bytes stay charged until the NIC completes them.
		// A larger buffer let a frame park milliseconds of GSO sends in the
		// qdisc, past `fq`'s per-flow limit (100 sends) or `fq_codel`'s 5 ms
		// target, which drop them after sendmsg already succeeded. At the
		// default the socket reports WouldBlock first and the rest of the frame
		// waits in the pacer, where nothing is dropped.
		let gso_segments = Self::prepare(&socket)?;
		// Diagnostic-only bypass; intentionally not a user-facing tuning knob.
		let disable_gso = std::env::var_os("MOONSHINE_VIDEO_DISABLE_GSO").is_some();
		if disable_gso {
			tracing::warn!("Video UDP GSO disabled by MOONSHINE_VIDEO_DISABLE_GSO; using per-shard sends");
		} else if gso_segments > 1 {
			tracing::debug!("GSO enabled, max segments: {gso_segments}");
		} else {
			tracing::debug!("GSO not available, using per-shard sends");
		}
		Ok(Self {
			#[cfg(test)]
			faults: SendFaults::default(),
			#[cfg(test)]
			chunk_starts: Vec::new(),
			jumbo: Arc::default(),
			send_log: None,
			socket,
			gso_segments,
			disable_gso,
			max_segments: MAX_GSO_SEGMENTS_PER_SEND,
			direct_pacing: false,
			pacing_timer: None,
			pacing_timer_initialized: false,
		})
	}

	/// Set the socket's options, such as to refuse fragments, and ask how many datagrams a GSO
	/// send may hold.
	fn prepare(socket: &PortSocket) -> std::io::Result<usize> {
		UdpSocketState::new(UdpSockRef::from(socket.as_std())).map(|state| state.max_gso_segments())
	}

	/// Enable direct `clock_nanosleep` pacing when this socket is driven by a
	/// dedicated OS thread (`video-tx`) rather than a shared Tokio worker.
	pub(crate) fn set_direct_pacing(&mut self, enabled: bool) {
		self.direct_pacing = enabled;
	}

	/// Whether jumbo packets reach the client, for the packetizers.
	pub(in crate::session::stream::video) fn jumbo_path(&self) -> Arc<JumboPath> {
		self.jumbo.clone()
	}

	/// The route carries less than the stream's packets need, so stop sending such. Older
	/// kernels answer that as they do without GSO, which is then used again.
	pub(super) fn leave_jumbo_packets(&mut self) {
		self.jumbo
			.give_up("this computer's network does not carry them anymore");
		if let Ok(segments) = Self::prepare(&self.socket) {
			self.gso_segments = segments;
		}
	}

	/// Note every datagram from now on, while `adaptation` is active.
	pub(in crate::session::stream::video) fn log_sends(&mut self, adaptation: Arc<AdaptationSource>, encrypted: bool) {
		self.send_log = Some(SendRecorder {
			adaptation,
			encrypted,
			frame: 0,
		});
	}

	/// The next epoch's datagrams are encrypted, or not.
	pub(in crate::session::stream::video) fn expect_encryption(&mut self, encrypted: bool) {
		if let Some(log) = &mut self.send_log {
			log.encrypted = encrypted;
		}
	}

	#[cfg(test)]
	pub(in crate::session::stream::video) fn force_no_gso_for_test(&mut self) {
		self.disable_gso = true;
	}

	pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
		self.socket.as_std().local_addr()
	}

	/// Submit at most this many datagrams together, for the frames from now on;
	/// `None` for the usual [`MAX_GSO_SEGMENTS_PER_SEND`].
	pub(super) fn limit_segments(&mut self, segments: Option<usize>) {
		self.max_segments = segments.map_or(MAX_GSO_SEGMENTS_PER_SEND, |segments| {
			segments.clamp(1, MAX_GSO_SEGMENTS_PER_SEND)
		});
	}

	fn gso_enabled(&self) -> bool {
		!self.disable_gso && self.gso_segments > 1
	}

	/// Datagrams [`Self::send_batch`] paces together for a shard size, and submits
	/// together with GSO. Without it, the same groups keep the same pace.
	pub fn segments_per_send(&self, shard_size: usize) -> usize {
		let mut segments = self.max_segments.min(segments_within_one_drop(shard_size));
		if self.gso_enabled() {
			segments = segments.min(self.gso_segments);
		}
		segments.max(1)
	}

	pub async fn recv_from(&mut self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
		self.socket.recv_from(buf).await
	}

	/// The stream goes to `client`, whose datagram named the session (see [`PortSocket::settle`]).
	pub(in crate::session::stream::video) fn settle(&mut self, client: SocketAddr) {
		self.socket.settle(client);
	}

	/// Send from where the route to `client` starts, until its next datagram.
	fn leave_lost_address(&mut self, client: SocketAddr) {
		tracing::info!(%client, "Cannot send from the address that the client uses; sending from another one");
		self.socket.forget_source_for(client);
	}

	/// Send a packetized video frame, pacing GSO chunks when `pacing` is set.
	#[cfg(test)]
	pub async fn send_batch(
		&mut self,
		batch: &mut ShardBatch,
		addr: SocketAddr,
		pacing: Option<FramePacing>,
	) -> SendStats {
		self.send_batch_interruptible(batch, addr, pacing, || false)
			.await
			.expect("uninterruptible send_batch cannot be interrupted")
	}

	/// Like [`Self::send_batch`], returning `None` if `should_stop` triggers
	/// mid-frame while pacing on the dedicated `video-tx` thread.
	pub async fn send_batch_interruptible(
		&mut self,
		batch: &mut ShardBatch,
		addr: SocketAddr,
		pacing: Option<FramePacing>,
		mut should_stop: impl FnMut() -> bool,
	) -> Option<SendStats> {
		let started = Instant::now();
		*batch.transport_parts().1 = TransportOutcome::default();
		let shard_size = batch.shard_size();
		let mut stats = SendStats {
			planned_wire_bytes: wire_bytes(batch.as_bytes().len(), batch.shard_count(), addr),
			..Default::default()
		};
		if shard_size == 0 || batch.shard_count() == 0 {
			return Some(stats);
		}
		if let Some(log) = &mut self.send_log {
			log.frame = log.frame.wrapping_add(1);
		}
		let gso = self.gso_enabled();
		let segments_per_send = self.segments_per_send(shard_size);
		stats.gso_segments_per_send = if gso { segments_per_send } else { 0 };
		let chunk_bytes = segments_per_send.saturating_mul(shard_size).max(shard_size);
		let mut pacer = self.schedule(batch, pacing, started, &mut stats);
		let header_size = network_header_size(addr) as u64;

		let source = self.socket.source_for(addr);
		let (bytes, outcome) = batch.transport_parts();
		let mut send = ShardSend {
			socket: self,
			shard_size,
			addr,
			source,
			gso,
			stats: &mut stats,
			outcome,
			should_stop: &mut should_stop,
		};
		let mut preceding_wire_bytes = 0u64;
		let mut last_now = started;
		for chunk in bytes.chunks(chunk_bytes) {
			if (send.should_stop)() {
				return None;
			}
			if !pacer.segment_duration.is_zero() {
				send.pace(
					pacer.deadline_for(preceding_wire_bytes),
					last_now,
					preceding_wire_bytes == 0,
				)
				.await?;
			}
			let would_block_before = send.stats.would_block_events;
			send.chunk(chunk).await?;
			if let Some(log) = &send.socket.send_log {
				log.record(chunk, shard_size);
			}
			let chunk_wire_bytes = u64::try_from(chunk.len()).unwrap_or(u64::MAX).saturating_add(
				u64::try_from(send.stats.final_chunk_segments)
					.unwrap_or(u64::MAX)
					.saturating_mul(header_size),
			);
			last_now = Instant::now();
			// Socket backpressure or full-window stalls move the remaining chunks
			// back as they are; minor wakeup jitter inside the frame window is absorbed evenly
			// across remaining chunks so frames stay within their capture slot.
			let waited = send.stats.would_block_events > would_block_before;
			if pacer.on_chunk_sent(preceding_wire_bytes, chunk_wire_bytes, last_now, waited) {
				send.stats.backpressure_rebases = send.stats.backpressure_rebases.saturating_add(1);
			}
			preceding_wire_bytes = preceding_wire_bytes.saturating_add(chunk_wire_bytes);
		}
		stats.outcome = *outcome;
		stats.wire_bytes = wire_bytes(outcome.submitted_payload_bytes, outcome.submitted_datagrams, addr);
		stats.elapsed = last_now.saturating_duration_since(started);
		Some(stats)
	}

	/// Plan when each chunk of a frame leaves. Without `pacing` the windows are
	/// zero, and chunks are sent back to back.
	fn schedule(
		&mut self,
		batch: &ShardBatch,
		pacing: Option<FramePacing>,
		started: Instant,
		stats: &mut SendStats,
	) -> ChunkPacer {
		let datagrams = u64::try_from(batch.shard_count()).unwrap_or(u64::MAX);
		let floor = |bps| link_budget::serialization_floor(bps, stats.planned_wire_bytes, datagrams);
		let (window, link_floor, frame_interval) = match pacing {
			Some(pacing) => {
				let window = frame_pacing_duration(batch.encoded_size(), pacing.bitrate_bps);
				// Under link pacing, a frame is done in the time it takes at its burst
				// rate when that is shorter than its bitrate window: its last datagram,
				// which the decoder waits for, arrives that much sooner.
				let window = if pacing.burst_bps > 0 && !window.is_zero() {
					window.min(floor(pacing.burst_bps))
				} else {
					window
				};
				(window, floor(pacing.link_bps), pacing.frame_interval)
			},
			None => Default::default(),
		};
		if !self.direct_pacing && !window.is_zero() && !self.pacing_timer_initialized {
			self.pacing_timer_initialized = true;
			match PacingTimer::new() {
				Ok(timer) => self.pacing_timer = Some(timer),
				Err(error) => tracing::warn!(%error, "High-resolution video pacing unavailable; using Tokio timer"),
			}
		}
		// A frame whose pacing window elapsed during encode, or while it waited
		// behind the previous frame, is already late. Rebase it instead of
		// releasing every overdue GSO chunk as one catch-up burst. The
		// pipeline's frame credits bound how many frames can wait here.
		let requested = batch.pacing_origin().unwrap_or(started);
		let (origin, scheduled, rebased, lateness) =
			pacing_schedule(requested, window, frame_interval, link_floor, started);
		stats.pacing_duration = window;
		stats.pacing_rebased = rebased;
		stats.initial_pacing_lateness = lateness;
		stats.scheduled_pacing_duration = scheduled;
		ChunkPacer::new(origin, scheduled, window, link_floor, stats.planned_wire_bytes)
	}

	/// Sleep from `now` until `deadline`; `None` if `should_stop` ended it.
	async fn sleep_until(
		&mut self,
		now: Instant,
		deadline: Instant,
		should_stop: &mut impl FnMut() -> bool,
	) -> Option<Instant> {
		if self.direct_pacing {
			return sleep_until_direct(now, deadline, should_stop);
		}
		if let Some(timer) = &mut self.pacing_timer {
			match timer.sleep_until(deadline).await {
				Ok(woken) => return Some(woken),
				Err(error) => {
					tracing::warn!(%error, "High-resolution video pacing failed; using Tokio timer");
					self.pacing_timer = None;
				},
			}
		}
		tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
		Some(Instant::now())
	}
}

/// One frame's shards on their way out.
struct ShardSend<'a, S> {
	socket: &'a mut UdpGsoSocket,
	shard_size: usize,
	addr: SocketAddr,
	/// The address of this PC that the client wrote to.
	source: Option<Source>,
	/// Off for the rest of the frame once the kernel refused a GSO send.
	gso: bool,
	stats: &'a mut SendStats,
	outcome: &'a mut TransportOutcome,
	should_stop: &'a mut S,
}

impl<S: FnMut() -> bool> ShardSend<'_, S> {
	/// Wait for a chunk's deadline; `None` if the wait was interrupted.
	async fn pace(&mut self, deadline: Instant, now: Instant, first: bool) -> Option<()> {
		let woken = if now < deadline {
			self.socket.sleep_until(now, deadline, self.should_stop).await?
		} else {
			if first && !self.stats.pacing_rebased {
				self.stats.initial_pacing_lateness = now.saturating_duration_since(deadline);
			}
			now
		};
		// Include timer wakeup overshoot, not only arrival after a deadline.
		let lateness = woken.saturating_duration_since(deadline);
		self.stats.max_pacing_lateness = self.stats.max_pacing_lateness.max(lateness);
		Some(())
	}

	/// Send one chunk, as a single GSO send where possible.
	async fn chunk(&mut self, chunk: &[u8]) -> Option<()> {
		#[cfg(test)]
		self.socket.chunk_starts.push(Instant::now());
		let segments = chunk.len().div_ceil(self.shard_size);
		self.stats.final_chunk_segments = segments;
		self.stats.final_chunk_bytes = chunk.len();
		self.outcome.attempted_datagrams += segments;
		self.outcome.attempted_payload_bytes += chunk.len();
		if self.gso {
			let mut sent = self.super_packet(chunk).await?;
			if self.source.is_some() && sent.as_ref().is_err_and(addressed::is_worth_another_try) {
				sent = self.super_packet(chunk).await?;
			}
			if let Err(error) = &sent
				&& addressed::source_may_be_why(error)
				&& let Some(source) = self.source.take()
			{
				let is_gone = addressed::source_is_gone(error);
				// Its error counts: the one before may be about the source, and look like that of an adapter
				// without offload.
				sent = self.super_packet(chunk).await?;
				if sent.is_ok() && is_gone {
					self.socket.leave_lost_address(self.addr);
				} else {
					self.source = Some(source);
				}
			}
			match sent {
				Ok(()) => {
					self.stats.gso_sends = self.stats.gso_sends.saturating_add(1);
					self.outcome.submitted_datagrams += segments;
					self.outcome.submitted_payload_bytes += chunk.len();
					return Some(());
				},
				Err(error) => {
					self.gso = false;
					// How a network adapter or driver without GSO shows, only when sending.
					if matches!(error.raw_os_error(), Some(libc::EIO | libc::EINVAL)) {
						tracing::info!(%error, "Sending video packets one by one: the network does not take them together");
						self.socket.gso_segments = 1;
					}
					self.stats.fallback_chunks = self.stats.fallback_chunks.saturating_add(1);
					self.outcome.last_error = Some(error.kind());
				},
			}
		}
		for shard in chunk.chunks(self.shard_size) {
			self.shard(shard).await?;
		}
		Some(())
	}

	async fn super_packet(&mut self, chunk: &[u8]) -> Option<std::io::Result<()>> {
		let socket = &*self.socket;
		let source = self.source;
		send_with_readiness(
			socket.socket.readable(),
			socket.direct_pacing,
			self.should_stop,
			&mut self.stats.would_block_events,
			&mut self.stats.writable_wait,
			|| {
				#[cfg(test)]
				let errors = if source.is_some() {
					&socket.faults.refuse_source
				} else {
					&socket.faults.refuse_route
				};
				#[cfg(test)]
				if let Some(error) = errors.lock().unwrap().pop() {
					return Err(std::io::Error::from_raw_os_error(error));
				}
				#[cfg(test)]
				if socket.faults.reject_gso {
					return Err(std::io::ErrorKind::InvalidInput.into());
				}
				send_segments(&socket.socket, chunk, self.shard_size, self.addr, source)
			},
		)
		.await
	}

	/// Send one shard. Uses the same readiness and stall observation as GSO sends.
	async fn shard(&mut self, shard: &[u8]) -> Option<()> {
		let socket = &*self.socket;
		#[cfg(test)]
		if socket.faults.stall_after == Some(self.outcome.submitted_datagrams) {
			self.stats.would_block_events += 1;
			match socket.faults.stall_duration {
				Some(delay) => tokio::time::sleep(delay).await,
				None => std::future::pending::<()>().await,
			}
		}
		#[cfg(test)]
		let fail = socket
			.faults
			.fail_after
			.is_some_and(|n| self.outcome.submitted_datagrams >= n);
		let source = self.source;
		let result = send_with_readiness(
			socket.socket.readable(),
			socket.direct_pacing,
			self.should_stop,
			&mut self.stats.would_block_events,
			&mut self.stats.writable_wait,
			|| {
				#[cfg(test)]
				if fail {
					return Err(std::io::ErrorKind::NetworkUnreachable.into());
				}
				let sent = addressed::send(socket.socket.as_std(), shard, self.addr, source)?;
				if sent != shard.len() {
					return Err(std::io::ErrorKind::WriteZero.into());
				}
				Ok(())
			},
		)
		.await?;
		match result {
			Ok(()) => {
				self.stats.per_shard_sends = self.stats.per_shard_sends.saturating_add(1);
				self.outcome.submitted_datagrams += 1;
				self.outcome.submitted_payload_bytes += shard.len();
			},
			Err(error) => {
				self.stats.oversized |= error.raw_os_error() == Some(libc::EMSGSIZE);
				self.outcome.last_error = Some(error.kind());
				self.outcome.failed_datagrams += 1;
			},
		}
		Some(())
	}
}

#[cfg(test)]
mod tests {
	use std::net::IpAddr;

	use super::*;
	use crate::session::stream::video::transport::shard_batch::ShardBuf;

	async fn loopback_socket(disable_gso: bool) -> (UdpGsoSocket, UdpSocket, SocketAddr) {
		let receiver = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
		let destination = receiver.local_addr().unwrap();
		let raw_socket = ReadableUdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
		let socket = PortSocket::new(raw_socket).unwrap();
		let gso_segments = UdpGsoSocket::prepare(&socket).unwrap();
		(
			UdpGsoSocket {
				jumbo: Arc::default(),
				send_log: None,
				faults: SendFaults::default(),
				chunk_starts: Vec::new(),
				socket,
				gso_segments,
				disable_gso,
				max_segments: MAX_GSO_SEGMENTS_PER_SEND,
				direct_pacing: false,
				pacing_timer: None,
				pacing_timer_initialized: false,
			},
			receiver,
			destination,
		)
	}

	fn test_pacing(bitrate_bps: u64) -> FramePacing {
		FramePacing {
			bitrate_bps,
			frame_interval: Duration::from_secs(1) / 60,
			link_bps: 0,
			burst_bps: 0,
		}
	}

	fn test_batch(shards: usize, shard_size: usize, encoded_size: usize) -> ShardBatch {
		let mut batch = ShardBuf::new(shards, shard_size, 0).into_batch();
		batch.set_frame_metadata(1, encoded_size, shards, 0, 1);
		batch
	}

	/// A firewall that limits the rate refuses one send. The client still hears from its address alone.
	#[tokio::test]
	async fn one_refused_send_does_not_change_the_address() {
		let mut socket = UdpGsoSocket::new("::", 0).await.unwrap();
		if !socket.gso_enabled() {
			return; // Then each packet is tried by itself, and nothing is forgotten.
		}
		let port = socket.local_addr().unwrap().port();
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let second = std::net::Ipv4Addr::new(127, 0, 0, 2);
		client.connect((second, port)).await.unwrap();
		// How often the same error comes, and whether it says that the address is gone. After two refusals one send
		// goes out from another address, but the next one does not.
		for (error, times, is_gone) in [
			(libc::EPERM, 1, false),
			(libc::ENOBUFS, 1, false),
			(libc::EPERM, 2, false),
			(libc::EINVAL, 1, true),
			(libc::EADDRNOTAVAIL, 1, true),
			(libc::ENETUNREACH, 1, true),
			(libc::ENODEV, 1, true),
		] {
			client.send(b"PING").await.unwrap();
			let (_, address) = socket.recv_from(&mut [0; 16]).await.unwrap();
			socket.settle(address);
			let source = socket.socket.source_for(address);
			assert_eq!(source.map(Source::ip), Some(second.into()));
			*socket.faults.refuse_source.get_mut().unwrap() = vec![error; times];
			let stats = socket
				.send_batch(&mut test_batch(40, 1000, 40_000), address, None)
				.await;
			assert_eq!((stats.outcome.submitted_datagrams, stats.fallback_chunks), (40, 0));
			let expected = source.filter(|_| !is_gone);
			assert_eq!(socket.socket.source_for(address), expected, "error {error}");
			let heard = if is_gone || times > 1 { 0 } else { 40 };
			for _ in 0..heard {
				let received = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut [0; 2000])).await;
				assert_eq!(received.expect("all of it").unwrap(), 1000);
			}
		}
	}

	/// Without network the PC has neither the address nor a route. That says nothing about offload.
	#[tokio::test]
	async fn an_outage_does_not_turn_offload_off() {
		let mut socket = UdpGsoSocket::new("::", 0).await.unwrap();
		if !socket.gso_enabled() {
			return;
		}
		let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let port = socket.local_addr().unwrap().port();
		client.connect(("127.0.0.1", port)).await.unwrap();
		client.send(b"PING").await.unwrap();
		let (_, address) = socket.recv_from(&mut [0; 16]).await.unwrap();
		socket.settle(address);
		let source = socket.socket.source_for(address);
		// What the kernel answers for an IPv6 address that is gone, and then for its route.
		*socket.faults.refuse_source.get_mut().unwrap() = vec![libc::EINVAL];
		*socket.faults.refuse_route.get_mut().unwrap() = vec![libc::ENETUNREACH];
		let stats = socket
			.send_batch(&mut test_batch(40, 1000, 40_000), address, None)
			.await;
		assert_eq!(stats.outcome.last_error, Some(std::io::ErrorKind::NetworkUnreachable));
		assert_eq!((stats.gso_sends, socket.gso_enabled()), (0, true));
		assert_eq!(socket.socket.source_for(address), source);
		let stats = socket
			.send_batch(&mut test_batch(40, 1000, 40_000), address, None)
			.await;
		assert_eq!((stats.gso_sends > 0, stats.fallback_chunks), (true, 0));

		// An adapter without offload refuses each of them.
		*socket.faults.refuse_source.get_mut().unwrap() = vec![libc::EIO; 2];
		*socket.faults.refuse_route.get_mut().unwrap() = vec![libc::EIO];
		socket
			.send_batch(&mut test_batch(40, 1000, 40_000), address, None)
			.await;
		assert!(!socket.gso_enabled());
	}

	/// A client that wrote to the second address of this PC, and hears from that alone.
	#[tokio::test]
	async fn a_frame_comes_from_the_address_that_the_client_wrote_to() {
		let second = std::net::Ipv4Addr::new(127, 0, 0, 2);
		for disable_gso in [false, true] {
			let mut socket = UdpGsoSocket::new("::", 0).await.unwrap();
			socket.disable_gso = disable_gso;
			let port = socket.local_addr().unwrap().port();
			let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
			client.connect((second, port)).await.unwrap();
			client.send(b"PING").await.unwrap();
			let (_, address) = socket.recv_from(&mut [0; 16]).await.unwrap();
			socket.settle(address);
			let gso = socket.gso_enabled();
			let stats = socket
				.send_batch(&mut test_batch(40, 1000, 40_000), address, None)
				.await;
			assert_eq!((stats.outcome.submitted_datagrams, stats.gso_sends > 0), (40, gso));
			for _ in 0..40 {
				let received = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut [0; 2000])).await;
				assert_eq!(received.expect("a packet").unwrap(), 1000);
			}

			// The address is taken from this PC. Frames go on from another one, and with GSO.
			let gone = Source::new("192.0.2.9".parse().unwrap(), 0);
			socket.socket.pretend_wrote_to(address, gone);
			assert_eq!(socket.socket.source_for(address), gone);
			let any = UdpSocket::bind("127.0.0.1:0").await.unwrap();
			let to_any = SocketAddr::new(address.ip(), any.local_addr().unwrap().port());
			socket.socket.pretend_wrote_to(to_any, gone);
			let stats = socket.send_batch(&mut test_batch(40, 1000, 40_000), to_any, None).await;
			assert_eq!(stats.outcome.submitted_datagrams, 40);
			assert_eq!((stats.outcome.failed_datagrams, socket.gso_enabled()), (0, gso));
			assert_eq!((stats.gso_sends > 0, stats.fallback_chunks), (gso, 0));
			let kept = if gso { None } else { gone };
			assert_eq!(socket.socket.source_for(to_any), kept, "until it writes again");
			assert_eq!(any.recv(&mut [0; 2000]).await.unwrap(), 1000);
		}
	}

	#[cfg(target_os = "linux")]
	#[tokio::test]
	async fn video_socket_keeps_the_os_default_send_buffer() {
		// The default varies by host (`net.core.wmem_default`), so a fresh UDP
		// socket bound the same way is the expected value.
		let video = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let fresh = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
		let video_sndbuf = socket2::SockRef::from(video.socket.as_std())
			.send_buffer_size()
			.unwrap();
		let fresh_sndbuf = socket2::SockRef::from(&fresh).send_buffer_size().unwrap();
		assert_eq!(video_sndbuf, fresh_sndbuf);
	}

	#[test]
	fn chunks_after_a_stall_keep_their_spacing_without_catch_up() {
		let origin = Instant::now();
		let window = Duration::from_millis(30);
		// On time, and with 10 ms of the window left.
		for scheduled in [30, 10] {
			let share = Duration::from_millis(scheduled) / 3;
			for waited in [false, true] {
				for stall in [100, 500] {
					let mut pacer =
						ChunkPacer::new(origin, Duration::from_millis(scheduled), window, Duration::ZERO, 300);
					let completed = origin + Duration::from_millis(stall);
					assert!(pacer.on_chunk_sent(0, 100, completed, waited));
					assert_close(pacer.deadline_for(100) - completed, share);
					assert_close(pacer.deadline_for(200) - completed, share * 2);
					// Another one, after part of the rest.
					let completed = completed + Duration::from_millis(stall);
					assert!(pacer.on_chunk_sent(100, 100, completed, waited));
					assert_close(pacer.deadline_for(200) - completed, share);
				}
			}
		}
		// A wait counts even when it ends before the next chunk is due.
		let mut pacer = ChunkPacer::new(origin, window, window, Duration::ZERO, 300);
		let completed = origin + Duration::from_millis(4);
		assert!(pacer.on_chunk_sent(0, 100, completed, true));
		assert_eq!(pacer.deadline_for(100) - completed, Duration::from_millis(10));
		// An ordinary send within its share changes nothing.
		let mut pacer = ChunkPacer::new(origin, window, window, Duration::ZERO, 300);
		assert!(!pacer.on_chunk_sent(0, 100, completed, false));
		assert_eq!(pacer.deadline_for(100) - origin, Duration::from_millis(10));
	}

	/// Shares of a window are rounded down to whole nanoseconds.
	fn assert_close(actual: Duration, expected: Duration) {
		assert!(
			actual.abs_diff(expected) < Duration::from_nanos(4),
			"{actual:?} instead of {expected:?}"
		);
	}

	#[tokio::test]
	async fn partial_and_permanent_failures_count_only_kernel_submissions() {
		for after in [0, 3] {
			let (mut socket, _receiver, destination) = loopback_socket(true).await;
			socket.faults.fail_after = Some(after);
			let mut batch = test_batch(7, 64, 448);
			let stats = socket.send_batch(&mut batch, destination, None).await;
			assert_eq!(stats.outcome.attempted_datagrams, 7);
			assert_eq!(stats.outcome.attempted_payload_bytes, 448);
			assert_eq!(stats.outcome.submitted_datagrams, after);
			assert_eq!(stats.outcome.submitted_payload_bytes, after * 64);
			assert_eq!(stats.outcome.failed_datagrams, 7 - after);
			assert_eq!(stats.wire_bytes, (after * (64 + 28)) as u64);
			let (tx, rx) = std::sync::mpsc::sync_channel(1);
			batch.set_send_completion(tx);
			batch.notify_sent();
			assert_eq!(
				rx.try_recv().unwrap().disposition,
				super::super::shard_batch::CompletionDisposition::Failed
			);
		}
	}

	#[tokio::test]
	async fn actual_fallback_submits_each_datagram_once() {
		let (mut socket, receiver, destination) = loopback_socket(false).await;
		if socket.gso_segments <= 1 {
			return;
		}
		socket.faults.reject_gso = true;
		let mut batch = test_batch(47, 1408, 47 * 1376);
		let stats = socket.send_batch(&mut batch, destination, None).await;
		assert_eq!(stats.fallback_chunks, 1);
		assert_eq!(stats.outcome.attempted_datagrams, 47);
		assert_eq!(stats.outcome.submitted_datagrams, 47);
		assert_eq!(stats.outcome.failed_datagrams, 0);
		for _ in 0..47 {
			assert_eq!(receiver.recv_from(&mut [0; 2048]).await.unwrap().0, 1408);
		}
	}

	/// Link pacing finishes a frame in its burst time when that is shorter
	/// than its bitrate window, and never takes longer than the bitrate window.
	#[tokio::test]
	async fn link_pacing_shortens_the_window_but_never_slows_a_frame() {
		// 100 datagrams of 1408 bytes carry 137,600 encoded bytes: 11 ms at
		// 100 Mb/s. At an 800 Mb/s burst they take 100 * (1408 + 28 + 38) * 8
		// bits, about 1.47 ms.
		let send = |burst_bps| async move {
			let (mut socket, _receiver, destination) = loopback_socket(true).await;
			let mut batch = test_batch(100, 1408, 100 * 1376);
			let pacing = FramePacing {
				burst_bps,
				frame_interval: Duration::ZERO,
				..test_pacing(100_000_000)
			};
			socket.send_batch(&mut batch, destination, Some(pacing)).await
		};
		let bitrate = send(0).await;
		assert_eq!(bitrate.pacing_duration, Duration::from_micros(11_008));
		let burst = send(800_000_000).await;
		assert_eq!(burst.pacing_duration, Duration::from_micros(1_474));
		assert_eq!(burst.outcome.submitted_datagrams, 100);
		assert!(
			burst.elapsed < bitrate.elapsed,
			"{:?} vs {:?}",
			burst.elapsed,
			bitrate.elapsed
		);
		// A burst slower than the bitrate leaves the bitrate window in charge.
		let slow = send(10_000_000).await;
		assert_eq!(slow.pacing_duration, Duration::from_micros(11_008));
	}

	#[tokio::test]
	async fn fallback_and_no_gso_rebase_after_100_and_500_ms_stalls() {
		for fallback in [false, true] {
			for stall in [100, 500] {
				let (mut socket, _receiver, destination) = loopback_socket(!fallback).await;
				socket.faults.reject_gso = fallback;
				socket.faults.stall_after = Some(10);
				socket.faults.stall_duration = Some(Duration::from_millis(stall));
				let mut batch = test_batch(100, 1408, 100 * 1376);
				let stats = socket
					.send_batch(&mut batch, destination, Some(test_pacing(100_000_000)))
					.await;
				assert_eq!(stats.outcome.submitted_datagrams, 100);
				assert!(stats.backpressure_rebases >= 1);
				assert_eq!(socket.chunk_starts.len(), 7);
				// The stall is in the first chunk. The two after it keep their
				// shares of the pacing window instead of catching up. Compare with
				// the first chunk: a late wakeup of the second legitimately
				// shortens its gap to the third.
				let share = stats.pacing_duration.mul_f64(16.0 / 100.0);
				let earliest = Duration::from_millis(stall) + share * 2 - Duration::from_micros(1);
				assert!(socket.chunk_starts[2].duration_since(socket.chunk_starts[0]) >= earliest);
			}
		}
	}

	#[tokio::test]
	async fn raw_would_block_clears_stale_readiness_and_waits_until_success() {
		use std::cell::Cell;
		use std::future::Future;
		use std::os::fd::OwnedFd;
		use std::os::unix::net::UnixDatagram;
		use std::task::{Context, Poll, Waker};

		// UDP loopback normally drops packets instead of filling the send queue.
		// A Unix datagram pair supplies deterministic kernel backpressure; Tokio's
		// fd readiness tracking is the same. Use only raw I/O on this test fd.
		let (sender, receiver) = UnixDatagram::pair().unwrap();
		sender.set_nonblocking(true).unwrap();
		receiver.set_nonblocking(true).unwrap();
		let socket = ReadableUdpSocket::from_tokio(
			UdpSocket::from_std(std::net::UdpSocket::from(OwnedFd::from(sender.try_clone().unwrap()))).unwrap(),
		)
		.unwrap();
		// SAFETY: `watcher` owns the duplicate until the end of the test.
		let watcher = unsafe {
			tokio::io::unix::AsyncFd::register_with_interest(sender.try_clone().unwrap(), tokio::io::Interest::WRITABLE)
		}
		.unwrap();
		let fill = || loop {
			match sender.send(&[0; 1024]) {
				Ok(_) => {},
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
				Err(e) => panic!("filling datagram queue: {e}"),
			}
		};
		let drain = || loop {
			match receiver.recv(&mut [0; 1024]) {
				Ok(_) => {},
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
				Err(e) => panic!("draining datagram queue: {e}"),
			}
		};
		fill();
		let attempts = Cell::new(0);
		let mut would_block = 0;
		let mut waited = Duration::default();
		let mut never_stop = || false;
		let mut send = Box::pin(send_with_readiness(
			&socket,
			false,
			&mut never_stop,
			&mut would_block,
			&mut waited,
			|| {
				attempts.set(attempts.get() + 1);
				// Fail promptly if a regression starts spinning inside a single poll.
				assert!(attempts.get() <= 16, "raw send spun on stale readiness");
				sender.send(&[1]).map(|_| ())
			},
		));
		let mut cx = Context::from_waker(Waker::noop());
		for expected_attempts in 1..=3 {
			assert!(send.as_mut().poll(&mut cx).is_pending());
			assert_eq!(attempts.get(), expected_attempts);
			for _ in 0..1000 {
				assert!(send.as_mut().poll(&mut cx).is_pending());
			}
			assert_eq!(
				attempts.get(),
				expected_attempts,
				"retry must await a new readiness event"
			);
			drain();
			// Let the reactor process the kernel writable event on our dup fd.
			let mut guard = watcher.writable().await.unwrap();
			guard.clear_ready();
			tokio::task::yield_now().await;
			if expected_attempts < 3 {
				fill();
			}
		}
		assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Some(Ok(())))));
		drop(send);
		assert_eq!(attempts.get(), 4);
		assert_eq!(would_block, 3);
	}

	#[tokio::test]
	async fn cancelling_a_blocked_raw_send_leaves_the_socket_usable() {
		use std::future::Future;
		use std::task::{Context, Waker};

		let (mut socket, receiver, destination) = loopback_socket(false).await;
		let mut would_block = 0;
		let mut waited = Duration::default();
		let mut never_stop = || false;
		let mut send = Box::pin(send_with_readiness(
			socket.socket.readable(),
			false,
			&mut never_stop,
			&mut would_block,
			&mut waited,
			|| {
				// Inject a false-positive writable event without depending on UDP
				// buffer sizes. The kernel-backpressure test above covers real I/O.
				Err(std::io::ErrorKind::WouldBlock.into())
			},
		));
		assert!(send.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
		drop(send);
		assert_eq!(would_block, 1);
		let stats = socket.send_batch(&mut test_batch(1, 64, 64), destination, None).await;
		assert_eq!(stats.gso_sends + stats.per_shard_sends, 1);
		let mut buf = [1; 64];
		receiver.recv_from(&mut buf).await.unwrap();
		assert_eq!(buf, [0; 64]);
	}

	#[tokio::test]
	async fn direct_would_block_wait_respects_should_stop() {
		let (socket, _, _) = loopback_socket(false).await;
		let mut would_block = 0;
		let mut waited = Duration::default();
		let mut checks = 0usize;
		let mut stop_on_second_check = || {
			checks += 1;
			checks >= 2
		};
		let result = send_with_readiness(
			socket.socket.readable(),
			true,
			&mut stop_on_second_check,
			&mut would_block,
			&mut waited,
			|| Err(std::io::ErrorKind::WouldBlock.into()),
		)
		.await;
		assert!(
			result.is_none(),
			"direct WouldBlock wait must stop when should_stop fires"
		);
		assert_eq!(would_block, 1);
	}

	#[tokio::test]
	async fn raw_send_fast_path_and_errors_do_not_wait_for_readiness() {
		let (socket, _, _) = loopback_socket(false).await;
		let mut would_block = 0;
		let mut never_stop = || false;
		send_with_readiness(
			socket.socket.readable(),
			false,
			&mut never_stop,
			&mut would_block,
			&mut Duration::default(),
			|| Ok(()),
		)
		.await
		.unwrap()
		.unwrap();
		let error = send_with_readiness(
			socket.socket.readable(),
			false,
			&mut never_stop,
			&mut would_block,
			&mut Duration::default(),
			|| Err(std::io::ErrorKind::InvalidInput.into()),
		)
		.await
		.unwrap()
		.unwrap_err();
		assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
		assert_eq!(would_block, 0);
	}

	#[test]
	fn gso_send_group_stays_within_one_drop_of_fec() {
		// One qdisc drop removes a whole GSO send. At the 25% FEC maximum, a
		// 190-shard PyroWave block has 47 parity shards: two dropped groups
		// must still be repairable.
		// Every size that clients ask for without jumbo packets: up to 1400, and 48 more.
		for shard_size in [1040, 1392, 1408, 1448] {
			assert_eq!(segments_within_one_drop(shard_size), MAX_GSO_SEGMENTS_PER_SEND);
		}
		let segments = MAX_GSO_SEGMENTS_PER_SEND;
		assert!(2 * segments <= 190 / 4);
		// The same frame in jumbo packets has 32 data shards.
		assert!(2 * segments_within_one_drop(8208) <= 32 / 4);
	}

	#[test]
	fn a_send_always_fits_in_one_datagram_of_the_kernel() {
		for shard_size in [528usize, 1040, 1200, 1408, 1440, 2000, 8208, MAX_GSO_BYTES_PER_SEND] {
			assert!(segments_within_one_drop(shard_size) * shard_size <= MAX_UDP_PAYLOAD);
		}
		// `segments_per_send` sends these one by one.
		assert_eq!(segments_within_one_drop(MAX_UDP_PAYLOAD), 0);
		assert_eq!(segments_within_one_drop(0), 0);
	}

	#[test]
	fn pacing_scales_with_fps_without_a_chunk_discontinuity() {
		for fps in [60u64, 90, 120, 144] {
			for bitrate in [
				400_000_000u64,
				424_000_000,
				425_000_000,
				426_000_000,
				500_000_000,
				750_000_000,
				1_000_000_000,
				2_000_000_000,
			] {
				let bytes = (bitrate / fps / 8) as usize;
				let duration = frame_pacing_duration(bytes, bitrate);
				let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
				assert!(duration <= frame_interval);
				assert!(frame_interval - duration < Duration::from_micros(1));
			}
		}
	}

	#[test]
	fn configured_bitrate_crosses_the_same_shard_boundary_at_each_fps() {
		const SHARD_PAYLOAD: u64 = 1376;
		const FRAME_HEADER: u64 = 8;
		const SEVEN_GSO_CHUNKS: u64 = 7 * 46;
		let max_encoded_for_seven = SEVEN_GSO_CHUNKS * SHARD_PAYLOAD - FRAME_HEADER;
		for fps in [60u64, 90, 120, 144] {
			let divisor = fps * 8;
			let last_seven_chunk_bitrate = max_encoded_for_seven * divisor;
			let first_eight_chunk_bitrate = (max_encoded_for_seven + 1) * divisor;
			let shards_below = (last_seven_chunk_bitrate / divisor + FRAME_HEADER).div_ceil(SHARD_PAYLOAD);
			let shards_above = (first_eight_chunk_bitrate / divisor + FRAME_HEADER).div_ceil(SHARD_PAYLOAD);
			assert_eq!(shards_below, 322);
			assert_eq!(shards_above, 323);
		}

		let shards_at_425 = (425_000_000 / (120 * 8) + FRAME_HEADER).div_ceil(SHARD_PAYLOAD);
		let shards_at_426 = (426_000_000 / (120 * 8) + FRAME_HEADER).div_ceil(SHARD_PAYLOAD);
		assert_eq!(shards_at_425, 322);
		assert_eq!(shards_at_426, 323);
	}

	#[test]
	fn pacing_arithmetic_saturates_extreme_inputs() {
		let duration = frame_pacing_duration(usize::MAX, 1);
		assert_eq!(duration, Duration::from_nanos(u64::MAX));
		assert_eq!(frame_pacing_duration(1, 0), Duration::ZERO);
		assert_eq!(scaled_duration(duration, u64::MAX, 1), duration);
	}

	#[test]
	fn encoding_lateness_is_spread_without_an_unbounded_catch_up() {
		let window = Duration::from_millis(10);
		let slot = Duration::from_millis(20);
		let started = Instant::now();

		// Encoding used part of the window: the remainder carries every chunk.
		let requested = started - Duration::from_millis(5);
		let (origin, duration, rebased, lateness) = pacing_schedule(requested, window, slot, Duration::ZERO, started);
		assert_eq!(origin, started);
		assert_eq!(duration, Duration::from_millis(5));
		assert!(!rebased);
		assert_eq!(lateness, Duration::from_millis(5));

		// Little of the window remains (the frame waited behind the previous
		// send): the remainder is stretched to the bounded catch-up rate.
		let requested = started - Duration::from_micros(9_500);
		let (origin, duration, rebased, _) = pacing_schedule(requested, window, slot, Duration::ZERO, started);
		assert_eq!(origin, started);
		assert_eq!(duration, window / LATE_FRAME_MAX_SPEEDUP);
		assert!(!rebased);

		// The window elapsed, the next capture slot (at 18 ms of 20) has not: the
		// frame finishes before it instead of adding a full window to its encode.
		let requested = started - Duration::from_millis(12);
		let (origin, duration, rebased, lateness) = pacing_schedule(requested, window, slot, Duration::ZERO, started);
		assert_eq!(origin, started);
		assert_eq!(duration, Duration::from_millis(6));
		assert!(rebased);
		assert_eq!(lateness, Duration::from_millis(12));

		// Ample slot time left: never slower than the bitrate window.
		let (_, duration, _, _) = pacing_schedule(
			started - Duration::from_millis(11),
			window,
			Duration::from_millis(100),
			Duration::ZERO,
			started,
		);
		assert_eq!(duration, window);

		// The slot is (nearly) gone: the catch-up rate stays bounded.
		for late in [17, 25, 1000] {
			let (origin, duration, rebased, _) = pacing_schedule(
				started - Duration::from_millis(late),
				window,
				slot,
				Duration::ZERO,
				started,
			);
			assert_eq!(origin, started);
			assert_eq!(duration, window / LATE_FRAME_MAX_SPEEDUP);
			assert!(rebased);
		}
		// Unknown slot length behaves like a slot that has passed.
		let (_, duration, _, _) = pacing_schedule(
			started - Duration::from_millis(12),
			window,
			Duration::ZERO,
			Duration::ZERO,
			started,
		);
		assert_eq!(duration, window / LATE_FRAME_MAX_SPEEDUP);
	}

	/// 2026-11-30: late 4K PyroWave frames caught up at four times a
	/// 1.5 Gb/s bitrate on a 2.5 GbE host, the excess queued in front of the
	/// NIC, and `fq_codel` dropped whole GSO super-packets. No schedule may be
	/// shorter than the link needs for the frame.
	#[test]
	fn no_schedule_outruns_the_link() {
		let window = Duration::from_millis(8);
		let slot = Duration::from_millis(8);
		let link_floor = Duration::from_millis(5);
		let started = Instant::now();
		for late in [0, 4, 7, 12, 1000] {
			let (_, duration, _, _) =
				pacing_schedule(started - Duration::from_millis(late), window, slot, link_floor, started);
			assert!(duration >= link_floor, "{late} ms late: {duration:?}");
		}
		// A frame the link cannot carry within its slot takes the link's time,
		// not the slot's.
		let (_, duration, _, _) = pacing_schedule(started, window, slot, Duration::from_millis(11), started);
		assert_eq!(duration, Duration::from_millis(11));
		// Without pacing there is nothing to bound.
		let (_, duration, _, _) = pacing_schedule(started, Duration::ZERO, slot, link_floor, started);
		assert!(duration.is_zero());

		// A slipped wakeup re-plans the remainder, still no faster than its
		// share of the link: 200 of 300 bytes left need 2/3 of the 6 ms floor.
		let origin = Instant::now();
		let mut pacer = ChunkPacer::new(
			origin,
			Duration::from_millis(6),
			Duration::from_millis(6),
			Duration::from_millis(6),
			300,
		);
		assert!(!pacer.on_chunk_sent(0, 100, origin + Duration::from_millis(5), false));
		let remainder = pacer
			.deadline_for(300)
			.saturating_duration_since(origin + Duration::from_millis(5));
		assert!(remainder >= Duration::from_millis(4), "{remainder:?}");
	}

	#[test]
	fn a_link_paced_frame_slows_down_on_an_unknown_link() {
		let link_paced = FramePacing {
			bitrate_bps: 200_000_000,
			frame_interval: Duration::from_millis(16),
			link_bps: 2_000_000_000,
			burst_bps: 800_000_000,
		};
		assert_eq!(
			link_paced.on_an_unknown_link(),
			FramePacing {
				burst_bps: 0,
				..link_paced
			}
		);
		let conventional = |bitrate_bps| FramePacing {
			bitrate_bps,
			frame_interval: Duration::ZERO,
			..link_paced
		};
		// Four times the bitrate is already as much as the link's share, or less than that.
		assert_eq!(
			conventional(200_000_000).on_an_unknown_link(),
			conventional(200_000_000)
		);
		assert_eq!(
			conventional(50_000_000).on_an_unknown_link(),
			FramePacing {
				burst_bps: 200_000_000,
				..conventional(50_000_000)
			}
		);
	}

	/// A client reports arrivals by the RTP sequence number, which the sender
	/// looks up again.
	#[tokio::test]
	async fn an_adapting_stream_logs_every_datagram() {
		let (mut socket, _receiver, address) = loopback_socket(false).await;
		let adapting = crate::session::stream::video::VideoStreamContext {
			adaptive_bitrate: true,
			..Default::default()
		};
		let source = Arc::new(AdaptationSource::new(&Default::default(), &adapting));
		socket.log_sends(source.clone(), false);
		for frame in 1..=2u16 {
			let mut shards = ShardBuf::new(20, 1200, 0);
			for (index, shard) in shards.raw_parts_mut().0.chunks_mut(1200).take(20).enumerate() {
				shard[2..4].copy_from_slice(&(frame * 100 + index as u16).to_be_bytes());
			}
			let mut batch = shards.into_batch();
			batch.set_frame_metadata(1, 20 * 1200, 20, 0, 1);
			socket.send_batch(&mut batch, address, None).await;
			for id in frame * 100..frame * 100 + 20 {
				let sent = source.log.sent(id);
				assert_eq!((sent.size, sent.frame), (1200, frame), "{id}");
			}
		}
	}

	/// The IPv4 TOS or IPv6 traffic class of the next datagram.
	fn received_traffic_class(receiver: &std::net::UdpSocket) -> libc::c_int {
		let mut payload = [0_u8; 2048];
		let mut control = [0_u64; 16];
		let mut iov = libc::iovec {
			iov_base: payload.as_mut_ptr().cast(),
			iov_len: payload.len(),
		};
		// SAFETY: all zeros is a valid `msghdr`; the pointers set below outlive the call, and the
		// kernel wrote every control message that the macros walk through.
		unsafe {
			let mut message: libc::msghdr = std::mem::zeroed();
			message.msg_iov = &mut iov;
			message.msg_iovlen = 1;
			message.msg_control = control.as_mut_ptr().cast();
			message.msg_controllen = std::mem::size_of_val(&control) as _;
			let received = libc::recvmsg(receiver.as_raw_fd(), &mut message, 0);
			assert!(received > 0, "{}", std::io::Error::last_os_error());
			let mut header = libc::CMSG_FIRSTHDR(&message);
			while !header.is_null() {
				match ((*header).cmsg_level, (*header).cmsg_type) {
					// The kernel writes one byte here, and a whole integer for IPv6.
					(libc::IPPROTO_IP, libc::IP_TOS) => return (*libc::CMSG_DATA(header)).into(),
					(libc::IPPROTO_IPV6, libc::IPV6_TCLASS) => {
						return libc::CMSG_DATA(header).cast::<libc::c_int>().read_unaligned();
					},
					_ => header = libc::CMSG_NXTHDR(&message, header),
				}
			}
		}
		panic!("the datagram came without its traffic class");
	}

	/// Access points and routers see the mark of the packets, not the socket's option.
	#[tokio::test]
	async fn every_datagram_carries_the_sockets_traffic_class() {
		use crate::session::stream::qos;
		for (receiver, sender) in [
			("127.0.0.1", "127.0.0.1"),
			("127.0.0.1", "::"),
			("::1", "::"),
			("::1", "::1"),
		] {
			let Ok(receiver) = std::net::UdpSocket::bind((receiver, 0)) else {
				continue; // No IPv6 on this host.
			};
			receiver.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
			let mut destination = receiver.local_addr().unwrap();
			let (level, option) = if destination.is_ipv4() {
				(libc::IPPROTO_IP, libc::IP_RECVTOS)
			} else {
				(libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS)
			};
			let on: libc::c_int = 1;
			// SAFETY: sets an int option of an open socket.
			let set = unsafe { libc::setsockopt(receiver.as_raw_fd(), level, option, (&raw const on).cast(), 4) };
			assert_eq!(set, 0);
			let mut socket = UdpGsoSocket::new(sender, 0).await.unwrap();
			if let (IpAddr::V4(ip), true) = (destination.ip(), sender == "::") {
				// As a client's address looks to a socket for both protocols.
				destination.set_ip(ip.to_ipv6_mapped().into());
			}
			for (enabled, expected) in [(true, 160), (false, 0)] {
				qos::apply(&socket, qos::MediaClass::Video, enabled);
				// Two full groups and a single datagram.
				let shards = 2 * MAX_GSO_SEGMENTS_PER_SEND + 1;
				let stats = socket
					.send_batch(&mut test_batch(shards, 1200, 1200), destination, None)
					.await;
				assert_eq!(stats.outcome.submitted_datagrams, shards);
				assert_eq!(stats.gso_sends, if socket.gso_enabled() { 3 } else { 0 });
				for datagram in 0..shards {
					assert_eq!(
						received_traffic_class(&receiver),
						expected,
						"datagram {datagram} from {sender} to {destination}"
					);
				}
			}
		}
	}

	/// The groups a frame leaves in, each at a time of its own.
	#[tokio::test]
	async fn frames_leave_in_the_same_groups_without_gso() {
		for disable_gso in [false, true] {
			for (shards, shard_size, limit, groups) in [
				(40, 1408, None, 3),
				(16, 1408, None, 1),
				(17, 1408, None, 2),
				(40, 1408, Some(4), 10),
				(7, 8208, None, 4),
				(7, 8208, Some(4), 4),
				(3, 60_000, None, 3),
			] {
				let (mut socket, _receiver, destination) = loopback_socket(disable_gso).await;
				socket.limit_segments(limit);
				let mut batch = test_batch(shards, shard_size, shards * (shard_size - 32));
				let stats = socket.send_batch(&mut batch, destination, None).await;
				assert_eq!(stats.outcome.submitted_datagrams, shards);
				assert_eq!(
					socket.chunk_starts.len(),
					groups,
					"{shards} datagrams of {shard_size} bytes, limit {limit:?}, GSO off: {disable_gso}"
				);
			}
		}
	}

	#[tokio::test]
	async fn gso_bypass_sends_every_shard_individually() {
		let (mut socket, receiver, destination) = loopback_socket(true).await;
		let mut batch = test_batch(47, 1408, 47 * 1376 - 8);
		let stats = socket.send_batch(&mut batch, destination, None).await;
		assert_eq!(stats.gso_sends, 0);
		assert_eq!(stats.per_shard_sends, 47);
		assert_eq!(stats.gso_segments_per_send, 0);

		let mut received = 0;
		let mut buffer = [0u8; 2048];
		while received < 47 {
			tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buffer))
				.await
				.unwrap()
				.unwrap();
			received += 1;
		}
	}

	#[tokio::test]
	async fn available_gso_segments_a_real_loopback_batch() {
		let (mut socket, receiver, destination) = loopback_socket(false).await;
		let gso_available = socket.gso_segments > 1;
		let mut batch = test_batch(47, 1408, 47 * 1376 - 8);
		let stats = socket.send_batch(&mut batch, destination, None).await;
		if gso_available {
			assert_eq!(
				stats.gso_sends + stats.fallback_chunks,
				47usize.div_ceil(MAX_GSO_SEGMENTS_PER_SEND) as u32
			);
		} else {
			assert_eq!(stats.per_shard_sends, 47);
		}

		let mut buffer = [0u8; 2048];
		for _ in 0..47 {
			tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buffer))
				.await
				.unwrap()
				.unwrap();
		}
	}

	#[tokio::test]
	async fn repeated_frame_sends_preserve_every_shard() {
		let (mut socket, receiver, destination) = loopback_socket(false).await;
		let mut batch = test_batch(47, 1408, 47 * 1376 - 8);
		let mut buffer = [0u8; 2048];
		// Drain each frame so UDP receive-buffer overflow cannot make the test
		// depend on scheduling speed. Exercise repeated use of one GSO socket.
		for _ in 0..1024 {
			let stats = socket.send_batch(&mut batch, destination, None).await;
			assert!(stats.gso_sends > 0 || stats.per_shard_sends > 0);
			for _ in 0..47 {
				let (size, _) = tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buffer))
					.await
					.unwrap()
					.unwrap();
				assert_eq!(size, 1408);
			}
		}
	}

	#[tokio::test]
	async fn runtime_gso_rejection_enters_fallback_path() {
		let (mut socket, _receiver, destination) = loopback_socket(false).await;
		if socket.gso_segments <= 1 {
			return;
		}
		// One byte beyond the maximum UDP payload deterministically produces
		// EMSGSIZE. The fallback also fails visibly, but the important invariant
		// here is that rejection enters the per-shard fallback path once.
		let mut batch = test_batch(1, MAX_UDP_PAYLOAD + 1, 1024);
		let stats = socket.send_batch(&mut batch, destination, None).await;
		assert_eq!(stats.gso_sends, 0);
		assert_eq!(stats.fallback_chunks, 1);
	}

	#[tokio::test]
	async fn paced_send_is_cancellation_safe() {
		let (mut socket, _receiver, destination) = loopback_socket(true).await;
		let mut batch = test_batch(47, 1408, 125_000_000);
		batch.set_pacing_origin(Instant::now());
		let result = tokio::time::timeout(
			Duration::from_millis(10),
			socket.send_batch(&mut batch, destination, Some(test_pacing(1_000_000_000))),
		)
		.await;
		assert!(result.is_err(), "the send should be cancelled between pacing quanta");
		// Dropping the paced future leaves the socket usable for shutdown or a
		// subsequent frame; no lock or partially-owned buffer survives it.
		socket.socket.send_to(&[1], destination).await.unwrap();
	}

	#[test]
	fn chunk_pacer_absorbs_within_window_jitter_without_stretching_deadline() {
		let origin = Instant::now();
		let duration = Duration::from_millis(30);
		let mut pacer = ChunkPacer::new(origin, duration, duration, Duration::ZERO, 300);

		// Chunk 0 (100/300) slips slightly past its 10 ms slot to 12 ms with no
		// kernel backpressure: absorb the 2 ms overrun across the remaining
		// 200 bytes rather than pushing the frame deadline to 32 ms.
		assert!(!pacer.on_chunk_sent(0, 100, origin + Duration::from_millis(12), false));
		assert_eq!(pacer.deadline_for(100), origin + Duration::from_millis(12));
		assert_eq!(pacer.deadline_for(200), origin + Duration::from_millis(21));
		assert_eq!(pacer.frame_deadline, origin + duration);

		// A full overrun past frame_deadline + base_duration or a readiness wait keeps the spacing.
		let mut stalled = ChunkPacer::new(origin, duration, duration, Duration::ZERO, 300);
		let stall_at = origin + Duration::from_millis(100);
		assert!(stalled.on_chunk_sent(100, 100, stall_at, false));
		assert_eq!(
			stalled.deadline_for(200).duration_since(stall_at),
			Duration::from_millis(10)
		);

		// Final chunk finishing past frame_deadline has no remaining chunks to rebase.
		let mut final_chunk = ChunkPacer::new(origin, duration, duration, Duration::ZERO, 300);
		assert!(!final_chunk.on_chunk_sent(200, 100, origin + Duration::from_millis(31), false));

		// A small overrun past frame_deadline without WouldBlock compresses remaining
		// chunks smoothly rather than counting as socket backpressure.
		let mut slight_overrun = ChunkPacer::new(origin, duration, duration, Duration::ZERO, 300);
		let overrun_at = origin + Duration::from_millis(31);
		assert!(!slight_overrun.on_chunk_sent(100, 100, overrun_at, false));
		assert_eq!(
			slight_overrun.frame_deadline.duration_since(overrun_at),
			Duration::from_millis(10) / LATE_FRAME_MAX_SPEEDUP
		);

		// Oversized pacing durations are bounded within the frame slot (up to 4x rate).
		let now = Instant::now();
		let (sched_origin, sched_duration, rebased, _) = pacing_schedule(
			now,
			Duration::from_millis(20),
			Duration::from_millis(10),
			Duration::ZERO,
			now,
		);
		assert_eq!(sched_origin, now);
		assert_eq!(sched_duration, Duration::from_millis(9));
		assert!(!rebased);
	}

	#[tokio::test]
	async fn direct_pacing_spreads_chunks_and_stops_on_interrupt() {
		let (mut sender, _receiver, destination) = loopback_socket(false).await;
		sender.set_direct_pacing(true);
		// Size the batch from the socket's actual chunk capacity so it always
		// spans multiple paced chunks even on hosts without UDP GSO.
		let chunk_shards = sender.segments_per_send(1200).max(1);
		let total_shards = chunk_shards * 3;
		let wire_bytes = total_shards * 1200;
		// Target ~15 ms pacing window regardless of chunk count.
		let bitrate_bps = ((wire_bytes as u64 * 8) * 1_000 / 15).max(1_000_000);
		let mut batch = test_batch(total_shards, 1200, wire_bytes);
		let pacing = test_pacing(bitrate_bps);
		let stats = sender
			.send_batch_interruptible(&mut batch, destination, Some(pacing), || false)
			.await
			.expect("uninterrupted direct-paced batch must complete");
		assert_eq!(stats.outcome.submitted_datagrams, total_shards);
		assert!(stats.elapsed >= Duration::from_millis(5), "elapsed={:?}", stats.elapsed);

		// Interrupting after the first chunk stops remaining chunks promptly.
		let interrupted_shards = chunk_shards * 4;
		let mut interrupted_batch = test_batch(interrupted_shards, 1200, interrupted_shards * 1200);
		let mut checks = 0usize;
		let result = sender
			.send_batch_interruptible(&mut interrupted_batch, destination, Some(pacing), || {
				checks += 1;
				checks > 2
			})
			.await;
		assert!(result.is_none(), "interrupt signal must stop direct-paced batch");
		assert!(interrupted_batch.transport_parts().1.submitted_datagrams < interrupted_shards);
	}

	#[test]
	fn conventional_burst_pacing_preserves_rate_on_oversized_idr_frames() {
		// Simulate a 4K60 112 Mb/s HEVC stream on a 2.5 GbE host with a 2,235-shard
		// (~3.14 MB) unprotected IDR frame: burst_bps = 447.6 Mb/s (~57 ms). With
		// frame_interval = Duration::ZERO, pacing_schedule must keep the full
		// burst window instead of compressing it to 0.9 * 16.67 ms (15 ms, ~1.7 Gb/s).
		let bitrate_bps = 111_904_000u64;
		let burst_bps = super::super::link_budget::conventional_burst_bps(bitrate_bps, 2_500);
		let link_bps = super::super::link_budget::usable_link_bps(2_500);
		let shards = 2_235u64;
		let encoded_bytes = 3_075_000usize;
		let wire = shards * (1408 + 28);
		let bitrate_dur = frame_pacing_duration(encoded_bytes, bitrate_bps);
		let burst_dur = super::super::link_budget::serialization_floor(burst_bps, wire, shards);
		let pacing_duration = bitrate_dur.min(burst_dur);
		let link_floor = super::super::link_budget::serialization_floor(link_bps, wire, shards);
		let now = Instant::now();
		let (origin, scheduled, rebased, lateness) =
			pacing_schedule(now, pacing_duration, Duration::ZERO, link_floor, now);
		assert_eq!(origin, now);
		assert_eq!(scheduled, burst_dur);
		assert!(scheduled >= Duration::from_millis(55), "scheduled={scheduled:?}");
		assert!(!rebased);
		assert_eq!(lateness, Duration::ZERO);
	}
}
