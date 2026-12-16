//! Useful-work credits: how many frames may be in the pipeline at once.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Useful-work credits of the conventional pipeline: frames submitted to the
/// encoder and not yet transport-complete.
///
/// This is the pipeline's backpressure policy, chosen for low latency: rather
/// than block the encoding thread and let already-captured frames queue up
/// (growing end-to-end latency), capture demand is withheld while every credit
/// is held, so a frame is never captured just to wait. Withholding *before*
/// encoding keeps the encoded P-frame chain valid — a skipped frame never
/// enters the encoder's reference state, unlike discarding an already-encoded
/// packet, which would break decoding until the next IDR.
///
/// Two credits let one frame encode while the previous one is read back,
/// packetized and sent. A third adds no throughput when the encoder or the
/// link is the bottleneck: its capture only waits for a Pixelforge input slot,
/// behind the previous encode, or behind the previous frame's socket send,
/// and ages there (about one service time per frame). Measured on RTX 3080 and
/// RX 9070 hosts, two credits cut p50 frame age by 35–43% under encoder or link
/// saturation, cost at most 3% of the saturated frame rate, and matched three
/// everywhere else. This depends on the prompt wakeup in
/// [`crate::session::stream::video::transport::shard_batch::CreditWake`]: without it, re-admission lags a release
/// by up to an interval and two credits lose a quarter of saturated throughput.
pub(super) const DEFAULT_FRAMES_IN_FLIGHT: usize = 2;

/// Upper bound for the diagnostic override: it also bounds network output
/// storage (see `PIPELINE_OPTIMIZATION.md`).
pub(super) const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Diagnostic override of [`DEFAULT_FRAMES_IN_FLIGHT`] (1..=3) for A/B
/// measurement on other hardware; not a user setting.
const FRAMES_IN_FLIGHT_ENV: &str = "MOONSHINE_CONVENTIONAL_FRAMES_IN_FLIGHT";

/// Input slots of the native (VA-API, NVENC) encoders. A slot is held from
/// conversion until its bitstream is read back, all inside one credit, and
/// slots are used in order, so the slot a newly admitted frame converts into
/// is always free: a slot beyond the credit bound was never used (12 MiB of
/// NV12 to 50 MiB of 10-bit 4:4:4 at 4K).
pub(super) fn conventional_input_slots() -> usize {
	conventional_credit_limit()
}

/// Useful-work credits of the PyroWave pipeline: frames captured (or replayed)
/// and not yet transport-complete.
///
/// PyroWave encodes and reads a frame back synchronously, so the encode thread
/// holds no GPU work beyond the frame it is encoding; what the second credit
/// buys is overlap with the paced send. A full-budget frame is paced over its
/// whole bitrate window, about one capture interval, so with a single credit
/// its completion raced the next refresh tick: a completion just after the
/// tick lost the slot (see `PIPELINE_OPTIMIZATION.md`), and the stream fell
/// toward half rate. With two credits the next frame is captured on its tick
/// and encoded while the previous one is still being paced out, and is sent
/// right after it. A third would only queue a frame behind a link that is
/// already behind.
const DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT: usize = 2;

/// Diagnostic override of [`DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT`] (1..=3); `1`
/// restores fully serialized capture, encode and send for A/B measurement.
const PYROWAVE_FRAMES_IN_FLIGHT_ENV: &str = "MOONSHINE_PYROWAVE_FRAMES_IN_FLIGHT";

pub(super) fn conventional_credit_limit() -> usize {
	credit_limit(FRAMES_IN_FLIGHT_ENV, DEFAULT_FRAMES_IN_FLIGHT)
}

pub(super) fn pyrowave_credit_limit() -> usize {
	credit_limit(PYROWAVE_FRAMES_IN_FLIGHT_ENV, DEFAULT_PYROWAVE_FRAMES_IN_FLIGHT)
}

pub(super) fn credit_limit(variable: &str, default: usize) -> usize {
	match std::env::var(variable) {
		Err(_) => default,
		Ok(value) => match value.trim().parse::<usize>() {
			Ok(limit @ 1..=MAX_FRAMES_IN_FLIGHT) => {
				tracing::info!(limit, "Frame credit bound overridden by {variable}");
				limit
			},
			_ => {
				tracing::warn!(value, "Ignoring {variable}: expected 1..={MAX_FRAMES_IN_FLIGHT}");
				default
			},
		},
	}
}

pub(super) fn conventional_can_admit(in_flight: &AtomicUsize, limit: usize) -> bool {
	in_flight.load(Ordering::Relaxed) < limit
}
