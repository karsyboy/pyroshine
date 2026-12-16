//! The pinned PyroWave C API, loaded at run time.

use crate::session::stream::video::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use ash::vk;
use libloading::Library;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(super) const API_VERSION: (u32, u32, u32) = (1, 1, 0);

pub(super) type ResultCode = i32;

pub(super) const SUCCESS: ResultCode = 0;

pub(super) type DeviceHandle = *mut c_void;

pub(super) type EncoderHandle = *mut c_void;

pub(super) type ImageHandle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Uuid {
	pub(super) uuid: [u8; vk::UUID_SIZE],
}

#[repr(C)]
pub(super) struct EncoderCreateInfo {
	pub(super) device: DeviceHandle,
	pub(super) width: i32,
	pub(super) height: i32,
	pub(super) chroma: i32,
}

#[repr(C)]
pub(super) struct ImageCreateInfo {
	pub(super) device: DeviceHandle,
	pub(super) external_handle: usize,
	pub(super) handle_type: vk::ExternalMemoryHandleTypeFlags,
	pub(super) image_create_info: *const vk::ImageCreateInfo<'static>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ImageView {
	image: vk::Image,
	width: u32,
	height: u32,
	image_format: vk::Format,
	pub(super) view_format: vk::Format,
	mip_level: u32,
	layer: u32,
	aspect: vk::ImageAspectFlags,
	swizzle: vk::ComponentSwizzle,
	layout: vk::ImageLayout,
}

#[repr(C)]
pub(super) struct ScaledEncodeInfo {
	pub(super) view: ImageView,
	pub(super) input_color_space: vk::ColorSpaceKHR,
	pub(super) output_color_space: vk::ColorSpaceKHR,
	pub(super) intermediate_plane_format: vk::Format,
	pub(super) ycbcr_chroma_midpoint: f32,
	pub(super) force_linear_filtering: bool,
	pub(super) skip_dither: bool,
	pub(super) crop_rect: *const vk::Rect2D,
	/// API 1.0: zero is full range; narrow range applies to RGB input only.
	pub(super) ycbcr_range: vk::SamplerYcbcrRange,
	/// API 1.0: bit depth for narrow-range code values; zero means 8.
	pub(super) ycbcr_range_bit_depth: u32,
}

/// `pyrowave_overlay` (fork API 1.1): premultiplied 8-bit texels blended 1:1.
#[repr(C)]
pub(super) struct Overlay {
	pub(super) pixels: *const c_void,
	pub(super) width: u32,
	pub(super) height: u32,
	pub(super) stride: u32,
	pub(super) format: vk::Format,
	pub(super) x: i32,
	pub(super) y: i32,
	pub(super) generation: u64,
}

/// `pyrowave_overlay_layer` (fork API 1.1).
#[repr(C)]
pub(super) struct OverlayLayer {
	pub(super) pixels: *const Overlay,
	pub(super) view: ImageView,
	pub(super) x: i32,
	pub(super) y: i32,
	pub(super) opacity: f32,
	pub(super) opaque: bool,
}

#[repr(C)]
pub(super) struct RateControl {
	pub(super) maximum_bitstream_size: usize,
}

#[repr(C)]
pub(super) struct ColorMetadata {
	pub(super) color_primaries: u32,
	pub(super) transfer_function: u32,
	pub(super) ycbcr_transform: u32,
	pub(super) ycbcr_range: u32,
	pub(super) chroma_siting: u32,
}

pub(super) type SetQueueType = unsafe extern "C" fn(DeviceHandle, vk::QueueFlags) -> ResultCode;

pub(super) type ReportPerformance =
	unsafe extern "C" fn(DeviceHandle, unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char), *mut c_void, bool);

pub(super) type GetApiVersion = unsafe extern "C" fn(*mut u32, *mut u32, *mut u32);

pub(super) type CreateDeviceByCompat = unsafe extern "C" fn(
	u32,
	u32,
	*const Uuid,
	*const Uuid,
	*const c_void,
	vk::QueueGlobalPriorityKHR,
	*mut DeviceHandle,
) -> ResultCode;

pub(super) type ConfirmInterop = unsafe extern "C" fn(DeviceHandle) -> bool;

pub(super) type GetGlobalPriority = unsafe extern "C" fn(DeviceHandle) -> vk::QueueGlobalPriorityKHR;

pub(super) type DestroyDevice = unsafe extern "C" fn(DeviceHandle);

pub(super) type CreateEncoder = unsafe extern "C" fn(*const EncoderCreateInfo, *mut EncoderHandle) -> ResultCode;

pub(super) type DestroyEncoder = unsafe extern "C" fn(EncoderHandle);

pub(super) type SetColorMetadata = unsafe extern "C" fn(EncoderHandle, *const ColorMetadata) -> ResultCode;

pub(super) type CreateImage = unsafe extern "C" fn(*const ImageCreateInfo, *mut ImageHandle) -> ResultCode;

pub(super) type DestroyImage = unsafe extern "C" fn(ImageHandle);

pub(super) type GetImageView =
	unsafe extern "C" fn(ImageHandle, vk::ImageAspectFlags, vk::ImageUsageFlags, *mut ImageView) -> ResultCode;

pub(super) type EncodeScaled = unsafe extern "C" fn(
	EncoderHandle,
	*const c_void,
	*const c_void,
	*const ScaledEncodeInfo,
	*const RateControl,
) -> ResultCode;

pub(super) type EncodeScaledLayers = unsafe extern "C" fn(
	EncoderHandle,
	*const c_void,
	*const c_void,
	*const ScaledEncodeInfo,
	*const OverlayLayer,
	u32,
	*const RateControl,
) -> ResultCode;

pub(super) type GetMappedRawBitstream =
	unsafe extern "C" fn(EncoderHandle, *mut *const c_void, *mut usize, *mut *const c_void, *mut usize) -> ResultCode;

pub(super) struct Api {
	// Must outlive every copied symbol pointer below.
	_library: Library,
	pub(super) create_device_by_compat: CreateDeviceByCompat,
	pub(super) confirm_interop: ConfirmInterop,
	pub(super) get_global_priority: GetGlobalPriority,
	pub(super) set_queue_type: SetQueueType,
	pub(super) report_performance: ReportPerformance,
	pub(super) destroy_device: DestroyDevice,
	pub(super) create_encoder: CreateEncoder,
	pub(super) destroy_encoder: DestroyEncoder,
	pub(super) set_color_metadata: SetColorMetadata,
	pub(super) create_image: CreateImage,
	pub(super) destroy_image: DestroyImage,
	pub(super) get_image_view: GetImageView,
	pub(super) encode_scaled: EncodeScaled,
	pub(super) encode_scaled_layers: EncodeScaledLayers,
	pub(super) get_mapped_raw_bitstream: GetMappedRawBitstream,
}

/// The pinned library's soname.
pub(super) const LIBRARY_SONAME: &str = "libpyrowave-shared.so.1";

/// Where [`Api::load`] looks for the library, in order.
///
/// An explicit `MOONSHINE_PYROWAVE_LIBRARY` is the only candidate. Otherwise
/// the copy installed beside the executable (`<prefix>/bin/pyroshine` with
/// `<prefix>/lib/libpyrowave-shared.so.1`) comes first, so the server finds the
/// library it was released with however it is started: the portable install's
/// `/opt/pyroshine/bin/pyroshine` on `PATH` has no `LD_LIBRARY_PATH` from its
/// start script, and a packaged `/usr/bin/pyroshine` finds its own
/// `/usr/lib` copy. That directory is as trusted as the executable itself.
/// The dynamic loader's search follows.
pub(super) fn library_candidates(override_path: Option<std::ffi::OsString>, executable: Option<&Path>) -> Vec<PathBuf> {
	if let Some(path) = override_path {
		return vec![path.into()];
	}
	let mut candidates = Vec::new();
	let bundled = executable
		.and_then(Path::parent)
		.and_then(Path::parent)
		.map(|prefix| prefix.join("lib").join(LIBRARY_SONAME));
	// Only an existing file: a missing one would only add noise to the error.
	if let Some(bundled) = bundled.filter(|path| path.is_file()) {
		candidates.push(bundled);
	}
	candidates.push(LIBRARY_SONAME.into());
	candidates.push("libpyrowave-shared.so".into());
	candidates
}

impl Api {
	pub(super) fn load() -> Result<Rc<Self>, String> {
		let executable = std::env::current_exe().ok();
		let candidates = library_candidates(std::env::var_os("MOONSHINE_PYROWAVE_LIBRARY"), executable.as_deref());
		let mut errors = Vec::new();
		for candidate in candidates {
			// SAFETY: only the administrator's explicit override, the library
			// installed beside this executable and the dynamic loader's search
			// are loaded. Every symbol and the ABI version are checked before the
			// resulting safe wrapper is returned.
			let library = match unsafe { Library::new(&candidate) } {
				Ok(library) => library,
				Err(error) => {
					errors.push(format!("{}: {error}", candidate.display()));
					continue;
				},
			};
			// SAFETY: symbol types mirror pyrowave.h at the pinned 1.1.0 revision.
			unsafe {
				let version = *library
					.get::<GetApiVersion>(b"pyrowave_get_api_version\0")
					.map_err(|e| format!("{}: missing version symbol: {e}", candidate.display()))?;
				let mut major = 0;
				let mut minor = 0;
				let mut patch = 0;
				version(&mut major, &mut minor, &mut patch);
				if (major, minor, patch) != API_VERSION {
					return Err(format!(
						"{} has PyroWave API {major}.{minor}.{patch}; exactly {}.{}.{} is required",
						candidate.display(),
						API_VERSION.0,
						API_VERSION.1,
						API_VERSION.2
					));
				}

				macro_rules! symbol {
					($name:literal, $ty:ty) => {
						*library
							.get::<$ty>(concat!($name, "\0").as_bytes())
							.map_err(|e| format!("{}: missing {}: {e}", candidate.display(), $name))?
					};
				}
				let api = Self {
					create_device_by_compat: symbol!("pyrowave_create_device_by_compat", CreateDeviceByCompat),
					confirm_interop: symbol!("pyrowave_device_confirm_interop_support", ConfirmInterop),
					get_global_priority: symbol!("pyrowave_device_get_global_priority", GetGlobalPriority),
					set_queue_type: symbol!("pyrowave_device_set_queue_type", SetQueueType),
					report_performance: symbol!("pyrowave_device_report_performance_stats", ReportPerformance),
					destroy_device: symbol!("pyrowave_device_destroy", DestroyDevice),
					create_encoder: symbol!("pyrowave_encoder_create", CreateEncoder),
					destroy_encoder: symbol!("pyrowave_encoder_destroy", DestroyEncoder),
					set_color_metadata: symbol!("pyrowave_encoder_set_color_metadata", SetColorMetadata),
					create_image: symbol!("pyrowave_image_create", CreateImage),
					destroy_image: symbol!("pyrowave_image_destroy", DestroyImage),
					get_image_view: symbol!("pyrowave_image_get_image_view", GetImageView),
					encode_scaled: symbol!("pyrowave_encoder_encode_gpu_scaled", EncodeScaled),
					encode_scaled_layers: symbol!("pyrowave_encoder_encode_gpu_scaled_layers", EncodeScaledLayers),
					get_mapped_raw_bitstream: symbol!(
						"pyrowave_encoder_get_mapped_raw_bitstream",
						GetMappedRawBitstream
					),
					_library: library,
				};
				return Ok(Rc::new(api));
			}
		}
		Err(format!("PyroWave shared library was not found ({})", errors.join("; ")))
	}
}

pub(super) fn check(code: ResultCode, operation: &str) -> Result<(), String> {
	if code == SUCCESS {
		Ok(())
	} else {
		Err(format!("{operation} failed with PyroWave result {code}"))
	}
}

// Result codes of the pinned `pyrowave.h` used for failure classification.
pub(super) const ERROR_GENERIC: ResultCode = -1;

pub(super) const ERROR_NO_VULKAN: ResultCode = -5;

pub(super) const ERROR_NOT_IMPLEMENTED: ResultCode = -6;

/// Classify a failed PyroWave call made while encoding one frame.
///
/// `source` is the caller's view of the source buffer when the call fails
/// with anything but `ERROR_GENERIC`. It relies on the completion contract of
/// the vendored library ([`SOURCE_PATCHES`], documented in `pyrowave.h`):
/// a failed scaled encode has flushed and waited for any scaler pass it
/// queued, so no source read is outstanding, and the readback calls check
/// their fence wait. `ERROR_GENERIC` from the encode or the first wait means
/// that completion of queued GPU work could not be established (device loss):
/// the source may still be read, so it is never released for reuse, and the
/// stream stops. A missing device or API is terminal too; per-frame argument,
/// handle and memory failures drop the frame and are escalated by the
/// pipeline's policy if they persist.
pub(super) fn frame_failure(
	stage: EncodeStage,
	code: ResultCode,
	source: SourceAccess,
	operation: &str,
) -> EncodeFailure {
	let (recovery, source) = match (stage, code) {
		(EncodeStage::Submit | EncodeStage::Wait, ERROR_GENERIC) => (Recovery::Terminal, SourceAccess::Unknown),
		(_, ERROR_NO_VULKAN | ERROR_NOT_IMPLEMENTED) => (Recovery::Terminal, source),
		(EncodeStage::Readback, ERROR_GENERIC) => (Recovery::Terminal, source),
		_ => (Recovery::DropFrame, source),
	};
	EncodeFailure::new(
		stage,
		recovery,
		source,
		format!("{operation} failed with PyroWave result {code}"),
	)
}

pub(super) fn check_frame(
	code: ResultCode,
	stage: EncodeStage,
	source: SourceAccess,
	operation: &str,
) -> Result<(), EncodeFailure> {
	if code == SUCCESS {
		Ok(())
	} else {
		Err(frame_failure(stage, code, source, operation))
	}
}
