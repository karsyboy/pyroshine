//! The environment an application is started with.

use crate::session::failure::SessionFailure;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ApplicationContext;
use super::config::obsolete_presentation_environment;

/// The last value of `key` in `KEY=value` entries: a later entry wins.
pub(super) fn env_value<'a>(envs: &'a [String], key: &str) -> Option<&'a str> {
	envs.iter()
		.rev()
		.find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
		.filter(|value| !value.is_empty())
}

/// Preserve the user's exported configuration where available, without letting a
/// desktop's runtime or activation environment replace the service's. The service
/// environment is sufficient on its own and explicitly configured values win.
pub(super) async fn base_environment() -> Vec<String> {
	let from_manager = async {
		let conn = crate::runtime::desktop_bus().await.ok()?;
		// One read: no property cache, which would log a warning on buses without systemd.
		let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&conn)
			.destination("org.freedesktop.systemd1")
			.ok()?
			.path("/org/freedesktop/systemd1")
			.ok()?
			.interface("org.freedesktop.systemd1.Manager")
			.ok()?
			.cache_properties(zbus::proxy::CacheProperties::No)
			.build()
			.await
			.ok()?;
		proxy.get_property::<Vec<String>>("Environment").await.ok()
	};
	let mut environment = BTreeMap::new();
	if let Ok(Some(entries)) = tokio::time::timeout(Duration::from_secs(2), from_manager).await {
		for entry in entries {
			if let Some((key, value)) = entry.split_once('=') {
				environment.insert(key.to_string(), value.to_string());
			}
		}
	}
	environment.remove("XDG_RUNTIME_DIR");
	let user_path = environment.remove("PATH");
	environment.extend(crate::gpu::inherited_environment());
	let path = application_path(
		environment.get("PATH").map(String::as_str),
		user_path.as_deref(),
		dirs::home_dir().as_deref(),
	);
	environment.insert("PATH".into(), path);
	application_environment(environment)
}

/// The service's explicit search order wins, followed by the user's exported
/// paths and conventional home bin directories. Never add implicit cwd entries
/// from empty or relative paths to an unattended service's search path.
pub(super) fn application_path(service: Option<&str>, user: Option<&str>, home: Option<&Path>) -> String {
	let mut seen = HashSet::new();
	let mut paths = Vec::new();
	let mut add = |path: PathBuf| {
		if path.is_absolute() && std::env::join_paths([&path]).is_ok() && seen.insert(path.clone()) {
			paths.push(path);
		}
	};
	for path in std::env::split_paths(service.unwrap_or("/usr/local/bin:/usr/bin:/bin")) {
		add(path);
	}
	if let Some(user) = user {
		for path in std::env::split_paths(user) {
			add(path);
		}
	}
	if let Some(home) = home.filter(|home| home.is_absolute()) {
		for path in [home.join(".local/bin"), home.join("bin")] {
			if path.is_dir() {
				add(path);
			}
		}
	}
	// These paths are used by packaged games on Debian-derived distributions.
	for path in ["/usr/local/games", "/usr/games"] {
		if Path::new(path).is_dir() {
			add(PathBuf::from(path));
		}
	}
	if paths.is_empty() {
		return "/usr/local/bin:/usr/bin:/bin".into();
	}
	std::env::join_paths(paths)
		.unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
		.to_string_lossy()
		.into_owned()
}

/// Keep the service's configuration environment, but not inherited desktop identity,
/// service activation descriptors or management credentials. The compositor and sandbox
/// supply their own session endpoints. Application-specific `env` overrides still apply.
pub(super) fn application_environment(entries: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
	entries
		.into_iter()
		.filter(|(key, _)| {
			!matches!(
				key.as_str(),
				"DBUS_SESSION_BUS_ADDRESS"
					| "DBUS_SESSION_BUS_PID"
					| "DBUS_SESSION_BUS_WINDOWID"
					| "DISPLAY"
					| "WAYLAND_DISPLAY"
					| "WAYLAND_SOCKET"
					| "XAUTHORITY"
					| "SESSION_MANAGER"
					| "XDG_SESSION_ID"
					| "XDG_SESSION_TYPE"
					| "XDG_SESSION_DESKTOP"
					| "XDG_CURRENT_DESKTOP"
					| "XDG_ACTIVATION_TOKEN"
					| "DESKTOP_SESSION"
					| "DESKTOP_STARTUP_ID"
					| "PULSE_SERVER"
					| "PULSE_RUNTIME_PATH"
					| "PIPEWIRE_REMOTE"
					| "PIPEWIRE_RUNTIME_DIR"
					| "NOTIFY_SOCKET"
					| "LISTEN_PID"
					| "LISTEN_FDS"
					| "LISTEN_FDNAMES"
					| "INVOCATION_ID"
					| "JOURNAL_STREAM"
					| "RUNTIME_DIRECTORY"
					| "MOONSHINE_DESKTOP_RUNTIME_DIR"
					| "MOONSHINE_DESKTOP_BUS"
					| "MOONSHINE_MANAGEMENT_BUS"
					| "PYROSHINE_MANAGEMENT_BUS"
			)
		})
		.map(|(key, value)| format!("{key}={value}"))
		.collect()
}

/// Environment that applies `limit` to the application (see `session::frame_limit`). Only runs
/// when a limit is configured.
pub(super) async fn frame_limit_environment(
	base: &[String],
	title: &str,
	limit: crate::session::frame_limit::FrameLimit,
) -> Vec<(String, String)> {
	use crate::session::frame_limit;
	// A limit configured in the inherited environment is the user's to keep.
	let inherited: HashSet<String> = base
		.iter()
		.filter_map(|entry| entry.split_once('=').map(|(key, _)| key.to_string()))
		.collect();
	let mangohud = limit.method == frame_limit::FrameLimitMethod::Mangohud
		&& tokio::task::spawn_blocking(frame_limit::mangohud_layer_installed)
			.await
			.unwrap_or(false);
	let applied = frame_limit::environment(limit, &inherited, mangohud);
	for note in &applied.notes {
		tracing::warn!(application = title, "Frame limit: {note}");
	}
	match applied.method {
		Some(method) => tracing::info!(
			application = title,
			fps = limit.fps,
			?method,
			variables = ?applied.variables,
			"Frame limit applied to the application"
		),
		None => tracing::info!(application = title, "Frame limit left to the user environment"),
	}
	applied.variables
}

/// File name, in the session's audio directory, that `PIPEWIRE_REMOTE` names.
/// Nothing ever listens there (see [`make_envs`]).
const NO_PIPEWIRE_REMOTE: &str = "no-pipewire";

/// Build environment variables for the application based on the context (e.g. display, PulseAudio socket).
pub(crate) fn make_envs(
	context: &ApplicationContext,
	frame_limit: &[(String, String)],
	config_env: &BTreeMap<String, String>,
) -> Result<Vec<String>, SessionFailure> {
	let audio_dir = context.pulse_socket_path.parent().ok_or_else(|| {
		tracing::error!("Failed to get parent directory of PulseAudio socket.");
		SessionFailure::see_log("internal_error", "The audio socket path is invalid.")
	})?;
	// Build environment variables as "KEY=value" strings for systemd.
	let mut envs: Vec<String> = vec![
		format!("PULSE_SERVER=unix:{}", context.pulse_socket_path.display()),
		format!("PULSE_RUNTIME_PATH={}", audio_dir.to_string_lossy()),
		// The stream's audio server speaks only the PulseAudio protocol. Native
		// PipeWire clients ignore PULSE_SERVER and would reach the user's real
		// PipeWire through $XDG_RUNTIME_DIR, playing on the host's devices
		// instead of the stream. SDL3 (and SDL2 through sdl2-compat) and OpenAL
		// Soft prefer PipeWire; a remote that never exists makes them fall back
		// to their PulseAudio backend, as PROTON_USE_PIPEWIRE does for Proton.
		// Portal clients connect through a passed fd and are unaffected.
		format!(
			"PIPEWIRE_REMOTE={}",
			audio_dir.join(NO_PIPEWIRE_REMOTE).to_string_lossy()
		),
		format!("DISPLAY=:{}", context.xdisplay),
		format!("WAYLAND_DISPLAY={}", context.wayland_display),
		// The isolated compositor is Wayland, even when XWayland is available.
		// Applications such as input remappers use this to select their backend.
		"XDG_SESSION_TYPE=wayland".to_string(),
		// Force Proton to use winepulse.drv instead of winepipewire.drv,
		// so it respects PULSE_SERVER and routes audio through Moonshine.
		"PROTON_USE_PIPEWIRE=0".to_string(),
	];

	// Impersonate gamescope so Steam uses its external-overlay mode.
	envs.push("XDG_CURRENT_DESKTOP=gamescope".to_string());
	envs.push(format!("GAMESCOPE_WAYLAND_DISPLAY={}", context.wayland_display));
	envs.push(format!("STEAM_GAME_DISPLAY_0=:{}", context.xdisplay));
	envs.push("STEAM_GAMESCOPE_FANCY_SCALING_SUPPORT=1".to_string());
	envs.push("STEAM_GAMESCOPE_NIS_SUPPORTED=1".to_string());
	envs.push("STEAM_GAMESCOPE_VRR_SUPPORTED=1".to_string());

	if context.hdr {
		// DXVK's dxgi.dll gates HDR color space exposure on this env var.
		// Without it, both DX11 (DXVK) and DX12 (vkd3d-proton via DXVK dxgi)
		// games will not see HDR as available.
		envs.push("DXVK_HDR=1".to_string());
	}

	for (key, value) in context.extra_env.iter().chain(config_env) {
		if obsolete_presentation_environment(key, value) {
			tracing::error!(
				key,
				"Removed presentation-layer setting; remove it from the application environment"
			);
			return Err(SessionFailure::new(
				"application_environment_obsolete",
				format!("The application environment sets {key}, a removed presentation-layer setting."),
			)
			.with_hint("Remove it from the application's environment."));
		}
	}
	envs.extend(context.extra_env.iter().map(|(key, value)| format!("{key}={value}")));

	// Only this application and its children see these.
	envs.extend(frame_limit.iter().map(|(key, value)| format!("{key}={value}")));

	// The application's own variables come last: the last assignment wins, so they override
	// everything above.
	envs.extend(config_env.iter().map(|(key, value)| format!("{key}={value}")));

	Ok(envs)
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	#[test]
	fn application_environment_keeps_configuration_but_not_host_session_endpoints() {
		let entries = [
			("PATH", "/custom/bin:/usr/bin"),
			("LANG", "it_IT.UTF-8"),
			("DXVK_FRAME_RATE", "60"),
			("XDG_RUNTIME_DIR", "/run/pyroshine-user"),
			("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
			("WAYLAND_DISPLAY", "wayland-0"),
			("DESKTOP_SESSION", "ubuntu"),
			("XDG_SESSION_TYPE", "x11"),
			("PIPEWIRE_RUNTIME_DIR", "/run/user/1000"),
			("MOONSHINE_MANAGEMENT_BUS", "unix:path=/private/bus"),
			("NOTIFY_SOCKET", "/run/systemd/notify"),
		];
		let filtered = application_environment(entries.map(|(key, value)| (key.into(), value.into())));
		assert_eq!(
			filtered,
			[
				"PATH=/custom/bin:/usr/bin",
				"LANG=it_IT.UTF-8",
				"DXVK_FRAME_RATE=60",
				"XDG_RUNTIME_DIR=/run/pyroshine-user",
			]
		);
	}

	#[test]
	fn application_path_keeps_service_order_and_supports_headless_user_tools() {
		let home = tempfile::tempdir().unwrap();
		let local = home.path().join(".local/bin");
		let bin = home.path().join("bin");
		std::fs::create_dir_all(&local).unwrap();
		std::fs::create_dir_all(&bin).unwrap();
		let path = application_path(
			Some("/opt/service:/usr/bin::relative"),
			Some("/opt/user:/usr/bin"),
			Some(home.path()),
		);
		let paths: Vec<_> = std::env::split_paths(&path).collect();
		assert_eq!(
			&paths[..5],
			&[
				PathBuf::from("/opt/service"),
				PathBuf::from("/usr/bin"),
				PathBuf::from("/opt/user"),
				local.clone(),
				bin.clone(),
			]
		);
		assert!(paths.iter().all(|path| path.is_absolute()));
		let path = application_path(Some("/usr/bin"), None, Some(home.path()));
		let paths: Vec<_> = std::env::split_paths(&path).collect();
		assert_eq!(&paths[..3], &[PathBuf::from("/usr/bin"), local, bin]);
	}
}
