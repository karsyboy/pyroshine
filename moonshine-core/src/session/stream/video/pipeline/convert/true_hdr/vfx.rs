//! Runtime-loaded Maxine VFX 1.3.1 ABI and a retained effect per CUDA device.

use std::{
	collections::HashMap,
	ffi::{c_char, c_int, c_void},
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	ptr,
	sync::{Mutex, OnceLock},
};

use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
use pixelforge::VideoContext;

use crate::session::{
	auto_hdr::AutoHdrParameters,
	stream::video::pipeline::nvenc::{
		library::{CudaContext, CudaInterop},
		sys::{CUdeviceptr, CUstream},
	},
};

type Handle = *mut c_void;
type Status = c_int;

/// The Linux x86-64 SDK's NvCVImage. Only the SDK initializes and reads it.
#[repr(C, align(8))]
struct Image([u8; 64]);

/// Kept at stable addresses while the effect uses these descriptors. VFX
/// 1.3.1 produced black output when the descriptor address was reused between
/// SetImage calls, despite the header documenting a shallow copy.
pub(super) struct Images {
	_images: Box<[Image; 2]>,
}

type InitImage = unsafe extern "C" fn(*mut Image, u32, u32, i32, *mut c_void, c_int, c_int, u32, u32) -> Status;

const CORE_LIBRARY: &str = "nvvfx/libs/libVideoFX.so";
const LIBRARIES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../dist/truehdr-libraries.txt"));

struct Api {
	_libraries: Vec<Library>,
	create: unsafe extern "C" fn(*const c_char, *mut Handle) -> Status,
	destroy: unsafe extern "C" fn(Handle),
	load: unsafe extern "C" fn(Handle) -> Status,
	run: unsafe extern "C" fn(Handle, c_int) -> Status,
	stream: unsafe extern "C" fn(Handle, *const c_char, CUstream) -> Status,
	set_u32: unsafe extern "C" fn(Handle, *const c_char, u32) -> Status,
	init_image: InitImage,
	set_image: unsafe extern "C" fn(Handle, *const c_char, *mut Image) -> Status,
}

impl Api {
	fn load() -> Result<Self, String> {
		let root = runtime_root().ok_or("The bundled TrueHDR runtime is missing")?;
		validate_runtime(root, has_home())?;
		let mut core = None;
		let mut libraries = Vec::new();
		// SAFETY: this layout is installed with the executable from the pinned
		// wheel. VFX and its plugins resolve dependencies by SONAME, so expose
		// the bundled dependencies in load order and keep them mapped with Api.
		unsafe {
			for name in LIBRARIES.lines() {
				let library = Library::open(Some(root.join(name)), RTLD_NOW | RTLD_GLOBAL)
					.map_err(|error| format!("Cannot load bundled TrueHDR library {name}: {error}"))?;
				if name == CORE_LIBRARY {
					core = Some(libraries.len());
				}
				libraries.push(library);
			}
			let library = &libraries[core.ok_or("The bundled TrueHDR manifest is missing VFX Core")?];
			let version = *library
				.get::<unsafe extern "C" fn(*mut u32) -> Status>(b"NvVFX_GetVersion\0")
				.map_err(|error| error.to_string())?;
			let mut value = 0;
			check(version(&mut value), "NvVFX_GetVersion")?;
			if value != 0x0103_0100 {
				return Err(format!("TrueHDR needs VFX 1.3.1.0, runtime version is {value:#010x}"));
			}
			macro_rules! symbol {
				($name:literal) => {
					*library
						.get(concat!($name, "\0").as_bytes())
						.map_err(|error| error.to_string())?
				};
			}
			Ok(Self {
				create: symbol!("NvVFX_CreateEffect"),
				destroy: symbol!("NvVFX_DestroyEffect"),
				load: symbol!("NvVFX_Load"),
				run: symbol!("NvVFX_Run"),
				stream: symbol!("NvVFX_SetCudaStream"),
				set_u32: symbol!("NvVFX_SetU32"),
				init_image: symbol!("NvCVImage_Init"),
				set_image: symbol!("NvVFX_SetImage"),
				_libraries: libraries,
			})
		}
	}
}

pub(in crate::session::stream::video::pipeline::convert) fn runtime_root() -> Option<&'static Path> {
	static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
	ROOT.get_or_init(|| {
		if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
			return None;
		}
		bundled_runtime(std::env::current_exe().ok()?.parent()?)
	})
	.as_deref()
}

fn bundled_runtime(bin: &Path) -> Option<PathBuf> {
	#[cfg(test)]
	let bin = cargo_profile_dir(bin).unwrap_or(bin);
	[bin.join("../lib/pyroshine/truehdr"), bin.join("truehdr")]
		.into_iter()
		.find(|path| path.is_dir())
}

#[cfg(test)]
fn cargo_profile_dir(test_bin_dir: &Path) -> Option<&Path> {
	if test_bin_dir.ends_with("deps") {
		return test_bin_dir.parent();
	}
	// Cargo also puts executables in profile/build/package/hash/out.
	let build = test_bin_dir.ancestors().nth(3)?;
	if test_bin_dir.ends_with("out") && build.ends_with("build") {
		return build.parent();
	}
	None
}

pub(in crate::session::stream::video::pipeline::convert) fn runtime_environment() -> Option<Result<(), String>> {
	runtime_root().map(|root| validate_runtime(root, has_home()))
}

fn has_home() -> bool {
	std::env::var_os("HOME").is_some_and(|home| !home.is_empty())
}

fn validate_runtime(root: &Path, has_home: bool) -> Result<(), String> {
	if !has_home {
		// This SDK aborts instead of returning an error when HOME is absent.
		return Err("TrueHDR requires HOME for the server account".into());
	}
	for name in LIBRARIES.lines() {
		let file = std::fs::OpenOptions::new()
			.read(true)
			.custom_flags(libc::O_NONBLOCK)
			.open(root.join(name))
			.map_err(|error| format!("Bundled TrueHDR library {name} is unreadable: {error}"))?;
		if !file.metadata().map_err(|error| error.to_string())?.is_file() {
			return Err(format!("Bundled TrueHDR library {name} must be a regular file"));
		}
	}
	Ok(())
}

fn check(status: Status, operation: &str) -> Result<(), String> {
	if status == 0 {
		Ok(())
	} else {
		Err(format!("{operation} returned VFX status {status}"))
	}
}

pub(super) struct Effect {
	api: &'static Api,
	pub(super) cuda: CudaContext,
	pub(super) interop: CudaInterop,
	pub(super) stream: CUstream,
	handle: Handle,
	parameters: Option<AutoHdrParameters>,
}

// SAFETY: an effect has exclusive ownership while checked out. Every CUDA and
// VFX call makes the retained CUDA context current on the calling thread.
unsafe impl Send for Effect {}

impl Effect {
	fn new(context: &VideoContext) -> Result<Self, String> {
		static API: OnceLock<Result<Api, String>> = OnceLock::new();
		let api = API.get_or_init(Api::load).as_ref().map_err(Clone::clone)?;
		let cuda = CudaContext::for_vulkan(context)?;
		let interop = cuda.cuda.interop()?;
		let mut effect = Self {
			api,
			cuda,
			interop,
			stream: ptr::null_mut(),
			handle: ptr::null_mut(),
			parameters: None,
		};
		let _current = effect.cuda.push().map_err(|error| error.to_string())?;
		// SAFETY: the retained context is current, and every owned handle is
		// stored before the next SDK call so a partial setup is destroyed.
		unsafe {
			effect
				.cuda
				.cuda
				.check((effect.interop.create_stream)(&mut effect.stream, 0), "cuStreamCreate")?;
			check(
				(api.create)(c"TrueHDR".as_ptr(), &mut effect.handle),
				"NvVFX_CreateEffect",
			)?;
			check(
				(api.stream)(effect.handle, c"CudaStream".as_ptr(), effect.stream),
				"NvVFX_SetCudaStream",
			)?;
			check((api.load)(effect.handle), "NvVFX_Load")?;
		}
		drop(_current);
		Ok(effect)
	}

	pub(super) fn configure(&mut self, parameters: AutoHdrParameters) -> Result<(), String> {
		if self.parameters == Some(parameters) {
			return Ok(());
		}
		let _current = self.cuda.push().map_err(|error| error.to_string())?;
		for (name, value) in [
			(c"Luminance", parameters.peak_nits),
			(c"Contrast", parameters.contrast_percent),
			(c"Saturation", parameters.saturation_percent),
		] {
			// SAFETY: the exclusive effect is idle and the CUDA context current.
			unsafe {
				check(
					(self.api.set_u32)(self.handle, name.as_ptr(), u32::from(value)),
					name.to_str().unwrap(),
				)?
			};
		}
		self.parameters = Some(parameters);
		Ok(())
	}

	/// # Safety
	///
	/// Both ranges have this extent and pitch and outlive all inference work.
	pub(super) unsafe fn bind_images(
		&self,
		input: CUdeviceptr,
		output: CUdeviceptr,
		(width, height): (u32, u32),
		pitch: i32,
	) -> Result<Images, String> {
		let mut images = Box::new([Image([0; 64]), Image([0; 64])]);
		for (image, (name, pointer, format, component)) in images.iter_mut().zip([
			(c"SrcImage0", input, 6, 1),    // NVCV_RGBA, NVCV_U8
			(c"DstImage0", output, 13, 11), // NVCV_RGB10A2, NVCV_P32
		]) {
			// SAFETY: current context and image allocations are guaranteed by
			// the caller. SetImage copies the descriptor without owning pixels.
			unsafe {
				check(
					(self.api.init_image)(
						image,
						width,
						height,
						pitch,
						pointer as *mut c_void,
						format,
						component,
						0,
						1,
					),
					"NvCVImage_Init",
				)?;
				check(
					(self.api.set_image)(self.handle, name.as_ptr(), image),
					"NvVFX_SetImage",
				)?;
			}
		}
		Ok(Images { _images: images })
	}

	/// # Safety
	///
	/// The descriptors and CUDA allocations live through the completion signal,
	/// and the effect's context is current.
	pub(super) unsafe fn run(&self) -> Result<(), String> {
		// SAFETY: guaranteed by the caller.
		unsafe { check((self.api.run)(self.handle, 1), "NvVFX_Run") }
	}
}

impl Drop for Effect {
	fn drop(&mut self) {
		let Ok(_current) = self.cuda.push() else { return };
		// SAFETY: effects are only dropped before frame submission or after
		// completion. A failed in-flight conversion retires and retains its slot.
		unsafe {
			if !self.handle.is_null() {
				(self.api.destroy)(self.handle);
			}
			if !self.stream.is_null() {
				(self.interop.destroy_stream)(self.stream);
			}
		}
	}
}

/// Load at most once per GPU and process. VFX 1.3.1 leaks three eventfds on
/// every Load/Destroy cycle, even at idle. A lease is returned after normal
/// epoch teardown. An abandoned slot leaves the GPU entry disabled.
type Pool = HashMap<[u8; 16], Option<Box<Effect>>>;
static EFFECTS: Mutex<Option<Pool>> = Mutex::new(None);

pub(super) struct Lease {
	uuid: [u8; 16],
	pub(super) effect: Option<Box<Effect>>,
}

impl Lease {
	pub(super) fn acquire(context: &VideoContext) -> Result<Self, String> {
		let uuid = crate::gpu::device_uuid(context);
		use std::collections::hash_map::Entry;
		let cached = {
			let mut effects = EFFECTS.lock().unwrap();
			match effects.get_or_insert_with(HashMap::new).entry(uuid) {
				Entry::Occupied(mut entry) => Some(entry.get_mut().take().ok_or("TrueHDR GPU is busy or retired")?),
				Entry::Vacant(entry) => {
					entry.insert(None);
					None
				},
			}
		};
		let effect = match cached {
			Some(effect) => effect,
			None => Box::new(Effect::new(context)?),
		};
		Ok(Self {
			uuid,
			effect: Some(effect),
		})
	}
}

impl Drop for Lease {
	fn drop(&mut self) {
		if let Some(effect) = self.effect.take() {
			EFFECTS
				.lock()
				.unwrap()
				.as_mut()
				.unwrap()
				.insert(self.uuid, Some(effect));
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn true_hdr_uses_the_package_or_cargo_layout() {
		let root = tempfile::tempdir().unwrap();
		let bin = root.path().join("bin");
		std::fs::create_dir(&bin).unwrap();
		assert_eq!(bundled_runtime(&bin), None);

		let cargo = bin.join("truehdr");
		std::fs::create_dir(&cargo).unwrap();
		assert_eq!(bundled_runtime(&bin), Some(cargo.clone()));
		assert_eq!(bundled_runtime(&bin.join("deps")), Some(cargo.clone()));
		assert_eq!(
			bundled_runtime(&bin.join("build/moonshine-core/hash/out")),
			Some(cargo.clone())
		);
		assert!(validate_runtime(&cargo, false).unwrap_err().contains("HOME"));
		assert!(validate_runtime(&cargo, true).unwrap_err().contains("unreadable"));

		let package = bin.join("../lib/pyroshine/truehdr");
		std::fs::create_dir_all(&package).unwrap();
		assert_eq!(bundled_runtime(&bin), Some(package));
	}
}
