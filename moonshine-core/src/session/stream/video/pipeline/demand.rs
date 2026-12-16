//! Whether a client receives frames, as the encoding loops see it.

/// How long the encoder of a detached client is kept. Keeping it makes an
/// unchanged resume instant; releasing it returns its GPU memory to the game
/// (77-137 MiB for a conventional 4K encoder, 160-240 MiB for PyroWave) at the
/// cost of rebuilding it when a client returns.
pub(super) const DETACHED_ENCODER_RELEASE: std::time::Duration = std::time::Duration::from_secs(60);

/// Longest sleep of a paused or not yet started encoding loop. Every command
/// it must act on wakes it; this only bounds a missed wake.
pub(super) const PAUSED_WAKE_BOUND: std::time::Duration = std::time::Duration::from_secs(1);

/// [`crate::session::stream::MediaDemand`] as the encoding loops see it: whether to produce,
/// and whether a replay of the last frame may stand in for a fresh capture.
pub(super) struct DemandTracker {
	pub(super) demand: crate::session::stream::MediaDemand,
	/// When demand last became wanted; `None` while it is clear. Only the
	/// encoding thread touches it.
	wanted_since: std::cell::Cell<Option<std::time::Instant>>,
	/// When demand last became clear; `None` while it is wanted.
	unwanted_since: std::cell::Cell<Option<std::time::Instant>>,
}

impl DemandTracker {
	pub(super) fn new(demand: crate::session::stream::MediaDemand) -> Self {
		Self {
			wanted_since: std::cell::Cell::new(demand.wanted().then(std::time::Instant::now)),
			unwanted_since: std::cell::Cell::new((!demand.wanted()).then(std::time::Instant::now)),
			demand,
		}
	}

	/// Whether media is wanted now; records the moment it resumed.
	pub(super) fn wanted(&self) -> bool {
		let wanted = self.demand.wanted();
		match (wanted, self.wanted_since.get()) {
			(true, None) => {
				self.wanted_since.set(Some(std::time::Instant::now()));
				self.unwanted_since.set(None);
			},
			(false, Some(_)) => {
				self.wanted_since.set(None);
				self.unwanted_since.set(Some(std::time::Instant::now()));
			},
			_ => {},
		}
		wanted
	}

	/// Reset the attach/detach baseline when starting or resuming an epoch so
	/// a reconnecting client gets a fresh [`DETACHED_ENCODER_RELEASE`] window
	/// to finish attaching (ENet + UDP video ping) instead of inheriting an
	/// expired `unwanted_since` from an earlier detach.
	pub(super) fn reset_attach_grace(&self) {
		self.reset_attach_grace_at(std::time::Instant::now());
	}

	pub(super) fn reset_attach_grace_at(&self, now: std::time::Instant) {
		let wanted = self.demand.wanted();
		self.wanted_since.set(wanted.then_some(now));
		self.unwanted_since.set((!wanted).then_some(now));
	}

	/// Whether no client has received frames for [`DETACHED_ENCODER_RELEASE`].
	pub(super) fn release_due(&self) -> bool {
		self.release_due_at(std::time::Instant::now(), DETACHED_ENCODER_RELEASE)
	}

	pub(super) fn release_due_at(&self, now: std::time::Instant, timeout: std::time::Duration) -> bool {
		!self.wanted()
			&& self
				.unwanted_since
				.get()
				.is_some_and(|since| now.saturating_duration_since(since) >= timeout)
	}

	/// See [`crate::session::stream::MediaDemand::wakes`].
	pub(super) fn wakes(&self) -> u64 {
		self.demand.wakes()
	}

	/// The receive of an encoding loop while no client receives frames: hand
	/// back a frame captured before the pause (so its buffers return at once),
	/// otherwise sleep until a command, demand change or stop wakes the loop
	/// (previously it woke every frame interval to look).
	pub(super) fn wait_paused(
		&self,
		frame_rx: &crate::session::capture::admission::CaptureReceiver,
		wakes: u64,
	) -> Result<crate::session::capture::frame::ExportedFrame, std::sync::mpsc::RecvTimeoutError> {
		let drained = frame_rx.recv_timeout_if(std::time::Duration::ZERO, false);
		if !matches!(drained, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
			return drained;
		}
		self.demand.wait_for_wake(wakes, PAUSED_WAKE_BOUND);
		Err(std::sync::mpsc::RecvTimeoutError::Timeout)
	}

	/// A replay of the last produced frame (static-scene IDR, PyroWave resend)
	/// is allowed only once a fresh capture had `grace` to arrive after media
	/// resumed: the last frame may predate a detach.
	pub(super) fn may_replay(&self, grace: std::time::Duration) -> bool {
		self.wanted() && self.wanted_since.get().is_some_and(|since| since.elapsed() >= grace)
	}
}
