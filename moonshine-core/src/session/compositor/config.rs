//! Configuration of the Game Mode compositor.

use serde::{Deserialize, Serialize};
// The shared capture contract this backend produces; submodules reach it as
// `super::super::frame` and `super::super::admission`.

use super::keyboard::KeyboardConfig;

/// Select complete-scene capture; auto preserves the zero-copy fast path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
	#[default]
	Auto,
	Composited,
}

/// Host policy for presentation-driven capture in Game Mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrrCapture {
	/// Allow the client's explicit request to select it.
	#[default]
	Auto,
	/// Always capture on the fixed refresh clock.
	Off,
}

impl VrrCapture {
	pub(crate) fn enabled(self) -> bool {
		self == Self::Auto
	}
}

/// Benchmark-only synthetic pointer, injected through the normal input path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchPointer {
	/// One absolute motion at the output centre activates the cursor.
	Static,
	/// Absolute motion on every refresh tick along a fixed circle.
	Moving,
}

/// Configuration for the embedded headless compositor.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CompositorConfig {
	/// Optional GPU device identifier for compositor rendering.
	pub gpu: Option<String>,
	/// Automatic direct export, or forced composition for compatibility diagnosis.
	pub capture_mode: CaptureMode,

	/// Whether Game Mode may capture on presentation.
	pub vrr_capture: VrrCapture,

	/// Whether to enable HDR mode in the compositor if the client supports it.
	pub hdr: bool,

	/// Allow matching clients to negotiate Dolby Vision in Game Mode.
	pub dolby_vision: bool,

	/// Auto HDR defaults for Game Mode applications.
	pub auto_hdr: crate::session::auto_hdr::AutoHdrConfig,

	/// Steam integration mode, equivalent to gamescope's `-e`: Steam names the
	/// focused window, and only its windows are candidates while it has any.
	pub steam_mode: bool,

	/// Keyboard configuration for the compositor's XKB state.
	pub keyboard: KeyboardConfig,

	/// Frame callbacks per second while no client receives the stream, to
	/// slow a game nobody watches. `0` (default) keeps the stream's rate.
	pub detached_frame_rate: u32,

	/// Hold back the focused game's frame callbacks while it has time to spare,
	/// so its frame is finished just before the capture instead of just after
	/// the last one. Experimental.
	pub late_frame_callbacks: bool,

	/// Benchmark diagnostic: emulate client pointer use so cursor capture
	/// paths can be measured without a Moonlight control stream.
	#[serde(skip)]
	pub bench_pointer: Option<BenchPointer>,
}

impl Default for CompositorConfig {
	fn default() -> Self {
		Self {
			gpu: None,
			capture_mode: CaptureMode::Auto,
			vrr_capture: VrrCapture::Auto,
			hdr: true,
			dolby_vision: false,
			auto_hdr: crate::session::auto_hdr::AutoHdrConfig::game_mode_defaults(),
			steam_mode: true,
			keyboard: KeyboardConfig::default(),
			detached_frame_rate: 0,
			late_frame_callbacks: false,
			bench_pointer: None,
		}
	}
}
