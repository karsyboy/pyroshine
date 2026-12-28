//! Lowers a stream's bitrate while the network cannot carry it, and raises it again
//! (`[stream.video].adaptive_bitrate`).
//!
//! The client reports when each video datagram arrived ([`arrivals`]). A growing queue or heavy
//! loss lowers the estimate of what the path takes, a clean path raises it slowly, and the
//! stream runs at the lower of the estimate and the negotiated bitrate. Based on Moonshine's rate
//! controller; error correction stays with [`FecController`].
//!
//! The controller does no I/O and has no clock. Its estimate is the wire rate of the video
//! datagrams, data and parity, because that is what the reports measure.
//!
//! [`FecController`]: super::transport::fec::FecController

pub(crate) mod arrivals;
mod estimator;
#[cfg(test)]
mod sim;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use self::arrivals::{ArrivalReport, SendLog};
use self::estimator::{Estimator, Observation, Usage};
use super::transport::fec::FecMode;
use super::transport::loss_pace::LossPace;
use super::{VideoCodec, VideoStreamConfig, VideoStreamContext};

/// The lowest bitrate the controller sets, in bit/s.
const FLOOR_BPS: f64 = 1_000_000.0;

/// The same for PyroWave, whose frames are all intra-coded: below this a picture is no longer
/// usable, and the client should pick another codec.
const PYROWAVE_FLOOR_BPS: f64 = 20_000_000.0;

/// The share of a video datagram that is payload; the rest is headers.
const PAYLOAD_SHARE: f64 = 0.97;

/// A decrease takes the estimate to this share of what arrived.
const DECREASE: f64 = 0.85;

/// A stream that sends at least this share of the estimate fills it: a decrease takes
/// [`DECREASE`] of what arrived, which is what the path carries.
const APP_LIMITED: f64 = 0.8;

/// A stream that sends less than this share of the estimate is quiet: a decrease keeps most of
/// the estimate, so one moment of congestion on a quiet screen does not hold back a game after
/// it. Between the two, a decrease takes [`DECREASE`] of what the stream sends.
const QUIET: f64 = 0.3;

/// The least time between two decreases, so one congestion event is not counted twice.
const DECREASE_INTERVAL: Duration = Duration::from_millis(300);

/// Far from the rate of the last decrease, the estimate grows this much each second.
const INCREASE_FAR: f64 = 1.08;

/// Near that rate, it grows this many bit/s each second, or this share if that is more.
const INCREASE_NEAR_BPS: f64 = 500_000.0;
const INCREASE_NEAR_SHARE: f64 = 0.025;

/// Increases stop at this multiple of the rate sent recently.
const SENT_HEADROOM: f64 = 1.5;

/// Loss outside outages above this share, over [`LOSS_WINDOW`], lowers the estimate (as in GCC).
const HIGH_LOSS: f64 = 0.10;

/// Loss outside outages above this share, over [`LOSS_WINDOW`], stops increases.
const LOW_LOSS: f64 = 0.02;

/// The time over which loss is counted. A full queue drops the tails of the frames, so one report
/// may be clean and the next lossy.
const LOSS_WINDOW: Duration = Duration::from_secs(1);

/// An increase goes to the encoder once it is at least this share.
const INCREASE_STEP: f64 = 0.02;

/// The bitrate that a client negotiated, and what its video takes on the wire.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StreamRate {
	/// In bit/s.
	negotiated: f64,
	/// Bits on the wire for each bit of the stream's bitrate.
	wire_share: f64,
	floor: f64,
}

impl StreamRate {
	pub(crate) fn new(config: &VideoStreamConfig, ctx: &VideoStreamContext) -> Self {
		let fec = config.fec(ctx);
		// Automatic parity is inside the bitrate.
		let on_top = if fec.mode == FecMode::Fixed { fec.percentage } else { 0 };
		let negotiated = ctx.bitrate as f64;
		let floor = match ctx.format.codec {
			VideoCodec::PyroWave => PYROWAVE_FLOOR_BPS,
			_ => FLOOR_BPS,
		};
		Self {
			negotiated,
			wire_share: (1.0 + f64::from(on_top) / 100.0) / PAYLOAD_SHARE,
			floor: floor.min(negotiated),
		}
	}
}

/// What the controller of a stream's current client works with.
pub(crate) struct AdaptationSource {
	pub(crate) log: SendLog,
	/// The current client's bitrate follows its network.
	active: AtomicBool,
	config: VideoStreamConfig,
	rate: Mutex<StreamRate>,
	/// Slows the packets down when the client loses some.
	pub(super) loss_pace: Arc<LossPace>,
}

impl AdaptationSource {
	pub(super) fn new(config: &VideoStreamConfig, ctx: &VideoStreamContext) -> Self {
		Self {
			log: SendLog::starting_at(Instant::now()),
			active: AtomicBool::new(ctx.adaptive_bitrate),
			config: config.clone(),
			rate: Mutex::new(StreamRate::new(config, ctx)),
			loss_pace: Arc::default(),
		}
	}

	/// The client's last report missed `lost` of `counted` datagrams, apart from outages.
	pub(crate) fn report_loss(&self, (lost, counted): (usize, usize), now: Instant) {
		self.loss_pace.missing(lost, counted, now);
	}

	/// The next client negotiated `ctx`.
	pub(super) fn renegotiate(&self, ctx: &VideoStreamContext) {
		self.active.store(ctx.adaptive_bitrate, Ordering::Relaxed);
		*self.rate.lock().unwrap_or_else(PoisonError::into_inner) = StreamRate::new(&self.config, ctx);
	}

	pub(crate) fn active(&self) -> bool {
		self.active.load(Ordering::Relaxed)
	}

	pub(crate) fn rate(&self) -> StreamRate {
		*self.rate.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Where the bitrate stands against the negotiated one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkState {
	Full,
	/// Below it, for the network.
	Limited,
	/// As low as the controller goes.
	Floor,
}

/// The bitrates in bit/s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Link {
	pub state: LinkState,
	pub negotiated: u32,
	pub current: u32,
}

/// The controller for one client.
pub(crate) struct AdaptiveRate {
	stream: StreamRate,
	estimator: Estimator,
	/// The video wire rate the path takes, in bit/s; `None` before the first report.
	estimate_bps: Option<f64>,
	/// The most video that arrived while the path was clean: increases may go back to it, even
	/// when the stream sends little.
	proven_bps: f64,
	/// The rate at which the path last showed a queue.
	congestion_point_bps: Option<f64>,
	last_decrease: Option<Instant>,
	last_update: Option<Instant>,
	/// The packets lost outside outages, and all packets, of each report in the last
	/// [`LOSS_WINDOW`].
	losses: VecDeque<(Instant, usize, usize)>,
	last_loss: (usize, usize),
	link: Link,
}

impl AdaptiveRate {
	pub(crate) fn new(stream: StreamRate) -> Self {
		Self {
			stream,
			estimator: Estimator::new(),
			estimate_bps: None,
			proven_bps: 0.0,
			congestion_point_bps: None,
			last_decrease: None,
			last_update: None,
			losses: VecDeque::new(),
			last_loss: (0, 0),
			link: Link {
				state: LinkState::Full,
				negotiated: stream.negotiated as u32,
				current: stream.negotiated as u32,
			},
		}
	}

	/// The datagrams that the last report missed outside outages, and all that it counts.
	pub(crate) fn last_loss(&self) -> (usize, usize) {
		self.last_loss
	}

	pub(crate) fn link(&self) -> Link {
		self.link
	}

	fn ceiling_bps(&self) -> f64 {
		self.stream.negotiated * self.stream.wire_share
	}

	fn floor_bps(&self) -> f64 {
		self.stream.floor * self.stream.wire_share
	}

	/// Follow a report; the stream's new bitrate when the encoder should change.
	pub(crate) fn follow(&mut self, report: &ArrivalReport, log: &SendLog, now: Instant) -> Option<u32> {
		let observation = self.estimator.observe(report, log);
		self.last_loss = (observation.spread_lost, observation.counted);
		self.losses
			.push_back((now, observation.spread_lost, observation.counted));
		while self
			.losses
			.front()
			.is_some_and(|(at, _, _)| now.saturating_duration_since(*at) > LOSS_WINDOW)
		{
			self.losses.pop_front();
		}
		self.update_estimate(&observation, now);
		self.last_update = Some(now);
		self.next_bitrate()
	}

	fn next_bitrate(&mut self) -> Option<u32> {
		let estimate = self.estimate_bps?;
		let (state, bitrate) = if estimate >= self.ceiling_bps() * 0.999 {
			(LinkState::Full, self.stream.negotiated)
		} else if estimate <= self.floor_bps() * 1.001 {
			(LinkState::Floor, self.stream.floor)
		} else {
			(LinkState::Limited, estimate / self.stream.wire_share)
		};
		let current = bitrate as u32;
		let change = f64::from(current) / f64::from(self.link.current.max(1)) - 1.0;
		if state == self.link.state && (0.0..INCREASE_STEP).contains(&change) {
			return None;
		}
		if state != self.link.state || change <= -0.05 {
			tracing::info!(
				?state,
				bitrate_bps = current,
				negotiated_bps = self.link.negotiated,
				"Adapted the video bitrate to the network"
			);
		} else {
			tracing::debug!(
				?state,
				bitrate_bps = current,
				"Adapted the video bitrate to the network"
			);
		}
		let changed = current != self.link.current;
		self.link.state = state;
		self.link.current = current;
		changed.then_some(current)
	}

	fn update_estimate(&mut self, observation: &Observation, now: Instant) {
		let ceiling = self.ceiling_bps();
		let estimate = self.estimate_bps.unwrap_or(ceiling);
		let may_decrease = self
			.last_decrease
			.is_none_or(|at| now.saturating_duration_since(at) >= DECREASE_INTERVAL);
		let mut next = estimate;
		let clean = observation.usage != Usage::Overuse && observation.loss < LOW_LOSS && !observation.outage;
		if clean && let Some(received) = observation.received_bps {
			self.proven_bps = self.proven_bps.max(received);
		}
		let window_loss = self.window_loss(now);

		if observation.usage == Usage::Overuse && may_decrease {
			// A queue that grows shows that the path is full at the rate sent: what arrives is
			// what it carries. A stream that sends much less than the estimate keeps most of it.
			let (target, measured) = decrease_target(observation, estimate, DECREASE * estimate);
			next = target.min(estimate);
			self.decreased(next, measured, now);
			tracing::debug!(
				from_bps = estimate as u64,
				to_bps = next as u64,
				"A queue grows on the network path"
			);
		} else if let Some(loss) = window_loss.filter(|loss| *loss > HIGH_LOSS && may_decrease) {
			let (target, measured) = decrease_target(observation, estimate, estimate * (1.0 - loss / 2.0));
			next = target.min(estimate);
			self.decreased(next, measured, now);
			// The loss counted so far led to this decrease.
			self.losses.clear();
			tracing::debug!(
				loss,
				from_bps = estimate as u64,
				to_bps = next as u64,
				"The network path loses much of the video"
			);
		} else if observation.usage != Usage::Overuse
			&& window_loss.unwrap_or(observation.spread_loss) < LOW_LOSS
			&& !observation.outage
			&& may_decrease
		{
			next = self.increased(estimate, observation, now);
		}
		self.estimate_bps = Some(next.clamp(self.floor_bps(), ceiling));
	}

	fn increased(&mut self, estimate: f64, observation: &Observation, now: Instant) -> f64 {
		let elapsed = self.last_update.map_or(0.0, |at| {
			now.saturating_duration_since(at)
				.min(Duration::from_secs(1))
				.as_secs_f64()
		});
		let near = self.congestion_point_bps.is_some_and(|point| estimate >= 0.9 * point);
		let grown = if near {
			estimate + INCREASE_NEAR_BPS.max(INCREASE_NEAR_SHARE * estimate) * elapsed
		} else {
			estimate * INCREASE_FAR.powf(elapsed)
		};
		// Not far above what the stream sends, unless back to a rate the path carried.
		let cap = observation
			.sent_long_bps
			.map_or(f64::MAX, |sent| SENT_HEADROOM * sent)
			.max(self.proven_bps);
		let next = grown.min(cap.max(estimate));
		if self.congestion_point_bps.is_some_and(|point| next > 1.15 * point) {
			self.congestion_point_bps = None;
		}
		next
	}

	/// The loss outside outages over the last [`LOSS_WINDOW`], once the reports span half of it.
	fn window_loss(&self, now: Instant) -> Option<f64> {
		let oldest = self.losses.front()?.0;
		if now.saturating_duration_since(oldest) < LOSS_WINDOW / 2 {
			return None;
		}
		let (lost, counted) = self
			.losses
			.iter()
			.fold((0, 0), |(lost, counted), (_, l, c)| (lost + l, counted + c));
		Some(lost as f64 / counted.max(1) as f64)
	}

	/// The estimate went down to `to`. `measured`: from what arrived, so the path showed its
	/// rate; a decrease of a stream that sends little shows nothing about it.
	fn decreased(&mut self, to: f64, measured: bool, now: Instant) {
		if measured {
			self.congestion_point_bps = Some(to / DECREASE);
		}
		self.last_decrease = Some(now);
	}
}

/// Where a decrease takes the estimate, and whether that comes from what arrived. A stream that
/// fills the estimate goes to [`DECREASE`] of what arrived; one that sends a large part of it to
/// [`DECREASE`] of what it sends; a quiet one to `quiet`. A decrease always lowers the estimate:
/// while a backlog drains, the stream can send more than the estimate, and [`DECREASE`] of that
/// is no decrease, so it takes [`DECREASE`] of the estimate then.
fn decrease_target(observation: &Observation, estimate: f64, quiet: f64) -> (f64, bool) {
	let (target, measured) = match (observation.received_bps, observation.sent_bps) {
		(Some(received), Some(sent)) if sent >= APP_LIMITED * estimate => (DECREASE * received, true),
		(_, Some(sent)) if sent >= QUIET * estimate => (DECREASE * sent, false),
		_ => (quiet, false),
	};
	if target < estimate {
		(target, measured)
	} else {
		(DECREASE * estimate, false)
	}
}
