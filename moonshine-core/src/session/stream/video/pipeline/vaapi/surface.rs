//! Imports encoder surfaces into Vulkan, for the color converter to write.

use super::sys::*;
use crate::session::stream::video::pipeline::convert::ConvertFormat;
use ash::vk;
use ash::vk::TaggedStructure;
use pixelforge::VideoContext;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};

pub(super) fn format_label(format: ConvertFormat) -> &'static str {
	crate::session::stream::video::pipeline::convert::format_label(format)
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
		ConvertFormat::Yuv444 | ConvertFormat::Yuv444P10 => Vec::new(),
	}
}

/// Import every layer of an exported surface as a transfer-destination image.
pub(super) fn import_layers(
	context: &VideoContext,
	descriptor: &VADRMPRIMESurfaceDescriptor,
	format: ConvertFormat,
	extent: (u32, u32),
) -> Result<([vk::Image; 2], Vec<vk::DeviceMemory>, usize), String> {
	let layers = layer_formats(format, extent);
	if layers.is_empty() || descriptor.num_layers as usize != layers.len() {
		return Err(format!(
			"VA-API exported {} layers for {}; expected {}",
			descriptor.num_layers,
			format_label(format),
			layers.len()
		));
	}
	let device = context.device();
	let instance = context.instance();
	let external_memory_fd = ash::khr::external_memory_fd::Device::load(instance, device);
	let mut images = [vk::Image::null(); 2];
	let mut memories = Vec::new();
	let release = |images: &[vk::Image], memories: &[vk::DeviceMemory]| {
		// SAFETY: created below and not used by any submission yet.
		unsafe {
			for &image in images.iter().filter(|image| **image != vk::Image::null()) {
				device.destroy_image(image, None);
			}
			for &memory in memories {
				device.free_memory(memory, None);
			}
		}
	};
	for (index, &(vk_format, width, height)) in layers.iter().enumerate() {
		let layer = &descriptor.layers[index];
		let object = &descriptor.objects[layer.object_index[0] as usize];
		let modifier = object.drm_format_modifier;
		let usage = vk::ImageUsageFlags::TRANSFER_DST;
		if !modifier_importable(context, vk_format, modifier, usage) {
			release(&images, &memories);
			return Err(format!(
				"the capture GPU's Vulkan driver cannot import VA-API surface layer {index} ({vk_format:?}, modifier 0x{modifier:016x})"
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
			.format(vk_format)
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
		let image = match unsafe { device.create_image(&info, None) } {
			Ok(image) => image,
			Err(e) => {
				release(&images, &memories);
				return Err(format!("VA-API surface image: {e}"));
			},
		};
		images[index] = image;
		// SAFETY: plain queries on valid handles.
		let requirements = unsafe { device.get_image_memory_requirements(image) };
		let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
		if let Err(e) = unsafe {
			external_memory_fd.get_memory_fd_properties(
				vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
				object.fd,
				&mut fd_properties,
			)
		} {
			release(&images, &memories);
			return Err(format!("VA-API surface memory properties: {e}"));
		}
		let Some(memory_type) = context.find_memory_type(
			requirements.memory_type_bits & fd_properties.memory_type_bits,
			vk::MemoryPropertyFlags::empty(),
		) else {
			release(&images, &memories);
			return Err("no Vulkan memory type can import the VA-API surface".into());
		};
		// SAFETY: `object.fd` is open for the duration of this call.
		let fd = match unsafe { BorrowedFd::borrow_raw(object.fd) }.try_clone_to_owned() {
			Ok(fd) => fd,
			Err(e) => {
				release(&images, &memories);
				return Err(format!("cannot duplicate the VA-API surface descriptor: {e}"));
			},
		};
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
		match unsafe { device.allocate_memory(&allocate, None) } {
			Ok(memory) => {
				let _ = fd.into_raw_fd();
				memories.push(memory);
				// SAFETY: fresh image and memory on the same device.
				if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
					release(&images, &memories);
					return Err(format!("VA-API surface memory bind: {e}"));
				}
			},
			Err(e) => {
				release(&images, &memories);
				return Err(format!("VA-API surface memory import: {e}"));
			},
		}
	}
	Ok((images, memories, layers.len()))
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
