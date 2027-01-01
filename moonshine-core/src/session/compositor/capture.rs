//! Capture lifecycle and complete-scene eligibility, independent of input focus.
use super::CaptureMode;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use std::time::Instant;

pub(super) struct CaptureTick {
	pub render: bool,
	pub released: usize,
}

/// Release completed scanout holds and flush client events before the static
/// screen gate, recycling released `Arc<AtomicBool>` flags whose encoder
/// reference has already been dropped so direct scanout avoids per-frame
/// `Arc` heap allocations.
pub(super) fn prepare_capture_recycling<K: Eq + Hash, B>(
	held: &mut Vec<(Arc<AtomicBool>, K, B)>,
	indices: &mut HashMap<K, usize>,
	recycle_pool: &mut Vec<Arc<AtomicBool>>,
	recycle_cap: usize,
	screen_dirty: bool,
	capture_age: Duration,
	flush_releases: impl FnOnce(),
) -> CaptureTick {
	let mut released = 0usize;
	let mut i = 0;
	while i < held.len() {
		if held[i].0.load(Ordering::Acquire) {
			let (consumed, buffer_id, _buffer) = held.swap_remove(i);
			indices.remove(&buffer_id);
			// Only recycle when we hold the sole remaining reference (both the
			// encoder's ExportedFrame and any paired overlay hold are gone).
			if recycle_pool.len() < recycle_cap && Arc::strong_count(&consumed) == 1 {
				consumed.store(false, Ordering::Relaxed);
				recycle_pool.push(consumed);
			}
			released += 1;
		} else {
			i += 1;
		}
	}
	if released != 0 {
		flush_releases();
	}
	CaptureTick {
		render: screen_dirty || capture_age >= Duration::from_secs(1),
		released,
	}
}

#[derive(Default)]
pub(super) struct SceneExtras {
	pub cursor: bool,
	pub steam_overlay: bool,
	pub steam_notification: bool,
	pub external_overlay: bool,
	pub dropdown: bool,
	pub decoration: bool,
	pub scaling: bool,
	pub fractional_scale: bool,
}

/// First blocking reason in deterministic scene order. One counter increment
/// per attempted capture; no strings, allocations, or atomics in classification.
/// The first condition that kept a frame from direct DMA-BUF export, so it
/// was composited. Counted per reason in diagnostics and reported per frame
/// to management telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum DirectReject {
	ForcedComposition,
	AutoHdr,
	Cursor,
	Overlay,
	Notification,
	ExternalOverlay,
	Dropdown,
	Decoration,
	Scaling,
	FractionalScale,
	OutputOrigin,
	NotOpaque,
	SurfaceTree,
	Transform,
	Crop,
	Size,
	NoSurface,
	NotDmabuf,
	/// A DMA-BUF format the encoders cannot sample (e.g. a video player's NV12).
	Format,
}
impl DirectReject {
	pub const COUNT: usize = 19;
	/// Every reason, indexed by its discriminant.
	pub const ALL: [Self; Self::COUNT] = {
		use DirectReject::*;
		[
			ForcedComposition,
			AutoHdr,
			Cursor,
			Overlay,
			Notification,
			ExternalOverlay,
			Dropdown,
			Decoration,
			Scaling,
			FractionalScale,
			OutputOrigin,
			NotOpaque,
			SurfaceTree,
			Transform,
			Crop,
			Size,
			NoSurface,
			NotDmabuf,
			Format,
		]
	};

	/// Stable identifier for the management interface.
	pub(crate) fn id(self) -> &'static str {
		use DirectReject::*;
		match self {
			ForcedComposition => "forced_composition",
			AutoHdr => "auto_hdr",
			Cursor => "cursor",
			Overlay => "steam_overlay",
			Notification => "notification",
			ExternalOverlay => "external_overlay",
			Dropdown => "popup",
			Decoration => "decoration",
			Scaling => "scaling",
			FractionalScale => "fractional_scale",
			OutputOrigin => "window_offset",
			NotOpaque => "transparent",
			SurfaceTree => "subsurfaces",
			Transform => "transform",
			Crop => "crop",
			Size => "size_mismatch",
			NoSurface => "no_window",
			NotDmabuf => "shared_memory",
			Format => "pixel_format",
		}
	}

	/// What the operator sees, for example on the dashboard.
	pub(crate) fn label(self) -> &'static str {
		use DirectReject::*;
		match self {
			ForcedComposition => "Composition is forced by the configuration",
			AutoHdr => "Auto HDR uses compositor scaling for this game",
			Cursor => "A cursor the encoder cannot draw itself is visible",
			Overlay => "The Steam overlay is open",
			Notification => "A Steam notification is visible",
			ExternalOverlay => "An overlay window is visible",
			Dropdown => "A menu or popup is open",
			Decoration => "The window has decorations",
			Scaling => "The game renders at a different resolution than the stream",
			FractionalScale => "The output uses a fractional scale",
			OutputOrigin => "The game window is not at the screen origin",
			NotOpaque => "The game window is not opaque",
			SurfaceTree => "The game window has several surfaces",
			Transform => "The game window is rotated or flipped",
			Crop => "The game window's content is cropped",
			Size => "The game's buffer size differs from the stream",
			NoSurface => "No application window is shown",
			NotDmabuf => "The application draws with CPU buffers",
			Format => "The application's pixel format needs conversion",
		}
	}

	/// What the operator can change to allow direct export, where a setting
	/// or habit decides it. Transient scene content (menus, overlays) has none.
	pub(crate) fn hint(self) -> Option<&'static str> {
		use DirectReject::*;
		Some(match self {
			ForcedComposition => "Set compositor.capture_mode to \"auto\" in the configuration to allow direct export.",
			Scaling | Size | OutputOrigin => {
				"Run the game fullscreen at the stream's resolution so its frames can be exported without scaling."
			},
			FractionalScale => "Remove output_scale from the application entry, or use a whole-number scale.",
			Decoration => "Run the game fullscreen or borderless.",
			NotDmabuf => {
				"Software-rendered and many 2D applications draw with CPU buffers; composition is required for them."
			},
			Format => "Video players and some games present YUV or other formats that must be converted.",
			_ => return None,
		})
	}
}

impl SceneExtras {
	pub fn rejection(&self, mode: CaptureMode) -> Option<DirectReject> {
		use DirectReject::*;
		[
			(mode == CaptureMode::Composited, ForcedComposition),
			(self.cursor, Cursor),
			(self.steam_overlay, Overlay),
			(self.steam_notification, Notification),
			(self.external_overlay, ExternalOverlay),
			(self.dropdown, Dropdown),
			(self.decoration, Decoration),
			(self.scaling, Scaling),
			(self.fractional_scale, FractionalScale),
		]
		.into_iter()
		.find_map(|(yes, reason)| yes.then_some(reason))
	}
}

pub(super) fn surface_view_rejection(
	view: smithay::backend::renderer::utils::SurfaceView,
	buffer_scale: i32,
	transform: smithay::utils::Transform,
	output: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> Option<DirectReject> {
	use DirectReject::*;
	if transform != smithay::utils::Transform::Normal {
		Some(Transform)
	} else if buffer_scale != 1 {
		Some(Scaling)
	} else if view.offset != (0, 0).into() {
		Some(OutputOrigin)
	} else if view.src.loc != (0.0, 0.0).into() {
		Some(Crop)
	} else if view.dst != output {
		Some(Size)
	} else if view.src.size != output.to_f64() {
		Some(Scaling)
	} else {
		None
	}
}
/// The topmost buffered surface of a window's tree, as direct export sees it.
#[derive(Clone, Copy, Debug)]
pub(super) struct TreeLayer {
	/// The surface view, with `offset` replaced by the surface's location
	/// relative to the tree root (the sum of its subsurface positions).
	pub view: smithay::backend::renderer::utils::SurfaceView,
	pub buffer_scale: i32,
	pub transform: smithay::utils::Transform,
	/// Nothing below shows through anywhere on the output: an opaque region
	/// covers it, or its buffer format has no alpha channel.
	pub opaque: bool,
	/// The layer is the tree root (the shell surface) itself.
	pub root: bool,
}

/// Whether a scaled focus window matches the conventional converter's
/// centered aspect-fit contract (`capture::frame::fit_viewport` with bilinear
/// sampling and black letterbox borders), so GLES composition can be bypassed.
///
/// PyroWave (`encoder_scaling_fit == false`) stretches to fill the stream
/// extent and stays composited. Non-fit scalers (`Integer`, `Fill`, `Stretch`),
/// nearest-neighbour filters, non-unit global scale and non-zero origins are
/// also excluded.
pub(super) fn direct_scaling_contract_matches(
	encoder_scaling_fit: bool,
	scaler: super::scaling::UpscaleScaler,
	filter: smithay::backend::renderer::TextureFilter,
	global_scale: f64,
	scale: super::scaling::OutputScale,
	origin: smithay::utils::Point<i32, smithay::utils::Physical>,
) -> bool {
	encoder_scaling_fit
		&& matches!(
			scaler,
			super::scaling::UpscaleScaler::Auto | super::scaling::UpscaleScaler::Fit
		)
		&& filter == smithay::backend::renderer::TextureFilter::Linear
		&& (global_scale - 1.0).abs() < f64::EPSILON
		&& origin == smithay::utils::Point::from((0, 0))
		&& (scale.scale_x - scale.scale_y).abs() < f64::EPSILON
}

/// Whether a consumer with `caps` can draw sRGB late layers (cursor,
/// notification) over a directly exported source in `color_space` exactly as
/// GLES composition would. Over sRGB they blend as they are; over a PQ game
/// (HDR streams only) a consumer with `PQ_SOURCE` encodes them into PQ first.
/// Any other source needs GLES composition.
pub(super) fn late_layers_blend_over(
	color_space: crate::session::capture::frame::FrameColorSpace,
	caps: crate::session::capture::admission::OverlayCaps,
) -> bool {
	use crate::session::capture::{admission::OverlayCaps, frame::FrameColorSpace};
	match color_space {
		FrameColorSpace::Srgb => true,
		FrameColorSpace::Bt2020Pq => caps.contains(OverlayCaps::PQ_SOURCE),
		_ => false,
	}
}

/// When a surface uses `wp_viewport` to scale its entire uncropped buffer
/// (`view.src == (0, 0, buffer_size)`) onto `expected_size`, return that
/// `buffer_size` if `fit_viewport(buffer_size, output)` lands on the exact same
/// output rectangle as `fit_viewport(expected_size, output)`.
///
/// This lets conventional `InputConverter` scale the source buffer directly in
/// one pass without changing output geometry or introducing aspect distortion.
pub(super) fn viewport_scaled_buffer_size(
	view: smithay::backend::renderer::utils::SurfaceView,
	buffer_scale: i32,
	transform: smithay::utils::Transform,
	buffer_size: Option<smithay::utils::Size<i32, smithay::utils::Logical>>,
	expected_size: smithay::utils::Size<i32, smithay::utils::Logical>,
	output: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> Option<smithay::utils::Size<i32, smithay::utils::Logical>> {
	let buffer_size = buffer_size.filter(|s| s.w > 0 && s.h > 0)?;
	if transform != smithay::utils::Transform::Normal
		|| buffer_scale != 1
		|| view.offset != (0, 0).into()
		|| view.src.loc != (0.0, 0.0).into()
		|| view.dst != expected_size
		|| view.src.size != buffer_size.to_f64()
	{
		return None;
	}
	let out = (output.w as u32, output.h as u32);
	let buf_vp = crate::session::capture::frame::fit_viewport((buffer_size.w as u32, buffer_size.h as u32), out);
	let dst_vp = crate::session::capture::frame::fit_viewport((expected_size.w as u32, expected_size.h as u32), out);
	(buf_vp == dst_vp).then_some(buffer_size)
}

/// Whether the topmost buffered surface of a window's tree can be exported
/// as the whole frame.
///
/// That surface need not be the root: Wine's Wayland driver gives the
/// toplevel a transparent placeholder buffer and presents the game's
/// swapchain (with its HDR color description) on a desynchronized
/// subsurface above it. A topmost layer that fills the output 1:1 and is
/// opaque hides everything below, so it is the frame. Content above a root
/// that is not such a layer (a client-drawn overlay, for example) needs
/// composition.
pub(super) fn direct_layer_rejection(
	top: Option<TreeLayer>,
	output: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> Option<DirectReject> {
	let Some(top) = top else {
		return Some(DirectReject::NoSurface);
	};
	let reason = surface_view_rejection(top.view, top.buffer_scale, top.transform, output)
		.or((!top.opaque).then_some(DirectReject::NotOpaque));
	match reason {
		Some(_) if !top.root => Some(DirectReject::SurfaceTree),
		reason => reason,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::compositor::cursor::CursorState;
	use smithay::input::pointer::CursorImageStatus;
	use std::cell::Cell;
	use std::rc::Rc;

	fn prepare_capture<K: Eq + Hash, B>(
		held: &mut Vec<(Arc<AtomicBool>, K, B)>,
		indices: &mut HashMap<K, usize>,
		screen_dirty: bool,
		capture_age: Duration,
		flush_releases: impl FnOnce(),
	) -> CaptureTick {
		let mut unused = Vec::new();
		prepare_capture_recycling(held, indices, &mut unused, 0, screen_dirty, capture_age, flush_releases)
	}

	impl SceneExtras {
		fn requires_composition(&self, mode: CaptureMode) -> bool {
			self.rejection(mode).is_some()
		}
	}

	fn surface_view_is_direct(
		view: smithay::backend::renderer::utils::SurfaceView,
		buffer_scale: i32,
		transform: smithay::utils::Transform,
		output: smithay::utils::Size<i32, smithay::utils::Logical>,
	) -> bool {
		surface_view_rejection(view, buffer_scale, transform, output).is_none()
	}

	struct BufferHold(Rc<Cell<usize>>);
	impl Drop for BufferHold {
		fn drop(&mut self) {
			self.0.set(self.0.get() + 1);
		}
	}

	#[test]
	fn static_ticks_release_and_flush_completed_three_image_swapchain() {
		let released = Rc::new(Cell::new(0));
		let flags: Vec<_> = (0..3).map(|_| Arc::new(AtomicBool::new(false))).collect();
		let mut held: Vec<_> = flags
			.iter()
			.enumerate()
			.map(|(id, flag)| (flag.clone(), id, BufferHold(released.clone())))
			.collect();
		let mut indices: HashMap<_, _> = (0..3).map(|id| (id, id)).collect();
		// The game has no free image and cannot dirty the screen. Completion
		// occurs asynchronously after capture; no wall-clock wait is needed.
		for (id, flag) in flags.iter().enumerate() {
			flag.store(true, Ordering::Release);
			let tick = prepare_capture(&mut held, &mut indices, false, Duration::from_millis(7), || {
				// Flush must happen AFTER dropping the hold queues wl_buffer.release.
				assert_eq!(released.get(), id + 1);
			});
			assert!(!tick.render);
			assert_eq!(tick.released, 1);
			assert_eq!(held.len(), 2 - id);
			assert!(!indices.contains_key(&id));
			assert_eq!(indices.len(), held.len());
		}
		assert_eq!(released.get(), 3);
	}

	#[test]
	fn static_ticks_preserve_buffers_still_read_by_encoder() {
		let released = Rc::new(Cell::new(0));
		let flag = Arc::new(AtomicBool::new(false));
		let mut held = vec![(flag.clone(), 0, BufferHold(released.clone()))];
		let mut indices = HashMap::from([(0, 0)]);
		for _ in 0..10_000 {
			let tick = prepare_capture(&mut held, &mut indices, false, Duration::from_millis(7), || {
				panic!("unconsumed buffers must not be released or flushed");
			});
			assert!(!tick.render);
			assert_eq!(tick.released, 0);
		}
		assert_eq!(held.len(), 1);
		assert_eq!(indices.len(), 1);
		assert_eq!(released.get(), 0);
	}

	#[test]
	fn prepare_capture_recycles_only_unshared_consumed_flags() {
		let unique_flag = Arc::new(AtomicBool::new(true));
		let shared_flag = Arc::new(AtomicBool::new(true));
		let external_ref = shared_flag.clone();
		let unique_ptr = Arc::as_ptr(&unique_flag);
		let mut held = vec![(unique_flag, 0usize, ()), (shared_flag, 1usize, ())];
		let mut indices = HashMap::from([(0, 0), (1, 1)]);
		let mut pool = Vec::new();
		let tick = prepare_capture_recycling(&mut held, &mut indices, &mut pool, 4, false, Duration::ZERO, || {});
		assert_eq!(tick.released, 2);
		assert!(held.is_empty());
		assert_eq!(pool.len(), 1);
		assert_eq!(Arc::as_ptr(&pool[0]), unique_ptr);
		assert!(!pool[0].load(Ordering::Relaxed));
		// Still-referenced flag was not reset or recycled.
		assert!(external_ref.load(Ordering::Relaxed));
	}

	#[test]
	fn dirty_and_keepalive_ticks_still_render_and_release() {
		for (dirty, age) in [(true, Duration::ZERO), (false, Duration::from_secs(1))] {
			let released = Rc::new(Cell::new(0));
			let mut held = vec![(Arc::new(AtomicBool::new(true)), 0, BufferHold(released.clone()))];
			let mut indices = HashMap::from([(0, 0)]);
			let flushed = Cell::new(false);
			let tick = prepare_capture(&mut held, &mut indices, dirty, age, || flushed.set(true));
			assert!(tick.render);
			assert_eq!(tick.released, 1);
			assert_eq!(released.get(), 1);
			assert!(flushed.get());
			assert!(held.is_empty() && indices.is_empty());
		}
	}

	#[test]
	fn idle_capture_at_stream_clock_cadences() {
		for refresh_millihz in [24_000, 30_000, 59_940, 60_000, 120_000] {
			let start = Instant::now();
			let step = Duration::from_nanos(1_000_000_000_000 / refresh_millihz);
			let mut published = start;
			let mut captures = Vec::new();
			let mut held = Vec::<(Arc<AtomicBool>, u32, ())>::new();
			let mut indices = HashMap::new();
			for tick in 1.. {
				let at = start + step * tick;
				if at - start > Duration::from_secs(5) {
					break;
				}
				// Input alone does not dirty the scene. The capture gate is
				// the same for fixed refresh ticks and idle VRR heartbeats.
				if prepare_capture(&mut held, &mut indices, false, at - published, || {}).render {
					assert!((Duration::from_secs(1)..Duration::from_secs(1) + step).contains(&(at - published)));
					captures.push(at - published);
					published = at;
				}
			}
			assert_eq!(captures.len(), 4);
			let changed_at = start + Duration::from_millis(5_020);
			assert!(prepare_capture(&mut held, &mut indices, true, changed_at - published, || {}).render);
			let mut limiter = PresentationLimiter::new(step);
			limiter.delivered(start);
			assert_eq!(limiter.next_delivery(changed_at), changed_at);
			eprintln!(
				"{refresh_millihz} mHz: {} keepalives, interval {:?}; first changed frame eligible immediately",
				captures.len(),
				captures[0]
			);
		}
	}

	#[test]
	fn cropping_scaling_offsets_and_rotation_require_composition() {
		use smithay::backend::renderer::utils::SurfaceView;
		use smithay::utils::{Rectangle, Transform};
		let output = (1920, 1080).into();
		let view = SurfaceView {
			src: Rectangle::from_size((1920.0, 1080.0).into()),
			dst: output,
			offset: (0, 0).into(),
		};
		assert!(surface_view_is_direct(view, 1, Transform::Normal, output));
		assert!(!surface_view_is_direct(view, 2, Transform::Normal, output));
		assert!(!surface_view_is_direct(view, 1, Transform::_90, output));
		assert!(!surface_view_is_direct(
			SurfaceView {
				offset: (1, 0).into(),
				..view
			},
			1,
			Transform::Normal,
			output
		));
		assert!(!surface_view_is_direct(
			SurfaceView {
				dst: (1280, 720).into(),
				..view
			},
			1,
			Transform::Normal,
			output
		));
		assert!(!surface_view_is_direct(
			SurfaceView {
				src: Rectangle::from_size((3840.0, 2160.0).into()),
				..view
			},
			1,
			Transform::Normal,
			output
		));
	}

	#[test]
	fn configuration_defaults_and_only_complete_scene_modes() {
		let config: super::super::CompositorConfig = toml::from_str("").unwrap();
		assert_eq!(config.capture_mode, CaptureMode::Auto);
		let config: super::super::CompositorConfig = toml::from_str("capture_mode = \"composited\"").unwrap();
		assert_eq!(config.capture_mode, CaptureMode::Composited);
		assert!(toml::from_str::<super::super::CompositorConfig>("capture_mode = \"direct\"").is_err());
	}

	#[test]
	fn fullscreen_scene_can_resume_direct_after_each_extra_disappears() {
		let mut scene = SceneExtras::default();
		assert!(!scene.requires_composition(CaptureMode::Auto));
		for field in [0, 1, 2, 3, 4, 5, 6] {
			match field {
				0 => scene.cursor = true,
				1 => scene.steam_overlay = true,
				2 => scene.steam_notification = true,
				3 => scene.external_overlay = true,
				4 => scene.dropdown = true,
				5 => scene.decoration = true,
				_ => scene.scaling = true,
			}
			assert!(scene.requires_composition(CaptureMode::Auto));
			scene = SceneExtras::default();
			assert!(!scene.requires_composition(CaptureMode::Auto));
		}
		assert!(scene.requires_composition(CaptureMode::Composited));
	}
	#[test]
	fn cursor_intent_drives_scanout_without_an_idle_timeout() {
		let mut cursor = CursorState::default();
		assert!(
			!SceneExtras {
				cursor: cursor.visible(),
				..Default::default()
			}
			.requires_composition(CaptureMode::Auto)
		);
		cursor.activate_pointer();
		assert!(
			SceneExtras {
				cursor: cursor.visible(),
				..Default::default()
			}
			.requires_composition(CaptureMode::Auto)
		);
		cursor.set_image(CursorImageStatus::Hidden);
		assert!(
			!SceneExtras {
				cursor: cursor.visible(),
				..Default::default()
			}
			.requires_composition(CaptureMode::Auto)
		);
	}
	#[test]
	fn every_rejection_has_a_stable_id_at_its_index() {
		let mut ids = std::collections::HashSet::new();
		for (index, reason) in DirectReject::ALL.iter().enumerate() {
			assert_eq!(*reason as usize, index);
			assert!(ids.insert(reason.id()), "duplicate id {}", reason.id());
			assert!(!reason.label().is_empty());
		}
	}

	#[test]
	fn direct_rejections_classify_scene_and_surface_requirements() {
		let scene = SceneExtras {
			cursor: true,
			steam_overlay: true,
			..Default::default()
		};
		assert_eq!(scene.rejection(CaptureMode::Auto), Some(DirectReject::Cursor));
		assert_eq!(
			scene.rejection(CaptureMode::Composited),
			Some(DirectReject::ForcedComposition)
		);
		assert_eq!(
			SceneExtras {
				fractional_scale: true,
				..Default::default()
			}
			.rejection(CaptureMode::Auto),
			Some(DirectReject::FractionalScale)
		);
		use smithay::backend::renderer::utils::SurfaceView;
		use smithay::utils::{Rectangle, Transform};
		let output = (1920, 1080).into();
		let view = SurfaceView {
			src: Rectangle::from_size((1920.0, 1080.0).into()),
			dst: output,
			offset: (0, 0).into(),
		};
		assert_eq!(
			surface_view_rejection(view, 1, Transform::_90, output),
			Some(DirectReject::Transform)
		);
		assert_eq!(
			surface_view_rejection(view, 2, Transform::Normal, output),
			Some(DirectReject::Scaling)
		);
		assert_eq!(
			surface_view_rejection(
				SurfaceView {
					offset: (1, 0).into(),
					..view
				},
				1,
				Transform::Normal,
				output
			),
			Some(DirectReject::OutputOrigin)
		);
		assert_eq!(
			surface_view_rejection(
				SurfaceView {
					src: Rectangle::new((1.0, 0.0).into(), (1919.0, 1080.0).into()),
					..view
				},
				1,
				Transform::Normal,
				output
			),
			Some(DirectReject::Crop)
		);
	}

	/// Wine's Wayland driver: a transparent toplevel placeholder with the
	/// game's swapchain on a subsurface above it.
	#[test]
	fn a_full_opaque_subsurface_above_the_root_is_the_direct_source() {
		use super::{TreeLayer, direct_layer_rejection};
		use smithay::backend::renderer::utils::SurfaceView;
		use smithay::utils::{Rectangle, Transform};
		let output = (2560, 1440).into();
		let game = TreeLayer {
			view: SurfaceView {
				src: Rectangle::from_size((2560.0, 1440.0).into()),
				dst: output,
				offset: (0, 0).into(),
			},
			buffer_scale: 1,
			transform: Transform::Normal,
			opaque: true,
			root: false,
		};
		assert_eq!(direct_layer_rejection(Some(game), output), None);
		// A root alone keeps its own reasons.
		assert_eq!(
			direct_layer_rejection(
				Some(TreeLayer {
					opaque: false,
					root: true,
					..game
				}),
				output
			),
			Some(DirectReject::NotOpaque)
		);
		assert_eq!(direct_layer_rejection(None, output), Some(DirectReject::NoSurface));
		// Anything short of a complete opaque layer above the root is a
		// multi-surface scene: a translucent, offset, smaller or scaled layer.
		for layer in [
			TreeLayer { opaque: false, ..game },
			TreeLayer {
				view: SurfaceView {
					offset: (0, 32).into(),
					..game.view
				},
				..game
			},
			TreeLayer {
				view: SurfaceView {
					dst: (1920, 1080).into(),
					..game.view
				},
				..game
			},
			TreeLayer {
				view: SurfaceView {
					src: Rectangle::from_size((1920.0, 1080.0).into()),
					..game.view
				},
				..game
			},
		] {
			assert_eq!(
				direct_layer_rejection(Some(layer), output),
				Some(DirectReject::SurfaceTree)
			);
		}
	}

	/// An HDR game with a visible cursor stays direct when the encoder's
	/// converter can encode the cursor into PQ; PyroWave, which cannot, and
	/// sources no converter reproduces keep GLES composition.
	#[test]
	fn late_layers_blend_over_pq_only_with_a_pq_capable_consumer() {
		use crate::session::capture::{admission::OverlayCaps, frame::FrameColorSpace};
		// The sets the two pipelines declare, so a change to either shows here.
		let (pyrowave, converter) = (OverlayCaps::PYROWAVE, OverlayCaps::CONVERTER);
		assert!(pyrowave.contains(OverlayCaps::EXPANDED_SOURCE) && converter.contains(OverlayCaps::EXPANDED_SOURCE));
		for caps in [pyrowave, converter] {
			assert!(super::late_layers_blend_over(FrameColorSpace::Srgb, caps));
			for other in [
				FrameColorSpace::ScrgbLinear,
				FrameColorSpace::Gamma22,
				FrameColorSpace::Bt1886,
			] {
				assert!(!super::late_layers_blend_over(other, caps), "{other:?}");
			}
		}
		assert!(!super::late_layers_blend_over(FrameColorSpace::Bt2020Pq, pyrowave));
		assert!(super::late_layers_blend_over(FrameColorSpace::Bt2020Pq, converter));
	}

	#[test]
	fn direct_scaling_contract_matches_conventional_aspect_fit_only() {
		use super::direct_scaling_contract_matches;
		use crate::session::capture::frame::fit_viewport;
		use crate::session::compositor::scaling::{OutputScale, UpscaleScaler};
		use smithay::backend::renderer::TextureFilter;
		use smithay::utils::Point;

		let origin = Point::from((0, 0));
		let downscale = OutputScale::for_source(UpscaleScaler::Auto, 2796.0, 1290.0, 3840.0, 2160.0, 1.0, 1.0);
		assert!(!downscale.is_identity());
		assert!(direct_scaling_contract_matches(
			true,
			UpscaleScaler::Auto,
			TextureFilter::Linear,
			1.0,
			downscale,
			origin,
		));
		assert!(direct_scaling_contract_matches(
			true,
			UpscaleScaler::Fit,
			TextureFilter::Linear,
			1.0,
			OutputScale::for_source(UpscaleScaler::Fit, 2796.0, 1290.0, 1920.0, 1080.0, 1.0, 1.0),
			origin,
		));

		// PyroWave (encoder_scaling_fit = false) stretches rather than letterboxing.
		assert!(!direct_scaling_contract_matches(
			false,
			UpscaleScaler::Auto,
			TextureFilter::Linear,
			1.0,
			downscale,
			origin,
		));
		// Nearest/pixel filters, non-fit scalers, non-unit global scale, and non-zero origins stay composited.
		assert!(!direct_scaling_contract_matches(
			true,
			UpscaleScaler::Auto,
			TextureFilter::Nearest,
			1.0,
			downscale,
			origin,
		));
		for rejected in [UpscaleScaler::Integer, UpscaleScaler::Fill, UpscaleScaler::Stretch] {
			let s = OutputScale::for_source(rejected, 2796.0, 1290.0, 3840.0, 2160.0, 1.0, 1.0);
			assert!(!direct_scaling_contract_matches(
				true,
				rejected,
				TextureFilter::Linear,
				1.0,
				s,
				origin,
			));
		}
		assert!(!direct_scaling_contract_matches(
			true,
			UpscaleScaler::Auto,
			TextureFilter::Linear,
			0.95,
			OutputScale::for_source(UpscaleScaler::Auto, 2796.0, 1290.0, 3840.0, 2160.0, 1.0, 0.95),
			origin,
		));
		assert!(!direct_scaling_contract_matches(
			true,
			UpscaleScaler::Auto,
			TextureFilter::Linear,
			1.0,
			downscale,
			Point::from((10, 0)),
		));

		// Verify OutputScale and fit_viewport agree within <= 1 px across aspect ratios.
		for (src, dst) in [
			((3840u32, 2160u32), (2796u32, 1290u32)),
			((3840, 2160), (1920, 1080)),
			((2560, 1440), (1920, 1080)),
			((3440, 1440), (1920, 1080)),
			((1920, 1200), (1920, 1080)),
		] {
			let s = OutputScale::for_source(
				UpscaleScaler::Auto,
				f64::from(dst.0),
				f64::from(dst.1),
				f64::from(src.0),
				f64::from(src.1),
				1.0,
				1.0,
			);
			let (vx, vy, vw, vh) = fit_viewport(src, dst);
			assert!((s.offset_x - f64::from(vx)).abs() <= 1.0, "{src:?}->{dst:?}");
			assert!((s.offset_y - f64::from(vy)).abs() <= 1.0, "{src:?}->{dst:?}");
			assert!(
				(f64::from(src.0) * s.scale_x - f64::from(vw)).abs() <= 1.0,
				"{src:?}->{dst:?}"
			);
			assert!(
				(f64::from(src.1) * s.scale_y - f64::from(vh)).abs() <= 1.0,
				"{src:?}->{dst:?}"
			);
		}
	}

	#[test]
	fn viewport_scaled_buffer_size_accepts_uncropped_aspect_preserving_viewports_only() {
		use super::viewport_scaled_buffer_size;
		use smithay::backend::renderer::utils::SurfaceView;
		use smithay::utils::{Rectangle, Size, Transform};

		let output: Size<i32, smithay::utils::Logical> = (2400, 1080).into();
		let expected: Size<i32, smithay::utils::Logical> = (3200, 1800).into();
		let buf: Size<i32, smithay::utils::Logical> = (3840, 2160).into();
		let view = SurfaceView {
			src: Rectangle::from_size(buf.to_f64()),
			dst: expected,
			offset: (0, 0).into(),
		};
		// Exact same 16:9 aspect-fit viewport in 2400x1080 -> accepted with buffer_size.
		assert_eq!(
			viewport_scaled_buffer_size(view, 1, Transform::Normal, Some(buf), expected, output),
			Some(buf)
		);
		// Mismatched aspect (3244x1808 vs 3840x2160 produces different fit_viewport width) -> rejected.
		let drifted: Size<i32, smithay::utils::Logical> = (3244, 1808).into();
		assert_eq!(
			viewport_scaled_buffer_size(
				SurfaceView { dst: drifted, ..view },
				1,
				Transform::Normal,
				Some(buf),
				drifted,
				output
			),
			None
		);
		// Cropped viewport (non-zero src.loc or smaller src.size) -> rejected.
		assert_eq!(
			viewport_scaled_buffer_size(
				SurfaceView {
					src: Rectangle::new((1.0, 0.0).into(), (3839.0, 2160.0).into()),
					..view
				},
				1,
				Transform::Normal,
				Some(buf),
				expected,
				output
			),
			None
		);
	}
}

/// Preserve the refresh phase even after missed slots, without catch-up bursts.
/// Rebasing to `now + interval` creates a second clock: a late wakeup would
/// move every later frame callback and capture opportunity off the grid.
pub(super) fn next_refresh_deadline(
	previous: std::time::Instant,
	now: std::time::Instant,
	interval: std::time::Duration,
) -> std::time::Instant {
	let ideal = previous + interval;
	if ideal > now {
		return ideal;
	}
	// Only jump whole slots. The remainder is less than the refresh interval
	// (at most one second), so conversion to u64 nanoseconds is bounded.
	let remainder = now.duration_since(previous).as_nanos() % interval.as_nanos();
	now + interval - std::time::Duration::from_nanos(remainder as u64)
}

/// Rate limit for presentation-driven capture.
///
/// The negotiated stream rate is a ceiling on *average* output, not a minimum
/// spacing: a game alternating 12/21 ms around a 16.7 ms stream period must
/// keep that uneven timing, so a long interval earns phase credit that pays
/// for a following short one. Credit is capped at one extra interval, so
/// persistent oversupply is coalesced at the negotiated rate and a burst can
/// never exceed two frames. A gap of two intervals or more is a stall, not
/// credit: the resumed frame is delivered at once but cannot start a
/// catch-up burst.
#[derive(Clone, Debug)]
pub(super) struct PresentationLimiter {
	interval: Duration,
	credit: Duration,
	last: Option<std::time::Instant>,
}

impl PresentationLimiter {
	pub(super) fn new(interval: Duration) -> Self {
		Self {
			interval,
			credit: Duration::ZERO,
			last: None,
		}
	}

	/// Change the rate; the previous phase belongs to the old rate.
	pub(super) fn set_interval(&mut self, interval: Duration) {
		self.interval = interval;
		self.reset();
	}

	pub(super) fn reset(&mut self) {
		self.credit = Duration::ZERO;
		self.last = None;
	}

	pub(super) fn interval(&self) -> Duration {
		self.interval
	}

	fn capacity(&self) -> Duration {
		self.interval * 2
	}

	fn available(&self, now: std::time::Instant) -> Duration {
		match self.last {
			Some(last) => (self.credit + now.saturating_duration_since(last)).min(self.capacity()),
			None => self.capacity(),
		}
	}

	/// Earliest time the next delivery may happen; `now` when it may happen at once.
	pub(super) fn next_delivery(&self, now: std::time::Instant) -> std::time::Instant {
		if self.interval.is_zero() {
			return now;
		}
		let available = self.available(now);
		if available >= self.interval {
			now
		} else {
			now + (self.interval - available)
		}
	}

	/// Record a delivery at `at`. Callers deliver only once
	/// [`Self::next_delivery`] allows it.
	pub(super) fn delivered(&mut self, at: std::time::Instant) {
		if self.interval.is_zero() {
			self.reset();
			return;
		}
		let Some(last) = self.last else {
			// Start with one interval of phase credit, so an uneven but
			// correctly averaged source may begin with either half of a pair.
			self.last = Some(at);
			self.credit = self.interval;
			return;
		};
		let elapsed = at.saturating_duration_since(last);
		self.last = Some(at);
		if elapsed >= self.capacity() {
			self.credit = Duration::ZERO;
			return;
		}
		self.credit = (self.credit + elapsed)
			.min(self.capacity())
			.saturating_sub(self.interval);
	}
}

/// A refresh slot whose tick wanted a capture while the consumer had no credit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DeferredSlot {
	pub deadline: std::time::Instant,
	commit_generation: u64,
}

/// What consumer demand may do outside a refresh tick.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DemandOpportunity {
	/// No slot is waiting; the next refresh tick samples demand itself.
	None,
	/// A client committed after the slot's frame callbacks: capturing now
	/// would sample the next slot's content early, so the slot is abandoned.
	Superseded,
	/// Capture the scene as it was at this refresh deadline.
	Capture(DeferredSlot),
}

/// The refresh tick is the only capture clock.
///
/// Each tick owns at most one capture opportunity, taken before its frame
/// callbacks are sent. If the consumer cannot accept a frame at the tick, the
/// slot is deferred: a later demand wakeup may complete it, but only while no
/// client has committed since that tick. Demand therefore never opens a slot,
/// never captures twice per refresh, and never samples content rendered in
/// response to the slot's own frame callbacks. A late completion moves only
/// transmit time, not the sampled content; the next tick discards any slot
/// still waiting, so no second clock or catch-up burst can form.
#[derive(Debug, Default)]
pub(super) struct CaptureSchedule {
	deferred: Option<DeferredSlot>,
}

impl CaptureSchedule {
	/// A new refresh deadline supersedes the previous slot. Returns whether
	/// that slot was still waiting for the consumer (and is now skipped).
	pub fn begin_tick(&mut self) -> bool {
		self.deferred.take().is_some()
	}

	/// The tick wanted a capture but admission had no credit.
	pub fn defer(&mut self, deadline: std::time::Instant, commit_generation: u64) {
		self.deferred = Some(DeferredSlot {
			deadline,
			commit_generation,
		});
	}

	/// Consumer demand outside a tick. A slot is completed at most once:
	/// `Capture` must be followed by [`Self::captured`] or the slot remains
	/// open for a later demand within the same refresh interval.
	pub fn demand(&mut self, commit_generation: u64) -> DemandOpportunity {
		match self.deferred {
			None => DemandOpportunity::None,
			Some(slot) if slot.commit_generation != commit_generation => {
				self.deferred = None;
				DemandOpportunity::Superseded
			},
			Some(slot) => DemandOpportunity::Capture(slot),
		}
	}

	/// A frame was published for the current slot.
	pub fn captured(&mut self) {
		self.deferred = None;
	}
}

/// Which scheduling path published a capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureTrigger {
	/// The refresh tick itself, before its frame callbacks.
	Refresh,
	/// Late completion of a deferred refresh slot by consumer demand.
	DeferredSlot,
	/// VRR pacing: a flip opened by a latched commit.
	Presentation,
	/// VRR pacing: the idle heartbeat (cursor, keepalive) after a quiet interval.
	Heartbeat,
	/// VRR pacing: consumer demand completed a flip that had no credit,
	/// capturing the newest scene.
	Pending,
}

/// Bounded per-window sample storage; 5 s at 360 Hz fits without growth.
const CADENCE_SAMPLES: usize = 2048;

/// Capture-cadence diagnostics for `log_stats` summaries.
///
/// Average FPS cannot reveal uneven sampling: 120 captures per second can
/// still repeat or skip application frames. This records, per accepted
/// capture, its spacing, its lateness against the refresh deadline it
/// samples, the scheduling path, and how many client surface commits it
/// covered (0 = repeated content, 1 = one-to-one, 2+ = commits never captured;
/// cursor or overlay surfaces also commit, so this bounds rather than equals
/// skipped game frames). Storage is preallocated; recording never allocates.
pub(super) struct CaptureCadence {
	enabled: bool,
	last_capture: Option<std::time::Instant>,
	last_deadline: Option<std::time::Instant>,
	last_commit_generation: u64,
	intervals_us: Vec<u32>,
	lateness_us: Vec<u32>,
	refresh: u64,
	deferred: u64,
	presentation: u64,
	heartbeat: u64,
	pending: u64,
	/// Two captures sampled the same refresh deadline. Must stay zero.
	same_slot: u64,
	commits: [u64; 4],
	/// Ticks that wanted a capture without consumer credit.
	pub deferred_slots: u64,
	/// Deferred slots abandoned because a client committed newer content.
	pub superseded_slots: u64,
	/// Deferred slots still waiting when the next refresh deadline arrived.
	pub expired_slots: u64,
	/// VRR flips the presentation limiter postponed (source above the rate).
	pub limited_flips: u64,
	/// VRR flips that had no consumer credit; demand captures the newest scene.
	pub pending_flips: u64,
	/// Capture time minus the latch time of the newest captured content.
	content_age_us: Vec<u32>,
	/// How long the application's frames lay latched before their capture.
	latch_to_capture_us: Vec<u32>,
	/// Same coverage for commits of the focused application surface only,
	/// excluding cursor, overlay and other client surfaces.
	last_source_generation: u64,
	source_commits: [u64; 4],
	/// When game-surface commits land, measured from the last refresh
	/// deadline. A game paced by frame callbacks commits shortly after each
	/// tick; a game on its own clock spreads across the whole slot.
	source_commit_phase_us: Vec<u32>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CadenceSummary {
	pub captures: usize,
	pub interval_us: [u32; 5],
	pub lateness_us: [u32; 3],
	pub refresh: u64,
	pub deferred: u64,
	pub presentation: u64,
	pub heartbeat: u64,
	pub pending: u64,
	pub same_slot: u64,
	pub commits: [u64; 4],
	pub deferred_slots: u64,
	pub superseded_slots: u64,
	pub expired_slots: u64,
	pub limited_flips: u64,
	pub pending_flips: u64,
	pub content_age_us: [u32; 3],
	pub latch_to_capture_us: [u32; 3],
	pub source_commits: [u64; 4],
	pub source_commit_count: usize,
	pub source_commit_phase_us: [u32; 3],
}

/// A capture the consumer accepted.
#[derive(Clone, Copy)]
pub(crate) struct PublishedCapture {
	pub now: Instant,
	/// The refresh deadline (fixed pacing) or the request time of the VRR flip.
	pub deadline: Instant,
	/// When the newest captured content latched.
	pub content: Instant,
	pub trigger: CaptureTrigger,
	pub commit_generation: u64,
	/// Commits of the captured game surface.
	pub source_generation: u64,
}

impl CaptureCadence {
	pub fn new(enabled: bool) -> Self {
		let capacity = if enabled { CADENCE_SAMPLES } else { 0 };
		Self {
			enabled,
			last_capture: None,
			last_deadline: None,
			last_commit_generation: 0,
			intervals_us: Vec::with_capacity(capacity),
			lateness_us: Vec::with_capacity(capacity),
			refresh: 0,
			deferred: 0,
			presentation: 0,
			heartbeat: 0,
			pending: 0,
			same_slot: 0,
			commits: [0; 4],
			deferred_slots: 0,
			superseded_slots: 0,
			expired_slots: 0,
			limited_flips: 0,
			pending_flips: 0,
			content_age_us: Vec::with_capacity(capacity),
			latch_to_capture_us: Vec::with_capacity(capacity),
			last_source_generation: 0,
			source_commits: [0; 4],
			source_commit_phase_us: Vec::with_capacity(capacity),
		}
	}

	/// A commit of the captured game surface, `phase` after the last deadline.
	pub fn record_source_commit(&mut self, phase: Duration) {
		if self.enabled && self.source_commit_phase_us.len() < CADENCE_SAMPLES {
			self.source_commit_phase_us
				.push(phase.as_micros().min(u128::from(u32::MAX)) as u32);
		}
	}

	/// The capture took an application frame latched `age` ago. Under fixed
	/// pacing `content_age` starts at the deadline and under VRR a held flip
	/// restarts it, so neither shows this wait.
	pub fn record_latch_to_capture(&mut self, age: Duration) {
		if self.enabled && self.latch_to_capture_us.len() < CADENCE_SAMPLES {
			self.latch_to_capture_us
				.push(age.as_micros().min(u128::from(u32::MAX)) as u32);
		}
	}

	pub fn record(&mut self, capture: PublishedCapture) {
		if !self.enabled {
			return;
		}
		let PublishedCapture {
			now,
			deadline,
			content,
			trigger,
			commit_generation,
			source_generation,
		} = capture;
		let micros = |duration: Duration| duration.as_micros().min(u128::from(u32::MAX)) as u32;
		if let Some(last) = self.last_capture
			&& self.intervals_us.len() < CADENCE_SAMPLES
		{
			self.intervals_us.push(micros(now.saturating_duration_since(last)));
		}
		if self.lateness_us.len() < CADENCE_SAMPLES {
			self.lateness_us.push(micros(now.saturating_duration_since(deadline)));
		}
		if self.content_age_us.len() < CADENCE_SAMPLES {
			self.content_age_us.push(micros(now.saturating_duration_since(content)));
		}
		if self.last_deadline == Some(deadline) {
			self.same_slot += 1;
		}
		match trigger {
			CaptureTrigger::Refresh => self.refresh += 1,
			CaptureTrigger::DeferredSlot => self.deferred += 1,
			CaptureTrigger::Presentation => self.presentation += 1,
			CaptureTrigger::Heartbeat => self.heartbeat += 1,
			CaptureTrigger::Pending => self.pending += 1,
		}
		if self.last_capture.is_some() {
			let commits = commit_generation.wrapping_sub(self.last_commit_generation);
			self.commits[commits.min(3) as usize] += 1;
			let source = source_generation.wrapping_sub(self.last_source_generation);
			self.source_commits[source.min(3) as usize] += 1;
		}
		self.last_source_generation = source_generation;
		self.last_capture = Some(now);
		self.last_deadline = Some(deadline);
		self.last_commit_generation = commit_generation;
	}

	/// Summarize and clear the window, keeping the allocation and the last
	/// capture so the next window's first interval is still measured.
	pub fn take_summary(&mut self) -> CadenceSummary {
		fn percentile(sorted: &[u32], fraction: f64) -> u32 {
			if sorted.is_empty() {
				return 0;
			}
			sorted[((sorted.len() - 1) as f64 * fraction).round() as usize]
		}
		self.intervals_us.sort_unstable();
		self.lateness_us.sort_unstable();
		self.source_commit_phase_us.sort_unstable();
		self.content_age_us.sort_unstable();
		self.latch_to_capture_us.sort_unstable();
		let i = &self.intervals_us;
		let l = &self.lateness_us;
		let p = &self.source_commit_phase_us;
		let summary = CadenceSummary {
			captures: l.len(),
			interval_us: [
				i.first().copied().unwrap_or(0),
				percentile(i, 0.50),
				percentile(i, 0.95),
				percentile(i, 0.99),
				i.last().copied().unwrap_or(0),
			],
			lateness_us: [percentile(l, 0.50), percentile(l, 0.99), l.last().copied().unwrap_or(0)],
			refresh: self.refresh,
			deferred: self.deferred,
			presentation: self.presentation,
			heartbeat: self.heartbeat,
			pending: self.pending,
			same_slot: self.same_slot,
			commits: self.commits,
			deferred_slots: self.deferred_slots,
			superseded_slots: self.superseded_slots,
			expired_slots: self.expired_slots,
			limited_flips: self.limited_flips,
			pending_flips: self.pending_flips,
			content_age_us: [
				percentile(&self.content_age_us, 0.50),
				percentile(&self.content_age_us, 0.99),
				self.content_age_us.last().copied().unwrap_or(0),
			],
			latch_to_capture_us: [
				percentile(&self.latch_to_capture_us, 0.50),
				percentile(&self.latch_to_capture_us, 0.99),
				self.latch_to_capture_us.last().copied().unwrap_or(0),
			],
			source_commits: self.source_commits,
			source_commit_count: p.len(),
			source_commit_phase_us: [percentile(p, 0.05), percentile(p, 0.50), percentile(p, 0.95)],
		};
		self.source_commit_phase_us.clear();
		self.source_commits = [0; 4];
		self.intervals_us.clear();
		self.lateness_us.clear();
		self.content_age_us.clear();
		self.latch_to_capture_us.clear();
		self.refresh = 0;
		self.deferred = 0;
		self.presentation = 0;
		self.heartbeat = 0;
		self.pending = 0;
		self.same_slot = 0;
		self.commits = [0; 4];
		self.deferred_slots = 0;
		self.superseded_slots = 0;
		self.expired_slots = 0;
		self.limited_flips = 0;
		self.pending_flips = 0;
		summary
	}
}

#[cfg(test)]
mod cadence_tests {
	use super::*;
	use std::time::Instant;

	#[test]
	fn late_refresh_wakeup_keeps_the_refresh_phase() {
		let start = Instant::now();
		let interval = Duration::from_nanos(8_333_333);
		let late = start + interval + interval / 2;
		// A stalled tick skips a slot without moving callbacks half a refresh
		// for the rest of the retained game session.
		let mut next = next_refresh_deadline(start, late, interval);
		assert_eq!(next, start + interval * 2);
		for index in 2..1000 {
			let due = start + interval * index;
			next = next_refresh_deadline(next, due + Duration::from_micros(50), interval);
			assert_eq!(next, start + interval * (index + 1));
		}
	}

	#[test]
	fn long_pause_skips_slots_without_rebasing_or_catchup() {
		let start = Instant::now();
		let interval = Duration::from_millis(8);
		let now = start + Duration::from_secs(37) + Duration::from_millis(3);
		let next = next_refresh_deadline(start, now, interval);
		assert!(next > now);
		assert!(next <= now + interval);
		assert_eq!(next.duration_since(start).as_nanos() % interval.as_nanos(), 0);
	}

	#[test]
	fn jitter_preserves_cadence_but_missed_slots_do_not_burst() {
		let start = Instant::now();
		let interval = Duration::from_millis(8);
		assert_eq!(
			next_refresh_deadline(start, start + Duration::from_millis(1), interval),
			start + interval
		);
		assert_eq!(
			next_refresh_deadline(start, start + interval * 5, interval),
			start + interval * 6
		);
	}

	#[test]
	fn demand_cannot_open_a_slot() {
		let mut schedule = CaptureSchedule::default();
		for generation in 0..100 {
			assert_eq!(schedule.demand(generation), DemandOpportunity::None);
		}
	}

	#[test]
	fn deferred_slot_is_completed_at_most_once_and_coalesces_demand() {
		let deadline = Instant::now();
		let mut schedule = CaptureSchedule::default();
		assert!(!schedule.begin_tick());
		schedule.defer(deadline, 7);
		// Demand without an available credit leaves the slot for a later wakeup.
		assert!(matches!(schedule.demand(7), DemandOpportunity::Capture(s) if s.deadline == deadline));
		assert!(matches!(schedule.demand(7), DemandOpportunity::Capture(_)));
		schedule.captured();
		for _ in 0..100 {
			assert_eq!(schedule.demand(7), DemandOpportunity::None);
		}
		assert!(!schedule.begin_tick(), "a completed slot is not skipped");
	}

	#[test]
	fn commit_after_the_tick_supersedes_the_deferred_slot() {
		let mut schedule = CaptureSchedule::default();
		schedule.begin_tick();
		schedule.defer(Instant::now(), 41);
		// The application answered this tick's frame callback before the
		// consumer became ready; that frame belongs to the next refresh.
		assert_eq!(schedule.demand(42), DemandOpportunity::Superseded);
		assert_eq!(schedule.demand(42), DemandOpportunity::None);
		assert!(!schedule.begin_tick());
	}

	#[test]
	fn next_tick_expires_a_waiting_slot() {
		let mut schedule = CaptureSchedule::default();
		schedule.begin_tick();
		schedule.defer(Instant::now(), 3);
		assert!(schedule.begin_tick());
		assert_eq!(schedule.demand(3), DemandOpportunity::None);
	}

	#[test]
	fn cadence_reports_spacing_lateness_paths_and_commit_coverage() {
		let start = Instant::now();
		let interval = Duration::from_micros(8_333);
		let mut cadence = CaptureCadence::new(true);
		// Commits 1, 2, 2 (repeat), 5 (two skipped).
		let captures = [
			(0, 1, CaptureTrigger::Refresh, 0),
			(1, 2, CaptureTrigger::Refresh, 0),
			(2, 2, CaptureTrigger::DeferredSlot, 600),
			(3, 5, CaptureTrigger::Refresh, 0),
		];
		for (slot, generation, trigger, late) in captures {
			let deadline = start + interval * slot;
			cadence.record(PublishedCapture {
				now: deadline + Duration::from_micros(late),
				deadline,
				content: deadline,
				trigger,
				commit_generation: generation,
				source_generation: generation,
			});
		}
		let summary = cadence.take_summary();
		assert_eq!(summary.captures, 4);
		assert_eq!(summary.refresh, 3);
		assert_eq!(summary.deferred, 1);
		assert_eq!(summary.same_slot, 0);
		assert_eq!(summary.commits, [1, 1, 0, 1]);
		assert_eq!(summary.interval_us[0], 7_733);
		assert_eq!(summary.interval_us[4], 8_933);
		assert_eq!(summary.lateness_us[2], 600);
		// The next window starts empty but still measures its first spacing.
		cadence.record(PublishedCapture {
			now: start + interval * 4,
			deadline: start + interval * 4,
			content: start + interval * 4,
			trigger: CaptureTrigger::Refresh,
			commit_generation: 6,
			source_generation: 6,
		});
		let next = cadence.take_summary();
		assert_eq!(next.captures, 1);
		assert_eq!(next.interval_us[0], 8_333);
		assert_eq!(next.commits, [0, 1, 0, 0]);
	}

	#[test]
	fn cadence_flags_two_captures_of_one_refresh_deadline() {
		let deadline = Instant::now();
		let mut cadence = CaptureCadence::new(true);
		cadence.record(PublishedCapture {
			now: deadline,
			deadline,
			content: deadline,
			trigger: CaptureTrigger::Refresh,
			commit_generation: 1,
			source_generation: 1,
		});
		cadence.record(PublishedCapture {
			now: deadline,
			deadline,
			content: deadline,
			trigger: CaptureTrigger::DeferredSlot,
			commit_generation: 1,
			source_generation: 1,
		});
		assert_eq!(cadence.take_summary().same_slot, 1);
	}

	/// Deliver every `request` whose limiter allows it at once, otherwise at
	/// the limiter's next delivery time (as the compositor's flip timer does).
	fn deliver(limiter: &mut PresentationLimiter, requests: &[Instant]) -> Vec<Instant> {
		let mut delivered: Vec<Instant> = Vec::new();
		let mut pending: Option<Instant> = None;
		let mut index = 0;
		loop {
			let next_request = requests.get(index).copied();
			// A postponed flip fires before a later request arrives.
			if let Some(due) = pending
				&& next_request.is_none_or(|request| due <= request)
			{
				limiter.delivered(due);
				delivered.push(due);
				pending = None;
				continue;
			}
			let Some(request) = next_request else { break };
			index += 1;
			if pending.is_some() {
				continue; // Coalesced into the postponed flip.
			}
			let at = limiter.next_delivery(request);
			if at == request {
				limiter.delivered(request);
				delivered.push(request);
			} else {
				pending = Some(at);
			}
		}
		delivered
	}

	#[test]
	fn limiter_coalesces_oversupply_at_the_negotiated_rate() {
		let start = Instant::now();
		let interval = Duration::from_nanos(8_333_333);
		let mut limiter = PresentationLimiter::new(interval);
		// A 400 FPS source for one second.
		let requests: Vec<_> = (0..400).map(|i| start + Duration::from_micros(2_500 * i)).collect();
		let delivered = deliver(&mut limiter, &requests);
		// One start-up burst of two, then the negotiated rate.
		assert!(delivered.len() <= 122, "{} deliveries", delivered.len());
		assert!(delivered.len() >= 118, "{} deliveries", delivered.len());
		for pair in delivered[2..].windows(2) {
			assert!(pair[1] - pair[0] >= interval - Duration::from_micros(1));
		}
	}

	#[test]
	fn limiter_preserves_uneven_pairs_that_average_to_the_rate() {
		let start = Instant::now();
		let interval = Duration::from_nanos(16_666_667);
		let mut limiter = PresentationLimiter::new(interval);
		let mut at = start;
		let mut requests = vec![at];
		for i in 0..120 {
			at += Duration::from_micros(if i % 2 == 0 { 12_000 } else { 21_333 });
			requests.push(at);
		}
		let delivered = deliver(&mut limiter, &requests);
		assert_eq!(delivered, requests, "no frame of a correctly averaged source is moved");
	}

	#[test]
	fn limiter_follows_a_slower_source_exactly() {
		let start = Instant::now();
		let mut limiter = PresentationLimiter::new(Duration::from_nanos(8_333_333));
		// 90 FPS on a 120 FPS stream, with a little jitter.
		let requests: Vec<_> = (0..90)
			.map(|i| start + Duration::from_micros(11_111 * i + [0, 400, 150][i as usize % 3]))
			.collect();
		assert_eq!(deliver(&mut limiter, &requests), requests);
	}

	#[test]
	fn limiter_stall_does_not_start_a_catch_up_burst() {
		let start = Instant::now();
		let interval = Duration::from_millis(10);
		let mut limiter = PresentationLimiter::new(interval);
		limiter.delivered(start);
		limiter.delivered(start + interval);
		// A 100 ms host stall, then a burst of queued commits 1 ms apart.
		let resumed = start + Duration::from_millis(110);
		assert_eq!(
			limiter.next_delivery(resumed),
			resumed,
			"the resumed frame is immediate"
		);
		limiter.delivered(resumed);
		let burst = resumed + Duration::from_millis(1);
		assert_eq!(limiter.next_delivery(burst), resumed + interval);
	}

	#[test]
	fn fractional_stream_clock_preserves_irregular_latches_without_running_over_cap() {
		let start = Instant::now();
		// 59.94 Hz, using the compositor's millihertz interval conversion.
		let interval = Duration::from_nanos(1_000_000_000_000 / 59_940);
		let mut limiter = PresentationLimiter::new(interval);
		let requests: Vec<_> = (0..120)
			.map(|i| start + interval * (2 * (i / 2)) + Duration::from_millis(12 * u64::from(i % 2)))
			.collect();
		assert_eq!(deliver(&mut limiter, &requests), requests);
		limiter.reset();
		let requests: Vec<_> = (0..600).map(|i| start + Duration::from_millis(i)).collect();
		let delivered = deliver(&mut limiter, &requests);
		assert!((36..=38).contains(&delivered.len()), "{} deliveries", delivered.len());
		assert!(delivered[2..].windows(2).all(|pair| pair[1] - pair[0] >= interval));
	}

	#[test]
	fn limiter_rate_change_starts_a_new_phase() {
		let start = Instant::now();
		let mut limiter = PresentationLimiter::new(Duration::from_millis(16));
		limiter.delivered(start);
		limiter.delivered(start + Duration::from_millis(1));
		assert!(limiter.next_delivery(start + Duration::from_millis(2)) > start + Duration::from_millis(2));
		limiter.set_interval(Duration::from_millis(8));
		assert_eq!(limiter.interval(), Duration::from_millis(8));
		let now = start + Duration::from_millis(2);
		assert_eq!(limiter.next_delivery(now), now);
	}

	#[test]
	fn vrr_triggers_are_reported_separately() {
		let start = Instant::now();
		let mut cadence = CaptureCadence::new(true);
		let latch = start + Duration::from_micros(200);
		cadence.record(PublishedCapture {
			now: start + Duration::from_micros(700),
			deadline: latch,
			content: latch,
			trigger: CaptureTrigger::Presentation,
			commit_generation: 1,
			source_generation: 1,
		});
		cadence.record(PublishedCapture {
			now: start + Duration::from_millis(9),
			deadline: start + Duration::from_millis(9),
			content: start + Duration::from_millis(9),
			trigger: CaptureTrigger::Heartbeat,
			commit_generation: 1,
			source_generation: 1,
		});
		cadence.record(PublishedCapture {
			now: start + Duration::from_millis(20),
			deadline: start + Duration::from_millis(18),
			content: start + Duration::from_millis(19),
			trigger: CaptureTrigger::Pending,
			commit_generation: 3,
			source_generation: 2,
		});
		let summary = cadence.take_summary();
		assert_eq!((summary.presentation, summary.heartbeat, summary.pending), (1, 1, 1));
		assert_eq!(summary.refresh + summary.deferred, 0);
		assert_eq!(summary.content_age_us[2], 1_000);
		assert_eq!(summary.lateness_us[2], 2_000);
	}

	#[test]
	fn latch_to_capture_is_summarized_per_window() {
		let mut cadence = CaptureCadence::new(true);
		for age in [12_000, 11_000, 16_000] {
			cadence.record_latch_to_capture(Duration::from_micros(age));
		}
		assert_eq!(cadence.take_summary().latch_to_capture_us, [12_000, 16_000, 16_000]);
		assert_eq!(cadence.take_summary().latch_to_capture_us, [0; 3]);
	}

	#[test]
	fn disabled_cadence_does_not_allocate_or_record() {
		let mut cadence = CaptureCadence::new(false);
		let now = Instant::now();
		cadence.record_latch_to_capture(Duration::from_millis(1));
		for generation in 0..10_000 {
			cadence.record(PublishedCapture {
				now,
				deadline: now,
				content: now,
				trigger: CaptureTrigger::Refresh,
				commit_generation: generation,
				source_generation: generation,
			});
		}
		assert_eq!(cadence.intervals_us.capacity(), 0);
		assert_eq!(cadence.take_summary(), CadenceSummary::default());
	}
}

/// Refresh/demand scheduling against the real admission channel, following
/// `MoonshineCompositor::render_and_export`'s decision order: a tick begins a
/// slot, captures when admission has a credit (before its frame callbacks) or
/// defers; demand may only complete the deferred slot.
#[cfg(test)]
mod scheduling_tests {
	use super::*;
	use crate::session::capture::admission::{CaptureReceiver, CaptureSender, capture_channel};
	use crate::session::capture::frame::ExportedFrame;
	use std::time::Instant;

	const INTERVAL: Duration = Duration::from_nanos(8_333_333);

	/// One capture: the refresh slot it sampled, the content it carried and
	/// whether a frame callback for that slot had already been sent.
	#[derive(Debug, PartialEq, Eq)]
	struct Capture {
		slot: u32,
		commit: u64,
		trigger: CaptureTrigger,
	}

	struct Harness {
		tx: CaptureSender,
		rx: CaptureReceiver,
		schedule: CaptureSchedule,
		start: Instant,
		slot: u32,
		commit_generation: u64,
		dirty: bool,
		captures: Vec<Capture>,
		/// Frames the consumer holds (each carries its admission credit).
		held: Vec<ExportedFrame>,
	}

	impl Harness {
		fn new() -> Self {
			let (tx, rx) = capture_channel();
			Self {
				tx,
				rx,
				schedule: CaptureSchedule::default(),
				start: Instant::now(),
				slot: 0,
				commit_generation: 0,
				dirty: false,
				captures: Vec::new(),
				held: Vec::new(),
			}
		}
		fn deadline(&self) -> Instant {
			self.start + INTERVAL * self.slot
		}
		/// The application commits a new frame.
		fn commit(&mut self) {
			self.commit_generation += 1;
			self.dirty = true;
		}
		fn tick(&mut self) {
			self.slot += 1;
			self.schedule.begin_tick();
			if !self.dirty {
				return;
			}
			match self.tx.try_acquire() {
				Some(credit) => self.publish(credit, CaptureTrigger::Refresh),
				None => self.schedule.defer(self.deadline(), self.commit_generation),
			}
		}
		fn demand_wakeup(&mut self) {
			if let DemandOpportunity::Capture(slot) = self.schedule.demand(self.commit_generation) {
				assert_eq!(slot.deadline, self.deadline(), "only the current slot is completed");
				if let Some(credit) = self.tx.try_acquire() {
					self.publish(credit, CaptureTrigger::DeferredSlot);
				}
			}
		}
		fn publish(&mut self, credit: crate::session::capture::admission::CaptureCredit, trigger: CaptureTrigger) {
			if self.tx.try_send(ExportedFrame::for_test(), credit).is_ok() {
				self.dirty = false;
				self.schedule.captured();
				self.captures.push(Capture {
					slot: self.slot,
					commit: self.commit_generation,
					trigger,
				});
			}
		}
		/// The consumer asks for one frame (a receiver blocked in `recv_timeout`).
		fn request(&mut self) {
			if !self.tx.occupied() && !self.tx.requested() {
				self.rx.request_for_test();
			}
			self.demand_wakeup();
		}
		fn receive(&mut self) {
			if let Ok(frame) = self.rx.recv_timeout(Duration::ZERO) {
				self.held.push(frame);
			}
		}
		/// Encode/send completion releases the consumer's credit.
		fn complete(&mut self) {
			self.held.clear();
		}
	}

	fn assert_one_capture_per_slot(captures: &[Capture]) {
		for pair in captures.windows(2) {
			assert!(pair[0].slot < pair[1].slot, "two captures in one refresh: {pair:?}");
			assert!(pair[0].commit < pair[1].commit, "repeated content: {pair:?}");
		}
	}

	#[test]
	fn ready_consumer_captures_every_commit_on_its_refresh_tick() {
		let mut h = Harness::new();
		h.request();
		for _ in 0..240 {
			h.tick();
			// Callbacks follow the tick; the application answers them.
			h.commit();
			h.receive();
			h.complete();
			h.request();
		}
		assert_eq!(h.captures.len(), 239);
		assert!(h.captures.iter().all(|c| c.trigger == CaptureTrigger::Refresh));
		assert!(h.captures.iter().all(|c| c.commit == u64::from(c.slot) - 1));
		assert_one_capture_per_slot(&h.captures);
	}

	#[test]
	fn late_consumer_completes_the_slot_without_sampling_newer_content() {
		let mut h = Harness::new();
		h.request();
		for slot in 0..240 {
			// Every third frame the consumer finishes after the tick, but
			// before the application answers the tick's frame callback.
			let late = slot % 3 == 0;
			if !late {
				h.complete();
				h.request();
			}
			h.tick();
			if late {
				h.complete();
				h.request();
			}
			h.commit();
			h.receive();
		}
		assert_one_capture_per_slot(&h.captures);
		// The deferred completion carries the tick's content, so no commit
		// is skipped even though a third of the slots completed late.
		for pair in h.captures.windows(2) {
			assert_eq!(pair[1].commit, pair[0].commit + 1, "{pair:?}");
		}
		assert!(h.captures.iter().any(|c| c.trigger == CaptureTrigger::DeferredSlot));
	}

	#[test]
	fn demand_after_the_application_answered_the_callback_waits_for_the_next_tick() {
		let mut h = Harness::new();
		h.request();
		h.tick();
		h.commit();
		h.tick(); // Captures commit 1, then sends callbacks.
		// Consumer still busy at the next tick: the slot is deferred.
		h.commit();
		h.tick();
		assert_eq!(h.captures.len(), 1);
		// The application answers this tick's callback before the consumer
		// is ready. Capturing now would sample the next slot's content and
		// leave the following tick nothing to capture (the off-grid regime).
		h.commit();
		h.receive();
		h.complete();
		for _ in 0..10 {
			h.request();
		}
		assert_eq!(
			h.captures.len(),
			1,
			"demand must not capture superseded content off the grid"
		);
		h.tick();
		assert_eq!(
			h.captures.last(),
			Some(&Capture {
				slot: 4,
				commit: 3,
				trigger: CaptureTrigger::Refresh
			})
		);
	}

	#[test]
	fn reconnect_reset_cannot_add_a_slot_or_let_old_credit_capture() {
		let mut h = Harness::new();
		h.request();
		h.commit();
		h.tick();
		assert_eq!(h.captures.len(), 1);
		h.receive();
		// The old epoch's frame is still being sent when the client resumes.
		let old = std::mem::take(&mut h.held);
		h.commit();
		h.tick(); // Deferred: the old frame holds the only credit.
		h.rx.reset();
		// Releasing the old epoch's credit must not grant new-epoch capture.
		drop(old);
		h.demand_wakeup();
		assert_eq!(h.captures.len(), 1);
		// The new epoch's first demand completes the current slot exactly once.
		for _ in 0..10 {
			h.request();
		}
		assert_eq!(h.captures.len(), 2);
		assert_eq!(h.captures[1].slot, h.slot);
		assert_eq!(h.captures[1].trigger, CaptureTrigger::DeferredSlot);
		h.receive();
		assert_eq!(h.held.len(), 1, "the new epoch receives its capture");
		// Cadence continues on the original grid: the next capture is a tick.
		h.complete();
		h.request();
		h.commit();
		h.tick();
		assert_eq!(
			h.captures.last().map(|c| (c.slot, c.trigger)),
			Some((h.slot, CaptureTrigger::Refresh))
		);
		assert_one_capture_per_slot(&h.captures);
	}

	#[test]
	fn demand_wakeups_never_capture_between_ticks_without_a_deferred_slot() {
		let mut h = Harness::new();
		for _ in 0..100 {
			h.commit();
			h.request();
		}
		assert!(h.captures.is_empty(), "only a refresh tick opens a capture opportunity");
		h.tick();
		assert_eq!(h.captures.len(), 1);
	}
}
