//! Finds the Steam application a process belongs to, from its process tree
//! (gamescope's `get_appid_from_pid`).

// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::Instant;

pub(super) type AppIdCacheKey = (u32, u64);

pub(super) type AppIdCacheValue = (u32, Instant);

pub(super) type AppIdCache = RwLock<HashMap<AppIdCacheKey, AppIdCacheValue>>;

/// PID → app_id cache keyed on `(pid, starttime)` to avoid stale hits after
/// PID reuse. Processes in a Steam game tree (Steam → reaper → proton → game)
/// are stable, so caching with a short TTL is safe.
static APPID_CACHE: OnceLock<AppIdCache> = OnceLock::new();

/// TTL for cached app_id results — 5 seconds. Processes die and respawn,
/// but within a single gaming session the PIDs are stable.
const APPID_CACHE_TTL_SECS: u64 = 5;

/// Read `/proc/<pid>/stat` to extract the starttime field (field 22).
/// Returns the raw clock ticks since boot — not wall-clock time.
fn get_pid_starttime(pid: u32) -> Option<u64> {
	let stat_path = format!("/proc/{}/stat", pid);
	let proc_stat = std::fs::read_to_string(&stat_path).ok()?;

	// Parse the process name (between first '(' and last ')') and the
	// fields after the closing paren.
	let proc_name_end = proc_stat.rfind(')')?;
	let fields_after = proc_stat[proc_name_end + 2..].split_whitespace().collect::<Vec<&str>>();

	// fields_after[0] = state, [1] = ppid, ..., [19] = starttime (0-indexed: 19)
	// starttime is the 22nd field overall (index 21 in full /proc/pid/stat)
	// but after stripping "name (state ppid ...)", starttime is at index 19.
	fields_after.get(19).and_then(|s| s.parse::<u64>().ok())
}

/// Look up a cached app_id for a PID, respecting (pid, starttime) key and TTL.
/// Removes expired entries on read to prevent unbounded cache growth.
fn cache_get(pid: u32) -> Option<u32> {
	let starttime = get_pid_starttime(pid)?;
	let cache = APPID_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
	let entry = cache.read().unwrap().get(&(pid, starttime)).cloned();
	match entry {
		Some((app_id, time)) if time.elapsed().as_secs() < APPID_CACHE_TTL_SECS => Some(app_id),
		Some(_) => {
			// Entry expired — remove it.
			cache.write().unwrap().remove(&(pid, starttime));
			None
		},
		None => None,
	}
}

/// Store an app_id result in the cache keyed on (pid, starttime).
fn cache_set(pid: u32, app_id: u32) {
	let starttime = get_pid_starttime(pid);
	let mut cache = APPID_CACHE.get_or_init(|| RwLock::new(HashMap::new())).write().unwrap();
	if let Some(start) = starttime {
		cache.insert((pid, start), (app_id, Instant::now()));
	}
}

/// Walk the process tree starting from `pid`, looking for Steam app ID.
/// Detects `SteamLaunch AppId=<N>` and `steamwebhelper --appids=<N>` in
/// `/proc/<pid>/cmdline`. Returns the first matching app ID found, or 0.
///
/// Uses a simple TTL cache to avoid re-reading `/proc/<pid>/cmdline` for
/// the same PID across multiple focus evaluations.
///
/// Gamescope: `get_appid_from_pid()` — walks `/proc/<pid>/stat` to find the
/// parent PID, then reads `/proc/<pid>/cmdline` looking for "SteamLaunch AppId=N".
/// The walk continues through parent processes until the app ID is found or
/// the process tree is exhausted.
pub(super) fn get_appid_from_pid(pid: u32) -> u32 {
	let mut next_pid = pid;

	tracing::trace!(target: "focus", pid, "get_appid_from_pid: starting process tree walk");

	loop {
		// Read /proc/<pid>/stat to get the parent PID.
		let stat_path = format!("/proc/{}/stat", next_pid);
		let proc_stat = match std::fs::read_to_string(&stat_path) {
			Ok(s) => s,
			Err(e) => {
				tracing::trace!(target: "focus", pid = next_pid, err = %e, "get_appid_from_pid: cannot read /proc/<pid>/stat, stopping walk");
				break;
			},
		};

		// Parse the process name (between first '(' and last ')') and the
		// state + parent_pid fields after the closing paren.
		let proc_name_start = match proc_stat.find('(') {
			Some(i) => i + 1,
			None => {
				tracing::warn!(target: "focus", pid = next_pid, "get_appid_from_pid: cannot parse proc name from stat");
				break;
			},
		};
		let proc_name_end = match proc_stat.rfind(')') {
			Some(i) => i,
			None => {
				tracing::warn!(
					target: "focus",
					pid = next_pid,
					"get_appid_from_pid: cannot find end of proc name in stat"
				);
				break;
			},
		};
		let proc_name = &proc_stat[proc_name_start..proc_name_end];

		// Check if this is a init/reaper process (PID 1 or a zombie reaper).
		// Gamescope treats "reaper" specially — it reads cmdline for the
		// actual SteamLaunch detection.
		let state_and_parent = &proc_stat[proc_name_end + 1..];
		// Parse: " state parent_pid ..."
		let parts: Vec<&str> = state_and_parent.split_whitespace().collect();
		if parts.len() < 2 {
			tracing::trace!(
				target: "focus",
				pid = next_pid,
				"get_appid_from_pid: not enough fields in stat, stopping walk"
			);
			break;
		}
		let parent_pid: u32 = match parts[1].parse() {
			Ok(p) => p,
			Err(_) => {
				tracing::trace!(
					target: "focus",
					pid = next_pid,
					"get_appid_from_pid: cannot parse parent_pid, stopping walk"
				);
				break;
			},
		};

		tracing::trace!(target: "focus", pid = next_pid, proc_name = %proc_name, parent_pid, "get_appid_from_pid: walking process");

		// Check cache first — avoids re-reading cmdline for the same PID.
		if let Some(cached) = cache_get(next_pid) {
			if cached != 0 {
				tracing::trace!(target: "focus", pid = next_pid, app_id = cached, "get_appid_from_pid: cache hit");
				return cached;
			}
			// Cache hit with 0 — this PID has no app_id. Skip cmdline read.
			if proc_name == "reaper" {
				break;
			}
			next_pid = parent_pid;
			continue;
		}

		// If this is a reaper process, read its cmdline to find SteamLaunch.
		if proc_name == "reaper" {
			let cmdline_path = format!("/proc/{}/cmdline", next_pid);
			if let Ok(cmdline) = std::fs::read(&cmdline_path) {
				let app_id = scan_cmdline_for_app_id(&cmdline);
				if app_id != 0 {
					cache_set(next_pid, app_id);
					tracing::debug!(target: "focus", pid = next_pid, app_id, "get_appid_from_pid: found app_id in reaper");
					return app_id;
				}
			}
			cache_set(next_pid, 0); // Cache miss result
			break;
		}

		// Steam client processes (BPM/overlay) have no game reaper; gamescope
		// derives their app id (769) from the cgroup scope. Detect by name.
		if proc_name == "steam" || proc_name == "steamwebhelper" {
			tracing::debug!(target: "focus", pid = next_pid, proc_name = %proc_name, "get_appid_from_pid: Steam client process -> app 769");
			return crate::session::compositor::x11_focus::STEAM_BIG_PICTURE_APPID;
		}

		// If parent_pid is -1 or 0, we've reached the top of the tree.
		if parent_pid == 0 || parent_pid == u32::MAX {
			tracing::trace!(target: "focus", pid = next_pid, "get_appid_from_pid: reached root of process tree");
			break;
		}

		// Guard against PID 1 self-parenting (possible in PID namespaces).
		// On normal Linux PID 1 has parent 0, but in containers with PID
		// namespaces PID 1's parent can be itself — which would cause an
		// infinite loop since next_pid would stay 1 forever.
		if next_pid == 1 {
			tracing::trace!(target: "focus", pid = next_pid, "get_appid_from_pid: reached PID 1, stopping walk");
			break;
		}

		// Check the current process's cmdline for SteamLaunch or steamwebhelper.
		let cmdline_path = format!("/proc/{}/cmdline", next_pid);
		if let Ok(cmdline) = std::fs::read(&cmdline_path) {
			let app_id = scan_cmdline_for_app_id(&cmdline);
			if app_id != 0 {
				cache_set(next_pid, app_id);
				tracing::debug!(target: "focus", pid = next_pid, app_id, "get_appid_from_pid: found app_id");
				return app_id;
			}
		}
		cache_set(next_pid, 0); // Cache miss result

		// Walk up to the parent process.
		next_pid = parent_pid;
	}

	tracing::debug!(target: "focus", "get_appid_from_pid: no app_id found, returning 0");
	0
}

/// The PID a process knows itself by: the last `NSpid` entry of
/// `/proc/<pid>/status`, its PID in its own namespace. A process in the
/// application sandbox, and the sandboxed Steam with it, see each other by
/// these numbers, not by the compositor's. 0 when the process is gone.
pub(super) fn pid_in_own_namespace(pid: u32) -> u32 {
	std::fs::read_to_string(format!("/proc/{pid}/status"))
		.ok()
		.and_then(|status| own_namespace_pid(&status))
		.unwrap_or(0)
}

/// The last `NSpid` entry of a `/proc/<pid>/status` text.
fn own_namespace_pid(status: &str) -> Option<u32> {
	status
		.lines()
		.find_map(|line| line.strip_prefix("NSpid:"))?
		.split_whitespace()
		.next_back()?
		.parse()
		.ok()
}

/// Scan a null-byte-separated cmdline for Steam app ID.
/// Detects two patterns:
///   - `SteamLaunch AppId=<N>` — classic Steam launch
///   - `--appids=<N>` — Proton steamwebhelper launch
///
/// Accepts raw bytes because `/proc/<pid>/cmdline` is not guaranteed UTF-8.
fn scan_cmdline_for_app_id(cmdline: &[u8]) -> u32 {
	let mut found_steam_launch = false;
	let mut app_id: u32 = 0;

	for part in cmdline.split(|&b| b == b'\0') {
		// Check for --appids= BEFORE "--" break — --appids= may appear
		// after "--" in some launchers (e.g., "steamwebhelper -- --appids=12345").
		if let Some(ids_str) = part.strip_prefix(b"--appids=") {
			// Proton steamwebhelper: --appids=<N> or --appids=<N>,<N>...
			for id_str in ids_str.split(|&b| b == b',') {
				if let Ok(s) = std::str::from_utf8(id_str.trim_ascii())
					&& let Ok(id) = s.parse::<u32>()
					&& id != 0
				{
					app_id = id;
					break;
				}
			}
			if app_id != 0 {
				break;
			}
		}

		if part == b"SteamLaunch" {
			found_steam_launch = true;
		} else if found_steam_launch
			&& part.starts_with(b"AppId=")
			&& let Some(id_str) = part.strip_prefix(b"AppId=")
			&& let Ok(s) = std::str::from_utf8(id_str.trim_ascii())
			&& let Ok(id) = s.parse::<u32>()
			&& id != 0
		{
			app_id = id;
			break;
		}
		// Also detect standalone AppId=<N> without SteamLaunch prefix
		// (some launchers may use just AppId=N directly).
		if part.starts_with(b"AppId=")
			&& let Some(id_str) = part.strip_prefix(b"AppId=")
			&& let Ok(s) = std::str::from_utf8(id_str.trim_ascii())
			&& let Ok(id) = s.parse::<u32>()
			&& id != 0
			&& app_id == 0
		{
			app_id = id;
		}
		// Note: we do NOT break on "--" because --appids= can appear
		// after "--" in some launchers (e.g., "steamwebhelper -- --appids=12345").
		// Since we only look for specific patterns (SteamLaunch, --appids=),
		// ignoring arbitrary args after "--" is harmless.
	}

	if app_id == 0 {
		// Replace null bytes with spaces for readable debug output.
		let readable: Vec<u8> = cmdline.iter().map(|&b| if b == b'\0' { b' ' } else { b }).collect();
		let readable = String::from_utf8_lossy(&readable);
		tracing::debug!(target: "focus", cmdline = %readable, "scan_cmdline_for_app_id: no app_id found in cmdline");
	}

	app_id
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn own_namespace_pid_is_the_last_nspid_entry() {
		let sandboxed = "Name:\tWow.exe\nTgid:\t371234\nPid:\t371234\nNSpid:\t371234\t4912\nPPid:\t1\n";
		assert_eq!(own_namespace_pid(sandboxed), Some(4912));
		assert_eq!(own_namespace_pid("Name:\tsh\nNSpid:\t1234\n"), Some(1234));
		assert_eq!(own_namespace_pid("Name:\tsh\nPid:\t1234\n"), None);
		assert_eq!(pid_in_own_namespace(std::process::id()), {
			let status = std::fs::read_to_string("/proc/self/status").unwrap();
			own_namespace_pid(&status).unwrap()
		});
	}

	// ---- cmdline scanning tests (T1) ----

	#[test]
	fn test_steam_launch_app_id() {
		assert_eq!(scan_cmdline_for_app_id(b"SteamLaunch\0AppId=12345"), 12345);
	}

	#[test]
	fn test_appids_flag() {
		assert_eq!(scan_cmdline_for_app_id(b"--appids=67890"), 67890);
	}

	#[test]
	fn test_appids_multiple_returns_first_nonzero() {
		assert_eq!(scan_cmdline_for_app_id(b"--appids=12345,67890"), 12345);
	}

	#[test]
	fn test_appids_after_double_dash() {
		// C3 fix: --appids= after -- should be detected
		assert_eq!(scan_cmdline_for_app_id(b"steamwebhelper\0--\0--appids=11111"), 11111);
	}

	#[test]
	fn test_steam_launch_no_app_id() {
		assert_eq!(scan_cmdline_for_app_id(b"SteamLaunch"), 0);
	}

	#[test]
	fn test_empty_cmdline() {
		assert_eq!(scan_cmdline_for_app_id(b""), 0);
	}

	#[test]
	fn test_app_id_zero_skipped() {
		assert_eq!(scan_cmdline_for_app_id(b"AppId=0"), 0);
	}

	#[test]
	fn test_steam_launch_with_app_id_zero_skipped() {
		// SteamLaunch followed by AppId=0 should return 0
		assert_eq!(scan_cmdline_for_app_id(b"SteamLaunch\0AppId=0"), 0);
	}

	#[test]
	fn test_appids_with_zero_and_nonzero() {
		// --appids=0,12345 should return 12345 (first non-zero)
		assert_eq!(scan_cmdline_for_app_id(b"--appids=0,12345"), 12345);
	}

	#[test]
	fn test_realistic_steam_cmdline() {
		let cmdline = b"/usr/bin/steamwebhelper\0--no-sandbox\0--appids=1091500";
		assert_eq!(scan_cmdline_for_app_id(cmdline), 1091500);
	}

	#[test]
	fn test_realistic_proton_cmdline() {
		let cmdline = b"/usr/bin/steam\0SteamLaunch\0--\0AppId=1172470\0--\0start";
		assert_eq!(scan_cmdline_for_app_id(cmdline), 1172470);
	}

	#[test]
	fn test_non_utf8_cmdline() {
		// Non-UTF8 bytes should not cause a panic — the scanner works on raw bytes.
		let cmdline = b"someproc\0\xff\xfe\0AppId=42424";
		assert_eq!(scan_cmdline_for_app_id(cmdline), 42424);
	}
}
