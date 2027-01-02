//! Native Wayland toplevels, popups and activation requests.

use std::io::Read;

use crate::session::compositor::focus::WindowMetadata;
use crate::session::compositor::state::MoonshineCompositor;
use smithay::desktop::Window;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgToplevelState;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::Serial;
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{
	PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
};
use smithay::wayland::xdg_activation::{
	XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};

use super::app_id::{get_appid_from_pid, pid_in_own_namespace};
use super::limits;

/// Whether the window has the name of the one in which the player chooses a profile.
fn is_profile_choice(surface: &WlSurface) -> bool {
	with_states(surface, |states| {
		let attributes = states.data_map.get::<XdgToplevelSurfaceData>();
		attributes.is_some_and(|attributes| {
			attributes.lock().unwrap().app_id.as_deref() == Some(crate::session::profile_choice::APP_ID)
		})
	})
}

fn matches_game_executable(cmdline: &[u8], expected: &str) -> bool {
	let Some(end) = cmdline.iter().position(|&byte| byte == 0) else {
		return false;
	};
	std::str::from_utf8(&cmdline[..end])
		.is_ok_and(|program| crate::session::auto_hdr::windows_basename(program).eq_ignore_ascii_case(expected))
}

fn is_game_process(pid: u32, expected: &str) -> bool {
	let mut cmdline = Vec::new();
	pid != 0
		&& std::fs::File::open(format!("/proc/{pid}/cmdline"))
			.and_then(|file| file.take(4096).read_to_end(&mut cmdline))
			.is_ok()
		&& matches_game_executable(&cmdline, expected)
}

// -- XDG Shell Handler --

impl XdgShellHandler for MoonshineCompositor {
	fn xdg_shell_state(&mut self) -> &mut XdgShellState {
		&mut self.xdg_shell_state
	}

	fn new_toplevel(&mut self, surface: ToplevelSurface) {
		if self.find_window_by_surface(surface.wl_surface()).is_some() {
			// Smithay does not look, and every further window costs time in every change of the scene.
			limits::refuse_second_role(surface.xdg_toplevel(), "The surface is a window already");
			return;
		}
		tracing::debug!("New XDG toplevel mapped in space.");

		// Tell the client the desired surface size so Vulkan WSI can
		// create a swapchain. Without an initial configure the client
		// blocks indefinitely waiting for the compositor to propose a
		// size. Don't claim Maximized: Wine then treats the window as a
		// maximized, decorated Win32 window and draws its own frame.
		surface.with_pending_state(|state| {
			state.size = Some(self.output_rect().size);
		});
		surface.send_configure();

		// Resolve app_id from Wayland client PID (matches gamescope: wlserver.cpp:1870)
		let pid = surface
			.wl_surface()
			.client()
			.and_then(|client| client.get_credentials(&self.display_handle).ok())
			.map_or(0, |creds| creds.pid as u32);
		let app_id = if pid != 0 { get_appid_from_pid(pid) } else { 0 };
		let steam_pid = if pid != 0 { pid_in_own_namespace(pid) } else { 0 };
		let auto_hdr_game_process = app_id == 0
			&& self
				.auto_hdr_game_executable
				.as_deref()
				.is_some_and(|expected| is_game_process(pid, expected));

		// Read fullscreen state before surface is consumed by new_wayland_window.
		let fullscreen = surface.with_committed_state(|state| {
			state
				.as_ref()
				.map(|s| s.states.contains(XdgToplevelState::Fullscreen))
				.unwrap_or(false)
		});

		let window = Window::new_wayland_window(surface);
		self.space.map_element(window.clone(), (0, 0), false);

		// Store metadata for focus priority decisions. A native Wayland
		// toplevel is mapped and opaque by definition; the X11-only opacity
		// check in `build_candidates` must not exclude it.
		self.map_sequence_counter += 1;
		let meta = WindowMetadata {
			app_id,
			pid,
			auto_hdr_game_process,
			steam_pid,
			map_sequence: self.map_sequence_counter,
			geometry: self.output_rect(),
			fullscreen,
			opacity: 255,
			..Default::default()
		};
		self.window_metadata.insert(window.clone(), meta);

		// Re-evaluate focus based on priority ranking.
		self.reevaluate_focus();
	}

	fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
		// Remove metadata for destroyed XDG toplevels and unmap from space.
		let target = surface.wl_surface();
		let window = self
			.space
			.elements()
			.find(|w| w.toplevel().map(|t| t.wl_surface() == target).unwrap_or(false))
			.cloned();

		if let Some(window) = window {
			self.unregister_window(&window);
			self.space.unmap_elem(&window);
		}

		// Re-evaluate focus — if the destroyed window had keyboard focus,
		// Smithay still targets that dead surface until focus is recomputed.
		self.reevaluate_focus();
	}

	fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
		surface.with_pending_state(|state| {
			state.states.set(XdgToplevelState::Fullscreen);
		});
		surface.send_configure();

		// Update fullscreen state in metadata.
		let target = surface.wl_surface();
		let geometry = self.output_rect();
		if let Some(window) = self.find_window_by_surface(target)
			&& let Some(meta) = self.window_metadata.get_mut(&window)
		{
			meta.fullscreen = true;
			meta.geometry = geometry;
		}
		self.reevaluate_focus();
	}

	fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
		// Keep filling the output after leaving fullscreen; toplevels are no
		// longer marked Maximized, which used to guarantee this.
		surface.with_pending_state(|state| {
			state.states.unset(XdgToplevelState::Fullscreen);
			state.size = Some(self.output_rect().size);
		});
		surface.send_configure();

		// Update fullscreen state in metadata.
		let target = surface.wl_surface();
		let geometry = self.output_rect();
		if let Some(window) = self.find_window_by_surface(target)
			&& let Some(meta) = self.window_metadata.get_mut(&window)
		{
			meta.fullscreen = false;
			meta.geometry = geometry;
		}
		self.reevaluate_focus();
	}

	fn title_changed(&mut self, surface: ToplevelSurface) {
		if self.focus.window.as_ref().and_then(Window::toplevel) == Some(&surface) {
			self.refresh_foreground_application();
		}
	}

	fn app_id_changed(&mut self, surface: ToplevelSurface) {
		// Also refresh a title-less window whose display fallback is its app ID.
		self.title_changed(surface.clone());
		// Update app_id when the Wayland client changes its app_id.
		let target = surface.wl_surface();
		if let Some(window) = self.find_window_by_surface(target)
			&& let Some(meta) = self.window_metadata.get_mut(&window)
			&& let Some(client) = surface.wl_surface().client()
			&& let Ok(creds) = client.get_credentials(&self.display_handle)
		{
			meta.app_id = get_appid_from_pid(creds.pid as u32);
			meta.gives_way = creds.pid as u32 == std::process::id() && is_profile_choice(target);
			// It was reported when it came.
			self.refresh_foreground_application();
		}
		self.reevaluate_focus();
	}

	fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
		if !limits::admit_popup(&mut self.popups, &surface) {
			return;
		}
		surface.with_pending_state(|state| state.geometry = positioner.get_geometry());
		if let Err(error) = self.popups.track_popup(smithay::desktop::PopupKind::Xdg(surface)) {
			tracing::debug!(?error, "Unable to track popup");
		}
		self.screen_dirty = true;
	}

	fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: Serial) {
		// Popup grabs can be added later.
	}

	fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
		surface.with_pending_state(|state| {
			state.geometry = positioner.get_geometry();
			state.positioner = positioner;
		});
		surface.send_repositioned(token);
		self.screen_dirty = true;
	}
}

// -- XDG Activation Handler --

impl XdgActivationHandler for MoonshineCompositor {
	fn activation_state(&mut self) -> &mut XdgActivationState {
		&mut self.activation_state
	}

	fn request_activation(
		&mut self,
		token: XdgActivationToken,
		token_data: XdgActivationTokenData,
		surface: WlSurface,
	) {
		// Ignore stale tokens (e.g. replayed portal/clipboard tokens).
		if token_data.timestamp.elapsed() > std::time::Duration::from_secs(10) {
			tracing::debug!(target: "focus", token = token.as_str(), "xdg-activation: ignoring stale token");
			return;
		}
		// Only track surfaces that belong to a toplevel window we manage.
		if self.find_window_by_surface(&surface).is_none() {
			tracing::debug!(target: "focus", surface_id = ?surface.id(), "xdg-activation: surface has no toplevel window");
			return;
		}
		tracing::debug!(
			target: "focus",
			token = token.as_str(),
			surface_id = ?surface.id(),
			app_id = ?token_data.app_id,
			"xdg-activation: activation requested"
		);
		self.focus.state.set_requested_focus_surface(surface);
		self.reevaluate_focus();
	}
}

#[cfg(test)]
mod tests {
	use super::matches_game_executable;

	#[test]
	fn identifies_the_wayland_process_by_argv0() {
		let expected = "GenshinImpact.exe";
		assert!(matches_game_executable(
			b"C:\\Program Files\\HoYoPlay\\games\\Genshin Impact game\\GENSHINImpact.exe\0",
			expected,
		));
		assert!(matches_game_executable(
			b"/prefix/drive_c/Game/GenshinImpact.exe\0",
			expected
		));
		assert!(!matches_game_executable(b"launcher.exe\0GenshinImpact.exe\0", expected));
		assert!(!matches_game_executable(b"GenshinImpact.exe.bak\0", expected));
		assert!(!matches_game_executable(b"GenshinImpact.exe", expected));
	}
}
