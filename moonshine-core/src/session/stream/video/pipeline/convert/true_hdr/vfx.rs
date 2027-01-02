//! Runtime-loaded Maxine VFX 1.3.1 ABI and a retained effect per CUDA device.

use std::{
	collections::HashMap,
	ffi::{c_char, c_int, c_void},
	path::Path,
	ptr,
	sync::{LazyLock, Mutex, OnceLock},
	time::{Duration, Instant},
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
use crate::true_hdr_runtime::{self, CORE_LIBRARY, PinnedFile};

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
		if !true_hdr_runtime::is_supported_here() {
			return Err("TrueHDR requires the Linux x86-64 VFX ABI".into());
		}
		match true_hdr_runtime::find().ok_or("NVIDIA's TrueHDR runtime is not installed")?? {
			true_hdr_runtime::Library::Administrator(path) => {
				// SAFETY: this is an explicitly configured NVIDIA runtime.
				let library = unsafe { Library::new(path) }.map_err(|error| error.to_string())?;
				Self::of(vec![library], 0)
			},
			true_hdr_runtime::Library::Downloaded(runtime) => {
				runtime.load(|folder| Self::open_all(folder, &runtime.pin.libraries))
			},
		}
	}

	/// Load NVIDIA's libraries from the downloaded runtime. VFX and its plugins find what they
	/// need by SONAME, so each library is loaded after those that it names, for the whole
	/// process. No search path is involved.
	fn open_all(folder: &Path, files: &[PinnedFile]) -> Result<Self, String> {
		let core = files
			.iter()
			.position(|file| file.path == CORE_LIBRARY)
			.ok_or("The TrueHDR runtime has no VFX library")?;
		let libraries = files
			.iter()
			.map(|file| {
				// SAFETY: the files are those of the pinned NVIDIA release, which `Runtime::load` checked.
				unsafe { Library::open(Some(folder.join(&file.path)), RTLD_NOW | RTLD_GLOBAL) }
					.map_err(|error| format!("Cannot load {}: {error}", file.path))
			})
			.collect::<Result<_, _>>()?;
		Self::of(libraries, core)
	}

	/// The API of `libraries[core]`.
	fn of(libraries: Vec<Library>, core: usize) -> Result<Self, String> {
		let library = &libraries[core];
		// SAFETY: the version query precedes use of any SDK structure. Symbols remain mapped in Api.
		unsafe {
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
		// Only a loaded library is remembered: a missing one may be installed.
		static API: OnceLock<Api> = OnceLock::new();
		// First, because the runtime needs the driver's CUDA library, which this finds.
		let cuda = CudaContext::for_vulkan(context)?;
		let api = match API.get() {
			Some(api) => api,
			None => {
				let api = Api::load()?;
				API.get_or_init(|| api)
			},
		};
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

/// How long a GPU whose effect could not be loaded is left alone. A later
/// stream tries again, because memory was short or the runtime is complete now.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// The effect of each GPU, by its UUID. One that loaded stays for the process:
/// VFX 1.3.1 leaks three eventfds on every Load/Destroy cycle, even at idle. A
/// lease is returned after normal epoch teardown.
struct Pool<E>(HashMap<[u8; 16], Slot<E>>);

enum Slot<E> {
	Idle(E),
	/// Lent out, or never returned because CUDA may still use its memory.
	Taken,
	Failed {
		at: Instant,
		error: String,
	},
}

impl<E> Pool<E> {
	/// The GPU's loaded effect, or `None` for the caller to load it and report
	/// with [`Self::failed`] when that does not work.
	fn take(&mut self, uuid: [u8; 16], now: Instant) -> Result<Option<E>, String> {
		use std::collections::hash_map::Entry;
		match self.0.entry(uuid) {
			Entry::Vacant(entry) => {
				entry.insert(Slot::Taken);
				Ok(None)
			},
			Entry::Occupied(mut entry) => {
				if let Slot::Failed { at, error } = entry.get()
					&& now.saturating_duration_since(*at) < RETRY_AFTER
				{
					return Err(error.clone());
				}
				match entry.insert(Slot::Taken) {
					Slot::Idle(effect) => Ok(Some(effect)),
					Slot::Failed { .. } => Ok(None),
					Slot::Taken => Err("TrueHDR GPU is busy or retired".into()),
				}
			},
		}
	}

	fn put(&mut self, uuid: [u8; 16], effect: E) {
		self.0.insert(uuid, Slot::Idle(effect));
	}

	fn failed(&mut self, uuid: [u8; 16], now: Instant, error: String) {
		self.0.insert(uuid, Slot::Failed { at: now, error });
	}

	/// Nothing was set up, so the next stream may try at once.
	fn forget(&mut self, uuid: [u8; 16]) {
		self.0.remove(&uuid);
	}
}

static EFFECTS: LazyLock<Mutex<Pool<Box<Effect>>>> = LazyLock::new(|| Mutex::new(Pool(HashMap::new())));

pub(super) struct Lease {
	uuid: [u8; 16],
	pub(super) effect: Option<Box<Effect>>,
}

impl Lease {
	pub(super) fn acquire(context: &VideoContext) -> Result<Self, String> {
		let uuid = crate::gpu::device_uuid(context);
		let cached = EFFECTS.lock().unwrap().take(uuid, Instant::now())?;
		let effect = match cached {
			Some(effect) => effect,
			None => Box::new(Effect::new(context).inspect_err(|error| {
				let mut effects = EFFECTS.lock().unwrap();
				if matches!(true_hdr_runtime::find(), Some(Ok(_))) {
					effects.failed(uuid, Instant::now(), error.clone());
				} else {
					// The runtime is missing or damaged, and can be downloaded at any time.
					effects.forget(uuid);
				}
			})?),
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
			EFFECTS.lock().unwrap().put(self.uuid, effect);
		}
	}
}

/// A stand-in for the runtime and CUDA, to fail on a GPU that has neither.
#[cfg(test)]
pub(in crate::session::stream::video::pipeline) mod fake {
	use super::*;
	use crate::session::stream::video::pipeline::nvenc::{library::Cuda, sys::*};
	use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

	/// What `NvVFX_Run` and `cuStreamQuery` return.
	pub(crate) static RUN: AtomicI32 = AtomicI32::new(0);
	pub(crate) static QUERY: AtomicU32 = AtomicU32::new(CUDA_SUCCESS);
	pub(crate) static RUNS: AtomicU32 = AtomicU32::new(0);

	/// Make this the loaded effect of `context`'s GPU.
	pub(crate) fn install(context: &VideoContext) {
		unsafe extern "C" fn create(_: *const c_char, _: *mut Handle) -> Status {
			0
		}
		unsafe extern "C" fn on_handle(_: Handle) {}
		unsafe extern "C" fn load(_: Handle) -> Status {
			0
		}
		unsafe extern "C" fn run(_: Handle, _: c_int) -> Status {
			RUNS.fetch_add(1, Ordering::SeqCst);
			RUN.load(Ordering::SeqCst)
		}
		unsafe extern "C" fn stream(_: Handle, _: *const c_char, _: CUstream) -> Status {
			0
		}
		unsafe extern "C" fn set_u32(_: Handle, _: *const c_char, _: u32) -> Status {
			0
		}
		unsafe extern "C" fn init_image(
			_: *mut Image,
			_: u32,
			_: u32,
			_: i32,
			_: *mut c_void,
			_: c_int,
			_: c_int,
			_: u32,
			_: u32,
		) -> Status {
			0
		}
		unsafe extern "C" fn set_image(_: Handle, _: *const c_char, _: *mut Image) -> Status {
			0
		}
		unsafe extern "C" fn push(_: CUcontext) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn mem_free(_: CUdeviceptr) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn create_stream(_: *mut CUstream, _: u32) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn destroy_stream(_: CUstream) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn query_stream(_: CUstream) -> CUresult {
			QUERY.load(Ordering::SeqCst) as CUresult
		}
		unsafe extern "C" fn import_semaphore(
			_: *mut CUexternalSemaphore,
			_: *const CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC,
		) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn destroy_semaphore(_: CUexternalSemaphore) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn wait_semaphore(
			_: *const CUexternalSemaphore,
			_: *const CUDA_EXTERNAL_SEMAPHORE_WAIT_PARAMS,
			_: u32,
			_: CUstream,
		) -> CUresult {
			CUDA_SUCCESS
		}
		unsafe extern "C" fn signal_semaphore(
			_: *const CUexternalSemaphore,
			_: *const CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS,
			_: u32,
			_: CUstream,
		) -> CUresult {
			CUDA_SUCCESS
		}
		let effect = Effect {
			api: Box::leak(Box::new(Api {
				_libraries: vec![Library::this()],
				create,
				destroy: on_handle,
				load,
				run,
				stream,
				set_u32,
				init_image,
				set_image,
			})),
			cuda: CudaContext::fake(Box::leak(Box::new(Cuda::fake(push, mem_free))), ptr::null_mut()),
			interop: CudaInterop {
				create_stream,
				destroy_stream,
				query_stream,
				import_semaphore,
				destroy_semaphore,
				wait_semaphore,
				signal_semaphore,
			},
			stream: ptr::null_mut(),
			handle: ptr::null_mut(),
			parameters: None,
		};
		EFFECTS
			.lock()
			.unwrap()
			.put(crate::gpu::device_uuid(context), Box::new(effect));
	}

	/// Whether the GPU's effect was given back for the next stream.
	pub(crate) fn returned(context: &VideoContext) -> bool {
		Lease::acquire(context).is_ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_failed_setup_is_tried_again_later() {
		let (gpu, other) = ([1; 16], [2; 16]);
		let start = Instant::now();
		let mut pool = Pool(HashMap::new());
		assert_eq!(pool.take(gpu, start), Ok(None), "nothing is loaded yet");
		pool.failed(gpu, start, "out of memory".into());
		let soon = start + RETRY_AFTER / 2;
		assert_eq!(pool.take(gpu, soon), Err("out of memory".into()));
		assert_eq!(pool.take(other, soon), Ok(None), "another GPU is not affected");
		let later = start + RETRY_AFTER;
		assert_eq!(pool.take(gpu, later), Ok(None), "a later stream loads it again");
		pool.put(gpu, "effect");
		assert_eq!(pool.take(gpu, later), Ok(Some("effect")));
		// One that is never returned stays out of use.
		assert!(pool.take(gpu, later + 100 * RETRY_AFTER).is_err());

		assert_eq!(pool.take(other, soon), Err("TrueHDR GPU is busy or retired".into()));
		pool.forget(other);
		assert_eq!(pool.take(other, soon), Ok(None), "nothing was there to fail");
	}
}
