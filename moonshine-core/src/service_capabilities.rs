//! The service's capabilities stay with the server.
//!
//! A service manager can give the server a capability for its own work as an *ambient* capability
//! (NixOS gives `CAP_SYS_NICE`, for the GPU's queue priority). Every program that the server starts
//! would get an ambient capability too. None should: a game, a PC command or a host command would
//! run with more than its user has, and bubblewrap refuses to start with any capability
//! ("Unexpected capabilities but not setuid"), so no application in the sandbox would start.
//!
//! [`keep_from_children`] empties the ambient set at startup. The server's own capabilities (its
//! permitted and effective sets) stay. An in-place restart replaces the process, which would lose
//! them without the ambient set, so it puts the set back first ([`give_to_restart`]).

use std::sync::OnceLock;

/// The ambient capabilities that this process started with.
static STARTED_WITH: OnceLock<Vec<libc::c_ulong>> = OnceLock::new();

/// More than the kernel has capabilities (`CAP_LAST_CAP` is 40); an unknown number is not set.
const NUMBERS: std::ops::Range<libc::c_ulong> = 0..64;

/// `PR_CAP_AMBIENT` with one of its operations.
fn ambient(operation: libc::c_int, capability: libc::c_ulong) -> libc::c_int {
	// SAFETY: this prctl takes integers only, and changes or reads this thread's ambient set.
	unsafe { libc::prctl(libc::PR_CAP_AMBIENT, operation as libc::c_ulong, capability, 0, 0) }
}

/// Take the ambient capabilities from every program that this process starts from now on.
///
/// Call it at startup, before the process has a second thread: the set belongs to a thread, and a
/// new thread gets the set of the thread that made it.
pub fn keep_from_children() {
	let held: Vec<libc::c_ulong> = NUMBERS
		.filter(|capability| ambient(libc::PR_CAP_AMBIENT_IS_SET, *capability) == 1)
		.collect();
	if !held.is_empty() && ambient(libc::PR_CAP_AMBIENT_CLEAR_ALL, 0) != 0 {
		// Nothing logs yet at startup.
		eprintln!(
			"Could not take the service's capabilities from the programs that the server starts ({}). Applications in \
			 the sandbox will not start.",
			std::io::Error::last_os_error()
		);
		return;
	}
	let _ = STARTED_WITH.set(held);
}

/// Give the next start of this process, on this thread, the ambient capabilities that
/// [`keep_from_children`] took. Call it right before the `exec` of an in-place restart.
pub fn give_to_restart() {
	for capability in STARTED_WITH.get().into_iter().flatten() {
		if ambient(libc::PR_CAP_AMBIENT_RAISE, *capability) != 0 {
			tracing::warn!(
				"The restarted server will not have capability {capability}: {}",
				std::io::Error::last_os_error()
			);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::os::unix::process::CommandExt as _;
	use std::process::Command;

	use super::*;

	/// `CAP_SYS_NICE`.
	const NICE: u32 = 23;
	const STAGE: &str = "PYROSHINE_TEST_SERVICE_CAPABILITY";
	const NAME: &str = "service_capabilities::tests::what_the_server_starts_has_no_capability_and_a_restart_keeps_it";

	/// A capability set of a process (`CapEff`, `CapPrm`, `CapAmb`) from the text of its `status` file.
	fn set(status: &str, name: &str) -> u64 {
		let line = status
			.lines()
			.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
			.unwrap_or_else(|| panic!("{name} in {status}"));
		u64::from_str_radix(line.trim(), 16).unwrap()
	}

	fn own(name: &str) -> u64 {
		set(&std::fs::read_to_string("/proc/thread-self/status").unwrap(), name)
	}

	fn again(stage: &str) -> Command {
		let mut command = Command::new(std::env::current_exe().unwrap());
		command
			.args(["--exact", NAME, "--ignored", "--nocapture", "--test-threads=1"])
			.env(STAGE, stage);
		command
	}

	/// Between `fork` and `exec`: become a process as a service manager starts one, an ordinary user
	/// with `CAP_SYS_NICE` as an ambient capability. Without root, that takes a user namespace in
	/// which the user keeps its number.
	fn become_a_service(files: &[(std::ffi::CString, String)]) -> std::io::Result<()> {
		#[repr(C)]
		struct Header {
			version: u32,
			pid: libc::c_int,
		}
		#[repr(C)]
		#[derive(Default)]
		struct Data {
			effective: u32,
			permitted: u32,
			inheritable: u32,
		}
		const VERSION_3: u32 = 0x2008_0522;
		let check = |result: libc::c_long| match result {
			-1 => Err(std::io::Error::last_os_error()),
			_ => Ok(()),
		};
		// SAFETY: only system calls on this new process, with buffers that live through each call.
		unsafe {
			check(libc::unshare(libc::CLONE_NEWUSER).into())?;
			for (path, text) in files {
				let file = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
				check(file.into())?;
				check(libc::write(file, text.as_ptr().cast(), text.len()) as libc::c_long)?;
				libc::close(file);
			}
			let header = Header {
				version: VERSION_3,
				pid: 0,
			};
			let mut data = [Data::default(), Data::default()];
			check(libc::syscall(libc::SYS_capget, &raw const header, data.as_mut_ptr()))?;
			data[0].inheritable |= 1 << NICE;
			check(libc::syscall(libc::SYS_capset, &raw const header, data.as_ptr()))?;
		}
		check(ambient(libc::PR_CAP_AMBIENT_RAISE, NICE.into()).into())
	}

	#[test]
	fn a_server_without_capabilities_stays_as_it_is() {
		let before = (own("CapPrm"), own("CapEff"));
		keep_from_children();
		give_to_restart();
		assert_eq!((own("CapPrm"), own("CapEff"), own("CapAmb")), (before.0, before.1, 0));
	}

	/// What NixOS does: its service has `AmbientCapabilities = [ "CAP_SYS_NICE" ]`.
	#[test]
	#[ignore = "needs unprivileged user namespaces and bubblewrap"]
	fn what_the_server_starts_has_no_capability_and_a_restart_keeps_it() {
		let nice = 1u64 << NICE;
		match std::env::var(STAGE).as_deref() {
			Err(_) => {
				// SAFETY: getuid and getgid cannot fail.
				let (user, group) = unsafe { (libc::getuid(), libc::getgid()) };
				let files = [
					(c"/proc/self/setgroups".to_owned(), "deny".to_string()),
					(c"/proc/self/uid_map".to_owned(), format!("{user} {user} 1")),
					(c"/proc/self/gid_map".to_owned(), format!("{group} {group} 1")),
				];
				let mut command = again("service");
				// SAFETY: the closure makes system calls only.
				unsafe { command.pre_exec(move || become_a_service(&files)) };
				let output = command.output().unwrap();
				let text = String::from_utf8_lossy(&output.stdout);
				let errors = String::from_utf8_lossy(&output.stderr);
				assert!(output.status.success(), "{text}\n{errors}");
				assert!(
					text.contains("the restarted server has its capability"),
					"{text}\n{errors}"
				);
			},
			Ok("service") => {
				assert_eq!(own("CapAmb"), nice, "the test's service starts with the capability");
				// Without the change, bubblewrap refuses to start here.
				let refused = Command::new("bwrap")
					.args(["--dev-bind", "/", "/", "true"])
					.output()
					.unwrap();
				assert!(
					!refused.status.success(),
					"bubblewrap accepts capabilities now: this test is out of date"
				);

				keep_from_children();
				assert_eq!(own("CapAmb"), 0);
				assert_eq!(own("CapEff") & nice, nice, "the server keeps its own capability");

				let child = Command::new("cat").arg("/proc/self/status").output().unwrap();
				let status = String::from_utf8_lossy(&child.stdout);
				for name in ["CapPrm", "CapEff", "CapAmb"] {
					assert_eq!(set(&status, name), 0, "{name} of a program that the server started");
				}
				let sandbox = Command::new("bwrap")
					.args(["--dev-bind", "/", "/", "true"])
					.output()
					.unwrap();
				assert!(sandbox.status.success(), "{}", String::from_utf8_lossy(&sandbox.stderr));

				give_to_restart();
				panic!("{}", again("restarted").exec());
			},
			Ok(_) => {
				assert_eq!(own("CapAmb"), nice);
				assert_eq!(own("CapEff") & nice, nice);
				println!("the restarted server has its capability");
			},
		}
	}
}
