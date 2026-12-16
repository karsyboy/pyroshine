//! Watches the portal session and the screen lock.

use super::dbus;

/// Events from the `desktop-portal` helper thread.
#[derive(Debug)]
pub(super) enum WatchEvent {
	/// The portal closed the session (sharing stopped on the desktop, logout).
	Closed,
	/// The desktop's lock state changed.
	Locked(bool),
}

/// Watch the portal session and the desktop's logind session until `done`.
pub(super) fn spawn_watcher(
	portal: Option<(zbus::Connection, zbus::zvariant::OwnedObjectPath)>,
	session_id: Option<String>,
	events: calloop::channel::Sender<WatchEvent>,
	done: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
	std::thread::Builder::new()
		.name("desktop-portal".into())
		.spawn(move || {
			let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
				return;
			};
			runtime.block_on(async move {
				let closed = async {
					let Some((connection, handle)) = portal else {
						std::future::pending::<()>().await;
						return;
					};
					match dbus::closed(&connection, handle.as_ref()).await {
						Ok(()) => {
							let _ = events.send(WatchEvent::Closed);
						},
						Err(error) => tracing::debug!(%error, "Cannot watch the portal session"),
					}
				};
				// The lock watch may end at once (no logind session); it must not
				// end the watcher, which only `done` or the portal closing ends.
				let locked = async {
					watch_lock(session_id, events.clone()).await;
					std::future::pending::<()>().await
				};
				tokio::select! {
					_ = closed => {},
					_ = locked => {},
					_ = done => {},
				}
			});
		})
}

/// Report the desktop's logind `LockedHint` changes.
async fn watch_lock(session_id: Option<String>, events: calloop::channel::Sender<WatchEvent>) {
	use futures_util::StreamExt;
	let Some(session_id) = session_id else {
		return;
	};
	let Ok(system) = zbus::Connection::system().await else {
		return;
	};
	let Ok(path) = system
		.call_method(
			Some("org.freedesktop.login1"),
			"/org/freedesktop/login1",
			Some("org.freedesktop.login1.Manager"),
			"GetSession",
			&(session_id.as_str(),),
		)
		.await
		.and_then(|reply| reply.body().deserialize::<zbus::zvariant::OwnedObjectPath>())
	else {
		return;
	};
	let Ok(proxy) = zbus::Proxy::new(
		&system,
		"org.freedesktop.login1",
		path,
		"org.freedesktop.login1.Session",
	)
	.await
	else {
		return;
	};
	let mut changes = proxy.receive_property_changed::<bool>("LockedHint").await;
	if let Ok(locked) = proxy.get_property::<bool>("LockedHint").await {
		let _ = events.send(WatchEvent::Locked(locked));
	}
	while let Some(change) = changes.next().await {
		if let Ok(locked) = change.get().await {
			let _ = events.send(WatchEvent::Locked(locked));
		}
	}
}
