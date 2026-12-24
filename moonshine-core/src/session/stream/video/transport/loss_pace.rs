//! Slows H.264, HEVC and AV1 packets down for a client that loses frames.
//!
//! A frame leaves at a few times the stream's bitrate. A slow port or adapter in front of the
//! client can have too small a buffer for that, although it carries the bitrate itself. The client
//! cannot tell that its link is slow, but it reports each FEC block that missed packets
//! ([`FrameFecStatus`]). When it loses several frames in a short time, the packets of each frame
//! are spread further and leave in smaller groups, until the link was clean for a while.
//!
//! From upstream Moonshine (c6025cc2). PyroWave has a pace of its own.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::fec::FrameFecStatus;
use super::gso_socket::FramePacing;

/// This many lost frames...
const FRAMES: usize = 3;
/// ...within this time slow the packets down.
const WITHIN: Duration = Duration::from_secs(2);
/// After this time without a lost frame, the packets go as fast as before. Only once: when
/// frames get lost again then, the link needs the pace.
const CLEAN: Duration = Duration::from_secs(30);
/// The packets that leave together: a small buffer on the way must hold them.
const GROUP: Duration = Duration::from_micros(250);
/// The slowest pace. A 100 Mb/s port still has room to spare, and the key frame that repairs a loss
/// at a low bitrate (300 KB) takes 48 ms instead of holding up the frames behind it for longer.
const FLOOR_BPS: u64 = 50_000_000;

/// Whether a client's packets are slowed down: the control stream reports, the packet sender asks.
#[derive(Default)]
pub(in crate::session::stream::video) struct LossPace(Mutex<State>);

#[derive(Default)]
struct State {
	/// When the last frames were lost, the newest last.
	lost: VecDeque<Instant>,
	/// The last lost frame: a frame of several FEC blocks can have several reports.
	last_frame: Option<u32>,
	active: bool,
	lifted: bool,
}

impl LossPace {
	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Another client, or another stream of it.
	pub(super) fn reset(&self) {
		*self.state() = State::default();
	}

	pub(in crate::session::stream::video) fn report(&self, status: &FrameFecStatus, now: Instant) {
		let received = u32::from(status.received_data_packets) + u32::from(status.received_parity_packets);
		let mut state = self.state();
		// The client also reports a block that it could repair.
		if received >= u32::from(status.total_data_packets) || state.last_frame == Some(status.frame_index) {
			return;
		}
		state.last_frame = Some(status.frame_index);
		state.lost.push_back(now);
		if state.lost.len() > FRAMES {
			state.lost.pop_front();
		}
		if !state.active && state.lost.len() == FRAMES && now.saturating_duration_since(state.lost[0]) <= WITHIN {
			state.active = true;
			tracing::info!("The client loses frames: sending the video packets more slowly.");
		}
	}

	fn active(&self, now: Instant) -> bool {
		let mut state = self.state();
		if state.active
			&& !state.lifted
			&& state
				.lost
				.back()
				.is_some_and(|last| now.saturating_duration_since(*last) >= CLEAN)
		{
			tracing::info!("The client lost no more frames: sending the video packets at full speed again.");
			state.active = false;
			state.lifted = true;
		}
		state.active
	}

	/// The pacing for a frame that is sent at `now`.
	pub(super) fn apply(&self, pacing: FramePacing, now: Instant) -> FramePacing {
		// Only PyroWave's frames have a capture slot.
		if !pacing.frame_interval.is_zero() || !self.active(now) {
			return pacing;
		}
		let pace = (pacing.bitrate_bps.saturating_mul(3) / 2).max(FLOOR_BPS);
		FramePacing {
			burst_bps: if pacing.burst_bps == 0 {
				pace
			} else {
				pace.min(pacing.burst_bps)
			},
			group: Some(GROUP),
			..pacing
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A report of a block with 100 data and 20 parity packets.
	fn report(frame_index: u32, received_data_packets: u16, received_parity_packets: u16) -> FrameFecStatus {
		FrameFecStatus {
			frame_index,
			total_data_packets: 100,
			total_parity_packets: 20,
			received_data_packets,
			received_parity_packets,
			..Default::default()
		}
	}

	fn lose(pace: &LossPace, first: u32, now: Instant) {
		for frame in first..first + 3 {
			pace.report(&report(frame, 60, 10), now);
		}
	}

	#[test]
	fn several_lost_frames_slow_the_packets_down() {
		let now = Instant::now();
		let pace = LossPace::default();
		// Repaired, and two blocks of one frame.
		for status in [report(1, 90, 15), report(2, 90, 10), report(3, 60, 0), report(3, 50, 0)] {
			pace.report(&status, now);
		}
		pace.report(&report(4, 60, 0), now);
		assert!(!pace.active(now));
		// The third one, too late and then in time.
		pace.report(&report(5, 60, 0), now + Duration::from_secs(3));
		assert!(!pace.active(now + Duration::from_secs(3)));
		pace.report(&report(6, 60, 0), now + Duration::from_secs(3));
		pace.report(&report(7, 60, 0), now + Duration::from_secs(4));
		assert!(pace.active(now + Duration::from_secs(4)));
		pace.reset();
		assert!(!pace.active(now + Duration::from_secs(4)));
	}

	#[test]
	fn the_pace_lifts_once() {
		let start = Instant::now();
		let pace = LossPace::default();
		lose(&pace, 1, start);
		assert!(pace.active(start + Duration::from_secs(29)));
		assert!(!pace.active(start + Duration::from_secs(30)));
		let again = start + Duration::from_secs(40);
		lose(&pace, 10, again);
		assert!(pace.active(again + Duration::from_secs(3600)));
	}

	#[test]
	fn only_conventional_frames_are_slowed_and_never_sped_up() {
		let now = Instant::now();
		let pace = LossPace::default();
		let pacing = |bitrate_bps, burst_bps| FramePacing {
			bitrate_bps,
			burst_bps,
			frame_interval: Duration::ZERO,
			link_bps: 0,
			group: None,
		};
		assert_eq!(
			pace.apply(pacing(40_000_000, 160_000_000), now),
			pacing(40_000_000, 160_000_000)
		);
		lose(&pace, 1, now);
		let slowed = pace.apply(pacing(40_000_000, 160_000_000), now);
		assert_eq!((slowed.burst_bps, slowed.group), (60_000_000, Some(GROUP)));
		// A low bitrate keeps the floor, and a slower link its own pace.
		assert_eq!(pace.apply(pacing(10_000_000, 100_000_000), now).burst_bps, FLOOR_BPS);
		assert_eq!(pace.apply(pacing(80_000_000, 80_000_000), now).burst_bps, 80_000_000);
		let pyrowave = FramePacing {
			frame_interval: Duration::from_millis(16),
			..pacing(500_000_000, 0)
		};
		assert_eq!(pace.apply(pyrowave, now), pyrowave);
	}
}
