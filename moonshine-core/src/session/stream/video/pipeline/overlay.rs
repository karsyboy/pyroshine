//! Late composition of frame overlays (cursor, notification).

use super::dmabuf::{DmaBufImport, DmaBufImporter, DmaBufPlane};
use crate::session::capture::admission::OverlayCaps;
use std::os::fd::AsRawFd;

use super::color::drm_fourcc_to_vk;
use super::dmabuf;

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
