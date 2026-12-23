//! The thread that waits for encoded pictures and frees their slots.

use super::sys::*;
use crate::session::stream::video::pipeline::backend::{EncodeError, Packet};
use ash::vk;
use std::ffi::{CStr, c_void};
use std::sync::{Arc, Condvar, Mutex};

use super::library::{CudaContext, LOCK_BITSTREAM_VER, status_name};

/// Input buffer: Vulkan memory shared with CUDA and registered with NVENC.
pub(super) struct Slot {
	pub(super) buffer: vk::Buffer,
	pub(super) memory: vk::DeviceMemory,
	pub(super) external: CUexternalMemory,
	pub(super) pointer: CUdeviceptr,
	pub(super) registered: NV_ENC_REGISTERED_PTR,
	pub(super) bitstream: NV_ENC_OUTPUT_PTR,
}

/// State shared with the readback thread.
pub(super) struct Shared {
	pub(super) api: &'static NV_ENCODE_API_FUNCTION_LIST,
	pub(super) session: *mut c_void,
	pub(super) cuda: CudaContext,
	/// Serializes session calls other than waiting for a bitstream.
	pub(in crate::session::stream::video::pipeline) lock: Mutex<()>,
	pub(in crate::session::stream::video::pipeline) busy: Mutex<Vec<bool>>,
	pub(in crate::session::stream::video::pipeline) freed: Condvar,
}

// SAFETY: NVENC sessions and CUDA contexts may be used from several threads
// (each pushes the context); calls that change session state are serialized
// by `lock`.
unsafe impl Send for Shared {}

unsafe impl Sync for Shared {}

impl Shared {
	pub(super) fn check(&self, status: NVENCSTATUS, what: &str) -> Result<(), EncodeError> {
		if status == NV_ENC_SUCCESS {
			return Ok(());
		}
		let detail = self
			.api
			.nvEncGetLastErrorString
			// SAFETY: valid session; NVENC returns a NUL-terminated string.
			.map(|last| {
				unsafe { CStr::from_ptr(last(self.session)) }
					.to_string_lossy()
					.into_owned()
			})
			.unwrap_or_default();
		Err(EncodeError::Native {
			message: format!("NVENC {what}: {} {detail}", status_name(status))
				.trim_end()
				.to_string(),
			device_lost: status == NV_ENC_ERR_DEVICE_NOT_EXIST,
		})
	}
}

pub(super) struct Job {
	pub(in crate::session::stream::video::pipeline) slot: usize,
	pub(super) mapped: NV_ENC_INPUT_PTR,
	pub(super) bitstream: NV_ENC_OUTPUT_PTR,
	pub(in crate::session::stream::video::pipeline) reply: tokio::sync::oneshot::Sender<Result<Packet, EncodeError>>,
}

// SAFETY: opaque NVENC handles of the shared session, which owns them.
unsafe impl Send for Job {}

/// Wait for each submitted frame, copy its bitstream out and free its buffer.
pub(super) fn readback(shared: Arc<Shared>, jobs: std::sync::mpsc::Receiver<Job>) {
	for job in jobs {
		let result = read_frame(&shared, job.bitstream, job.mapped);
		let _ = job.reply.send(result);
		shared.busy.lock().unwrap_or_else(|e| e.into_inner())[job.slot] = false;
		shared.freed.notify_all();
	}
}

/// Lock a submitted frame's bitstream (waiting for the encode), copy it, then
/// unlock it and unmap its input.
fn read_frame(shared: &Shared, bitstream: NV_ENC_OUTPUT_PTR, mapped: NV_ENC_INPUT_PTR) -> Result<Packet, EncodeError> {
	let api = shared.api;
	let _current = shared.cuda.push()?;
	let lock_bitstream = api.nvEncLockBitstream.ok_or(EncodeError::native("NVENC table"))?;
	let mut lock = NV_ENC_LOCK_BITSTREAM {
		version: LOCK_BITSTREAM_VER,
		outputBitstream: bitstream,
		// SAFETY: plain-data structure.
		..unsafe { std::mem::zeroed() }
	};
	// Waits for the encode; not serialized with submissions.
	// SAFETY: valid session and a submitted bitstream buffer.
	let status = unsafe { lock_bitstream(shared.session, &mut lock) };
	let result = shared.check(status, "lock bitstream").and_then(|()| {
		if lock.bitstreamBufferPtr.is_null() || lock.bitstreamSizeInBytes == 0 {
			return Err(EncodeError::native("NVENC produced an empty frame"));
		}
		// SAFETY: the locked buffer holds `bitstreamSizeInBytes` bytes until
		// it is unlocked below.
		let data = unsafe {
			std::slice::from_raw_parts(lock.bitstreamBufferPtr.cast::<u8>(), lock.bitstreamSizeInBytes as usize)
		}
		.to_vec();
		Ok(Packet {
			data,
			is_key_frame: matches!(lock.pictureType, NV_ENC_PIC_TYPE_IDR | NV_ENC_PIC_TYPE_I),
			asks_acknowledgement: false,
		})
	});
	let _session = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
	// SAFETY: locked above (when successful) and mapped by `encode`.
	unsafe {
		if status == NV_ENC_SUCCESS
			&& let Some(unlock) = api.nvEncUnlockBitstream
		{
			unlock(shared.session, bitstream);
		}
		if let Some(unmap) = api.nvEncUnmapInputResource {
			unmap(shared.session, mapped);
		}
	}
	result
}
