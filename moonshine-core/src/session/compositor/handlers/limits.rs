//! What a program may ask of the compositor before it is disconnected.
//!
//! The compositor serves every program of the session on one thread of the server's process. Smithay walks nested
//! surfaces and popups by recursion, follows a popup's parents until there are none, and looks through all surfaces
//! when one goes. Without limits a program could overflow the stack or keep the thread busy for good, and either ends the
//! whole service, not only the session.

use smithay::desktop::PopupManager;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_surface;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::{
	CompositorHandler, SurfaceAttributes, add_pre_commit_hook, get_children, get_parent, get_role, with_states,
};
use smithay::wayland::shell::xdg::{PopupSurface, XDG_POPUP_ROLE, XdgPopupSurfaceData, XdgShellSurfaceUserData};

/// The most subsurfaces inside each other, and popups on each other. Toolkits, browsers, Wine and video players nest
/// a handful.
pub(in crate::session::compositor) const MAX_NESTED: usize = 64;

/// The most surfaces of a session at once. One of XWayland's is one X11 window.
pub(in crate::session::compositor) const MAX_SURFACES: usize = 8192;

/// The most rectangles of a region that a surface declares opaque. The declaration only saves drawing what is behind,
/// and Smithay's work for it grows with the square of their number.
pub(in crate::session::compositor) const MAX_OPAQUE_RECTANGLES: usize = 1024;

/// None of `wl_surface`'s own errors, which are counted from 0, means that a limit is exceeded. The message says it.
const LIMIT_EXCEEDED: u32 = 0xffff;

/// Tell the program that `surface` belongs to why, and disconnect it.
fn disconnect(surface: &WlSurface, reason: String) {
	tracing::warn!(reason, "Disconnecting a program");
	surface.post_error(LIMIT_EXCEEDED, reason);
}

/// How many surfaces are nested in the tree that has `surface` in it, counted down to `surface` and from there to its
/// deepest child. Stops counting above [`MAX_NESTED`].
fn nesting(surface: &WlSurface) -> usize {
	let mut depth = 1;
	let mut above = get_parent(surface);
	while let Some(parent) = above.filter(|_| depth <= MAX_NESTED) {
		depth += 1;
		above = get_parent(&parent);
	}
	let mut level = get_children(surface);
	while !level.is_empty() && depth <= MAX_NESTED {
		depth += 1;
		level = level.iter().flat_map(get_children).collect();
	}
	depth
}

/// `surface` just became a subsurface: disconnect its program if it is nested too deep.
pub(in crate::session::compositor) fn admit_subsurface(surface: &WlSurface) {
	if nesting(surface) > MAX_NESTED {
		disconnect(surface, format!("More than {MAX_NESTED} surfaces in each other"));
	}
}

/// How many surfaces there are.
#[derive(Debug, Default)]
pub(in crate::session::compositor) struct Surfaces(usize);

impl Surfaces {
	/// Count a new surface; false if that is one too many, and its program is disconnected.
	pub(in crate::session::compositor) fn admit(&mut self, surface: &WlSurface) -> bool {
		self.0 += 1;
		if self.0 > MAX_SURFACES {
			disconnect(surface, format!("More than {MAX_SURFACES} surfaces"));
		}
		self.0 <= MAX_SURFACES
	}

	pub(in crate::session::compositor) fn destroyed(&mut self) {
		self.0 = self.0.saturating_sub(1);
	}
}

/// Whether the new `popup` may be tracked in `popups`: its parents end, within [`MAX_NESTED`], and its surface is no open
/// popup yet. A program can make a popup its own ancestor; Smithay would follow that circle for good. Such a popup loses
/// its parent, so that nothing follows it later. The program is disconnected in either case.
///
/// Only the parents count, so a program that makes the lowest surface a popup last can have a longer chain. That does no
/// harm: Smithay follows it in a loop, and keeps each of these popups in a tree of its own.
pub(in crate::session::compositor) fn admit_popup(popups: &mut PopupManager, popup: &PopupSurface) -> bool {
	// Smithay finds the place in its tree by the parent's surface. A popup that is gone would still be there, and its surface
	// may be a popup elsewhere by now: the tree would grow deeper than the parents say. The same goes for a surface that
	// is two open popups, which the protocol does not allow and Smithay does not check.
	popups.cleanup();
	let parent_of = |surface: &WlSurface| {
		with_states(surface, |states| {
			let popup = states.data_map.get::<XdgPopupSurfaceData>()?;
			popup.lock().unwrap().parent.clone()
		})
	};
	let mut above = popup.get_parent_surface();
	let mut followed = 0;
	while let Some(parent) = above.filter(|parent| get_role(parent) == Some(XDG_POPUP_ROLE)) {
		followed += 1;
		if followed == MAX_NESTED {
			with_states(popup.wl_surface(), |states| {
				if let Some(popup) = states.data_map.get::<XdgPopupSurfaceData>() {
					popup.lock().unwrap().parent = None;
				}
			});
			let reason = format!("More than {MAX_NESTED} popups on each other, or one on itself");
			disconnect(popup.wl_surface(), reason);
			return false;
		}
		above = parent_of(&parent);
	}
	if popups.find_popup(popup.wl_surface()).is_some() {
		refuse_second_role(popup.xdg_popup(), "The surface is an open popup already");
		return false;
	}
	true
}

/// Disconnect the program of `role`, a window or popup that it made of a surface that is one already.
pub(in crate::session::compositor) fn refuse_second_role(role: &impl Resource, reason: &str) {
	tracing::warn!(reason, "Disconnecting a program");
	if let Some(data) = role.data::<XdgShellSurfaceUserData>() {
		data.xdg_surface()
			.post_error(xdg_surface::Error::AlreadyConstructed, reason);
	}
}

/// Ignore the opaque region of a commit if it is too fragmented.
pub(in crate::session::compositor) fn bound_opaque_region<D: CompositorHandler + 'static>(surface: &WlSurface) {
	add_pre_commit_hook::<D, _>(surface, |_, _, surface| {
		with_states(surface, |states| {
			let mut attributes = states.cached_state.get::<SurfaceAttributes>();
			let region = &mut attributes.pending().opaque_region;
			if region
				.as_ref()
				.is_some_and(|region| region.rects.len() > MAX_OPAQUE_RECTANGLES)
			{
				*region = None;
			}
		});
	});
}
