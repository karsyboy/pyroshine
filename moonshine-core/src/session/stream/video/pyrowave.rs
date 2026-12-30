//! Safe, deliberately small wrapper around the PyroWave 1.1 C API (upstream
//! 1.0 plus the color-metadata and overlay-layer additions of
//! `vendor/pyrowave-patches/`).
//!
//! The shared library is loaded at runtime. This keeps the conventional Vulkan
//! Video codecs usable on systems where PyroWave is not installed, while the
//! package definition still builds and pins the vendored source.

use ash::vk;
use pixelforge::VideoContext;

use super::format::TransferFunction;
use super::format::{BitDepth, ChromaFormat, NegotiatedVideoFormat};
use crate::session::capture::frame::FrameColorSpace;

mod codec;
mod device;
mod encode;
mod ffi;
mod mapped;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod submission_tests;
mod timings;

use self::codec::Codec;
use self::device::Device;
pub use self::device::PyroWaveQueueMode;
pub(super) use self::device::SharedRgbInput;
use self::encode::{BudgetWatch, FrameImports, LastMapped};
use self::ffi::Api;
#[cfg(test)]
pub(crate) use self::mapped::FrameShape;
pub(crate) use self::mapped::{EncodeTimes, MappedPyroWaveFrame, RawBitstreamPacket};
#[cfg(test)]
pub(crate) use self::submission_tests::{encoder as stand_in_encoder, finished_frame};

/// Upstream of the generated `vendor/pyrowave` tree and its base revision
/// (`vendor/pyrowave-patches/UPSTREAM`, checked by `check-vendor-pins.py`).
pub(crate) const SOURCE_URL: &str = "https://github.com/Themaister/pyrowave";
pub(crate) const SOURCE_REVISION: &str = "a32b05e03d70826b19d4d11ff74fe166ed74371b";
/// Where the local changes on top of [`SOURCE_REVISION`] live.
pub(crate) const SOURCE_PATCHES: &str = "vendor/pyrowave-patches";
/// Clients cap a reassembled PyroWave frame at 3 MiB.
pub(super) const PYROWAVE_MAX_FRAME_BYTES: usize = 3 * 1024 * 1024;
const QUALITY_REFERENCE_4K_420_SDR_BYTES: u64 = 400_000;

/// Quality-oriented tuning seed shared with the client default model. This is
/// diagnostic guidance, not a codec limit or a replacement for manual bitrate.
pub(crate) fn quality_reference_frame_bytes(
	width: u32,
	height: u32,
	chroma: ChromaFormat,
	bit_depth: BitDepth,
) -> usize {
	let mut bytes = QUALITY_REFERENCE_4K_420_SDR_BYTES
		.saturating_mul(u64::from(width))
		.saturating_mul(u64::from(height))
		/ (3840 * 2160);
	if chroma == ChromaFormat::Yuv444 {
		// PyroWave's checked-in objective/subjective evaluation measured a
		// roughly 15-20% 4:4:4 penalty at equal luminance quality.
		bytes = bytes.saturating_mul(6) / 5;
	}
	if bit_depth == BitDepth::Ten {
		// The codec's preliminary HDR evaluation uses about 20% headroom. This
		// remains a tuning seed rather than a universal compression ratio.
		bytes = bytes.saturating_mul(6) / 5;
	}
	usize::try_from(bytes).unwrap_or(usize::MAX) & !3
}

/// The bytes each frame of a `bitrate` stream may take, or `None` outside PyroWave's 1 KiB
/// to 3 MiB frames.
pub(crate) fn frame_budget(bitrate: usize, fps: u32) -> Option<usize> {
	let divisor = (fps as usize).checked_mul(8)?;
	let bytes = bitrate.checked_div(divisor)? & !3;
	(1024..=PYROWAVE_MAX_FRAME_BYTES - 8).contains(&bytes).then_some(bytes)
}
pub(crate) struct PyroWaveEncoder {
	/// Imports held only after a `SourceAccess::Unknown` failure (device loss)
	/// so they are not destroyed while GPU work might still reference them.
	/// Declared first: they are dropped before the encoder and its device.
	retained_on_unknown: Vec<FrameImports>,
	codec: Codec,
	format: NegotiatedVideoFormat,
	visible_width: u32,
	visible_height: u32,
	maximum_frame_bytes: usize,
	/// Per-frame DMA-BUF imports performed in the current diagnostic window.
	imports_this_window: u64,
	budget_watch: BudgetWatch,
	scaling_logged: bool,
	transfer_logged: bool,
	/// The device could not import a render fence; composited frames wait for
	/// their render on the CPU.
	fences_rejected: bool,
	/// See [`PyroWaveEncoder::set_sdr_content_as_sdr`].
	sdr_content_as_sdr: bool,
	/// Metadata and buffer identity for replaying the last completed mapped frame.
	last_mapped: Option<LastMapped>,
}

/// Whether a frame of `color_space` is encoded as HDR10 in a stream whose
/// negotiated format is `format_hdr`. With `sdr_content_as_sdr`, SDR frames
/// of an HDR10 stream are encoded as 10-bit SDR instead (sRGB transfer,
/// BT.709 primaries and matrix), as the conventional codecs do; otherwise
/// PyroWave maps them into HDR10.
pub(crate) fn encodes_as_hdr(format_hdr: bool, sdr_content_as_sdr: bool, color_space: FrameColorSpace) -> bool {
	format_hdr && (!sdr_content_as_sdr || color_space.is_hdr())
}

impl PyroWaveEncoder {
	pub(crate) fn extended_color_available() -> bool {
		Api::load().is_ok_and(|api| api.extended_color)
	}

	pub(crate) fn is_available(
		context: &VideoContext,
		chroma: ChromaFormat,
		bit_depth: BitDepth,
	) -> Result<(), String> {
		let intermediate = match bit_depth {
			BitDepth::Eight => vk::Format::R8_UNORM,
			BitDepth::Ten => vk::Format::R16_UNORM,
		};
		// SAFETY: the VideoContext owns both handles for the duration of the call.
		let properties = unsafe {
			context
				.instance()
				.get_physical_device_format_properties(context.physical_device(), intermediate)
		};
		let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::STORAGE_IMAGE;
		if !properties.optimal_tiling_features.contains(required) {
			return Err(format!(
				"{intermediate:?} lacks sampled/storage optimal-tiling support required by the PyroWave scaler"
			));
		}
		let device = Device::for_video_context(Api::load()?, context, PyroWaveQueueMode::Auto, false)?;
		Codec::create(device, 128, 128, chroma).map(drop)
	}

	pub(crate) fn new(
		context: &VideoContext,
		format: NegotiatedVideoFormat,
		width: u32,
		height: u32,
		bitrate: usize,
		fps: u32,
		queue_mode: PyroWaveQueueMode,
	) -> Result<Self, String> {
		let maximum_frame_bytes = frame_budget(bitrate, fps).ok_or_else(|| {
			let bytes = bitrate
				.checked_div((fps as usize).saturating_mul(8))
				.unwrap_or_default()
				& !3;
			format!("PyroWave frame budget {bytes} is outside PyroWave's range (1 KiB to 3 MiB)")
		})?;
		let api = Api::load()?;
		if matches!(format.transfer, TransferFunction::Bt709 | TransferFunction::Hlg) && !api.extended_color {
			return Err("BT.709 and HLG require PyroWave 1.1.1".into());
		}
		let device = Device::for_video_context(api, context, queue_mode, true)?;
		let mut codec = Codec::create(device, width, height, format.chroma)?;
		codec.set_color_metadata(&format)?;
		Ok(Self {
			retained_on_unknown: Vec::new(),
			codec,
			format,
			visible_width: width,
			visible_height: height,
			maximum_frame_bytes,
			imports_this_window: 0,
			budget_watch: BudgetWatch::default(),
			scaling_logged: false,
			transfer_logged: false,
			fences_rejected: false,
			sdr_content_as_sdr: false,
			last_mapped: None,
		})
	}

	/// Encode SDR frames of an HDR10 stream as 10-bit SDR: the sRGB samples
	/// are kept, with the BT.709 matrix, and the sequence header says so.
	///
	/// Only for a record client that presents by the control stream's HDR
	/// mode (Nightjar, after the Rubylight host; see
	/// `pyrowave_protocol::record_client_follows_hdr_mode`): it converts the
	/// planes by that mode rather than by the sequence header, and HDR-off
	/// shows them on an sRGB surface. Mapped into HDR10 instead, SDR white
	/// sits at the 203-nit reference white and looks dim beside the device's
	/// SDR brightness.
	pub(crate) fn set_sdr_content_as_sdr(&mut self, enabled: bool) {
		self.sdr_content_as_sdr = enabled && self.format.transfer == TransferFunction::Pq;
	}

	/// Whether `color_space` frames are encoded as HDR10 by this encoder.
	pub(crate) fn encodes_as_hdr(&self, color_space: FrameColorSpace) -> bool {
		encodes_as_hdr(self.format.hdr, self.sdr_content_as_sdr, color_space)
	}

	/// Log the window's GPU timings and imports. Call only at a diagnostic
	/// boundary, after packetization completed GPU work.
	pub(crate) fn report_gpu_timings(&mut self, encoded_fps: f64, delivered_fps: f64) {
		let stats = self.codec.take_timings();
		let imports = std::mem::take(&mut self.imports_this_window);
		tracing::info!(
			imports,
			retained_imports = self.retained_imports(),
			"PyroWave DMA-BUF import summary"
		);
		let s = stats.stages;
		tracing::info!(dwt_gpu_ms = ?s[0], quant_gpu_ms = ?s[1], analyze_gpu_ms = ?s[2], resolve_gpu_ms = ?s[3], packing_gpu_ms = ?s[4], scaler_conversion_gpu_ms = ?s[5],
			readback_gpu_ms = ?stats.readback,
			pyrowave_stage_gpu_ms_per_encoded_frame = ?stats.total(),
            pyrowave_stage_gpu_ms_per_delivered_frame = ?stats.total().filter(|_| delivered_fps > 0.0).map(|ms| ms * encoded_fps / delivered_fps),
            estimated_stage_gpu_ms_per_delivered_second = ?stats.total().map(|ms| ms * encoded_fps),
			"PyroWave GPU timestamps (exclusive stage sum, excludes transfers; encode_wait is wall-clock latency)");
	}

	pub(crate) fn maximum_frame_bytes(&self) -> usize {
		self.maximum_frame_bytes
	}

	/// Retarget the per-frame budget for a live bitrate; the next encode uses
	/// it. PyroWave has no rate controller or references to carry over, so
	/// this is all a rate change is. Returns the accepted bitrate, which the
	/// budget's 4-byte alignment may lower slightly.
	pub(crate) fn set_bitrate(&mut self, bitrate: usize, fps: u32) -> Result<usize, String> {
		let bytes = frame_budget(bitrate, fps)
			.ok_or_else(|| format!("a {bitrate} bps PyroWave frame budget is outside 1 KiB to 3 MiB"))?;
		self.maximum_frame_bytes = bytes;
		Ok(bytes.saturating_mul(8).saturating_mul(fps as usize))
	}

	/// Images kept because an encode failed without telling whether the GPU
	/// still reads them. All others are dropped after their encode.
	pub(crate) fn retained_imports(&self) -> usize {
		self.retained_on_unknown.iter().map(FrameImports::count).sum()
	}

	pub(crate) fn device_name(&self) -> &str {
		&self.codec.device().name
	}
}

#[cfg(test)]
mod tests {

	use crate::session::stream::video::pyrowave::device::DmabufDesc;

	use crate::session::stream::video::pyrowave::ffi::API_VERSION;

	use std::os::fd::AsRawFd;

	use super::*;

	/// Nightjar's HDR10 streams carry SDR frames as 10-bit sRGB SDR; other
	/// HDR10 streams and SDR streams are unchanged.
	#[test]
	fn only_record_framed_hdr_streams_carry_sdr_frames_as_sdr() {
		use FrameColorSpace::{Bt2020Pq, ScrgbLinear, Srgb};
		for color_space in [Srgb, Bt2020Pq, ScrgbLinear] {
			assert!(!encodes_as_hdr(false, false, color_space));
			assert!(!encodes_as_hdr(false, true, color_space));
			assert!(encodes_as_hdr(true, false, color_space));
		}
		assert!(!encodes_as_hdr(true, true, Srgb));
		assert!(encodes_as_hdr(true, true, Bt2020Pq));
		assert!(encodes_as_hdr(true, true, ScrgbLinear));
	}

	#[test]
	fn vendored_source_is_pinned() {
		assert_eq!(SOURCE_URL, "https://github.com/Themaister/pyrowave");
		assert_eq!(SOURCE_REVISION.len(), 40);
		assert!(SOURCE_REVISION.chars().all(|c| c.is_ascii_hexdigit()));
		assert_eq!(API_VERSION, (1, 1, 1));
		let base = include_str!("../../../../../vendor/pyrowave-patches/UPSTREAM");
		assert!(base.lines().any(|line| line == format!("commit {SOURCE_REVISION}")));
		let nix_dependency = include_str!("../../../../../nix/pyrowave.nix");
		assert!(nix_dependency.contains(SOURCE_URL));
		assert!(nix_dependency.contains(SOURCE_REVISION));
		assert!(nix_dependency.contains("../vendor/pyrowave"));
		// The API additions exist only in the vendored header.
		let header = include_str!("../../../../../vendor/pyrowave/pyrowave.h");
		assert!(header.contains("#define PYROWAVE_API_VERSION_MINOR 1"));
		assert!(header.contains("pyrowave_encoder_encode_gpu_scaled_layers"));
	}

	#[test]
	fn frame_budget_matches_the_client_protocol() {
		assert_eq!(frame_budget(200_000_000, 60), Some(416_664));
		assert_eq!(frame_budget(1_000_000_000, 120), Some(1_041_664));
		assert_eq!(frame_budget(2_000_000_000, 120), Some(2_083_332));
		assert_eq!(frame_budget(2_000_000_000, 60), None);
		assert_eq!(frame_budget(200_000_000, 0), None);
	}

	#[test]
	fn quality_reference_preserves_bytes_per_frame_across_fps() {
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv420, BitDepth::Eight),
			400_000
		);
		assert_eq!(
			quality_reference_frame_bytes(1920, 1080, ChromaFormat::Yuv420, BitDepth::Eight),
			100_000
		);
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv444, BitDepth::Eight),
			480_000
		);
		assert_eq!(
			quality_reference_frame_bytes(3840, 2160, ChromaFormat::Yuv420, BitDepth::Ten),
			480_000
		);
	}

	/// Ignored by default so an ordinary run reports it as not executed rather
	/// than as a vacuous pass. When selected with `--ignored`, a missing opt-in
	/// is a failure: the check must actually load the library under test.
	#[test]
	#[ignore = "needs the pinned PyroWave build: MOONSHINE_TEST_PYROWAVE=1 MOONSHINE_PYROWAVE_LIBRARY=<lib>"]
	fn ffi_loads_pinned_api() {
		assert!(
			std::env::var_os("MOONSHINE_TEST_PYROWAVE").is_some(),
			"set MOONSHINE_TEST_PYROWAVE=1 to run the pinned PyroWave FFI check"
		);
		let library = std::env::var_os("MOONSHINE_PYROWAVE_LIBRARY")
			.expect("set MOONSHINE_PYROWAVE_LIBRARY to the pinned library under test");
		let api = Api::load().expect("the packaged authoritative PyroWave library must expose the pinned ABI");
		assert!(
			api.extended_color,
			"the current pinned build must provide BT.709 and HLG"
		);
		eprintln!("pyrowave-ffi: loaded {}", std::path::Path::new(&library).display());
	}

	/// Compositor capture buffers must import into PyroWave and the
	/// conventional pipeline: every modifier `gpu::ImportableModifiers` lists
	/// for the SDR render formats, and the compositor's own allocation request
	/// (EGL render modifiers filtered to that set). NVIDIA's EGL also offers
	/// compressed block-linear modifiers Vulkan cannot import; requesting
	/// those made every PyroWave import fail on an RTX 3080.
	/// `MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1 MOONSHINE_PYROWAVE_LIBRARY=<lib> cargo test -p moonshine-core pyrowave_imports_compositor -- --ignored --nocapture`
	#[test]
	#[ignore = "needs a GPU and the pinned PyroWave build: MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1"]
	fn pyrowave_imports_compositor_dmabufs_on_gpu() {
		use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
		use crate::session::stream::video::{ColorRange, NegotiatedVideoFormat, VideoCodec};
		use ash::vk::TaggedStructure;
		use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
		use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
		use std::sync::Arc;
		use std::sync::atomic::AtomicBool;

		for variable in [
			"MOONSHINE_TEST_GPU",
			"MOONSHINE_TEST_PYROWAVE",
			"MOONSHINE_PYROWAVE_LIBRARY",
		] {
			assert!(std::env::var_os(variable).is_some(), "set {variable}");
		}
		const SIZE: u32 = 256;
		let node = crate::healthcheck::find_render_node(&None).unwrap();
		let file = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
		let context = crate::gpu::capture_context(&file).unwrap();
		let mut allocator = GbmAllocator::new(GbmDevice::new(file).unwrap(), GbmBufferFlags::RENDERING);
		let fd_props = ash::khr::external_memory_fd::Device::load(context.instance(), context.device());
		let conventional = crate::session::stream::video::pipeline::dmabuf::DmaBufImporter::new(context.clone());
		let encoder = PyroWaveEncoder::new(
			&context,
			NegotiatedVideoFormat::sdr(
				VideoCodec::PyroWave,
				ChromaFormat::Yuv420,
				BitDepth::Eight,
				ColorRange::Full,
			),
			SIZE,
			SIZE,
			50_000_000,
			60,
			PyroWaveQueueMode::Auto,
		)
		.unwrap();

		let importable = crate::gpu::ImportableModifiers::query(&context);
		// The compositor's capture buffers: the modifiers its EGL renderer
		// advertises for the format that Vulkan imports, in one request.
		let egl_formats = {
			use smithay::backend::egl::EGLDisplay;
			let fd = std::fs::OpenOptions::new().read(true).write(true).open(&node).unwrap();
			// SAFETY: the display owns its GBM device; both live for this block.
			let display = unsafe { EGLDisplay::new(GbmDevice::new(fd).unwrap()) }.unwrap();
			crate::egl::context(&display, None)
				.unwrap()
				.dmabuf_render_formats()
				.clone()
		};
		let compositor_modifiers = |fourcc: Fourcc| -> Vec<Modifier> {
			egl_formats
				.iter()
				.filter(|f| f.code == fourcc && importable.contains(fourcc as u32, u64::from(f.modifier)))
				.map(|f| f.modifier)
				.collect()
		};

		let mut failures = Vec::new();
		let mut checked = 0;
		for (fourcc, vk_format) in [
			(Fourcc::Abgr8888, vk::Format::R8G8B8A8_UNORM),
			(Fourcc::Xrgb8888, vk::Format::B8G8R8A8_UNORM),
		] {
			// Every modifier Vulkan can sample this format with, as the
			// compositor's renderer advertises them.
			let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
			let mut properties = vk::FormatProperties2::default().push(&mut list);
			// SAFETY: plain physical-device queries with a correctly sized array.
			unsafe {
				context.instance().get_physical_device_format_properties2(
					context.physical_device(),
					vk_format,
					&mut properties,
				)
			};
			let mut modifiers =
				vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
			let mut list =
				vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut modifiers);
			let mut properties = vk::FormatProperties2::default().push(&mut list);
			// SAFETY: as above.
			unsafe {
				context.instance().get_physical_device_format_properties2(
					context.physical_device(),
					vk_format,
					&mut properties,
				)
			};
			let sampled: Vec<Modifier> = modifiers
				.iter()
				.filter(|m| importable.contains(fourcc as u32, m.drm_format_modifier))
				.map(|m| Modifier::from(m.drm_format_modifier))
				.collect();
			let compositor = compositor_modifiers(fourcc);
			eprintln!(
				"{fourcc:?}: compositor modifiers {:x?}",
				compositor.iter().map(|m| u64::from(*m)).collect::<Vec<_>>()
			);
			if compositor.is_empty() {
				failures.push(format!("{fourcc:?}: no EGL render modifier is importable"));
			}
			let requests = sampled
				.into_iter()
				.map(|modifier| (vec![modifier], false))
				.chain((!compositor.is_empty()).then_some((compositor, true)));
			for (request, is_compositor) in requests {
				let Ok(buffer) = allocator.create_buffer(SIZE, SIZE, fourcc, &request) else {
					if is_compositor {
						failures.push(format!(
							"{fourcc:?}: GBM cannot allocate the compositor request {request:?}"
						));
					}
					eprintln!("{fourcc:?} {request:?}: GBM cannot allocate; skipped");
					continue;
				};
				let dmabuf = smithay::backend::allocator::dmabuf::AsDmabuf::export(&buffer).unwrap();
				let frame = ExportedFrame::from_dmabuf(
					&dmabuf,
					0,
					Arc::new(AtomicBool::new(false)),
					FrameColorSpace::Srgb,
					None,
				);
				if !is_compositor && request.len() == 1 && frame.modifier != u64::from(request[0]) {
					// NVIDIA's GBM answers a linear-only request with an implicit
					// modifier. Explicit single-modifier probes can be skipped;
					// the compositor request must allocate an importable buffer.
					eprintln!(
						"{fourcc:?} {request:?}: GBM substituted modifier {:#018x}; skipped",
						frame.modifier
					);
					continue;
				}
				if !importable.contains(fourcc as u32, frame.modifier) {
					failures.push(format!(
						"{fourcc:?} {request:?}: GBM substituted unsupported modifier {:#018x}",
						frame.modifier
					));
					continue;
				}
				let desc = DmabufDesc::from_frame(&frame).unwrap();
				let mut fd_memory = vk::MemoryFdPropertiesKHR::default();
				// SAFETY: the fd is open for the frame's lifetime.
				unsafe {
					fd_props.get_memory_fd_properties(
						vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
						desc.planes()[0].0.as_raw_fd(),
						&mut fd_memory,
					)
				}
				.unwrap();
				checked += 1;
				let result = encoder.codec.device().import(&desc).map(|_| ());
				let planes: Vec<_> = frame
					.planes()
					.map(|plane| crate::session::stream::video::pipeline::dmabuf::DmaBufPlane {
						fd: plane.fd.as_raw_fd(),
						offset: plane.offset,
						stride: plane.stride,
						modifier: frame.modifier,
					})
					.collect();
				let conventional_result = conventional.import(SIZE, SIZE, vk_format, &planes).map(|_| ());
				let line = format!(
					"{fourcc:?} {} -> modifier {:#018x}: fd memory types {:#x}: conventional {}, PyroWave {}",
					if is_compositor {
						"compositor request"
					} else {
						"single request"
					},
					frame.modifier,
					fd_memory.memory_type_bits,
					match &conventional_result {
						Ok(()) => "imported".to_string(),
						Err(e) => format!("FAILED {e}"),
					},
					match &result {
						Ok(()) => "imported".to_string(),
						Err(e) => format!("FAILED {}", e.message),
					}
				);
				eprintln!("{line}");
				if result.is_err() || conventional_result.is_err() {
					failures.push(line);
				}
			}
		}
		assert!(checked > 0, "no compositor format could be allocated");
		assert!(failures.is_empty(), "Compositor imports failed: {failures:#?}");
	}
}
