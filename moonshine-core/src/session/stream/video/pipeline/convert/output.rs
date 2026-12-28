//! Hands a converted frame to its encoder, through the output buffer where the
//! shader cannot write the encoder's input, and replays the last one.

use ash::vk::{self, AccessFlags as Access, ImageLayout, PipelineStageFlags as Stage};

use super::gpu::{barrier, extent_2d, subresource, transition};
use super::{InputConverter, LastOutput, Target};

/// What last wrote the output buffer before a copy is recorded.
#[derive(Clone, Copy)]
pub(super) enum BufferWriter {
	/// The dispatch earlier in the same command buffer.
	Dispatch,
	/// A conversion whose submission already completed (static recovery).
	Completed,
}

/// The barriers around the use of `buffer`, which a reader of the same driver
/// outside Vulkan (CUDA, for NVENC) consumes in place: ownership is acquired
/// from `QUEUE_FAMILY_EXTERNAL` for `access` and released back to it afterwards,
/// which makes a write available to the external reader.
pub(super) fn external_buffer_handoff(
	buffer: vk::Buffer,
	queue_family: u32,
	access: Access,
) -> [vk::BufferMemoryBarrier<'static>; 2] {
	let barrier = vk::BufferMemoryBarrier::default().buffer(buffer).size(vk::WHOLE_SIZE);
	[
		barrier
			.src_access_mask(Access::empty())
			.dst_access_mask(access)
			.src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
			.dst_queue_family_index(queue_family),
		barrier
			.src_access_mask(access)
			.dst_access_mask(Access::empty())
			.src_queue_family_index(queue_family)
			.dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL),
	]
}

/// Take an image of a [`Target::ExternalPlanes`] over from its other driver, for
/// `access`. From `UNDEFINED` its content is discarded.
pub(super) fn acquire_foreign(
	image: vk::Image,
	queue_family: u32,
	layouts: (ImageLayout, ImageLayout),
	access: Access,
) -> vk::ImageMemoryBarrier<'static> {
	transition(image, layouts, (Access::empty(), access))
		.src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
		.dst_queue_family_index(queue_family)
}

/// Give it back in `GENERAL`, after `access` in `layout`.
pub(super) fn release_foreign(
	image: vk::Image,
	queue_family: u32,
	layout: ImageLayout,
	access: Access,
) -> vk::ImageMemoryBarrier<'static> {
	transition(image, (layout, ImageLayout::GENERAL), (access, Access::empty()))
		.src_queue_family_index(queue_family)
		.dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
}

impl InputConverter {
	/// Record the copy of the output buffer into `target` after `writer`
	/// wrote the buffer, leaving `target` ready for its encoder.
	///
	/// The encode that reads the target is submitted after the host observed
	/// this submission's completion, so no barrier orders the copy against it;
	/// the target's previous reader (an encode) completed before its encoder
	/// handed the target out again.
	///
	/// # Safety
	///
	/// `cmd` is recording on this converter's queue family, and every target
	/// handle belongs to this converter's device.
	pub(super) unsafe fn record_copy(
		&self,
		device: &ash::Device,
		cmd: vk::CommandBuffer,
		writer: BufferWriter,
		target: Target,
	) {
		let (written, write) = match writer {
			BufferWriter::Dispatch => (Stage::COMPUTE_SHADER, Access::SHADER_WRITE),
			BufferWriter::Completed => (Stage::ALL_COMMANDS, Access::MEMORY_WRITE),
		};
		let source = self.output_barrier(write, Access::TRANSFER_READ);
		let transfer = ImageLayout::TRANSFER_DST_OPTIMAL;
		let end = (Stage::TRANSFER, Stage::BOTTOM_OF_PIPE);
		// SAFETY: guaranteed by the caller.
		unsafe {
			match target {
				Target::Image { image, layout, .. } => {
					let acquire = transition(
						image,
						(layout, transfer),
						(Access::MEMORY_READ | Access::MEMORY_WRITE, Access::TRANSFER_WRITE),
					);
					barrier(device, cmd, (written, Stage::TRANSFER), &[source], &[acquire]);
					let regions = self.layout.copy_regions();
					let regions = &regions[..self.layout.plane_count()];
					device.cmd_copy_buffer_to_image(cmd, self.output_buffer, image, transfer, regions);
					let release = transition(image, (transfer, layout), (Access::TRANSFER_WRITE, Access::empty()));
					barrier(device, cmd, end, &[], &[release]);
				},
				Target::ExternalPlanes { images, count, .. } => {
					let images = &images[..count.min(self.layout.plane_count())];
					// Acquire without preserving: the copy replaces every texel
					// the encoder reads (the surface measures the conversion extent).
					let acquire: Vec<_> = images
						.iter()
						.map(|&image| {
							let layouts = (ImageLayout::UNDEFINED, transfer);
							acquire_foreign(image, self.queue_family, layouts, Access::TRANSFER_WRITE)
						})
						.collect();
					let stages = (written | Stage::TOP_OF_PIPE, Stage::TRANSFER);
					barrier(device, cmd, stages, &[source], &acquire);
					for (&image, region) in images.iter().zip(self.layout.plane_image_regions()) {
						device.cmd_copy_buffer_to_image(cmd, self.output_buffer, image, transfer, &[region]);
					}
					let release: Vec<_> = images
						.iter()
						.map(|&image| release_foreign(image, self.queue_family, transfer, Access::TRANSFER_WRITE))
						.collect();
					barrier(device, cmd, end, &[], &release);
				},
				Target::Buffer { .. } => unreachable!("the shader writes these buffers itself"),
			}
		}
	}

	/// Make the dispatch's writes visible to the host mapping.
	///
	/// # Safety
	///
	/// `cmd` is recording on this converter's queue family.
	pub(super) unsafe fn record_host_read(&self, device: &ash::Device, cmd: vk::CommandBuffer) {
		let written = self.output_barrier(Access::SHADER_WRITE, Access::HOST_READ);
		// SAFETY: guaranteed by the caller.
		unsafe { barrier(device, cmd, (Stage::COMPUTE_SHADER, Stage::HOST), &[written], &[]) };
	}

	fn output_barrier(&self, src: Access, dst: Access) -> vk::BufferMemoryBarrier<'static> {
		vk::BufferMemoryBarrier::default()
			.src_access_mask(src)
			.dst_access_mask(dst)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.buffer(self.output_buffer)
			.size(vk::WHOLE_SIZE)
	}

	/// Copy the last completed conversion into `target` (an encoder input
	/// slot) without converting again. `Ok(false)` if there is none.
	///
	/// Static-scene recovery needs this: the encoder rotates its input slots,
	/// so the current slot never holds the latest frame.
	pub(crate) fn copy_last_output(&mut self, target: Target) -> Result<bool, vk::Result> {
		if self.stalled {
			return Err(vk::Result::TIMEOUT);
		}
		match (self.last_output, target) {
			(LastOutput::None, _) => return Ok(false),
			(LastOutput::Buffer, target) => {
				// SAFETY: the buffer's writes completed with its conversion, and
				// `target` is an idle input of an encoder on this device.
				unsafe {
					self.run(|converter, device, cmd| {
						converter.record_copy(device, cmd, BufferWriter::Completed, target)
					})?
				}
			},
			(
				LastOutput::DirectImage { image: source, layout },
				Target::Image {
					image,
					layout: target_layout,
					..
				},
			) => {
				if source != image {
					self.copy_image((source, layout), (image, target_layout))?;
				}
			},
			(LastOutput::ExternalPlanes { images: sources, count }, Target::ExternalPlanes { images, .. }) => {
				if sources != images {
					self.copy_external_planes(&sources[..count], &images[..count])?;
				}
			},
			(LastOutput::ExternalBuffer(source), Target::Buffer { buffer }) => {
				if source != buffer {
					self.copy_external_buffer(source, buffer)?;
				}
			},
			(LastOutput::DirectImage { .. } | LastOutput::ExternalPlanes { .. } | LastOutput::ExternalBuffer(_), _) => {
				return Ok(false);
			},
		}
		Ok(true)
	}

	/// Copy the planes of one VA surface into another's.
	///
	/// The encode of the frame in `sources` may still run. Both only read the
	/// surface: it is taken over in the layout it was given back in, and nothing
	/// is written to it.
	fn copy_external_planes(&mut self, sources: &[vk::Image], targets: &[vk::Image]) -> Result<(), vk::Result> {
		use ImageLayout as Layout;
		let family = self.queue_family;
		let (general, transfer) = (Layout::GENERAL, Layout::TRANSFER_DST_OPTIMAL);
		let sources_in = sources
			.iter()
			.map(|&image| acquire_foreign(image, family, (general, general), Access::TRANSFER_READ));
		let targets_in = targets
			.iter()
			.map(|&image| acquire_foreign(image, family, (Layout::UNDEFINED, transfer), Access::TRANSFER_WRITE));
		let acquire: Vec<_> = sources_in.chain(targets_in).collect();
		let sources_out = sources
			.iter()
			.map(|&image| release_foreign(image, family, general, Access::TRANSFER_READ));
		let targets_out = targets
			.iter()
			.map(|&image| release_foreign(image, family, transfer, Access::TRANSFER_WRITE));
		let release: Vec<_> = sources_out.chain(targets_out).collect();
		let extents = [self.layout.extent, self.layout.chroma_extent()];
		// SAFETY: the images are input surfaces of an encoder on this device with
		// transfer usage; the sources hold the last completed conversion and the
		// targets are idle.
		unsafe {
			self.run(|_, device, cmd| {
				barrier(device, cmd, (Stage::ALL_COMMANDS, Stage::TRANSFER), &[], &acquire);
				for ((&source, &target), extent) in sources.iter().zip(targets).zip(extents) {
					let region = vk::ImageCopy {
						src_subresource: subresource(vk::ImageAspectFlags::COLOR),
						dst_subresource: subresource(vk::ImageAspectFlags::COLOR),
						extent: extent_2d(extent),
						..Default::default()
					};
					device.cmd_copy_image(cmd, source, general, target, transfer, &[region]);
				}
				barrier(device, cmd, (Stage::TRANSFER, Stage::BOTTOM_OF_PIPE), &[], &release);
			})
		}
	}

	/// Copy one NVENC input buffer into another. As in
	/// [`Self::copy_external_planes`], an encode may still read `source`.
	fn copy_external_buffer(&mut self, source: vk::Buffer, target: vk::Buffer) -> Result<(), vk::Result> {
		let [take_source, return_source] = external_buffer_handoff(source, self.queue_family, Access::TRANSFER_READ);
		let [take_target, return_target] = external_buffer_handoff(target, self.queue_family, Access::TRANSFER_WRITE);
		let region = vk::BufferCopy::default().size(self.layout.size);
		// SAFETY: both are input buffers of an encoder on this device with this
		// converter's layout; `source` holds the last completed conversion and
		// `target` is idle.
		unsafe {
			self.run(|_, device, cmd| {
				let begin = (Stage::ALL_COMMANDS, Stage::TRANSFER);
				barrier(device, cmd, begin, &[take_source, take_target], &[]);
				device.cmd_copy_buffer(cmd, source, target, &[region]);
				let end = (Stage::TRANSFER, Stage::BOTTOM_OF_PIPE);
				barrier(device, cmd, end, &[return_source, return_target], &[]);
			})
		}
	}

	/// Copy one encoder input slot into another, leaving both in their layouts.
	fn copy_image(
		&mut self,
		(source, source_layout): (vk::Image, ImageLayout),
		(target, target_layout): (vk::Image, ImageLayout),
	) -> Result<(), vk::Result> {
		// An encode may still read `source` in its layout.
		{
			let _queues = self.context.lock_all_queues();
			// SAFETY: all queues are locked against concurrent submission.
			let _ = unsafe { self.context.device().device_wait_idle() };
		}
		let region = |aspect, extent| vk::ImageCopy {
			src_subresource: subresource(aspect),
			dst_subresource: subresource(aspect),
			extent: extent_2d(extent),
			..Default::default()
		};
		let regions = [
			region(vk::ImageAspectFlags::PLANE_0, self.layout.extent),
			region(vk::ImageAspectFlags::PLANE_1, self.layout.chroma_extent()),
		];
		let (read, write) = (
			(ImageLayout::TRANSFER_SRC_OPTIMAL, Access::TRANSFER_READ),
			(ImageLayout::TRANSFER_DST_OPTIMAL, Access::TRANSFER_WRITE),
		);
		let before = Access::MEMORY_READ | Access::MEMORY_WRITE;
		let acquire = [
			transition(source, (source_layout, read.0), (before, read.1)),
			transition(target, (target_layout, write.0), (before, write.1)),
		];
		let release = [
			transition(source, (read.0, source_layout), (read.1, Access::empty())),
			transition(target, (write.0, target_layout), (write.1, Access::empty())),
		];
		// SAFETY: both images are encoder input slots on this device; `source`
		// holds the last completed conversion (`TRANSFER_SRC`) and `target` is
		// idle (`TRANSFER_DST`).
		unsafe {
			self.run(|converter, device, cmd| {
				let planes = converter.layout.plane_count();
				barrier(device, cmd, (Stage::ALL_COMMANDS, Stage::TRANSFER), &[], &acquire);
				device.cmd_copy_image(cmd, source, read.0, target, write.0, &regions[..planes]);
				barrier(device, cmd, (Stage::TRANSFER, Stage::BOTTOM_OF_PIPE), &[], &release);
			})
		}
	}
}
