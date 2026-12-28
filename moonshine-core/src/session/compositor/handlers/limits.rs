//! What a program may ask of the compositor before it is disconnected.
//!
//! The compositor serves every program of the session on one thread of the server's process. Smithay walks nested
//! surfaces and popups by recursion, and follows a popup's parents until there are none. Without limits a program could overflow the stack or keep the thread busy for good, and either ends the
//! whole service, not only the session.

use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::{get_children, get_parent, get_role, with_states};
use smithay::wayland::shell::xdg::{PopupSurface, XDG_POPUP_ROLE, XdgPopupSurfaceData};

/// The most subsurfaces inside each other, and popups on each other. Toolkits, browsers, Wine and video players nest
/// a handful.
pub(in crate::session::compositor) const MAX_NESTED: usize = 64;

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

/// Whether the parents of `popup` end, within [`MAX_NESTED`]. A program can make a popup its own ancestor; Smithay would
/// follow that circle for good. Otherwise the popup loses its parent, so that nothing follows it later, and its program is
/// disconnected.
pub(in crate::session::compositor) fn admit_popup(popup: &PopupSurface) -> bool {
	let parent_of = |surface: &WlSurface| {
		with_states(surface, |states| {
			let popup = states.data_map.get::<XdgPopupSurfaceData>()?;
			popup.lock().unwrap().parent.clone()
		})
	};
	let mut above = popup.get_parent_surface();
	for _ in 0..MAX_NESTED {
		match above {
			Some(parent) if get_role(&parent) == Some(XDG_POPUP_ROLE) => above = parent_of(&parent),
			_ => return true,
		}
	}
	with_states(popup.wl_surface(), |states| {
		if let Some(popup) = states.data_map.get::<XdgPopupSurfaceData>() {
			popup.lock().unwrap().parent = None;
		}
	});
	let reason = format!("More than {MAX_NESTED} popups on each other, or one on itself");
	disconnect(popup.wl_surface(), reason);
	false
}
