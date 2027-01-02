//! Bounded, generation-scoped live encoder controls. The empty hot path is
//! one atomic load; requests and status changes lock only when an update exists.
use crate::session::ids::AuthorizationGeneration;
use serde::Serialize;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::oneshot;

pub(crate) mod abr;
use abr::AbrOwner;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RateState {
	Requested,
	Staged,
	Applied,
	Superseded,
	Stale,
	Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RateUpdate {
	pub generation: AuthorizationGeneration,
	pub requested_bps: u32,
	pub accepted_bps: Option<u32>,
	pub state: RateState,
	/// Encoder display order, before packetization; not the wrapping client index.
	pub first_affected_frame: Option<u64>,
	pub error: Option<String>,
}

struct Command {
	id: u64,
	automatic: bool,
	update: RateUpdate,
	reply: oneshot::Sender<RateUpdate>,
}
#[derive(Default)]
struct State {
	next: u64,
	closed: bool,
	command: Option<Command>,
	status: Option<(u64, RateUpdate)>,
	abr_owner: AbrOwner,
}
impl State {
	fn cancel_automatic(&mut self) {
		if self.command.as_ref().is_some_and(|command| command.automatic)
			&& let Some(mut command) = self.command.take()
		{
			command.update.state = RateState::Superseded;
			self.status = Some((command.id, command.update.clone()));
			let _ = command.reply.send(command.update);
		}
	}
}

struct Shared {
	generation: AtomicU64,
	pending: AtomicBool,
	/// Rate the encoder installed for the current generation; 0 while it
	/// still runs at the negotiated rate.
	applied_bps: AtomicU64,
	state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) struct RateControl(Arc<Shared>);
pub(crate) struct RateReceiver(Arc<Shared>);
pub(crate) struct PendingRate {
	shared: Arc<Shared>,
	command: Option<Command>,
}

pub(crate) fn channel(generation: AuthorizationGeneration) -> (RateControl, RateReceiver) {
	let shared = Arc::new(Shared {
		generation: AtomicU64::new(generation.get()),
		pending: AtomicBool::new(false),
		applied_bps: AtomicU64::new(0),
		state: Mutex::default(),
	});
	(RateControl(shared.clone()), RateReceiver(shared))
}

impl RateControl {
	pub fn request(
		&self,
		generation: AuthorizationGeneration,
		bitrate: u32,
	) -> Result<oneshot::Receiver<RateUpdate>, String> {
		self.request_locked(&mut self.state(), generation, bitrate, false)
	}

	/// The client asks for `bitrate`. From then on the host does not change it
	/// for the network.
	pub fn request_by_client(
		&self,
		generation: AuthorizationGeneration,
		bitrate: u32,
	) -> Result<oneshot::Receiver<RateUpdate>, String> {
		let mut state = self.state();
		let waiting = self.request_locked(&mut state, generation, bitrate, false)?;
		state.abr_owner = AbrOwner::Manual;
		Ok(waiting)
	}

	/// Change the bitrate for the network, unless the client chose one.
	pub fn adapt(&self, generation: AuthorizationGeneration, bitrate: u32) {
		let mut state = self.state();
		if !matches!(state.abr_owner, AbrOwner::Native) {
			return;
		}
		if let Err(error) = self.request_locked(&mut state, generation, bitrate, true) {
			tracing::debug!(%error, "Cannot adapt the bitrate to the network");
		}
	}

	pub fn chosen_by_client(&self, generation: AuthorizationGeneration) -> bool {
		let state = self.state();
		generation.get() == self.0.generation.load(Ordering::Acquire) && !matches!(state.abr_owner, AbrOwner::Native)
	}

	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.state.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn request_locked(
		&self,
		state: &mut State,
		generation: AuthorizationGeneration,
		bitrate: u32,
		automatic: bool,
	) -> Result<oneshot::Receiver<RateUpdate>, String> {
		if bitrate == 0 {
			return Err("live bitrate must be non-zero".into());
		}
		if state.closed {
			return Err("video rate control is closed".into());
		}
		if generation.get() != self.0.generation.load(Ordering::Acquire) {
			return Err("stale video generation".into());
		}
		state.next = state.next.checked_add(1).ok_or("rate request sequence exhausted")?;
		let id = state.next;
		let update = RateUpdate {
			generation,
			requested_bps: bitrate,
			accepted_bps: None,
			state: RateState::Requested,
			first_affected_frame: None,
			error: None,
		};
		let (reply, waiting) = oneshot::channel();
		if let Some(mut old) = state.command.replace(Command {
			id,
			automatic,
			update: update.clone(),
			reply,
		}) {
			old.update.state = RateState::Superseded;
			let _ = old.reply.send(old.update);
		}
		state.status = Some((id, update));
		self.0.pending.store(true, Ordering::Release);
		Ok(waiting)
	}
	/// Rate installed for the current generation, if a request replaced the
	/// negotiated one.
	pub fn applied(&self) -> Option<u32> {
		u32::try_from(self.0.applied_bps.load(Ordering::Acquire))
			.ok()
			.filter(|bps| *bps != 0)
	}
	pub fn status(&self) -> Option<RateUpdate> {
		self.0
			.state
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.status
			.as_ref()
			.map(|(_, update)| update.clone())
	}
}

impl RateReceiver {
	/// The rate that replaced the negotiated one for the current generation.
	pub fn applied(&self) -> Option<u32> {
		RateControl(self.0.clone()).applied()
	}
	pub fn activate(&self, generation: AuthorizationGeneration) {
		let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
		if self.0.generation.swap(generation.get(), Ordering::AcqRel) != generation.get() {
			// A new generation starts at its own negotiated rate.
			self.0.applied_bps.store(0, Ordering::Release);
			state.abr_owner = AbrOwner::Native;
		}
		if state
			.command
			.as_ref()
			.is_some_and(|c| c.update.generation != generation)
			&& let Some(mut command) = state.command.take()
		{
			command.update.state = RateState::Stale;
			let _ = command.reply.send(command.update);
		}
		if state.status.as_ref().is_some_and(|(_, s)| s.generation != generation) {
			state.status = None;
		}
	}
	pub fn take(&self) -> Option<PendingRate> {
		if !self.0.pending.load(Ordering::Acquire) {
			return None;
		}
		let command = {
			let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
			self.0.pending.store(false, Ordering::Release);
			state.command.take()?
		};
		let pending = PendingRate {
			shared: self.0.clone(),
			command: Some(command),
		};
		if pending.generation().get() != self.0.generation.load(Ordering::Acquire) {
			pending.finish(RateState::Stale, None, None);
			return None;
		}
		Some(pending)
	}
}

impl PendingRate {
	pub fn generation(&self) -> AuthorizationGeneration {
		self.command.as_ref().expect("owned rate request").update.generation
	}
	pub fn accepted(&self) -> u32 {
		self.command
			.as_ref()
			.expect("owned rate request")
			.update
			.accepted_bps
			.expect("staged rate")
	}
	pub fn requested(&self) -> u32 {
		self.command.as_ref().expect("owned rate request").update.requested_bps
	}
	pub fn stage(&mut self, accepted: u32) {
		let command = self.command.as_mut().expect("owned rate request");
		command.update.accepted_bps = Some(accepted);
		command.update.state = RateState::Staged;
		let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
		if state.status.as_ref().is_some_and(|(id, _)| *id == command.id) {
			state.status = Some((command.id, command.update.clone()));
		}
	}
	pub fn finish(mut self, result: RateState, frame: Option<u64>, error: Option<String>) {
		let mut command = self.command.take().expect("owned rate request");
		let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
		command.update.state = if command.update.generation.get() == self.shared.generation.load(Ordering::Acquire) {
			result
		} else {
			RateState::Stale
		};
		if command.update.state == RateState::Applied
			&& let Some(accepted) = command.update.accepted_bps
		{
			self.shared.applied_bps.store(u64::from(accepted), Ordering::Release);
		}
		command.update.first_affected_frame = frame;
		command.update.error = error;
		if state.status.as_ref().is_some_and(|(id, _)| *id == command.id) {
			state.status = Some((command.id, command.update.clone()));
		}
		let _ = command.reply.send(command.update);
	}
}
impl Drop for PendingRate {
	fn drop(&mut self) {
		if let Some(mut command) = self.command.take() {
			command.update.state = if command.update.generation.get() == self.shared.generation.load(Ordering::Acquire)
			{
				RateState::Failed
			} else {
				RateState::Stale
			};
			command.update.error = Some("encoder stopped before applying the rate".into());
			let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
			if state.status.as_ref().is_some_and(|(id, _)| *id == command.id) {
				state.status = Some((command.id, command.update.clone()));
			}
			let _ = command.reply.send(command.update);
		}
	}
}
impl Drop for RateReceiver {
	fn drop(&mut self) {
		let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
		state.closed = true;
		if let Some(mut command) = state.command.take() {
			command.update.state = RateState::Failed;
			command.update.error = Some("video encoder is closed".into());
			state.status = Some((command.id, command.update.clone()));
			let _ = command.reply.send(command.update);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_clients_choice_ends_the_adaptation_of_its_generation() {
		let generation = AuthorizationGeneration::new(1);
		let (control, receiver) = channel(generation);
		control.adapt(generation, 8_000_000);
		assert_eq!(receiver.take().unwrap().requested(), 8_000_000);
		assert!(!control.chosen_by_client(generation));
		let _waiting = control.request_by_client(generation, 12_000_000).unwrap();
		control.adapt(generation, 4_000_000);
		assert_eq!(receiver.take().unwrap().requested(), 12_000_000);
		// The next client starts over.
		let next = AuthorizationGeneration::new(2);
		receiver.activate(next);
		control.adapt(next, 5_000_000);
		assert_eq!(receiver.take().unwrap().requested(), 5_000_000);
	}

	#[test]
	fn changes_coalesce_and_apply_only_after_installation() {
		let (control, receiver) = channel(AuthorizationGeneration::new(1));
		let first = control.request(AuthorizationGeneration::new(1), 10_000_000).unwrap();
		let second = control.request(AuthorizationGeneration::new(1), 20_000_000).unwrap();
		assert_eq!(first.blocking_recv().unwrap().state, RateState::Superseded);
		let mut pending = receiver.take().unwrap();
		pending.stage(15_000_000);
		assert_eq!(control.status().unwrap().state, RateState::Staged);
		pending.finish(RateState::Applied, Some(7), None);
		let applied = second.blocking_recv().unwrap();
		assert_eq!(
			(
				applied.requested_bps,
				applied.accepted_bps,
				applied.first_affected_frame
			),
			(20_000_000, Some(15_000_000), Some(7))
		);
		assert_eq!(applied.state, RateState::Applied);
		assert!(receiver.take().is_none());
		assert_eq!(control.applied(), Some(15_000_000));
		receiver.activate(AuthorizationGeneration::new(1));
		assert_eq!(control.applied(), Some(15_000_000), "same generation keeps it");
		receiver.activate(AuthorizationGeneration::new(2));
		assert_eq!(
			control.applied(),
			None,
			"a new generation starts at its negotiated rate"
		);
	}
	#[test]
	fn epochs_close_and_failed_installation_never_report_applied() {
		let (control, receiver) = channel(AuthorizationGeneration::new(1));
		assert!(control.request(AuthorizationGeneration::new(1), 0).is_err());
		let old = control.request(AuthorizationGeneration::new(1), 10).unwrap();
		let mut staged = receiver.take().unwrap();
		staged.stage(10);
		receiver.activate(AuthorizationGeneration::new(2));
		staged.finish(RateState::Applied, Some(9), None);
		assert_eq!(old.blocking_recv().unwrap().state, RateState::Stale);
		assert!(control.request(AuthorizationGeneration::new(1), 10).is_err());
		let failed = control.request(AuthorizationGeneration::new(2), 20).unwrap();
		drop(receiver.take());
		assert_eq!(failed.blocking_recv().unwrap().state, RateState::Failed);
		let closed = control.request(AuthorizationGeneration::new(2), 30).unwrap();
		drop(receiver);
		assert_eq!(closed.blocking_recv().unwrap().state, RateState::Failed);
		assert!(control.request(AuthorizationGeneration::new(2), 10).is_err());
	}
}
