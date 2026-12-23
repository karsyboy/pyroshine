use crate::session::stream::video::stats::{ClientTelemetry, FrameStats};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

/// One encoder submission, held until transport release (or any earlier error).
pub(crate) struct NetworkCredit {
	count: Arc<AtomicUsize>,
	wake: Option<Arc<CreditWake>>,
}
impl NetworkCredit {
	#[cfg(test)]
	pub fn new(count: Arc<AtomicUsize>) -> Self {
		Self { count, wake: None }
	}

	/// A credit whose release wakes a producer blocked in [`CreditWake::wait_below`].
	pub fn with_wake(count: Arc<AtomicUsize>, wake: Arc<CreditWake>) -> Self {
		Self {
			count,
			wake: Some(wake),
		}
	}
}
impl Drop for NetworkCredit {
	fn drop(&mut self) {
		self.count.fetch_sub(1, Ordering::Release);
		if let Some(wake) = &self.wake {
			wake.notify();
		}
	}
}

/// Lets the capture/encode thread sleep until a credit is released instead of
/// for a whole frame interval, so capture demand is raised as soon as work
/// completes rather than up to one interval later.
#[derive(Default)]
pub(crate) struct CreditWake {
	lock: std::sync::Mutex<()>,
	released: std::sync::Condvar,
}
impl CreditWake {
	/// Wait until `count < limit` or `timeout` elapses; returns whether a
	/// credit is available. The count is checked under the lock that
	/// [`Self::notify`] takes, so a release between check and wait is not lost.
	pub fn wait_below(&self, count: &AtomicUsize, limit: usize, timeout: std::time::Duration) -> bool {
		let deadline = Instant::now() + timeout;
		let mut guard = self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		while count.load(Ordering::Acquire) >= limit {
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return false;
			}
			guard = self
				.released
				.wait_timeout(guard, remaining)
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.0;
		}
		true
	}

	fn notify(&self) {
		drop(self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
		self.released.notify_all();
	}
}

/// A bound on useful work: frames admitted (captured or replayed) and not yet
/// transport-complete. Each admitted frame takes a [`NetworkCredit`] that its
/// batch holds until the sender completes, fails or discards it; releasing it
/// wakes a producer waiting in [`Self::wait_available`].
pub(crate) struct FrameCredits {
	count: Arc<AtomicUsize>,
	wake: Arc<CreditWake>,
	limit: usize,
}
impl FrameCredits {
	pub fn new(limit: usize) -> Self {
		Self {
			count: Arc::new(AtomicUsize::new(0)),
			wake: Arc::new(CreditWake::default()),
			limit: limit.max(1),
		}
	}

	pub fn outstanding(&self) -> usize {
		self.count.load(Ordering::Acquire)
	}

	pub fn available(&self) -> bool {
		self.outstanding() < self.limit
	}

	/// Wait until a credit is free or `timeout` elapses; returns whether one is.
	pub fn wait_available(&self, timeout: std::time::Duration) -> bool {
		self.wake.wait_below(&self.count, self.limit, timeout)
	}

	/// Take a credit and return it with the number outstanding, itself
	/// included. Callers admit work only while [`Self::available`], and only
	/// one thread takes credits, so the bound holds.
	pub fn take(&self) -> (NetworkCredit, usize) {
		let outstanding = self.count.fetch_add(1, Ordering::AcqRel) + 1;
		debug_assert!(outstanding <= self.limit);
		(
			NetworkCredit::with_wake(self.count.clone(), self.wake.clone()),
			outstanding,
		)
	}
}

use std::time::Instant;

/// Output queue storage, including the batch currently borrowed by the sender.
#[derive(Default)]
pub(crate) struct QueueDepth {
	frames: AtomicUsize,
	bytes: AtomicUsize,
	high_frames: AtomicUsize,
	high_bytes: AtomicUsize,
}

struct QueueStorage {
	depth: Arc<QueueDepth>,
	bytes: usize,
}
impl Drop for QueueStorage {
	fn drop(&mut self) {
		self.depth.frames.fetch_sub(1, Ordering::Relaxed);
		self.depth.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
	}
}

/// UDP kernel submission is not receiver delivery. Attempts count logical
/// datagrams once, excluding readiness retries and GSO fallback duplication.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TransportOutcome {
	pub attempted_datagrams: usize,
	pub attempted_payload_bytes: usize,
	pub submitted_datagrams: usize,
	pub submitted_payload_bytes: usize,
	pub failed_datagrams: usize,
	pub last_error: Option<std::io::ErrorKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionDisposition {
	Submitted,
	Failed,
	Discarded,
	Cancelled,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TransportCompletion {
	pub finished_at: Instant,
	pub send_started_at: Option<Instant>,
	pub outcome: TransportOutcome,
	pub disposition: CompletionDisposition,
	pub discarded_datagrams: usize,
	pub discarded_payload_bytes: usize,
}

/// Maximum recycled frame shard allocations retained by a stream's packetizer.
/// At steady state at most two batches overlap (one sending, one packetizing).
const MAX_POOLED_SHARD_BUFFERS: usize = 2;
/// Skip retaining extreme outlier allocations across frames.
const MAX_POOLED_SHARD_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Recycled backing buffers returned when a [`ShardBatch`] finishes or drops.
pub(crate) type ShardBufferPool = Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

/// A PyroWave batch's transport completion, reported back to the encode
/// thread (live-rate application, slow-send warnings). Statistics travel
/// separately as [`FrameStats`].
pub(in crate::session::stream::video) struct PyroWaveCompletion {
	pub(in crate::session::stream::video) epoch: u64,
	pub(in crate::session::stream::video) frame_number: u32,
	pub(in crate::session::stream::video) rate_generation: Option<u64>,
	pub(in crate::session::stream::video) send: std::time::Duration,
}

/// Inline completion observer carried by [`ShardBatch`] so the video hot path
/// reports transport completion without boxing a closure on every frame.
pub(in crate::session::stream::video) enum BatchObserver {
	PyroWave {
		stats: FrameStats,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		telemetry: Arc<ClientTelemetry>,
		completion_tx: std::sync::mpsc::SyncSender<PyroWaveCompletion>,
		epoch: u64,
		frame_number: u32,
		rate_generation: Option<u64>,
		packet_count: usize,
		packetized: Instant,
		created_at: Instant,
	},
	Conventional {
		stats: FrameStats,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
		telemetry: Arc<ClientTelemetry>,
		idr_tx: tokio::sync::broadcast::Sender<()>,
		packet_count: usize,
		packetized: Instant,
		created_at: Instant,
	},
	#[cfg(test)]
	Callback(Box<dyn FnOnce(TransportCompletion) + Send>),
}

impl BatchObserver {
	fn notify(self, completion: TransportCompletion) {
		match self {
			Self::PyroWave {
				mut stats,
				stats_tx,
				telemetry,
				completion_tx,
				epoch,
				frame_number,
				rate_generation,
				packet_count,
				packetized,
				created_at,
			} => {
				let started = completion.send_started_at.unwrap_or(completion.finished_at);
				stats.enqueue = started.saturating_duration_since(packetized);
				stats.send = completion.finished_at.saturating_duration_since(started);
				stats.total = completion.finished_at.saturating_duration_since(created_at);
				stats.wire_bytes = completion.outcome.submitted_payload_bytes;
				stats.packet_count = completion.outcome.submitted_datagrams;
				stats.attempted_packet_count = completion.outcome.attempted_datagrams;
				stats.failed_packet_count = completion.outcome.failed_datagrams;
				stats.discarded_packet_count =
					packet_count.saturating_sub(stats.packet_count + stats.failed_packet_count);
				let _ = completion_tx.try_send(PyroWaveCompletion {
					epoch,
					frame_number,
					rate_generation,
					send: stats.send,
				});
				if completion.disposition == CompletionDisposition::Submitted {
					telemetry.rates.sent();
				}
				let _ = stats_tx.send(stats);
			},
			Self::Conventional {
				mut stats,
				stats_tx,
				telemetry,
				idr_tx,
				packet_count,
				packetized,
				created_at,
			} => {
				let started = completion.send_started_at.unwrap_or(completion.finished_at);
				stats.enqueue = started.saturating_duration_since(packetized);
				stats.send = completion.finished_at.saturating_duration_since(started);
				stats.total = completion.finished_at.saturating_duration_since(created_at);
				stats.wire_bytes = completion.outcome.submitted_payload_bytes;
				stats.packet_count = completion.outcome.submitted_datagrams;
				stats.attempted_packet_count = completion.outcome.attempted_datagrams;
				stats.failed_packet_count = completion.outcome.failed_datagrams;
				stats.discarded_packet_count =
					packet_count.saturating_sub(stats.packet_count + stats.failed_packet_count);
				if completion.disposition == CompletionDisposition::Failed {
					let _ = idr_tx.send(());
				}
				if completion.disposition == CompletionDisposition::Submitted {
					telemetry.rates.sent();
				}
				let _ = stats_tx.send(stats);
			},
			#[cfg(test)]
			Self::Callback(cb) => cb(completion),
		}
	}
}

/// A batch of equal-sized network shards stored in a single contiguous buffer.
///
/// Replaces `Vec<Vec<u8>>` to avoid one heap allocation per shard
/// (~50–100 per frame). All shards are packed into a single `Vec<u8>`
/// and accessed via `chunks_exact(shard_size)`.
pub(crate) struct ShardBatch {
	/// Keep the initialized tail for reuse. Only the first `frame_len` bytes
	/// belong to this batch and may be sent or counted.
	data: Vec<u8>,
	frame_len: usize,
	/// Optional pool to recycle `data` back into on drop.
	buffer_pool: Option<ShardBufferPool>,
	/// Size of each shard in bytes.
	shard_size: usize,
	/// Transport metadata used for pacing and low-overhead frame diagnostics.
	frame_number: u32,
	encoded_size: usize,
	data_shards: usize,
	parity_shards: usize,
	fec_blocks: usize,
	/// Configured parity percentage, and the one the frame's layout carries
	/// (lower when the negotiated block limit could not fit it).
	requested_fec_percentage: u8,
	fec_percentage: u8,
	/// Capture timestamp used as the origin of frame-aware transport pacing.
	pacing_origin: Option<std::time::Instant>,
	/// Completion signal for tests that wait on one batch.
	send_started_at: Option<Instant>,
	outcome: TransportOutcome,
	disposition: CompletionDisposition,
	release: Option<NetworkCredit>,
	storage: Option<QueueStorage>,
	observer: Option<BatchObserver>,
	send_completion: Option<std::sync::mpsc::SyncSender<TransportCompletion>>,
}

impl ShardBatch {
	/// Create an empty batch (no allocation).
	#[cfg(test)]
	pub fn empty() -> Self {
		Self {
			data: Vec::new(),
			frame_len: 0,
			buffer_pool: None,
			shard_size: 0,
			frame_number: 0,
			encoded_size: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_blocks: 0,
			requested_fec_percentage: 0,
			fec_percentage: 0,
			pacing_origin: None,
			send_completion: None,
			send_started_at: None,
			outcome: TransportOutcome::default(),
			disposition: CompletionDisposition::Cancelled,
			release: None,
			storage: None,
			observer: None,
		}
	}

	/// Raw contiguous buffer for GSO sends.
	pub fn as_bytes(&self) -> &[u8] {
		&self.data[..self.frame_len]
	}

	/// Size of each individual shard.
	pub fn shard_size(&self) -> usize {
		self.shard_size
	}

	/// Number of shards in this batch.
	pub fn shard_count(&self) -> usize {
		self.frame_len.checked_div(self.shard_size).unwrap_or(0)
	}

	pub fn frame_number(&self) -> u32 {
		self.frame_number
	}

	pub fn encoded_size(&self) -> usize {
		self.encoded_size
	}

	pub fn data_shards(&self) -> usize {
		self.data_shards
	}

	pub fn parity_shards(&self) -> usize {
		self.parity_shards
	}

	pub fn fec_blocks(&self) -> usize {
		self.fec_blocks
	}

	pub fn requested_fec_percentage(&self) -> u8 {
		self.requested_fec_percentage
	}

	pub fn fec_percentage(&self) -> u8 {
		self.fec_percentage
	}

	pub fn set_fec_percentages(&mut self, requested: u8, effective: u8) {
		self.requested_fec_percentage = requested;
		self.fec_percentage = effective;
	}

	pub fn pacing_origin(&self) -> Option<std::time::Instant> {
		self.pacing_origin
	}

	pub fn set_pacing_origin(&mut self, origin: std::time::Instant) {
		self.pacing_origin = Some(origin);
	}

	pub fn set_buffer_pool(&mut self, pool: ShardBufferPool) {
		self.buffer_pool = Some(pool);
	}

	pub fn set_frame_metadata(
		&mut self,
		frame_number: u32,
		encoded_size: usize,
		data_shards: usize,
		parity_shards: usize,
		fec_blocks: usize,
	) {
		self.frame_number = frame_number;
		self.encoded_size = encoded_size;
		self.data_shards = data_shards;
		self.parity_shards = parity_shards;
		self.fec_blocks = fec_blocks;
	}

	#[cfg(test)]
	pub fn set_send_completion(&mut self, completion: std::sync::mpsc::SyncSender<TransportCompletion>) {
		debug_assert!(self.send_completion.is_none());
		self.send_completion = Some(completion);
	}

	pub fn track_queue(&mut self, depth: Arc<QueueDepth>) {
		let bytes = self.frame_len;
		let frames = depth.frames.fetch_add(1, Ordering::Relaxed) + 1;
		let total = depth.bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
		depth.high_frames.fetch_max(frames, Ordering::Relaxed);
		depth.high_bytes.fetch_max(total, Ordering::Relaxed);
		self.storage = Some(QueueStorage { depth, bytes });
	}

	pub fn hold_until_release(&mut self, credit: NetworkCredit) {
		self.release = Some(credit);
	}

	pub(in crate::session::stream::video) fn set_observer(&mut self, observer: BatchObserver) {
		self.observer = Some(observer);
	}

	#[cfg(test)]
	pub fn observe_completion(&mut self, observer: impl FnOnce(TransportCompletion) + Send + 'static) {
		self.observer = Some(BatchObserver::Callback(Box::new(observer)));
	}

	pub fn mark_send_started(&mut self) {
		self.send_started_at = Some(Instant::now());
	}

	pub fn transport_parts(&mut self) -> (&[u8], &mut TransportOutcome) {
		(&self.data[..self.frame_len], &mut self.outcome)
	}

	pub fn finish(&mut self, disposition: CompletionDisposition) -> TransportCompletion {
		self.disposition = disposition;
		if let Some(storage) = &self.storage {
			tracing::trace!(
				queue_frames = storage.depth.frames.load(Ordering::Relaxed),
				queue_bytes = storage.depth.bytes.load(Ordering::Relaxed),
				queue_high_frames = storage.depth.high_frames.load(Ordering::Relaxed),
				queue_high_bytes = storage.depth.high_bytes.load(Ordering::Relaxed),
				"Video queue storage"
			);
		}
		if self.send_completion.is_some() || self.observer.is_some() || self.release.is_some() {
			tracing::trace!(
				frame_number = self.frame_number,
				?disposition,
				attempted_datagrams = self.outcome.attempted_datagrams,
				attempted_payload_bytes = self.outcome.attempted_payload_bytes,
				submitted_datagrams = self.outcome.submitted_datagrams,
				submitted_payload_bytes = self.outcome.submitted_payload_bytes,
				failed_datagrams = self.outcome.failed_datagrams,
				discarded_datagrams = self
					.shard_count()
					.saturating_sub(self.outcome.submitted_datagrams + self.outcome.failed_datagrams),
				resource_release = true,
				"Video batch completion"
			);
		}
		let completion = TransportCompletion {
			finished_at: Instant::now(),
			send_started_at: self.send_started_at,
			outcome: self.outcome,
			disposition,
			discarded_datagrams: self
				.shard_count()
				.saturating_sub(self.outcome.submitted_datagrams + self.outcome.failed_datagrams),
			discarded_payload_bytes: self
				.frame_len
				.saturating_sub(self.outcome.submitted_payload_bytes + self.outcome.failed_datagrams * self.shard_size),
		};
		self.storage.take();
		self.release.take();
		if let Some(signal) = self.send_completion.take() {
			let _ = signal.try_send(completion);
		}
		if let Some(observer) = self.observer.take() {
			observer.notify(completion);
		}
		completion
	}

	pub fn notify_sent(&mut self) {
		self.finish(if self.outcome.failed_datagrams == 0 {
			CompletionDisposition::Submitted
		} else {
			CompletionDisposition::Failed
		});
	}
}

impl Drop for ShardBatch {
	fn drop(&mut self) {
		self.finish(self.disposition);
		if let Some(pool) = self.buffer_pool.take() {
			let data = std::mem::take(&mut self.data);
			if data.capacity() > 0
				&& data.capacity() <= MAX_POOLED_SHARD_BUFFER_BYTES
				&& let Ok(mut guard) = pool.lock()
				&& guard.len() < MAX_POOLED_SHARD_BUFFERS
			{
				guard.push(data);
			}
		}
	}
}

/// A mutable view of equal-sized shards backed by a contiguous buffer.
///
/// Used during packetization to build data shards and run FEC encoding.
/// Can be converted into a `ShardBatch` when done.
///
/// Each shard slot in the buffer has the layout:
///   `[prefix (prefix_size bytes)] [data (data_size bytes)]`
///
/// The prefix region is reserved for per-shard metadata (e.g. encryption
/// headers) and is **not** included in FEC encoding.
pub(crate) struct ShardBuf {
	data: Vec<u8>,
	frame_len: usize,
	block_start: usize,
	/// Total bytes per shard slot (prefix_size + data_size).
	stride: usize,
	/// Bytes reserved before each shard for per-shard metadata.
	prefix_size: usize,
	/// Bytes of actual shard data (RTP + padding + NvVideoPacket + payload).
	data_size: usize,
	shard_count: usize,
}

const PARALLEL_PARITY_BYTES: usize = 1_000_000;

enum RowSchedule<'a> {
	Serial,
	Parallel(Option<&'a rayon::ThreadPool>),
}

impl ShardBuf {
	/// Allocate a zeroed buffer for `shard_count` shards of `data_size` bytes
	/// each, with `prefix_size` bytes reserved before each shard.
	pub fn new(shard_count: usize, data_size: usize, prefix_size: usize) -> Self {
		let stride = prefix_size + data_size;
		Self {
			data: vec![0u8; shard_count * stride],
			frame_len: shard_count * stride,
			block_start: 0,
			stride,
			prefix_size,
			data_size,
			shard_count,
		}
	}

	/// Reuse a zeroed backing buffer from `pool` when available, avoiding
	/// repeated large `mmap`/zero-fault cycles across frames.
	#[cfg(test)]
	pub fn from_pool(shard_count: usize, data_size: usize, prefix_size: usize, pool: &ShardBufferPool) -> Self {
		let stride = prefix_size + data_size;
		let needed = shard_count * stride;
		let mut data = pool.lock().ok().and_then(|mut guard| guard.pop()).unwrap_or_default();
		data.clear();
		data.resize(needed, 0);
		Self {
			data,
			frame_len: needed,
			block_start: 0,
			stride,
			prefix_size,
			data_size,
			shard_count,
		}
	}

	/// Reuse a pooled backing buffer without re-zeroing every byte.
	///
	/// The caller must overwrite every byte of every shard and prefix before
	/// exposing the resulting [`ShardBatch`], including header padding and
	/// trailing bytes on undersized shards.
	pub fn from_pool_unzeroed(
		shard_count: usize,
		data_size: usize,
		prefix_size: usize,
		pool: &ShardBufferPool,
	) -> Self {
		let stride = prefix_size + data_size;
		let needed = shard_count * stride;
		// An outlier cannot return to the pool. Leave the reusable buffers
		// there for the next frame instead of growing and discarding one.
		if needed > MAX_POOLED_SHARD_BUFFER_BYTES {
			return Self::new(shard_count, data_size, prefix_size);
		}
		let mut data = pool.lock().ok().and_then(|mut guard| guard.pop()).unwrap_or_default();
		if needed > data.capacity() {
			// Vec's default doubling can cross the pool limit even when the
			// frame fits. Allow modest headroom for varying frame sizes.
			let capacity = (data.capacity() + data.capacity() / 4).clamp(needed, MAX_POOLED_SHARD_BUFFER_BYTES);
			data.reserve_exact(capacity - data.len());
		}
		if data.len() < needed {
			data.resize(needed, 0);
		}
		Self {
			data,
			frame_len: needed,
			block_start: 0,
			stride,
			prefix_size,
			data_size,
			shard_count,
		}
	}

	/// Raw backing slice, per-shard stride, and prefix offset for single-pass
	/// payload population without per-block index recomputation.
	#[inline]
	pub(crate) fn raw_parts_mut(&mut self) -> (&mut [u8], usize, usize) {
		(&mut self.data[..self.frame_len], self.stride, self.prefix_size)
	}

	/// Select one FEC block within the owned frame allocation. No bytes move.
	pub fn select_block(&mut self, start: usize, count: usize) {
		assert!((start + count) * self.stride <= self.frame_len);
		self.block_start = start;
		self.shard_count = count;
	}

	/// Returns a mutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard_mut(&mut self, index: usize) -> &mut [u8] {
		debug_assert!(index < self.shard_count);
		let start = (self.block_start + index) * self.stride + self.prefix_size;
		&mut self.data[start..start + self.data_size]
	}

	/// Returns a mutable reference to the prefix portion of the shard.
	#[cfg(test)]
	pub fn prefix_mut(&mut self, index: usize) -> &mut [u8] {
		debug_assert!(index < self.shard_count);
		let start = (self.block_start + index) * self.stride;
		&mut self.data[start..start + self.prefix_size]
	}

	/// All blocks except the last have the same layout. When the blocks
	/// divide evenly among workers, join the pool just once per frame.
	/// A minimum parity request can round up differently in the last block,
	/// so check that it fits the chunk before splitting the frame.
	pub(in crate::session::stream::video) fn encode_frame_parity(
		&mut self,
		blocks: &[super::packetizer::FecBlock],
		pool: Option<&rayon::ThreadPool>,
	) {
		use rayon::prelude::*;

		let first = blocks[0];
		let stride = self.stride;
		let prefix = self.prefix_size;
		let frame = &mut self.data[..self.frame_len];
		if let Some(pool) = pool
			&& blocks.len() > 1
			&& blocks.len().is_multiple_of(pool.current_num_threads())
			&& first.parity * first.data * self.data_size > PARALLEL_PARITY_BYTES
			&& blocks[blocks.len() - 1].shard_count() <= first.shard_count()
		{
			pool.install(|| {
				frame
					.par_chunks_mut(first.shard_count() * stride)
					.zip_eq(blocks)
					.for_each(|(bytes, block)| {
						Self::encode_block(bytes, stride, prefix, block.data, RowSchedule::Serial);
					});
			});
			return;
		}
		let mut remaining = frame;
		for block in blocks {
			let (bytes, rest) = remaining.split_at_mut(block.shard_count() * stride);
			if block.parity > 0 {
				Self::encode_block(bytes, stride, prefix, block.data, RowSchedule::Parallel(pool));
			}
			remaining = rest;
		}
	}

	/// Compute Moonlight's Cauchy parity rows directly in the selected block.
	/// Data rows are the identity, so the sender needs no per-layout matrix.
	fn encode_block(block: &mut [u8], stride: usize, prefix: usize, data_shards: usize, schedule: RowSchedule<'_>) {
		use fec_rs::galois;
		use rayon::prelude::*;
		use std::sync::LazyLock;

		static INVERSE: LazyLock<[u8; 256]> =
			LazyLock::new(|| std::array::from_fn(|i| if i == 0 { 0 } else { galois::div(1, i as u8) }));

		let shard_count = block.len() / stride;
		debug_assert!(data_shards > 0 && data_shards < shard_count);
		debug_assert!(shard_count <= super::packetizer::MAX_SHARDS);
		let data_size = stride - prefix;
		let (data, parity) = block.split_at_mut(data_shards * stride);
		let rows = shard_count - data_shards;
		let inverse = &*INVERSE;

		#[cfg(target_arch = "x86_64")]
		let use_avx512 = is_x86_feature_detected!("avx512f")
			&& is_x86_feature_detected!("avx512bw")
			&& is_x86_feature_detected!("gfni");
		#[cfg(not(target_arch = "x86_64"))]
		let use_avx512 = false;

		if use_avx512 {
			#[cfg(target_arch = "x86_64")]
			{
				let group_rows = 4;
				let group_size = group_rows * stride;
				let group = |(index, slots): (usize, &mut [u8])| {
					let row = index * group_rows;
					// SAFETY: `use_avx512` checked AVX-512F, AVX-512BW, and GFNI above.
					unsafe {
						match slots.len() / stride {
							4 => parity_group::<4>(data, slots, stride, prefix, rows, row, inverse),
							3 => parity_group::<3>(data, slots, stride, prefix, rows, row, inverse),
							2 => parity_group::<2>(data, slots, stride, prefix, rows, row, inverse),
							_ => parity_group::<1>(data, slots, stride, prefix, rows, row, inverse),
						}
					}
				};
				if let RowSchedule::Parallel(pool) = schedule
					&& rows > group_rows
					&& rows * data_shards * data_size > PARALLEL_PARITY_BYTES
				{
					let mut parallel = || parity.par_chunks_mut(group_size).enumerate().for_each(group);
					match pool {
						Some(pool) => pool.install(parallel),
						None => parallel(),
					}
				} else {
					parity.chunks_mut(group_size).enumerate().for_each(group);
				}
			}
			return;
		}

		let (first, rest) = data.split_at(stride);
		let (mul, mul_xor) = galois::detect_mul_slice();
		let encode = |(row, slot): (usize, &mut [u8])| {
			let output = &mut slot[prefix..];
			// fec-rs uses 1 / ((rows + column) XOR row) in GF(256). The
			// operands are disjoint, so the denominator cannot be zero.
			// Only the first column can differ from row by just the low bit.
			let coefficient = inverse[rows ^ row];
			if coefficient == 1 {
				output.copy_from_slice(&first[prefix..]);
			} else {
				mul(coefficient, &first[prefix..], output);
			}
			for (column, input) in (rows + 1..).zip(rest.chunks_exact(stride)) {
				mul_xor(inverse[column ^ row], &input[prefix..], output);
			}
		};
		if let RowSchedule::Parallel(pool) = schedule
			&& rows > 1
			&& rows * data_shards * data_size > PARALLEL_PARITY_BYTES
		{
			let mut parallel = || parity.par_chunks_mut(stride).enumerate().for_each(encode);
			match pool {
				Some(pool) => pool.install(parallel),
				None => parallel(),
			}
		} else {
			parity.chunks_mut(stride).enumerate().for_each(encode);
		}
	}

	/// Convert into a ShardBatch for sending over the channel.
	///
	/// The batch shard size equals the full stride (prefix + data) so that
	/// both regions are transmitted in a single UDP send.
	pub fn into_batch(self) -> ShardBatch {
		ShardBatch {
			data: self.data,
			frame_len: self.frame_len,
			buffer_pool: None,
			shard_size: self.stride,
			frame_number: 0,
			encoded_size: 0,
			data_shards: 0,
			parity_shards: 0,
			fec_blocks: 0,
			requested_fec_percentage: 0,
			fec_percentage: 0,
			pacing_origin: None,
			send_completion: None,
			send_started_at: None,
			outcome: TransportOutcome::default(),
			disposition: CompletionDisposition::Cancelled,
			release: None,
			storage: None,
			observer: None,
		}
	}
}

/// Up to four independent Cauchy rows share the same input loads. Precomputes
/// the GFNI affine matrices once per block, accumulates 256 bytes per row in
/// registers (16 accumulator ZMMs at `N = 4`, fitting comfortably in 32 AVX-512
/// registers with zero spills), and finishes any `< 256`-byte remainder with
/// 128-byte, 64-byte, and AVX-512BW masked loads/stores.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,gfni")]
unsafe fn parity_group<const N: usize>(
	data: &[u8],
	output: &mut [u8],
	stride: usize,
	prefix: usize,
	rows: usize,
	first_row: usize,
	inverse: &[u8; 256],
) {
	use fec_rs::galois::GFNI_TABLE;
	use std::arch::x86_64::*;

	let data_shards = data.len() / stride;
	debug_assert!(rows + data_shards <= 256);
	let mut matrices = [[0i64; N]; 256];
	for (d, row_mats) in matrices[..data_shards].iter_mut().enumerate() {
		let column = rows + d;
		for (i, slot) in row_mats.iter_mut().enumerate() {
			let coefficient = inverse[(column ^ (first_row + i)) & 0xff];
			*slot = GFNI_TABLE[coefficient as usize] as i64;
		}
	}
	let shard_mats = &matrices[..data_shards];

	let data_size = stride - prefix;
	let full_256_end = prefix + (data_size & !255);

	for offset in (prefix..full_256_end).step_by(256) {
		let mut acc = [[_mm512_setzero_si512(); 4]; N];
		for (row_mats, shard) in shard_mats.iter().zip(data.chunks_exact(stride)) {
			let chunk = &shard[offset..offset + 256];
			// SAFETY: the checked slice covers all four unaligned 64-byte loads.
			let (v0, v1, v2, v3) = unsafe {
				let p = chunk.as_ptr();
				(
					_mm512_loadu_si512(p.cast()),
					_mm512_loadu_si512(p.add(64).cast()),
					_mm512_loadu_si512(p.add(128).cast()),
					_mm512_loadu_si512(p.add(192).cast()),
				)
			};
			for (i, quad) in acc.iter_mut().enumerate() {
				let matrix = _mm512_set1_epi64(row_mats[i]);
				quad[0] = _mm512_xor_si512(quad[0], _mm512_gf2p8affine_epi64_epi8::<0>(v0, matrix));
				quad[1] = _mm512_xor_si512(quad[1], _mm512_gf2p8affine_epi64_epi8::<0>(v1, matrix));
				quad[2] = _mm512_xor_si512(quad[2], _mm512_gf2p8affine_epi64_epi8::<0>(v2, matrix));
				quad[3] = _mm512_xor_si512(quad[3], _mm512_gf2p8affine_epi64_epi8::<0>(v3, matrix));
			}
		}
		for (shard, [v0, v1, v2, v3]) in output.chunks_exact_mut(stride).zip(acc) {
			let chunk = &mut shard[offset..offset + 256];
			// SAFETY: the four unaligned stores cover this exclusive slice.
			unsafe {
				let p = chunk.as_mut_ptr();
				_mm512_storeu_si512(p.cast(), v0);
				_mm512_storeu_si512(p.add(64).cast(), v1);
				_mm512_storeu_si512(p.add(128).cast(), v2);
				_mm512_storeu_si512(p.add(192).cast(), v3);
			}
		}
	}

	let mut tail_offset = full_256_end;
	if stride - tail_offset >= 128 {
		let mut acc = [[_mm512_setzero_si512(); 2]; N];
		for (row_mats, shard) in shard_mats.iter().zip(data.chunks_exact(stride)) {
			let chunk = &shard[tail_offset..tail_offset + 128];
			// SAFETY: the checked slice covers both unaligned 64-byte loads.
			let (lo, hi) = unsafe {
				(
					_mm512_loadu_si512(chunk.as_ptr().cast()),
					_mm512_loadu_si512(chunk.as_ptr().add(64).cast()),
				)
			};
			for (i, pair) in acc.iter_mut().enumerate() {
				let matrix = _mm512_set1_epi64(row_mats[i]);
				pair[0] = _mm512_xor_si512(pair[0], _mm512_gf2p8affine_epi64_epi8::<0>(lo, matrix));
				pair[1] = _mm512_xor_si512(pair[1], _mm512_gf2p8affine_epi64_epi8::<0>(hi, matrix));
			}
		}
		for (shard, [lo, hi]) in output.chunks_exact_mut(stride).zip(acc) {
			let chunk = &mut shard[tail_offset..tail_offset + 128];
			// SAFETY: the two unaligned stores cover this exclusive slice.
			unsafe {
				_mm512_storeu_si512(chunk.as_mut_ptr().cast(), lo);
				_mm512_storeu_si512(chunk.as_mut_ptr().add(64).cast(), hi);
			}
		}
		tail_offset += 128;
	}

	let rem = stride - tail_offset;
	if rem >= 64 {
		let hi_rem = rem - 64;
		if hi_rem == 0 {
			let mut acc = [_mm512_setzero_si512(); N];
			for (row_mats, shard) in shard_mats.iter().zip(data.chunks_exact(stride)) {
				let chunk = &shard[tail_offset..stride];
				// SAFETY: `rem == 64`, so `chunk` covers the full 64-byte load.
				let lo = unsafe { _mm512_loadu_si512(chunk.as_ptr().cast()) };
				for (i, dst) in acc.iter_mut().enumerate() {
					let matrix = _mm512_set1_epi64(row_mats[i]);
					*dst = _mm512_xor_si512(*dst, _mm512_gf2p8affine_epi64_epi8::<0>(lo, matrix));
				}
			}
			for (shard, lo) in output.chunks_exact_mut(stride).zip(acc) {
				let chunk = &mut shard[tail_offset..stride];
				// SAFETY: `rem == 64`, so `chunk` covers the full 64-byte store.
				unsafe { _mm512_storeu_si512(chunk.as_mut_ptr().cast(), lo) };
			}
		} else {
			let hi_mask = (1u64 << hi_rem) - 1;
			let mut acc = [[_mm512_setzero_si512(); 2]; N];
			for (row_mats, shard) in shard_mats.iter().zip(data.chunks_exact(stride)) {
				let chunk = &shard[tail_offset..stride];
				// SAFETY: `chunk` has `64 + hi_rem` valid bytes; `hi_mask` restricts
				// the second masked load strictly to the remaining `hi_rem` bytes.
				let (lo, hi) = unsafe {
					(
						_mm512_loadu_si512(chunk.as_ptr().cast()),
						_mm512_maskz_loadu_epi8(hi_mask, chunk.as_ptr().add(64).cast()),
					)
				};
				for (i, pair) in acc.iter_mut().enumerate() {
					let matrix = _mm512_set1_epi64(row_mats[i]);
					pair[0] = _mm512_xor_si512(pair[0], _mm512_gf2p8affine_epi64_epi8::<0>(lo, matrix));
					pair[1] = _mm512_xor_si512(pair[1], _mm512_gf2p8affine_epi64_epi8::<0>(hi, matrix));
				}
			}
			for (shard, [lo, hi]) in output.chunks_exact_mut(stride).zip(acc) {
				let chunk = &mut shard[tail_offset..stride];
				// SAFETY: `chunk` has `64 + hi_rem` valid bytes; `hi_mask` prevents
				// any writes beyond `chunk.len()`.
				unsafe {
					_mm512_storeu_si512(chunk.as_mut_ptr().cast(), lo);
					_mm512_mask_storeu_epi8(chunk.as_mut_ptr().add(64).cast(), hi_mask, hi);
				}
			}
		}
	} else if rem > 0 {
		let mask = (1u64 << rem) - 1;
		let mut acc = [_mm512_setzero_si512(); N];
		for (row_mats, shard) in shard_mats.iter().zip(data.chunks_exact(stride)) {
			let chunk = &shard[tail_offset..stride];
			// SAFETY: `mask` enables only the `rem` (`1..64`) valid bytes in `chunk`.
			let lo = unsafe { _mm512_maskz_loadu_epi8(mask, chunk.as_ptr().cast()) };
			for (i, dst) in acc.iter_mut().enumerate() {
				let matrix = _mm512_set1_epi64(row_mats[i]);
				*dst = _mm512_xor_si512(*dst, _mm512_gf2p8affine_epi64_epi8::<0>(lo, matrix));
			}
		}
		for (shard, lo) in output.chunks_exact_mut(stride).zip(acc) {
			let chunk = &mut shard[tail_offset..stride];
			// SAFETY: `mask` restricts writes strictly to the `rem` valid bytes in `chunk`.
			unsafe { _mm512_mask_storeu_epi8(chunk.as_mut_ptr().cast(), mask, lo) };
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn release_is_once_even_when_notifications_cannot_be_delivered() {
		for disposition in [
			CompletionDisposition::Submitted,
			CompletionDisposition::Failed,
			CompletionDisposition::Discarded,
			CompletionDisposition::Cancelled,
		] {
			let counter = Arc::new(AtomicUsize::new(1));
			let queue = Arc::new(QueueDepth::default());
			let mut batch = ShardBuf::new(2, 64, 0).into_batch();
			batch.hold_until_release(NetworkCredit::new(counter.clone()));
			batch.track_queue(queue.clone());
			let (tx, rx) = std::sync::mpsc::sync_channel(0);
			batch.set_send_completion(tx);
			drop(rx); // completion must release resources without a waiting receiver.
			batch.finish(disposition);
			assert_eq!(counter.load(Ordering::Relaxed), 0);
			assert_eq!(queue.bytes.load(Ordering::Relaxed), 0);
			assert_eq!(queue.high_bytes.load(Ordering::Relaxed), 128);
			drop(batch);
			assert_eq!(counter.load(Ordering::Relaxed), 0);
		}
	}

	#[test]
	fn parity_matches_fec_rs_and_preserves_prefixes_and_adjacent_blocks() {
		let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
		for (data, parity, size) in [
			(1, 1, 33),
			(1, 4, 128),
			(5, 2, 1),
			(5, 2, 64),
			(5, 2, 96),
			(5, 2, 127),
			(5, 5, 256),
			(23, 6, 128),
			(175, 35, 1408),
			(176, 2, 1376),
			(176, 2, 1408),
			(176, 3, 1376),
			(176, 36, 1392),
			(251, 4, 1408),
			(2, 3, 65),
			(1, 254, 31),
			(254, 1, 32),
			(100, 10, 1000),
			(100, 10, 1001),
			(176, 36, 1408),
			(212, 43, 1408),
		] {
			let count = data + parity;
			let mut expected: Vec<Vec<u8>> = (0..count)
				.map(|i| (0..size).map(|j| (i * 37 + j * 13 + (i ^ j) / 7) as u8).collect())
				.collect();
			fec_rs::ReedSolomon::new(data, parity)
				.unwrap()
				.encode(&mut expected)
				.unwrap();
			for prefix in [0, super::super::packetizer::ENC_PREFIX_SIZE] {
				let mut buf = ShardBuf::new(count + 2, size, prefix);
				buf.data.fill(0xbd);
				buf.select_block(1, count);
				for (index, input) in expected.iter().take(data).enumerate() {
					buf.shard_mut(index).copy_from_slice(input);
				}
				let stride = buf.stride;
				ShardBuf::encode_block(
					&mut buf.data[stride..(count + 1) * stride],
					stride,
					prefix,
					data,
					RowSchedule::Parallel(Some(&pool)),
				);
				for (index, shard) in expected.iter().enumerate() {
					assert_eq!(buf.shard_mut(index), shard);
					assert!(buf.prefix_mut(index).iter().all(|&b| b == 0xbd));
				}
				assert!(buf.data[..buf.stride].iter().all(|&b| b == 0xbd));
				assert!(buf.data[(count + 1) * buf.stride..].iter().all(|&b| b == 0xbd));
			}
		}
	}

	#[test]
	fn block_views_share_one_zeroed_frame_allocation() {
		let mut buffer = ShardBuf::new(7, 16, 4);
		let ptr = buffer.data.as_ptr();
		buffer.select_block(0, 3);
		buffer.shard_mut(1).fill(0xaa);
		buffer.select_block(3, 4);
		assert!(buffer.shard_mut(0).iter().all(|b| *b == 0));
		buffer.shard_mut(0).fill(0xbb);
		let batch = buffer.into_batch();
		assert_eq!(batch.as_bytes().as_ptr(), ptr);
		assert_eq!(batch.shard_count(), 7);
		assert!(batch.as_bytes().as_chunks::<20>().0.iter().all(|s| s[..4] == [0; 4]));
	}

	#[test]
	fn send_completion_is_signalled_once() {
		let mut batch = ShardBatch::empty();
		let (tx, rx) = std::sync::mpsc::sync_channel(1);
		batch.set_send_completion(tx);
		batch.notify_sent();
		assert!(rx.try_recv().is_ok());
		batch.notify_sent();
	}

	#[test]
	fn credit_release_wakes_a_waiting_producer() {
		use std::time::Duration;
		let counter = Arc::new(AtomicUsize::new(2));
		let wake = Arc::new(CreditWake::default());
		// Exhausted and nothing released: the wait reports no credit.
		assert!(!wake.wait_below(&counter, 2, Duration::from_millis(5)));

		let mut batch = ShardBuf::new(1, 64, 0).into_batch();
		batch.hold_until_release(NetworkCredit::with_wake(counter.clone(), wake.clone()));
		let sender = std::thread::spawn(move || {
			std::thread::sleep(Duration::from_millis(20));
			batch.finish(CompletionDisposition::Submitted);
		});
		let started = Instant::now();
		// Far longer than the release delay: returning early proves the wakeup.
		assert!(wake.wait_below(&counter, 2, Duration::from_secs(10)));
		assert!(started.elapsed() < Duration::from_secs(5));
		assert_eq!(counter.load(Ordering::Relaxed), 1);
		sender.join().unwrap();
	}

	#[test]
	fn smaller_frames_expose_only_current_shards_and_preserve_initialized_storage() {
		let pool: ShardBufferPool = Arc::default();
		pool.lock().unwrap().push(vec![0xaa; 1024]);
		let mut small = ShardBuf::from_pool_unzeroed(3, 96, 32, &pool).into_batch();
		small.set_buffer_pool(pool.clone());
		small.data[..small.frame_len].fill(0x55);
		assert_eq!(small.shard_count(), 3);
		assert_eq!(small.as_bytes(), &[0x55; 384]);
		assert_eq!(small.transport_parts().0, &[0x55; 384]);
		let queue = Arc::new(QueueDepth::default());
		small.track_queue(queue.clone());
		assert_eq!(queue.bytes.load(Ordering::Relaxed), 384);
		let completion = small.finish(CompletionDisposition::Discarded);
		assert_eq!(completion.discarded_datagrams, 3);
		assert_eq!(completion.discarded_payload_bytes, 384);
		drop(small);

		// A larger frame can overwrite the tail without first zeroing it.
		let mut large = ShardBuf::from_pool_unzeroed(8, 96, 32, &pool);
		assert_eq!(large.shard_mut(7), &[0xaa; 96]);
	}

	#[test]
	fn growing_large_frames_and_outliers_do_not_evict_reusable_storage() {
		let pool: ShardBufferPool = Arc::default();
		let kib = 1024;
		pool.lock().unwrap().push(vec![0; 3072 * kib]);
		let mut grown = ShardBuf::from_pool_unzeroed(3073, kib, 0, &pool).into_batch();
		grown.set_buffer_pool(pool.clone());
		let ptr = grown.as_bytes().as_ptr();
		drop(grown);
		assert_eq!(pool.lock().unwrap().len(), 1);
		let outlier = ShardBuf::from_pool_unzeroed(4097, kib, 0, &pool).into_batch();
		assert_eq!(outlier.shard_count(), 4097);
		assert_eq!(pool.lock().unwrap()[0].as_ptr(), ptr);
	}

	#[test]
	fn shard_buffer_pool_recycles_dropped_allocations() {
		let pool: ShardBufferPool = Arc::default();
		let batch = ShardBuf::from_pool(8, 256, 32, &pool).into_batch();
		let original_ptr = batch.as_bytes().as_ptr();
		let mut batch = batch;
		batch.set_buffer_pool(pool.clone());
		// Mutate payload bytes before drop to verify pooled reuse zeroes cleanly.
		batch.data[..batch.frame_len].fill(0x5a);
		drop(batch);
		assert_eq!(pool.lock().unwrap().len(), 1);

		let reused = ShardBuf::from_pool(8, 256, 32, &pool);
		assert_eq!(reused.data.as_ptr(), original_ptr);
		assert!(reused.data.iter().all(|&b| b == 0));
	}
}
