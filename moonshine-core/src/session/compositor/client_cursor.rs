//! The pointer for a client that draws it itself (`capture::cursor`).
//!
//! While a client does, the pointer is left out of every frame and moving it
//! alone makes no frame. The event loop calls
//! [`MoonshineCompositor::report_cursor`] after each dispatch, so whatever
//! changed the pointer (client input, the application, a focus change or a hide
//! that outlasted its hold) is reported at once and in one place.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use smithay::backend::renderer::utils::{CommitCounter, RendererSurfaceStateUserData, with_renderer_surface_state};
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Point, Rectangle, Size, Transform};
use smithay::wayland::compositor::{self, RectangleKind};
use smithay::wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint};
use tokio::sync::watch;

use super::cursor::shm_overlay_pixels;
use super::frame::OverlayImage;
use super::input::find_surface_under;
use super::state::MoonshineCompositor;
use crate::session::capture::cursor::{
	CursorImage, CursorShape, CursorView, SeparationId, resize_premultiplied, straight_alpha,
};

/// What the application's pointer surface was last converted from.
#[derive(Clone, Debug, PartialEq)]
struct ImageSource {
	surface: ObjectId,
	commit: CommitCounter,
	hotspot: Point<i32, Logical>,
	/// Size in the stream.
	size: (u32, u32),
}

pub(super) struct ClientCursor {
	view: watch::Sender<Option<CursorView>>,
	separation: Option<SeparationId>,
	default_image: Option<Arc<CursorImage>>,
	/// Stream extent when this client began drawing the pointer.
	reference_extent: (u32, u32),
	/// `None` as a shape is an image without a visible pixel.
	shape: Option<(ImageSource, Option<CursorShape>)>,
	/// See [`CursorView::warps`].
	warps: u64,
}

impl ClientCursor {
	pub(super) fn new(view: watch::Sender<Option<CursorView>>, default_cursor: &OverlayImage) -> Self {
		let pixels = default_cursor
			.pixels
			.as_chunks::<4>()
			.0
			.iter()
			.flat_map(|pixel| straight_alpha(*pixel))
			.collect();
		let default_image = CursorImage::new(default_cursor.width, default_cursor.height, (0, 0), pixels).map(Arc::new);
		Self {
			view,
			separation: None,
			default_image,
			reference_extent: (1, 1),
			shape: None,
			warps: 0,
		}
	}

	/// Whether the client draws the pointer, so frames must not show it.
	pub(super) fn separate(&self) -> bool {
		self.separation.is_some()
	}

	/// The application moved the pointer.
	pub(super) fn warped(&mut self) {
		self.warps = self.warps.wrapping_add(1);
	}
}

impl MoonshineCompositor {
	pub(super) fn separate_cursor(&mut self, separation: Option<SeparationId>) {
		if self.client_cursor.separation == separation {
			return;
		}
		tracing::info!(separate = separation.is_some(), "The client draws the pointer itself");
		self.client_cursor.separation = separation;
		self.screen_dirty = true;
		if separation.is_some() {
			self.client_cursor.reference_extent = (self.width, self.height);
		} else {
			self.client_cursor.shape = None;
			self.client_cursor.view.send_replace(None);
		}
	}

	/// Whether `surface` is the image of a pointer that the client draws.
	pub(super) fn is_separate_cursor(&self, surface: &WlSurface) -> bool {
		self.client_cursor.separate()
			&& matches!(&self.cursor.image, CursorImageStatus::Surface(image) if image == surface)
	}

	/// The pointer moved or looks different: that is a new picture only while
	/// frames show it.
	pub(super) fn cursor_changed(&mut self) {
		self.screen_dirty |= !self.client_cursor.separate();
	}

	pub(super) fn report_cursor(&mut self) {
		let Some(separation) = self.client_cursor.separation else {
			return;
		};
		let presented = self.cursor.presented(Instant::now()).cloned();
		let shape = match &presented {
			None => None,
			Some(CursorImageStatus::Surface(surface)) => self.surface_shape(surface),
			Some(_) => Some(CursorShape::Default(self.client_cursor.default_image.clone())),
		};
		let visible = shape.is_some();
		let output = self.output_rect().size;
		let view = CursorView {
			separation,
			shape: shape.unwrap_or(CursorShape::Default(self.client_cursor.default_image.clone())),
			visible,
			position: normalize(self.scene_to_output(self.cursor_position), output),
			clip: visible.then(|| self.cursor_clip(output)).flatten(),
			warps: self.client_cursor.warps,
		};
		self.client_cursor.view.send_if_modified(|current| {
			let changed = current.as_ref() != Some(&view);
			if changed {
				*current = Some(view);
			}
			changed
		});
	}

	/// The image of an application's pointer surface, converted once per change.
	/// `None` for a wholly transparent one, with which some applications hide
	/// their pointer.
	fn surface_shape(&mut self, surface: &WlSurface) -> Option<CursorShape> {
		let Some(source) = self.image_source(surface) else {
			return Some(CursorShape::Default(self.client_cursor.default_image.clone()));
		};
		if let Some((cached, shape)) = &self.client_cursor.shape
			&& *cached == source
		{
			return shape.clone();
		}
		let shape = match read_image(surface, &source) {
			Some(image) => image
				.rgba
				.iter()
				.skip(3)
				.step_by(4)
				.any(|alpha| *alpha != 0)
				.then(|| CursorShape::Image(Arc::new(image))),
			None => {
				tracing::debug!(
					?source,
					"The client shows its own arrow for a pointer image that cannot be sent"
				);
				Some(CursorShape::Default(self.client_cursor.default_image.clone()))
			},
		};
		self.client_cursor.shape = Some((source, shape.clone()));
		shape
	}

	fn image_source(&self, surface: &WlSurface) -> Option<ImageSource> {
		if !surface.alive() {
			return None;
		}
		let (commit, size) =
			with_renderer_surface_state(surface, |state| Some((state.current_commit(), state.surface_size()?)))
				.flatten()?;
		let hotspot = compositor::with_states(surface, |states| {
			let attributes = states.data_map.get::<Mutex<CursorImageAttributes>>()?;
			attributes.lock().ok().map(|attributes| attributes.hotspot)
		});
		// The size GLES would draw it at.
		let scale = self.output.current_scale().fractional_scale();
		let (x, y) = self
			.input_output_scale()
			.map_or((1.0, 1.0), |(transform, _)| (transform.scale_x, transform.scale_y));
		// The desktop client scales these pixels with the picture. When the game
		// itself has resized, the scene transform may be 1:1 even though that
		// picture will be enlarged on the client's display.
		let limit = cursor_scale_limit(self.client_cursor.reference_extent, (self.width, self.height));
		let pixels = |length: i32, factor: f64| {
			let factor = if limit < 1.0 { factor.min(limit) } else { factor };
			(f64::from(length) * scale * factor).round().max(1.0) as u32
		};
		Some(ImageSource {
			surface: surface.id(),
			commit,
			hotspot: hotspot.unwrap_or_default(),
			size: (pixels(size.w, x), pixels(size.h, y)),
		})
	}

	/// The area an application keeps a visible pointer in; `None` when it is
	/// free, which includes an area as large as the picture.
	fn cursor_clip(&self, output: Size<i32, Logical>) -> Option<[u16; 4]> {
		// XWayland reports a warp as a short lock around a hide. The hide is not
		// presented (`CursorState`), and neither is its lock.
		if matches!(self.cursor.image, CursorImageStatus::Hidden) {
			return None;
		}
		let pointer = self.seat.get_pointer()?;
		let (surface, origin) = find_surface_under(self)?;
		// Read first: the constraint is looked up with the surface locked.
		let whole = Rectangle::from_size(Self::surface_source_size(&surface)?.into());
		let area = with_pointer_constraint(&surface, &pointer, |constraint| {
			let constraint = constraint.filter(|constraint| constraint.is_active())?;
			let PointerConstraint::Confined(confined) = &*constraint else {
				return Some(None);
			};
			let region = confined.region().and_then(|region| {
				let added = region
					.rects
					.iter()
					.filter(|(kind, _)| matches!(kind, RectangleKind::Add));
				added.map(|(_, rect)| *rect).reduce(Rectangle::merge)
			});
			Some(Some(region.map_or(Some(whole), |region| region.intersection(whole))?))
		})?;
		let Some(area) = area else {
			let (x, y) = normalize(self.scene_to_output(self.cursor_position), output);
			return Some([x, y, x, y]);
		};
		let first = area.loc.to_f64() + origin;
		let end = first + Point::from((f64::from(area.size.w), f64::from(area.size.h)));
		normalized_clip(self.scene_to_output(first), self.scene_to_output(end), output)
	}
}

fn cursor_scale_limit(reference: (u32, u32), current: (u32, u32)) -> f64 {
	(f64::from(current.0) / f64::from(reference.0))
		.min(f64::from(current.1) / f64::from(reference.1))
		.min(1.0)
}

/// The surface region has exclusive ends. Project its edges before converting
/// the right and bottom to inclusive positions in the output. Subtracting a
/// scene pixel first falsely confines a full picture when it is scaled up.
fn normalized_clip(
	first: Point<f64, Logical>,
	end: Point<f64, Logical>,
	output: Size<i32, Logical>,
) -> Option<[u16; 4]> {
	let last = Point::from(((end.x - 1.0).max(first.x), (end.y - 1.0).max(first.y)));
	let (left, top) = normalize(first, output);
	let (right, bottom) = normalize(last, output);
	let clip = [left, top, right, bottom];
	(!covers_picture(clip)).then_some(clip)
}

/// Whether an area is the whole picture, but for rounding.
fn covers_picture([left, top, right, bottom]: [u16; 4]) -> bool {
	const SLACK: u16 = u16::MAX / 1000;
	left <= SLACK && top <= SLACK && right >= u16::MAX - SLACK && bottom >= u16::MAX - SLACK
}

fn normalize(point: Point<f64, Logical>, output: Size<i32, Logical>) -> (u16, u16) {
	let axis = |at: f64, length: i32| {
		let last = f64::from((length - 1).max(1));
		(at.clamp(0.0, last) / last * f64::from(u16::MAX)).round() as u16
	};
	(axis(point.x, output.w), axis(point.y, output.h))
}

/// The longest side of a pointer image, before and after scaling. An application chooses both, and a limit for the
/// number of pixels is not enough: scaling a column of millions to a row makes every pixel from the whole column.
const MAX_SIDE: u32 = 2048;

/// Convert the surface's `wl_shm` buffer. `None` for anything that needs a
/// renderer: DMA-BUFs, transforms, crops and unusual formats, and for a side
/// above [`MAX_SIDE`].
fn read_image(surface: &WlSurface, source: &ImageSource) -> Option<CursorImage> {
	// A viewport can ask for any size, whatever the buffer's.
	if source.size.0.max(source.size.1) > MAX_SIDE {
		return None;
	}
	let (width, height, pixels, logical) = compositor::with_states(surface, |states| {
		let state = states.data_map.get::<RendererSurfaceStateUserData>()?.lock().unwrap();
		let (view, whole) = (state.view()?, state.buffer_size()?);
		if state.buffer_transform() != Transform::Normal || view.src.size != whole.to_f64() {
			return None;
		}
		let (width, height, pixels) = smithay::wayland::shm::with_buffer_contents(state.buffer()?, |ptr, len, data| {
			let sides = data.width.max(data.height).unsigned_abs();
			(sides <= MAX_SIDE)
				.then(|| shm_overlay_pixels(ptr, len, &data))
				.flatten()
		})
		.ok()
		.flatten()?;
		Some((width, height, pixels, view.dst))
	})?;
	let (to_width, to_height) = source.size;
	let mut rgba = resize_premultiplied(&pixels, (width, height), source.size);
	for pixel in rgba.as_chunks_mut::<4>().0 {
		let [blue, green, red, alpha] = *pixel;
		*pixel = straight_alpha([red, green, blue, alpha]);
	}
	let hotspot = |at: i32, logical: i32, length: u32| {
		(f64::from(at.max(0)) * f64::from(length) / f64::from(logical.max(1))) as u32
	};
	let hotspot = (
		hotspot(source.hotspot.x, logical.w, to_width),
		hotspot(source.hotspot.y, logical.h, to_height),
	);
	CursorImage::new(to_width, to_height, hotspot, rgba.into())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_full_surface_scaled_up_does_not_confine_the_cursor() {
		let output = Size::from((1152, 720));
		assert_eq!(normalized_clip((0.0, 0.0).into(), (1152.0, 720.0).into(), output), None);
		assert!(normalized_clip((0.0, 0.0).into(), (1130.0, 700.0).into(), output).is_some());
	}

	#[test]
	fn cursor_size_limit_follows_downward_resizes_and_clears_on_recovery() {
		let reference = (1920, 1200);
		assert_eq!(cursor_scale_limit(reference, (1152, 720)), 0.6);
		assert_eq!(cursor_scale_limit(reference, (1230, 768)), 0.64);
		assert_eq!(cursor_scale_limit(reference, reference), 1.0);
		assert_eq!(cursor_scale_limit(reference, (2560, 1600)), 1.0);
	}

	#[test]
	fn positions_span_the_picture_and_stay_inside_it() {
		let output = Size::from((1920, 1080));
		let at = |x: f64, y: f64| normalize(Point::from((x, y)), output);
		assert_eq!(at(0.0, 0.0), (0, 0));
		assert_eq!(at(1919.0, 1079.0), (u16::MAX, u16::MAX));
		assert_eq!(at(-50.0, 4000.0), (0, u16::MAX));
		assert_eq!(at(959.5, 539.5), (32768, 32768));
	}

	#[test]
	fn an_area_as_large_as_the_picture_confines_nothing() {
		assert!(covers_picture([0, 0, u16::MAX, u16::MAX]));
		assert!(covers_picture([20, 0, u16::MAX, u16::MAX - 20]));
		assert!(!covers_picture([0, 0, u16::MAX, u16::MAX / 2]));
		assert!(!covers_picture([700, 0, u16::MAX, u16::MAX]));
	}
}
