//! What the server may ask of the guard.

use std::time::{Duration, Instant};

use super::journal::Journal;
use super::process::pidfd;
use super::{Guard, Phase};
use crate::desktop::audio::Audio;
use crate::desktop::wire::Request;
use crate::desktop::{Mode, Result, Snapshot, Target, preferences};

const NO_LEASE: &str = "Desktop lease disappeared";

impl Guard {
	pub(super) fn handle(&mut self, request: Request, pid: i32) -> Result<Option<Target>> {
		match request {
			Request::Status => Ok(None),
			Request::Watch { lease } => self.watch(&lease, pid).map(|()| None),
			Request::Restore { lease } => self.restore_lease(lease).map(|()| None),
			Request::Prepare {
				lease,
				mode,
				audio,
				client,
			} => {
				let mode = mode.validate()?;
				let client = client.as_deref().map(preferences::client_key).transpose()?;
				match lease {
					Some(lease) => self.prepare_replacement(&lease)?,
					None => self.take_over(pid, audio, client)?,
				}
				self.add_target(mode).map(Some)
			},
			Request::Commit { lease, target } => self.commit(&lease, &target).map(Some),
			Request::SelectClient { lease, client } => self.select_client(&lease, &client).map(|()| None),
			Request::Retire { lease, target } => self.retire(&lease, &target).map(|()| None),
			Request::Grace {
				lease,
				deadline_ms,
				revision,
			} => self.set_grace(&lease, deadline_ms, revision).map(|()| None),
		}
	}

	fn journal_mut(&mut self) -> Result<&mut Journal> {
		self.journal.as_mut().ok_or_else(|| NO_LEASE.into())
	}

	fn watch(&self, lease: &str, pid: i32) -> Result<()> {
		self.check(lease)?;
		if self.owner_pid != pid {
			return Err("Only the original desktop owner can watch its lease".into());
		}
		Ok(())
	}

	fn restore_lease(&mut self, lease: Option<String>) -> Result<()> {
		let Some(journal) = &self.journal else {
			return Ok(());
		};
		if lease.is_some_and(|lease| journal.lease != lease) {
			return Err("Stale desktop restore request".into());
		}
		self.restore()
	}

	/// Start a transaction: record the desktop as it is before anything changes.
	fn take_over(&mut self, pid: i32, audio: bool, client: Option<String>) -> Result<()> {
		if self.journal.is_some() {
			return Err("Another Desktop Mode session owns the desktop or requires recovery".into());
		}
		let baseline = self.native.snapshot()?;
		check_baseline(&baseline)?;
		let owner = pidfd(pid)?;
		let lease = uuid::Uuid::new_v4().to_string();
		let audio_snapshot = if audio {
			let mut control = Audio::connect()?;
			let snapshot = control.snapshot(&lease)?;
			self.audio = Some(control);
			Some(snapshot)
		} else {
			None
		};
		self.journal = Some(Journal {
			version: 1,
			identity: self.identity.clone(),
			lease,
			baseline,
			targets: Vec::new(),
			audio: audio_snapshot,
			committed: false,
			active_target: None,
			client,
			scale_ready: false,
		});
		self.grace_revision = 0;
		self.owner = Some(owner);
		self.owner_pid = pid;
		self.phase = Phase::Preparing;
		self.error = None;
		self.persist()?;
		if let (Some(control), Some(snapshot)) = (&mut self.audio, self.journal.as_ref().and_then(|j| j.audio.as_ref()))
		{
			control.create(snapshot)?;
		}
		Ok(())
	}

	/// Resolve the prepared GNOME output while it is still the only new virtual.
	fn prepare_replacement(&mut self, lease: &str) -> Result<()> {
		self.check(lease)?;
		if self.desktop == "gnome" && self.journal.as_ref().is_some_and(|j| !j.committed) {
			let journal = self.journal.as_mut().ok_or(NO_LEASE)?;
			for target in &mut journal.targets {
				if target.output.is_empty() {
					*target = self.native.resolve_target(target)?;
					if target.output.is_empty() {
						return Err("Cannot identify the prepared GNOME virtual output".into());
					}
				}
			}
			self.persist()?;
		}
		Ok(())
	}

	/// Create an output to capture. It is in the journal before the compositor creates it, so
	/// that a crash in between still retires it.
	fn add_target(&mut self, mode: Mode) -> Result<Target> {
		self.phase = Phase::Preparing;
		let id = uuid::Uuid::new_v4().to_string();
		self.journal_mut()?.targets.push(Target {
			id: id.clone(),
			node_id: 0,
			serial: None,
			observed_mode: None,
			output: String::new(),
			mode,
		});
		self.persist()?;
		let target = self.native.prepare(&id, mode)?;
		*self
			.journal_mut()?
			.targets
			.last_mut()
			.ok_or("Desktop target disappeared")? = target.clone();
		self.persist()?;
		Ok(target)
	}

	/// The stream captures `target`: move the desktop and its sound there.
	fn commit(&mut self, lease: &str, target: &str) -> Result<Target> {
		self.check(lease)?;
		let current = self.native.snapshot()?;
		self.remember_scale(&current);
		let journal = self.journal.as_ref().ok_or(NO_LEASE)?;
		let scale = journal
			.active_target()
			.and_then(|active| current.outputs.iter().find(|o| o.key == active.output && o.enabled))
			.map(|output| output.scale)
			.unwrap_or_else(|| self.saved_scale(journal.client.as_deref()));
		let target = journal
			.target(target)
			.cloned()
			.ok_or("Unknown desktop capture target")?;
		let target = self.native.resolve_target(&target)?;

		let journal = self.journal.as_mut().ok_or(NO_LEASE)?;
		*journal
			.targets
			.iter_mut()
			.find(|t| t.id == target.id)
			.ok_or("Unknown desktop target")? = target.clone();
		journal.committed = true;
		journal.active_target = Some(target.id.clone());
		journal.scale_ready = false;
		self.phase = Phase::Committing;
		self.route_audio()?;
		if self.desktop == "gnome" {
			self.retire_gnome_replacements(&target)?;
		}
		self.apply_target(&target, scale)?;
		Ok(target)
	}

	/// Another client resumes the session: its own scale applies to the retained output.
	fn select_client(&mut self, lease: &str, client: &str) -> Result<()> {
		self.check(lease)?;
		let client = preferences::client_key(client)?;
		if self
			.journal
			.as_ref()
			.is_some_and(|j| j.client.as_ref() == Some(&client))
		{
			return Ok(());
		}
		if self.phase == Phase::Preparing && self.journal.as_ref().is_some_and(|j| !j.committed) {
			// A client can resume before PLAY commits the display takeover.
			let previous = self.journal_mut()?.client.replace(client);
			if let Err(error) = self.persist() {
				self.journal_mut()?.client = previous;
				return Err(error);
			}
			return Ok(());
		}
		if !self.phase.is_streaming() {
			return Err("A desktop output transition is in progress; retry resume".into());
		}
		let current = self.native.snapshot()?;
		self.remember_scale(&current);
		let scale = self.saved_scale(Some(&client));
		let journal = self.journal_mut()?;
		let target = journal
			.active_target()
			.cloned()
			.ok_or("No active Desktop Mode output")?;
		journal.client = Some(client);
		journal.scale_ready = false;
		self.phase = Phase::Committing;
		self.persist()?;
		self.apply_target(&target, scale)
	}

	/// Make `target` the desktop at `scale`, and record that the scale now belongs to the client.
	fn apply_target(&mut self, target: &Target, scale: f64) -> Result<()> {
		self.native.commit(target, Some(scale))?;
		self.journal_mut()?.scale_ready = true;
		self.persist()?;
		self.phase = Phase::streaming(self.grace_deadline_ms);
		Ok(())
	}

	fn retire(&mut self, lease: &str, target: &str) -> Result<()> {
		self.check(lease)?;
		let journal = self.journal_mut()?;
		if journal.target(target).is_none() || journal.active_target.as_deref() == Some(target) {
			return Err("Cannot retire the active or an unowned desktop output".into());
		}
		self.native.retire(target)?;
		self.journal_mut()?.targets.retain(|t| t.id != target);
		self.persist()
	}

	/// The server announced or cancelled a reconnect grace. Older revisions are ignored: they
	/// can arrive after the client is back.
	fn set_grace(&mut self, lease: &str, deadline_ms: Option<u64>, revision: u64) -> Result<()> {
		self.check(lease)?;
		if revision <= self.grace_revision {
			return Ok(());
		}
		self.grace_revision = revision;
		self.grace_deadline_ms = deadline_ms;
		let now_ms = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default()
			.as_millis()
			.min(u64::MAX as u128) as u64;
		// Convert the display timestamp once. Later wall-clock changes
		// must not extend or shorten the actual reconnect grace.
		self.grace_deadline =
			deadline_ms.map(|d| Instant::now() + Duration::from_millis(d.saturating_sub(now_ms).min(86_400_000)));
		if self.phase != Phase::Preparing {
			self.phase = Phase::streaming(deadline_ms);
		}
		Ok(())
	}
}

/// Only a desktop with a display, and without another program's virtual one, can be taken over.
fn check_baseline(baseline: &Snapshot) -> Result<()> {
	if !baseline.outputs.iter().any(|o| o.enabled) {
		return Err("No active desktop display configuration can be saved".into());
	}
	if baseline
		.outputs
		.iter()
		.any(|o| o.enabled && (o.name.starts_with("Virtual-") || o.key.contains("MetaVendor")))
	{
		return Err("Another virtual desktop output is active; stop its owner before Desktop Mode".into());
	}
	Ok(())
}
