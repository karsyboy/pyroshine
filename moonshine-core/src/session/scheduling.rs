//! What the stream's threads ask of the scheduler. Nothing here needs a privilege.
//!
//! Beside a game that uses every CPU, a thread that wakes up often waits until
//! a running thread's slice is over. A thread with a shorter slice of its own
//! runs earlier (EEVDF, Linux 6.12 and later); its share of the CPU stays the
//! same. An older kernel has no such slice, and nothing changes there.
//!
//! The slice has to suit what the thread computes per wakeup. Once it is used
//! up, the thread waits for the game again, in the middle of its work or at its
//! next wakeup. Beside 16 busy threads a 300 µs job took longer with a slice of
//! 100 µs than with the kernel's default, and the compositor captured later.
//! The packetizer has the short one although it can work longer: what it gains
//! when an encoded frame arrives is more than what it loses while it works.

use std::io;
use std::sync::Once;
use std::time::Duration;

/// For threads that pass something on: a packet group, an input event, a piece
/// of sound. The shortest slice Linux grants.
const HAND_OVER: Duration = Duration::from_micros(100);
/// For threads that have more to do per wakeup.
const WORK: Duration = Duration::from_millis(1);

/// Run the calling thread soon after it wakes up. For the first line of a
/// thread that frames, sound or input wait for.
///
/// Threads and processes it starts get the kernel's default slice again, so
/// Xwayland and the application do not compete with the stream on its terms.
/// They do not inherit a priority that somebody raises later either.
pub(crate) fn wake_early() {
	ask(|attributes| with_slice(attributes, HAND_OVER));
}

/// [`wake_early`] for a thread that works longer per wakeup, such as the one
/// that captures and the one that encodes.
pub(crate) fn wake_early_to_work() {
	ask(|attributes| with_slice(attributes, WORK));
}

/// Run the async runtime's threads, its blocking ones included, soon after they
/// wake up. They take in the client's packets: keyboard, mouse and controller
/// input comes through them.
pub fn wake_early_on_the_runtime() {
	ask(for_the_runtime);
}

/// [`wake_early`], and end the calling thread's sleeps on time: Linux
/// otherwise lets each one last up to 50 µs longer to save wakeups.
///
/// Timer slack passes to everything the thread starts, so only a thread that
/// starts nothing may use this.
pub(crate) fn wake_on_time() {
	static REFUSED: Once = Once::new();
	wake_early();
	// SAFETY: changes only the calling thread's timer slack. The kernel takes
	// an unsigned long; 0 would mean the default, so 1 ns is the shortest.
	let result = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong) };
	report(&REFUSED, "exact timers", outcome(result.into()));
}

/// The attributes that give a thread `slice`, or `None` to leave it alone.
fn with_slice(mut attributes: libc::sched_attr, slice: Duration) -> Option<libc::sched_attr> {
	let slice = slice.as_nanos() as u64;
	// Only ordinary threads have a slice. A thread that somebody gave another
	// policy, for example a real-time one, keeps it. A kernel without custom
	// slices reports 0.
	if attributes.sched_policy != libc::SCHED_OTHER as u32 || attributes.sched_runtime <= slice {
		return None;
	}
	attributes.sched_runtime = slice;
	// The kernel would reset a raised priority along with the slice. Where the
	// whole service has one (NixOS), Xwayland keeps it, because the game does.
	if attributes.sched_nice >= 0 {
		attributes.sched_flags |= libc::SCHED_FLAG_RESET_ON_FORK as u64;
	}
	Some(attributes)
}

/// [`with_slice`] for a thread that also starts the application. With a raised
/// priority the application would inherit the short slice.
fn for_the_runtime(attributes: libc::sched_attr) -> Option<libc::sched_attr> {
	if attributes.sched_nice < 0 {
		return None;
	}
	with_slice(attributes, WORK)
}

/// Apply what `decide` makes of the calling thread's attributes.
fn ask(decide: impl FnOnce(libc::sched_attr) -> Option<libc::sched_attr>) {
	static REFUSED: Once = Once::new();
	let result = attributes_of(0).and_then(|attributes| match decide(attributes) {
		// SAFETY: a valid `sched_attr` with its size, for the calling thread.
		Some(attributes) => outcome(unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attributes, 0) }),
		None => Ok(()),
	});
	report(&REFUSED, "a short scheduler slice", result);
}

/// The scheduling attributes of a thread, 0 for the calling one. Setting them
/// replaces all of them, the nice value included.
fn attributes_of(thread: libc::pid_t) -> io::Result<libc::sched_attr> {
	// SAFETY: `sched_attr` is plain integers.
	let mut attributes: libc::sched_attr = unsafe { std::mem::zeroed() };
	let size = std::mem::size_of::<libc::sched_attr>() as u32;
	// SAFETY: the kernel writes at most `size` bytes to a buffer of that size.
	let result = unsafe { libc::syscall(libc::SYS_sched_getattr, thread, &raw mut attributes, size, 0) };
	outcome(result).map(|()| attributes)
}

fn outcome(result: libc::c_long) -> io::Result<()> {
	if result == 0 {
		Ok(())
	} else {
		Err(io::Error::last_os_error())
	}
}

/// A refusal costs only the improvement. Every thread would be refused for the
/// same reason, so log it once per request. The runtime's first threads start
/// before anything is logged: they leave it to the next thread that asks.
fn report(refused: &Once, what: &str, result: io::Result<()>) {
	if let Err(error) = result
		&& tracing::enabled!(tracing::Level::INFO)
	{
		refused.call_once(|| {
			tracing::info!(%error, "The kernel refused the stream's threads {what}; beside a game that uses the whole processor the stream may be less steady");
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const DEFAULT: u64 = 2_800_000;

	fn thread(policy: libc::c_int, nice: i32, slice: u64) -> libc::sched_attr {
		// SAFETY: `sched_attr` is plain integers.
		let mut attributes: libc::sched_attr = unsafe { std::mem::zeroed() };
		attributes.sched_policy = policy as u32;
		attributes.sched_nice = nice;
		attributes.sched_runtime = slice;
		attributes
	}

	fn resets_on_fork(attributes: &libc::sched_attr) -> bool {
		attributes.sched_flags & libc::SCHED_FLAG_RESET_ON_FORK as u64 != 0
	}

	/// The slice of a thread or process; 0 on a kernel without custom slices.
	fn slice_of(id: i32) -> u64 {
		attributes_of(id).unwrap().sched_runtime
	}

	fn timer_slack() -> i32 {
		// SAFETY: reads the calling thread's timer slack.
		unsafe { libc::prctl(libc::PR_GET_TIMERSLACK) }
	}

	#[test]
	fn an_ordinary_thread_gets_the_slice_for_itself_alone() {
		for nice in [0, 10] {
			let asked = with_slice(thread(libc::SCHED_OTHER, nice, DEFAULT), HAND_OVER).unwrap();
			assert_eq!(asked.sched_runtime, 100_000);
			assert_eq!(asked.sched_nice, nice);
			assert_eq!(asked.sched_policy, libc::SCHED_OTHER as u32);
			assert!(resets_on_fork(&asked));
		}
	}

	#[test]
	fn a_raised_priority_stays_with_what_the_thread_starts() {
		let asked = with_slice(thread(libc::SCHED_OTHER, -10, DEFAULT), HAND_OVER).unwrap();
		assert_eq!((asked.sched_runtime, asked.sched_nice), (100_000, -10));
		assert!(!resets_on_fork(&asked));
	}

	#[test]
	fn a_slice_is_never_made_longer() {
		assert!(with_slice(thread(libc::SCHED_OTHER, 0, 700_000), WORK).is_none());
		assert!(with_slice(thread(libc::SCHED_OTHER, 0, 100_000), HAND_OVER).is_none());
	}

	#[test]
	fn a_kernel_without_slices_is_left_alone() {
		assert!(with_slice(thread(libc::SCHED_OTHER, 0, 0), HAND_OVER).is_none());
	}

	#[test]
	fn other_policies_are_left_alone() {
		for policy in [libc::SCHED_FIFO, libc::SCHED_RR, libc::SCHED_BATCH, libc::SCHED_IDLE] {
			assert!(with_slice(thread(policy, 0, DEFAULT), HAND_OVER).is_none());
		}
	}

	#[test]
	fn the_runtime_asks_only_where_the_application_cannot_inherit_it() {
		let asked = for_the_runtime(thread(libc::SCHED_OTHER, 0, DEFAULT)).unwrap();
		assert_eq!(asked.sched_runtime, 1_000_000);
		assert!(resets_on_fork(&asked));
		assert!(for_the_runtime(thread(libc::SCHED_OTHER, -10, DEFAULT)).is_none());
		assert!(for_the_runtime(thread(libc::SCHED_OTHER, 0, 0)).is_none());
	}

	#[test]
	fn a_refusal_waits_for_somebody_to_read_it() {
		let refused = Once::new();
		let refuse = || report(&refused, "a test", Err(io::Error::from_raw_os_error(libc::EPERM)));
		tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), refuse);
		assert!(!refused.is_completed());
		tracing::subscriber::with_default(Everything, refuse);
		assert!(refused.is_completed());
	}

	/// A subscriber that wants every event.
	struct Everything;

	impl tracing::Subscriber for Everything {
		fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
			true
		}
		fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
			tracing::span::Id::from_u64(1)
		}
		fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
		fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
		fn event(&self, _: &tracing::Event<'_>) {}
		fn enter(&self, _: &tracing::span::Id) {}
		fn exit(&self, _: &tracing::span::Id) {}
	}

	#[test]
	fn the_kernel_grants_the_slice_and_resets_it_for_a_child() {
		std::thread::spawn(|| {
			let before = attributes_of(0).unwrap();
			wake_early();
			let after = attributes_of(0).unwrap();
			assert_eq!(after.sched_nice, before.sched_nice);
			assert_eq!(after.sched_policy, before.sched_policy);
			let expected = with_slice(before, HAND_OVER).map_or(before.sched_runtime, |asked| asked.sched_runtime);
			assert_eq!(after.sched_runtime, expected);
			let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
			let inherited = slice_of(child.id() as i32);
			child.kill().unwrap();
			child.wait().unwrap();
			if before.sched_nice >= 0 {
				assert_eq!(inherited, before.sched_runtime);
			}
		})
		.join()
		.unwrap();
	}

	#[test]
	fn only_the_sender_asks_for_exact_timers() {
		let slack = timer_slack();
		std::thread::spawn(move || {
			wake_early();
			assert_eq!(timer_slack(), slack, "a child would inherit it");
			wake_on_time();
			assert_eq!(timer_slack(), 1);
		})
		.join()
		.unwrap();
		assert_eq!(timer_slack(), slack);
	}
}
