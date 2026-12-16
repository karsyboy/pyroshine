//! The desktop transaction's journal: what to restore, and for which login.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::desktop::audio::AudioSnapshot;
use crate::desktop::{Result, Snapshot, Target, wire};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
	pub uid: u32,
	pub boot: String,
	pub socket: PathBuf,
	pub inode: u64,
	pub session: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Journal {
	pub version: u32,
	pub identity: Identity,
	pub lease: String,
	pub baseline: Snapshot,
	pub targets: Vec<Target>,
	pub audio: Option<AudioSnapshot>,
	pub committed: bool,
	pub active_target: Option<String>,
	#[serde(default)]
	pub client: Option<String>,
	/// Save only a scale belonging to a fully committed client/output pair.
	#[serde(default)]
	pub scale_ready: bool,
}

impl Journal {
	pub fn target(&self, id: &str) -> Option<&Target> {
		self.targets.iter().find(|target| target.id == id)
	}

	/// The output the stream captures, once a capture was committed.
	pub fn active_target(&self) -> Option<&Target> {
		self.target(self.active_target.as_deref()?)
	}
}

pub(super) fn journal_path() -> Result<PathBuf> {
	Ok(dirs::state_dir()
		.ok_or("No user state directory")?
		.join("moonshine/desktop-recovery.json"))
}

pub(super) fn save(path: &std::path::Path, journal: &Journal) -> Result<()> {
	let bytes = serde_json::to_vec(journal).map_err(|e| e.to_string())?;
	if bytes.len() as u64 > wire::MAX_MESSAGE {
		return Err("Desktop recovery journal is too large".into());
	}
	crate::durable::replace(path, &bytes).map_err(|e| e.to_string())
}

pub(super) fn load(path: &std::path::Path) -> Result<Option<Journal>> {
	let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
		Ok(file) => file,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(e.to_string()),
	};
	let mut bytes = Vec::new();
	file.take(wire::MAX_MESSAGE + 1)
		.read_to_end(&mut bytes)
		.map_err(|e| e.to_string())?;
	if bytes.len() as u64 > wire::MAX_MESSAGE {
		return Err("Desktop journal exceeds its size limit".into());
	}
	let journal: Journal =
		serde_json::from_slice(&bytes).map_err(|e| format!("Invalid desktop recovery journal: {e}"))?;
	if journal.version != 1 {
		return Err("Unsupported desktop recovery journal version".into());
	}
	Ok(Some(journal))
}

/// Ask logind for an authoritative list, not just the current graphical
/// login. A transport/permission error or timeout is not evidence of logout.
pub(super) fn logind_login_exists(id: &str) -> Option<bool> {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.ok()?;
	let result = runtime.block_on(async {
		tokio::time::timeout(Duration::from_secs(2), async {
			let bus = zbus::Connection::system().await?;
			let manager = zbus::Proxy::new(
				&bus,
				"org.freedesktop.login1",
				"/org/freedesktop/login1",
				"org.freedesktop.login1.Manager",
			)
			.await?;
			let sessions: Vec<(String, u32, String, String, zbus::zvariant::OwnedObjectPath)> =
				manager.call("ListSessions", &()).await?;
			Ok::<_, zbus::Error>(sessions.iter().any(|(session, ..)| session == id))
		})
		.await
	});
	match result {
		Ok(Ok(exists)) => Some(exists),
		_ => None,
	}
}

/// The same socket path/inode can be reused by the next compositor. A known
/// logind session must be confirmed absent; a live or unknown session cannot
/// be retired solely on the basis of socket metadata. Older journals without
/// a session ID retain the original socket check.
pub(super) fn login_ended(
	recorded: &Identity,
	current: &Identity,
	login_exists: impl FnOnce(&str) -> Option<bool>,
) -> bool {
	if recorded.uid != current.uid {
		return false;
	}
	if recorded.boot != current.boot {
		return true;
	}
	if let Some(session) = &recorded.session {
		return current.session.as_ref() != Some(session) && login_exists(session) == Some(false);
	}
	match std::fs::metadata(&recorded.socket) {
		Ok(metadata) => metadata.ino() != recorded.inode || metadata.uid() != recorded.uid,
		Err(error) => error.kind() == std::io::ErrorKind::NotFound,
	}
}
