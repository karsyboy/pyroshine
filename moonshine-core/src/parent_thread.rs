//! The thread that starts the programs which must end with Pyroshine.
//!
//! Such a program asks the kernel for a signal when its parent dies (`PR_SET_PDEATHSIG`; bwrap's
//! `--die-with-parent`). The kernel takes the *thread* that started it for the parent, not the
//! process, and the runtime's threads end while Pyroshine runs: one that did blocking work ends
//! after 10 s without any, and a worker becomes such a thread when a task on it writes to the disk
//! (`durable` gives the worker's other tasks to another thread first). A sandbox started by a
//! thread like that was killed with it, in the middle of a game.
//!
//! So these programs are all started by one thread that lives as long as the process.

use std::io;
use std::sync::{OnceLock, mpsc};

use tokio::process::{Child, Command};

type Start = Box<dyn FnOnce() + Send>;

/// Start `command` as a child of the parent thread, for the runtime of the caller, and wait for
/// it: as long as [`Command::spawn`] takes, which the caller's thread would otherwise do itself.
pub(crate) fn spawn(mut command: Command) -> io::Result<Child> {
	let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
	let (started, child) = mpsc::sync_channel(1);
	let start: Start = Box::new(move || {
		// The child is registered with the runtime that waits for it.
		let _runtime = runtime.enter();
		let child = command.spawn();
		// Before the caller goes on: it may hold what the caller wants closed by then.
		drop(command);
		let _ = started.send(child);
	});
	parent()?
		.send(start)
		.map_err(|_| io::Error::other("the parent thread ended"))?;
	child
		.recv()
		.map_err(|_| io::Error::other("the parent thread did not start the program"))?
}

/// The queue of the parent thread, which starts with the first program.
fn parent() -> io::Result<&'static mpsc::Sender<Start>> {
	static PARENT: OnceLock<Result<mpsc::Sender<Start>, io::ErrorKind>> = OnceLock::new();
	PARENT
		.get_or_init(|| {
			let (starts, queue) = mpsc::channel::<Start>();
			std::thread::Builder::new()
				.name("process-parent".into())
				.spawn(move || {
					// `PARENT` keeps the other end, so this ends with the process only. A start
					// that panics must not end it either: its children would get their signal.
					for start in queue {
						let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(start));
					}
				})
				.map(|_| starts)
				.map_err(|error| error.kind())
		})
		.as_ref()
		.map_err(|kind| io::Error::new(*kind, "cannot start the parent thread"))
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;
	use std::time::Duration;

	/// A runtime whose threads end after 50 ms without work, not after 10 s.
	pub(crate) fn short_lived_threads() -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.thread_keep_alive(Duration::from_millis(50))
			.enable_all()
			.build()
			.unwrap()
	}

	/// Long enough for a thread of [`short_lived_threads`] to end, and for the kernel to send
	/// the signal.
	pub(crate) const THREADS_ENDED: Duration = Duration::from_millis(500);

	/// `sleep`, which is killed when its parent dies.
	fn dies_with_its_parent() -> Command {
		let mut command = Command::new("sleep");
		command.arg("30").kill_on_drop(true);
		// SAFETY: only a system call between fork and exec.
		unsafe {
			command.pre_exec(|| match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) {
				0 => Ok(()),
				_ => Err(io::Error::last_os_error()),
			});
		}
		command
	}

	async fn still_runs(mut child: Child) -> bool {
		tokio::time::sleep(THREADS_ENDED).await;
		let runs = child.try_wait().unwrap().is_none();
		child.kill().await.unwrap();
		runs
	}

	#[test]
	fn a_program_outlives_the_blocking_thread_that_asked_for_it() {
		short_lived_threads().block_on(async {
			let child = tokio::task::spawn_blocking(|| spawn(dies_with_its_parent()))
				.await
				.unwrap()
				.unwrap();
			assert!(still_runs(child).await, "the thread's end killed the program");
		});
	}

	/// What happened to a game: the worker that started its sandbox wrote the state afterwards.
	#[test]
	fn a_program_outlives_the_worker_that_asked_for_it_and_then_wrote_to_the_disk() {
		let runtime = short_lived_threads();
		let child = runtime.block_on(async {
			tokio::spawn(async {
				let child = spawn(dies_with_its_parent()).unwrap();
				// As `durable` does. Another thread is the worker afterwards, and this one ends.
				tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(20)));
				child
			})
			.await
			.unwrap()
		});
		assert!(
			runtime.block_on(still_runs(child)),
			"the worker's end killed the program"
		);
	}

	#[tokio::test]
	async fn a_program_that_cannot_start_is_reported() {
		let mut command = Command::new("/nonexistent/program");
		command.kill_on_drop(true);
		assert_eq!(spawn(command).unwrap_err().kind(), io::ErrorKind::NotFound);
	}

	#[test]
	fn a_start_without_a_runtime_is_refused() {
		assert!(spawn(dies_with_its_parent()).is_err());
	}
}
