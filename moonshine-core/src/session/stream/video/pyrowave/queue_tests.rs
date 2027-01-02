//! Encoding on both GPU queues behind a running render, on real hardware.

use std::ffi::c_void;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ash::vk::{self, TaggedStructure};
use pixelforge::VideoContext;
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Fourcc, Modifier};

use super::device::{DmabufDesc, RenderFence};
use super::ffi::{DeviceHandle, ResultCode, SUCCESS};
use super::{BitDepth, ChromaFormat, NegotiatedVideoFormat, PyroWaveEncoder, PyroWaveQueueMode};
use crate::session::capture::frame::{
	ExportedFrame, FrameColorSpace, FrameOverlay, OverlayContent, OverlayFormat, OverlayImage,
};
use crate::session::stream::video::format::{ColorRange, TransferFunction, VideoCodec};

const SIZE: (u32, u32) = (1280, 720);
const FRAMES: u32 = 12;
const BOUND: Duration = Duration::from_secs(5);

/// The rows of a picture that differs in every frame.
fn picture(stride: usize, frame: u32) -> Vec<u8> {
	let mut picture = vec![0; stride * SIZE.1 as usize];
	for (y, row) in (0u32..).zip(picture.chunks_exact_mut(stride)) {
		for (x, texel) in (0..SIZE.0).zip(row.as_chunks_mut::<4>().0) {
			let noise =
				(x.wrapping_mul(31) ^ y.wrapping_mul(17) ^ frame.wrapping_mul(7919)).wrapping_mul(0x9e37_79b1) >> 27;
			*texel = [(x + frame) as u8, (y + 2 * frame) as u8, noise as u8 * 8, 255];
		}
	}
	picture
}

/// The buffer's write fences as a `sync_file`, like the compositor's render fence.
fn sync_file(dmabuf: &Dmabuf) -> OwnedFd {
	#[repr(C)]
	struct ExportSyncFile {
		flags: u32,
		fd: i32,
	}
	const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
	let mut request = ExportSyncFile { flags: 1, fd: -1 };
	let buffer = dmabuf.handles().next().unwrap();
	// SAFETY: the request matches linux/dma-buf.h and outlives the call.
	let result = unsafe { libc::ioctl(buffer.as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut request) };
	assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
	// SAFETY: the ioctl returned a new descriptor.
	unsafe { OwnedFd::from_raw_fd(request.fd) }
}

/// Whether `fence` signals within `timeout` milliseconds.
fn signals(fence: &OwnedFd, timeout: i32) -> bool {
	let mut poll = libc::pollfd {
		fd: fence.as_raw_fd(),
		events: libc::POLLIN,
		revents: 0,
	};
	// SAFETY: one pollfd for a live descriptor.
	unsafe { libc::poll(&mut poll, 1, timeout) == 1 }
}

/// A buffer and its memory.
type Buffer = (vk::Buffer, vk::DeviceMemory);

/// Draws into DMA-BUFs on the graphics queue of the capture device, slowly, as
/// the compositor does beside a GPU-bound game.
struct Renderer<'a> {
	context: &'a VideoContext,
	pool: vk::CommandPool,
	/// Filled again and again before the picture is drawn.
	busy: Buffer,
	pixels: Buffer,
	target: Option<Buffer>,
}

impl<'a> Renderer<'a> {
	const BUSY_BYTES: u64 = 256 << 20;
	const PIXEL_BYTES: u64 = 8 << 20;

	fn new(context: &'a VideoContext) -> Self {
		let info = vk::CommandPoolCreateInfo::default().queue_family_index(context.graphics_queue_family());
		// SAFETY: test-owned objects on a live device.
		let pool = unsafe { context.device().create_command_pool(&info, None) }.unwrap();
		let buffer = |size, usage, properties| {
			let device = context.device();
			// SAFETY: as above.
			unsafe {
				let buffer = device
					.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)
					.unwrap();
				let needs = device.get_buffer_memory_requirements(buffer);
				let info = vk::MemoryAllocateInfo::default()
					.allocation_size(needs.size)
					.memory_type_index(context.find_memory_type(needs.memory_type_bits, properties).unwrap());
				let memory = device.allocate_memory(&info, None).unwrap();
				device.bind_buffer_memory(buffer, memory, 0).unwrap();
				(buffer, memory)
			}
		};
		Self {
			context,
			pool,
			busy: buffer(
				Self::BUSY_BYTES,
				vk::BufferUsageFlags::TRANSFER_DST,
				vk::MemoryPropertyFlags::DEVICE_LOCAL,
			),
			pixels: buffer(
				Self::PIXEL_BYTES,
				vk::BufferUsageFlags::TRANSFER_SRC,
				vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
			),
			target: None,
		}
	}

	fn import(&self, target: &Dmabuf, size: u64) -> Buffer {
		let device = self.context.device();
		let handle_type = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
		let fd = target.handles().next().unwrap().try_clone_to_owned().unwrap();
		let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(handle_type);
		let info = vk::BufferCreateInfo::default()
			.size(size)
			.usage(vk::BufferUsageFlags::TRANSFER_DST)
			.push(&mut external);
		let mut memory = vk::MemoryFdPropertiesKHR::default();
		// SAFETY: a linear buffer of at least `size` bytes; the import owns `fd`.
		unsafe {
			ash::khr::external_memory_fd::Device::load(self.context.instance(), device)
				.get_memory_fd_properties(handle_type, fd.as_raw_fd(), &mut memory)
				.unwrap();
			let buffer = device.create_buffer(&info, None).unwrap();
			let needs = device.get_buffer_memory_requirements(buffer);
			let types = needs.memory_type_bits & memory.memory_type_bits;
			let mut import = vk::ImportMemoryFdInfoKHR::default()
				.handle_type(handle_type)
				.fd(fd.into_raw_fd());
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
			let info = vk::MemoryAllocateInfo::default()
				.allocation_size(needs.size)
				.memory_type_index(
					self.context
						.find_memory_type(types, vk::MemoryPropertyFlags::empty())
						.unwrap(),
				)
				.push(&mut import)
				.push(&mut dedicated);
			let memory = device.allocate_memory(&info, None).unwrap();
			device.bind_buffer_memory(buffer, memory, 0).unwrap();
			(buffer, memory)
		}
	}

	/// Wait for the last drawing.
	fn finish(&mut self) {
		let _queues = self.context.lock_all_queues();
		// SAFETY: all queues are locked for the idle wait, after which nothing uses
		// the target or the pool's command buffers.
		unsafe {
			self.context.device().device_wait_idle().unwrap();
			if let Some((buffer, memory)) = self.target.take() {
				self.context.device().destroy_buffer(buffer, None);
				self.context.device().free_memory(memory, None);
			}
			self.context
				.device()
				.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())
				.unwrap();
		}
	}

	/// Draw `picture` after `fills` rounds of other work; returns the fence,
	/// which is still pending.
	fn draw(&mut self, target: &Dmabuf, picture: &[u8], fills: u32) -> OwnedFd {
		self.finish();
		let size = picture.len() as u64;
		assert!(size <= Self::PIXEL_BYTES);
		let imported = self.import(target, size);
		self.target = Some(imported);
		let device = self.context.device();
		// SAFETY: the pixel buffer is idle, host-visible and large enough; every
		// object of the submission lives until `finish`.
		unsafe {
			let pixels = device
				.map_memory(self.pixels.1, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.unwrap();
			std::ptr::copy_nonoverlapping(picture.as_ptr(), pixels.cast(), picture.len());
			device.unmap_memory(self.pixels.1);
			let info = vk::CommandBufferAllocateInfo::default()
				.command_pool(self.pool)
				.command_buffer_count(1);
			let commands = device.allocate_command_buffers(&info).unwrap();
			let command = commands[0];
			device
				.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())
				.unwrap();
			for value in 0..fills {
				device.cmd_fill_buffer(command, self.busy.0, 0, vk::WHOLE_SIZE, value);
				let written = vk::MemoryBarrier::default()
					.src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
					.dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
				device.cmd_pipeline_barrier(
					command,
					vk::PipelineStageFlags::TRANSFER,
					vk::PipelineStageFlags::TRANSFER,
					vk::DependencyFlags::empty(),
					&[written],
					&[],
					&[],
				);
			}
			let copy = vk::BufferCopy::default().size(size);
			device.cmd_copy_buffer(command, self.pixels.0, imported.0, &[copy]);
			device.end_command_buffer(command).unwrap();
			let submit = vk::SubmitInfo::default().command_buffers(&commands);
			self.context
				.submit(self.context.graphics_queue(), &[submit], vk::Fence::null())
				.unwrap();
		}
		let fence = sync_file(target);
		assert!(!signals(&fence, 0), "the render is still running");
		fence
	}
}

impl Drop for Renderer<'_> {
	fn drop(&mut self) {
		self.finish();
		// SAFETY: nothing uses these objects any more.
		unsafe {
			let device = self.context.device();
			for (buffer, memory) in [self.busy, self.pixels] {
				device.destroy_buffer(buffer, None);
				device.free_memory(memory, None);
			}
			device.destroy_command_pool(self.pool, None);
		}
	}
}

type DecoderHandle = *mut c_void;

#[repr(C)]
struct DecoderCreateInfo {
	device: DeviceHandle,
	width: i32,
	height: i32,
	chroma: i32,
	fragment_path: bool,
}

#[repr(C)]
struct CpuBuffer {
	data: [*mut c_void; 3],
	row_stride: [usize; 3],
	plane_size: [usize; 3],
	width: i32,
	height: i32,
	format: i32,
}

/// The library's own decoder, on an encoder's device. Two encodes of one picture
/// differ in unused bytes at the end of a block, which only decoding ignores.
struct Decoder {
	library: libloading::Library,
	handle: DecoderHandle,
	size: (u32, u32),
	chroma: ChromaFormat,
	/// Its device is the decoder's, too.
	_encoder: PyroWaveEncoder,
}

impl Decoder {
	fn new(encoder: PyroWaveEncoder) -> Self {
		let size = (encoder.visible_width, encoder.visible_height);
		let chroma = encoder.format.chroma;
		let info = DecoderCreateInfo {
			device: encoder.codec.device().handle,
			width: size.0 as i32,
			height: size.1 as i32,
			chroma: i32::from(chroma == ChromaFormat::Yuv444),
			fragment_path: false,
		};
		let mut handle = std::ptr::null_mut();
		// SAFETY: the library the encoder uses; the types mirror `pyrowave.h`.
		let library = unsafe {
			let library = libloading::Library::new(std::env::var_os("MOONSHINE_PYROWAVE_LIBRARY").unwrap()).unwrap();
			let create = library
				.get::<unsafe extern "C" fn(*const DecoderCreateInfo, *mut DecoderHandle) -> ResultCode>(
					b"pyrowave_decoder_create\0",
				)
				.unwrap();
			assert_eq!(create(&info, &mut handle), SUCCESS);
			library
		};
		Self {
			library,
			handle,
			size,
			chroma,
			_encoder: encoder,
		}
	}

	/// The planes of `frame`, one after the other.
	fn decode(&self, frame: &[u8]) -> Vec<u8> {
		let (width, height) = (self.size.0 as usize, self.size.1 as usize);
		let (chroma_width, chroma_height, format) = match self.chroma {
			ChromaFormat::Yuv420 => (width / 2, height / 2, 1),
			ChromaFormat::Yuv444 => (width, height, 2),
		};
		let sizes = [
			width * height,
			chroma_width * chroma_height,
			chroma_width * chroma_height,
		];
		let mut planes = sizes.map(|size| vec![0u8; size]);
		let buffer = CpuBuffer {
			data: planes.each_mut().map(|plane| plane.as_mut_ptr().cast()),
			row_stride: [width, chroma_width, chroma_width],
			plane_size: sizes,
			width: self.size.0 as i32,
			height: self.size.1 as i32,
			format,
		};
		// SAFETY: a live decoder, and buffers that outlive the synchronous calls.
		unsafe {
			let clear = self
				.library
				.get::<unsafe extern "C" fn(DecoderHandle)>(b"pyrowave_decoder_clear\0")
				.unwrap();
			let push = self
				.library
				.get::<unsafe extern "C" fn(DecoderHandle, *const c_void, usize) -> ResultCode>(
					b"pyrowave_decoder_push_packet\0",
				)
				.unwrap();
			let ready = self
				.library
				.get::<unsafe extern "C" fn(DecoderHandle, bool) -> bool>(b"pyrowave_decoder_decode_is_ready\0")
				.unwrap();
			let decode = self
				.library
				.get::<unsafe extern "C" fn(DecoderHandle, *const CpuBuffer) -> ResultCode>(
					b"pyrowave_decoder_decode_cpu_buffer_synchronous\0",
				)
				.unwrap();
			clear(self.handle);
			assert_eq!(push(self.handle, frame.as_ptr().cast(), frame.len()), SUCCESS);
			assert!(ready(self.handle, false), "the frame is complete");
			assert_eq!(decode(self.handle, &buffer), SUCCESS);
		}
		planes.concat()
	}
}

impl Drop for Decoder {
	fn drop(&mut self) {
		// SAFETY: this owns the decoder, and its device is dropped after it.
		unsafe {
			let destroy = self
				.library
				.get::<unsafe extern "C" fn(DecoderHandle)>(b"pyrowave_decoder_destroy\0")
				.unwrap();
			destroy(self.handle);
		}
	}
}

fn gpu() -> (VideoContext, GbmAllocator<std::fs::File>) {
	for variable in [
		"MOONSHINE_TEST_GPU",
		"MOONSHINE_TEST_PYROWAVE",
		"MOONSHINE_PYROWAVE_LIBRARY",
	] {
		assert!(std::env::var_os(variable).is_some(), "set {variable}");
	}
	let node = crate::healthcheck::find_render_node(&None).unwrap();
	let file = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
	let context = crate::gpu::capture_context(&file).unwrap();
	(
		context,
		GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING),
	)
}

fn source(allocator: &mut GbmAllocator<std::fs::File>, fourcc: Fourcc) -> Dmabuf {
	allocator
		.create_buffer(SIZE.0, SIZE.1, fourcc, &[Modifier::Linear])
		.unwrap()
		.export()
		.unwrap()
}

fn frame(source: &Dmabuf) -> ExportedFrame {
	let consumed = Arc::new(AtomicBool::new(false));
	ExportedFrame::from_dmabuf(source, 0, consumed, FrameColorSpace::Srgb, None)
}

/// The queue, changing it between frames as automatic does on AMD, and a render
/// that still runs do not change the picture: the encode reads what was drawn,
/// and the encoder's buffers and an uploaded cursor stay valid. Fused passes,
/// and the scaler's for another size.
/// `MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1 MOONSHINE_PYROWAVE_LIBRARY=<lib> cargo test -p moonshine-core every_queue_encodes -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU and the pinned PyroWave build: MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1"]
fn every_queue_encodes_the_same_picture_on_gpu() {
	let (context, mut allocator) = gpu();
	let mut renderer = Renderer::new(&context);
	for (chroma, bit_depth, fourcc, size) in [
		(ChromaFormat::Yuv420, BitDepth::Eight, Fourcc::Xrgb8888, SIZE),
		(ChromaFormat::Yuv444, BitDepth::Eight, Fourcc::Xrgb8888, SIZE),
		(ChromaFormat::Yuv420, BitDepth::Ten, Fourcc::Abgr2101010, SIZE),
		(ChromaFormat::Yuv420, BitDepth::Eight, Fourcc::Xrgb8888, (960, 540)),
	] {
		let source = source(&mut allocator, fourcc);
		let stride = source.strides().next().unwrap() as usize;
		let format = NegotiatedVideoFormat::sdr(VideoCodec::PyroWave, chroma, bit_depth, ColorRange::Full);
		let new_encoder = |mode| PyroWaveEncoder::new(&context, format, size.0, size.1, 100_000_000, 60, mode).unwrap();
		// Two frames in three are encoded while they are drawn, unless the
		// reference is made. Every other one has a cursor, at the source's size.
		let mut encode = |mode, reference: bool| -> Vec<Vec<u8>> {
			let mut encoder = new_encoder(mode);
			(0..FRAMES)
				.map(|number| {
					let fence = renderer.draw(&source, &picture(stride, number), 20);
					let mut frame = frame(&source);
					if reference || number % 3 == 0 {
						assert!(signals(&fence, 5000));
					} else {
						frame.ready = Some(fence);
					}
					if number % 2 == 0 && size == SIZE {
						frame.overlays[0] = Some(FrameOverlay {
							content: OverlayContent::Pixels(Arc::new(OverlayImage {
								generation: u64::from(number / 4) + 1,
								width: 64,
								height: 64,
								format: OverlayFormat::Bgra8,
								pixels: vec![(number / 4 * 40) as u8 | 1; 64 * 64 * 4].into(),
							})),
							x: 100 + number as i32,
							y: 50,
							opacity: 1.0,
						});
					}
					encoder.encode_mapped(&mut frame, BOUND).unwrap().to_vec()
				})
				.collect()
		};
		let decoder = Decoder::new(new_encoder(PyroWaveQueueMode::Graphics));
		let mut decoded = |mode, reference| -> Vec<Vec<u8>> {
			encode(mode, reference)
				.iter()
				.map(|frame| decoder.decode(frame))
				.collect()
		};
		let expected = decoded(PyroWaveQueueMode::Graphics, true);
		assert!(
			expected.windows(2).all(|frames| frames[0] != frames[1]),
			"the pictures differ"
		);
		for mode in [
			PyroWaveQueueMode::Graphics,
			PyroWaveQueueMode::Compute,
			PyroWaveQueueMode::Auto,
		] {
			for (number, (frame, expected)) in decoded(mode, false).iter().zip(&expected).enumerate() {
				assert!(
					frame == expected,
					"{chroma} {bit_depth:?} {size:?} {mode:?}: frame {number} differs"
				);
			}
		}
	}
}

/// The GPU does not start an encode before its fence signals. The fence is that
/// of work on another buffer, so the kernel's implicit synchronization, which
/// orders accesses to one buffer by itself, cannot stand in for it: without the
/// fence the encode on the other queue is done first.
#[test]
#[ignore = "needs a GPU and the pinned PyroWave build: MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1"]
fn an_encode_waits_for_its_fence_on_gpu() {
	let (context, mut allocator) = gpu();
	let mut renderer = Renderer::new(&context);
	let other = source(&mut allocator, Fourcc::Xrgb8888);
	let source = source(&mut allocator, Fourcc::Xrgb8888);
	let pixels = picture(source.strides().next().unwrap() as usize, 1);
	assert!(signals(&renderer.draw(&source, &pixels, 1), 5000));
	let format = NegotiatedVideoFormat::sdr(
		VideoCodec::PyroWave,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		ColorRange::Full,
	);
	let mode = PyroWaveQueueMode::Compute;
	let mut encoder = PyroWaveEncoder::new(&context, format, SIZE.0, SIZE.1, 100_000_000, 60, mode).unwrap();
	// Compiles the pipelines, which would outlast the work below.
	encoder.encode_mapped(&mut frame(&source), BOUND).map(drop).unwrap();

	let separate_queues = context.compute_queue_family() != context.graphics_queue_family();
	for waits in [true, false, true] {
		let frame = frame(&source);
		let device = encoder.codec.device().clone();
		let (image, view) = device.import(&DmabufDesc::from_frame(&frame).unwrap()).unwrap();
		let scaling = encoder.scaling(view, FrameColorSpace::Srgb, TransferFunction::Srgb);
		let fence = renderer.draw(&other, &pixels, 200);
		let render = device.import_fence(fence.as_fd()).unwrap();
		let acquire = waits.then(|| RenderFence::acquire(&render));
		// SAFETY: the image and the semaphore live until the wait returned.
		unsafe {
			encoder
				.codec
				.submit(acquire.as_ref(), None, acquire.is_some(), &scaling, &[], 1 << 20)
		}
		.unwrap();
		encoder.codec.wait().unwrap();
		let render_finished = signals(&fence, 0);
		drop((image, render));
		if waits {
			assert!(render_finished, "the encode finished before the work it waits for");
		} else if separate_queues {
			assert!(!render_finished, "the encode ran beside the other work");
		}
	}
}
