//! Color conversion in the scene's existing texture draw, with no extra pass.
use super::color_management::ImageDescription;
use super::frame::FrameColorSpace;
use smithay::backend::renderer::gles::{
	GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
};

/// The peak of an HDR picture that names none, in cd/m²: what most are made for.
const USUAL_PEAK: u32 = 1_000;

/// Peaks outside this range are more often a wrong declaration than a picture.
/// A higher one would darken the whole picture for highlights it never shows.
const PEAKS: std::ops::RangeInclusive<u32> = 400..=2_000;

const PEAK: &str = "peak";

/// The brightest light to expect from pixels described by `description`.
fn peak(description: &ImageDescription) -> u32 {
	// 0 stands for unknown, and so does the most that PQ can hold.
	let known = |nits: &u32| (1..10_000).contains(nits);
	let mastering = description.mastering_luminance.map(|(_, max)| max / 10_000);
	description
		.max_cll
		.filter(known)
		.or(mastering.filter(known))
		.unwrap_or(USUAL_PEAK)
		.clamp(*PEAKS.start(), *PEAKS.end())
}

/// ST 2084's code value for `nits`.
fn encode_pq(nits: u32) -> f32 {
	let p = (f64::from(nits) / 10_000.0).powf(0.159_301_757_812_5);
	((0.835_937_5 + 18.851_562_5 * p) / (1.0 + 18.687_5 * p)).powf(78.843_75) as f32
}

/// The conversion for one surface.
#[derive(Clone)]
pub(super) struct ColorProgram {
	program: GlesTexProgram,
	/// The PQ-encoded peak, for the conversions that roll highlights off.
	peak: Option<f32>,
}

impl ColorProgram {
	/// Draw textures with it from now on.
	pub fn apply(&self, frame: &mut GlesFrame<'_, '_>) {
		let uniforms = self.peak.map(|peak| Uniform::new(PEAK, peak));
		frame.override_default_tex_program(self.program.clone(), uniforms.into_iter().collect());
	}
}

/// HDR pixels in an SDR picture: their highlights are rolled off.
fn rolls_off(source: FrameColorSpace, target: FrameColorSpace) -> bool {
	source.is_hdr() && !target.is_hdr()
}

/// `color.frag`'s number for a source encoding.
fn source_number(source: FrameColorSpace) -> usize {
	SOURCES.iter().position(|&known| known == source).unwrap_or(0)
}

const SOURCES: [FrameColorSpace; 4] = [
	FrameColorSpace::Srgb,
	FrameColorSpace::Bt2020Pq,
	FrameColorSpace::ScrgbLinear,
	FrameColorSpace::Gamma22,
];
const TARGETS: [FrameColorSpace; 2] = [FrameColorSpace::Srgb, FrameColorSpace::Bt2020Pq];

pub(super) struct ColorShaders([[Option<GlesTexProgram>; SOURCES.len()]; TARGETS.len()]);

impl ColorShaders {
	pub fn new(renderer: &mut GlesRenderer) -> Result<Self, GlesError> {
		let mut programs = std::array::from_fn(|_| std::array::from_fn(|_| None));
		for (target, row) in programs.iter_mut().enumerate() {
			for (source, slot) in row.iter_mut().enumerate() {
				if SOURCES[source] == TARGETS[target] {
					continue;
				}
				let shader = include_str!("color.frag").replace(
					"//_DEFINES_",
					&format!("//_DEFINES_\n#define SOURCE {source}\n#define TARGET {target}"),
				);
				let uniforms =
					rolls_off(SOURCES[source], TARGETS[target]).then(|| UniformName::new(PEAK, UniformType::_1f));
				*slot = Some(renderer.compile_custom_texture_shader(shader, uniforms.as_slice())?);
			}
		}
		Ok(Self(programs))
	}

	/// The program that draws a surface of `description` (none for plain sRGB) into a picture in
	/// `target`. `None` if its pixels stay as they are.
	pub fn program(&self, description: Option<ImageDescription>, target: FrameColorSpace) -> Option<ColorProgram> {
		let description = description.unwrap_or_else(ImageDescription::srgb);
		let source = description.to_frame_color_space();
		let row = &self.0[usize::from(target == FrameColorSpace::Bt2020Pq)];
		Some(ColorProgram {
			program: row[source_number(source)].clone()?,
			peak: rolls_off(source, target).then(|| encode_pq(peak(&description))),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use smithay::{
		backend::{
			allocator::Fourcc,
			egl::{EGLContext, EGLDisplay},
			renderer::{Bind, ExportMem, Frame, ImportMem, Offscreen, Renderer, gles::GlesRenderbuffer},
		},
		utils::{Rectangle, Transform},
	};

	/// Draws single pixels. Readback is confined to these tests; production draws stay on the GPU.
	struct Pixels {
		renderer: GlesRenderer,
		shaders: ColorShaders,
		target: GlesRenderbuffer,
	}

	impl Pixels {
		fn new() -> Self {
			let path = crate::healthcheck::find_render_node(&None).unwrap();
			let fd = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
			let device = smithay::backend::allocator::gbm::GbmDevice::new(fd).unwrap();
			// SAFETY: the EGL display owns its GBM device, and the context keeps the display.
			let display = unsafe { EGLDisplay::new(device) }.unwrap();
			let context = EGLContext::new(&display).unwrap();
			// SAFETY: each test operates on one thread.
			let mut renderer = unsafe { GlesRenderer::new(context) }.unwrap();
			let shaders = ColorShaders::new(&mut renderer).unwrap();
			let target = renderer.create_buffer(Fourcc::Abgr8888, (1, 1).into()).unwrap();
			Self {
				renderer,
				shaders,
				target,
			}
		}

		fn draw(
			&mut self,
			bytes: &[u8],
			format: Fourcc,
			description: ImageDescription,
			color: FrameColorSpace,
		) -> [u8; 4] {
			let one = Rectangle::from_size((1, 1).into());
			let texture = self
				.renderer
				.import_memory(bytes, format, (1, 1).into(), false)
				.unwrap();
			let mut fb = self.renderer.bind(&mut self.target).unwrap();
			let mut frame = self.renderer.render(&mut fb, (1, 1).into(), Transform::Normal).unwrap();
			if let Some(program) = self.shaders.program(Some(description), color) {
				program.apply(&mut frame);
			}
			frame.clear([0.0, 0.0, 0.0, 0.0].into(), &[one]).unwrap();
			frame
				.render_texture_at(&texture, (0, 0).into(), 1, 1.0, Transform::Normal, &[one], &[], 1.0)
				.unwrap();
			let fence = frame.finish().unwrap();
			self.renderer.wait(&fence).unwrap();
			let mapping = self
				.renderer
				.copy_framebuffer(&fb, Rectangle::from_size((1, 1).into()), Fourcc::Abgr8888)
				.unwrap();
			self.renderer.map_texture(&mapping).unwrap()[..4].try_into().unwrap()
		}

		/// A PQ gray in an SDR picture.
		fn pq_gray(&mut self, code: u8, description: ImageDescription) -> u8 {
			let pixel = self.draw(
				&[code, code, code, 255],
				Fourcc::Abgr8888,
				description,
				FrameColorSpace::Srgb,
			);
			assert!(
				pixel[0].abs_diff(pixel[1]) <= 1 && pixel[0].abs_diff(pixel[2]) <= 1,
				"{pixel:?}"
			);
			pixel[0]
		}
	}

	fn assert_near(actual: &[u8], expected: &[u8]) {
		let near = actual.iter().zip(expected).all(|(a, b)| a.abs_diff(*b) <= 1);
		assert!(near, "pixel {actual:?}, expected {expected:?}");
	}

	#[test]
	fn the_peak_is_what_the_picture_declares_within_reason() {
		let pq = ImageDescription::bt2020_pq();
		assert_eq!(peak(&pq), 1_000);
		let mastered = ImageDescription {
			mastering_luminance: Some((50, 6_000_000)),
			..pq
		};
		assert_eq!(peak(&mastered), 600);
		for (max_cll, expected) in [(0, 600), (10_000, 600), (800, 800), (4_000, 2_000), (100, 400)] {
			let declared = ImageDescription {
				max_cll: Some(max_cll),
				..mastered
			};
			assert_eq!(peak(&declared), expected, "{max_cll}");
		}
		assert!((encode_pq(1_000) - 0.751_827).abs() < 1e-5);
	}

	#[test]
	#[ignore = "needs an EGL-capable GPU render node"]
	fn native_color_draw_preserves_pq_and_scales_linear_light() {
		use FrameColorSpace::Bt2020Pq;
		let mut pixels = Pixels::new();
		let (srgb, pq, linear) = (
			ImageDescription::srgb(),
			ImageDescription::bt2020_pq(),
			ImageDescription::scrgb_linear(),
		);
		// PQ input uses the ordinary texture draw, without another OETF.
		let pixel = pixels.draw(&[191, 191, 191, 255], Fourcc::Abgr8888, pq, Bt2020Pq);
		assert_near(&pixel[..3], &[191; 3]);
		// ST 2084: 80 nits = 0.48585677; linear scRGB 1.0 is exactly 80 nits.
		let linear_white = [0x00, 0x3c, 0x00, 0x3c, 0x00, 0x3c, 0x00, 0x3c];
		let pixel = pixels.draw(&linear_white, Fourcc::Abgr16161616f, linear, Bt2020Pq);
		assert_near(&pixel[..3], &[124; 3]);
		// Buffer depth does not declare linear HDR. An sRGB FP16 white is SDR white.
		let pixel = pixels.draw(&linear_white, Fourcc::Abgr16161616f, srgb, Bt2020Pq);
		assert_near(&pixel[..3], &[148; 3]);
		// A BT.709 red primary maps to all three BT.2020 channels. These
		// ST 2084 code values catch a transposed or omitted gamut matrix.
		let linear_red = [0x00, 0x3c, 0, 0, 0, 0, 0x00, 0x3c];
		let pixel = pixels.draw(&linear_red, Fourcc::Abgr16161616f, linear, Bt2020Pq);
		assert_near(&pixel[..3], &[112, 65, 42]);
		// SDR reference white is anchored to the HDR output's 203-nit white.
		let pixel = pixels.draw(&[255, 255, 255, 255], Fourcc::Abgr8888, srgb, Bt2020Pq);
		assert_near(&pixel[..3], &[148; 3]);
		// The shader unpremultiplies before transfer conversion, then restores alpha.
		let pixel = pixels.draw(&[128, 128, 128, 128], Fourcc::Abgr8888, srgb, Bt2020Pq);
		assert_near(&pixel[..3], &[74; 3]);
	}

	/// Expected values from BT.2390's equations, computed apart from the shader.
	#[test]
	#[ignore = "needs an EGL-capable GPU render node"]
	fn hdr_highlights_roll_off_in_an_sdr_picture() {
		let mut pixels = Pixels::new();
		let pq = ImageDescription::bt2020_pq();
		// SDR applications are not touched.
		let sdr = pixels.shaders.program(None, FrameColorSpace::Srgb);
		assert!(sdr.is_none());
		// 30 and 94 nits stay; 202, 456 and 1010 nits stay apart instead of all being white.
		for (code, expected) in [
			(0, 0),
			(100, 107),
			(128, 181),
			(148, 229),
			(170, 252),
			(192, 255),
			(255, 255),
		] {
			assert_near(&[pixels.pq_gray(code, pq)], &[expected]);
		}
		// A darker picture needs less room.
		let dim = ImageDescription {
			max_cll: Some(400),
			..pq
		};
		assert_near(&[pixels.pq_gray(148, dim)], &[244]);

		// A bright flame stays orange: cut off, it would be the yellow (255, 255, 168).
		let mut scrgb = |r: u16, g: u16, b: u16| {
			let bytes: Vec<u8> = [r, g, b, 0x3c00].iter().flat_map(|half| half.to_le_bytes()).collect();
			let linear = ImageDescription::scrgb_linear();
			pixels.draw(&bytes, Fourcc::Abgr16161616f, linear, FrameColorSpace::Srgb)
		};
		// Halves: 12.5, 5.0 and 1.0, times 80 nits.
		assert_near(&scrgb(0x4a40, 0x4500, 0x3c00), &[255, 170, 80, 255]);
		assert_near(&scrgb(0x3c00, 0x3c00, 0x3c00), &[169, 169, 169, 255]);
		// -0.5: outside the gamut on one side only, so no channel is lost to the others.
		let green = scrgb(0xb800, 0x3c00, 0x3800);
		assert!(green[0] == 0 && green[1] > green[2] && green[2] > 100, "{green:?}");
	}
}
