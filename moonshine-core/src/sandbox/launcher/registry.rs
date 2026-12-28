//! The sandboxes that run, by name, so that any of them can be found and stopped.

use crate::sandbox::devices::DeviceTask;
use crate::sandbox::freezer::{FreezeError, Freezer};
use crate::sandbox::uinput_proxy::UinputProxy;
use crate::sandbox::user_manager::SandboxCgroup;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::{KILL_WAIT, STOP_DEADLINE, StopError};

/// One owner is registered before any host command runs. It is not replaced until cleanup succeeds.
pub(super) struct Running {
	pub(super) init_pid: AtomicU32,
	/// The PID namespace of a sandbox with a home folder of its own.
	pub(super) console: OnceLock<Arc<File>>,
	pub(super) freezer: Freezer,
	pub(super) stop: tokio::sync::watch::Sender<bool>,
	pub(super) done: tokio::sync::watch::Receiver<Option<Result<(), StopError>>>,
}

/// What the sandbox holds on the host, released after it stopped.
#[derive(Default)]
pub(super) struct Resources {
	pub(super) devices: Option<DeviceTask>,
	pub(super) helper: Option<std::process::Child>,
	pub(super) uinput_proxy: Option<UinputProxy>,
	pub(super) cgroup: Option<SandboxCgroup>,
}

impl Resources {
	/// Release on the lifecycle's blocking worker. Attempt every release even after a failure.
	pub(super) fn release(mut self) -> Result<(), StopError> {
		let stopped = self.stop_workers();
		let cgroup_empty = self.cgroup.take().is_none_or(SandboxCgroup::remove);
		if !cgroup_empty {
			Err(StopError::ApplicationNotStopped)
		} else if !stopped {
			Err(StopError::CleanupFailed)
		} else {
			Ok(())
		}
	}

	fn stop_workers(&mut self) -> bool {
		// Kill the helper first: the device thread may be blocked waiting for its reply.
		let helper_stopped = self
			.helper
			.take()
			.is_none_or(|mut helper| terminate_helper(&mut helper));
		let devices_stopped = self.devices.take().is_none_or(DeviceTask::stop);
		let proxy_stopped = self.uinput_proxy.take().is_none_or(UinputProxy::stop);
		helper_stopped && devices_stopped && proxy_stopped
	}
}

impl Drop for Resources {
	fn drop(&mut self) {
		// Fallback for unwinding, not the normal ownership path.
		let _ = self.stop_workers();
		self.cgroup.take();
	}
}

pub(super) fn terminate_helper(helper: &mut std::process::Child) -> bool {
	// Child owns the PID until try_wait reaps it. Do not kill an already reaped PID.
	match helper.try_wait() {
		Ok(Some(_)) => return true,
		Ok(None) => {},
		Err(e) => {
			tracing::error!("Cannot establish sandbox device helper status: {e}");
			return false;
		},
	}
	let _ = helper.kill();
	wait_for_helper_exit(helper, std::time::Instant::now() + KILL_WAIT)
}

pub(super) fn wait_for_helper_exit(helper: &mut std::process::Child, deadline: std::time::Instant) -> bool {
	loop {
		match helper.try_wait() {
			Ok(Some(_)) => return true,
			Ok(None) if std::time::Instant::now() < deadline => {
				std::thread::sleep(Duration::from_millis(10));
			},
			result => {
				tracing::error!(?result, "Sandbox device helper termination could not be established");
				return false;
			},
		}
	}
}

static RUNNING: Mutex<Option<HashMap<String, Arc<Running>>>> = Mutex::new(None);

pub(super) fn registry() -> std::sync::MutexGuard<'static, Option<HashMap<String, Arc<Running>>>> {
	RUNNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn init_pid(name: &str) -> Option<u32> {
	registry()
		.as_ref()
		.and_then(|running| running.get(name))
		.map(|running| running.init_pid.load(Ordering::Acquire))
		.filter(|pid| *pid != 0)
}

/// The PID namespaces of the sandboxes that have a home folder of their own. While one session runs at a
/// time there is none at a launch: the sandbox of the last session was stopped before.
///
/// A process stays in the PID namespace it was born in, or in one below it, whatever it does. So
/// no program can seem to run in one of these sandboxes, or make another program seem to.
#[derive(Default)]
pub(crate) struct ConsoleNamespaces(Vec<Arc<File>>);

pub(crate) fn console_namespaces() -> ConsoleNamespaces {
	let registry = registry();
	let running = registry.iter().flat_map(HashMap::values);
	ConsoleNamespaces(running.filter_map(|running| running.console.get().cloned()).collect())
}

impl ConsoleNamespaces {
	/// Whether the process of the `/proc` folder `process` runs in one of the sandboxes, also in a
	/// container inside of it. `false` when that cannot be told.
	pub(crate) fn hold(&self, process: &Path) -> bool {
		if self.0.is_empty() {
			return false;
		}
		let mut namespace = File::open(process.join("ns/pid")).ok();
		while let Some(current) = namespace {
			if self.0.iter().any(|console| same_file(console, &current)) {
				return true;
			}
			namespace = parent_namespace(&current);
		}
		false
	}
}

fn same_file(a: &File, b: &File) -> bool {
	match (a.metadata(), b.metadata()) {
		(Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
		_ => false,
	}
}

/// The PID namespace around `namespace`. `None` for the one that Pyroshine itself is in, and those
/// beside or around it.
fn parent_namespace(namespace: &File) -> Option<File> {
	/// `_IO(0xb7, 0x2)`, see `ioctl_nsfs(2)`.
	const NS_GET_PARENT: libc::c_ulong = 0xb702;
	// SAFETY: this ioctl takes no argument, and returns a new descriptor or -1.
	let parent = unsafe { libc::ioctl(namespace.as_raw_fd(), NS_GET_PARENT as _) };
	// SAFETY: a new descriptor that nothing else owns.
	(parent >= 0).then(|| unsafe { File::from_raw_fd(parent) })
}

fn find(name: &str) -> Result<Arc<Running>, FreezeError> {
	registry()
		.as_ref()
		.and_then(|running| running.get(name))
		.cloned()
		.ok_or(FreezeError::Unavailable)
}

/// Whether [`pause`] can work. Blocks briefly.
pub(crate) fn pausable(name: &str) -> bool {
	find(name).is_ok_and(|running| running.freezer.available())
}

/// Pause every process of the sandbox; returns how many. Blocks for up to two
/// seconds.
pub(crate) fn pause(name: &str) -> Result<usize, FreezeError> {
	find(name)?.freezer.freeze()
}

/// Let the processes of a paused sandbox run. Blocks.
pub(crate) fn resume(name: &str) -> Result<(), FreezeError> {
	find(name)?.freezer.thaw()
}

pub(super) fn unregister(name: &str, running: &Arc<Running>) {
	let mut registry = registry();
	if let Some(map) = registry.as_mut()
		&& map.get(name).is_some_and(|current| Arc::ptr_eq(current, running))
	{
		map.remove(name);
	}
}

/// Includes preparation, cleanup and failed owners, not just live init processes.
pub(crate) fn is_running(name: &str) -> bool {
	registry().as_ref().is_some_and(|running| running.contains_key(name))
}

/// Join the same completion result from any number of callers. Dropping a waiter cannot cancel
/// cleanup. A failed owner stays registered so another stop cannot report false success.
pub(crate) async fn stop_named(name: &str) -> Result<(), StopError> {
	let running = registry().as_ref().and_then(|running| running.get(name)).cloned();
	let Some(running) = running else {
		return Ok(());
	};
	running.stop.send_replace(true);
	let mut done = running.done.clone();
	let result = tokio::time::timeout(STOP_DEADLINE, done.wait_for(Option::is_some))
		.await
		.map_err(|_| StopError::ApplicationNotStopped)?
		.map_err(|_| StopError::ApplicationNotStopped)?;
	(*result).expect("waited for completion")
}
