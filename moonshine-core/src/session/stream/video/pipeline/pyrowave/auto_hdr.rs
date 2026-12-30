//! Shared RGB handoff for PyroWave Auto HDR. Range, chroma and coding transfer
//! are applied once, by PyroWave, after the effect and late composition.

use std::os::fd::{FromRawFd, OwnedFd};
use std::time::Duration;

use ash::vk::{self, TaggedStructure};
use pixelforge::VideoContext;

use super::super::convert::{ColorSpace, InputConverter};
use super::super::dmabuf::DmaBufImporter;
use super::super::failure::{EncodeFailure, EncodeStage, Recovery, SourceAccess};
use super::super::overlay::{import_layers, import_source, layers};
use crate::session::auto_hdr::SdrToHdr;
use crate::session::capture::frame::{ExportedFrame, FrameColorSpace};
use crate::session::stream::video::format::TransferFunction;
use crate::session::stream::video::pyrowave::{PyroWaveEncoder, SharedRgbInput};

const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;

pub(super) struct AutoHdrInput {
	converter: InputConverter,
	importer: DmaBufImporter,
	target: RgbImage,
	/// Keeps the PyroWave import alive between the two completion waits.
	pub(super) input: SharedRgbInput,
	first_use: bool,
	true_hdr_failed: bool,
	extent: (u32, u32),
}

impl AutoHdrInput {
	pub(super) fn new(context: &VideoContext, encoder: &PyroWaveEncoder, extent: (u32, u32)) -> Result<Self, String> {
		let (target, input) = RgbImage::create(context, encoder, extent)?;
		Ok(Self {
			converter: InputConverter::new_rgb(context.clone(), extent)?,
			importer: DmaBufImporter::new(context.clone()),
			target,
			input,
			first_use: true,
			true_hdr_failed: false,
			extent,
		})
	}

	pub(super) fn prepare(
		&mut self,
		frame: &mut ExportedFrame,
		transfer: TransferFunction,
		render_bound: Duration,
	) -> Result<(), EncodeFailure> {
		let not_imported = |message| {
			EncodeFailure::new(
				EncodeStage::Import,
				Recovery::DropFrame,
				SourceAccess::NotSubmitted,
				message,
			)
		};
		if (frame.width, frame.height) != self.extent {
			return Err(not_imported(
				"Auto HDR capture no longer matches the PyroWave stream extent".into(),
			));
		}
		let (source, format) = import_source(&self.importer, frame).map_err(not_imported)?;
		let imports = import_layers(&self.importer, frame).map_err(not_imported)?;
		frame.wait_ready(render_bound).map_err(|message| {
			EncodeFailure::new(EncodeStage::Import, Recovery::Terminal, SourceAccess::Unknown, message)
		})?;
		self.converter
			.select_auto_hdr(frame, transfer, &mut self.true_hdr_failed)
			.map_err(|message| {
				EncodeFailure::new(
					EncodeStage::Import,
					Recovery::Terminal,
					SourceAccess::NotSubmitted,
					message,
				)
			})?;
		let (space, white) = match frame.sdr_to_hdr.expect("selected Auto HDR conversion") {
			SdrToHdr::VulkanItm(itm) if transfer == TransferFunction::Hlg => {
				(ColorSpace::AutoHdrHlg(itm, frame.color_space), itm.sdr_white_nits)
			},
			SdrToHdr::VulkanItm(itm) => (ColorSpace::AutoHdr(itm), itm.sdr_white_nits),
			SdrToHdr::TrueHdr { parameters, .. } if transfer == TransferFunction::Hlg => {
				(ColorSpace::Hlg(FrameColorSpace::Bt2020Pq), parameters.sdr_white_nits)
			},
			SdrToHdr::TrueHdr { parameters, .. } => (ColorSpace::Bt2020, parameters.sdr_white_nits),
			SdrToHdr::ReferenceWhite(white) => (ColorSpace::SrgbToBt2020Pq, white),
		};
		self.converter.set_color(space, true, f32::from(white));
		let result = self.converter.convert_to_external_rgb(
			&source,
			format,
			&layers(frame, &imports),
			self.target.image,
			self.target.view,
			self.first_use,
		);
		if let Err(error) = result {
			let uncertain = self.converter.stalled || error == vk::Result::ERROR_DEVICE_LOST;
			if uncertain {
				crate::kept::keep((source, imports));
			}
			return Err(EncodeFailure::new(
				EncodeStage::Import,
				Recovery::Terminal,
				if uncertain {
					SourceAccess::Unknown
				} else {
					SourceAccess::NotSubmitted
				},
				format!("converting Auto HDR for PyroWave: {error}"),
			)
			.with_device_lost(error == vk::Result::ERROR_DEVICE_LOST));
		}
		self.first_use = false;
		Ok(())
	}
}

struct RgbImage {
	context: VideoContext,
	image: vk::Image,
	memory: vk::DeviceMemory,
	view: vk::ImageView,
}

impl RgbImage {
	fn create(
		context: &VideoContext,
		encoder: &PyroWaveEncoder,
		(width, height): (u32, u32),
	) -> Result<(Self, SharedRgbInput), String> {
		let mut target = Self {
			context: context.clone(),
			image: vk::Image::null(),
			memory: vk::DeviceMemory::null(),
			view: vk::ImageView::null(),
		};
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(FORMAT)
			.extent(vk::Extent3D {
				width,
				height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::OPTIMAL)
			.usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE);
		let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY);
		let mut external_properties = vk::ExternalImageFormatProperties::default();
		let mut properties = vk::ImageFormatProperties2::default().push(&mut external_properties);
		// SAFETY: this is a property query on the physical device shared with PyroWave.
		unsafe {
			context.instance().get_physical_device_image_format_properties2(
				context.physical_device(),
				&vk::PhysicalDeviceImageFormatInfo2::default()
					.format(info.format)
					.ty(info.image_type)
					.tiling(info.tiling)
					.usage(info.usage)
					.push(&mut external_info),
				&mut properties,
			)
		}
		.map_err(|error| format!("querying PyroWave shared RGB image: {error}"))?;
		if !external_properties
			.external_memory_properties
			.external_memory_features
			.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE | vk::ExternalMemoryFeatureFlags::EXPORTABLE)
		{
			return Err("PyroWave needs importable and exportable RGBA16 Vulkan images for Auto HDR".into());
		}

		let device = context.device();
		let fd_api = ash::khr::external_memory_fd::Device::load(context.instance(), device);
		let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY);
		// SAFETY: every handle is stored before another fallible call. Only this
		// device records writes, and those writes are waited before the import
		// is acquired by PyroWave. Both devices use identical image parameters.
		let fd = unsafe {
			target.image = device
				.create_image(&info.push(&mut external), None)
				.map_err(|error| format!("creating PyroWave shared RGB image: {error}"))?;
			let requirements = device.get_image_memory_requirements(target.image);
			let index = context
				.find_memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
				.ok_or("no device-local memory for the PyroWave RGB image")?;
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(target.image);
			let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(MEMORY);
			target.memory = device
				.allocate_memory(
					&vk::MemoryAllocateInfo::default()
						.allocation_size(requirements.size)
						.memory_type_index(index)
						.push(&mut dedicated)
						.push(&mut export),
					None,
				)
				.map_err(|error| format!("allocating PyroWave shared RGB image: {error}"))?;
			device
				.bind_image_memory(target.image, target.memory, 0)
				.map_err(|error| format!("binding PyroWave shared RGB image: {error}"))?;
			target.view = device
				.create_image_view(
					&vk::ImageViewCreateInfo::default()
						.image(target.image)
						.format(FORMAT)
						.view_type(vk::ImageViewType::TYPE_2D)
						.subresource_range(
							vk::ImageSubresourceRange::default()
								.aspect_mask(vk::ImageAspectFlags::COLOR)
								.level_count(1)
								.layer_count(1),
						),
					None,
				)
				.map_err(|error| format!("creating the RGB storage view: {error}"))?;
			OwnedFd::from_raw_fd(
				fd_api
					.get_memory_fd(
						&vk::MemoryGetFdInfoKHR::default()
							.memory(target.memory)
							.handle_type(MEMORY),
					)
					.map_err(|error| format!("exporting PyroWave shared RGB image: {error}"))?,
			)
		};
		// The importer supplies its own external memory pNext structure.
		let input = encoder
			.import_rgb(
				fd,
				&vk::ImageCreateInfo {
					p_next: std::ptr::null(),
					..info
				},
			)
			.map_err(|error| error.to_string())?;
		Ok((target, input))
	}
}

impl Drop for RgbImage {
	fn drop(&mut self) {
		// SAFETY: the owner waits for both devices before reuse or drop. On
		// unknown completion it keeps the entire handoff alive until exit.
		unsafe {
			let device = self.context.device();
			device.destroy_image_view(self.view, None);
			device.destroy_image(self.image, None);
			device.free_memory(self.memory, None);
		}
	}
}
