//! Desktop-only attachment deadlines. Authorization generation checks belong
//! to the session manager; protocol traffic alone never resets these clocks.
use crate::session::ids::SessionEpoch;
use crate::session::status::ClientPresence;
use std::time::{Duration, Instant};
pub(crate) struct Grace {
	pub epoch: SessionEpoch,
	pub lease: String,
	pub deadline: Option<Instant>,
	connected_once: bool,
	/// The last departure that started the grace ([`ClientPresence::left_at`]).
	left_at: Option<Instant>,
	grace: Duration,
}
impl Grace {
	pub fn new(epoch: SessionEpoch, lease: String, now: Instant, attach: Duration, grace: Duration) -> Self {
		Self {
			epoch,
			lease,
			deadline: Some(now + attach),
			connected_once: false,
			left_at: None,
			grace,
		}
	}
	/// `presence` is about the current authorization ([`ClientPresence::of`]).
	pub fn observe(&mut self, now: Instant, presence: &ClientPresence) {
		if presence.attached {
			self.connected_once = true;
			self.deadline = None;
		} else if let Some(left_at) = presence.left_at
			&& self.left_at != Some(left_at)
		{
			// Its client may have come and gone since the last look.
			self.connected_once = true;
			self.left_at = Some(left_at);
			self.deadline = Some(left_at + self.grace);
		} else if self.connected_once && self.deadline.is_none() {
			self.deadline = Some(now + self.grace);
		}
	}
	pub fn expired(&self, now: Instant) -> bool {
		self.deadline.is_some_and(|d| now >= d)
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	fn attached(attached: bool) -> ClientPresence {
		ClientPresence {
			attached,
			..Default::default()
		}
	}
	fn left(at: Instant) -> ClientPresence {
		ClientPresence {
			left_at: Some(at),
			..Default::default()
		}
	}
	#[test]
	fn protocol_progress_does_not_extend_attachment_or_disconnect_deadlines() {
		let now = Instant::now();
		let mut grace = Grace::new(
			SessionEpoch::new(9),
			"lease".into(),
			now,
			Duration::from_secs(5),
			Duration::from_secs(30),
		);
		grace.observe(now + Duration::from_secs(4), &attached(false));
		assert!(grace.expired(now + Duration::from_secs(5)));
		grace.observe(now + Duration::from_secs(4), &attached(true));
		assert!(!grace.expired(now + Duration::from_secs(100)));
		grace.observe(now + Duration::from_secs(10), &attached(false));
		grace.observe(now + Duration::from_secs(39), &attached(false));
		assert!(!grace.expired(now + Duration::from_secs(39)));
		assert!(grace.expired(now + Duration::from_secs(40)));
	}
	#[test]
	fn authenticated_reconnect_cancels_and_later_loss_gets_a_new_grace() {
		let now = Instant::now();
		let mut grace = Grace::new(
			SessionEpoch::new(2),
			"lease".into(),
			now,
			Duration::from_secs(5),
			Duration::from_secs(30),
		);
		grace.observe(now, &attached(true));
		grace.observe(now, &attached(false));
		grace.observe(now + Duration::from_secs(29), &attached(true));
		assert!(!grace.expired(now + Duration::from_secs(50)));
		grace.observe(now + Duration::from_secs(50), &attached(false));
		assert!(grace.expired(now + Duration::from_secs(80)));
	}
	#[test]
	fn zero_grace_restores_on_disconnect() {
		let now = Instant::now();
		let mut grace = Grace::new(
			SessionEpoch::new(1),
			"lease".into(),
			now,
			Duration::from_secs(5),
			Duration::ZERO,
		);
		grace.observe(now, &attached(true));
		grace.observe(now, &attached(false));
		assert!(grace.expired(now));
	}
	#[test]
	fn a_visit_that_nobody_saw_replaces_the_attachment_deadline() {
		let now = Instant::now();
		let at = |seconds| now + Duration::from_secs(seconds);
		let new = |grace| {
			Grace::new(
				SessionEpoch::new(1),
				"lease".into(),
				now,
				Duration::from_secs(5),
				Duration::from_secs(grace),
			)
		};
		let mut none = new(0);
		none.observe(at(1), &left(at(1)));
		assert!(none.expired(at(1)));

		let mut long = new(30);
		long.observe(at(3), &left(at(1)));
		assert!(!long.expired(at(5)), "not the attachment deadline");
		assert_eq!(
			long.deadline,
			Some(at(31)),
			"from the departure, not from when it was seen"
		);
		// Another one, then a resume whose client has not come yet.
		long.observe(at(9), &left(at(8)));
		assert_eq!(long.deadline, Some(at(38)));
		long.observe(at(10), &attached(false));
		assert_eq!(long.deadline, Some(at(38)));

		let mut never = new(30);
		never.observe(at(4), &attached(false));
		assert!(never.expired(at(5)));
	}
}
