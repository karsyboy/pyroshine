//! What becomes of a submitted frame's buffers when a driver call fails, with
//! a stand-in for CUDA and NVENC.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use super::library::Cuda;
use super::*;
use crate::session::stream::video::pipeline::backend::Packet;

/// A driver whose calls return the statuses set here. CUDA's context and
/// NVENC's session both point to it.
#[derive(Default)]
struct Driver {
	/// Result of making the CUDA context current on the readback thread.
	push: AtomicU32,
	encode: AtomicU32,
	lock: AtomicU32,
	unlock: AtomicU32,
	unmap: AtomicU32,
	/// Bytes the next locked bitstream holds.
	size: AtomicU32,
	unmapped: AtomicUsize,
	/// Objects freed: registrations, bitstreams, the session, CUDA memory.
	freed: AtomicUsize,
}

const FAILED: u32 = 30;
static PAYLOAD: [u8; 3] = [1, 2, 3];

/// # Safety
///
/// `pointer` came from [`fake`], which leaks the driver.
unsafe fn driver<T>(pointer: *const T) -> &'static Driver {
	// SAFETY: guaranteed by the caller.
	unsafe { &*pointer.cast::<Driver>() }
}

fn status(value: &AtomicU32) -> u32 {
	value.load(Ordering::SeqCst)
}

unsafe extern "C" fn ctx_push(context: CUcontext) -> CUresult {
	if std::thread::current().name() != Some("nvenc-readback") {
		return CUDA_SUCCESS;
	}
	// Late enough that a caller already waits for the slot.
	std::thread::sleep(Duration::from_millis(50));
	// SAFETY: the fake's context.
	status(unsafe { &driver(context).push }) as CUresult
}

unsafe extern "C" fn mem_free(pointer: CUdeviceptr) -> CUresult {
	// SAFETY: the fake's memory.
	unsafe { driver(pointer as *const c_void) }
		.freed
		.fetch_add(1, Ordering::SeqCst);
	CUDA_SUCCESS
}

unsafe extern "C" fn map(session: *mut c_void, params: *mut NV_ENC_MAP_INPUT_RESOURCE) -> NVENCSTATUS {
	// SAFETY: valid parameters from the encoder.
	unsafe { (*params).mappedResource = session };
	NV_ENC_SUCCESS
}

unsafe extern "C" fn unmap(session: *mut c_void, _: NV_ENC_INPUT_PTR) -> NVENCSTATUS {
	// SAFETY: the fake's session.
	let driver = unsafe { driver(session) };
	driver.unmapped.fetch_add(1, Ordering::SeqCst);
	status(&driver.unmap) as NVENCSTATUS
}

unsafe extern "C" fn encode(session: *mut c_void, _: *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS {
	// SAFETY: the fake's session.
	status(unsafe { &driver(session).encode }) as NVENCSTATUS
}

unsafe extern "C" fn lock(session: *mut c_void, params: *mut NV_ENC_LOCK_BITSTREAM) -> NVENCSTATUS {
	// SAFETY: the fake's session and valid parameters from the readback.
	unsafe {
		(*params).bitstreamBufferPtr = PAYLOAD.as_ptr().cast_mut().cast();
		(*params).bitstreamSizeInBytes = status(&driver(session).size);
		status(&driver(session).lock) as NVENCSTATUS
	}
}

unsafe extern "C" fn unlock(session: *mut c_void, _: NV_ENC_OUTPUT_PTR) -> NVENCSTATUS {
	// SAFETY: the fake's session.
	status(unsafe { &driver(session).unlock }) as NVENCSTATUS
}

unsafe extern "C" fn free(session: *mut c_void, _: *mut c_void) -> NVENCSTATUS {
	// SAFETY: the fake's session.
	unsafe { driver(session) }.freed.fetch_add(1, Ordering::SeqCst);
	NV_ENC_SUCCESS
}

unsafe extern "C" fn free_session(session: *mut c_void) -> NVENCSTATUS {
	// SAFETY: as above; the session has no second argument.
	unsafe { free(session, std::ptr::null_mut()) }
}

/// Session state on a leaked stand-in driver that encodes three-byte frames.
fn fake() -> (&'static Driver, Arc<Shared>) {
	let driver: &'static Driver = Box::leak(Box::default());
	driver.size.store(PAYLOAD.len() as u32, Ordering::SeqCst);
	let pointer = std::ptr::from_ref(driver).cast_mut();
	// SAFETY: plain-data structure; absent functions are never called.
	let mut api: NV_ENCODE_API_FUNCTION_LIST = unsafe { std::mem::zeroed() };
	api.nvEncMapInputResource = Some(map);
	api.nvEncUnmapInputResource = Some(unmap);
	api.nvEncEncodePicture = Some(encode);
	api.nvEncLockBitstream = Some(lock);
	api.nvEncUnlockBitstream = Some(unlock);
	api.nvEncUnregisterResource = Some(free);
	api.nvEncDestroyBitstreamBuffer = Some(free);
	api.nvEncDestroyEncoder = Some(free_session);
	let shared = Shared {
		api: Box::leak(Box::new(api)),
		session: pointer.cast(),
		cuda: CudaContext::fake(Box::leak(Box::new(Cuda::fake(ctx_push, mem_free))), pointer.cast()),
		lock: Mutex::new(()),
		busy: Mutex::new(vec![false; 2]),
		freed: Condvar::new(),
		lost: OnceLock::new(),
	};
	(driver, Arc::new(shared))
}

/// An encoder on the stand-in driver whose input buffers are real.
fn encoder(vulkan: &VideoContext) -> (&'static Driver, NvencEncoder) {
	let (driver, shared) = fake();
	let device = vulkan.device();
	let layout = Layout::aligned(ConvertFormat::Nv12, (64, 64), ROW_ALIGNMENT).unwrap();
	let object = shared.session;
	let slots = (0..2)
		.map(|_| {
			// SAFETY: fresh objects on a live device; the encoder owns them.
			unsafe {
				let info = vk::BufferCreateInfo::default()
					.size(layout.size)
					.usage(vk::BufferUsageFlags::TRANSFER_DST);
				let buffer = device.create_buffer(&info, None).unwrap();
				let requirements = device.get_buffer_memory_requirements(buffer);
				let memory_type = vulkan
					.find_memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
					.unwrap();
				let info = vk::MemoryAllocateInfo::default()
					.allocation_size(requirements.size)
					.memory_type_index(memory_type);
				let memory = device.allocate_memory(&info, None).unwrap();
				device.bind_buffer_memory(buffer, memory, 0).unwrap();
				Slot {
					buffer,
					memory,
					external: std::ptr::null_mut(),
					pointer: object as CUdeviceptr,
					registered: object,
					bitstream: object,
				}
			}
		})
		.collect();
	let (jobs, receiver) = std::sync::mpsc::channel();
	let thread = shared.clone();
	let readback = std::thread::Builder::new()
		.name("nvenc-readback".into())
		.spawn(move || readback(thread, receiver))
		.unwrap();
	let encoder = NvencEncoder {
		shared,
		vulkan: vulkan.clone(),
		slots,
		layout,
		extent: (64, 64),
		buffer_format: NV_ENC_BUFFER_FORMAT_NV12,
		// SAFETY: plain-data structures the stand-in never reads.
		config: Box::new(unsafe { std::mem::zeroed() }),
		// SAFETY: as above.
		init: Box::new(unsafe { std::mem::zeroed() }),
		codec: VideoCodec::Hevc,
		width: 64,
		height: 64,
		reference_invalidation: false,
		recovery: recovery::Recovery::default(),
		bitrate_ceiling: 1,
		pending_bitrate: 1,
		input_slots: 2,
		current: 0,
		submitted: 0,
		idr_pending: true,
		color: ColorState::new(ColorDescription::bt709()),
		jobs: Some(jobs),
		readback: Some(readback),
	};
	(driver, encoder)
}

fn submit(encoder: &mut NvencEncoder) -> Result<PacketFuture, EncodeError> {
	let target = encoder.input_target()?;
	encoder.encode(target)
}

fn finish(future: PacketFuture) -> Result<Packet, EncodeError> {
	let PacketFuture::Native(receiver) = future else {
		unreachable!("NVENC frames resolve through the readback thread")
	};
	receiver.blocking_recv().expect("every frame is answered")
}

type Call = fn(&Driver) -> &AtomicU32;

/// The calls that take a submitted frame's buffers back.
const CALLS: [(&str, Call); 4] = [
	("push", |d| &d.push),
	("lock", |d| &d.lock),
	("unlock", |d| &d.unlock),
	("unmap", |d| &d.unmap),
];

/// The readback alone, without a GPU: a slot is free again only once NVENC
/// gave its buffers back, and that is settled before the frame is answered.
#[test]
fn readback_frees_a_slot_only_when_nvenc_gave_it_back() {
	let read_back = |prepare: &dyn Fn(&Driver)| {
		let (driver, shared) = fake();
		prepare(driver);
		shared.busy.lock().unwrap()[1] = true;
		let (jobs, receiver) = std::sync::mpsc::channel();
		let (reply, answer) = tokio::sync::oneshot::channel();
		jobs.send(Job {
			slot: 1,
			mapped: shared.session,
			bitstream: shared.session,
			reply,
		})
		.unwrap();
		let thread = shared.clone();
		std::thread::Builder::new()
			.name("nvenc-readback".into())
			.spawn(move || readback(thread, receiver))
			.unwrap();
		let answer = answer.blocking_recv().expect("the frame is answered");
		let lost = shared.lost.get().cloned();
		// Ends the thread, after which the slot has its final state.
		drop(jobs);
		while Arc::strong_count(&shared) > 1 {
			std::thread::yield_now();
		}
		let busy = shared.busy.lock().unwrap()[1];
		(answer, lost, busy, driver.unmapped.load(Ordering::SeqCst))
	};
	for (call, fails) in CALLS {
		let (answer, lost, busy, unmapped) = read_back(&|driver| fails(driver).store(FAILED, Ordering::SeqCst));
		let error = answer.unwrap_err();
		assert!(error.device_lost() && busy, "{call}: {error}");
		assert_eq!(lost, Some(error.to_string()), "{call}");
		// NVENC allows it only after a successful lock.
		assert_eq!(unmapped, usize::from(matches!(call, "unlock" | "unmap")), "{call}");
	}
	let (answer, lost, busy, unmapped) = read_back(&|_| {});
	assert_eq!(answer.unwrap().data, PAYLOAD);
	assert_eq!((lost, busy, unmapped), (None, false, 1));
	// An empty frame fails, but its buffers are free.
	let (answer, lost, busy, unmapped) = read_back(&|driver| driver.size.store(0, Ordering::SeqCst));
	assert!(!answer.unwrap_err().device_lost());
	assert_eq!((lost, busy, unmapped), (None, false, 1));
}

/// Every way a submitted frame can fail to give its buffers back ends the
/// encoder at once, and it then frees nothing. Failures that leave the buffers
/// with the encoder keep it running.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core nvenc_keeps_buffers -- --ignored`
#[test]
#[ignore = "needs a GPU render node: MOONSHINE_TEST_GPU=1"]
fn nvenc_keeps_buffers_the_driver_did_not_give_back() {
	assert!(
		std::env::var_os("MOONSHINE_TEST_GPU").is_some(),
		"set MOONSHINE_TEST_GPU=1"
	);
	let path = std::env::var("MOONSHINE_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
	let vulkan = crate::gpu::capture_context(&std::fs::File::open(path).unwrap()).unwrap();
	let mut wrong = Vec::new();

	for (call, fails) in CALLS {
		let (driver, mut encoder) = encoder(&vulkan);
		finish(submit(&mut encoder).unwrap()).expect("the first frame works");
		fails(driver).store(FAILED, Ordering::SeqCst);
		let future = submit(&mut encoder).unwrap();
		let started = Instant::now();
		let flushed = encoder.flush();
		let waited = started.elapsed();
		let mut check = |ok: bool, what: &str| {
			if !ok {
				wrong.push(format!("{call}: {what}"));
			}
		};
		check(flushed.is_err_and(|e| e.device_lost()), "flush succeeded");
		check(waited < Duration::from_secs(2), "flush waited for the whole bound");
		check(
			finish(future).is_err_and(|e| e.device_lost()),
			"the frame did not end the stream",
		);
		// The other buffer is free, but the session is not usable any more.
		check(
			encoder.input_target().is_err_and(|e| e.device_lost()),
			"a buffer was handed out",
		);
		drop(encoder);
		check(driver.freed.load(Ordering::SeqCst) == 0, "objects were freed");
	}

	// Rejected, but its mapping cannot be undone either.
	let (driver, mut encoder) = self::encoder(&vulkan);
	driver.encode.store(FAILED, Ordering::SeqCst);
	driver.unmap.store(FAILED, Ordering::SeqCst);
	if !submit(&mut encoder).is_err_and(|e| e.device_lost()) || encoder.flush().is_ok() {
		wrong.push("encode and unmap: the encoder went on".into());
	}
	drop(encoder);
	if driver.freed.load(Ordering::SeqCst) != 0 {
		wrong.push("encode and unmap: objects were freed".into());
	}
	assert!(wrong.is_empty(), "{wrong:#?}");

	// Settled failures: a frame NVENC rejects, and an empty one.
	let (driver, mut encoder) = self::encoder(&vulkan);
	driver.encode.store(FAILED, Ordering::SeqCst);
	assert!(submit(&mut encoder).is_err_and(|e| !e.device_lost()));
	driver.encode.store(0, Ordering::SeqCst);
	driver.size.store(0, Ordering::SeqCst);
	assert!(finish(submit(&mut encoder).unwrap()).is_err_and(|e| !e.device_lost()));
	driver.size.store(3, Ordering::SeqCst);
	for _ in 0..5 {
		assert_eq!(finish(submit(&mut encoder).unwrap()).unwrap().data, PAYLOAD);
	}
	encoder.flush().unwrap();
	assert_eq!(driver.unmapped.load(Ordering::SeqCst), 7);
	drop(encoder);
	assert_eq!(
		driver.freed.load(Ordering::SeqCst),
		7,
		"three objects of each buffer, and the session"
	);
}
