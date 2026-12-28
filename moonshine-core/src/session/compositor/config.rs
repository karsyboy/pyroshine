//! Configuration of the Game Mode compositor.

use serde::{Deserialize, Serialize};
// The shared capture contract this backend produces; submodules reach it as
// `super::super::frame` and `super::super::admission`.

use super::keyboard::KeyboardConfig;

/// How focus is split between windows. Mirrors gamescope's
/// `VirtualConnectorStrategy` (`backend_virtual_connector_strategy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualConnectorStrategy {
	/// One focus across the whole output; the highest-priority window wins.
	#[default]
	SingleApplication,
	/// Steam names the focus window/app-id list.
	SteamControlled,
	/// One focus per app id.
	PerAppId,
	/// One focus per window.
	PerWindow,
}

impl VirtualConnectorStrategy {
	/// Strategies that only ever drive a single output/connector.
	pub fn is_single_output(self) -> bool {
		matches!(self, Self::SingleApplication | Self::SteamControlled)
	}
}

/// Select complete-scene capture; auto preserves the zero-copy fast path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
	#[default]
	Auto,
	Composited,
}

/// Whether presentation-driven capture may be used for clients that request
/// VRR presentation (Nightjar and other Moonlight forks send `clientVrrRequested`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrrCapture {
	/// Follow the client's request; fixed refresh pacing otherwise.
	#[default]
	Auto,
	/// Always capture on the fixed refresh clock.
	Off,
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

	/// Presentation-driven capture for clients that request VRR presentation.
	pub vrr_capture: VrrCapture,

	/// Whether to enable HDR mode in the compositor if the client supports it.
	pub hdr: bool,

	/// Steam integration mode, equivalent to gamescope's `-e`. Promotes the
	/// connector strategy to [`VirtualConnectorStrategy::SteamControlled`] and
	/// enables Steam's window filtering.
	pub steam_mode: bool,

	/// Focus split strategy, equivalent to gamescope's
	/// `backend_virtual_connector_strategy`. Only meaningful without
	/// `steam_mode`/multiple outputs.
	pub virtual_connector_strategy: VirtualConnectorStrategy,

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
			steam_mode: true,
			virtual_connector_strategy: VirtualConnectorStrategy::SingleApplication,
			keyboard: KeyboardConfig::default(),
			detached_frame_rate: 0,
			late_frame_callbacks: false,
			bench_pointer: None,
		}
	}
}
