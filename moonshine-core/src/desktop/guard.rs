//! Independently supervised owner of the desktop transaction and recovery journal.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::audio::Audio;
use super::native::{Platform, gnome_handoff_configuration, restore_configuration, verify, virtual_output};
use super::wire::{self, Reply, Request};
use super::{DesktopStatus, Result, Snapshot, Target, preferences};

mod journal;
mod process;
mod requests;
mod server;

use self::journal::{Identity, Journal, journal_path, login_ended, save};
pub(super) use self::process::peer;
use self::process::{connection_closed, dead};
pub use self::server::run_guard;

/// What the guard is doing. Clients see it as a string in [`DesktopStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
	/// This desktop cannot be taken over.
	Unsupported,
	Idle,
	Preparing,
	Committing,
	Active,
	/// Streaming, with no client connected until the grace ends.
	Grace,
	Restoring,
	/// A restoration failed. The journal stays, and only another restoration is accepted.
	RecoveryRequired,
}

impl Phase {
	/// The phase of a committed desktop.
	fn streaming(grace_deadline_ms: Option<u64>) -> Self {
		if grace_deadline_ms.is_some() {
			Self::Grace
		} else {
			Self::Active
		}
	}

	fn is_streaming(self) -> bool {
		matches!(self, Self::Active | Self::Grace)
	}

	fn as_str(self) -> &'static str {
		match self {
			Self::Unsupported => "unsupported",
			Self::Idle => "idle",
			Self::Preparing => "preparing",
			Self::Committing => "committing",
			Self::Active => "active",
			Self::Grace => "grace",
			Self::Restoring => "restoring",
			Self::RecoveryRequired => "recovery_required",
		}
	}
}

struct Guard {
	native: Box<dyn Platform>,
	identity: Identity,
	login_exists: fn(&str) -> Option<bool>,
	path: PathBuf,
	desktop: String,
	supported: bool,
	journal: Option<Journal>,
	owner: Option<OwnedFd>,
	owner_connection: Option<UnixStream>,
	owner_pid: i32,
	audio: Option<Audio>,
	phase: Phase,
	error: Option<String>,
	grace_deadline_ms: Option<u64>,
	grace_deadline: Option<Instant>,
	grace_revision: u64,
	last_check: Instant,
	last_topology: Option<Snapshot>,
}

impl Guard {
	fn preferences_path(&self) -> PathBuf {
		self.path.with_file_name("desktop-preferences.json")
	}

	fn saved_scale(&self, client: Option<&str>) -> f64 {
		client
			.and_then(|client| match preferences::scale(&self.preferences_path(), client) {
				Ok(scale) => scale,
				Err(error) => {
					tracing::warn!(%error, "Cannot read Desktop Mode scale preference; using 100%");
					None
				},
			})
			.unwrap_or(1.0)
	}

	fn remember_scale(&self, current: &Snapshot) {
		let Some(journal) = self.journal.as_ref().filter(|j| j.scale_ready) else {
			return;
		};
		let Some(client) = &journal.client else {
			return;
		};
		let Some(target) = journal.active_target() else {
			return;
		};
		let Some(output) = current.outputs.iter().find(|o| o.key == target.output && o.enabled) else {
			return;
		};
		if let Err(error) = preferences::remember(&self.preferences_path(), client, output.scale) {
			// Preferences must not prevent monitor recovery (for example on a full disk).
			tracing::warn!(%error, "Cannot save Desktop Mode scale preference");
		}
	}

	fn persist(&self) -> Result<()> {
		if let Some(journal) = &self.journal {
			save(&self.path, journal)?;
		}
		Ok(())
	}

	fn status(&self) -> DesktopStatus {
		DesktopStatus {
			supported: self.supported,
			desktop: self.desktop.clone(),
			phase: self.phase.as_str().into(),
			reason: self.error.clone(),
			mode: self
				.journal
				.as_ref()
				.and_then(|j| j.active_target().or_else(|| j.targets.last()).map(|t| t.mode.into())),
			grace_deadline_ms: self.grace_deadline_ms,
			audio_remote_only: matches!(
				self.phase,
				Phase::Active | Phase::Grace | Phase::Preparing | Phase::Committing
			) && self.journal.as_ref().is_some_and(|j| j.audio.is_some() && j.committed),
		}
	}

	fn check(&self, lease: &str) -> Result<()> {
		if self.journal.as_ref().is_some_and(|j| j.lease == lease) && self.phase != Phase::RecoveryRequired {
			Ok(())
		} else {
			Err("Desktop lease is stale or requires recovery".into())
		}
	}
	fn apply_verified(&mut self, current: &Snapshot, desired: &Snapshot) -> Result<()> {
		if verify(current, desired).is_err() {
			self.native.apply(desired)?;
			verify(&self.native.snapshot()?, desired)?;
		}
		Ok(())
	}

	/// The capture thread has disconnected the old consumer before Commit.
	/// Ensure a replacement image exists, then close old GNOME producers
	/// before applying the sole-output layout. Retain their journal entries
	/// until the capture thread's normal Retire acknowledgement.
	fn retire_gnome_replacements(&mut self, target: &Target) -> Result<()> {
		let old: Vec<_> = self
			.journal
			.as_ref()
			.ok_or("Desktop lease disappeared")?
			.targets
			.iter()
			.filter(|t| t.id != target.id)
			.cloned()
			.collect();
		if old.is_empty() {
			return Ok(());
		}
		if old.iter().any(|t| t.output.is_empty() || t.output == target.output) {
			return Err("Cannot identify the previous GNOME virtual output".into());
		}
		let owned: Vec<_> = old.iter().map(|t| t.output.clone()).collect();
		let current = self.native.snapshot()?;
		let mut anchor = current
			.outputs
			.iter()
			.find(|o| o.key == target.output)
			.cloned()
			.ok_or("The replacement GNOME virtual output disappeared")?;
		if !anchor.enabled {
			anchor.mode = target.mode;
			let desired = gnome_handoff_configuration(&current, &anchor, &owned)?;
			self.apply_verified(&current, &desired)?;
		}
		self.retire_targets(&old)?;
		let current = self.wait_until_gone(&owned)?;
		if !current.outputs.iter().any(|o| o.key == target.output && o.enabled) {
			return Err("The replacement GNOME virtual output is not active after retiring its predecessor".into());
		}
		Ok(())
	}

	fn restore(&mut self) -> Result<()> {
		let Some(journal) = self.journal.clone() else {
			return Ok(());
		};
		self.phase = Phase::Restoring;
		self.grace_deadline_ms = None;
		self.grace_deadline = None;
		if journal.identity != self.identity {
			if !login_ended(&journal.identity, &self.identity, self.login_exists) {
				return Err("Recovery belongs to a different graphical login; refusing to replay it".into());
			}
			return self.retire_ended_login(&journal);
		}
		let started = Instant::now();
		let mut current = self.native.snapshot()?;
		self.remember_scale(&current);
		let owned = self.owned_outputs(&journal, &current);
		let gnome = self.desktop == "gnome";
		// GNOME must never disable a live virtual monitor via DisplayConfig,
		// even after Commit. If the physical outputs are off, first restore a
		// usable physical image alongside the still-live virtual output(s).
		if gnome
			&& !current
				.outputs
				.iter()
				.any(|o| o.enabled && !owned.contains(&o.key) && !virtual_output(o))
		{
			let (desired, _) = restore_configuration(&current, &journal.baseline, &owned)?;
			let anchor = desired
				.outputs
				.iter()
				.filter(|o| o.enabled && !owned.contains(&o.key) && !virtual_output(o))
				.min_by_key(|o| o.priority != 1)
				.ok_or("No connected physical output is available for GNOME recovery; virtual output retained")?;
			let handoff = gnome_handoff_configuration(&current, anchor, &owned)?;
			self.apply_verified(&current, &handoff)?;
			tracing::info!(output = %anchor.name, "Restored a physical GNOME output before closing virtual captures");
		}
		// Preserve the existing early rollback for uncommitted KDE captures.
		let retire_first = gnome
			|| (!journal.committed
				&& current.outputs.iter().any(|output| {
					output.enabled
						&& journal
							.baseline
							.outputs
							.iter()
							.any(|saved| saved.enabled && saved.key == output.key)
				}));
		if retire_first {
			self.retire_targets(&journal.targets)?;
			current = self.wait_until_gone(&owned)?;
			if gnome {
				// If a failed Prepare did not resolve its output identity, do not
				// clear the journal while an unidentified virtual monitor remains.
				if journal.targets.iter().any(|t| t.output.is_empty())
					&& current
						.outputs
						.iter()
						.any(|o| virtual_output(o) && !journal.baseline.outputs.iter().any(|saved| saved.key == o.key))
				{
					return Err("An unidentified GNOME virtual output remains after closing captures".into());
				}
				tracing::info!("GNOME virtual captures retired; restoring the saved display layout");
			}
		}
		let (mut desired, partial) = restore_configuration(&current, &journal.baseline, &owned)?;
		self.apply_verified(&current, &desired)?;
		self.restore_audio(&journal)?;
		if started.elapsed() >= Duration::from_secs(15) {
			return Err("Desktop restoration exceeded 15 seconds".into());
		}
		if !retire_first {
			self.retire_targets(&journal.targets)?;
		}
		desired.outputs.retain(|o| !owned.contains(&o.key));
		let restored = self.native.snapshot()?;
		verify(&restored, &desired)?;
		if restored.outputs.iter().any(|o| owned.contains(&o.key)) {
			return Err("An owned virtual output remains after closing its capture".into());
		}
		if partial {
			return Err(
				"Available displays were recovered, but saved displays are missing; reconnect them and retry Restore"
					.into(),
			);
		}
		std::fs::remove_file(&self.path).map_err(|e| e.to_string())?;
		crate::durable::sync_parent(&self.path).map_err(|e| e.to_string())?;
		self.finish();
		Ok(())
	}

	/// The virtual outputs this transaction created, as far as they exist.
	fn owned_outputs(&mut self, journal: &Journal, current: &Snapshot) -> Vec<String> {
		journal
			.targets
			.iter()
			.filter_map(|target| {
				if !target.output.is_empty() {
					return Some(target.output.clone());
				}
				self.native
					.resolve_target(target)
					.ok()
					.map(|target| target.output)
					.filter(|key| !key.is_empty())
					.or_else(|| {
						current
							.outputs
							.iter()
							.find(|o| o.key == target.id || o.name == format!("Virtual-Pyroshine-{}", target.id))
							.map(|o| o.key.clone())
					})
			})
			.collect()
	}

	fn retire_targets(&mut self, targets: &[Target]) -> Result<()> {
		for target in targets {
			self.native.retire(&target.id)?;
		}
		Ok(())
	}

	/// Native output removal may arrive after Stop returns. Never send
	/// ApplyMonitorsConfig to disable that still-live virtual output.
	fn wait_until_gone(&mut self, owned: &[String]) -> Result<Snapshot> {
		let deadline = Instant::now() + Duration::from_secs(2);
		loop {
			self.native.pump()?;
			let current = self.native.snapshot()?;
			if !current.outputs.iter().any(|output| owned.contains(&output.key)) {
				return Ok(current);
			}
			if Instant::now() >= deadline {
				return Err("Prepared virtual output is still present after closing its capture".into());
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	fn restore_audio(&mut self, journal: &Journal) -> Result<()> {
		let Some(snapshot) = &journal.audio else {
			return Ok(());
		};
		if self.audio.is_none() {
			self.audio = Some(Audio::connect()?);
		}
		self.audio
			.as_mut()
			.ok_or("Audio recovery is unavailable")?
			.restore(snapshot)
	}

	/// The transaction is over and its journal gone from disk.
	fn finish(&mut self) {
		self.journal = None;
		self.owner = None;
		self.owner_connection = None;
		self.audio = None;
		self.phase = Phase::Idle;
		self.error = None;
	}

	/// A journal from a login whose compositor is gone cannot be replayed: its
	/// virtual outputs died with that compositor, and the compositor's own saved
	/// layout for the physical displays applies again. Return the audio default
	/// (the sound server can outlive a login), then archive the journal so it no
	/// longer blocks Desktop Mode.
	fn retire_ended_login(&mut self, journal: &Journal) -> Result<()> {
		self.restore_audio(journal)?;
		let archive = self.path.with_file_name("desktop-recovery.ended.json");
		std::fs::rename(&self.path, &archive).map_err(|e| e.to_string())?;
		crate::durable::sync_parent(&self.path).map_err(|e| e.to_string())?;
		tracing::warn!(
			archive = %archive.display(),
			"Desktop recovery journal belongs to a login that has ended; archived it without replaying displays"
		);
		self.finish();
		Ok(())
	}

	fn recover(&mut self) {
		if let Err(error) = self.restore() {
			self.phase = Phase::RecoveryRequired;
			self.error = Some(error.clone());
			tracing::error!(%error,"Desktop recovery incomplete; journal and ownership retained");
		}
	}

	fn deliver_reply(&mut self, stream: &mut UnixStream, reply: &Reply, owns_transaction: bool) {
		if wire::write_message(stream, reply).is_err() && owns_transaction {
			// A requester can disappear while Mutter is creating/announcing
			// its node. Its PID may still live: a lost successful reply must
			// roll back the journal rather than wait for process death.
			self.recover();
		}
	}

	/// Follow the desktop: hotplug, sound changes, the owner's death and the end of the grace.
	fn tick(&mut self) {
		if let Err(error) = self.follow_desktop() {
			if self.journal.is_none() {
				self.supported = false;
				self.phase = Phase::Unsupported;
				self.error = Some(error);
			} else if self.phase != Phase::RecoveryRequired {
				self.error = Some(error);
				self.recover();
			}
		}
	}

	fn follow_desktop(&mut self) -> Result<()> {
		self.native.pump()?;
		if self.grace_deadline.is_some_and(|d| Instant::now() >= d) {
			self.restore()?;
		}
		if self.last_check.elapsed() >= Duration::from_millis(500) && self.journal.is_some() {
			self.last_check = Instant::now();
			self.follow_outputs()?;
		}
		let owner_gone =
			self.owner.as_ref().is_some_and(dead) || self.owner_connection.as_ref().is_some_and(connection_closed);
		if owner_gone && self.phase != Phase::RecoveryRequired {
			self.restore()?;
		}
		if self.journal.as_ref().is_some_and(|j| j.committed)
			&& self.phase.is_streaming()
			&& self.audio.as_mut().map(|a| a.changed()).transpose()?.unwrap_or(false)
		{
			self.route_audio()?;
		}
		Ok(())
	}

	/// Displays came or went: retry an incomplete restoration, or move a running stream's
	/// desktop back to its output.
	fn follow_outputs(&mut self) -> Result<()> {
		let current = self.native.snapshot()?;
		let changed = self.last_topology.as_ref().is_none_or(|last| last != &current);
		if changed {
			self.remember_scale(&current);
		}
		self.last_topology = Some(current);
		if self.phase == Phase::RecoveryRequired {
			if changed
				|| self
					.audio
					.as_mut()
					.map(|a| a.take_changed())
					.transpose()?
					.unwrap_or(false)
			{
				self.restore()?;
			}
		} else if changed
			&& self.phase.is_streaming()
			&& let Some(target) = self.journal.as_ref().and_then(|j| j.active_target()).cloned()
		{
			self.native.commit(&target, None)?;
		}
		Ok(())
	}

	/// Move the desktop's sound to the stream, after recording what it was.
	fn route_audio(&mut self) -> Result<()> {
		if let (Some(control), Some(snapshot)) = (&mut self.audio, self.journal.as_mut().and_then(|j| j.audio.as_mut()))
		{
			control.update_snapshot(snapshot)?;
		}
		self.persist()?;
		if let (Some(control), Some(snapshot)) = (&mut self.audio, self.journal.as_ref().and_then(|j| j.audio.as_ref()))
		{
			control.route(snapshot)?;
		}
		Ok(())
	}
}

pub fn status() -> Result<DesktopStatus> {
	wire::ensure()?;
	wire::request(&Request::Status).map(|r| r.status)
}

/// Query an already-running guard without starting a service or replaying recovery.
pub fn status_read_only() -> Result<DesktopStatus> {
	wire::request(&Request::Status).map(|r| r.status)
}

pub fn restore() -> Result<DesktopStatus> {
	wire::ensure()?;
	wire::request(&Request::Restore { lease: None }).map(|r| r.status)
}

pub(crate) fn cleanup_complete() -> Result<()> {
	if !journal_path()?.exists() {
		return Ok(());
	}

	let status = wire::request(&Request::Status)?.status;
	if status.phase == "idle" && !journal_path()?.exists() {
		Ok(())
	} else {
		Err(status.reason.unwrap_or_else(|| "Desktop recovery is incomplete".into()))
	}
}

pub(crate) fn recovery_pending() -> bool {
	journal_path().is_ok_and(|p| p.exists())
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::MetadataExt;

	use super::journal::load;
	use super::*;
	use crate::desktop::Target;
	use crate::desktop::{Mode, Output};
	use std::cell::RefCell;
	use std::rc::Rc;
	struct FakeState {
		current: Snapshot,
		journal: PathBuf,
		fail_prepare: bool,
		fail_commit: bool,
		fail_restore: bool,
		protect_live_virtuals: bool,
		defer_retirement: bool,
		stall_retirement: bool,
		pending_retirement: Vec<String>,
		applied: Vec<Snapshot>,
		retired: Vec<String>,
	}
	struct Fake(Rc<RefCell<FakeState>>);
	impl Platform for Fake {
		fn snapshot(&mut self) -> Result<Snapshot> {
			Ok(self.0.borrow().current.clone())
		}
		fn prepare(&mut self, id: &str, mode: Mode) -> Result<Target> {
			let mut state = self.0.borrow_mut();
			let journal = load(&state.journal)?.expect("journal exists before native mutation");
			assert!(journal.targets.iter().any(|t| t.id == id));
			let mut output = output(id, true);
			output.name = format!("Virtual-{id}");
			output.mode = mode;
			state.current.outputs.push(output);
			if state.fail_prepare {
				return Err("injected prepare failure after output creation".into());
			}
			Ok(Target {
				id: id.into(),
				node_id: 7,
				serial: Some(42),
				observed_mode: Some(mode),
				output: id.into(),
				mode,
			})
		}
		fn resolve_target(&mut self, target: &Target) -> Result<Target> {
			let mut target = target.clone();
			if target.output.is_empty() && self.0.borrow().current.outputs.iter().any(|o| o.key == target.id) {
				target.output = target.id.clone();
			}
			Ok(target)
		}
		fn apply(&mut self, snapshot: &Snapshot) -> Result<()> {
			let mut state = self.0.borrow_mut();
			assert!(state.journal.exists(), "restoration owns a durable journal");
			if state.fail_restore {
				return Err("injected display restore failure".into());
			}
			for desired in &snapshot.outputs {
				if !desired.enabled
					&& state
						.current
						.outputs
						.iter()
						.any(|o| o.key == desired.key && !o.can_disable)
				{
					return Err("attempted to disable an output without Disable capability".into());
				}
			}
			if state.protect_live_virtuals
				&& state
					.current
					.outputs
					.iter()
					.filter(|o| o.enabled && virtual_output(o))
					.any(|o| {
						!snapshot
							.outputs
							.iter()
							.any(|desired| desired.key == o.key && desired.enabled)
					}) {
				return Err("attempted to disable a live GNOME virtual output".into());
			}
			state.applied.push(snapshot.clone());
			state.current = snapshot.clone();
			Ok(())
		}
		fn commit(&mut self, target: &Target, scale: Option<f64>) -> Result<()> {
			let mut state = self.0.borrow_mut();
			let journal = load(&state.journal)?.unwrap();
			assert_eq!(journal.active_target.as_deref(), Some(target.id.as_str()));
			let desired = super::super::native::takeover_configuration(&state.current, target, scale)?;
			if state.protect_live_virtuals
				&& state
					.current
					.outputs
					.iter()
					.any(|o| o.enabled && virtual_output(o) && o.key != target.output)
			{
				return Err("attempted to disable the previous live GNOME virtual output".into());
			}
			state.current = desired;
			if state.fail_commit {
				return Err("injected failure after physical displays disabled".into());
			}
			Ok(())
		}
		fn retire(&mut self, id: &str) -> Result<()> {
			let mut state = self.0.borrow_mut();
			assert!(
				state
					.current
					.outputs
					.iter()
					.any(|o| o.enabled && !o.name.starts_with("Virtual-"))
					|| state.current.outputs.iter().any(|o| o.enabled && o.key != id),
				"never remove the last usable image"
			);
			if state.defer_retirement {
				state.pending_retirement.push(id.into());
			} else {
				state.current.outputs.retain(|o| o.key != id);
			}
			state.retired.push(id.into());
			Ok(())
		}
		fn pump(&mut self) -> Result<()> {
			let mut state = self.0.borrow_mut();
			if !state.stall_retirement {
				let pending = std::mem::take(&mut state.pending_retirement);
				state.current.outputs.retain(|o| !pending.contains(&o.key));
			}
			Ok(())
		}
	}
	fn output(key: &str, enabled: bool) -> Output {
		Output {
			key: key.into(),
			name: key.into(),
			enabled,
			can_disable: true,
			mode: Mode {
				width: 2560,
				height: 1440,
				refresh_millihertz: 144000,
			},
			x: 0,
			y: 0,
			scale: 1.25,
			transform: 0,
			priority: 1,
			group: 1,
			hdr: 0,
			wcg: 0,
			replication: String::new(),
		}
	}
	fn fixture() -> (tempfile::TempDir, Guard, Rc<RefCell<FakeState>>) {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("recovery.json");
		let current = Snapshot {
			outputs: vec![output("DP-1", true)],
			layout_mode: None,
		};
		let state = Rc::new(RefCell::new(FakeState {
			current,
			journal: path.clone(),
			fail_prepare: false,
			fail_commit: false,
			fail_restore: false,
			protect_live_virtuals: false,
			defer_retirement: false,
			stall_retirement: false,
			pending_retirement: Vec::new(),
			applied: Vec::new(),
			retired: Vec::new(),
		}));
		// A real file stands in for the live login's Wayland socket.
		let socket = directory.path().join("wayland-0");
		std::fs::write(&socket, b"").unwrap();
		let metadata = std::fs::metadata(&socket).unwrap();
		let guard = Guard {
			native: Box::new(Fake(state.clone())),
			identity: Identity {
				uid: metadata.uid(),
				boot: "boot".into(),
				socket,
				inode: metadata.ino(),
				session: Some("login".into()),
			},
			login_exists: |_| Some(true),
			path,
			desktop: "test".into(),
			supported: true,
			journal: None,
			owner: None,
			owner_connection: None,
			owner_pid: 0,
			audio: None,
			phase: Phase::Idle,
			error: None,
			grace_deadline_ms: None,
			grace_deadline: None,
			grace_revision: 0,
			last_check: Instant::now(),
			last_topology: None,
		};
		(directory, guard, state)
	}
	fn prepare(guard: &mut Guard) -> Target {
		prepare_client(guard, None)
	}
	fn prepare_client(guard: &mut Guard, client: Option<String>) -> Target {
		guard
			.handle(
				Request::Prepare {
					lease: None,
					mode: Mode {
						width: 1920,
						height: 1080,
						refresh_millihertz: 60000,
					},
					client,
					audio: false,
				},
				std::process::id() as i32,
			)
			.unwrap()
			.unwrap()
	}
	fn commit(guard: &mut Guard, target: &Target) {
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		guard
			.handle(
				Request::Commit {
					lease,
					target: target.id.clone(),
				},
				std::process::id() as i32,
			)
			.unwrap();
	}
	#[test]
	fn non_disableable_virtual_output_is_closed_after_physical_restore() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.can_disable = false;
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert_eq!(guard.phase, Phase::Idle);
		assert_eq!(state.borrow().retired, [target.id]);
	}

	fn gnome_fixture() -> (tempfile::TempDir, Guard, Rc<RefCell<FakeState>>) {
		let (directory, mut guard, state) = fixture();
		guard.desktop = "gnome".into();
		state.borrow_mut().protect_live_virtuals = true;
		(directory, guard, state)
	}

	#[test]
	fn gnome_committed_restore_keeps_virtual_live_until_physical_image_is_verified() {
		let (_directory, mut guard, state) = gnome_fixture();
		{
			let mut state = state.borrow_mut();
			state.current.layout_mode = Some(1);
			state.current.outputs[0].transform = 1;
			state.current.outputs[0].scale = 1.5;
			let mut mirror = state.current.outputs[0].clone();
			mirror.key = "HDMI-1".into();
			mirror.name = mirror.key.clone();
			state.current.outputs.push(mirror);
			state.defer_retirement = true;
		}
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		guard.restore().unwrap();
		let state = state.borrow();
		assert_eq!(state.applied.len(), 2);
		let staged = &state.applied[0];
		let virtual_monitor = staged.outputs.iter().find(|o| o.key == target.output).unwrap();
		assert!(virtual_monitor.enabled);
		assert_eq!(virtual_monitor.x, 960, "rotated 1440px at 150% logical scale");
		assert_eq!(virtual_monitor.priority, 2);
		assert!(
			staged
				.outputs
				.iter()
				.any(|o| o.key == "DP-1" && o.enabled && o.priority == 1)
		);
		assert_eq!(state.current, baseline);
		assert_eq!(state.retired, [target.id]);
		assert!(guard.journal.is_none());
	}

	#[test]
	fn gnome_precommit_restore_closes_producer_without_applying_a_layout() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		guard.restore().unwrap();
		let state = state.borrow();
		assert!(state.applied.is_empty());
		assert_eq!(state.current, baseline);
		assert_eq!(state.retired, [target.id]);
	}

	#[test]
	fn gnome_restore_preserves_virtual_and_journal_without_a_physical_output() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		state.borrow_mut().current.outputs.retain(|o| o.key != "DP-1");
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(guard.path.exists());
		assert!(state.borrow().retired.is_empty());
		let mut physical = baseline.outputs[0].clone();
		physical.enabled = false;
		state.borrow_mut().current.outputs.push(physical);
		guard.restore().unwrap();
		assert!(verify(&state.borrow().current, &baseline).is_ok());
		assert!(guard.journal.is_none());
	}

	#[test]
	fn gnome_failed_handoff_does_not_close_the_only_active_output() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		state.borrow_mut().fail_restore = true;
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(guard.path.exists());
		assert!(state.borrow().retired.is_empty());
		assert!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.any(|o| o.key == target.output && o.enabled)
		);
		state.borrow_mut().fail_restore = false;
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn gnome_handoff_preserves_multiple_owned_virtuals_and_uses_physical_coordinates() {
		let mut physical = output("DP-1", false);
		physical.transform = 3;
		let mut first = output("first", true);
		first.name = "Virtual-first".into();
		first.mode.width = 1920;
		let mut second = first.clone();
		second.key = "second".into();
		second.name = "Virtual-second".into();
		let current = Snapshot {
			outputs: vec![physical.clone(), first, second],
			layout_mode: Some(2),
		};
		let owned = vec!["first".into(), "second".into()];
		let desired = gnome_handoff_configuration(&current, &physical, &owned).unwrap();
		assert!(desired.outputs.iter().all(|o| o.enabled));
		assert_eq!(desired.outputs[1].x, 1440);
		assert_eq!(desired.outputs[2].x, 3360);
		assert_eq!(desired.outputs[2].group, 3);
		assert!(gnome_handoff_configuration(&current, &physical, &owned[..1]).is_err());
	}

	#[test]
	fn gnome_restore_waits_for_removal_and_retains_journal_on_timeout() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		{
			let mut state = state.borrow_mut();
			state.defer_retirement = true;
			state.stall_retirement = true;
		}
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(guard.path.exists());
		assert_eq!(state.borrow().applied.len(), 1);
		assert!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.any(|o| o.key == target.output && o.enabled)
		);
		state.borrow_mut().stall_retirement = false;
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert!(guard.journal.is_none());
	}

	#[test]
	fn gnome_replacement_retires_old_producer_before_sole_output_commit() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let old = prepare(&mut guard);
		commit(&mut guard, &old);
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		let next = guard
			.handle(
				Request::Prepare {
					lease: Some(lease.clone()),
					mode: Mode {
						width: 2560,
						height: 1440,
						refresh_millihertz: 120000,
					},
					client: None,
					audio: false,
				},
				std::process::id() as i32,
			)
			.unwrap()
			.unwrap();
		// Cover a producer that exists but has not enabled its output yet.
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == next.output)
			.unwrap()
			.enabled = false;
		commit(&mut guard, &next);
		assert_eq!(state.borrow().retired.as_slice(), std::slice::from_ref(&old.id));
		assert!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.any(|o| o.key == next.output && o.enabled)
		);
		assert_eq!(guard.journal.as_ref().unwrap().targets.len(), 2);
		guard
			.handle(Request::Retire { lease, target: old.id }, std::process::id() as i32)
			.unwrap();
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn old_journals_default_physical_outputs_to_disableable() {
		let mut value = serde_json::to_value(output("DP-1", true)).unwrap();
		value.as_object_mut().unwrap().remove("can_disable");
		let saved: Output = serde_json::from_value(value).unwrap();
		assert!(saved.can_disable);
	}

	#[test]
	fn verification_restores_fractional_scale_rotation_and_mirror_membership() {
		let mut a = output("DP-1", true);
		a.transform = 1;
		a.scale = 1.5;
		let mut b = a.clone();
		b.key = "HDMI-1".into();
		let saved = Snapshot {
			outputs: vec![a, b],
			layout_mode: Some(1),
		};
		let mut observed = saved.clone();
		for output in &mut observed.outputs {
			output.group = 7;
		}
		assert!(verify(&observed, &saved).is_ok(), "logical IDs can be renumbered");
		observed.outputs[1].group = 8;
		assert!(verify(&observed, &saved).is_err());
		observed = saved.clone();
		observed.outputs[0].scale = 1.0;
		assert!(verify(&observed, &saved).is_err());
		observed = saved.clone();
		observed.layout_mode = Some(2);
		assert!(verify(&observed, &saved).is_err());
	}

	#[test]
	fn requester_disappearing_during_creation_or_after_commit_restores_owned_resources() {
		for committed in [false, true] {
			let (_directory, mut guard, state) = fixture();
			let baseline = state.borrow().current.clone();
			let target = prepare(&mut guard);
			if committed {
				commit(&mut guard, &target);
			}
			let reply = Reply {
				status: guard.status(),
				lease: guard.journal.as_ref().map(|j| j.lease.clone()),
				target: Some(target),
				error: None,
			};
			let (requester, mut responder) = UnixStream::pair().unwrap();
			drop(requester);
			guard.deliver_reply(&mut responder, &reply, true);
			assert_eq!(guard.phase, Phase::Idle);
			assert!(guard.journal.is_none());
			assert_eq!(state.borrow().current, baseline);
		}
	}

	#[test]
	fn discarded_status_reply_cannot_restore_someone_elses_lease() {
		let (_directory, mut guard, _state) = fixture();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		let reply = Reply {
			status: guard.status(),
			lease: None,
			target: None,
			error: None,
		};
		let (requester, mut responder) = UnixStream::pair().unwrap();
		drop(requester);
		guard.deliver_reply(&mut responder, &reply, false);
		assert_eq!(guard.phase, Phase::Active);
		assert!(guard.journal.is_some());
	}

	#[test]
	fn capture_owner_connection_loss_restores_without_daemon_exit() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		let (owner, watcher) = UnixStream::pair().unwrap();
		guard.owner_connection = Some(watcher);
		guard.tick();
		assert!(guard.journal.is_some());
		drop(owner);
		guard.tick();
		assert_eq!(guard.phase, Phase::Idle);
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn takeover_snapshots_before_mutation_and_restores_before_retiring() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		assert!(
			!state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == "DP-1")
				.unwrap()
				.enabled
		);
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert_eq!(state.borrow().retired, vec![target.id]);
		assert!(!guard.path.exists());
		assert_eq!(guard.phase, Phase::Idle);
		guard.restore().unwrap();
	}
	#[test]
	fn desktop_scale_edits_survive_guard_checks_and_hotplug_without_changing_the_baseline() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		for scale in [1.25, 1.75, 2.0, 1.0] {
			{
				let mut state = state.borrow_mut();
				state
					.current
					.outputs
					.iter_mut()
					.find(|o| o.key == target.output)
					.unwrap()
					.scale = scale;
				// Hotplug may re-enable a physical monitor. Enforce takeover
				// without undoing the scale chosen in Display Configuration.
				state
					.current
					.outputs
					.iter_mut()
					.find(|o| o.key == "DP-1")
					.unwrap()
					.enabled = true;
			}
			guard.last_check = Instant::now() - Duration::from_secs(1);
			guard.tick();
			assert_eq!(guard.phase, Phase::Active);
			let observed = state.borrow().current.clone();
			let selected = observed.outputs.iter().find(|o| o.key == target.output).unwrap();
			assert_eq!(selected.scale, scale);
			assert_eq!(selected.mode, target.mode);
			assert!(!observed.outputs.iter().any(|o| o.enabled && o.key != target.output));
			let desired = super::super::native::takeover_configuration(&observed, &target, None).unwrap();
			assert!(
				verify(&observed, &desired).is_ok(),
				"no configuration is needed for a scale-only edit"
			);
			assert_eq!(guard.journal.as_ref().unwrap().baseline, baseline);
		}
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn per_client_scale_survives_restoration_and_replacement_without_changing_physical_scales() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let phone = "a".repeat(64);
		let laptop = "b".repeat(64);
		let target = prepare_client(&mut guard, Some(phone.clone()));
		commit(&mut guard, &target);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			1.0
		);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 2.0;
		// No timer tick: a quick Stop must still save the last chosen scale.
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert_eq!(preferences::scale(&guard.preferences_path(), &phone), Ok(Some(2.0)));
		let target = prepare_client(&mut guard, Some(laptop.clone()));
		commit(&mut guard, &target);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			1.0
		);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 1.25;
		guard.last_check = Instant::now() - Duration::from_secs(1);
		guard.tick();
		assert_eq!(preferences::scale(&guard.preferences_path(), &laptop), Ok(Some(1.25)));
		let replacement = guard
			.handle(
				Request::Prepare {
					lease: Some(guard.journal.as_ref().unwrap().lease.clone()),
					mode: super::super::Mode {
						width: 2560,
						height: 1600,
						refresh_millihertz: 120000,
					},
					audio: false,
					client: None,
				},
				std::process::id() as i32,
			)
			.unwrap()
			.unwrap();
		commit(&mut guard, &replacement);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == replacement.output)
				.unwrap()
				.scale,
			1.25
		);
		guard.restore().unwrap();
		let target = prepare_client(&mut guard, Some(phone));
		commit(&mut guard, &target);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			2.0
		);
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn first_play_can_replace_an_uncommitted_gnome_output_and_select_a_new_client() {
		let (_directory, mut guard, state) = gnome_fixture();
		let baseline = state.borrow().current.clone();
		let old = prepare_client(&mut guard, Some("a".repeat(64)));
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		// Real GNOME Prepare has not resolved the virtual monitor identity yet.
		guard.journal.as_mut().unwrap().targets[0].output.clear();
		guard.persist().unwrap();
		guard
			.handle(
				Request::SelectClient {
					lease: lease.clone(),
					client: "b".repeat(64),
				},
				std::process::id() as i32,
			)
			.unwrap();
		assert!(!guard.journal.as_ref().unwrap().committed);
		assert_eq!(guard.phase, Phase::Preparing);
		assert!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.any(|o| o.key == "DP-1" && o.enabled)
		);
		let next = guard
			.handle(
				Request::Prepare {
					lease: Some(lease.clone()),
					mode: Mode {
						width: 2560,
						height: 1440,
						refresh_millihertz: 60000,
					},
					client: None,
					audio: false,
				},
				std::process::id() as i32,
			)
			.unwrap()
			.unwrap();
		assert_eq!(guard.journal.as_ref().unwrap().targets[0].output, old.output);
		assert!(!guard.journal.as_ref().unwrap().committed);
		commit(&mut guard, &next);
		assert_eq!(state.borrow().retired.as_slice(), std::slice::from_ref(&old.id));
		guard
			.handle(Request::Retire { lease, target: old.id }, std::process::id() as i32)
			.unwrap();
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn a_different_client_resuming_the_retained_output_gets_its_own_scale() {
		let (_directory, mut guard, state) = fixture();
		let phone = "a".repeat(64);
		let laptop = "b".repeat(64);
		let target = prepare_client(&mut guard, Some(phone.clone()));
		commit(&mut guard, &target);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 2.0;
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		let select = |guard: &mut Guard, client: String| {
			guard
				.handle(
					Request::SelectClient {
						lease: lease.clone(),
						client,
					},
					std::process::id() as i32,
				)
				.unwrap();
		};
		select(&mut guard, laptop.clone());
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			1.0
		);
		assert_eq!(preferences::scale(&guard.preferences_path(), &phone), Ok(Some(2.0)));
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 1.5;
		// Same-client reconnect preserves the current choice without reapplying.
		select(&mut guard, laptop.clone());
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			1.5
		);
		select(&mut guard, phone);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			2.0
		);
		assert_eq!(preferences::scale(&guard.preferences_path(), &laptop), Ok(Some(1.5)));
		assert_eq!(guard.journal.as_ref().unwrap().targets.len(), 1);
		guard.phase = Phase::Preparing;
		assert!(
			guard
				.handle(
					Request::SelectClient { lease, client: laptop },
					std::process::id() as i32
				)
				.is_err()
		);
		assert_eq!(
			state
				.borrow()
				.current
				.outputs
				.iter()
				.find(|o| o.key == target.output)
				.unwrap()
				.scale,
			2.0
		);
		guard.restore().unwrap();
	}

	#[test]
	fn failed_profile_application_does_not_replace_a_saved_scale_and_preference_errors_do_not_block_restore() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let client = "a".repeat(64);
		preferences::remember(&guard.preferences_path(), &client, 1.75).unwrap();
		let target = prepare_client(&mut guard, Some(client.clone()));
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		state.borrow_mut().fail_commit = true;
		assert!(
			guard
				.handle(
					Request::Commit {
						lease,
						target: target.id
					},
					std::process::id() as i32
				)
				.is_err()
		);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 3.0;
		guard.recover();
		assert_eq!(guard.phase, Phase::Idle);
		assert_eq!(preferences::scale(&guard.preferences_path(), &client), Ok(Some(1.75)));
		state.borrow_mut().fail_commit = false;
		let target = prepare_client(&mut guard, Some(client.clone()));
		commit(&mut guard, &target);
		state
			.borrow_mut()
			.current
			.outputs
			.iter_mut()
			.find(|o| o.key == target.output)
			.unwrap()
			.scale = 2.0;
		crate::durable::fail_next("rename", libc::EIO);
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert_eq!(preferences::scale(&guard.preferences_path(), &client), Ok(Some(1.75)));
	}
	#[test]
	fn failure_after_output_creation_rolls_back_owned_resources() {
		let (_directory, mut guard, state) = fixture();
		state.borrow_mut().fail_prepare = true;
		assert!(
			guard
				.handle(
					Request::Prepare {
						lease: None,
						mode: Mode {
							width: 1920,
							height: 1080,
							refresh_millihertz: 60000
						},
						client: None,
						audio: false
					},
					std::process::id() as i32
				)
				.is_err()
		);
		guard.recover();
		assert_eq!(guard.phase, Phase::Idle);
		assert_eq!(state.borrow().retired.len(), 1);
	}
	#[test]
	fn failed_commit_and_failed_restore_retain_ownership_until_retry() {
		let (_directory, mut guard, state) = fixture();
		let target = prepare(&mut guard);
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		state.borrow_mut().fail_commit = true;
		assert!(
			guard
				.handle(
					Request::Commit {
						lease,
						target: target.id
					},
					std::process::id() as i32
				)
				.is_err()
		);
		state.borrow_mut().fail_restore = true;
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(guard.path.exists());
		assert!(state.borrow().retired.is_empty());
		state.borrow_mut().fail_restore = false;
		guard.restore().unwrap();
		assert_eq!(guard.phase, Phase::Idle);
	}
	#[test]
	fn replacement_keeps_original_snapshot_and_stale_requests_cannot_change_it() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let first = prepare(&mut guard);
		commit(&mut guard, &first);
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		let next = guard
			.handle(
				Request::Prepare {
					lease: Some(lease.clone()),
					mode: Mode {
						width: 2560,
						height: 1440,
						refresh_millihertz: 120000,
					},
					client: None,
					audio: false,
				},
				std::process::id() as i32,
			)
			.unwrap()
			.unwrap();
		commit(&mut guard, &next);
		guard
			.handle(
				Request::Retire {
					lease: lease.clone(),
					target: first.id,
				},
				std::process::id() as i32,
			)
			.unwrap();
		assert_eq!(guard.journal.as_ref().unwrap().baseline, baseline);
		assert!(
			guard
				.handle(
					Request::Restore {
						lease: Some("old-lease".into())
					},
					std::process::id() as i32
				)
				.is_err()
		);
		assert_eq!(guard.phase, Phase::Active);
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
	}
	#[test]
	fn stale_grace_update_cannot_restore_an_authenticated_reconnect() {
		let (_directory, mut guard, _) = fixture();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		guard
			.handle(
				Request::Grace {
					lease: lease.clone(),
					deadline_ms: None,
					revision: 2,
				},
				std::process::id() as i32,
			)
			.unwrap();
		guard
			.handle(
				Request::Grace {
					lease,
					deadline_ms: Some(0),
					revision: 1,
				},
				std::process::id() as i32,
			)
			.unwrap();
		guard.tick();
		assert_eq!(guard.phase, Phase::Active);
		assert!(guard.journal.is_some());
	}
	#[test]
	fn guard_enforces_grace_even_if_daemon_stops_scheduling() {
		let (_directory, mut guard, _) = fixture();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		let lease = guard.journal.as_ref().unwrap().lease.clone();
		guard
			.handle(
				Request::Grace {
					lease,
					deadline_ms: Some(0),
					revision: 1,
				},
				std::process::id() as i32,
			)
			.unwrap();
		guard.tick();
		assert_eq!(guard.phase, Phase::Idle);
	}
	#[test]
	fn missing_monitor_retains_virtual_output_and_recovers_after_hotplug() {
		let (_directory, mut guard, state) = fixture();
		let physical = state.borrow().current.outputs[0].clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		state.borrow_mut().current.outputs.retain(|o| o.key != physical.key);
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(state.borrow().retired.is_empty());
		state.borrow_mut().current.outputs.push(physical);
		guard.restore().unwrap();
		assert_eq!(guard.phase, Phase::Idle);
	}
	#[test]
	fn guard_restart_recovers_durable_transaction_without_adopting_owner() {
		let (_directory, mut first, state) = fixture();
		let target = prepare(&mut first);
		commit(&mut first, &target);
		let saved = load(&first.path).unwrap().unwrap();
		first.journal = None;
		let mut restarted = Guard {
			native: Box::new(Fake(state.clone())),
			identity: first.identity.clone(),
			login_exists: first.login_exists,
			path: first.path.clone(),
			desktop: "test".into(),
			supported: true,
			journal: Some(saved),
			owner: None,
			owner_connection: None,
			owner_pid: 0,
			audio: None,
			phase: Phase::Idle,
			error: None,
			grace_deadline_ms: None,
			grace_deadline: None,
			grace_revision: 0,
			last_check: Instant::now(),
			last_topology: None,
		};
		restarted.recover();
		assert_eq!(restarted.phase, Phase::Idle);
		assert!(!restarted.path.exists());
	}
	#[test]
	fn cannot_replay_journal_into_another_graphical_login() {
		let (_directory, mut guard, state) = fixture();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		guard.identity.session = Some("another-login".into());
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(state.borrow().retired.is_empty());
	}
	#[test]
	fn journal_from_a_previous_boot_is_archived_without_replay() {
		let (_directory, mut guard, state) = fixture();
		let physical = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		// The reboot ended the compositor and its virtual output.
		state.borrow_mut().current = physical.clone();
		guard.identity.boot = "next-boot".into();
		guard.recover();
		assert_eq!(guard.phase, Phase::Idle);
		assert!(guard.journal.is_none());
		assert!(!guard.path.exists());
		assert!(guard.path.with_file_name("desktop-recovery.ended.json").exists());
		assert!(state.borrow().retired.is_empty());
		assert_eq!(state.borrow().current, physical);
		// Desktop Mode can start again.
		prepare(&mut guard);
	}
	#[test]
	fn journal_from_an_ended_login_in_the_same_boot_is_archived() {
		let (_directory, mut guard, state) = fixture();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		std::fs::remove_file(&guard.identity.socket).unwrap();
		guard.identity.session = Some("next-login".into());
		guard.login_exists = |_| Some(false);
		guard.recover();
		assert_eq!(guard.phase, Phase::Idle);
		assert!(!guard.path.exists());
		assert!(state.borrow().retired.is_empty());
	}
	#[test]
	fn reused_socket_inode_does_not_prevent_retiring_a_confirmed_ended_login() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		commit(&mut guard, &target);
		let recorded = guard.identity.clone();
		guard.identity.session = Some("new-login".into());
		assert_eq!(guard.identity.inode, recorded.inode);
		assert!(!login_ended(&recorded, &guard.identity, |_| None));
		assert!(!login_ended(&recorded, &guard.identity, |_| Some(true)));
		assert!(login_ended(&recorded, &guard.identity, |_| Some(false)));
		guard.login_exists = |_| Some(false);
		state.borrow_mut().current = baseline.clone();
		guard.recover();
		assert_eq!(guard.phase, Phase::Idle);
		assert!(!guard.path.exists());
		assert!(state.borrow().retired.is_empty());
		assert_eq!(state.borrow().current, baseline);
	}

	#[test]
	fn logind_failure_or_live_session_preserves_journal_even_if_socket_is_gone() {
		let (_directory, mut guard, _) = fixture();
		prepare(&mut guard);
		std::fs::remove_file(&guard.identity.socket).unwrap();
		guard.identity.session = Some("next-login".into());
		guard.login_exists = |_| None;
		guard.recover();
		assert_eq!(guard.phase, Phase::RecoveryRequired);
		assert!(guard.path.exists());
		guard.login_exists = |_| Some(true);
		guard.recover();
		assert!(guard.path.exists());
	}

	#[test]
	fn uncommitted_capture_is_retired_without_reapplying_an_unchanged_layout() {
		let (_directory, mut guard, state) = fixture();
		let baseline = state.borrow().current.clone();
		let target = prepare(&mut guard);
		// Applying any configuration would fail; it must not be needed.
		state.borrow_mut().fail_restore = true;
		guard.restore().unwrap();
		assert_eq!(state.borrow().current, baseline);
		assert_eq!(state.borrow().retired, [target.id]);
		assert!(!guard.path.exists());
	}

	#[test]
	fn owner_process_death_restores_without_server_cooperation() {
		let (_directory, mut guard, _) = fixture();
		let mut child = std::process::Command::new("sleep").arg("10").spawn().unwrap();
		let target = guard
			.handle(
				Request::Prepare {
					lease: None,
					mode: Mode {
						width: 1920,
						height: 1080,
						refresh_millihertz: 60000,
					},
					client: None,
					audio: false,
				},
				child.id() as i32,
			)
			.unwrap()
			.unwrap();
		commit(&mut guard, &target);
		child.kill().unwrap();
		child.wait().unwrap();
		guard.tick();
		assert_eq!(guard.phase, Phase::Idle);
	}
	#[test]
	fn unknown_or_corrupt_journal_never_starts_a_new_transaction() {
		let (directory, _, _) = fixture();
		let path = directory.path().join("recovery.json");
		std::fs::write(&path, b"{broken").unwrap();
		assert!(load(&path).is_err());
		std::fs::write(&path, vec![b' '; wire::MAX_MESSAGE as usize + 1]).unwrap();
		assert!(load(&path).is_err());
	}
}
