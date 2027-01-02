//! PyroWave's view of the stream's Vulkan device and queue, and imported images.

use crate::session::capture::frame::ExportedFrame;
use crate::session::stream::video::pipeline::dmabuf::same_buffer;
use crate::session::stream::video::pipeline::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use ash::vk;
use pixelforge::VideoContext;
use serde::{Deserialize, Serialize};
use std::ffi::CStr;
use std::os::fd::{BorrowedFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::rc::Rc;

use super::ffi::{
	Api, DeviceHandle, ExternalImage, GpuSyncOperation, ImageCreateInfo, ImageHandle, ImageView, ResultCode, SUCCESS,
	SyncObjectCreateInfo, SyncObjectHandle, Uuid, check, check_frame,
};

/// Automatic picks the queue by GPU and frame (see `PyroWaveQueueMode::queues`).
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PyroWaveQueueMode {
	#[default]
	Auto,
	Graphics,
	Compute,
}

impl PyroWaveQueueMode {
	/// The queues to encode on, on a GPU of `vendor_id` that has a compute queue
	/// family of its own or not.
	///
	/// Automatic uses that family on AMD, for finished frames: beside a GPU-bound
	/// game an encode on the graphics queue waits for the frames the game has
	/// queued there, about 14 ms on an RX 9070 XT, while the compute queue starts
	/// it at once, also without high priority, which the driver refuses to an
	/// ordinary user. A composited frame has waited there already: its encode
	/// follows the render on the graphics queue without another wait, where it
	/// is not slowed down by the game either. On NVIDIA the queues measured the
	/// same, and Intel was not measured.
	pub(super) fn queues(self, vendor_id: u32, dedicated_compute: bool) -> Queues {
		const AMD: u32 = 0x1002;
		let (finished, rendering) = match self {
			Self::Compute => (vk::QueueFlags::COMPUTE, vk::QueueFlags::COMPUTE),
			Self::Auto if vendor_id == AMD && dedicated_compute => (vk::QueueFlags::COMPUTE, vk::QueueFlags::GRAPHICS),
			Self::Auto | Self::Graphics => (vk::QueueFlags::GRAPHICS, vk::QueueFlags::GRAPHICS),
		};
		Queues { finished, rendering }
	}
}

/// Where encodes are submitted.
///
/// An encoder may change the queue between frames: one submission has finished
/// before the next, Granite shares its buffers and uploaded images between the
/// queue families, and every image the encoder writes is discarded at the start
/// of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Queues {
	/// For a frame the GPU has finished.
	pub(super) finished: vk::QueueFlags,
	/// For a composited frame whose render the GPU waits for.
	pub(super) rendering: vk::QueueFlags,
}

// Compatibility creation starts on graphics, or on compute when HIGH global
// priority is requested and granted (Granite's HIGH priority only applies to
// async compute). Failure of an optional queue preference leaves graphics
// usable, including fallback API failure.
pub(super) fn select_queue(
	requested: vk::QueueFlags,
	mut select: impl FnMut(vk::QueueFlags) -> ResultCode,
) -> (vk::QueueFlags, ResultCode) {
	let result = select(requested);
	if result == SUCCESS {
		(requested, result)
	} else {
		let _ = select(vk::QueueFlags::GRAPHICS);
		(vk::QueueFlags::GRAPHICS, result)
	}
}

/// The global queue priority to request. Granite grants HIGH only to async
/// compute (creating the device with it selects compute), so only an explicit
/// compute preference asks for it. Automatic uses compute at normal priority;
/// what HIGH costs the game has not been measured yet.
pub(super) fn requested_global_priority(mode: PyroWaveQueueMode) -> vk::QueueGlobalPriorityKHR {
	match mode {
		PyroWaveQueueMode::Compute => vk::QueueGlobalPriorityKHR::HIGH,
		PyroWaveQueueMode::Auto | PyroWaveQueueMode::Graphics => vk::QueueGlobalPriorityKHR::MEDIUM,
	}
}

pub(super) struct Device {
	pub(super) api: Rc<Api>,
	pub(super) handle: DeviceHandle,
	pub(super) name: String,
	pub(super) queues: Queues,
}

impl Device {
	pub(super) fn for_video_context(
		api: Rc<Api>,
		context: &VideoContext,
		mode: PyroWaveQueueMode,
		log_selection: bool,
	) -> Result<Rc<Self>, String> {
		let mut ids = vk::PhysicalDeviceIDProperties::default();
		let mut properties = vk::PhysicalDeviceProperties2 {
			p_next: (&mut ids as *mut vk::PhysicalDeviceIDProperties<'_>).cast(),
			..Default::default()
		};
		// SAFETY: handles originate from the live VideoContext and output structs
		// remain valid for the duration of the call.
		unsafe {
			context
				.instance()
				.get_physical_device_properties2(context.physical_device(), &mut properties);
		}
		let device_name = unsafe { CStr::from_ptr(properties.properties.device_name.as_ptr()) }
			.to_string_lossy()
			.into_owned();
		if properties.properties.device_type == vk::PhysicalDeviceType::CPU {
			return Err(format!(
				"PyroWave refuses software Vulkan device '{device_name}'; a hardware Vulkan GPU is required"
			));
		}
		let device_uuid = Uuid { uuid: ids.device_uuid };
		let driver_uuid = Uuid { uuid: ids.driver_uuid };
		let requested_priority = requested_global_priority(mode);
		let mut handle = ptr::null_mut();
		// SAFETY: all pointers reference initialized values for the call, and the
		// returned owned handle is destroyed by Drop.
		let create_result = unsafe {
			(api.create_device_by_compat)(
				properties.properties.vendor_id,
				properties.properties.device_id,
				&device_uuid,
				&driver_uuid,
				ptr::null(),
				requested_priority,
				&mut handle,
			)
		};
		if create_result != SUCCESS && requested_priority != vk::QueueGlobalPriorityKHR::MEDIUM {
			handle = ptr::null_mut();
			check(
				unsafe {
					(api.create_device_by_compat)(
						properties.properties.vendor_id,
						properties.properties.device_id,
						&device_uuid,
						&driver_uuid,
						ptr::null(),
						vk::QueueGlobalPriorityKHR::MEDIUM,
						&mut handle,
					)
				},
				"matching the PyroWave Vulkan device",
			)?;
		} else {
			check(create_result, "matching the PyroWave Vulkan device")?;
		}
		if handle.is_null() {
			return Err("PyroWave returned a null device".to_string());
		}
		// SAFETY: `handle` is a valid live PyroWave device.
		if !unsafe { (api.confirm_interop)(handle) } {
			// SAFETY: no child objects exist yet.
			unsafe { (api.destroy_device)(handle) };
			return Err("PyroWave device does not support DMA-BUF interoperability".to_string());
		}
		// SAFETY: `handle` is a valid live PyroWave device.
		let actual_priority = unsafe { (api.get_global_priority)(handle) };
		// SAFETY: a plain query on the live VideoContext.
		let families = unsafe {
			context
				.instance()
				.get_physical_device_queue_family_properties(context.physical_device())
		};
		let dedicated = families.iter().any(|q| {
			q.queue_count != 0
				&& q.queue_flags.contains(vk::QueueFlags::COMPUTE)
				&& !q.queue_flags.contains(vk::QueueFlags::GRAPHICS)
		});
		// A compute preference holds HIGH priority when it was granted (without
		// CAP_SYS_NICE, RADV refuses it and the device falls back to MEDIUM).
		let mut queues = mode.queues(properties.properties.vendor_id, dedicated);
		let (selected, result) = select_queue(queues.finished, |flags| unsafe { (api.set_queue_type)(handle, flags) });
		queues.finished = selected;
		if log_selection {
			tracing::info!(requested_mode = ?mode, queue_preference = ?selected, composited_queue_preference = ?queues.rendering, dedicated_compute_available = dedicated, selection_result = result, requested_priority = ?requested_priority, global_priority = ?actual_priority, "PyroWave queue selection (library falls back to graphics when compute is unavailable)");
		}
		Ok(Rc::new(Self {
			api,
			handle,
			name: device_name,
			queues,
		}))
	}

	/// Choose the queue of the next encode, which waits for a render or not.
	pub(super) fn select_queue_for(&self, rendering: bool) {
		if self.queues.finished == self.queues.rendering {
			return;
		}
		let queue = if rendering {
			self.queues.rendering
		} else {
			self.queues.finished
		};
		// SAFETY: a live device; the call only stores the queue for later command
		// buffers. It refuses nothing but unknown flags.
		unsafe { (self.api.set_queue_type)(self.handle, queue) };
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// SAFETY: children retain Rc<Device>, so this runs after all children.
		unsafe { (self.api.destroy_device)(self.handle) };
	}
}

/// Per-frame imported DMA-BUF image owned for one encode submission.
///
/// Imports are deliberately not cached across frames (matching
/// `pipeline::dmabuf::DmaBufImporter`): Granite enables `bufferDeviceAddress`,
/// so RADV adds every live imported DMA-BUF BO to its device-wide
/// `global_bo_list` on every `vkQueueSubmit`. Keeping idle swapchain buffers
/// imported forces `amdgpu` implicit sync to stall every encode on whatever
/// the game GPU is rendering into the *other* swapchain buffers (10–14 ms on
/// dual-GPU hosts) and attaches the encoder's fence back onto those buffers.
/// Dropping `ImportedImage` right after the encode fence signals queues
/// destruction and advances Granite's frame context, so the next encode's
/// `next_frame_context()` frees the prior `VkDeviceMemory` before submitting.
pub(super) struct ImportedImage {
	device: Rc<Device>,
	handle: ImageHandle,
}

impl ImportedImage {
	pub(super) fn external(&self) -> ExternalImage {
		ExternalImage {
			image: self.handle,
			queue_family_index: vk::QUEUE_FAMILY_EXTERNAL,
		}
	}
}

/// The persistent import of a Vulkan RGB conversion target. Unlike capture
/// imports, this allocation belongs to the stream and has no game-side users.
pub(crate) struct SharedRgbInput {
	pub(super) image: ImportedImage,
	pub(super) view: ImageView,
}

impl Drop for ImportedImage {
	fn drop(&mut self) {
		// SAFETY: the image handle is owned by this wrapper and is dropped only
		// when no submitted GPU work still reads it (or during encoder teardown).
		unsafe { (self.device.api.destroy_image)(self.handle) };
	}
}

/// The fence of the GPU work that writes the source, imported for the one
/// submission that waits for it.
pub(super) struct RenderFence {
	device: Rc<Device>,
	handle: SyncObjectHandle,
}

impl RenderFence {
	/// What the submission waits for before it reads the source.
	pub(super) fn acquire(&self) -> GpuSyncOperation {
		// SAFETY: this wrapper owns the live sync object.
		GpuSyncOperation::binary(unsafe { (self.device.api.get_sync_object_semaphore)(self.handle) })
	}
}

impl Drop for RenderFence {
	fn drop(&mut self) {
		// SAFETY: the sync object is owned by this wrapper and is dropped only
		// when no submitted GPU work still waits for it (or was never submitted).
		unsafe { (self.device.api.destroy_sync_object)(self.handle) };
	}
}

/// A DMA-BUF to import: a frame's source or a late-composition layer. The
/// borrowed descriptors stay open for the borrow (owned by the frame).
pub(super) struct DmabufDesc<'a> {
	planes: [(std::os::fd::BorrowedFd<'a>, u32, u32); 4],
	plane_count: usize,
	width: u32,
	height: u32,
	fourcc: u32,
	modifier: u64,
}

impl<'a> DmabufDesc<'a> {
	pub(super) fn planes(&self) -> &[(std::os::fd::BorrowedFd<'a>, u32, u32)] {
		&self.planes[..self.plane_count]
	}

	pub(super) fn from_frame(frame: &'a ExportedFrame) -> Option<Self> {
		let first = frame.planes().next()?;
		let mut planes = [(first.fd, 0, 0); 4];
		let mut plane_count = 0;
		for plane in frame.planes().take(4) {
			planes[plane_count] = (plane.fd, plane.offset, plane.stride);
			plane_count += 1;
		}
		Some(Self {
			planes,
			plane_count,
			width: frame.width,
			height: frame.height,
			fourcc: frame.format,
			modifier: frame.modifier,
		})
	}

	pub(super) fn from_dmabuf(dmabuf: &'a smithay::backend::allocator::dmabuf::Dmabuf) -> Option<Self> {
		use smithay::backend::allocator::Buffer;
		let first = dmabuf.handles().next()?;
		let mut planes = [(first, 0, 0); 4];
		let mut plane_count = 0;
		for ((fd, offset), stride) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).take(4) {
			planes[plane_count] = (fd, offset, stride);
			plane_count += 1;
		}
		Some(Self {
			planes,
			plane_count,
			width: dmabuf.width(),
			height: dmabuf.height(),
			fourcc: dmabuf.format().code as u32,
			modifier: dmabuf.format().modifier.into(),
		})
	}
}

pub(super) fn drm_fourcc_to_vk(fourcc: u32) -> Result<vk::Format, String> {
	crate::gpu::sampled_vk_format(fourcc)
		.ok_or_else(|| format!("unsupported compositor DRM fourcc 0x{fourcc:08x} for PyroWave"))
}

impl Device {
	/// Import a `sync_file` as the binary semaphore of one submission. The
	/// caller keeps its descriptor.
	pub(super) fn import_fence(self: &Rc<Self>, fence: BorrowedFd<'_>) -> Result<RenderFence, String> {
		let fd = fence
			.try_clone_to_owned()
			.map_err(|error| format!("duplicating the render fence: {error}"))?
			.into_raw_fd();
		let info = SyncObjectCreateInfo {
			device: self.handle,
			external_handle: fd as usize,
			handle_type: vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD,
			semaphore_type: vk::SemaphoreType::BINARY,
			import_flags: vk::SemaphoreImportFlags::TEMPORARY,
		};
		let mut handle = ptr::null_mut();
		// SAFETY: the device is live and both pointers are valid for the call. On
		// success the semaphore owns `fd`.
		let result = unsafe { (self.api.create_sync_object)(&info, &mut handle) };
		if result != SUCCESS {
			// SAFETY: the API only takes the descriptor on a successful import.
			unsafe { libc::close(fd) };
		}
		check(result, "importing the compositor's render fence into PyroWave")?;
		if handle.is_null() {
			return Err("PyroWave returned a null sync object".to_string());
		}
		Ok(RenderFence {
			device: Rc::clone(self),
			handle,
		})
	}

	/// Import one DMA-BUF for a single encode submission. Nothing reading the
	/// source is submitted here, so every failure leaves it unreferenced by the GPU.
	pub(super) fn import(self: &Rc<Self>, desc: &DmabufDesc<'_>) -> Result<(ImportedImage, ImageView), EncodeFailure> {
		let rejected = |message: String| {
			EncodeFailure::new(
				EncodeStage::Import,
				Recovery::DropFrame,
				SourceAccess::NotSubmitted,
				message,
			)
		};
		// Borrowed from the frame's source lease: open and unrecycled for this call.
		let Some(&(first_fd, _, _)) = desc.planes().first() else {
			return Err(rejected("compositor exported a DMA-BUF without planes".to_string()));
		};
		if desc.planes()[1..].iter().any(|&(fd, _, _)| !same_buffer(first_fd, fd)) {
			return Err(rejected(
				"PyroWave cannot import a DMA-BUF whose planes are in different buffers".to_string(),
			));
		}
		let format = drm_fourcc_to_vk(desc.fourcc).map_err(rejected)?;
		let imported_fd = first_fd
			.try_clone_to_owned()
			.map_err(|e| rejected(format!("duplicating DMA-BUF import fd: {e}")))?
			.into_raw_fd();
		let mut plane_layouts = [vk::SubresourceLayout::default(); 4];
		for (dst, &(_, offset, stride)) in plane_layouts.iter_mut().zip(desc.planes()) {
			*dst = vk::SubresourceLayout::default()
				.offset(offset as u64)
				.row_pitch(stride as u64);
		}
		let plane_layouts = &plane_layouts[..desc.planes().len()];
		let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
			.drm_format_modifier(desc.modifier)
			.plane_layouts(plane_layouts);
		let mut vk_info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(format)
			.extent(vk::Extent3D {
				width: desc.width,
				height: desc.height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
			.usage(vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED);
		// PyroWave adds VkExternalMemoryImageCreateInfo from handle_type;
		// supplying it here too duplicates an sType in the final chain.
		vk_info.p_next = (&mut modifier as *mut vk::ImageDrmFormatModifierExplicitCreateInfoEXT<'_>).cast();
		self.import_image(imported_fd, vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, &vk_info)
	}

	pub(super) fn import_rgb(
		self: &Rc<Self>,
		fd: OwnedFd,
		info: &vk::ImageCreateInfo<'_>,
	) -> Result<SharedRgbInput, EncodeFailure> {
		let (image, view) = self.import_image(fd.into_raw_fd(), vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD, info)?;
		Ok(SharedRgbInput { image, view })
	}

	fn import_image(
		self: &Rc<Self>,
		imported_fd: i32,
		handle_type: vk::ExternalMemoryHandleTypeFlags,
		vk_info: &vk::ImageCreateInfo<'_>,
	) -> Result<(ImportedImage, ImageView), EncodeFailure> {
		let info = ImageCreateInfo {
			device: self.handle,
			external_handle: imported_fd as usize,
			handle_type,
			// The C call consumes this structure synchronously.
			image_create_info: (vk_info as *const vk::ImageCreateInfo<'_>).cast(),
		};
		let mut handle = ptr::null_mut();
		// SAFETY: the entire pNext chain and plane layout slice remain alive for
		// the call. On success PyroWave owns imported_fd.
		let result = unsafe { (self.api.create_image)(&info, &mut handle) };
		if result != SUCCESS {
			// SAFETY: the API only takes handle ownership on successful import.
			unsafe { libc::close(imported_fd) };
			check_frame(
				result,
				EncodeStage::Import,
				SourceAccess::NotSubmitted,
				"importing external Vulkan image into PyroWave",
			)?;
		}
		if handle.is_null() {
			return Err(EncodeFailure::new(
				EncodeStage::Import,
				Recovery::DropFrame,
				SourceAccess::NotSubmitted,
				"PyroWave returned a null imported image",
			));
		}
		let image = ImportedImage {
			device: Rc::clone(self),
			handle,
		};
		let mut view = ImageView::default();
		// SAFETY: `image` owns `handle` and remains alive if this returns Ok, or
		// destroys `handle` on drop if this returns Err. SAMPLED usage matches
		// the imported VkImageCreateInfo.
		check_frame(
			unsafe {
				(self.api.get_image_view)(
					image.handle,
					vk::ImageAspectFlags::COLOR,
					vk::ImageUsageFlags::SAMPLED,
					&mut view,
				)
			},
			EncodeStage::Import,
			SourceAccess::NotSubmitted,
			"creating the PyroWave imported image view",
		)?;
		Ok((image, view))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::config::VideoStreamConfig;

	#[test]
	fn known_compositor_formats_map_without_cpu_conversion() {
		for fourcc in [0x34324241, 0x34325241, 0x30334241, 0x30335241, 0x48344241] {
			assert!(drm_fourcc_to_vk(fourcc).is_ok());
		}
	}

	#[test]
	fn automatic_encodes_finished_frames_on_async_compute_on_amd() {
		const AMD: u32 = 0x1002;
		const NVIDIA: u32 = 0x10de;
		const INTEL: u32 = 0x8086;
		let default_config = toml::from_str::<VideoStreamConfig>("").unwrap();
		assert_eq!(default_config.pyrowave_queue, PyroWaveQueueMode::Auto);
		let queue = |mode: &str, vendor, dedicated| {
			let config = toml::from_str::<VideoStreamConfig>(&format!("pyrowave_queue = '{mode}'")).unwrap();
			let queues = config.pyrowave_queue.queues(vendor, dedicated);
			(queues.finished, queues.rendering)
		};
		const GRAPHICS: vk::QueueFlags = vk::QueueFlags::GRAPHICS;
		const COMPUTE: vk::QueueFlags = vk::QueueFlags::COMPUTE;
		assert_eq!(queue("auto", AMD, true), (COMPUTE, GRAPHICS));
		assert_eq!(queue("auto", AMD, false), (GRAPHICS, GRAPHICS));
		for vendor in [NVIDIA, INTEL] {
			assert_eq!(queue("auto", vendor, true), (GRAPHICS, GRAPHICS));
		}
		for vendor in [AMD, NVIDIA, INTEL] {
			assert_eq!(queue("graphics", vendor, true), (GRAPHICS, GRAPHICS));
			assert_eq!(queue("compute", vendor, true), (COMPUTE, COMPUTE));
		}
		assert!(toml::from_str::<VideoStreamConfig>("pyrowave_queue = 'high'").is_err());
	}

	#[test]
	fn compute_selection_failure_uses_safe_graphics_default() {
		let mut attempts = Vec::new();
		let (flags, result) = select_queue(vk::QueueFlags::COMPUTE, |flags| {
			attempts.push(flags);
			if flags == vk::QueueFlags::COMPUTE { -1 } else { SUCCESS }
		});
		assert_eq!(flags, vk::QueueFlags::GRAPHICS);
		assert_eq!(result, -1);
		assert_eq!(attempts, [vk::QueueFlags::COMPUTE, vk::QueueFlags::GRAPHICS]);
		let (flags, _) = select_queue(vk::QueueFlags::COMPUTE, |_| -1);
		assert_eq!(flags, vk::QueueFlags::GRAPHICS);
	}

	#[test]
	fn only_a_compute_preference_requests_high_priority() {
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Compute),
			vk::QueueGlobalPriorityKHR::HIGH
		);
		// Requesting HIGH would move the device to compute on every GPU.
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Auto),
			vk::QueueGlobalPriorityKHR::MEDIUM
		);
		assert_eq!(
			requested_global_priority(PyroWaveQueueMode::Graphics),
			vk::QueueGlobalPriorityKHR::MEDIUM
		);
	}
}
