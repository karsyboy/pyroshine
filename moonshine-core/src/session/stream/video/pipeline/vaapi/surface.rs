//! Imports encoder surfaces into Vulkan, for the color converter to write.

use super::sys::*;
use crate::session::stream::video::pipeline::convert::{ConvertFormat, Target};
use ash::vk;
use ash::vk::TaggedStructure;
use pixelforge::VideoContext;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};

pub(super) fn format_label(format: ConvertFormat) -> &'static str {
	crate::session::stream::video::pipeline::convert::format_label(format)
}

/// An encoder surface imported into the capture Vulkan device.
#[derive(Default)]
pub(super) struct ImportedSurface {
	/// One single-plane image per layer.
	pub(super) images: Vec<vk::Image>,
	memories: Vec<vk::DeviceMemory>,
	/// Views of both planes, when the shader can write them.
	views: Vec<vk::ImageView>,
}

impl ImportedSurface {
	/// Where the converter writes this surface.
	pub(super) fn target(&self) -> Target {
		let plane = |index: usize| self.images.get(index).copied().unwrap_or_default();
		Target::ExternalPlanes {
			images: [plane(0), plane(1)],
			count: self.images.len(),
			storage_views: self.views.as_slice().try_into().ok(),
		}
	}

	pub(super) fn written_by_shader(&self) -> bool {
		!self.views.is_empty()
	}

	/// # Safety
	///
	/// No submission of `device` uses the images any more. The surface itself is
	/// not affected.
	pub(super) unsafe fn destroy(&self, device: &ash::Device) {
		// SAFETY: guaranteed by the caller.
		unsafe {
			for &view in &self.views {
				device.destroy_image_view(view, None);
			}
			for &image in &self.images {
				device.destroy_image(image, None);
			}
			for &memory in &self.memories {
				device.free_memory(memory, None);
			}
		}
	}
}

/// Single-plane Vulkan formats and extents of each surface layer.
pub(super) fn layer_formats(format: ConvertFormat, (width, height): (u32, u32)) -> Vec<(vk::Format, u32, u32)> {
	match format {
		ConvertFormat::Nv12 => vec![
			(vk::Format::R8_UNORM, width, height),
			(vk::Format::R8G8_UNORM, width / 2, height / 2),
		],
		ConvertFormat::P010 => vec![
			(vk::Format::R16_UNORM, width, height),
			(vk::Format::R16G16_UNORM, width / 2, height / 2),
		],
		// Raw 32-bit words: the copy moves bytes, never interprets channels.
		ConvertFormat::Xyuv => vec![(vk::Format::R8G8B8A8_UNORM, width, height)],
		ConvertFormat::Y410 => vec![(vk::Format::A2B10G10R10_UNORM_PACK32, width, height)],
		ConvertFormat::Yuv444 | ConvertFormat::Yuv444P10 | ConvertFormat::Yuv444Planar10 => Vec::new(),
	}
}

/// Who writes an imported surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Writer {
	/// The converter's shader, through storage views of the planes.
	Shader,
	/// A copy from the converter's buffer.
	Copy,
}

impl Writer {
	fn usage(self) -> vk::ImageUsageFlags {
		let copied = vk::ImageUsageFlags::TRANSFER_DST;
		match self {
			// A still picture is replayed from the surface.
			Self::Shader => copied | vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
			Self::Copy => copied,
		}
	}
}

/// Import `count` surfaces, all for the shader or, if one of them cannot be
/// imported like that, all for a copy: a still picture is replayed from one into
/// another. `discard` frees what an attempt imported before it failed.
pub(super) fn import_all<T>(
	count: usize,
	mut import: impl FnMut(usize, Writer) -> Result<T, String>,
	mut discard: impl FnMut(T),
) -> Result<Vec<T>, String> {
	let mut attempt = |writer| {
		let mut imported = Vec::with_capacity(count);
		for index in 0..count {
			match import(index, writer) {
				Ok(surface) => imported.push(surface),
				Err(error) => {
					imported.into_iter().for_each(&mut discard);
					return Err(error);
				},
			}
		}
		Ok(imported)
	};
	attempt(Writer::Shader).or_else(|reason| {
		tracing::debug!(
			reason,
			"The shader cannot write VA-API surfaces; frames are copied into them"
		);
		attempt(Writer::Copy)
	})
}

#[cfg(test)]
thread_local! {
	/// Fail the second layer of every import for the shader on this thread.
	pub(in crate::session::stream::video::pipeline) static REFUSE_SHADER: std::cell::Cell<bool> =
		const { std::cell::Cell::new(false) };
}

/// Import every layer of an exported surface for `writer`.
pub(super) fn import_layers(
	context: &VideoContext,
	descriptor: &VADRMPRIMESurfaceDescriptor,
	format: ConvertFormat,
	extent: (u32, u32),
	writer: Writer,
) -> Result<ImportedSurface, String> {
	let layers = layer_formats(format, extent);
	if layers.is_empty() || descriptor.num_layers as usize != layers.len() {
		return Err(format!(
			"VA-API exported {} layers for {}; expected {}",
			descriptor.num_layers,
			format_label(format),
			layers.len()
		));
	}
	if writer == Writer::Shader && layers.len() != 2 {
		return Err(format!("no shader writes {} surfaces", format_label(format)));
	}
	let mut surface = ImportedSurface::default();
	for (index, &layer) in layers.iter().enumerate() {
		let imported = import_layer(context, descriptor, index, layer, writer, &mut surface);
		#[cfg(test)]
		let imported = if writer == Writer::Shader && index == 1 && REFUSE_SHADER.get() {
			Err("the test refused it".into())
		} else {
			imported
		};
		if let Err(error) = imported {
			// SAFETY: nothing was submitted with the imports yet.
			unsafe { surface.destroy(context.device()) };
			return Err(format!("VA-API surface layer {index}: {error}"));
		}
	}
	Ok(surface)
}

/// Import one layer. What was created is in `surface`, also after an error.
fn import_layer(
	context: &VideoContext,
	descriptor: &VADRMPRIMESurfaceDescriptor,
	index: usize,
	(format, width, height): (vk::Format, u32, u32),
	writer: Writer,
	surface: &mut ImportedSurface,
) -> Result<(), String> {
	let usage = writer.usage();
	let device = context.device();
	let external_memory_fd = ash::khr::external_memory_fd::Device::load(context.instance(), device);
	let layer = &descriptor.layers[index];
	let object = &descriptor.objects[layer.object_index[0] as usize];
	let modifier = object.drm_format_modifier;
	if !modifier_importable(context, format, modifier, usage) {
		return Err(format!(
			"the capture GPU's Vulkan driver cannot import it ({format:?}, modifier 0x{modifier:016x})"
		));
	}
	let plane_layouts: Vec<vk::SubresourceLayout> = (0..layer.num_planes.max(1) as usize)
		.map(|plane| {
			vk::SubresourceLayout::default()
				.offset(u64::from(layer.offset[plane]))
				.row_pitch(u64::from(layer.pitch[plane]))
		})
		.collect();
	let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
		.drm_format_modifier(modifier)
		.plane_layouts(&plane_layouts);
	let mut external =
		vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
	let info = vk::ImageCreateInfo::default()
		.image_type(vk::ImageType::TYPE_2D)
		.format(format)
		.extent(vk::Extent3D {
			width,
			height,
			depth: 1,
		})
		.mip_levels(1)
		.array_layers(1)
		.samples(vk::SampleCountFlags::TYPE_1)
		.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
		.usage(usage)
		.sharing_mode(vk::SharingMode::EXCLUSIVE)
		.initial_layout(vk::ImageLayout::UNDEFINED)
		.push(&mut external)
		.push(&mut modifier_info);
	// SAFETY: valid create info chain on the capture device.
	let image = unsafe { device.create_image(&info, None) }.map_err(|e| format!("image: {e}"))?;
	surface.images.push(image);
	// SAFETY: plain query on a valid image.
	let requirements = unsafe { device.get_image_memory_requirements(image) };
	let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
	// SAFETY: the descriptor is open for the duration of the call.
	unsafe {
		external_memory_fd.get_memory_fd_properties(
			vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
			object.fd,
			&mut fd_properties,
		)
	}
	.map_err(|e| format!("memory properties: {e}"))?;
	let memory_type = context
		.find_memory_type(
			requirements.memory_type_bits & fd_properties.memory_type_bits,
			vk::MemoryPropertyFlags::empty(),
		)
		.ok_or("no Vulkan memory type can import it")?;
	// SAFETY: `object.fd` is open for the duration of this call.
	let fd = unsafe { BorrowedFd::borrow_raw(object.fd) }
		.try_clone_to_owned()
		.map_err(|e| format!("cannot duplicate its descriptor: {e}"))?;
	let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
	let mut import = vk::ImportMemoryFdInfoKHR::default()
		.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
		.fd(fd.as_raw_fd());
	let allocate = vk::MemoryAllocateInfo::default()
		.allocation_size(requirements.size)
		.memory_type_index(memory_type)
		.push(&mut import)
		.push(&mut dedicated);
	// SAFETY: valid allocation chain; Vulkan owns the fd only on success.
	let memory = unsafe { device.allocate_memory(&allocate, None) }.map_err(|e| format!("memory import: {e}"))?;
	let _ = fd.into_raw_fd();
	surface.memories.push(memory);
	// SAFETY: fresh image and memory on the same device.
	unsafe { device.bind_image_memory(image, memory, 0) }.map_err(|e| format!("memory bind: {e}"))?;
	if writer == Writer::Shader {
		let info = vk::ImageViewCreateInfo::default()
			.image(image)
			.view_type(vk::ImageViewType::TYPE_2D)
			.format(format)
			.subresource_range(vk::ImageSubresourceRange {
				aspect_mask: vk::ImageAspectFlags::COLOR,
				base_mip_level: 0,
				level_count: 1,
				base_array_layer: 0,
				layer_count: 1,
			});
		// SAFETY: a bound image with storage usage.
		let view = unsafe { device.create_image_view(&info, None) }.map_err(|e| format!("view: {e}"))?;
		surface.views.push(view);
	}
	Ok(())
}

/// Whether `format` with `modifier` imports from a DMA-BUF with `usage`.
fn modifier_importable(context: &VideoContext, format: vk::Format, modifier: u64, usage: vk::ImageUsageFlags) -> bool {
	let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
		.drm_format_modifier(modifier)
		.sharing_mode(vk::SharingMode::EXCLUSIVE);
	let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
		.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
	let info = vk::PhysicalDeviceImageFormatInfo2::default()
		.format(format)
		.ty(vk::ImageType::TYPE_2D)
		.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
		.usage(usage)
		.push(&mut external_info)
		.push(&mut modifier_info);
	let mut external = vk::ExternalImageFormatProperties::default();
	let mut properties = vk::ImageFormatProperties2::default().push(&mut external);
	// SAFETY: valid input and output chains that live for the call.
	let supported = unsafe {
		context.instance().get_physical_device_image_format_properties2(
			context.physical_device(),
			&info,
			&mut properties,
		)
	};
	supported.is_ok()
		&& external
			.external_memory_properties
			.external_memory_features
			.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
}
