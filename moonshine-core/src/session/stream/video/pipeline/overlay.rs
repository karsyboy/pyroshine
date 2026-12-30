//! Late composition of frame overlays (cursor, notification).

use super::dmabuf::{DmaBufImport, DmaBufImporter, DmaBufPlane};
use crate::session::capture::admission::OverlayCaps;
use ash::vk;
use std::os::fd::AsRawFd;

use super::color::drm_fourcc_to_vk;
use super::{convert, dmabuf};
use crate::session::capture::frame::{ExportedFrame, FrameOverlay, MAX_OVERLAYS, OverlayContent};

/// Declares whether this consumer composites frame overlays (late cursor
/// composition) and withdraws the declaration on every exit; the next
/// consumer of the capture channel declares its own.
pub(super) struct OverlaySupport<'a>(&'a crate::session::capture::admission::CaptureReceiver);

impl<'a> OverlaySupport<'a> {
	pub(super) fn declare(rx: &'a crate::session::capture::admission::CaptureReceiver, caps: OverlayCaps) -> Self {
		rx.set_overlay_caps(caps);
		Self(rx)
	}
}

impl Drop for OverlaySupport<'_> {
	fn drop(&mut self) {
		self.0.set_overlay_caps(OverlayCaps::NONE);
	}
}

/// Import a single-BO client DMA-BUF layer through the frame importer.
pub(super) fn import_overlay(
	importer: &DmaBufImporter,
	dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf,
) -> Result<DmaBufImport, String> {
	use smithay::backend::allocator::Buffer;
	use std::os::fd::AsFd;
	let modifier: u64 = dmabuf.format().modifier.into();
	let mut planes = [DmaBufPlane {
		fd: -1,
		offset: 0,
		stride: 0,
		modifier,
	}; dmabuf::MAX_PLANES];
	let mut count = 0;
	for ((fd, offset), stride) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()) {
		if count == dmabuf::MAX_PLANES {
			return Err(format!("layer DMA-BUF exceeds {} planes", dmabuf::MAX_PLANES));
		}
		planes[count] = DmaBufPlane {
			fd: fd.as_fd().as_raw_fd(),
			offset,
			stride,
			modifier,
		};
		count += 1;
	}
	if count == 0 {
		return Err("layer DMA-BUF has no planes".to_string());
	}
	let format = drm_fourcc_to_vk(dmabuf.format().code as u32)?;
	// The frame owns a strong reference to `dmabuf`, so the descriptors stay
	// open for this call; Vulkan receives a duplicate of plane 0's BO.
	importer.import(dmabuf.width(), dmabuf.height(), format, &planes[..count])
}

/// Import the capture's DMA-BUF. The raw descriptors are borrowed from the
/// frame's source lease, which `frame` holds for the whole conversion; the
/// importer duplicates what it keeps.
pub(super) fn import_source(
	importer: &DmaBufImporter,
	frame: &ExportedFrame,
) -> Result<(DmaBufImport, vk::Format), String> {
	let mut planes = [DmaBufPlane {
		fd: 0,
		offset: 0,
		stride: 0,
		modifier: 0,
	}; dmabuf::MAX_PLANES];
	let count = frame.planes().len().min(dmabuf::MAX_PLANES);
	for (plane, exported) in planes.iter_mut().zip(frame.planes()) {
		*plane = DmaBufPlane {
			fd: exported.fd.as_raw_fd(),
			offset: exported.offset,
			stride: exported.stride,
			modifier: frame.modifier,
		};
	}
	if count == 0 {
		return Err("compositor exported a DMA-BUF without planes".into());
	}
	let format = drm_fourcc_to_vk(frame.format)?;
	let import = importer
		.import(frame.width, frame.height, format, &planes[..count])
		.map_err(|e| format!("failed to import DMA-BUF: {e}"))?;
	Ok((import, format))
}

/// DMA-BUF layers are imported for this conversion like the source.
pub(super) fn import_layers(importer: &DmaBufImporter, frame: &ExportedFrame) -> Result<LayerImports, String> {
	let mut imports = LayerImports::default();
	for (import, layer) in imports.iter_mut().zip(&frame.overlays) {
		if let Some(FrameOverlay {
			content: OverlayContent::Dmabuf { dmabuf, .. },
			..
		}) = layer
		{
			*import =
				Some(import_overlay(importer, dmabuf).map_err(|e| format!("failed to import overlay DMA-BUF: {e}"))?);
		}
	}
	Ok(imports)
}

pub(super) type LayerImports = [Option<DmaBufImport>; MAX_OVERLAYS];

/// The frame's layers as the converter reads them, bottom to top.
pub(super) fn layers<'a>(frame: &'a ExportedFrame, imports: &'a LayerImports) -> convert::Layers<'a> {
	std::array::from_fn(|slot| {
		let layer = frame.overlays[slot].as_ref()?;
		let input = match &layer.content {
			OverlayContent::Pixels(image) => convert::LayerInput::Pixels(image),
			OverlayContent::Dmabuf { dmabuf, opaque } => convert::LayerInput::Imported {
				import: imports[slot].as_ref()?,
				// Known: the import above accepted it.
				format: drm_fourcc_to_vk(smithay::backend::allocator::Buffer::format(dmabuf).code as u32).ok()?,
				first_use: true,
				opaque: *opaque,
			},
		};
		Some(convert::Layer {
			input,
			x: layer.x,
			y: layer.y,
			width: layer.width(),
			height: layer.height(),
			opacity: layer.opacity,
		})
	})
}
