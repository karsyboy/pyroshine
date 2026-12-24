//! Seat, tablet, selection, output and pointer-constraint protocols.

use std::os::fd::OwnedFd;

use crate::session::compositor::clipboard::SelectionProvider;
use crate::session::compositor::focus::KeyboardFocusTarget;
use crate::session::compositor::state::MoonshineCompositor;
use smithay::backend::input::TabletToolDescriptor;
use smithay::input::dnd::DndGrabHandler;
use smithay::input::pointer::{CursorImageStatus, PointerHandle};
use smithay::input::tablet::TabletSeatHandler;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::pointer_constraints::{ConstraintRemove, PointerConstraintsHandler, with_pointer_constraint};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
	DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, set_data_device_focus,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

// -- Seat Handler --

impl SeatHandler for MoonshineCompositor {
	type KeyboardFocus = KeyboardFocusTarget;
	type PointerFocus = WlSurface;
	type TouchFocus = WlSurface;

	fn seat_state(&mut self) -> &mut SeatState<Self> {
		&mut self.seat_state
	}

	fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
		tracing::trace!(?image, "Cursor image changed");
		self.set_cursor_image(image);
	}

	fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&KeyboardFocusTarget>) {
		// Only the focused application is told what is on the clipboard.
		let surface = focused
			.and_then(|focused| focused.wl_surface())
			.map(|surface| surface.into_owned());
		let client = surface.as_ref().and_then(|surface| surface.client());
		self.text_input.focus(surface);
		set_data_device_focus(&self.display_handle, seat, client);
		let window_id = focused.map(|f| f.window().x11_surface().map(|x| x.window_id()));
		tracing::debug!(target: "focus", window_id = ?window_id, "Keyboard focus changed");
	}

	fn led_state_changed(&mut self, _seat: &Seat<Self>, _led_state: smithay::input::keyboard::LedState) {}
}

impl TabletSeatHandler for MoonshineCompositor {
	type ToolFocus = WlSurface;

	fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
		self.set_cursor_image(image);
	}
}

// -- Selection / Data Device Handlers --

impl SelectionHandler for MoonshineCompositor {
	type SelectionUserData = SelectionProvider;

	fn new_selection(&mut self, target: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
		if target == SelectionTarget::Clipboard {
			self.wayland_copied(source.map(|source| source.mime_types()));
		}
	}

	fn send_selection(
		&mut self,
		target: SelectionTarget,
		mime_type: String,
		fd: OwnedFd,
		_seat: Seat<Self>,
		provider: &SelectionProvider,
	) {
		if target == SelectionTarget::Clipboard {
			self.paste_to_wayland(mime_type, fd, provider);
		}
	}
}

impl DataDeviceHandler for MoonshineCompositor {
	fn data_device_state(&mut self) -> &mut DataDeviceState {
		&mut self.data_device_state
	}
}

impl WaylandDndGrabHandler for MoonshineCompositor {}

impl DndGrabHandler for MoonshineCompositor {}

// -- Output Handler --

impl OutputHandler for MoonshineCompositor {
	fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

// -- Pointer Constraints Handler --

impl PointerConstraintsHandler for MoonshineCompositor {
	fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
		// Auto-activate constraints when the surface already has pointer focus.
		if let Some(current_focus) = pointer.current_focus()
			&& &current_focus == surface
		{
			with_pointer_constraint(surface, pointer, |constraint| {
				if let Some(c) = constraint {
					c.activate();
				}
			});
		}
	}

	fn remove_constraint(
		&mut self,
		_surface: &WlSurface,
		_pointer: &PointerHandle<Self>,
		_constraint: ConstraintRemove,
	) {
	}

	fn cursor_position_hint(
		&mut self,
		surface: &WlSurface,
		pointer: &PointerHandle<Self>,
		location: Point<f64, Logical>,
	) {
		if with_pointer_constraint(surface, pointer, |constraint| constraint.is_some_and(|c| c.is_active())) {
			let origin = self
				.space
				.elements()
				.find_map(|window| (window.wl_surface().as_deref() == Some(surface)).then(|| window.geometry()))
				.unwrap_or_default()
				.loc
				.to_f64();

			let new_pos = origin + location;
			pointer.set_location(new_pos);
			// Keep Moonshine's cursor position in sync so that future
			// pointer.motion() calls use the updated position (e.g. after
			// the game calls SetCursorPos to reset the cursor to center).
			self.cursor_position = new_pos;
			self.client_cursor.warped();
		}
	}
}
