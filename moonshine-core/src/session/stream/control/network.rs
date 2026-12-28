//! The client's part in adapting the video bitrate to the network
//! ([`crate::session::stream::video::adaptation`]): its arrival reports, and the notices that
//! tell it when the host lowered the bitrate (control message `0x5538`), so that it can say why
//! the picture got softer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::overlay::Message;
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::video::adaptation::arrivals::ArrivalReport;
use crate::session::stream::video::adaptation::{AdaptationSource, AdaptiveRate, Link, LinkState};
use crate::session::stream::video::rate::RateControl;

pub(crate) const NOTICE_MESSAGE_TYPE: u16 = 0x5538;
const VERSION: u8 = 1;

/// Whether the client wants notices; `None` for a request in another format.
pub(super) fn decode_request(body: &[u8]) -> Option<bool> {
	match body {
		[VERSION, flags, _, _, ..] => Some(flags & 1 != 0),
		_ => None,
	}
}

/// The least time between two notices.
const INTERVAL: Duration = Duration::from_secs(1);
/// The same for a small change of the bitrate alone, so that the client's
/// display does not flicker.
const SMALL_CHANGE_INTERVAL: Duration = Duration::from_secs(5);

fn encode(link: Link) -> Message {
	// A client ignores a notice that pairs a full link with a reason.
	let (state, network) = match link.state {
		LinkState::Full => (0, 0),
		LinkState::Limited => (1, 1),
		LinkState::Floor => (2, 1),
	};
	let mut body = vec![VERSION, state, network, 0];
	for bps in [link.negotiated, link.current] {
		// Nor does it take a bitrate of zero.
		body.extend((bps / 1000).max(1).to_le_bytes());
	}
	Message {
		message_type: NOTICE_MESSAGE_TYPE,
		body,
	}
}

/// The notices of one client that asked for them.
#[derive(Default)]
struct Notices {
	/// Before the first, the client takes the link as full.
	sent: Option<(Link, Instant)>,
}

impl Notices {
	fn poll(&mut self, link: Link, now: Instant) -> Option<Message> {
		let due = match self.sent {
			None => link.state != LinkState::Full,
			Some((sent, _)) if sent == link => false,
			Some((sent, at)) => {
				let small = sent.state == link.state && sent.current.abs_diff(link.current) <= sent.current / 10;
				now.saturating_duration_since(at) >= if small { SMALL_CHANGE_INTERVAL } else { INTERVAL }
			},
		};
		due.then(|| {
			self.sent = Some((link, now));
			encode(link)
		})
	}
}

/// The adaptation for one client after another.
pub(super) struct NetworkAdaptation {
	source: Arc<AdaptationSource>,
	bitrate: RateControl,
	/// Made with the client's first report, when its stream runs as negotiated.
	rate: Option<AdaptiveRate>,
	notices: Option<Notices>,
}

impl NetworkAdaptation {
	pub(super) fn new(source: Arc<AdaptationSource>, bitrate: RateControl) -> Self {
		Self {
			source,
			bitrate,
			rate: None,
			notices: None,
		}
	}

	pub(super) fn forget_client(&mut self) {
		self.rate = None;
		self.notices = None;
	}

	/// A client that asks again hears of a standing limit again.
	pub(super) fn request_notices(&mut self, wanted: bool) {
		self.notices = wanted.then(Notices::default);
	}

	pub(super) fn follow(&mut self, report: &ArrivalReport, generation: AuthorizationGeneration, now: Instant) {
		if !self.source.active() || self.bitrate.chosen_by_client(generation) {
			return;
		}
		let source = &self.source;
		let rate = self.rate.get_or_insert_with(|| AdaptiveRate::new(source.rate()));
		if let Some(bitrate) = rate.follow(report, &source.log, now) {
			self.bitrate.adapt(generation, bitrate);
		}
		source.report_loss(rate.last_loss(), now);
	}

	/// The notice that is due.
	pub(super) fn notice(&mut self, generation: AuthorizationGeneration, now: Instant) -> Option<Message> {
		let notices = self.notices.as_mut()?;
		let mut link = self.rate.as_ref()?.link();
		if self.bitrate.chosen_by_client(generation) {
			// It took over: whatever it chose is what it asked for.
			link.state = LinkState::Full;
			link.current = link.negotiated;
		}
		notices.poll(link, now)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn link(state: LinkState, current_kbps: u32) -> Link {
		Link {
			state,
			negotiated: 20_000_000,
			current: current_kbps * 1000,
		}
	}

	#[test]
	fn requests_are_checked() {
		assert_eq!(decode_request(&[1, 1, 0, 0]), Some(true));
		assert_eq!(decode_request(&[1, 0, 0, 0]), Some(false));
		assert_eq!(decode_request(&[2, 1, 0, 0]), None);
		assert_eq!(decode_request(&[1, 1]), None);
	}

	#[test]
	fn a_notice_has_the_clients_layout() {
		let message = encode(link(LinkState::Limited, 8_000));
		assert_eq!(message.message_type, 0x5538);
		assert_eq!(message.body, [1, 1, 1, 0, 0x20, 0x4e, 0, 0, 0x40, 0x1f, 0, 0]);
		assert_eq!(encode(link(LinkState::Full, 20_000)).body[..4], [1, 0, 0, 0]);
		assert_eq!(encode(link(LinkState::Floor, 0)).body[..4], [1, 2, 1, 0]);
		assert_eq!(encode(link(LinkState::Floor, 0)).body[8..], [1, 0, 0, 0]);
	}

	#[test]
	fn notices_are_spaced() {
		let start = Instant::now();
		let at = |ms| start + Duration::from_millis(ms);
		let mut notices = Notices::default();
		let mut poll = |link, ms| notices.poll(link, at(ms)).is_some();
		assert!(!poll(link(LinkState::Full, 20_000), 0), "the client assumes it");
		assert!(poll(link(LinkState::Limited, 15_000), 0));
		assert!(!poll(link(LinkState::Limited, 10_000), 900));
		assert!(poll(link(LinkState::Limited, 10_000), 1000));
		assert!(!poll(link(LinkState::Limited, 10_500), 5900), "a small change waits");
		assert!(poll(link(LinkState::Limited, 10_500), 6000));
		assert!(!poll(link(LinkState::Limited, 10_500), 60_000), "nothing new");
		assert!(poll(link(LinkState::Full, 20_000), 61_000));
	}
}
