//! Streams from captures to the bitstream a client gets, through the production
//! encoding thread and packet consumer on a real GPU (`MOONSHINE_TEST_GPU=1`), decoded
//! with `ffmpeg` and compared with the CPU reference.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf, DmabufMappingMode, DmabufSyncFlags};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
use tokio::sync::{broadcast, mpsc, watch};

use super::color::{BT2408_SDR_REFERENCE_NITS, SCRGB_REFERENCE_WHITE_NITS};
use super::convert::reference::{self, Color, Planes};
use super::convert::tests::gpu::{self, CodecCase};
use super::convert::{ChromaSiting, ColorSpace, ConvertFormat};
use super::{EncoderCommands, EncoderPreference, VideoPipeline};
use crate::session::authorization::StreamAuthorization;
use crate::session::browser::BrowserEndpoint;
use crate::session::capture::admission::{CaptureSender, capture_channel};
use crate::session::capture::frame::{
	ExportedFrame, FrameColorSpace, FrameOverlay, FrameOverlays, HdrMetadata, HdrModeState, MasteringDisplay,
	OverlayContent, OverlayFormat, OverlayImage,
};
use crate::session::failure::StopCauseSlot;
use crate::session::ids::AuthorizationGeneration;
use crate::session::lifecycle::StartLatch;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::MediaDemand;
use crate::session::stream::video::handle::VideoReconfigureCommand;
use crate::session::stream::video::picture_protocol::packed_444_size;
use crate::session::stream::video::transport::VideoPacketMessage;
use crate::session::stream::video::{
	BitDepth, ChromaFormat, ColorRange, DynamicHdr, NegotiatedVideoFormat, VideoCodec, VideoStreamConfig,
	VideoStreamContext, rate,
};

/// Longest wait for anything the pipeline does.
const PATIENCE: Duration = Duration::from_secs(20);
const GENERATION: AuthorizationGeneration = AuthorizationGeneration::new(1);
const SIZE: (u32, u32) = (1280, 720);

/// A picture an application shows, in a buffer like the compositor's.
struct Picture {
	dmabuf: Dmabuf,
	size: (u32, u32),
	space: FrameColorSpace,
	metadata: Option<HdrMetadata>,
	overlays: FrameOverlays,
	/// What the encoder reads, after the buffer's rounding and the overlays.
	rgb: Vec<[f32; 3]>,
}

impl Picture {
	fn pixel(&self, x: u32, y: u32) -> [f32; 3] {
		self.rgb[(y * self.size.0 + x) as usize]
	}
}

fn painter() -> GbmAllocator<std::fs::File> {
	let node = std::env::var("MOONSHINE_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
	let file = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
	GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING)
}

/// Draw `rgb`, in the encoding of `space`.
fn paint(
	painter: &mut GbmAllocator<std::fs::File>,
	size: (u32, u32),
	space: FrameColorSpace,
	rgb: impl Fn(u32, u32) -> [f32; 3],
) -> Picture {
	let fourcc = match space {
		FrameColorSpace::Bt2020Pq => Fourcc::Abgr2101010,
		FrameColorSpace::ScrgbLinear => Fourcc::Abgr16161616f,
		_ => Fourcc::Abgr8888,
	};
	let buffer = painter
		.create_buffer(size.0, size.1, fourcc, &[Modifier::Linear])
		.unwrap();
	let dmabuf = buffer.export().unwrap();
	let stride = dmabuf.strides().next().unwrap() as usize;
	let mapping = dmabuf
		.map_plane(0, DmabufMappingMode::READ | DmabufMappingMode::WRITE)
		.unwrap();
	assert!(mapping.length() >= stride * size.1 as usize);
	let mut read = Vec::with_capacity((size.0 * size.1) as usize);
	dmabuf
		.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::WRITE)
		.unwrap();
	for y in 0..size.1 {
		let mut row = Vec::with_capacity(stride);
		for x in 0..size.0 {
			let color = rgb(x, y);
			match space {
				FrameColorSpace::Bt2020Pq => {
					let [r, g, b] = color.map(|c| (c * 1023.0).round() as u32);
					row.extend((r | g << 10 | b << 20 | 3 << 30).to_le_bytes());
					read.push([r, g, b].map(|c| c as f32 / 1023.0));
				},
				FrameColorSpace::ScrgbLinear => {
					let half = color.map(gpu::f32_to_half);
					for value in half.into_iter().chain([gpu::f32_to_half(1.0)]) {
						row.extend(value.to_le_bytes());
					}
					read.push(half.map(gpu::half_to_f32));
				},
				_ => {
					let code = color.map(|c| (c * 255.0).round() as u8);
					row.extend(code.into_iter().chain([255]));
					read.push(code.map(|c| f32::from(c) / 255.0));
				},
			}
		}
		// SAFETY: the mapping holds `stride` bytes for each row, and a row of
		// pixels is no longer than the stride.
		unsafe {
			let start = mapping.ptr().cast::<u8>().add(y as usize * stride);
			std::ptr::copy_nonoverlapping(row.as_ptr(), start, row.len());
		}
	}
	dmabuf
		.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::WRITE)
		.unwrap();
	Picture {
		dmabuf,
		size,
		space,
		metadata: None,
		overlays: Default::default(),
		rgb: read,
	}
}

/// A stream on the production encoding thread. The client is a browser's, which
/// gets whole frames instead of packets.
struct Stream {
	runtime: tokio::runtime::Runtime,
	captures: CaptureSender,
	packets: mpsc::Receiver<VideoPacketMessage>,
	reconfigure: std::sync::mpsc::Sender<VideoReconfigureCommand>,
	demand: MediaDemand,
	hdr_mode: watch::Receiver<HdrModeState>,
	stop: ShutdownManager<SessionShutdownReason>,
	stop_cause: StopCauseSlot,
	/// Every frame the client got, and the picture (by order) that it shows.
	frames: Vec<(Vec<u8>, usize)>,
	pictures: usize,
	_alive: Box<dyn std::any::Any>,
}

impl Stream {
	fn start(
		context: &pixelforge::VideoContext,
		config: VideoStreamConfig,
		stream: VideoStreamContext,
		capture_sdr_only: bool,
	) -> Self {
		stream.validate().unwrap();
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.unwrap();
		let (captures, frames) = capture_channel();
		captures.set_context(context.clone());
		let (keys, keys_rx) = watch::channel(crate::session::keys::ActiveKeys::for_test([0; 16], 0));
		let (endpoint, link) = BrowserEndpoint::new();
		let authorization = StreamAuthorization::new(GENERATION, std::net::Ipv4Addr::LOCALHOST.into())
			.unwrap()
			.with_browser(Some(endpoint));
		let (authorization, authorization_rx) = watch::channel(authorization);
		let (idr_tx, idr) = broadcast::channel(1);
		let (references_tx, references) = broadcast::channel(1);
		let (reset_tx, reset) = std::sync::mpsc::channel();
		let (reconfigure, reconfigure_rx) = std::sync::mpsc::channel();
		let (rate_control, rate) = rate::channel(GENERATION);
		let (fec_tx, fec_feedback) = watch::channel(Default::default());
		let (loss_tx, loss_reports) = watch::channel(Default::default());
		let (packet_tx, packets) = mpsc::channel(128);
		let (hdr_metadata, hdr_mode) = watch::channel(HdrModeState::new(stream.format.hdr));
		let demand = MediaDemand::new();
		let stop = ShutdownManager::new();
		let stop_cause = StopCauseSlot::default();
		let start = StartLatch::new();
		start.open();
		{
			let _runtime = runtime.enter();
			VideoPipeline {
				config,
				encoder_table: Default::default(),
				capture_sdr_only,
				context: stream,
				keys: keys_rx,
				authorization: authorization_rx,
				frames,
				commands: EncoderCommands {
					idr,
					idr_tx,
					references,
					reset,
					reconfigure: reconfigure_rx,
					rate,
					fec_feedback,
					loss_reports,
				},
				start: start.waiter(),
				demand: demand.clone(),
				packets: packet_tx,
				hdr_metadata,
				stats: broadcast::channel(1).0,
				telemetry: Default::default(),
				audio_repeats: Default::default(),
				stop: stop.clone(),
				stop_cause: stop_cause.clone(),
			}
			.spawn()
			.unwrap();
		}
		Self {
			runtime,
			captures,
			packets,
			reconfigure,
			demand,
			hdr_mode,
			stop,
			stop_cause,
			frames: Vec::new(),
			pictures: 0,
			_alive: Box::new((
				keys,
				link,
				authorization,
				references_tx,
				reset_tx,
				rate_control,
				fec_tx,
				loss_tx,
				start,
			)),
		}
	}

	/// Handle what the encoding thread sends next. Returns the capture time of a
	/// frame.
	fn receive(&mut self, shows: usize) -> Option<Instant> {
		let message = self
			.runtime
			.block_on(async { tokio::time::timeout(PATIENCE, self.packets.recv()).await });
		self.handle(message.ok().flatten(), shows)
	}

	fn handle(&mut self, message: Option<VideoPacketMessage>, shows: usize) -> Option<Instant> {
		match message {
			Some(VideoPacketMessage::Encoded(frame)) => {
				self.frames.push((frame.data, shows));
				Some(frame.captured_at)
			},
			Some(VideoPacketMessage::BeginEpoch { ready, .. }) => {
				ready.send(()).unwrap();
				None
			},
			Some(_) => None,
			None => panic!("the stream stopped: {:?}", self.stop_cause.get()),
		}
	}

	/// Capture `picture` and wait until the client got it.
	fn show(&mut self, picture: &Picture) {
		let deadline = Instant::now() + PATIENCE;
		let credit = loop {
			if let Some(credit) = self.captures.try_acquire() {
				break credit;
			}
			assert!(
				Instant::now() < deadline && !self.stop.is_shutdown_triggered(),
				"no capture was requested: {:?}",
				self.stop_cause.get()
			);
			std::thread::sleep(Duration::from_millis(1));
		};
		let consumed = Arc::new(AtomicBool::new(false));
		let mut frame =
			ExportedFrame::from_dmabuf(&picture.dmabuf, 0, consumed.clone(), picture.space, picture.metadata);
		frame.overlays = picture.overlays.clone();
		let captured_at = frame.created_at;
		self.captures.try_send(frame, credit).unwrap();
		let shows = self.pictures;
		self.pictures += 1;
		// Frames before it repeat the picture before.
		while self.receive(shows.saturating_sub(1)) != Some(captured_at) {}
		self.frames.last_mut().unwrap().1 = shows;
		assert!(consumed.load(std::sync::atomic::Ordering::Acquire) || self.released(&consumed));
	}

	/// The encoding thread may still be on its way to releasing the buffer when
	/// the client already has the frame.
	fn released(&self, consumed: &AtomicBool) -> bool {
		let deadline = Instant::now() + PATIENCE;
		while Instant::now() < deadline {
			if consumed.load(std::sync::atomic::Ordering::Acquire) {
				return true;
			}
			std::thread::sleep(Duration::from_millis(1));
		}
		false
	}

	/// Go on with another format or size, and return the frames so far.
	fn change(&mut self, context: VideoStreamContext, continues: bool) -> Vec<(Vec<u8>, usize)> {
		context.validate().unwrap();
		let (applied, mut waiting) = tokio::sync::oneshot::channel();
		self.reconfigure
			.send(VideoReconfigureCommand {
				context,
				generation: GENERATION,
				continues,
				applied,
			})
			.unwrap();
		self.demand.wake();
		let last = self.pictures.saturating_sub(1);
		loop {
			let next = self.runtime.block_on(async {
				tokio::select! {
					result = &mut waiting => Err(result),
					message = tokio::time::timeout(PATIENCE, self.packets.recv()) => Ok(message.ok().flatten()),
				}
			});
			match next {
				Ok(message) => _ = self.handle(message, last),
				Err(result) => break result.unwrap().expect("the change was refused"),
			}
		}
		std::mem::take(&mut self.frames)
	}

	fn hdr_mode(&self) -> HdrModeState {
		self.hdr_mode.borrow().clone()
	}

	fn finish(mut self) -> Vec<(Vec<u8>, usize)> {
		let _ = self.stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		self.runtime.block_on(async {
			tokio::time::timeout(PATIENCE, self.stop.wait_shutdown_complete())
				.await
				.expect("the encoding thread ends")
		});
		std::mem::take(&mut self.frames)
	}
}

/// How a decoder reads the frames of an encoded stream.
fn case(format: NegotiatedVideoFormat) -> CodecCase {
	let codec = match format.codec {
		VideoCodec::H264 => pixelforge::Codec::H264,
		VideoCodec::Hevc => pixelforge::Codec::H265,
		VideoCodec::Av1 => pixelforge::Codec::AV1,
		VideoCodec::PyroWave => unreachable!("not decoded by ffmpeg"),
	};
	let depth = match format.bit_depth {
		BitDepth::Eight => pixelforge::BitDepth::Eight,
		BitDepth::Ten => pixelforge::BitDepth::Ten,
	};
	*gpu::CODEC_CASES
		.iter()
		.find(|case| {
			case.codec == codec && case.depth == depth && case.pixel_format == pixelforge::ChromaFormat::Yuv420
		})
		.unwrap()
}

/// What `ffprobe` says about each frame, one JSON object each.
fn probe(stream: &[u8], case: CodecCase) -> Vec<serde_json::Value> {
	let path = std::env::temp_dir().join(format!(
		"pyroshine-stream-{}-{:?}.{}",
		std::process::id(),
		std::thread::current().id(),
		case.demuxer
	));
	std::fs::write(&path, stream).unwrap();
	let output = std::process::Command::new("ffprobe")
		.args(["-v", "error", "-f", case.demuxer, "-show_frames", "-of", "json"])
		.arg(&path)
		.output()
		.unwrap();
	std::fs::remove_file(&path).unwrap();
	assert!(
		output.status.success(),
		"ffprobe: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	let mut json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
	json["frames"]
		.as_array_mut()
		.unwrap()
		.iter_mut()
		.map(serde_json::Value::take)
		.collect()
}

/// The kinds of side data a frame has.
fn side_data(frame: &serde_json::Value) -> Vec<&str> {
	frame["side_data_list"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|data| data["side_data_type"].as_str())
		.collect()
}

fn joined(frames: &[(Vec<u8>, usize)]) -> Vec<u8> {
	frames.iter().flat_map(|(data, _)| data).copied().collect()
}

/// Keep a stream for a look at it with a player.
fn save(label: &str, stream: &[u8], case: CodecCase) {
	if let Some(directory) = std::env::var_os("MOONSHINE_TEST_E2E_SAVE_DIR") {
		std::fs::create_dir_all(&directory).unwrap();
		let name = format!("{}.{}", label.replace(' ', "-"), case.demuxer);
		std::fs::write(std::path::Path::new(&directory).join(name), stream).unwrap();
	}
}

/// The conversion a stream uses for a picture.
fn color(picture: &Picture, format: NegotiatedVideoFormat) -> Color {
	use crate::session::stream::video::TransferFunction::Hlg;
	let hlg = format.transfer == Hlg;
	let space = match picture.space {
		FrameColorSpace::Bt2020Pq if hlg => ColorSpace::Bt2020PqToHlg,
		FrameColorSpace::Bt2020Pq => ColorSpace::Bt2020,
		FrameColorSpace::ScrgbLinear if hlg => ColorSpace::Bt709LinearToHlg,
		FrameColorSpace::ScrgbLinear => ColorSpace::Bt709LinearToBt2020Pq,
		FrameColorSpace::Srgb if format.stays_hdr() => ColorSpace::SrgbToBt2020Pq,
		FrameColorSpace::Gamma22 if format.stays_hdr() => ColorSpace::Gamma22ToBt2020Pq,
		FrameColorSpace::Bt1886 if format.stays_hdr() => ColorSpace::Bt1886ToBt2020Pq,
		FrameColorSpace::Srgb => ColorSpace::Bt709,
		FrameColorSpace::Gamma22 => ColorSpace::Gamma22ToSrgb,
		FrameColorSpace::Bt1886 => ColorSpace::Bt1886ToSrgb,
	};
	Color {
		space,
		full_range: format.range == ColorRange::Full,
		sdr_white_nits: if picture.space == FrameColorSpace::ScrgbLinear {
			SCRGB_REFERENCE_WHITE_NITS
		} else {
			BT2408_SDR_REFERENCE_NITS
		},
		siting: if format.codec == VideoCodec::Av1 {
			ChromaSiting::Left
		} else {
			ChromaSiting::Center
		},
	}
}

fn expected(picture: &Picture, format: NegotiatedVideoFormat, coded: (u32, u32)) -> Planes {
	let output = match format.bit_depth {
		BitDepth::Eight => ConvertFormat::Nv12,
		BitDepth::Ten => ConvertFormat::P010,
	};
	reference::convert(
		output,
		color(picture, format),
		picture.size,
		coded,
		&|x, y| picture.pixel(x, y),
		&|_| true,
	)
}

/// The encoders to test: those that encode the profile on this GPU.
fn encoders(context: &pixelforge::VideoContext, format: NegotiatedVideoFormat) -> Vec<EncoderPreference> {
	let (codec, chroma, depth) = (format.codec, format.chroma, format.bit_depth);
	let vulkan = case(format).codec;
	[
		(
			EncoderPreference::Vulkan,
			crate::healthcheck::probe_vulkan_capabilities(context, vulkan, chroma, depth),
		),
		(
			EncoderPreference::Vaapi,
			super::vaapi::probe(context, codec, chroma, depth),
		),
		(
			EncoderPreference::Nvenc,
			super::nvenc::probe(context, codec, chroma, depth),
		),
	]
	.into_iter()
	.filter_map(|(encoder, probed)| match probed {
		Ok(()) => Some(encoder),
		Err(error) => {
			eprintln!(
				"{encoder:?} {codec} {}-bit: not encoded ({error}); skipped",
				depth.bits()
			);
			None
		},
	})
	.collect()
}

fn stream_context(format: NegotiatedVideoFormat, (width, height): (u32, u32)) -> VideoStreamContext {
	VideoStreamContext {
		width,
		height,
		fps: 60,
		packet_size: 1392,
		bitrate: 80_000_000,
		format,
		max_reference_frames: 4,
		..Default::default()
	}
}

/// A mastering display and light levels that no fallback has.
fn metadata() -> HdrMetadata {
	HdrMetadata {
		mastering: Some(MasteringDisplay {
			max_luminance: 6_000_000,
			min_luminance: 50,
			..MasteringDisplay::HDR10_FALLBACK
		}),
		max_cll: Some(580),
		max_fall: Some(210),
	}
}

/// A light cursor over the middle of a color bar.
fn add_cursor(picture: &mut Picture, format: NegotiatedVideoFormat) {
	const SIDE: u32 = 64;
	let (left, top) = (picture.size.0 / 14 - SIDE / 2, picture.size.1 / 2);
	let texel = [120u8, 160, 200, 200];
	let color = color(picture, format);
	let layer = reference::layer_signal(texel.map(|c| f64::from(c) / 255.0), color);
	for y in top..top + SIDE {
		for x in left..left + SIDE {
			let pixel = &mut picture.rgb[(y * picture.size.0 + x) as usize];
			for channel in 0..3 {
				pixel[channel] = (layer[channel] + f64::from(pixel[channel]) * (1.0 - layer[3])) as f32;
			}
		}
	}
	picture.overlays[1] = Some(FrameOverlay {
		content: OverlayContent::Pixels(Arc::new(OverlayImage {
			generation: 1,
			width: SIDE,
			height: SIDE,
			format: OverlayFormat::Rgba8,
			pixels: texel.repeat((SIDE * SIDE) as usize).into(),
		})),
		x: left as i32,
		y: top as i32,
		opacity: 1.0,
	});
}

/// An HLG stream: PQ and scRGB pictures become HLG and are signaled as such, a late
/// cursor lands where a PQ stream has it, SDR pictures stay SDR, and nothing carries
/// HDR10 metadata.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core hlg_streams_decode -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU with a 10-bit encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn hlg_streams_decode_on_gpu() {
	gpu::require();
	let context = gpu::context();
	let mut painter = painter();
	let bars = gpu::smooth(SIZE);
	// Up to about 1000 nits, HLG's peak: PQ 0.75, and scRGB 12.5.
	let mut game = paint(&mut painter, SIZE, FrameColorSpace::Bt2020Pq, |x, y| {
		bars(x, y).map(|c| 0.1 + 0.7 * c)
	});
	game.metadata = Some(metadata());
	let linear = paint(&mut painter, SIZE, FrameColorSpace::ScrgbLinear, |x, y| {
		bars(x, y).map(|c| 8.0 * c * c)
	});
	let desktop = paint(&mut painter, SIZE, FrameColorSpace::Srgb, &bars);
	let mut failures = Vec::new();
	let mut checked = 0;
	for (codec, range) in [
		(VideoCodec::Hevc, ColorRange::Limited),
		(VideoCodec::Av1, ColorRange::Full),
	] {
		let format = NegotiatedVideoFormat::hlg(codec, ChromaFormat::Yuv420, range);
		let mut pointed = paint(&mut painter, SIZE, FrameColorSpace::Bt2020Pq, |x, y| game.pixel(x, y));
		pointed.metadata = game.metadata;
		add_cursor(&mut pointed, format);
		let pictures = [&game, &pointed, &linear, &desktop, &game];
		for encoder in encoders(&context, format) {
			let label = format!("{encoder:?} {codec} HLG");
			if encoder == EncoderPreference::Vulkan
				&& !crate::healthcheck::vulkan_encoder_signals_hlg(&context, codec, format.chroma, format.bit_depth)
					.unwrap()
			{
				eprintln!("{label}: not signaled, so the host does not offer it; skipped");
				continue;
			}
			checked += 1;
			let config = VideoStreamConfig {
				encoder,
				..Default::default()
			};
			let mut stream = Stream::start(&context, config, stream_context(format, SIZE), false);
			for picture in pictures {
				stream.show(picture);
				let mode = stream.hdr_mode();
				assert_eq!(mode.enabled, picture.space.is_hdr(), "{label}");
				assert_eq!(mode.metadata, None, "{label}: HDR10 metadata of an HLG stream");
			}
			let frames = stream.finish();
			let data = joined(&frames);
			save(&label, &data, case(format));
			let probed = probe(&data, case(format));
			assert_eq!(probed.len(), frames.len(), "{label}");
			for (frame, (_, shows)) in probed.iter().zip(&frames) {
				let colors = ["color_transfer", "color_primaries", "color_space", "color_range"].map(|key| &frame[key]);
				let range = if range == ColorRange::Full { "pc" } else { "tv" };
				let wanted = if pictures[*shows].space.is_hdr() {
					["arib-std-b67", "bt2020", "bt2020nc", range]
				} else {
					["iec61966-2-1", "bt709", "bt709", range]
				};
				assert_eq!(colors, wanted, "{label}, picture {shows}");
				assert_eq!(side_data(frame), [""; 0], "{label}, picture {shows}");
			}
			let (width, height, decoded) = gpu::decode(&data, case(format)).unwrap();
			for (planes, (_, shows)) in decoded.iter().zip(&frames) {
				gpu::compare_decoded(
					&format!("{label}, picture {shows}"),
					&expected(pictures[*shows], format, (width, height)),
					std::slice::from_ref(planes),
					(width, height),
					true,
					&mut failures,
				);
			}
		}
	}
	assert!(checked > 0, "no 10-bit encoder on this GPU");
	assert!(failures.is_empty(), "HLG mismatches: {failures:#?}");

	// A reconnect that asks for HLG after HDR10, and back.
	let hdr10 = NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	let hlg = NegotiatedVideoFormat::hlg(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited);
	for encoder in encoders(&context, hdr10) {
		let config = VideoStreamConfig {
			encoder,
			..Default::default()
		};
		let [pq_context, hlg_context] = [hdr10, hlg].map(|format| stream_context(format, SIZE));
		assert_eq!(pq_context.changed_fields(&hlg_context), ["transfer function"]);
		let mut stream = Stream::start(&context, config, pq_context.clone(), false);
		stream.show(&game);
		assert_eq!(stream.hdr_mode().metadata, game.metadata);
		let first = stream.change(hlg_context, false);
		stream.show(&game);
		assert_eq!(stream.hdr_mode().metadata, None);
		let second = stream.change(pq_context, false);
		stream.show(&game);
		for (frames, transfer, metadata) in [
			(first, "smpte2084", 2),
			(second, "arib-std-b67", 0),
			(stream.finish(), "smpte2084", 2),
		] {
			let key_frame = &probe(&frames[0].0, case(hdr10))[0];
			assert_eq!(key_frame["color_transfer"], transfer, "{encoder:?}");
			assert_eq!(side_data(key_frame).len(), metadata, "{encoder:?} {transfer}");
		}
	}
}

/// A client's view of packed 4:4:4: the decoded pictures unpack to full-resolution color
/// as close to the source as a native 4:4:4 stream's, and the stream says SDR, also when
/// it holds HDR. SDR pictures of an HDR stream become HDR.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core packed_444_streams_decode -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU with an HEVC or AV1 encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn packed_444_streams_decode_on_gpu() {
	gpu::require();
	let context = gpu::context();
	let mut painter = painter();
	let mut failures = Vec::new();
	let mut checked = 0;
	// The last is not a multiple of anything, as a window's size can be.
	// `MOONSHINE_TEST_E2E_FRAMES="3840x2160"` replaces them.
	let sizes = match std::env::var("MOONSHINE_TEST_E2E_FRAMES") {
		Ok(list) => list
			.split(',')
			.filter_map(|size| size.split_once('x'))
			.map(|(width, height)| (width.parse().unwrap(), height.parse().unwrap()))
			.collect(),
		Err(_) => vec![(1920, 1080), (1366, 768), (1365, 767)],
	};
	for size in sizes {
		// Fine colored text is what 4:2:0 loses.
		let bars = gpu::smooth(size);
		let text = |x: u32, y: u32| match (x % 160 < 40 && y % 90 < 30, (x / 2 + y / 3) % 2) {
			(true, 0) => [0.7, 0.25, 0.25],
			(true, _) => [0.2, 0.3, 0.65],
			_ => bars(x, y),
		};
		let desktop = paint(&mut painter, size, FrameColorSpace::Srgb, text);
		let gamma = paint(&mut painter, size, FrameColorSpace::Gamma22, &bars);
		let mut game = paint(&mut painter, size, FrameColorSpace::Bt2020Pq, |x, y| {
			text(x, y).map(|c| 0.1 + 0.6 * c)
		});
		game.metadata = Some(metadata());
		let linear = paint(&mut painter, size, FrameColorSpace::ScrgbLinear, |x, y| {
			bars(x, y).map(|c| 8.0 * c * c)
		});
		for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
			let sdr = NegotiatedVideoFormat::sdr(codec, ChromaFormat::Yuv420, BitDepth::Eight, ColorRange::Full);
			let hdr = NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, ColorRange::Limited);
			for format in [sdr, hdr] {
				let format = NegotiatedVideoFormat {
					packed_444: true,
					..format
				};
				let mut pointed = paint(&mut painter, size, desktop.space, |x, y| desktop.pixel(x, y));
				add_cursor(&mut pointed, format);
				let pictures: &[&Picture] = if format.hdr {
					&[&game, &pointed, &linear, &gamma, &game]
				} else {
					&[&desktop, &pointed, &gamma, &desktop]
				};
				for encoder in encoders(&context, format) {
					checked += 1;
					let label = format!(
						"{encoder:?} {codec} {}-bit packed {}x{}",
						format.bit_depth.bits(),
						size.0,
						size.1
					);
					let config = VideoStreamConfig {
						encoder,
						..Default::default()
					};
					let mut stream = Stream::start(&context, config, stream_context(format, size), false);
					for picture in pictures {
						stream.show(picture);
						let mode = stream.hdr_mode();
						assert_eq!(mode.enabled, format.hdr, "{label}");
						assert_eq!(mode.metadata, picture.metadata, "{label}");
					}
					let frames = stream.finish();
					let data = joined(&frames);
					save(&label, &data, case(format));
					let probed = probe(&data, case(format));
					assert_eq!(probed.len(), frames.len(), "{label}");
					for frame in &probed {
						assert_eq!(frame["color_transfer"], "iec61966-2-1", "{label}");
						assert_eq!(frame["color_primaries"], "bt709", "{label}");
						assert_eq!(frame["color_range"], if format.hdr { "tv" } else { "pc" }, "{label}");
						assert_eq!(side_data(frame), [""; 0], "{label}");
					}
					let keys = probed.iter().filter(|frame| frame["key_frame"] == 1).count();
					assert_eq!(keys, 1, "{label}: nothing but the start needs a key frame");
					check_unpacked(&label, &data, &frames, pictures, format, &mut failures);
				}
			}
		}
	}
	assert!(checked > 0, "no HEVC or AV1 encoder on this GPU");
	assert!(failures.is_empty(), "packed 4:4:4 mismatches: {failures:#?}");
}

/// Decode a packed stream, unpack it and compare each frame with its picture in 4:4:4.
fn check_unpacked(
	label: &str,
	data: &[u8],
	frames: &[(Vec<u8>, usize)],
	pictures: &[&Picture],
	format: NegotiatedVideoFormat,
	failures: &mut Vec<String>,
) {
	let (width, height, decoded) = gpu::decode(data, case(format)).unwrap();
	assert_eq!(decoded.len(), frames.len(), "{label}");
	let output = match format.bit_depth {
		BitDepth::Eight => ConvertFormat::Yuv444,
		BitDepth::Ten => ConvertFormat::Yuv444P10,
	};
	for ([luma, cb, cr], (_, shows)) in decoded.into_iter().zip(frames) {
		let picture = pictures[*shows];
		assert_eq!(
			(width, height),
			packed_444_size(picture.size.0, picture.size.1),
			"{label}"
		);
		let packed = Planes {
			extent: (width, height),
			chroma_extent: (width / 2, height / 2),
			luma,
			chroma: cb.into_iter().zip(cr).map(|(cb, cr)| [cb, cr]).collect(),
		};
		let unpacked = reference::unpack_444(&packed, picture.size);
		let expected = reference::convert(
			output,
			color(picture, format),
			picture.size,
			picture.size,
			&|x, y| picture.pixel(x, y),
			&|_| true,
		);
		let chroma = |plane: usize| unpacked.chroma.iter().map(|pair| pair[plane]).collect();
		gpu::compare_decoded(
			&format!("{label}, picture {shows}"),
			&expected,
			&[[unpacked.luma.clone(), chroma(0), chroma(1)]],
			picture.size,
			format.bit_depth == BitDepth::Ten,
			failures,
		);
	}
}

/// A packed stream changes its size while the client keeps playing, and reconnects as
/// another format and back.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core packed_444_follows -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU with an HEVC encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn packed_444_follows_mode_and_format_changes_on_gpu() {
	gpu::require();
	let context = gpu::context();
	let mut painter = painter();
	let mut picture = |size| paint(&mut painter, size, FrameColorSpace::Srgb, gpu::smooth(size));
	let (small, large) = (picture((1280, 720)), picture((1920, 1080)));
	let plain = NegotiatedVideoFormat::sdr(
		VideoCodec::Hevc,
		ChromaFormat::Yuv420,
		BitDepth::Eight,
		ColorRange::Limited,
	);
	let packed = NegotiatedVideoFormat {
		packed_444: true,
		..plain
	};
	let mut failures = Vec::new();
	let encoders = encoders(&context, packed);
	assert!(!encoders.is_empty(), "no HEVC encoder on this GPU");
	for encoder in encoders {
		let config = VideoStreamConfig {
			encoder,
			..Default::default()
		};
		let start = stream_context(packed, small.size);
		assert_eq!(
			start.changed_fields(&stream_context(plain, small.size)),
			["packed 4:4:4"]
		);
		let mut stream = Stream::start(&context, config, start, false);
		stream.show(&small);
		let first = stream.change(stream_context(packed, large.size), true);
		stream.pictures = 0;
		stream.show(&large);
		let second = stream.change(stream_context(plain, large.size), false);
		stream.pictures = 0;
		stream.show(&large);
		let third = stream.change(stream_context(packed, large.size), false);
		stream.pictures = 0;
		stream.show(&large);
		let last = stream.finish();
		for (label, frames, picture) in [
			("start", first, &small),
			("resized", second, &large),
			("back", last, &large),
		] {
			let label = format!("{encoder:?} {label}");
			check_unpacked(&label, &joined(&frames), &frames, &[picture], packed, &mut failures);
		}
		let (width, height, _) = gpu::decode(&joined(&third), case(plain)).unwrap();
		assert_eq!((width, height), large.size, "{encoder:?}: an ordinary stream again");
	}
	assert!(failures.is_empty(), "packed 4:4:4 mismatches: {failures:#?}");
}

/// The first field of a kind of side data, as a number.
fn side_value(frame: &serde_json::Value, kind: &str, field: &str) -> Option<f64> {
	let data = frame["side_data_list"]
		.as_array()?
		.iter()
		.find(|data| data["side_data_type"].as_str().is_some_and(|name| name.contains(kind)))?;
	// A number, or a fraction as text.
	data[field].as_f64().or_else(|| {
		let text = data[field].as_str()?;
		match text.split_once('/') {
			Some((value, of)) => Some(value.parse::<f64>().ok()? / of.parse::<f64>().ok()?),
			None => text.parse().ok(),
		}
	})
}

/// What a screen reads out of HDR10+ and Dolby Vision streams: every HDR picture carries
/// how bright it is. A HDR10+ stream turns SDR for an SDR picture and says nothing about
/// it; a Dolby Vision stream stays HDR.
/// `MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core dynamic_hdr_streams -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU with a 10-bit encoder and ffmpeg: MOONSHINE_TEST_GPU=1"]
fn dynamic_hdr_streams_say_how_bright_pictures_are_on_gpu() {
	gpu::require();
	let context = gpu::context();
	let mut painter = painter();
	let bars = gpu::smooth(SIZE);
	// Of 100 and of 600 nits, on a background of 10.
	let mut lit = |nits: f32| {
		let [dark, bright] = [10.0, nits].map(super::convert::light::nits_to_pq);
		let mut picture = paint(&mut painter, SIZE, FrameColorSpace::Bt2020Pq, |x, _| {
			if x < SIZE.0 / 10 { [bright; 3] } else { [dark; 3] }
		});
		picture.metadata = Some(metadata());
		picture
	};
	let (dim, bright) = (lit(100.0), lit(600.0));
	let desktop = paint(&mut painter, SIZE, FrameColorSpace::Srgb, &bars);
	let pictures = [&dim, &dim, &bright, &bright, &desktop, &desktop, &dim, &dim];
	let mut failures = Vec::new();
	let mut checked = 0;
	for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
		for kind in [DynamicHdr::Hdr10Plus, DynamicHdr::DolbyVision] {
			let format = NegotiatedVideoFormat {
				dynamic_hdr: Some(kind),
				..NegotiatedVideoFormat::hdr10(codec, ChromaFormat::Yuv420, ColorRange::Limited)
			};
			for encoder in encoders(&context, format) {
				checked += 1;
				let label = format!("{encoder:?} {codec} {kind:?}");
				let config = VideoStreamConfig {
					encoder,
					..Default::default()
				};
				let mut stream = Stream::start(&context, config, stream_context(format, SIZE), false);
				for picture in pictures {
					stream.show(picture);
					assert_eq!(
						stream.hdr_mode().enabled,
						picture.space.is_hdr() || kind == DynamicHdr::DolbyVision,
						"{label}"
					);
				}
				let frames = stream.finish();
				let data = joined(&frames);
				save(&label, &data, case(format));
				let probed = probe(&data, case(format));
				assert_eq!(probed.len(), frames.len(), "{label}");
				let mut before = usize::MAX;
				for (frame, (_, shows)) in probed.iter().zip(&frames) {
					let picture = pictures[*shows];
					let label = format!("{label}, picture {shows}");
					let hdr = picture.space.is_hdr() || kind == DynamicHdr::DolbyVision;
					let transfer = if hdr { "smpte2084" } else { "iec61966-2-1" };
					assert_eq!(frame["color_transfer"], transfer, "{label}");
					if frame["key_frame"] == 1 && hdr {
						let peak = side_value(frame, "Mastering", "max_luminance");
						let expected = if picture.metadata.is_some() { 600.0 } else { 1000.0 };
						assert_eq!(peak, Some(expected), "{label}: static metadata stays");
					}
					// The value can be that of the picture before, so only a repeated
					// picture's is certain.
					let repeated = before != usize::MAX && std::ptr::eq(pictures[before], picture);
					before = *shows;
					let nits = if std::ptr::eq(picture, &bright) { 600.0 } else { 100.0 };
					match kind {
						DynamicHdr::Hdr10Plus => {
							let peak = side_value(frame, "2094-40", "maxscl").or_else(|| {
								frame["side_data_list"].as_array()?.iter().find_map(|data| {
									let first = data["maxscl"].as_array()?.first()?.as_str()?;
									let (value, of) = first.split_once('/')?;
									Some(value.parse::<f64>().ok()? / of.parse::<f64>().ok()?)
								})
							});
							eprintln!("{label}: HDR10+ peak {peak:?}");
							if !hdr {
								assert!(!side_data(frame).iter().any(|name| name.contains("2094-40")), "{label}");
							} else if repeated {
								let peak = peak.unwrap_or_default() * 10_000.0;
								if (peak - nits).abs() > nits * 0.02 {
									failures.push(format!("{label}: HDR10+ says {peak} nits, not {nits}"));
								}
							}
						},
						DynamicHdr::DolbyVision => {
							let names = side_data(frame);
							eprintln!("{label}: {names:?}");
							if !names.iter().any(|name| name.contains("Dolby Vision")) {
								failures.push(format!("{label}: no Dolby Vision data in {names:?}"));
							}
						},
					}
				}
				let (width, height, decoded) = gpu::decode(&data, case(format)).unwrap();
				for (planes, (_, shows)) in decoded.iter().zip(&frames) {
					gpu::compare_decoded(
						&format!("{label}, picture {shows}"),
						&expected(pictures[*shows], format, (width, height)),
						std::slice::from_ref(planes),
						(width, height),
						true,
						&mut failures,
					);
				}
			}
		}
	}
	assert!(checked > 0, "no 10-bit encoder on this GPU");
	assert!(failures.is_empty(), "dynamic HDR mismatches: {failures:#?}");
}

/// The light of a 4K picture, against the CPU, and how long it takes.
/// `MOONSHINE_TEST_GPU=1 cargo test --release -p moonshine-core light_is_measured -- --ignored --nocapture`
#[test]
#[ignore = "needs a GPU: MOONSHINE_TEST_GPU=1"]
fn light_is_measured_right_on_gpu() {
	gpu::require();
	let context = gpu::context();
	super::convert::light::self_check_light(&context, Default::default()).unwrap();
	super::convert::light::measure_4k(&context);
}
