//! Verifies a converter's output on the GPU against the CPU reference.

use ash::vk::{self, AccessFlags as Access, ImageLayout, PipelineStageFlags as Stage};
use pixelforge::VideoContext;

use super::gpu::{allocate, barrier, color_range, creating, extent_2d, subresource, transition};
use super::output::acquire_foreign;
use super::{
	ChromaSiting, ColorSpace, ConversionQueueMode, ConvertFormat, ConverterConfig, InputConverter, Layout, Output,
	SourceBinding, reference,
};
use crate::session::auto_hdr::AutoHdrConfig;
use crate::session::capture::frame::FrameColorSpace;

/// Frame and conversion extents of the self-check: one partial block in each
/// direction, with edge padding in both directions for 4:2:0 and none for
/// 4:4:4.
pub(super) const SELF_CHECK_FRAME: (u32, u32) = (9, 5);

/// Self-check source pixel (RGBA8): saturated and mid colors, greys and a
/// diagonal ramp, so neighbouring chroma samples differ and none is neutral by
/// accident.
pub(super) fn self_check_pixel(x: u32, y: u32) -> [u8; 4] {
	const PALETTE: [[u8; 3]; 8] = [
		[255, 0, 0],
		[0, 255, 0],
		[0, 0, 255],
		[255, 255, 0],
		[0, 255, 255],
		[255, 0, 255],
		[128, 128, 128],
		[200, 120, 40],
	];
	let [r, g, b] = PALETTE[((x + 3 * y) % 8) as usize];
	let ramp = ((x * 17 + y * 29) % 64) as u8;
	[
		r.saturating_sub(ramp),
		g.saturating_sub(ramp / 2),
		b.saturating_add(ramp / 4),
		255,
	]
}

/// A self-check that ran and produced wrong output (or could not run).
#[derive(Debug)]
pub(crate) struct SelfCheckFailure {
	pub format: ConvertFormat,
	/// Where the output differs (plane and block column), or why the check
	/// could not run.
	pub detail: String,
}

impl std::fmt::Display for SelfCheckFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{:?} converter self-check failed on this GPU: {}",
			self.format, self.detail
		)
	}
}

#[derive(Clone, Copy)]
enum Target {
	Buffer,
	ExternalPlanes,
	Packed,
	PackedLuminance,
}

/// Convert the self-check pattern on `mode`'s queue and compare with
/// [`reference`] for each requested color space and sample range. Stream
/// setup checks its configured output; the health check covers the modes
/// offered for the format.
pub(crate) fn self_check(
	context: &VideoContext,
	mode: ConversionQueueMode,
	format: ConvertFormat,
	colors: &[(ColorSpace, bool)],
) -> Result<(), SelfCheckFailure> {
	check(context, mode, format, colors, false)
}

pub(in crate::session::stream::video) fn check(
	context: &VideoContext,
	mode: ConversionQueueMode,
	format: ConvertFormat,
	colors: &[(ColorSpace, bool)],
	packed: bool,
) -> Result<(), SelfCheckFailure> {
	let target = if packed { Target::Packed } else { Target::Buffer };
	self_check_inner(context, mode, format, colors, &[], target)
		.map(|_| ())
		.map_err(|detail| SelfCheckFailure { format, detail })
}

/// [`check`] of everything a stream of `config` can need. The inner result is
/// that of inverse tone mapping, without which the stream still works.
pub(super) fn check_stream(
	context: &VideoContext,
	config: ConverterConfig,
	packed: bool,
) -> Result<Result<(), String>, SelfCheckFailure> {
	let target = if packed { Target::Packed } else { Target::Buffer };
	let (colors, expansions) = stream_colors(config.color_space);
	let with_range =
		|colors: Vec<ColorSpace>| -> Vec<_> { colors.into_iter().map(|color| (color, config.full_range)).collect() };
	self_check_inner(
		context,
		config.queue,
		config.format,
		&with_range(colors),
		&with_range(expansions),
		target,
	)
	.map_err(|detail| SelfCheckFailure {
		format: config.format,
		detail,
	})
}

/// The conversions of a stream that starts with `initial`, and those that Auto
/// HDR adds. An HDR10 stream carries SDR content as BT.709.
pub(super) fn stream_colors(initial: ColorSpace) -> (Vec<ColorSpace>, Vec<ColorSpace>) {
	let itm = AutoHdrConfig::default().parameters();
	match initial {
		ColorSpace::Bt2020 => (vec![initial, ColorSpace::Bt709], vec![ColorSpace::AutoHdr(itm)]),
		ColorSpace::Hlg(_) => (vec![initial], vec![ColorSpace::AutoHdrHlg(itm, FrameColorSpace::Srgb)]),
		_ => (vec![initial], Vec::new()),
	}
}

pub(crate) fn check_packed_luminance(context: &VideoContext, mode: ConversionQueueMode) -> Result<(), String> {
	self_check_inner(
		context,
		mode,
		ConvertFormat::P010,
		&[
			(ColorSpace::Bt2020, false),
			(ColorSpace::Bt709, false),
			(ColorSpace::Bt2020, true),
		],
		&[],
		Target::PackedLuminance,
	)
	.map(|_| ())
}

/// [`self_check`] of the shader that writes the planes of a VA-API surface, into
/// ordinary images of the same formats.
pub(super) fn self_check_external_planes(
	context: &VideoContext,
	mode: ConversionQueueMode,
	format: ConvertFormat,
) -> Result<(), String> {
	let mut colors = vec![(ColorSpace::Bt709, false)];
	if format.bit_depth() == 10 {
		colors.push((ColorSpace::AutoHdr(AutoHdrConfig::default().parameters()), false));
	}
	self_check_inner(context, mode, format, &colors, &[], Target::ExternalPlanes)
		.map(|_| ())
		.map_err(|detail| format!("{format:?} planes: {detail}"))
}

/// The outer result is that of `colors`, the inner one that of `optional`.
fn self_check_inner(
	context: &VideoContext,
	mode: ConversionQueueMode,
	format: ConvertFormat,
	colors: &[(ColorSpace, bool)],
	optional: &[(ColorSpace, bool)],
	target: Target,
) -> Result<Result<(), String>, String> {
	let packed = matches!(target, Target::Packed | Target::PackedLuminance);
	let frame = SELF_CHECK_FRAME;
	let subsampled = format.subsampled();
	let extent = if packed {
		crate::session::stream::video::packed_chroma::coded_extent(frame.0, frame.1).unwrap()
	} else if subsampled {
		(frame.0.next_multiple_of(2), frame.1.next_multiple_of(2))
	} else {
		frame
	};
	let mut converter = InputConverter::create_inner(
		context.clone(),
		ConverterConfig {
			queue: mode,
			frame,
			extent,
			format,
			row_alignment: 4,
			color_space: ColorSpace::Bt709,
			full_range: false,
		},
		true,
		packed,
		false,
	)?;
	if matches!(target, Target::PackedLuminance) {
		converter.enable_luminance()?;
	}
	let pixels: Vec<u8> = (0..frame.1)
		.flat_map(|y| (0..frame.0).flat_map(move |x| self_check_pixel(x, y)))
		.collect();
	let source = SelfCheckSource::new(context, frame, &pixels)?;
	let planes = if matches!(target, Target::ExternalPlanes) {
		converter.external = Some(converter.create_external_pipeline()?);
		Some(SelfCheckPlanes::new(context, converter.layout())?)
	} else {
		None
	};
	let mut check =
		|colors: &[_]| check_conversion(&mut converter, &source, planes.as_ref(), frame, extent, colors, packed);
	let checked = check(colors).map(|()| if optional.is_empty() { Ok(()) } else { check(optional) });
	if converter.stalled {
		// The GPU may still use them (see `InputConverter::stalled`).
		crate::kept::keep((source, planes));
		return checked.and_then(|optional| optional.map(Ok));
	}
	checked
}

/// Convert `source` with every chroma position of the converter's format and
/// compare each output with the reference.
fn check_conversion(
	converter: &mut InputConverter,
	source: &SelfCheckSource,
	planes: Option<&SelfCheckPlanes>,
	frame: (u32, u32),
	extent: (u32, u32),
	colors: &[(ColorSpace, bool)],
	packed: bool,
) -> Result<(), String> {
	source
		.upload(converter, frame)
		.map_err(|error| format!("self-check {error}"))?;
	let format = converter.layout().format;
	let rgb = |x: u32, y: u32| {
		let [r, g, b, _] = self_check_pixel(x, y);
		[r, g, b].map(|c| f32::from(c) / 255.0)
	};
	// The encoder selects the chroma position by codec after creation;
	// verify every position this format can use.
	let sitings: &[ChromaSiting] = if format.subsampled() && !packed {
		&[ChromaSiting::Center, ChromaSiting::Left]
	} else {
		&[ChromaSiting::Center]
	};
	for (&(space, full_range), &siting) in colors
		.iter()
		.flat_map(|color| sitings.iter().map(move |siting| (color, siting)))
	{
		converter.set_color(space, full_range, 203.0);
		converter.set_chroma_siting(siting);
		let source = SourceBinding {
			image: source.image,
			view: source.view,
			extent: frame,
			scaled: false,
			first_use: false,
		};
		match planes {
			None => converter.convert_to_host(&source, &[None, None]),
			Some(planes) => planes.convert_to_host(converter, &source),
		}
		.map_err(|e| format!("conversion failed: {e}"))?;
		if converter.luminance.is_some() {
			let sample = converter.completed_luminance(converter.pending_luminance);
			if space == ColorSpace::Bt2020 {
				check_pq_luminance(frame, &rgb, sample)?;
			} else if sample.is_some() {
				return Err("packed SDR returned a luminance sample".into());
			}
		}
		let actual = converter.layout().read_planes(converter.readback())?;
		let color = reference::Color {
			space,
			full_range,
			sdr_white_nits: 203.0,
			siting,
		};
		let expected = if packed {
			let logical = (extent.0, extent.1 / 2);
			let full_chroma = if format == ConvertFormat::Nv12 {
				ConvertFormat::Yuv444
			} else {
				ConvertFormat::Yuv444P10
			};
			pack_reference(reference::convert(full_chroma, color, frame, logical, &rgb, &|_| true))
		} else {
			reference::convert(format, color, frame, extent, &rgb, &|_| true)
		};
		reference::compare(&expected, &actual, 1, &|_| true)
			.map_err(|detail| format!("{space:?}, full range={full_range}, {siting:?} chroma: {detail}"))?;
	}
	Ok(())
}

fn check_pq_luminance(
	(width, height): (u32, u32),
	rgb: &impl Fn(u32, u32) -> [f32; 3],
	sample: Option<super::LuminanceSample>,
) -> Result<(), String> {
	// Reading a sample also verifies both histogram totals against the visible extent.
	let sample = sample.ok_or("invalid packed PQ luminance sample")?;
	let mut peaks = [0.0_f64; 3];
	let mut sum = 0.0;
	for y in 0..height {
		for x in 0..width {
			let nits = rgb(x, y).map(|code| reference::pq_decode_nits(f64::from(code)));
			for (peak, component) in peaks.iter_mut().zip(nits) {
				*peak = peak.max(component);
			}
			let max_rgb = nits.into_iter().fold(0.0, f64::max);
			sum += (max_rgb * 10.0).round() / 10.0;
		}
	}
	let average = sum / (f64::from(width) * f64::from(height));
	let close = |expected: f64, actual: f32| (expected - f64::from(actual)).abs() <= 0.11 + expected * 0.001;
	if !peaks
		.into_iter()
		.zip(sample.channel_peaks)
		.all(|(expected, actual)| close(expected, actual))
		|| !close(average, sample.average_maxrgb_nits)
	{
		return Err(format!(
			"packed PQ luminance: expected peaks {peaks:?} and mean MaxRGB {average}, got {:?} and {}",
			sample.channel_peaks, sample.average_maxrgb_nits
		));
	}
	Ok(())
}

/// Map individual source samples to their v1 coded positions. This walks
/// source pixels rather than shader blocks, including the replicated edges.
pub(super) fn pack_reference(source: reference::Planes) -> reference::Planes {
	let (width, height) = source.extent;
	let mut output = reference::Planes::new((width, 2 * height), (width / 2, height));
	let width = width as usize;
	let half = source.luma.len();
	output.luma[..half].copy_from_slice(&source.luma);
	for (i, chroma) in source.chroma.into_iter().enumerate() {
		let col = i % width;
		if col.is_multiple_of(2) {
			output.chroma[i / 2] = chroma;
		} else {
			let cb = half + i - col + col / 2;
			output.luma[cb] = chroma[0];
			output.luma[cb + width / 2] = chroma[1];
		}
	}
	output
}

/// The self-check's source image (RGBA8, GENERAL layout) and view, freed on
/// drop. Uploaded through the converter's own queue and command buffer, which
/// must have finished with it before that.
struct SelfCheckSource {
	context: VideoContext,
	image: vk::Image,
	memory: vk::DeviceMemory,
	view: vk::ImageView,
	staging: vk::Buffer,
	staging_memory: vk::DeviceMemory,
}

impl SelfCheckSource {
	fn new(context: &VideoContext, extent: (u32, u32), pixels: &[u8]) -> Result<Self, String> {
		let mut source = Self {
			context: context.clone(),
			image: vk::Image::null(),
			memory: vk::DeviceMemory::null(),
			view: vk::ImageView::null(),
			staging: vk::Buffer::null(),
			staging_memory: vk::DeviceMemory::null(),
		};
		source
			.create(extent, pixels)
			.map_err(|error| format!("self-check {error}"))?;
		Ok(source)
	}

	fn create(&mut self, extent: (u32, u32), pixels: &[u8]) -> Result<(), String> {
		let device = self.context.device();
		// SAFETY: the objects are created on this device and stored immediately,
		// so Drop frees them; the mapping covers all of `pixels`.
		unsafe {
			self.image = device
				.create_image(
					&vk::ImageCreateInfo::default()
						.image_type(vk::ImageType::TYPE_2D)
						.format(vk::Format::R8G8B8A8_UNORM)
						.extent(extent_2d(extent))
						.mip_levels(1)
						.array_layers(1)
						.samples(vk::SampleCountFlags::TYPE_1)
						.tiling(vk::ImageTiling::OPTIMAL)
						.usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
						.sharing_mode(vk::SharingMode::EXCLUSIVE)
						.initial_layout(vk::ImageLayout::UNDEFINED),
					None,
				)
				.map_err(creating("image"))?;
			self.memory = allocate(
				&self.context,
				device.get_image_memory_requirements(self.image),
				&[vk::MemoryPropertyFlags::DEVICE_LOCAL],
				"image memory",
			)?;
			device
				.bind_image_memory(self.image, self.memory, 0)
				.map_err(creating("bind image memory"))?;
			self.view = device
				.create_image_view(
					&vk::ImageViewCreateInfo::default()
						.image(self.image)
						.view_type(vk::ImageViewType::TYPE_2D)
						.format(vk::Format::R8G8B8A8_UNORM)
						.subresource_range(color_range()),
					None,
				)
				.map_err(creating("view"))?;
			self.staging = device
				.create_buffer(
					&vk::BufferCreateInfo::default()
						.size(pixels.len() as u64)
						.usage(vk::BufferUsageFlags::TRANSFER_SRC)
						.sharing_mode(vk::SharingMode::EXCLUSIVE),
					None,
				)
				.map_err(creating("staging buffer"))?;
			self.staging_memory = allocate(
				&self.context,
				device.get_buffer_memory_requirements(self.staging),
				&[vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT],
				"staging memory",
			)?;
			device
				.bind_buffer_memory(self.staging, self.staging_memory, 0)
				.map_err(creating("bind staging memory"))?;
			let mapped = device
				.map_memory(self.staging_memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.map_err(creating("map staging memory"))?;
			std::ptr::copy_nonoverlapping(pixels.as_ptr(), mapped.cast::<u8>(), pixels.len());
		}
		Ok(())
	}

	fn upload(&self, converter: &mut InputConverter, extent: (u32, u32)) -> Result<(), String> {
		let transfer = ImageLayout::TRANSFER_DST_OPTIMAL;
		let acquire = transition(
			self.image,
			(ImageLayout::UNDEFINED, transfer),
			(Access::empty(), Access::TRANSFER_WRITE),
		);
		let release = transition(
			self.image,
			(transfer, ImageLayout::GENERAL),
			(Access::TRANSFER_WRITE, Access::SHADER_READ),
		);
		let region = vk::BufferImageCopy {
			image_subresource: subresource(vk::ImageAspectFlags::COLOR),
			image_extent: extent_2d(extent),
			..Default::default()
		};
		// SAFETY: the objects belong to the converter's device and live until the
		// upload was waited for.
		unsafe {
			converter.run(|_, device, cmd| {
				barrier(device, cmd, (Stage::TOP_OF_PIPE, Stage::TRANSFER), &[], &[acquire]);
				device.cmd_copy_buffer_to_image(cmd, self.staging, self.image, transfer, &[region]);
				barrier(device, cmd, (Stage::TRANSFER, Stage::COMPUTE_SHADER), &[], &[release]);
			})
		}
		.map_err(creating("upload"))
	}
}

/// Stand-ins for the planes of a VA-API surface, freed on drop.
struct SelfCheckPlanes {
	context: VideoContext,
	images: [vk::Image; 2],
	memories: [vk::DeviceMemory; 2],
	views: [vk::ImageView; 2],
}

impl SelfCheckPlanes {
	fn new(context: &VideoContext, layout: &Layout) -> Result<Self, String> {
		let mut planes = Self {
			context: context.clone(),
			images: Default::default(),
			memories: Default::default(),
			views: Default::default(),
		};
		let formats = if layout.info.luma_bytes == 2 {
			[vk::Format::R16_UNORM, vk::Format::R16G16_UNORM]
		} else {
			[vk::Format::R8_UNORM, vk::Format::R8G8_UNORM]
		};
		let extents = [layout.extent, layout.chroma_extent()];
		for (index, (format, extent)) in formats.into_iter().zip(extents).enumerate() {
			planes.create(index, format, extent)?;
		}
		Ok(planes)
	}

	fn create(&mut self, index: usize, format: vk::Format, extent: (u32, u32)) -> Result<(), String> {
		let usage = vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC;
		let (kind, tiling) = (vk::ImageType::TYPE_2D, vk::ImageTiling::OPTIMAL);
		let info = vk::ImageCreateInfo::default()
			.image_type(kind)
			.format(format)
			.extent(extent_2d(extent))
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(tiling)
			.usage(usage)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED);
		let device = self.context.device();
		// SAFETY: the objects are created on this device and stored immediately,
		// so Drop frees them.
		unsafe {
			// Creating an unsupported image is invalid usage.
			let _ = self
				.context
				.instance()
				.get_physical_device_image_format_properties(
					self.context.physical_device(),
					format,
					kind,
					tiling,
					usage,
					vk::ImageCreateFlags::empty(),
				)
				.map_err(creating("plane"))?;
			self.images[index] = device.create_image(&info, None).map_err(creating("plane"))?;
			self.memories[index] = allocate(
				&self.context,
				device.get_image_memory_requirements(self.images[index]),
				&[vk::MemoryPropertyFlags::DEVICE_LOCAL],
				"plane memory",
			)?;
			device
				.bind_image_memory(self.images[index], self.memories[index], 0)
				.map_err(creating("bind plane memory"))?;
			self.views[index] = device
				.create_image_view(
					&vk::ImageViewCreateInfo::default()
						.image(self.images[index])
						.view_type(vk::ImageViewType::TYPE_2D)
						.format(format)
						.subresource_range(color_range()),
					None,
				)
				.map_err(creating("plane view"))?;
		}
		Ok(())
	}

	/// Convert into the planes and copy them into the converter's host-visible
	/// buffer.
	fn convert_to_host(&self, converter: &mut InputConverter, source: &SourceBinding) -> Result<(), vk::Result> {
		let output = Output::ExternalPlanes {
			images: self.images,
			count: 2,
			views: self.views,
		};
		converter.convert_and_wait(source, &[None, None], output)?;
		let general = ImageLayout::GENERAL;
		let acquire = self
			.images
			.map(|image| acquire_foreign(image, converter.queue_family, (general, general), Access::TRANSFER_READ));
		let regions = converter.layout().plane_image_regions();
		// SAFETY: the planes were written and given back in GENERAL; the buffer is a
		// transfer destination, and everything lives until the copy was waited for.
		unsafe {
			converter.run(|converter, device, cmd| {
				barrier(device, cmd, (Stage::TOP_OF_PIPE, Stage::TRANSFER), &[], &acquire);
				for (&image, region) in self.images.iter().zip(regions) {
					device.cmd_copy_image_to_buffer(cmd, image, general, converter.output_buffer, &[region]);
				}
				let written = vk::BufferMemoryBarrier::default()
					.src_access_mask(Access::TRANSFER_WRITE)
					.dst_access_mask(Access::HOST_READ)
					.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
					.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
					.buffer(converter.output_buffer)
					.size(vk::WHOLE_SIZE);
				barrier(device, cmd, (Stage::TRANSFER, Stage::HOST), &[written], &[]);
			})
		}
	}
}

impl Drop for SelfCheckPlanes {
	fn drop(&mut self) {
		let device = self.context.device();
		// SAFETY: every submission that used them was waited for; destroying null
		// handles is defined to do nothing.
		unsafe {
			for index in 0..self.images.len() {
				device.destroy_image_view(self.views[index], None);
				device.destroy_image(self.images[index], None);
				device.free_memory(self.memories[index], None);
			}
		}
	}
}

#[cfg(test)]
thread_local! {
	static SOURCES_DESTROYED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Self-check sources this thread freed so far.
#[cfg(test)]
pub(in crate::session::stream::video::pipeline) fn self_check_sources_destroyed() -> usize {
	SOURCES_DESTROYED.get()
}

impl Drop for SelfCheckSource {
	fn drop(&mut self) {
		#[cfg(test)]
		SOURCES_DESTROYED.set(SOURCES_DESTROYED.get() + 1);
		let device = self.context.device();
		// SAFETY: every submission that used these objects was waited for (or
		// its queue idled) before the converter returned. Destroying the null
		// handles of a partly created source is defined to do nothing.
		unsafe {
			device.destroy_image_view(self.view, None);
			device.destroy_image(self.image, None);
			device.free_memory(self.memory, None);
			device.destroy_buffer(self.staging, None);
			device.free_memory(self.staging_memory, None);
		}
	}
}
