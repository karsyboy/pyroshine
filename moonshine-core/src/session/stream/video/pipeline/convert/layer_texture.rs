//! GPU-resident copies of late-composition layers the CPU drew.

use ash::vk;
use pixelforge::VideoContext;

use super::gpu::{allocate, barrier, color_range, creating, extent_2d, subresource, transition};
use crate::session::capture::frame::{OverlayFormat, OverlayImage};

/// The texture of one layer slot and the buffer its texels are staged in.
pub(super) struct LayerTexture {
	image: vk::Image,
	memory: vk::DeviceMemory,
	/// RGBA (xcursor) and BGRA (wl_shm ARGB8888) views of the same texels.
	views: [vk::ImageView; 2],
	staging: vk::Buffer,
	staging_memory: vk::DeviceMemory,
	staging_ptr: *mut u8,
	extent: (u32, u32),
	/// Content generation staged or in `image`; `None` until the first upload.
	generation: Option<u64>,
	/// The staged texels have to be copied into `image`.
	upload: bool,
	/// The image is still UNDEFINED and needs its first layout transition.
	needs_init: bool,
}

impl LayerTexture {
	pub(super) fn new(context: &VideoContext, extent: (u32, u32)) -> Result<Self, String> {
		let mut texture = Self {
			image: vk::Image::null(),
			memory: vk::DeviceMemory::null(),
			views: [vk::ImageView::null(); 2],
			staging: vk::Buffer::null(),
			staging_memory: vk::DeviceMemory::null(),
			staging_ptr: std::ptr::null_mut(),
			extent,
			generation: None,
			upload: false,
			needs_init: true,
		};
		match texture.create(context) {
			Ok(()) => Ok(texture),
			Err(error) => {
				// SAFETY: nothing was submitted with the objects created so far.
				unsafe { texture.destroy(context.device()) };
				Err(format!("overlay {error}"))
			},
		}
	}

	fn create(&mut self, context: &VideoContext) -> Result<(), String> {
		let device = context.device();
		// SAFETY: objects are created on `device` and stored at once, so the
		// caller destroys them on any later error.
		unsafe {
			self.image = device
				.create_image(
					&vk::ImageCreateInfo::default()
						.image_type(vk::ImageType::TYPE_2D)
						.format(vk::Format::R8G8B8A8_UNORM)
						.flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
						.extent(extent_2d(self.extent))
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
			let requirements = device.get_image_memory_requirements(self.image);
			self.memory = allocate(
				context,
				requirements,
				&[vk::MemoryPropertyFlags::DEVICE_LOCAL],
				"memory",
			)?;
			device
				.bind_image_memory(self.image, self.memory, 0)
				.map_err(creating("bind memory"))?;
			let formats = [vk::Format::R8G8B8A8_UNORM, vk::Format::B8G8R8A8_UNORM];
			for (view, format) in self.views.iter_mut().zip(formats) {
				*view = device
					.create_image_view(
						&vk::ImageViewCreateInfo::default()
							.image(self.image)
							.view_type(vk::ImageViewType::TYPE_2D)
							.format(format)
							.subresource_range(color_range()),
						None,
					)
					.map_err(creating("view"))?;
			}
			let staging_size = u64::from(self.extent.0) * u64::from(self.extent.1) * 4;
			self.staging = device
				.create_buffer(
					&vk::BufferCreateInfo::default()
						.size(staging_size)
						.usage(vk::BufferUsageFlags::TRANSFER_SRC)
						.sharing_mode(vk::SharingMode::EXCLUSIVE),
					None,
				)
				.map_err(creating("staging buffer"))?;
			self.staging_memory = allocate(
				context,
				device.get_buffer_memory_requirements(self.staging),
				&[vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT],
				"staging memory",
			)?;
			device
				.bind_buffer_memory(self.staging, self.staging_memory, 0)
				.map_err(creating("bind staging memory"))?;
			self.staging_ptr = device
				.map_memory(self.staging_memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.map_err(creating("map staging memory"))?
				.cast();
			// Transparent until the first real upload.
			std::ptr::write_bytes(self.staging_ptr, 0, staging_size as usize);
		}
		Ok(())
	}

	/// # Safety
	///
	/// No pending submission uses the texture. Destroying a null handle, which a
	/// partly created texture has, is defined to do nothing.
	pub(super) unsafe fn destroy(&mut self, device: &ash::Device) {
		// SAFETY: guaranteed by the caller; the handles belong to `device`.
		unsafe {
			for view in self.views {
				device.destroy_image_view(view, None);
			}
			device.destroy_image(self.image, None);
			device.free_memory(self.memory, None);
			device.destroy_buffer(self.staging, None);
			device.free_memory(self.staging_memory, None);
		}
	}

	pub(super) fn views(&self) -> [vk::ImageView; 2] {
		self.views
	}

	/// The extent that also holds `(width, height)`, if that needs a new texture.
	pub(super) fn grown(&self, (width, height): (u32, u32)) -> Option<(u32, u32)> {
		(width > self.extent.0 || height > self.extent.1)
			.then(|| (width.max(self.extent.0).max(1), height.max(self.extent.1).max(1)))
	}

	/// Stage `image`, which fits the texture, when its content changed. Returns
	/// the view to sample.
	pub(super) fn stage(&mut self, image: &OverlayImage) -> vk::ImageView {
		if self.generation != Some(image.generation) {
			let row = image.width as usize * 4;
			let stride = self.extent.0 as usize * 4;
			for y in 0..image.height as usize {
				let texels = &image.pixels[y * row..][..row];
				// SAFETY: the staging buffer holds `extent` texels, at least the
				// image's extent; no GPU work reads it now.
				unsafe { std::ptr::copy_nonoverlapping(texels.as_ptr(), self.staging_ptr.add(y * stride), row) };
			}
			self.generation = Some(image.generation);
			self.upload = true;
		}
		match image.format {
			OverlayFormat::Rgba8 => self.views[0],
			OverlayFormat::Bgra8 => self.views[1],
		}
	}

	/// Record the upload of staged texels, or the first layout transition of a
	/// texture nothing was uploaded to (its contents are never sampled).
	///
	/// # Safety
	///
	/// `cmd` is recording and is submitted before the texture is used again.
	pub(super) unsafe fn record_upload(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) {
		use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
		let old = if self.needs_init {
			Layout::UNDEFINED
		} else {
			Layout::SHADER_READ_ONLY_OPTIMAL
		};
		// SAFETY: guaranteed by the caller.
		unsafe {
			if std::mem::take(&mut self.upload) {
				let to_transfer = transition(
					self.image,
					(old, Layout::TRANSFER_DST_OPTIMAL),
					(Access::SHADER_READ, Access::TRANSFER_WRITE),
				);
				barrier(
					device,
					cmd,
					(Stage::COMPUTE_SHADER, Stage::TRANSFER),
					&[],
					&[to_transfer],
				);
				let region = vk::BufferImageCopy {
					buffer_row_length: self.extent.0,
					image_subresource: subresource(vk::ImageAspectFlags::COLOR),
					image_extent: extent_2d(self.extent),
					..Default::default()
				};
				device.cmd_copy_buffer_to_image(cmd, self.staging, self.image, Layout::TRANSFER_DST_OPTIMAL, &[region]);
				let to_shader = transition(
					self.image,
					(Layout::TRANSFER_DST_OPTIMAL, Layout::SHADER_READ_ONLY_OPTIMAL),
					(Access::TRANSFER_WRITE, Access::SHADER_READ),
				);
				barrier(device, cmd, (Stage::TRANSFER, Stage::COMPUTE_SHADER), &[], &[to_shader]);
			} else if self.needs_init {
				let to_shader = transition(
					self.image,
					(old, Layout::SHADER_READ_ONLY_OPTIMAL),
					(Access::empty(), Access::SHADER_READ),
				);
				barrier(
					device,
					cmd,
					(Stage::TOP_OF_PIPE, Stage::COMPUTE_SHADER),
					&[],
					&[to_shader],
				);
			}
		}
		self.needs_init = false;
	}
}
