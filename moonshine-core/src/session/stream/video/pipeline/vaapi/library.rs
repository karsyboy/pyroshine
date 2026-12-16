//! libva, loaded at run time, and a display opened on a render node.

use super::sys::*;
use crate::session::stream::video::pipeline::backend::EncodeError;
use libloading::Library;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::OnceLock;

use super::{log_error, log_info};

pub(super) type GetDisplayDrm = unsafe extern "C" fn(c_int) -> VADisplay;

pub(super) type Initialize = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus;

pub(super) type Terminate = unsafe extern "C" fn(VADisplay) -> VAStatus;

pub(super) type ErrorStr = unsafe extern "C" fn(VAStatus) -> *const c_char;

pub(super) type QueryVendorString = unsafe extern "C" fn(VADisplay) -> *const c_char;

pub(super) type MaxNum = unsafe extern "C" fn(VADisplay) -> c_int;

pub(super) type QueryConfigEntrypoints =
	unsafe extern "C" fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut c_int) -> VAStatus;

pub(super) type GetConfigAttributes =
	unsafe extern "C" fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int) -> VAStatus;

pub(super) type CreateConfig =
	unsafe extern "C" fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int, *mut VAConfigID) -> VAStatus;

pub(super) type DestroyConfig = unsafe extern "C" fn(VADisplay, VAConfigID) -> VAStatus;

pub(super) type CreateSurfaces = unsafe extern "C" fn(
	VADisplay,
	c_uint,
	c_uint,
	c_uint,
	*mut VASurfaceID,
	c_uint,
	*mut VASurfaceAttrib,
	c_uint,
) -> VAStatus;

pub(super) type DestroySurfaces = unsafe extern "C" fn(VADisplay, *mut VASurfaceID, c_int) -> VAStatus;

pub(super) type CreateContext = unsafe extern "C" fn(
	VADisplay,
	VAConfigID,
	c_int,
	c_int,
	c_int,
	*mut VASurfaceID,
	c_int,
	*mut VAContextID,
) -> VAStatus;

pub(super) type DestroyContext = unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus;

pub(super) type CreateBuffer = unsafe extern "C" fn(
	VADisplay,
	VAContextID,
	VABufferType,
	c_uint,
	c_uint,
	*mut c_void,
	*mut VABufferID,
) -> VAStatus;

pub(super) type DestroyBuffer = unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus;

pub(super) type MapBuffer = unsafe extern "C" fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus;

pub(super) type UnmapBuffer = unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus;

pub(super) type BeginPicture = unsafe extern "C" fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus;

pub(super) type RenderPicture = unsafe extern "C" fn(VADisplay, VAContextID, *mut VABufferID, c_int) -> VAStatus;

pub(super) type EndPicture = unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus;

pub(super) type SyncSurface = unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus;

pub(super) type SyncBuffer = unsafe extern "C" fn(VADisplay, VABufferID, u64) -> VAStatus;

pub(super) type ExportSurfaceHandle = unsafe extern "C" fn(VADisplay, VASurfaceID, u32, u32, *mut c_void) -> VAStatus;

pub(super) type SetCallback = unsafe extern "C" fn(VADisplay, VAMessageCallback, *mut c_void) -> VAMessageCallback;

/// libva entry points (VA-API 1.x, whose ABI is stable).
pub(crate) struct Va {
	// Must outlive every copied symbol pointer below.
	pub(super) _va: Library,
	pub(super) _drm: Library,
	pub(super) get_display_drm: GetDisplayDrm,
	pub(super) initialize: Initialize,
	pub(super) terminate: Terminate,
	pub(super) error_str: ErrorStr,
	pub(super) query_vendor_string: QueryVendorString,
	pub(super) max_num_entrypoints: MaxNum,
	pub(super) query_config_entrypoints: QueryConfigEntrypoints,
	pub(super) get_config_attributes: GetConfigAttributes,
	pub(super) create_config: CreateConfig,
	pub(super) destroy_config: DestroyConfig,
	pub(super) create_surfaces: CreateSurfaces,
	pub(super) destroy_surfaces: DestroySurfaces,
	pub(super) create_context: CreateContext,
	pub(super) destroy_context: DestroyContext,
	pub(super) create_buffer: CreateBuffer,
	pub(super) destroy_buffer: DestroyBuffer,
	pub(super) map_buffer: MapBuffer,
	pub(super) unmap_buffer: UnmapBuffer,
	pub(super) begin_picture: BeginPicture,
	pub(super) render_picture: RenderPicture,
	pub(super) end_picture: EndPicture,
	pub(super) sync_surface: SyncSurface,
	/// libva 2.9 or newer; otherwise the input surface is synced.
	pub(super) sync_buffer: Option<SyncBuffer>,
	pub(super) export_surface_handle: ExportSurfaceHandle,
	pub(super) set_error_callback: SetCallback,
	pub(super) set_info_callback: SetCallback,
}

pub(super) fn load() -> Result<Va, String> {
	// SAFETY: fixed system library names; every symbol's type mirrors va.h
	// and va_drm.h of VA-API 1.x.
	unsafe {
		let va = Library::new("libva.so.2").map_err(|e| format!("libva.so.2: {e}"))?;
		let drm = Library::new("libva-drm.so.2").map_err(|e| format!("libva-drm.so.2: {e}"))?;
		macro_rules! symbol {
			($library:expr, $name:literal) => {
				*$library
					.get(concat!($name, "\0").as_bytes())
					.map_err(|e| format!("libva is missing {}: {e}", $name))?
			};
		}
		Ok(Va {
			get_display_drm: symbol!(drm, "vaGetDisplayDRM"),
			initialize: symbol!(va, "vaInitialize"),
			terminate: symbol!(va, "vaTerminate"),
			error_str: symbol!(va, "vaErrorStr"),
			query_vendor_string: symbol!(va, "vaQueryVendorString"),
			max_num_entrypoints: symbol!(va, "vaMaxNumEntrypoints"),
			query_config_entrypoints: symbol!(va, "vaQueryConfigEntrypoints"),
			get_config_attributes: symbol!(va, "vaGetConfigAttributes"),
			create_config: symbol!(va, "vaCreateConfig"),
			destroy_config: symbol!(va, "vaDestroyConfig"),
			create_surfaces: symbol!(va, "vaCreateSurfaces"),
			destroy_surfaces: symbol!(va, "vaDestroySurfaces"),
			create_context: symbol!(va, "vaCreateContext"),
			destroy_context: symbol!(va, "vaDestroyContext"),
			create_buffer: symbol!(va, "vaCreateBuffer"),
			destroy_buffer: symbol!(va, "vaDestroyBuffer"),
			map_buffer: symbol!(va, "vaMapBuffer"),
			unmap_buffer: symbol!(va, "vaUnmapBuffer"),
			begin_picture: symbol!(va, "vaBeginPicture"),
			render_picture: symbol!(va, "vaRenderPicture"),
			end_picture: symbol!(va, "vaEndPicture"),
			sync_surface: symbol!(va, "vaSyncSurface"),
			sync_buffer: va.get(b"vaSyncBuffer\0").ok().map(|symbol| *symbol),
			export_surface_handle: symbol!(va, "vaExportSurfaceHandle"),
			set_error_callback: symbol!(va, "vaSetErrorCallback"),
			set_info_callback: symbol!(va, "vaSetInfoCallback"),
			_va: va,
			_drm: drm,
		})
	}
}

/// The process-wide libva, loaded on first use.
pub(super) fn library() -> Result<&'static Va, String> {
	static VA: OnceLock<Result<Va, String>> = OnceLock::new();
	VA.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// An initialized VA display on one render node.
///
/// VA-API calls on one display are thread-safe in the drivers this backend
/// supports (iHD, radeonsi); submissions and buffer mapping are additionally
/// serialized by [`Shared::lock`](super::readback::Shared::lock).
pub(super) struct Display {
	pub(super) va: &'static Va,
	pub(super) raw: VADisplay,
	// Keeps the render node open for the display's lifetime.
	pub(super) _node: std::fs::File,
	pub(super) vendor: String,
}

// SAFETY: see the type documentation; the raw handle is only used through
// libva, which owns the display state.
unsafe impl Send for Display {}

unsafe impl Sync for Display {}

impl Display {
	pub(super) fn open(node: &Path) -> Result<Self, String> {
		let va = library()?;
		let file = std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(node)
			.map_err(|e| format!("cannot open {}: {e}", node.display()))?;
		// SAFETY: the descriptor stays open in `_node` while the display lives.
		let raw = unsafe { (va.get_display_drm)(file.as_raw_fd()) };
		if raw.is_null() {
			return Err(format!("libva has no DRM display for {}", node.display()));
		}
		// SAFETY: valid display; the callbacks only log the message.
		unsafe {
			(va.set_error_callback)(raw, Some(log_error), std::ptr::null_mut());
			(va.set_info_callback)(raw, Some(log_info), std::ptr::null_mut());
		}
		let (mut major, mut minor) = (0, 0);
		// SAFETY: valid display and output pointers.
		let status = unsafe { (va.initialize)(raw, &mut major, &mut minor) };
		if status as u32 != VA_STATUS_SUCCESS {
			// SAFETY: a display that failed to initialize is still terminated.
			unsafe { (va.terminate)(raw) };
			return Err(format!(
				"no VA-API driver for {}: {}",
				node.display(),
				error_string(va, status)
			));
		}
		// SAFETY: initialized display; libva returns a static string.
		let vendor = unsafe { CStr::from_ptr((va.query_vendor_string)(raw)) }
			.to_string_lossy()
			.into_owned();
		Ok(Self {
			va,
			raw,
			_node: file,
			vendor,
		})
	}

	pub(super) fn check(&self, status: VAStatus, what: &str) -> Result<(), EncodeError> {
		if status as u32 == VA_STATUS_SUCCESS {
			Ok(())
		} else {
			Err(EncodeError::native(format!(
				"VA-API {what}: {}",
				error_string(self.va, status)
			)))
		}
	}
}

impl Drop for Display {
	fn drop(&mut self) {
		// SAFETY: every config, context, surface and buffer was destroyed first.
		unsafe { (self.va.terminate)(self.raw) };
	}
}

fn error_string(va: &Va, status: VAStatus) -> String {
	// SAFETY: vaErrorStr returns a static string for any status.
	let text = unsafe { CStr::from_ptr((va.error_str)(status)) }.to_string_lossy();
	format!("{text} ({status})")
}
