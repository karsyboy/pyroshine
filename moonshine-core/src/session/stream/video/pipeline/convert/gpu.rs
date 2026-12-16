//! Small Vulkan helpers shared by the converter's parts.

use ash::vk;
use pixelforge::VideoContext;

/// Prefix a Vulkan error with the object that could not be created.
pub(super) fn creating(what: &str) -> impl FnOnce(vk::Result) -> String + use<'_> {
	move |error| format!("{what}: {error}")
}

pub(super) fn color_range() -> vk::ImageSubresourceRange {
	vk::ImageSubresourceRange {
		aspect_mask: vk::ImageAspectFlags::COLOR,
		base_mip_level: 0,
		level_count: 1,
		base_array_layer: 0,
		layer_count: 1,
	}
}

/// The only mip level and layer of one aspect, for copies.
pub(super) fn subresource(aspect_mask: vk::ImageAspectFlags) -> vk::ImageSubresourceLayers {
	vk::ImageSubresourceLayers {
		aspect_mask,
		mip_level: 0,
		base_array_layer: 0,
		layer_count: 1,
	}
}

pub(super) fn extent_2d((width, height): (u32, u32)) -> vk::Extent3D {
	vk::Extent3D {
		width,
		height,
		depth: 1,
	}
}

/// A layout transition within one queue family.
pub(super) fn transition(
	image: vk::Image,
	(old, new): (vk::ImageLayout, vk::ImageLayout),
	(src, dst): (vk::AccessFlags, vk::AccessFlags),
) -> vk::ImageMemoryBarrier<'static> {
	vk::ImageMemoryBarrier::default()
		.old_layout(old)
		.new_layout(new)
		.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
		.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
		.image(image)
		.subresource_range(color_range())
		.src_access_mask(src)
		.dst_access_mask(dst)
}

/// Record a pipeline barrier between two sets of stages.
///
/// # Safety
///
/// `cmd` is recording, and the barriers name live objects of `device`.
pub(super) unsafe fn barrier(
	device: &ash::Device,
	cmd: vk::CommandBuffer,
	(src, dst): (vk::PipelineStageFlags, vk::PipelineStageFlags),
	buffers: &[vk::BufferMemoryBarrier<'_>],
	images: &[vk::ImageMemoryBarrier<'_>],
) {
	// SAFETY: guaranteed by the caller.
	unsafe { device.cmd_pipeline_barrier(cmd, src, dst, vk::DependencyFlags::empty(), &[], buffers, images) };
}

pub(super) fn find_memory_type(
	context: &VideoContext,
	type_bits: u32,
	required: vk::MemoryPropertyFlags,
) -> Result<u32, String> {
	// SAFETY: plain physical-device property query.
	let properties = unsafe {
		context
			.instance()
			.get_physical_device_memory_properties(context.physical_device())
	};
	(0..properties.memory_type_count)
		.find(|&index| {
			type_bits & (1 << index) != 0
				&& properties.memory_types[index as usize]
					.property_flags
					.contains(required)
		})
		.ok_or_else(|| format!("no memory type with {required:?}"))
}

/// Allocate dedicated memory with the first property set in `preferred` the
/// device offers.
pub(super) fn allocate(
	context: &VideoContext,
	requirements: vk::MemoryRequirements,
	preferred: &[vk::MemoryPropertyFlags],
	what: &str,
) -> Result<vk::DeviceMemory, String> {
	let mut memory_type = Err(String::new());
	for &required in preferred {
		memory_type = memory_type.or_else(|_| find_memory_type(context, requirements.memory_type_bits, required));
	}
	let info = vk::MemoryAllocateInfo::default()
		.allocation_size(requirements.size)
		.memory_type_index(memory_type?);
	// SAFETY: the allocation is owned by the caller, who frees it on `context`.
	unsafe { context.device().allocate_memory(&info, None) }.map_err(creating(what))
}
