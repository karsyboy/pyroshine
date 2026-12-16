//! The compositor's GPU: render node, EGL renderer, capture buffer allocator and
//! the formats both EGL and the encoders can use.

use std::path::PathBuf;

use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::gles::{Capability, GlesRenderer};

use super::color_render::ColorShaders;
use crate::gpu::ImportableModifiers;
use crate::session::capture::{CaptureBackend, CaptureCapabilities};

/// A capture buffer format and the modifiers GLES renders and Vulkan imports.
pub(super) type RenderFormat = (Fourcc, Vec<Modifier>);

pub(super) struct Graphics {
	pub(super) render_node: PathBuf,
	/// The encoders' view of the same GPU, retained across stream epochs.
	pub(super) capture_context: pixelforge::VideoContext,
	pub(super) allocator: GbmAllocator<std::fs::File>,
	pub(super) renderer: GlesRenderer,
	/// Scene color transforms; direct export never uses them.
	pub(super) color_shaders: ColorShaders,
	pub(super) formats: RenderFormats,
}

pub(super) struct RenderFormats {
	/// Client DMA-BUFs the encoders can read in place (direct export, layers).
	pub(super) importable: ImportableModifiers,
	pub(super) sdr: RenderFormat,
	/// `None` when HDR is configured off or no suitable format exists.
	pub(super) hdr: Option<RenderFormat>,
}

impl Graphics {
	/// Open the render node `gpu` selects and create everything that renders on
	/// it. No DRM master is needed for headless operation.
	pub(super) fn open(gpu: &Option<String>, hdr: bool) -> Result<Self, String> {
		let render_node = crate::healthcheck::find_render_node(gpu)?;
		tracing::debug!("Using render node: {}", render_node.display());
		// Must use read-write access: DRM render nodes require O_RDWR for
		// GPU buffer mapping (amdgpu_bo_cpu_map fails with EACCES otherwise).
		let node = std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(&render_node)
			.map_err(|e| format!("Failed to open render node {}: {e}", render_node.display()))?;
		// Resolve against the actual opened device before publishing readiness or
		// launching an application.
		let capture_context = crate::gpu::capture_context(&node)?;
		let importable = ImportableModifiers::query(&capture_context);
		// Each GBM device owns its file, so EGL needs a separate handle.
		let egl_node = node
			.try_clone()
			.map_err(|e| format!("Failed to clone render node handle: {e}"))?;
		let allocator = GbmAllocator::new(
			GbmDevice::new(node).map_err(|e| format!("Failed to create GBM device for allocator: {e}"))?,
			GbmBufferFlags::RENDERING,
		);
		let mut renderer = create_renderer(egl_node)?;
		let formats = RenderFormats::select(&renderer, importable, hdr)?;
		let color_shaders =
			ColorShaders::new(&mut renderer).map_err(|e| format!("Failed to compile scene color shaders: {e}"))?;
		Ok(Self {
			render_node,
			capture_context,
			allocator,
			renderer,
			color_shaders,
			formats,
		})
	}

	pub(super) fn capabilities(&self, presentation_pacing: bool) -> CaptureCapabilities {
		CaptureCapabilities {
			backend: CaptureBackend::Isolated,
			render_node: self.render_node.clone(),
			sdr_format: self.formats.sdr.0,
			hdr_format: self.formats.hdr.as_ref().map(|(fourcc, _)| *fourcc),
			presentation_pacing,
		}
	}
}

fn create_renderer(node: std::fs::File) -> Result<GlesRenderer, String> {
	let device = GbmDevice::new(node).map_err(|e| format!("Failed to create GBM device for EGL: {e}"))?;
	// SAFETY: the display owns the GBM device it is created from.
	let display = unsafe { EGLDisplay::new(device) }.map_err(|e| format!("Failed to create EGL display: {e}"))?;
	let context = match EGLContext::new_with_priority(&display, ContextPriority::High) {
		Ok(context) => context,
		Err(err) => {
			tracing::debug!("High-priority EGL context unavailable ({err}); falling back to default priority");
			EGLContext::new(&display).map_err(|e| format!("Failed to create EGL context: {e}"))?
		},
	};
	// Use all supported capabilities except per-texture Fencing.
	// Moonshine renders with a single non-shared EGL context and the
	// frame-level EGLFence (ExportFence) already ensures all GPU work is
	// complete before the DMA-BUF is handed to Vulkan. Per-texture read
	// fences are redundant here and DMA-BUF implicit sync protects client
	// buffer reuse. Removing them saves ~3% compositor-thread CPU
	// (TextureSync::update_read overhead).
	//
	// SAFETY: the context is current on no other thread; only the compositor
	// thread, which creates it here, ever uses it.
	let capabilities = unsafe { GlesRenderer::supported_capabilities(&context) }
		.map_err(|e| format!("Failed to query renderer capabilities: {e}"))?;
	let capabilities = capabilities.into_iter().filter(|c| *c != Capability::Fencing);
	// SAFETY: as above; the renderer takes ownership of the context.
	unsafe { GlesRenderer::with_capabilities(context, capabilities) }
		.map_err(|e| format!("Failed to create GLES renderer: {e}"))
}

impl RenderFormats {
	/// Capture buffers are rendered by GLES and read by the encoders' Vulkan
	/// device, so only modifiers both support are usable (see
	/// [`ImportableModifiers`]).
	///
	/// HDR prefers FP16 over 10-bit: scRGB (EXTENDED_SRGB_LINEAR) content has
	/// highlights above 1.0 that a 10-bit UNORM render buffer would clamp at
	/// composite time, and BT.2020+PQ content (values in [0,1]) is held
	/// losslessly either way. SDR prefers 8-bit ABGR/XBGR, the default of Vulkan
	/// WSI on Wayland: with ARGB, GL swaps the red and blue channels of blits.
	fn select(renderer: &GlesRenderer, importable: ImportableModifiers, hdr: bool) -> Result<Self, String> {
		let renderable = renderer.egl_context().dmabuf_render_formats();
		tracing::debug!("Supported DMA-BUF render formats: {}", renderable.iter().count());
		let select = |preferred: &[Fourcc]| {
			preferred.iter().find_map(|&fourcc| {
				let modifiers: Vec<Modifier> = renderable
					.iter()
					.filter(|f| f.code == fourcc && importable.contains(fourcc as u32, u64::from(f.modifier)))
					.map(|f| f.modifier)
					.collect();
				(!modifiers.is_empty()).then_some((fourcc, modifiers))
			})
		};
		let sdr =
			select(&[Fourcc::Abgr8888, Fourcc::Xbgr8888, Fourcc::Argb8888, Fourcc::Xrgb8888]).ok_or_else(|| {
				format!(
					"No 8-bit RGB DMA-BUF format is both renderable by EGL and importable by Vulkan \
				 ({} EGL render formats, {} Vulkan-importable format modifiers)",
					renderable.iter().count(),
					importable.len()
				)
			})?;
		let hdr = hdr
			.then(|| select(&[Fourcc::Abgr16161616f, Fourcc::Abgr2101010]))
			.flatten();
		Ok(Self { importable, sdr, hdr })
	}

	/// The format of an SDR or HDR output.
	pub(super) fn of(&self, hdr: bool) -> Result<RenderFormat, String> {
		if !hdr {
			return Ok(self.sdr.clone());
		}
		self.hdr
			.clone()
			.ok_or_else(|| "HDR was requested but the live compositor is not HDR capable".to_string())
	}
}
