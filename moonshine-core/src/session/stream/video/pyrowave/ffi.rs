//! The pinned PyroWave C API, loaded at run time.

use crate::session::stream::video::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use ash::vk;
use libloading::Library;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;

pub(super) const API_VERSION: (u32, u32, u32) = (1, 1, 1);
const BASE_API_VERSION: (u32, u32, u32) = (1, 1, 0);

pub(super) type ResultCode = i32;

pub(super) const SUCCESS: ResultCode = 0;

pub(super) type DeviceHandle = *mut c_void;

pub(super) type EncoderHandle = *mut c_void;

pub(super) type ImageHandle = *mut c_void;

pub(super) type SyncObjectHandle = *mut c_void;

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
pub(super) struct SyncObjectCreateInfo {
	pub(super) device: DeviceHandle,
	pub(super) external_handle: usize,
	pub(super) handle_type: vk::ExternalSemaphoreHandleTypeFlags,
	pub(super) semaphore_type: vk::SemaphoreType,
	pub(super) import_flags: vk::SemaphoreImportFlags,
}

#[repr(C)]
pub(super) struct ExternalImage {
	pub(super) image: ImageHandle,
	pub(super) queue_family_index: u32,
}

/// `pyrowave_gpu_sync_operation` with its `pyrowave_sync_point`: what a
/// submission waits for (acquire) or signals (release).
#[repr(C)]
pub(super) struct GpuSyncOperation {
	/// Images whose queue family ownership moves.
	images: *const ExternalImage,
	num_images: usize,
	semaphore: vk::Semaphore,
	/// Zero for a binary semaphore.
	value: u64,
}

impl GpuSyncOperation {
	pub(super) fn binary(semaphore: vk::Semaphore) -> Self {
		Self {
			images: ptr::null(),
			num_images: 0,
			semaphore,
			value: 0,
		}
	}

	pub(super) fn external(image: &ExternalImage) -> Self {
		Self {
			images: image,
			num_images: 1,
			semaphore: vk::Semaphore::null(),
			value: 0,
		}
	}

	#[cfg(test)]
	pub(super) fn semaphore(&self) -> vk::Semaphore {
		self.semaphore
	}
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

pub(super) type CreateSyncObject =
	unsafe extern "C" fn(*const SyncObjectCreateInfo, *mut SyncObjectHandle) -> ResultCode;

pub(super) type GetSyncObjectSemaphore = unsafe extern "C" fn(SyncObjectHandle) -> vk::Semaphore;

pub(super) type DestroySyncObject = unsafe extern "C" fn(SyncObjectHandle);

pub(super) type EncodeScaled = unsafe extern "C" fn(
	EncoderHandle,
	*const GpuSyncOperation,
	*const GpuSyncOperation,
	*const ScaledEncodeInfo,
	*const RateControl,
) -> ResultCode;

pub(super) type EncodeScaledLayers = unsafe extern "C" fn(
	EncoderHandle,
	*const GpuSyncOperation,
	*const GpuSyncOperation,
	*const ScaledEncodeInfo,
	*const OverlayLayer,
	u32,
	*const RateControl,
) -> ResultCode;

pub(super) type GetMappedRawBitstream =
	unsafe extern "C" fn(EncoderHandle, *mut *const c_void, *mut usize, *mut *const c_void, *mut usize) -> ResultCode;

pub(super) struct Api {
	pub(super) extended_color: bool,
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
	pub(super) create_sync_object: CreateSyncObject,
	pub(super) get_sync_object_semaphore: GetSyncObjectSemaphore,
	pub(super) destroy_sync_object: DestroySyncObject,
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

impl Default for Overlay {
	fn default() -> Self {
		Self {
			pixels: ptr::null(),
			width: 0,
			height: 0,
			stride: 0,
			format: vk::Format::UNDEFINED,
			x: 0,
			y: 0,
			generation: 0,
		}
	}
}

impl Default for OverlayLayer {
	fn default() -> Self {
		Self {
			pixels: ptr::null(),
			view: ImageView::default(),
			x: 0,
			y: 0,
			opacity: 0.0,
			opaque: false,
		}
	}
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
			// SAFETY: both supported patch revisions use the same symbol signatures.
			unsafe {
				let version = *library
					.get::<GetApiVersion>(b"pyrowave_get_api_version\0")
					.map_err(|e| format!("{}: missing version symbol: {e}", candidate.display()))?;
				let mut major = 0;
				let mut minor = 0;
				let mut patch = 0;
				version(&mut major, &mut minor, &mut patch);
				let actual = (major, minor, patch);
				if actual != API_VERSION && actual != BASE_API_VERSION {
					return Err(format!(
						"{} has PyroWave API {major}.{minor}.{patch}; expected 1.1.0 or {}.{}.{}",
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
					extended_color: actual == API_VERSION,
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
					create_sync_object: symbol!("pyrowave_sync_object_create", CreateSyncObject),
					get_sync_object_semaphore: symbol!("pyrowave_sync_object_get_semaphore", GetSyncObjectSemaphore),
					destroy_sync_object: symbol!("pyrowave_sync_object_destroy", DestroySyncObject),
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

/// The calls of a stand-in library; the others are not made while encoding.
#[cfg(test)]
pub(super) struct TestCalls {
	pub(super) set_queue_type: SetQueueType,
	pub(super) create_encoder: CreateEncoder,
	pub(super) destroy_encoder: DestroyEncoder,
	pub(super) destroy_device: DestroyDevice,
	pub(super) create_image: CreateImage,
	pub(super) destroy_image: DestroyImage,
	pub(super) get_image_view: GetImageView,
	pub(super) create_sync_object: CreateSyncObject,
	pub(super) get_sync_object_semaphore: GetSyncObjectSemaphore,
	pub(super) destroy_sync_object: DestroySyncObject,
	pub(super) encode_scaled: EncodeScaled,
	pub(super) get_mapped_raw_bitstream: GetMappedRawBitstream,
}

#[cfg(test)]
impl Api {
	pub(super) fn for_test(calls: TestCalls) -> Self {
		unsafe extern "C" fn create_device_by_compat(
			_: u32,
			_: u32,
			_: *const Uuid,
			_: *const Uuid,
			_: *const c_void,
			_: vk::QueueGlobalPriorityKHR,
			_: *mut DeviceHandle,
		) -> ResultCode {
			ERROR_NOT_IMPLEMENTED
		}
		unsafe extern "C" fn confirm_interop(_: DeviceHandle) -> bool {
			true
		}
		unsafe extern "C" fn get_global_priority(_: DeviceHandle) -> vk::QueueGlobalPriorityKHR {
			vk::QueueGlobalPriorityKHR::MEDIUM
		}
		unsafe extern "C" fn report_performance(
			_: DeviceHandle,
			_: unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char),
			_: *mut c_void,
			_: bool,
		) {
		}
		unsafe extern "C" fn set_color_metadata(_: EncoderHandle, _: *const ColorMetadata) -> ResultCode {
			SUCCESS
		}
		unsafe extern "C" fn encode_scaled_layers(
			_: EncoderHandle,
			_: *const GpuSyncOperation,
			_: *const GpuSyncOperation,
			_: *const ScaledEncodeInfo,
			_: *const OverlayLayer,
			_: u32,
			_: *const RateControl,
		) -> ResultCode {
			ERROR_NOT_IMPLEMENTED
		}
		Self {
			_library: libloading::os::unix::Library::this().into(),
			extended_color: false,
			create_device_by_compat,
			confirm_interop,
			get_global_priority,
			set_queue_type: calls.set_queue_type,
			report_performance,
			destroy_device: calls.destroy_device,
			create_encoder: calls.create_encoder,
			destroy_encoder: calls.destroy_encoder,
			set_color_metadata,
			create_image: calls.create_image,
			destroy_image: calls.destroy_image,
			get_image_view: calls.get_image_view,
			create_sync_object: calls.create_sync_object,
			get_sync_object_semaphore: calls.get_sync_object_semaphore,
			destroy_sync_object: calls.destroy_sync_object,
			encode_scaled: calls.encode_scaled,
			encode_scaled_layers,
			get_mapped_raw_bitstream: calls.get_mapped_raw_bitstream,
		}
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
/// the vendored library ([`SOURCE_PATCHES`](super::SOURCE_PATCHES), documented in `pyrowave.h`):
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

#[cfg(test)]
mod tests {
	use super::*;

	/// A portable install (`<prefix>/bin/pyroshine`, `<prefix>/lib/...`)
	/// started without its start script still loads its own library first.
	#[test]
	fn library_beside_the_executable_comes_first() {
		let prefix = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(prefix.path().join("bin")).unwrap();
		std::fs::create_dir_all(prefix.path().join("lib")).unwrap();
		let bundled = prefix.path().join("lib").join(LIBRARY_SONAME);
		std::fs::write(&bundled, b"").unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(None, Some(&executable)),
			vec![
				bundled,
				PathBuf::from(LIBRARY_SONAME),
				PathBuf::from("libpyrowave-shared.so")
			]
		);
	}

	#[test]
	fn missing_bundled_library_leaves_the_loader_search() {
		let prefix = tempfile::tempdir().unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(None, Some(&executable)),
			vec![PathBuf::from(LIBRARY_SONAME), PathBuf::from("libpyrowave-shared.so")]
		);
		assert_eq!(
			library_candidates(None, None),
			vec![PathBuf::from(LIBRARY_SONAME), PathBuf::from("libpyrowave-shared.so")]
		);
	}

	#[test]
	fn explicit_library_is_the_only_candidate() {
		let prefix = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(prefix.path().join("lib")).unwrap();
		std::fs::write(prefix.path().join("lib").join(LIBRARY_SONAME), b"").unwrap();
		let executable = prefix.path().join("bin").join("pyroshine");

		assert_eq!(
			library_candidates(Some("/custom/libpyrowave.so".into()), Some(&executable)),
			vec![PathBuf::from("/custom/libpyrowave.so")]
		);
	}

	/// ARCH-001: classification of the pinned C API's result codes. A source
	/// is released only when no read of it can be outstanding; device/API loss
	/// and unestablished completion are terminal, per-frame failures drop the
	/// frame.
	#[test]
	fn frame_failures_follow_the_pinned_completion_contract() {
		use crate::session::stream::video::pipeline::failure::{EncodeStage, Recovery, SourceAccess};
		const INVALID_ARGUMENT: ResultCode = -2;
		const OUT_OF_HOST_MEMORY: ResultCode = -3;
		const OUT_OF_DEVICE_MEMORY: ResultCode = -4;
		const UNSUPPORTED_EXTERNAL_HANDLE: ResultCode = -7;
		const FAILED_EXTERNAL_HANDLE: ResultCode = -8;
		for code in [
			INVALID_ARGUMENT,
			UNSUPPORTED_EXTERNAL_HANDLE,
			FAILED_EXTERNAL_HANDLE,
			OUT_OF_DEVICE_MEMORY,
			ERROR_GENERIC,
		] {
			let failure = frame_failure(EncodeStage::Import, code, SourceAccess::NotSubmitted, "import");
			assert_eq!(failure.recovery, Recovery::DropFrame, "import result {code}");
			assert!(failure.releases_source());
		}
		for stage in [EncodeStage::Import, EncodeStage::Submit, EncodeStage::Wait] {
			for code in [ERROR_NO_VULKAN, ERROR_NOT_IMPLEMENTED] {
				assert_eq!(
					frame_failure(stage, code, SourceAccess::NotSubmitted, "call").recovery,
					Recovery::Terminal
				);
			}
		}
		// A scaled encode that fails after queuing its scaler pass waits for it
		// before returning a per-frame error, so the source is released.
		for code in [INVALID_ARGUMENT, OUT_OF_HOST_MEMORY, OUT_OF_DEVICE_MEMORY] {
			let failure = frame_failure(EncodeStage::Submit, code, SourceAccess::NotSubmitted, "encode");
			assert_eq!(failure.recovery, Recovery::DropFrame, "encode result {code}");
			assert!(failure.releases_source(), "encode result {code}");
		}
		// ERROR_GENERIC from the encode or the first wait: queued reads of the
		// source may still run.
		for (stage, source) in [
			(EncodeStage::Submit, SourceAccess::NotSubmitted),
			(EncodeStage::Wait, SourceAccess::Completed),
		] {
			let failure = frame_failure(stage, ERROR_GENERIC, source, "wait");
			assert_eq!(failure.recovery, Recovery::Terminal, "{stage:?}");
			assert_eq!(failure.source, SourceAccess::Unknown, "{stage:?}");
			assert!(!failure.releases_source(), "{stage:?}");
		}
		// Packetize runs after the wait above succeeded.
		let failure = frame_failure(
			EncodeStage::Readback,
			ERROR_GENERIC,
			SourceAccess::Completed,
			"packetize",
		);
		assert_eq!(failure.recovery, Recovery::Terminal);
		assert!(failure.releases_source());
		assert_eq!(
			frame_failure(
				EncodeStage::Readback,
				INVALID_ARGUMENT,
				SourceAccess::Completed,
				"packetize"
			)
			.recovery,
			Recovery::DropFrame
		);
		assert!(check_frame(SUCCESS, EncodeStage::Submit, SourceAccess::NotSubmitted, "ok").is_ok());
	}
}
