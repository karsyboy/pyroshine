//! Constant-space, five-second streaming diagnostics. No per-packet I/O.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::mpsc;

use super::FrameStats;
use super::transport::gso_socket::{SendStats, duration_micros_u64};
use super::transport::qdisc_stats::{RootQdisc, root_qdisc};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::transport::VideoPacketMessage;

const INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct TransportWindow {
	enabled: bool,
	started: Instant,
	frames: u64,
	would_block: u64,
	fallback: u64,
	rebases: u64,
	/// Frames that started after their whole pacing window had elapsed.
	late_frames: u64,
	gso: u64,
	per_shard: u64,
	max_send: Duration,
	send_total: Duration,
	max_lateness: Duration,
	max_queue: usize,
	attempted_bytes: u64,
	submitted_bytes: u64,
	submitted_datagrams: u64,
	failed_datagrams: u64,
	discarded_datagrams: u64,
	discarded_bytes: u64,
}

impl TransportWindow {
	pub fn new(enabled: bool) -> Self {
		Self {
			enabled,
			started: Instant::now(),
			frames: 0,
			would_block: 0,
			fallback: 0,
			rebases: 0,
			late_frames: 0,
			gso: 0,
			per_shard: 0,
			max_send: Duration::ZERO,
			send_total: Duration::ZERO,
			max_lateness: Duration::ZERO,
			max_queue: 0,
			attempted_bytes: 0,
			submitted_bytes: 0,
			submitted_datagrams: 0,
			failed_datagrams: 0,
			discarded_datagrams: 0,
			discarded_bytes: 0,
		}
	}

	/// A window whose summary is due with the next frame.
	#[cfg(test)]
	pub fn due() -> Self {
		Self {
			started: Instant::now() - INTERVAL,
			..Self::new(true)
		}
	}

	/// When the last summary was written.
	#[cfg(test)]
	pub fn started(&self) -> Instant {
		self.started
	}

	pub fn record(&mut self, stats: &SendStats, queue: usize) {
		if !self.enabled {
			return;
		}
		self.attempted_bytes += stats.outcome.attempted_payload_bytes as u64;
		self.submitted_bytes += stats.outcome.submitted_payload_bytes as u64;
		self.submitted_datagrams += stats.outcome.submitted_datagrams as u64;
		self.discarded_datagrams += stats.discarded_datagrams as u64;
		self.discarded_bytes += stats.discarded_payload_bytes as u64;
		self.failed_datagrams += stats.outcome.failed_datagrams as u64;
		self.frames += 1;
		self.would_block += u64::from(stats.would_block_events);
		self.fallback += u64::from(stats.fallback_chunks);
		self.rebases += u64::from(stats.backpressure_rebases);
		self.late_frames += u64::from(stats.pacing_rebased);
		self.gso += u64::from(stats.gso_sends);
		self.per_shard += u64::from(stats.per_shard_sends);
		self.max_send = self.max_send.max(stats.elapsed);
		self.send_total = self.send_total.saturating_add(stats.elapsed);
		self.max_lateness = self.max_lateness.max(stats.max_pacing_lateness);
		self.max_queue = self.max_queue.max(queue);
		if self.started.elapsed() >= INTERVAL {
			tracing::info!(
				attempted_udp_payload_bytes = self.attempted_bytes,
				submitted_udp_payload_bytes = self.submitted_bytes,
				submitted_datagrams = self.submitted_datagrams,
				failed_datagrams = self.failed_datagrams,
				discarded_datagrams = self.discarded_datagrams,
				discarded_payload_bytes = self.discarded_bytes,
				resource_release_completions = self.frames,
				submitted_udp_payload_mbps =
					self.submitted_bytes as f64 * 8.0 / self.started.elapsed().as_secs_f64() / 1e6,
				frames = self.frames,
				would_block_events = self.would_block,
				fallback_chunks = self.fallback,
				backpressure_rebases = self.rebases,
				late_frames = self.late_frames,
				gso_sends = self.gso,
				per_shard_sends = self.per_shard,
				max_send_us = duration_micros_u64(self.max_send),
				send_us = duration_micros_u64(self.send_total) / self.frames,
				max_pacing_lateness_us = duration_micros_u64(self.max_lateness),
				max_packet_queue = self.max_queue,
				packet_queue = queue,
				"Video transport summary"
			);
			*self = Self::new(self.enabled);
		}
	}
}

/// Watches the drop counter of the root qdisc on the interface that routes
/// to the client. An AQM qdisc such as fq_codel discards queued datagrams
/// after `sendmsg` succeeded, so those losses never reach the socket or any
/// UDP counter (`UdpSndbufErrors` only counts send-buffer waits the sender
/// retries and enqueue failures); with GSO one discarded skb is a whole send
/// group, which the client sees as dozens of missing datagrams. The counter
/// covers all traffic on the interface, so the warning names the queue
/// without claiming every drop was video. One netlink dump per [`INTERVAL`].
pub(super) struct EgressQueueDrops {
	checked: Instant,
	peer: Option<IpAddr>,
	/// Name and index of the interface; `None` until it is found, and again
	/// after a reading failed.
	interface: Option<(String, u32)>,
	last: Option<QueueReading>,
	last_warning: Option<Instant>,
}

/// A drop counter and the queue it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueueReading {
	interface: u32,
	qdisc: RootQdisc,
}

impl QueueReading {
	/// Packets dropped since `earlier`. A replaced queue counts from zero again,
	/// so there is nothing to compare its first reading with. A queue that sums up
	/// others (`mq`) also goes backwards, when one of those is replaced; only a
	/// counter that passed its 32 bits is a small step ahead.
	fn dropped_since(&self, earlier: &Self) -> u32 {
		let same_queue = (self.interface, &self.qdisc.kind, self.qdisc.handle)
			== (earlier.interface, &earlier.qdisc.kind, earlier.qdisc.handle);
		let dropped = self.qdisc.drops.wrapping_sub(earlier.qdisc.drops);
		let went_back = self.qdisc.drops < earlier.qdisc.drops && dropped > u32::MAX / 2;
		if same_queue && !went_back { dropped } else { 0 }
	}
}

impl EgressQueueDrops {
	const WARNING_INTERVAL: Duration = Duration::from_secs(60);

	pub fn new() -> Self {
		Self {
			checked: Instant::now(),
			peer: None,
			interface: None,
			last: None,
			last_warning: None,
		}
	}

	/// Read the drop counter when it is due; returns the packets dropped since
	/// the previous reading. Waits for the kernel's answer, so call it when no
	/// frame does.
	pub fn poll(&mut self, peer: IpAddr, usable_link_bps: u64) -> u64 {
		self.poll_from(peer, usable_link_bps, route, root_qdisc)
	}

	fn poll_from(
		&mut self,
		peer: IpAddr,
		usable_link_bps: u64,
		route: impl Fn(IpAddr) -> Option<(String, u32)>,
		read: impl Fn(u32) -> std::io::Result<Option<RootQdisc>>,
	) -> u64 {
		if self.peer != Some(peer) {
			// A new client may route through another interface: resolve it
			// and take a baseline now so the first window counts.
			self.peer = Some(peer);
			self.interface = None;
			self.last = None;
		} else if self.checked.elapsed() < INTERVAL {
			return 0;
		}
		self.checked = Instant::now();
		if self.interface.is_none() {
			self.interface = route(peer);
		}
		let Some(reading) = self.read(read) else {
			// Keeps the previous reading: the next one also covers this interval.
			return 0;
		};
		let dropped = self.last.as_ref().map_or(0, |last| reading.dropped_since(last));
		if dropped > 0
			&& self
				.last_warning
				.is_none_or(|warned| warned.elapsed() >= Self::WARNING_INTERVAL)
		{
			self.last_warning = Some(Instant::now());
			let interface = self.interface.as_ref().map_or("", |(name, _)| name.as_str());
			tracing::warn!(
				interface,
				qdisc = reading.qdisc.kind,
				dropped_packets = dropped,
				usable_link_bps,
				"The host's network queue dropped outgoing packets while video streamed (all traffic on the \
				 interface): the client loses whole send groups. Lower the bitrate, or give the interface the \
				 fq qdisc (`tc qdisc replace dev {interface} root fq`; see the PyroWave bitrate tip in docs/TIPS.md)"
			);
		}
		self.last = Some(reading);
		u64::from(dropped)
	}

	/// When the last reading began.
	#[cfg(test)]
	pub fn checked(&self) -> Instant {
		self.checked
	}

	/// The root qdisc now. When there is none to read, the interface is looked up
	/// again for the next reading: it may have gone, or the route changed.
	fn read(&mut self, read: impl Fn(u32) -> std::io::Result<Option<RootQdisc>>) -> Option<QueueReading> {
		let (name, interface) = self.interface.take()?;
		match read(interface) {
			Ok(Some(qdisc)) => {
				self.interface = Some((name, interface));
				Some(QueueReading { interface, qdisc })
			},
			Ok(None) => None,
			Err(error) => {
				tracing::debug!(%error, interface = name, "Cannot read the egress qdisc statistics");
				None
			},
		}
	}
}

/// The interface that routes to `peer`.
fn route(peer: IpAddr) -> Option<(String, u32)> {
	// A socket for both protocols writes IPv4 addresses as IPv6 ones, which no
	// interface has.
	let peer = peer.to_canonical();
	let unspecified = if peer.is_ipv4() {
		IpAddr::from([0, 0, 0, 0])
	} else {
		IpAddr::from([0u16; 8])
	};
	crate::webserver::routed_interface(unspecified, peer)
}

pub(super) struct PipelineWindow {
	enabled: bool,
	started: Instant,
	frames: u64,
	stale: u64,
	encoded_bytes: u64,
	data_shards: u64,
	parity_shards: u64,
	/// Frames whose layout carried less parity than requested.
	fec_reduced: u64,
	requested_fec: u8,
	/// Capture admission withheld because every frame credit was in transport.
	credit_waits: u64,
	credit_wait: Duration,

	sums: [u64; 9],
	maxima: [u64; 9],
}

impl PipelineWindow {
	pub fn new(enabled: bool) -> Self {
		Self {
			enabled,
			started: Instant::now(),
			frames: 0,
			stale: 0,
			encoded_bytes: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_reduced: 0,
			requested_fec: 0,
			credit_waits: 0,
			credit_wait: Duration::ZERO,

			sums: [0; 9],
			maxima: [0; 9],
		}
	}

	/// Time the encode thread waited for the sender to release a frame credit.
	pub fn record_credit_wait(&mut self, waited: Duration) {
		if self.enabled {
			self.credit_waits += 1;
			self.credit_wait = self.credit_wait.saturating_add(waited);
		}
	}

	/// `retained_imports` counts the images PyroWave keeps after encodes whose
	/// GPU work may not have finished; `None` for other codecs.
	pub fn record(
		&mut self,
		stats: &FrameStats,
		in_flight: usize,
		packet_queue: usize,
		retained_imports: Option<usize>,
	) {
		if !self.enabled {
			return;
		}
		self.frames += 1;
		self.stale += u64::from(stats.stale_frames_dropped);
		self.encoded_bytes += stats.encoded_bytes as u64;
		self.data_shards += stats.data_shards as u64;
		self.parity_shards += stats.parity_shards as u64;
		self.fec_reduced += u64::from(stats.fec_percentage < stats.requested_fec_percentage);
		self.requested_fec = stats.requested_fec_percentage;

		for (i, duration) in [
			stats.channel_wait,
			stats.import,
			stats.convert,
			stats.submit,
			stats.consumer_queue,
			stats.encode_wait,
			stats.packetize,
			stats.send,
			stats.total,
		]
		.into_iter()
		.enumerate()
		{
			let us = duration_micros_u64(duration);
			self.sums[i] = self.sums[i].saturating_add(us);
			self.maxima[i] = self.maxima[i].max(us);
		}
		let elapsed = self.started.elapsed();
		if elapsed >= INTERVAL {
			let avg = self.sums.map(|us| us / self.frames);
			tracing::info!(
				encoded_frames = self.frames, fps = self.frames as f64 / elapsed.as_secs_f64(),
				encoded_mbps = self.encoded_bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6,
				stale_frames_dropped = self.stale, encoder_in_flight = in_flight,
				requested_fec_percentage = self.requested_fec,
				effective_fec_percentage = effective_fec_percentage(self.data_shards, self.parity_shards),
				fec_reduced_frames = self.fec_reduced,
				credit_waits = self.credit_waits,
				credit_wait_us = duration_micros_u64(self.credit_wait),
				packet_queue,
				// The name of an earlier import cache, kept for readers of the log.
				import_cache = ?retained_imports,
				channel_wait_us = avg[0], max_channel_wait_us = self.maxima[0],
				import_us = avg[1], max_import_us = self.maxima[1],
				convert_us = avg[2], max_convert_us = self.maxima[2],
				submit_us = avg[3], max_submit_us = self.maxima[3],
				consumer_queue_us = avg[4], max_consumer_queue_us = self.maxima[4],
				queue_to_readback_us = avg[5], max_queue_to_readback_us = self.maxima[5],
				packetize_us = avg[6], max_packetize_us = self.maxima[6],
				channel_send_us = avg[7], max_channel_send_us = self.maxima[7],
				total_us = avg[8], max_total_us = self.maxima[8],
				"Video pipeline summary"
			);
			*self = Self::new(self.enabled);
		}
	}
}

/// Parity shards as a percentage of data shards over a window.
pub(super) fn effective_fec_percentage(data_shards: u64, parity_shards: u64) -> f64 {
	if data_shards == 0 {
		return 0.0;
	}
	(parity_shards as f64 * 1000.0 / data_shards as f64).round() / 10.0
}

/// Runs independently of frame completion, so a stuck encode/send still leaves
/// a process/resource sample. A weak sender cannot keep the packet channel alive.
pub(super) fn spawn_watchdog(
	stop: ShutdownManager<SessionShutdownReason>,
	packets: mpsc::WeakSender<VideoPacketMessage>,
) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(INTERVAL);
		interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
		let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
		let mut previous: Option<(u64, Instant)> = None;
		while let Ok(scheduled) = stop.wrap_cancel(interval.tick()).await {
			let now = Instant::now();
			let runtime_lateness_us = duration_micros_u64(scheduled.elapsed());
			let packet_queue = packets.upgrade().map(|tx| tx.max_capacity() - tx.capacity());
			let cpu_ticks = std::fs::read_to_string("/proc/self/stat")
				.ok()
				.and_then(|stat| process_cpu_ticks(&stat));
			let cpu_percent = cpu_ticks.zip(previous).map(|(ticks, (old, sampled))| {
				ticks.saturating_sub(old) as f64 / ticks_per_second / now.duration_since(sampled).as_secs_f64() * 100.0
			});
			previous = cpu_ticks.map(|ticks| (ticks, now));
			let open_fds = std::fs::read_dir("/proc/self/fd")
				.ok()
				.map(|fds| fds.count().saturating_sub(1));
			let rss_kib = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
				status.lines().find_map(|line| {
					line.strip_prefix("VmRSS:")?
						.split_whitespace()
						.next()?
						.parse::<u64>()
						.ok()
				})
			});
			tracing::info!(
				?cpu_percent,
				?open_fds,
				?rss_kib,
				?packet_queue,
				runtime_lateness_us,
				"Video runtime health"
			);
		}
	});
}

fn process_cpu_ticks(stat: &str) -> Option<u64> {
	// comm may contain spaces and parentheses. Field 3 starts after its final ')'.
	let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
	let user = fields.get(11)?.parse::<u64>().ok()?;
	let system = fields.get(12)?.parse::<u64>().ok()?;
	Some(user.saturating_add(system))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn enabled_stats_resume_accumulation_after_summary_reset() {
		let mut window = TransportWindow::new(true);
		window.started = Instant::now() - INTERVAL;
		window.record(&SendStats::default(), 0);
		assert_eq!(window.frames, 0);
		assert!(window.enabled);
		window.record(&SendStats::default(), 1);
		assert_eq!(window.frames, 1);
		assert_eq!(window.max_queue, 1);
	}

	#[test]
	fn disabled_transport_stats_do_not_accumulate_or_emit() {
		let mut window = TransportWindow::new(false);
		window.started = Instant::now() - INTERVAL;
		let original_start = window.started;
		let stats = SendStats {
			would_block_events: 3,
			fallback_chunks: 2,
			elapsed: Duration::from_millis(1),
			..Default::default()
		};
		for _ in 0..10_000 {
			window.record(&stats, 128);
		}
		assert_eq!(window.frames, 0);
		assert_eq!(window.would_block, 0);
		assert_eq!(window.max_queue, 0);
		// A summary would reset the window's start time.
		assert_eq!(window.started, original_start);
	}

	#[test]
	fn disabled_pipeline_stats_leave_benchmark_samples_unchanged() {
		let mut window = PipelineWindow::new(false);
		window.started = Instant::now() - INTERVAL;
		let original_start = window.started;
		let stats = FrameStats {
			auto_hdr: None,
			frame_number: 1,
			content_time: None,
			channel_wait: Duration::from_micros(1),
			import: Duration::from_micros(2),
			convert: Duration::from_micros(3),
			slot_wait: Duration::ZERO,
			outstanding: 1,
			submit: Duration::from_micros(4),
			consumer_queue: Duration::from_micros(5),
			encode_wait: Duration::from_micros(6),
			packetize: Duration::from_micros(7),
			enqueue: Duration::ZERO,
			send: Duration::from_micros(8),
			total: Duration::from_micros(36),
			encoded_bytes: 100,
			wire_bytes: 120,
			packet_count: 10,
			attempted_packet_count: 10,
			failed_packet_count: 0,
			discarded_packet_count: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_percentage: 0,
			requested_fec_percentage: 0,
			stale_frames_dropped: 2,
			is_key_frame: true,
			source_interval: Duration::ZERO,
			content_age: Duration::ZERO,
			vrr_capture: false,
			capture_origin: Default::default(),
		};
		for _ in 0..10_000 {
			window.record(&stats, 3, 128, Some(3));
		}
		assert_eq!(window.frames, 0);
		assert_eq!(window.stale, 0);
		assert_eq!(window.sums, [0; 9]);
		assert_eq!(window.maxima, [0; 9]);
		assert_eq!(window.started, original_start);
		assert_eq!(stats.encoded_bytes, 100);
		assert_eq!(stats.total, Duration::from_micros(36));
	}

	/// Takes a reading right away from a queue on interface `interface`, or a
	/// failed one, and returns the drops it added.
	fn next_reading(drops: &mut EgressQueueDrops, interface: u32, queue: Option<(&str, u32, u32)>) -> u64 {
		drops.checked = Instant::now().checked_sub(INTERVAL).unwrap();
		drops.poll_from(
			IpAddr::from([192, 0, 2, 1]),
			0,
			|_| Some(("eth0".into(), interface)),
			|asked| {
				assert_eq!(asked, interface);
				let (kind, handle, drops) = queue.ok_or(std::io::ErrorKind::TimedOut)?;
				Ok(Some(RootQdisc {
					kind: kind.into(),
					handle,
					drops,
				}))
			},
		)
	}

	#[test]
	fn a_replaced_queue_starts_counting_again() {
		let mut drops = EgressQueueDrops::new();
		assert_eq!(next_reading(&mut drops, 2, Some(("fq_codel", 0, 10))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("fq_codel", 0, 14))), 4);
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 0x8001_0000, 0))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 0x8001_0000, 3))), 3);
		// The same kind again, with more drops than the one before.
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 0x8002_0000, 50))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 0x8002_0000, 51))), 1);
	}

	#[test]
	fn a_queue_of_queues_may_count_backwards() {
		let mut drops = EgressQueueDrops::new();
		assert_eq!(next_reading(&mut drops, 2, Some(("mq", 0, 900))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("mq", 0, 100))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("mq", 0, 107))), 7);
	}

	#[test]
	fn a_drop_counter_that_passes_32_bits_counts_on() {
		let mut drops = EgressQueueDrops::new();
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 1, u32::MAX - 4))), 0);
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 1, 5))), 10);
	}

	#[test]
	fn an_ipv4_client_of_a_dual_stack_socket_has_a_route() {
		let (_, loopback) = route("127.0.0.1".parse().unwrap()).unwrap();
		let (_, mapped) = route("::ffff:127.0.0.1".parse().unwrap()).unwrap();
		assert_eq!(mapped, loopback);
	}

	#[test]
	fn a_failed_reading_is_tried_again() {
		let mut drops = EgressQueueDrops::new();
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 1, 10))), 0);
		assert_eq!(next_reading(&mut drops, 2, None), 0);
		// The drops meanwhile are not lost.
		assert_eq!(next_reading(&mut drops, 2, Some(("fq", 1, 16))), 6);
		// The route goes through another interface after a failure.
		assert_eq!(next_reading(&mut drops, 2, None), 0);
		assert_eq!(next_reading(&mut drops, 3, Some(("fq", 1, 40))), 0);
		assert_eq!(next_reading(&mut drops, 3, Some(("fq", 1, 42))), 2);
	}

	#[test]
	fn process_cpu_parser_handles_spaces_and_parentheses_in_comm() {
		assert_eq!(
			process_cpu_ticks("1 (a tricky) name) R 0 0 0 0 0 0 0 0 0 0 123 45 0"),
			Some(168)
		);
		assert_eq!(process_cpu_ticks("1 (incomplete) R"), None);
	}
}
