//! Vulkan/CUDA storage for the optional Maxine VFX prepass.

mod vfx;

pub(super) use vfx::configured_library;
#[cfg(test)]
pub(super) use vfx::fake;

use ash::vk::{self, TaggedStructure};
use pixelforge::VideoContext;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::session::{auto_hdr::AutoHdrParameters, stream::video::pipeline::nvenc::sys::*};

use super::{
	GPU_WAIT_TIMEOUT, SourceBinding,
	gpu::{self, barrier, transition},
	pipeline::{ConvertPipeline, PushConstants, SampledView, dispatchable},
};

const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const SEMAPHORE: vk::ExternalSemaphoreHandleTypeFlags = vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;
const USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
	vk::BufferUsageFlags::STORAGE_BUFFER.as_raw() | vk::BufferUsageFlags::TRANSFER_SRC.as_raw(),
);
const PQ: vk::Format = vk::Format::A2B10G10R10_UNORM_PACK32;

pub(super) struct TrueHdr {
	context: VideoContext,
	lease: vfx::Lease,
	pipeline: ConvertPipeline,
	family: u32,
	extent: (u32, u32),
	pitch: u32,
	output_offset: u64,
	buffer: vk::Buffer,
	memory: vk::DeviceMemory,
	pointer: CUdeviceptr,
	cuda_memory: CUexternalMemory,
	images: Option<vfx::Images>,
	semaphores: [vk::Semaphore; 2],
	cuda_semaphores: [CUexternalSemaphore; 2],
	upload_fence: vk::Fence,
	value: u64,
	output_image: vk::Image,
	output_memory: vk::DeviceMemory,
	output_view: vk::ImageView,
	/// The upload was submitted and is not known to have finished: it may still
	/// read the capture.
	pending: bool,
	/// Nothing is left on the CUDA stream that uses this slot's memory.
	cuda_idle: bool,
	copied: bool,
}

/// Why a frame was not expanded.
pub(super) enum ProcessError {
	/// The upload failed, or never finished.
	Vulkan(vk::Result),
	/// The effect or CUDA failed. Vulkan is done with the capture, which can be
	/// converted without the effect; this slot cannot be used again.
	Effect(String),
}

impl TrueHdr {
	pub(super) fn new(context: &VideoContext, family: u32, extent: (u32, u32)) -> Result<Self, String> {
		let pitch = extent
			.0
			.checked_mul(4)
			.and_then(|bytes| bytes.checked_next_multiple_of(256))
			.ok_or("TrueHDR source row is too wide")?;
		let size = u64::from(pitch) * u64::from(extent.1);
		let limits = context.device_properties().limits;
		if size.saturating_mul(2) > u64::from(limits.max_storage_buffer_range) || !dispatchable(&limits, extent) {
			return Err("TrueHDR frame exceeds the GPU's compute limits".into());
		}
		check_support(context)?;
		let mut pipeline = ConvertPipeline::to_true_hdr_input(context, extent)?;
		let lease = match vfx::Lease::acquire(context) {
			Ok(lease) => lease,
			Err(error) => {
				// SAFETY: this pipeline has never been submitted.
				unsafe { pipeline.destroy(context.device()) };
				return Err(error);
			},
		};
		let mut slot = Self {
			context: context.clone(),
			lease,
			pipeline,
			family,
			extent,
			pitch,
			output_offset: size,
			buffer: vk::Buffer::null(),
			memory: vk::DeviceMemory::null(),
			pointer: 0,
			cuda_memory: std::ptr::null_mut(),
			images: None,
			semaphores: [vk::Semaphore::null(); 2],
			cuda_semaphores: [std::ptr::null_mut(); 2],
			upload_fence: vk::Fence::null(),
			value: 0,
			output_image: vk::Image::null(),
			output_memory: vk::DeviceMemory::null(),
			output_view: vk::ImageView::null(),
			pending: false,
			cuda_idle: true,
			copied: false,
		};
		slot.create_resources()?;
		Ok(slot)
	}

	fn create_resources(&mut self) -> Result<(), String> {
		use gpu::creating;
		let device = self.context.device();
		let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(MEMORY);
		// SAFETY: handles are stored immediately for partial initialization cleanup.
		unsafe {
			self.buffer = device
				.create_buffer(
					&vk::BufferCreateInfo::default()
						.size(self.output_offset * 2)
						.usage(USAGE)
						.push(&mut external),
					None,
				)
				.map_err(creating("TrueHDR shared buffer"))?;
			let requirements = device.get_buffer_memory_requirements(self.buffer);
			let index = gpu::find_memory_type(
				&self.context,
				requirements.memory_type_bits,
				vk::MemoryPropertyFlags::DEVICE_LOCAL,
			)?;
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(self.buffer);
			let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(MEMORY);
			self.memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(requirements.size)
						.memory_type_index(index)
						.push(&mut dedicated)
						.push(&mut export),
					None,
				)
				.map_err(creating("TrueHDR shared memory"))?;
			device
				.bind_buffer_memory(self.buffer, self.memory, 0)
				.map_err(creating("TrueHDR shared allocation"))?;
			self.upload_fence = device
				.create_fence(&vk::FenceCreateInfo::default(), None)
				.map_err(creating("TrueHDR upload fence"))?;

			let memory_ext = ash::khr::external_memory_fd::Device::load(self.context.instance(), device);
			let semaphore_ext = ash::khr::external_semaphore_fd::Device::load(self.context.instance(), device);
			let memory_fd = OwnedFd::from_raw_fd(
				memory_ext
					.get_memory_fd(
						&vk::MemoryGetFdInfoKHR::default()
							.memory(self.memory)
							.handle_type(MEMORY),
					)
					.map_err(creating("TrueHDR memory export"))?,
			);
			let effect = self.lease.effect.as_ref().unwrap();
			let _current = effect.cuda.push().map_err(|error| error.to_string())?;
			let cuda = effect.cuda.cuda;
			let mut memory = CUDA_EXTERNAL_MEMORY_HANDLE_DESC {
				type_: CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
				size: requirements.size,
				flags: 1, // CUDA_EXTERNAL_MEMORY_DEDICATED
				..Default::default()
			};
			memory.handle.fd = memory_fd.as_raw_fd();
			cuda.check(
				(cuda.import_external_memory)(&mut self.cuda_memory, &memory),
				"cuImportExternalMemory",
			)?;
			let _ = memory_fd.into_raw_fd(); // CUDA owns the fd on success.
			let mapping = CUDA_EXTERNAL_MEMORY_BUFFER_DESC {
				size: self.output_offset * 2,
				..Default::default()
			};
			cuda.check(
				(cuda.external_memory_get_mapped_buffer)(&mut self.pointer, self.cuda_memory, &mapping),
				"cuExternalMemoryGetMappedBuffer",
			)?;
			for (vulkan, imported) in self.semaphores.iter_mut().zip(&mut self.cuda_semaphores) {
				let mut timeline = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
				let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(SEMAPHORE);
				*vulkan = device
					.create_semaphore(
						&vk::SemaphoreCreateInfo::default().push(&mut timeline).push(&mut export),
						None,
					)
					.map_err(creating("TrueHDR timeline"))?;
				let fd = OwnedFd::from_raw_fd(
					semaphore_ext
						.get_semaphore_fd(
							&vk::SemaphoreGetFdInfoKHR::default()
								.semaphore(*vulkan)
								.handle_type(SEMAPHORE),
						)
						.map_err(creating("TrueHDR semaphore export"))?,
				);
				let mut semaphore = CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC {
					type_: CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_TIMELINE_SEMAPHORE_FD,
					..Default::default()
				};
				semaphore.handle.fd = fd.as_raw_fd();
				cuda.check(
					(effect.interop.import_semaphore)(imported, &semaphore),
					"cuImportExternalSemaphore",
				)?;
				let _ = fd.into_raw_fd();
			}

			self.output_image = device
				.create_image(
					&vk::ImageCreateInfo::default()
						.image_type(vk::ImageType::TYPE_2D)
						.format(PQ)
						.extent(gpu::extent_2d(self.extent))
						.mip_levels(1)
						.array_layers(1)
						.samples(vk::SampleCountFlags::TYPE_1)
						.usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED),
					None,
				)
				.map_err(creating("TrueHDR PQ image"))?;
			self.output_memory = gpu::allocate(
				&self.context,
				device.get_image_memory_requirements(self.output_image),
				&[vk::MemoryPropertyFlags::DEVICE_LOCAL],
				"TrueHDR PQ memory",
			)?;
			device
				.bind_image_memory(self.output_image, self.output_memory, 0)
				.map_err(creating("TrueHDR PQ bind"))?;
			self.output_view = device
				.create_image_view(
					&vk::ImageViewCreateInfo::default()
						.image(self.output_image)
						.format(PQ)
						.view_type(vk::ImageViewType::TYPE_2D)
						.subresource_range(gpu::color_range()),
					None,
				)
				.map_err(creating("TrueHDR PQ view"))?;
			self.pipeline.bind_output_buffer(device, self.buffer);
			self.images = Some(effect.bind_images(
				self.pointer,
				self.pointer + self.output_offset,
				self.extent,
				self.pitch as i32,
			)?);
		}
		Ok(())
	}

	pub(super) fn configure(&mut self, parameters: AutoHdrParameters) -> Result<(), String> {
		self.lease.effect.as_mut().unwrap().configure(parameters)
	}

	/// # Safety
	///
	/// The command buffer is recording. The input and descriptors outlive the
	/// upload, and the previous read of the shared allocation is completed.
	pub(super) unsafe fn record_upload(
		&mut self,
		cmd: vk::CommandBuffer,
		sampler: vk::Sampler,
		source: &SourceBinding,
		acquire_source: vk::ImageMemoryBarrier<'_>,
		gamma: u32,
		layers: &[SampledView; 2],
	) {
		use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
		let device = self.context.device();
		// SAFETY: guaranteed by the caller, including ownership of the input.
		unsafe {
			self.pipeline.bind_images(device, sampler, source.view, layers, None);
			let previous = vk::BufferMemoryBarrier::default()
				.buffer(self.buffer)
				.size(vk::WHOLE_SIZE)
				.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
				.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
				.src_access_mask(Access::TRANSFER_READ)
				.dst_access_mask(Access::SHADER_WRITE);
			barrier(
				device,
				cmd,
				(Stage::ALL_COMMANDS, Stage::COMPUTE_SHADER),
				&[previous],
				&[acquire_source],
			);
			// Shader consumes the first six 32-bit push words.
			let mut push: PushConstants = std::mem::zeroed();
			push.width = self.extent.0;
			push.height = self.extent.1;
			push.source_max_x = source.extent.0.saturating_sub(1);
			push.source_max_y = source.extent.1.saturating_sub(1);
			push.output_format = self.pitch / 4;
			push.color_space = gamma;
			self.pipeline.record_dispatch(device, cmd, &push);

			let release = vk::BufferMemoryBarrier::default()
				.buffer(self.buffer)
				.size(vk::WHOLE_SIZE)
				.src_queue_family_index(self.family)
				.dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
				.src_access_mask(Access::SHADER_WRITE);
			let source = transition(
				source.image,
				(Layout::SHADER_READ_ONLY_OPTIMAL, Layout::GENERAL),
				(Access::SHADER_READ, Access::MEMORY_READ | Access::MEMORY_WRITE),
			);
			barrier(
				device,
				cmd,
				(Stage::COMPUTE_SHADER, Stage::BOTTOM_OF_PIPE),
				&[release],
				&[source],
			);
		}
	}

	/// Submit the recorded upload, run the effect and wait for both.
	pub(super) fn process(&mut self, queue: vk::Queue, cmd: vk::CommandBuffer) -> Result<(), ProcessError> {
		let device = self.context.device();
		let value = self.value + 1;
		let buffers = [cmd];
		let semaphores = [self.semaphores[0]];
		let signals = [value];
		let mut timeline = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&signals);
		let submit = vk::SubmitInfo::default()
			.command_buffers(&buffers)
			.signal_semaphores(&semaphores)
			.push(&mut timeline);
		// SAFETY: the converter recorded cmd on this queue, and all objects live
		// through completion. CUDA is only enqueued after Vulkan accepted it.
		unsafe {
			device
				.end_command_buffer(cmd)
				.and_then(|()| device.reset_fences(&[self.upload_fence]))
				.and_then(|()| self.context.submit(queue, &[submit], self.upload_fence))
				.map_err(ProcessError::Vulkan)?;
		}
		self.pending = true;
		let inferred = self.run_and_wait(value);
		// A failed asynchronous inference must never leave the graphics queue
		// waiting for a value that CUDA will not signal.
		// SAFETY: CUDA waited for the upload. Retire the Vulkan submission
		// before resetting its command buffer.
		unsafe {
			self.context
				.device()
				.wait_for_fences(&[self.upload_fence], true, GPU_WAIT_TIMEOUT.as_nanos() as u64)
		}
		.map_err(ProcessError::Vulkan)?;
		self.pending = false;
		inferred.map_err(ProcessError::Effect)?;
		self.value = value;

		Ok(())
	}

	fn run_and_wait(&mut self, value: u64) -> Result<(), String> {
		self.cuda_idle = false;
		let effect = self.lease.effect.as_ref().unwrap();
		let _current = effect.cuda.push().map_err(|error| error.to_string())?;
		let cuda = effect.cuda.cuda;
		let mut wait = CUDA_EXTERNAL_SEMAPHORE_WAIT_PARAMS::default();
		let mut signal = CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS::default();
		wait.params.fence.value = value;
		signal.params.fence.value = value;
		// SAFETY: the semaphore orders transfer of the dedicated buffer to CUDA,
		// then orders the release after all reads and writes on this stream.
		let enqueued = unsafe {
			cuda.check(
				(effect.interop.wait_semaphore)(&self.cuda_semaphores[0], &wait, 1, effect.stream),
				"cuWaitExternalSemaphoresAsync",
			)
			.and_then(|()| effect.run())
			.and_then(|()| {
				cuda.check(
					(effect.interop.signal_semaphore)(&self.cuda_semaphores[1], &signal, 1, effect.stream),
					"cuSignalExternalSemaphoresAsync",
				)
			})
		};
		// After a failed call too: what was enqueued before it still uses the
		// shared memory, which is freed only once the stream is empty.
		//
		// A bounded query detects asynchronous CUDA errors and avoids waiting
		// on a Vulkan queue whose producer may have failed. Sleep between
		// queries so the encode thread does not busy-spin while CUDA runs.
		let deadline = Instant::now() + GPU_WAIT_TIMEOUT;
		let finished = loop {
			// SAFETY: the effect's own stream, with its context current.
			match unsafe { (effect.interop.query_stream)(effect.stream) } {
				CUDA_ERROR_NOT_READY if Instant::now() < deadline => std::thread::sleep(Duration::from_micros(50)),
				status => break cuda.check(status, "cuStreamQuery"),
			}
		};
		self.cuda_idle = finished.is_ok();
		enqueued.and(finished)
	}

	/// # Safety
	///
	/// The prepass completed and the command buffer belongs to the owning queue.
	pub(super) unsafe fn record_output(&self, cmd: vk::CommandBuffer) {
		use vk::{AccessFlags as Access, ImageLayout as Layout, PipelineStageFlags as Stage};
		let device = self.context.device();
		let acquire = vk::BufferMemoryBarrier::default()
			.buffer(self.buffer)
			.size(vk::WHOLE_SIZE)
			.src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
			.dst_queue_family_index(self.family)
			.dst_access_mask(Access::TRANSFER_READ);
		let old = if self.copied {
			Layout::GENERAL
		} else {
			Layout::UNDEFINED
		};
		let target = transition(
			self.output_image,
			(old, Layout::TRANSFER_DST_OPTIMAL),
			(Access::MEMORY_READ | Access::MEMORY_WRITE, Access::TRANSFER_WRITE),
		);
		// SAFETY: the submit waits on the external timeline to establish the
		// device memory dependency, and both objects live through completion.
		unsafe {
			barrier(
				device,
				cmd,
				(Stage::ALL_COMMANDS, Stage::TRANSFER),
				&[acquire],
				&[target],
			);
			let copy = vk::BufferImageCopy::default()
				.buffer_offset(self.output_offset)
				.buffer_row_length(self.pitch / 4)
				.image_extent(gpu::extent_2d(self.extent))
				.image_subresource(gpu::subresource(vk::ImageAspectFlags::COLOR));
			device.cmd_copy_buffer_to_image(
				cmd,
				self.buffer,
				self.output_image,
				Layout::TRANSFER_DST_OPTIMAL,
				&[copy],
			);
			let sampled = transition(
				self.output_image,
				(Layout::TRANSFER_DST_OPTIMAL, Layout::GENERAL),
				(Access::TRANSFER_WRITE, Access::SHADER_READ),
			);
			barrier(device, cmd, (Stage::TRANSFER, Stage::COMPUTE_SHADER), &[], &[sampled]);
		}
	}

	pub(super) fn source(&self) -> SourceBinding {
		SourceBinding {
			image: self.output_image,
			view: self.output_view,
			extent: self.extent,
			scaled: false,
			first_use: false,
		}
	}

	pub(super) fn ready(&self) -> (vk::Semaphore, u64) {
		(self.semaphores[1], self.value)
	}

	pub(super) fn submitted(&mut self) {
		self.copied = true;
	}

	pub(super) fn pending(&self) -> bool {
		self.pending
	}
}

impl Drop for TrueHdr {
	fn drop(&mut self) {
		if !self.cuda_idle || !self.release_cuda() {
			// The driver may still use the memory or semaphores. Keep the device
			// and effect alive and leave its GPU lease retired for this process.
			crate::kept::keep((self.lease.effect.take(), self.images.take(), self.context.clone()));
			tracing::warn!("TrueHDR stays off until the server restarts: CUDA may still use its memory");
			return;
		}
		let device = self.context.device();
		// SAFETY: the converter waits for the final Vulkan submit before Drop.
		// Uncertain GPU ownership is handled by retaining the entire slot.
		unsafe {
			self.pipeline.destroy(device);
			device.destroy_image_view(self.output_view, None);
			device.destroy_image(self.output_image, None);
			device.free_memory(self.output_memory, None);
			for semaphore in self.semaphores {
				device.destroy_semaphore(semaphore, None);
			}
			device.destroy_fence(self.upload_fence, None);
			device.destroy_buffer(self.buffer, None);
			device.free_memory(self.memory, None);
		}
	}
}

impl TrueHdr {
	fn release_cuda(&self) -> bool {
		let effect = self.lease.effect.as_ref().unwrap();
		let Ok(_current) = effect.cuda.push() else {
			return self.cuda_memory.is_null() && self.cuda_semaphores.iter().all(|semaphore| semaphore.is_null());
		};
		let cuda = effect.cuda.cuda;
		let mut released = true;
		// SAFETY: the slot is idle and the owning context is current. Release
		// the mapped pointer before destroying its external memory object.
		unsafe {
			if self.pointer != 0 {
				released &= (cuda.mem_free)(self.pointer) == CUDA_SUCCESS;
			}
			for semaphore in self
				.cuda_semaphores
				.into_iter()
				.filter(|semaphore| !semaphore.is_null())
			{
				released &= (effect.interop.destroy_semaphore)(semaphore) == CUDA_SUCCESS;
			}
			if !self.cuda_memory.is_null() && released {
				released = (cuda.destroy_external_memory)(self.cuda_memory) == CUDA_SUCCESS;
			}
		}
		released
	}
}

fn check_support(context: &VideoContext) -> Result<(), String> {
	let instance = context.instance();
	let gpu = context.physical_device();
	let device = context.device();
	// SAFETY: queries on this live context. Entry points are present only when
	// the device extensions required for FD export were enabled.
	unsafe {
		for symbol in [c"vkGetMemoryFdKHR", c"vkGetSemaphoreFdKHR"] {
			if instance
				.get_device_proc_addr(device.handle(), symbol.as_ptr())
				.is_none()
			{
				return Err(format!("TrueHDR Vulkan context lacks {}", symbol.to_string_lossy()));
			}
		}
		let mut memory = vk::ExternalBufferProperties::default();
		instance.get_physical_device_external_buffer_properties(
			gpu,
			&vk::PhysicalDeviceExternalBufferInfo::default()
				.handle_type(MEMORY)
				.usage(USAGE),
			&mut memory,
		);
		let mut timeline = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		let mut semaphore = vk::ExternalSemaphoreProperties::default();
		instance.get_physical_device_external_semaphore_properties(
			gpu,
			&vk::PhysicalDeviceExternalSemaphoreInfo::default()
				.handle_type(SEMAPHORE)
				.push(&mut timeline),
			&mut semaphore,
		);
		if !memory
			.external_memory_properties
			.external_memory_features
			.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
			|| !semaphore
				.external_semaphore_features
				.contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
		{
			return Err("TrueHDR needs an exportable opaque-fd Vulkan buffer and timeline semaphore".into());
		}
	}
	Ok(())
}
