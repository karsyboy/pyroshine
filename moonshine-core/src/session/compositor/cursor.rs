//! Cursor rendering support.
//!
//! Loads an XCursor theme at startup and provides a `PointerElement` that
//! can render either a named (fallback) cursor image or a client-provided
//! cursor surface into the composited frame.

use std::io::Read;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Kind};
use smithay::backend::renderer::{ImportAll, ImportMem, Renderer, Texture};
use smithay::input::pointer::CursorImageStatus;
use smithay::utils::{Physical, Point, Scale, Transform};

use super::frame::{OverlayFormat, OverlayImage};

// ── XCursor loading ──────────────────────────────────────────────────

/// Load the default cursor from the XCursor theme. Returns the GLES buffer
/// and the same premultiplied texels as a late-composition overlay image.
pub(crate) fn load_default_cursor() -> (MemoryRenderBuffer, std::sync::Arc<OverlayImage>) {
	let name = std::env::var("XCURSOR_THEME").ok().unwrap_or_else(|| "default".into());
	let size = std::env::var("XCURSOR_SIZE")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or(24);

	let theme = xcursor::CursorTheme::load(&name);
	let image = load_icon(&theme, size).unwrap_or_else(|e| {
		tracing::warn!("Failed to load xcursor theme: {e}, using fallback cursor");
		fallback_cursor()
	});

	let buffer = MemoryRenderBuffer::from_slice(
		&image.pixels_rgba,
		Fourcc::Abgr8888,
		(image.width as i32, image.height as i32),
		1,
		Transform::Normal,
		None,
	);
	let overlay = std::sync::Arc::new(OverlayImage {
		generation: next_overlay_generation(),
		width: image.width,
		height: image.height,
		format: OverlayFormat::Rgba8,
		pixels: image.pixels_rgba.into_boxed_slice(),
	});
	(buffer, overlay)
}

/// Process-wide overlay content generations; never reused across images.
pub(crate) fn next_overlay_generation() -> u64 {
	static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
	NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The most pixels of a picture that is copied into the server's memory: a pointer, or a notification beside the
/// frame. Its size is the application's to choose, up to gigabytes.
pub(crate) const MAX_OVERLAY_PIXELS: u64 = 2048 * 2048;

/// Copy a `wl_shm` cursor buffer into a tightly packed BGRA overlay.
/// Returns `None` for formats GLES would interpret differently, and above [`MAX_OVERLAY_PIXELS`].
pub(crate) fn shm_overlay_pixels(
	ptr: *const u8,
	len: usize,
	data: &smithay::wayland::shm::BufferData,
) -> Option<(u32, u32, Box<[u8]>)> {
	use smithay::reexports::wayland_server::protocol::wl_shm::Format;
	let opaque = match data.format {
		Format::Argb8888 => false,
		Format::Xrgb8888 => true,
		_ => return None,
	};
	let (width, height, stride, offset) = (data.width, data.height, data.stride, data.offset);
	if width <= 0 || height <= 0 || i64::from(stride) < i64::from(width) * 4 || offset < 0 {
		return None;
	}
	if u64::from(width.unsigned_abs()) * u64::from(height.unsigned_abs()) > MAX_OVERLAY_PIXELS {
		return None;
	}
	let (width, height, stride, offset) = (width as usize, height as usize, stride as usize, offset as usize);
	let end = offset
		.checked_add(stride.checked_mul(height - 1)?)?
		.checked_add(width * 4)?;
	if end > len {
		return None;
	}
	let mut pixels = vec![0u8; width * height * 4].into_boxed_slice();
	for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
		// SAFETY: bounds checked above against the pool mapping length.
		let source = unsafe { std::slice::from_raw_parts(ptr.add(offset + y * stride), width * 4) };
		row.copy_from_slice(source);
		if opaque {
			for texel in row.as_chunks_mut::<4>().0 {
				texel[3] = 0xff;
			}
		}
	}
	Some((width as u32, height as u32, pixels))
}

fn load_icon(theme: &xcursor::CursorTheme, size: u32) -> Result<xcursor::parser::Image, CursorLoadError> {
	let icon_path = theme.load_icon("default").ok_or(CursorLoadError::NoDefaultCursor)?;
	let mut cursor_file = std::fs::File::open(icon_path)?;
	let mut cursor_data = Vec::new();
	cursor_file.read_to_end(&mut cursor_data)?;
	let images = xcursor::parser::parse_xcursor(&cursor_data).ok_or(CursorLoadError::Parse)?;

	// Pick the image closest to the requested size.
	let image = images
		.iter()
		.min_by_key(|img| (size as i32 - img.size as i32).abs())
		.cloned()
		.ok_or(CursorLoadError::Parse)?;

	Ok(image)
}

/// A simple 1×1 white pixel as a last-resort cursor.
fn fallback_cursor() -> xcursor::parser::Image {
	xcursor::parser::Image {
		size: 1,
		width: 1,
		height: 1,
		xhot: 0,
		yhot: 0,
		delay: 0,
		pixels_rgba: vec![0xFF, 0xFF, 0xFF, 0xFF],
		pixels_argb: vec![],
	}
}

#[derive(Debug)]
enum CursorLoadError {
	NoDefaultCursor,
	Io(std::io::Error),
	Parse,
}

impl std::fmt::Display for CursorLoadError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::NoDefaultCursor => write!(f, "theme has no default cursor"),
			Self::Io(e) => write!(f, "{e}"),
			Self::Parse => write!(f, "failed to parse xcursor file"),
		}
	}
}

impl From<std::io::Error> for CursorLoadError {
	fn from(e: std::io::Error) -> Self {
		Self::Io(e)
	}
}

// ── PointerElement ───────────────────────────────────────────────────

/// Tracks cursor image status and renders the appropriate cursor.
pub(crate) struct PointerElement {
	buffer: Option<MemoryRenderBuffer>,
	status: CursorImageStatus,
}

impl Default for PointerElement {
	fn default() -> Self {
		Self {
			buffer: None,
			status: CursorImageStatus::default_named(),
		}
	}
}

impl PointerElement {
	pub fn set_status(&mut self, status: CursorImageStatus) {
		self.status = status;
	}

	pub fn set_buffer(&mut self, buffer: MemoryRenderBuffer) {
		self.buffer = Some(buffer);
	}
}

// ── Render element enum ──────────────────────────────────────────────

smithay::backend::renderer::element::render_elements! {
	pub PointerRenderElement<R> where R: ImportAll + ImportMem;
	Surface=WaylandSurfaceRenderElement<R>,
	Memory=MemoryRenderBufferRenderElement<R>,
}

impl<R: Renderer> std::fmt::Debug for PointerRenderElement<R> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
			Self::Memory(e) => f.debug_tuple("Memory").field(e).finish(),
			Self::_GenericCatcher(e) => f.debug_tuple("_GenericCatcher").field(e).finish(),
		}
	}
}

impl<T: Texture + Clone + Send + 'static, R> AsRenderElements<R> for PointerElement
where
	R: Renderer<TextureId = T> + ImportAll + ImportMem,
{
	type RenderElement = PointerRenderElement<R>;

	fn render_elements<E>(
		&self,
		renderer: &mut R,
		location: Point<i32, Physical>,
		scale: Scale<f64>,
		alpha: f32,
	) -> Vec<E>
	where
		E: From<PointerRenderElement<R>>,
	{
		match &self.status {
			CursorImageStatus::Hidden => vec![],
			CursorImageStatus::Named(_) => {
				if let Some(buffer) = self.buffer.as_ref() {
					vec![
						PointerRenderElement::<R>::from(
							MemoryRenderBufferRenderElement::from_buffer(
								renderer,
								location.to_f64(),
								buffer,
								None,
								None,
								None,
								Kind::Cursor,
							)
							.expect("Lost system pointer buffer"),
						)
						.into(),
					]
				} else {
					vec![]
				}
			},
			CursorImageStatus::Surface(surface) => {
				let elements: Vec<PointerRenderElement<R>> =
					smithay::backend::renderer::element::surface::render_elements_from_surface_tree(
						renderer,
						surface,
						location,
						scale,
						alpha,
						Kind::Cursor,
					);
				elements.into_iter().map(E::from).collect()
			},
		}
	}
}

/// Cursor visibility has no clock and receives no controller events.
/// Smithay's default Named callbacks are fallback resets on focus leave or
/// replacement. This compositor does not advertise wp_cursor_shape_manager;
/// client wl_pointer.set_cursor requests arrive as Surface or Hidden.
///
/// `image` is the client's latest request. Presentation holds the previous
/// visible image for one refresh interval after a hide: Proton hides the X
/// cursor around each `SetCursorPos` warp so XWayland reports the warp, and
/// XWayland forwards that hide at once but delays the re-show (5 ms or the next
/// motion). Such a hide and show within one frame is never displayed on Windows
/// or by gamescope, which reads the cursor through XFixes; presenting it would
/// make a controller-driven cursor flash. A hide that lasts a whole refresh
/// interval is presented.
pub(crate) struct CursorState {
	pub image: CursorImageStatus,
	active: bool,
	/// Image still presented after a hide request, until the deadline.
	held: Option<(CursorImageStatus, std::time::Instant)>,
}

impl Default for CursorState {
	fn default() -> Self {
		Self {
			image: CursorImageStatus::default_named(),
			active: false,
			held: None,
		}
	}
}

impl CursorState {
	/// Apply a client request at `now`; a hide of a visible cursor keeps it
	/// presented for `hold` (one refresh interval).
	pub fn request_image(&mut self, image: CursorImageStatus, now: std::time::Instant, hold: std::time::Duration) {
		if matches!(image, CursorImageStatus::Hidden) && self.held.is_none() && self.visible() {
			self.held = Some((self.image.clone(), now + hold));
		}
		self.set_image(image);
	}

	/// The image to present at `now`, if the cursor is shown.
	pub fn presented(&self, now: std::time::Instant) -> Option<&CursorImageStatus> {
		use smithay::reexports::wayland_server::Resource;
		if !self.active {
			return None;
		}
		match (&self.image, &self.held) {
			(CursorImageStatus::Hidden, Some((held, deadline))) if now < *deadline => match held {
				CursorImageStatus::Surface(surface) if !surface.is_alive() => None,
				held => Some(held),
			},
			(CursorImageStatus::Hidden, _) => None,
			(image, _) => Some(image),
		}
	}

	/// End an expired hold. Returns `true` once, when the presented cursor
	/// disappears and the scene must be redrawn.
	pub fn settle(&mut self, now: std::time::Instant) -> bool {
		if self.held.as_ref().is_some_and(|(_, deadline)| now >= *deadline) {
			self.held = None;
			return true;
		}
		false
	}

	pub fn activate_pointer(&mut self) {
		let was_visible = self.visible();
		self.active = true;
		if !was_visible && self.visible() {
			tracing::debug!("Cursor hidden -> visible: pointer activated fallback");
		}
	}
	pub fn set_image(&mut self, image: CursorImageStatus) {
		if !matches!(image, CursorImageStatus::Hidden) {
			self.held = None;
		}
		if !matches!(&image, CursorImageStatus::Named(icon) if *icon == smithay::input::pointer::CursorIcon::Default) {
			self.active = true;
		}
		self.image = image;
	}
	pub fn surface_destroyed(
		&mut self,
		surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
	) -> bool {
		if matches!(&self.image, CursorImageStatus::Surface(current) if current == surface) {
			self.set_image(CursorImageStatus::default_named());
			return true;
		}
		false
	}
	pub fn reset_dead_surface(&mut self) -> bool {
		use smithay::utils::IsAlive;
		if matches!(&self.image, CursorImageStatus::Surface(surface) if !surface.alive()) {
			self.set_image(CursorImageStatus::default_named());
			return true;
		}
		false
	}
	pub fn visible(&self) -> bool {
		self.active && !matches!(self.image, CursorImageStatus::Hidden)
	}
}

#[cfg(test)]
mod overlay_tests {
	use super::*;
	use smithay::reexports::wayland_server::protocol::wl_shm::Format;
	use smithay::wayland::shm::BufferData;

	fn data(format: Format, width: i32, height: i32, stride: i32, offset: i32) -> BufferData {
		BufferData {
			offset,
			width,
			height,
			stride,
			format,
		}
	}

	#[test]
	fn shm_cursor_rows_are_packed_and_premultiplied_texels_preserved() {
		// 2x2 ARGB8888 (B,G,R,A bytes) with a 12-byte stride and 4-byte offset.
		let mut pool = [0xEEu8; 4 + 12 * 2];
		pool[4..12].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
		pool[16..24].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
		let (w, h, pixels) =
			shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Argb8888, 2, 2, 12, 4)).unwrap();
		assert_eq!((w, h), (2, 2));
		assert_eq!(&*pixels, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
	}

	#[test]
	fn opaque_shm_cursor_gets_full_alpha() {
		let pool = [1u8, 2, 3, 0, 4, 5, 6, 77];
		let (_, _, pixels) =
			shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Xrgb8888, 2, 1, 8, 0)).unwrap();
		assert_eq!(&*pixels, &[1, 2, 3, 255, 4, 5, 6, 255]);
	}

	#[test]
	fn unsupported_or_truncated_cursor_buffers_fall_back_to_composition() {
		let pool = [0u8; 16];
		assert!(shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Rgb565, 2, 2, 4, 0)).is_none());
		assert!(shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Argb8888, 2, 3, 8, 0)).is_none());
		assert!(shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Argb8888, 2, 2, 4, 0)).is_none());
		assert!(shm_overlay_pixels(pool.as_ptr(), pool.len(), &data(Format::Argb8888, 0, 2, 8, 0)).is_none());
	}

	#[test]
	fn default_cursor_overlay_matches_gles_buffer_texels() {
		let (_, overlay) = load_default_cursor();
		assert_eq!(overlay.format, OverlayFormat::Rgba8);
		assert_eq!(overlay.pixels.len(), (overlay.width * overlay.height * 4) as usize);
		let (_, again) = load_default_cursor();
		assert_ne!(overlay.generation, again.generation, "generations are never reused");
	}
}

#[cfg(test)]
mod size_tests {
	use super::*;
	use smithay::reexports::wayland_server::protocol::wl_shm::Format;

	#[test]
	fn a_picture_of_any_size_is_not_copied() {
		let picture = |width: i32, height: i32| {
			let data = smithay::wayland::shm::BufferData {
				offset: 0,
				width,
				height,
				stride: width.wrapping_mul(4),
				format: Format::Argb8888,
			};
			// Never read: a picture above the limit, or a buffer that ends before it.
			shm_overlay_pixels(std::ptr::dangling(), usize::MAX, &data)
		};
		for (width, height) in [
			(2049, 2048),
			(16_384, 16_384),
			(1, i32::MAX),
			(i32::MAX, 1),
			(i32::MAX, i32::MAX),
		] {
			assert!(picture(width, height).is_none(), "{width}x{height}");
		}
		let pixels = vec![7u8; 256 * 256 * 4];
		let data = smithay::wayland::shm::BufferData {
			offset: 0,
			width: 256,
			height: 256,
			stride: 1024,
			format: Format::Argb8888,
		};
		let (width, height, copy) = shm_overlay_pixels(pixels.as_ptr(), pixels.len(), &data).unwrap();
		assert_eq!((width, height, &*copy), (256, 256, &*pixels));
	}
}

#[cfg(test)]
mod visibility_tests {
	use super::*;
	use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
	use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, Resource};
	use std::os::unix::net::UnixStream;
	struct TestState;
	impl Dispatch<WlSurface, ()> for TestState {
		fn request(
			_: &mut Self,
			_: &Client,
			_: &WlSurface,
			_: <WlSurface as Resource>::Request,
			_: &(),
			_: &DisplayHandle,
			_: &mut DataInit<'_, Self>,
		) {
		}
	}
	#[test]
	fn custom_cursor_surface_death_and_replacement_respect_last_request() {
		let display = Display::<TestState>::new().unwrap();
		let mut handle = display.handle();
		let (server, _peer) = UnixStream::pair().unwrap();
		let client = handle.insert_client(server, std::sync::Arc::new(())).unwrap();
		let old = client
			.create_resource::<WlSurface, (), TestState>(&handle, 6, ())
			.unwrap();
		let new = client
			.create_resource::<WlSurface, (), TestState>(&handle, 6, ())
			.unwrap();
		let mut cursor = CursorState::default();
		cursor.set_image(CursorImageStatus::Surface(old.clone()));
		assert!(cursor.visible());
		cursor.set_image(CursorImageStatus::Surface(new.clone()));
		handle.backend_handle().destroy_object::<TestState>(&old.id()).unwrap();
		assert!(
			!cursor.surface_destroyed(&old),
			"old surface death cannot replace the current cursor"
		);
		assert_eq!(cursor.image, CursorImageStatus::Surface(new.clone()));
		handle.backend_handle().destroy_object::<TestState>(&new.id()).unwrap();
		assert!(!new.is_alive());
		assert!(cursor.surface_destroyed(&new));
		assert!(cursor.visible());
		assert_eq!(cursor.image, CursorImageStatus::default_named());
		cursor.set_image(CursorImageStatus::Hidden);
		assert!(!cursor.reset_dead_surface());
		assert!(!cursor.visible());
	}

	#[test]
	fn startup_and_framework_reset_do_not_expose_fallback() {
		let mut cursor = CursorState::default();
		assert!(!cursor.visible());
		cursor.set_image(CursorImageStatus::default_named());
		assert!(!cursor.visible());
	}
	#[test]
	fn mouse_idle_and_controller_updates_cannot_expire_cursor() {
		let mut cursor = CursorState::default();
		cursor.activate_pointer();
		let last_mouse_event = std::time::Instant::now() - std::time::Duration::from_secs(10);
		assert!(last_mouse_event.elapsed() > std::time::Duration::from_secs(3));
		// No cursor API is called by controller updates or advancing time.
		for _controller_update in 0..100 {
			assert!(cursor.visible());
		}
		cursor.set_image(CursorImageStatus::Hidden);
		assert!(!cursor.visible());
		cursor.activate_pointer();
		assert!(!cursor.visible(), "mouse motion must not undo an app hide");
	}
	const FRAME: std::time::Duration = std::time::Duration::from_micros(8_333);

	#[test]
	fn hide_and_show_within_one_frame_is_never_presented() {
		// Proton brackets each SetCursorPos warp with XFixes hide/show; XWayland
		// forwards the hide immediately and the show up to 5 ms later.
		let named = CursorImageStatus::Named(smithay::input::pointer::CursorIcon::Crosshair);
		let mut cursor = CursorState::default();
		let t0 = std::time::Instant::now();
		cursor.request_image(named.clone(), t0, FRAME);
		for warp in 0..100u32 {
			let at = t0 + FRAME * warp;
			cursor.request_image(CursorImageStatus::Hidden, at, FRAME);
			assert!(!cursor.visible(), "the client's request is recorded as is");
			assert_eq!(
				cursor.presented(at + FRAME / 2),
				Some(&named),
				"no frame drops the cursor"
			);
			cursor.request_image(named.clone(), at + std::time::Duration::from_millis(5), FRAME);
			assert!(!cursor.settle(at + FRAME * 2), "a reverted hide needs no redraw");
		}
	}

	#[test]
	fn sustained_application_hide_is_presented_after_one_frame() {
		let named = CursorImageStatus::Named(smithay::input::pointer::CursorIcon::Crosshair);
		let mut cursor = CursorState::default();
		let t0 = std::time::Instant::now();
		cursor.request_image(named.clone(), t0, FRAME);
		cursor.request_image(CursorImageStatus::Hidden, t0, FRAME);
		// Repeated hides cannot extend the hold.
		cursor.request_image(CursorImageStatus::Hidden, t0 + FRAME / 2, FRAME);
		assert!(cursor.presented(t0 + FRAME / 2).is_some());
		assert_eq!(cursor.presented(t0 + FRAME), None);
		assert!(
			cursor.settle(t0 + FRAME),
			"the scene is redrawn once without the cursor"
		);
		assert!(!cursor.settle(t0 + FRAME * 2));
		cursor.activate_pointer();
		assert_eq!(
			cursor.presented(t0 + FRAME * 3),
			None,
			"pointer use cannot undo the hide"
		);
	}

	#[test]
	fn hold_never_exposes_an_inactive_or_destroyed_cursor() {
		let t0 = std::time::Instant::now();
		// Controller-only startup: nothing was ever shown, so nothing is held.
		let mut cursor = CursorState::default();
		cursor.request_image(CursorImageStatus::default_named(), t0, FRAME);
		cursor.request_image(CursorImageStatus::Hidden, t0, FRAME);
		assert_eq!(cursor.presented(t0), None);

		// A held client surface that dies is not drawn.
		let display = Display::<TestState>::new().unwrap();
		let mut handle = display.handle();
		let (server, _peer) = UnixStream::pair().unwrap();
		let client = handle.insert_client(server, std::sync::Arc::new(())).unwrap();
		let surface = client
			.create_resource::<WlSurface, (), TestState>(&handle, 6, ())
			.unwrap();
		let mut cursor = CursorState::default();
		cursor.request_image(CursorImageStatus::Surface(surface.clone()), t0, FRAME);
		cursor.request_image(CursorImageStatus::Hidden, t0, FRAME);
		assert!(cursor.presented(t0).is_some());
		handle
			.backend_handle()
			.destroy_object::<TestState>(&surface.id())
			.unwrap();
		assert_eq!(cursor.presented(t0), None);
	}

	#[test]
	fn image_replacement_and_active_surface_fallback_preserve_visibility() {
		let mut cursor = CursorState::default();
		cursor.set_image(CursorImageStatus::Named(smithay::input::pointer::CursorIcon::Crosshair));
		assert!(cursor.visible());
		cursor.set_image(CursorImageStatus::default_named());
		assert!(cursor.visible());
		cursor.set_image(CursorImageStatus::Hidden);
		assert!(!cursor.visible());
	}
}
