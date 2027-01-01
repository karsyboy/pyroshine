//! CUDA and NVENC, loaded at run time, and a CUDA context on the stream's GPU.

use super::sys::*;
use crate::session::stream::video::pipeline::backend::EncodeError;
use ash::vk;
use ash::vk::TaggedStructure;
use libloading::Library;
use pixelforge::VideoContext;
use std::ffi::{CStr, c_char, c_int};
use std::sync::OnceLock;

pub(super) const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

const fn struct_version(version: u32) -> u32 {
	NVENCAPI_VERSION | (version << 16) | (0x7 << 28)
}

const FUNCTION_LIST_VER: u32 = struct_version(2);

pub(super) const OPEN_SESSION_VER: u32 = struct_version(1);

pub(super) const CAPS_PARAM_VER: u32 = struct_version(1);

pub(super) const PRESET_CONFIG_VER: u32 = struct_version(4) | (1 << 31);

pub(super) const CONFIG_VER: u32 = struct_version(8) | (1 << 31);

pub(super) const RC_PARAMS_VER: u32 = struct_version(1);

pub(super) const INITIALIZE_PARAMS_VER: u32 = struct_version(6) | (1 << 31);

pub(super) const RECONFIGURE_PARAMS_VER: u32 = struct_version(1) | (1 << 31);

pub(super) const CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);

pub(super) const REGISTER_RESOURCE_VER: u32 = struct_version(4);

pub(super) const MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);

pub(super) const PIC_PARAMS_VER: u32 = struct_version(6) | (1 << 31);

pub(super) const LOCK_BITSTREAM_VER: u32 = struct_version(1) | (1 << 31);

macro_rules! required {
	($library:expr, $name:literal, $ty:ty) => {
		(*$library
			.get::<$ty>(concat!($name, "\0").as_bytes())
			.map_err(|e| format!("missing {}: {e}", $name))?)
		.ok_or(concat!("null ", $name))?
	};
}

/// CUDA driver API entry points.
pub(in crate::session::stream::video::pipeline) struct Cuda {
	_library: Library,
	init: unsafe extern "C" fn(u32) -> CUresult,
	device_get_count: unsafe extern "C" fn(*mut c_int) -> CUresult,
	device_get: unsafe extern "C" fn(*mut CUdevice, c_int) -> CUresult,
	device_get_uuid: unsafe extern "C" fn(*mut CUuuid, CUdevice) -> CUresult,
	primary_ctx_retain: unsafe extern "C" fn(*mut CUcontext, CUdevice) -> CUresult,
	primary_ctx_release: unsafe extern "C" fn(CUdevice) -> CUresult,
	ctx_push: unsafe extern "C" fn(CUcontext) -> CUresult,
	ctx_pop: unsafe extern "C" fn(*mut CUcontext) -> CUresult,
	pub(in crate::session::stream::video::pipeline) import_external_memory:
		unsafe extern "C" fn(*mut CUexternalMemory, *const CUDA_EXTERNAL_MEMORY_HANDLE_DESC) -> CUresult,
	pub(in crate::session::stream::video::pipeline) external_memory_get_mapped_buffer:
		unsafe extern "C" fn(*mut CUdeviceptr, CUexternalMemory, *const CUDA_EXTERNAL_MEMORY_BUFFER_DESC) -> CUresult,
	pub(in crate::session::stream::video::pipeline) destroy_external_memory:
		unsafe extern "C" fn(CUexternalMemory) -> CUresult,
	pub(in crate::session::stream::video::pipeline) mem_free: unsafe extern "C" fn(CUdeviceptr) -> CUresult,
	get_error_name: unsafe extern "C" fn(CUresult, *mut *const c_char) -> CUresult,
}

/// CUDA interop entry points used only by the optional TrueHDR path.
pub(in crate::session::stream::video::pipeline) struct CudaInterop {
	pub create_stream: unsafe extern "C" fn(*mut CUstream, u32) -> CUresult,
	pub destroy_stream: unsafe extern "C" fn(CUstream) -> CUresult,
	pub query_stream: unsafe extern "C" fn(CUstream) -> CUresult,
	pub import_semaphore:
		unsafe extern "C" fn(*mut CUexternalSemaphore, *const CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC) -> CUresult,
	pub destroy_semaphore: unsafe extern "C" fn(CUexternalSemaphore) -> CUresult,
	pub wait_semaphore: unsafe extern "C" fn(
		*const CUexternalSemaphore,
		*const CUDA_EXTERNAL_SEMAPHORE_WAIT_PARAMS,
		u32,
		CUstream,
	) -> CUresult,
	pub signal_semaphore: unsafe extern "C" fn(
		*const CUexternalSemaphore,
		*const CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS,
		u32,
		CUstream,
	) -> CUresult,
}

impl Cuda {
	pub(in crate::session::stream::video::pipeline) fn interop(&self) -> Result<CudaInterop, String> {
		let library = &self._library;
		// SAFETY: Types come from the same CUDA driver bindings as `Cuda`.
		unsafe {
			Ok(CudaInterop {
				create_stream: required!(library, "cuStreamCreate", tcuStreamCreate),
				destroy_stream: required!(library, "cuStreamDestroy_v2", tcuStreamDestroy_v2),
				query_stream: required!(library, "cuStreamQuery", tcuStreamQuery),
				import_semaphore: required!(library, "cuImportExternalSemaphore", tcuImportExternalSemaphore),
				destroy_semaphore: required!(library, "cuDestroyExternalSemaphore", tcuDestroyExternalSemaphore),
				wait_semaphore: required!(library, "cuWaitExternalSemaphoresAsync", tcuWaitExternalSemaphoresAsync),
				signal_semaphore: required!(
					library,
					"cuSignalExternalSemaphoresAsync",
					tcuSignalExternalSemaphoresAsync
				),
			})
		}
	}
}

fn load_cuda() -> Result<Cuda, String> {
	// SAFETY: the NVIDIA driver's CUDA library; symbol types mirror
	// dynlink_cuda.h of nv-codec-headers 12.1.
	unsafe {
		let library = Library::new("libcuda.so.1").map_err(|e| format!("libcuda.so.1: {e}"))?;
		let cuda = Cuda {
			init: required!(library, "cuInit", tcuInit),
			device_get_count: required!(library, "cuDeviceGetCount", tcuDeviceGetCount),
			device_get: required!(library, "cuDeviceGet", tcuDeviceGet),
			device_get_uuid: required!(library, "cuDeviceGetUuid", tcuDeviceGetUuid),
			primary_ctx_retain: required!(library, "cuDevicePrimaryCtxRetain", tcuDevicePrimaryCtxRetain),
			primary_ctx_release: required!(library, "cuDevicePrimaryCtxRelease_v2", tcuDevicePrimaryCtxRelease),
			ctx_push: required!(library, "cuCtxPushCurrent_v2", tcuCtxPushCurrent_v2),
			ctx_pop: required!(library, "cuCtxPopCurrent_v2", tcuCtxPopCurrent_v2),
			import_external_memory: required!(library, "cuImportExternalMemory", tcuImportExternalMemory),
			external_memory_get_mapped_buffer: required!(
				library,
				"cuExternalMemoryGetMappedBuffer",
				tcuExternalMemoryGetMappedBuffer
			),
			destroy_external_memory: required!(library, "cuDestroyExternalMemory", tcuDestroyExternalMemory),
			mem_free: required!(library, "cuMemFree_v2", tcuMemFree_v2),
			get_error_name: required!(library, "cuGetErrorName", tcuGetErrorName),
			_library: library,
		};
		let status = (cuda.init)(0);
		if status != CUDA_SUCCESS {
			return Err(format!("cuInit: {}", cuda.error(status)));
		}
		Ok(cuda)
	}
}

impl Cuda {
	pub(super) fn error(&self, status: CUresult) -> String {
		let mut name: *const c_char = std::ptr::null();
		// SAFETY: CUDA returns a static string or leaves it null.
		unsafe { (self.get_error_name)(status, &mut name) };
		if name.is_null() {
			format!("CUDA error {status}")
		} else {
			// SAFETY: a static NUL-terminated name.
			unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned()
		}
	}

	pub(in crate::session::stream::video::pipeline) fn check(
		&self,
		status: CUresult,
		what: &str,
	) -> Result<(), String> {
		if status == CUDA_SUCCESS {
			Ok(())
		} else {
			Err(format!("{what}: {}", self.error(status)))
		}
	}
}

pub(super) fn cuda() -> Result<&'static Cuda, String> {
	static CUDA: OnceLock<Result<Cuda, String>> = OnceLock::new();
	CUDA.get_or_init(load_cuda).as_ref().map_err(Clone::clone)
}

/// The NVENC function table.
pub(super) fn nvenc() -> Result<&'static NV_ENCODE_API_FUNCTION_LIST, String> {
	struct Api {
		_library: Library,
		functions: NV_ENCODE_API_FUNCTION_LIST,
	}
	// SAFETY: the table only holds function pointers into the library, which
	// stays loaded with it for the process.
	unsafe impl Send for Api {}
	unsafe impl Sync for Api {}
	static API: OnceLock<Result<Api, String>> = OnceLock::new();
	API.get_or_init(|| {
		// SAFETY: the NVIDIA driver's encode library; NvEncodeAPICreateInstance
		// fills a table whose layout is fixed by its version.
		unsafe {
			let library = Library::new("libnvidia-encode.so.1").map_err(|e| format!("libnvidia-encode.so.1: {e}"))?;
			let create = *library
				.get::<unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS>(
					b"NvEncodeAPICreateInstance\0",
				)
				.map_err(|e| format!("missing NvEncodeAPICreateInstance: {e}"))?;
			let mut functions = NV_ENCODE_API_FUNCTION_LIST {
				version: FUNCTION_LIST_VER,
				..std::mem::zeroed()
			};
			let status = create(&mut functions);
			if status != NV_ENC_SUCCESS {
				return Err(format!(
					"NvEncodeAPICreateInstance: {} (the driver may predate NVENC API 12.1, driver 530)",
					status_name(status)
				));
			}
			Ok(Api {
				_library: library,
				functions,
			})
		}
	})
	.as_ref()
	.map(|api| &api.functions)
	.map_err(Clone::clone)
}

pub(super) fn status_name(status: NVENCSTATUS) -> String {
	let name = match status {
		NV_ENC_ERR_NO_ENCODE_DEVICE => "NV_ENC_ERR_NO_ENCODE_DEVICE",
		NV_ENC_ERR_UNSUPPORTED_DEVICE => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
		NV_ENC_ERR_INVALID_ENCODERDEVICE => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
		NV_ENC_ERR_INVALID_DEVICE => "NV_ENC_ERR_INVALID_DEVICE",
		NV_ENC_ERR_DEVICE_NOT_EXIST => "NV_ENC_ERR_DEVICE_NOT_EXIST",
		NV_ENC_ERR_INVALID_PTR => "NV_ENC_ERR_INVALID_PTR",
		NV_ENC_ERR_INVALID_PARAM => "NV_ENC_ERR_INVALID_PARAM",
		NV_ENC_ERR_INVALID_CALL => "NV_ENC_ERR_INVALID_CALL",
		NV_ENC_ERR_OUT_OF_MEMORY => "NV_ENC_ERR_OUT_OF_MEMORY",
		NV_ENC_ERR_UNSUPPORTED_PARAM => "NV_ENC_ERR_UNSUPPORTED_PARAM",
		NV_ENC_ERR_INVALID_VERSION => "NV_ENC_ERR_INVALID_VERSION",
		NV_ENC_ERR_ENCODER_BUSY => "NV_ENC_ERR_ENCODER_BUSY",
		NV_ENC_ERR_GENERIC => "NV_ENC_ERR_GENERIC",
		NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY => "NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY",
		NV_ENC_ERR_UNIMPLEMENTED => "NV_ENC_ERR_UNIMPLEMENTED",
		NV_ENC_ERR_RESOURCE_REGISTER_FAILED => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
		NV_ENC_ERR_RESOURCE_NOT_REGISTERED => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
		NV_ENC_ERR_RESOURCE_NOT_MAPPED => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
		NV_ENC_ERR_NEED_MORE_INPUT => "NV_ENC_ERR_NEED_MORE_INPUT",
		_ => return format!("NVENC status {status}"),
	};
	name.to_string()
}

/// A retained CUDA primary context of one device.
pub(in crate::session::stream::video::pipeline) struct CudaContext {
	pub(in crate::session::stream::video::pipeline) cuda: &'static Cuda,
	device: CUdevice,
	pub(super) context: CUcontext,
}

impl CudaContext {
	/// The CUDA device with the capture Vulkan device's UUID.
	pub(in crate::session::stream::video::pipeline) fn for_vulkan(vulkan: &VideoContext) -> Result<Self, String> {
		let cuda = cuda()?;
		let mut ids = vk::PhysicalDeviceIDProperties::default();
		let mut properties = vk::PhysicalDeviceProperties2::default().push(&mut ids);
		// SAFETY: core Vulkan 1.1 query on the live physical device.
		unsafe {
			vulkan
				.instance()
				.get_physical_device_properties2(vulkan.physical_device(), &mut properties);
		}
		let mut count = 0;
		// SAFETY: plain CUDA queries with valid output pointers.
		unsafe {
			cuda.check((cuda.device_get_count)(&mut count), "cuDeviceGetCount")?;
			for ordinal in 0..count {
				let mut device = 0;
				cuda.check((cuda.device_get)(&mut device, ordinal), "cuDeviceGet")?;
				let mut uuid = CUuuid::default();
				cuda.check((cuda.device_get_uuid)(&mut uuid, device), "cuDeviceGetUuid")?;
				if uuid.bytes.map(|b| b as u8) == ids.device_uuid {
					let mut context = std::ptr::null_mut();
					cuda.check(
						(cuda.primary_ctx_retain)(&mut context, device),
						"cuDevicePrimaryCtxRetain",
					)?;
					return Ok(Self { cuda, device, context });
				}
			}
		}
		Err("no CUDA device has the capture GPU's UUID".into())
	}

	/// Make the context current on this thread until the guard drops.
	pub(in crate::session::stream::video::pipeline) fn push(&self) -> Result<Current<'_>, EncodeError> {
		// SAFETY: a retained context.
		let status = unsafe { (self.cuda.ctx_push)(self.context) };
		self.cuda
			.check(status, "cuCtxPushCurrent")
			.map_err(EncodeError::native)?;
		Ok(Current(self))
	}
}

impl Drop for CudaContext {
	fn drop(&mut self) {
		// SAFETY: retained in `for_vulkan`; every CUDA object was freed first.
		unsafe { (self.cuda.primary_ctx_release)(self.device) };
	}
}

pub(in crate::session::stream::video::pipeline) struct Current<'a>(&'a CudaContext);

impl Drop for Current<'_> {
	fn drop(&mut self) {
		let mut popped = std::ptr::null_mut();
		// SAFETY: pushed by `CudaContext::push` on this thread.
		unsafe { (self.0.cuda.ctx_pop)(&mut popped) };
	}
}

#[cfg(test)]
impl Cuda {
	/// A stand-in for tests: every other call succeeds and does nothing.
	pub(in crate::session::stream::video::pipeline) fn fake(
		ctx_push: unsafe extern "C" fn(CUcontext) -> CUresult,
		mem_free: unsafe extern "C" fn(CUdeviceptr) -> CUresult,
	) -> Self {
		unsafe extern "C" fn init(_: u32) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn count(_: *mut c_int) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn device(_: *mut CUdevice, _: c_int) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn uuid(_: *mut CUuuid, _: CUdevice) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn retain(_: *mut CUcontext, _: CUdevice) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn release(_: CUdevice) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn pop(_: *mut CUcontext) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn import(_: *mut CUexternalMemory, _: *const CUDA_EXTERNAL_MEMORY_HANDLE_DESC) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn mapped(
			_: *mut CUdeviceptr,
			_: CUexternalMemory,
			_: *const CUDA_EXTERNAL_MEMORY_BUFFER_DESC,
		) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn destroy(_: CUexternalMemory) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn error_name(_: CUresult, _: *mut *const c_char) -> CUresult {
			CUDA_SUCCESS
		}
		Self {
			_library: libloading::os::unix::Library::this().into(),
			init,
			device_get_count: count,
			device_get: device,
			device_get_uuid: uuid,
			primary_ctx_retain: retain,
			primary_ctx_release: release,
			ctx_push,
			ctx_pop: pop,
			import_external_memory: import,
			external_memory_get_mapped_buffer: mapped,
			destroy_external_memory: destroy,
			mem_free,
			get_error_name: error_name,
		}
	}
}

#[cfg(test)]
impl CudaContext {
	pub(in crate::session::stream::video::pipeline) fn fake(cuda: &'static Cuda, context: CUcontext) -> Self {
		Self {
			cuda,
			device: 0,
			context,
		}
	}
}
