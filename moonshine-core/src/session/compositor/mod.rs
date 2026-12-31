//! Embedded headless Smithay compositor: the isolated Game Mode capture
//! backend.
//!
//! The compositor owns everything unique to an isolated session: the Wayland
//! display, XWayland, application surfaces, the virtual output, scene, focus
//! and input injection. It produces frames for the shared capture contract in
//! `session::capture`: client DMA-BUFs exported directly, or the
//! scene rendered into GBM-backed DMA-BUFs.

mod capture;
mod client_cursor;
mod clipboard;
mod color_management;
mod color_render;
mod cursor;
mod focus;
mod focus_windows;
mod foreground;
mod gl_context;
mod gpu_timing;
mod graphics;
mod handlers;
pub(crate) mod input;
mod input_method;
mod scaling;
mod state;
mod x11_focus;
mod xwayland_process;

// The shared capture contract this backend produces; submodules reach it as
// `super::frame` and `super::admission`.
use crate::session::capture::{admission, frame};

pub(crate) use self::capture::DirectReject;

#[cfg(test)]
mod capture_timing_tests;
#[cfg(test)]
mod clipboard_tests;
#[cfg(test)]
mod hostile_tests;
#[cfg(test)]
mod xwayland_tests;

mod config;
mod event_loop;
mod handle;
mod keyboard;

pub use self::config::{BenchPointer, CaptureMode, CompositorConfig, VirtualConnectorStrategy, VrrCapture};
pub(crate) use self::handle::{Compositor, CompositorContext, CompositorReady, LaunchedCompositor, StartError};
pub use self::keyboard::KeyboardConfig;
