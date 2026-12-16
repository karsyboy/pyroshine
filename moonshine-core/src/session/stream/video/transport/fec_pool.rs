//! The threads that compute a video stream's FEC parity and encryption.

use std::sync::Arc;

/// Most FEC threads the automatic setting uses. At PyroWave 4:4:4 4K120
/// (1.5 Gb/s) on a 16-thread CPU four kept packetization at 120 µs per frame,
/// as fast as eight or sixteen, at half the process CPU time; two took 160 µs
/// and one 254 µs.
const MAX_AUTO_FEC_THREADS: usize = 4;

/// Threads computing FEC parity for `configured` (`[stream.video] fec_threads`)
/// on a host with `host_threads` hardware threads: `0` selects a quarter of
/// them (at least one, at most [`MAX_AUTO_FEC_THREADS`]); an explicit count is
/// kept within the host's threads.
pub(crate) fn fec_threads_for(configured: usize, host_threads: usize) -> usize {
	let host_threads = host_threads.max(1);
	match configured {
		0 => (host_threads / 4).clamp(1, MAX_AUTO_FEC_THREADS),
		threads => threads.min(host_threads),
	}
}

/// The FEC thread pool of one video stream.
///
/// The packetizer splits parity work across blocks or rows. Rayon's global
/// pool woke every CPU for each block, about 19,000 wakeups/s at 4K120
/// on a 16-thread CPU. Those threads competed with the game and lived for the whole process.
/// A small named pool keeps the parallel speedup without that fan-out, and its
/// threads end with the stream. `None` (the pool could not start) computes on
/// the global pool.
pub(crate) fn fec_thread_pool(configured: usize) -> Option<Arc<rayon::ThreadPool>> {
	// Honors CPU affinity and cgroup quotas, unlike a raw core count.
	let host_threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
	let threads = fec_threads_for(configured, host_threads);
	tracing::debug!(threads, host_threads, configured, "Starting the video FEC thread pool");
	rayon::ThreadPoolBuilder::new()
		.num_threads(threads)
		.thread_name(|index| format!("video-fec-{index}"))
		.build()
		.inspect_err(|error| tracing::warn!(%error, "Could not start the FEC thread pool"))
		.ok()
		.map(Arc::new)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fec_threads_scale_with_the_host_and_respect_an_explicit_count() {
		// Automatic: a quarter of the hardware threads, between one and four.
		assert_eq!(fec_threads_for(0, 1), 1);
		assert_eq!(fec_threads_for(0, 4), 1);
		assert_eq!(fec_threads_for(0, 8), 2);
		assert_eq!(fec_threads_for(0, 12), 3);
		assert_eq!(fec_threads_for(0, 16), 4);
		assert_eq!(fec_threads_for(0, 64), 4);
		// Explicit: as configured, but never more than the host has.
		assert_eq!(fec_threads_for(6, 16), 6);
		assert_eq!(fec_threads_for(32, 16), 16);
		assert_eq!(fec_threads_for(2, 0), 1);
	}
}
