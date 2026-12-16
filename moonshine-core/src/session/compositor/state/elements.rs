//! Render elements of the composited scene and their placement on the output.

use crate::session::compositor::cursor::PointerRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement, RescaleRenderElement};
use smithay::backend::renderer::element::{Element, Id, RenderElement};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::desktop::space::SpaceRenderElements;
use smithay::utils::Point;

// Combined render element type for compositing space + cursor elements.
// We use GlesRenderer concretely (no generics) to avoid complex trait bound issues.
pub(crate) enum OutputRenderElements {
	Space(
		SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>,
		Option<GlesTexProgram>,
	),
	Pointer(PointerRenderElement<GlesRenderer>, Option<GlesTexProgram>),
}

impl Element for OutputRenderElements {
	fn id(&self) -> &Id {
		match self {
			Self::Space(e, _) => e.id(),
			Self::Pointer(e, _) => e.id(),
		}
	}

	fn current_commit(&self) -> CommitCounter {
		match self {
			Self::Space(e, _) => e.current_commit(),
			Self::Pointer(e, _) => e.current_commit(),
		}
	}

	fn geometry(&self, scale: smithay::utils::Scale<f64>) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.geometry(scale),
			Self::Pointer(e, _) => e.geometry(scale),
		}
	}

	fn src(&self) -> smithay::utils::Rectangle<f64, smithay::utils::Buffer> {
		match self {
			Self::Space(e, _) => e.src(),
			Self::Pointer(e, _) => e.src(),
		}
	}

	fn location(&self, scale: smithay::utils::Scale<f64>) -> smithay::utils::Point<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.location(scale),
			Self::Pointer(e, _) => e.location(scale),
		}
	}

	fn transform(&self) -> smithay::utils::Transform {
		match self {
			Self::Space(e, _) => e.transform(),
			Self::Pointer(e, _) => e.transform(),
		}
	}

	fn damage_since(
		&self,
		scale: smithay::utils::Scale<f64>,
		commit: Option<CommitCounter>,
	) -> DamageSet<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.damage_since(scale, commit),
			Self::Pointer(e, _) => e.damage_since(scale, commit),
		}
	}

	fn opaque_regions(&self, scale: smithay::utils::Scale<f64>) -> OpaqueRegions<i32, smithay::utils::Physical> {
		match self {
			Self::Space(e, _) => e.opaque_regions(scale),
			Self::Pointer(e, _) => e.opaque_regions(scale),
		}
	}

	fn alpha(&self) -> f32 {
		match self {
			Self::Space(e, _) => e.alpha(),
			Self::Pointer(e, _) => e.alpha(),
		}
	}

	fn kind(&self) -> smithay::backend::renderer::element::Kind {
		match self {
			Self::Space(e, _) => e.kind(),
			Self::Pointer(e, _) => e.kind(),
		}
	}
}

impl RenderElement<GlesRenderer> for OutputRenderElements {
	fn draw(
		&self,
		frame: &mut GlesFrame<'_, '_>,
		src: smithay::utils::Rectangle<f64, smithay::utils::Buffer>,
		dst: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
		damage: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
		opaque_regions: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>],
		cache: Option<&smithay::utils::user_data::UserDataMap>,
	) -> Result<(), GlesError> {
		let program = match self {
			Self::Space(_, p) | Self::Pointer(_, p) => p,
		};
		if let Some(program) = program {
			frame.override_default_tex_program(program.clone(), Vec::new());
		}
		let result = match self {
			Self::Space(e, _) => e.draw(frame, src, dst, damage, opaque_regions, cache),
			Self::Pointer(e, _) => e.draw(frame, src, dst, damage, opaque_regions, cache),
		};
		frame.clear_tex_program_override();
		result
	}

	fn underlying_storage(
		&self,
		renderer: &mut GlesRenderer,
	) -> Option<smithay::backend::renderer::element::UnderlyingStorage<'_>> {
		match self {
			Self::Space(e, _) => e.underlying_storage(renderer),
			Self::Pointer(e, _) => e.underlying_storage(renderer),
		}
	}
}

impl From<SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>> for OutputRenderElements {
	fn from(e: SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>) -> Self {
		Self::Space(e, None)
	}
}

impl From<PointerRenderElement<GlesRenderer>> for OutputRenderElements {
	fn from(e: PointerRenderElement<GlesRenderer>) -> Self {
		Self::Pointer(e, None)
	}
}

/// An output scaling transform: the scale and centering offset, and the
/// origin (the scaled window's top-left in physical output coordinates).
pub(super) type SceneTransform = (
	crate::session::compositor::scaling::OutputScale,
	smithay::utils::Point<i32, smithay::utils::Physical>,
);

/// Apply the same physical placement to borrowed elements for HDR visibility
/// and to owned elements for the draw.
pub(super) fn place_element<E: Element>(
	element: E,
	transform: Option<SceneTransform>,
	output_scale: f64,
) -> RelocateRenderElement<RescaleRenderElement<E>> {
	let Some((scale, origin)) = transform else {
		let rescaled = RescaleRenderElement::from_element(element, (0, 0).into(), 1.0);
		return RelocateRenderElement::from_element(rescaled, (0, 0), Relocate::Relative);
	};
	let center = Point::<i32, smithay::utils::Physical>::from((
		(scale.offset_x * output_scale).round() as i32,
		(scale.offset_y * output_scale).round() as i32,
	));
	let rescaled = RescaleRenderElement::from_element(element, origin, (scale.scale_x, scale.scale_y));
	RelocateRenderElement::from_element(rescaled, center - origin, Relocate::Relative)
}

/// A fullscreen opaque foreground hides the primary application's HDR surfaces.
pub(super) fn visible_hdr_source<T>(
	elements: impl Iterator<Item = impl Element>,
	hdr_surface: impl Fn(&Id) -> Option<T>,
	scale: smithay::utils::Scale<f64>,
	bounds: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
) -> Option<T> {
	for element in elements {
		let geometry = element.geometry(scale);
		if element.alpha() == 0.0 || geometry.is_empty() || !geometry.overlaps(bounds) {
			continue;
		}
		if let Some(surface) = hdr_surface(element.id()) {
			return Some(surface);
		}
		if element
			.opaque_regions(scale)
			.iter()
			.any(|region| smithay::utils::Rectangle::new(region.loc + geometry.loc, region.size).contains_rect(bounds))
		{
			break;
		}
	}
	None
}

pub(super) enum SceneRenderList {
	Unscaled(Vec<OutputRenderElements>),
	Scaled(Vec<(OutputRenderElements, Option<SceneTransform>)>),
}

impl SceneRenderList {
	pub(super) fn for_each_element_mut(&mut self, f: impl FnMut(&mut OutputRenderElements)) {
		match self {
			Self::Unscaled(list) => list.iter_mut().for_each(f),
			Self::Scaled(list) => list.iter_mut().map(|(e, _)| e).for_each(f),
		}
	}

	pub(super) fn len(&self) -> usize {
		match self {
			Self::Unscaled(list) => list.len(),
			Self::Scaled(list) => list.len(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn letterboxed_sdr_foreground_leaves_the_hdr_background_visible() {
		use crate::session::compositor::scaling::{OutputScale, UpscaleScaler};
		use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
		use smithay::backend::renderer::element::{Element, Id, Kind};
		use smithay::utils::Rectangle;

		let layer = |size| {
			let buffer = SolidColorBuffer::new(size, [1.0; 4]);
			SolidColorRenderElement::from_buffer(&buffer, (0, 0), 1.0, 1.0, Kind::Unspecified)
		};
		let foreground = layer((2560, 1080));
		let game = layer((1920, 1080));
		let bounds = Rectangle::from_size((1920, 1080).into());
		let hdr = |id: &Id| (id == game.id()).then_some(());
		let visible = |transform| {
			let layers = [
				place_element(&foreground, transform, 1.0),
				place_element(&game, None, 1.0),
			];
			visible_hdr_source(layers.iter(), hdr, 1.0.into(), bounds).is_some()
		};
		assert!(!visible(None));
		let fit = OutputScale::for_source(UpscaleScaler::Fit, 1920.0, 1080.0, 2560.0, 1080.0, 1.0, 1.0);
		assert!(visible(Some((fit, (0, 0).into()))));
	}
}
