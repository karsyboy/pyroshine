//! The parameter buffers of one picture.

use super::sys::*;
use crate::session::stream::video::pipeline::backend::EncodeError;
use std::ffi::c_uint;

use super::Setup;
use super::library::Display;

/// Parameter buffers of one submission, destroyed after it.
pub(super) struct Buffers<'a> {
	pub(super) display: &'a Display,
	pub(super) context: VAContextID,
	pub(super) ids: Vec<VABufferID>,
}

impl Buffers<'_> {
	fn bytes(&mut self, kind: VABufferType, bytes: &[u8]) -> Result<(), EncodeError> {
		let mut id = VA_INVALID_ID;
		// SAFETY: libva copies `bytes` into the new buffer.
		let status = unsafe {
			(self.display.va.create_buffer)(
				self.display.raw,
				self.context,
				kind,
				bytes.len() as c_uint,
				1,
				bytes.as_ptr().cast_mut().cast(),
				&mut id,
			)
		};
		self.display.check(status, "create parameter buffer")?;
		self.ids.push(id);
		Ok(())
	}

	pub(super) fn value<T: Copy>(&mut self, kind: VABufferType, value: &T) -> Result<(), EncodeError> {
		// SAFETY: `T` is a plain C parameter structure.
		let bytes = unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>()) };
		self.bytes(kind, bytes)
	}

	/// A `VAEncMiscParameterBuffer`: the type, then the parameter structure.
	fn misc<T: Copy>(&mut self, kind: VAEncMiscParameterType, value: &T) -> Result<(), EncodeError> {
		let mut bytes = kind.to_ne_bytes().to_vec();
		// SAFETY: as above.
		bytes.extend_from_slice(unsafe {
			std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
		});
		self.bytes(VAEncMiscParameterBufferType, &bytes)
	}

	pub(super) fn rate_control(&mut self, setup: &Setup) -> Result<(), EncodeError> {
		let mut rate_control = VAEncMiscParameterRateControl {
			bits_per_second: setup.bitrate,
			target_percentage: 100,
			window_size: 1000,
			..Default::default()
		};
		// SAFETY: writing a plain-data bitfield view of a union.
		let flags = unsafe { &mut rate_control.rc_flags.bits };
		flags.set_disable_frame_skip(1);
		flags.set_disable_bit_stuffing(1);
		self.misc(VAEncMiscParameterTypeRateControl, &rate_control)?;
		// One frame of buffer, starting full: a frame may use one frame's
		// budget, as the Vulkan Video path's virtual buffer allows.
		let buffer =
			(u64::from(setup.bitrate) * 1000 / u64::from(setup.budget_mhz.max(1))).min(u64::from(u32::MAX)) as u32;
		self.misc(
			VAEncMiscParameterTypeHRD,
			&VAEncMiscParameterHRD {
				initial_buffer_fullness: buffer,
				buffer_size: buffer,
				..Default::default()
			},
		)?;
		self.misc(
			VAEncMiscParameterTypeFrameRate,
			&VAEncMiscParameterFrameRate {
				// Numerator and denominator have 16 bits each: tenths of a hertz.
				framerate: (setup.budget_mhz / 100).clamp(1, u32::from(u16::MAX)) | (10 << 16),
				..Default::default()
			},
		)
	}

	pub(super) fn packed_header(&mut self, kind: VAEncPackedHeaderType, data: &[u8]) -> Result<(), EncodeError> {
		self.packed_header_bits(kind, data, (data.len() * 8) as u32)
	}

	/// A packed header of `bits` bits (a slice header may end unaligned).
	pub(super) fn packed_header_bits(
		&mut self,
		kind: VAEncPackedHeaderType,
		data: &[u8],
		bits: u32,
	) -> Result<(), EncodeError> {
		self.value(
			VAEncPackedHeaderParameterBufferType,
			&VAEncPackedHeaderParameterBuffer {
				type_: kind,
				bit_length: bits,
				has_emulation_bytes: 1,
				..Default::default()
			},
		)?;
		self.bytes(VAEncPackedHeaderDataBufferType, data)
	}
}

impl Drop for Buffers<'_> {
	fn drop(&mut self) {
		for &id in &self.ids {
			// SAFETY: created by this submission; drivers copy parameters at
			// vaRenderPicture, so they are no longer needed.
			unsafe { (self.display.va.destroy_buffer)(self.display.raw, id) };
		}
	}
}
