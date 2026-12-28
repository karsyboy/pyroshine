//! Programs that try to end the server through its compositor. None may do more than end its own session.

use x11rb::connection::Connection as _;
use x11rb::protocol::res::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

use super::xwayland_tests::{launch, shut_down, wait_until};
use crate::session::manager::SessionShutdownReason;

/// The server's connections to its X server, for the window manager and for Steam's focus.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn a_lost_x_connection_ends_the_session_alone() {
	for connection in 0..2 {
		let (stop, _handles, launched) = launch();
		let (conn, _) = x11rb::connect(Some(&format!(":{}", launched.ready().display.xdisplay))).unwrap();
		let own = conn.setup().resource_id_base;
		let clients = conn.res_query_clients().unwrap().reply().unwrap().clients;
		let servers: Vec<u32> = clients
			.iter()
			.map(|client| client.resource_base)
			.filter(|base| ![0, own].contains(base))
			.collect();
		assert_eq!(servers.len(), 2, "{servers:x?}");
		// Any resource names its client; which ones there are is Xlib's and Smithay's matter.
		for resource in 0..64 {
			let _ = conn.kill_client(servers[connection] + resource).unwrap().check();
		}
		assert!(
			wait_until(|| stop.is_shutdown_triggered()),
			"connection {connection}: the session goes on without its X server"
		);
		assert_eq!(stop.shutdown_reason(), Some(SessionShutdownReason::CompositorStopped));
		drop(conn);
		shut_down(stop);
	}
}

/// XWayland can crash, too.
#[test]
#[ignore = "needs a GPU render node and Xwayland"]
fn an_x_server_that_ends_takes_the_session_alone_with_it() {
	let (stop, _handles, _launched) = launch();
	let name = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
	let servers: Vec<i32> = std::fs::read_dir("/proc/self/task")
		.unwrap()
		.filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("children")).ok())
		.flat_map(|children| children.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
		.filter(|pid| name(pid).trim() == "Xwayland")
		.map(|pid| pid.parse().unwrap())
		.collect();
	assert_eq!(servers.len(), 1);
	// SAFETY: signals a child of this process that the compositor has not reaped.
	unsafe { libc::kill(servers[0], libc::SIGKILL) };
	assert!(wait_until(|| stop.is_shutdown_triggered()));
	assert_eq!(stop.shutdown_reason(), Some(SessionShutdownReason::CompositorStopped));
	shut_down(stop);
}
