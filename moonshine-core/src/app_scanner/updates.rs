//! What Steam still has to download for the games in the catalog.
//!
//! The scan of a Steam library reads the manifest of every game anyway, and is
//! repeated when one changed, so a client's request reads no file for this.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;

use serde::Serialize;

/// By the identity in the catalog, such as `steam:620`, or within a unit by the
/// native ID.
pub(crate) type GameUpdates = HashMap<String, GameUpdate>;

/// The download that a game waits for before it can be played.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GameUpdate {
	pub state: UpdateState,
	/// The size of the download, once Steam knows it.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bytes_total: Option<u64>,
	/// How much of it is there; only with the size.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bytes_done: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateState {
	Waiting,
	Updating,
	/// By the user, in Steam.
	Paused,
}

impl GameUpdate {
	/// From a manifest's `StateFlags` (Steam's `EAppState`), `BytesToDownload` and
	/// `BytesDownloaded`.
	pub(crate) fn of(flags: u64, to_download: Option<u64>, downloaded: Option<u64>) -> Option<Self> {
		const UNINSTALLED: u64 = 1;
		const UPDATE_REQUIRED: u64 = 1 << 1;
		const UPDATE_RUNNING: u64 = 1 << 8;
		const UPDATE_PAUSED: u64 = 1 << 9;
		const UPDATE_STARTED: u64 = 1 << 10;
		const UNINSTALLING: u64 = 1 << 11;

		let has = |any: u64| flags & any != 0;
		// The sizes alone say nothing: those of the last download stay.
		if !has(UPDATE_REQUIRED | UPDATE_RUNNING | UPDATE_STARTED) || has(UNINSTALLED | UNINSTALLING) {
			return None;
		}
		// 0 until Steam has compared the versions.
		let bytes_total = to_download.filter(|bytes| *bytes > 0);
		Some(Self {
			state: if has(UPDATE_PAUSED) {
				UpdateState::Paused
			} else if has(UPDATE_RUNNING | UPDATE_STARTED) {
				UpdateState::Updating
			} else {
				UpdateState::Waiting
			},
			bytes_total,
			bytes_done: bytes_total.map(|total| downloaded.unwrap_or(0).min(total)),
		})
	}

	/// The update now. The flags stay as they are when Steam is closed in the middle
	/// of a download, and then nothing goes on.
	pub(crate) fn with_steam(mut self, running: bool) -> Self {
		if self.state == UpdateState::Updating && !running {
			self.state = UpdateState::Waiting;
		}
		self
	}
}

/// Whether this user runs Steam, in a sandbox or not. Reads the names of all processes.
pub(crate) fn steam_runs() -> bool {
	let Ok(processes) = std::fs::read_dir("/proc") else {
		return false;
	};
	// SAFETY: only returns the ID of this process's user.
	let user = unsafe { libc::geteuid() };
	processes.flatten().map(|process| process.path()).any(|process| {
		std::fs::read(process.join("comm")).is_ok_and(|name| name == b"steam\n")
			&& std::fs::metadata(process).is_ok_and(|process| process.uid() == user)
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_flags_say_what_is_left_of_an_update() {
		use UpdateState::{Paused, Updating, Waiting};
		let update = |state, sizes: Option<(u64, u64)>| {
			Some(GameUpdate {
				state,
				bytes_total: sizes.map(|(total, _)| total),
				bytes_done: sizes.map(|(_, done)| done),
			})
		};
		for (flags, total, done, expected) in [
			// Up to date, running and being checked: the sizes are of the last download.
			(4, 100, 100, None),
			(4, 100, 40, None),
			(4 | 64, 100, 100, None),
			(4 | 1 << 17, 0, 0, None),
			(2 | 1, 100, 0, None),
			(2 | 1 << 11, 100, 0, None),
			(4 | 2, 0, 0, update(Waiting, None)),
			(4 | 2, 100, 0, update(Waiting, Some((100, 0)))),
			(4 | 2, 100, 30, update(Waiting, Some((100, 30)))),
			(4 | 2 | 1024, 100, 40, update(Updating, Some((100, 40)))),
			(4 | 256 | 1024 | 1 << 20, 100, 40, update(Updating, Some((100, 40)))),
			// The first download of a game that is in the library already.
			(2 | 1024, 100, 40, update(Updating, Some((100, 40)))),
			(4 | 2 | 512 | 1024, 100, 140, update(Paused, Some((100, 100)))),
		] {
			let found = GameUpdate::of(flags, Some(total), Some(done));
			assert_eq!(found, expected, "{flags}");
		}
		assert_eq!(GameUpdate::of(6, None, Some(3)), update(Waiting, None));

		let updating = GameUpdate::of(1030, Some(100), Some(40)).unwrap();
		assert_eq!(updating.with_steam(true), updating);
		assert_eq!(Some(updating.with_steam(false)), update(Waiting, Some((100, 40))));
		let paused = GameUpdate::of(1542, Some(100), Some(40)).unwrap();
		assert_eq!(paused.with_steam(false), paused);
	}
}
