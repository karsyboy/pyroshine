//! Capture buffers, and which client buffers the encoders can import.

use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::GbmAllocator;
use smithay::backend::allocator::{Allocator, Buffer, Fourcc};
use smithay::wayland::dmabuf::{self, DmabufFeedbackBuilder};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::session::compositor::graphics::{RenderFormat, RenderFormats};

/// Most GBM buffers composited capture uses. Conventional encoders may retain
/// multiple submitted buffers; PyroWave admits only one capture at a time.
/// This pool is buffer lifetime storage, not a frame delivery queue.
///
/// Slots are allocated when composition needs them and released after
/// [`CAPTURE_SLOT_IDLE`] unused: a directly exported game never renders into
/// them, and at 4K three slots are 96 MiB (SDR) or 192 MiB (FP16 HDR).
pub(super) const BUFFER_POOL_SIZE: usize = 3;

/// How long an unused capture slot keeps its GBM buffer.
const CAPTURE_SLOT_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// A GBM buffer that composited captures render into.
pub(super) struct GbmBufferSlot {
	/// The exported DMA-BUF. Frames exported from this slot hold their own
	/// references, so retiring or dropping the pool never closes their fds.
	pub(super) dmabuf: Dmabuf,
	/// Shared with the encoder — `true` means the encoder is done reading
	/// and the compositor may render into this buffer again.
	pub(super) consumed: Arc<AtomicBool>,
	/// Last composition into this slot, for idle release.
	pub(super) last_used: std::time::Instant,
	/// The render this buffer last received, for damage tracking; `None` while
	/// its contents are undefined.
	pub(super) last_render: Option<usize>,
}

/// The GBM buffers of composited captures, and the formats they may have.
pub(super) struct CaptureBuffers {
	allocator: GbmAllocator<std::fs::File>,
	formats: RenderFormats,
	size: (u32, u32),
	format: RenderFormat,
	/// Slots at fixed indices, `None` until composition needs the slot.
	pub(super) slots: [Option<GbmBufferSlot>; BUFFER_POOL_SIZE],
	/// Slots replaced by a live mode change. They remain alive until the encoder
	/// releases every exported DMA-BUF from the old stream epoch.
	retired: Vec<Vec<GbmBufferSlot>>,
	/// The last allocation failed; logged once per failure run.
	allocation_failed: bool,
	/// Renders so far, the clock of [`GbmBufferSlot::last_render`].
	renders: usize,
}

impl CaptureBuffers {
	/// Allocates one slot, which proves that the encoders import the format.
	pub(super) fn new(
		allocator: GbmAllocator<std::fs::File>,
		formats: RenderFormats,
		size: (u32, u32),
		hdr: bool,
	) -> Result<Self, String> {
		let format = formats.of(hdr)?;
		tracing::debug!(
			"Selected render format: {:?} with {} modifier(s)",
			format.0,
			format.1.len()
		);
		let mut buffers = Self {
			allocator,
			formats,
			size,
			format,
			slots: [const { None }; BUFFER_POOL_SIZE],
			retired: Vec::new(),
			allocation_failed: false,
			renders: 0,
		};
		buffers.slots[0] = Some(buffers.allocate(size, &buffers.format.clone())?);
		Ok(buffers)
	}

	/// Switch to another output mode. Returns whether the buffers changed.
	///
	/// One slot proves the new mode is importable before it is applied;
	/// composition allocates the others when it needs them.
	pub(super) fn reconfigure(&mut self, size: (u32, u32), hdr: bool) -> Result<bool, String> {
		let format = self.formats.of(hdr)?;
		if self.size == size && self.format.0 == format.0 {
			return Ok(false);
		}
		let first = self.allocate(size, &format)?;
		let retired = std::mem::take(&mut self.slots);
		let retired: Vec<_> = retired.into_iter().flatten().collect();
		if !retired.is_empty() {
			self.retired.push(retired);
		}
		self.slots[0] = Some(first);
		self.size = size;
		self.format = format;
		Ok(true)
	}

	/// Whether the encoders can read the client buffer `dmabuf` in place.
	pub(super) fn importable(&self, dmabuf: &Dmabuf) -> bool {
		dmabuf_is_importable(&self.formats.importable, dmabuf)
	}

	/// Every slot is checked: the encoders must import what GLES renders into.
	fn allocate(
		&mut self,
		(width, height): (u32, u32),
		(fourcc, modifiers): &RenderFormat,
	) -> Result<GbmBufferSlot, String> {
		let buffer = self
			.allocator
			.create_buffer(width, height, *fourcc, modifiers)
			.map_err(|error| format!("failed to allocate a {width}x{height} GBM capture buffer: {error}"))?;
		let dmabuf = buffer
			.export()
			.map_err(|error| format!("failed to export a GBM capture buffer: {error}"))?;
		require_importable(&self.formats.importable, &dmabuf)?;
		Ok(GbmBufferSlot {
			dmabuf,
			consumed: Arc::new(AtomicBool::new(true)),
			last_used: std::time::Instant::now(),
			last_render: None,
		})
	}

	/// The lowest free capture slot, allocating one if every allocated slot is
	/// still read by the encoder. Reusing the lowest slot keeps damage-tracked
	/// redraws small and lets the others fall idle and be released.
	///
	/// The slot is marked in use, until the encoder has read it.
	pub(super) fn acquire(&mut self) -> Option<usize> {
		let idx = self
			.slots
			.iter()
			.position(|slot| slot.as_ref().is_some_and(|slot| slot.consumed.load(Ordering::Acquire)))
			.or_else(|| self.allocate_free_slot())?;
		let slot = self.slots[idx].as_mut().expect("a free capture slot");
		slot.consumed.store(false, Ordering::Release);
		slot.last_used = std::time::Instant::now();
		Some(idx)
	}

	fn allocate_free_slot(&mut self) -> Option<usize> {
		let Some(idx) = self.slots.iter().position(Option::is_none) else {
			tracing::trace!("Every capture buffer is still in use by the encoder, skipping frame");
			return None;
		};
		match self.allocate(self.size, &self.format.clone()) {
			Ok(slot) => {
				tracing::debug!(slot = idx, "Allocated a GBM capture buffer");
				self.slots[idx] = Some(slot);
				self.allocation_failed = false;
				Some(idx)
			},
			Err(error) => {
				if !std::mem::replace(&mut self.allocation_failed, true) {
					tracing::warn!(%error, "Skipping composited captures until a capture buffer can be allocated");
				}
				None
			},
		}
	}

	/// A slot's age for partial damage tracking: the renders since its last one,
	/// or 0 (a full redraw) while its contents are undefined.
	pub(super) fn age(&self, idx: usize) -> usize {
		self.slots[idx]
			.as_ref()
			.and_then(|slot| slot.last_render)
			.map_or(0, |last| self.renders - last)
	}

	/// Slot `idx` received a render.
	pub(super) fn rendered(&mut self, idx: usize) {
		if let Some(slot) = self.slots[idx].as_mut() {
			slot.last_render = Some(self.renders);
		}
		self.renders += 1;
	}

	/// Redraw every slot completely the next time it is used.
	pub(super) fn invalidate_contents(&mut self) {
		for slot in self.slots.iter_mut().flatten() {
			slot.last_render = None;
		}
	}

	/// Drop retired slots the encoder has released, and capture slots unused for
	/// [`CAPTURE_SLOT_IDLE`]. Frames already exported from a slot hold their own
	/// reference to its DMA-BUF. Returns whether an idle slot was released.
	pub(super) fn release_unused(&mut self) -> bool {
		self.retired
			.retain(|pool| !pool.iter().all(|slot| slot.consumed.load(Ordering::Acquire)));
		let now = std::time::Instant::now();
		let mut released = false;
		for (idx, entry) in self.slots.iter_mut().enumerate() {
			if entry.as_ref().is_some_and(|slot| {
				slot.consumed.load(Ordering::Acquire) && now.duration_since(slot.last_used) >= CAPTURE_SLOT_IDLE
			}) {
				*entry = None;
				released = true;
				tracing::debug!(slot = idx, "Released an idle GBM capture buffer");
			}
		}
		released
	}

	/// Allocated slots, and how many of them the encoder still reads.
	pub(super) fn usage(&self) -> (usize, usize) {
		let allocated = self.slots.iter().flatten();
		let busy = allocated.clone().filter(|slot| !slot.consumed.load(Ordering::Acquire));
		(allocated.count(), busy.count())
	}

	pub(super) fn format(&self) -> Fourcc {
		self.format.0
	}

	pub(super) fn retired_pools(&self) -> usize {
		self.retired.len()
	}
}

/// A client buffer kept until the encoder's GPU reads finished.
pub(super) type HeldBuffer = (
	smithay::reexports::wayland_server::backend::ObjectId,
	smithay::backend::renderer::utils::Buffer,
);

/// The `wp_linux_dmabuf_v1` feedback: every format EGL can sample, with the
/// ones the encoders can also import directly (see [`directly_exportable`])
/// first, in a preference tranche.
///
/// Without the preference, a client may choose any EGL format. NVIDIA's
/// allocators choose a compressed block-linear modifier (`0x0300000000e08014`)
/// that NVIDIA's Vulkan driver cannot import, so every frame of such a client
/// is composited (`DirectReject::Format`): measured on an RTX 3080, about
/// 1.4 ms of capture delay and 0.25 ms of compositor GPU time per 720p frame.
///
/// The tranche is flagged `scanout` because direct export is this
/// compositor's scanout: the buffer goes to the encoder unchanged. The flag
/// also matters for X11 games: Xwayland reports only scanout tranches to DRI3
/// clients as the window's modifiers, so a sampling-only preference reaches
/// native Wayland clients but not Xwayland ones (GL or Vulkan, including
/// Proton/DXVK). The other formats stay available after it, and a buffer the
/// encoders cannot import is still composited.
pub(super) fn dmabuf_feedback(
	render_node: libc::dev_t,
	formats: &smithay::backend::allocator::format::FormatSet,
	importable: &crate::gpu::ImportableModifiers,
) -> std::io::Result<dmabuf::DmabufFeedback> {
	use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
	let preferred = directly_exportable(formats.iter().copied(), importable);
	tracing::debug!(
		preferred = preferred.len(),
		total = formats.iter().count(),
		"DMA-BUF feedback prefers formats the encoders import"
	);
	let mut feedback = DmabufFeedbackBuilder::new(render_node, formats.iter().copied());
	if !preferred.is_empty() {
		feedback = feedback.add_preference_tranche(render_node, TrancheFlags::Scanout, preferred, 3..=6);
	}
	feedback.build()
}

/// The `formats` the encoders' Vulkan device imports, in their order.
fn directly_exportable(
	formats: impl IntoIterator<Item = smithay::backend::allocator::Format>,
	importable: &crate::gpu::ImportableModifiers,
) -> Vec<smithay::backend::allocator::Format> {
	formats
		.into_iter()
		.filter(|format| importable.contains(format.code as u32, u64::from(format.modifier)))
		.collect()
}

/// Whether `dmabuf` matches an importable `(fourcc, modifier, plane_count)`
/// entry and (for multi-plane modifiers such as AMD DCC) backs every plane
/// with the same underlying DMA-BUF memory object.
fn dmabuf_is_importable(importable: &crate::gpu::ImportableModifiers, dmabuf: &Dmabuf) -> bool {
	let format = dmabuf.format();
	let Some(expected_planes) = importable.plane_count(format.code as u32, format.modifier.into()) else {
		return false;
	};
	if dmabuf.num_planes() != expected_planes as usize {
		return false;
	}
	if expected_planes > 1 {
		let mut handles = dmabuf.handles();
		let Some(first) = handles.next() else {
			return false;
		};
		if handles.any(|fd| !crate::session::stream::video::dmabuf::same_buffer(first, fd)) {
			return false;
		}
	}
	true
}

/// GBM may substitute a modifier it was not asked for (NVIDIA's GBM answers a
/// linear-only request with an implicit-modifier buffer). The encoders cannot
/// import such a capture buffer, so reject setup before publishing any frames.
fn require_importable(importable: &crate::gpu::ImportableModifiers, dmabuf: &Dmabuf) -> Result<(), String> {
	let format = dmabuf.format();
	if !dmabuf_is_importable(importable, dmabuf) {
		return Err(format!(
			"GBM allocated a capture buffer ({format:?}, {} planes) that the encoders' Vulkan device cannot import",
			dmabuf.num_planes()
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Found on an RTX 3080 (2026-10-13): clients picked NVIDIA's compressed
	/// block-linear modifier, which EGL renders but Vulkan cannot import, and
	/// were composited every frame. Only importable pairs are preferred.
	#[test]
	fn only_formats_the_encoders_import_are_preferred() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::{Format, Fourcc, Modifier};
		const COMPRESSED_BLOCK_LINEAR: u64 = 0x0300_0000_00e0_8014;
		const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6014;
		let format = |code, modifier: u64| Format {
			code,
			modifier: Modifier::from(modifier),
		};
		let egl = [
			format(Fourcc::Xrgb8888, COMPRESSED_BLOCK_LINEAR),
			format(Fourcc::Xrgb8888, BLOCK_LINEAR),
			format(Fourcc::Xrgb8888, u64::from(Modifier::Linear)),
			format(Fourcc::Abgr2101010, COMPRESSED_BLOCK_LINEAR),
			format(Fourcc::Abgr2101010, BLOCK_LINEAR),
			format(Fourcc::Nv12, u64::from(Modifier::Linear)),
		];
		let importable = ImportableModifiers::from_pairs(vec![
			(Fourcc::Xrgb8888 as u32, BLOCK_LINEAR),
			(Fourcc::Xrgb8888 as u32, u64::from(Modifier::Linear)),
			(Fourcc::Abgr2101010 as u32, BLOCK_LINEAR),
		]);
		assert_eq!(
			directly_exportable(egl, &importable),
			[
				format(Fourcc::Xrgb8888, BLOCK_LINEAR),
				format(Fourcc::Xrgb8888, u64::from(Modifier::Linear)),
				format(Fourcc::Abgr2101010, BLOCK_LINEAR),
			]
		);
		assert!(directly_exportable(egl, &ImportableModifiers::default()).is_empty());
	}

	#[test]
	fn capture_allocation_rejects_substituted_modifiers_and_extra_planes() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
		use smithay::backend::allocator::{Fourcc, Modifier};
		let importable = ImportableModifiers::from_pairs(vec![(Fourcc::Xrgb8888 as u32, 0)]);
		let buffer = |modifier, planes| {
			let mut builder = Dmabuf::builder((64, 64), Fourcc::Xrgb8888, modifier, DmabufFlags::empty());
			for _ in 0..planes {
				let fd: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
				assert!(builder.add_plane(fd, 0, 256));
			}
			builder.build().unwrap()
		};
		assert!(require_importable(&importable, &buffer(Modifier::Linear, 1)).is_ok());
		let substituted = require_importable(&importable, &buffer(Modifier::Invalid, 1)).unwrap_err();
		assert!(substituted.contains("cannot import"), "{substituted}");
		assert!(require_importable(&importable, &buffer(Modifier::Linear, 2)).is_err());
	}

	#[test]
	fn multi_plane_modifier_accepts_single_bo_and_rejects_multi_bo_or_wrong_count() {
		use crate::gpu::ImportableModifiers;
		use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
		use smithay::backend::allocator::{Fourcc, Modifier};
		const AMD_DCC_MOD: u64 = 0x0200_0000_0000_1803;
		let importable = ImportableModifiers::from_entries(vec![
			(Fourcc::Xrgb8888 as u32, u64::from(Modifier::Linear), 1),
			(Fourcc::Xrgb8888 as u32, AMD_DCC_MOD, 2),
		]);
		// Desktop Mode PipeWire queries keep single-plane modifiers only.
		assert_eq!(importable.modifiers(Fourcc::Xrgb8888 as u32), vec![0]);
		assert_eq!(importable.plane_count(Fourcc::Xrgb8888 as u32, AMD_DCC_MOD), Some(2));

		// Two planes backed by the same BO (duped fd) are accepted.
		let shared = tempfile::tempfile().unwrap();
		let duped: std::os::fd::OwnedFd = shared.try_clone().unwrap().into();
		let shared: std::os::fd::OwnedFd = shared.into();
		let mut single_bo = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(single_bo.add_plane(shared, 0, 256));
		assert!(single_bo.add_plane(duped, 16384, 64));
		assert!(require_importable(&importable, &single_bo.build().unwrap()).is_ok());

		// Two planes backed by distinct BOs are rejected.
		let fd_a: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let fd_b: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let mut multi_bo = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(multi_bo.add_plane(fd_a, 0, 256));
		assert!(multi_bo.add_plane(fd_b, 16384, 64));
		assert!(require_importable(&importable, &multi_bo.build().unwrap()).is_err());

		// Wrong plane count for the modifier (1 instead of 2) is rejected.
		let fd_c: std::os::fd::OwnedFd = tempfile::tempfile().unwrap().into();
		let mut too_few = Dmabuf::builder(
			(64, 64),
			Fourcc::Xrgb8888,
			Modifier::from(AMD_DCC_MOD),
			DmabufFlags::empty(),
		);
		assert!(too_few.add_plane(fd_c, 0, 256));
		assert!(require_importable(&importable, &too_few.build().unwrap()).is_err());
	}
}
