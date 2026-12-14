//! Per-process GPU time from DRM fdinfo (`/proc/<pid>/fdinfo/<fd>`).
//!
//! Every open DRM file reports its client ID, PCI device and cumulative
//! engine time (`drm-engine-<engine>: <ns> ns`, or `drm-cycles-<engine>`
//! against `drm-total-cycles-<engine>` on xe) together with resident memory;
//! see the kernel's `Documentation/gpu/drm-usage-stats.rst`. Duplicated or
//! inherited descriptors share a client ID and are counted once.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::mem::MaybeUninit;
use std::path::Path;
use std::time::Duration;

use moonshine_management::dto::GpuProcessStats;
use rustix::fs::{RawDir, readlinkat_raw};

use super::{ProcessGroup, process_stats};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counter {
	Nanos(u64),
	Cycles { cycles: u64, total: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Client {
	counters: HashMap<String, Counter>,
	capacity: HashMap<String, u64>,
	vram_bytes: Option<u64>,
}

/// One parsed fdinfo file of a DRM client.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
	client_id: u64,
	pdev: Option<String>,
	client: Client,
}

fn parse(text: &str) -> Option<Entry> {
	let mut client_id = None;
	let mut pdev = None;
	let mut client = Client::default();
	let mut cycles = HashMap::new();
	let mut totals = HashMap::new();
	for line in text.lines() {
		let Some((key, value)) = line.split_once(':') else {
			continue;
		};
		let value = value.trim();
		let number = || value.split_whitespace().next()?.parse::<u64>().ok();
		if key == "drm-client-id" {
			client_id = number();
		} else if key == "drm-pdev" {
			pdev = Some(value.to_string());
		} else if let Some(engine) = key.strip_prefix("drm-engine-capacity-") {
			if let Some(capacity) = number() {
				client.capacity.insert(engine.to_string(), capacity.max(1));
			}
		} else if let Some(engine) = key.strip_prefix("drm-engine-") {
			if let Some(nanos) = number().filter(|_| value.ends_with("ns")) {
				client.counters.insert(engine.to_string(), Counter::Nanos(nanos));
			}
		} else if let Some(engine) = key.strip_prefix("drm-total-cycles-") {
			if let Some(total) = number() {
				totals.insert(engine.to_string(), total);
			}
		} else if let Some(engine) = key.strip_prefix("drm-cycles-") {
			if let Some(count) = number() {
				cycles.insert(engine.to_string(), count);
			}
		} else if key.starts_with("drm-resident-vram")
			&& let Some(bytes) = memory(value)
		{
			client.vram_bytes = Some(client.vram_bytes.unwrap_or(0) + bytes);
		}
	}
	for (engine, count) in cycles {
		if let Some(total) = totals.get(&engine) {
			client.counters.insert(
				engine,
				Counter::Cycles {
					cycles: count,
					total: *total,
				},
			);
		}
	}
	Some(Entry {
		client_id: client_id?,
		pdev,
		client,
	})
}

/// `<n>`, `<n> KiB`, `<n> MiB` or `<n> GiB`.
fn memory(value: &str) -> Option<u64> {
	let mut parts = value.split_whitespace();
	let amount: u64 = parts.next()?.parse().ok()?;
	let unit = match parts.next() {
		None => 1,
		Some("KiB") => 1 << 10,
		Some("MiB") => 1 << 20,
		Some("GiB") => 1 << 30,
		Some(_) => return None,
	};
	Some(amount.saturating_mul(unit))
}

/// Full `/proc/<pid>/fd` scans run on first sight of a PID, while it has no
/// DRM descriptors, whenever a cached descriptor disappears or stops reporting
/// DRM fdinfo, and every `FD_RESCAN_INTERVAL` samples so a long-lived process opening a new DRM
/// device later is still discovered without scanning thousands of non-DRM FDs
/// on every sample.
const FD_RESCAN_INTERVAL: u8 = 10;

struct CachedPid {
	fds: Vec<u32>,
	age: u8,
}

/// Remembers each client's counters and known DRM descriptors between samples.
pub(super) struct Tracker {
	pci_address: Option<String>,
	previous: HashMap<(&'static str, u64), Client>,
	pid_fds: HashMap<u32, CachedPid>,
	path_buf: String,
	text_buf: String,
}

impl Tracker {
	pub(super) fn new(pci_address: Option<String>) -> Self {
		Self {
			pci_address,
			previous: HashMap::new(),
			pid_fds: HashMap::new(),
			path_buf: String::with_capacity(64),
			text_buf: String::with_capacity(1024),
		}
	}

	/// GPU use of each group with a DRM client on this device. Engine shares
	/// need a previous sample `elapsed` ago and are empty on the first.
	pub(super) fn sample(&mut self, groups: &[ProcessGroup], elapsed: Option<Duration>) -> Vec<GpuProcessStats> {
		self.sample_from(Path::new("/proc"), groups, elapsed)
	}

	fn sample_from(
		&mut self,
		proc_root: &Path,
		groups: &[ProcessGroup],
		elapsed: Option<Duration>,
	) -> Vec<GpuProcessStats> {
		let mut seen: HashMap<u64, &'static str> = HashMap::new();
		let mut current: HashMap<(&'static str, u64), Client> = HashMap::new();
		let mut active_pids: HashSet<u32> = HashSet::new();
		let proc_root_str = proc_root.to_string_lossy();
		for group in groups {
			for &pid in &group.pids {
				active_pids.insert(pid);
				let entries = self.read_pid_entries(&proc_root_str, pid);
				for entry in entries {
					if self.pci_address.is_some() && entry.pdev.is_some() && entry.pdev != self.pci_address {
						continue;
					}
					// A client shared between groups is attributed to the first.
					if *seen.entry(entry.client_id).or_insert(group.role) == group.role {
						current.insert((group.role, entry.client_id), entry.client);
					}
				}
			}
		}
		self.pid_fds.retain(|pid, _| active_pids.contains(pid));
		let stats = shares(groups, &self.previous, &current, elapsed);
		self.previous = current;
		stats
	}

	fn read_pid_entries(&mut self, proc_root: &str, pid: u32) -> Vec<Entry> {
		// A process without DRM files is scanned again on every sample: a game
		// often opens its device only after its PID is first seen.
		if let Some(cached) = self.pid_fds.get_mut(&pid)
			&& cached.age < FD_RESCAN_INTERVAL
			&& !cached.fds.is_empty()
		{
			cached.age = cached.age.saturating_add(1);
			let mut entries = Vec::with_capacity(cached.fds.len());
			let mut valid = true;
			for &fd in &cached.fds {
				self.path_buf.clear();
				let _ = write!(&mut self.path_buf, "{proc_root}/{pid}/fdinfo/{fd}");
				if let Some(entry) = read_fdinfo_entry(&self.path_buf, &mut self.text_buf) {
					entries.push(entry);
				} else {
					valid = false;
					break;
				}
			}
			if valid {
				return entries;
			}
		}

		self.path_buf.clear();
		let _ = write!(&mut self.path_buf, "{proc_root}/{pid}");
		let process = Path::new(&self.path_buf);
		let (fds, entries) = scan_drm_entries(process, &mut self.text_buf);
		self.pid_fds.insert(pid, CachedPid { fds, age: 1 });
		entries
	}
}

fn shares(
	groups: &[ProcessGroup],
	previous: &HashMap<(&'static str, u64), Client>,
	current: &HashMap<(&'static str, u64), Client>,
	elapsed: Option<Duration>,
) -> Vec<GpuProcessStats> {
	let elapsed_ns = elapsed.map_or(0, |elapsed| elapsed.as_nanos() as u64);
	groups
		.iter()
		.filter_map(|group| {
			let clients: Vec<_> = current.iter().filter(|((role, _), _)| *role == group.role).collect();
			if clients.is_empty() {
				return None;
			}
			let mut busy: HashMap<String, f64> = HashMap::new();
			let mut vram = None;
			for (key, client) in clients {
				if let Some(bytes) = client.vram_bytes {
					vram = Some(vram.unwrap_or(0) + bytes);
				}
				let Some(before) = previous.get(key) else {
					continue;
				};
				for (engine, counter) in &client.counters {
					let capacity = client.capacity.get(engine).copied().unwrap_or(1) as f64;
					let share = match (before.counters.get(engine), counter) {
						(Some(Counter::Nanos(then)), Counter::Nanos(now)) if elapsed_ns > 0 && now >= then => {
							(now - then) as f64 * 100.0 / elapsed_ns as f64
						},
						(
							Some(Counter::Cycles {
								cycles: then,
								total: then_total,
							}),
							Counter::Cycles { cycles: now, total },
						) if total > then_total && now >= then => (now - then) as f64 * 100.0 / (total - then_total) as f64,
						_ => continue,
					};
					*busy.entry(engine.clone()).or_default() += share / capacity;
				}
			}
			Some(process_stats(group, busy.into_iter().collect(), vram))
		})
		.collect()
}

fn read_fdinfo_entry(path: &str, text_buf: &mut String) -> Option<Entry> {
	let mut file = std::fs::File::open(path).ok()?;
	text_buf.clear();
	file.read_to_string(text_buf).ok()?;
	parse(text_buf)
}

/// The fdinfo and descriptor numbers of every DRM file a process has open.
/// Unreadable processes (exited, or another user's) have none.
fn scan_drm_entries(process: &Path, text_buf: &mut String) -> (Vec<u32>, Vec<Entry>) {
	let Ok(fds) = std::fs::File::open(process.join("fd")) else {
		return (Vec::new(), Vec::new());
	};
	// Games can have thousands of open files. Inspect just the device prefix
	// relative to the directory, without allocating a path or target per fd.
	const DRM: &[u8] = b"/dev/dri/";
	let mut prefix = [0u8; DRM.len()];
	let mut buf = [MaybeUninit::uninit(); 8192];
	let mut dir = RawDir::new(&fds, &mut buf);
	let mut drm_fds = Vec::new();
	let mut entries = Vec::new();
	let mut info_path = String::with_capacity(64);
	let process_str = process.to_string_lossy();
	while let Some(Ok(fd)) = dir.next() {
		let name = fd.file_name();
		if name.to_bytes().starts_with(b".")
			|| readlinkat_raw(&fds, name, &mut prefix) != Ok(DRM.len())
			|| prefix != DRM
		{
			continue;
		}
		if let Ok(number) = name.to_str()
			&& let Ok(fd_num) = number.parse::<u32>()
		{
			info_path.clear();
			let _ = write!(&mut info_path, "{process_str}/fdinfo/{fd_num}");
			if let Some(entry) = read_fdinfo_entry(&info_path, text_buf) {
				drm_fds.push(fd_num);
				entries.push(entry);
			}
		}
	}
	(drm_fds, entries)
}

#[cfg(test)]
fn drm_entries(process: &Path) -> Vec<Entry> {
	let mut text_buf = String::new();
	scan_drm_entries(process, &mut text_buf).1
}

#[cfg(test)]
mod tests {
	use super::*;

	const AMDGPU: &str = "pos:\t0\nflags:\t0100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t64\n\
		drm-pdev:\t0000:03:00.0\npasid:\t63\ndrm-total-vram:\t512 MiB\ndrm-resident-vram:\t256 MiB\n\
		drm-memory-vram:\t262144 KiB\ndrm-engine-gfx:\t1000000 ns\ndrm-engine-enc:\t250000 ns\n";

	const XE: &str = "drm-driver:\txe\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\n\
		drm-resident-vram0:\t4 MiB\ndrm-cycles-rcs:\t1000\ndrm-total-cycles-rcs:\t10000\n\
		drm-cycles-vcs:\t0\ndrm-total-cycles-vcs:\t10000\ndrm-engine-capacity-vcs:\t2\n";

	#[test]
	fn parses_engine_time_and_resident_vram() {
		let entry = parse(AMDGPU).unwrap();
		assert_eq!(entry.client_id, 64);
		assert_eq!(entry.pdev.as_deref(), Some("0000:03:00.0"));
		assert_eq!(
			entry.client.vram_bytes,
			Some(256 << 20),
			"drm-memory-vram is the legacy duplicate"
		);
		assert_eq!(entry.client.counters["gfx"], Counter::Nanos(1_000_000));
		assert_eq!(entry.client.counters["enc"], Counter::Nanos(250_000));

		let entry = parse(XE).unwrap();
		assert_eq!(
			entry.client.counters["rcs"],
			Counter::Cycles {
				cycles: 1000,
				total: 10000
			}
		);
		assert_eq!(entry.client.capacity["vcs"], 2);
		assert_eq!(entry.client.vram_bytes, Some(4 << 20));

		assert!(parse("pos:\t0\nflags:\t02\n").is_none(), "not a DRM file");
	}

	fn group(role: &'static str) -> ProcessGroup {
		ProcessGroup {
			role,
			label: role.into(),
			pids: Vec::new(),
		}
	}

	fn client(counters: &[(&str, Counter)], capacity: &[(&str, u64)]) -> Client {
		Client {
			counters: counters
				.iter()
				.map(|(name, counter)| (name.to_string(), *counter))
				.collect(),
			capacity: capacity
				.iter()
				.map(|(name, value)| (name.to_string(), *value))
				.collect(),
			vram_bytes: Some(1 << 20),
		}
	}

	#[test]
	fn engine_shares_are_counter_deltas_over_the_window() {
		let groups = [group("application"), group("pyroshine")];
		let mut previous = HashMap::new();
		let mut current = HashMap::new();
		// The application's two clients used 0.6 s and 0.2 s of graphics time in one second.
		previous.insert(
			("application", 1),
			client(&[("gfx", Counter::Nanos(1_000_000_000))], &[]),
		);
		current.insert(
			("application", 1),
			client(&[("gfx", Counter::Nanos(1_600_000_000))], &[]),
		);
		previous.insert(("application", 2), client(&[("gfx", Counter::Nanos(0))], &[]));
		current.insert(("application", 2), client(&[("gfx", Counter::Nanos(200_000_000))], &[]));
		// Pyroshine: half of two video engines (cycles, xe) and a client opened in the window.
		previous.insert(
			("pyroshine", 3),
			client(&[("vcs", Counter::Cycles { cycles: 0, total: 1000 })], &[("vcs", 2)]),
		);
		current.insert(
			("pyroshine", 3),
			client(
				&[(
					"vcs",
					Counter::Cycles {
						cycles: 1000,
						total: 2000,
					},
				)],
				&[("vcs", 2)],
			),
		);
		current.insert(("pyroshine", 4), client(&[("vcs", Counter::Nanos(5))], &[]));

		let stats = shares(&groups, &previous, &current, Some(Duration::from_secs(1)));
		assert_eq!(stats.len(), 2);
		assert_eq!(stats[0].role, "application");
		assert_eq!(stats[0].engines.len(), 1);
		assert_eq!(
			(stats[0].engines[0].engine.as_str(), stats[0].engines[0].busy_percent),
			("gfx", 80.0)
		);
		assert_eq!(stats[0].vram_bytes, Some(2 << 20));
		assert_eq!(stats[1].engines[0].busy_percent, 50.0);
		assert_eq!(stats[1].engines[0].class, "video");
		assert_eq!(stats[1].vram_bytes, Some(2 << 20), "a new client counts towards memory");

		let first = shares(&groups, &HashMap::new(), &current, None);
		assert!(
			first.iter().all(|group| group.engines.is_empty()),
			"the first sample has no deltas"
		);
	}

	#[test]
	fn descriptor_scan_checks_the_full_device_prefix_and_rescans_reused_fds() {
		use std::os::unix::fs::symlink;
		let proc = tempfile::tempdir().unwrap();
		let fds = proc.path().join("fd");
		let info = proc.path().join("fdinfo");
		std::fs::create_dir(&fds).unwrap();
		std::fs::create_dir(&info).unwrap();
		for (n, target) in [
			"pipe:[45]",
			"/dev/dri/renderD128",
			"/dev/drivers",
			"/dev/dri",
			"/dev/dri/card0",
		]
		.into_iter()
		.enumerate()
		{
			symlink(target, fds.join(n.to_string())).unwrap();
			if n != 4 {
				std::fs::write(info.join(n.to_string()), AMDGPU).unwrap();
			}
		}
		assert_eq!(drm_entries(proc.path()), [parse(AMDGPU).unwrap()]);
		std::fs::remove_file(fds.join("1")).unwrap();
		symlink("socket:[123]", fds.join("1")).unwrap();
		assert!(drm_entries(proc.path()).is_empty());
		symlink("/dev/dri/card1", fds.join("5")).unwrap();
		std::fs::write(info.join("5"), XE).unwrap();
		assert_eq!(drm_entries(proc.path()), [parse(XE).unwrap()]);
	}

	#[test]
	fn reads_this_process_without_drm_files() {
		let groups = [ProcessGroup {
			role: "pyroshine",
			label: "Pyroshine".into(),
			pids: vec![std::process::id()],
		}];
		let mut tracker = Tracker::new(None);
		assert!(tracker.sample(&groups, None).is_empty());
	}

	#[test]
	fn tracker_caches_drm_fds_rescans_on_invalidation_and_prunes_exited_pids() {
		use std::os::unix::fs::symlink;
		let root = tempfile::tempdir().unwrap();
		let pid_dir = root.path().join("42");
		let fds = pid_dir.join("fd");
		let info = pid_dir.join("fdinfo");
		std::fs::create_dir_all(&fds).unwrap();
		std::fs::create_dir_all(&info).unwrap();
		symlink("/dev/dri/renderD128", fds.join("7")).unwrap();
		std::fs::write(info.join("7"), AMDGPU).unwrap();

		let groups = [ProcessGroup {
			role: "application",
			label: "Game".into(),
			pids: vec![42],
		}];
		let mut tracker = Tracker::new(Some("0000:03:00.0".into()));
		let first = tracker.sample_from(root.path(), &groups, None);
		assert_eq!(first.len(), 1);
		assert_eq!(first[0].vram_bytes, Some(256 << 20));

		// Remove fd/ to prove the next sample reads fdinfo/7 directly from cache.
		std::fs::remove_dir_all(&fds).unwrap();
		let cached = tracker.sample_from(root.path(), &groups, Some(Duration::from_secs(1)));
		assert_eq!(cached.len(), 1);
		assert_eq!(cached[0].vram_bytes, Some(256 << 20));

		// Invalidate fd 7 (non-DRM fdinfo) and add fd 9; tracker must rescan fd/.
		std::fs::create_dir_all(&fds).unwrap();
		std::fs::write(info.join("7"), "pos:\t0\nflags:\t02\n").unwrap();
		symlink("/dev/dri/renderD128", fds.join("9")).unwrap();
		std::fs::write(info.join("9"), AMDGPU).unwrap();
		let rescanned = tracker.sample_from(root.path(), &groups, Some(Duration::from_secs(1)));
		assert_eq!(rescanned.len(), 1);
		assert_eq!(tracker.pid_fds[&42].fds, vec![9]);

		// A process that opens its first DRM device later is found on the next sample.
		let late = root.path().join("43");
		std::fs::create_dir_all(late.join("fd")).unwrap();
		std::fs::create_dir_all(late.join("fdinfo")).unwrap();
		let late_groups = [ProcessGroup {
			role: "application",
			label: "Late".into(),
			pids: vec![43],
		}];
		assert!(tracker.sample_from(root.path(), &late_groups, None).is_empty());
		symlink("/dev/dri/renderD128", late.join("fd/3")).unwrap();
		std::fs::write(late.join("fdinfo/3"), AMDGPU).unwrap();
		assert_eq!(tracker.sample_from(root.path(), &late_groups, None).len(), 1);

		// Exited PID is pruned from the descriptor cache.
		let empty = tracker.sample_from(root.path(), &[], Some(Duration::from_secs(1)));
		assert!(empty.is_empty());
		assert!(tracker.pid_fds.is_empty());
	}
}
