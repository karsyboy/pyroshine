//! A GPU that stops in the middle of a conversion, on real hardware: nothing
//! the pending work uses is freed, and the stream still ends with its cause.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ash::vk::{self, TaggedStructure};
use pixelforge::VideoContext;
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Fourcc, Modifier};

use super::convert::{ColorSpace, ConvertFormat};
use super::dmabuf::imports_destroyed;
use super::*;
use crate::session::capture::admission::{CaptureCredit, CaptureSender, capture_channel};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace, FrameOverlay, OverlayContent};
use crate::session::failure::StopCause;
use crate::session::ids::AuthorizationGeneration;
use crate::session::stream::video::handle::ReferenceReport;
use crate::session::stream::video::{BitDepth, ChromaFormat, ColorRange, NegotiatedVideoFormat};

const SIZE: (u32, u32) = (1280, 720);

pub(super) fn context() -> VideoContext {
	assert!(
		std::env::var_os("MOONSHINE_TEST_GPU").is_some(),
		"set MOONSHINE_TEST_GPU=1"
	);
	crate::gpu::capture_context(&render_node()).expect("a verified capture/encode GPU")
}

fn render_node() -> std::fs::File {
	let path = std::env::var("MOONSHINE_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
	std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap()
}

/// Work submitted to the conversion queues that waits for the host, so that
/// everything submitted after it stays pending like on a GPU that stopped.
struct Stall {
	context: VideoContext,
	gate: vk::Semaphore,
}

impl Stall {
	fn begin(context: &VideoContext) -> Self {
		let mut kind = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		let info = vk::SemaphoreCreateInfo::default().push(&mut kind);
		// SAFETY: a test-owned semaphore on a live device, destroyed in `end`.
		let gate = unsafe { context.device().create_semaphore(&info, None) }.unwrap();
		let mut queues = vec![context.compute_queue(), context.graphics_queue()];
		queues.dedup();
		for queue in queues {
			let (gates, values) = ([gate], [1]);
			let mut timeline = vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&values);
			let submit = vk::SubmitInfo::default()
				.wait_semaphores(&gates)
				.wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
				.push(&mut timeline);
			// SAFETY: a queue and semaphore of this context.
			unsafe { context.submit(queue, &[submit], vk::Fence::null()) }.unwrap();
		}
		Self {
			context: context.clone(),
			gate,
		}
	}

	/// Let the GPU finish everything that waited.
	fn end(self) {
		let device = self.context.device();
		// SAFETY: the test's own semaphore; all queues are locked for the idle wait.
		unsafe {
			device
				.signal_semaphore(&vk::SemaphoreSignalInfo::default().semaphore(self.gate).value(1))
				.unwrap();
			let _queues = self.context.lock_all_queues();
			device.device_wait_idle().unwrap();
			device.destroy_semaphore(self.gate, None);
		}
	}
}

fn dmabuf(size: (u32, u32)) -> Dmabuf {
	let mut allocator = GbmAllocator::new(GbmDevice::new(render_node()).unwrap(), GbmBufferFlags::RENDERING);
	let buffer = allocator
		.create_buffer(size.0, size.1, Fourcc::Xrgb8888, &[Modifier::Linear])
		.unwrap();
	AsDmabuf::export(&buffer).unwrap()
}

/// What an ended encoding thread reports.
pub(super) struct Ended {
	pub(super) cause: Option<StopCause>,
	/// DMA-BUF imports the thread freed.
	pub(super) freed: usize,
}

/// A stream's encoding thread fed by the test instead of a compositor.
pub(super) struct Stream {
	frames: CaptureSender,
	/// The client's key frame requests and loss reports.
	pub(super) key_frames: broadcast::Sender<()>,
	pub(super) losses: broadcast::Sender<ReferenceReport>,
	/// One for each frame that was sent.
	pub(super) stats: broadcast::Receiver<FrameStats>,
	/// The type of the last frame sent, as the client reads it (`FrameType`).
	pub(super) frame_type: Arc<AtomicU8>,
	reset: std::sync::mpsc::Sender<EpochActivation>,
	demand: MediaDemand,
	pub(super) ended: std::sync::mpsc::Receiver<Ended>,
	pub(super) stop: ShutdownManager<SessionShutdownReason>,
	_keep: Box<dyn std::any::Any>,
}

impl Stream {
	pub(super) fn start(context: &VideoContext, encoder: EncoderPreference) -> Self {
		Self::start_with(context, encoder, || ())
	}

	/// `prepare` runs first on the encoding thread.
	pub(super) fn start_with(
		context: &VideoContext,
		encoder: EncoderPreference,
		prepare: impl FnOnce() + Send + 'static,
	) -> Self {
		let format = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		);
		Self::start_format(context, encoder, format, prepare)
	}

	pub(super) fn start_format(
		context: &VideoContext,
		encoder: EncoderPreference,
		format: NegotiatedVideoFormat,
		prepare: impl FnOnce() + Send + 'static,
	) -> Self {
		let generation = AuthorizationGeneration::new(1);
		let (frames, receiver) = capture_channel();
		frames.set_context(context.clone());
		let (keys_tx, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
		let peer = std::net::Ipv4Addr::LOCALHOST.into();
		let (authorization_tx, authorization_rx) =
			watch::channel(crate::session::authorization::StreamAuthorization::new(generation, peer).unwrap());
		let (idr_tx, idr) = broadcast::channel(1);
		let key_frames = idr_tx.clone();
		let (losses, references) = broadcast::channel(4);
		let (reset_tx, reset) = std::sync::mpsc::channel();
		let (reconfigure_tx, reconfigure) = std::sync::mpsc::channel();
		let (rate_tx, rate) = crate::session::stream::video::rate::channel(generation);
		let (packets, mut sent) = mpsc::channel(128);
		let runtime = tokio::runtime::Handle::current();
		let frame_type = Arc::new(AtomicU8::new(0));
		let sent_type = frame_type.clone();
		// The network: every packet, and the credit it holds, is done at once.
		runtime.spawn(async move {
			while let Some(message) = sent.recv().await {
				match message {
					VideoPacketMessage::Batch(mut batch) => {
						// After RTP (16 bytes) and the NV packet header (16).
						sent_type.store(batch.as_bytes()[32 + 3], Ordering::SeqCst);
						batch.notify_sent();
					},
					VideoPacketMessage::BeginEpoch { ready, .. } => drop(ready.send(())),
					_ => {},
				}
			}
		});
		let (stats_tx, stats) = broadcast::channel(1024);
		let stop = ShutdownManager::new();
		let stop_cause = StopCauseSlot::default();
		let mut io = PipelineIo {
			generation,
			runtime,
			frames: receiver,
			commands: EncoderCommands {
				idr,
				idr_tx,
				references,
				reset,
				reconfigure,
				rate,
				fec_feedback: watch::channel(Default::default()).1,
				loss_reports: watch::channel(Default::default()).1,
			},
			packets,
			hdr_metadata: watch::channel(HdrModeState::new(false)).0,
			stats: stats_tx,
			telemetry: Default::default(),
			audio_repeats: Default::default(),
			stop: stop.clone(),
		};
		let demand = MediaDemand::new();
		let mut inner = VideoPipelineInner {
			capture_context: context.clone(),
			config: VideoStreamConfig {
				encoder,
				..Default::default()
			},
			encoder_table: EncoderTable::default(),
			capture_sdr_only: true,
			context: VideoStreamContext {
				width: SIZE.0,
				height: SIZE.1,
				fps: 60,
				bitrate: 10_000_000,
				packet_size: 1024,
				max_reference_frames: 4,
				format,
				..Default::default()
			},
			keys_rx,
			demand: DemandTracker::new(demand.clone()),
			fec_pool: None,
			stop_cause: stop_cause.clone(),
			authorization_rx,
			handover: Handover::default(),
			replacements: Replacements::default(),
			replacing_encoder: false,
			jumbo: Default::default(),
		};
		let (ended_tx, ended) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			prepare();
			inner.run_epochs(&mut io);
			let _ = ended_tx.send(Ended {
				cause: stop_cause.get(),
				freed: imports_destroyed(),
			});
		});
		Self {
			frames,
			key_frames,
			losses,
			stats,
			frame_type,
			reset: reset_tx,
			demand,
			ended,
			stop,
			_keep: Box::new((keys_tx, authorization_tx, reconfigure_tx, rate_tx)),
		}
	}

	/// Hand over a capture with an overlay; returns its `consumed` flag.
	pub(super) fn send(&self) -> Arc<AtomicBool> {
		self.send_after(|| ())
	}

	/// Hand over a capture; `request` runs just before, while the encoding
	/// thread already waits for it.
	pub(super) fn send_after(&self, request: impl FnOnce()) -> Arc<AtomicBool> {
		self.send_changed(|_| request())
	}

	pub(super) fn send_changed(&self, change: impl FnOnce(&mut ExportedFrame)) -> Arc<AtomicBool> {
		let credit = until(Duration::from_secs(20), || self.frames.try_acquire()).expect("a frame is requested");
		self.send_with(credit, change)
	}

	/// The client resumes with the same settings, as the session manager passes it on.
	pub(super) fn resume(&self) -> tokio::sync::oneshot::Receiver<Result<(), ()>> {
		let (applied, waiting) = tokio::sync::oneshot::channel();
		let generation = AuthorizationGeneration::new(1);
		self.reset
			.send(EpochActivation {
				gate: None,
				generation,
				applied,
			})
			.unwrap();
		self.demand.wake();
		waiting
	}

	/// Hand over a capture if one is requested.
	pub(super) fn offer(&self) {
		if let Some(credit) = self.frames.try_acquire() {
			self.send_with(credit, |_| ());
		}
	}

	fn send_with(&self, credit: CaptureCredit, change: impl FnOnce(&mut ExportedFrame)) -> Arc<AtomicBool> {
		let consumed = Arc::new(AtomicBool::new(false));
		let mut frame = ExportedFrame::from_dmabuf(&dmabuf(SIZE), 0, consumed.clone(), FrameColorSpace::Srgb, None);
		frame.overlays[0] = Some(FrameOverlay {
			content: OverlayContent::Dmabuf {
				dmabuf: dmabuf((64, 64)),
				opaque: true,
			},
			x: 8,
			y: 8,
			opacity: 1.0,
		});
		change(&mut frame);
		// A new epoch may have dropped the request meanwhile.
		let _ = self.frames.try_send(frame, credit);
		consumed
	}
}

pub(super) fn until<T>(limit: Duration, mut poll: impl FnMut() -> Option<T>) -> Option<T> {
	let started = Instant::now();
	loop {
		match poll() {
			None if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(1)),
			result => return result,
		}
	}
}

pub(super) fn read(consumed: &AtomicBool) -> bool {
	until(Duration::from_secs(4), || {
		consumed.load(Ordering::Acquire).then_some(())
	})
	.is_some()
}

/// The conversion never finishes: the imported frame, its overlay and the
/// encoder's input stay alive, the compositor keeps its buffer reserved, the
/// stream ends with the cause, the next session streams on a new device, and the
/// process still ends: this runs in one of its own.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core stalled_conversion_keeps -- --ignored --nocapture`,
/// with `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation` for Vulkan's own check.
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn a_stalled_conversion_keeps_what_the_gpu_still_uses_on_gpu() {
	const CHILD: &str = "MOONSHINE_TEST_STALL_CHILD";
	if std::env::var_os(CHILD).is_none() {
		let name =
			"session::stream::video::pipeline::stall_tests::a_stalled_conversion_keeps_what_the_gpu_still_uses_on_gpu";
		let mut child = std::process::Command::new(std::env::current_exe().unwrap())
			.args(["--ignored", "--exact", name, "--nocapture"])
			.env(CHILD, "1")
			.spawn()
			.unwrap();
		let status = until(Duration::from_secs(90), || child.try_wait().unwrap());
		if status.is_none() {
			child.kill().unwrap();
			child.wait().unwrap();
		}
		assert!(status.expect("the process ends").success());
		return;
	}
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let _runtime = runtime.enter();
	let mut streamed = 0;
	for encoder in [
		EncoderPreference::Vulkan,
		EncoderPreference::Vaapi,
		EncoderPreference::Nvenc,
	] {
		let context = context();
		let format = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		);
		let probed = match encoder {
			EncoderPreference::Vaapi => vaapi::probe(&context, format),
			EncoderPreference::Nvenc => nvenc::probe(&context, format),
			_ => crate::healthcheck::probe_vulkan_capabilities(
				&context,
				pixelforge::Codec::H265,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
			),
		};
		if let Err(reason) = probed {
			eprintln!("{encoder:?}: skipped ({reason})");
			continue;
		}
		streamed += 1;
		let stream = Stream::start(&context, encoder);
		assert!(read(&stream.send()), "{encoder:?}: a frame is converted");
		assert!(read(&stream.send()), "{encoder:?}: a second frame is converted");

		let stall = Stall::begin(&context);
		let started = Instant::now();
		let consumed = stream.send();
		// Past the converter's bound, with time for the teardown.
		let ended = stream.ended.recv_timeout(Duration::from_secs(12));
		let elapsed = started.elapsed();
		// What the GPU still had to do needs everything it was submitted with.
		stall.end();
		let ended = ended.unwrap_or_else(|_| panic!("{encoder:?}: the stream did not end while the GPU was stopped"));
		eprintln!("{encoder:?}: ended after {elapsed:?}, {} imports freed", ended.freed);
		assert_eq!(
			ended.freed, 4,
			"{encoder:?}: only the finished frames' imports are freed"
		);
		assert!(
			!consumed.load(Ordering::Acquire),
			"{encoder:?}: the GPU may still read the capture"
		);
		let cause = ended.cause.expect("the stream names its cause").detail;
		assert!(cause.contains("did not finish within 5 s"), "{encoder:?}: {cause}");
		drop((stream, context));

		let next = Stream::start(&self::context(), encoder);
		assert!(read(&next.send()), "{encoder:?}: a new session converts");
		let _ = next.stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
		let ended = next.ended.recv_timeout(Duration::from_secs(12)).expect("a clean end");
		assert_eq!((ended.freed, ended.cause.is_none()), (2, true));
	}
	assert!(streamed > 0, "no HEVC encoder on this GPU");
	crate::kept::exit_process(0);
}

/// A composited capture arrives while the compositor still renders into it:
/// nothing reads it before its fence signals, and it is encoded after that.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core unfinished_render -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn an_unfinished_render_is_not_encoded_on_gpu() {
	let runtime = tokio::runtime::Runtime::new().unwrap();
	let _runtime = runtime.enter();
	let mut stream = Stream::start(&context(), EncoderPreference::Vulkan);
	assert!(read(&stream.send()));
	let sent = |stream: &mut Stream, limit| until(limit, || stream.stats.try_recv().ok()).is_some();
	assert!(sent(&mut stream, Duration::from_secs(5)));

	// Readable once written, like the fence of a finished render.
	let (fence, finish) = std::io::pipe().unwrap();
	let consumed = stream.send_changed(|frame| frame.ready = Some(fence.into()));
	assert!(
		!sent(&mut stream, Duration::from_millis(80)),
		"encoded during the render"
	);
	assert!(!consumed.load(Ordering::Acquire), "released during the render");
	(&finish).write_all(&[1]).unwrap();
	assert!(sent(&mut stream, Duration::from_secs(5)));
	assert!(read(&consumed));
	let _ = stream.stop.trigger_shutdown(SessionShutdownReason::VideoEncoderStopped);
	let ended = stream.ended.recv_timeout(Duration::from_secs(5)).expect("a clean end");
	assert!(ended.cause.is_none());
}

/// A stalled conversion of the converter's self-check, whose source image is its own.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core stalled_self_check -- --ignored --nocapture`
#[test]
#[ignore = "needs a Vulkan Video GPU: MOONSHINE_TEST_GPU=1"]
fn a_stalled_self_check_keeps_what_the_gpu_still_uses_on_gpu() {
	for queue in [ConversionQueueMode::Graphics, ConversionQueueMode::Auto] {
		let context = context();
		let stall = Stall::begin(&context);
		let (result_tx, result) = std::sync::mpsc::channel();
		let checked = context.clone();
		std::thread::spawn(move || {
			let failure =
				convert::self_check(&checked, queue, ConvertFormat::Nv12, &[(ColorSpace::Bt709, false)]).err();
			drop(checked);
			let _ = result_tx.send((failure, convert::self_check_sources_destroyed()));
		});
		let result = result.recv_timeout(Duration::from_secs(12));
		stall.end();
		let (failure, freed) =
			result.unwrap_or_else(|_| panic!("{queue:?}: the self-check did not return while the GPU was stopped"));
		let failure = failure.expect("a stalled GPU fails the self-check").to_string();
		assert!(
			failure.contains("has not completed in the specified time"),
			"{queue:?}: {failure}"
		);
		assert_eq!(freed, 0, "{queue:?}: the GPU may still use the source");
		// A working GPU frees it.
		let before = convert::self_check_sources_destroyed();
		convert::self_check(
			&self::context(),
			queue,
			ConvertFormat::Nv12,
			&[(ColorSpace::Bt709, false)],
		)
		.unwrap();
		assert_eq!(convert::self_check_sources_destroyed(), before + 1);
	}
}
