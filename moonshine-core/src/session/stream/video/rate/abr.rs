//! Feedback from the Foundation HTTPS API contains aggregate loss and RTT,
//! so it cannot drive the packet-arrival estimator used by Nightjar.

use super::{RateControl, RateState, RateUpdate, State};
use crate::session::ids::AuthorizationGeneration;
use serde::Deserialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub(crate) const MAX_KBPS: u32 = u32::MAX / 1000;
const MIN_INTERVAL: Duration = Duration::from_millis(850);
const MAX_GAP: Duration = Duration::from_secs(7);
const CUT_INTERVAL: Duration = Duration::from_secs(2);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(6);
const GROWTH_INTERVAL: Duration = Duration::from_secs(4);
/// How long a round trip counts as the path's own. Long enough for the cuts to
/// drain the queue of a much slower link, which shows the path's time again.
const RTT_WINDOW: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AbrConfig {
	pub enabled: bool,
	#[serde(default)]
	pub min_bitrate: u32,
	#[serde(default)]
	pub max_bitrate: u32,
	#[serde(default, rename = "mode")]
	_mode: Option<AbrMode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AbrMode {
	Balanced,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AbrFeedback {
	pub packet_loss: f64,
	pub rtt_ms: f64,
	pub decode_fps: f64,
	pub dropped_frames: u32,
	pub current_bitrate: u32,
}

impl AbrFeedback {
	pub(crate) fn valid(self) -> bool {
		(0.0..=100.0).contains(&self.packet_loss)
			&& (0.0..=60_000.0).contains(&self.rtt_ms)
			&& (0.0..=1_000.0).contains(&self.decode_fps)
			&& (1..=MAX_KBPS).contains(&self.current_bitrate)
	}
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum AbrRefusal {
	#[error("The stream authorization changed")]
	Stale,
	#[error("A manual bitrate owns this stream until reconnect")]
	Manual,
	#[error("ABR is disabled for this stream")]
	Disabled,
	#[error("Invalid bitrate range")]
	Range,
	#[error("The encoder cannot stage the bitrate")]
	Encoder,
}

pub(crate) struct AbrConfigured {
	pub min_kbps: u32,
	pub max_kbps: u32,
	pub current_kbps: u32,
	pub update: Option<oneshot::Receiver<RateUpdate>>,
}

pub(crate) struct AbrDecision {
	pub reason: &'static str,
	pub current_kbps: u32,
	pub update: Option<oneshot::Receiver<RateUpdate>>,
}

#[derive(Default)]
pub(super) enum AbrOwner {
	#[default]
	Native,
	/// Once selected, the HTTPS controller can be stopped while keeping the
	/// last rate fixed. Packet-arrival adaptation resumes on a new authorization.
	Foundation(Option<Controller>),
	Manual,
}

pub(super) struct Controller {
	min: u32,
	max: u32,
	last_sample: Option<Instant>,
	last_change: Instant,
	last_cut: Option<Instant>,
	clean_since: Option<Instant>,
	path_rtt: PathRtt,
}

/// The shortest round trip of the last [`RTT_WINDOW`]. Congestion ends when the
/// bitrate falls, so a rise that outlasts the window is the path's: the client
/// changed networks, or its route did.
#[derive(Default)]
struct PathRtt {
	/// Samples that may still become the shortest, oldest and shortest first.
	/// [`MIN_INTERVAL`] bounds their number.
	samples: VecDeque<(Instant, f64)>,
}

impl PathRtt {
	fn shortest(&mut self, now: Instant) -> Option<f64> {
		while let Some((at, _)) = self.samples.front()
			&& now.saturating_duration_since(*at) > RTT_WINDOW
		{
			self.samples.pop_front();
		}
		self.samples.front().map(|(_, rtt)| *rtt)
	}

	fn add(&mut self, rtt: f64, now: Instant) {
		while self.samples.back().is_some_and(|(_, other)| *other >= rtt) {
			self.samples.pop_back();
		}
		self.samples.push_back((now, rtt));
	}
}

impl Controller {
	fn new(min: u32, max: u32, now: Instant) -> Self {
		Self {
			min,
			max,
			last_sample: None,
			last_change: now,
			last_cut: None,
			clean_since: None,
			path_rtt: PathRtt::default(),
		}
	}

	fn follow(&mut self, current: u32, sample: AbrFeedback, now: Instant) -> (u32, &'static str) {
		let gap = self.last_sample.map(|last| now.saturating_duration_since(last));
		if gap.is_some_and(|gap| gap < MIN_INTERVAL) {
			return (current, "feedback_too_soon");
		}
		self.last_sample = Some(now);
		if !(self.min..=self.max).contains(&current) {
			return (current.clamp(self.min, self.max), "range");
		}
		if gap.is_some_and(|gap| gap > MAX_GAP) {
			self.clean_since = None;
			return (current, "feedback_resumed");
		}
		// Zero RTT means the client has no estimate. Loss is a percentage,
		// while decode FPS and dropped frames have different meanings in Qt
		// and Enhanced and are useful only as diagnostics.
		let rtt = sample.rtt_ms;
		let queued = self
			.path_rtt
			.shortest(now)
			.is_some_and(|base| rtt > (base + 30.0).max(base * 1.5));
		if rtt > 0.0 {
			self.path_rtt.add(rtt, now);
		}
		if sample.packet_loss >= 5.0 || queued {
			self.clean_since = None;
			if self.last_cut.is_none_or(|cut| now.duration_since(cut) >= CUT_INTERVAL) {
				let next = (current * 85 / 100).clamp(self.min, self.max);
				self.last_cut = Some(now);
				self.last_change = now;
				return (next, if queued { "rtt_increase" } else { "loss" });
			}
		} else if sample.packet_loss < 1.0 {
			let clean = *self.clean_since.get_or_insert(now);
			if now.duration_since(clean) >= GROWTH_INTERVAL
				&& now.duration_since(self.last_change) >= GROWTH_INTERVAL
				&& self
					.last_cut
					.is_none_or(|cut| now.duration_since(cut) >= RECOVERY_INTERVAL)
			{
				self.last_change = now;
				return ((current + (current / 20).max(1)).clamp(self.min, self.max), "recovery");
			}
		} else {
			self.clean_since = None;
		}
		(current, "steady")
	}
}

impl RateControl {
	fn abr_state(&self, generation: AuthorizationGeneration) -> Result<std::sync::MutexGuard<'_, State>, AbrRefusal> {
		let state = self.state();
		if state.closed || self.0.generation.load(super::Ordering::Acquire) != generation.get() {
			return Err(AbrRefusal::Stale);
		}
		Ok(state)
	}

	pub(crate) fn configure_abr(
		&self,
		generation: AuthorizationGeneration,
		negotiated_bps: u32,
		config: AbrConfig,
		now: Instant,
	) -> Result<AbrConfigured, AbrRefusal> {
		let mut state = self.abr_state(generation)?;
		let current = self.applied().unwrap_or(negotiated_bps).div_ceil(1000);
		if !config.enabled {
			if matches!(state.abr_owner, AbrOwner::Foundation(_)) {
				state.cancel_automatic();
				state.abr_owner = AbrOwner::Foundation(None);
			}
			return Ok(AbrConfigured {
				min_kbps: 0,
				max_kbps: 0,
				current_kbps: current,
				update: None,
			});
		}
		if matches!(state.abr_owner, AbrOwner::Manual) {
			return Err(AbrRefusal::Manual);
		}
		let (requested_min, requested_max) = (config.min_bitrate, config.max_bitrate);
		if requested_min > MAX_KBPS || requested_max > MAX_KBPS || (requested_max != 0 && requested_min > requested_max)
		{
			return Err(AbrRefusal::Range);
		}
		let ceiling = negotiated_bps.div_ceil(1000).min(MAX_KBPS);
		let max = if requested_max == 0 {
			ceiling
		} else {
			requested_max.min(ceiling)
		};
		let min = requested_min.max(1000).min(max);
		if matches!(&state.abr_owner, AbrOwner::Foundation(Some(c)) if (c.min, c.max) == (min, max)) {
			return Ok(AbrConfigured {
				min_kbps: min,
				max_kbps: max,
				current_kbps: current,
				update: None,
			});
		}
		state.cancel_automatic();
		let target = current.clamp(min, max);
		let update = (target != current)
			.then(|| self.request_locked(&mut state, generation, (target * 1000).min(negotiated_bps), true))
			.transpose()
			.map_err(|_| AbrRefusal::Encoder)?;
		state.abr_owner = AbrOwner::Foundation(Some(Controller::new(min, max, now)));
		Ok(AbrConfigured {
			min_kbps: min,
			max_kbps: max,
			current_kbps: current,
			update,
		})
	}

	pub(crate) fn abr_feedback(
		&self,
		generation: AuthorizationGeneration,
		negotiated_bps: u32,
		feedback: AbrFeedback,
		now: Instant,
	) -> Result<AbrDecision, AbrRefusal> {
		let mut state = self.abr_state(generation)?;
		let current = self.applied().unwrap_or(negotiated_bps).div_ceil(1000);
		let pending = state
			.status
			.as_ref()
			.is_some_and(|(_, update)| matches!(update.state, RateState::Requested | RateState::Staged));
		let AbrOwner::Foundation(Some(controller)) = &mut state.abr_owner else {
			return Err(if matches!(state.abr_owner, AbrOwner::Manual) {
				AbrRefusal::Manual
			} else {
				AbrRefusal::Disabled
			});
		};
		let (target, reason) = if pending {
			(current, "encoder_pending")
		} else if feedback.current_bitrate != current {
			// A repeated report at the old rate acknowledges no new interval.
			(current, "rate_sync")
		} else {
			controller.follow(current, feedback, now)
		};
		let update = (target != current)
			.then(|| self.request_locked(&mut state, generation, (target * 1000).min(negotiated_bps), true))
			.transpose()
			.map_err(|_| AbrRefusal::Encoder)?;
		Ok(AbrDecision {
			reason,
			current_kbps: current,
			update,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::rate::channel;

	const INITIAL: u32 = 20_000_000;

	fn config(enabled: bool, min_bitrate: u32, max_bitrate: u32) -> AbrConfig {
		AbrConfig {
			enabled,
			min_bitrate,
			max_bitrate,
			_mode: Some(AbrMode::Balanced),
		}
	}

	fn sample(current_bitrate: u32, packet_loss: f64, rtt_ms: f64) -> AbrFeedback {
		AbrFeedback {
			current_bitrate,
			packet_loss,
			rtt_ms,
			decode_fps: 60.0,
			dropped_frames: 0,
		}
	}

	#[test]
	fn exclusive_ownership_follows_the_rate_and_authorization() {
		let first = AuthorizationGeneration::new(1);
		let next = AuthorizationGeneration::new(2);
		let now = Instant::now();
		let (rate, encoder) = channel(first);
		rate.adapt(first, 15_000_000);
		let configured = rate
			.configure_abr(first, INITIAL, config(true, 4000, 10_000), now)
			.unwrap();
		assert_eq!(
			(configured.min_kbps, configured.max_kbps, configured.current_kbps),
			(4000, 10_000, 20_000)
		);

		rate.adapt(first, 5_000_000);
		let mut command = encoder.take().unwrap();
		assert_eq!(command.requested(), 10_000_000);
		command.stage(10_000_000);
		command.finish(RateState::Applied, Some(1), None);
		assert_eq!(
			configured.update.unwrap().blocking_recv().unwrap().accepted_bps,
			Some(10_000_000)
		);

		let lost_reply = rate
			.abr_feedback(first, INITIAL, sample(20_000, 10.0, 30.0), now)
			.unwrap();
		assert_eq!(lost_reply.reason, "rate_sync");
		assert_eq!(lost_reply.current_kbps, 10_000);
		assert!(encoder.take().is_none());

		let decision = rate
			.abr_feedback(first, INITIAL, sample(10_000, 10.0, 30.0), now)
			.unwrap();
		assert_eq!(decision.reason, "loss");
		let duplicate = rate
			.abr_feedback(first, INITIAL, sample(10_000, 10.0, 30.0), now)
			.unwrap();
		assert_eq!(duplicate.reason, "encoder_pending");
		rate.configure_abr(first, INITIAL, config(false, 0, 0), now).unwrap();
		assert_eq!(
			decision.update.unwrap().blocking_recv().unwrap().state,
			RateState::Superseded
		);
		rate.adapt(first, 5_000_000);
		assert!(encoder.take().is_none());
		assert!(matches!(
			rate.abr_feedback(first, INITIAL, sample(10_000, 10.0, 30.0), now),
			Err(AbrRefusal::Disabled)
		));

		rate.configure_abr(first, INITIAL, config(true, 0, 30_000), now)
			.unwrap();
		let change = rate
			.abr_feedback(first, INITIAL, sample(10_000, 10.0, 30.0), now)
			.unwrap()
			.update
			.unwrap();
		let manual = rate.request_by_client(first, 12_000_000).unwrap();
		assert_eq!(change.blocking_recv().unwrap().state, RateState::Superseded);
		assert!(matches!(
			rate.configure_abr(first, INITIAL, config(true, 0, 0), now),
			Err(AbrRefusal::Manual)
		));
		encoder.activate(next);
		assert_eq!(manual.blocking_recv().unwrap().state, RateState::Stale);
		assert!(matches!(
			rate.configure_abr(first, INITIAL, config(true, 0, 0), now),
			Err(AbrRefusal::Stale)
		));
		assert!(matches!(
			rate.abr_feedback(next, INITIAL, sample(20_000, 0.0, 30.0), now),
			Err(AbrRefusal::Disabled)
		));
		assert_eq!(rate.applied(), None);
		rate.adapt(next, 16_000_000);
		assert_eq!(encoder.take().unwrap().requested(), 16_000_000);
	}

	#[test]
	fn cadence_and_budget_reject_bad_samples_and_delayed_duplicates() {
		let now = Instant::now();
		let mut controller = Controller::new(1000, 20_000, now);
		let loss = sample(10_000, 20.0, 25.0);
		assert_eq!(controller.follow(10_000, loss, now), (8500, "loss"));
		assert_eq!(
			controller.follow(8500, loss, now + Duration::from_millis(100)),
			(8500, "feedback_too_soon")
		);
		assert_eq!(
			controller.follow(8500, loss, now + Duration::from_secs(8)),
			(8500, "feedback_resumed")
		);
		assert!(!sample(0, 0.0, 10.0).valid());
		assert!(!sample(6000, 101.0, 10.0).valid());
		assert!(!sample(6000, 0.0, f64::NAN).valid());
		assert!(sample(6000, 0.25, 0.0).valid());
		let generation = AuthorizationGeneration::new(1);
		let (rate, _encoder) = channel(generation);
		assert!(matches!(
			rate.configure_abr(generation, INITIAL, config(true, 5000, 4000), now),
			Err(AbrRefusal::Range)
		));
		assert!(matches!(
			rate.configure_abr(generation, INITIAL, config(true, 0, MAX_KBPS + 1), now),
			Err(AbrRefusal::Range)
		));
	}

	#[test]
	fn feedback_follows_a_variable_link_at_mac_and_qt_cadence() {
		for interval in [1, 3] {
			let now = Instant::now();
			let mut controller = Controller::new(3000, 20_000, now);
			let mut rate = 20_000;
			let mut slow = Vec::new();
			let mut cuts = 0;
			for elapsed in (0..=120).step_by(interval) {
				let capacity = if (12..72).contains(&elapsed) { 9000 } else { 23_000 };
				let overloaded = rate > capacity;
				let (loss, rtt) = if overloaded { (8.0, 65.0) } else { (0.25, 20.0) };
				let (next, reason) =
					controller.follow(rate, sample(rate, loss, rtt), now + Duration::from_secs(elapsed));
				assert!((3000..=20_000).contains(&next));
				if overloaded {
					assert!(next <= rate, "{elapsed}s: {reason}");
				}
				if (27..72).contains(&elapsed) {
					slow.push(next);
					cuts += usize::from(next < rate);
				}
				rate = next;
			}
			let low = *slow.iter().min().unwrap();
			let high = *slow.iter().max().unwrap();
			assert!(low >= 7600 && high <= 9500, "interval={interval}: {slow:?}");
			assert!(cuts <= 4, "interval={interval}: {cuts} reductions near 9 Mbps");
			assert!(rate >= 11_000, "interval={interval}: recovered to {rate}");
			println!(
				"{interval}s feedback: {low}–{high} kbps on the 9 Mbps link, {cuts} cuts in 45s, recovery to {rate} kbps"
			);
		}
	}

	/// Feed `controller` from `from` to `to` seconds; returns the rate after each report.
	fn drive(
		controller: &mut Controller,
		start: Instant,
		seconds: std::ops::Range<u64>,
		interval: u64,
		mut rate: u32,
		mut rtt: impl FnMut(u64, u32) -> f64,
	) -> Vec<u32> {
		seconds
			.step_by(interval as usize)
			.map(|second| {
				let report = sample(rate, 0.0, rtt(second, rate));
				rate = controller.follow(rate, report, start + Duration::from_secs(second)).0;
				rate
			})
			.collect()
	}

	/// The client moves to another network or its VPN to a relay: no queue, only a longer way.
	#[test]
	fn the_bitrate_recovers_from_a_lasting_rise_of_the_round_trip() {
		for interval in [1, 3] {
			let start = Instant::now();
			let mut controller = Controller::new(1000, 20_000, start);
			let rates = drive(&mut controller, start, 0..600, interval, 20_000, |second, _| {
				if second < 60 { 5.0 } else { 45.0 }
			});
			let at = |second: u64| rates[(second / interval) as usize];
			assert_eq!(at(57), 20_000);
			assert!(at(66) < 20_000, "interval={interval}: a rise is congestion at first");
			assert!(*rates.iter().min().unwrap() > 1000, "interval={interval}: {rates:?}");
			let lowest = at(93);
			assert!(
				at(120) > lowest,
				"interval={interval}: still at {} after a minute",
				at(120)
			);
			assert_eq!(*rates.last().unwrap(), 20_000, "interval={interval}");
			// The new way is the measure from then on.
			let (rate, reason) = controller.follow(20_000, sample(20_000, 0.0, 90.0), start + Duration::from_secs(600));
			assert_eq!((rate, reason), (17_000, "rtt_increase"), "interval={interval}");
		}
	}

	/// A client that reports no loss shows a slow link only by its queue. The
	/// queue must not pass for the path while the bitrate is still above the link's.
	#[test]
	fn a_queue_without_reported_loss_keeps_the_bitrate_near_the_link() {
		const LINK_KBPS: f64 = 6000.0;
		for interval in [1, 3] {
			let start = Instant::now();
			let mut controller = Controller::new(1000, 20_000, start);
			let mut queue_ms: f64 = 0.0;
			let rates = drive(&mut controller, start, 0..300, interval, 20_000, |second, rate| {
				if second >= 30 {
					let surplus = (f64::from(rate) - LINK_KBPS) / LINK_KBPS * interval as f64 * 1000.0;
					queue_ms = (queue_ms + surplus).clamp(0.0, 250.0);
				}
				20.0 + queue_ms
			});
			let settled = &rates[(70 / interval) as usize..];
			assert!(
				settled.iter().all(|rate| (4000..=7000).contains(rate)),
				"interval={interval}: {settled:?}"
			);
		}
	}
}
