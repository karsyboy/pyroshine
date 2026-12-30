//! The C encoder object and the calls on it.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::rc::Rc;

use super::device::Device;
use super::ffi::{
	ColorMetadata, EncoderCreateInfo, EncoderHandle, GpuSyncOperation, OverlayLayer, RateControl, SUCCESS,
	ScaledEncodeInfo, check, check_frame,
};
use super::mapped::{EncodeTimes, FrameShape, MappedPyroWaveFrame, RawBitstreamPacket};
use super::timings::GpuTimings;
use crate::session::stream::video::format::{
	ChromaFormat, ColorPrimaries, ColorRange, MatrixCoefficients, NegotiatedVideoFormat, TransferFunction,
};
use crate::session::stream::video::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};

/// Where the encoder's readback buffers are mapped. Growing the frame budget
/// replaces them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MappedBuffers {
	pub bitstream: *const u8,
	pub bitstream_size: usize,
	pub meta: *const RawBitstreamPacket,
	pub meta_size: usize,
}

impl MappedBuffers {
	fn is_empty(&self) -> bool {
		self.bitstream.is_null() || self.meta.is_null() || self.bitstream_size == 0 || self.meta_size == 0
	}
}

/// An encoder for one frame size and chroma format.
pub(super) struct Codec {
	device: Rc<Device>,
	handle: EncoderHandle,
	/// The last submission may never finish: see [`Self::set_stalled`].
	stalled: bool,
}

impl Codec {
	pub fn create(device: Rc<Device>, width: u32, height: u32, chroma: ChromaFormat) -> Result<Self, String> {
		let info = EncoderCreateInfo {
			device: device.handle,
			width: i32::try_from(width).map_err(|_| "PyroWave width exceeds i32")?,
			height: i32::try_from(height).map_err(|_| "PyroWave height exceeds i32")?,
			chroma: match chroma {
				ChromaFormat::Yuv420 => 0,
				ChromaFormat::Yuv444 => 1,
			},
		};
		let mut handle = ptr::null_mut();
		// SAFETY: device and pointers are live for the call; Drop owns the result.
		check(
			unsafe { (device.api.create_encoder)(&info, &mut handle) },
			"creating the PyroWave encoder",
		)?;
		if handle.is_null() {
			return Err("PyroWave returned a null encoder".to_string());
		}
		Ok(Self {
			device,
			handle,
			stalled: false,
		})
	}

	pub fn device(&self) -> &Rc<Device> {
		&self.device
	}

	/// What the sequence header says about the colors. The negotiated format is
	/// immutable for the encoder's lifetime, so this is set once, before the
	/// first submission.
	pub fn set_color_metadata(&mut self, format: &NegotiatedVideoFormat) -> Result<(), String> {
		let metadata = ColorMetadata {
			color_primaries: u32::from(format.primaries == ColorPrimaries::Bt2020),
			transfer_function: match format.transfer {
				TransferFunction::Srgb | TransferFunction::Bt709 => 0,
				TransferFunction::Pq => 1,
				TransferFunction::Hlg => 2,
			},
			ycbcr_transform: u32::from(format.matrix == MatrixCoefficients::Bt2020Ncl),
			ycbcr_range: u32::from(format.range == ColorRange::Limited),
			chroma_siting: 0,
		};
		// SAFETY: the handle is live and the metadata valid for the call.
		check(
			unsafe { (self.device.api.set_color_metadata)(self.handle, &metadata) },
			"setting PyroWave color metadata",
		)
	}

	/// Submit one encode of at most `maximum_frame_bytes`, which reads the source
	/// only after `acquire`. The failure reports whether the source is still in use.
	///
	/// # Safety
	///
	/// The images behind the views in `scaling` and `layers` and the images and semaphores named by
	/// `acquire` and `release` must stay alive until [`Self::wait`] returned for this
	/// submission. The texels `layers` point to are copied during the call and
	/// must be valid for it.
	pub unsafe fn submit(
		&mut self,
		acquire: Option<&GpuSyncOperation>,
		release: Option<&GpuSyncOperation>,
		rendering: bool,
		scaling: &ScaledEncodeInfo,
		layers: &[OverlayLayer],
		maximum_frame_bytes: usize,
	) -> Result<(), EncodeFailure> {
		let rate = RateControl {
			maximum_bitstream_size: maximum_frame_bytes,
		};
		self.device.select_queue_for(rendering);
		let api = &self.device.api;
		let acquire = acquire.map_or(ptr::null(), ptr::from_ref);
		let release = release.map_or(ptr::null(), ptr::from_ref);
		// SAFETY: the caller keeps the images alive; everything else is valid
		// for the call. External DMA-BUF images are documented GENERAL.
		let result = unsafe {
			if layers.is_empty() {
				(api.encode_scaled)(self.handle, acquire, release, scaling, &rate)
			} else {
				(api.encode_scaled_layers)(
					self.handle,
					acquire,
					release,
					scaling,
					layers.as_ptr(),
					layers.len() as u32,
					&rate,
				)
			}
		};
		check_frame(
			result,
			EncodeStage::Submit,
			SourceAccess::NotSubmitted,
			"submitting the PyroWave GPU encode",
		)
	}

	fn mapped_buffers(&self) -> (super::ffi::ResultCode, MappedBuffers) {
		let mut bitstream: *const c_void = ptr::null();
		let mut bitstream_size = 0;
		let mut meta: *const c_void = ptr::null();
		let mut meta_size = 0;
		// SAFETY: out pointers are valid for the call; PyroWave waits for the
		// frame's fence before returning pointers to its persistently mapped
		// readback buffers.
		let result = unsafe {
			(self.device.api.get_mapped_raw_bitstream)(
				self.handle,
				&mut bitstream,
				&mut bitstream_size,
				&mut meta,
				&mut meta_size,
			)
		};
		let buffers = MappedBuffers {
			bitstream: bitstream.cast(),
			bitstream_size,
			meta: meta.cast(),
			meta_size,
		};
		(result, buffers)
	}

	/// The current readback buffers, or `None` if there are none. Only called
	/// when a prior frame has already completed and no new submission is in
	/// flight, so its fence is signaled and C returns without blocking.
	pub fn probe(&self) -> Option<MappedBuffers> {
		let (result, buffers) = self.mapped_buffers();
		(result == SUCCESS && !buffers.is_empty()).then_some(buffers)
	}

	/// The last submission waits for work that did not finish in time. The GPU
	/// may still use the encoder, and destroying it would wait without end, so
	/// this keeps it and the device until the process ends.
	pub fn set_stalled(&mut self) {
		self.stalled = true;
	}

	/// Wait until the GPU finished the last submission.
	pub fn wait(&self) -> Result<MappedBuffers, EncodeFailure> {
		let (result, buffers) = self.mapped_buffers();
		check_frame(
			result,
			EncodeStage::Wait,
			SourceAccess::Completed,
			"reading PyroWave mapped raw bitstream",
		)?;
		if buffers.is_empty() {
			return Err(unreadable("PyroWave returned null or empty mapped bitstream buffers"));
		}
		Ok(buffers)
	}

	/// The completed frame in `buffers`, which [`Self::wait`] just returned.
	pub fn frame(
		&self,
		buffers: &MappedBuffers,
		shape: FrameShape,
		times: EncodeTimes,
	) -> Result<MappedPyroWaveFrame<'_>, EncodeFailure> {
		if !buffers
			.meta_size
			.is_multiple_of(std::mem::size_of::<RawBitstreamPacket>())
			|| !buffers.meta.is_aligned()
		{
			return Err(unreadable("PyroWave mapped metadata buffer is misaligned or truncated"));
		}
		let meta_len = buffers.meta_size / std::mem::size_of::<RawBitstreamPacket>();
		// SAFETY: pointers were checked non-null and aligned; lengths come from
		// PyroWave's own host-mapped Vulkan buffers, which remain mapped and
		// immutable until the next encode submission (`&mut self`).
		let (bitstream, meta) = unsafe {
			(
				std::slice::from_raw_parts(buffers.bitstream, buffers.bitstream_size),
				std::slice::from_raw_parts(buffers.meta, meta_len),
			)
		};
		MappedPyroWaveFrame::from_raw(shape, meta, bitstream, times).map_err(unreadable)
	}

	/// GPU timings since the last call. Granite resolves timestamps when
	/// recycling frame contexts; reports lag by that bounded depth and are
	/// averages over resolved contexts.
	pub fn take_timings(&mut self) -> GpuTimings {
		let mut timings = GpuTimings::default();
		// SAFETY: the callback runs only during the call, with our userdata.
		unsafe {
			(self.device.api.report_performance)(
				self.device.handle,
				performance_callback,
				(&mut timings as *mut GpuTimings).cast(),
				true,
			);
		}
		timings
	}
}

impl Drop for Codec {
	fn drop(&mut self) {
		if self.stalled {
			tracing::warn!("Keeping a stalled PyroWave encoder and its device");
			crate::kept::keep(Rc::clone(&self.device));
			return;
		}
		// SAFETY: this wrapper owns the encoder, and whoever submitted an encode
		// waited for it before dropping this.
		unsafe { (self.device.api.destroy_encoder)(self.handle) };
	}
}

fn unreadable(message: &str) -> EncodeFailure {
	EncodeFailure::new(
		EncodeStage::Readback,
		Recovery::DropFrame,
		SourceAccess::Completed,
		message.to_string(),
	)
}

unsafe extern "C" fn performance_callback(userdata: *mut c_void, message: *const std::ffi::c_char) {
	// SAFETY: report_performance_stats invokes this callback synchronously with
	// our stack-owned GpuTimings and a NUL-terminated temporary C string.
	if userdata.is_null() || message.is_null() {
		return;
	}
	let stats = unsafe { &mut *userdata.cast::<GpuTimings>() };
	if let Ok(message) = unsafe { CStr::from_ptr(message) }.to_str() {
		stats.record(message);
	}
}
