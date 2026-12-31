//! The order of one encode's calls, against a stand-in for the C library.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ash::vk::{self, Handle};
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};

use super::codec::Codec;
use super::device::{Device, Queues};
use super::encode::BudgetWatch;
use super::ffi::*;
use super::mapped::RawBitstreamPacket;
use super::{BitDepth, ChromaFormat, NegotiatedVideoFormat, PyroWaveEncoder};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::stream::video::format::{ColorRange, VideoCodec};
use crate::session::stream::video::pipeline::failure::{Recovery, SourceAccess};

const BOUND: Duration = Duration::from_millis(20);
const SEMAPHORE: u64 = 7;

/// What the stand-in did, and how it answers.
#[derive(Default)]
struct Library {
	calls: Vec<&'static str>,
	rejects_fences: bool,
	/// Finishes the frame's render at the named call.
	render: Option<(&'static str, std::io::PipeWriter)>,
	/// The render that finished: a closed pipe would not look like a fence.
	finished: Option<std::io::PipeWriter>,
}

thread_local! {
	static LIBRARY: RefCell<Library> = RefCell::default();
}

fn call(name: &'static str) {
	LIBRARY.with_borrow_mut(|library| {
		library.calls.push(name);
		if let Some((_, mut render)) = library.render.take_if(|(at, _)| *at == name) {
			render.write_all(&[1]).unwrap();
			library.finished = Some(render);
		}
	});
}

fn calls() -> Vec<&'static str> {
	LIBRARY.with_borrow_mut(|library| std::mem::take(&mut library.calls))
}

const OBJECT: *mut c_void = std::ptr::without_provenance_mut(0x10);
/// One record of block 0, four words long: what its first word says.
static BITSTREAM: [u32; 4] = [4 << 16, 0, 0, 0];
static META: [RawBitstreamPacket; 1] = [RawBitstreamPacket {
	offset_u32: 0,
	num_words: 4,
}];

unsafe extern "C" fn create_sync_object(info: *const SyncObjectCreateInfo, out: *mut SyncObjectHandle) -> ResultCode {
	if LIBRARY.with_borrow(|library| library.rejects_fences) {
		call("reject fence");
		return -8;
	}
	call("import fence");
	// SAFETY: valid for the call; an imported descriptor belongs to the library.
	unsafe {
		drop(OwnedFd::from_raw_fd((*info).external_handle as i32));
		*out = OBJECT;
	}
	SUCCESS
}

unsafe extern "C" fn get_semaphore(_: SyncObjectHandle) -> vk::Semaphore {
	vk::Semaphore::from_raw(SEMAPHORE)
}

unsafe extern "C" fn destroy_sync_object(_: SyncObjectHandle) {
	call("destroy fence");
}

unsafe extern "C" fn create_image(info: *const ImageCreateInfo, out: *mut ImageHandle) -> ResultCode {
	call("import image");
	// SAFETY: as in `create_sync_object`.
	unsafe {
		drop(OwnedFd::from_raw_fd((*info).external_handle as i32));
		*out = OBJECT;
	}
	SUCCESS
}

unsafe extern "C" fn destroy_image(_: ImageHandle) {
	call("destroy image");
}

unsafe extern "C" fn get_image_view(
	_: ImageHandle,
	_: vk::ImageAspectFlags,
	_: vk::ImageUsageFlags,
	_: *mut ImageView,
) -> ResultCode {
	SUCCESS
}

unsafe extern "C" fn encode_scaled(
	_: EncoderHandle,
	acquire: *const GpuSyncOperation,
	_: *const GpuSyncOperation,
	_: *const ScaledEncodeInfo,
	_: *const RateControl,
) -> ResultCode {
	// SAFETY: null or valid for the call.
	match unsafe { acquire.as_ref() } {
		Some(acquire) => {
			assert_eq!(acquire.semaphore(), vk::Semaphore::from_raw(SEMAPHORE));
			call("submit after fence");
		},
		None => call("submit"),
	}
	SUCCESS
}

unsafe extern "C" fn get_mapped_raw_bitstream(
	_: EncoderHandle,
	bitstream: *mut *const c_void,
	bitstream_size: *mut usize,
	meta: *mut *const c_void,
	meta_size: *mut usize,
) -> ResultCode {
	call("wait");
	// SAFETY: out pointers valid for the call; the statics live forever.
	unsafe {
		*bitstream = BITSTREAM.as_ptr().cast();
		*bitstream_size = size_of_val(&BITSTREAM);
		*meta = META.as_ptr().cast();
		*meta_size = size_of_val(&META);
	}
	SUCCESS
}

unsafe extern "C" fn create_encoder(_: *const EncoderCreateInfo, out: *mut EncoderHandle) -> ResultCode {
	// SAFETY: valid for the call.
	unsafe { *out = OBJECT };
	SUCCESS
}

unsafe extern "C" fn destroy_encoder(_: EncoderHandle) {
	call("destroy encoder");
}

unsafe extern "C" fn destroy_device(_: DeviceHandle) {
	call("destroy device");
}

unsafe extern "C" fn set_queue_type(_: DeviceHandle, queue: vk::QueueFlags) -> ResultCode {
	call(if queue == vk::QueueFlags::COMPUTE {
		"compute queue"
	} else {
		"graphics queue"
	});
	SUCCESS
}

/// An encoder on the stand-in, for tests without a GPU.
pub(crate) fn encoder() -> PyroWaveEncoder {
	encoder_on(vk::QueueFlags::GRAPHICS)
}

/// An encoder that takes finished frames to the queue `finished`.
fn encoder_on(finished: vk::QueueFlags) -> PyroWaveEncoder {
	calls();
	let device = Rc::new(Device {
		api: Rc::new(Api::for_test(TestCalls {
			set_queue_type,
			create_encoder,
			destroy_encoder,
			destroy_device,
			create_image,
			destroy_image,
			get_image_view,
			create_sync_object,
			get_sync_object_semaphore: get_semaphore,
			destroy_sync_object,
			encode_scaled,
			get_mapped_raw_bitstream,
		})),
		handle: OBJECT,
		name: "stand-in".into(),
		queues: Queues {
			finished,
			rendering: vk::QueueFlags::GRAPHICS,
		},
	});
	PyroWaveEncoder {
		retained_on_unknown: Vec::new(),
		codec: Codec::create(device, 64, 64, ChromaFormat::Yuv420).unwrap(),
		format: NegotiatedVideoFormat::sdr(
			VideoCodec::PyroWave,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Full,
		),
		visible_width: 64,
		visible_height: 64,
		maximum_frame_bytes: 1024,
		imports_this_window: 0,
		budget_watch: BudgetWatch::default(),
		scaling_logged: false,
		transfer_logged: false,
		fences_rejected: false,
		sdr_content_as_sdr: false,
		last_mapped: None,
	}
}

/// A composited frame whose render finishes at the call named `finished_at`.
fn composited(finished_at: &'static str) -> ExportedFrame {
	let (read, write) = std::io::pipe().unwrap();
	LIBRARY.with_borrow_mut(|library| library.render = Some((finished_at, write)));
	let mut buffer = Dmabuf::builder((64, 64), Fourcc::Xrgb8888, Modifier::Linear, DmabufFlags::empty());
	buffer.add_plane(OwnedFd::from(read.try_clone().unwrap()), 0, 256);
	let mut frame = ExportedFrame::from_dmabuf(
		&buffer.build().unwrap(),
		0,
		Arc::new(AtomicBool::new(false)),
		FrameColorSpace::Srgb,
		None,
	);
	frame.ready = Some(read.into());
	frame
}

/// A frame that is finished.
pub(crate) fn finished_frame() -> ExportedFrame {
	let mut frame = composited("never");
	frame.ready = None;
	frame
}

/// The encode stands in the GPU's queue behind the render instead of joining it
/// after the CPU saw the render finish.
#[test]
fn a_composited_frame_is_submitted_before_its_render_finished() {
	let mut encoder = encoder();
	let mut frame = composited("submit after fence");
	encoder.encode_mapped(&mut frame, BOUND).map(drop).unwrap();
	assert_eq!(
		calls()[..4],
		["import image", "import fence", "submit after fence", "wait"]
	);
}

/// A composited frame's encode follows the render on its queue; any other frame
/// avoids the game's work there.
#[test]
fn the_queue_follows_the_frame() {
	let mut encoder = encoder_on(vk::QueueFlags::COMPUTE);
	let queue = |calls: Vec<&'static str>| calls.into_iter().find(|call| call.ends_with("queue")).unwrap();
	let mut frame = composited("submit after fence");
	encoder.encode_mapped(&mut frame, BOUND).map(drop).unwrap();
	assert_eq!(queue(calls()), "graphics queue");
	encoder.encode_mapped(&mut finished_frame(), BOUND).map(drop).unwrap();
	assert_eq!(queue(calls()), "compute queue");
}

#[test]
fn without_fence_import_the_cpu_waits_for_the_render() {
	let mut encoder = encoder();
	LIBRARY.with_borrow_mut(|library| library.rejects_fences = true);
	let mut frame = composited("reject fence");
	encoder.encode_mapped(&mut frame, BOUND).map(drop).unwrap();
	assert_eq!(calls()[..4], ["import image", "reject fence", "submit", "wait"]);

	// It is not tried again.
	let mut frame = composited("import image");
	encoder.encode_mapped(&mut frame, BOUND).map(drop).unwrap();
	assert!(!calls().contains(&"reject fence"));
	LIBRARY.take();
}

/// The GPU may go on using everything the encode was submitted with, and
/// destroying any of it would wait for the GPU without end.
#[test]
fn a_render_that_never_finishes_ends_the_stream_and_keeps_the_encoder() {
	let mut encoder = encoder();
	let mut frame = composited("never");
	let failure = encoder.encode_mapped(&mut frame, BOUND).map(drop).unwrap_err();
	assert_eq!(
		(failure.recovery, failure.source),
		(Recovery::Terminal, SourceAccess::Unknown)
	);
	drop(encoder);
	assert_eq!(calls(), ["import image", "import fence", "submit after fence"]);
}
