//! How bright a captured picture is, for the HDR formats that tell the client's screen
//! (`hdr_dynamic`).
//!
//! [`InputConverter::measure`] runs `shaders/light.comp` over a source it has converted,
//! while its import still lives. The frame is with the encoder and its packets are on
//! their way then, so measuring delays only the source's release.

use ash::vk::{self, AccessFlags as Access, PipelineStageFlags as Stage};
use pixelforge::VideoContext;

use super::gpu::{allocate, barrier, creating};
use super::self_check::{SELF_CHECK_FRAME, SelfCheckSource, self_check_pixel};
use super::{ColorSpace, ConversionQueueMode, ConvertFormat, ConverterConfig, DmaBufImport, InputConverter, reference};
use crate::session::capture::frame::FrameColorSpace;

/// Precompiled from `shaders/light.comp` by `scripts/build-shaders.sh`.
const LIGHT_SPIRV: &[u8] = include_bytes!("../shaders/light.spv");

/// The histogram's bins, over the PQ signal. As in the shader.
const BINS: usize = 1024;
/// The brightest value of each channel, then the histogram.
const RESULT_WORDS: usize = 3 + BINS;
const RESULT_BYTES: u64 = (RESULT_WORDS * size_of::<u32>()) as u64;
/// The pixels that one shader group covers in each direction.
const GROUP_PIXELS: u32 = 32;

/// Mirrors the shader's push constants.
#[repr(C)]
#[derive(Clone, Copy)]
struct PushConstants {
	width: u32,
	height: u32,
	source: u32,
	gamma: f32,
	white_nits: f32,
}

impl PushConstants {
	/// `white_nits`: the luminance of 1.0, for a source that is not PQ.
	fn new((width, height): (u32, u32), space: FrameColorSpace, white_nits: f32) -> Self {
		let (source, gamma) = match space {
			FrameColorSpace::Bt2020Pq => (0, 0.0),
			FrameColorSpace::ScrgbLinear => (1, 0.0),
			FrameColorSpace::Srgb => (2, 0.0),
			FrameColorSpace::Gamma22 => (3, 2.2),
			FrameColorSpace::Bt1886 => (3, 2.4),
		};
		Self {
			width,
			height,
			source,
			gamma,
			white_nits,
		}
	}
}

/// The light of one picture. Every value is a PQ signal (0 to 1) in BT.2020.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Light {
	/// The brightest red, green and blue.
	pub brightest: [f32; 3],
	/// The darkest and the average of each pixel's brightest channel.
	pub darkest: f32,
	pub average: f32,
	/// The average of each pixel's brightest channel, in nits.
	pub average_nits: f32,
	/// How many pixels have their brightest channel in each step of the signal.
	histogram: Vec<u32>,
	pixels: u64,
}

impl Light {
	/// From the shader's result. `None` for a picture without pixels.
	fn from_result(result: &[u32]) -> Option<Self> {
		let (brightest, histogram) = result.split_at_checked(3)?;
		let pixels: u64 = histogram.iter().map(|count| u64::from(*count)).sum();
		if pixels == 0 {
			return None;
		}
		let mean = |value: &dyn Fn(usize) -> f64| {
			let sum: f64 = histogram
				.iter()
				.enumerate()
				.map(|(bin, count)| f64::from(*count) * value(bin))
				.sum();
			(sum / pixels as f64) as f32
		};
		Some(Self {
			brightest: [0, 1, 2].map(|channel| brightest[channel] as f32 / 65535.0),
			darkest: bin_signal(histogram.iter().position(|count| *count > 0).unwrap_or(0)),
			average: mean(&|bin| f64::from(bin_signal(bin))),
			average_nits: mean(&|bin| f64::from(pq_to_nits(bin_signal(bin)))),
			histogram: histogram.to_vec(),
			pixels,
		})
	}

	/// The brightest channel of the brightest pixel.
	pub fn peak(&self) -> f32 {
		self.brightest.into_iter().fold(0.0, f32::max)
	}

	/// The signal that `percent` of the pixels do not exceed.
	pub fn percentile(&self, percent: f64) -> f32 {
		let wanted = (self.pixels as f64 * percent / 100.0).ceil().max(1.0) as u64;
		let mut seen = 0;
		for (bin, count) in self.histogram.iter().enumerate() {
			seen += u64::from(*count);
			if seen >= wanted {
				return bin_signal(bin).min(self.peak());
			}
		}
		self.peak()
	}

	/// The percentage of pixels of at most `nits`.
	pub fn percent_up_to(&self, nits: f32) -> f32 {
		let pixels: u64 = self.histogram[..=bin_of(nits_to_pq(nits))]
			.iter()
			.map(|count| u64::from(*count))
			.sum();
		(pixels as f64 * 100.0 / self.pixels as f64) as f32
	}

	/// The light of a picture made of `pixels`, as RGB signals: the CPU's definition of
	/// what the shader counts.
	pub(crate) fn of(pixels: impl IntoIterator<Item = [f32; 3]>) -> Option<Self> {
		let mut result = vec![0u32; RESULT_WORDS];
		for pixel in pixels {
			for (channel, value) in pixel.iter().enumerate() {
				result[channel] = result[channel].max((value * 65535.0).round() as u32);
			}
			result[3 + bin_of(pixel.into_iter().fold(0.0, f32::max))] += 1;
		}
		Self::from_result(&result)
	}

	/// Whether `other` counts the same pixels, each at most in the next bin: a value on
	/// the edge of a bin can fall to either side.
	fn agrees_with(&self, other: &Self) -> bool {
		let bins = |light: &Self| -> Vec<usize> {
			light
				.histogram
				.iter()
				.enumerate()
				.flat_map(|(bin, &count)| std::iter::repeat_n(bin, count as usize))
				.collect()
		};
		self.pixels == other.pixels
			&& self
				.brightest
				.iter()
				.zip(other.brightest)
				.all(|(a, b)| (a - b).abs() < 0.0005)
			&& bins(self).iter().zip(bins(other)).all(|(a, b)| a.abs_diff(b) <= 1)
	}
}

fn bin_of(signal: f32) -> usize {
	((signal * BINS as f32) as usize).min(BINS - 1)
}

/// The signal in the middle of a bin; black for the first.
fn bin_signal(bin: usize) -> f32 {
	match bin {
		0 => 0.0,
		bin => (bin as f32 + 0.5) / BINS as f32,
	}
}

const M1: f32 = 0.159_301_76;
const M2: f32 = 78.84375;
const C1: f32 = 0.8359375;
const C2: f32 = 18.851_563;
const C3: f32 = 18.6875;

/// The luminance of a PQ signal (SMPTE ST 2084).
pub(crate) fn pq_to_nits(signal: f32) -> f32 {
	let power = signal.clamp(0.0, 1.0).powf(1.0 / M2);
	10_000.0 * ((power - C1).max(0.0) / (C2 - C3 * power)).powf(1.0 / M1)
}

/// The PQ signal of a luminance.
pub(crate) fn nits_to_pq(nits: f32) -> f32 {
	let power = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
	((C1 + C2 * power) / (1.0 + C3 * power)).powf(M2)
}

/// The GPU objects of a stream that measures its pictures. Used with the converter it was
/// created for.
pub(crate) struct LightMeter {
	context: VideoContext,
	set_layout: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	pool: vk::DescriptorPool,
	set: vk::DescriptorSet,
	/// Written by the shader, whose atomics are slow in host memory, and copied into
	/// `readback`.
	counts: (vk::Buffer, vk::DeviceMemory),
	readback: (vk::Buffer, vk::DeviceMemory),
	/// `readback`'s memory.
	mapped: *const u32,
	/// The GPU can still use the objects.
	stalled: bool,
}

// SAFETY: `mapped` points into `readback`, which the meter owns, and only `&mut` borrows
// of the meter read it.
unsafe impl Send for LightMeter {}

impl LightMeter {
	pub(crate) fn new(context: &VideoContext) -> Result<Self, String> {
		let mut meter = Self {
			context: context.clone(),
			set_layout: vk::DescriptorSetLayout::null(),
			layout: vk::PipelineLayout::null(),
			pipeline: vk::Pipeline::null(),
			pool: vk::DescriptorPool::null(),
			set: vk::DescriptorSet::null(),
			counts: Default::default(),
			readback: Default::default(),
			mapped: std::ptr::null(),
			stalled: false,
		};
		// What was made before an error goes with the meter.
		meter.create_pipeline()?;
		meter.create_buffers()?;
		Ok(meter)
	}

	fn create_pipeline(&mut self) -> Result<(), String> {
		let device = self.context.device();
		let kinds = [
			vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
			vk::DescriptorType::STORAGE_BUFFER,
		];
		let bindings = [0, 1].map(|index| {
			vk::DescriptorSetLayoutBinding::default()
				.binding(index)
				.descriptor_type(kinds[index as usize])
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE)
		});
		let sizes = kinds.map(|kind| vk::DescriptorPoolSize::default().ty(kind).descriptor_count(1));
		let push = [vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(size_of::<PushConstants>() as u32)];
		let code =
			ash::util::read_spv(&mut std::io::Cursor::new(LIGHT_SPIRV)).map_err(|e| format!("invalid SPIR-V: {e}"))?;
		// SAFETY: every handle is created on `device` and stored at once, so Drop
		// destroys it on any later error.
		unsafe {
			self.set_layout = device
				.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
				.map_err(creating("light descriptor set layout"))?;
			let set_layouts = [self.set_layout];
			self.layout = device
				.create_pipeline_layout(
					&vk::PipelineLayoutCreateInfo::default()
						.set_layouts(&set_layouts)
						.push_constant_ranges(&push),
					None,
				)
				.map_err(creating("light pipeline layout"))?;
			let module = device
				.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
				.map_err(creating("light shader module"))?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.module(module)
				.name(c"main");
			let info = vk::ComputePipelineCreateInfo::default()
				.stage(stage)
				.layout(self.layout);
			let created = device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
			device.destroy_shader_module(module, None);
			self.pipeline = created.map_err(|(_, e)| format!("light pipeline: {e}"))?[0];
			self.pool = device
				.create_descriptor_pool(
					&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes),
					None,
				)
				.map_err(creating("light descriptor pool"))?;
			self.set = device
				.allocate_descriptor_sets(
					&vk::DescriptorSetAllocateInfo::default()
						.descriptor_pool(self.pool)
						.set_layouts(&set_layouts),
				)
				.map_err(creating("light descriptor set"))?[0];
		}
		Ok(())
	}

	fn create_buffers(&mut self) -> Result<(), String> {
		use vk::{BufferUsageFlags as Usage, MemoryPropertyFlags as Memory};
		let host = Memory::HOST_VISIBLE | Memory::HOST_COHERENT;
		let device = self.context.device();
		let usage = Usage::STORAGE_BUFFER | Usage::TRANSFER_SRC | Usage::TRANSFER_DST;
		for (buffer, usage, memory) in [
			(&mut self.counts, usage, &[Memory::DEVICE_LOCAL][..]),
			(
				&mut self.readback,
				Usage::TRANSFER_DST,
				&[host | Memory::HOST_CACHED, host],
			),
		] {
			let info = vk::BufferCreateInfo::default().size(RESULT_BYTES).usage(usage);
			// SAFETY: as in `create_pipeline`; the memory fits the buffer it is bound to.
			unsafe {
				buffer.0 = device.create_buffer(&info, None).map_err(creating("light buffer"))?;
				let requirements = device.get_buffer_memory_requirements(buffer.0);
				buffer.1 = allocate(&self.context, requirements, memory, "light memory")?;
				device
					.bind_buffer_memory(buffer.0, buffer.1, 0)
					.map_err(creating("bind light memory"))?;
			}
		}
		let written = [vk::DescriptorBufferInfo::default()
			.buffer(self.counts.0)
			.range(vk::WHOLE_SIZE)];
		let write = vk::WriteDescriptorSet::default()
			.dst_set(self.set)
			.dst_binding(1)
			.descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
			.buffer_info(&written);
		// SAFETY: the memory is host-visible and stays mapped until it is freed; nothing
		// uses the descriptor set yet.
		unsafe {
			self.mapped = device
				.map_memory(self.readback.1, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
				.map_err(creating("map light memory"))?
				.cast();
			device.update_descriptor_sets(&[write], &[]);
		}
		Ok(())
	}
}

impl Drop for LightMeter {
	fn drop(&mut self) {
		if self.stalled {
			// As the converter: left to the device, which ends with the stream.
			return;
		}
		let device = self.context.device();
		// SAFETY: every measurement was waited for. Null handles are ignored, and freeing the memory unmaps it.
		unsafe {
			device.destroy_descriptor_pool(self.pool, None);
			device.destroy_pipeline(self.pipeline, None);
			device.destroy_pipeline_layout(self.layout, None);
			device.destroy_descriptor_set_layout(self.set_layout, None);
			for (buffer, memory) in [self.counts, self.readback] {
				device.destroy_buffer(buffer, None);
				device.free_memory(memory, None);
			}
		}
	}
}

impl InputConverter {
	/// Measure `source`, which this converter converted and which no GPU work reads any
	/// more, and wait for the result. `Err(vk::Result::TIMEOUT)` means that the GPU can
	/// still read it.
	pub(crate) fn measure(
		&mut self,
		meter: &mut LightMeter,
		source: &DmaBufImport,
		format: vk::Format,
		space: FrameColorSpace,
		white_nits: f32,
	) -> Result<Option<Light>, vk::Result> {
		let view = self
			.source_view(source, format)
			.map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
		let push = PushConstants::new(source.extent(), space, white_nits);
		// SAFETY: a converted source is in GENERAL and owned by this converter's queue
		// family (`record_and_submit`), and the caller keeps it alive.
		let light = unsafe { self.count_light(meter, view, push) };
		self.release_transient_views();
		light
	}

	/// # Safety
	///
	/// `view` lives, and its image is in GENERAL and owned by the converter's queue
	/// family, until this returns or, after a timeout, as long as the device.
	unsafe fn count_light(
		&mut self,
		meter: &mut LightMeter,
		view: vk::ImageView,
		push: PushConstants,
	) -> Result<Option<Light>, vk::Result> {
		let picture = [vk::DescriptorImageInfo::default()
			.sampler(self.sampler)
			.image_view(view)
			.image_layout(vk::ImageLayout::GENERAL)];
		let write = vk::WriteDescriptorSet::default()
			.dst_set(meter.set)
			.dst_binding(0)
			.descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
			.image_info(&picture);
		// SAFETY: every earlier measurement was waited for, so nothing uses the set.
		unsafe { self.context.device().update_descriptor_sets(&[write], &[]) };
		let whole = |buffer, src, dst| {
			vk::BufferMemoryBarrier::default()
				.buffer(buffer)
				.size(vk::WHOLE_SIZE)
				.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
				.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
				.src_access_mask(src)
				.dst_access_mask(dst)
		};
		let (counts, readback) = (meter.counts.0, meter.readback.0);
		let counted = Access::SHADER_READ | Access::SHADER_WRITE;
		let cleared = whole(counts, Access::TRANSFER_WRITE, counted);
		let finished = whole(counts, counted, Access::TRANSFER_READ);
		let copied = whole(readback, Access::TRANSFER_WRITE, Access::HOST_READ);
		let groups = (push.width.div_ceil(GROUP_PIXELS), push.height.div_ceil(GROUP_PIXELS));
		// SAFETY: the meter's objects belong to this device and live as long as the meter.
		// `PushConstants` is `repr(C)` without padding, so all its bytes are initialized.
		let done = unsafe {
			let bytes = std::slice::from_raw_parts((&raw const push).cast::<u8>(), size_of::<PushConstants>());
			self.run(|_, device, cmd| {
				device.cmd_fill_buffer(cmd, counts, 0, vk::WHOLE_SIZE, 0);
				barrier(device, cmd, (Stage::TRANSFER, Stage::COMPUTE_SHADER), &[cleared], &[]);
				let compute = vk::PipelineBindPoint::COMPUTE;
				device.cmd_bind_pipeline(cmd, compute, meter.pipeline);
				device.cmd_bind_descriptor_sets(cmd, compute, meter.layout, 0, &[meter.set], &[]);
				device.cmd_push_constants(cmd, meter.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
				device.cmd_dispatch(cmd, groups.0, groups.1, 1);
				barrier(device, cmd, (Stage::COMPUTE_SHADER, Stage::TRANSFER), &[finished], &[]);
				device.cmd_copy_buffer(cmd, counts, readback, &[vk::BufferCopy::default().size(RESULT_BYTES)]);
				barrier(device, cmd, (Stage::TRANSFER, Stage::HOST), &[copied], &[]);
			})
		};
		meter.stalled = done == Err(vk::Result::TIMEOUT);
		done?;
		// SAFETY: the mapping holds `RESULT_WORDS` words, and the GPU is done with them.
		Ok(Light::from_result(unsafe {
			std::slice::from_raw_parts(meter.mapped, RESULT_WORDS)
		}))
	}
}

/// Measure the self-check pattern in each kind of source and compare with the CPU.
pub(crate) fn self_check_light(context: &VideoContext, mode: ConversionQueueMode) -> Result<(), String> {
	let frame = SELF_CHECK_FRAME;
	let config = ConverterConfig {
		queue: mode,
		frame,
		extent: frame,
		format: ConvertFormat::Yuv444,
		row_alignment: 4,
		color_space: ColorSpace::Bt709,
		full_range: false,
		conversions: &[],
		packed_444: false,
	};
	let mut converter = InputConverter::create(context.clone(), config, true)?;
	let mut meter = LightMeter::new(context)?;
	let pixels: Vec<_> = (0..frame.1)
		.flat_map(|y| (0..frame.0).flat_map(move |x| self_check_pixel(x, y)))
		.collect();
	let source = SelfCheckSource::new(&mut converter, frame, &pixels)?;
	for (space, white_nits) in [
		(FrameColorSpace::Bt2020Pq, 0.0),
		(FrameColorSpace::ScrgbLinear, 80.0),
		(FrameColorSpace::Srgb, 203.0),
		(FrameColorSpace::Gamma22, 203.0),
	] {
		// The shader reads 2x2 pixels at a time, so an odd side's last ones count twice.
		let counted = (0..frame.1.next_multiple_of(2)).flat_map(|y| {
			(0..frame.0.next_multiple_of(2)).map(move |x| {
				let [r, g, b, _] = self_check_pixel(x.min(frame.0 - 1), y.min(frame.1 - 1));
				let rgb = [r, g, b].map(|c| f32::from(c) / 255.0);
				reference::pq_signal(rgb, space, white_nits).map(|c| c as f32)
			})
		});
		let expected = Light::of(counted);
		let push = PushConstants::new(frame, space, white_nits);
		// SAFETY: the self-check's image is in GENERAL, belongs to the converter's queue
		// family and lives longer than the measurement.
		let light =
			unsafe { converter.count_light(&mut meter, source.view, push) }.map_err(|e| format!("{space:?}: {e}"))?;
		match (&light, &expected) {
			(Some(light), Some(expected)) if light.agrees_with(expected) => {},
			_ => {
				return Err(format!(
					"the light of a {space:?} picture is {light:?}, not {expected:?}"
				));
			},
		}
	}
	Ok(())
}

/// Measure a 4K picture and print how long it takes.
#[cfg(test)]
pub(crate) fn measure_4k(context: &VideoContext) {
	const FRAME: (u32, u32) = (3840, 2160);
	let config = ConverterConfig {
		queue: ConversionQueueMode::Auto,
		frame: (64, 64),
		extent: (64, 64),
		format: ConvertFormat::Yuv444,
		row_alignment: 4,
		color_space: ColorSpace::Bt709,
		full_range: false,
		conversions: &[],
		packed_444: false,
	};
	let mut converter = InputConverter::create(context.clone(), config, true).unwrap();
	let mut meter = LightMeter::new(context).unwrap();
	let pixel = |x: u32, y: u32| [x * 255 / FRAME.0, y * 255 / FRAME.1, (x ^ y) % 256].map(|c| c as u8);
	let pixels: Vec<u8> = (0..FRAME.1)
		.flat_map(|y| (0..FRAME.0).flat_map(move |x| pixel(x, y).into_iter().chain([255])))
		.collect();
	let source = SelfCheckSource::new(&mut converter, FRAME, &pixels).unwrap();
	for (space, white_nits) in [
		(FrameColorSpace::Bt2020Pq, 0.0),
		(FrameColorSpace::ScrgbLinear, 80.0),
		(FrameColorSpace::Srgb, 203.0),
	] {
		let expected = Light::of((0..FRAME.1).flat_map(|y| {
			(0..FRAME.0).map(move |x| {
				let rgb = pixel(x, y).map(|c| f32::from(c) / 255.0);
				reference::pq_signal(rgb, space, white_nits).map(|c| c as f32)
			})
		}))
		.unwrap();
		let mut measure = || {
			let push = PushConstants::new(FRAME, space, white_nits);
			// SAFETY: as in `self_check_light`.
			unsafe { converter.count_light(&mut meter, source.view, push) }
				.unwrap()
				.unwrap()
		};
		let light = measure();
		assert!(light.agrees_with(&expected), "{space:?}");
		const TIMES: u32 = 200;
		let started = std::time::Instant::now();
		for _ in 0..TIMES {
			measure();
		}
		eprintln!(
			"{space:?}: {:.1} us to measure a 4K picture, wait included",
			started.elapsed().as_secs_f64() * 1e6 / f64::from(TIMES)
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pq_matches_the_standards_points() {
		for (nits, signal) in [(0.0, 0.0), (100.0, 0.508), (1000.0, 0.7518), (10_000.0, 1.0)] {
			assert!((nits_to_pq(nits) - signal).abs() < 0.001, "{nits}");
			assert!((pq_to_nits(nits_to_pq(nits)) - nits).abs() <= nits * 0.001, "{nits}");
		}
	}

	#[test]
	fn the_light_of_a_picture() {
		let dark = nits_to_pq(10.0);
		let bright = nits_to_pq(1000.0);
		let mut pixels = vec![[dark, 0.0, dark]; 90];
		pixels.extend([[0.0, bright, dark]; 10]);
		let light = Light::of(pixels).unwrap();
		assert!((light.peak() - bright).abs() < 0.0001);
		assert!((light.brightest[0] - dark).abs() < 0.0001);
		assert!((pq_to_nits(light.percentile(50.0)) - 10.0).abs() < 0.3);
		assert!((pq_to_nits(light.percentile(95.0)) - 1000.0).abs() < 10.0);
		assert!((light.percent_up_to(100.0) - 90.0).abs() < 0.01);
		assert!((light.average_nits - 109.0).abs() < 2.0);
		assert!((light.average - (0.9 * dark + 0.1 * bright)).abs() < 0.001);
		assert!(light.agrees_with(&light));
	}

	#[test]
	fn no_pixels_have_no_light() {
		assert_eq!(Light::of([]), None);
	}

	#[test]
	fn a_pixel_in_a_wrong_bin_is_noticed() {
		let light = |last: f32| Light::of([[0.2; 3], [0.5; 3], [last; 3], [0.9; 3]]).unwrap();
		assert!(light(0.6).agrees_with(&light(0.6 + 0.9 / BINS as f32)));
		assert!(!light(0.6).agrees_with(&light(0.7)));
	}
}
