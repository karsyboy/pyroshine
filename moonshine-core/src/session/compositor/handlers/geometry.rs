//! Window sizes and positions on the virtual output.

use crate::session::compositor::state::MoonshineCompositor;
use smithay::desktop::Window;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData};
// ---------------------------------------------------------------------------
// Process-tree app_id detection (mirrors gamescope's get_appid_from_pid)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Output-size re-send for native toplevels
// ---------------------------------------------------------------------------

/// The mismatched size a toplevel was last answered with an output-size
/// configure for, kept in the surface's data map.
///
/// Answering each (client size, output size) pair once lets a client that
/// dropped the size (wlroots' wayland backend) adopt it, while a client that
/// keeps its own size (a windowed Wine app) gets a bounded number of
/// configures instead of one per commit.
#[derive(Debug, Default)]
pub(super) struct OutputSizeNudge {
	answered: Option<(Size<i32, Logical>, Size<i32, Logical>)>,
}

impl OutputSizeNudge {
	/// Whether a commit at `committed` should get a configure proposing
	/// `output`. `settled` is whether the client acked every configure sent,
	/// so `committed` is its answer to the latest one rather than a stale size.
	pub(super) fn due(&mut self, committed: Size<i32, Logical>, output: Size<i32, Logical>, settled: bool) -> bool {
		if committed == output {
			// A later mismatch (after leaving fullscreen, say) gets one answer again.
			self.answered = None;
			return false;
		}
		if !settled || self.answered == Some((committed, output)) {
			return false;
		}
		self.answered = Some((committed, output));
		true
	}
}

pub(super) fn output_size_nudge_due(
	toplevel: &ToplevelSurface,
	committed: Size<i32, Logical>,
	output: Size<i32, Logical>,
) -> bool {
	smithay::wayland::compositor::with_states(toplevel.wl_surface(), |states| {
		let settled = states
			.data_map
			.get::<XdgToplevelSurfaceData>()
			.is_some_and(|data| data.lock().unwrap().pending_configures().is_empty());
		states
			.data_map
			.insert_if_missing_threadsafe(std::sync::Mutex::<OutputSizeNudge>::default);
		states
			.data_map
			.get::<std::sync::Mutex<OutputSizeNudge>>()
			.unwrap()
			.lock()
			.unwrap()
			.due(committed, output, settled)
	})
}

impl MoonshineCompositor {
	/// The output rectangle, which every fullscreen window is held at.
	pub(crate) fn output_rect(&self) -> Rectangle<i32, Logical> {
		self.cached_output_rect
	}

	/// Recompute [`Self::cached_output_rect`] after changing output mode or scale.
	pub(in crate::session::compositor) fn refresh_output_rect(&mut self) {
		self.cached_output_rect = self
			.space
			.output_geometry(&self.output)
			.unwrap_or_else(|| Rectangle::new((0, 0).into(), (self.width as i32, self.height as i32).into()));
	}

	/// Resize the focused game window to the output.
	///
	/// Gamescope holds the focus window at the output size regardless of the
	/// fullscreen hint, so a game running below the stream resolution is
	/// scaled up to fill the whole output. Only the main window is held —
	/// dialogs, dropdowns, and Steam overlay/notification windows keep their
	/// own size.
	///
	/// Correcting geometry here rather than refusing the client's
	/// `ConfigureRequest` fixes a wrong-sized window whatever caused it. A game
	/// that asked for a size above the stream keeps it; see
	/// [`Self::fit_output_to_game`].
	///
	/// Gamescope: `determine_and_apply_focus()`
	pub(super) fn enforce_output_geometry(&mut self, window: &Window) {
		let Some(meta) = self.window_metadata.get(window) else {
			return;
		};
		if !meta.should_fill_output() {
			return;
		}

		let Some(x11) = window.x11_surface() else {
			return;
		};
		let geo = self.fill_output_geometry(window);
		// `geometry()` follows the X server's ConfigureNotify, so right after
		// a configure it still reports the previous size; the size last sent
		// must match too, or a correction issued meanwhile is skipped.
		if x11.geometry() == geo && x11.last_configure() == geo {
			return;
		}

		tracing::debug!(
			target: "focus",
			window_id = x11.window_id(),
			current = ?x11.geometry(),
			output = ?self.output_rect().size,
			target = ?geo,
			"Resizing game window to output size"
		);
		if let Err(e) = x11.configure(geo) {
			tracing::warn!("Failed to resize game window to output size: {e}");
		}
	}

	/// The logical output size at the configured scale: what the stream
	/// shows 1:1, whatever scale a larger game has put the output at.
	pub(crate) fn stream_output_size(&self) -> Size<i32, Logical> {
		Size::<i32, smithay::utils::Physical>::from((self.width as i32, self.height as i32))
			.to_f64()
			.to_logical(self.base_output_scale)
			.to_i32_ceil()
	}

	/// The size above the stream a game held at the output size asked for.
	/// A recorded size the stream has since grown to cover is dropped, so
	/// the window follows the output again.
	fn game_size_above_stream(&mut self, window: &Window) -> Option<Size<i32, Logical>> {
		let stream = self.stream_output_size();
		let meta = self.window_metadata.get_mut(window)?;
		if !meta.keeps_size_above_output() {
			return None;
		}
		match meta.size_above_output {
			Some(size) if exceeds(size, stream) => Some(size),
			Some(_) => {
				meta.size_above_output = None;
				None
			},
			None => None,
		}
	}

	/// The geometry a window held at the output size is given: the output,
	/// or the larger size the game asked for, centered in the output that
	/// [`Self::fit_output_to_game`] grew to cover it.
	pub(super) fn fill_output_geometry(&mut self, window: &Window) -> Rectangle<i32, Logical> {
		let output = self.output_rect();
		match self.game_size_above_stream(window) {
			Some(size) => {
				let size = Size::from((size.w.min(output.size.w), size.h.min(output.size.h)));
				let loc = output.loc + Point::from(((output.size.w - size.w) / 2, (output.size.h - size.h) / 2));
				Rectangle::new(loc, size)
			},
			None => output,
		}
	}

	/// Lower the output scale while the focus `window` is a game larger than
	/// the stream, so the logical output (and XWayland's screen) covers it,
	/// and restore the configured scale otherwise.
	///
	/// A game draws at the resolution its own settings name. Below the
	/// stream's, holding it at the output size makes it re-render there or be
	/// scaled up. Above it, the game keeps drawing at its resolution into the
	/// smaller window, so only the top-left part of each frame reached the
	/// stream, often hiding the settings needed to fix it. Keeping the window
	/// at its own size is not enough on its own: Xwayland clamps the pointer
	/// to its screen, so the part beyond the stream size could not be
	/// clicked. A larger logical output renders the whole game, downscaled,
	/// into the unchanged stream resolution, and input reaches all of it.
	/// Gamescope gets the same from its separate nested (game) and output
	/// resolutions.
	pub(super) fn fit_output_to_game(&mut self, window: &Window) {
		let base = self.base_output_scale;
		let target = match self.game_size_above_stream(window) {
			Some(size) => covering_scale((self.width, self.height), size).min(base),
			None => base,
		};
		if !self.apply_output_scale(target) {
			return;
		}
		tracing::info!(
			game = ?self.window_metadata.get(window).and_then(|m| m.size_above_output).map(|s| (s.w, s.h)),
			stream = ?(self.width, self.height),
			scale = target,
			"Fitting the output to a game larger than the stream"
		);
		// Every other window held at the output size follows the new
		// logical size; the focus decision in progress resizes `window`.
		let others: Vec<_> = self.space.elements().filter(|w| *w != window).cloned().collect();
		self.resize_to_output(&others);
	}

	fn apply_output_scale(&mut self, scale: f64) -> bool {
		if (self.output.current_scale().fractional_scale() - scale).abs() < 1e-9 {
			return false;
		}
		self.output
			.change_current_state(None, None, Some(smithay::output::Scale::Fractional(scale)), None);
		self.refresh_output_rect();
		self.redraw_output();
		true
	}

	fn set_base_output_scale(&mut self, scale: f64) {
		if self.base_output_scale == scale {
			return;
		}
		let before = self.output.current_scale().fractional_scale();
		let cursor = self.scene_to_output(self.cursor_position).to_physical(before);
		self.base_output_scale = scale;
		if self.focus.window.is_none() {
			self.apply_output_scale(scale);
		}
		self.resize_windows_to_output();
		let after = self.output.current_scale().fractional_scale();
		self.cursor_position = self.pointer_scene_mapping().position(cursor.to_logical(after));
		super::super::input::refresh_pointer_after_scale(self);
	}

	pub(in crate::session::compositor) fn reset_remote_display_scale(&mut self) {
		self.set_base_output_scale(self.configured_output_scale);
	}

	pub(in crate::session::compositor) fn remote_display_scale(
		&mut self,
		percent: Option<u16>,
	) -> Result<crate::session::display_scale::DisplayScale, crate::session::display_scale::ScaleError> {
		use crate::session::display_scale::{DisplayScale, STEPS, ScaleError};

		let previous = DisplayScale::percent(self.output.current_scale().fractional_scale());
		let recommended = DisplayScale::percent(self.configured_output_scale);
		if let Some(percent) = percent {
			if percent == recommended {
				self.reset_remote_display_scale();
			} else if STEPS.contains(&percent) {
				self.set_base_output_scale(f64::from(percent) / 100.0);
			} else {
				return Err(ScaleError::Unsupported);
			}
		}
		Ok(DisplayScale {
			previous,
			current: DisplayScale::percent(self.output.current_scale().fractional_scale()),
			recommended,
		})
	}

	/// Re-apply the output size to existing windows after the output mode
	/// changed.
	///
	/// Windows are otherwise only sized when they map, request a configure,
	/// commit or win focus, so a live reconfiguration for a resuming client
	/// would leave the application rendering at the previous client's
	/// resolution, scaled into the new stream. Native toplevels follow the
	/// `new_toplevel`/`commit` rule (every toplevel at the output size); X11
	/// windows follow `configure_request` (only windows that fill the output).
	pub(crate) fn resize_windows_to_output(&mut self) {
		// Refit the output scale for the new mode before sizing anything, so
		// no window is sized by the previous mode's fitted scale.
		if let Some(focus) = self.focus.window.clone() {
			self.fit_output_to_game(&focus);
		}
		let windows: Vec<_> = self.space.elements().cloned().collect();
		self.resize_to_output(&windows);
		// Overlay interactivity and dropdown placement compare against the
		// output size, so the focus decision itself may change.
		self.reevaluate_focus();
	}

	/// Size `windows` by the output-size rules of
	/// [`Self::resize_windows_to_output`], without a new focus decision.
	fn resize_to_output(&mut self, windows: &[Window]) {
		let output = self.output_rect();
		for window in windows {
			if let Some(toplevel) = window.toplevel() {
				if !toplevel.is_initial_configure_sent() {
					continue;
				}
				toplevel.with_pending_state(|state| {
					state.size = Some(output.size);
				});
				toplevel.send_pending_configure();
				if let Some(meta) = self.window_metadata.get_mut(window) {
					meta.geometry = output;
				}
			} else {
				self.enforce_output_geometry(window);
			}
		}
	}
}

/// The place of a native toplevel of `size` in `output`: centered when it is
/// smaller, at the output's origin otherwise (a larger one is fitted down
/// around its place).
pub(super) fn centered_location(size: Size<i32, Logical>, output: Rectangle<i32, Logical>) -> Point<i32, Logical> {
	output.loc + Point::from(((output.size.w - size.w).max(0) / 2, (output.size.h - size.h).max(0) / 2))
}

/// How far a window may extend past the output and still only fill it. A
/// maximized Wine window overhangs the screen by its frame on every side, as
/// on Windows (2886x1926 for World of Warcraft on 2880x1920); the smallest
/// resolution step above a stream (1920x1080 to 1920x1200) is 120 pixels.
const FRAME_OVERHANG: i32 = 64;

/// Whether `size` is wider or taller than `output` by more than a window
/// frame: a resolution of its own, cropped if held at the output size.
pub(super) fn exceeds(size: Size<i32, Logical>, output: Size<i32, Logical>) -> bool {
	size.w > output.w + FRAME_OVERHANG || size.h > output.h + FRAME_OVERHANG
}

/// Whether `size` is the output's, give or take a window frame: a window
/// asking to fill the output, maximized or fullscreen.
pub(super) fn fills(size: Size<i32, Logical>, output: Size<i32, Logical>) -> bool {
	!exceeds(size, output) && !exceeds(output, size)
}

/// The output scale at which a `physical` output is at least `size` in
/// logical units on both axes (the aspect ratio stays the stream's), bounded
/// at the smallest configurable `output_scale` (an 8K game on a 1080p
/// stream). A larger request is centered and cropped at that bound rather
/// than growing XWayland's screen without limit.
fn covering_scale(physical: (u32, u32), size: Size<i32, Logical>) -> f64 {
	const MIN_SCALE: f64 = 0.25;
	let x = physical.0 as f64 / size.w.max(1) as f64;
	let y = physical.1 as f64 / size.h.max(1) as f64;
	x.min(y).max(MIN_SCALE)
}

#[cfg(test)]
mod tests {
	use super::*;

	use smithay::utils::{Logical, Size};

	#[test]
	fn smaller_native_toplevels_are_centered_and_larger_ones_stay_at_the_origin() {
		use smithay::utils::{Rectangle, Size};
		let output = Rectangle::from_size(Size::from((3840, 2160)));
		let place = |w, h| {
			let loc = centered_location(Size::from((w, h)), output);
			(loc.x, loc.y)
		};
		assert_eq!(place(884, 398), (1478, 881));
		assert_eq!(place(3840, 2160), (0, 0));
		assert_eq!(place(1920, 2400), (960, 0));
		assert_eq!(place(5120, 2880), (0, 0));
	}

	const OUTPUT: (i32, i32) = (1920, 1080);

	#[test]
	fn only_sizes_beyond_a_frame_overhang_exceed_the_output() {
		let exceeds = |size: (i32, i32)| exceeds(Size::from(size), Size::from(OUTPUT));
		assert!(exceeds((3840, 2160)));
		assert!(exceeds((2560, 1080)));
		assert!(exceeds((1920, 1200)));
		assert!(!exceeds(OUTPUT));
		assert!(!exceeds((1280, 720)));
		// A maximized window's frame overhang.
		assert!(!exceeds((1926, 1086)));
		assert!(!exceeds((1936, 1116)));
		let fills = |size: (i32, i32)| fills(Size::from(size), Size::from(OUTPUT));
		assert!(fills(OUTPUT));
		assert!(fills((1926, 1086)));
		assert!(!fills((2560, 1440)));
		assert!(!fills((1280, 720)));
	}

	#[test]
	fn covering_scale_fits_the_binding_axis_within_bounds() {
		let scale = |size: (i32, i32)| covering_scale((1920, 1080), Size::from(size));
		assert_eq!(scale((3840, 2160)), 0.5);
		assert_eq!(scale((3840, 1080)), 0.5);
		assert_eq!(scale((2560, 1600)), 0.675);
		assert_eq!(scale((7680, 4320)), 0.25);
		assert_eq!(scale((16384, 16384)), 0.25);
	}

	/// Drives the commit → configure → ack + commit loop with a client that
	/// draws at `draw(configures_seen)`; returns configures sent over `commits`.
	fn run_client(commits: usize, mut draw: impl FnMut(usize) -> (i32, i32)) -> (usize, Size<i32, Logical>) {
		let output = Size::from(OUTPUT);
		let mut nudge = OutputSizeNudge::default();
		// `new_toplevel` sends the initial configure.
		let mut configures = 1;
		let mut size = Size::from(draw(configures));
		for _ in 0..commits {
			// The client acked everything before committing again.
			if nudge.due(size, output, true) {
				configures += 1;
			}
			size = Size::from(draw(configures));
		}
		(configures, size)
	}

	#[test]
	fn client_that_ignores_the_size_gets_bounded_configures() {
		// Wine's Wayland driver keeps a windowed app at its own size.
		let (configures, size) = run_client(10_000, |_| (1706, 938));
		assert_eq!(configures, 2, "initial configure plus one answer");
		assert_eq!(size, Size::from((1706, 938)));
	}

	#[test]
	fn client_that_dropped_the_initial_size_adopts_the_output() {
		// wlroots' wayland backend ignores the initial configure's size only.
		let (configures, size) = run_client(100, |seen| if seen < 2 { (1280, 720) } else { OUTPUT });
		assert_eq!(configures, 2);
		assert_eq!(size, Size::from(OUTPUT));
	}

	#[test]
	fn unacked_configure_defers_the_answer() {
		let output = Size::from(OUTPUT);
		let mut nudge = OutputSizeNudge::default();
		let stale = Size::from((1280, 720));
		assert!(!nudge.due(stale, output, false));
		assert!(nudge.due(stale, output, true));
		assert!(!nudge.due(stale, output, true));
	}

	#[test]
	fn new_mismatch_or_output_size_is_answered_again() {
		let output = Size::from(OUTPUT);
		let window = Size::from((1706, 938));
		let mut nudge = OutputSizeNudge::default();
		assert!(nudge.due(window, output, true));
		assert!(!nudge.due(window, output, true));
		// The client changed size by itself.
		assert!(nudge.due(Size::from((800, 600)), output, true));
		// The session resolution changed.
		assert!(nudge.due(Size::from((800, 600)), Size::from((2560, 1440)), true));
		// Matching, then leaving fullscreen back to the earlier size.
		assert!(!nudge.due(output, output, true));
		assert!(nudge.due(window, output, true));
	}
}
