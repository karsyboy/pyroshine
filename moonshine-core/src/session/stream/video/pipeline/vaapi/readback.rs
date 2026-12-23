//! The thread that waits for encoded pictures and frees their slots.

use super::sys::*;
use crate::session::stream::video::pipeline::backend::{EncodeError, Packet};
use ash::vk;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::library::Display;

/// Input surface with its Vulkan views and coded buffer.
pub(super) struct Slot {
	pub(super) surface: VASurfaceID,
	pub(super) coded: VABufferID,
	pub(super) images: [vk::Image; 2],
	pub(super) memories: Vec<vk::DeviceMemory>,
	pub(super) planes: usize,
}

/// State shared with the readback thread.
pub(super) struct Shared {
	pub(super) display: Arc<Display>,
	/// Serializes submissions with coded-buffer mapping.
	pub(super) lock: Mutex<()>,
	/// Per input slot: submitted and not yet read back.
	pub(super) busy: Mutex<Vec<bool>>,
	pub(super) freed: Condvar,
	/// The completion of a submitted frame could not be established: its
	/// slot stays busy, the encoder fails every later frame and its VA
	/// objects are never destroyed. Set while holding `busy`.
	pub(super) lost: AtomicBool,
}

impl Shared {
	/// Record that a slot's completion is unknown (see [`Self::lost`]).
	pub(super) fn mark_lost(&self) {
		let _busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
		self.lost.store(true, Ordering::Release);
		self.freed.notify_all();
	}
}

pub(super) struct Job {
	pub(super) slot: usize,
	pub(super) surface: VASurfaceID,
	pub(super) coded: VABufferID,
	pub(super) key_frame: bool,
	/// Bytes the packet starts with before the coded data: the AV1 temporal
	/// delimiter, which no driver is asked to write.
	pub(super) prefix: &'static [u8],
	/// `None` for a failed submission the driver may have accepted: the
	/// readback thread only establishes its completion before freeing the slot.
	pub(super) reply: Option<tokio::sync::oneshot::Sender<Result<Packet, EncodeError>>>,
}

/// Wait for each submitted frame, copy its bitstream out and free its slot.
pub(super) fn readback(shared: Arc<Shared>, jobs: std::sync::mpsc::Receiver<Job>) {
	let display = &shared.display;
	for job in jobs {
		let completed = match job.reply {
			// SAFETY: valid display and surface; the encoder keeps it alive
			// until this thread exits.
			None => unsafe { sync_surface(display, job.surface) },
			Some(reply) => {
				// SAFETY: as above, for the frame's surface and coded buffer.
				let (result, completed) =
					unsafe { read_back(&shared, job.surface, job.coded, job.key_frame, job.prefix) };
				let _ = reply.send(result);
				completed
			},
		};
		if completed {
			shared.busy.lock().unwrap_or_else(|e| e.into_inner())[job.slot] = false;
			shared.freed.notify_all();
		} else {
			tracing::error!(slot = job.slot, "VA-API could not sync a submitted frame");
			shared.mark_lost();
		}
	}
}

/// Whether every operation on `surface` completed.
///
/// # Safety
///
/// `surface` is a valid surface of `display`.
pub(super) unsafe fn sync_surface(display: &Display, surface: VASurfaceID) -> bool {
	// SAFETY: guaranteed by the caller.
	unsafe { (display.va.sync_surface)(display.raw, surface) as u32 == VA_STATUS_SUCCESS }
}

/// Wait for a submitted frame and copy its bitstream; also whether its
/// completion was established, so its slot can be reused.
///
/// # Safety
///
/// The surface and coded buffer are valid and were submitted together.
unsafe fn read_back(
	shared: &Shared,
	surface: VASurfaceID,
	coded: VABufferID,
	key_frame: bool,
	prefix: &[u8],
) -> (Result<Packet, EncodeError>, bool) {
	let display = &shared.display;
	let va = display.va;
	// SAFETY: guaranteed by the caller.
	let synced = unsafe {
		match va.sync_buffer {
			Some(sync_buffer) => {
				let status = sync_buffer(display.raw, coded, VA_TIMEOUT_INFINITE as u64);
				if status as u32 == VA_STATUS_ERROR_UNIMPLEMENTED {
					(va.sync_surface)(display.raw, surface)
				} else {
					status
				}
			},
			None => (va.sync_surface)(display.raw, surface),
		}
	};
	if let Err(error) = display.check(synced, "sync") {
		// The frame failed; its slot is reusable only once the surface is idle.
		// SAFETY: guaranteed by the caller.
		return (Err(error), unsafe { sync_surface(display, surface) });
	}
	let _mapping = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
	// SAFETY: the encode completed.
	let data = unsafe { read_coded(display, coded, prefix) };
	(
		data.map(|data| Packet {
			data,
			is_key_frame: key_frame,
			asks_acknowledgement: false,
		}),
		true,
	)
}

/// Copy a finished coded buffer's segments.
///
/// # Safety
///
/// `coded` is a valid coded buffer whose encode completed.
unsafe fn read_coded(display: &Display, coded: VABufferID, prefix: &[u8]) -> Result<Vec<u8>, EncodeError> {
	let mut mapped: *mut c_void = std::ptr::null_mut();
	// SAFETY: guaranteed by the caller.
	display.check(
		unsafe { (display.va.map_buffer)(display.raw, coded, &mut mapped) },
		"map coded buffer",
	)?;
	// SAFETY: the mapped list is valid until vaUnmapBuffer.
	let data = unsafe { coded_segments(mapped.cast(), prefix) };
	// SAFETY: mapped above.
	unsafe { (display.va.unmap_buffer)(display.raw, coded) };
	data
}

/// `prefix` followed by every segment of a coded buffer's list.
///
/// A segment the driver marks as corrupt (`VA_CODED_BUF_STATUS_BAD_BITSTREAM`)
/// or overflowing fails the frame, so it is never sent and the pipeline's
/// recovery re-anchors the stream; the other status bits (QP, frame-size
/// hints) are informational.
///
/// # Safety
///
/// `segment` is null or the head of a valid `VACodedBufferSegment` list whose
/// buffers hold `size` bytes each.
pub(super) unsafe fn coded_segments(
	mut segment: *const VACodedBufferSegment,
	prefix: &[u8],
) -> Result<Vec<u8>, EncodeError> {
	let mut data = prefix.to_vec();
	let mut status = 0;
	while !segment.is_null() {
		// SAFETY: guaranteed by the caller.
		let current = unsafe { &*segment };
		status |= current.status;
		if !current.buf.is_null() && current.size > 0 {
			// SAFETY: `size` bytes at `buf` belong to the segment.
			data.extend_from_slice(unsafe {
				std::slice::from_raw_parts(current.buf.cast::<u8>(), current.size as usize)
			});
		}
		segment = current.next.cast();
	}
	if status & VA_CODED_BUF_STATUS_BAD_BITSTREAM != 0 {
		return Err(EncodeError::native("VA-API marked the coded frame as corrupt"));
	}
	if status & VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK != 0 {
		return Err(EncodeError::native("VA-API coded buffer overflowed"));
	}
	if data.len() == prefix.len() {
		return Err(EncodeError::native("VA-API produced an empty frame"));
	}
	Ok(data)
}
