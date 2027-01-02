//! Conventional-codec encoder input processing.
//!
//! Converts the captured RGB DMA-BUF into the encoder's YCbCr input in a single
//! compute dispatch, plus one buffer-to-image copy where the shader cannot
//! write that input itself. The dispatch can also
//! composite the compositor cursor and a Steam notification while sampling the
//! source, which lets a fullscreen direct export keep its zero-render path
//! while those layers stay part of the encoded picture (see
//! `compositor/cursor.rs`). This is the only RGB-to-YCbCr path of the
//! conventional codecs.
//!
//! Three extents are kept apart:
//!
//! * the *frame* extent is the negotiated stream size (what the client shows);
//! * the *conversion* extent is the frame rounded up to the encoder's block
//!   alignment (see [`conversion_extent`]) and is what the copy writes into
//!   the encoder input image, whose own (coded) extent is at least as large.
//!   Pixels past the frame replicate its nearest edge pixel, so alignment
//!   padding is deterministic and cheap to encode; codec cropping metadata
//!   written by the encoder hides it;
//! * the *buffer* extent rounds the conversion extent up to whole 4x2 blocks
//!   so every 32-bit output word belongs to exactly one shader invocation
//!   (see [`Layout`]). Those extra samples are never copied.
//!
//! The work is scheduled for latency:
//!
//! * each invocation writes whole 32-bit words for a 4x2 pixel block, so no
//!   atomics and no buffer clear are needed;
//! * the submission prefers the device's dedicated compute family, which on
//!   AMD runs concurrently with a game's graphics queue instead of waiting
//!   behind its frames (a GPU-bound game otherwise delays every conversion by
//!   roughly a frame and caps the stream frame rate);
//! * conversion GPU time is measured with timestamps when supported.
//!
//! Every converter verifies its own output on the GPU against [`reference`]
//! when it is created (see [`InputConverter::new_with_packing`]), so a driver that
//! miscompiles the shader fails the stream setup with a precise error instead
//! of streaming corrupted colors.

mod gpu;
mod layer_texture;
mod layout;
mod luminance;
mod output;
mod pipeline;
pub(crate) mod reference;
mod self_check;
mod stats;
#[cfg(test)]
mod tests;
mod true_hdr;

use ash::vk::{self, TaggedStructure};
use pixelforge::VideoContext;

use self::gpu::{allocate, barrier, color_range, creating, transition};
use self::layer_texture::LayerTexture;
use self::layout::color_space_code;
pub(crate) use self::layout::{ChromaSiting, ColorSpace, ConvertFormat, Layout, conversion_extent, format_label};
pub(super) use self::luminance::LuminanceSample;
use self::luminance::LuminanceSlot;
pub(super) use self::luminance::pq_code;
use self::output::{BufferWriter, external_buffer_handoff};
use self::pipeline::{ConvertPipeline, PlaneViews, PushConstants, SampledView, dispatchable, workgroups};
use self::self_check::self_check_external_planes;
#[cfg(test)]
pub(super) use self::self_check::self_check_sources_destroyed;
pub(crate) use self::self_check::{SelfCheckFailure, check_packed_luminance, self_check};
pub(crate) use self::stats::ConvertWindow;
use super::super::format::TransferFunction;
use super::dmabuf::DmaBufImport;
use crate::session::auto_hdr::{AutoHdrParameters, HLG_REFERENCE_PEAK_NITS, SdrToHdr};
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace, MAX_OVERLAYS, OverlayImage, fit_viewport};
use true_hdr::{ProcessError, TrueHdr};

/// Probe both SDR sample ranges and, at 10 bits, the PQ sample ranges.
pub(crate) fn check_packed_chroma(
	context: &VideoContext,
	mode: ConversionQueueMode,
	format: ConvertFormat,
) -> Result<(), SelfCheckFailure> {
	use ColorSpace::{Bt709, Bt2020};
	let colors: &[_] = if format.bit_depth() == 10 {
		&[(Bt709, false), (Bt709, true), (Bt2020, false), (Bt2020, true)]
	} else {
		&[(Bt709, false), (Bt709, true)]
	};
	self_check::check(context, mode, format, colors, true)
}

/// Verify the optional runtime's launch environment without loading vendor code.
pub(crate) fn true_hdr_environment() -> Option<Result<(), String>> {
	true_hdr::configured_library().map(|library| library.map(|_| ()))
}

/// Pixels per shader invocation in the image shaders (one 2x2 block).
const DIRECT_BLOCK_SIZE: u32 = 2;
/// Invocations per workgroup in each dimension (`local_size_x/y`).
const GROUP_SIZE: u32 = 8;

/// Longest wait for one conversion or copy. A conversion takes well under a
/// millisecond; this only bounds a GPU that stopped without reporting device
/// loss, so the encode thread reports the stall instead of hanging (the same
/// bound as the VA-API and NVENC slot waits).
const GPU_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// GPU timestamps are sampled on one in this many conversions, so that steady
/// submissions skip query resets, timestamp flushes and readbacks while
/// five-second averages stay representative.
const TIMESTAMP_STRIDE: u64 = 16;

/// Queue preference for the conversion submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversionQueueMode {
	/// Dedicated compute family when the device exposes one, else graphics.
	#[default]
	Auto,
	/// The graphics-capable family Pixelforge uses for its own work.
	Graphics,
	/// Require the dedicated compute family; falls back to graphics if absent.
	Compute,
}

/// Where a late-composition layer's texels come from.
pub(crate) enum LayerInput<'a> {
	/// CPU texels, uploaded once per content generation.
	Pixels(&'a OverlayImage),
	/// An imported client DMA-BUF, read in place like the game source.
	Imported {
		import: &'a DmaBufImport,
		format: vk::Format,
		first_use: bool,
		/// Ignore the alpha channel (X formats).
		opaque: bool,
	},
}

/// One layer composited over the source, at `(x, y)` in output pixels.
pub(crate) struct Layer<'a> {
	pub input: LayerInput<'a>,
	pub x: i32,
	pub y: i32,
	pub width: u32,
	pub height: u32,
	pub opacity: f32,
}

/// Layers bottom to top (notification, cursor).
pub(crate) type Layers<'a> = [Option<Layer<'a>>; MAX_OVERLAYS];

/// Where the converted planes go, for each encoder backend.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
	/// A multi-planar image addressed by plane aspects, and the layout it is
	/// in before the conversion and must be left in afterwards.
	///
	/// When `storage_views` is `Some([plane0, plane1])`, the image supports
	/// direct compute `STORAGE` writes into its per-plane views and
	/// `TRANSFER_SRC` for static-scene slot replication, bypassing the
	/// intermediate staging buffer copy.
	Image {
		image: vk::Image,
		layout: vk::ImageLayout,
		storage_views: Option<[vk::ImageView; 2]>,
	},
	/// One single-plane image per output plane, imported from memory another
	/// driver owns (the DMA-BUF layers of a VA-API surface). Their content is
	/// replaced: each is acquired from `QUEUE_FAMILY_FOREIGN_EXT` without
	/// preserving it and released back in `GENERAL` once written. The VA
	/// driver is not the Vulkan driver, so `QUEUE_FAMILY_EXTERNAL` (same
	/// device and driver identity) would not cover the hand-off; the context
	/// must have `VK_EXT_queue_family_foreign` enabled.
	///
	/// With `storage_views`, views of the two planes in their own normalized
	/// formats, the shader writes the images itself, and they can also be a
	/// transfer source; without them they receive a copy.
	ExternalPlanes {
		images: [vk::Image; 2],
		count: usize,
		storage_views: Option<[vk::ImageView; 2]>,
	},
	/// A buffer with exactly this converter's [`Layout`] that another API of
	/// the same driver reads in place (an NVENC input buffer that CUDA
	/// imported from an opaque FD). The shader writes it between an acquire
	/// from and a release to `QUEUE_FAMILY_EXTERNAL`: the external reader
	/// observes the write only through that release (and the host's fence
	/// wait). The acquire does not preserve the previous content, which the
	/// conversion replaces entirely. Its usage includes `STORAGE_BUFFER`,
	/// `TRANSFER_SRC` and `TRANSFER_DST`.
	Buffer { buffer: vk::Buffer },
}

impl Target {
	/// A Pixelforge encoder input slot, using its per-plane `STORAGE` views
	/// for direct conversion when the driver supports them.
	pub(crate) fn encoder_input_slot(slot: &pixelforge::InputSlot) -> Self {
		Self::Image {
			image: slot.image(),
			layout: vk::ImageLayout::VIDEO_ENCODE_SRC_KHR,
			storage_views: slot.storage_views(),
		}
	}
}

/// The queue family a captured DMA-BUF is acquired from. Its producer (a
/// game's GL or Vulkan driver, XWayland, the compositor's EGL) is generally
/// not this Vulkan driver, which `QUEUE_FAMILY_FOREIGN_EXT` describes;
/// `QUEUE_FAMILY_EXTERNAL` only covers the same device and driver identity
/// and remains the fallback on a driver without `VK_EXT_queue_family_foreign`.
fn dmabuf_producer_family(has_queue_family_foreign: bool) -> u32 {
	if has_queue_family_foreign {
		vk::QUEUE_FAMILY_FOREIGN_EXT
	} else {
		vk::QUEUE_FAMILY_EXTERNAL
	}
}

/// Result of one conversion; the source is no longer read by the GPU.
pub(crate) struct ConvertOutcome {
	/// Measured GPU execution time of the conversion and copy, if supported.
	pub gpu_ns: Option<u64>,
	pub(super) luminance: Option<LuminanceSample>,
}

/// Where the latest completed conversion lives, for static-scene recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastOutput {
	/// No completed conversion yet (or a conversion is in progress / failed).
	None,
	/// Held in `InputConverter::output_buffer`.
	Buffer,
	/// Held directly in this encoder input image (which carries `TRANSFER_SRC`).
	DirectImage { image: vk::Image, layout: vk::ImageLayout },
	/// Held in the images of a [`Target::ExternalPlanes`], released to their
	/// other driver.
	ExternalPlanes { images: [vk::Image; 2], count: usize },
	/// Held in the buffer of a [`Target::Buffer`], released to its other API.
	ExternalBuffer(vk::Buffer),
}

/// The sampled source of one conversion.
struct SourceBinding {
	image: vk::Image,
	view: vk::ImageView,
	extent: (u32, u32),
	/// Scale the whole source onto the frame instead of sampling 1:1.
	scaled: bool,
	/// First use of an imported (EXCLUSIVE, external) image: acquire it.
	first_use: bool,
}

/// What a converter converts, fixed for its lifetime.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConverterConfig {
	pub queue: ConversionQueueMode,
	/// Size of the captures and of the picture the client shows.
	pub frame: (u32, u32),
	/// Size written into the encoder input (see [`conversion_extent`]).
	pub extent: (u32, u32),
	pub format: ConvertFormat,
	/// Row alignment of the output, in bytes.
	pub row_alignment: u32,
	pub color_space: ColorSpace,
	pub full_range: bool,
}

/// Where a recorded conversion goes.
#[derive(Clone, Copy)]
enum Output {
	/// The planes of an encoder input image, written by the shader.
	Image {
		image: vk::Image,
		layout: vk::ImageLayout,
		views: [vk::ImageView; 2],
	},
	/// The images of a [`Target::ExternalPlanes`], written by the shader.
	ExternalPlanes {
		images: [vk::Image; 2],
		count: usize,
		views: [vk::ImageView; 2],
	},
	/// A PQ RGB image shared with the PyroWave Vulkan device.
	ExternalRgb {
		image: vk::Image,
		view: vk::ImageView,
		first_use: bool,
	},
	/// The buffer of a [`Target::Buffer`], written by the shader.
	ExternalBuffer(vk::Buffer),
	/// The output buffer, copied into the target.
	Copy(Target),
	/// The output buffer, read by the host (self-check).
	Host,
}

/// The layers of one conversion, ready to be bound.
struct PreparedLayers {
	rect: [[i32; 4]; MAX_OVERLAYS],
	opacity: [f32; MAX_OVERLAYS],
	opaque: [u32; MAX_OVERLAYS],
	views: [SampledView; MAX_OVERLAYS],
	/// Client images to acquire, and whether this is their first use.
	imported: [Option<(vk::Image, bool)>; MAX_OVERLAYS],
}

pub(crate) struct InputConverter {
	context: VideoContext,
	queue: vk::Queue,
	queue_family: u32,
	/// The queue family captured DMA-BUFs are acquired from (see
	/// [`dmabuf_producer_family`]).
	producer_family: u32,
	/// Whether conversion runs on a dedicated compute family.
	pub(crate) async_compute: bool,
	/// Frame (logical) extent.
	width: u32,
	height: u32,
	layout: Layout,
	packed: bool,
	color_space: ColorSpace,
	full_range: bool,
	sdr_white_nits: f32,
	chroma_siting: ChromaSiting,
	sampler: vk::Sampler,
	/// Writes `output_buffer` or a [`Target::Buffer`].
	pipeline: ConvertPipeline,
	/// Writes two-plane targets that expose per-plane `STORAGE` views, bypassing
	/// `output_buffer` and its copy.
	direct: Option<ConvertPipeline>,
	/// The same for the images of a [`Target::ExternalPlanes`], after
	/// [`Self::write_external_planes`]; without it they receive a copy.
	external: Option<ConvertPipeline>,
	/// Created when a conversion first needs it.
	output_buffer: vk::Buffer,
	output_memory: vk::DeviceMemory,
	/// Host mapping of `output_memory` for self-check converters, else null.
	readback: *const u8,
	/// Where the last completed conversion is stored for static-scene recovery,
	/// and where the submitted one will be.
	last_output: LastOutput,
	pending_output: LastOutput,
	/// Upload textures for CPU-texel layers, one per layer slot.
	layer_textures: Vec<LayerTexture>,
	/// Views of this conversion's source and imported layers. Every import
	/// lives for one conversion (see `DmaBufImporter`), so its views are
	/// destroyed once the conversion has completed.
	transient_views: Vec<vk::ImageView>,
	command_pool: vk::CommandPool,
	command_buffer: vk::CommandBuffer,
	/// Signaled when each submission finishes on the GPU, letting Vulkan Video
	/// encodes chain directly onto conversion without a CPU round-trip.
	timeline: vk::Semaphore,
	/// Value the last submission signals (0 before the first one).
	timeline_value: u64,
	/// Work submitted by this converter may never finish, normally because a
	/// wait ran out [`GPU_WAIT_TIMEOUT`]: the command buffer is still pending, so
	/// every later submission fails without touching it. Whoever owns something
	/// the work uses (sources, layers, targets) must keep it instead of freeing
	/// it.
	pub(super) stalled: bool,
	/// Null when the queue family has no timestamps.
	query_pool: vk::QueryPool,
	timestamp_period_ns: f64,
	conversions: u64,
	/// Whether the pending conversion writes timestamps into `query_pool`.
	pending_timestamp: bool,
	luminance: Option<LuminanceSlot>,
	pending_luminance: bool,
	true_hdr: Option<TrueHdr>,
	/// The source transfer of a frame that TrueHDR expands.
	true_hdr_gamma: Option<u32>,
	/// How that frame is converted if the effect fails on it. `None` drops it:
	/// the backend was requested explicitly, or this GPU has no usable ITM.
	true_hdr_fallback: Option<ColorSpace>,
	/// Why the effect failed on a frame. This converter does not use it again.
	true_hdr_error: Option<String>,
	/// Whether inverse tone mapping gives the right colors on this GPU, as far
	/// as the self-check of this converter tells.
	itm_usable: bool,
}

impl InputConverter {
	/// Create a converter for encoder input.
	///
	/// Before returning, a small converter with the same queue and output
	/// format converts a fixed pattern with partial blocks and edge padding
	/// and its output is compared with [`reference`]; a mismatch is returned
	/// as an error that locates the defect, since every frame would be
	/// corrupted the same way.
	#[cfg(test)]
	pub(crate) fn new(context: VideoContext, config: ConverterConfig) -> Result<Self, ConverterError> {
		Self::new_with_packing(context, config, false)
	}

	pub(super) fn new_with_packing(
		context: VideoContext,
		config: ConverterConfig,
		packed: bool,
	) -> Result<Self, ConverterError> {
		let mut converter =
			Self::create_inner(context.clone(), config, false, packed, false).map_err(ConverterError::Create)?;
		converter.itm_usable = match self_check::check_stream(&context, config, packed)? {
			Ok(()) => true,
			Err(error) => {
				tracing::warn!(
					target: "moonshine_core::auto_hdr",
					%error,
					"Inverse tone mapping gives wrong colors on this GPU; the stream shows SDR games as SDR"
				);
				false
			},
		};
		Ok(converter)
	}

	/// With `readback`, the output is converted into host-visible memory instead
	/// of an encoder's input.
	#[cfg(test)]
	fn create(context: VideoContext, config: ConverterConfig, readback: bool) -> Result<Self, String> {
		Self::create_inner(context, config, readback, false, false)
	}

	fn create_inner(
		context: VideoContext,
		config: ConverterConfig,
		readback: bool,
		packed: bool,
		rgb: bool,
	) -> Result<Self, String> {
		let ((width, height), extent) = (config.frame, config.extent);
		if width == 0 || height == 0 || extent.0 < width || extent.1 < height {
			return Err(format!(
				"conversion extent {}x{} does not cover the {width}x{height} frame",
				extent.0, extent.1
			));
		}
		let layout = Layout::aligned(config.format, extent, config.row_alignment)?;
		let blocks = if rgb {
			(width, height)
		} else if packed {
			if !config.format.subsampled()
				|| crate::session::stream::video::packed_chroma::coded_extent(width, height) != Some(extent)
			{
				return Err("packed full chroma requires its exact NV12 or P010 coded extent".into());
			}
			(extent.0 / 8, extent.1 / 2)
		} else {
			layout.blocks
		};
		let limits = context.device_properties().limits;
		if layout.size > u64::from(limits.max_storage_buffer_range) {
			return Err(format!(
				"{:?} {}x{} needs a {} byte storage buffer; this GPU addresses at most {}",
				config.format, extent.0, extent.1, layout.size, limits.max_storage_buffer_range
			));
		}
		if !dispatchable(&limits, blocks) {
			let groups = workgroups(blocks);
			return Err(format!(
				"{}x{} needs {}x{} workgroups; this GPU dispatches at most {}x{}",
				extent.0,
				extent.1,
				groups.0,
				groups.1,
				limits.max_compute_work_group_count[0],
				limits.max_compute_work_group_count[1]
			));
		}
		let queue = ConversionQueue::select(&context, config.queue, !readback);
		let mut converter = Self {
			queue: queue.queue,
			queue_family: queue.family,
			producer_family: dmabuf_producer_family(context.has_queue_family_foreign()),
			async_compute: queue.dedicated_compute,
			width,
			height,
			layout,
			packed,
			color_space: config.color_space,
			full_range: config.full_range,
			sdr_white_nits: 203.0,
			chroma_siting: ChromaSiting::Center,
			sampler: vk::Sampler::null(),
			pipeline: if rgb {
				ConvertPipeline::to_rgb(&context, blocks)?
			} else if packed {
				ConvertPipeline::to_packed_chroma(&context, blocks, false)?
			} else {
				ConvertPipeline::to_buffer(&context, blocks, false)?
			},
			direct: None,
			external: None,
			output_buffer: vk::Buffer::null(),
			output_memory: vk::DeviceMemory::null(),
			readback: std::ptr::null(),
			last_output: LastOutput::None,
			pending_output: LastOutput::None,
			layer_textures: Vec::with_capacity(MAX_OVERLAYS),
			transient_views: Vec::new(),
			command_pool: vk::CommandPool::null(),
			command_buffer: vk::CommandBuffer::null(),
			timeline: vk::Semaphore::null(),
			timeline_value: 0,
			stalled: false,
			query_pool: vk::QueryPool::null(),
			timestamp_period_ns: f64::from(limits.timestamp_period),
			conversions: 0,
			pending_timestamp: false,
			luminance: None,
			pending_luminance: false,
			true_hdr: None,
			true_hdr_gamma: None,
			true_hdr_fallback: None,
			true_hdr_error: None,
			itm_usable: true,
			context,
		};
		// Partially created objects are released by Drop on error.
		converter.create_resources(queue.timestamps)?;
		if readback {
			converter.ensure_output_buffer(true)?;
		} else if !packed && !rgb && layout.plane_count() == 2 {
			let blocks = (
				extent.0.div_ceil(DIRECT_BLOCK_SIZE),
				extent.1.div_ceil(DIRECT_BLOCK_SIZE),
			);
			if dispatchable(&limits, blocks) {
				converter.direct = Some(ConvertPipeline::to_image(
					&converter.context,
					&layout.info,
					PlaneViews::Integer,
					blocks,
					false,
				)?);
			}
		}
		// 1x1 placeholders keep the layer bindings valid without layers.
		for _ in 0..MAX_OVERLAYS {
			converter
				.layer_textures
				.push(LayerTexture::new(&converter.context, (1, 1))?);
		}
		Ok(converter)
	}

	pub(super) fn new_rgb(context: VideoContext, extent: (u32, u32)) -> Result<Self, String> {
		Self::create_inner(
			context,
			ConverterConfig {
				queue: ConversionQueueMode::Auto,
				frame: extent,
				extent,
				format: ConvertFormat::P010,
				row_alignment: 4,
				color_space: ColorSpace::Bt2020,
				full_range: true,
			},
			false,
			false,
			true,
		)
	}

	/// Install the diagnostic variants before the first conversion. On failure
	/// keep the original descriptors and pipelines available for base HDR.
	pub(super) fn enable_luminance(&mut self) -> Result<(), String> {
		assert_eq!(self.timeline_value, 0);
		assert!(self.luminance.is_none());
		if self.layout.info.luma_bytes != 2 || self.width.checked_mul(self.height).is_none() {
			return Err("luminance measurement requires addressable 10-bit frames".into());
		}
		let mut slot = LuminanceSlot::new(&self.context)?;
		let device = self.context.device();
		let blocks = self.pipeline.blocks;
		let pipeline = if self.packed {
			ConvertPipeline::to_packed_chroma(&self.context, blocks, true)
		} else {
			ConvertPipeline::to_buffer(&self.context, blocks, true)
		};
		let mut buffer = match pipeline {
			Ok(buffer) => buffer,
			Err(error) => {
				// SAFETY: the new slot has never been submitted.
				unsafe { slot.destroy(device) };
				return Err(error);
			},
		};
		let mut image_pipelines = [None, None];
		for ((current, views), replacement) in [
			(&self.direct, PlaneViews::Integer),
			(&self.external, PlaneViews::Normalized),
		]
		.into_iter()
		.zip(&mut image_pipelines)
		{
			let Some(current) = current else { continue };
			match ConvertPipeline::to_image(&self.context, &self.layout.info, views, current.blocks, true) {
				Ok(pipeline) => *replacement = Some(pipeline),
				Err(error) => {
					// SAFETY: the replacements and slot have never been submitted.
					unsafe {
						for pipeline in image_pipelines.iter_mut().flatten() {
							pipeline.destroy(device);
						}
						buffer.destroy(device);
						slot.destroy(device);
					}
					return Err(error);
				},
			}
		}
		let [direct, external] = image_pipelines;
		// SAFETY: no conversion has been submitted. The new pipelines and
		// their descriptor buffers are owned by this converter until teardown.
		unsafe {
			buffer.bind_luminance(device, slot.gpu);
			if self.output_buffer != vk::Buffer::null() {
				buffer.bind_output_buffer(device, self.output_buffer);
			}
			self.pipeline.destroy(device);
			for old in self.direct.iter_mut().chain(&mut self.external) {
				old.destroy(device);
			}
			for pipeline in direct.iter().chain(&external) {
				pipeline.bind_luminance(device, slot.gpu);
			}
		}
		self.pipeline = buffer;
		self.direct = direct;
		self.external = external;
		self.luminance = Some(slot);
		Ok(())
	}

	fn create_resources(&mut self, timestamps: bool) -> Result<(), String> {
		let device = self.context.device();
		let mut timeline_type = vk::SemaphoreTypeCreateInfo::default()
			.semaphore_type(vk::SemaphoreType::TIMELINE)
			.initial_value(0);
		// SAFETY: every handle below is created on this converter's device and
		// stored immediately so Drop destroys it on any later error.
		unsafe {
			self.sampler = device
				.create_sampler(
					&vk::SamplerCreateInfo::default()
						// texelFetch (1:1 sampling) ignores filtering; the
						// scaled path samples bilinearly.
						.mag_filter(vk::Filter::LINEAR)
						.min_filter(vk::Filter::LINEAR)
						.address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
						.address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
						.address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
						.unnormalized_coordinates(false),
					None,
				)
				.map_err(creating("sampler"))?;
			self.command_pool = device
				.create_command_pool(
					&vk::CommandPoolCreateInfo::default()
						.flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
						.queue_family_index(self.queue_family),
					None,
				)
				.map_err(creating("command pool"))?;
			self.command_buffer = device
				.allocate_command_buffers(
					&vk::CommandBufferAllocateInfo::default()
						.command_pool(self.command_pool)
						.level(vk::CommandBufferLevel::PRIMARY)
						.command_buffer_count(1),
				)
				.map_err(creating("command buffer"))?[0];
			self.timeline = device
				.create_semaphore(&vk::SemaphoreCreateInfo::default().push(&mut timeline_type), None)
				.map_err(creating("timeline semaphore"))?;
			if timestamps {
				self.query_pool = device
					.create_query_pool(
						&vk::QueryPoolCreateInfo::default()
							.query_type(vk::QueryType::TIMESTAMP)
							.query_count(2),
						None,
					)
					.map_err(creating("timestamp query pool"))?;
			}
		}
		Ok(())
	}

	/// Lazily allocate the output buffer for buffer-based conversions
	/// (self-check readback, or encoder input images that the shader cannot
	/// write: packed 4:4:4 VA surfaces and drivers without per-plane `STORAGE`
	/// views).
	fn ensure_output_buffer(&mut self, readback: bool) -> Result<(), String> {
		if self.output_buffer != vk::Buffer::null() {
			return Ok(());
		}
		let device = self.context.device();
		// Host-cached system memory for the readback: the CPU reads every sample,
		// which is very slow from write-combined device memory.
		let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
		let memory: &[_] = if readback {
			&[host | vk::MemoryPropertyFlags::HOST_CACHED, host]
		} else {
			&[vk::MemoryPropertyFlags::DEVICE_LOCAL]
		};
		// SAFETY: handles are created on this converter's device and stored
		// immediately so Drop destroys them on any later error.
		unsafe {
			self.output_buffer = device
				.create_buffer(
					&vk::BufferCreateInfo::default()
						.size(self.layout.size)
						.usage(
							vk::BufferUsageFlags::STORAGE_BUFFER
								| vk::BufferUsageFlags::TRANSFER_SRC
								| if readback {
									// The self-check of image outputs reads them back here.
									vk::BufferUsageFlags::TRANSFER_DST
								} else {
									vk::BufferUsageFlags::empty()
								},
						)
						.sharing_mode(vk::SharingMode::EXCLUSIVE),
					None,
				)
				.map_err(creating("output buffer"))?;
			let requirements = device.get_buffer_memory_requirements(self.output_buffer);
			self.output_memory = allocate(&self.context, requirements, memory, "output memory")?;
			device
				.bind_buffer_memory(self.output_buffer, self.output_memory, 0)
				.map_err(creating("bind output memory"))?;
			if readback {
				self.readback = device
					.map_memory(self.output_memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
					.map_err(creating("map output memory"))?
					.cast();
			}
		}
		Ok(())
	}

	/// Write the images of [`Target::ExternalPlanes`] with the shader instead of
	/// copying into them. Its pipeline is created and its output on this GPU
	/// compared with [`reference`] here, before the first frame. If either
	/// fails, the images receive the copy, whose shader was checked when the
	/// converter was created.
	pub(crate) fn write_external_planes(&mut self, queue: ConversionQueueMode) {
		let prepared = self.create_external_pipeline().and_then(|pipeline| {
			match self_check_external_planes(&self.context, queue, self.layout.format) {
				Ok(()) => Ok(pipeline),
				Err(error) => {
					let mut pipeline = pipeline;
					// SAFETY: nothing was submitted with it.
					unsafe { pipeline.destroy(self.context.device()) };
					Err(error)
				},
			}
		});
		match prepared {
			Ok(pipeline) => self.external = Some(pipeline),
			Err(error) => tracing::warn!("Copying each frame into the encoder's input: {error}"),
		}
	}

	fn create_external_pipeline(&self) -> Result<ConvertPipeline, String> {
		let extent = self.layout.extent;
		let blocks = (
			extent.0.div_ceil(DIRECT_BLOCK_SIZE),
			extent.1.div_ceil(DIRECT_BLOCK_SIZE),
		);
		if self.layout.info.packed() || !dispatchable(&self.context.device_properties().limits, blocks) {
			return Err(format!(
				"no shader writes {:?} {}x{}",
				self.layout.format, extent.0, extent.1
			));
		}
		ConvertPipeline::to_image(&self.context, &self.layout.info, PlaneViews::Normalized, blocks, false)
	}

	/// The conversion buffer's plane layout.
	pub(crate) fn layout(&self) -> &Layout {
		&self.layout
	}

	pub(crate) fn set_color(&mut self, color_space: ColorSpace, full_range: bool, sdr_white_nits: f32) {
		self.color_space = color_space;
		self.full_range = full_range;
		self.sdr_white_nits = sdr_white_nits;
	}

	/// Select the 4:2:0 chroma position (ignored for 4:4:4 output). Both
	/// positions are verified by the creation-time self-check.
	pub(crate) fn set_chroma_siting(&mut self, siting: ChromaSiting) {
		self.chroma_siting = siting;
	}

	/// Convert `source` into `target`, the encoder's input image, compositing
	/// `layers` bottom to top, and wait for completion. On success no GPU work
	/// reads the source or any imported layer any more, and `target` is back
	/// in its layout.
	pub(super) fn clear_true_hdr(&mut self) {
		self.true_hdr_gamma = None;
		self.true_hdr_fallback = None;
	}

	pub(super) fn true_hdr_access_unknown(&self) -> bool {
		self.true_hdr_gamma.is_some() && self.stalled
	}

	pub(super) fn enable_true_hdr(
		&mut self,
		parameters: AutoHdrParameters,
		source: FrameColorSpace,
	) -> Result<(), String> {
		if !parameters.true_hdr_compatible() {
			return Err("TrueHDR needs a 400–2000 nit peak, default middle gray and 100% intensity".into());
		}
		let gamma = match source {
			FrameColorSpace::Srgb => 0,
			FrameColorSpace::Gamma22 => 1,
			FrameColorSpace::Bt1886 => 2,
			_ => return Err("TrueHDR needs an SDR RGB source".into()),
		};
		if self.true_hdr.is_none() {
			self.true_hdr = Some(TrueHdr::new(
				&self.context,
				self.queue_family,
				(self.width, self.height),
			)?);
		}
		self.true_hdr.as_mut().unwrap().configure(parameters)?;
		self.true_hdr_gamma = Some(gamma);
		Ok(())
	}

	pub(super) fn select_auto_hdr(
		&mut self,
		frame: &mut ExportedFrame,
		transfer: TransferFunction,
		true_hdr_failed: &mut bool,
	) -> Result<(), String> {
		self.clear_true_hdr();
		let Some(SdrToHdr::TrueHdr { parameters, fallback }) = frame.sdr_to_hdr else {
			frame.sdr_to_hdr = usable_expansion(frame.sdr_to_hdr, self.itm_usable);
			return Ok(());
		};
		let itm = usable_expansion(Some(SdrToHdr::VulkanItm(parameters)), self.itm_usable);
		*true_hdr_failed |= self.true_hdr_error.is_some();
		if *true_hdr_failed && fallback {
			frame.sdr_to_hdr = itm;
			return Ok(());
		}
		let selected = if let Some(error) = &self.true_hdr_error {
			Err(error.clone())
		} else if frame.scale_to_stream {
			Err("TrueHDR needs an output-sized game layer".into())
		} else {
			let mut effect = parameters;
			if transfer == TransferFunction::Hlg && parameters.true_hdr_compatible() {
				effect.peak_nits = effect.peak_nits.min(HLG_REFERENCE_PEAK_NITS);
			}
			self.enable_true_hdr(effect, frame.color_space)
		};
		match selected {
			Ok(()) => {
				self.true_hdr_fallback = itm
					.filter(|_| fallback)
					.map(|_| itm_color(parameters, transfer, frame.color_space));
				Ok(())
			},
			Err(error) if fallback => {
				tracing::warn!(target: "moonshine_core::auto_hdr", %error, backend = "vulkan_itm", "TrueHDR unavailable, using Vulkan ITM");
				*true_hdr_failed = true;
				frame.sdr_to_hdr = itm;
				Ok(())
			},
			Err(error) => Err(format!("Requested TrueHDR is unavailable: {error}")),
		}
	}

	/// After a conversion, make `frame` say what it was converted with: the
	/// effect can fail on a frame that was selected for it.
	pub(super) fn settle_auto_hdr(&self, frame: &mut ExportedFrame) {
		if let Some(SdrToHdr::TrueHdr { parameters, .. }) = frame.sdr_to_hdr
			&& self.true_hdr_gamma.is_none()
		{
			frame.sdr_to_hdr = Some(SdrToHdr::VulkanItm(parameters));
		}
	}

	/// The effect failed on a frame: give it up for the lifetime of this
	/// converter, whose current frame has not been converted yet.
	fn retire_true_hdr(&mut self, error: String) {
		tracing::warn!(
			target: "moonshine_core::auto_hdr",
			%error,
			falls_back = self.true_hdr_fallback.is_some(),
			"TrueHDR failed on a frame"
		);
		self.true_hdr_gamma = None;
		self.true_hdr = None;
		self.true_hdr_error = Some(error);
	}

	/// Write the expanded BT.2020/PQ RGB base and late layers to the image
	/// imported by PyroWave. The conversion and encode fences bracket ownership
	/// of this image on the two devices.
	pub(super) fn convert_to_external_rgb(
		&mut self,
		source: &DmaBufImport,
		format: vk::Format,
		layers: &Layers<'_>,
		image: vk::Image,
		view: vk::ImageView,
		first_use: bool,
	) -> Result<(), vk::Result> {
		let view_source = self
			.source_view(source, format)
			.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
		let source = SourceBinding {
			image: source.image(),
			view: view_source,
			extent: source.extent(),
			scaled: false,
			first_use: true,
		};
		let result = self.record_and_submit(&source, layers, Output::ExternalRgb { image, view, first_use });
		if result.is_err() && self.true_hdr.as_ref().is_some_and(TrueHdr::pending) {
			self.stalled = true;
		}
		if result.is_ok() {
			self.wait()?;
		}
		self.release_transient_views();
		result.map(|_| ())
	}

	pub(crate) fn convert(
		&mut self,
		source: &DmaBufImport,
		source_format: vk::Format,
		first_use: bool,
		scaled: bool,
		layers: &Layers<'_>,
		target: Target,
	) -> Result<ConvertOutcome, vk::Result> {
		let _ = self.submit_convert(source, source_format, first_use, scaled, layers, target)?;
		self.finish_convert()
	}

	/// Record and submit one conversion into `target` without waiting for GPU
	/// completion, returning the timeline point signaled once `target` is ready
	/// for encoding.
	///
	/// Callers **must** follow every `Ok` return with [`Self::finish_convert`]
	/// before dropping `source`, dropping any imported layer, releasing the
	/// source frame, or submitting another conversion.
	pub(crate) fn submit_convert(
		&mut self,
		source: &DmaBufImport,
		source_format: vk::Format,
		first_use: bool,
		scaled: bool,
		layers: &Layers<'_>,
		target: Target,
	) -> Result<pixelforge::TimelinePoint, vk::Result> {
		self.last_output = LastOutput::None;
		self.pending_output = LastOutput::None;
		let submitted = self
			.source_view(source, source_format)
			.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)
			.and_then(|view| {
				let source = SourceBinding {
					image: source.image(),
					view,
					extent: source.extent(),
					// A 1:1 source needs no filtering, whatever the frame asked.
					scaled: scaled && source.extent() != (self.width, self.height),
					first_use,
				};
				self.record_and_submit(&source, layers, self.output_for(target))
			});
		let submitted = submitted.map_err(|error| {
			if self.true_hdr.as_ref().is_some_and(TrueHdr::pending) {
				self.stalled = true;
				if error != vk::Result::TIMEOUT {
					return vk::Result::ERROR_DEVICE_LOST;
				}
			}
			error
		});
		match submitted {
			Ok(_) => {
				self.pending_output = match self.output_for(target) {
					Output::Image { image, layout, .. } => LastOutput::DirectImage { image, layout },
					Output::ExternalPlanes { images, count, .. } => LastOutput::ExternalPlanes { images, count },
					Output::ExternalBuffer(buffer) => LastOutput::ExternalBuffer(buffer),
					Output::Copy(_) | Output::Host => LastOutput::Buffer,
					Output::ExternalRgb { .. } => unreachable!(),
				};
			},
			Err(_) => self.release_transient_views(),
		}
		submitted
	}

	/// How `target` is written: directly where it and this GPU allow that.
	fn output_for(&self, target: Target) -> Output {
		match target {
			Target::Image {
				image,
				layout,
				storage_views: Some(views),
			} if self.direct.is_some() => Output::Image { image, layout, views },
			Target::ExternalPlanes {
				images,
				count,
				storage_views: Some(views),
			} if self.external.is_some() => Output::ExternalPlanes { images, count, views },
			Target::Buffer { buffer } => Output::ExternalBuffer(buffer),
			target => Output::Copy(target),
		}
	}

	/// Wait for the submission started by [`Self::submit_convert`], read its
	/// GPU timestamps, and destroy its transient source/layer views.
	pub(crate) fn finish_convert(&mut self) -> Result<ConvertOutcome, vk::Result> {
		let waited = self.wait();
		self.release_transient_views();
		let completed = std::mem::replace(&mut self.pending_output, LastOutput::None);
		let sampled = std::mem::take(&mut self.pending_timestamp);
		let luminance = std::mem::take(&mut self.pending_luminance);
		self.last_output = LastOutput::None;
		waited?;
		self.last_output = completed;
		Ok(ConvertOutcome {
			gpu_ns: sampled.then(|| self.read_timestamps()).flatten(),
			luminance: self.completed_luminance(luminance),
		})
	}

	/// Read only after the existing conversion wait completed successfully.
	fn completed_luminance(&self, measured: bool) -> Option<LuminanceSample> {
		let slot = self.luminance.as_ref().filter(|_| measured)?;
		// SAFETY: callers observed GPU completion, and enable_luminance
		// checked that width * height fits the counters.
		unsafe { slot.sample(self.width * self.height) }
	}

	/// Convert into the host-visible output buffer and wait (self-check).
	fn convert_to_host(&mut self, source: &SourceBinding, layers: &Layers<'_>) -> Result<(), vk::Result> {
		self.convert_and_wait(source, layers, Output::Host)
	}

	fn convert_and_wait(
		&mut self,
		source: &SourceBinding,
		layers: &Layers<'_>,
		output: Output,
	) -> Result<(), vk::Result> {
		let submitted = self.record_and_submit(source, layers, output);
		let waited = submitted.and_then(|_| self.wait());
		self.pending_timestamp = false;
		self.release_transient_views();
		waited
	}

	/// A view of `source` for the conversion being recorded; see
	/// [`Self::transient_views`].
	fn source_view(&mut self, source: &DmaBufImport, format: vk::Format) -> Result<vk::ImageView, String> {
		let info = vk::ImageViewCreateInfo::default()
			.image(source.image())
			.view_type(vk::ImageViewType::TYPE_2D)
			.format(format)
			.subresource_range(color_range());
		// SAFETY: `source` outlives the conversion, which destroys the view.
		let view =
			unsafe { self.context.device().create_image_view(&info, None) }.map_err(creating("source image view"))?;
		self.transient_views.push(view);
		Ok(view)
	}

	/// Destroy the views of the finished conversion. A stalled conversion may
	/// still read them, so they are left alone; the stream stops then.
	fn release_transient_views(&mut self) {
		if self.stalled {
			return;
		}
		while let Some(view) = self.transient_views.pop() {
			self.destroy_layer_view(view);
		}
	}

	/// Destroy a view the pipelines may have bound.
	fn destroy_layer_view(&mut self, view: vk::ImageView) {
		self.forget_view(view);
		// SAFETY: the conversion that used the view completed or was never
		// submitted, so no pending GPU work references it.
		unsafe { self.context.device().destroy_image_view(view, None) };
	}

	fn forget_view(&mut self, view: vk::ImageView) {
		self.pipeline.forget_view(view);
		for pipeline in self.direct.iter_mut().chain(&mut self.external) {
			pipeline.forget_view(view);
		}
	}

	/// Stage or import the content of every layer slot.
	fn prepare_layers(&mut self, layers: &Layers<'_>) -> Result<PreparedLayers, vk::Result> {
		let sampled = |view| (view, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
		let mut prepared = PreparedLayers {
			rect: [[0; 4]; MAX_OVERLAYS],
			opacity: [0.0; MAX_OVERLAYS],
			opaque: [0; MAX_OVERLAYS],
			// Placeholders: never sampled while the rectangle width is zero.
			views: std::array::from_fn(|slot| sampled(self.layer_textures[slot].views()[0])),
			imported: [None; MAX_OVERLAYS],
		};
		for (slot, layer) in layers.iter().enumerate() {
			let Some(layer) = layer else {
				continue;
			};
			let (Ok(width), Ok(height)) = (i32::try_from(layer.width), i32::try_from(layer.height)) else {
				return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
			};
			prepared.rect[slot] = [layer.x, layer.y, width, height];
			prepared.opacity[slot] = layer.opacity;
			match &layer.input {
				LayerInput::Pixels(image) => {
					if let Some(extent) = self.layer_textures[slot].grown((image.width, image.height)) {
						self.replace_layer_texture(slot, extent)
							.map_err(|_| vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
					}
					prepared.views[slot] = sampled(self.layer_textures[slot].stage(image));
				},
				LayerInput::Imported {
					import,
					format,
					first_use,
					opaque,
				} => {
					let view = self
						.source_view(import, *format)
						.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
					// Sampled in GENERAL (see `record_and_submit`).
					prepared.views[slot] = (view, vk::ImageLayout::GENERAL);
					prepared.imported[slot] = Some((import.image(), *first_use));
					prepared.opaque[slot] = u32::from(*opaque);
				},
			}
		}
		Ok(prepared)
	}

	fn replace_layer_texture(&mut self, slot: usize, extent: (u32, u32)) -> Result<(), String> {
		let texture = LayerTexture::new(&self.context, extent)?;
		let mut old = std::mem::replace(&mut self.layer_textures[slot], texture);
		for view in old.views() {
			self.forget_view(view);
		}
		// SAFETY: every conversion is waited for before the next one is prepared.
		unsafe { old.destroy(self.context.device()) };
		Ok(())
	}

	fn push_constants(&self, source: &SourceBinding, layers: &PreparedLayers, output: Output) -> PushConstants {
		let layout = &self.layout;
		let planes = match output {
			Output::Image { .. } => self.direct.as_ref(),
			Output::ExternalPlanes { .. } => self.external.as_ref(),
			_ => None,
		};
		let (output_format, luma_pitch, chroma_offset, chroma_pitch, blocks) = match planes {
			Some(pipeline) => (layout.extent.0, layout.extent.1, 0, 0, pipeline.blocks),
			None => (
				layout.info.code,
				layout.luma_pitch,
				layout.chroma_offset,
				layout.chroma_pitch,
				self.pipeline.blocks,
			),
		};
		let mut viewport: [u32; 4] = fit_viewport(source.extent, (self.width, self.height)).into();
		let mut itm_saturation = 1.0;
		let mut sdr_white_nits = self.sdr_white_nits;
		let mut scaled = source.scaled;
		if let ColorSpace::AutoHdr(itm) | ColorSpace::AutoHdrHlg(itm, _) = self.color_space {
			// ITM receives an output-sized composited base. The unused viewport
			// carries its curve within Vulkan's guaranteed 128-byte push range.
			scaled = false;
			sdr_white_nits = f32::from(itm.sdr_white_nits);
			itm_saturation = f32::from(itm.saturation_percent) * 0.01;
			viewport = [
				f32::from(if matches!(self.color_space, ColorSpace::AutoHdrHlg(..)) {
					itm.peak_nits.min(crate::session::auto_hdr::HLG_REFERENCE_PEAK_NITS)
				} else {
					itm.peak_nits
				}),
				f32::from(itm.middle_gray_nits),
				f32::from(itm.intensity_percent) * 0.01,
				f32::from(itm.contrast_percent) * 0.01,
			]
			.map(f32::to_bits);
		}
		PushConstants {
			width: self.width,
			height: self.height,
			// A source smaller than the frame (a capture that raced an extent
			// change) is edge-extended rather than read out of bounds.
			source_max_x: source.extent.0.min(self.width).max(1) - 1,
			source_max_y: source.extent.1.min(self.height).max(1) - 1,
			output_format,
			color_space: color_space_code(self.color_space),
			full_range: u32::from(self.full_range),
			sdr_white_nits,
			luma_pitch,
			chroma_offset,
			chroma_pitch,
			blocks_x: blocks.0,
			blocks_y: blocks.1,
			scaled: u32::from(scaled),
			chroma_siting: self.chroma_siting.code(),
			itm_saturation,
			layer_rect: layers.rect,
			layer_opacity: layers.opacity,
			layer_opaque: layers.opaque,
			viewport,
		}
	}

	/// Record and submit one conversion of `source` and `layers` into `output`.
	fn record_and_submit(
		&mut self,
		source: &SourceBinding,
		layers: &Layers<'_>,
		output: Output,
	) -> Result<pixelforge::TimelinePoint, vk::Result> {
		use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
		self.pending_luminance = false;
		if self.stalled {
			return Err(vk::Result::TIMEOUT);
		}
		if matches!(output, Output::Copy(_) | Output::Host) {
			self.ensure_output_buffer(false)
				.map_err(|_| vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
		}
		let layers = self.prepare_layers(layers)?;
		let hdr_source;
		let source = if let Some(gamma) = self.true_hdr_gamma {
			if source.scaled {
				return Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED);
			}
			hdr_source = match self.expand_true_hdr(source, gamma) {
				Ok(expanded) => expanded,
				Err(ProcessError::Vulkan(error)) => return Err(error),
				Err(ProcessError::Effect(error)) => {
					self.retire_true_hdr(error);
					self.color_space = self.true_hdr_fallback.ok_or(vk::Result::ERROR_UNKNOWN)?;
					// The finished upload acquired the capture and left it in GENERAL.
					SourceBinding {
						first_use: false,
						..*source
					}
				},
			};
			&hdr_source
		} else {
			source
		};
		let push = self.push_constants(source, &layers, output);
		let context = self.context.clone();
		let device = context.device();
		let cmd = self.command_buffer;
		let sampler = self.sampler;
		let luminance = self.luminance.as_ref().filter(|_| {
			matches!(
				self.color_space,
				ColorSpace::Bt2020
					| ColorSpace::SrgbToBt2020Pq
					| ColorSpace::Bt709LinearToBt2020Pq
					| ColorSpace::AutoHdr(_)
					| ColorSpace::AutoHdrHlg(..)
					| ColorSpace::Hlg(_)
			)
		});

		let (pipeline, output_views) = match (output, &mut self.direct, &mut self.external) {
			(Output::ExternalRgb { view, .. }, _, _) => (&mut self.pipeline, Some([view, vk::ImageView::null()])),
			(Output::Image { views, .. }, Some(direct), _) => (direct, Some(views)),
			(Output::ExternalPlanes { views, .. }, _, Some(external)) => (external, Some(views)),
			_ => (&mut self.pipeline, None),
		};
		// SAFETY: the previous submission was waited for, so nothing uses the
		// descriptor set; the views and buffers live until this one completed.
		unsafe {
			pipeline.bind_images(device, sampler, source.view, &layers.views, output_views);
			match output {
				Output::ExternalBuffer(buffer) => pipeline.bind_output_buffer(device, buffer),
				Output::Copy(_) | Output::Host => pipeline.bind_output_buffer(device, self.output_buffer),
				Output::Image { .. } | Output::ExternalPlanes { .. } | Output::ExternalRgb { .. } => {},
			}
		}

		// Both queries are free: every conversion is waited for before the next.
		let timestamps = self.query_pool != vk::QueryPool::null() && self.conversions.is_multiple_of(TIMESTAMP_STRIDE);
		self.conversions = self.conversions.wrapping_add(1);
		self.pending_timestamp = timestamps;

		// SAFETY: all handles belong to this device, and the command buffer is not
		// pending (the previous submission was waited for).
		unsafe {
			if timestamps && context.has_host_query_reset() {
				device.reset_query_pool(self.query_pool, 0, 2);
			}
			self.begin_commands(device)?;
			let true_hdr = self.true_hdr_gamma.and(self.true_hdr.as_ref());
			if let Some(true_hdr) = true_hdr {
				true_hdr.record_output(cmd);
			}
			if timestamps {
				if !context.has_host_query_reset() {
					device.cmd_reset_query_pool(cmd, self.query_pool, 0, 2);
				}
				device.cmd_write_timestamp(cmd, Stage::TOP_OF_PIPE, self.query_pool, 0);
			}

			let mut acquires = [vk::ImageMemoryBarrier::default(); 3 + MAX_OVERLAYS];
			let mut count = 0;
			let mut acquire = |image_barrier| {
				acquires[count] = image_barrier;
				count += 1;
			};
			acquire(self.acquire_client_image(source.image, source.first_use, Layout::SHADER_READ_ONLY_OPTIMAL));
			let mut buffer_acquire = None;
			match output {
				// Preserve untouched coded-extent padding past the conversion
				// extent by transitioning from `layout` rather than `UNDEFINED`.
				Output::Image { image, layout, .. } => acquire(transition(
					image,
					(layout, Layout::GENERAL),
					(Access::MEMORY_READ | Access::MEMORY_WRITE, Access::SHADER_WRITE),
				)),
				// Acquire without preserving: the shader replaces every texel the
				// encoder reads (the surface measures the conversion extent).
				Output::ExternalPlanes { images, count, .. } => {
					for &image in &images[..count] {
						acquire(output::acquire_foreign(
							image,
							self.queue_family,
							(Layout::UNDEFINED, Layout::GENERAL),
							Access::SHADER_WRITE,
						));
					}
				},
				Output::ExternalRgb { image, first_use, .. } => {
					let barrier = if first_use {
						transition(
							image,
							(Layout::UNDEFINED, Layout::GENERAL),
							(Access::empty(), Access::SHADER_WRITE),
						)
					} else {
						transition(
							image,
							(Layout::GENERAL, Layout::GENERAL),
							(Access::empty(), Access::SHADER_WRITE),
						)
						.src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
						.dst_queue_family_index(self.queue_family)
					};
					acquire(barrier);
				},
				Output::ExternalBuffer(buffer) => {
					buffer_acquire = Some(external_buffer_handoff(buffer, self.queue_family, Access::SHADER_WRITE)[0]);
				},
				Output::Copy(_) | Output::Host => {},
			}
			// Layers are other clients' buffers (e.g. XWayland's). Any layout
			// transition after the first acquire can make the driver treat the
			// buffer as written, and implicit sync then waits for the owner's
			// own pending reads, which queue behind a GPU-bound game. Sample
			// them in GENERAL with a memory dependency only.
			for (image, first_use) in layers.imported.into_iter().flatten() {
				acquire(self.acquire_client_image(image, first_use, Layout::GENERAL));
			}
			barrier(
				device,
				cmd,
				(Stage::ALL_COMMANDS, Stage::COMPUTE_SHADER),
				buffer_acquire.as_slice(),
				&acquires[..count],
			);
			for texture in &mut self.layer_textures {
				texture.record_upload(device, cmd);
			}

			// The previous conversion's copy (TRANSFER_READ of the output buffer)
			// completed before the CPU waited on it; no barrier is needed before
			// these writes.
			let pipeline = match (output, &self.direct, &self.external) {
				(Output::Image { .. }, Some(direct), _) => direct,
				(Output::ExternalPlanes { .. }, _, Some(external)) => external,
				_ => &self.pipeline,
			};
			if let Some(slot) = luminance {
				slot.record_clear(device, cmd);
			}
			pipeline.record_dispatch(device, cmd, &push);
			if let Some(slot) = luminance {
				slot.record_copy(device, cmd);
			}

			// The source returns to GENERAL for its next use; imported layers
			// already are in GENERAL.
			let release_source = transition(
				source.image,
				(Layout::SHADER_READ_ONLY_OPTIMAL, Layout::GENERAL),
				(Access::SHADER_READ, Access::MEMORY_READ | Access::MEMORY_WRITE),
			);
			let end = (Stage::COMPUTE_SHADER, Stage::BOTTOM_OF_PIPE);
			match output {
				Output::Image { image, layout, .. } => {
					let release_target = transition(
						image,
						(Layout::GENERAL, layout),
						(Access::SHADER_WRITE, Access::empty()),
					);
					barrier(device, cmd, end, &[], &[release_source, release_target]);
				},
				Output::ExternalPlanes { images, count, .. } => {
					let release = images.map(|image| {
						output::release_foreign(image, self.queue_family, Layout::GENERAL, Access::SHADER_WRITE)
					});
					let [first, second] = release;
					barrier(device, cmd, end, &[], &[release_source, first, second][..1 + count]);
				},
				Output::ExternalRgb { image, .. } => {
					let release = transition(
						image,
						(Layout::GENERAL, Layout::GENERAL),
						(Access::SHADER_WRITE, Access::empty()),
					)
					.src_queue_family_index(self.queue_family)
					.dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL);
					barrier(device, cmd, end, &[], &[release_source, release]);
				},
				Output::ExternalBuffer(buffer) => {
					let [_, release] = external_buffer_handoff(buffer, self.queue_family, Access::SHADER_WRITE);
					barrier(device, cmd, end, &[release], &[release_source]);
				},
				Output::Copy(target) => {
					self.record_copy(device, cmd, BufferWriter::Dispatch, target);
					barrier(device, cmd, end, &[], &[release_source]);
				},
				Output::Host => {
					self.record_host_read(device, cmd);
					barrier(device, cmd, end, &[], &[release_source]);
				},
			}
			if timestamps {
				device.cmd_write_timestamp(cmd, Stage::BOTTOM_OF_PIPE, self.query_pool, 1);
			}
			let wait = true_hdr.map(TrueHdr::ready);
			let measured = luminance.is_some();
			let result = self.submit_commands_after(device, wait);
			self.pending_luminance = measured && result.is_ok();
			if wait.is_some() && result.is_ok() {
				self.true_hdr.as_mut().unwrap().submitted();
			}
			result
		}
	}

	fn expand_true_hdr(&mut self, source: &SourceBinding, gamma: u32) -> Result<SourceBinding, ProcessError> {
		let acquire = self.acquire_client_image(
			source.image,
			source.first_use,
			vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
		);
		// SAFETY: the previous frame completed and this command buffer and the
		// source view live through both the Vulkan upload and CUDA completion.
		unsafe { self.begin_commands(self.context.device()) }.map_err(ProcessError::Vulkan)?;
		let placeholders = std::array::from_fn(|slot| {
			(
				self.layer_textures[slot].views()[0],
				vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
			)
		});
		let true_hdr = self.true_hdr.as_mut().unwrap();
		unsafe { true_hdr.record_upload(self.command_buffer, self.sampler, source, acquire, gamma, &placeholders) };
		true_hdr.process(self.queue, self.command_buffer)?;
		Ok(true_hdr.source())
	}

	/// The first use of an imported (EXCLUSIVE) DMA-BUF acquires it from its
	/// producer (`producer_family`); later uses start from the GENERAL layout the
	/// previous conversion left it in. The producer's image counts as GENERAL
	/// too: from UNDEFINED a driver may discard the pixels, and RADV resets
	/// their compression (DCC) on GPUs that keep it in the image.
	fn acquire_client_image(
		&self,
		image: vk::Image,
		first_use: bool,
		layout: vk::ImageLayout,
	) -> vk::ImageMemoryBarrier<'static> {
		use vk::{AccessFlags as Access, ImageLayout as Layout};
		if first_use {
			transition(image, (Layout::GENERAL, layout), (Access::empty(), Access::SHADER_READ))
				.src_queue_family_index(self.producer_family)
				.dst_queue_family_index(self.queue_family)
		} else {
			transition(
				image,
				(Layout::GENERAL, layout),
				(Access::MEMORY_READ | Access::MEMORY_WRITE, Access::SHADER_READ),
			)
		}
	}

	/// Start recording the converter's command buffer.
	///
	/// # Safety
	///
	/// The previous submission completed.
	unsafe fn begin_commands(&self, device: &ash::Device) -> Result<(), vk::Result> {
		let info = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
		// SAFETY: guaranteed by the caller.
		unsafe {
			device.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())?;
			device.begin_command_buffer(self.command_buffer, &info)
		}
	}

	/// End and submit the command buffer, signaling the timeline: an encode can
	/// wait for it on the GPU, and [`Self::wait`] on the CPU.
	///
	/// # Safety
	///
	/// [`Self::begin_commands`] started the recording.
	unsafe fn submit_commands(&mut self, device: &ash::Device) -> Result<pixelforge::TimelinePoint, vk::Result> {
		// SAFETY: the caller began this command buffer.
		unsafe { self.submit_commands_after(device, None) }
	}

	unsafe fn submit_commands_after(
		&mut self,
		device: &ash::Device,
		wait: Option<(vk::Semaphore, u64)>,
	) -> Result<pixelforge::TimelinePoint, vk::Result> {
		let value = self.timeline_value + 1;
		let command_buffers = [self.command_buffer];
		let semaphores = [self.timeline];
		let values = [value];
		let waits = wait.map(|(semaphore, _)| semaphore);
		let wait_values = wait.map(|(_, value)| value);
		let wait_stages = wait.map(|_| vk::PipelineStageFlags::ALL_COMMANDS);
		let mut timeline_info = vk::TimelineSemaphoreSubmitInfo::default()
			.signal_semaphore_values(&values)
			.wait_semaphore_values(wait_values.as_slice());
		let submit_info = vk::SubmitInfo::default()
			.command_buffers(&command_buffers)
			.wait_semaphores(waits.as_slice())
			.wait_dst_stage_mask(wait_stages.as_slice())
			.signal_semaphores(&semaphores)
			.push(&mut timeline_info);
		// SAFETY: guaranteed by the caller. Submitting through the context locks
		// the queue, which the encoder may use from another thread.
		unsafe {
			device.end_command_buffer(self.command_buffer)?;
			self.context.submit(self.queue, &[submit_info], vk::Fence::null())?;
		}
		self.timeline_value = value;
		Ok(pixelforge::TimelinePoint::new(self.timeline, value))
	}

	/// Wait for the last submission, at most [`GPU_WAIT_TIMEOUT`].
	/// `Err(vk::Result::TIMEOUT)` means the GPU stopped making progress without
	/// reporting device loss: the submission is still pending, so its command
	/// buffer must not be reused and the stream must stop (see
	/// `conversion_error` in the pipeline).
	fn wait(&mut self) -> Result<(), vk::Result> {
		let semaphores = [self.timeline];
		let values = [self.timeline_value];
		let info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
		// SAFETY: the timeline belongs to this device.
		let waited = unsafe {
			self.context
				.device()
				.wait_semaphores(&info, GPU_WAIT_TIMEOUT.as_nanos() as u64)
		};
		self.stalled |= waited == Err(vk::Result::TIMEOUT);
		waited
	}

	/// Record commands, submit them and wait for them.
	///
	/// # Safety
	///
	/// The commands `record` adds are valid on this converter's queue family, and
	/// what they use lives until this returns.
	unsafe fn run(&mut self, record: impl FnOnce(&Self, &ash::Device, vk::CommandBuffer)) -> Result<(), vk::Result> {
		if self.stalled {
			return Err(vk::Result::TIMEOUT);
		}
		let context = self.context.clone();
		let device = context.device();
		// SAFETY: guaranteed by the caller; every earlier submission was waited for.
		let result = unsafe {
			self.begin_commands(device).and_then(|()| {
				record(self, device, self.command_buffer);
				self.submit_commands(device)
			})
		}
		.and_then(|_| self.wait());
		if result.is_err_and(|error| error != vk::Result::TIMEOUT) {
			// A failed wait leaves the submission state unknown; idle the
			// queue before the command buffer is reused. A stalled GPU would
			// never go idle, and stops the stream instead.
			//
			// SAFETY: the queue belongs to this context, which locks it.
			let _ = unsafe { context.wait_queue_idle(self.queue) };
		}
		result
	}

	/// GPU time of the completed conversion that wrote timestamps.
	fn read_timestamps(&self) -> Option<u64> {
		let mut stamps = [0u64; 2];
		// SAFETY: both queries were written by the completed submission.
		unsafe {
			self.context
				.device()
				.get_query_pool_results(self.query_pool, 0, &mut stamps, vk::QueryResultFlags::TYPE_64)
		}
		.ok()?;
		Some((stamps[1].saturating_sub(stamps[0]) as f64 * self.timestamp_period_ns) as u64)
	}

	/// Host view of the last conversion of a self-check converter.
	fn readback(&self) -> &[u8] {
		assert!(!self.readback.is_null(), "not a readback converter");
		// SAFETY: the mapping covers the whole allocation (at least `size`
		// bytes) for the converter's lifetime; the last dispatch made its
		// writes host-visible and completed.
		unsafe { std::slice::from_raw_parts(self.readback, self.layout.size as usize) }
	}
}

/// The inverse tone mapping of a `source` frame into a stream of `transfer`.
fn itm_color(parameters: AutoHdrParameters, transfer: TransferFunction, source: FrameColorSpace) -> ColorSpace {
	match transfer {
		TransferFunction::Hlg => ColorSpace::AutoHdrHlg(parameters, source),
		_ => ColorSpace::AutoHdr(parameters),
	}
}

/// `expansion` without inverse tone mapping where that is not `usable`: the
/// game is then shown as the SDR it is.
fn usable_expansion(expansion: Option<SdrToHdr>, usable: bool) -> Option<SdrToHdr> {
	expansion.filter(|expansion| usable || !matches!(expansion, SdrToHdr::VulkanItm(_)))
}

/// The queue conversions are submitted to.
struct ConversionQueue {
	queue: vk::Queue,
	family: u32,
	dedicated_compute: bool,
	timestamps: bool,
}

impl ConversionQueue {
	/// The encoder input image is shared CONCURRENTLY by Pixelforge between its
	/// encode, transfer, compute and graphics families, so either family may
	/// write it.
	fn select(context: &VideoContext, mode: ConversionQueueMode, warn: bool) -> Self {
		// SAFETY: plain physical-device property query.
		let families = unsafe {
			context
				.instance()
				.get_physical_device_queue_family_properties(context.physical_device())
		};
		// Pixelforge's compute family is one without graphics when the device
		// has one; its graphics family is the graphics-and-compute family and
		// equals the compute family on devices without a dedicated one.
		let compute = context.compute_queue_family();
		let has_dedicated = families.get(compute as usize).is_some_and(|family| {
			family.queue_flags.contains(vk::QueueFlags::COMPUTE)
				&& !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
		});
		if mode == ConversionQueueMode::Compute && !has_dedicated && warn {
			tracing::warn!("No dedicated compute queue family is available; converting on the graphics family");
		}
		let dedicated_compute = has_dedicated && mode != ConversionQueueMode::Graphics;
		let (family, queue) = if dedicated_compute {
			(compute, context.compute_queue())
		} else {
			(context.graphics_queue_family(), context.graphics_queue())
		};
		Self {
			queue,
			family,
			dedicated_compute,
			timestamps: families
				.get(family as usize)
				.is_some_and(|family| family.timestamp_valid_bits != 0),
		}
	}
}

impl Drop for InputConverter {
	fn drop(&mut self) {
		// A stalled submission may still use every object below, and idling
		// its queue would never return: keep them, and with them the device,
		// whose destruction waits for its queues, rather than hang teardown.
		// This costs their memory until the process ends, once per GPU hang.
		if self.stalled {
			tracing::warn!("Keeping a stalled color converter's GPU objects and device");
			crate::kept::keep(self.context.clone());
			if let Some(true_hdr) = self.true_hdr.take() {
				crate::kept::keep(true_hdr);
			}
			return;
		}
		let device = self.context.device();
		// SAFETY: every conversion waits for its completion, so no submission that
		// references these objects can still be pending. A failed wait leaves
		// the queue in an unknown state; idle the queue before destroying.
		// Destroying the null handles of a partly created converter is defined to
		// do nothing.
		unsafe {
			if self.timeline_value > 0 {
				// A Vulkan Video encode on the encode queue may still wait on
				// `self.timeline`; idle every queue before destroying it.
				let _queues = self.context.lock_all_queues();
				let _ = device.device_wait_idle();
			} else {
				let _ = self.context.wait_queue_idle(self.queue);
			}
			for view in self.transient_views.drain(..) {
				device.destroy_image_view(view, None);
			}
			for texture in &mut self.layer_textures {
				texture.destroy(device);
			}
			for pipeline in self.direct.iter_mut().chain(&mut self.external) {
				pipeline.destroy(device);
			}
			self.pipeline.destroy(device);
			if let Some(slot) = &mut self.luminance {
				slot.destroy(device);
			}
			device.destroy_query_pool(self.query_pool, None);
			device.destroy_semaphore(self.timeline, None);
			device.destroy_command_pool(self.command_pool, None);
			device.destroy_buffer(self.output_buffer, None);
			device.free_memory(self.output_memory, None);
			device.destroy_sampler(self.sampler, None);
		}
	}
}

/// Why a converter could not be provided.
#[derive(Debug)]
pub(crate) enum ConverterError {
	/// Creating the Vulkan objects failed.
	Create(String),
	/// The converter runs, but its output on this GPU differs from the CPU
	/// reference: every frame would carry wrong colors.
	SelfCheck(SelfCheckFailure),
}

impl std::fmt::Display for ConverterError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Create(error) => f.write_str(error),
			Self::SelfCheck(failure) => failure.fmt(f),
		}
	}
}

impl From<SelfCheckFailure> for ConverterError {
	fn from(failure: SelfCheckFailure) -> Self {
		Self::SelfCheck(failure)
	}
}
