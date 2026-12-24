//! The bounded queue of captured audio frames.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::session::ids::AuthorizationGeneration;

/// One packet of interleaved samples, in the capture's channels.
pub(crate) struct AudioFrame {
	pub buf: Vec<f32>,
	/// The epoch it belongs to.
	pub generation: AuthorizationGeneration,
	/// Capture time in milliseconds since the source started.
	pub capture_ts_ms: u64,
}

/// Bounded `AudioFrame` queue backed by a plain `Mutex` + `Condvar` (no
/// `crossbeam_channel` spin-backoff / `sched_yield` loop). At 200 Hz (5 ms
/// audio ticks), `audio-encode` sleeps directly in futex wait between frames
/// instead of spinning in `Backoff::snooze` and contending on scheduler locks.
pub(super) struct AudioFrameQueueInner {
	buf: VecDeque<AudioFrame>,
	capacity: usize,
	senders: usize,
	receivers: usize,
	recv_waiters: usize,
	send_waiters: usize,
}

pub(crate) struct AudioFrameSender {
	shared: Arc<(Mutex<AudioFrameQueueInner>, Condvar)>,
}

pub(crate) struct AudioFrameReceiver {
	shared: Arc<(Mutex<AudioFrameQueueInner>, Condvar)>,
}

pub(crate) fn audio_frame_channel(capacity: usize) -> (AudioFrameSender, AudioFrameReceiver) {
	let shared = Arc::new((
		Mutex::new(AudioFrameQueueInner {
			buf: VecDeque::with_capacity(capacity),
			capacity,
			senders: 1,
			receivers: 1,
			recv_waiters: 0,
			send_waiters: 0,
		}),
		Condvar::new(),
	));
	(
		AudioFrameSender {
			shared: Arc::clone(&shared),
		},
		AudioFrameReceiver { shared },
	)
}

impl Clone for AudioFrameSender {
	fn clone(&self) -> Self {
		self.shared.0.lock().unwrap().senders += 1;
		Self {
			shared: Arc::clone(&self.shared),
		}
	}
}

impl Drop for AudioFrameSender {
	fn drop(&mut self) {
		let notify = {
			let mut inner = self.shared.0.lock().unwrap();
			inner.senders -= 1;
			inner.senders == 0
		};
		if notify {
			self.shared.1.notify_all();
		}
	}
}

impl AudioFrameSender {
	pub(crate) fn try_send(&self, frame: AudioFrame) -> Result<(), crossbeam_channel::TrySendError<AudioFrame>> {
		let mut inner = self.shared.0.lock().unwrap();
		if inner.receivers == 0 {
			return Err(crossbeam_channel::TrySendError::Disconnected(frame));
		}
		if inner.buf.len() >= inner.capacity {
			return Err(crossbeam_channel::TrySendError::Full(frame));
		}
		inner.buf.push_back(frame);
		let wake = inner.recv_waiters > 0;
		drop(inner);
		if wake {
			self.shared.1.notify_one();
		}
		Ok(())
	}

	#[cfg(test)]
	pub(crate) fn send(&self, frame: AudioFrame) -> Result<(), crossbeam_channel::SendError<AudioFrame>> {
		let mut inner = self.shared.0.lock().unwrap();
		loop {
			if inner.receivers == 0 {
				return Err(crossbeam_channel::SendError(frame));
			}
			if inner.buf.len() < inner.capacity {
				inner.buf.push_back(frame);
				let wake = inner.recv_waiters > 0;
				drop(inner);
				if wake {
					self.shared.1.notify_one();
				}
				return Ok(());
			}
			inner.send_waiters += 1;
			inner = self.shared.1.wait(inner).unwrap();
			inner.send_waiters -= 1;
		}
	}
}

impl Clone for AudioFrameReceiver {
	fn clone(&self) -> Self {
		self.shared.0.lock().unwrap().receivers += 1;
		Self {
			shared: Arc::clone(&self.shared),
		}
	}
}

impl Drop for AudioFrameReceiver {
	fn drop(&mut self) {
		let notify = {
			let mut inner = self.shared.0.lock().unwrap();
			inner.receivers -= 1;
			inner.receivers == 0
		};
		if notify {
			self.shared.1.notify_all();
		}
	}
}

impl AudioFrameReceiver {
	pub(crate) fn try_recv(&self) -> Result<AudioFrame, crossbeam_channel::TryRecvError> {
		let mut inner = self.shared.0.lock().unwrap();
		if let Some(frame) = inner.buf.pop_front() {
			let wake = inner.send_waiters > 0;
			drop(inner);
			if wake {
				self.shared.1.notify_one();
			}
			return Ok(frame);
		}
		if inner.senders == 0 {
			Err(crossbeam_channel::TryRecvError::Disconnected)
		} else {
			Err(crossbeam_channel::TryRecvError::Empty)
		}
	}

	pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<AudioFrame, crossbeam_channel::RecvTimeoutError> {
		let mut inner = self.shared.0.lock().unwrap();
		if let Some(frame) = inner.buf.pop_front() {
			let wake = inner.send_waiters > 0;
			drop(inner);
			if wake {
				self.shared.1.notify_one();
			}
			return Ok(frame);
		}
		if inner.senders == 0 {
			return Err(crossbeam_channel::RecvTimeoutError::Disconnected);
		}
		let deadline = Instant::now() + timeout;
		loop {
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return Err(crossbeam_channel::RecvTimeoutError::Timeout);
			}
			inner.recv_waiters += 1;
			let (mut next, _) = self.shared.1.wait_timeout(inner, remaining).unwrap();
			next.recv_waiters -= 1;
			inner = next;
			if let Some(frame) = inner.buf.pop_front() {
				let wake = inner.send_waiters > 0;
				drop(inner);
				if wake {
					self.shared.1.notify_one();
				}
				return Ok(frame);
			}
			if inner.senders == 0 {
				return Err(crossbeam_channel::RecvTimeoutError::Disconnected);
			}
		}
	}
}
