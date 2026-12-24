//! Verifies a converter's output on the GPU against the CPU reference.

use ash::vk::{self, AccessFlags as Access, ImageLayout, PipelineStageFlags as Stage};
use pixelforge::VideoContext;

use super::gpu::{allocate, barrier, color_range, creating, extent_2d, subresource, transition};
use super::{
	ChromaSiting, ColorSpace, ConversionQueueMode, ConvertFormat, ConverterConfig, InputConverter, SourceBinding,
	reference,
};
use crate::session::stream::video::picture_protocol::packed_444_size;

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

/// What a self-check converts the pattern to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SelfCheck<'a> {
	pub format: ConvertFormat,
	/// Packed 4:4:4 in `format`.
	pub packed_444: bool,
	/// The color conversions. The pattern is read as whatever each converts from.
	pub spaces: &'a [ColorSpace],
}

impl SelfCheck<'static> {
	/// What every stream in `format` needs.
	pub(crate) fn basic(format: ConvertFormat) -> Self {
		Self {
			format,
			packed_444: false,
			spaces: &[ColorSpace::Bt709],
		}
	}
}

/// Convert the self-check pattern on `mode`'s queue and compare with
/// [`reference`] (limited range). Stream setup runs it for every converter; the
/// health check runs it for everything it offers.
pub(crate) fn self_check(
	context: &VideoContext,
	mode: ConversionQueueMode,
	check: SelfCheck<'_>,
) -> Result<(), SelfCheckFailure> {
	self_check_inner(context, mode, check).map_err(|detail| SelfCheckFailure {
		format: check.format,
		detail,
	})
}

fn self_check_inner(context: &VideoContext, mode: ConversionQueueMode, check: SelfCheck<'_>) -> Result<(), String> {
	let SelfCheck {
		format,
		packed_444,
		spaces,
	} = check;
	let frame = SELF_CHECK_FRAME;
	let subsampled = format.subsampled() && !packed_444;
	let extent = if packed_444 {
		// Higher than the packed picture, as an encoder's input can be.
		let (width, height) = packed_444_size(frame.0, frame.1);
		(width, height + 16)
	} else if subsampled {
		(frame.0.next_multiple_of(2), frame.1.next_multiple_of(2))
	} else {
		frame
	};
	let mut converter = InputConverter::create(
		context.clone(),
		ConverterConfig {
			queue: mode,
			frame,
			extent,
			format,
			row_alignment: 4,
			color_space: ColorSpace::Bt709,
			full_range: false,
			conversions: spaces,
			packed_444,
		},
		true,
	)?;
	let pixels: Vec<u8> = (0..frame.1)
		.flat_map(|y| (0..frame.0).flat_map(move |x| self_check_pixel(x, y)))
		.collect();
	let source = SelfCheckSource::new(&mut converter, frame, &pixels)?;
	let rgb = |x: u32, y: u32| {
		let [r, g, b, _] = self_check_pixel(x, y);
		[r, g, b].map(|c| f32::from(c) / 255.0)
	};
	// The encoder selects the chroma position by codec after creation;
	// verify every position this format can use.
	let sitings: &[ChromaSiting] = if subsampled {
		&[ChromaSiting::Center, ChromaSiting::Left]
	} else {
		&[ChromaSiting::Center]
	};
	for (&space, &siting) in spaces
		.iter()
		.flat_map(|space| sitings.iter().map(move |siting| (space, siting)))
	{
		let color = reference::Color {
			space,
			full_range: false,
			sdr_white_nits: 203.0,
			siting,
		};
		converter.set_color(space, color.full_range, color.sdr_white_nits);
		converter.set_chroma_siting(siting);
		converter
			.convert_to_host(
				&SourceBinding {
					image: source.image,
					view: source.view,
					extent: frame,
					scaled: false,
					first_use: false,
				},
				&[None, None],
			)
			.map_err(|e| format!("conversion failed: {e}"))?;
		let actual = converter.layout().read_planes(converter.readback())?;
		let expected = if packed_444 {
			reference::pack_444(format, color, frame, extent, &rgb)
		} else {
			reference::convert(format, color, frame, extent, &rgb, &|_| true)
		};
		let what = if packed_444 { "packed 4:4:4, " } else { "" };
		reference::compare(&expected, &actual, 1, &|_| true)
			.map_err(|detail| format!("{what}{space:?}, {siting:?} chroma: {detail}"))?;
	}
	Ok(())
}

/// The self-check's source image (RGBA8, GENERAL layout) and view, freed on
/// drop. Uploaded through the converter's own queue and command buffer.
pub(super) struct SelfCheckSource {
	context: VideoContext,
	image: vk::Image,
	memory: vk::DeviceMemory,
	pub(super) view: vk::ImageView,
	staging: vk::Buffer,
	staging_memory: vk::DeviceMemory,
}

impl SelfCheckSource {
	pub(super) fn new(converter: &mut InputConverter, extent: (u32, u32), pixels: &[u8]) -> Result<Self, String> {
		let mut source = Self {
			context: converter.context.clone(),
			image: vk::Image::null(),
			memory: vk::DeviceMemory::null(),
			view: vk::ImageView::null(),
			staging: vk::Buffer::null(),
			staging_memory: vk::DeviceMemory::null(),
		};
		source
			.create(extent, pixels)
			.and_then(|()| source.upload(converter, extent))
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

impl Drop for SelfCheckSource {
	fn drop(&mut self) {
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
