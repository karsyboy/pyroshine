//! Encoding one frame: import, late composition, submission and readback.

use std::os::fd::AsFd;
use std::ptr;
use std::time::{Duration, Instant};

use ash::vk;

use super::PyroWaveEncoder;
use super::codec::MappedBuffers;
use super::device::{DmabufDesc, ImportedImage, RenderFence, SharedRgbInput};
use super::ffi::{GpuSyncOperation, ImageView, Overlay, OverlayLayer, ScaledEncodeInfo};
use super::mapped::{EncodeTimes, FrameShape, MappedPyroWaveFrame};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace, MAX_OVERLAYS, OverlayContent, OverlayFormat};
use crate::session::stream::video::format::{BitDepth, ColorRange, TransferFunction};
use crate::session::stream::video::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};

/// The last completed frame, while the encoder's readback buffers still hold it.
#[derive(Clone, Copy)]
pub(super) struct LastMapped {
	shape: FrameShape,
	buffers: MappedBuffers,
}

impl LastMapped {
	/// The buffers and times of a replay, if the encoder's `current` buffers still hold the
	/// frame. A replay imports and submits nothing: only this check is its own.
	fn replay(self, current: impl FnOnce() -> Option<MappedBuffers>) -> Option<(MappedBuffers, EncodeTimes)> {
		let started = Instant::now();
		let buffers = current().filter(|buffers| *buffers == self.buffers)?;
		let times = EncodeTimes {
			wait: started.elapsed(),
			..Default::default()
		};
		Some((buffers, times))
	}
}

/// Keep or discard the replay snapshot after a failed C encode call.
///
/// PyroWave's C encoder never submits GPU work or resets `queued_fence` on an
/// error return; the only pre-submit mutation that can invalidate the previous
/// completed readback is `pyrowave_encoder_prepare_encode_buffers` replacing
/// `queued_bitstream` (or `queued_meta`) when the frame budget grows, which
/// either leaves the handle null (`probe` returns `None`) or allocates a
/// strictly larger buffer (changing [`MappedBuffers`]). Earlier failures
/// such as overlay image allocation leave the mapped buffers untouched, so
/// frame replay stays valid.
fn reconcile_last_mapped_after_submit_error(
	last_mapped: &mut Option<LastMapped>,
	probe: impl FnOnce() -> Option<MappedBuffers>,
) {
	if let Some(prev) = *last_mapped
		&& probe() != Some(prev.buffers)
	{
		*last_mapped = None;
	}
}

/// Warns when the frame budget limits the picture for a while.
#[derive(Default)]
pub(super) struct BudgetWatch {
	consecutive_near_limit: u32,
	last_warning: Option<Instant>,
}

impl BudgetWatch {
	const FRAMES: u32 = 30;
	const WARNING_INTERVAL: Duration = Duration::from_secs(30);

	fn record(&mut self, encoded_bytes: usize, maximum_frame_bytes: usize) {
		if encoded_bytes.saturating_mul(100) < maximum_frame_bytes.saturating_mul(98) {
			self.consecutive_near_limit = 0;
			return;
		}
		self.consecutive_near_limit = self.consecutive_near_limit.saturating_add(1);
		if self.consecutive_near_limit >= Self::FRAMES
			&& self
				.last_warning
				.is_none_or(|last| last.elapsed() >= Self::WARNING_INTERVAL)
		{
			tracing::warn!(
				encoded_bytes,
				maximum_frame_bytes,
				"PyroWave frames repeatedly saturate the configured frame budget; image quality may be rate-limited"
			);
			self.last_warning = Some(Instant::now());
		}
	}
}

/// What one submission uses: the source, its DMA-BUF layers and the fence of a
/// render that was still running.
#[derive(Default)]
pub(super) struct FrameImports {
	images: [Option<ImportedImage>; 1 + MAX_OVERLAYS],
	count: usize,
	render: Option<RenderFence>,
}

impl FrameImports {
	/// The number of images.
	pub(super) fn count(&self) -> usize {
		self.count
	}

	fn add(&mut self, image: ImportedImage) {
		self.images[self.count] = Some(image);
		self.count += 1;
	}
}

impl PyroWaveEncoder {
	/// Whether a valid completed frame is still resident in the encoder's
	/// mapped readback buffers and can be replayed via [`Self::last_mapped`].
	pub(crate) fn has_last_mapped(&self) -> bool {
		self.last_mapped.is_some()
	}

	/// Borrow the last successfully encoded frame directly from PyroWave's
	/// mapped readback buffers without retaining an extra CPU copy.
	pub(crate) fn last_mapped(&mut self) -> Option<MappedPyroWaveFrame<'_>> {
		// Kept only if the frame is still there.
		let last = self.last_mapped.take()?;
		let (buffers, times) = last.replay(|| self.codec.wait().ok())?;
		let mapped = self.codec.frame(&buffers, last.shape, times).ok()?;
		self.last_mapped = Some(last);
		Some(mapped)
	}

	/// Encode one frame and borrow its persistently mapped raw bitstream for
	/// single-copy packetization directly into network shard storage.
	///
	/// A composited frame arrives before its render finished
	/// ([`ExportedFrame::ready`]). The GPU waits for that render, so the encode
	/// already stands behind it in the queue instead of joining, one CPU wake
	/// later, behind whatever the game submitted meanwhile. A render that takes
	/// longer than `render_bound` ends the stream.
	///
	/// On every return, including errors, no submitted GPU work still reads the
	/// frame's source, unless the returned failure says that this is unknown (see
	/// `ffi::frame_failure`).
	pub(crate) fn encode_mapped(
		&mut self,
		frame: &mut ExportedFrame,
		render_bound: Duration,
	) -> Result<MappedPyroWaveFrame<'_>, EncodeFailure> {
		self.encode_frame(frame, render_bound, None)
	}

	pub(crate) fn import_rgb(
		&self,
		fd: std::os::fd::OwnedFd,
		info: &vk::ImageCreateInfo<'_>,
	) -> Result<SharedRgbInput, EncodeFailure> {
		self.codec.device().import_rgb(fd, info)
	}

	/// Encode a completed PQ conversion. Its owner must retain the shared
	/// image on a failure with unknown completion.
	pub(crate) fn encode_prepared(
		&mut self,
		frame: &mut ExportedFrame,
		rgb: &SharedRgbInput,
	) -> Result<MappedPyroWaveFrame<'_>, EncodeFailure> {
		self.encode_frame(frame, Duration::ZERO, Some(rgb))
	}

	fn encode_frame(
		&mut self,
		frame: &mut ExportedFrame,
		render_bound: Duration,
		rgb: Option<&SharedRgbInput>,
	) -> Result<MappedPyroWaveFrame<'_>, EncodeFailure> {
		let started = Instant::now();
		self.log_scaling(frame);
		let mut imports = FrameImports::default();
		let (view, color_space) = if let Some(rgb) = rgb {
			(rgb.view, FrameColorSpace::Bt2020Pq)
		} else {
			let source = DmabufDesc::from_frame(frame)
				.ok_or_else(|| not_imported("compositor exported a DMA-BUF without planes"))?;
			(self.import(&source, &mut imports)?, frame.color_space)
		};
		let imported = Instant::now();

		let shape = FrameShape {
			width: self.visible_width,
			height: self.visible_height,
			chroma: self.format.chroma,
			transfer: if self.format.hdr && !self.encodes_as_hdr(color_space) {
				TransferFunction::Srgb
			} else {
				self.format.transfer
			},
			narrow_range: self.format.range == ColorRange::Limited && !is_ycbcr(&view),
		};
		if matches!(shape.transfer, TransferFunction::Bt709 | TransferFunction::Hlg) && is_ycbcr(&view) {
			return Err(not_imported(
				"Foundation output transfer conversion requires an RGB capture",
			));
		}
		let scaling = self.scaling(view, color_space, shape.transfer);
		let pixels;
		let external = rgb.map(|rgb| rgb.image.external());
		let handoff = external.as_ref().map(GpuSyncOperation::external);
		let (layers, layer_count, waited) = if rgb.is_some() {
			(Default::default(), 0, Duration::ZERO)
		} else {
			pixels = overlay_pixels(frame);
			let (layers, count) = self.overlay_layers(frame, &pixels, &mut imports)?;
			imports.render = self.import_render_fence(frame);
			let waited = match imports.render {
				Some(_) => Duration::ZERO,
				None => frame.wait_ready(render_bound).map_err(render_failure)?,
			};
			(layers, count, waited)
		};
		let render_acquire = imports.render.as_ref().map(RenderFence::acquire);
		// SAFETY: `imports` holds every imported image and the fence until the wait
		// below returned, or is retained when that is unknown. `pixels` and the
		// frame's texels outlive the call.
		let submission = unsafe {
			self.codec.submit(
				render_acquire.as_ref().or(handoff.as_ref()),
				handoff.as_ref(),
				render_acquire.is_some(),
				&scaling,
				&layers[..layer_count],
				self.maximum_frame_bytes,
			)
		};
		if let Err(failure) = submission {
			self.keep_if_in_use(&failure, imports);
			if failure.releases_source() {
				reconcile_last_mapped_after_submit_error(&mut self.last_mapped, || self.codec.probe());
			} else {
				self.last_mapped = None;
			}
			return Err(failure);
		}
		// Submission succeeded: the GPU will now overwrite the mapped readback
		// buffers, so invalidate the prior replay snapshot until readback finishes.
		self.last_mapped = None;
		let submitted = Instant::now();
		// The wait for the encode has no bound of its own, so the render's is
		// checked here.
		if rgb.is_none()
			&& let Err(error) = frame.wait_ready(render_bound)
		{
			self.codec.set_stalled();
			crate::kept::keep(imports);
			return Err(render_failure(error));
		}
		let rendered = Instant::now();

		let buffers = match self.codec.wait() {
			Ok(buffers) => buffers,
			Err(failure) => {
				self.keep_if_in_use(&failure, imports);
				return Err(failure);
			},
		};
		let times = EncodeTimes {
			import: imported.duration_since(started),
			submit: submitted.duration_since(imported).saturating_sub(waited),
			wait: rendered.elapsed(),
		};
		// The GPU fence has signaled, so release this frame's imported DMA-BUFs
		// immediately instead of keeping them in RADV's device-wide BO list
		// across frames.
		drop(imports);
		let mapped = self.codec.frame(&buffers, shape, times)?;
		self.budget_watch.record(mapped.total_bytes(), self.maximum_frame_bytes);
		self.last_mapped = Some(LastMapped { shape, buffers });
		Ok(mapped)
	}

	fn import(&mut self, desc: &DmabufDesc<'_>, imports: &mut FrameImports) -> Result<ImageView, EncodeFailure> {
		let (image, view) = self.codec.device().import(desc)?;
		imports.add(image);
		self.imports_this_window += 1;
		Ok(view)
	}

	/// The fence of `frame`'s render for the GPU to wait on; `None` when the
	/// frame is finished or the device takes no fence.
	fn import_render_fence(&mut self, frame: &ExportedFrame) -> Option<RenderFence> {
		let fence = frame.ready.as_ref().filter(|_| !self.fences_rejected)?;
		self.codec
			.device()
			.import_fence(fence.as_fd())
			.inspect_err(|error| {
				tracing::warn!(%error, "PyroWave waits for composited frames on the CPU instead of the GPU");
				self.fences_rejected = true;
			})
			.ok()
	}

	/// Keep the images of a failed encode the GPU may still read.
	fn keep_if_in_use(&mut self, failure: &EncodeFailure, imports: FrameImports) {
		if !failure.releases_source() {
			self.codec.set_stalled();
			self.retained_on_unknown.push(imports);
		}
	}

	fn log_scaling(&mut self, frame: &ExportedFrame) {
		if std::mem::replace(&mut self.scaling_logged, true) {
			return;
		}
		if frame.width == self.visible_width && frame.height == self.visible_height {
			tracing::debug!(
				width = frame.width,
				height = frame.height,
				"PyroWave source matches the visible stream extent; spatial scaling is bypassed"
			);
		} else {
			tracing::warn!(
				source_width = frame.width,
				source_height = frame.height,
				visible_width = self.visible_width,
				visible_height = self.visible_height,
				"PyroWave is using its GPU scaler for a non-native source extent"
			);
		}
	}

	fn input_color_space(&mut self, color_space: FrameColorSpace) -> vk::ColorSpaceKHR {
		match color_space {
			FrameColorSpace::Srgb => vk::ColorSpaceKHR::SRGB_NONLINEAR,
			FrameColorSpace::Gamma22 | FrameColorSpace::Bt1886 => {
				// The pinned scaler decodes only sRGB, PQ and linear input.
				// The isolated compositor composes such surfaces, so only a
				// desktop capture (Mutter declares gamma 2.2) reaches here;
				// read as sRGB, near-black differs slightly from the source.
				if !self.transfer_logged {
					tracing::warn!(
						?color_space,
						"PyroWave reads this desktop's SDR transfer as sRGB; the darkest shades are slightly \
						 brighter than on the host. The conventional codecs convert it exactly."
					);
					self.transfer_logged = true;
				}
				vk::ColorSpaceKHR::SRGB_NONLINEAR
			},
			FrameColorSpace::Bt2020Pq => vk::ColorSpaceKHR::HDR10_ST2084_EXT,
			FrameColorSpace::ScrgbLinear => vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT,
		}
	}

	/// How the GPU turns the source into the negotiated planes.
	pub(super) fn scaling(
		&mut self,
		view: ImageView,
		color_space: FrameColorSpace,
		transfer: TransferFunction,
	) -> ScaledEncodeInfo {
		ScaledEncodeInfo {
			view,
			input_color_space: self.input_color_space(color_space),
			output_color_space: match transfer {
				TransferFunction::Srgb => vk::ColorSpaceKHR::SRGB_NONLINEAR,
				TransferFunction::Bt709 => vk::ColorSpaceKHR::BT709_NONLINEAR_EXT,
				TransferFunction::Pq => vk::ColorSpaceKHR::HDR10_ST2084_EXT,
				TransferFunction::Hlg => vk::ColorSpaceKHR::HDR10_HLG_EXT,
			},
			intermediate_plane_format: match self.format.bit_depth {
				BitDepth::Eight => vk::Format::R8_UNORM,
				BitDepth::Ten => vk::Format::R16_UNORM,
			},
			ycbcr_chroma_midpoint: match self.format.bit_depth {
				BitDepth::Eight => 128.0 / 255.0,
				BitDepth::Ten => 512.0 / 1023.0,
			},
			// Preserve exact texels at 1:1. For actual resizing, false selects
			// PyroWave's higher-quality scaler rather than forced bilinear sampling.
			force_linear_filtering: false,
			skip_dither: false,
			crop_rect: ptr::null(),
			// The scaler writes the negotiated range and stamps it in the
			// sequence header. Moonlight clients such as Nightjar default to
			// limited and convert with their own setting rather than the header,
			// so it must be honored.
			ycbcr_range: match self.format.range {
				ColorRange::Full => vk::SamplerYcbcrRange::ITU_FULL,
				ColorRange::Limited => vk::SamplerYcbcrRange::ITU_NARROW,
			},
			ycbcr_range_bit_depth: u32::from(self.format.bit_depth.bits()),
		}
	}

	/// Late-composition layers, bottom to top, and their number. CPU texels are
	/// passed by pointer into `pixels`; DMA-BUF layers are imported for this
	/// single submission.
	fn overlay_layers(
		&mut self,
		frame: &ExportedFrame,
		pixels: &[Overlay; MAX_OVERLAYS],
		imports: &mut FrameImports,
	) -> Result<([OverlayLayer; MAX_OVERLAYS], usize), EncodeFailure> {
		let mut layers: [OverlayLayer; MAX_OVERLAYS] = Default::default();
		let mut count = 0;
		for layer in frame.overlays() {
			let (pixels, view, opaque) = match &layer.content {
				OverlayContent::Pixels(_) => (&raw const pixels[count], ImageView::default(), false),
				OverlayContent::Dmabuf { dmabuf, opaque } => {
					let desc =
						DmabufDesc::from_dmabuf(dmabuf).ok_or_else(|| not_imported("overlay DMA-BUF has no planes"))?;
					(ptr::null(), self.import(&desc, imports)?, *opaque)
				},
			};
			layers[count] = OverlayLayer {
				pixels,
				view,
				x: layer.x,
				y: layer.y,
				opacity: layer.opacity,
				opaque,
			};
			count += 1;
		}
		Ok((layers, count))
	}
}

/// The texels of the frame's CPU layers, at their layer's index.
fn overlay_pixels(frame: &ExportedFrame) -> [Overlay; MAX_OVERLAYS] {
	let mut pixels: [Overlay; MAX_OVERLAYS] = Default::default();
	for (overlay, layer) in pixels.iter_mut().zip(frame.overlays()) {
		if let OverlayContent::Pixels(image) = &layer.content {
			*overlay = Overlay {
				pixels: image.pixels.as_ptr().cast(),
				width: image.width,
				height: image.height,
				stride: image.width * 4,
				format: match image.format {
					OverlayFormat::Rgba8 => vk::Format::R8G8B8A8_UNORM,
					OverlayFormat::Bgra8 => vk::Format::B8G8R8A8_UNORM,
				},
				x: layer.x,
				y: layer.y,
				generation: image.generation,
			};
		}
	}
	pixels
}

/// Mirrors `vendor/pyrowave/pyrowave_c.cpp`: NV12 and P010 skip color conversion.
fn is_ycbcr(view: &ImageView) -> bool {
	matches!(
		view.view_format,
		vk::Format::G8_B8R8_2PLANE_420_UNORM | vk::Format::G16_B16R16_2PLANE_420_UNORM
	)
}

/// A composited frame's render did not finish: whether its GPU work, or an
/// encode waiting for it, still runs is unknown.
fn render_failure(message: String) -> EncodeFailure {
	EncodeFailure::new(EncodeStage::Import, Recovery::Terminal, SourceAccess::Unknown, message)
}

fn not_imported(message: &str) -> EncodeFailure {
	EncodeFailure::new(
		EncodeStage::Import,
		Recovery::DropFrame,
		SourceAccess::NotSubmitted,
		message,
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_replay_reports_only_its_own_time() {
		let buffers = MappedBuffers {
			bitstream: ptr::without_provenance(0x1000),
			bitstream_size: 512 * 1024,
			meta: ptr::without_provenance(0x2000),
			meta_size: 4096,
		};
		let last = LastMapped {
			shape: FrameShape {
				width: 1920,
				height: 1080,
				chroma: crate::session::stream::video::format::ChromaFormat::Yuv420,
				transfer: TransferFunction::Srgb,
				narrow_range: false,
			},
			buffers,
		};
		let check = Duration::from_millis(2);
		let started = Instant::now();
		let (replayed, times) = last
			.replay(|| {
				std::thread::sleep(check);
				Some(buffers)
			})
			.unwrap();
		assert_eq!(replayed, buffers);
		assert_eq!((times.import, times.submit), (Duration::ZERO, Duration::ZERO));
		assert!((check..=started.elapsed()).contains(&times.wait));

		// The frame is gone.
		assert!(last.replay(|| None).is_none());
		let grown = MappedBuffers {
			bitstream_size: 768 * 1024,
			..buffers
		};
		assert!(last.replay(|| Some(grown)).is_none());
	}

	#[test]
	fn replay_state_preserved_on_early_submit_error_and_cleared_on_buffer_replacement() {
		let original_buffers = MappedBuffers {
			bitstream: ptr::without_provenance(0x1000),
			bitstream_size: 512 * 1024,
			meta: ptr::without_provenance(0x2000),
			meta_size: 4096,
		};
		let initial_state = LastMapped {
			shape: FrameShape {
				width: 1920,
				height: 1080,
				chroma: crate::session::stream::video::format::ChromaFormat::Yuv420,
				transfer: TransferFunction::Pq,
				narrow_range: false,
			},
			buffers: original_buffers,
		};

		// Early failure (e.g. overlay allocation before prepare_encode_buffers):
		// mapped readback buffers keep the exact same identity, so replay survives.
		let mut state = Some(initial_state);
		reconcile_last_mapped_after_submit_error(&mut state, || Some(original_buffers));
		assert!(state.is_some());

		// Budget growth replaced the mapped bitstream buffer with a larger one
		// before a later setup step failed: replay must be invalidated.
		let grown_buffers = MappedBuffers {
			bitstream_size: 768 * 1024,
			..original_buffers
		};
		reconcile_last_mapped_after_submit_error(&mut state, || Some(grown_buffers));
		assert!(state.is_none());

		// Allocation failure left a null mapped buffer handle: probe returns
		// None and replay must be invalidated.
		let mut state = Some(initial_state);
		reconcile_last_mapped_after_submit_error(&mut state, || None);
		assert!(state.is_none());
	}
}
