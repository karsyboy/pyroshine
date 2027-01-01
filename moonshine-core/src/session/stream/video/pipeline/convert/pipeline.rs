//! The converter's compute pipelines: one writes a buffer, which is the
//! encoder's input or is copied into it, the other writes the planes of an
//! input image directly.

use ash::vk;
use pixelforge::VideoContext;

use super::GROUP_SIZE;
use super::gpu::creating;
use super::layout::FormatInfo;
use crate::session::capture::frame::MAX_OVERLAYS;

/// Precompiled from `shaders/convert.comp` by `scripts/build-shaders.sh`.
pub(super) const CONVERT_SPIRV: &[u8] = include_bytes!("../shaders/convert.spv");
/// Precompiled from `shaders/convert_image_8.comp` by `scripts/build-shaders.sh`.
const CONVERT_IMAGE_8_SPIRV: &[u8] = include_bytes!("../shaders/convert_image_8.spv");
/// Precompiled from `shaders/convert_image_10.comp` by `scripts/build-shaders.sh`.
const CONVERT_IMAGE_10_SPIRV: &[u8] = include_bytes!("../shaders/convert_image_10.spv");

/// Precompiled from `shaders/convert_image_normalized_8.comp` by `scripts/build-shaders.sh`.
const CONVERT_IMAGE_NORMALIZED_8_SPIRV: &[u8] = include_bytes!("../shaders/convert_image_normalized_8.spv");
/// Precompiled from `shaders/convert_image_normalized_10.comp` by `scripts/build-shaders.sh`.
const CONVERT_IMAGE_NORMALIZED_10_SPIRV: &[u8] = include_bytes!("../shaders/convert_image_normalized_10.spv");

/// How the image shaders address the output planes.
#[derive(Clone, Copy)]
pub(super) enum PlaneViews {
	/// `R8_UINT`/`R8G8_UINT` or `R16_UINT`/`R16G16_UINT`.
	Integer,
	/// `R8_UNORM`/`R8G8_UNORM` or `R16_UNORM`/`R16G16_UNORM`.
	Normalized,
}

/// Descriptor bindings, the same in every shader.
const SOURCE: u32 = 0;
/// The output buffer, or the first plane of the output image.
const OUTPUT: u32 = 1;
/// The first of [`MAX_OVERLAYS`] layers.
const LAYERS: u32 = 2;
const SECOND_PLANE: u32 = LAYERS + MAX_OVERLAYS as u32;
const LUMINANCE: u32 = SECOND_PLANE + 1;

/// Mirrors the shader's push-constant block (std430 offsets).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PushConstants {
	pub(super) width: u32,
	pub(super) height: u32,
	pub(super) source_max_x: u32,
	pub(super) source_max_y: u32,
	/// The image shaders read the output extent here and in `luma_pitch`.
	pub(super) output_format: u32,
	pub(super) color_space: u32,
	pub(super) full_range: u32,
	pub(super) sdr_white_nits: f32,
	pub(super) luma_pitch: u32,
	pub(super) chroma_offset: u32,
	pub(super) chroma_pitch: u32,
	pub(super) blocks_x: u32,
	pub(super) blocks_y: u32,
	pub(super) scaled: u32,
	pub(super) chroma_siting: u32,
	pub(super) itm_saturation: f32,
	pub(super) layer_rect: [[i32; 4]; MAX_OVERLAYS],
	pub(super) layer_opacity: [f32; MAX_OVERLAYS],
	pub(super) layer_opaque: [u32; MAX_OVERLAYS],
	/// Viewport for scaled input, or peak/gray/intensity/contrast (f32 bits) for ITM.
	pub(super) viewport: [u32; 4],
}

// Every implementation supports at least 128 bytes of push constants.
const _: () = assert!(std::mem::size_of::<PushConstants>() == 128);

/// A sampled view and the layout it is in while the shader reads it.
pub(super) type SampledView = (vk::ImageView, vk::ImageLayout);

pub(super) struct ConvertPipeline {
	set_layout: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	descriptor_pool: vk::DescriptorPool,
	descriptor_set: vk::DescriptorSet,
	/// What the layer and output image bindings hold, so that unchanged ones are
	/// not rewritten every frame.
	bound_layers: [Option<SampledView>; MAX_OVERLAYS],
	bound_output: Option<[vk::ImageView; 2]>,
	bound_buffer: vk::Buffer,
	second_plane: bool,
	/// Shader invocations per frame.
	pub(super) blocks: (u32, u32),
}

struct Shader {
	spirv: &'static [u8],
	luminance: bool,
	/// Value of specialization constant 0.
	subsampled: Option<bool>,
	output: vk::DescriptorType,
	/// One binding for a buffer, two for an image's planes.
	output_bindings: &'static [u32],
}

impl ConvertPipeline {
	pub(super) fn to_true_hdr_input(context: &VideoContext, blocks: (u32, u32)) -> Result<Self, String> {
		let shader = Shader {
			spirv: include_bytes!("../shaders/true_hdr_input.spv"),
			luminance: false,
			subsampled: None,
			output: vk::DescriptorType::STORAGE_BUFFER,
			output_bindings: &[OUTPUT],
		};
		Self::new(context, &shader, blocks).map_err(|error| format!("TrueHDR input converter {error}"))
	}

	/// Writes the converted planes into a storage buffer.
	pub(super) fn to_buffer(context: &VideoContext, blocks: (u32, u32), luminance: bool) -> Result<Self, String> {
		let shader = Shader {
			spirv: if luminance {
				include_bytes!("../shaders/convert_luminance.spv")
			} else {
				CONVERT_SPIRV
			},
			luminance,
			subsampled: None,
			output: vk::DescriptorType::STORAGE_BUFFER,
			output_bindings: &[OUTPUT],
		};
		Self::new(context, &shader, blocks).map_err(|error| format!("converter {error}"))
	}

	pub(super) fn to_packed_chroma(
		context: &VideoContext,
		blocks: (u32, u32),
		luminance: bool,
	) -> Result<Self, String> {
		let shader = Shader {
			spirv: if luminance {
				include_bytes!("../shaders/convert_packed_chroma_luminance.spv")
			} else {
				include_bytes!("../shaders/convert_packed_chroma.spv")
			},
			luminance,
			subsampled: None,
			output: vk::DescriptorType::STORAGE_BUFFER,
			output_bindings: &[OUTPUT],
		};
		Self::new(context, &shader, blocks).map_err(|error| format!("packed full-chroma converter {error}"))
	}

	pub(super) fn to_rgb(context: &VideoContext, extent: (u32, u32)) -> Result<Self, String> {
		let shader = Shader {
			spirv: include_bytes!("../shaders/convert_rgb.spv"),
			luminance: false,
			subsampled: None,
			output: vk::DescriptorType::STORAGE_IMAGE,
			output_bindings: &[OUTPUT],
		};
		Self::new(context, &shader, extent)
	}

	/// Writes two planes through `STORAGE` views of their images.
	pub(super) fn to_image(
		context: &VideoContext,
		format: &FormatInfo,
		views: PlaneViews,
		blocks: (u32, u32),
		luminance: bool,
	) -> Result<Self, String> {
		let shader = Shader {
			spirv: match (views, format.luma_bytes, luminance) {
				(PlaneViews::Integer, 2, true) => include_bytes!("../shaders/convert_image_10_luminance.spv"),
				(PlaneViews::Normalized, 2, true) => {
					include_bytes!("../shaders/convert_image_normalized_10_luminance.spv")
				},
				(PlaneViews::Integer, 2, _) => CONVERT_IMAGE_10_SPIRV,
				(PlaneViews::Integer, _, _) => CONVERT_IMAGE_8_SPIRV,
				(PlaneViews::Normalized, 2, _) => CONVERT_IMAGE_NORMALIZED_10_SPIRV,
				(PlaneViews::Normalized, _, _) => CONVERT_IMAGE_NORMALIZED_8_SPIRV,
			},
			luminance,
			subsampled: Some(format.subsampled),
			output: vk::DescriptorType::STORAGE_IMAGE,
			output_bindings: &[OUTPUT, SECOND_PLANE],
		};
		Self::new(context, &shader, blocks).map_err(|error| format!("direct converter {error}"))
	}

	fn new(context: &VideoContext, shader: &Shader, blocks: (u32, u32)) -> Result<Self, String> {
		let mut pipeline = Self {
			set_layout: vk::DescriptorSetLayout::null(),
			layout: vk::PipelineLayout::null(),
			pipeline: vk::Pipeline::null(),
			descriptor_pool: vk::DescriptorPool::null(),
			descriptor_set: vk::DescriptorSet::null(),
			bound_layers: [None; MAX_OVERLAYS],
			bound_output: None,
			bound_buffer: vk::Buffer::null(),
			second_plane: shader.output_bindings.contains(&SECOND_PLANE),
			blocks,
		};
		match pipeline.create(context.device(), shader) {
			Ok(()) => Ok(pipeline),
			Err(error) => {
				// SAFETY: nothing was submitted with the objects created so far.
				unsafe { pipeline.destroy(context.device()) };
				Err(error)
			},
		}
	}

	fn create(&mut self, device: &ash::Device, shader: &Shader) -> Result<(), String> {
		let binding = |index, kind| {
			vk::DescriptorSetLayoutBinding::default()
				.binding(index)
				.descriptor_type(kind)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		};
		let sampled = std::iter::once(SOURCE).chain((0..MAX_OVERLAYS as u32).map(|layer| LAYERS + layer));
		let bindings: Vec<_> = sampled
			.map(|index| binding(index, vk::DescriptorType::COMBINED_IMAGE_SAMPLER))
			.chain(
				shader
					.output_bindings
					.iter()
					.map(|&index| binding(index, shader.output)),
			)
			.chain(
				shader
					.luminance
					.then(|| binding(LUMINANCE, vk::DescriptorType::STORAGE_BUFFER)),
			)
			.collect();
		let mut pool_sizes = vec![
			vk::DescriptorPoolSize::default()
				.ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
				.descriptor_count(1 + MAX_OVERLAYS as u32),
			vk::DescriptorPoolSize::default()
				.ty(shader.output)
				.descriptor_count(shader.output_bindings.len() as u32),
		];
		if shader.luminance {
			if shader.output == vk::DescriptorType::STORAGE_BUFFER {
				pool_sizes[1].descriptor_count += 1;
			} else {
				pool_sizes.push(
					vk::DescriptorPoolSize::default()
						.ty(vk::DescriptorType::STORAGE_BUFFER)
						.descriptor_count(1),
				);
			}
		}
		let push_range = [vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(std::mem::size_of::<PushConstants>() as u32)];
		let code =
			ash::util::read_spv(&mut std::io::Cursor::new(shader.spirv)).map_err(|e| format!("invalid SPIR-V: {e}"))?;
		let constant = [vk::SpecializationMapEntry {
			constant_id: 0,
			offset: 0,
			size: std::mem::size_of::<u32>(),
		}];
		let constant_value = u32::from(shader.subsampled.unwrap_or_default()).to_ne_bytes();
		let specialization = vk::SpecializationInfo::default()
			.map_entries(if shader.subsampled.is_some() { &constant } else { &[] })
			.data(&constant_value);

		// SAFETY: every handle is created on `device` and stored at once, so the
		// caller destroys it on any later error.
		unsafe {
			self.set_layout = device
				.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
				.map_err(creating("descriptor set layout"))?;
			let set_layouts = [self.set_layout];
			self.layout = device
				.create_pipeline_layout(
					&vk::PipelineLayoutCreateInfo::default()
						.set_layouts(&set_layouts)
						.push_constant_ranges(&push_range),
					None,
				)
				.map_err(creating("pipeline layout"))?;
			let module = device
				.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
				.map_err(creating("shader module"))?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(module)
				.name(c"main")
				.specialization_info(&specialization);
			let info = vk::ComputePipelineCreateInfo::default()
				.stage(stage)
				.layout(self.layout);
			let created = device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
			device.destroy_shader_module(module, None);
			self.pipeline = created.map_err(|(_, e)| format!("compute pipeline: {e}"))?[0];
			self.descriptor_pool = device
				.create_descriptor_pool(
					&vk::DescriptorPoolCreateInfo::default()
						.max_sets(1)
						.pool_sizes(&pool_sizes),
					None,
				)
				.map_err(creating("descriptor pool"))?;
			self.descriptor_set = device
				.allocate_descriptor_sets(
					&vk::DescriptorSetAllocateInfo::default()
						.descriptor_pool(self.descriptor_pool)
						.set_layouts(&set_layouts),
				)
				.map_err(creating("descriptor set"))?[0];
		}
		Ok(())
	}

	/// # Safety
	///
	/// No pending submission uses the pipeline. Destroying a null handle, which a
	/// partly created pipeline has, is defined to do nothing.
	pub(super) unsafe fn destroy(&mut self, device: &ash::Device) {
		// SAFETY: guaranteed by the caller; the handles belong to `device`.
		unsafe {
			device.destroy_descriptor_pool(self.descriptor_pool, None);
			device.destroy_pipeline(self.pipeline, None);
			device.destroy_pipeline_layout(self.layout, None);
			device.destroy_descriptor_set_layout(self.set_layout, None);
		}
	}

	/// `view` is being destroyed: a new view may reuse its handle, so whatever
	/// holds it must be written again.
	pub(super) fn forget_view(&mut self, view: vk::ImageView) {
		for bound in &mut self.bound_layers {
			if bound.is_some_and(|(bound, _)| bound == view) {
				*bound = None;
			}
		}
	}

	/// Write the output of a pipeline created with [`Self::to_buffer`].
	///
	/// # Safety
	///
	/// No pending submission uses the pipeline's descriptor set, and every buffer
	/// bound here lives until the pipeline's last dispatch completed.
	pub(super) unsafe fn bind_output_buffer(&mut self, device: &ash::Device, buffer: vk::Buffer) {
		if self.bound_buffer == buffer {
			return;
		}
		unsafe { self.bind_buffer(device, OUTPUT, buffer) };
		self.bound_buffer = buffer;
	}

	/// # Safety
	/// The pipeline has the luminance binding and its descriptor set is idle.
	pub(super) unsafe fn bind_luminance(&self, device: &ash::Device, buffer: vk::Buffer) {
		unsafe { self.bind_buffer(device, LUMINANCE, buffer) };
	}

	unsafe fn bind_buffer(&self, device: &ash::Device, binding: u32, buffer: vk::Buffer) {
		let info = [vk::DescriptorBufferInfo::default()
			.buffer(buffer)
			.offset(0)
			.range(vk::WHOLE_SIZE)];
		let write = vk::WriteDescriptorSet::default()
			.dst_set(self.descriptor_set)
			.dst_binding(binding)
			.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
			.buffer_info(&info);
		// SAFETY: guaranteed by the caller.
		unsafe { device.update_descriptor_sets(&[write], &[]) };
	}

	/// Write the images of the next dispatch. `output` is given for a pipeline
	/// created with [`Self::to_image`].
	///
	/// # Safety
	///
	/// No pending submission uses the pipeline's descriptor set, and the views
	/// live until the next submission completed.
	pub(super) unsafe fn bind_images(
		&mut self,
		device: &ash::Device,
		sampler: vk::Sampler,
		source: vk::ImageView,
		layers: &[SampledView; MAX_OVERLAYS],
		output: Option<[vk::ImageView; 2]>,
	) {
		let sampled = |(view, layout)| {
			[vk::DescriptorImageInfo::default()
				.sampler(sampler)
				.image_view(view)
				.image_layout(layout)]
		};
		let storage = |view| {
			[vk::DescriptorImageInfo::default()
				.image_view(view)
				.image_layout(vk::ImageLayout::GENERAL)]
		};
		let source = sampled((source, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL));
		let layer_infos = layers.map(sampled);
		let planes = output.map(|views| views.map(storage));
		let write = |binding, kind| {
			vk::WriteDescriptorSet::default()
				.dst_set(self.descriptor_set)
				.dst_binding(binding)
				.descriptor_type(kind)
		};
		let mut writes = [vk::WriteDescriptorSet::default(); 3 + MAX_OVERLAYS];
		let mut count = 0;
		let mut push = |descriptor| {
			writes[count] = descriptor;
			count += 1;
		};
		push(write(SOURCE, vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&source));
		if let Some(planes) = &planes
			&& self.bound_output != output
		{
			push(write(OUTPUT, vk::DescriptorType::STORAGE_IMAGE).image_info(&planes[0]));
			if self.second_plane {
				push(write(SECOND_PLANE, vk::DescriptorType::STORAGE_IMAGE).image_info(&planes[1]));
			}
		}
		for (slot, info) in layer_infos.iter().enumerate() {
			if self.bound_layers[slot] != Some(layers[slot]) {
				push(write(LAYERS + slot as u32, vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(info));
			}
		}
		// SAFETY: guaranteed by the caller.
		unsafe { device.update_descriptor_sets(&writes[..count], &[]) };
		self.bound_output = output;
		self.bound_layers = layers.map(Some);
	}

	/// # Safety
	///
	/// `cmd` is recording on a compute-capable queue family, and the descriptors
	/// were written.
	pub(super) unsafe fn record_dispatch(&self, device: &ash::Device, cmd: vk::CommandBuffer, push: &PushConstants) {
		// SAFETY: guaranteed by the caller; `PushConstants` is `repr(C)` without
		// implicit padding, so all its bytes are initialized.
		unsafe {
			let bytes = std::slice::from_raw_parts(
				(push as *const PushConstants).cast::<u8>(),
				std::mem::size_of::<PushConstants>(),
			);
			device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
			device.cmd_bind_descriptor_sets(
				cmd,
				vk::PipelineBindPoint::COMPUTE,
				self.layout,
				0,
				&[self.descriptor_set],
				&[],
			);
			device.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
			let (x, y) = workgroups(self.blocks);
			device.cmd_dispatch(cmd, x, y, 1);
		}
	}
}

/// Workgroups covering `blocks` shader invocations.
pub(super) fn workgroups(blocks: (u32, u32)) -> (u32, u32) {
	(blocks.0.div_ceil(GROUP_SIZE), blocks.1.div_ceil(GROUP_SIZE))
}

/// Whether one dispatch of this device covers `blocks`.
pub(super) fn dispatchable(limits: &vk::PhysicalDeviceLimits, blocks: (u32, u32)) -> bool {
	let (x, y) = workgroups(blocks);
	x <= limits.max_compute_work_group_count[0] && y <= limits.max_compute_work_group_count[1]
}
